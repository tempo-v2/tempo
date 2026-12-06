//! Explicit, day-scoped quota additions. The daily worker plans the request and
//! publishes the additional allowance, the ordinary lane, and its receipt together.
use super::*;
use serde::{Deserialize, Serialize};

const PENDING_LIMIT: usize = 8;
const REQUEST_LIFETIME: i64 = 60;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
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

pub fn submit(db: &mut Connection, command: Command, now: i64) -> Result<Reply> {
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
        let pending: usize = tx.query_row(
            "SELECT count(*) FROM (SELECT 1 FROM study_add_new WHERE day=?1 AND outcome IS NULL LIMIT ?2)",
            (&command.day, PENDING_LIMIT), |row| row.get(0),
        )?;
        ensure!(pending < PENDING_LIMIT, crate::writer::Unavailable);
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

pub(super) fn turn(db: &Connection, preparation: Preparation<'_>, now: i64) -> Result<bool> {
    let deadline = Instant::now() + READ_BUDGET;
    let tx = db.unchecked_transaction()?;
    let Some(request) = tx
        .query_row(
            "SELECT request,day,kind,quantity,expires,opening_focus FROM study_add_new
         WHERE outcome IS NULL ORDER BY day,expires,rowid LIMIT 1",
            [],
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
    let today = day_at(now)?;
    if request.day != today || request.expires <= now {
        let outcome = if request.day != today {
            "expired"
        } else {
            "unavailable"
        };
        tx.commit()?;
        preparation.write(deadline, move |db| {
            finish(db, &request.request, outcome, None)
        })?;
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
        preparation.write(deadline, move |db| {
            finish(db, &request.request, "unavailable", None)
        })?;
        return Ok(true);
    }
    let opening = request.kind == "opening";
    if day.intake_held || opening && day.opening_paused {
        tx.commit()?;
        let outcome = if day.intake_held {
            "unavailable"
        } else {
            "paused"
        };
        preparation.write(deadline, move |db| {
            finish(db, &request.request, outcome, None)
        })?;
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
        return preparation.write(deadline, move |db| {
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
        });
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
            let input = super::opening_rows(&tx, &proposed, &clock)?.compile(stopped)?;
            let draft = input
                .draft_until(clock.openings, &[], input.source(&proposed), &[], stopped)
                .context(crate::daily_openings::OpeningProjectionExpired)?;
            (draft, None)
        } else {
            let extension = priority::extended_draft(&tx, &proposed, &clock, stopped)?;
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
        (tactic_draft(&tx, &proposed, clock.tactics)?, None)
    };
    let added = draft.selected.len().saturating_sub(baseline - used);
    tx.commit()?;
    let mut prepared_overlay = None;
    if added != 0 {
        stage_new(preparation, &day, &mut draft, deadline)?;
        if let Some((prefix, through, basis, updates)) = overlay {
            prepared_overlay = Some((
                priority::prepare_prefix(preparation, &day, draft.staged, &prefix, deadline)?,
                through,
            ));
            // Keep the completion evidence durable before any of these cards
            // can be introduced, even when the next priority turn has not run.
            if !priority::save_updates(preparation, &basis, &updates, deadline)? {
                return Ok(false);
            }
        }
    }

    let checked = preparation.write(deadline, move |db| {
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
    })?;
    Ok(checked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{catalog, queue_store, review, study::Next};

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
