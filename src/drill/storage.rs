//! Drill snapshot and publication operations. Keep the received permit through
//! encoding and hold the session lock across validation and publication.
use super::{Action, Conflict, Cursor, Read, Resume, Service, Session, Start, position, publish};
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
        Self(service.database.clone())
    }
}

#[derive(Clone)]
pub(crate) struct Begin(Service);
impl FromRef<Service> for Begin {
    fn from_ref(service: &Service) -> Self {
        Self(service.clone())
    }
}
impl Begin {
    pub(super) async fn execute(self, admission: Admission, source: Start) -> Result<Vec<u8>> {
        let slot = self.0.slot(&source.session_id, true)?;
        admission
            .project(
                self.0.database,
                optional_read::VM_BUDGET,
                move |db, stopped| {
                    let mut saved = slot.try_lock().map_err(|_| optional_read::Unavailable)?;
                    let tx = db.transaction()?;
                    if let Some(expected) = &source.dataset {
                        crate::db::check_dataset(&tx, expected)?;
                    }
                    let read = Read {
                        draw: rand::random,
                        db: &tx,
                    };
                    let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
                    if let Some(existing) = saved.as_mut() {
                        ensure!(
                            existing.initial_scope == source.scope
                                && existing.source.color == source.color
                                && existing.source.line == source.line
                                && existing.source.dataset == source.dataset,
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
                    let id = source.session_id.clone();
                    publish(
                        &mut saved,
                        Session::new(&read, source, id)?,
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
pub(crate) struct Advance(Service);
impl FromRef<Service> for Advance {
    fn from_ref(service: &Service) -> Self {
        Self(service.clone())
    }
}
impl Advance {
    pub(super) async fn execute(
        self,
        admission: Admission,
        cursor: Cursor,
        action: Action,
    ) -> Result<Vec<u8>> {
        let slot = self.0.slot(&cursor.session_id, false)?;
        admission
            .project(
                self.0.database,
                optional_read::VM_BUDGET,
                move |db, stopped| {
                    let mut state = slot.try_lock().map_err(|_| optional_read::Unavailable)?;
                    let saved = state.as_mut().ok_or(Conflict::Expired)?;
                    ensure!(
                        saved.view.incarnation == cursor.incarnation,
                        Conflict::Expired
                    );
                    let mut next = saved.clone();
                    let tx = db.transaction()?;
                    if let Some(expected) = &next.source.dataset {
                        crate::db::check_dataset(&tx, expected)?;
                    }
                    let read = Read {
                        draw: rand::random,
                        db: &tx,
                    };
                    let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
                    // Check before interpreting a guess so correct and incorrect
                    // guesses cannot be distinguished at a protected decision.
                    next.check_disclosure(&withheld, stopped)?;
                    next.execute(&read, cursor.revision, action)?;

                    publish(&mut state, next, &withheld, stopped)
                },
                optional_read::encode,
            )
            .await
    }
}

#[derive(Clone)]
pub(crate) struct Recover(Service);
impl FromRef<Service> for Recover {
    fn from_ref(service: &Service) -> Self {
        Self(service.clone())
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
                    if let Some(expected) = &session.source.dataset {
                        crate::db::check_dataset(&tx, expected)?;
                    }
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
        Self(service.sessions.clone())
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
