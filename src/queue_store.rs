use crate::{
    daily_store::{self, Preparing, opening_pass},
    opening_retry,
    queue::{self, NewOpeningOrder, NewOpeningSettings, UpdateNewOpeningSettings},
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;

pub(crate) use daily_store::{MaintenanceOrder, order::ReadyGeneration};

/// Rebuild the disposable order under this runtime's selection policy before
/// serving. The service holds the database lock and has not started its writer
/// or preparation workers yet. Issued leases and committed work are unchanged.
pub(crate) fn invalidate_saved_order(db: &Connection) -> Result<()> {
    db.execute(
        "UPDATE study_order_state
         SET revision=revision+1,basis=NULL,captured_revision=NULL,
             required_stage=NULL,forecast_stage=NULL
         WHERE singleton=1 AND (head IS NOT NULL OR captured_revision IS NOT NULL
             OR required_stage IS NOT NULL OR forecast_stage IS NOT NULL)",
        [],
    )?;
    Ok(())
}

#[cfg(test)]
mod settings_tests {
    use super::*;
    use crate::db::Database;

    fn request(dataset: &str, revision: i64, opening: u64, tactic: u64) -> UpdateNewOpeningSettings {
        UpdateNewOpeningSettings { dataset: dataset.into(), revision, paused: false, tactics_paused: None,
            ordering: NewOpeningOrder::Maia, opening_limit: Some(opening), tactic_limit: Some(tactic) }
    }

    #[test]
    fn stale_settings_conflict_and_old_requests_cannot_revert_newer_values() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::init(&dir.path().join("settings.sqlite3"))?;
        let initial = new_opening_settings(&db)?;
        let first = save_new_opening_settings(&db, request(&initial.dataset, initial.revision, 5, 20))?;
        assert_eq!(first.revision, initial.revision + 1);
        let stale = save_new_opening_settings(&db, request(&initial.dataset, initial.revision, 10, 15)).unwrap_err();
        assert!(stale.downcast_ref::<SettingsConflict>().is_some());
        let second = save_new_opening_settings(&db, request(&first.dataset, first.revision, 5, 15))?;
        assert_eq!((second.opening_limit, second.tactic_limit), (5, 15));
        assert!(save_new_opening_settings(&db, request(&initial.dataset, initial.revision, 5, 20)).is_err());
        assert!(save_new_opening_settings(&db, request("another-dataset", second.revision, 1, 1)).is_err());
        let final_value = new_opening_settings(&db)?;
        assert_eq!((final_value.opening_limit, final_value.tactic_limit, final_value.revision), (5, 15, second.revision));
        Ok(())
    }

    #[test]
    fn schema_103_preserves_settings_and_frozen_days_and_accepts_larger_targets() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("predecessor.sqlite3");
        let db = Database::predecessor(&path, 103)?;
        db.execute("UPDATE new_opening_settings SET paused=1,opening_limit=5,tactic_limit=15", [])?;
        db.execute(
            "INSERT INTO daily_day(day,cutoff,high_water,opening_limit,tactic_limit,mode)
             VALUES('2026-12-15',123,456,5,15,'maia')", [],
        )?;
        let revision: i64 = db.query_row("SELECT revision FROM new_opening_settings", [], |r| r.get(0))?;
        drop(db);
        Database::migrate_games(&path)?;
        Database::migrate_games(&path)?;
        let db = Database::init(&path)?;
        let initial = new_opening_settings(&db)?;
        assert_eq!((initial.paused, initial.tactics_paused, initial.revision), (true, false, revision));
        assert_eq!((initial.opening_limit, initial.tactic_limit), (5, 15));
        let mut update = request(&initial.dataset, initial.revision, 30, 300);
        update.tactics_paused = Some(true);
        let saved = save_new_opening_settings(&db, update)?;
        assert_eq!((saved.opening_limit, saved.tactic_limit), (30, 300));
        assert_eq!((saved.paused, saved.tactics_paused), (false, true));
        let old_day = db.query_row(
            "SELECT cutoff,high_water,opening_limit,tactic_limit FROM daily_day WHERE day='2026-12-15'",
            [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, u64>(2)?, r.get::<_, u64>(3)?)),
        )?;
        assert_eq!(old_day, (123, 456, 5, 15));
        assert!(!db.prepare("PRAGMA foreign_key_check")?.exists([])?);
        for limit in [serde_json::json!(-1), serde_json::json!(12.5)] {
            assert!(serde_json::from_value::<UpdateNewOpeningSettings>(serde_json::json!({
                "dataset":saved.dataset,"revision":saved.revision,"paused":false,
                "ordering":"maia","opening_limit":limit,"tactic_limit":0
            })).is_err());
        }
        assert!(db.execute("UPDATE new_opening_settings SET tactic_limit=-1", []).is_err());
        assert!(db.execute("UPDATE daily_day SET opening_limit=1.5", []).is_err());
        Ok(())
    }

    #[test]
    fn settings_revision_migrates_schema_77_without_changing_preferences() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("predecessor.sqlite3");
        let db = Database::predecessor(&path, 77)?;
        db.execute("UPDATE new_opening_settings SET paused=1,opening_limit=5,tactic_limit=15", [])?;
        let dataset = crate::db::dataset(&db)?;
        drop(db);
        Database::migrate_games(&path)?;
        let db = Database::init(&path)?;
        let value = new_opening_settings(&db)?;
        assert_eq!((value.dataset, value.revision, value.paused, value.opening_limit, value.tactic_limit),
            (dataset, 0, true, 5, 15));
        Ok(())
    }
}

pub fn new_opening_settings(db: &Connection) -> Result<NewOpeningSettings> {
    let (paused, ordering, opening_limit, tactic_limit, revision, tactics_paused): (bool, String, u64, u64, i64, bool) = db.query_row(
        "SELECT paused,ordering,opening_limit,tactic_limit,revision,tactics_paused FROM new_opening_settings WHERE singleton=1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
    )?;
    let ordering = match ordering.as_str() {
        "maia" => NewOpeningOrder::Maia,
        "standard" => NewOpeningOrder::Standard,
        _ => anyhow::bail!("Unknown new opening order"),
    };
    Ok(NewOpeningSettings {
        dataset: crate::db::dataset(db)?,
        revision,
        paused,
        tactics_paused,
        ordering,
        opening_limit,
        tactic_limit,
    })
}

#[derive(Debug)]
pub struct SettingsConflict(pub NewOpeningSettings);

impl std::fmt::Display for SettingsConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Daily queue settings changed. Review your draft and the current settings before saving.")
    }
}
impl std::error::Error for SettingsConflict {}

pub fn save_new_opening_settings(
    db: &Connection,
    update: UpdateNewOpeningSettings,
) -> Result<NewOpeningSettings> {
    let saved = new_opening_settings(db)?;
    if update.dataset != saved.dataset || update.revision != saved.revision {
        return Err(SettingsConflict(saved).into());
    }
    let preferences = NewOpeningSettings {
        dataset: saved.dataset,
        revision: saved.revision,
        paused: update.paused,
        tactics_paused: update.tactics_paused.unwrap_or(saved.tactics_paused),
        ordering: update.ordering,
        opening_limit: update.opening_limit.unwrap_or(saved.opening_limit),
        tactic_limit: update.tactic_limit.unwrap_or(saved.tactic_limit),
    };
    ensure!(
        preferences.opening_limit <= queue::MAX_EXACT_BROWSER_INTEGER
            && preferences.tactic_limit <= queue::MAX_EXACT_BROWSER_INTEGER,
        "Daily targets must be whole numbers the browser can represent exactly."
    );
    db.execute(
        "UPDATE new_opening_settings SET paused=?1,ordering=?2,opening_limit=?3,tactic_limit=?4,tactics_paused=?5 WHERE singleton=1",
        params![preferences.paused, preferences.ordering.as_str(), preferences.opening_limit,
            preferences.tactic_limit, preferences.tactics_paused],
    )?;
    new_opening_settings(db)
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
    pub targets: Vec<(usize, String)>,
    pub(crate) prepared: crate::opening_catalog::study_content::Prepared,
}

impl From<opening_pass::Payload> for OpeningRoute {
    fn from(payload: opening_pass::Payload) -> Self {
        let opening_pass::Payload { pass, prepared } = payload;
        Self {
            line: pass.line,
            version: pass.version,
            targets: pass.members.into_iter().map(|m| (m.ply, m.card)).collect(),
            prepared,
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

/// The addressed card was removed from Study through a permanent hold.
pub(crate) fn permanently_held(db: &Connection, card: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM study_card_holds WHERE card=?1 AND until_day IS NULL)",
        [card],
        |row| row.get(0),
    )?)
}

/// Save only this failed target. In particular, accepting Again never draws,
/// charges, or reserves other targets to fill a speculative repeat deck.
/// The saved draw counts subsequent real target selections, not context moves.
pub fn admit_repeat(db: &Connection, card: &str, attempt: i64, now: i64) -> Result<RepeatOutcome> {
    if !can_repeat(db, card)? || permanently_held(db, card)? {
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

// Selected positions are nonnegative; this priority precedes all spaced work.
pub(crate) const GAME_PUZZLE_MISS_PRIORITY: i64 = -1;
// Positive obligation IDs are Study attempts and negative IDs are Tactics plays.
// Zero is a Queue-local lease marker for an issued one-shot PGN capture.
const CAPTURE_LEASE: i64 = 0;

pub(crate) fn is_immediate_priority(after: Option<i64>) -> bool {
    after.is_some_and(|after| after <= GAME_PUZZLE_MISS_PRIORITY)
}

/// Priority values before the game-miss band are one-shot PGN captures.
pub(crate) fn is_capture_priority(after: Option<i64>) -> bool {
    after.is_some_and(|after| after < GAME_PUZZLE_MISS_PRIORITY)
}

fn refresh_capture_pending(db: &Connection, card: &str) -> Result<()> {
    let captured = db.query_row(
        "SELECT tactic_source='captured' FROM prepared_queue WHERE card_id=?1",
        [card], |row| row.get::<_, Option<bool>>(0),
    ).optional()?.flatten().unwrap_or(false);
    if captured {
        let changed = db.execute(
            "UPDATE prepared_queue SET
               capture_pending_after=(SELECT available_after FROM queue_pending WHERE card_id=?1),
               capture_pending_accepted_at=(SELECT accepted_at FROM queue_pending WHERE card_id=?1),
               capture_pending_obligation=(SELECT obligation FROM queue_pending WHERE card_id=?1)
             WHERE card_id=?1 AND (capture_pending_after IS NOT (SELECT available_after FROM queue_pending WHERE card_id=?1)
                OR capture_pending_accepted_at IS NOT (SELECT accepted_at FROM queue_pending WHERE card_id=?1)
                OR capture_pending_obligation IS NOT (SELECT obligation FROM queue_pending WHERE card_id=?1))", [card],
        )?;
        if changed != 0 { mark_capture_readiness_dirty(db)?; }
    }
    Ok(())
}

/// Add only an unissued, unscheduled published capture. The first pending index
/// entry supplies the front position, without renumbering any existing work.
pub(crate) fn prepend_capture(tx: &rusqlite::Transaction<'_>, card: &str, now: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at)
         SELECT p.card_id,p.kind,p.availability_version,
                min(?3,coalesce((SELECT available_after FROM queue_pending
                                 ORDER BY available_after LIMIT 1),?3))-1,?2
         FROM prepared_queue p
         WHERE p.card_id=?1 AND p.kind='tactic' AND p.active=1
           AND p.tactic_source='captured' AND p.due_at IS NULL
           AND (p.tactic_hold_until IS NULL OR p.tactic_hold_until<=?4)
           AND (p.reserved=0 OR (
                EXISTS(SELECT 1 FROM queue_pending q
                       WHERE q.card_id=p.card_id AND q.obligation IS NULL AND q.immediate=0)
                AND NOT EXISTS(SELECT 1 FROM queue_issued q WHERE q.card_id=p.card_id)))
         ON CONFLICT(card_id) DO UPDATE SET
           available_after=excluded.available_after,accepted_at=excluded.accepted_at
         WHERE queue_pending.obligation IS NULL AND queue_pending.immediate=0",
        params![card, now, GAME_PUZZLE_MISS_PRIORITY, daily_store::day_at(now)?],
    )?;
    refresh_capture_pending(tx, card)?;
    Ok(())
}

/// A hold or independently accepted first grade supersedes an unissued introduction.
pub(crate) fn cancel_capture_introduction(db: &Connection, card: &str) -> Result<()> {
    db.execute(
        "DELETE FROM queue_pending WHERE card_id=?1 AND available_after<?2",
        (card, GAME_PUZZLE_MISS_PRIORITY),
    )?;
    refresh_capture_pending(db, card)?;
    Ok(())
}

/// Use a distinct obligation namespace for Tactics receipts. Ordinary
/// attempts use positive SQLite row identifiers.
pub(crate) struct GamePuzzleMiss(i64);

impl GamePuzzleMiss {
    pub(crate) fn for_play(play: i64) -> Result<Self> {
        ensure!(play > 0, "Invalid game puzzle play");
        Ok(Self(-play))
    }
}

/// Admit an external game-puzzle miss ahead of spaced retries. Each
/// acceptance owns its own work identity, even when it replaces pending work.
pub(crate) fn admit_game_puzzle_miss(
    db: &Connection, card: &str, miss: GamePuzzleMiss, now: i64,
) -> Result<bool> {
    if !can_repeat(db, card)? || permanently_held(db, card)? {
        return Ok(false);
    }
    seed_card(db, card, true)?;
    let changed = db.execute(
        "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at,obligation,immediate)
         SELECT card_id,kind,availability_version,?4,?3,?2,1 FROM prepared_queue
         WHERE card_id=?1 AND active=1 AND kind='tactic'
         ON CONFLICT(card_id) DO UPDATE SET availability=excluded.availability,
             available_after=excluded.available_after,accepted_at=excluded.accepted_at,
             obligation=excluded.obligation,immediate=excluded.immediate",
        params![card, miss.0, now, GAME_PUZZLE_MISS_PRIORITY],
    )? == 1;
    if changed { refresh_capture_pending(db, card)?; }
    Ok(changed)
}

fn save_repeat(
    db: &Connection,
    card: &str,
    attempt: Option<i64>,
    now: i64,
    draw: u8,
) -> Result<()> {
    seed_card(db, card, true)?;
    let successor = daily_store::order::before_tactic_retry(db, &daily_store::day_at(now)?, card)?;
    db.execute(
        "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at,obligation)
         SELECT p.card_id,p.kind,p.availability_version,s.selected+?4,?3,?2
         FROM prepared_queue p CROSS JOIN queue_state s WHERE p.card_id=?1 AND p.active=1
         ON CONFLICT(card_id) DO UPDATE SET availability=excluded.availability,
             available_after=excluded.available_after,accepted_at=excluded.accepted_at,
             obligation=excluded.obligation",
        params![card, attempt, now, draw],
    )?;
    refresh_capture_pending(db, card)?;
    if let Some(revision) = successor {
        daily_store::order::retain_retry_successor(db, revision)?;
    }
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
            cancel_capture_introduction(db, card)?;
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

fn decoded_opening_payload(plan: &str, prepared: &str) -> Option<opening_pass::Payload> {
    let payload = opening_pass::Payload::decode(plan, prepared)?;
    prepared_first(&payload)?;
    Some(payload)
}

fn prepared_first(payload: &opening_pass::Payload) -> Option<&opening_pass::Member> {
    let first = payload.pass.members.first()?;
    (first.ply < payload.pass.route.moves.len() && payload.prepared.contains(first.ply, &first.card))
        .then_some(first)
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
                "SELECT plan,opening_prepared FROM queue_opening_pass WHERE singleton=1 AND work=?1 AND cursor=1",
                [work.work],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        if let Some((plan, Some(prepared))) = plan {
            work.opening_pass = decoded_opening_payload(&plan, &prepared)
                .filter(|payload| payload.pass.members[0].card == work.card)
                .map(Into::into);
        }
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

#[derive(Debug)]
struct RecallValidationUnavailable;
impl std::fmt::Display for RecallValidationUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Captured recall validation is temporarily unavailable")
    }
}
impl std::error::Error for RecallValidationUnavailable {}

fn issue(
    db: &Connection,
    entry: &daily_store::order::Entry,
    now: i64,
    focus: Option<&str>,
    preserve_pending: bool,
) -> Result<Selected> {
    let card = &entry.card;
    let kind = &entry.kind;
    anyhow::ensure!(kind != "opening" || opening_current(db, card)?, Preparing);
    // A stale prepared ordinary offer cannot bypass a newly admitted recall.
    if kind == "tactic" && entry.recall_generation.is_none() {
        let allowed: bool = db.query_row(
            "SELECT p.tactic_source IS NOT 'captured' OR p.capture_base_enabled=1
             FROM prepared_queue p WHERE p.card_id=?1", [card], |row| row.get(0),
        )?;
        anyhow::ensure!(allowed, Preparing);
    }
    if let Some(generation) = entry.recall_generation {
        let offer = crate::capture_recall_queue::get(db, card)
            .map_err(|_| RecallValidationUnavailable)?.ok_or(Preparing)?;
        let recent = opening_retry::recent(db).map_err(|_| RecallValidationUnavailable)?;
        let ready = recent.iter().filter(|(other,_)| other != card)
            .nth(usize::from(offer.required)-1)
            .is_some_and(|(_,sequence)| *sequence>offer.after_completion);
        let valid: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM prepared_queue p JOIN queue_capture_recall_coverage c ON c.card=p.card_id
               WHERE p.card_id=?1 AND p.active=1 AND p.kind='tactic' AND p.tactic_hold_until IS NULL
                 AND (p.availability_version,p.schedule_version,c.version,c.generation)=(?2,?3,?4,?5))",
            (card,entry.availability,entry.schedule,&offer.version,generation), |r| r.get(0))
            .map_err(|_| RecallValidationUnavailable)?;
        anyhow::ensure!(offer.generation==generation && offer.availability==entry.availability
            && offer.schedule==entry.schedule && ready && valid, Preparing);
    }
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
        (",immediate", ",q.immediate IS 1", "")
    };
    let pending_guard = if preserve_pending { " AND 0" } else { "" };
    let capture = is_capture_priority(entry.pending_after);
    let issued_obligation = if capture { CAPTURE_LEASE.to_string() } else { "q.obligation".to_owned() };
    let query = format!(
        "INSERT INTO queue_issued(card_id,kind,availability,schedule,issued_at,obligation{column})
         SELECT p.card_id,p.kind,p.availability_version,p.schedule_version,?2,{issued_obligation}{value}
         FROM prepared_queue p LEFT JOIN queue_pending q ON q.card_id=p.card_id{pending_guard}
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
    if let Some(generation) = entry.recall_generation {
        db.execute("UPDATE queue_issued SET recall_generation=?2 WHERE work=?1", (work,generation))?;
    }
    if !preserve_pending {
        db.execute("DELETE FROM queue_pending WHERE card_id=?1", [card])?;
        refresh_capture_pending(db, card)?;
    }
    if entry.affects_kind_order {
        db.execute(
            "UPDATE queue_state SET selected=selected+1,last_kind=?1 WHERE singleton=1",
            [kind],
        )?;
    } else if !capture {
        // Inserting a capture does not advance ordinary retry spacing.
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

fn issue_opening_retry(
    db: &Connection, member: &opening_pass::Member, now: i64,
) -> Result<Option<Selected>> {
    let Some(assessment) = member.opening_retry else { return Ok(None); };
    let day = daily_store::day_at(now)?;
    let work = db.query_row(
        "INSERT INTO queue_issued(card_id,kind,availability,schedule,issued_at,opening_retry)
         SELECT p.card_id,'opening',p.availability_version,p.schedule_version,?2,?5
         FROM prepared_queue p WHERE p.card_id=?1 AND p.kind='opening' AND p.active=1
          AND p.availability_version=?3 AND p.schedule_version=?4
          AND NOT EXISTS(SELECT 1 FROM study_card_holds h
                         WHERE h.card=p.card_id AND (h.until_day IS NULL OR h.until_day>?6))
         RETURNING work",
        (&member.card, now, member.availability, member.schedule, assessment, &day),
        |row| row.get(0),
    ).optional()?;
    if work.is_some() {
        daily_store::commit_slot(db, &member.card, now)?;
        db.execute("UPDATE queue_state SET selected=selected+1,last_kind='opening' WHERE singleton=1", [])?;
    }
    Ok(work.map(|work| Selected {
        work,
        card: member.card.clone(),
        kind: "opening".to_owned(),
        opening_pass: None,
    }))
}

fn opening_pass_allowed(
    db: &Connection, pass: &opening_pass::Pass, member: &opening_pass::Member,
) -> Result<bool> {
    let Some(miss) = opening_retry::for_route(db, &pass.line, &pass.version)? else {
        return Ok(member.opening_retry.is_none());
    };
    Ok(member.ply == miss.route.ply && member.card == miss.card
        && member.opening_retry == Some(miss.assessment)
        && opening_retry::ready(&miss, &opening_retry::recent(db)?))
}

/// Queue recorded an addressed repair. Commit it while returning Preparing.
#[derive(Debug)]
pub(crate) struct RecoveredQueueSelection;

impl std::fmt::Display for RecoveredQueueSelection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Recovered Study queue selection")
    }
}
impl std::error::Error for RecoveredQueueSelection {}

/// Study calls a selector only when it has no active attempt. A retained
/// opening lease without a prepared witness can return to Queue as pending
/// work, preserving its exact accepted obligation and current reservation.
fn resumable_selection(db: &Connection, now: i64, respect_focus: bool, recovered_optional: &mut bool) -> Result<Option<Selected>> {
    let Some(lease) = current(db)? else {
        return Ok(None);
    };
    if lease.kind == "tactic" {
        let (captured,base_enabled,generation,schedule_current): (bool,bool,Option<i64>,bool) = db.query_row(
            "SELECT coalesce(p.tactic_source='captured',0),p.capture_base_enabled,q.recall_generation,p.schedule_version=q.schedule
             FROM queue_issued q JOIN prepared_queue p ON p.card_id=q.card_id WHERE q.work=?1",
            [lease.work], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
        )?;
        if respect_focus && !daily_store::order::tactics_allowed(db,&daily_store::day_at(now)?)? {
            finish(db,lease.work,false,now)?;
            if captured { mark_capture_readiness_dirty(db)?; }
            return Err(RecoveredQueueSelection.into());
        }
        if captured {
            let validation = (|| -> Result<bool> { Ok(if !schedule_current { false } else if let Some(generation) = generation {
                if let Some(offer) = crate::capture_recall_queue::get(db,&lease.card)? {
                    let recent=opening_retry::recent(db)?;
                    let spaced=recent.iter().filter(|(other,_)|other!=&lease.card)
                        .nth(usize::from(offer.required)-1)
                        .is_some_and(|(_,sequence)|*sequence>offer.after_completion);
                    let covered:bool=db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM queue_capture_recall_coverage c JOIN prepared_queue p ON p.card_id=c.card
                         WHERE c.card=?1 AND (c.version,c.generation)=(?2,?3)
                           AND (p.availability_version,p.schedule_version)=(?4,?5) AND p.active=1 AND p.tactic_hold_until IS NULL)",
                        (&lease.card,&offer.version,generation,offer.availability,offer.schedule),|row|row.get(0),
                    )?;
                    offer.generation==generation && spaced && covered
                } else { false }
            } else { base_enabled }) })();
            let unavailable=validation.is_err();
            let valid=validation.unwrap_or(false);
            if !valid {
                ensure!(db.execute("DELETE FROM queue_issued WHERE work=?1",[lease.work])?==1,Preparing);
                refresh_capture_pending(db,&lease.card)?;
                mark_capture_readiness_dirty(db)?;
                if unavailable && respect_focus {
                    *recovered_optional=true;
                    return Ok(None);
                }
                return Err(RecoveredQueueSelection.into());
            }
        }
        return Ok(Some(lease));
    }
    if lease.kind != "opening" || lease.opening_pass.is_some() {
        return Ok(Some(lease));
    }
    recover_opening_lease(db, lease.work, now)?;
    Err(RecoveredQueueSelection.into())
}

/// Retire the still-issued opening lease after the application has rolled back
/// the failed Study issuance. A lease created inside the rollback is absent.
pub(crate) fn recover_opening_lease(db: &Connection, work: i64, now: i64) -> Result<bool> {
    let issued = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM queue_issued WHERE work=?1 AND kind='opening')",
        [work], |row| row.get::<_, bool>(0),
    )?;
    if !issued {
        return Ok(false);
    }
    finish(db, work, false, now)?;
    db.execute("DELETE FROM queue_opening_pass WHERE singleton=1 AND work=?1", [work])?;
    db.execute(
        "UPDATE study_order_state SET revision=revision+1
         WHERE singleton=1 AND (basis=revision OR captured_revision=revision)",
        [],
    )?;
    Ok(true)
}

pub(crate) use daily_store::order::DeferredHead;

pub(crate) fn defer_opening_head(
    db: &Connection, card: &str, now: i64,
) -> Result<DeferredHead> {
    let day = daily_store::day_at(now)?;
    let Some(entry) = valid_order_head(db, &day)?
        .filter(|entry| entry.kind == "opening" && entry.card == card)
    else {
        return Ok(DeferredHead::Missing);
    };
    daily_store::order::defer_route(db, &day, &entry)
}

/// Select one actual target and acquire its lease atomically. Every source uses
/// this same return type and consumer path: fresh work, released work, or retry.
/// A stale daily plan is Preparing, never an invitation to query Study state.
pub fn select(db: &Connection, now: i64) -> Result<Option<Selected>> {
    select_order(db, now, None)
}

pub(crate) fn select_without_group(db: &Connection, now: i64, card: &str) -> Result<Option<Selected>> {
    select_order(db, now, Some(card))
}

fn select_order(db: &Connection, now: i64, singleton: Option<&str>) -> Result<Option<Selected>> {
    let mut recovered_optional=false;
    if let Some(mut lease) = resumable_selection(db, now, true, &mut recovered_optional)? {
        if let Some(card) = singleton {
            anyhow::ensure!(lease.kind == "opening" && lease.card == card, Preparing);
            let (plan, prepared): (String, String) = db.query_row(
                "SELECT plan,opening_prepared FROM queue_opening_pass WHERE singleton=1 AND work=?1 AND cursor=1",
                [lease.work],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let mut payload = decoded_opening_payload(&plan, &prepared).ok_or(Preparing)?;
            payload.retain_first(card)?;
            let (plan, prepared) = payload.encode()?;
            db.execute(
                "UPDATE queue_opening_pass SET plan=?2,opening_prepared=?3 WHERE singleton=1 AND work=?1 AND cursor=1",
                (lease.work, plan, prepared),
            )?;
            lease.opening_pass = Some(payload.into());
        }
        return Ok(Some(lease));
    }
    db.execute_batch("SAVEPOINT queue_select")?;
    let mut rejected_head = None;
    let selected = (|| {

        // A withdrawn/replaced target cannot strand the single Queue lease.
        // This is addressed Queue/content validation, never a Study-state check.
        db.execute("DELETE FROM queue_issued", [])?;
        anyhow::ensure!(prepared(db)?, Preparing);
        let key = daily_store::day_at(now)?;
        let mut skipped_captures = 0usize;
        loop {
            let head = if singleton.is_some() {
                valid_order_head(db, &key)?
            } else {
                daily_store::order::head(db, &key)?
            };
            let Some(entry) = head else {
                if recovered_optional || skipped_captures>0 { return Err(RecoveredQueueSelection.into()); }
                return Ok(None);
            };
            if let Some(card) = singleton {
                anyhow::ensure!(entry.kind == "opening" && entry.card == card, Preparing);
            }
            let game = entry.ordinal == daily_store::order::GAME_ORDINAL;
            if entry.kind == "opening" {
                let data = entry.opening_pass.as_deref().unwrap_or_default();
                let (prepared, fallback) = match daily_store::order::opening_content(db, &entry, singleton.is_some()) {
                    Ok(content) => content,
                    Err(error) if error.is::<Preparing>() && game => {
                        daily_store::order::discard_game_entry(db, &entry)?;
                        continue;
                    }
                    Err(error) if error.is::<Preparing>() => {
                        rejected_head = Some(entry);
                        return Err(error);
                    }
                    Err(error) => return Err(error),
                };
                let mut payload = decoded_opening_payload(data, &prepared).filter(|payload| {
                    let first = &payload.pass.members[0];
                    first.matches(&entry) && first.game.is_some() == game
                        && (!game || payload.pass.members.len() == 1)
                });
                let mut trimmed = None;
                if !game && (singleton.is_some() || payload.is_none()) {
                    let fallback = if singleton.is_some() {
                        fallback
                    } else {
                        daily_store::order::opening_content(db, &entry, true)?.1
                    };
                    let single = fallback.as_deref()
                        .and_then(|raw| {
                            let (plan, prepared): (String, String) = serde_json::from_str(raw).ok()?;
                            decoded_opening_payload(&plan, &prepared)
                        })
                        .filter(|payload| {
                            payload.pass.members.len() == 1
                                && prepared_first(payload).is_some_and(|first| {
                                    first.game.is_none() && first.matches(&entry)
                                })
                        });
                    if single.is_some() {
                        payload = single;
                    }
                    let encoded = payload.as_mut().and_then(|payload| {
                        payload.retain_first(&entry.card).ok()?;
                        payload.encode().ok()
                    });
                    if encoded.is_none() {
                        payload = None;
                    }
                    trimmed = encoded;
                }
                let Some(payload) = payload else {
                    if game {
                        daily_store::order::discard_game_entry(db, &entry)?;
                        continue;
                    }
                    rejected_head = Some(entry);
                    return Err(Preparing.into());
                };
                let (data, prepared) = trimmed.as_ref()
                    .map_or((data, prepared.as_str()), |(plan, content)| (plan.as_str(), content.as_str()));
                let pass = &payload.pass;
                let first = &pass.members[0];
                let single = pass.members.len() == 1 && pass.focus.is_none() && first.game.is_none();
                let selected = if !opening_pass_allowed(db, pass, first)? {
                    None
                } else if first.opening_retry.is_some() {
                    let selected = issue_opening_retry(db, first, now)?;
                    if single && selected.is_some() {
                        daily_store::order::advance(db, &key, &entry)?;
                    }
                    selected
                } else if single {
                    daily_store::commit_slot(db, &entry.card, now)?;
                    let selected = issue(db, &entry, now, None, false)?;
                    daily_store::order::advance(db, &key, &entry)?;
                    Some(selected)
                } else {
                    issue_pass_member(
                        db,
                        &key,
                        first,
                        now,
                        pass.exhausted_focus_repeat && pass.members.len() == 1,
                        pass.focus.as_deref(),
                    )?
                };
                let Some(mut selected) = selected else {
                    if game {
                        daily_store::order::discard_game_entry(db, &entry)?;
                        continue;
                    }
                    rejected_head = Some(entry);
                    return Err(Preparing.into());
                };
                db.execute(
                    "INSERT INTO queue_opening_pass(singleton,day,work,plan,cursor,opening_prepared)
                     VALUES(1,?1,?2,?3,1,?4)
                     ON CONFLICT(singleton) DO UPDATE SET day=excluded.day,work=excluded.work,
                       plan=excluded.plan,cursor=excluded.cursor,opening_prepared=excluded.opening_prepared",
                    (&key, selected.work, data, prepared),
                )?;
                if !single {
                    daily_store::order::advance(db, &key, &entry)?;
                }
                selected.opening_pass = Some(payload.into());
                return Ok(Some(selected));
            }
            if game {
                daily_store::order::discard_game_entry(db, &entry)?;
                continue;
            }
            db.execute_batch("SAVEPOINT tactic_issue")?;
            let attempt = (|| {
                if entry.recall_generation.is_none() && !is_immediate_priority(entry.pending_after) {
                    daily_store::commit_slot(db, &entry.card, now)?;
                }
                issue(db, &entry, now, None, entry.recall_generation.is_some())
            })();
            let selected = match attempt {
                Ok(selected) => { db.execute_batch("RELEASE tactic_issue")?; selected }
                Err(error) if error.is::<Preparing>() || (entry.recall_generation.is_some() && error.is::<RecallValidationUnavailable>()) => {
                    db.execute_batch("ROLLBACK TO tactic_issue; RELEASE tactic_issue")?;
                    let captured: bool = db.query_row(
                        "SELECT coalesce(tactic_source='captured',0) FROM prepared_queue WHERE card_id=?1",
                        [&entry.card], |row| row.get(0),
                    ).optional()?.unwrap_or(false);
                    if !captured { return Err(error); }
                    if entry.ordinal == daily_store::order::RECALL_ORDINAL {
                        daily_store::order::advance(db, &key, &entry)?;
                    } else {
                        ensure!(db.execute(
                            "UPDATE study_order_state SET cursor=cursor+1 WHERE singleton=1
                             AND head=?1 AND cursor=?2 AND day=?3 AND basis=revision",
                            (&entry.generation,&entry.ordinal,&key),
                        )? == 1, Preparing);
                    }
                    if skipped_captures == 0 { mark_capture_readiness_dirty(db)?; }
                    skipped_captures += 1;
                    if skipped_captures >= 8 { return Err(RecoveredQueueSelection.into()); }
                    continue;
                }
                Err(error) => { db.execute_batch("ROLLBACK TO tactic_issue; RELEASE tactic_issue")?; return Err(error); }
            };
            daily_store::order::advance(db, &key, &entry)?;
            return Ok(Some(selected));
        }
    })();
    match selected {
        Ok(selected) => {
            db.execute_batch("RELEASE queue_select")?;
            Ok(selected)
        }
        Err(error) => {
            if error.is::<RecoveredQueueSelection>() {
                db.execute_batch("RELEASE queue_select")?;
                return Err(error);
            }
            db.execute_batch("ROLLBACK TO queue_select; RELEASE queue_select")?;
            if let Some(entry) = rejected_head {
                daily_store::order::invalidate_head(db, &entry)?;
                return Err(RecoveredQueueSelection.into());
            }
            Err(error)
        }
    }
}

#[cfg(test)]
pub(crate) fn issue_predecessor_opening(db: &Connection, now: i64) -> Result<Selected> {
    let day = daily_store::day_at(now)?;
    let head = daily_store::order::head(db, &day)?.unwrap();
    assert_eq!(head.kind, "opening");
    assert!(head.opening_pass.is_none());
    daily_store::commit_slot(db, &head.card, now)?;
    let selected = issue(db, &head, now, None, false)?;
    daily_store::order::advance(db, &day, &head)?;
    Ok(selected)
}

/// An explicit Tactics request. Ordinary Next still consumes the daily order.
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TacticSource {
    Captured,
    Games,
}

// This command uses the current, transactionally maintained Queue projection.
// It has no access to catalog payloads, Games state or the daily lane policy.
pub(crate) fn select_tactic(
    db: &Connection,
    now: i64,
    source: TacticSource,
) -> Result<Option<Selected>> {
    let mut recovered_optional=false;
    if let Some(current) = resumable_selection(db, now, false, &mut recovered_optional)? {
        return Ok(Some(current));
    }
    anyhow::ensure!(prepared(db)?, Preparing);
    let day = daily_store::day_at(now)?;
    let game_start = daily_store::game_puzzle_start(&day)?;
    if matches!(source, TacticSource::Captured) {
        let recall = db.query_row(
            "SELECT w.card,w.availability,w.schedule,w.recall_generation,s.head,s.cursor,
                    w.pending_after,w.pending_accepted_at,w.obligation,w.affects_kind_order
             FROM queue_capture_recall_window_state s
             JOIN study_order_state o ON o.singleton=1 AND o.revision=s.basis AND o.basis=o.revision AND o.head IS NOT NULL AND o.day=s.day
             JOIN queue_state q ON q.singleton=1 AND q.capture_refresh_generation=s.recovery_generation
             JOIN queue_capture_recall_window w ON (w.generation,w.ordinal)=(s.head,s.cursor)
             WHERE s.singleton=1 AND s.day=?1 AND s.cursor<s.size
               AND s.change_generation=s.published_generation AND (s.next_due IS NULL OR s.next_due>?2)",
            (&day,now), |row| Ok((row.get::<_,String>(0)?,row.get::<_,i64>(1)?,row.get::<_,i64>(2)?,
                row.get::<_,Option<i64>>(3)?,row.get::<_,i64>(4)?,row.get::<_,i64>(5)?,
                row.get::<_,Option<i64>>(6)?,row.get::<_,Option<i64>>(7)?,row.get::<_,Option<i64>>(8)?,row.get::<_,bool>(9)?)),
        ).optional()?;
        if let Some((card,availability,schedule,recall_generation,head,cursor,pending_after,pending_accepted_at,obligation,affects_kind_order)) = recall {
            let entry = daily_store::order::Entry {
                card, kind:"tactic".into(), availability, schedule, affects_kind_order,
                balance:None, pending_after, pending_accepted_at, obligation,
                opening_retry:None, recall_generation,
                generation:0, ordinal:0, opening_pass:None, opening_prepared:None, opening_singleton:None,
            };
            db.execute_batch("SAVEPOINT captured_source_issue")?;
            let attempted = (|| {
                if entry.recall_generation.is_none() && !is_immediate_priority(entry.pending_after) {
                    daily_store::commit_slot(db, &entry.card, now)?;
                }
                issue(db, &entry, now, None, entry.recall_generation.is_some())
            })();
            let selected = match attempted {
                Ok(selected) => { db.execute_batch("RELEASE captured_source_issue")?; selected }
                Err(error) if error.is::<Preparing>() || error.is::<RecallValidationUnavailable>() => {
                    db.execute_batch("ROLLBACK TO captured_source_issue; RELEASE captured_source_issue")?;
                    mark_capture_readiness_dirty(db)?;
                    return Err(RecoveredQueueSelection.into());
                }
                Err(error) => { db.execute_batch("ROLLBACK TO captured_source_issue; RELEASE captured_source_issue")?; return Err(error); }
            };
            ensure!(db.execute(
                "UPDATE queue_capture_recall_window_state SET cursor=cursor+1
                 WHERE singleton=1 AND head=?1 AND cursor=?2", (head,cursor),
            )? == 1, Preparing);
            mark_capture_readiness_dirty(db)?;
            return Ok(Some(selected));
        }
    }
    if matches!(source, TacticSource::Games) {
        let head = db.query_row(
            "SELECT w.card,w.availability,w.schedule,w.due,s.head,s.cursor
             FROM queue_games_window_state s JOIN study_order_state o ON o.singleton=1 AND o.revision=s.basis AND o.basis=o.revision AND o.head IS NOT NULL AND o.day=s.day
             JOIN daily_clock d ON d.singleton=1 AND d.personal_tactics=s.source_generation
             JOIN queue_games_window w ON (w.generation,w.ordinal)=(s.head,s.cursor)
             WHERE s.singleton=1 AND s.day=?1 AND s.cursor<s.size AND (s.next_due IS NULL OR s.next_due>?2)",
            (&day,now), |row| Ok((row.get::<_,String>(0)?,row.get::<_,i64>(1)?,row.get::<_,i64>(2)?,row.get::<_,bool>(3)?,row.get::<_,i64>(4)?,row.get::<_,i64>(5)?)),
        ).optional()?;
        if let Some((card,availability,schedule,due,head,cursor)) = head {
            let valid: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM prepared_queue WHERE card_id=?1 AND active=1 AND reserved=0
                  AND tactic_source='games' AND tactic_hold_until IS NULL AND game_played_day BETWEEN ?2 AND ?3
                  AND availability_version=?4 AND schedule_version=?5 AND
                  CASE WHEN ?6 THEN due_at<=?7 ELSE due_at IS NULL END)",
                (&card,&game_start,&day,availability,schedule,due,now), |row| row.get(0),
            )?;
            if !valid {
                db.execute("UPDATE queue_games_window_state SET scan_pending=1,retry_at=0 WHERE singleton=1", [])?;
                return Err(RecoveredQueueSelection.into());
            }
            let entry = daily_store::order::Entry { card,kind:"tactic".into(),availability,schedule,
                affects_kind_order:due,balance:None,pending_after:None,pending_accepted_at:None,obligation:None,
                opening_retry:None,recall_generation:None,generation:0,ordinal:0,opening_pass:None,
                opening_prepared:None,opening_singleton:None };
            db.execute_batch("SAVEPOINT games_source_issue")?;
            let attempted = (|| {
                daily_store::commit_slot(db, &entry.card, now)?;
                issue(db, &entry, now, None, false)
            })();
            let selected = match attempted {
                Ok(selected) => { db.execute_batch("RELEASE games_source_issue")?; selected }
                Err(error) if error.is::<Preparing>() => {
                    db.execute_batch("ROLLBACK TO games_source_issue; RELEASE games_source_issue")?;
                    db.execute("UPDATE queue_games_window_state SET scan_pending=1,retry_at=0 WHERE singleton=1", [])?;
                    return Err(RecoveredQueueSelection.into());
                }
                Err(error) => { db.execute_batch("ROLLBACK TO games_source_issue; RELEASE games_source_issue")?; return Err(error); }
            };
            ensure!(db.execute("UPDATE queue_games_window_state SET cursor=cursor+1,scan_pending=1,retry_at=0 WHERE singleton=1 AND head=?1 AND cursor=?2", (head,cursor))?==1,Preparing);
            return Ok(Some(selected));
        }
        let ready: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM queue_games_window_state s JOIN study_order_state o ON o.singleton=1 AND o.basis=o.revision AND o.head IS NOT NULL AND o.day=s.day
             JOIN daily_clock d ON d.singleton=1 AND d.personal_tactics=s.source_generation
             WHERE s.singleton=1 AND s.day=?1 AND s.basis=o.revision AND s.scan_pending=0
               AND (s.next_due IS NULL OR s.next_due>?2))", (&day,now), |row|row.get(0),
        )?;
        ensure!(ready, Preparing);
        return Ok(None);
    }
    if matches!(source, TacticSource::Captured) {
        let ready: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM queue_capture_recall_window_state s JOIN study_order_state o ON o.singleton=1 AND o.basis=o.revision AND o.head IS NOT NULL AND o.day=s.day
             JOIN queue_state q ON q.singleton=1 AND q.capture_refresh_generation=s.recovery_generation
             WHERE s.singleton=1 AND s.day=?1 AND s.basis=o.revision AND s.scan_pending=0
               AND s.change_generation=s.published_generation AND (s.next_due IS NULL OR s.next_due>?2))", (&day,now), |row|row.get(0),
        )?;
        ensure!(ready, Preparing);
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
    let (captured,games): (bool,bool) = db.query_row(
        "SELECT coalesce(max(tactic_source='captured'),0),coalesce(max(tactic_source='games'),0) FROM (
           SELECT tactic_source FROM prepared_queue INDEXED BY prepared_tactic_backlog_expiry
           WHERE tactic_hold_until<=?1 ORDER BY tactic_hold_until,card_id LIMIT 32)",
        [day], |row|Ok((row.get(0)?,row.get(1)?)),
    )?;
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
        if captured { mark_capture_readiness_dirty(db)?; }
        if games { db.execute("UPDATE queue_games_window_state SET scan_pending=1,retry_at=0 WHERE singleton=1", [])?; }
    }
    Ok(())
}

fn pass_member_current(
    db: &Connection,
    day: &str,
    member: &opening_pass::Member,
    exhausted_focus_repeat: bool,
    focus: Option<&str>,
) -> Result<bool> {
    if let Some(after) = member.pending_after.filter(|_| !exhausted_focus_repeat) {
        let selected: i64 = db.query_row(
            "SELECT selected FROM queue_state WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        if selected < after {
            return Ok(false);
        }
    }
    let current = match &member.game {
        Some(work) => daily_store::game_openings::current(db, day, member, work)?,
        None => match opening_pass::member_current(db, day, member, focus) {
            Err(error) if error.is::<Preparing>() => false,
            result => result?,
        },
    };
    Ok(current && opening_current(db, &member.card)?)
}

fn issue_pass_member(
    db: &Connection,
    day: &str,
    member: &opening_pass::Member,
    now: i64,
    exhausted_focus_repeat: bool,
    focus: Option<&str>,
) -> Result<Option<Selected>> {
    if !pass_member_current(db, day, member, exhausted_focus_repeat, focus)? {
        return Ok(None);
    }
    let entry = daily_store::order::Entry {
        card: member.card.clone(),
        kind: "opening".to_owned(),
        availability: member.availability,
        schedule: member.schedule,
        affects_kind_order: member.game.is_none(),
        balance: None,
        pending_after: member.pending_after,
        pending_accepted_at: member.pending_accepted_at,
        obligation: member.obligation,
        opening_retry: member.opening_retry,
        recall_generation: None,
        generation: 0,
        ordinal: 0,
        opening_pass: None,
        opening_prepared: None,
        opening_singleton: None,
    };
    if member.game.is_none() || !member.introduction {
        daily_store::commit_slot(db, &member.card, now)?;
    }
    let selected = issue(db, &entry, now, focus, member.game.is_some())?;
    if let Some(work) = &member.game {
        daily_store::game_openings::reserve(db, selected.work, member, work)?;
    }
    Ok(Some(selected))
}

fn game_offer_current(
    db: &Connection,
    day: &str,
    entry: &daily_store::order::Entry,
) -> Result<bool> {
    let Some(data) = entry.opening_pass.as_deref() else {
        return Ok(false);
    };
    let (prepared, _) = match daily_store::order::opening_content(db, entry, false) {
        Ok(content) => content,
        Err(error) if error.is::<Preparing>() => return Ok(false),
        Err(error) => return Err(error),
    };
    let Some(opening_pass::Payload { pass, .. }) = decoded_opening_payload(data, &prepared) else {
        return Ok(false);
    };
    if pass.members.len() != 1 {
        return Ok(false);
    }
    let Some(member) = pass.members.first()
        .filter(|member| member.game.is_some() && member.matches(entry))
    else {
        return Ok(false);
    };
    if !opening_pass_allowed(db, &pass, member)? {
        return Ok(false);
    }
    pass_member_current(db, day, member, false, pass.focus.as_deref())
}

// A stale optional offer can mask the ordinary head, including after a
// hydration rollback restores the optional row. Check its addressed versions,
// then discard and read behind at most one optional offer.
fn valid_order_head(db: &Connection, day: &str) -> Result<Option<daily_store::order::Entry>> {
    let head = daily_store::order::head(db, day)?;
    if let Some(entry) = &head
        && entry.ordinal == daily_store::order::GAME_ORDINAL
        && !game_offer_current(db, day, entry)?
    {
        daily_store::order::discard_game_entry(db, entry)?;
        return daily_store::order::head(db, day);
    }
    Ok(head)
}

fn expire_opening_retry_deferrals(db: &Connection) -> Result<()> {
    db.execute("UPDATE study_order_retry_state SET epoch=epoch+1 WHERE singleton=1", [])?;
    Ok(())
}

/// Fence the prepared order when an accepted checkpoint changes eligibility.
pub(crate) fn invalidate_opening_retry_order(db: &Connection) -> Result<()> {
    expire_opening_retry_deferrals(db)?;
    db.execute(
        "UPDATE study_order_state SET revision=revision+1
         WHERE singleton=1 AND (basis=revision OR captured_revision=revision)",
        [],
    )?;
    Ok(())
}

/// Track an opaque accepted Study attempt until its required Learning intake settles.
/// The application composition validates the accepted identity in the same transaction.
pub(crate) fn track_capture_intake(db: &Connection, attempt: i64) -> Result<()> {
    ensure!(attempt>0, "Invalid accepted intake identity");
    db.execute("INSERT OR IGNORE INTO queue_capture_intake_tracking(attempt) VALUES(?1)",[attempt])?;
    Ok(())
}

/// Release only the settled accepted identity; replay is a no-op.
pub(crate) fn finish_capture_intake_tracking(db: &Connection, attempt: i64) -> Result<()> {
    ensure!(attempt>0, "Invalid accepted intake identity");
    db.execute("DELETE FROM queue_capture_intake_tracking WHERE attempt=?1",[attempt])?;
    Ok(())
}

/// Accepted completion invalidates only disposable captured readiness; it
/// does not invalidate the currently usable ordinary Study order.
pub(crate) fn mark_capture_readiness_dirty(db: &Connection) -> Result<()> {
    db.execute(
        "UPDATE queue_state SET capture_refresh_generation=capture_refresh_generation+1 WHERE singleton=1",
        [],
    )?;
    Ok(())
}

/// A resolved route gate makes its suffix eligible again. A prepared pass
/// already presents that suffix without waiting for another build.
pub(crate) fn finish_opening_retry(db: &Connection, work: i64) -> Result<()> {
    let continuable = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM queue_opening_pass p
           JOIN queue_issued q ON q.work=p.work
           WHERE p.singleton=1 AND q.work=?1 AND q.opening_retry IS NOT NULL
             AND p.cursor < json_array_length(p.plan,'$.members'))",
        [work], |row| row.get::<_, bool>(0),
    )?;
    if !continuable {
        invalidate_opening_retry_order(db)?;
    } else {
        expire_opening_retry_deferrals(db)?;
        db.execute(
            "INSERT INTO study_order_witness_progress(singleton,generation)
             SELECT 1,head FROM study_order_state WHERE singleton=1 AND head IS NOT NULL
             ON CONFLICT(singleton) DO UPDATE SET generation=excluded.generation",
            [],
        )?;
    }
    Ok(())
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
    let Ok(plan) = serde_json::from_str::<opening_pass::Pass>(&plan) else {
        return Ok(None);
    };
    let Some(member) = plan
        .members
        .get(cursor)
        .filter(|member| member.card == card)
    else {
        return Ok(None);
    };
    if !opening_pass_allowed(db, &plan, member)? {
        return Ok(None);
    }
    // Only the first member has a lease. Every continuation must consume
    // the current published head, including passes saved by older releases.
    let head = match valid_order_head(db, &day) {
        Ok(Some(entry)) if member.matches(&entry) => entry,
        Ok(_) => return Ok(None),
        Err(error) if error.is::<Preparing>() => return Ok(None),
        Err(error) => return Err(error),
    };
    let Ok(current) = head.opening_pass.as_deref().map(serde_json::from_str::<opening_pass::Pass>)
        .transpose() else { return Ok(None) };
    let current_game = current.as_ref().and_then(|pass| pass.members.first())
        .and_then(|member| member.game.as_ref());
    if current_game != member.game.as_ref() {
        return Ok(None);
    }
    let Some(selected) = issue_pass_member(db, &day, member, now, false, plan.focus.as_deref())?
    else {
        return Ok(None);
    };
    daily_store::order::advance(db, &day, &head)?;
    db.execute(
        "UPDATE queue_opening_pass SET cursor=cursor+1,work=?1 WHERE singleton=1",
        [selected.work],
    )?;
    Ok(Some(selected.work))
}

/// Release exactly the addressed lease. An interrupted exercise is pending
/// Queue work again, so its next presentation is identical to every other source.
/// An unfinished target waits for one other actual selection when available.
/// A one-shot Capture offer returns to its regular source backlog on close.
/// Completion cannot clear a newer retry obligation saved during assessment.
pub fn finish(db: &Connection, work: i64, completed: bool, now: i64) -> Result<()> {
    db.execute_batch("SAVEPOINT queue_finish")?;
    let result = (|| {
        let issued = db.query_row(
            "SELECT kind,card_id FROM queue_issued WHERE work=?1", [work],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        ).optional()?;
        let refresh_card = issued.as_ref().map(|(_,card)| card.clone());
        let lease = if let Some((kind, card)) = issued {
            let mut game = false;
            let mut retry = false;
            if kind == "opening" {
                game = daily_store::game_openings::finish(db, work, &card, completed)?;
                if !completed && !game {
                    retry = db.query_row(
                        "SELECT opening_retry IS NOT NULL FROM queue_issued WHERE work=?1",
                        [work], |r| r.get(0),
                    )?;
                }
            }
            if retry && !completed {
                invalidate_opening_retry_order(db)?;
            }
            (!game && !retry && !completed).then_some((kind, card))
        } else {
            None
        };
        if let Some((kind, card)) = lease
            && (kind != "opening" || opening_current(db, &card)?)
        {
            let spaced = "(SELECT selected+1 FROM queue_state WHERE singleton=1)";
            let (column, immediate, after, recovery_guard) = if kind == "tactic" {
                (",immediate", ",q.immediate",
                    format!("CASE q.immediate WHEN 1 THEN {GAME_PUZZLE_MISS_PRIORITY} ELSE {spaced} END"),
                    format!(" AND q.obligation IS NOT {CAPTURE_LEASE} AND q.recall_generation IS NULL"))
            } else {
                ("", "", spaced.to_owned(), String::new())
            };
            let inserted = db.execute(
                &format!("INSERT OR IGNORE INTO queue_pending(card_id,kind,availability,available_after,accepted_at,obligation{column})
                 SELECT q.card_id,q.kind,q.availability,{after},
                    ?2,q.obligation{immediate} FROM queue_issued q
                 CROSS JOIN prepared_queue p ON p.card_id=q.card_id
                 WHERE q.work=?1 AND p.active=1 AND p.availability_version=q.availability{recovery_guard}"),
                params![work, now],
            )?;
            if inserted != 0 && kind == "opening" {
                carry_opening_focus(db, &card, work)?;
            }
        }
        db.execute("DELETE FROM queue_issued WHERE work=?1", [work])?;
        if let Some(card) = refresh_card { refresh_capture_pending(db, &card)?; }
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

#[cfg(test)]
pub fn counts(db: &Connection, now: i64) -> Result<Option<serde_json::Value>> {
    daily_store::counts(db, now)
}

pub(crate) fn counts_with_intake(db: &Connection, now: i64, recall_updating: bool) -> Result<Option<serde_json::Value>> {
    daily_store::counts_with_intake(db, now, recall_updating)
}

pub(crate) fn opening_correction_count(
    db: &Connection,
    now: i64,
) -> Result<daily_store::game_openings::correction_count::Summary> {
    daily_store::game_openings::correction_count::read(db, now)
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
    refresh_capture_pending(db, card)?;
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
    // Captured rows can also restore one addressed eligibility and recall
    // projection. Keep trigger-inclusive work within the writer budget.
    const SEED_LIMIT: usize = 12;
    let ids = {
        let mut query = tx.prepare("SELECT id FROM cards WHERE id>?1 ORDER BY id LIMIT ?2")?;
        query
            .query_map((cursor, SEED_LIMIT), |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in &ids {
        seed_card(&tx, id, crate::catalog::study_available(&tx, id)?)?;
        restore_seeded_capture(&tx, id)?;
    }
    let complete = ids.len() < SEED_LIMIT;
    tx.execute(
        "UPDATE prepared_queue_state SET ready=?1,cursor=coalesce(?2,cursor) WHERE singleton=1",
        params![complete, ids.last()],
    )?;
    tx.commit()?;
    Ok(complete)
}

/// Background reseed restores the Queue-owned source facts for one addressed
/// captured target. This is never called by accepted foreground commands.
fn restore_seeded_capture(db: &Connection, card: &str) -> Result<()> {
    let captured = db.query_row("SELECT tactic_source='captured' FROM prepared_queue WHERE card_id=?1",
        [card], |row|row.get::<_,Option<bool>>(0)).optional()?.flatten().unwrap_or(false);
    if !captured { return Ok(()) }
    let covered: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM queue_capture_recall_coverage WHERE card=?1)",
        [card], |row|row.get(0))?;
    if !covered { return Ok(()) }
    db.execute("UPDATE queue_capture_recall SET
        availability=(SELECT availability_version FROM prepared_queue WHERE card_id=?1),
        schedule=(SELECT schedule_version FROM prepared_queue WHERE card_id=?1)
        WHERE card=?1 AND (availability IS NOT (SELECT availability_version FROM prepared_queue WHERE card_id=?1)
          OR schedule IS NOT (SELECT schedule_version FROM prepared_queue WHERE card_id=?1))", [card])?;
    db.execute("UPDATE prepared_queue SET
        capture_base_enabled=NOT EXISTS(SELECT 1 FROM queue_capture_recall WHERE card=?1),
        capture_pending_after=(SELECT available_after FROM queue_pending WHERE card_id=?1),
        capture_pending_accepted_at=(SELECT accepted_at FROM queue_pending WHERE card_id=?1),
        capture_pending_obligation=(SELECT obligation FROM queue_pending WHERE card_id=?1)
        WHERE card_id=?1", [card])?;
    mark_capture_readiness_dirty(db)?;
    Ok(())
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
    let (columns, due, rank, extras, joins, game_study_due_exempt) = match kind.as_deref() {
        Some("opening") => (
            ",opening_due_at",
            "CASE WHEN n.due_at IS NOT NULL AND (l.due_at IS NULL OR n.due_at<l.due_at)
                  THEN n.due_at ELSE l.due_at END",
            "o.rank",
            ",n.due_at",
            "LEFT JOIN opening_order o ON o.card_id=c.id
             LEFT JOIN opening_next_study_day n ON n.card=c.id AND n.version=c.answer_version",
            None,
        ),
        Some("tactic") => (
            ",tactic_source,tactic_hold_until,game_played_day,game_recency_exempt",
            "l.due_at",
            "NULL",
            ",CASE WHEN c.tactic_captured=1 THEN 'captured'
                   WHEN c.source_game_id IS NOT NULL AND c.source_ply IS NOT NULL THEN 'games' END,
             CASE WHEN h.card IS NOT NULL THEN coalesce(h.until_day,'~') END,g.played_day,?3",
            "LEFT JOIN study_card_holds h ON h.card=c.id
             LEFT JOIN game_puzzle_day g ON g.card=c.id",
            Some(crate::catalog::game_study_due_exempt(db, card)?),
        ),
        _ => return Ok(()),
    };
    let mut insert = db.prepare_cached(&format!(
        "INSERT OR IGNORE INTO prepared_queue(card_id,kind,active,due_at,rank,reserved,capture_order{columns})
         SELECT c.id,c.kind,?2,{due},{rank},EXISTS(SELECT 1 FROM queue_issued q WHERE q.card_id=c.id)
                OR EXISTS(SELECT 1 FROM queue_pending q WHERE q.card_id=c.id),c.capture_order{extras}
         FROM cards c
         LEFT JOIN learning l ON l.card_id=c.id {joins}
         WHERE c.id=?1",
    ))?;
    if let Some(exempt) = game_study_due_exempt {
        insert.execute((card, active, exempt))?;
    } else {
        insert.execute((card, active))?;
    }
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
        daily_store::prepare_required_test_day(db, now)
    }

    #[test]
    fn restart_refresh_changes_only_the_order_and_preserves_issued_work() -> Result<()> {
        let (directory, mut db, now) = fixture()?;
        tactic(&db, "first", Some(now - 60))?;
        tactic(&db, "second", Some(now - 60))?;
        prepare(&mut db, now)?;
        let issued = select(&db, now)?.expect("prepared review");
        let learning: i64 = db.query_row("SELECT count(*) FROM learning", [], |r| r.get(0))?;
        let revision: i64 = db.query_row(
            "SELECT revision FROM study_order_state WHERE singleton=1", [], |r| r.get(0),
        )?;
        drop(db);
        let mut db = Database::init(&directory.path().join("queue.sqlite3"))?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Read { table_name: "study_order_state", .. }
            | AuthAction::Update { table_name: "study_order_state", .. } => Authorization::Allow,
            _ => Authorization::Deny,
        }));
        let before = db.total_changes();
        invalidate_saved_order(&db)?;
        assert_eq!(db.total_changes() - before, 1, "refresh is one addressed write");
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert_eq!(db.query_row(
            "SELECT revision FROM study_order_state WHERE singleton=1", [], |r| r.get::<_, i64>(0),
        )?, revision + 1);
        assert!(db.query_row(
            "SELECT basis IS NULL AND captured_revision IS NULL AND required_stage IS NULL
                AND forecast_stage IS NULL FROM study_order_state WHERE singleton=1", [],
            |r| r.get::<_, bool>(0),
        )?);
        assert_eq!(select(&db, now)?, Some(issued.clone()), "the issued lease survives");
        finish(&db, issued.work, true, now)?;
        assert!(select(&db, now).unwrap_err().is::<Preparing>());
        daily_store::order::prepare_test(&mut db, now)?;
        let next = select(&db, now)?.expect("rebuilt successor");
        assert_ne!(next.card, issued.card);
        assert_eq!(db.query_row("SELECT count(*) FROM learning", [], |r| r.get::<_, i64>(0))?, learning);
        Ok(())
    }

    fn forbid_study(context: AuthContext<'_>) -> Authorization {
        match context.action {
            AuthAction::Read { table_name, .. }
            | AuthAction::Insert { table_name }
            | AuthAction::Update { table_name, .. }
            | AuthAction::Delete { table_name }
                if table_name == "study"
                    || table_name == "attempts"
                    || table_name == "study_work"
                    || table_name == "opening_pass_issued"
                    || table_name == "opening_command_archive"
                    || table_name == "opening_study_play_boundary"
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

    #[derive(Clone, Copy, Debug)]
    enum QueueOperation {
        Prepare,
        Address,
        Summary,
    }

    fn opening_queue_access(operation: QueueOperation, event: AuthContext<'_>) -> bool {
        use AuthAction::{Delete, Function, Insert, Read, Savepoint, Select, Transaction, Update};

        if !matches!(event.database_name, None | Some("main")) {
            return false;
        }
        // Both operations use Queue's projections and addressed Catalog
        // identities. Opening day preparation also reads bounded authored routes,
        // Learning availability and published rank state. SQLite checks foreign
        // keys on forecast_claim.day when preparing daily_day writes.
        match event.action {
            Read {
                table_name,
                column_name,
            } => match table_name {
                "active_cards" => {
                    matches!(column_name, "id")
                        || matches!(operation, QueueOperation::Prepare)
                            && matches!(
                                column_name,
                                "answers" | "color" | "kind" | "position_id" | "repertoire_id"
                            )
                }
                "cards" => {
                    // SQLite authorizes the full expanded view even when the
                    // consumer only requests its addressed identity column.
                    // Prepare also calls Catalog's issued-position check,
                    // which reads at most 256 FEN bytes for the addressed card.
                    matches!(
                        event.accessor,
                        Some("active_cards" | "catalog_visible_cards")
                    ) || matches!(
                        column_name,
                        "id" | "kind" | "retired" | "quarantined" | "color" | "repertoire_id"
                    ) || matches!(operation, QueueOperation::Prepare)
                        && matches!(column_name, "answers" | "answer_version" | "position_id" | "fen")
                    || matches!(operation, QueueOperation::Address) && column_name == "answer_version"
                }
                "current_opening_catalog_reply" => column_name == "card"
                    || matches!(operation, QueueOperation::Prepare | QueueOperation::Address)
                        && column_name == "epoch",
                "opening_route_miss" => matches!(operation, QueueOperation::Prepare | QueueOperation::Address)
                    && matches!(column_name, "line" | "version" | "route_epoch" | "ply" | "card" | "answer_version"
                        | "reply_epoch" | "assessment" | "after_completion" | "required_completions" | ""),
                "study_recent_completion" => matches!(operation, QueueOperation::Prepare | QueueOperation::Address)
                    && matches!(column_name, "card" | "completed"),
                "current_opening_route_pause" => matches!(operation, QueueOperation::Prepare | QueueOperation::Address)
                    && matches!(column_name, "line" | "version"),
                "openings" if event.accessor == Some("active_opening_route_identity") =>
                    matches!(operation, QueueOperation::Prepare | QueueOperation::Address)
                    && matches!(column_name, "id" | "repertoire_id" | "color"),
                "active_opening_route_identity" => matches!(operation, QueueOperation::Prepare | QueueOperation::Address)
                    && matches!(column_name, "id" | "epoch"),
                "opening_catalog_line" => matches!(operation, QueueOperation::Prepare)
                    || matches!(operation, QueueOperation::Address)
                        && event.accessor == Some("active_opening_route_identity")
                        && matches!(column_name, "repertoire" | "color" | "generation" | "line"),
                "study_order_retry_state" => matches!(operation, QueueOperation::Prepare | QueueOperation::Address)
                    && matches!(column_name, "singleton" | "epoch"),
                "study_order_retry_defer" => matches!(operation, QueueOperation::Prepare)
                    && matches!(column_name, "day" | "card" | "availability" | "schedule" | "authoring" | "epoch"),
                "opening_catalog_line_epoch" => (matches!(operation, QueueOperation::Prepare)
                    || matches!(operation, QueueOperation::Address)
                        && event.accessor == Some("active_opening_route_identity"))
                    && matches!(column_name, "repertoire" | "color" | "generation" | "line" | "epoch"),
                // These are private Queue records. Carryover and counts use
                // only the lease's identity and quota distinction.
                "opening_game_lease" => match operation {
                    QueueOperation::Prepare | QueueOperation::Summary => {
                        matches!(column_name, "work" | "introduction")
                    }
                    QueueOperation::Address => {
                        matches!(column_name, "singleton" | "work" | "goal" | "generation" | "introduction")
                    }
                },
                "opening_priority" => matches!(operation, QueueOperation::Address)
                    && matches!(column_name, "id" | "game_generation" | "state" | "target"),
                "forecast_claim" => {
                    matches!(operation, QueueOperation::Prepare) && column_name == "day"
                }
                "study_order_witness_progress" => {
                    matches!(operation, QueueOperation::Prepare)
                        && matches!(column_name, "singleton" | "generation")
                }
                "study_order_route_defer" => {
                    matches!(operation, QueueOperation::Prepare)
                        && matches!(column_name, "day" | "card" | "availability" | "schedule" | "authoring")
                }
                "opening_reply_line" => {
                    matches!(operation, QueueOperation::Prepare)
                        && matches!(column_name, "card" | "line")
                }
                "daily_new_unlock" => {
                    matches!(operation, QueueOperation::Prepare | QueueOperation::Summary)
                        && matches!(column_name, "generation" | "parent")
                }
                "catalog_visible_cards"
                | "daily_clock"
                | "daily_day"
                | "daily_due"
                | "daily_due_size"
                | "daily_new"
                | "daily_new_size"
                | "metadata"
                | "new_opening_settings"
                | "opening_catalog_head"
                | "opening_catalog_reply"
                | "opening_study_focus"
                | "prepared_queue"
                | "prepared_queue_state"
                | "queue_issued"
                | "queue_opening_pass"
                | "queue_pending"
                | "queue_state"
                | "study_card_holds"
                | "study_order_entry"
                | "study_order_state" => true,
                // Prepare binds its own bounded Catalog target IDs, never a stored
                // Study payload. Opening capture binds at most 64 IDs per page.
                "json_each" => {
                    matches!(operation, QueueOperation::Prepare) && column_name == "value"
                }
                "pending" => matches!(operation, QueueOperation::Summary), // counts CTE
                "active_opening_position"
                | "active_opening_routes"
                | "daily_new_stage"
                | "daily_opening_order"
                | "forecast_order_state"
                | "learning"
                | "openings" => {
                    matches!(operation, QueueOperation::Prepare)
                }
                _ => false,
            },
            Insert { table_name } => match operation {
                QueueOperation::Prepare => matches!(
                    table_name,
                    "daily_day" | "daily_new" | "daily_new_size" | "study_order_entry"
                    | "study_order_retry_defer" | "study_order_witness_progress"
                ),
                QueueOperation::Address => matches!(
                    table_name,
                    "queue_issued" | "queue_opening_pass" | "queue_pending"
                ),
                QueueOperation::Summary => false,
            },
            Update { table_name: "study_order_retry_state", column_name: "epoch" } =>
                matches!(operation, QueueOperation::Address),
            Update { table_name: "study_order_retry_defer", column_name } =>
                matches!(operation, QueueOperation::Prepare)
                    && matches!(column_name, "availability" | "schedule" | "authoring" | "epoch"),
            Update { table_name, .. } => match operation {
                QueueOperation::Prepare => matches!(
                    table_name,
                    "daily_clock"
                        | "daily_day"
                        | "daily_due_size"
                        | "daily_new_size"
                        | "prepared_queue_state"
                        | "study_order_state"
                ),
                QueueOperation::Address => matches!(
                    table_name,
                    "daily_day"
                        | "daily_due_size"
                        | "daily_new"
                        | "daily_new_size"
                        | "prepared_queue"
                        | "queue_opening_pass"
                        | "queue_state"
                        | "study_order_state"
                ),
                QueueOperation::Summary => false,
            },
            Delete { table_name } => match operation {
                QueueOperation::Prepare => {
                    matches!(
                        table_name,
                        "daily_due" | "daily_due_size" | "daily_new"
                        | "study_order_witness_progress"
                    )
                }
                QueueOperation::Address => matches!(
                    table_name,
                    "daily_due" | "daily_due_size" | "queue_issued" | "queue_pending" | "study_order_entry"
                ),
                QueueOperation::Summary => false,
            },
            Function {
                function_name: "coalesce" | "count",
            }
            | Select => true,
            Function {
                function_name: "row_number",
            }
            | Transaction { .. } => {
                matches!(operation, QueueOperation::Prepare)
            }
            Function {
                function_name: "octet_length",
            } => matches!(operation, QueueOperation::Prepare | QueueOperation::Summary),
            Function {
                function_name: "sum" | "json_valid" | "json_type",
            } => matches!(operation, QueueOperation::Summary),
            Savepoint { .. } => matches!(operation, QueueOperation::Address),
            _ => false,
        }
    }

    fn guard_queue_operation<T>(
        db: &mut Connection,
        operation: QueueOperation,
        run: impl FnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        use std::sync::{Arc, Mutex};

        let denials = Arc::new(Mutex::new(Vec::new()));
        let observed = denials.clone();
        db.flush_prepared_statement_cache();
        db.authorizer(Some(move |event: AuthContext<'_>| {
            if opening_queue_access(operation, event) {
                Authorization::Allow
            } else {
                observed.lock().unwrap().push(format!("{event:?}"));
                Authorization::Deny
            }
        }));
        let result = run(db);
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        let denials = denials.lock().unwrap();
        anyhow::ensure!(
            denials.is_empty(),
            "Unexpected {operation:?} SQL capability: {denials:?}"
        );
        result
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
                    "queue_pending" => &["accepted_at", "available_after", "card_id", "immediate", "obligation"],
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
                "daily_due" | "daily_due_size" | "queue_issued" | "queue_pending" | "study_order_entry"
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
        let issued: i64 = db.query_row(
            "SELECT obligation FROM queue_issued WHERE card_id='target'", [], |row| row.get(0),
        )?;
        assert_eq!(issued, 42);
        let pending: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM queue_pending WHERE card_id='target')", [], |row| row.get(0),
        )?;
        assert!(!pending);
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
        let (directory, db, now) = fixture()?;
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
        drop(db);
        let mut db = Database::init(&directory.path().join("queue.sqlite3"))?;
        guard_queue_operation(&mut db, QueueOperation::Prepare, |db| prepare(db, now))?;
        let selected = guard_queue_operation(&mut db, QueueOperation::Address, |db| {
            let selected = select(db, now)?.unwrap();
            assert_eq!(selected.kind, "opening");
            Ok(selected)
        })?;
        guard_queue_operation(&mut db, QueueOperation::Summary, |db| {
            assert_eq!(counts(db, now)?.unwrap()["new"], 2);
            Ok(())
        })?;

        // These probes use the same capability dispatcher as the real
        // Select and Summary above, with fresh SQLite statement preparation.
        for (operation, mut denied) in [
            (QueueOperation::Summary, vec![
                "SELECT generation FROM opening_catalog_line",
                "SELECT epoch FROM study_order_retry_state",
            ]),
            (QueueOperation::Address, vec![
                "SELECT line FROM opening_catalog_line",
                "SELECT drill_root FROM opening_catalog_line",
            ]),
        ] {
            denied.extend([
                "SELECT drill_path FROM opening_catalog_line",
                "SELECT epoch FROM study_order_retry_defer",
                "SELECT epoch FROM opening_catalog_line_epoch",
            ]);
            db.flush_prepared_statement_cache();
            db.authorizer(Some(move |event: AuthContext<'_>| {
                if opening_queue_access(operation, event) { Authorization::Allow } else { Authorization::Deny }
            }));
            for sql in denied {
                assert!(db.prepare(sql).is_err(), "{operation:?} unexpectedly allowed {sql}");
            }
            db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        }

        // A pending introduction stays pinned during a real replan. Its
        // existence comes from Queue's lease.
        guard_queue_operation(&mut db, QueueOperation::Prepare, |db| prepare(db, now))?;
        guard_queue_operation(&mut db, QueueOperation::Address, |db| {
            assert_eq!(select(db, now)?, Some(selected.clone()));
            finish(db, selected.work, false, now)
        })?;
        guard_queue_operation(&mut db, QueueOperation::Prepare, |db| {
            daily_store::order::prepare_test(db, now)
        })?;
        guard_queue_operation(&mut db, QueueOperation::Address, |db| {
            let released = select(db, now)?.unwrap();
            assert_eq!(released.card, selected.card);
            assert_ne!(released.work, selected.work);
            Ok(())
        })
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
    #[test]
    fn accepted_completion_uses_queue_projection_without_learning_private_reads() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("completion-authority.sqlite");
        let mut db = Database::init(&path)?;
        let fen = chess::fen(&chess::position("")?);
        for card in ["target", "other-a", "other-b", "other-c"] {
            db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers) VALUES(?1,'tactic',?1,'white',?2,?1,json_array('e2e4'))", (card,&fen))?;
        }
        crate::capture_recall::create_confirmation(&db, "target", "v1", 0, 3)?;
        let availability = crate::capture_recall::queue_availability(&crate::capture_recall::get(&db, "target")?.unwrap());
        sync_capture_recall(&db, &availability, true)?;
        while !seed_batch(&mut db)? {}
        let dataset = crate::db::dataset(&db)?;
        drop(db);
        // A fresh connection avoids preparation-time authorizer cache reuse.
        let mut db = Database::open(&path)?;
        let denied = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = denied.clone();
        db.authorizer(Some(move |context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name: "capture_recall" | "capture_recall_epoch" | "capture_recall_confirmed", .. } => {
                observed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        sync_capture_recall(&db, &availability, true)?;
        assert_eq!(denied.load(std::sync::atomic::Ordering::Relaxed), 0);
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        db.flush_prepared_statement_cache();
        let projection_denied = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = projection_denied.clone();
        db.authorizer(Some(move |context: AuthContext<'_>| {
            let forbidden = match context.action {
                AuthAction::Read { table_name, .. } | AuthAction::Insert { table_name }
                | AuthAction::Delete { table_name } | AuthAction::Update { table_name, .. } =>
                    matches!(table_name, "queue_capture_recall" | "queue_capture_recall_coverage" | "queue_capture_recall_window" | "queue_capture_recall_window_stage"),
                _ => false,
            };
            if forbidden {
                observed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Authorization::Deny
            } else { Authorization::Allow }
        }));
        for card in ["other-a", "other-b", "other-c"] {
            crate::study_store::issue(&db, Some((card,"tactic")))?;
            let attempt = crate::study_store::state(&db)?.unwrap();
            crate::review::answer(&mut db, crate::study::AnswerIntentV1 {
                attempt, dataset:dataset.clone(), action:crate::study::AnswerAction::Play("e2e4".into()),
            })?;
        }
        assert_eq!(denied.load(std::sync::atomic::Ordering::Relaxed), 0,
            "Accepted completion must not read Learning-private recall storage");
        assert_eq!(projection_denied.load(std::sync::atomic::Ordering::Relaxed), 0,
            "Unrelated accepted completion must not access captured projections");
        assert_eq!(crate::opening_retry::completion_basis(&db)?, 3);
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        Ok(())
    }

    #[test]
    fn accepted_intake_tracking_records_distinct_completions_and_replays_safely() -> Result<()> {
        let dir=tempfile::tempdir()?;
        let db=Database::init(&dir.path().join("intake-completion-clock.sqlite"))?;
        track_capture_intake(&db,42)?;
        track_capture_intake(&db,42)?;
        assert_eq!(db.query_row("SELECT capture_intake_pending FROM study_completion_clock WHERE singleton=1",[],|r|r.get::<_,i64>(0))?,1);
        for card in ["target","other-a","other-a","other-b","other-c"] {
            crate::opening_retry::completed(&db,card)?;
        }
        let recent=crate::opening_retry::recent(&db)?;
        assert_eq!(recent.iter().filter(|(card,_)|card!="target").count(),3);
        finish_capture_intake_tracking(&db,99)?;
        assert_eq!(db.query_row("SELECT capture_intake_pending FROM study_completion_clock WHERE singleton=1",[],|r|r.get::<_,i64>(0))?,1);
        finish_capture_intake_tracking(&db,42)?;
        finish_capture_intake_tracking(&db,42)?;
        assert_eq!(db.query_row("SELECT capture_intake_pending FROM study_completion_clock WHERE singleton=1",[],|r|r.get::<_,i64>(0))?,0);
        Ok(())
    }

    #[test]
    fn recall_projection_requires_an_addressed_tactic_queue_row() -> Result<()> {
        let dir=tempfile::tempdir()?;
        let db=Database::init(&dir.path().join("capture-address.sqlite"))?;
        let fact=crate::recall_availability::QueueAvailability {card:"missing".into(),version:"v1".into(),generation:1,
            completion_requirement:Some(crate::recall_availability::CompletionRequirement {after_completion:0,required:3})};
        assert!(sync_capture_recall(&db,&fact,true).is_err());
        for table in ["queue_capture_recall","queue_capture_recall_coverage"] {
            let sql=format!("SELECT count(*) FROM {table}");
            assert_eq!(db.query_row(&sql,[],|r|r.get::<_,i64>(0))?,0,"{table}");
        }
        Ok(())
    }

    #[test]
    fn unrelated_tactic_import_does_not_access_capture_queue_projections() -> Result<()> {
        let dir=tempfile::tempdir()?;
        for table in ["queue_capture_recall", "queue_capture_recall_coverage", "queue_capture_recall_window", "queue_games_window", "queue_capture_intake_tracking", "study_completion_clock.capture_intake_pending"] {
            let path=dir.path().join(format!("{table}.sqlite"));
            drop(Database::init(&path)?);
            let input=serde_json::from_value(serde_json::json!({"pgn":"1. h4 d5 2. h5 *"}))?;
            let plan=crate::tactic_import::fixture(input)?;
            let mut db=Database::open(&path)?;
            let denied=std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let observed=denied.clone();
            db.authorizer(Some(move |ctx:AuthContext<'_>| {
                let forbidden=match ctx.action {
                    AuthAction::Read {table_name:"study_completion_clock",column_name:"capture_intake_pending"}
                    | AuthAction::Update {table_name:"study_completion_clock",column_name:"capture_intake_pending"} => table=="study_completion_clock.capture_intake_pending",
                    AuthAction::Read {table_name,..} | AuthAction::Insert {table_name} | AuthAction::Delete {table_name} | AuthAction::Update {table_name,..} => table_name==table,
                    _=>false,
                };
                if forbidden { observed.fetch_add(1,std::sync::atomic::Ordering::Relaxed); Authorization::Deny } else { Authorization::Allow }
            }));
            let puzzle=crate::tactic_import::apply_authored(&mut db,&plan)
                .map_err(|e|anyhow::anyhow!("Unrelated tactic import accessed {table}: {e:#}"))?;
            assert_eq!(crate::catalog::capture_intake_fact(&db,&puzzle.id)?,crate::catalog::CaptureIntakeFact::Other);
            assert_eq!(denied.load(std::sync::atomic::Ordering::Relaxed),0,"{table}");
            db.authorizer(None::<fn(AuthContext<'_>)->Authorization>);
        }
        Ok(())
    }

    #[test]
    fn captured_empty_waits_for_enrollment_but_ready_work_does_not() -> Result<()> {
        let dir=tempfile::tempdir()?;
        let path=dir.path().join("captured-enrollment.sqlite");
        let mut db=Database::init(&path)?;
        let now=chrono::Utc::now().timestamp();
        while !seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db,now)?;
        daily_store::order::prepare_test(&mut db,now)?;
        daily_store::order::prepare_test_sources(&mut db,now)?;
        let request=|| crate::study::Next {after:None,dataset:None};
        let error=crate::review::next_requested(&mut db,(request(),Some(TacticSource::Captured))).err().ok_or_else(||anyhow::anyhow!("incomplete enrollment must prepare"))?;
        assert!(error.is::<Preparing>());
        db.execute("UPDATE capture_recall_backfill_state SET scan_done=1",[])?;
        assert!(crate::review::next_requested(&mut db,(request(),Some(TacticSource::Captured)))?.is_none());
        let command=crate::tactic_capture::Command::<crate::tactic_import::Input> {
            dataset:crate::db::dataset(&db)?,request:"00000000-0000-4000-8000-000000000021".into(),
            input:serde_json::from_value(serde_json::json!({"pgn":"1. e4 e5 2. Nf3 *"}))?,
        };
        let key=command.key("capture-pgn-v1")?;
        let plan=crate::tactic_import::fixture(command.input)?;
        let accepted=key.apply_with(&mut db,&plan,|tx,card|prepend_capture(tx,card,now))?;
        let card=accepted["id"].as_str().unwrap().to_owned();
        daily_store::order::prepare_test(&mut db,now)?;
        daily_store::order::prepare_test_sources(&mut db,now)?;
        drop(db);
        let mut db=Database::open(&path)?;
        db.authorizer(Some(|ctx:AuthContext<'_>| match ctx.action {
            AuthAction::Read {table_name:"capture_recall_backfill_state",..} => Authorization::Deny,
            _=>Authorization::Allow,
        }));
        let ready=crate::review::next_requested(&mut db,(request(),Some(TacticSource::Captured)))?
            .ok_or_else(||anyhow::anyhow!("ready capture must not wait for enrollment status"))?;
        assert_eq!(crate::study_store::test_attempt_card(&db,ready.attempt)?,card);
        db.authorizer(None::<fn(AuthContext<'_>)->Authorization>);
        Ok(())
    }

    #[test]
    fn dormant_intake_growth_does_not_slow_real_counts_or_captured_next() -> Result<()> {
        use std::sync::{Arc,atomic::{AtomicUsize,Ordering}};
        let dir=tempfile::tempdir()?;
        let mut db=Database::init(&dir.path().join("dormant-intake-budget.sqlite"))?;
        let now=chrono::Utc::now().timestamp();
        while !seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db,now)?;
        daily_store::order::prepare_test(&mut db,now)?;
        daily_store::order::prepare_test_sources(&mut db,now)?;
        db.execute("UPDATE capture_recall_backfill_state SET scan_done=1",[])?;
        fn measure(db:&mut Connection)->Result<(usize,usize)> {
            let steps=Arc::new(AtomicUsize::new(0));
            let seen=steps.clone();
            db.progress_handler(100,Some(move || {seen.fetch_add(100,Ordering::Relaxed); false}));
            let counts=crate::review::counts(db)?.unwrap();
            assert_eq!(counts["recall_updating"],false);
            let counts_steps=steps.swap(0,Ordering::Relaxed);
            let next=crate::review::next_requested(db,(crate::study::Next {after:None,dataset:None},Some(TacticSource::Captured)))?;
            assert!(next.is_none());
            let next_steps=steps.load(Ordering::Relaxed);
            db.progress_handler(0,None::<fn()->bool>);
            Ok((counts_steps,next_steps))
        }
        let small=measure(&mut db)?;
        let tx=db.transaction()?;
        {
            let mut insert=tx.prepare("INSERT INTO capture_recall_required_intake(attempt,card,dormant) VALUES(?1,?2,1)")?;
            for i in 1..=30000 {insert.execute((i,format!("dormant-{i}")))?;}
        }
        tx.commit()?;
        let large=measure(&mut db)?;
        assert!(large.0<=small.0+1000 && large.0<=20000,"counts VM steps grew from {small:?} to {large:?}");
        assert!(large.1<=small.1+1000 && large.1<=20000,"Captured Next VM steps grew from {small:?} to {large:?}");
        db.execute("INSERT INTO capture_recall_required_intake(attempt,card,dormant) VALUES(40000,'active',2)",[])?;
        assert_eq!(crate::review::counts(&mut db)?.unwrap()["recall_updating"],true);
        let error=crate::review::next_requested(&mut db,(crate::study::Next {after:None,dataset:None},Some(TacticSource::Captured))).err().ok_or_else(||anyhow::anyhow!("active unresolved intake must prepare"))?;
        assert!(error.is::<Preparing>());
        Ok(())
    }

    #[test]
    fn study_counts_report_required_intake_and_isolate_optional_failure() -> Result<()> {
        let dir=tempfile::tempdir()?;
        let path=dir.path().join("intake-summary.sqlite");
        let mut db=Database::init(&path)?;
        let now=chrono::Utc::now().timestamp();
        while !seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db,now)?;
        daily_store::order::prepare_test(&mut db,now)?;
        db.execute("UPDATE capture_recall_backfill_state SET scan_done=1",[])?;
        let complete=crate::review::counts(&mut db)?.unwrap();
        assert_eq!(complete["recall_updating"],false);
        db.execute("INSERT INTO capture_recall_required_intake(attempt,card,dormant) VALUES(1,'pending',1)",[])?;
        assert_eq!(crate::review::counts(&mut db)?.unwrap()["recall_updating"],false);
        db.execute("UPDATE capture_recall_required_intake SET dormant=0 WHERE attempt=1",[])?;
        assert_eq!(crate::review::counts(&mut db)?.unwrap()["recall_updating"],true);
        db.execute("DELETE FROM capture_recall_required_intake",[])?;
        db.execute("INSERT INTO capture_recall_publication_intake(card,dormant) VALUES('pending',1)",[])?;
        assert_eq!(crate::review::counts(&mut db)?.unwrap()["recall_updating"],true,
            "an active unresolved publication remains incomplete while dormant");
        db.execute("DELETE FROM capture_recall_publication_intake",[])?;
        drop(db);
        let mut db=Database::open(&path)?;
        db.authorizer(Some(|ctx:AuthContext<'_>| match ctx.action {
            AuthAction::Read {table_name:"capture_recall_backfill_state",..} => Authorization::Deny,
            _=>Authorization::Allow,
        }));
        let unknown=crate::review::counts(&mut db)?.unwrap();
        assert_eq!(unknown["recall_updating"],true);
        assert_eq!(unknown["recall_pending"],serde_json::json!({"at_least":0}));
        for field in ["new","reviews","immediate","captured","games"] { assert_eq!(unknown[field],complete[field],"{field}"); }
        db.authorizer(None::<fn(AuthContext<'_>)->Authorization>);
        Ok(())
    }

    #[test]
    fn unavailable_recall_priority_or_orphan_preserves_ready_study_and_recovers() -> Result<()> {
        for (orphan,ordinary_ready) in [(false,true),(true,true),(false,false),(true,false)] {
            let dir=tempfile::tempdir()?;
            let path=dir.path().join("unavailable-recall.sqlite");
            let mut db=Database::init(&path)?;
            let now=chrono::Utc::now().timestamp();
            let fen=chess::fen(&chess::position("")?);
            for card in ["capture","ordinary"] {
                if card=="ordinary" && !ordinary_ready { continue; }
                db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured) VALUES(?1,'tactic',?1,'white',?2,?1,json_array('e2e4'),?3)",(card,&fen,card=="capture"))?;
            }
            if ordinary_ready { db.execute("INSERT INTO learning VALUES('ordinary',2.5,3.5,?1,?2)",(now-172800,now-86400))?; }
            crate::capture_recall::create_confirmation(&db,"capture","v1",0,3)?;
            while !seed_batch(&mut db)? {}
            let obligation=crate::capture_recall::get(&db,"capture")?.unwrap();
            sync_capture_recall(&db,&crate::capture_recall::queue_availability(&obligation),true)?;
            for card in ["other-a","other-b","other-c"] {crate::opening_retry::completed(&db,card)?;}
            daily_store::prepare_test_day(&mut db,now)?;
            daily_store::order::prepare_test(&mut db,now)?;
            daily_store::order::prepare_test_sources(&mut db,now)?;
            assert!(db.query_row("SELECT EXISTS(SELECT 1 FROM study_order_entry WHERE recall_generation IS NOT NULL)",[],|row|row.get::<_,bool>(0))?);
            if orphan {
                let lease=select(&db,now)?.ok_or_else(||anyhow::anyhow!("expected recall lease"))?;
                assert_eq!(lease.card,"capture");
                assert!(crate::study_store::state(&db)?.is_none());
            }
            drop(db);
            let mut db=Database::open(&path)?;
            let denied=std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let seen=denied.clone();
            db.authorizer(Some(move |ctx:AuthContext<'_>| match ctx.action {
                AuthAction::Read {table_name:"queue_capture_recall" | "queue_capture_recall_coverage" | "queue_capture_recall_window_state",..}
                | AuthAction::Update {table_name:"queue_capture_recall_window_state",..}
                | AuthAction::Insert {table_name:"queue_capture_recall_window_state"}
                | AuthAction::Delete {table_name:"queue_capture_recall_window_state"} => {
                    seen.fetch_add(1,std::sync::atomic::Ordering::Relaxed); Authorization::Deny
                }
                _=>Authorization::Allow,
            }));
            let next=crate::review::next_at(&mut db,crate::study::Next {after:None,dataset:None},now);
            if ordinary_ready {
                let next=next?.ok_or_else(||anyhow::anyhow!("ordinary ready card must remain available"))?;
                assert_eq!(crate::study_store::test_attempt_card(&db,next.attempt)?,"ordinary");
            } else {
                let error=next.err().ok_or_else(||anyhow::anyhow!("unavailable recall must not report exhaustion"))?;
                assert!(error.is::<Preparing>());
            }
            assert!(denied.load(std::sync::atomic::Ordering::Relaxed)>0);
            db.authorizer(None::<fn(AuthContext<'_>)->Authorization>);
            assert!(db.query_row("SELECT q.capture_refresh_generation>s.recovery_generation FROM queue_state q JOIN queue_capture_recall_window_state s ON s.singleton=1 WHERE q.singleton=1",[],|row|row.get::<_,bool>(0))?);
            daily_store::order::prepare_test_sources(&mut db,now)?;
            assert!(db.query_row("SELECT EXISTS(SELECT 1 FROM study_order_state s JOIN study_order_entry e ON e.generation=s.head WHERE e.ordinal=?1 AND e.card='capture')",[daily_store::order::RECALL_ORDINAL],|row|row.get::<_,bool>(0))?,"recovery must republish the recall");
        }
        Ok(())
    }

    #[test]
    fn study_counts_use_queue_scalar_when_recall_projection_is_unavailable() -> Result<()> {
        let dir=tempfile::tempdir()?;
        let path=dir.path().join("recall-count-scalar.sqlite");
        let mut db=Database::init(&path)?;
        let now=chrono::Utc::now().timestamp();
        let fen=chess::fen(&chess::position("")?);
        db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured) VALUES('capture','tactic','capture','white',?1,'capture',json_array('e2e4'),1)",[fen])?;
        crate::capture_recall::create_confirmation(&db,"capture","v1",0,3)?;
        while !seed_batch(&mut db)? {}
        let obligation=crate::capture_recall::get(&db,"capture")?.unwrap();
        sync_capture_recall(&db,&crate::capture_recall::queue_availability(&obligation),true)?;
        daily_store::prepare_test_day(&mut db,now)?;
        daily_store::order::prepare_test(&mut db,now)?;
        db.execute("UPDATE capture_recall_backfill_state SET scan_done=1",[])?;
        drop(db);
        let mut db=Database::open(&path)?;
        db.authorizer(Some(|ctx:AuthContext<'_>| match ctx.action {
            AuthAction::Read {table_name:"queue_capture_recall",..} => Authorization::Deny,
            _=>Authorization::Allow,
        }));
        let counts=crate::review::counts(&mut db)?.unwrap();
        assert_eq!(counts["recall_pending"],1);
        assert_eq!(counts["recall_updating"],false);
        db.authorizer(None::<fn(AuthContext<'_>)->Authorization>);
        Ok(())
    }

    #[test]
    fn ordinary_study_build_and_next_do_not_read_captured_candidates() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("ordinary-no-capture-scan.sqlite");
        let mut db = Database::init(&path)?;
        let now = chrono::Utc::now().timestamp();
        let fen = chess::fen(&chess::position("")?);
        for card in ["capture", "ordinary"] {
            db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured) VALUES(?1,'tactic',?1,'white',?2,?1,json_array('e2e4'),?3)", (card,&fen,card=="capture"))?;
        }
        db.execute("INSERT INTO learning VALUES('ordinary',2.5,3.5,?1,?2)", (now-172800,now-86400))?;
        crate::capture_recall::create_confirmation(&db,"capture","v1",0,3)?;
        while !seed_batch(&mut db)? {}
        let obligation = crate::capture_recall::get(&db,"capture")?.unwrap();
        sync_capture_recall(&db,&crate::capture_recall::queue_availability(&obligation),true)?;
        for card in ["other-a","other-b","other-c"] { crate::opening_retry::completed(&db,card)?; }
        daily_store::prepare_test_day(&mut db,now)?;
        drop(db);
        let mut db = Database::open(&path)?;
        let denied=std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed=denied.clone();
        db.authorizer(Some(move |ctx:AuthContext<'_>| match ctx.action {
            AuthAction::Read {table_name:"queue_capture_recall" | "queue_capture_recall_coverage",..} => {
                observed.fetch_add(1,std::sync::atomic::Ordering::Relaxed); Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        daily_store::order::prepare_test(&mut db,now)?;
        let next=crate::review::next_at(&mut db,crate::study::Next {after:None,dataset:None},now)?
            .ok_or_else(||anyhow::anyhow!("ordinary ready card must remain available"))?;
        assert_eq!(crate::study_store::test_attempt_card(&db,next.attempt)?,"ordinary");
        assert_eq!(denied.load(std::sync::atomic::Ordering::Relaxed),0);
        db.authorizer(None::<fn(AuthContext<'_>)->Authorization>);
        Ok(())
    }

    #[test]
    fn focused_study_fences_orphan_recall_lease_without_blocking_captured_practice() -> Result<()> {
        let dir=tempfile::tempdir()?;
        let mut db=Database::init(&dir.path().join("focused-orphan-recall.sqlite"))?;
        let now=chrono::Utc::now().timestamp();
        let day=daily_store::day_at(now)?;
        while !seed_batch(&mut db)? {}
        let command=crate::tactic_capture::Command::<crate::tactic_import::Input> {
            dataset:crate::db::dataset(&db)?,request:"00000000-0000-4000-8000-000000000023".into(),
            input:serde_json::from_value(serde_json::json!({"pgn":"1. e4 e5 2. Nf3 *"}))?,
        };
        let key=command.key("capture-pgn-v1")?;
        let plan=crate::tactic_import::fixture(command.input)?;
        let receipt=key.apply_with(&mut db,&plan,|tx,card|prepend_capture(tx,card,now))?;
        let card=receipt["id"].as_str().unwrap().to_owned();
        let introduction=crate::capture_recall::get(&db,&card)?.unwrap();
        let obligation=crate::capture_recall::begin_confirmation(&db,&introduction,0,3)?.unwrap();
        sync_capture_recall(&db,&crate::capture_recall::queue_availability(&obligation),true)?;
        cancel_capture_introduction(&db,&card)?;
        for other in ["other-a","other-b","other-c"] {crate::opening_retry::completed(&db,other)?;}
        daily_store::prepare_test_day(&mut db,now)?;
        daily_store::order::prepare_test(&mut db,now)?;
        daily_store::order::prepare_test_sources(&mut db,now)?;
        assert_eq!(select(&db,now)?.unwrap().card,card);
        assert!(crate::study_store::state(&db)?.is_none());
        db.execute("INSERT INTO opening_study_focus(request,day,repertoire,color,line,active) VALUES('focus',?1,'missing','white',NULL,1)",[&day])?;
        daily_store::order::prepare_test(&mut db,now)?;
        daily_store::order::prepare_test_sources(&mut db,now)?;
        let result=crate::review::next(&mut db,crate::study::Next {after:None,dataset:None});
        match result {Ok(None)=>{},Err(error) if error.is::<Preparing>()=>{},_=>anyhow::bail!("focused Study issued an orphan tactic lease")}
        assert!(crate::study_store::state(&db)?.is_none());
        daily_store::order::prepare_test_sources(&mut db,now)?;
        let captured=crate::review::next_requested(&mut db,(crate::study::Next {after:None,dataset:None},Some(TacticSource::Captured)))?
            .ok_or_else(||anyhow::anyhow!("Captured practice must retain the ready recall"))?;
        assert_eq!(crate::study_store::test_attempt_card(&db,captured.attempt)?,card);
        Ok(())
    }

    #[test]
    fn focused_study_does_not_issue_prepared_captured_recall() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = Database::init(&dir.path().join("focused-recall.sqlite"))?;
        let now = chrono::Utc::now().timestamp();
        let day = daily_store::day_at(now)?;
        while !seed_batch(&mut db)? {}
        let command=crate::tactic_capture::Command::<crate::tactic_import::Input> {
            dataset:crate::db::dataset(&db)?,request:"00000000-0000-4000-8000-000000000020".into(),
            input:serde_json::from_value(serde_json::json!({"pgn":"1. e4 e5 2. Nf3 *"}))?,
        };
        let key=command.key("capture-pgn-v1")?;
        let plan=crate::tactic_import::fixture(command.input)?;
        let receipt=key.apply_with(&mut db,&plan,|tx,card|prepend_capture(tx,card,now))?;
        let card=receipt["id"].as_str().unwrap().to_owned();
        let introduction=crate::capture_recall::get(&db,&card)?.unwrap();
        let obligation=crate::capture_recall::begin_confirmation(&db,&introduction,0,3)?.unwrap();
        sync_capture_recall(&db,&crate::capture_recall::queue_availability(&obligation),true)?;
        cancel_capture_introduction(&db,&card)?;
        for card in ["other-a","other-b","other-c"] { crate::opening_retry::completed(&db,card)?; }
        daily_store::prepare_test_day(&mut db,now)?;
        db.execute("INSERT INTO opening_study_focus(request,day,repertoire,color,line,active) VALUES('focus',?1,'missing','white',NULL,1)",[&day])?;
        daily_store::order::prepare_test(&mut db,now)?;
        daily_store::order::prepare_test_sources(&mut db,now)?;
        let mixed: String = db.query_row("SELECT e.card FROM study_order_state s JOIN study_order_entry e ON e.generation=s.head WHERE e.ordinal=?1",[daily_store::order::RECALL_ORDINAL],|row|row.get(0))?;
        assert_eq!(mixed,card);
        assert_eq!(crate::review::counts(&mut db)?.unwrap()["order_has_work"],false,
            "focused empty Study must not count the captured priority");
        let dataset=crate::db::dataset(&db)?;
        let request=crate::study::Next {after:None,dataset:Some(dataset)};
        assert!(crate::review::next(&mut db,request)?.is_none(), "focused Study must not issue a captured tactic");
        let request=crate::study::Next {after:None,dataset:None};
        let captured=crate::review::next_requested(&mut db,(request,Some(TacticSource::Captured)))?
            .ok_or_else(|| anyhow::anyhow!("Captured practice must retain the ready recall"))?;
        assert_eq!(crate::study_store::test_attempt_card(&db,captured.attempt)?,card);
        db.execute("UPDATE opening_study_focus SET active=0 WHERE active=1",[])?;
        daily_store::order::prepare_test(&mut db,now)?;
        daily_store::order::prepare_test_sources(&mut db,now)?;
        assert_eq!(crate::review::counts(&mut db)?.unwrap()["order_has_work"],true,
            "the sole ready recall must clear the empty Study state after Focus ends");
        Ok(())
    }

    #[test]
    fn captured_recall_window_refills_past_sixty_four_without_consuming_study_head() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = Database::init(&dir.path().join("capture-window.sqlite"))?;
        let now = chrono::Utc::now().timestamp();
        let fen = chess::fen(&chess::position("")?);
        for index in 0..70 {
            let card = format!("capture-{index:03}");
            db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured) VALUES(?1,'tactic',?1,'white',?2,?1,json_array('e2e4'),1)", (&card,&fen))?;
            crate::capture_recall::create_confirmation(&db, &card, "v1", 0, 3)?;
        }
        for card in ["other-a", "other-b", "other-c"] {
            db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers) VALUES(?1,'tactic',?1,'white',?2,?1,json_array('e2e4'))", (card,&fen))?;
        }
        while !seed_batch(&mut db)? {}
        for index in 0..70 {
            let card = format!("capture-{index:03}");
            let obligation = crate::capture_recall::get(&db, &card)?.unwrap();
            sync_capture_recall(&db, &crate::capture_recall::queue_availability(&obligation), true)?;
        }
        daily_store::prepare_test_day(&mut db, now)?;
        daily_store::order::prepare_test(&mut db, now)?;
        daily_store::order::prepare_test_sources(&mut db, now)?;
        assert!(select_tactic(&db, now, TacticSource::Captured)?.is_none(),
            "Queue exhaustion cannot shorten the required distinct-card spacing");
        for card in ["other-a", "other-b", "other-c"] {
            let changed = crate::opening_retry::completed(&db, card)?;
            if changed.capture_changed { mark_capture_readiness_dirty(&db)?; }
        }
        daily_store::order::prepare_test(&mut db, now)?;
        daily_store::order::prepare_test_sources(&mut db, now)?;
        let first: String = db.query_row(
            "SELECT w.card FROM queue_capture_recall_window w JOIN queue_capture_recall_window_state s
             ON (w.generation,w.ordinal)=(s.head,s.cursor) WHERE s.singleton=1", [], |row| row.get(0),
        )?;
        let prior = crate::capture_recall::get(&db, &first)?.unwrap();
        let basis = crate::opening_retry::completion_basis(&db)?;
        let newer = crate::capture_recall::restart(&db, &prior, basis, 3)?.unwrap();
        sync_capture_recall(&db, &crate::capture_recall::queue_availability(&newer), true)?;
        let stale = select_tactic(&db, now, TacticSource::Captured).unwrap_err();
        assert!(stale.is::<Preparing>(), "Stale source window must not issue its older generation");
        for card in ["other-a", "other-b", "other-c"] {
            let changed = crate::opening_retry::completed(&db, card)?;
            if changed.capture_changed { mark_capture_readiness_dirty(&db)?; }
        }
        let mut seen = std::collections::BTreeSet::new();
        let forbidden_writes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = forbidden_writes.clone();
        db.authorizer(Some(move |context: AuthContext<'_>| {
            match context.action {
                AuthAction::Update { table_name: "study_order_retry_state", .. }
                | AuthAction::Insert { table_name: "study_order_retry_state" }
                | AuthAction::Delete { table_name: "study_order_retry_state" } => {
                    observed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Authorization::Deny
                }
                _ => Authorization::Allow,
            }
        }));
        for _ in 0..70 {
            daily_store::order::prepare_test(&mut db, now)?;
        daily_store::order::prepare_test_sources(&mut db, now)?;
            let selected = select_tactic(&db, now, TacticSource::Captured)?
                .ok_or_else(|| anyhow::anyhow!("A ready recall disappeared"))?;
            assert!(seen.insert(selected.card.clone()), "Recall repeated before completion");
            let obligation = crate::capture_recall::get(&db, &selected.card)?.unwrap();
            assert!(crate::capture_recall::complete(&db, &obligation)?);
            assert!(complete_capture_recall(&db, &selected.card, obligation.generation)?);
            finish(&db, selected.work, true, now)?;
        }
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert_eq!(seen.len(), 70);
        assert_eq!(forbidden_writes.load(std::sync::atomic::Ordering::Relaxed), 0,
            "Captured recall must not change opening retry policy");
        Ok(())
    }
}

/// Synchronize one Learning-owned recall obligation into Queue. Caller supplies
/// current Catalog availability and holds the durable acceptance transaction.
/// This does not inspect Study attempts or load unrelated cards.
pub(crate) fn sync_capture_recall(
    db: &Connection,
    obligation: &crate::recall_availability::QueueAvailability,
    active: bool,
) -> Result<()> {
    seed_card(db, &obligation.card, active)?;
    let (availability, schedule): (i64, i64) = db.query_row(
        "SELECT availability_version,schedule_version FROM prepared_queue WHERE card_id=?1 AND kind='tactic'",
        [&obligation.card], |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    match &obligation.completion_requirement {
        None => {
            db.execute("DELETE FROM queue_capture_recall WHERE card=?1 AND generation<?2", (&obligation.card, obligation.generation))?;
        }
        Some(requirement) => {
            crate::capture_recall_queue::upsert(db, &crate::capture_recall_queue::RecallOffer {
                card: obligation.card.clone(), generation: obligation.generation,
                version: obligation.version.clone(), after_completion: requirement.after_completion,
                required: requirement.required, availability, schedule,
            })?;
        }
    }
    db.execute(
        "INSERT INTO queue_capture_recall_coverage(card,version,generation) VALUES(?1,?2,?3)
         ON CONFLICT(card) DO UPDATE SET version=excluded.version,generation=excluded.generation
         WHERE excluded.generation>queue_capture_recall_coverage.generation",
        (&obligation.card, &obligation.version, obligation.generation),
    )?;
    db.execute(
        "UPDATE prepared_queue SET capture_base_enabled=?2,
          capture_pending_after=(SELECT available_after FROM queue_pending WHERE card_id=?1),
          capture_pending_accepted_at=(SELECT accepted_at FROM queue_pending WHERE card_id=?1),
          capture_pending_obligation=(SELECT obligation FROM queue_pending WHERE card_id=?1)
         WHERE card_id=?1 AND tactic_source='captured'",
        (&obligation.card, obligation.completion_requirement.is_none()),
    )?;
    Ok(())
}

/// Release only the completed recall generation into ordinary Queue work.
/// The caller commits Learning and its receipt in the same transaction.
pub(crate) fn complete_capture_recall(db: &Connection, card: &str, generation: i64) -> Result<bool> {
    let changed = crate::capture_recall_queue::delete(db, card, generation)?;
    if changed {
        db.execute("UPDATE prepared_queue SET capture_base_enabled=1 WHERE card_id=?1 AND tactic_source='captured'", [card])?;
        refresh_capture_pending(db, card)?;
    }
    Ok(changed)
}

/// Fence an addressed captured target when its disposable projection cannot
/// be updated. A later intake restores it from authoritative Learning facts.
pub(crate) fn fence_capture_projection(db: &Connection, card: &str) -> Result<()> {
    ensure!(db.execute(
        "UPDATE prepared_queue SET capture_base_enabled=0,schedule_version=schedule_version+1
         WHERE card_id=?1 AND tactic_source='captured'", [card],
    )? == 1, "Missing captured Queue address");
    mark_capture_readiness_dirty(db)
}

/// Fence a withdrawn publication's unissued recall eligibility. The issued
/// lease and Learning obligation remain owned by their respective components.
pub(crate) fn suspend_publication(db: &Connection, card: &str) -> Result<()> {
    db.execute("DELETE FROM queue_capture_recall WHERE card=?1", [card])?;
    db.execute("DELETE FROM queue_capture_recall_coverage WHERE card=?1", [card])?;
    db.execute("UPDATE prepared_queue SET capture_base_enabled=0 WHERE card_id=?1 AND tactic_source='captured'", [card])?;
    Ok(())
}

/// Restore addressed confirmed eligibility without reviving an older
/// publication over a newer outstanding recall generation.
pub(crate) fn resume_confirmed_publication(
    db: &Connection, card: &str, version: &str, generation: i64,
) -> Result<bool> {
    ensure!(generation > 0 && !version.is_empty(), "Invalid confirmed publication");
    seed_card(db, card, true)?;
    let newer: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM queue_capture_recall WHERE card=?1 AND generation>?2)",
        (card,generation), |row| row.get(0),
    )?;
    if newer { return Ok(false); }
    db.execute("DELETE FROM queue_capture_recall WHERE card=?1 AND generation<=?2", (card,generation))?;
    let changed = db.execute(
        "INSERT INTO queue_capture_recall_coverage(card,version,generation) VALUES(?1,?2,?3)
         ON CONFLICT(card) DO UPDATE SET version=excluded.version,generation=excluded.generation
         WHERE excluded.generation>=queue_capture_recall_coverage.generation",
        (card,version,generation),
    )? != 0;
    if changed {
        db.execute("UPDATE prepared_queue SET capture_base_enabled=1 WHERE card_id=?1 AND tactic_source='captured'", [card])?;
        refresh_capture_pending(db, card)?;
    }
    Ok(changed)
}
