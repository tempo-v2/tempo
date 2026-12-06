use crate::{
    daily_store::{self, Preparing, opening_pass},
    queue::{self, NewOpeningOrder, NewOpeningSettings, UpdateNewOpeningSettings},
    study_summary::SummaryBucket,
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

pub(crate) use daily_store::{MaintenanceOrder, order::ReadyGeneration};

pub fn new_opening_settings(db: &Connection) -> Result<NewOpeningSettings> {
    let (paused, ordering, opening_limit, tactic_limit): (bool, String, u8, u8) = db.query_row(
        "SELECT paused,ordering,opening_limit,tactic_limit FROM new_opening_settings WHERE singleton=1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    let ordering = match ordering.as_str() {
        "maia" => NewOpeningOrder::Maia,
        "standard" => NewOpeningOrder::Standard,
        _ => anyhow::bail!("Unknown new opening order"),
    };
    Ok(NewOpeningSettings {
        paused,
        ordering,
        opening_limit,
        tactic_limit,
    })
}

pub fn save_new_opening_settings(
    db: &Connection,
    update: UpdateNewOpeningSettings,
) -> Result<NewOpeningSettings> {
    let saved = new_opening_settings(db)?;
    let preferences = NewOpeningSettings {
        paused: update.paused,
        ordering: update.ordering,
        opening_limit: update.opening_limit.unwrap_or(saved.opening_limit),
        tactic_limit: update.tactic_limit.unwrap_or(saved.tactic_limit),
    };
    anyhow::ensure!(
        preferences.opening_limit <= queue::MAX_DAILY_NEW
            && preferences.tactic_limit <= queue::MAX_DAILY_NEW,
        "Daily new card limits must be between 0 and {}.",
        queue::MAX_DAILY_NEW
    );
    db.execute(
        "UPDATE new_opening_settings SET paused=?1,ordering=?2,opening_limit=?3,tactic_limit=?4 WHERE singleton=1",
        params![preferences.paused, preferences.ordering.as_str(), preferences.opening_limit, preferences.tactic_limit],
    )?;
    Ok(preferences)
}

/// A Queue-owned lease. Selection provenance never crosses this boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selected {
    pub work: i64,
    pub card: String,
    pub kind: String,
    pub opening_pass: Option<OpeningRoute>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpeningRoute {
    pub line: String,
    pub version: String,
    pub route: crate::chess::Route,
    pub targets: Vec<(usize, String)>,
}

impl From<opening_pass::Pass> for OpeningRoute {
    fn from(pass: opening_pass::Pass) -> Self {
        Self {
            line: pass.line,
            version: pass.version,
            route: pass.route,
            targets: pass.members.into_iter().map(|m| (m.ply, m.card)).collect(),
        }
    }
}

#[derive(Debug, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RepeatOutcome {
    None,
    Deferred { obligation: i64, draw: u8 },
    AlreadyPending { obligation: i64 },
}

pub fn can_repeat(db: &Connection, card: &str) -> Result<bool> {
    crate::catalog::study_available(db, card)
}

/// Save only this failed target. In particular, accepting Again never draws,
/// charges, or reserves other targets to fill a speculative repeat deck.
/// The saved draw counts subsequent real target selections, not context moves.
pub fn admit_repeat(db: &Connection, card: &str, attempt: i64, now: i64) -> Result<RepeatOutcome> {
    if !can_repeat(db, card)?
        || db.query_row(
            "SELECT EXISTS(SELECT 1 FROM study_card_holds WHERE card=?1 AND until_day IS NULL)",
            [card],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Ok(RepeatOutcome::None);
    }
    if let Some(obligation) = db
        .query_row(
            "SELECT obligation FROM queue_pending WHERE card_id=?1 AND obligation IS NOT NULL",
            [card],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
    {
        // Coalesce to the saved Queue obligation and draw. Individual accepted
        // assessments keep their own immutable identities in their receipts.
        return Ok(RepeatOutcome::AlreadyPending { obligation });
    }
    let draw = queue::draw_repeat_offset();
    save_repeat(db, card, Some(attempt), now, draw)?;
    Ok(RepeatOutcome::Deferred {
        obligation: attempt,
        draw,
    })
}

fn save_repeat(
    db: &Connection,
    card: &str,
    attempt: Option<i64>,
    now: i64,
    draw: u8,
) -> Result<()> {
    seed_card(db, card, true)?;
    db.execute(
        "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at,obligation)
         SELECT p.card_id,p.kind,p.availability_version,s.selected+?4,?3,?2
         FROM prepared_queue p CROSS JOIN queue_state s WHERE p.card_id=?1 AND p.active=1
         ON CONFLICT(card_id) DO UPDATE SET availability=excluded.availability,
             available_after=excluded.available_after,accepted_at=excluded.accepted_at,
             obligation=excluded.obligation",
        params![card, attempt, now, draw],
    )?;
    Ok(())
}

pub fn admit_opening_repeat(
    db: &Connection,
    card: &str,
    attempt: i64,
    work: i64,
    now: i64,
) -> Result<RepeatOutcome> {
    let outcome = admit_repeat(db, card, attempt, now)?;
    if matches!(outcome, RepeatOutcome::Deferred { .. }) {
        carry_opening_focus(db, card, work)?;
    }
    Ok(outcome)
}

/// Copy focus only from the addressed live opening lease in the same epoch.
fn carry_opening_focus(db: &Connection, card: &str, work: i64) -> Result<()> {
    let focus: Option<String> = db
        .query_row(
            "SELECT q.opening_focus FROM queue_issued q
         CROSS JOIN queue_pending p ON p.card_id=q.card_id AND p.availability=q.availability
         WHERE q.work=?1 AND q.card_id=?2 AND q.kind='opening' AND q.opening_focus IS NOT NULL",
            (work, card),
            |row| row.get(0),
        )
        .optional()?;
    if let Some(focus) = focus {
        db.execute(
            "UPDATE queue_pending SET opening_focus=?2 WHERE card_id=?1",
            (card, focus),
        )?;
    }
    Ok(())
}

/// Whether a version already has addressed work. This does not tell the
/// authoring command whether the player missed it. Learning owns that fact.
pub fn has_opening_work(db: &Connection, card: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM prepared_queue p
           WHERE p.card_id=?1 AND p.kind='opening' AND p.active=1
             AND EXISTS(SELECT 1 FROM active_cards WHERE id=p.card_id) AND (
             EXISTS(SELECT 1 FROM queue_pending q WHERE q.card_id=p.card_id AND q.availability=p.availability_version)
             OR EXISTS(SELECT 1 FROM queue_issued q WHERE q.card_id=p.card_id AND q.availability=p.availability_version)))",
        [card],
        |row| row.get(0),
    )?)
}

/// Reserve the newly authored version. A correction is an ungraded work item
/// with the edit receipt as its authority, never an Again on the new answer.
pub fn requeue_corrected_opening(
    db: &Connection,
    card: &str,
    missed: bool,
    now: i64,
) -> Result<()> {
    anyhow::ensure!(
        can_repeat(db, card)?,
        "Corrected opening is unavailable for Study"
    );
    let offset = if missed {
        queue::draw_repeat_offset()
    } else {
        0
    };
    save_repeat(db, card, None, now, offset)
}

/// Apply one eligibility change; order and lane publication recheck their basis.
pub(crate) fn hold_card(
    db: &Connection,
    card: &str,
    kind: &str,
    until: Option<&str>,
) -> Result<()> {
    let changed = db.execute(
        "INSERT INTO study_card_holds VALUES (?1,?2)
         ON CONFLICT(card) DO UPDATE SET until_day=excluded.until_day
         WHERE study_card_holds.until_day IS NOT NULL
           AND (excluded.until_day IS NULL OR excluded.until_day>study_card_holds.until_day)",
        (card, until),
    )?;
    if changed != 0 {
        if kind == "opening" {
            db.execute(
                "UPDATE daily_clock SET coverage=coverage+1,openings=openings+1 WHERE singleton=1",
                [],
            )?;
        } else {
            let (personal, unscheduled): (bool, bool) = db
                .query_row(
                    "SELECT tactic_source IS NOT NULL,due_at IS NULL FROM prepared_queue WHERE card_id=?1",
                    [card],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?
                .unwrap_or_default();
            db.execute(
                "UPDATE daily_clock SET coverage=coverage+?1,tactics=tactics+?2,
                 personal_tactics=personal_tactics+?3 WHERE singleton=1",
                (!(personal && unscheduled), !personal, personal),
            )?;
        }
    }
    Ok(())
}

fn current(db: &Connection) -> Result<Option<Selected>> {
    let mut selected = db.query_row(
        "SELECT q.work,q.card_id,q.kind FROM queue_issued q CROSS JOIN prepared_queue p ON p.card_id=q.card_id
         WHERE p.active=1 AND p.availability_version=q.availability LIMIT 1", [],
        |r| Ok(Selected { work: r.get(0)?, card: r.get(1)?, kind: r.get(2)?, opening_pass: None }),
    ).optional()?;
    if let Some(work) = &mut selected
        && work.kind == "opening"
    {
        if !opening_current(db, &work.card)? {
            return Ok(None);
        }
        let plan = db
            .query_row(
                "SELECT plan FROM queue_opening_pass WHERE singleton=1 AND work=?1 AND cursor=1",
                [work.work],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        work.opening_pass = plan
            .as_deref()
            .map(serde_json::from_str::<opening_pass::Pass>)
            .transpose()?
            .map(Into::into);
    }
    Ok(selected)
}

fn opening_current(db: &Connection, card: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM current_opening_catalog_reply WHERE card=?1)",
        [card],
        |row| row.get(0),
    )?)
}

fn issue(
    db: &Connection,
    entry: &daily_store::order::Entry,
    now: i64,
    focus: Option<&str>,
) -> Result<Selected> {
    let card = &entry.card;
    let kind = &entry.kind;
    anyhow::ensure!(kind != "opening" || opening_current(db, card)?, Preparing);
    let params: [&dyn rusqlite::ToSql; 8] = [
        card,
        &now,
        &entry.availability,
        &entry.schedule,
        &entry.pending_after,
        &entry.pending_accepted_at,
        &entry.obligation,
        kind,
    ];
    let (column, value, focus_guard) = if kind == "opening" {
        (
            ",opening_focus",
            ",coalesce(q.opening_focus,?9)",
            " AND (?9 IS NULL OR q.card_id IS NULL OR q.opening_focus=?9)",
        )
    } else {
        ("", "", "")
    };
    let query = format!(
        "INSERT INTO queue_issued(card_id,kind,availability,schedule,issued_at,obligation{column})
         SELECT p.card_id,p.kind,p.availability_version,p.schedule_version,?2,q.obligation{value}
         FROM prepared_queue p LEFT JOIN queue_pending q ON q.card_id=p.card_id
         WHERE p.card_id=?1 AND p.active=1 AND p.availability_version=?3 AND p.schedule_version=?4
           AND p.kind=?8 AND q.available_after IS ?5 AND q.accepted_at IS ?6 AND q.obligation IS ?7{focus_guard}
         RETURNING work"
    );
    let focus_param: &dyn rusqlite::ToSql = &focus;
    let params = params
        .into_iter()
        .chain((kind == "opening").then_some(focus_param));
    let work = db
        .query_row(&query, rusqlite::params_from_iter(params), |r| r.get(0))
        .optional()?
        .ok_or(Preparing)?;
    db.execute("DELETE FROM queue_pending WHERE card_id=?1", [card])?;
    if entry.affects_kind_order {
        db.execute(
            "UPDATE queue_state SET selected=selected+1,last_kind=?1 WHERE singleton=1",
            [kind],
        )?;
    } else {
        db.execute(
            "UPDATE queue_state SET selected=selected+1 WHERE singleton=1",
            [],
        )?;
    }
    Ok(Selected {
        work,
        card: card.to_owned(),
        kind: kind.to_owned(),
        opening_pass: None,
    })
}

/// Queue rejected a published head and recorded a rebuild marker. The caller
/// must commit the marker while returning Preparing to Study.
#[derive(Debug)]
pub(crate) struct RejectedPublishedHead;

impl std::fmt::Display for RejectedPublishedHead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Rejected published Study queue head")
    }
}
impl std::error::Error for RejectedPublishedHead {}

/// Select one actual target and acquire its lease atomically. Every source uses
/// this same return type and consumer path: fresh work, released work, or retry.
/// A stale daily plan is Preparing, never an invitation to query Study state.
pub fn select(db: &Connection, now: i64) -> Result<Option<Selected>> {
    db.execute_batch("SAVEPOINT queue_select")?;
    let mut rejected_head = None;
    let selected = (|| {
        if let Some(current) = current(db)? {
            return Ok(Some(current));
        }
        // A withdrawn/replaced target cannot strand the single Queue lease.
        // This is addressed Queue/content validation, never a Study-state check.
        db.execute("DELETE FROM queue_issued", [])?;
        anyhow::ensure!(prepared(db)?, Preparing);
        let key = daily_store::day_at(now)?;
        let Some(entry) = daily_store::order::head(db, &key)? else {
            return Ok(None);
        };
        if let Some(data) = &entry.opening_pass {
            let pass: opening_pass::Pass = serde_json::from_str(data)?;
            let selected = match pass.members.first() {
                Some(first) => issue_pass_member(
                    db,
                    &key,
                    first,
                    now,
                    pass.exhausted_focus_repeat && pass.members.len() == 1,
                    pass.focus.as_deref(),
                )?,
                None => None,
            };
            let Some(mut selected) = selected else {
                rejected_head = Some(entry);
                return Err(Preparing.into());
            };
            db.execute(
                "INSERT INTO queue_opening_pass VALUES(1,?1,?2,?3,1)
                 ON CONFLICT(singleton) DO UPDATE SET day=excluded.day,work=excluded.work,
                   plan=excluded.plan,cursor=excluded.cursor",
                (&key, selected.work, data),
            )?;
            // A pass changes which slot is consumed now. Its successors must
            // be rebuilt from the actual counters rather than patched by rank.
            if let Some(balance) = pass.balances.first().copied().flatten() {
                db.execute(
                    "UPDATE daily_day SET mix_balance=?2 WHERE day=?1",
                    (&key, balance),
                )?;
            }
            selected.opening_pass = Some(pass.into());
            return Ok(Some(selected));
        }
        daily_store::commit_slot(db, &entry.card, now)?;
        let selected = issue(db, &entry, now, None)?;
        daily_store::order::advance(db, &key, &entry)?;
        Ok(Some(selected))
    })();
    match selected {
        Ok(selected) => {
            db.execute_batch("RELEASE queue_select")?;
            Ok(selected)
        }
        Err(error) => {
            db.execute_batch("ROLLBACK TO queue_select; RELEASE queue_select")?;
            if let Some(entry) = rejected_head {
                daily_store::order::invalidate_head(db, &entry)?;
                return Err(RejectedPublishedHead.into());
            }
            Err(error)
        }
    }
}

/// An explicit Tactics request. Ordinary Next still consumes the daily order.
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TacticSource {
    Captured,
    Games,
}

impl TacticSource {
    fn key(self) -> &'static str {
        match self {
            Self::Captured => "captured",
            Self::Games => "games",
        }
    }
}

// Probe each day by equality so an old archive or future review backlog
// cannot extend the interactive source selection.
const GAME_PUZZLE_DAYS: &str = "WITH RECURSIVE days(day) AS (
    VALUES(?1) UNION ALL SELECT date(day,'+1 day') FROM days WHERE day<?2
)";

// This command uses the current, transactionally maintained Queue projection.
// It has no access to catalog payloads, Games state or the daily lane policy.
pub(crate) fn select_tactic(
    db: &Connection,
    now: i64,
    source: TacticSource,
) -> Result<Option<Selected>> {
    if let Some(current) = current(db)? {
        return Ok(Some(current));
    }
    anyhow::ensure!(prepared(db)?, Preparing);
    let day = daily_store::day_at(now)?;
    let game_start = daily_store::game_puzzle_start(&day)?;
    let expired: bool = match source {
        TacticSource::Captured => db.query_row(
            "SELECT EXISTS(SELECT 1 FROM prepared_queue INDEXED BY prepared_tactic_source_expiry
              WHERE tactic_source=?1 AND tactic_hold_until<=?2)",
            (source.key(), &day),
            |row| row.get(0),
        )?,
        TacticSource::Games => db.query_row(
            &format!("{GAME_PUZZLE_DAYS}
                SELECT EXISTS(SELECT 1 FROM days d WHERE EXISTS(
                  SELECT 1 FROM prepared_queue INDEXED BY prepared_game_hold_expiry
                  WHERE tactic_source='games' AND game_played_day=d.day AND tactic_hold_until<=?2))"),
            (&game_start, &day),
            |row| row.get(0),
        )?,
    };
    anyhow::ensure!(!expired, Preparing);
    for (operator, due) in [("<=", Some(now)), ("IS", None)] {
        let entry_from_row = |row: &rusqlite::Row<'_>| {
            Ok(daily_store::order::Entry {
                card: row.get(0)?,
                kind: "tactic".to_owned(),
                availability: row.get(1)?,
                schedule: row.get(2)?,
                affects_kind_order: due.is_some(),
                balance: None,
                pending_after: None,
                pending_accepted_at: None,
                obligation: None,
                generation: 0,
                ordinal: 0,
                opening_pass: None,
                mix_before: None,
            })
        };
        let candidate = match source {
            TacticSource::Captured => db.prepare_cached(&format!(
                "SELECT card_id,availability_version,schedule_version
                 FROM prepared_queue INDEXED BY prepared_tactic_backlog
                 WHERE tactic_source=?1 AND active=1 AND reserved=0 AND tactic_hold_until IS NULL
                   AND due_at {operator} ?2
                 ORDER BY due_at,card_id LIMIT 1",
            ))?.query_row((source.key(), due), entry_from_row).optional()?,
            TacticSource::Games => db.prepare_cached(&format!(
                "{GAME_PUZZLE_DAYS}
                 SELECT p.card_id,p.availability_version,p.schedule_version
                 FROM days d CROSS JOIN prepared_queue p ON p.card_id=(
                   SELECT card_id FROM prepared_queue INDEXED BY prepared_game_backlog
                   WHERE tactic_source='games' AND active=1 AND reserved=0 AND tactic_hold_until IS NULL
                     AND game_played_day=d.day AND due_at {operator} ?3
                   ORDER BY due_at,card_id LIMIT 1)
                 ORDER BY p.due_at,p.card_id LIMIT 1",
            ))?.query_row((&game_start, &day, due), entry_from_row).optional()?,
        };
        let Some(entry) = candidate else { continue };
        db.execute("DELETE FROM queue_issued", [])?;
        daily_store::commit_slot(db, &entry.card, now)?;
        let selected = issue(db, &entry, now, None)?;
        // This did not consume the daily head. Its simulated successors must
        // be rebuilt against the changed slot and real selection counter.
        db.execute(
            "UPDATE study_order_state SET revision=revision+1
             WHERE singleton=1 AND (basis=revision OR captured_revision=revision)",
            [],
        )?;
        return Ok(Some(selected));
    }
    Ok(None)
}

pub(crate) fn tactic_holds_need_release(db: &Connection, day: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM prepared_queue
         INDEXED BY prepared_tactic_backlog_expiry WHERE tactic_hold_until<=?1)",
        [day],
        |row| row.get(0),
    )?)
}

/// The day worker refreshes only the Queue projection, in bounded writes.
pub(crate) fn release_tactic_holds(db: &Connection, day: &str) -> Result<()> {
    let released = db.execute(
        "UPDATE prepared_queue SET tactic_hold_until=NULL WHERE card_id IN (
            SELECT card_id FROM prepared_queue INDEXED BY prepared_tactic_backlog_expiry
            WHERE tactic_hold_until<=?1 ORDER BY tactic_hold_until,card_id LIMIT 32
        )",
        [day],
    )?;
    if released != 0 {
        db.execute(
            "UPDATE daily_clock SET personal_tactics=personal_tactics+1 WHERE singleton=1",
            [],
        )?;
    }
    Ok(())
}

fn issue_pass_member(
    db: &Connection,
    day: &str,
    member: &opening_pass::Member,
    now: i64,
    exhausted_focus_repeat: bool,
    focus: Option<&str>,
) -> Result<Option<Selected>> {
    if let Some(after) = member.pending_after.filter(|_| !exhausted_focus_repeat) {
        let selected: i64 = db.query_row(
            "SELECT selected FROM queue_state WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        if selected < after {
            return Ok(None);
        }
    }
    if !opening_pass::member_current(db, day, member, focus)? || !opening_current(db, &member.card)?
    {
        return Ok(None);
    }
    let entry = daily_store::order::Entry {
        card: member.card.clone(),
        kind: "opening".to_owned(),
        availability: member.availability,
        schedule: member.schedule,
        affects_kind_order: true,
        balance: None,
        pending_after: member.pending_after,
        pending_accepted_at: member.pending_accepted_at,
        obligation: member.obligation,
        generation: 0,
        ordinal: 0,
        opening_pass: None,
        mix_before: None,
    };
    daily_store::commit_slot(db, &member.card, now)?;
    let selected = issue(db, &entry, now, focus)?;
    db.execute(
        "UPDATE study_order_state SET basis=NULL WHERE singleton=1",
        [],
    )?;
    Ok(Some(selected))
}

pub(crate) fn advance_opening_pass(db: &Connection, card: &str, now: i64) -> Result<Option<i64>> {
    let day = daily_store::day_at(now)?;
    let Some((plan, cursor)) = db
        .query_row(
            "SELECT plan,cursor FROM queue_opening_pass WHERE singleton=1 AND day=?1",
            [&day],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, usize>(1)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let plan: opening_pass::Pass = serde_json::from_str(&plan)?;
    let Some(member) = plan
        .members
        .get(cursor)
        .filter(|member| member.card == card)
    else {
        return Ok(None);
    };
    let Some(selected) = issue_pass_member(db, &day, member, now, false, plan.focus.as_deref())?
    else {
        return Ok(None);
    };
    if let Some(balance) = plan.balances.get(cursor).copied().flatten() {
        db.execute(
            "UPDATE daily_day SET mix_balance=?2 WHERE day=?1",
            (&day, balance),
        )?;
    }
    db.execute(
        "UPDATE queue_opening_pass SET cursor=cursor+1,work=?1 WHERE singleton=1",
        [selected.work],
    )?;
    Ok(Some(selected.work))
}

/// Release exactly the addressed lease. An interrupted exercise is pending
/// Queue work again, so its next presentation is identical to every other source.
/// An unfinished target waits for one other actual selection when available.
/// Completion cannot clear a newer retry obligation saved during assessment.
pub fn finish(db: &Connection, work: i64, completed: bool, now: i64) -> Result<()> {
    db.execute_batch("SAVEPOINT queue_finish")?;
    let result = (|| {
        let lease: Option<(String, String)> = if completed {
            None
        } else {
            db.query_row(
                "SELECT kind,card_id FROM queue_issued WHERE work=?1",
                [work],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
        };
        if let Some((kind, card)) = lease
            && (kind != "opening" || opening_current(db, &card)?)
        {
            let inserted = db.execute(
                "INSERT OR IGNORE INTO queue_pending(card_id,kind,availability,available_after,accepted_at,obligation)
                 SELECT q.card_id,q.kind,q.availability,(SELECT selected+1 FROM queue_state WHERE singleton=1),
                    ?2,q.obligation FROM queue_issued q
                 CROSS JOIN prepared_queue p ON p.card_id=q.card_id
                 WHERE q.work=?1 AND p.active=1 AND p.availability_version=q.availability",
                params![work, now],
            )?;
            if inserted != 0 && kind == "opening" {
                carry_opening_focus(db, &card, work)?;
            }
        }
        db.execute("DELETE FROM queue_issued WHERE work=?1", [work])?;
        Ok(())
    })();
    match result {
        Ok(()) => {
            db.execute_batch("RELEASE queue_finish")?;
            Ok(())
        }
        Err(error) => {
            db.execute_batch("ROLLBACK TO queue_finish; RELEASE queue_finish")?;
            Err(error)
        }
    }
}

/// Classify the addressed issued contribution to the summary using the same
/// schedule and personal-puzzle facts as daily_store::counts.
pub(crate) fn summary_bucket(db: &Connection, work: i64) -> Result<Option<SummaryBucket>> {
    Ok(db
        .query_row(
            "SELECT p.due_at IS NOT NULL,p.tactic_source IS NOT NULL
         FROM queue_issued q CROSS JOIN prepared_queue p ON p.card_id=q.card_id
         WHERE q.work=?1 AND p.availability_version=q.availability",
            [work],
            |row| match (row.get::<_, bool>(0)?, row.get::<_, bool>(1)?) {
                (true, _) => Ok(SummaryBucket::Reviews),
                (false, true) => Ok(SummaryBucket::Immediate),
                (false, false) => Ok(SummaryBucket::New),
            },
        )
        .optional()?)
}

pub fn counts(db: &Connection, now: i64) -> Result<Option<serde_json::Value>> {
    daily_store::counts(db, now)
}

/// Maximum Queue row effects of cancelling one addressed target, capped by
/// the caller's remaining transaction budget.
pub fn cancellation_write_cost(db: &Connection, card: &str, budget: usize) -> Result<usize> {
    let mut repeats = db.prepare_cached(
        "SELECT count(*) FROM (SELECT 1 FROM queue_pending WHERE card_id=?1 UNION ALL SELECT 1 FROM queue_issued WHERE card_id=?1 LIMIT ?2)",
    )?;
    // Include the delete and up to two projection effects per reservation.
    Ok(3 * repeats.query_row(params![card, budget / 3 + 1], |row| row.get::<_, usize>(0))?)
}

pub(crate) fn cancel_changes_order(db: &Connection, card: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM queue_pending WHERE card_id=?1)",
        [card],
        |row| row.get(0),
    )?)
}

/// Withdraw a target's Queue-owned work when its authoritative content is
/// removed or reset. Attempt/controller invalidation belongs to its own owner.
pub fn cancel(db: &Connection, card: &str) -> Result<()> {
    db.execute("DELETE FROM queue_pending WHERE card_id=?1", [card])?;
    db.execute("DELETE FROM queue_issued WHERE card_id=?1", [card])?;
    Ok(())
}

/// Reclaim the Queue projection for an authoritatively withdrawn opening.
pub(crate) fn reclaim_opening_projection(db: &Connection, card: &str) -> Result<()> {
    cancel(db, card)?;
    // Publication already invalidated the prepared order. Remove its leftover
    // candidate without issuing a new catalog change for each retired reply.
    db.execute(
        "DELETE FROM prepared_queue WHERE card_id=?1 AND kind='opening'",
        [card],
    )?;
    Ok(())
}

/// Make the exact supplied published version available under a fresh lease epoch.
pub(crate) fn activate_opening(db: &Connection, card: &str) -> Result<()> {
    anyhow::ensure!(can_repeat(db, card)?, Preparing);
    let existing = db
        .query_row(
            "SELECT active FROM prepared_queue WHERE card_id=?1 AND kind='opening'",
            [card],
            |row| row.get::<_, bool>(0),
        )
        .optional()?;
    match existing {
        None => seed_card(db, card, true)?,
        Some(false) => {
            db.execute(
                "UPDATE prepared_queue SET active=1 WHERE card_id=?1",
                [card],
            )?;
        }
        Some(true) => {
            let version: i64 = db.query_row(
                "UPDATE daily_clock SET sequence=sequence+1 RETURNING sequence",
                [],
                |row| row.get(0),
            )?;
            db.execute(
                "UPDATE prepared_queue SET availability_version=?2 WHERE card_id=?1",
                (card, version),
            )?;
        }
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RepairWork {
    pending: Option<PendingRepairWork>,
    issued: Option<IssuedRepairWork>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct PendingRepairWork {
    availability: i64,
    available_after: i64,
    accepted_at: i64,
    obligation: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct IssuedRepairWork {
    work: i64,
    availability: i64,
    schedule: i64,
    issued_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    obligation: Option<i64>,
}

pub(crate) fn repair_work(db: &Connection, card: &str) -> Result<RepairWork> {
    let pending = db.query_row(
        "SELECT availability,available_after,accepted_at,obligation FROM queue_pending WHERE card_id=?1",
        [card],
        |r| Ok(PendingRepairWork { availability: r.get(0)?, available_after: r.get(1)?, accepted_at: r.get(2)?, obligation: r.get(3)? }),
    ).optional()?;
    // Older dry-run source schemas predate the issued retry identity.
    let issued_sql = if crate::db::Database::version(db)? >= 45 {
        "SELECT work,availability,schedule,issued_at,obligation FROM queue_issued WHERE card_id=?1"
    } else {
        "SELECT work,availability,schedule,issued_at,NULL FROM queue_issued WHERE card_id=?1"
    };
    let issued = db
        .query_row(issued_sql, [card], |r| {
            Ok(IssuedRepairWork {
                work: r.get(0)?,
                availability: r.get(1)?,
                schedule: r.get(2)?,
                issued_at: r.get(3)?,
                obligation: r.get(4)?,
            })
        })
        .optional()?;
    Ok(RepairWork { pending, issued })
}

/// Every seeded row and its cursor are committed together. Ordinary writes maintain
/// already-seeded entries in their own transactions, including inserts behind the cursor.
#[cfg(test)]
pub fn seed_batch(db: &mut Connection) -> Result<bool> {
    seed_claimed(db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?)
}

pub fn seed_batch_until(
    db: &mut Connection,
    stop: &tokio::sync::watch::Receiver<bool>,
) -> Result<bool> {
    use rusqlite::{ErrorCode, Transaction, TransactionBehavior::Immediate};
    use std::time::Duration;

    // Fence the actual BEGIN, not just the writer proposal. A competing SQLite
    // writer can make BEGIN busy even after this proposal leaves the mailbox.
    // Keep the shutdown read guard only across a nonblocking lock attempt.
    let stopping = stop.borrow();
    ensure!(!*stopping, crate::writer::Unavailable);
    let busy_ms = db.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
    db.busy_timeout(Duration::ZERO)?;
    let claim = Transaction::new_unchecked(db, Immediate);
    drop(stopping);
    db.busy_timeout(Duration::from_millis(busy_ms))?;

    match claim {
        Ok(tx) => seed_claimed(tx),
        Err(error) if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) => {
            Err(crate::writer::Unavailable.into())
        }
        Err(error) => Err(error.into()),
    }
}

fn seed_claimed(tx: rusqlite::Transaction<'_>) -> Result<bool> {
    let (ready, cursor): (bool, String) = tx.query_row(
        "SELECT ready,cursor FROM prepared_queue_state WHERE singleton=1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if ready {
        return Ok(true);
    }
    // The projection insert and its two version updates use three changes per card.
    const SEED_LIMIT: usize = 42;
    let ids = {
        let mut query = tx.prepare("SELECT id FROM cards WHERE id>?1 ORDER BY id LIMIT ?2")?;
        query
            .query_map((cursor, SEED_LIMIT), |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in &ids {
        seed_card(&tx, id, crate::catalog::study_available(&tx, id)?)?;
    }
    let complete = ids.len() < SEED_LIMIT;
    tx.execute(
        "UPDATE prepared_queue_state SET ready=?1,cursor=coalesce(?2,cursor) WHERE singleton=1",
        params![complete, ids.last()],
    )?;
    tx.commit()?;
    Ok(complete)
}

/// Materialize one addressed card so accepted retries do not depend on the
/// background seed having reached it. No other card or daily allowance is read.
fn seed_card(db: &Connection, card: &str, active: bool) -> Result<()> {
    let kind = db
        .prepare_cached(
            "SELECT kind FROM cards WHERE id=?1
             AND NOT EXISTS(SELECT 1 FROM prepared_queue WHERE card_id=?1)",
        )?
        .query_row([card], |row| row.get::<_, String>(0))
        .optional()?;
    let (columns, due, rank, extras, joins) = match kind.as_deref() {
        Some("opening") => (
            ",opening_due_at",
            "CASE WHEN n.due_at IS NOT NULL AND (l.due_at IS NULL OR n.due_at<l.due_at)
                  THEN n.due_at ELSE l.due_at END",
            "o.rank",
            ",n.due_at",
            "LEFT JOIN opening_order o ON o.card_id=c.id
             LEFT JOIN opening_next_study_day n ON n.card=c.id AND n.version=c.answer_version",
        ),
        Some("tactic") => (
            ",tactic_source,tactic_hold_until,game_played_day",
            "l.due_at",
            "NULL",
            ",CASE WHEN c.tactic_captured=1 THEN 'captured'
                   WHEN c.source_game_id IS NOT NULL AND c.source_ply IS NOT NULL THEN 'games' END,
             CASE WHEN h.card IS NOT NULL THEN coalesce(h.until_day,'~') END,g.played_day",
            "LEFT JOIN study_card_holds h ON h.card=c.id
             LEFT JOIN game_puzzle_day g ON g.card=c.id",
        ),
        _ => return Ok(()),
    };
    db.prepare_cached(&format!(
        "INSERT OR IGNORE INTO prepared_queue(card_id,kind,active,due_at,rank,reserved,capture_order{columns})
         SELECT c.id,c.kind,?2,{due},{rank},EXISTS(SELECT 1 FROM queue_issued q WHERE q.card_id=c.id)
                OR EXISTS(SELECT 1 FROM queue_pending q WHERE q.card_id=c.id),c.capture_order{extras}
         FROM cards c
         LEFT JOIN learning l ON l.card_id=c.id {joins}
         WHERE c.id=?1",
    ))?.execute((card, active))?;
    Ok(())
}

pub fn prepared(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT ready FROM prepared_queue_state WHERE singleton=1",
        [],
        |row| row.get(0),
    )?)
}

pub(crate) fn maintenance_order(db: &Connection, now: i64) -> Result<MaintenanceOrder> {
    if !prepared(db)? {
        return Ok(MaintenanceOrder::Preparing);
    }
    daily_store::maintenance_order(db, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{chess, db::Database};
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    #[tokio::test]
    async fn stopped_seed_cannot_begin_even_after_its_writer_proposal_was_claimed() -> Result<()> {
        use crate::writer::{Unavailable, Writer};
        use std::time::{Duration, Instant};
        use tokio::sync::{oneshot, watch};

        let (directory, db, _) = fixture()?;
        let writer = Writer::start(db, None)?;
        let (shutdown, signal) = watch::channel(false);
        let (entered, claimed) = oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel();
        let seed_stop = signal.clone();
        let seed = writer.submit_before(
            true,
            Instant::now() + Duration::from_secs(2),
            Some(signal),
            move |db| {
                entered.send(()).unwrap();
                gate.recv()?;
                seed_batch_until(db, &seed_stop)
            },
        )?;
        claimed.await?;
        shutdown.send_replace(true);
        release.send(())?;
        assert!(seed.wait().await.unwrap_err().is::<Unavailable>());
        assert!(!prepared(&Database::read(
            &directory.path().join("queue.sqlite3")
        )?)?);
        Ok(())
    }

    fn fixture() -> Result<(tempfile::TempDir, Connection, i64)> {
        let directory = tempfile::tempdir()?;
        let connection = Database::init(&directory.path().join("queue.sqlite3"))?;
        Ok((directory, connection, 1_798_720_200))
    }

    fn tactic(db: &Connection, card: &str, due: Option<i64>) -> Result<()> {
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES(?1,'tactic',?1,'white',?2,?1,'[\"e2e4\"]')",
            params![card, chess::fen(&chess::position("")?)],
        )?;
        if let Some(due) = due {
            db.execute("INSERT INTO learning VALUES(?1,1,1,?2,?2)", (card, due))?;
        }
        Ok(())
    }

    fn prepare(db: &mut Connection, now: i64) -> Result<()> {
        while !seed_batch(db)? {}
        daily_store::prepare_test_day(db, now)
    }

    fn forbid_study(context: AuthContext<'_>) -> Authorization {
        match context.action {
            AuthAction::Read { table_name, .. }
                if table_name == "study"
                    || table_name == "attempts"
                    || table_name.starts_with("study_opening")
                    || table_name.starts_with("opening_line")
                    || table_name.starts_with("opening_root")
                    || table_name.starts_with("opening_review")
                    || table_name.starts_with("opening_session") =>
            {
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }
    }

    fn tactic_selection_access(context: AuthContext<'_>) -> Authorization {
        use AuthAction::{Delete, Function, Insert, Read, Recursive, Select, Update};

        // The query reads Queue-owned projections, plus Catalog identity and
        // kind for the addressed slot and SQLite foreign-key checks.
        let allowed = match context.action {
            Read {
                table_name,
                column_name,
            } => {
                let columns: &[&str] = match table_name {
                    "cards" => &["id", "kind"],
                    "daily_clock" => &["current_day", "due_generation"],
                    "daily_day" => &[
                        "commitments",
                        "day",
                        "due_head",
                        "opening_charged",
                        "opening_new_head",
                        "tactic_charged",
                        "tactic_new_head",
                    ],
                    "daily_due" => &["card_id", "day", "generation"],
                    "daily_due_size" => &["day", "generation", "remaining"],
                    "daily_new" => &[
                        "card_id",
                        "committed",
                        "day",
                        "generation",
                        "kind",
                        "waiting",
                    ],
                    "daily_new_size" => &["day", "generation", "kind", "ready", "total"],
                    "prepared_queue" => &[
                        "active",
                        "availability_version",
                        "card_id",
                        "due_at",
                        "game_played_day",
                        "kind",
                        "reserved",
                        "schedule_version",
                        "tactic_hold_until",
                        "tactic_source",
                    ],
                    "prepared_queue_state" => &["ready", "singleton"],
                    "queue_issued" => &["availability", "card_id", "kind", "work"],
                    "queue_pending" => &["accepted_at", "available_after", "card_id", "obligation"],
                    "queue_state" => &["selected", "singleton"],
                    "study_order_state" => &["basis", "captured_revision", "revision", "singleton"],
                    _ => &[],
                };
                columns.contains(&column_name)
            }
            // Include trigger writes that settle the slot, counts and lease.
            Update {
                table_name,
                column_name,
            } => matches!(
                (table_name, column_name),
                (
                    "daily_day",
                    "commitments" | "opening_charged" | "tactic_charged"
                ) | ("daily_due_size", "remaining")
                    | ("daily_new", "committed" | "generation")
                    | ("daily_new_size", "ready" | "total")
                    | ("prepared_queue", "reserved")
                    | ("queue_state", "last_kind" | "selected")
                    | ("study_order_state", "revision")
            ),
            Delete { table_name } => matches!(
                table_name,
                "daily_due" | "daily_due_size" | "queue_issued" | "queue_pending"
            ),
            Insert {
                table_name: "queue_issued",
            }
            | Select
            | Recursive
            | Function {
                function_name: "date",
            } => true,
            _ => false,
        };
        if allowed && matches!(context.database_name, None | Some("main")) {
            Authorization::Allow
        } else {
            eprintln!("Unexpected tactic selector SQL capability: {context:?}");
            Authorization::Deny
        }
    }

    #[test]
    fn tactic_source_selection_uses_only_addressed_queue_capabilities() -> Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };

        let (_directory, mut db, now) = fixture()?;
        tactic(&db, "capture", Some(now - 1))?;
        crate::games::test_puzzle_game(&db, "archive-address", Some(&daily_store::day_at(now)?))?;
        tactic(&db, "game", None)?;
        db.execute("UPDATE cards SET tactic_captured=1 WHERE id='capture'", [])?;
        db.execute(
            "UPDATE cards SET source_game_id='archive-address',source_ply=5 WHERE id='game'",
            [],
        )?;
        let day = crate::games::archived_source_day(&db, "archive-address")?;
        crate::catalog::publish_game_puzzle_day(&db, "game", day)?;
        prepare(&mut db, now)?;

        let measure = |db: &mut Connection, source, other_source, expected, expected_writes| {
            let tx = db.transaction()?;
            tx.flush_prepared_statement_cache();
            tx.authorizer(Some(tactic_selection_access));
            let steps = Arc::new(AtomicUsize::new(0));
            let count = steps.clone();
            tx.progress_handler(
                1,
                Some(move || {
                    count.fetch_add(1, Relaxed);
                    false
                }),
            );
            let result = (|| {
                let before = tx.total_changes();
                let selected = select_tactic(&tx, now, source)?.expect("fixture target");
                let selection_steps = steps.load(Relaxed);
                let writes = tx.total_changes() - before;
                let before_resume = tx.total_changes();
                let resumed = select_tactic(&tx, now, other_source)?;
                Ok::<_, anyhow::Error>((selected, resumed, selection_steps, writes, before_resume))
            })();
            tx.progress_handler(0, None::<fn() -> bool>);
            tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
            let (selected, resumed, selection_steps, writes, before_resume) = result?;
            assert_eq!(selected.card, expected);
            assert_eq!(resumed, Some(selected));
            assert_eq!(tx.total_changes(), before_resume);
            // An already-stale regular order needs no additional revision write.
            assert!((expected_writes - 1..=expected_writes).contains(&writes));
            assert_eq!(
                tx.query_row(
                    "SELECT card_id FROM prepared_queue WHERE reserved=1",
                    [],
                    |row| row.get::<_, String>(0)
                )?,
                expected
            );
            let selected_game = expected == "game";
            assert_eq!(
                tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM daily_due WHERE card_id='capture'),
                            EXISTS(SELECT 1 FROM daily_new WHERE card_id='game' AND committed=1)",
                    [],
                    |row| Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?)),
                )?,
                (selected_game, false)
            );
            tx.rollback()?;
            Ok::<_, anyhow::Error>(selection_steps)
        };
        let capture = |db: &mut Connection| {
            measure(
                db,
                TacticSource::Captured,
                TacticSource::Games,
                "capture",
                6,
            )
        };
        let game = |db: &mut Connection| {
            measure(db, TacticSource::Games, TacticSource::Captured, "game", 4)
        };

        let small = [capture(&mut db)?, game(&mut db)?];
        db.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<10000)
             INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             SELECT printf('a-unrelated-%05d',i),'tactic',CAST(x'FF' AS TEXT),'white','unused','unused','[]'
             FROM n",
        )?;
        let large = [capture(&mut db)?, game(&mut db)?];
        assert!(
            large
                .iter()
                .zip(small)
                .all(|(actual, baseline)| *actual <= baseline + 32),
            "unrelated cards grew selection from {small:?} to {large:?} VM steps"
        );
        eprintln!(
            "Tactic selector VM steps, capture and game: {small:?} before growth, {large:?} after growth"
        );
        Ok(())
    }

    #[test]
    fn again_saves_only_the_failed_target_and_selects_no_unrelated_work() -> Result<()> {
        let (_directory, mut db, now) = fixture()?;
        tactic(&db, "failed", Some(now - 1))?;
        for index in 0..20 {
            tactic(&db, &format!("new-{index:02}"), None)?;
        }
        prepare(&mut db, now)?;
        let before: (i64, i64, i64) = db.query_row(
            "SELECT (SELECT sum(committed) FROM daily_new),
                (SELECT selected FROM queue_state),(SELECT sum(reserved) FROM prepared_queue)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "daily_new" | "daily_due",
                ..
            } => Authorization::Deny,
            _ => forbid_study(context),
        }));
        let before_writes = db.total_changes();
        assert!(matches!(
            admit_repeat(&db, "failed", 42, now)?,
            RepeatOutcome::Deferred { .. }
        ));
        assert!(db.total_changes() - before_writes <= 3);
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        let after: (i64, i64, i64) = db.query_row(
            "SELECT (SELECT sum(committed) FROM daily_new),
                (SELECT selected FROM queue_state),(SELECT sum(reserved) FROM prepared_queue)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(after, (before.0, before.1, before.2 + 1));
        assert_eq!(
            db.query_row("SELECT count(*) FROM queue_issued", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        assert_eq!(
            db.query_row("SELECT card_id FROM queue_pending", [], |r| r
                .get::<_, String>(0))?,
            "failed"
        );
        Ok(())
    }

    #[test]
    fn selections_and_counts_use_only_queue_owned_issued_state() -> Result<()> {
        let (_directory, mut db, now) = fixture()?;
        tactic(&db, "first", None)?;
        tactic(&db, "second", None)?;
        prepare(&mut db, now)?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(forbid_study));
        assert_eq!(counts(&db, now)?.unwrap()["new"], 2);
        let first = select(&db, now)?.unwrap();
        assert_eq!(first.card, "first");
        assert_eq!(select(&db, now)?, Some(first.clone()));
        assert_eq!(counts(&db, now)?.unwrap()["new"], 2);
        finish(&db, first.work, false, now)?;
        daily_store::order::prepare_test(&mut db, now)?;
        let other = select(&db, now)?.unwrap();
        assert_eq!(
            other.card, "second",
            "Leave lets another actual target intervene"
        );
        finish(&db, other.work, true, now)?;
        daily_store::order::prepare_test(&mut db, now)?;
        let released = select(&db, now)?.unwrap();
        assert_eq!(released.card, first.card);
        assert_ne!(released.work, first.work);
        // An old completion cannot release a newer lease of the same card.
        finish(&db, first.work, true, now)?;
        assert_eq!(select(&db, now)?, Some(released.clone()));
        finish(&db, released.work, true, now)?;
        assert!(select(&db, now)?.is_none());
        Ok(())
    }

    #[test]
    fn retry_spacing_counts_actual_selections_and_never_prefetches() -> Result<()> {
        let (_directory, mut db, now) = fixture()?;
        tactic(&db, "failed", Some(now + 86_400))?;
        for index in 0..8 {
            tactic(&db, &format!("new-{index}"), None)?;
        }
        prepare(&mut db, now)?;
        save_repeat(&db, "failed", Some(42), now, 5)?;
        daily_store::order::prepare_test(&mut db, now)?;
        for index in 0..5 {
            let selected = select(&db, now)?.unwrap();
            assert_eq!(selected.card, format!("new-{index}"));
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM daily_new WHERE committed=1",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                index + 1
            );
            finish(&db, selected.work, true, now)?;
        }
        daily_store::order::prepare_test(&mut db, now)?;
        let repeated = select(&db, now)?.unwrap();
        assert_eq!(repeated.card, "failed");
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM daily_new WHERE committed=1",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            5
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM queue_pending", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    }

    #[test]
    fn completion_preserves_the_saved_retry_and_replay_does_not_duplicate_it() -> Result<()> {
        let (_directory, mut db, now) = fixture()?;
        tactic(&db, "target", Some(now - 1))?;
        prepare(&mut db, now)?;
        let selected = select(&db, now)?.unwrap();
        admit_repeat(&db, "target", 42, now)?;
        admit_repeat(&db, "target", 43, now)?;
        admit_repeat(&db, "target", 42, now)?;
        finish(&db, selected.work, true, now)?;
        assert_eq!(
            db.query_row("SELECT obligation FROM queue_pending", [], |r| r
                .get::<_, i64>(0))?,
            42
        );
        // There are no other actual targets, so spacing is shortened.
        daily_store::order::prepare_test(&mut db, now)?;
        let repeated = select(&db, now)?.unwrap();
        assert_eq!(repeated.card, selected.card);
        assert_ne!(repeated.work, selected.work);
        assert_eq!(
            db.query_row("SELECT count(*) FROM queue_pending", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    }

    #[test]
    fn unfinished_retry_retains_its_obligation_and_does_not_replace_a_newer_one() -> Result<()> {
        let (_directory, mut db, now) = fixture()?;
        tactic(&db, "target", Some(now + 86_400))?;
        prepare(&mut db, now)?;
        save_repeat(&db, "target", Some(42), now, 5)?;
        daily_store::order::prepare_test(&mut db, now)?;
        let first = select(&db, now)?.unwrap();
        let repair = serde_json::to_value(repair_work(&db, "target")?)?;
        assert_eq!(repair["issued"]["obligation"], 42);
        assert!(repair["pending"].is_null());
        finish(&db, first.work, false, now)?;
        let obligation = |db: &Connection| {
            db.query_row(
                "SELECT obligation FROM queue_pending WHERE card_id='target'",
                [],
                |row| row.get::<_, i64>(0),
            )
        };
        assert_eq!(obligation(&db)?, 42);
        daily_store::order::prepare_test(&mut db, now)?;
        let second = select(&db, now)?.unwrap();
        assert_ne!(second.work, first.work);
        admit_repeat(&db, "target", 43, now)?;
        finish(&db, first.work, true, now)?;
        finish(&db, second.work, false, now)?;
        assert_eq!(obligation(&db)?, 43);
        Ok(())
    }

    #[test]
    fn pending_and_issued_work_survive_midnight_without_consulting_study() -> Result<()> {
        let (directory, mut db, now) = fixture()?;
        tactic(&db, "first", None)?;
        prepare(&mut db, now)?;
        let selected = select(&db, now)?.unwrap();
        finish(&db, selected.work, false, now)?;
        drop(db);
        let mut db = Database::init(&directory.path().join("queue.sqlite3"))?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(forbid_study));
        prepare(&mut db, now + 86_400)?;
        // With no other available target, the prepared plan clamps the one-slot wait.
        let carried = select(&db, now + 86_400)?.unwrap();
        assert_eq!(carried.card, selected.card);
        assert_ne!(carried.work, selected.work);
        assert_eq!(counts(&db, now + 86_400)?.unwrap()["new"], 1);
        finish(&db, carried.work, false, now + 86_400)?;
        Ok(())
    }

    #[test]
    fn opening_daily_preparation_and_selection_cannot_read_study_state() -> Result<()> {
        let (_directory, mut db, now) = fixture()?;
        let plan = crate::catalog::prepare_opening(&crate::catalog::OpeningInput {
            name: "Context is owned by Study".into(),
            color: "white".into(),
            start_at: 0,
            route: chess::Route {
                fen: chess::fen(&chess::position("")?),
                moves: vec!["e2e4".into(), "e7e5".into(), "g1f3".into()],
            },
        })?;
        crate::catalog::apply_opening(&db, &plan, None, false)?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(forbid_study));
        prepare(&mut db, now)?;
        let selected = select(&db, now)?.unwrap();
        assert_eq!(selected.kind, "opening");
        assert_eq!(counts(&db, now)?.unwrap()["new"], 2);
        // A pending introduction stays pinned during a real replan. Its
        // existence comes from Queue's lease, never a Study controller phase.
        prepare(&mut db, now)?;
        assert_eq!(select(&db, now)?, Some(selected.clone()));
        finish(&db, selected.work, false, now)?;
        daily_store::order::prepare_test(&mut db, now)?;
        let released = select(&db, now)?.unwrap();
        assert_eq!(released.card, selected.card);
        assert_ne!(released.work, selected.work);
        Ok(())
    }

    #[test]
    fn obsolete_availability_cancels_pending_work_at_its_owner() -> Result<()> {
        let (_directory, mut db, now) = fixture()?;
        tactic(&db, "changed", None)?;
        prepare(&mut db, now)?;
        let selected = select(&db, now)?.unwrap();
        finish(&db, selected.work, false, now)?;
        db.execute("UPDATE cards SET answers='[\"d2d4\"]',answer_version='changed-version' WHERE id='changed'", [])?;
        assert_eq!(
            db.query_row("SELECT count(*) FROM queue_pending", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        assert!(!db.query_row(
            "SELECT reserved FROM prepared_queue WHERE card_id='changed'",
            [],
            |r| r.get::<_, bool>(0)
        )?);
        Ok(())
    }

    #[test]
    fn again_survives_a_missing_projection_and_does_not_seed_other_targets() -> Result<()> {
        let (_directory, mut db, now) = fixture()?;
        tactic(&db, "failed", Some(now - 1))?;
        tactic(&db, "unrelated", None)?;
        db.execute("DELETE FROM prepared_queue", [])?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(forbid_study));
        assert!(matches!(
            admit_repeat(&db, "failed", 42, now)?,
            RepeatOutcome::Deferred { .. }
        ));
        assert_eq!(
            db.query_row("SELECT count(*) FROM prepared_queue", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            db.query_row("SELECT card_id FROM prepared_queue", [], |r| r
                .get::<_, String>(0))?,
            "failed"
        );
        assert!(matches!(select(&db, now), Err(error) if error.is::<Preparing>()));
        prepare(&mut db, now)?;
        let selected = select(&db, now)?.unwrap();
        assert_eq!(selected.card, "unrelated");
        finish(&db, selected.work, true, now)?;
        assert_eq!(select(&db, now)?.unwrap().card, "failed");
        Ok(())
    }

    #[test]
    fn withdrawal_of_an_issued_target_cannot_strand_the_queue() -> Result<()> {
        let (_directory, mut db, now) = fixture()?;
        tactic(&db, "first", None)?;
        tactic(&db, "second", None)?;
        prepare(&mut db, now)?;
        let selected = select(&db, now)?.unwrap();
        assert_eq!(selected.card, "first");
        // Withdraw the published availability fact consumed at this boundary.
        db.execute(
            "UPDATE prepared_queue SET active=0 WHERE card_id='first'",
            [],
        )?;
        assert!(matches!(select(&db, now), Err(error) if error.is::<Preparing>()));
        prepare(&mut db, now)?;
        let next = select(&db, now)?.unwrap();
        assert_eq!(next.card, "second");
        assert_ne!(next.work, selected.work);
        Ok(())
    }

    #[test]
    fn replacement_releases_its_old_lease_before_replanning_and_old_finish_is_harmless()
    -> Result<()> {
        let (_directory, mut db, now) = fixture()?;
        tactic(&db, "replaced", None)?;
        prepare(&mut db, now)?;
        let old = select(&db, now)?.unwrap();
        db.execute(
            "UPDATE cards SET answers='[\"d2d4\"]',answer_version='replacement' WHERE id='replaced'", [],
        )?;
        assert_eq!(
            db.query_row("SELECT count(*) FROM queue_issued", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        assert!(!db.query_row(
            "SELECT reserved FROM prepared_queue WHERE card_id='replaced'",
            [],
            |r| r.get::<_, bool>(0)
        )?);
        assert!(matches!(select(&db, now), Err(error) if error.is::<Preparing>()));
        // Its replacement is new availability after today's frozen cutoff.
        let tomorrow = now + 86_400;
        prepare(&mut db, tomorrow)?;
        let replacement = select(&db, tomorrow)?.unwrap();
        assert_eq!(replacement.card, old.card);
        assert_ne!(replacement.work, old.work);
        finish(&db, old.work, true, tomorrow)?;
        assert_eq!(select(&db, tomorrow)?, Some(replacement));
        Ok(())
    }

    #[test]
    fn waiting_retries_do_not_make_next_scan_the_obligation_backlog() -> Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };
        let mut measured = Vec::new();
        for size in [10, 10_000] {
            let (_directory, mut db, now) = fixture()?;
            tactic(&db, "fresh", None)?;
            db.execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?1)
                 INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                 SELECT printf('retry-%05d',i),'tactic','Retry','white',?2,printf('retry-%05d',i),'[\"e2e4\"]' FROM n",
                (size,chess::fen(&chess::position("")?)),
            )?;
            db.execute(
                "INSERT INTO learning SELECT id,1,1,?1,?1 FROM cards WHERE id<>'fresh'",
                [now + 86_400],
            )?;
            db.execute(
                "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at,obligation) SELECT card_id,kind,availability_version,100000,0,42
                 FROM prepared_queue WHERE card_id<>'fresh'",
                [],
            )?;
            prepare(&mut db, now)?;
            // An unavailable paused opening lane still calls the real
            // readiness check; that check must not scan pending learned retries.
            db.execute("UPDATE new_opening_settings SET paused=1", [])?;
            db.execute("UPDATE daily_day SET openings_version=NULL", [])?;
            daily_store::order::prepare_test(&mut db, now)?;
            let count = Arc::new(AtomicUsize::new(0));
            let steps = Arc::clone(&count);
            db.progress_handler(
                1,
                Some(move || {
                    steps.fetch_add(1, Relaxed);
                    false
                }),
            );
            let selected = select(&db, now)?;
            db.progress_handler(0, None::<fn() -> bool>);
            assert_eq!(selected.unwrap().card, "fresh");
            measured.push(count.load(Relaxed));
        }
        assert!(
            measured[1] <= measured[0] + 50,
            "Next scanned future retries: {measured:?}"
        );
        Ok(())
    }
}
