//! Drill snapshot and publication operations. Keep the received permit through
//! encoding and hold the session lock across validation and publication.
use super::{Action, Conflict, Cursor, Read, Resume, Registry, Service, Session, Start, position, publish};
use crate::{
    maia_model,
    optional_read::{self, Admission},
};
use anyhow::{Result, ensure};
use axum::extract::FromRef;

#[derive(Clone)]
pub(crate) struct Source(std::path::PathBuf);
impl FromRef<Service> for Source {
    fn from_ref(service: &Service) -> Self {
        Self(service.registry.database.clone())
    }
}

#[derive(Clone)]
pub(crate) struct Begin(Registry);
impl FromRef<Service> for Begin {
    fn from_ref(service: &Service) -> Self {
        Self(service.registry.clone())
    }
}
impl Begin {
    pub(super) async fn execute(self, admission: Admission, source: Start, expected_dataset: Option<String>) -> Result<Vec<u8>> {
        let slot = self.0.slot(&source.session_id, true)?;
        admission
            .project(
                self.0.database,
                optional_read::VM_BUDGET,
                move |db, stopped| {
                    let mut saved = slot.try_lock().map_err(|_| optional_read::Unavailable)?;
                    let tx = db.transaction()?;
                    if let Some(expected) = &expected_dataset {
                        crate::db::check_dataset(&tx, expected)?;
                    }
                    let read = Read {
                        draw: rand::random,
                        db: &tx,
                    };
                    let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
                    if let Some(existing) = saved.as_mut() {
                        crate::db::check_dataset(&tx, &existing.issued_dataset)?;
                        ensure!(
                            existing.initial_scope == source.scope
                                && existing.source.color == source.color
                                && existing.source.line == source.line
                                && existing.source.filterable == source.filterable,
                            Conflict::Revision
                        );
                        if let Some(root) = &existing.root {
                            if !read.current(existing, root)? {
                                let mut next = existing.clone();
                                next.reset(&read, Some(root.repertoire.clone()), false)?;
                                next.view.revision += 1;
                                next.last_action = None;
                                return publish(&mut saved, next, &withheld, stopped);
                            }
                        }
                        existing.check_disclosure(&withheld, stopped)?;
                        return Ok(existing.view.clone());
                    }
                    publish(
                        &mut saved,
                        Session::new(&read, source, crate::db::dataset(&tx)?)?,
                        &withheld,
                        stopped,
                    )
                },
                optional_read::encode,
            )
            .await
    }
}

#[derive(Clone)]
pub(crate) struct Advance(Registry, Writer);
impl FromRef<Service> for Advance {
    fn from_ref(service: &Service) -> Self {
        Self(service.registry.clone(), service.misses.clone())
    }
}
#[derive(Clone)]
pub(crate) struct Writer(crate::writer::Writer);

struct Miss {
    next: Session,
    cursor: Cursor,
    answer: String,
}

fn command<'a>(cursor: &'a Cursor, action: &'a Action) -> Option<crate::drill_miss::Command<'a>> {
    let action = match action {
        Action::Reveal => "reveal",
        Action::Move(m) if m.len() <= 5 => m,
        _ => return None,
    };
    Some(crate::drill_miss::Command {
        session: &cursor.session_id,
        incarnation: &cursor.incarnation,
        revision: cursor.revision,
        action,
    })
}

impl Writer {
    pub(crate) fn new(writer: crate::writer::Writer) -> Self {
        Self(writer)
    }

    async fn accept(self, registry: Registry, miss: Miss, deadline: Instant) -> Result<()> {
        self.0.foreground_until(deadline, move |db| {
            let Miss { next, cursor, answer } = miss;
            // A stop, reset or competing answer can win while waiting for
            // the writer. Reacquire the registered incarnation and revision.
            // Keep acquisition failures provisional until the writer checks
            // the receipt. Stop may already have removed a committed slot.
            let slots = registry.sessions.try_lock();
            let slot = slots.as_ref().ok()
                .and_then(|slots| slots.get(&cursor.session_id))
                .map(|slot| slot.state.clone());
            let state = slot.as_ref().and_then(|slot| slot.try_lock().ok());
            let busy = slots.is_err() || (slot.is_some() && state.is_none());
            drop(slots);
            let command = command(&cursor, next.last_action.as_ref().ok_or(Conflict::Revision)?)
                .ok_or(Conflict::Revision)?;
            crate::writer::bounded_transaction(db, deadline, |tx| {
                crate::db::check_dataset(tx, &next.issued_dataset)?;
                if command.accepted(tx)? {
                    return Err(Conflict::MissAccepted.into());
                }
                ensure!(!busy, optional_read::Unavailable);
                let saved = state.as_deref().and_then(Option::as_ref).ok_or(Conflict::Expired)?;
                ensure!(saved.view.incarnation == cursor.incarnation, Conflict::Expired);
                ensure!(saved.view.revision == cursor.revision, Conflict::Revision);
                crate::db::check_dataset(tx, &saved.issued_dataset)?;
                let root = saved.root.as_ref().ok_or(Conflict::Expired)?;
                let read = Read { db: tx, draw: rand::random };
                ensure!(read.current(saved, root)?, Conflict::Expired);
                let withheld = crate::study_disclosure::withheld_opening_positions(tx)?;
                saved.check_disclosure(&withheld, &|| Instant::now() >= deadline)?;
                command.apply(tx, &saved.issued_dataset, root, saved.source.line.as_deref(), &saved.prefix, &answer,
                              &saved.board, &saved.exact_reply.as_ref().ok_or(Conflict::Expired)?.0)
            })?;
            // Even when delivery was interrupted, publish the committed
            // correction before allowing any other session operation.
            *state.expect("accepted Drill miss held its session") = Some(next);
            Ok(())
        }).await
    }
}

impl Advance {
    pub(super) async fn execute(
        self,
        admission: Admission,
        cursor: Cursor,
        action: Action,
    ) -> Result<Vec<u8>> {
        let slot = self.0.slot(&cursor.session_id, false);
        let (bytes, miss, deadline) = admission
            .project(
                self.0.database.clone(),
                optional_read::VM_BUDGET,
                move |db, stopped| {
                    let tx = db.transaction()?;
                    let accepted = || -> Result<bool> {
                        match command(&cursor, &action) {
                            Some(key) => key.accepted(&tx),
                            None => Ok(false),
                        }
                    };
                    let resolve = |error: anyhow::Error| match accepted() {
                        Ok(true) => Conflict::MissAccepted.into(),
                        Ok(false) => error,
                        Err(failure) => failure,
                    };
                    let slot = slot.map_err(resolve)?;
                    let mut state = slot.try_lock().map_err(|_| resolve(optional_read::Unavailable.into()))?;
                    let Some(saved) = state.as_ref().filter(|s| s.view.incarnation == cursor.incarnation) else {
                        return Err(resolve(Conflict::Expired.into()));
                    };
                    let read = Read { draw: rand::random, db: &tx };
                    crate::db::check_dataset(&tx, &saved.issued_dataset)?;
                    if cursor.revision != saved.view.revision && accepted()? {
                        // Acceptance is final. The correction is an optional
                        // projection and must still pass current disclosure.
                        let projection = || -> Result<()> {
                            ensure!(saved.last_revision == Some(cursor.revision)
                                && saved.last_action.as_ref() == Some(&action), Conflict::Revision);
                            let root = saved.root.as_ref().ok_or(Conflict::Expired)?;
                            ensure!(read.current(saved, root)?, Conflict::Expired);
                            let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
                            saved.check_disclosure(&withheld, stopped)
                        };
                        projection().map_err(|_| Conflict::MissAccepted)?;
                        return Ok((saved.view.clone(), None, true));
                    }
                    let mut next = saved.clone();
                    let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
                    next.check_disclosure(&withheld, stopped)?;
                    if let Some(answer) = next.execute(&read, cursor.revision, action)? {
                        next.check_disclosure(&withheld, stopped)?;
                        Ok((next.view.clone(), Some(Miss { next, cursor, answer }), false))
                    } else {
                        Ok((publish(&mut state, next, &withheld, stopped)?, None, false))
                    }
                },
                |(view, miss, accepted), deadline, cancelled| {
                    let bytes = optional_read::encode(view, deadline, cancelled)
                        .map_err(|error| if accepted { Conflict::MissAccepted.into() } else { error })?;
                    Ok((bytes, miss, deadline))
                },
            )
            .await?;
        if let Some(miss) = miss {
            self.1.accept(self.0, miss, deadline).await?;
        }
        Ok(bytes)
    }
}

#[derive(Clone)]
pub(crate) struct Recover(Registry);
impl FromRef<Service> for Recover {
    fn from_ref(service: &Service) -> Self {
        Self(service.registry.clone())
    }
}
impl Recover {
    pub(super) async fn execute(self, admission: Admission, input: Resume) -> Result<Vec<u8>> {
        let slot = self.0.slot(&input.session_id, false)?;
        admission
            .project(
                self.0.database,
                optional_read::VM_BUDGET,
                move |db, stopped| {
                    let state = slot.try_lock().map_err(|_| optional_read::Unavailable)?;
                    let session = state.as_ref().ok_or(Conflict::Expired)?;
                    ensure!(
                        input
                            .incarnation
                            .as_ref()
                            .is_none_or(|id| id == &session.view.incarnation),
                        Conflict::Expired
                    );
                    let tx = db.transaction()?;
                    crate::db::check_dataset(&tx, &session.issued_dataset)?;
                    // Resume is read-only. Refuse a stale presentation without
                    // replacing the cursor needed to stop the old repetition.
                    if let Some(root) = &session.root {
                        let read = Read {
                            db: &tx,
                            draw: rand::random,
                        };
                        ensure!(read.current(session, root)?, Conflict::Expired);
                    }
                    let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
                    session.check_disclosure(&withheld, stopped)?;
                    Ok(session.view.clone())
                },
                optional_read::encode,
            )
            .await
    }
}

// Position ranking has no access to the session registry.
impl Source {
    pub(super) async fn execute(
        self,
        admission: Admission,
        input: position::Request,
    ) -> Result<Vec<u8>> {
        admission
            .project(
                self.0,
                optional_read::VM_BUDGET,
                move |db, stopped| {
                    let page = {
                        let tx = db.transaction()?;
                        let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
                        match position::capture(&tx, &input, &withheld, stopped)? {
                            Ok(page) => page,
                            Err(reply) => return Ok(reply),
                        }
                    };
                    // Release the snapshot before reading Maia. The operation
                    // deadline rejects the page instead of scoring a partial cache.
                    position::rank(
                        page,
                        &input.color,
                        maia_model::History::distribution,
                        stopped,
                    )
                },
                optional_read::encode,
            )
            .await
    }
}

use super::{IDLE_LIMIT, Slot};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Instant,
};

#[derive(Clone)]
pub(crate) struct Stop(Arc<Mutex<HashMap<String, Slot>>>);
impl FromRef<Service> for Stop {
    fn from_ref(service: &Service) -> Self {
        Self(service.registry.sessions.clone())
    }
}
impl Stop {
    pub(super) fn cursor(&self, input: Resume, deadline: Instant) -> Result<Cursor> {
        let slots = self.0.try_lock().map_err(|_| optional_read::Unavailable)?;
        let slot = slots
            .get(&input.session_id)
            .filter(|slot| slot.touched.elapsed() < IDLE_LIMIT)
            .ok_or(Conflict::Expired)?;
        let state = slot
            .state
            .try_lock()
            .map_err(|_| optional_read::Unavailable)?;
        let session = state.as_ref().ok_or(optional_read::Unavailable)?;
        let view = &session.view;
        if input
            .incarnation
            .as_ref()
            .is_some_and(|id| id != &view.incarnation)
        {
            return Err(Conflict::Expired.into());
        }
        if Instant::now() >= deadline {
            return Err(optional_read::Unavailable.into());
        }
        Ok(Cursor {
            session_id: input.session_id,
            incarnation: view.incarnation.clone(),
            revision: view.revision,
        })
    }

    pub(super) fn remove(&self, cursor: &Cursor, deadline: Instant) -> Result<()> {
        let mut slots = self.0.try_lock().map_err(|_| optional_read::Unavailable)?;
        if let Some(slot) = slots.get(&cursor.session_id) {
            let state = slot
                .state
                .try_lock()
                .map_err(|_| optional_read::Unavailable)?;
            let session = state.as_ref().ok_or(Conflict::Expired)?;
            if session.view.incarnation != cursor.incarnation {
                return Err(Conflict::Expired.into());
            }
            if session.view.revision != cursor.revision {
                return Err(Conflict::Revision.into());
            }
        }
        if Instant::now() >= deadline {
            return Err(optional_read::Unavailable.into());
        }
        slots.remove(&cursor.session_id);
        Ok(())
    }
}

#[tokio::test]
async fn prepared_duplicate_after_stop_recovers_committed_miss() -> Result<()> {
    use super::{HTTP_TEST, Scope};
    use std::time::Duration;
    let _drill = HTTP_TEST.lock().await;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("duplicate-stop.sqlite3");
    let db = crate::db::Database::init(&path)?;
    let book = crate::catalog::save_opening(&db, &serde_json::from_value(serde_json::json!({
        "name":"Recall", "color":"white", "route":{"fen":"", "moves":["e2e4"]}
    }))?, None)?;
    db.execute("INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'", [])?;
    let id = "a".repeat(32);
    let start = Start {
        session_id: id.clone(), scope: Scope::new(vec![book.clone()])?,
        color: "white".into(), line: Some(book), filterable: false,
    };
    let service = Service::with_misses(path.clone(), Writer::new(crate::writer::Writer::start(db, None)?));
    let db = crate::db::Database::read(&path)?;
    let read = Read { draw: rand::random, db: &db };
    let issued = Session::new(&read, start, crate::db::dataset(&db)?)?;
    *service.registry.slot(&id, true)?.lock().unwrap() = Some(issued.clone());
    let prepare = || -> Result<Miss> {
        let mut next = issued.clone();
        let cursor = Cursor {
            session_id: id.clone(), incarnation: issued.view.incarnation.clone(),
            revision: issued.view.revision,
        };
        let answer = next.execute(&read, cursor.revision, Action::Move("d2d4".into()))?
            .expect("blind miss");
        Ok(Miss { next, cursor, answer })
    };
    // Both readers finished before the first writer could publish.
    let first = prepare()?;
    let duplicate = prepare()?;
    let copied = prepare()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    service.misses.clone().accept(service.registry.clone(), first, deadline).await?;
    let stop = Stop::from_ref(&service);
    let cursor = stop.cursor(Resume { session_id: id.clone(), incarnation: None }, deadline)?;
    stop.remove(&cursor, deadline)?;
    assert!(!service.registry.sessions.lock().unwrap().contains_key(&id));
    let error = service.misses.clone().accept(service.registry.clone(), duplicate, deadline).await.unwrap_err();
    assert_eq!(error.downcast_ref::<Conflict>().map(Conflict::code), Some("drill_miss_accepted"));
    service.misses.0.foreground(|db| {
        db.execute("UPDATE metadata SET dataset='copied'", [])?;
        Ok(())
    }).await?;
    let stale = service.misses.accept(service.registry, copied, deadline).await.unwrap_err();
    assert!(stale.is::<crate::db::DatasetMismatch>(), "{stale:#}");
    assert_eq!(db.query_row("SELECT count(*) FROM attempts", [], |row| row.get::<_, i64>(0))?, 1);
    assert_eq!(db.query_row("SELECT count(*) FROM drill_miss_receipt", [], |row| row.get::<_, i64>(0))?, 1);
    Ok(())
}
