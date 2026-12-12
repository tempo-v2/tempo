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
        Status { day, request: Some(self.request), state: self.state }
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
    let tx = db.transaction()?;
    db::check_dataset(&tx, &input.dataset)?;
    let day = day_at(Utc::now().timestamp())?;
    if let Some(request) = input.request {
        valid_request(&request)?;
        return Ok(addressed(&tx, &request)?.map_or_else(
            || Status { day: day.clone(), request: Some(request), state: "missing".into() },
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
        || Status { day: day.clone(), request: None, state: "idle".into() },
        |job| job.status(day.clone()),
    ))
}

pub(crate) fn submit(db: &mut Connection, input: Command, worker_available: bool) -> Result<Status> {
    valid_request(&input.request)?;
    let tx = db.transaction_with_behavior(Immediate)?;
    db::check_dataset(&tx, &input.dataset)?;
    let now = Utc::now();
    let day = day_at(now.timestamp())?;
    if let Some(job) = addressed(&tx, &input.request)? {
        ensure!(job.day == input.day, "Queue rebuild request was already used for another day");
        return Ok(job.status(day));
    }
    if input.day != day {
        return Ok(Status { day, request: Some(input.request), state: "expired".into() });
    }
    if let Some(job) = active(&tx)? {
        return Ok(job.status(day));
    }
    ensure!(worker_available, add_new::PreparationUnavailable);
    tx.execute(
        "INSERT INTO queue_rebuild VALUES(?1,?2,?3,'preparing')",
        (&input.request, &day, now.timestamp_millis() + LIFETIME_MS),
    )?;
    tx.commit()?;
    Ok(Status { day, request: Some(input.request), state: "preparing".into() })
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
    if !focused && day.opening_limit > 0 && !day.opening_paused && !day.openings_ready(&clock) {
        return Ok(false);
    }
    let replace = slots > 0 && !focused && !day.opening_paused && day.openings_ready(&clock)
        && !order::has_continuing_pass(&tx, &day, capture_deadline)?;
    let priority_basis = if replace && clock.priority != 0 {
        crate::opening_priority::Basis::current(&tx)?
    } else {
        None
    };
    let (prefix, priority_revision) = if let Some(basis) = &priority_basis {
        let revision = crate::opening_priority::published_revision(&tx, basis)?;
        let mut scan = crate::opening_priority::PrefixScan::default();
        let prefix = scan.resume(&tx, basis, &stopped).await?.ok_or(Preparing)?;
        (prefix.unwrap_or_default(), revision)
    } else {
        (Vec::new(), None)
    };
    let input = if replace {
        Some(capture_opening_rows(&tx, &day, &clock, true, &stopped).await?)
    } else {
        None
    };
    tx.commit()?;

    let mut draft = if let Some(input) = input {
        let mut input = input.compile_resumable(&stopped, || preparation.stopped(capture_deadline)).await?;
        let ordered = input.saved_order_resumable(&stopped).await.ok_or(Preparing)?;
        input.limit = input.limit.min(usize::try_from(slots)?);
        let draft = input.draft_resumable(clock.openings, &ordered, input.source(&day), &prefix, &stopped)
            .await.ok_or(Preparing)?;
        (i64::try_from(draft.selected.len())? == slots).then_some(draft)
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

    let request = job.request.clone();
    let expires = job.expires;
    let authoring = clock.authoring;
    preparation.write_resumable(deadline, move |db| {
        let tx = db.transaction_with_behavior(Immediate)?;
        let now = Utc::now();
        if now.timestamp_millis() >= expires || day_at(now.timestamp())? != day.key
            || !order.current(&tx, &day.key)? || self::clock(&tx)?.authoring != authoring
        {
            return Ok(false);
        }
        let before = tx.total_changes();
        if let Some(draft) = &draft {
            if focus::scope(&tx, &day.key)?.is_some()
                || !draft_current(&tx, &day, draft)?
                || lane_size(&tx, &day, "opening")?.0 != slots
                || order::has_continuing_pass(&tx, &day, deadline)?
            {
                return Ok(false);
            }
            if let Some(basis) = &priority_basis
                && (crate::opening_priority::Basis::current(&tx)?.as_ref() != Some(basis)
                    || crate::opening_priority::published_revision(&tx, basis)? != priority_revision)
            {
                return Ok(false);
            }
            if !publish_slots(&tx, &day, draft)? {
                return Ok(false);
            }
        }
        order.activate(&tx, &day.key)?;
        ensure!(set_state(&tx, &request, "rebuilt")?, "Queue rebuild is no longer active");
        tx.execute("UPDATE study_order_state SET rebuild_stage=NULL WHERE singleton=1", [])?;
        ensure!(tx.total_changes() - before <= 128, "Queue rebuild publication exceeds write bound");
        tx.commit()?;
        Ok(true)
    }).await
}

#[cfg(test)]
pub(crate) fn fixture(db: &mut Connection, now: i64) -> Result<(String, String)> {
    let opening = |name: &str, pgn| -> Result<crate::catalog::OpeningInput> {
        Ok(crate::catalog::OpeningInput {
            name: name.into(),
            color: "white".into(),
            route: crate::chess::parse_gap_pgn(pgn)?.main,
            start_at: 0,
        })
    };
    db.execute("UPDATE new_opening_settings SET opening_limit=1,tactic_limit=0", [])?;
    crate::catalog::save_opening(db, &opening("Existing", "1. e4 *")?, None)?;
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
    assert_eq!(before.0, previous);
    Ok((previous, higher))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn schema_91_migrates_and_restart_expires_only_the_addressed_request() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("queue-rebuild.sqlite3");
        let db = Database::predecessor(&path, 91)?;
        let dataset = db::dataset(&db)?;
        let revision: i64 = db.query_row("SELECT revision FROM study_order_state", [], |row| row.get(0))?;
        drop(db);
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        assert_eq!(Database::version(&db)?, 92);
        assert_eq!(db.query_row("SELECT revision FROM study_order_state", [], |row| row.get::<_, i64>(0))?, revision);
        let day = day_at(Utc::now().timestamp())?;
        let request = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let issue = || Command { dataset: dataset.clone(), day: day.clone(), request: request.into() };
        let other = Command { dataset: dataset.clone(), day: day.clone(), request: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into() };
        assert_eq!(submit(&mut db, issue(), true)?.state, "preparing");
        assert_eq!(submit(&mut db, other, true)?.request.as_deref(), Some(request));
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
