//! Count-preserving, explicitly requested refresh of today's Queue.
use super::*;
use serde::{Deserialize, Serialize};

const LIFETIME_MS: i64 = 60_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Command {
    dataset: String,
    day: String,
    request: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    dataset: String,
    request: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct Status {
    day: String,
    request: Option<String>,
    request_day: Option<String>,
    state: String,
}

struct Job {
    request: String,
    day: String,
    expires: i64,
    state: String,
}

impl Job {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            request: row.get(0)?,
            day: row.get(1)?,
            expires: row.get(2)?,
            state: row.get(3)?,
        })
    }

    fn status(self, day: String) -> Status {
        Status { day, request: Some(self.request), request_day: Some(self.day), state: self.state }
    }
}

fn valid_request(request: &str) -> Result<()> {
    ensure!(
        request.len() == 32 && request.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Invalid queue rebuild request"
    );
    Ok(())
}

fn addressed(db: &Connection, request: &str) -> Result<Option<Job>> {
    Ok(db.query_row(
        "SELECT request,day,expires,state FROM queue_rebuild WHERE request=?1",
        [request], Job::read,
    ).optional()?)
}

fn active(db: &Connection) -> Result<Option<Job>> {
    Ok(db.query_row(
        "SELECT request,day,expires,state FROM queue_rebuild WHERE state IN ('preparing','publishing')",
        [], Job::read,
    ).optional()?)
}

pub(crate) fn status(db: &mut Connection, input: Query) -> Result<Status> {
    status_with_clock(db, input, Utc::now)
}

fn status_with_clock(
    db: &mut Connection,
    input: Query,
    now: impl FnOnce() -> DateTime<Utc>,
) -> Result<Status> {
    let tx = db.transaction()?;
    db::check_dataset(&tx, &input.dataset)?;
    let day = day_at(now().timestamp())?;
    if let Some(request) = input.request {
        valid_request(&request)?;
        return Ok(addressed(&tx, &request)?.map_or_else(
            || Status { day: day.clone(), request: Some(request), request_day: None, state: "missing".into() },
            |job| job.status(day.clone()),
        ));
    }
    let current = match active(&tx)? {
        Some(job) => Some(job),
        None => tx.query_row(
            "SELECT request,day,expires,state FROM queue_rebuild WHERE day=?1
             ORDER BY expires DESC,request DESC LIMIT 1",
            [&day], Job::read,
        ).optional()?,
    };
    Ok(current.map_or_else(
        || Status { day: day.clone(), request: None, request_day: None, state: "idle".into() },
        |job| job.status(day.clone()),
    ))
}

pub(crate) fn submit(db: &mut Connection, input: Command, worker_available: bool) -> Result<Status> {
    submit_with_clock(db, input, worker_available, Utc::now)
}

fn submit_with_clock(
    db: &mut Connection,
    input: Command,
    worker_available: bool,
    now: impl FnOnce() -> DateTime<Utc>,
) -> Result<Status> {
    valid_request(&input.request)?;
    let tx = db.transaction_with_behavior(Immediate)?;
    db::check_dataset(&tx, &input.dataset)?;
    let now = now();
    let day = day_at(now.timestamp())?;
    if let Some(job) = addressed(&tx, &input.request)? {
        ensure!(job.day == input.day, "Queue rebuild request was already used for another day");
        return Ok(job.status(day));
    }
    if input.day != day {
        return Ok(Status { day, request: Some(input.request), request_day: Some(input.day), state: "expired".into() });
    }
    if active(&tx)?.is_some() {
        return Ok(Status { day, request: Some(input.request), request_day: Some(input.day), state: "busy".into() });
    }
    ensure!(worker_available, add_new::PreparationUnavailable);
    tx.execute(
        "INSERT INTO queue_rebuild VALUES(?1,?2,?3,'preparing')",
        (&input.request, &day, now.timestamp_millis() + LIFETIME_MS),
    )?;
    tx.commit()?;
    Ok(Status { day, request: Some(input.request), request_day: Some(input.day), state: "preparing".into() })
}

fn set_state(db: &Connection, request: &str, state: &str) -> Result<bool> {
    Ok(db.execute(
        "UPDATE queue_rebuild SET state=?2 WHERE request=?1 AND state IN ('preparing','publishing')",
        (request, state),
    )? == 1)
}

async fn finish(preparation: Preparation<'_>, request: String, state: &'static str) -> Result<()> {
    preparation.write_resumable(Instant::now() + Duration::from_secs(2), move |db| {
        let tx = db.transaction_with_behavior(Immediate)?;
        if set_state(&tx, &request, state)? {
            tx.execute("UPDATE study_order_state SET rebuild_stage=NULL WHERE singleton=1", [])?;
        }
        tx.commit()?;
        Ok(())
    }).await
}

pub(super) fn prune(db: &Connection, day: &str) -> Result<()> {
    db.execute(
        "DELETE FROM queue_rebuild WHERE request IN (
             SELECT request FROM queue_rebuild WHERE day<date(?1,'-1 day')
             AND state NOT IN ('preparing','publishing') ORDER BY day,expires DESC,request DESC LIMIT 16
         )",
        [day],
    )?;
    Ok(())
}

pub(super) async fn turn(
    path: &Path,
    db: &Connection,
    preparation: Preparation<'_>,
    now: i64,
    quantum: &Quantum,
) -> Result<bool> {
    let Some(job) = active(db)? else { return Ok(false) };
    let now_ms = Utc::now().timestamp_millis();
    if job.expires <= now_ms || job.day != day_at(now)? {
        finish(preparation, job.request, "expired").await?;
        return Ok(true);
    }
    let deadline = Instant::now() + Duration::from_millis((job.expires - now_ms) as u64);
    let result = attempt(path, db, preparation, &job, deadline, quantum).await;
    match result {
        Ok(published) => Ok(published),
        Err(error) if interrupted(&error) || error.is::<Preparing>()
            || error.is::<OpeningProjectionExpired>() || error.is::<crate::writer::Unavailable>() => Ok(false),
        Err(error) => {
            eprintln!("Queue rebuild failed: {error:#}");
            finish(preparation, job.request, "unavailable").await?;
            Ok(true)
        }
    }
}

fn opening_candidate<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(candidate) => Ok(Some(candidate)),
        Err(error) if interrupted(&error) || error.is::<Preparing>()
            || error.is::<OpeningProjectionExpired>() => {
            eprintln!("Queue rebuild kept its previous opening slots: {error:#}");
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

async fn attempt(
    path: &Path,
    db: &Connection,
    preparation: Preparation<'_>,
    job: &Job,
    deadline: Instant,
    quantum: &Quantum,
) -> Result<bool> {
    let capture_deadline = deadline.min(Instant::now() + READ_BUDGET);
    quantum.limit_sql(db, capture_deadline, preparation.shutdown());
    let stopped = async || {
        quantum.checkpoint().await;
        preparation.stopped(capture_deadline)
    };
    let tx = db.unchecked_transaction()?;
    let clock = clock(&tx)?;
    let Some(day) = day(&tx, &job.day)? else { return Ok(false) };
    if clock.current_day.as_deref() != Some(&job.day) {
        return Ok(false);
    }
    let slots = lane_size(&tx, &day, "opening")?.0;
    let focused = focus::scope(&tx, &day.key)?.is_some();
    let replace = slots > 0 && !focused && !day.opening_paused && day.openings_ready(&clock)
        && opening_candidate(order::has_continuing_pass(&tx, &day, capture_deadline))? == Some(false);
    let priority_basis = if replace && clock.priority != 0 {
        crate::opening_priority::Basis::current(&tx)?
    } else {
        None
    };
    let priority_revision = if let Some(basis) = &priority_basis {
        crate::opening_priority::published_revision(&tx, basis)?
    } else {
        None
    };
    // Keep the published slots when a changed commitment invalidates the
    // priority proof before the ordinary worker reconstructs its frontier.
    let input = if replace && (clock.priority == 0 || priority_revision.is_some()) {
        opening_candidate(capture_opening_input(&tx, &day, &clock, true, 0, &stopped).await)?
    } else {
        None
    };
    let input = if let Some((input, bytes)) = input {
        if let Some(basis) = &priority_basis {
            let mut scan = crate::opening_priority::PrefixScan::bounded(CAPTURE_BYTES - bytes);
            let captured = loop {
                match scan.resume(&tx, basis, &stopped).await {
                    Err(error) if interrupted(&error) && !stopped().await => continue,
                    result => break result,
                }
            };
            match opening_candidate(captured)? {
                Some(Some(Some(prefix))) => {
                    drop(scan);
                    let decoded = prefix.iter().map(|entry| entry.decoded_bytes()).sum::<usize>();
                    let mut used = bytes + decoded;
                    let mut input = input;
                    input.rebuild_reserve = input.rebuild_reserve.saturating_sub(decoded);
                    opening_candidate(input.capture_scores(&tx, &day, &mut used, &stopped).await)?
                        .map(|()| (input, prefix))
                }
                _ => None,
            }
        } else {
            Some((input, Vec::new()))
        }
    } else {
        None
    };
    tx.commit()?;

    let mut draft = if let Some((input, prefix)) = input {
        let result = async {
            let mut input = input.compile_resumable(&stopped, || preparation.stopped(capture_deadline)).await?;
            let ordered = input.saved_order_resumable(&stopped).await.ok_or(Preparing)?;
            input.limit = input.limit.min(usize::try_from(slots)?);
            let draft = input.draft_resumable(clock.openings, &ordered, input.source(&day), &prefix, &stopped)
                .await.ok_or(Preparing)?;
            Ok((i64::try_from(draft.selected.len())? == slots).then_some(draft))
        }.await;
        opening_candidate(result)?.flatten()
    } else {
        None
    };
    if let Some(draft) = &mut draft {
        stage_new_resumable(preparation, &day, draft, deadline, true).await?;
    }
    if job.state == "preparing" {
        let request = job.request.clone();
        preparation.write_resumable(deadline, move |db| set_state(db, &request, "publishing")).await?;
    }
    let Some(order) = order::StagedOrder::stage_replacement(
        path, preparation, &day.key, draft.as_ref().and_then(|draft| draft.staged), deadline, quantum, true,
    ).await? else { return Ok(false) };

    let publication = Publication {
        day,
        draft,
        order,
        slots,
        priority_basis,
        priority_revision,
        request: job.request.clone(),
        authoring: clock.authoring,
    };
    let cutoff = Cutoff { deadline, expires: job.expires };
    preparation.write_resumable(deadline, move |db| {
        publication.apply(db, cutoff, || (Instant::now(), Utc::now()))
    }).await
}

struct Publication {
    day: Day,
    draft: Option<Draft>,
    order: order::StagedOrder,
    slots: i64,
    priority_basis: Option<crate::opening_priority::Basis>,
    priority_revision: Option<i64>,
    request: String,
    authoring: i64,
}

#[derive(Clone, Copy)]
struct Cutoff {
    deadline: Instant,
    expires: i64,
}

impl Cutoff {
    fn permits(self, day: &str, (monotonic, wall): (Instant, DateTime<Utc>)) -> Result<bool> {
        Ok(monotonic < self.deadline && wall.timestamp_millis() < self.expires
            && day_at(wall.timestamp())? == day)
    }
}

impl Publication {
    fn apply(
        &self,
        db: &mut Connection,
        cutoff: Cutoff,
        now: impl Fn() -> (Instant, DateTime<Utc>),
    ) -> Result<bool> {
        let tx = db.transaction_with_behavior(Immediate)?;
        let day = &self.day;
        if !cutoff.permits(&day.key, now())? || !self.order.current(&tx, &day.key)?
            || clock(&tx)?.authoring != self.authoring
        {
            return Ok(false);
        }
        let before = tx.total_changes();
        if let Some(draft) = &self.draft {
            if focus::scope(&tx, &day.key)?.is_some()
                || !draft_current(&tx, day, draft)?
                || lane_size(&tx, day, "opening")?.0 != self.slots
                || order::has_continuing_pass(&tx, day, cutoff.deadline)?
            {
                return Ok(false);
            }
            if let Some(basis) = &self.priority_basis
                && (crate::opening_priority::Basis::current(&tx)?.as_ref() != Some(basis)
                    || crate::opening_priority::published_revision(&tx, basis)? != self.priority_revision)
            {
                return Ok(false);
            }
            if !publish_slots(&tx, day, draft)? {
                return Ok(false);
            }
        }
        self.order.activate(&tx, &day.key)?;
        ensure!(set_state(&tx, &self.request, "rebuilt")?, "Queue rebuild is no longer active");
        tx.execute("UPDATE study_order_state SET rebuild_stage=NULL WHERE singleton=1", [])?;
        ensure!(tx.total_changes() - before <= 128, "Queue rebuild publication exceeds write bound");
        if !cutoff.permits(&day.key, now())? {
            return Ok(false);
        }
        tx.commit()?;
        Ok(true)
    }
}

#[cfg(test)]
pub(crate) fn fixture(db: &mut Connection, now: i64) -> Result<(String, String)> {
    fixture_with_slots(db, now, 1)
}

#[cfg(test)]
fn fixture_with_slots(db: &mut Connection, now: i64, slots: usize) -> Result<(String, String)> {
    let opening = |name: &str, pgn| -> Result<crate::catalog::OpeningInput> {
        Ok(crate::catalog::OpeningInput {
            name: name.into(),
            color: "white".into(),
            route: crate::chess::parse_gap_pgn(pgn)?.main,
            start_at: 0,
        })
    };
    db.execute("UPDATE new_opening_settings SET opening_limit=?1,tactic_limit=0", [slots])?;
    crate::catalog::save_opening(db, &opening("Existing", "1. e4 *")?, None)?;
    if slots == 2 {
        crate::catalog::save_opening(db, &opening("Another existing", "1. c4 *")?, None)?;
    }
    while !crate::queue_store::seed_batch(db)? {}
    prepare_required_test_day(db, now)?;
    crate::catalog::save_opening(db, &opening("Added today", "1. d4 *")?, None)?;
    let card = |mv: &str| -> Result<String> {
        Ok(db.query_row("SELECT id FROM active_cards WHERE kind='opening' AND answers=json_array(?1)", [mv], |r| r.get(0))?)
    };
    let previous = card("e2e4")?;
    let higher = card("d2d4")?;
    let key = day_at(now)?;
    db.execute(
        "UPDATE daily_day SET order_profile=?1,mode='maia' WHERE day=?2",
        (daily_forecast::PROFILE, &key),
    )?;
    db.execute("UPDATE daily_clock SET last_order_day=?1", [&key])?;
    db.execute("INSERT INTO daily_opening_order VALUES(?1,?2,0)", (&key, &higher))?;
    prepare_required_test_day(db, now)?;
    let before = order::peek_test(db, now)?.context("expected original slot")?;
    assert_ne!(before.0, higher);
    if slots == 1 {
        assert_eq!(before.0, previous);
    }
    Ok((previous, higher))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn interrupted_rank_page_resumes_in_the_same_snapshot() -> Result<()> {
        use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE rank(card TEXT); INSERT INTO rank VALUES('expected')")?;
        let tx = db.unchecked_transaction()?;
        let interrupted = Arc::new(AtomicBool::new(false));
        let flag = interrupted.clone();
        tx.progress_handler(1, Some(move || !flag.swap(true, Ordering::SeqCst)));
        let calls = Cell::new(0);
        let result: String = resume_rebuild_read(
            || {
                calls.set(calls.get() + 1);
                Ok(tx.query_row("SELECT card FROM rank", [], |row| row.get(0))?)
            },
            &async || false,
        ).await?;
        assert!(interrupted.load(Ordering::SeqCst));
        assert_eq!(calls.get(), 2);
        assert_eq!(result, "expected");
        Ok(())
    }

    #[tokio::test]
    async fn unavailable_candidate_route_still_publishes_the_ready_order() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("rebuild-unavailable-opening.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        let (previous, higher) = fixture(&mut db, now)?;
        let line: String = db.query_row(
            "SELECT id FROM active_opening_routes WHERE repertoire_id=(
                SELECT repertoire_id FROM active_cards WHERE id=?1)",
            [higher],
            |row| row.get(0),
        )?;
        crate::opening_catalog::set_test_canonical_route(&db, &line, None)?;
        let before = order::published_order(&db, &key)?.context("previous order")?.generation;
        let request = "cccccccccccccccccccccccccccccccc";
        let command = Command { dataset: db::dataset(&db)?, day: key.clone(), request: request.into() };
        submit(&mut db, command, true)?;
        let writer = Writer::start(db, None)?;
        let (_live, stop) = tokio::sync::watch::channel(false);
        let read = Database::read(&path)?;
        assert!(turn(&path, &read, Preparation::Required(&writer, &stop), now, &Quantum::default()).await?);
        let after = order::published_order(&read, &key)?.context("rebuilt order")?.generation;
        assert!(before != after);
        assert_eq!(order::head(&read, &key)?.context("existing opening moved forward")?.card, previous);
        assert_eq!(addressed(&read, request)?.unwrap().state, "rebuilt");
        Ok(())
    }

    #[tokio::test]
    async fn manual_refresh_holds_membership_during_priority_frontier_recovery() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("priority-rebuild.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        fixture_with_slots(&mut db, now, 2)?;
        db.execute("UPDATE daily_clock SET priority=1", [])?;
        let basis = crate::opening_priority::Basis::current(&db)?.unwrap();
        db.execute(
            "INSERT INTO opening_priority_projection
             (singleton,day,openings,priority,commitments,paused,prefix,processed_through,allowance)
             VALUES(1,?1,?2,?3,?4,?5,'[]',1,?6)",
            (&key, basis.openings, basis.priority, basis.commitments, basis.paused, basis.allowance),
        )?;
        let lease = crate::queue_store::select(&db, now)?.context("opening lease")?;
        let current = crate::opening_priority::Basis::current(&db)?.unwrap();
        assert!(current.commitments > basis.commitments);
        assert!(crate::opening_priority::published_revision(&db, &current)?.is_none());
        let before = day(&db, &key)?.unwrap();
        assert_eq!(lane_size(&db, &before, "opening")?.0, 1);
        let command = Command { dataset: db::dataset(&db)?, day: key.clone(), request: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into() };
        submit(&mut db, command, true)?;
        let writer = Writer::start(db, None)?;
        let (_live, stop) = tokio::sync::watch::channel(false);
        let read = Database::read(&path)?;
        assert!(turn(&path, &read, Preparation::Required(&writer, &stop), now, &Quantum::default()).await?);
        assert_eq!(day(&read, &key)?.unwrap().opening_head, before.opening_head);
        assert_eq!(lane_size(&read, &before, "opening")?.0, 1);
        assert_eq!(read.query_row("SELECT card_id FROM queue_issued WHERE work=?1", [lease.work], |row| row.get::<_, String>(0))?, lease.card);
        Ok(())
    }

    #[tokio::test]
    async fn a_real_answer_fences_a_staged_rebuild_without_consuming_opening_slots() -> Result<()> {
        use crate::study::{AnswerAction, AnswerIntentV1, Next};
        let files = tempfile::tempdir()?;
        let path = files.path().join("rebuild-race.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        fixture(&mut db, now)?;
        let fen = crate::chess::fen(&crate::chess::position("")?);
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
             VALUES('race','tactic','Race','white',?1,'race',json_array('e2e4'),1)",
            [&fen],
        )?;
        prepare_required_test_day(&mut db, now)?;
        let dataset = db::dataset(&db)?;
        let active = crate::review::next_requested(&mut db, (
            Next { after: None, dataset: Some(dataset.clone()) },
            Some(crate::queue_store::TacticSource::Captured),
        ))?.context("captured attempt")?;
        let opening_count = counts(&db, now)?.unwrap()["new"].clone();
        let writer = Writer::start(db, None)?;
        let (_live, stop) = tokio::sync::watch::channel(false);
        let preparation = Preparation::Required(&writer, &stop);
        let quantum = Quantum::default();
        let staged = order::StagedOrder::stage_replacement(
            &path, preparation, &key, None, Instant::now() + Duration::from_secs(5), &quantum, true,
        ).await?.context("staged rebuild")?;
        let read = Database::read(&path)?;
        assert!(staged.current(&read, &key)?);
        let answer = || AnswerIntentV1 { attempt: active.attempt, dataset: dataset.clone(), action: AnswerAction::Reveal };
        let intent = answer();
        let accepted = writer.study(move |db| crate::review::answer(db, intent)).await?;
        assert!(!staged.current(&read, &key)?);
        assert_eq!(counts(&read, now)?.unwrap()["new"], opening_count);
        let intent = answer();
        let replayed = writer.study(move |db| crate::review::answer(db, intent)).await?;
        assert_eq!(serde_json::to_value(accepted)?, serde_json::to_value(replayed)?);
        Ok(())
    }

    #[test]
    fn retained_receipt_preserves_its_day_across_get_and_post_replay() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("rollover-receipt.sqlite3");
        let mut db = Database::init(&path)?;
        let first = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let later = first + chrono::Duration::hours(26);
        let request_day = day_at(first.timestamp())?;
        let today = day_at(later.timestamp())?;
        assert_ne!(today, request_day);
        let dataset = db::dataset(&db)?;
        let request = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let command = || Command { dataset: dataset.clone(), day: request_day.clone(), request: request.into() };
        submit_with_clock(&mut db, command(), true, || first)?;
        assert!(set_state(&db, request, "rebuilt")?);
        drop(db);

        let mut db = Database::init(&path)?;
        let before = db.total_changes();
        let read = status_with_clock(&mut db, Query { dataset: dataset.clone(), request: Some(request.into()) }, || later)?;
        let replayed = submit_with_clock(&mut db, command(), false, || later)?;
        for reply in [read, replayed] {
            assert_eq!(reply.day, today);
            assert_eq!(reply.request_day.as_deref(), Some(request_day.as_str()));
            assert_eq!(reply.request.as_deref(), Some(request));
            assert_eq!(reply.state, "rebuilt");
        }
        let idle = status_with_clock(&mut db, Query { dataset, request: None }, || later)?;
        assert_eq!(idle.day, today);
        assert!(idle.request_day.is_none());
        assert_eq!(idle.state, "idle");
        assert_eq!(db.total_changes(), before);
        Ok(())
    }

    #[tokio::test]
    async fn expiry_or_rollover_at_final_publication_rolls_back_lane_order_and_receipt() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("rebuild-cutoff.sqlite3");
        let mut db = Database::init(&path)?;
        let wall = Local::now().date_naive().and_hms_opt(12, 0, 0).unwrap()
            .and_local_timezone(Local).single().unwrap().with_timezone(&Utc);
        let key = day_at(wall.timestamp())?;
        let (_, higher) = fixture(&mut db, wall.timestamp())?;
        let day = day(&db, &key)?.unwrap();
        let clock = clock(&db)?;
        let slots = lane_size(&db, &day, "opening")?.0;
        let (input, _) = capture_opening_input(&db, &day, &clock, true, 0, async || false).await?;
        let input = input.compile(|| false)?;
        let ordered = input.saved_order_resumable(async || false).await.unwrap();
        let mut draft = input.draft(clock.openings, &ordered, input.source(&day));
        assert_eq!(draft.selected.len(), slots as usize);
        let request = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let rollover = wall.with_timezone(&Local).date_naive().succ_opt().unwrap().and_hms_opt(12, 0, 0).unwrap()
            .and_local_timezone(Local).single().unwrap().with_timezone(&Utc);
        assert_ne!(day_at(rollover.timestamp())?, key);
        let command = Command { dataset: db::dataset(&db)?, day: key.clone(), request: request.into() };
        submit_with_clock(&mut db, command, true, || wall)?;
        assert!(set_state(&db, request, "publishing")?);
        let writer = Writer::start(db, None)?;
        let (_live, stop) = tokio::sync::watch::channel(false);
        let preparation = Preparation::Required(&writer, &stop);
        let start = Instant::now();
        let deadline = start + Duration::from_secs(30);
        let quantum = Quantum::default();
        stage_new_resumable(preparation, &day, &mut draft, deadline, true).await?;
        let order = order::StagedOrder::stage_replacement(
            &path, preparation, &key, draft.staged, deadline, &quantum, true,
        ).await?.context("staged rebuild")?;
        let read = Database::read(&path)?;
        assert!(order.current(&read, &key)?);
        let expires = addressed(&read, request)?.unwrap().expires;
        let before = |db: &Connection| -> Result<(i64, i64, Option<i64>)> {
            Ok(db.query_row(
                "SELECT s.head, d.opening_new_head, s.rebuild_stage
                 FROM study_order_state s CROSS JOIN daily_day d WHERE d.day=?1",
                [&key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        };
        let original = before(&read)?;
        let publication = Arc::new(Publication {
            day, draft: Some(draft), order, slots,
            priority_basis: None, priority_revision: None,
            request: request.into(), authoring: clock.authoring,
        });
        let cutoff = Cutoff { deadline, expires };
        let wall_expiry = DateTime::from_timestamp_millis(expires).unwrap();
        assert_eq!(day_at(wall_expiry.timestamp())?, key);
        for (cutoff, late, latest_wall) in [
            (cutoff, deadline, wall),
            (cutoff, start, wall_expiry),
            (Cutoff { deadline, expires: rollover.timestamp_millis() + 1 }, start, rollover),
        ] {
            let publication = publication.clone();
            let accepted = preparation.write_resumable(deadline, move |db| {
                let samples = Cell::new(0);
                let result = publication.apply(db, cutoff, || {
                    let sample = samples.get();
                    samples.set(sample + 1);
                    if sample == 0 { (start, wall) } else { (late, latest_wall) }
                })?;
                assert_eq!(samples.get(), 2, "the transaction reached the final publication fence");
                Ok(result)
            }).await?;
            assert!(!accepted);
            assert_eq!(before(&read)?, original);
            assert_eq!(addressed(&read, request)?.unwrap().state, "publishing");
        }

        let accepted = preparation.write_resumable(deadline, move |db| {
            publication.apply(db, cutoff, || (start, wall))
        }).await?;
        assert!(accepted);
        assert_ne!(before(&read)?, original);
        assert_eq!(order::head(&read, &key)?.unwrap().card, higher);
        assert_eq!(addressed(&read, request)?.unwrap().state, "rebuilt");
        Ok(())
    }

    #[test]
    fn schema_91_migrates_through_both_additive_changes() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("schema-91.sqlite3");
        let predecessor = Database::predecessor(&path, 91)?;
        let dataset = db::dataset(&predecessor)?;
        drop(predecessor);
        Database::migrate_games(&path)?;
        let db = Database::init(&path)?;
        assert_eq!(Database::version(&db)?, db::SCHEMA);
        assert_eq!(db::dataset(&db)?, dataset);
        assert!(active(&db)?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn predecessor_migration_and_restart_expire_only_the_addressed_request() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("queue-rebuild.sqlite3");
        let db = Database::predecessor(&path, 92)?;
        let dataset = db::dataset(&db)?;
        let revision: i64 = db.query_row("SELECT revision FROM study_order_state", [], |row| row.get(0))?;
        drop(db);
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        assert_eq!(Database::version(&db)?, db::SCHEMA);
        assert_eq!(db.query_row("SELECT revision FROM study_order_state", [], |row| row.get::<_, i64>(0))?, revision);
        let day = day_at(Utc::now().timestamp())?;
        let request = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let issue = || Command { dataset: dataset.clone(), day: day.clone(), request: request.into() };
        let other = Command { dataset: dataset.clone(), day: day.clone(), request: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into() };
        assert_eq!(submit(&mut db, issue(), true)?.state, "preparing");
        let rejected = submit(&mut db, other, true)?;
        assert_eq!(rejected.state, "busy");
        assert!(addressed(&db, rejected.request.as_deref().unwrap())?.is_none());
        db.execute("UPDATE queue_rebuild SET expires=0", [])?;
        drop(db);
        let reopened = Database::init(&path)?;
        let read = Database::read(&path)?;
        let writer = Writer::start(reopened, None)?;
        let (_live, stop) = tokio::sync::watch::channel(false);
        assert!(turn(&path, &read, Preparation::Required(&writer, &stop), Utc::now().timestamp(), &Quantum::default()).await?);
        let receipt = addressed(&read, request)?.unwrap();
        assert_eq!(receipt.state, "expired");
        assert_eq!(read.query_row("SELECT revision FROM study_order_state", [], |row| row.get::<_, i64>(0))?, revision);
        Ok(())
    }
}
