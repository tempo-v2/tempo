//! Explicit, day-scoped quota additions. The daily worker plans the request and
//! publishes the additional allowance, the ordinary lane, and its receipt together.
use super::*;
use serde::{Deserialize, Serialize};

const PENDING_LIMIT_PER_KIND: usize = 8;
const REQUEST_LIFETIME: i64 = 60;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    Opening,
    Tactic,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Opening => "opening",
            Self::Tactic => "tactic",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    request: String,
    dataset: String,
    day: String,
    kind: Kind,
    quantity: u32,
    opening_focus: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Reply {
    Pending,
    Added { added: usize },
    Expired,
    Paused,
    Unavailable,
    Missing,
    Conflict,
}

impl Reply {
    pub(crate) fn with_preparation(self, availability: PreparationAvailability) -> Result<Self> {
        if matches!(self, Self::Pending) {
            availability.require()?;
        }
        Ok(self)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum PreparationAvailability {
    Ready,
    Unavailable,
}

impl PreparationAvailability {
    pub(crate) fn is_ready(self) -> bool {
        matches!(self, Self::Ready)
    }

    fn require(self) -> Result<()> {
        ensure!(self.is_ready(), PreparationUnavailable);
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct PreparationUnavailable;

impl std::fmt::Display for PreparationUnavailable {
    fn fmt(&self, format: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        format.write_str("Study preparation is unavailable.")
    }
}

impl std::error::Error for PreparationUnavailable {}

fn valid_request(request: &str) -> bool {
    request.len() == 32 && request.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn receipt(row: &rusqlite::Row<'_>, offset: usize) -> rusqlite::Result<Reply> {
    let status: Option<String> = row.get(offset)?;
    Ok(match status.as_deref() {
        Some("added") => Reply::Added {
            added: row.get(offset + 1)?,
        },
        Some("expired") => Reply::Expired,
        Some("paused") => Reply::Paused,
        Some("unavailable") => Reply::Unavailable,
        _ => Reply::Pending,
    })
}

pub fn status(db: &Connection, request: &str, dataset: &str) -> Result<Reply> {
    db::check_dataset(db, dataset)?;
    ensure!(valid_request(request), "Invalid Study addition request ID");
    Ok(db
        .query_row(
            "SELECT outcome,added FROM study_add_new WHERE request=?1",
            [request],
            |row| receipt(row, 0),
        )
        .optional()?
        .unwrap_or(Reply::Missing))
}

#[cfg(test)]
pub fn submit(db: &mut Connection, command: Command, now: i64) -> Result<Reply> {
    submit_with_preparation(db, command, now, PreparationAvailability::Ready)
}

pub(crate) fn submit_with_preparation(
    db: &mut Connection,
    command: Command,
    now: i64,
    preparation: PreparationAvailability,
) -> Result<Reply> {
    ensure!(
        valid_request(&command.request),
        "Invalid Study addition request ID"
    );
    ensure!(command.quantity > 0, "Enter a positive number of cards");
    let tx = db.transaction_with_behavior(Immediate)?;
    db::check_dataset(&tx, &command.dataset)?;
    if let Some(existing) = tx
        .query_row(
            "SELECT day,kind,quantity,outcome,added,opening_focus FROM study_add_new WHERE request=?1",
            [&command.request],
            |row| {
                let matches = row.get::<_, String>(0)? == command.day
                    && row.get::<_, String>(1)? == command.kind.name()
                    && row.get::<_, u32>(2)? == command.quantity
                    && row.get::<_, Option<String>>(5)? == command.opening_focus;
                if matches {
                    receipt(row, 3)
                } else {
                    Ok(Reply::Conflict)
                }
            },
        )
        .optional()?
    {
        return Ok(existing);
    }
    if day_at(now)? != command.day {
        return Ok(Reply::Expired);
    }
    if let Some(focus) = &command.opening_focus
        && (command.kind.name() != "opening"
            || command.quantity != 1
            || !valid_request(focus)
            || !super::focus::owns_request(&tx, &command.day, focus)?)
    {
        return Ok(Reply::Conflict);
    }
    if command.opening_focus.is_none()
        && command.kind.name() == "opening"
        && super::focus::scope(&tx, &command.day)?.is_some()
    {
        return Ok(Reply::Conflict);
    }
    let slot_remains = command.opening_focus.is_some()
        && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM daily_day
             WHERE day=?1 AND opening_limit+opening_extra>opening_charged)",
            [&command.day],
            |row| row.get::<_, bool>(0),
        )?;
    if !slot_remains {
        preparation.require()?;
        // Independent lanes retain eight pending requests each. The partial
        // day index visits at most sixteen current-day requests; settled
        // receipts and earlier days do not enter this admission budget.
        let pending: usize = tx.query_row(
            "SELECT count(*) FROM (
                SELECT 1 FROM study_add_new INDEXED BY study_add_new_pending
                WHERE day=?1 AND outcome IS NULL AND kind=?2 LIMIT ?3
             )",
            (&command.day, command.kind.name(), PENDING_LIMIT_PER_KIND), |row| row.get(0),
        )?;
        ensure!(pending < PENDING_LIMIT_PER_KIND, crate::writer::Unavailable);
    }
    let outcome = slot_remains.then_some("added");
    let added = slot_remains.then_some(0);
    tx.execute(
        "INSERT INTO study_add_new(request,day,kind,quantity,expires,opening_focus,outcome,added)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
        (
            command.request,
            command.day,
            command.kind.name(),
            command.quantity,
            now + REQUEST_LIFETIME,
            command.opening_focus,
            outcome,
            added,
        ),
    )?;
    tx.commit()?;
    Ok(added.map_or(Reply::Pending, |added| Reply::Added { added }))
}

struct Pending {
    request: String,
    day: String,
    kind: String,
    quantity: u32,
    expires: i64,
    opening_focus: Option<String>,
}

fn finish(db: &Connection, request: &str, outcome: &str, added: Option<usize>) -> Result<()> {
    ensure!(
        db.execute(
            "UPDATE study_add_new SET outcome=?2,added=?3 WHERE request=?1 AND outcome IS NULL",
            (request, outcome, added),
        )? == 1,
        "Study addition is no longer pending"
    );
    Ok(())
}

pub(super) async fn turn(
    db: &Connection,
    preparation: Preparation<'_>,
    now: i64,
    kind: Kind,
    quantum: &Quantum,
) -> Result<bool> {
    let deadline = Instant::now() + READ_BUDGET;
    let today = day_at(now)?;
    let tx = db.unchecked_transaction()?;
    // The opening lane also settles requests outside the current day. The
    // tactic lane seeks directly to today's inbox, with at most twice
    // PENDING_LIMIT_PER_KIND same-day requests admitted across the two kinds.
    let inbox = match kind {
        Kind::Opening => "SELECT request,day,kind,quantity,expires,opening_focus
             FROM study_add_new INDEXED BY study_add_new_pending
             WHERE outcome IS NULL AND (day<>?1 OR kind=?2)
             ORDER BY day,expires,rowid LIMIT 1",
        Kind::Tactic => "SELECT request,day,kind,quantity,expires,opening_focus
             FROM study_add_new INDEXED BY study_add_new_pending
             WHERE outcome IS NULL AND day=?1 AND kind=?2
             ORDER BY day,expires,rowid LIMIT 1",
    };
    let Some(request) = tx
        .prepare_cached(inbox)?
        .query_row(
            (&today, kind.name()),
            |row| {
                Ok(Pending {
                    request: row.get(0)?,
                    day: row.get(1)?,
                    kind: row.get(2)?,
                    quantity: row.get(3)?,
                    expires: row.get(4)?,
                    opening_focus: row.get(5)?,
                })
            },
        )
        .optional()?
    else {
        return Ok(false);
    };
    if request.day != today || request.expires <= now {
        let outcome = if request.day != today {
            "expired"
        } else {
            "unavailable"
        };
        tx.commit()?;
        preparation.write_resumable(deadline, move |db| {
            finish(db, &request.request, outcome, None)
        }).await?;
        return Ok(true);
    }
    let Some(day) = day(&tx, &today)? else {
        return Ok(false);
    };
    let clock = clock(&tx)?;
    if clock.current_day.as_ref() != Some(&today) {
        return Ok(false);
    }
    if let Some(focus) = &request.opening_focus
        && (request.quantity != 1 || !super::focus::owns_request(&tx, &request.day, focus)?)
    {
        tx.commit()?;
        preparation.write_resumable(deadline, move |db| {
            finish(db, &request.request, "unavailable", None)
        }).await?;
        return Ok(true);
    }
    let opening = request.kind == "opening";
    let paused = if opening { day.opening_paused } else { super::tactics_paused(&tx)? };
    if day.intake_held || paused {
        tx.commit()?;
        let outcome = if day.intake_held {
            "unavailable"
        } else {
            "paused"
        };
        preparation.write_resumable(deadline, move |db| {
            finish(db, &request.request, outcome, None)
        }).await?;
        return Ok(true);
    }

    let old_limit = if opening {
        day.opening_limit
    } else {
        day.tactic_limit
    };
    let used = charged(&tx, &day, &request.kind)?;
    if let Some(focus) = request.opening_focus.clone()
        && old_limit > used
    {
        tx.commit()?;
        return preparation.write_resumable(deadline, move |db| {
            let tx = db.transaction_with_behavior(Immediate)?;
            let now = Utc::now().timestamp();
            if now >= request.expires || day_at(now)? != request.day {
                return Ok(false);
            }
            if !super::focus::owns_request(&tx, &request.day, &focus)? {
                finish(&tx, &request.request, "unavailable", None)?;
            } else {
                let current =
                    super::day(&tx, &request.day)?.context("Missing current Study day")?;
                if current.opening_limit <= charged(&tx, &current, "opening")? {
                    return Ok(false);
                }
                finish(&tx, &request.request, "added", Some(0))?;
            }
            tx.commit()?;
            Ok(true)
        }).await;
    }
    let baseline = old_limit.max(used);
    let ceiling = baseline
        .checked_add(request.quantity as usize)
        .context("Introduction limit overflow")?;
    let mut proposed = day.clone();
    let (mut draft, overlay) = if opening {
        proposed.opening_limit = ceiling;
        let stopped = || preparation.stopped(deadline);
        if request.opening_focus.is_some() {
            let checkpoint = async || {
                quantum.checkpoint().await;
                stopped()
            };
            let input = capture_opening_rows(&tx, &proposed, &clock, &checkpoint).await?
                .compile_resumable(&checkpoint, stopped).await?;
            let draft = input
                .draft_resumable(clock.openings, &[], input.source(&proposed), &[], checkpoint).await
                .context(crate::daily_openings::OpeningProjectionExpired)?;
            (draft, None)
        } else {
            let extension = priority::extended_draft(&tx, &proposed, &clock, stopped, quantum).await?;
            (
                extension.draft,
                (clock.priority != 0).then_some((
                    extension.prefix,
                    extension.through,
                    extension.basis,
                    extension.updates,
                )),
            )
        }
    } else {
        proposed.tactic_limit = ceiling;
        (capture_tactic_draft(&tx, &proposed, clock.tactics, quantum).await?, None)
    };
    let added = draft.selected.len().saturating_sub(baseline - used);
    tx.commit()?;
    let mut prepared_overlay = None;
    if added != 0 {
        stage_new_resumable(preparation, &day, &mut draft, deadline, true).await?;
        if let Some((prefix, through, basis, updates)) = overlay {
            prepared_overlay = Some((
                priority::prepare_prefix(preparation, &day, draft.staged, &prefix, deadline, quantum).await?,
                through,
            ));
            // Keep the completion evidence durable before any of these cards
            // can be introduced, even when the next priority turn has not run.
            if !priority::save_updates(preparation, &basis, &updates, deadline).await? {
                return Ok(false);
            }
        }
    }

    let checked = preparation.write_resumable(deadline, move |db| {
        let tx = db.transaction_with_behavior(Immediate)?;
        let now = Utc::now().timestamp();
        if day_at(now)? != request.day || now >= request.expires {
            return Ok(false);
        }
        if !draft_current(&tx, &day, &draft)? {
            return Ok(false);
        }
        if request.opening_focus.is_some() {
            let current = super::day(&tx, &request.day)?.context("Missing current Study day")?;
            if current.opening_limit > charged(&tx, &current, "opening")? {
                finish(&tx, &request.request, "added", Some(0))?;
                tx.commit()?;
                return Ok(true);
            }
        }
        if added != 0 {
            if !publish_slots(&tx, &day, &draft)? {
                return Ok(false);
            }
            let change = baseline - old_limit + added;
            tx.execute(
                "UPDATE daily_day SET opening_extra=opening_extra+CASE WHEN ?2 THEN ?3 ELSE 0 END,
                 tactic_extra=tactic_extra+CASE WHEN ?2 THEN 0 ELSE ?3 END WHERE day=?1",
                (&day.key, opening, change),
            )?;
            if let Some(((inline, generation), through)) = &prepared_overlay {
                let basis = crate::opening_priority::Basis::current(&tx)?
                    .context("Missing opening priority basis")?;
                crate::opening_priority::publish_prefix(
                    &tx,
                    &basis,
                    inline,
                    *generation,
                    *through,
                )?;
            }
        }
        finish(&tx, &request.request, "added", Some(added))?;
        tx.commit()?;
        Ok(true)
    }).await?;
    Ok(checked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{catalog, chess, queue_store, review, study::Next};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unavailable_opening_add_new_does_not_block_tactic_add_new() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("add-new-fairness.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let day = day_at(now)?;
        let dataset = db::dataset(&db)?;
        db.execute("UPDATE new_opening_settings SET opening_limit=0,tactic_limit=0", [])?;
        catalog::save_opening(&db, &serde_json::from_value(json!({
            "name":"Unavailable route","color":"white","route":{"fen":"","moves":["e2e4"]}
        }))?, None)?;
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES('new-tactic','tactic','New tactic','white',?1,'new-tactic',json_array('e2e4'))",
            [chess::fen(&chess::position("")?)],
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        // The published route still exists but its reply exceeds the Catalog
        // intake envelope. Opening Add New retries without settling its receipt.
        db.execute(
            "UPDATE cards SET answers=json_array(?1) WHERE kind='opening'",
            ["x".repeat(catalog::MAX_PUBLISHED_ROUTE_BYTES + 1)],
        )?;
        let openings: Vec<_> = (1..=PENDING_LIMIT_PER_KIND)
            .map(|index| format!("{index:032x}"))
            .collect();
        let tactic = "78000000000000000000000000000001";
        let command = |request: &str, kind| {
            serde_json::from_value(json!({
                "request":request,"day":day,"dataset":dataset,"kind":kind,"quantity":1
            }))
        };
        for opening in &openings {
            assert!(matches!(submit(&mut db, command(opening, "opening")?, now)?, Reply::Pending));
        }
        let excess = "78000000000000000000000000000002";
        assert!(submit(&mut db, command(excess, "opening")?, now)
            .err().unwrap().is::<crate::writer::Unavailable>());
        assert!(matches!(status(&db, excess, &dataset)?, Reply::Missing));
        assert!(matches!(submit(&mut db, command(&openings[0], "opening")?, now)?, Reply::Pending));
        assert!(matches!(submit(&mut db, command(tactic, "tactic")?, now)?, Reply::Pending));
        let opening_request = |db: &Connection, request: &str| -> rusqlite::Result<String> {
            db.query_row(
                "SELECT json_array(day,kind,quantity,expires,opening_focus,outcome,added)
                 FROM study_add_new WHERE request=?1",
                [request],
                |row| row.get(0),
            )
        };
        let original_opening_requests = openings.iter()
            .map(|opening| opening_request(&db, opening))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let writer = Writer::start(db, None)?;
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let started = Instant::now();
        let worker = tokio::task::spawn_blocking({
            let path = path.clone();
            move || run(&path, writer, shutdown)
        });
        let observed = async {
            let read = Database::read(&path)?;
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    if matches!(status(&read, tactic, &dataset)?, Reply::Added { added: 1 }) {
                        return Ok::<_, anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.context("The unavailable opening request blocked the tactic allocation")??;
            let latency = started.elapsed();
            assert!(latency <= Duration::from_secs(1), "Tactic allocation took {latency:?}");
            eprintln!("Tactic allocation with an unavailable opening: {latency:?}");
            for (opening, original) in openings.iter().zip(&original_opening_requests) {
                ensure!(matches!(status(&read, opening, &dataset)?, Reply::Pending));
                ensure!(&opening_request(&read, opening)? == original);
            }
            let allowance: (i64, i64) = read.query_row(
                "SELECT opening_extra,tactic_extra FROM daily_day WHERE day=?1",
                [&day],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            ensure!(allowance == (0, 1));
            Ok::<_, anyhow::Error>(())
        }.await;
        stop.send_replace(true);
        worker.await??;
        observed
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn focused_slot_request_stays_fulfilled_at_zero_after_next_uses_the_slot() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("focused-addition.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        let dataset = db::dataset(&db)?;
        db.execute("UPDATE new_opening_settings SET opening_limit=1", [])?;
        let repertoire = catalog::save_opening(
            &db,
            &serde_json::from_value(json!({
                "name":"Italian","color":"white",
                "route":{"fen":"","moves":["e2e4", "e7e5", "g1f3"]}
            }))?,
            None,
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        let focus = "00000000000000000000000000000100";
        super::super::focus::apply(
            &mut db,
            serde_json::from_value(json!({
                "action":"start","dataset":dataset,"request":focus,"day":key,"expected":0,
                "repertoire":repertoire,"color":"white"
            }))?,
            now,
        )?;
        prepare_test_day(&mut db, now)?;

        let request = "00000000000000000000000000000200";
        let command = json!({
            "dataset":dataset,"day":key,"request":request,"kind":"opening",
            "quantity":1,"opening_focus":focus
        });
        assert_eq!(charged(&db, &day(&db, &key)?.unwrap(), "opening")?, 0);
        let submitted = submit(&mut db, serde_json::from_value(command.clone())?, now)?;
        let offer = review::next(
            &mut db,
            Next {
                after: None,
                dataset: Some(dataset.clone()),
            },
        )?
        .context("The prepared opening slot must be usable")?;
        let view = serde_json::to_value(offer)?;
        assert_eq!(view["opening"]["guide"], "e2e4");
        let accepted = review::opening_command(
            &mut db,
            serde_json::from_value(json!({
                "dataset":view["dataset"],"run":view["opening"]["run"],
                "revision":view["opening"]["revision"],"action":{"kind":"play","movement":"e2e4"}
            }))?,
        )?;
        assert_eq!(accepted["view"]["opening"]["feedback"]["rating"], "Good");
        assert_eq!(charged(&db, &day(&db, &key)?.unwrap(), "opening")?, 1);

        let writer = Writer::start(db, None)?;
        let mut pass = None;
        let processed = tokio::task::block_in_place(|| {
            super::super::turn(&path, &writer, now, Lane::AddNew, &mut pass)
        })?;
        writer.close();

        let mut reopened = Database::init(&path)?;
        assert_eq!(
            day(&reopened, &key)?.unwrap().opening_limit,
            1,
            "the stale request cannot add a slot after Next spends the existing one"
        );
        assert!(
            !processed,
            "a settled receipt never enters worker admission"
        );
        assert!(matches!(submitted, Reply::Added { added: 0 }));
        assert!(matches!(
            status(&reopened, request, &dataset)?,
            Reply::Added { added: 0 }
        ));
        let next_day = now + 86_400;
        assert!(matches!(
            submit(&mut reopened, serde_json::from_value(command)?, next_day)?,
            Reply::Added { added: 0 }
        ));
        Ok(())
    }
}
