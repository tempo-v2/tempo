pub(crate) mod interactive;
mod missed_only;
mod pgn_schema;
pub(crate) mod random_index;
mod trend_history;
mod trend_upgrade;

use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags};
use std::{
    path::Path,
    sync::{Arc, atomic::{AtomicBool, AtomicU32, Ordering}},
    time::{Duration, Instant},
};

pub(crate) const CAPTURE_ANSWER_SCHEMA: i32 = 72;
const STUDY_ORDER_FENCE_SCHEMA: i32 = 74;
const OPENING_STUDY_FOCUS_SCHEMA: i32 = 75;
const MOVE_GLYPH_SCHEMA: i32 = 76;
const CANONICAL_OPENING_ROUTE_SCHEMA: i32 = 77;
const QUEUE_SETTINGS_REVISION_SCHEMA: i32 = 78;
const OPENING_MISS_AUTHORITY_SCHEMA: i32 = 79;
const GAME_UPLOAD_RECEIPT_SCHEMA: i32 = 80;
const OPENING_WITNESS_FENCE_SCHEMA: i32 = 81;
const GAME_PAYLOAD_SCHEMA: i32 = 82;
// A stopped payload conversion is not a servable schema. Older binaries also
// reject this sentinel, and no normal read depends on Games-owned state.
pub(crate) const GAME_PAYLOAD_INCOMPLETE: i32 = 83;
const STUDY_ROUTE_DEFER_SCHEMA: i32 = 84;
const GAME_OPENING_PRIORITY_SCHEMA: i32 = 85;
const RESPONSIVE_STUDY_SCHEMA: i32 = 86;
const PRIORITY_GAP_SCHEMA: i32 = 87;
const COMBINED_COVERAGE_SCHEMA: i32 = 88;
pub(crate) const PREPARED_OPENING_SCHEMA: i32 = 89;
pub(crate) const TACTIC_DETECTOR_SCHEMA: i32 = 90;
pub(crate) const OPENING_CORRECTION_SCHEMA: i32 = 91;
pub(crate) const SIMPLE_GAME_TACTICS_SCHEMA: i32 = 92;
const QUEUE_REBUILD_SCHEMA: i32 = 93;
const MISSED_MATE_REVIEW_SCHEMA: i32 = 94;
const GAME_MATERIAL_MATE_SCHEMA: i32 = 95;
pub(crate) const GAME_PUZZLE_COLLECTION_SCHEMA: i32 = 96;
const GAME_PUZZLE_FILTER_SCHEMA: i32 = 97;
pub(crate) const GAME_MATERIAL_VERDICT_SCHEMA: i32 = 98;
const GAME_PUZZLE_STUDY_SCHEMA: i32 = 99;
const OPENING_ROUTE_MISS_SCHEMA: i32 = 100;
const STOCKFISH_CACHE_SCHEMA: i32 = 101;
const STOCKFISH_SIDECAR_SCHEMA: i32 = 102;
const OPENING_RETRY_SPACING_SCHEMA: i32 = 103;
const DAILY_QUEUE_PREFERENCES_SCHEMA: i32 = 104;
const SPAR_SCHEMA: i32 = 105;
const SPAR_REVIEW_SCHEMA: i32 = 106;
const CAPTURE_RECALL_SCHEMA: i32 = 107;
const RETENTION_SCHEMA: i32 = 108;
const TACTIC_CORRECTION_SCHEMA: i32 = 109;
pub(crate) const GAME_TACTICS_CUTOFF_SCHEMA: i32 = 110;
const MISTAKE_NOTES_SCHEMA: i32 = 111;
const CAPTURE_EXPIRY_SCHEMA: i32 = 112;
const MISSED_ONLY_SCHEMA: i32 = 113;
pub(crate) const TACTIC_STORAGE_SCHEMA: i32 = 114;
pub(crate) const OPENING_EDGE_SCHEMA: i32 = 115;
pub(crate) const CONTRAST_SCHEMA: i32 = 116;
const CAPTURE_GRANT_SCHEMA: i32 = 117;
const DAILY_ENCOUNTER_SCHEMA: i32 = 118;
const TREND_SCHEMA: i32 = 119;
const REVIEW_SCHEMA: i32 = 120;
const DEFAULTS_SCHEMA: i32 = 121;
const IMPACT_SCHEMA: i32 = 122;
const EXCHANGE_SCHEMA: i32 = 123;
const MOTIF_SCHEMA: i32 = 124;
const PRACTICE_SCHEMA: i32 = 125;
const RANDOM_SCHEMA: i32 = 126;
const LABEL_SCHEMA: i32 = 127;
pub(crate) const SCHEMA: i32 = 128;
const OPENING_ADDITION: &str = include_str!("opening_addition.sql");
// Only the stopped migration interprets the predecessor launcher encoding.
// New issuance persists purpose independently of request and address.
pub(crate) const PAIR_PURPOSE: &str = "
    ALTER TABLE contrast_attempt ADD COLUMN practice INTEGER NOT NULL DEFAULT 0 CHECK(practice IN (0,1));
    UPDATE contrast_attempt SET practice=1 WHERE request IS NOT NULL;
    DROP INDEX contrast_current;
    CREATE UNIQUE INDEX contrast_current ON contrast_attempt(closed) WHERE practice=0 AND closed=0;";

const PRACTICE_LAYOUT: &str = "CREATE TABLE drill_miss_receipt(
    id INTEGER PRIMARY KEY REFERENCES attempts(id),
    dataset TEXT NOT NULL, session TEXT NOT NULL, incarnation TEXT NOT NULL, revision INTEGER NOT NULL,
    action TEXT NOT NULL, card TEXT NOT NULL, version TEXT NOT NULL,
    UNIQUE(session,incarnation,revision)
) STRICT";

fn install_practice_layout(db: &Connection) -> Result<()> {
    db.execute_batch(PRACTICE_LAYOUT)?;
    db.execute_batch(PAIR_PURPOSE)?;
    check_practice_layout(db)
}

fn check_practice_layout(db: &Connection) -> Result<()> {
    let sql: String = db.query_row("SELECT sql FROM sqlite_schema WHERE name='drill_miss_receipt'", [], |r| r.get(0))?;
    db.prepare("SELECT id,progress,issued FROM main.contrast_attempt INDEXED BY contrast_current WHERE practice=0 AND closed=0")?;
    ensure!(layout_tokens(&sql) == layout_tokens(PRACTICE_LAYOUT), "Unexpected Drill receipt layout");
    Ok(())
}
const DRILL_LAYOUT: &str = "CREATE TABLE game_puzzle_drills(play INTEGER PRIMARY KEY REFERENCES lichess_plays(id)) STRICT";

fn check_drill_layout(db: &Connection) -> Result<()> {
    let sql: String = db.query_row("SELECT sql FROM sqlite_schema WHERE name='game_puzzle_drills'", [], |r| r.get(0))?;
    ensure!(layout_tokens(&sql) == layout_tokens(DRILL_LAYOUT), "Unexpected game puzzle drill layout");
    Ok(())
}
const EXCHANGE_LAYOUT: &str = include_str!("db/exchange.sql");

fn check_exchange_layout(db: &Connection) -> Result<()> {
    for statement in EXCHANGE_LAYOUT.trim().split("\n\n") {
        let name = statement.split_whitespace().nth(2).unwrap();
        let sql: String = db.query_row("SELECT sql FROM main.sqlite_schema WHERE name=?1", [name], |r|r.get(0))?;
        ensure!(layout_tokens(&sql) == layout_tokens(statement.trim_end_matches(';')),
            "Unexpected exchange layout for {name}");
    }
    Ok(())
}

fn install_exchange_layout(db: &Connection) -> Result<()> {
    // Keep ordinary hold writes independent of the optional qualification table.
    db.execute_batch("DROP TRIGGER prepare_tactic_hold_insert;
                      DROP TRIGGER prepare_tactic_hold_update;
                      DROP TRIGGER prepare_tactic_hold_delete;")?;
    db.execute_batch(EXCHANGE_LAYOUT)?;
    check_exchange_layout(db)
}

const IMPACT_LAYOUT: &str = include_str!("games/trends/impact.sql");

fn check_impact_layout(db: &Connection) -> Result<()> {
    let schema:String = db.query_row("SELECT sql FROM main.sqlite_schema WHERE type='table' AND name='trend_impact'", [], |r|r.get(0))?;
    ensure!(layout_tokens(&schema) == layout_tokens(IMPACT_LAYOUT.trim().trim_end_matches(';')), "Unexpected tactical impact layout");
    Ok(())
}

fn install_impact_layout(db: &Connection) -> Result<()> {
    if !db.query_row("SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name='trend_impact')", [], |r|r.get::<_,bool>(0))? {
        db.execute_batch(IMPACT_LAYOUT)?;
    }
    check_impact_layout(db)
}

const DEFAULTS_LAYOUT: &str = include_str!("coverage_defaults.sql");

fn check_defaults_layout(db: &Connection) -> Result<()> {
    let sql: String = db.query_row("SELECT sql FROM main.sqlite_schema WHERE name='coverage_defaults' AND type='table'", [], |r| r.get(0))?;
    ensure!(layout_tokens(&sql) == layout_tokens(DEFAULTS_LAYOUT.split(';').next().unwrap()), "Unexpected coverage defaults layout");
    Ok(())
}

fn install_defaults_layout(db: &Connection) -> Result<()> {
    if !db.query_row("SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name='coverage_defaults')", [], |r| r.get::<_,bool>(0))? {
        db.execute_batch(DEFAULTS_LAYOUT)?;
    }
    check_defaults_layout(db)
}

const REVIEW_LAYOUT: &str = include_str!("paste_review.sql");

// Compare only the restricted DDL used here. Preserve quoted bytes and
// token boundaries. Unrecognized syntax fails closed against the owned DDL.
fn layout_tokens(sql: &str) -> Vec<String> {
    let mut chars = sql.chars().peekable();
    let mut tokens = Vec::new();
    while let Some(c) = chars.next() {
        if c.is_ascii_whitespace() {
            continue;
        }
        let mut token = c.to_string();
        if c == '\'' {
            for next in chars.by_ref() {
                token.push(next);
                if next == '\'' { break; }
            }
        } else if c.is_ascii_alphanumeric() || c == '_' {
            while let Some(next) = chars.next_if(|ch| ch.is_ascii_alphanumeric() || *ch == '_') {
                token.push(next);
            }
            token.make_ascii_lowercase();
        }
        tokens.push(token);
    }
    tokens
}

fn check_review_layout(db: &Connection) -> Result<()> {
    let table: String = db.query_row(
        "SELECT sql FROM main.sqlite_schema WHERE type='table' AND name='paste_reviews'",
        [], |r| r.get(0),
    )?;
    ensure!(layout_tokens(&table) == layout_tokens(REVIEW_LAYOUT.split(';').next().unwrap()),
        "Unexpected review layout for paste_reviews");
    for (name, column, partial) in [("paste_expiry", "expires", false), ("paste_turn", "turn", true)] {
        let valid: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_index_list('paste_reviews','main')
                WHERE name=?1 AND origin='c' AND NOT [unique] AND partial=?2)
             AND (SELECT count(*)=1 AND min(name=?3 AND NOT [desc] AND coll='BINARY')
                FROM pragma_index_xinfo(?1,'main') WHERE [key])",
            (name, partial, column), |r| r.get(0),
        )?;
        ensure!(valid, "Unexpected review layout for {name}");
        if partial {
            let sql: String = db.query_row(
                "SELECT sql FROM main.sqlite_schema WHERE type='index' AND name=?1",
                [name], |r| r.get(0),
            )?;
            let tokens = layout_tokens(&sql);
            let predicate = layout_tokens("WHERE state IN ('running','waiting')");
            ensure!(tokens.iter().skip_while(|s| *s != "where").eq(predicate.iter()),
                "Unexpected review predicate for {name}");
        }
    }
    Ok(())
}

fn install_review_layout(db: &Connection) -> Result<()> {
    // A retained recovery may already include the newer table. Preserve all
    // its checkpoints only if the complete table and index definitions match.
    if !db.query_row("SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name='paste_reviews')",
        [], |r| r.get::<_,bool>(0))? {
        db.execute_batch(REVIEW_LAYOUT)?;
    }
    check_review_layout(db)
}
const DAILY_ENCOUNTER: &str = include_str!("daily_encounter.sql");

fn check_daily_encounter(db: &Connection) -> Result<()> {
    db.prepare("SELECT day,position,score FROM main.daily_encounter")?;
    db.prepare("SELECT day,authoring,revision FROM main.daily_encounter_head")?;
    Ok(())
}

const CAPTURE_GRANT: &str = include_str!("capture_grant.sql");

fn check_capture_grant(db: &Connection) -> Result<()> {
    db.prepare("SELECT card_id,attempt FROM main.capture_grant")?;
    db.prepare("SELECT card_id FROM main.capture_grant_eligible")?;
    ensure!(db.query_row(
        "SELECT count(*) FROM main.sqlite_schema WHERE type='trigger' AND tbl_name='capture_recall'
         AND name IN ('capture_grant_start','capture_grant_restart','capture_grant_finish')",
        [], |row| row.get::<_,i64>(0),
    )? == 3, "Missing Capture grant invalidation");
    Ok(())
}

fn install_contrast(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("contrast_discovery.sql"))?;
    db.execute_batch(include_str!("contrast.sql"))?;
    db.execute_batch(include_str!("contrast_queue.sql"))?;
    // Creation must prove the initial publication before the schema commits.
    check_contrast_layout(db)?;
    ensure!(
        db.query_row("SELECT count(*) FROM main.contrast_head", [], |r| r
            .get::<_, i64>(0))?
            == 1,
        "Incomplete comparison state"
    );
    Ok(())
}

// After installation, serving and stopped migration both require the layout.
// Only the background comparison preparer rebuilds a missing publication.
fn check_contrast_layout(db: &Connection) -> Result<()> {
    db.prepare("SELECT singleton,generation,authored,introduced,basis,day FROM main.contrast_head")?;
    db.prepare("SELECT position,answer,repertoire FROM main.contrast_binding")?;
    db.prepare("SELECT comparison FROM main.study")?;
    db.prepare("SELECT generation,id,is_new,day FROM main.contrast_offer")?;
    db.prepare(
        "SELECT generation,id,kind,rank,due FROM main.contrast_slot INDEXED BY contrast_ready",
    )?;
    db.prepare("SELECT generation,rank FROM main.contrast_slot INDEXED BY contrast_slot_rank")?;
    db.prepare("SELECT rank FROM main.contrast_slot INDEXED BY contrast_slot_gap WHERE gap_before=1")?;
    ensure!(
        db.query_row(
            "SELECT count(*) FROM main.sqlite_schema WHERE type='trigger'
             AND tbl_name='contrast_slot' AND name IN ('contrast_slot_missing','contrast_slot_restored')",
            [],
            |row| row.get::<_, i64>(0),
        )? == 2,
        "Incomplete comparison projection layout"
    );
    db.prepare("SELECT id,rank,evidence FROM main.contrast_pair INDEXED BY contrast_order")?;
    db.prepare("SELECT generation,repertoire,rank,id,other FROM main.contrast_cross")?;
    if Database::version(db)? < PRACTICE_SCHEMA {
        db.prepare("SELECT id,progress,issued FROM main.contrast_attempt INDEXED BY contrast_current WHERE request IS NULL AND closed=0")?;
    } else {
        check_practice_layout(db)?;
    }
    db.prepare("SELECT attempt,revision,command,reply,disclosure FROM main.contrast_receipt")?;
    db.prepare("SELECT id,stage,due FROM main.contrast_learning")?;
    db.prepare("SELECT id FROM main.contrast_dirty")?;
    db.prepare("SELECT introduced,last_offer,day FROM main.contrast_pace")?;
    Ok(())
}

mod tactic_storage;
mod opening_edge_upgrade;
mod cutoff_schema;
const CAPTURE_RECALL_UNHOLD: &str = include_str!("capture_recall_unhold.sql");
const CAPTURE_RECALL: &str = include_str!("capture_recall.sql");
const CAPTURE_RECALL_READY: &str = include_str!("capture_recall_ready.sql");
const CAPTURE_RECALL_CANDIDATES: &str = include_str!("capture_recall_candidates.sql");
const CAPTURE_RECALL_RESERVATION: &str = include_str!("capture_recall_reservation.sql");
const CAPTURE_RECALL_BACKFILL: &str = include_str!("capture_recall_backfill.sql");
const DAILY_QUEUE_PREFERENCES: &str = include_str!("daily_queue_preferences.sql");
const OPENING_RETRY_SPACING: &str = include_str!("opening_retry_spacing.sql");
const GAME_MATERIAL_MATE_WITHDRAWALS: &str = "CREATE TABLE game_material_mate_withdrawals (
    card TEXT PRIMARY KEY REFERENCES tactics(id)
) STRICT, WITHOUT ROWID;";
const QUEUE_REBUILD: &str = include_str!("queue_rebuild.sql");
const OPENING_CORRECTION_COUNT: &str = include_str!("opening_correction_count.sql");
const PREPARED_OPENING_CONTENT: &str = include_str!("prepared_opening_content.sql");
const COMBINED_COVERAGE: &str = include_str!("combined_coverage.sql");
const COVERAGE_ARCHIVE_INDEX: &str = include_str!("coverage_archive_index.sql");
const PRIORITY_GAP_PROJECTION: &str = include_str!("priority_gap_projection.sql");
const RESPONSIVE_STUDY_ORDER: &str = include_str!("responsive_study_order.sql");
const GAME_OPENING_PRIORITY: &str = include_str!("game_opening_priority.sql");
const STUDY_ORDER_ROUTE_DEFER: &str = include_str!("study_order_route_defer.sql");
pub(crate) const STUDY_SUMMARY_BUCKET: &str =
    "ALTER TABLE attempts ADD COLUMN summary_bucket TEXT;";
const GAME_SOURCE_BASIS: &str = include_str!("game_source_basis.sql");
const OPENING_PATTERNS: &str = include_str!("opening_patterns.sql");
const OPENING_STUDY_PLAY: &str = include_str!("opening_study_play.sql");
const OPENING_VARIANTS: &str = include_str!("opening_variants.sql");
const OPENING_DUE_PROJECTION: &str = include_str!("opening_due_projection.sql");
const AUTHORED_PREFIX_ORDER: &str = include_str!("authored_prefix_order.sql");
const STUDY_CARD_ACTIONS: &str = include_str!("study_card_actions.sql");
const GAME_ARCHIVE_BASIS: &str = include_str!("game_archive_basis.sql");
const APPROVED_OPENING_EDITS: &str = include_str!("approved_opening_edits.sql");
const STUDY_ANSWER_ARCHIVE: &str = include_str!("study_answer_archive.sql");
const OPENING_PLAYBACK_DELAY: &str = include_str!("opening_playback_delay.sql");
const OPENING_PLAYBACK: &str = include_str!("opening_playback.sql");
const OPENING_ROUTE_COMPLETION: &str = include_str!("opening_route_completion.sql");
const ROOTED_OPENINGS: &str = include_str!("rooted_openings.sql");
const OPENING_REVIEWS: &str = include_str!("opening_reviews.sql");
const STUDY_DAY_INTAKE: &str = include_str!("study_day_intake.sql");
const STUDY_REPERTOIRE_LABELS: &str = include_str!("study_repertoire_labels.sql");
const DAILY_GAME_SYNC: &str = include_str!("daily_game_sync.sql");
const TACTIC_SOURCE_UPGRADE: &str = "ALTER TABLE tactics ADD COLUMN source_url TEXT;";
const ASSESSMENT_KIND: &str = "ALTER TABLE attempts ADD COLUMN assessment_kind TEXT
    NOT NULL DEFAULT 'review' CHECK(assessment_kind IN ('review','external_opening_miss'));";

// Stopped Games conversion may resume after the new tables were committed.
fn install_game_opening_priority(db: &Connection) -> Result<()> {
    let installed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='study_order_game_scan')",
        [],
        |row| row.get(0),
    )?;
    if !installed {
        db.execute_batch(GAME_OPENING_PRIORITY)?;
    }
    Ok(())
}

fn upgrade_combined_coverage(db: &Connection) -> Result<()> {
    db.execute_batch(COMBINED_COVERAGE)?;
    db.execute_batch(COVERAGE_ARCHIVE_INDEX)?;
    crate::opening_variants::backfill_coverage_positions(db)
}

fn upgrade_responsive_study_order(db: &Connection) -> Result<()> {
    let needs_upgrade: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('study_order_game_scan') WHERE name='revision')",
        [],
        |row| row.get(0),
    )?;
    if needs_upgrade {
        db.execute_batch(RESPONSIVE_STUDY_ORDER)?;
    }
    Ok(())
}

fn upgrade_prepared_opening_content(db: &Connection) -> Result<()> {
    install_prepared_opening_content(db)?;
    // A predecessor head has route witnesses but no executable preparation.
    // The issued exercise and its accepted receipts already own their content.
    db.execute_batch(
        "UPDATE study_order_state SET basis=NULL,captured_revision=NULL,
            required_stage=NULL,forecast_stage=NULL WHERE singleton=1 AND EXISTS(
              SELECT 1 FROM study_order_entry WHERE generation=study_order_state.head
              AND (ordinal=-1 OR (ordinal>=study_order_state.cursor AND ordinal<study_order_state.size))
              AND kind='opening' AND opening_prepared IS NULL
            );",
    )?;
    Ok(())
}

pub(crate) fn install_prepared_opening_content(db: &Connection) -> Result<()> {
    let installed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('study_order_entry') WHERE name='opening_prepared')",
        [],
        |row| row.get(0),
    )?;
    if !installed {
        db.execute_batch(PREPARED_OPENING_CONTENT)?;
    }
    Ok(())
}

// Stopped migration and fresh creation both run in the caller's transaction.
fn install_schema_127(db: &Connection) -> Result<()> {
    trend_upgrade::install_repair_receipts(db)?;
    db.execute_batch("ALTER TABLE opening_pattern_evidence ADD COLUMN matched_positions TEXT NOT NULL DEFAULT '[]';")?;
    db.execute_batch(include_str!("retire_inline_opening_labels.sql"))?;
    Ok(())
}

fn upgrade_issued_repertoire_labels(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("opening_catalog_study_labels.sql"))?;
    db.execute_batch(include_str!("study_issued_repertoire_labels.sql"))?;
    Ok(())
}

fn upgrade_drill(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("drill_routes.sql"))?;
    crate::games::miss_counts::upgrade(db)
}

pub(crate) const READ_SETUP_STEPS: u32 = 32_768;

/// Caller termination during setup, distinct from a broken database or
/// a read that exhausted its own setup budget.
#[derive(Debug)]
pub(crate) struct ReadStopped;

impl std::fmt::Display for ReadStopped {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Read setup interrupted")
    }
}

impl std::error::Error for ReadStopped {}

pub(crate) struct ReadSetup {
    pub(crate) deadline: Instant,
    pub(crate) cancelled: Arc<AtomicBool>,
    pub(crate) steps: Arc<AtomicU32>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static FIRST_SETUP_STEP: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

impl ReadSetup {
    fn check(&self) -> Result<()> {
        ensure!(Instant::now() < self.deadline && !self.cancelled.load(Ordering::Relaxed),
                "Read setup interrupted");
        Ok(())
    }

    pub(crate) fn resolve(&self, db: &Connection) -> Result<()> {
        self.resolve_until(db, || false)
    }

    fn resolve_until(&self, db: &Connection, stopped: impl Fn() -> bool + Clone + Send + 'static) -> Result<()> {
        self.check()?;
        ensure!(!stopped(), ReadStopped);
        let stop = stopped.clone();
        let deadline = self.deadline;
        let cancelled = self.cancelled.clone();
        let count = self.steps.clone();
        db.progress_handler(1, Some(move || {
            let steps = count.fetch_add(1, Ordering::Relaxed) + 1;
            #[cfg(test)]
            if steps == 1 && let Some(probe) = FIRST_SETUP_STEP.take() {
                probe();
            }
            steps >= READ_SETUP_STEPS || cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline || stop()
        }));
        let result = Database::require_complete_schema(db);
        db.progress_handler(0, None::<fn() -> bool>);
        result?;
        ensure!(!stopped(), ReadStopped);
        ensure!(self.steps.load(Ordering::Relaxed) < READ_SETUP_STEPS, "Read setup exceeded its VM budget");
        self.check()
    }
}

pub struct Database;

impl Database {
    pub fn open(path: &Path) -> Result<Connection> {
        Self::open_with_busy_timeout(path, Duration::from_secs(2))
    }

    pub fn open_with_busy_timeout(path: &Path, busy_timeout: Duration) -> Result<Connection> {
        let db = Self::open_for_migration(path, busy_timeout)?;
        Self::require_complete_schema(&db)?;
        Ok(db)
    }

    fn open_for_migration(path: &Path, busy_timeout: Duration) -> Result<Connection> {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        db.busy_timeout(busy_timeout)?;
        Self::configure_connection_policies(&db)?;
        ensure!(
            db.pragma_query_value(None, "application_id", |r| r.get::<_, i32>(0))? == 0x544d5032,
            "this is not a lean Tempo database"
        );
        Ok(db)
    }

    pub fn read(path: &Path) -> Result<Connection> {
        Self::read_with_busy_timeout(path, Duration::from_secs(2))
    }

    pub fn read_with_busy_timeout(path: &Path, busy_timeout: Duration) -> Result<Connection> {
        let setup = ReadSetup {
            deadline: Instant::now() + Duration::from_secs(2),
            cancelled: Arc::default(),
            steps: Arc::default(),
        };
        Self::read_with_setup(path, busy_timeout, &setup)
    }

    pub(crate) fn read_with_setup(path: &Path, busy_timeout: Duration, setup: &ReadSetup) -> Result<Connection> {
        Self::read_until(path, busy_timeout, setup, || false)
    }

    pub(crate) fn read_until(
        path: &Path,
        busy_timeout: Duration,
        setup: &ReadSetup,
        stopped: impl Fn() -> bool + Clone + Send + 'static,
    ) -> Result<Connection> {
        setup.check()?;
        ensure!(!stopped(), ReadStopped);
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.busy_timeout(busy_timeout.min(setup.deadline.saturating_duration_since(Instant::now())))?;
        Self::configure_connection_policies(&db)?;
        setup.resolve_until(&db, stopped)?;
        Ok(db)
    }

    fn require_complete_schema(db: &Connection) -> Result<()> {
        let version = Self::version(db)?;
        ensure!(version != GAME_PAYLOAD_INCOMPLETE,
            "Database migration is incomplete; stop Tempo and resume migrate-games");
        ensure!(version <= SCHEMA, "this Tempo database requires a newer release");
        // Resolve SQLite's lazy schema once during connection setup. Optional
        // readers hold their physical slot and deadline here, before attaching
        // the operation's VM counter and authorizer. No dataset row is read.
        db.prepare(DATASET_SQL)?;
        Ok(())
    }

    pub fn init(path: &Path) -> Result<Connection> {
        if path.exists() {
            let db = Self::open(path)?;
            let version = Self::version(&db)?;
            ensure!(
                version <= SCHEMA,
                "this Tempo database requires a newer release"
            );
            ensure!(
                version == SCHEMA,
                "stop Tempo and run tempo migrate-games DATABASE before serving this database"
            );
            tactic_storage::check_layout(&db)?;
            check_contrast_layout(&db)?;
            check_capture_grant(&db)?;
            check_daily_encounter(&db)?;
            db.prepare("SELECT generation,expires,published FROM main.opening_addition")?;
            trend_upgrade::check(&db)?;
            check_review_layout(&db)?;
            check_defaults_layout(&db)?;
            check_impact_layout(&db)?;
            check_exchange_layout(&db)?;
            check_drill_layout(&db)?;
            check_practice_layout(&db)?;
            crate::db::random_index::check(&db)?;
            Self::require_mistake_layout(&db)?;
            Self::require_capture_expiry_layout(&db)?;
            missed_only::require_layout(&db)?;
            ensure!(
                Self::current_game_layout(&db)? && !Self::has_legacy_stockfish_cache(&db)?
                    && !crate::game_tactic_reconcile::pending(&db)?,
                "stop Tempo and run tempo migrate-games DATABASE before serving this earlier candidate database"
            );
            return Ok(db);
        }
        Self::create(path, SCHEMA)
    }

    fn require_cutoff_layout(db: &Connection) -> Result<()> {
        let complete: bool = db.query_row(
            "SELECT 4=(SELECT count(*) FROM main.sqlite_schema WHERE type='table' AND name IN
                ('game_tactic_cutoff_exclusions','game_tactic_cutoff_revision',
                 'game_tactic_cutoff_repair','game_tactic_cutoff_retired_seals'))
             AND EXISTS(SELECT 1 FROM pragma_table_info('simple_game_tactic_work')
                        WHERE name='cutoff_excluded')",
            [], |row| row.get(0),
        )?;
        ensure!(complete, "Missing game-tactics cutoff schema");
        Ok(())
    }

    fn require_mistake_layout(db: &Connection) -> Result<()> {
        Self::require_cutoff_layout(db)?;
        let complete: bool = db.query_row(
            "SELECT 3=(SELECT count(*) FROM main.sqlite_schema WHERE type='table' AND name IN
                ('mistake_notes','mistake_note_receipts','mistake_import_receipts'))",
            [], |row| row.get(0),
        )?;
        ensure!(complete, "Missing opening mistake-note schema");
        Ok(())
    }

    fn require_capture_expiry_layout(db: &Connection) -> Result<()> {
        let current: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
             WHERE type='trigger' AND name='capture_recall_unhold' AND sql=?1)",
            [CAPTURE_RECALL_UNHOLD.trim().trim_end_matches(';')], |row| row.get(0),
        )?;
        ensure!(current, "Missing current capture expiry trigger");
        db.prepare("SELECT card_id FROM main.capture_recall_outstanding")?;
        Ok(())
    }

    fn current_game_layout(db: &Connection) -> Result<bool> {
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='trigger' AND name='book_reply_insert')
                        AND NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='trigger' AND name='game_output_reclaimed')
                        AND EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='mate_review_recovery_pending')
                        AND EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='game_material_mate_withdrawals')
                        AND 2=(SELECT count(*) FROM pragma_table_info('game_puzzle_collection')
                               WHERE name IN ('first_piece','verified_motif'))
                        AND EXISTS(SELECT 1 FROM pragma_table_info('simple_game_tactic_work')
                            WHERE name='exchange_variations')
                        AND 4=(SELECT count(*) FROM sqlite_schema WHERE type='index' AND name IN
                            ('game_puzzle_study_rebind','game_puzzle_study_occurrence_version',
                             'game_puzzle_study_occurrence_day','game_puzzle_study_alias'))",
            [],
            |row| row.get::<_, bool>(0),
        )?)
    }

    fn has_legacy_stockfish_cache(db: &Connection) -> Result<bool> {
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='stockfish_cache')",
            [],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn install_opening_retry(db: &Connection, randomized_spacing: bool) -> Result<()> {
        db.execute_batch(include_str!("opening_retry.sql"))?;
        db.execute_batch(include_str!("opening_route_identity.sql"))?;
        db.execute_batch(include_str!("opening_retry_projection.sql"))?;
        if randomized_spacing {
            db.execute_batch(OPENING_RETRY_SPACING)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn remove_opening_retry_fixture(db: &Connection) -> Result<()> {
        // A rewound pre-100 fixture must run the real 114 → 115 backfill,
        // with neither the newer tables nor their membership trigger present.
        db.execute_batch(
            "DROP TABLE IF EXISTS main.daily_encounter;
             DROP TABLE IF EXISTS main.daily_encounter_head;",
        )?;
        if Self::version(db)? >= OPENING_EDGE_SCHEMA {
            db.execute_batch(
                "DROP TRIGGER main.opening_edge_archive;
                 DROP TABLE main.opening_edge_pending;
                 DROP TABLE main.opening_line_edge;",
            )?;
        }
        if Self::version(db)? >= MISSED_ONLY_SCHEMA {
            db.execute_batch(
                "DROP INDEX game_mate_first_miss;
                 DROP INDEX game_puzzle_single_mate;
                 ALTER TABLE game_puzzle_collection ADD COLUMN found INTEGER NOT NULL DEFAULT 0 CHECK(found IN (0,1));
                 CREATE INDEX game_puzzle_collection_found ON game_puzzle_collection(found,played_day,game,ply);
                 CREATE INDEX game_puzzle_collection_motif_found ON game_puzzle_collection(verified_motif,found,played_day,game,ply);
                 CREATE INDEX game_puzzle_collection_piece_found ON game_puzzle_collection(first_piece,found,played_day,game,ply);
                 CREATE INDEX game_puzzle_collection_motif_piece_found ON game_puzzle_collection(verified_motif,first_piece,found,played_day,game,ply);",
            )?;
        }
        // These disposable fixtures rewind before schema 100. Restore the
        // exact earlier trigger definitions before removing the later views
        // that depend on the completion clock. TEMP predecessor setup stays
        // scoped to its connection and is not part of the persisted rewind.
        let had_retention: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name='learning_settings' AND type='table')",
            [], |row| row.get(0),
        )?;
        if had_retention {
            db.execute_batch(
                "DROP TABLE main.learning_settings;
                 DROP TABLE main.review_schedule_rebase;
                 DROP TRIGGER main.opening_learning_revision_update;
                 CREATE TRIGGER opening_learning_revision_update AFTER UPDATE ON learning
                 WHEN EXISTS(SELECT 1 FROM cards WHERE id=new.card_id AND kind='opening') BEGIN
                   INSERT INTO opening_learning_revision VALUES(new.card_id,1)
                   ON CONFLICT(card) DO UPDATE SET revision=revision+1;
                 END;",
            )?;
        }
        let had_capture: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name='capture_recall' AND type='table')",
            [], |row| row.get(0),
        )?;
        if had_capture {
            db.execute_batch(
                "DROP VIEW IF EXISTS main.capture_grant_eligible;
                 DROP TABLE IF EXISTS main.capture_grant;
                 DROP TRIGGER main.queue_work_invalidate;
                 CREATE TRIGGER queue_work_invalidate AFTER UPDATE OF availability_version,active ON prepared_queue
                 WHEN new.active=0 OR new.availability_version<>old.availability_version BEGIN
                    DELETE FROM queue_pending WHERE card_id=new.card_id;
                    DELETE FROM queue_issued WHERE card_id=new.card_id;
                 END;
                 DROP TRIGGER IF EXISTS main.capture_recall_unhold;
                 DROP VIEW IF EXISTS main.capture_recall_outstanding;
                 DROP TRIGGER IF EXISTS main.capture_candidate_marker_insert;
                 DROP TRIGGER IF EXISTS main.capture_candidate_marker_update;
                 DROP TRIGGER IF EXISTS main.capture_candidate_marker_delete;
                 DROP TRIGGER IF EXISTS main.capture_candidate_pending_insert;
                 DROP TRIGGER IF EXISTS main.capture_candidate_pending_update;
                 DROP TRIGGER IF EXISTS main.capture_candidate_pending_delete;
                 DROP TRIGGER IF EXISTS main.capture_candidate_availability_insert;
                 DROP TRIGGER IF EXISTS main.capture_candidate_availability_update;
                 DROP TRIGGER IF EXISTS main.capture_candidate_availability_delete;
                 DROP VIEW IF EXISTS main.capture_recall_candidate_input;
                 DROP TABLE IF EXISTS main.capture_recall_candidates;
                 DROP VIEW IF EXISTS main.capture_recall_start;
                 DROP VIEW IF EXISTS main.capture_recall_ready_before;
                 DROP VIEW main.capture_recall_waiting;
                 DROP VIEW main.capture_recall_eligible;
                 DROP TABLE main.capture_recall;",
            )?;
        }
        // Later cache and Spar tables must also be absent before schema 100.
        db.execute_batch(
            "DROP TABLE IF EXISTS main.tactic_correction_receipt;
             DROP TABLE IF EXISTS main.tactic_correction;
             DROP TABLE IF EXISTS stockfish_cache;
             DROP TABLE IF EXISTS spar_review_observations;
             DROP TABLE IF EXISTS spar_review_runs;
             DROP TABLE IF EXISTS spar_ply_evidence;
             DROP TABLE IF EXISTS spar_reports;
             DROP TABLE IF EXISTS spar_receipts;
             DROP TABLE IF EXISTS spar_games;
             DROP TABLE IF EXISTS spar_lines;
             DROP VIEW current_opening_route_pause;
             DROP VIEW active_opening_route_identity;
             DROP TRIGGER opening_catalog_line_epoch_insert;
             DROP TABLE opening_catalog_line_epoch;
             DROP TABLE retained_opening_first_ply;
             ALTER TABLE queue_issued DROP COLUMN opening_retry;
             DROP TABLE study_order_retry_defer;
             DROP TABLE study_order_retry_state;
             DROP TABLE study_recent_completion;
             DROP TABLE study_completion_clock;
             DROP TABLE opening_route_miss;",
        )?;
        Ok(())
    }

    #[cfg(test)]
    fn remove_cutoff_fixture(db: &Connection) -> Result<()> {
        crate::db::random_index::remove_fixture(db)?;
        // Rewind schema 123 before a disposable predecessor drops the
        // enrollment table and Queue columns referenced by the projection.
        db.execute_batch("DROP TABLE IF EXISTS drill_miss_receipt; DROP TABLE IF EXISTS game_puzzle_drills; DROP VIEW IF EXISTS queue_exchange_priority;
                          DROP TABLE IF EXISTS exchange_check;
                          DROP TRIGGER IF EXISTS exchange_remove;")?;
        db.execute_batch(
            "DROP TABLE IF EXISTS main.mistake_notes;
             DROP TABLE IF EXISTS main.mistake_note_receipts;
             DROP TABLE IF EXISTS main.mistake_import_receipts;",
        )?;
        cutoff_schema::remove_fixture(db)
    }

    /// Rewind Queue preferences on a disposable fixture before emulating an
    /// earlier schema. Preserve its saved settings, revision, and frozen days.
    #[cfg(test)]
    pub(crate) fn remove_daily_queue_preferences_fixture(db: &Connection) -> Result<()> {
        Self::remove_cutoff_fixture(db)?;
        let tx = db.unchecked_transaction()?;
        // These schema 88/94/99 images predate trend storage altogether.
        // Drop the projections, including the schema-127 repair scan column,
        // so the real stopped migration must build them from retained facts.
        tx.execute_batch(
            "DROP TABLE main.trend_impact;
             DROP TABLE main.coverage_defaults;
             DROP TABLE main.paste_reviews;
             DROP TABLE main.trend_recheck_stage;
             DROP TABLE main.trend_pending;
             DROP TABLE main.trend_repair;
             DROP TABLE main.trend_daily;
             DROP TABLE main.trend_fact;
             DROP TABLE main.trend_coverage;
             DROP TABLE main.trend_redate;
             DROP TABLE main.trend_wait;
             DROP TABLE main.trend_game;
             DROP TABLE main.trend_head;
             ALTER TABLE main.opening_pattern_evidence DROP COLUMN matched_positions;
             DROP TRIGGER main.opening_line_insert;
             DROP TRIGGER main.opening_catalog_card_insert;
             DROP VIEW main.current_opening_catalog_reply;",
        )?;
        // All three predecessors used the same inline label definitions.
        // Read the historical DDL without replaying unrelated data backfills.
        let prior = Self::create(Path::new(":memory:"), MISSED_MATE_REVIEW_SCHEMA)?;
        for name in [
            "opening_catalog_study_name", "current_opening_catalog_reply",
            "opening_line_insert", "opening_catalog_card_insert",
            "opening_catalog_choice_insert", "opening_catalog_choice_rename",
        ] {
            let sql: String = prior.query_row(
                "SELECT sql FROM main.sqlite_schema WHERE name=?1", [name], |r| r.get(0),
            )?;
            tx.execute_batch(&sql)?;
        }
        tx.prepare("SELECT study_label FROM main.current_opening_catalog_reply")?;
        ensure!(!tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name='trend_repair')
                 OR EXISTS(SELECT 1 FROM pragma_table_info('opening_pattern_evidence','main')
                           WHERE name='matched_positions')",
            [], |row| row.get::<_, bool>(0),
        )?, "Rewound predecessor still contains newer migration inputs");
        // These fixtures start at the current schema. Rewind comparison storage
        // too, so the real upgrade must install it on the predecessor image.
        tx.execute_batch(
            "DROP TABLE contrast_offer;
             DROP TABLE contrast_slot;
             DROP TABLE contrast_dirty;
             DROP TABLE contrast_pace;
             DROP TABLE contrast_learning;
             DROP TABLE contrast_receipt;
             DROP TABLE contrast_attempt;
             DROP TABLE contrast_cross;
             DROP TABLE contrast_pair;
             DROP TABLE contrast_head;
             DROP TABLE contrast_binding;
             ALTER TABLE study DROP COLUMN comparison;",
        )?;
        tx.execute_batch(
            "DROP TRIGGER new_opening_settings_revision;
             DROP TRIGGER study_order_pause;
             ALTER TABLE new_opening_settings DROP COLUMN tactics_paused;",
        )?;
        // SQLite needs a default while adding a NOT NULL column to populated
        // tables. Replace that initial value with each row's retained quota.
        for (table, default) in [("new_opening_settings", 20), ("daily_day", 0)] {
            for limit in ["opening_limit", "tactic_limit"] {
                tx.execute_batch(&format!(
                    "ALTER TABLE {table} ADD COLUMN predecessor_{limit} INTEGER NOT NULL DEFAULT {default}
                         CHECK(predecessor_{limit} BETWEEN 0 AND 20);
                     UPDATE {table} SET predecessor_{limit}={limit};
                     ALTER TABLE {table} DROP COLUMN {limit};
                     ALTER TABLE {table} RENAME COLUMN predecessor_{limit} TO {limit};",
                ))?;
            }
        }
        tx.execute_batch(
            "CREATE TRIGGER new_opening_settings_revision
             AFTER UPDATE OF paused, ordering, opening_limit, tactic_limit ON new_opening_settings
             BEGIN
                 UPDATE new_opening_settings SET revision=revision+1 WHERE singleton=NEW.singleton;
             END;
             CREATE TRIGGER study_order_pause AFTER UPDATE OF paused ON new_opening_settings
             WHEN new.paused<>old.paused
             BEGIN
                 UPDATE study_order_state SET revision=revision+1
                 WHERE singleton=1 AND (basis=revision OR captured_revision=revision);
             END;",
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Restore the collection-free predecessor layout in a disposable migration fixture.
    #[cfg(test)]
    pub(crate) fn remove_game_puzzle_fixture(db: &Connection) -> Result<()> {
        if Self::version(db)? >= GAME_TACTICS_CUTOFF_SCHEMA {
            Self::remove_cutoff_fixture(db)?;
        }
        db.execute_batch(
            "DROP INDEX IF EXISTS game_mate_first_miss;
             DROP TABLE game_puzzle_tactics_grade;
             DROP TABLE game_puzzle_study_seed;
             DROP TABLE game_puzzle_study_intake;
             DROP TRIGGER game_puzzle_study_occurrence_insert;
             DROP TRIGGER game_puzzle_study_occurrence_update;
             DROP TRIGGER game_puzzle_study_occurrence_delete;
             DROP TABLE game_puzzle_study_occurrences;
             DROP TRIGGER fence_revised_full_line_game_study;
             DROP TRIGGER fence_deleted_full_line_game_study;
             DROP TRIGGER invalidate_game_study_due;
             DROP TABLE game_puzzle_study;
             ALTER TABLE prepared_queue DROP COLUMN game_recency_exempt;
             ALTER TABLE lichess_plays DROP COLUMN game_study;
             ALTER TABLE queue_pending DROP COLUMN immediate;
             ALTER TABLE queue_issued DROP COLUMN immediate;
             DROP TABLE game_puzzle_launches;
             DROP TABLE game_puzzle_reuse_pending;
             DROP TABLE game_puzzle_archive;
             DROP TABLE game_puzzle_collection;
             DROP INDEX simple_collection_archive_pending;
             DROP INDEX simple_tactic_study_unpaused_archive;
             DROP INDEX tactic_personal_listed;
             ALTER TABLE simple_game_tactic_work DROP COLUMN collection_detector_revision;",
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn predecessor(path: &Path, version: i32) -> Result<Connection> {
        ensure!(
            (34..SCHEMA).contains(&version),
            "Unsupported test predecessor"
        );
        let db = Self::create(path, version)?;
        db.execute_batch(&STUDY_ORDER_ROUTE_DEFER.replace("CREATE TABLE", "CREATE TEMP TABLE"))?;
        // The current command code can seed an ordinary predecessor exercise.
        // Empty retry storage exists only on this fixture connection.
        db.execute_batch(&include_str!("opening_retry.sql").replace("CREATE TABLE", "CREATE TEMP TABLE"))?;
        db.execute_batch(OPENING_RETRY_SPACING)?;
        let recall_fixture = CAPTURE_RECALL.replace("CREATE TABLE", "CREATE TEMP TABLE")
            .replace("CREATE VIEW", "CREATE TEMP VIEW");
        let recall_fixture = if version < 67 {
            recall_fixture.replace("WHERE kind='tactic' AND tactic_captured=1", "WHERE 0")
        } else {
            recall_fixture
        };
        if version < CAPTURE_RECALL_SCHEMA { db.execute_batch(&recall_fixture)?; }
        db.execute_batch(&CAPTURE_RECALL_READY.replace("CREATE VIEW", "CREATE TEMP VIEW"))?;
        if version >= 67 {
            db.execute_batch(&CAPTURE_RECALL_CANDIDATES.replace("CREATE TABLE", "CREATE TEMP TABLE")
                .replace("CREATE INDEX capture_recall_candidate_order", "CREATE INDEX temp.capture_recall_candidate_order")
                .replace("CREATE VIEW", "CREATE TEMP VIEW")
                .replace("CREATE TRIGGER", "CREATE TEMP TRIGGER"))?;
        }
        db.execute_batch(
            "CREATE TEMP VIEW active_opening_route_identity AS SELECT id,0 AS epoch FROM active_opening_routes;
             CREATE TEMP VIEW current_opening_route_pause AS SELECT line,version FROM opening_route_miss WHERE 0;",
        )?;
        // Current fixture commands can seed an ordinary predecessor exercise.
        // Empty Game capabilities live only on this fixture connection.
        if version < GAME_OPENING_PRIORITY_SCHEMA {
            db.execute_batch(
                "CREATE TEMP VIEW opening_game_goals AS
                   SELECT NULL AS id,NULL AS target,NULL AS reply_epoch,NULL AS game_generation,
                          NULL AS game_prefix,NULL AS game_after WHERE 0;
                 CREATE TEMP VIEW ordinary_opening_active_goals AS
                   SELECT id FROM opening_priority INDEXED BY opening_priority_sequence
                   WHERE state IN ('preparing','pending','blocked');
                 CREATE TEMP TABLE opening_game_lease(singleton INTEGER PRIMARY KEY,work INTEGER,goal INTEGER,
                     generation INTEGER,introduction INTEGER);
                 CREATE TEMP TABLE study_order_game_scan(singleton INTEGER PRIMARY KEY,day TEXT,
                     after_goal INTEGER,waiting_work INTEGER);",
            )?;
        }
        // Current fixture seeders can populate their projection while writing
        // predecessor rows. The ephemeral table disappears on close, leaving
        // the actual predecessor file for the stopped migration.
        if version < 44 {
            db.execute_batch(
                &include_str!("opening_membership.sql")
                    .replace("CREATE TABLE", "CREATE TEMP TABLE"),
            )?;
            db.execute_batch(
                "CREATE TEMP VIEW saved_opening_versions AS
                 SELECT id,archived FROM openings WHERE alias_of IS NULL;",
            )?;
        }
        if version < 50 {
            db.execute_batch(
                "CREATE TEMP VIEW current_opening_cards AS
                SELECT * FROM cards WHERE kind='opening' AND opening_retired=0;
                CREATE TEMP VIEW active_opening_routes AS
                SELECT id,repertoire_id,color,route,start_at FROM authored_openings;",
            )?;
        }
        // Current fixture authoring also checks reuse eligibility while the
        // real predecessor remains unchanged for stopped migration.
        db.execute_batch(
            "CREATE TEMP VIEW opening_drill_path_input AS
             SELECT id,coalesce(octet_length(canonical_route)<=32768,0) AS available
             FROM openings;",
        )?;
        Ok(db)
    }

    /// Borrow the minimum current card-action schema when a migration test
    /// seeds retained work through the current runtime.
    #[cfg(test)]
    pub(crate) fn add_card_action_fixture(db: &Connection) -> Result<()> {
        db.execute_batch(STUDY_CARD_ACTIONS)?;
        db.execute_batch(include_str!("grouped_opening_pass.sql"))?;
        db.execute_batch(AUTHORED_PREFIX_ORDER)?;
        Self::add_legacy_tactic_order_fixture(db)
    }

    #[cfg(test)]
    pub(crate) fn remove_card_action_fixture(db: &Connection) -> Result<()> {
        Self::remove_legacy_tactic_order_fixture(db)?;
        if db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('study_order_entry') WHERE name='opening_prepared')",
            [], |row| row.get::<_, bool>(0),
        )? {
            db.execute_batch(
                "ALTER TABLE study_order_entry DROP COLUMN opening_prepared;
                 ALTER TABLE study_order_entry DROP COLUMN opening_singleton;",
            )?;
        }
        db.execute_batch(
            "DROP TABLE study_card_holds; DROP TABLE study_card_marks;
             DROP TABLE study_card_annotations; DROP TABLE study_card_action_receipts;
             ALTER TABLE cards DROP COLUMN personal_editable;
             DROP TABLE opening_pass_issued; DROP TABLE queue_opening_pass;
             DROP INDEX queue_tactic_pending_order;
             ALTER TABLE study_order_state DROP COLUMN opening_unavailable;
             ALTER TABLE study_order_state DROP COLUMN grouped_ready;
             ALTER TABLE study_order_state DROP COLUMN authored_prefix_ready;
             ALTER TABLE study_order_entry DROP COLUMN opening_pass;",
        )?;
        Ok(())
    }

    /// Let the current Study command seed a real legacy receipt. Restore the
    /// predecessor's column shape before exercising its stopped migration.
    #[cfg(test)]
    pub(crate) fn with_opening_receipt_fixture<T>(
        db: &mut Connection,
        seed: impl FnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        db.execute_batch(
            "ALTER TABLE opening_session_receipt ADD COLUMN play_repertoire TEXT;
             ALTER TABLE opening_session_receipt ADD COLUMN play_color TEXT;",
        )?;
        let result = seed(db);
        db.execute_batch(
            "ALTER TABLE opening_session_receipt DROP COLUMN play_color;
             ALTER TABLE opening_session_receipt DROP COLUMN play_repertoire;",
        )?;
        result
    }

    /// Borrow the current Queue's focus shapes only while seeding an old database.
    #[cfg(test)]
    pub(crate) fn add_opening_focus_fixture(db: &Connection) -> Result<()> {
        db.execute_batch("ALTER TABLE study ADD COLUMN comparison INTEGER")?;
        db.execute_batch(include_str!("opening_study_focus.sql"))?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn remove_opening_focus_fixture(db: &Connection) -> Result<()> {
        db.execute_batch(
            "ALTER TABLE study DROP COLUMN comparison; DROP TABLE opening_study_focus;
             DROP INDEX queue_opening_focus_pending;
             DROP TRIGGER queue_pending_replaced_focus;
             ALTER TABLE queue_issued DROP COLUMN opening_focus;
             ALTER TABLE queue_pending DROP COLUMN opening_focus;
             ALTER TABLE study_add_new DROP COLUMN opening_focus;",
        )?;
        Ok(())
    }

    /// Issue through the current Queue while seeding pre-67 migration data.
    /// The predecessor treated all fixture tactics as ordinary daily work.
    #[cfg(test)]
    pub(crate) fn add_legacy_tactic_order_fixture(db: &Connection) -> Result<()> {
        db.execute_batch(STUDY_SUMMARY_BUCKET)?;
        Self::add_opening_focus_fixture(db)?;
        Self::add_game_study_queue_fixture(db)?;
        db.execute_batch(
            "ALTER TABLE prepared_queue ADD COLUMN tactic_source TEXT;
             ALTER TABLE prepared_queue ADD COLUMN tactic_hold_until TEXT;
             ALTER TABLE prepared_queue ADD COLUMN game_played_day TEXT;
             CREATE TABLE game_puzzle_day(card TEXT PRIMARY KEY,played_day TEXT);
             CREATE INDEX prepared_immediate_game ON prepared_queue(game_played_day,availability_version,card_id);
             DROP INDEX prepared_ordinary_tactic;
             CREATE INDEX prepared_ordinary_tactic ON prepared_queue(card_id);
             CREATE INDEX prepared_immediate_tactic ON prepared_queue(card_id);
             CREATE INDEX prepared_reserved_regular_new ON prepared_queue(kind,card_id);
             ALTER TABLE study_order_entry ADD COLUMN affects_kind_order INTEGER NOT NULL DEFAULT 1;",
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn remove_legacy_tactic_order_fixture(db: &Connection) -> Result<()> {
        Self::remove_opening_focus_fixture(db)?;
        Self::remove_game_study_queue_fixture(db)?;
        db.execute_batch(
            "ALTER TABLE attempts DROP COLUMN summary_bucket;
             DROP INDEX prepared_immediate_tactic;
             DROP INDEX prepared_immediate_game;
             DROP TABLE game_puzzle_day;
             ALTER TABLE prepared_queue DROP COLUMN game_played_day;
             DROP INDEX prepared_reserved_regular_new;
             DROP INDEX prepared_ordinary_tactic;
             CREATE INDEX prepared_ordinary_tactic ON prepared_queue(card_id)
               WHERE kind='tactic' AND active=1 AND reserved=0 AND due_at IS NULL AND capture_order IS NULL;
             ALTER TABLE prepared_queue DROP COLUMN tactic_hold_until;
             ALTER TABLE prepared_queue DROP COLUMN tactic_source;
             ALTER TABLE study_order_entry DROP COLUMN affects_kind_order;",
        )?;
        Ok(())
    }

    /// Borrow neutral Queue columns while issuing or preparing old test data.
    #[cfg(test)]
    pub(crate) fn add_game_study_queue_fixture(db: &Connection) -> Result<()> {
        db.execute_batch(
            "ALTER TABLE prepared_queue ADD COLUMN game_recency_exempt INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE queue_pending ADD COLUMN immediate INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE queue_issued ADD COLUMN immediate INTEGER NOT NULL DEFAULT 0;",
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn remove_game_study_queue_fixture(db: &Connection) -> Result<()> {
        db.execute_batch(
            "ALTER TABLE prepared_queue DROP COLUMN game_recency_exempt;
             ALTER TABLE queue_pending DROP COLUMN immediate;
             ALTER TABLE queue_issued DROP COLUMN immediate;",
        )?;
        Ok(())
    }

    fn create(path: &Path, version: i32) -> Result<Connection> {
        let db = Connection::open(path)?;
        Self::configure(&db)?;
        db.execute_batch("PRAGMA journal_mode=WAL; BEGIN IMMEDIATE;")?;
        db.execute_batch(include_str!("schema.sql"))?;
        db.execute_batch(include_str!("opening_policy.sql"))?;
        db.execute_batch(include_str!("opening_order.sql"))?;
        db.execute_batch(include_str!("game_pipeline.sql"))?;
        db.execute_batch(include_str!("prepared_queue.sql"))?;
        db.execute_batch(include_str!("job_turns.sql"))?;
        db.execute_batch(include_str!("operation_bounds.sql"))?;
        db.execute_batch(include_str!("job_admission.sql"))?;
        db.execute_batch(include_str!("coverage.sql"))?;
        db.execute_batch(include_str!("coverage_order.sql"))?;
        db.execute_batch(include_str!("gap_batches.sql"))?;
        db.execute_batch(include_str!("lichess_packs.sql"))?;
        db.execute_batch(include_str!("lichess_start_revision.sql"))?;
        crate::games::upgrade(&db)?;
        db.execute_batch(include_str!("detectors.sql"))?;
        db.execute_batch(include_str!("card_availability.sql"))?;
        db.execute_batch(include_str!("tactic_qualification.sql"))?;
        db.execute_batch(include_str!("opening_replacement.sql"))?;
        upgrade_views(&db)?;
        db.execute_batch(include_str!("rank_apply.sql"))?;
        crate::catalog::migrate_opening_identities(&db)?;
        db.execute_batch(include_str!("game_feedback.sql"))?;
        db.execute_batch(include_str!("daily_queue.sql"))?;
        db.execute_batch(include_str!("daily_mix.sql"))?;
        db.execute_batch(include_str!("tactic_capture.sql"))?;
        db.execute_batch(include_str!("forecast_claim.sql"))?;
        db.execute_batch(include_str!("opening_misses.sql"))?;
        db.execute_batch(include_str!("study_add_new.sql"))?;
        db.execute_batch(include_str!("book_miss.sql"))?;
        db.execute_batch(ASSESSMENT_KIND)?;
        db.execute_batch(STUDY_DAY_INTAKE)?;
        db.execute_batch(DAILY_GAME_SYNC)?;
        db.execute_batch(OPENING_REVIEWS)?;
        db.execute_batch(ROOTED_OPENINGS)?;
        db.execute_batch(OPENING_PLAYBACK)?;
        if version >= 35 {
            db.execute_batch(OPENING_ROUTE_COMPLETION)?;
        }
        db.execute(
            "INSERT INTO metadata VALUES (?1)",
            [format!("{:032x}", rand::random::<u128>())],
        )?;
        db.execute_batch("PRAGMA application_id=1414352946;")?;
        if version >= 36 {
            db.execute_batch(APPROVED_OPENING_EDITS)?;
        }
        if version >= 37 {
            upgrade_study_boundary(&db)?;
        }
        if version >= 38 {
            upgrade_captured_tactic_retirement(&db)?;
        }
        if version >= 39 {
            db.execute_batch(OPENING_PLAYBACK_DELAY)?;
        }
        if version >= 40 {
            upgrade_drill(&db)?;
        }
        if version >= 41 {
            crate::game_departure::upgrade(&db)?;
        }
        if version >= 42 {
            db.execute_batch(STUDY_ANSWER_ARCHIVE)?;
        }
        if version >= 43 {
            db.execute_batch(include_str!("game_departure_refresh.sql"))?;
        }
        if version >= 44 {
            db.execute_batch(include_str!("opening_membership.sql"))?;
            db.execute_batch(include_str!("opening_line_label.sql"))?;
            db.execute_batch(crate::catalog::GAP_MEMBERSHIP_CURSOR)?;
        }
        if version >= 45 {
            db.execute_batch(include_str!("study_order.sql"))?;
        }
        if version >= 46 {
            db.execute_batch(include_str!("fork_findings.sql"))?;
        }
        if version >= 47 {
            db.execute_batch(include_str!("archived_capture_positions.sql"))?;
        }
        if version >= 48 {
            db.execute_batch(include_str!("repertoire_names.sql"))?;
        }
        if version >= 49 {
            db.execute_batch(include_str!("fork_review.sql"))?;
        }
        if version >= 50 {
            upgrade_opening_catalog(&db)?;
        }
        if version >= 51 {
            db.execute_batch(include_str!("qualified_game_forks.sql"))?;
        }
        if version >= 52 {
            upgrade_study_order_grade(&db)?;
        }
        if version >= 53 {
            db.execute_batch(STUDY_REPERTOIRE_LABELS)?;
        }
        if version >= 54 {
            upgrade_issued_repertoire_labels(&db)?;
        }
        if version >= 55 {
            db.execute_batch(GAME_ARCHIVE_BASIS)?;
        }
        if version >= 56 {
            db.execute_batch(include_str!("position_notes.sql"))?;
        }
        if version >= 57 {
            db.execute_batch(include_str!("fork_solutions.sql"))?;
        }
        if version >= 58 {
            db.execute_batch(STUDY_CARD_ACTIONS)?;
        }
        if version >= 59 {
            db.execute_batch(include_str!("grouped_opening_pass.sql"))?;
        }
        if version >= 60 {
            db.execute_batch(AUTHORED_PREFIX_ORDER)?;
        }
        if version >= 61 {
            db.execute_batch(OPENING_DUE_PROJECTION)?;
        }
        if version >= 62 {
            db.execute_batch(include_str!("game_tactic_feedback.sql"))?;
        }
        if version >= 63 {
            db.execute_batch(include_str!("game_mates.sql"))?;
        }
        if version >= 64 {
            db.execute_batch(include_str!("fork_payoff_recheck.sql"))?;
        }
        if version >= 65 {
            db.execute_batch(OPENING_VARIANTS)?;
        }
        if version >= 66 {
            db.execute_batch(GAME_SOURCE_BASIS)?;
            db.execute_batch(OPENING_PATTERNS)?;
            db.execute_batch(OPENING_STUDY_PLAY)?;
        }
        if version >= 67 {
            db.execute_batch(include_str!("tactic_backlog.sql"))?;
        }
        if version >= 68 {
            db.execute_batch(include_str!("fork_capture_precedence.sql"))?;
            db.execute_batch(include_str!("tactic_backlog_projection.sql"))?;
        }
        if version >= 69 {
            db.execute_batch(include_str!("immediate_tactics.sql"))?;
        }
        if version >= 70 {
            db.execute_batch(include_str!("game_puzzle_recency.sql"))?;
        }
        if version >= 71 {
            db.execute_batch(STUDY_SUMMARY_BUCKET)?;
        }
        if version >= CAPTURE_ANSWER_SCHEMA {
            db.execute_batch(include_str!("capture_answer_recheck.sql"))?;
        }
        if version >= 73 {
            db.execute_batch(include_str!("opening_study_branches.sql"))?;
        }
        if version >= STUDY_ORDER_FENCE_SCHEMA {
            db.execute_batch(include_str!("fence_study_order.sql"))?;
        }
        if version >= OPENING_STUDY_FOCUS_SCHEMA {
            db.execute_batch(include_str!("opening_study_focus.sql"))?;
        }
        if version >= MOVE_GLYPH_SCHEMA {
            db.execute_batch(include_str!("move_glyphs.sql"))?;
        }
        if version >= CANONICAL_OPENING_ROUTE_SCHEMA {
            db.execute_batch(include_str!("canonical_opening_routes.sql"))?;
        }
        if version >= QUEUE_SETTINGS_REVISION_SCHEMA {
            db.execute_batch(include_str!("queue_settings_revision.sql"))?;
        }
        if version >= OPENING_MISS_AUTHORITY_SCHEMA {
            db.execute_batch(include_str!("opening_miss_authority.sql"))?;
        }
        if version >= GAME_UPLOAD_RECEIPT_SCHEMA {
            db.execute_batch(include_str!("game_upload_receipt.sql"))?;
        }
        if version >= OPENING_WITNESS_FENCE_SCHEMA {
            db.execute_batch(include_str!("fence_unvalidated_opening_order.sql"))?;
        }
        if version >= GAME_PAYLOAD_SCHEMA {
            db.execute_batch(include_str!("priority_slot_ordinal.sql"))?;
            db.execute_batch(include_str!("coverage_apply_receipt.sql"))?;
            db.execute_batch(include_str!("game_fork_review.sql"))?;
            db.execute_batch(include_str!("game_payload_store.sql"))?;
            db.execute_batch(include_str!("opening_book_authority.sql"))?;
            db.execute("UPDATE game_payload_migration SET ready=1 WHERE singleton=1", [])?;
        }
        if version >= STUDY_ROUTE_DEFER_SCHEMA {
            db.execute_batch(STUDY_ORDER_ROUTE_DEFER)?;
        }
        if version >= GAME_OPENING_PRIORITY_SCHEMA {
            db.execute_batch(GAME_OPENING_PRIORITY)?;
        }
        if version >= RESPONSIVE_STUDY_SCHEMA {
            db.execute_batch(RESPONSIVE_STUDY_ORDER)?;
        }
        if version >= PRIORITY_GAP_SCHEMA {
            db.execute_batch(PRIORITY_GAP_PROJECTION)?;
        }
        if version >= COMBINED_COVERAGE_SCHEMA {
            db.execute_batch(COMBINED_COVERAGE)?;
            db.execute_batch(COVERAGE_ARCHIVE_INDEX)?;
        }
        if version >= PREPARED_OPENING_SCHEMA {
            db.execute_batch(PREPARED_OPENING_CONTENT)?;
        }
        if version >= TACTIC_DETECTOR_SCHEMA {
            install_tactic_detectors(&db)?;
        }
        if version >= OPENING_CORRECTION_SCHEMA {
            db.execute_batch(OPENING_CORRECTION_COUNT)?;
        }
        if version >= SIMPLE_GAME_TACTICS_SCHEMA {
            install_simple_game_tactics(&db)?;
        }
        if version >= QUEUE_REBUILD_SCHEMA {
            install_queue_rebuild(&db)?;
        }
        if version >= MISSED_MATE_REVIEW_SCHEMA {
            db.execute_batch(include_str!("missed_mate_review.sql"))?;
        }
        if version >= GAME_MATERIAL_MATE_SCHEMA {
            db.execute_batch(GAME_MATERIAL_MATE_WITHDRAWALS)?;
        }
        if version >= GAME_PUZZLE_COLLECTION_SCHEMA {
            db.execute_batch(include_str!("game_puzzle_collection.sql"))?;
        }
        if version >= GAME_PUZZLE_FILTER_SCHEMA {
            db.execute_batch(include_str!("game_puzzle_filters.sql"))?;
        }
        if version >= GAME_MATERIAL_VERDICT_SCHEMA {
            db.execute_batch(include_str!("material_verdicts.sql"))?;
        }
        if version >= GAME_PUZZLE_STUDY_SCHEMA {
            db.execute_batch(include_str!("game_puzzle_study.sql"))?;
        }
        if version >= OPENING_ROUTE_MISS_SCHEMA {
            Self::install_opening_retry(&db, version >= OPENING_RETRY_SPACING_SCHEMA)?;
        }
        if version == STOCKFISH_CACHE_SCHEMA {
            db.execute_batch(include_str!("stockfish_cache.sql"))?;
        }
        if version >= DAILY_QUEUE_PREFERENCES_SCHEMA {
            db.execute_batch(DAILY_QUEUE_PREFERENCES)?;
        }
        if version >= SPAR_SCHEMA {
            db.execute_batch(include_str!("spar.sql"))?;
        }
        if version >= SPAR_REVIEW_SCHEMA {
            db.execute_batch(include_str!("spar/review.sql"))?;
        }
        if version >= CAPTURE_RECALL_SCHEMA {
            db.execute_batch(CAPTURE_RECALL)?;
            db.execute_batch(CAPTURE_RECALL_BACKFILL)?;
        }
        if version >= RETENTION_SCHEMA {
            db.execute_batch(CAPTURE_RECALL_READY)?;
            db.execute_batch(CAPTURE_RECALL_RESERVATION)?;
            Self::install_capture_recall_candidates(&db)?;
            db.execute_batch(include_str!("learning_settings.sql"))?;
            db.execute_batch(include_str!("learning_assessment_revision.sql"))?;
            db.execute_batch(include_str!("review_schedule_rebase.sql"))?;
        }
        if version >= TACTIC_CORRECTION_SCHEMA { db.execute_batch(include_str!("tactic_correction.sql"))?; }
        if version >= GAME_TACTICS_CUTOFF_SCHEMA { cutoff_schema::install(&db)?; }
        if version >= MISTAKE_NOTES_SCHEMA { db.execute_batch(include_str!("mistake_notes.sql"))?; }
        if version >= MISSED_ONLY_SCHEMA { db.execute_batch(missed_only::LAYOUT)?; }
        #[cfg(test)]
        if (RETENTION_SCHEMA..CAPTURE_EXPIRY_SCHEMA).contains(&version) {
            // Historical fixtures must reproduce the former waiting-only trigger.
            db.execute_batch("DROP TRIGGER capture_recall_unhold")?;
            db.execute_batch(&CAPTURE_RECALL_UNHOLD.replace("capture_recall_outstanding", "capture_recall_waiting"))?;
        }
        if version >= TACTIC_STORAGE_SCHEMA {
            db.execute_batch(tactic_storage::INSTALL)?;
        }
        if version >= OPENING_EDGE_SCHEMA {
            db.execute_batch(crate::opening_edges::INSTALL)?;
        }
        if version >= CONTRAST_SCHEMA { install_contrast(&db)?; }
        if version >= CAPTURE_GRANT_SCHEMA { db.execute_batch(CAPTURE_GRANT)?; }
        if version >= DAILY_ENCOUNTER_SCHEMA { db.execute_batch(DAILY_ENCOUNTER)?; }
        if version >= REVIEW_SCHEMA { install_review_layout(&db)?; }
        if version >= DEFAULTS_SCHEMA { install_defaults_layout(&db)?; }
        if version >= IMPACT_SCHEMA { install_impact_layout(&db)?; }
        if version >= EXCHANGE_SCHEMA { install_exchange_layout(&db)?; }
        if version >= MOTIF_SCHEMA { db.execute_batch(DRILL_LAYOUT)?; }
        if version >= PRACTICE_SCHEMA { install_practice_layout(&db)?; }
        if version >= RANDOM_SCHEMA { crate::db::random_index::install(&db)?; }
        if version >= TREND_SCHEMA {
            db.execute_batch(crate::games::trends::INSTALL)?;
            if version >= LABEL_SCHEMA {
                install_schema_127(&db)?;
                if version >= SCHEMA { pgn_schema::install(&db)?; }
            }
            db.execute_batch(crate::capture_publication::simplest::RECHECK_INSTALL)?;
        }
        db.pragma_update(None, "user_version", version)?;
        db.execute_batch("COMMIT;")?;
        #[cfg(test)]
        if version < DAILY_ENCOUNTER_SCHEMA {
            db.execute_batch(&DAILY_ENCOUNTER.replace("CREATE TABLE", "CREATE TEMP TABLE"))?;
        }
        #[cfg(test)]
        if version < CAPTURE_GRANT_SCHEMA {
            // Permit current test commands to seed a predecessor without
            // persisting any new credit or schema in the historical file.
            db.execute_batch(&CAPTURE_GRANT.split("CREATE TRIGGER").next().unwrap()
                .replace("CREATE TABLE", "CREATE TEMP TABLE")
                .replace("CREATE VIEW", "CREATE TEMP VIEW"))?;
        }
        #[cfg(test)]
        if version < OPENING_EDGE_SCHEMA {
            if version < 50 {
                db.execute_batch("CREATE TEMP TABLE opening_catalog_head(repertoire TEXT,color TEXT,generation INTEGER)")?;
            }
            db.execute_batch(&crate::opening_edges::INSTALL.split("CREATE TRIGGER").next().unwrap().replace("CREATE TABLE", "CREATE TEMP TABLE"))?;
        }
        // Current test consumers can seed real historical files without adding
        // new persisted schema to those predecessors.
        #[cfg(test)]
        if version < TACTIC_CORRECTION_SCHEMA {
            db.execute_batch(&include_str!("tactic_correction.sql").replace("CREATE TABLE", "CREATE TEMP TABLE"))?;
        }
        #[cfg(test)]
        if version < RETENTION_SCHEMA {
            db.execute_batch(&include_str!("learning_settings.sql").replace("CREATE TABLE", "CREATE TEMP TABLE"))?;
            db.execute("UPDATE temp.learning_settings SET retention_percent=90", [])?;
            db.execute_batch(&include_str!("review_schedule_rebase.sql").replace("CREATE TABLE", "CREATE TEMP TABLE"))?;
        }
        Ok(db)
    }

    pub(crate) fn with_read_snapshot<T>(
        db: &Connection, read: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let snapshot = db.unchecked_transaction()?;
        read(&snapshot)
    }

    pub(crate) fn version(db: &Connection) -> Result<i32> {
        Ok(db.pragma_query_value(None, "user_version", |row| row.get(0))?)
    }

    /// The caller holds the same exclusive file lock as the running service.
    fn install_capture_recall_candidates(db: &Connection) -> Result<()> {
        // A ready but abandoned confirmation may be offered through ordinary
        // backlog order. Waiting confirmations must retain a reservation so
        // the ordinary indexed backlog never scans arbitrarily many of them.
        // Schema 107 could delete the priority reservation of a recaptured
        // waiting confirmation when held. Its marker retained the owed work.
        // Recover exactly those unheld, unreserved waiting identities on the
        // stopped migration, using the predecessor's ordinary recall basis.
        db.execute(
            "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at)
             SELECT p.card_id,p.kind,p.availability_version,0,0 FROM capture_recall_waiting w
             JOIN prepared_queue p ON p.card_id=w.card_id
             WHERE p.active=1 AND p.tactic_source='captured' AND p.tactic_hold_until IS NULL
               AND NOT EXISTS(SELECT 1 FROM queue_pending q WHERE q.card_id=p.card_id)
               AND NOT EXISTS(SELECT 1 FROM queue_issued q WHERE q.card_id=p.card_id)
             ORDER BY p.card_id", [],
        )?;
        let orphaned_waiting: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM capture_recall_waiting w
             JOIN prepared_queue p ON p.card_id=w.card_id
             WHERE p.active=1 AND p.tactic_source='captured' AND p.tactic_hold_until IS NULL
             AND (p.reserved=0
                 OR (NOT EXISTS(SELECT 1 FROM queue_pending q WHERE q.card_id=p.card_id)
                     AND NOT EXISTS(SELECT 1 FROM queue_issued q WHERE q.card_id=p.card_id))
                 OR EXISTS(SELECT 1 FROM queue_pending q WHERE q.card_id=p.card_id AND q.availability<>p.availability_version)
                 OR EXISTS(SELECT 1 FROM queue_issued q WHERE q.card_id=p.card_id AND q.availability<>p.availability_version)))",
            [], |row| row.get(0),
        )?;
        ensure!(!orphaned_waiting, "Retained waiting capture confirmation lacks a coherent reservation");
        db.execute_batch(CAPTURE_RECALL_UNHOLD)?;
        db.execute_batch(CAPTURE_RECALL_CANDIDATES)?;
        Ok(())
    }

    // A predecessor may already have released a hold after the confirmation
    // matured, leaving no reservation. This is indistinguishable from a later
    // deliberate abandonment. Refuse to guess while ordinary Captured selection
    // cannot offer it. Only the stopped upgrade inspects these retained facts.
    fn check_retained_capture_expiry(db: &Connection) -> Result<()> {
        let now = chrono::Local::now();
        let ambiguous: bool = db.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM study_card_holds h
                JOIN prepared_queue p ON p.card_id=h.card
                JOIN capture_recall_outstanding r ON r.card_id=p.card_id
                WHERE h.until_day<=?1 AND p.active=1 AND p.tactic_source='captured'
                  AND p.tactic_hold_until IS NULL AND p.due_at>?2
                  AND NOT EXISTS(SELECT 1 FROM queue_pending q WHERE q.card_id=p.card_id)
                  AND NOT EXISTS(SELECT 1 FROM queue_issued q WHERE q.card_id=p.card_id))",
            (now.date_naive().to_string(), now.timestamp()), |row| row.get(0),
        )?;
        ensure!(!ambiguous,
            "Cannot determine whether a previously held capture confirmation was abandoned or lost before its review is due. Migration stopped without changing the database.");
        Ok(())
    }

    fn migrate_prior(path: &Path) -> Result<()> {
        let mut db = Self::open_for_migration(path, Duration::from_secs(2))?;
        let version = Self::version(&db)?;
        if version < CAPTURE_EXPIRY_SCHEMA {
            Self::migrate_through_capture_expiry(path, &mut db, version)?;
        }
        let version = Self::version(&db)?;
        ensure!(matches!(version, CAPTURE_EXPIRY_SCHEMA | missed_only::INCOMPLETE | MISSED_ONLY_SCHEMA | TACTIC_STORAGE_SCHEMA | OPENING_EDGE_SCHEMA | CONTRAST_SCHEMA | CAPTURE_GRANT_SCHEMA | DAILY_ENCOUNTER_SCHEMA | TREND_SCHEMA | REVIEW_SCHEMA | DEFAULTS_SCHEMA | IMPACT_SCHEMA | EXCHANGE_SCHEMA | MOTIF_SCHEMA | PRACTICE_SCHEMA | RANDOM_SCHEMA | LABEL_SCHEMA | SCHEMA),
                "this Tempo database requires a different release");
        Self::require_mistake_layout(&db)?;
        Self::require_capture_expiry_layout(&db)?;
        ensure!(Self::current_game_layout(&db)? && !Self::has_legacy_stockfish_cache(&db)?,
                "earlier candidate layout is unsupported");
        // INCOMPLETE is an interruption marker (113000), not a newer layout.
        if matches!(version, TACTIC_STORAGE_SCHEMA | OPENING_EDGE_SCHEMA | CONTRAST_SCHEMA | CAPTURE_GRANT_SCHEMA | DAILY_ENCOUNTER_SCHEMA | TREND_SCHEMA | REVIEW_SCHEMA | DEFAULTS_SCHEMA | IMPACT_SCHEMA | EXCHANGE_SCHEMA | MOTIF_SCHEMA | PRACTICE_SCHEMA | RANDOM_SCHEMA | LABEL_SCHEMA | SCHEMA) {
            tactic_storage::check_layout(&db)?;
        }
        if matches!(version, CAPTURE_EXPIRY_SCHEMA | missed_only::INCOMPLETE) {
            missed_only::migrate(&mut db)?;
        }
        missed_only::require_layout(&db)?;
        crate::game_tactic_reconcile::finish(&mut db)
    }

    fn migrate_through_capture_expiry(path: &Path, db: &mut Connection, version: i32) -> Result<()> {
        if version < GAME_MATERIAL_MATE_SCHEMA {
            Self::migrate_through_missed_mate_review(path)?;
        }
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let previous = Self::version(&tx)?;
        if (RETENTION_SCHEMA..CAPTURE_EXPIRY_SCHEMA).contains(&previous) {
            // A held confirmation can mature while waiting for release. Restore
            // its reservation by outstanding identity only at actual unhold.
            // Do not re-enrol already abandoned, unheld offers on upgrade.
            Self::check_retained_capture_expiry(&tx)?;
            tx.execute_batch("DROP TRIGGER capture_recall_unhold")?;
            tx.execute_batch(CAPTURE_RECALL_UNHOLD)?;
            Self::require_capture_expiry_layout(&tx)?;
        }
        if previous == MISTAKE_NOTES_SCHEMA {
            Self::require_mistake_layout(&tx)?;
            tx.pragma_update(None, "user_version", CAPTURE_EXPIRY_SCHEMA)?;
            tx.commit()?;
            return Ok(());
        }
        if matches!(previous, TACTIC_CORRECTION_SCHEMA | GAME_TACTICS_CUTOFF_SCHEMA) {
            if previous == TACTIC_CORRECTION_SCHEMA {
                cutoff_schema::install(&tx)?;
            }
            Self::require_cutoff_layout(&tx)?;
            tx.execute_batch(include_str!("mistake_notes.sql"))?;
            tx.pragma_update(None, "user_version", CAPTURE_EXPIRY_SCHEMA)?;
            tx.commit()?;
            return Ok(());
        }
        if previous == RETENTION_SCHEMA {
            tx.execute_batch(include_str!("tactic_correction.sql"))?;
            tx.execute_batch(include_str!("mistake_notes.sql"))?;
            crate::study_store::migrate_active_correction(&tx)?;
            cutoff_schema::install(&tx)?;
            tx.pragma_update(None, "user_version", CAPTURE_EXPIRY_SCHEMA)?;
            tx.commit()?;
            return Ok(());
        }
        if previous == CAPTURE_RECALL_SCHEMA {
            tx.execute_batch(CAPTURE_RECALL_READY)?;
            tx.execute_batch(CAPTURE_RECALL_RESERVATION)?;
            Self::install_capture_recall_candidates(&tx)?;
            // Schema 107 first restores unequivocally waiting reservations.
            Self::check_retained_capture_expiry(&tx)?;
            crate::learning_store::migrate(&tx)?;
            tx.execute_batch(include_str!("review_schedule_rebase.sql"))?;
            crate::queue_store::review_schedule_changed(&tx)?;
            tx.execute_batch(include_str!("tactic_correction.sql"))?;
            tx.execute_batch(include_str!("mistake_notes.sql"))?;
            crate::study_store::migrate_active_correction(&tx)?;
            cutoff_schema::install(&tx)?;
            tx.pragma_update(None, "user_version", CAPTURE_EXPIRY_SCHEMA)?;
            tx.commit()?;
            return Ok(());
        }
        if previous == SPAR_REVIEW_SCHEMA {
            tx.execute_batch(CAPTURE_RECALL)?;
            tx.execute_batch(CAPTURE_RECALL_BACKFILL)?;
            tx.execute_batch(CAPTURE_RECALL_READY)?;
            tx.execute_batch(CAPTURE_RECALL_RESERVATION)?;
            Self::install_capture_recall_candidates(&tx)?;
            crate::learning_store::migrate(&tx)?;
            tx.execute_batch(include_str!("review_schedule_rebase.sql"))?;
            crate::queue_store::review_schedule_changed(&tx)?;
            tx.execute_batch(include_str!("tactic_correction.sql"))?;
            tx.execute_batch(include_str!("mistake_notes.sql"))?;
            crate::study_store::migrate_active_correction(&tx)?;
            cutoff_schema::install(&tx)?;
            tx.pragma_update(None, "user_version", CAPTURE_EXPIRY_SCHEMA)?;
            tx.commit()?;
            return Ok(());
        }
        if previous == SPAR_SCHEMA {
            tx.execute_batch(include_str!("spar/review.sql"))?;
            tx.execute_batch(CAPTURE_RECALL)?;
            tx.execute_batch(CAPTURE_RECALL_BACKFILL)?;
            tx.execute_batch(CAPTURE_RECALL_READY)?;
            tx.execute_batch(CAPTURE_RECALL_RESERVATION)?;
            Self::install_capture_recall_candidates(&tx)?;
            crate::learning_store::migrate(&tx)?;
            tx.execute_batch(include_str!("review_schedule_rebase.sql"))?;
            crate::queue_store::review_schedule_changed(&tx)?;
            tx.execute_batch(include_str!("tactic_correction.sql"))?;
            tx.execute_batch(include_str!("mistake_notes.sql"))?;
            crate::study_store::migrate_active_correction(&tx)?;
            cutoff_schema::install(&tx)?;
            tx.pragma_update(None, "user_version", CAPTURE_EXPIRY_SCHEMA)?;
            tx.commit()?;
            return Ok(());
        }
        if previous == DAILY_QUEUE_PREFERENCES_SCHEMA {
            tx.execute_batch(include_str!("spar.sql"))?;
            tx.execute_batch(include_str!("spar/review.sql"))?;
            tx.execute_batch(CAPTURE_RECALL)?;
            tx.execute_batch(CAPTURE_RECALL_BACKFILL)?;
            tx.execute_batch(CAPTURE_RECALL_READY)?;
            tx.execute_batch(CAPTURE_RECALL_RESERVATION)?;
            Self::install_capture_recall_candidates(&tx)?;
            crate::learning_store::migrate(&tx)?;
            tx.execute_batch(include_str!("review_schedule_rebase.sql"))?;
            crate::queue_store::review_schedule_changed(&tx)?;
            tx.execute_batch(include_str!("tactic_correction.sql"))?;
            tx.execute_batch(include_str!("mistake_notes.sql"))?;
            crate::study_store::migrate_active_correction(&tx)?;
            cutoff_schema::install(&tx)?;
            tx.pragma_update(None, "user_version", CAPTURE_EXPIRY_SCHEMA)?;
            tx.commit()?;
            return Ok(());
        }
        if matches!(previous, OPENING_ROUTE_MISS_SCHEMA | STOCKFISH_CACHE_SCHEMA | STOCKFISH_SIDECAR_SCHEMA | OPENING_RETRY_SPACING_SCHEMA) {
            ensure!(Self::current_game_layout(&tx)?
                    && Self::has_legacy_stockfish_cache(&tx)? == (previous == STOCKFISH_CACHE_SCHEMA),
                    "earlier candidate layout is unsupported");
            if previous == STOCKFISH_CACHE_SCHEMA {
                tx.execute_batch("DROP TABLE stockfish_cache;")?;
            }
            if previous < OPENING_RETRY_SPACING_SCHEMA {
                tx.execute_batch(OPENING_RETRY_SPACING)?;
            }
            tx.execute_batch(DAILY_QUEUE_PREFERENCES)?;
            tx.execute_batch(include_str!("spar.sql"))?;
            tx.execute_batch(include_str!("spar/review.sql"))?;
            tx.execute_batch(CAPTURE_RECALL)?;
            tx.execute_batch(CAPTURE_RECALL_BACKFILL)?;
            tx.execute_batch(CAPTURE_RECALL_READY)?;
            tx.execute_batch(CAPTURE_RECALL_RESERVATION)?;
            Self::install_capture_recall_candidates(&tx)?;
            crate::learning_store::migrate(&tx)?;
            tx.execute_batch(include_str!("review_schedule_rebase.sql"))?;
            crate::queue_store::review_schedule_changed(&tx)?;
            tx.execute_batch(include_str!("tactic_correction.sql"))?;
            tx.execute_batch(include_str!("mistake_notes.sql"))?;
            crate::study_store::migrate_active_correction(&tx)?;
            cutoff_schema::install(&tx)?;
            tx.pragma_update(None, "user_version", CAPTURE_EXPIRY_SCHEMA)?;
            tx.commit()?;
            return Ok(());
        }
        match previous {
            MISSED_MATE_REVIEW_SCHEMA => {
                tx.execute_batch(GAME_MATERIAL_MATE_WITHDRAWALS)?;
                crate::capture_publication::retire_unsafe_material(&tx)?;
            }
            GAME_MATERIAL_MATE_SCHEMA | GAME_PUZZLE_COLLECTION_SCHEMA | GAME_PUZZLE_FILTER_SCHEMA
            | GAME_MATERIAL_VERDICT_SCHEMA | GAME_PUZZLE_STUDY_SCHEMA => {}
            _ => anyhow::bail!("Game migration is incomplete"),
        }
        if previous < GAME_PUZZLE_COLLECTION_SCHEMA {
            tx.execute_batch(include_str!("game_puzzle_collection.sql"))?;
        }
        if previous < GAME_PUZZLE_FILTER_SCHEMA {
            tx.execute_batch(include_str!("game_puzzle_filters.sql"))?;
            crate::game_puzzles::backfill_browse_metadata(&tx)?;
        }
        if previous < GAME_MATERIAL_VERDICT_SCHEMA {
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            tx.progress_handler(1000, Some(move || std::time::Instant::now() >= deadline));
            let material_verdicts = crate::capture_publication::migrate_material_verdicts(&tx, deadline);
            tx.progress_handler(0, None::<fn() -> bool>);
            material_verdicts?;
            tx.execute("INSERT INTO game_tactic_reconciliation(singleton) VALUES(1)", [])?;
        }
        if previous < GAME_PUZZLE_STUDY_SCHEMA {
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            tx.progress_handler(1000, Some(move || std::time::Instant::now() >= deadline));
            let game_study = tx.execute_batch(include_str!("game_puzzle_study.sql"));
            tx.progress_handler(0, None::<fn() -> bool>);
            game_study?;
        }
        Self::install_opening_retry(&tx, true)?;
        crate::opening_line::migrate_current_first_ply(&tx)?;
        ensure!(Self::current_game_layout(&tx)?, "earlier candidate layout is unsupported");
        tx.execute_batch(DAILY_QUEUE_PREFERENCES)?;
        tx.execute_batch(include_str!("spar.sql"))?;
        tx.execute_batch(include_str!("spar/review.sql"))?;
        tx.execute_batch(CAPTURE_RECALL)?;
        tx.execute_batch(CAPTURE_RECALL_BACKFILL)?;
            tx.execute_batch(CAPTURE_RECALL_READY)?;
            tx.execute_batch(CAPTURE_RECALL_RESERVATION)?;
            Self::install_capture_recall_candidates(&tx)?;
            crate::learning_store::migrate(&tx)?;
            tx.execute_batch(include_str!("review_schedule_rebase.sql"))?;
            crate::queue_store::review_schedule_changed(&tx)?;
        tx.execute_batch(include_str!("tactic_correction.sql"))?;
            tx.execute_batch(include_str!("mistake_notes.sql"))?;
            crate::study_store::migrate_active_correction(&tx)?;
            cutoff_schema::install(&tx)?;
            tx.pragma_update(None, "user_version", CAPTURE_EXPIRY_SCHEMA)?;
        tx.commit()?;
        Ok(())
    }

    fn migrate_through_missed_mate_review(path: &Path) -> Result<()> {
        let mut db = Self::open_for_migration(path, Duration::from_secs(2))?;
        let version = Self::version(&db)?;
        ensure!(
            version <= MISSED_MATE_REVIEW_SCHEMA || version == GAME_PAYLOAD_INCOMPLETE,
            "this Tempo database requires a newer release"
        );
        if matches!(version, SIMPLE_GAME_TACTICS_SCHEMA | QUEUE_REBUILD_SCHEMA) {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            install_queue_rebuild(&tx)?;
            install_missed_mate_review(&tx)?;
            tx.pragma_update(None, "user_version", MISSED_MATE_REVIEW_SCHEMA)?;
            tx.commit()?;
            return Ok(());
        }
        if matches!(version, PREPARED_OPENING_SCHEMA | TACTIC_DETECTOR_SCHEMA | OPENING_CORRECTION_SCHEMA) {
            // Preserve the prepared order and the issued Study activity.
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            install_tactic_detectors(&tx)?;
            tx.execute_batch(OPENING_CORRECTION_COUNT)?;
            install_simple_game_tactics(&tx)?;
            install_queue_rebuild(&tx)?;
            install_missed_mate_review(&tx)?;
            tx.pragma_update(None, "user_version", MISSED_MATE_REVIEW_SCHEMA)?;
            tx.commit()?;
            return Ok(());
        }
        if matches!(version, RESPONSIVE_STUDY_SCHEMA | PRIORITY_GAP_SCHEMA | COMBINED_COVERAGE_SCHEMA) {
            // This serving schema already has converted Games and validated Study order.
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            if version < COMBINED_COVERAGE_SCHEMA {
                tx.execute_batch(PRIORITY_GAP_PROJECTION)?;
                upgrade_combined_coverage(&tx)?;
            }
            upgrade_prepared_opening_content(&tx)?;
            install_tactic_detectors(&tx)?;
            tx.execute_batch(OPENING_CORRECTION_COUNT)?;
            install_simple_game_tactics(&tx)?;
            install_queue_rebuild(&tx)?;
            install_missed_mate_review(&tx)?;
            tx.pragma_update(None, "user_version", MISSED_MATE_REVIEW_SCHEMA)?;
            tx.commit()?;
            return Ok(());
        }
        if matches!(version, GAME_PAYLOAD_SCHEMA | STUDY_ROUTE_DEFER_SCHEMA | GAME_OPENING_PRIORITY_SCHEMA | MISSED_MATE_REVIEW_SCHEMA | GAME_PAYLOAD_INCOMPLETE) {
            // Earlier, unpublished candidates could already have created the
            // payload tables. Fix their owner boundaries before resuming
            // the same stopped migration, without touching accepted rows.
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            ensure!(
                tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='game_payload_migration')
                       AND EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='game_fork_review')
                       AND EXISTS(SELECT 1 FROM sqlite_schema WHERE type='index' AND name='daily_new_priority_ordinal')
                       AND EXISTS(SELECT 1 FROM pragma_table_info('applied_forecast') WHERE name='cards')",
                    [],
                    |row| row.get::<_, bool>(0),
                )?,
                "this earlier candidate layout is unsupported; use a supported predecessor for stopped migration"
            );
            let book_owns_epoch: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='trigger' AND name='book_reply_insert')",
                [],
                |row| row.get(0),
            )?;
            if !book_owns_epoch {
                tx.execute_batch(include_str!("opening_book_authority.sql"))?;
            }
            tx.execute_batch("DROP TRIGGER IF EXISTS game_output_reclaimed")?;
            if version != MISSED_MATE_REVIEW_SCHEMA {
                tx.execute_batch(STUDY_ORDER_ROUTE_DEFER)?;
                install_game_opening_priority(&tx)?;
                upgrade_responsive_study_order(&tx)?;
                tx.execute_batch(PRIORITY_GAP_PROJECTION)?;
                upgrade_combined_coverage(&tx)?;
                upgrade_prepared_opening_content(&tx)?;
                install_tactic_detectors(&tx)?;
                tx.execute_batch(OPENING_CORRECTION_COUNT)?;
                install_simple_game_tactics(&tx)?;
                install_queue_rebuild(&tx)?;
                install_missed_mate_review(&tx)?;
                if matches!(version, GAME_PAYLOAD_SCHEMA | GAME_PAYLOAD_INCOMPLETE) {
                    tx.execute_batch(include_str!("fence_unvalidated_opening_order.sql"))?;
                }
                let next_schema = if crate::game_payload_migration::ready(&tx)? {
                    MISSED_MATE_REVIEW_SCHEMA
                } else {
                    GAME_PAYLOAD_INCOMPLETE
                };
                tx.pragma_update(None, "user_version", next_schema)?;
            } else {
                // A previous schema 94 candidate already staged the repair as a job.
                tx.execute_batch(include_str!("missed_mate_review.sql"))?;
            }
            tx.commit()?;
            return crate::game_payload_migration::complete(&mut db, path, MISSED_MATE_REVIEW_SCHEMA);
        }
        if version >= 7 {
            // The ordinal cursor changes job interpretation, not the table layout.
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            if version < 9 {
                tx.execute_batch(include_str!("coverage.sql"))?;
            }
            if version < 10 {
                tx.execute_batch(include_str!("coverage_order.sql"))?;
            }
            if version < 11 {
                tx.execute_batch(include_str!("gap_batches.sql"))?;
            }
            if version < 12 {
                tx.execute_batch(include_str!("lichess_packs.sql"))?;
            }
            if version < 13 {
                tx.execute_batch(include_str!("lichess_start_revision.sql"))?;
            }
            if version < 57 {
                tx.execute_batch(include_str!("fork_solutions.sql"))?;
            }
            if version < 14 {
                tx.execute_batch(include_str!("card_availability.sql"))?;
                tx.execute_batch(include_str!("tactic_qualification.sql"))?;
            }
            if version < 16 {
                tx.execute_batch(include_str!("opening_replacement.sql"))?;
            }
            if version < 15 {
                upgrade_views(&tx)?;
            } else if version == 15 {
                tx.execute_batch(
                    "
                    ALTER TABLE coverage_view ADD COLUMN model_id TEXT NOT NULL DEFAULT 'null';
                    UPDATE coverage_view SET model_id=(
                        SELECT json_quote(coalesce(json_extract(report,'$.model'), 'Maia2'))
                        FROM coverage_report WHERE id=report_id
                    );
                ",
                )?;
            }
            if version < 17 {
                tx.execute_batch(include_str!("rank_apply.sql"))?;
            }
            if version < 18 {
                crate::catalog::migrate_opening_identities(&tx)?;
            }
            if version < 19 {
                tx.execute_batch(include_str!("game_feedback.sql"))?;
            }
            if version < 20 {
                upgrade_daily_queue(&tx)?;
            }
            if version < 21 {
                tx.execute_batch(include_str!("daily_mix.sql"))?;
            }
            if version < 22 {
                tx.execute_batch(TACTIC_SOURCE_UPGRADE)?;
            }
            if version < 23 {
                tx.execute_batch(include_str!("tactic_capture.sql"))?;
            }
            if version < 24 {
                tx.execute_batch(include_str!("forecast_claim.sql"))?;
            }
            if version < 25 {
                upgrade_opening_misses(&tx)?;
            }
            if version < 26 {
                tx.execute_batch(include_str!("study_add_new.sql"))?;
            }
            if version < 27 {
                tx.execute_batch(include_str!("book_miss.sql"))?;
            }
            if version < 28 {
                upgrade_assessment_kind(&tx)?;
            }
            if version < 29 {
                tx.execute_batch(STUDY_DAY_INTAKE)?;
            }
            if version < 30 {
                crate::tactic_capture::upgrade_study_solutions(&tx)?;
            }
            if version < 31 {
                tx.execute_batch(DAILY_GAME_SYNC)?;
            }
            if version < 32 {
                tx.execute_batch(OPENING_REVIEWS)?;
            }
            if version < 33 {
                tx.execute_batch(ROOTED_OPENINGS)?;
            }
            if version < 34 {
                tx.execute_batch(OPENING_PLAYBACK)?;
            }
            if version < 35 {
                tx.execute_batch(OPENING_ROUTE_COMPLETION)?;
            }
            if version < 36 {
                tx.execute_batch(APPROVED_OPENING_EDITS)?;
            }
            if version < 37 {
                upgrade_study_boundary(&tx)?;
            }
            if version < 38 {
                upgrade_captured_tactic_retirement(&tx)?;
            }
            if version < 39 {
                tx.execute_batch(OPENING_PLAYBACK_DELAY)?;
            }
            if version < 40 {
                upgrade_drill(&tx)?;
            }
            if version < 41 {
                crate::game_departure::upgrade(&tx)?;
            }
            if version < 42 {
                tx.execute_batch(STUDY_ANSWER_ARCHIVE)?;
            }
            if version < 43 {
                tx.execute_batch(include_str!("game_departure_refresh.sql"))?;
            }
            if version < 44 {
                crate::catalog::migrate_opening_membership(&tx)?;
            }
            if version < 45 {
                tx.execute_batch(include_str!("study_order.sql"))?;
            }
            if version < 46 {
                tx.execute_batch(include_str!("fork_findings.sql"))?;
            }
            if version < 47 {
                tx.execute_batch(include_str!("archived_capture_positions.sql"))?;
                crate::games::recover_capture_positions(&tx)?;
            }
            if version < 48 {
                tx.execute_batch(include_str!("repertoire_names.sql"))?;
            }
            if version < 49 {
                tx.execute_batch(include_str!("fork_review.sql"))?;
            }
            if version < 50 {
                upgrade_opening_catalog(&tx)?;
            }
            if version < 51 {
                upgrade_qualified_game_forks(&tx)?;
            }
            if version < 52 {
                upgrade_study_order_grade(&tx)?;
            }
            if (50..=51).contains(&version) {
                tx.execute_batch(include_str!("opening_reply_projection_repair.sql"))?;
            }
            if version < 53 {
                tx.execute_batch(STUDY_REPERTOIRE_LABELS)?;
            }
            if version < 54 {
                upgrade_issued_repertoire_labels(&tx)?;
            }
            if version < 55 {
                tx.execute_batch(GAME_ARCHIVE_BASIS)?;
            }
            if version < 56 {
                tx.execute_batch(include_str!("position_notes.sql"))?;
            }
            if version < 58 {
                tx.execute_batch(STUDY_CARD_ACTIONS)?;
            }
            if version < 59 {
                tx.execute_batch(include_str!("grouped_opening_pass.sql"))?;
            }
            if version < 60 {
                tx.execute_batch(AUTHORED_PREFIX_ORDER)?;
            }
            if version < 61 {
                tx.execute_batch(OPENING_DUE_PROJECTION)?;
            }
            if version < 62 {
                tx.execute_batch(include_str!("game_tactic_feedback.sql"))?;
                crate::capture_publication::upgrade_game_tactic_feedback(&tx)?;
            }
            if version < 63 {
                upgrade_game_mates(&tx)?;
            }
            if version < 64 {
                crate::capture_publication::hold_retained_forks(&tx)?;
            }
            if version < 65 {
                tx.execute_batch(OPENING_VARIANTS)?;
            }
            if version < 66 {
                tx.execute_batch(GAME_SOURCE_BASIS)?;
                tx.execute_batch(OPENING_PATTERNS)?;
                tx.execute_batch(OPENING_STUDY_PLAY)?;
            }
            if version < 67 {
                tx.execute_batch(include_str!("tactic_backlog.sql"))?;
            }
            if version < 68 {
                upgrade_fork_capture_precedence(&tx)?;
            }
            if version < 69 {
                tx.execute_batch(include_str!("immediate_tactics.sql"))?;
            }
            if version < 70 {
                upgrade_game_puzzle_recency(&tx)?;
            }
            if version < 71 {
                tx.execute_batch(STUDY_SUMMARY_BUCKET)?;
            }
            if version < CAPTURE_ANSWER_SCHEMA {
                tx.execute_batch(include_str!("capture_answer_recheck.sql"))?;
            }
            if version < 73 {
                tx.execute_batch(include_str!("opening_study_branches.sql"))?;
            }
            if version < STUDY_ORDER_FENCE_SCHEMA {
                tx.execute_batch(include_str!("fence_study_order.sql"))?;
            }
            if version < OPENING_STUDY_FOCUS_SCHEMA {
                tx.execute_batch(include_str!("opening_study_focus.sql"))?;
            }
            if version < MOVE_GLYPH_SCHEMA {
                tx.execute_batch(include_str!("move_glyphs.sql"))?;
            }
            if version < CANONICAL_OPENING_ROUTE_SCHEMA {
                tx.execute_batch(include_str!("canonical_opening_routes.sql"))?;
            }
            if version < QUEUE_SETTINGS_REVISION_SCHEMA {
                tx.execute_batch(include_str!("queue_settings_revision.sql"))?;
            }
            if version < OPENING_MISS_AUTHORITY_SCHEMA {
                tx.execute_batch(include_str!("opening_miss_authority.sql"))?;
            }
            if version < GAME_UPLOAD_RECEIPT_SCHEMA {
                tx.execute_batch(include_str!("game_upload_receipt.sql"))?;
            }
            if version < OPENING_WITNESS_FENCE_SCHEMA {
                tx.execute_batch(include_str!("fence_unvalidated_opening_order.sql"))?;
            }
            if version < GAME_PAYLOAD_SCHEMA {
                tx.execute_batch(include_str!("priority_slot_ordinal.sql"))?;
                tx.execute_batch(include_str!("coverage_apply_receipt.sql"))?;
                tx.execute_batch(include_str!("game_fork_review.sql"))?;
                tx.execute_batch(include_str!("game_payload_store.sql"))?;
                tx.execute_batch(include_str!("opening_book_authority.sql"))?;
            }
            tx.execute_batch(STUDY_ORDER_ROUTE_DEFER)?;
            install_game_opening_priority(&tx)?;
            upgrade_responsive_study_order(&tx)?;
            tx.execute_batch(PRIORITY_GAP_PROJECTION)?;
            upgrade_combined_coverage(&tx)?;
            upgrade_prepared_opening_content(&tx)?;
            install_tactic_detectors(&tx)?;
            tx.execute_batch(OPENING_CORRECTION_COUNT)?;
            install_simple_game_tactics(&tx)?;
            install_queue_rebuild(&tx)?;
            install_missed_mate_review(&tx)?;
            tx.execute_batch(include_str!("fence_unvalidated_opening_order.sql"))?;
            tx.pragma_update(None, "user_version", GAME_PAYLOAD_INCOMPLETE)?;
            tx.commit()?;
            return crate::game_payload_migration::complete(&mut db, path, MISSED_MATE_REVIEW_SCHEMA);
        }
        // Replace the referenced parent table without cascading child rows.
        // Check the complete replacement before committing the upgrade.
        db.pragma_update(None, "foreign_keys", false)?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(include_str!("opening_order.sql"))?;
        if version < 1 {
            tx.execute_batch(include_str!("opening_policy.sql"))?;
        }
        if version < 2 {
            tx.execute_batch(include_str!("game_pipeline.sql"))?;
        }
        if version < 3 {
            tx.execute_batch(include_str!("prepared_queue.sql"))?;
        }
        if version < 4 {
            tx.execute_batch(include_str!("job_turns.sql"))?;
        }
        if version < 5 {
            tx.execute_batch(include_str!("operation_bounds.sql"))?;
        }
        if version < 6 {
            tx.execute_batch(include_str!("job_admission.sql"))?;
        }
        tx.execute_batch(include_str!("coverage.sql"))?;
        tx.execute_batch(include_str!("coverage_order.sql"))?;
        tx.execute_batch(include_str!("gap_batches.sql"))?;
        crate::games::upgrade(&tx)?;
        tx.execute_batch(include_str!("detectors.sql"))?;
        tx.execute_batch(include_str!("lichess_packs.sql"))?;
        tx.execute_batch(include_str!("lichess_start_revision.sql"))?;
        tx.execute_batch(include_str!("fork_solutions.sql"))?;
        tx.execute_batch(include_str!("card_availability.sql"))?;
        tx.execute_batch(include_str!("tactic_qualification.sql"))?;
        tx.execute_batch(include_str!("opening_replacement.sql"))?;
        upgrade_views(&tx)?;
        tx.execute_batch(include_str!("rank_apply.sql"))?;
        crate::catalog::migrate_opening_identities(&tx)?;
        tx.execute_batch(include_str!("game_feedback.sql"))?;
        upgrade_daily_queue(&tx)?;
        tx.execute_batch(include_str!("daily_mix.sql"))?;
        tx.execute_batch(TACTIC_SOURCE_UPGRADE)?;
        tx.execute_batch(include_str!("tactic_capture.sql"))?;
        tx.execute_batch(include_str!("forecast_claim.sql"))?;
        upgrade_opening_misses(&tx)?;
        tx.execute_batch(include_str!("study_add_new.sql"))?;
        tx.execute_batch(include_str!("book_miss.sql"))?;
        upgrade_assessment_kind(&tx)?;
        tx.execute_batch(STUDY_DAY_INTAKE)?;
        tx.execute_batch(DAILY_GAME_SYNC)?;
        tx.execute_batch(OPENING_REVIEWS)?;
        tx.execute_batch(ROOTED_OPENINGS)?;
        tx.execute_batch(OPENING_PLAYBACK)?;
        tx.execute_batch(OPENING_ROUTE_COMPLETION)?;
        let valid: bool = tx.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
            [],
            |row| row.get(0),
        )?;
        ensure!(
            valid,
            "foreign-key check failed after converting the archive"
        );
        tx.execute_batch(APPROVED_OPENING_EDITS)?;
        upgrade_study_boundary(&tx)?;
        upgrade_captured_tactic_retirement(&tx)?;
        tx.execute_batch(OPENING_PLAYBACK_DELAY)?;
        upgrade_drill(&tx)?;
        crate::game_departure::upgrade(&tx)?;
        tx.execute_batch(STUDY_ANSWER_ARCHIVE)?;
        tx.execute_batch(include_str!("game_departure_refresh.sql"))?;
        crate::catalog::migrate_opening_membership(&tx)?;
        tx.execute_batch(include_str!("study_order.sql"))?;
        tx.execute_batch(include_str!("fork_findings.sql"))?;
        tx.execute_batch(include_str!("archived_capture_positions.sql"))?;
        crate::games::recover_capture_positions(&tx)?;
        tx.execute_batch(include_str!("repertoire_names.sql"))?;
        tx.execute_batch(include_str!("fork_review.sql"))?;
        upgrade_opening_catalog(&tx)?;
        upgrade_qualified_game_forks(&tx)?;
        upgrade_study_order_grade(&tx)?;
        tx.execute_batch(STUDY_REPERTOIRE_LABELS)?;
        upgrade_issued_repertoire_labels(&tx)?;
        tx.execute_batch(GAME_ARCHIVE_BASIS)?;
        tx.execute_batch(include_str!("position_notes.sql"))?;
        tx.execute_batch(STUDY_CARD_ACTIONS)?;
        tx.execute_batch(include_str!("grouped_opening_pass.sql"))?;
        tx.execute_batch(AUTHORED_PREFIX_ORDER)?;
        tx.execute_batch(OPENING_DUE_PROJECTION)?;
        tx.execute_batch(include_str!("game_tactic_feedback.sql"))?;
        crate::capture_publication::upgrade_game_tactic_feedback(&tx)?;
        upgrade_game_mates(&tx)?;
        crate::capture_publication::hold_retained_forks(&tx)?;
        tx.execute_batch(OPENING_VARIANTS)?;
        tx.execute_batch(GAME_SOURCE_BASIS)?;
        tx.execute_batch(OPENING_PATTERNS)?;
        tx.execute_batch(OPENING_STUDY_PLAY)?;
        tx.execute_batch(include_str!("tactic_backlog.sql"))?;
        upgrade_fork_capture_precedence(&tx)?;
        tx.execute_batch(include_str!("immediate_tactics.sql"))?;
        upgrade_game_puzzle_recency(&tx)?;
        tx.execute_batch(STUDY_SUMMARY_BUCKET)?;
        tx.execute_batch(include_str!("capture_answer_recheck.sql"))?;
        tx.execute_batch(include_str!("opening_study_branches.sql"))?;
        tx.execute_batch(include_str!("fence_study_order.sql"))?;
        tx.execute_batch(include_str!("opening_study_focus.sql"))?;
        tx.execute_batch(include_str!("move_glyphs.sql"))?;
        tx.execute_batch(include_str!("canonical_opening_routes.sql"))?;
        tx.execute_batch(include_str!("queue_settings_revision.sql"))?;
        tx.execute_batch(include_str!("opening_miss_authority.sql"))?;
        tx.execute_batch(include_str!("game_upload_receipt.sql"))?;
        tx.execute_batch(include_str!("fence_unvalidated_opening_order.sql"))?;
        tx.execute_batch(include_str!("priority_slot_ordinal.sql"))?;
        tx.execute_batch(include_str!("coverage_apply_receipt.sql"))?;
        tx.execute_batch(include_str!("game_fork_review.sql"))?;
        tx.execute_batch(include_str!("game_payload_store.sql"))?;
        tx.execute_batch(include_str!("opening_book_authority.sql"))?;
        tx.execute_batch(STUDY_ORDER_ROUTE_DEFER)?;
        install_game_opening_priority(&tx)?;
        upgrade_responsive_study_order(&tx)?;
        tx.execute_batch(PRIORITY_GAP_PROJECTION)?;
        upgrade_combined_coverage(&tx)?;
        upgrade_prepared_opening_content(&tx)?;
        install_tactic_detectors(&tx)?;
        tx.execute_batch(OPENING_CORRECTION_COUNT)?;
        install_simple_game_tactics(&tx)?;
        install_queue_rebuild(&tx)?;
        install_missed_mate_review(&tx)?;
        tx.execute_batch(include_str!("fence_unvalidated_opening_order.sql"))?;
        tx.pragma_update(None, "user_version", GAME_PAYLOAD_INCOMPLETE)?;
        tx.commit()?;
        db.pragma_update(None, "foreign_keys", true)?;
        crate::game_payload_migration::complete(&mut db, path, MISSED_MATE_REVIEW_SCHEMA)
    }

    fn configure(db: &Connection) -> Result<()> {
        db.busy_timeout(Duration::from_secs(2))?;
        Self::configure_connection_policies(db)
    }

    fn configure_connection_policies(db: &Connection) -> Result<()> {
        use rusqlite::config::DbConfig;
        // Reader setup precedes its SQL step counter. Configure these
        // connection flags without executing a SQLite VM program.
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, true)?;
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
        Ok(())
    }
}

fn install_simple_game_tactics(db: &Connection) -> Result<()> {
    let installed = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='simple_game_tactic_work')",
        [], |row| row.get::<_, bool>(0),
    )?;
    if !installed {
        db.execute_batch(include_str!("simple_game_tactics.sql"))?;
    }
    Ok(())
}

fn install_missed_mate_review(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("missed_mate_review.sql"))?;
    db.execute(
        "INSERT INTO mate_review_recovery_pending(singleton, game_id, ply)
         SELECT 1, game_id, ply FROM game_mate_findings
         WHERE outcome IN ('published','duplicate')
           AND NOT EXISTS (SELECT 1 FROM jobs WHERE operation='mate_review_recovery')
         ORDER BY game_id DESC, ply DESC LIMIT 1
         ON CONFLICT(singleton) DO NOTHING",
        [],
    )?;
    Ok(())
}

fn install_queue_rebuild(db: &Connection) -> Result<()> {
    let installed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('study_order_state') WHERE name='rebuild_stage')",
        [],
        |row| row.get(0),
    )?;
    if !installed {
        db.execute_batch("ALTER TABLE study_order_state ADD COLUMN rebuild_stage INTEGER")?;
        db.execute_batch(QUEUE_REBUILD)?;
    }
    Ok(())
}

fn install_tactic_detectors(db: &Connection) -> Result<()> {
    // A stopped payload conversion can resume after these DDL changes commit.
    let installed = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='line_tactic_findings')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if !installed {
        db.execute_batch(include_str!("tactic_scan_lanes.sql"))?;
        db.execute_batch(include_str!("detector_output_parking.sql"))?;
        db.execute_batch(include_str!("line_tactic_findings.sql"))?;
        db.execute_batch(include_str!("game_tactic_feedback_arrows.sql"))?;
    }
    Ok(())
}

fn upgrade_fork_capture_precedence(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    tx.execute_batch(include_str!("fork_capture_precedence.sql"))?;
    tx.execute_batch(include_str!("tactic_backlog_projection.sql"))?;
    let mut pending = tx.prepare(
        "SELECT r.card FROM fork_payoff_recheck r
         JOIN active_cards c ON c.id=r.card
         WHERE r.outcome IS NULL AND r.awaiting_mate=0
         ORDER BY r.card",
    )?;
    let mut rows = pending.query([])?;
    while let Some(row) = rows.next()? {
        crate::catalog::retire_unverified_game_tactic(tx, row.get_ref(0)?.as_str()?)?;
    }
    Ok(())
}

fn upgrade_game_puzzle_recency(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    tx.execute_batch(include_str!("game_puzzle_recency.sql"))?;
    let mut puzzles = tx.prepare(
        "SELECT id,source_game_id FROM cards
         WHERE kind='tactic' AND source_game_id IS NOT NULL AND source_ply IS NOT NULL",
    )?;
    let mut rows = puzzles.query([])?;
    while let Some(row) = rows.next()? {
        let card = row.get_ref(0)?.as_str()?;
        let game = row.get_ref(1)?.as_str()?;
        let day = crate::games::archived_source_day(tx, game)?;
        crate::catalog::publish_game_puzzle_day(tx, card, day)?;
    }
    // An undated legacy puzzle cannot trigger a date change but may still
    // appear in a previously prepared lane. Leave unaffected plans intact.
    tx.execute_batch(
        "UPDATE daily_day SET due_head=NULL,due_coverage=NULL
         WHERE day=(SELECT current_day FROM daily_clock) AND due_head IS NOT NULL
           AND EXISTS(SELECT 1 FROM prepared_queue
                      WHERE tactic_source='games' AND active=1 AND reserved=0 AND due_at IS NOT NULL);
         UPDATE study_order_state SET revision=revision+1
         WHERE singleton=1 AND (basis=revision OR captured_revision=revision)
           AND EXISTS(SELECT 1 FROM prepared_queue
                      WHERE tactic_source='games' AND active=1 AND reserved=0);",
    )?;
    Ok(())
}

fn upgrade_game_mates(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    crate::game_mates::upgrade(tx)?;
    if tx.query_row("SELECT EXISTS(SELECT 1 FROM game_mate_audit)", [], |row| {
        row.get(0)
    })? {
        tx.execute(
            "INSERT INTO jobs(provider,username,operation,status,detector_version)
             VALUES ('archive','','mate_audit','queued',1)",
            [],
        )?;
        tx.execute(
            "INSERT INTO job_games(job_id,game_id)
             SELECT ?1,t.game_id FROM game_mate_audit a JOIN tactics t ON t.id=a.card GROUP BY t.game_id",
            [tx.last_insert_rowid()],
        )?;
    }
    let through = crate::games::archive_end(tx)?;
    if through != 0 {
        let cursor = serde_json::json!({"v2":{
            "through":through,"after_ordinal":0,"legacy_after_id":null
        }});
        tx.execute(
            "INSERT INTO jobs(provider,username,operation,status,detector_version,cursor)
             VALUES ('archive','','mate_backfill','queued',1,?1)",
            [cursor.to_string()],
        )?;
    }
    Ok(())
}

fn upgrade_study_order_grade(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("study_order_grade.sql"))?;
    Ok(())
}

fn upgrade_qualified_game_forks(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    tx.execute_batch(include_str!("qualified_game_forks.sql"))?;
    crate::capture_publication::recover_better_captures(tx)
}

fn upgrade_opening_catalog(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("opening_catalog.sql"))?;
    db.execute_batch(include_str!("opening_reply_job.sql"))?;
    Ok(())
}

fn upgrade_captured_tactic_retirement(db: &Connection) -> Result<()> {
    ensure!(
        !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM cards c LEFT JOIN tactics t ON t.id=c.id
                           WHERE c.retired<>coalesce(t.retired,0))",
            [],
            |row| row.get::<_, bool>(0),
        )?,
        "Catalog retirement differs from its card projection"
    );
    db.execute_batch(include_str!("captured_tactic_repair.sql"))?;
    ensure!(
        !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
            [],
            |row| { row.get::<_, bool>(0) }
        )?,
        "foreign-key check failed after extending tactic retirement"
    );
    Ok(())
}

fn upgrade_daily_queue(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("daily_queue.sql"))?;
    db.execute(
        "UPDATE daily_clock SET cutover_day=?1",
        [chrono::Local::now().date_naive().to_string()],
    )?;
    Ok(())
}

const DATASET_SQL: &str = "SELECT dataset FROM metadata";

pub fn dataset(db: &Connection) -> Result<String> {
    Ok(db.query_row(DATASET_SQL, [], |r| r.get(0))?)
}

/// Store registers the current writer before handing it to the writer thread.
/// A pathname can temporarily name another file even if SQLite's later
/// HAS_MOVED check sees the original again. Only publish the identity taken
/// from the open connection. A VFS without mapping support disables Explorer.
pub(crate) fn registered_identity(path: &Path, db: &Connection) -> Result<(String, Option<(u64, u64)>)> {
    use std::os::unix::fs::MetadataExt;
    let dataset = dataset(db)?;
    let file = std::fs::metadata(path)?;
    let opened = opened_file_identity(db)?;
    ensure!(
        opened.is_none_or(|id| id == (file.dev(), file.ino())) && opened_file_is_current(db)?,
        "The registered database changed during startup"
    );
    Ok((dataset, opened))
}

/// Inspect the backing vnode of a single SQLite mapping without opening a
/// second descriptor (closing one can release SQLite's POSIX locks). No
/// mapped bytes are read. Each successful fetch is paired with an unfetch.
fn opened_file_identity(db: &Connection) -> Result<Option<(u64, u64)>> {
    use rusqlite::ffi;
    use std::{ffi::c_void, ptr::null_mut};
    let mut file: *mut ffi::sqlite3_file = null_mut();
    // SAFETY: the unpublished connection is exclusively used by startup and
    // outlives the borrowed VFS handle. The public v3 methods take a live
    // file and writable output slots, and no other SQLite call intervenes.
    unsafe {
        let status = ffi::sqlite3_file_control(
            db.handle(), c"main".as_ptr(), ffi::SQLITE_FCNTL_FILE_POINTER,
            (&mut file as *mut *mut ffi::sqlite3_file).cast(),
        );
        if status != ffi::SQLITE_OK || file.is_null() {
            return Ok(None);
        }
        let methods = (*file).pMethods;
        if methods.is_null() || (*methods).iVersion < 3 {
            return Ok(None);
        }
        let (Some(fetch), Some(unfetch), Some(control)) =
            ((*methods).xFetch, (*methods).xUnfetch, (*methods).xFileControl)
        else { return Ok(None) };
        // MMAP_SIZE exchanges its argument with the previous VFS limit.
        let mut limit: i64 = 4096;
        let exchange = |size: &mut i64| control(file, ffi::SQLITE_FCNTL_MMAP_SIZE, (size as *mut i64).cast());
        if exchange(&mut limit) != ffi::SQLITE_OK {
            return Ok(None);
        }
        let mut address: *mut c_void = null_mut();
        let mapped = fetch(file, 0, 1, &mut address) == ffi::SQLITE_OK && !address.is_null();
        let identity = mapped.then(|| mapping_identity(address as u64)).flatten();
        let released = !mapped || unfetch(file, 0, address) == ffi::SQLITE_OK;
        ensure!(exchange(&mut limit) == ffi::SQLITE_OK && released, "Could not restore SQLite mapping");
        Ok(identity)
    }
}

#[cfg(target_os = "macos")]
fn mapping_identity(address: u64) -> Option<(u64, u64)> {
    // Darwin <sys/proc_info.h> proc_regionwithpathinfo. libc supplies the
    // vnode part. The region's public statistics precede address and size.
    #[repr(C)]
    struct Region {
        statistics: [u64; 10],
        address: u64,
        size: u64,
        vnode: libc::vnode_info_path,
    }
    const PROC_PIDREGIONPATHINFO: i32 = 8;
    // SAFETY: all fields have integer representations. Require the kernel
    // to fill this exact record and to identify the requested region.
    unsafe {
        let mut region: Region = std::mem::zeroed();
        let bytes = size_of::<Region>() as i32;
        let written = libc::proc_pidinfo(
            libc::getpid(), PROC_PIDREGIONPATHINFO, address,
            (&mut region as *mut Region).cast(), bytes,
        );
        let stat = region.vnode.vip_vi.vi_stat;
        (written == bytes && region.address == address && stat.vst_ino != 0)
            .then_some((stat.vst_dev as u64, stat.vst_ino))
    }
}

#[cfg(target_os = "linux")]
fn mapping_identity(address: u64) -> Option<(u64, u64)> {
    use std::io::{BufRead, BufReader, Read};
    let maps = std::fs::File::open("/proc/self/maps").ok()?;
    for line in BufReader::new(maps.take(1024 * 1024)).lines() {
        let line = line.ok()?;
        let mut fields = line.split_ascii_whitespace();
        let (start, _) = fields.next()?.split_once('-')?;
        if u64::from_str_radix(start, 16).ok()? == address {
            let (major, minor) = fields.nth(2)?.split_once(':')?;
            let device = libc::makedev(u32::from_str_radix(major, 16).ok()?, u32::from_str_radix(minor, 16).ok()?);
            let inode = fields.next()?.parse().ok()?;
            return (inode != 0).then_some((device, inode));
        }
    }
    None
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn mapping_identity(_: u64) -> Option<(u64, u64)> {
    None
}

fn opened_file_is_current(db: &Connection) -> Result<bool> {
    use rusqlite::ffi;
    let mut moved: std::ffi::c_int = 0;
    // The live connection owns the handle throughout this call. HAS_MOVED
    // expects a writable int and identifies the file opened by SQLite's VFS.
    let status = unsafe {
        ffi::sqlite3_file_control(
            db.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_HAS_MOVED,
            (&mut moved as *mut std::ffi::c_int).cast(),
        )
    };
    ensure!(
        status == ffi::SQLITE_OK,
        "SQLite could not verify the registered database file ({status})"
    );
    Ok(moved == 0)
}

#[derive(Debug)]
pub(crate) struct DatasetMismatch;

impl std::fmt::Display for DatasetMismatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("The Tempo dataset changed.")
    }
}

impl std::error::Error for DatasetMismatch {}

pub(crate) fn check_dataset(db: &Connection, expected: &str) -> Result<()> {
    ensure!(dataset(db)? == expected, DatasetMismatch);
    Ok(())
}

pub fn prior_review(db: &Connection, card: &str) -> Result<Option<crate::learning::PriorReview>> {
    use rusqlite::OptionalExtension;
    Ok(db
        .query_row(
            "SELECT stability,difficulty,last_at FROM learning WHERE card_id=?1",
            [card],
            |r| {
                Ok(crate::learning::PriorReview {
                    stability: r.get(0)?,
                    difficulty: r.get(1)?,
                    last_at: r.get(2)?,
                })
            },
        )
        .optional()?)
}

/// Learning's outstanding, exact-version miss survives Queue selection and restart.
pub fn has_opening_miss(db: &Connection, card: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM opening_next_study_day n
          JOIN cards c ON c.id=n.card AND c.answer_version=n.version WHERE n.card=?1)",
        [card],
        |row| row.get(0),
    )?)
}

/// Remove outstanding work for the retired content version, preserving accepted assessments.
pub(crate) fn withdraw_opening_miss(db: &Connection, card: &str) -> Result<()> {
    db.execute("DELETE FROM opening_next_study_day WHERE card=?1", [card])?;
    Ok(())
}

/// Discard only the addressed schedule. Accepted assessments are immutable.
pub fn reset_review(db: &Connection, card: &str) -> Result<()> {
    db.execute("DELETE FROM learning WHERE card_id=?1", [card])?;
    Ok(())
}

#[derive(Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(crate) struct LearningSnapshot {
    stability: String,
    difficulty: String,
    last_at: i64,
    due_at: i64,
}

/// Preserve full floating-point round trips when comparing retained JSON receipts.
#[cfg(test)]
impl LearningSnapshot {
    pub(crate) fn with_retention(mut self, retention: crate::learning::Retention) -> Result<Self> {
        self.due_at = crate::learning::due_at(self.stability.parse()?, self.last_at, retention)?;
        Ok(self)
    }
}

pub(crate) fn learning_snapshot(db: &Connection, card: &str) -> Result<Option<LearningSnapshot>> {
    use rusqlite::OptionalExtension;
    Ok(db
        .query_row(
            "SELECT stability,difficulty,last_at,due_at FROM learning WHERE card_id=?1",
            [card],
            |row| {
                Ok(LearningSnapshot {
                    stability: row.get::<_, f64>(0)?.to_string(),
                    difficulty: row.get::<_, f64>(1)?.to_string(),
                    last_at: row.get(2)?,
                    due_at: row.get(3)?,
                })
            },
        )
        .optional()?)
}

fn upgrade_study_boundary(db: &Connection) -> Result<()> {
    let pending: i64 = db.query_row(
        "SELECT count(*) FROM approved_opening_edit WHERE state IN ('queued','applying')",
        [],
        |r| r.get(0),
    )?;
    db.execute_batch(include_str!("queue_boundary.sql"))?;
    db.execute_batch(include_str!("opening_session.sql"))?;
    db.execute_batch(include_str!("study_cutover.sql"))?;
    ensure!(
        !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
            [],
            |r| r.get::<_, bool>(0)
        )?,
        "Foreign-key check failed after Study retirement"
    );
    if pending > 0 {
        eprintln!(
            "Retired {pending} pending Study edit(s) without publication; full commands retained in retired_study_edits."
        );
    }
    Ok(())
}

pub fn save_review(
    db: &Connection,
    card: &str,
    now: i64,
    schedule: crate::learning::ReviewSchedule,
) -> Result<()> {
    db.execute("INSERT INTO learning VALUES (?1,?2,?3,?4,?5)
        ON CONFLICT(card_id) DO UPDATE SET stability=excluded.stability,difficulty=excluded.difficulty,
        last_at=excluded.last_at,due_at=excluded.due_at",
        rusqlite::params![card,schedule.stability,schedule.difficulty,now,schedule.due_at])?;
    Ok(())
}

fn upgrade_opening_misses(db: &Connection) -> Result<()> {
    let inventory = db
        .prepare(
            "SELECT o.card_id, group_concat(o.attempt_id), d.slot
         FROM repeat_obligation o LEFT JOIN deck d USING(card_id)
         GROUP BY o.card_id HAVING count(*)>1 OR d.slot IS NOT NULL LIMIT 21",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(
        inventory.is_empty(),
        "Ambiguous retained repeats (up to 21 affected cards, attempt IDs, deck slots): {inventory:?}"
    );
    db.execute_batch(include_str!("opening_misses.sql"))?;
    Ok(())
}

fn upgrade_views(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("capture_status.sql"))?;
    db.execute_batch(include_str!("coverage_views.sql"))?;
    crate::coverage::backfill_views(db)
}

fn upgrade_assessment_kind(db: &Connection) -> Result<()> {
    use crate::opening_miss::EXTERNAL_OPENING_MISS_V1_RESULT;
    use rusqlite::OptionalExtension;

    // These receipts were the schema-27 surface authority. Check both
    // directions before transferring that authority to the attempt row.
    let mismatch = db
        .query_row(
            "SELECT m.assessment FROM opening_miss_receipts m
             LEFT JOIN attempts a ON a.id=m.assessment
             WHERE m.assessment IS NOT NULL AND a.result IS NOT ?1
             UNION ALL
             SELECT a.id FROM attempts a WHERE a.result=?1
             AND NOT EXISTS (SELECT 1 FROM opening_miss_receipts m WHERE m.assessment=a.id)
             LIMIT 1",
            [EXTERNAL_OPENING_MISS_V1_RESULT],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    ensure!(
        mismatch.is_none(),
        "Retained opening-miss receipt and attempt disagree for assessment {mismatch:?}"
    );
    db.execute_batch(ASSESSMENT_KIND)?;
    db.execute(
        "UPDATE attempts SET assessment_kind='external_opening_miss'
         WHERE id IN (SELECT assessment FROM opening_miss_receipts WHERE assessment IS NOT NULL)",
        [],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn daily_encounter_upgrade_freezes_only_the_existing_day() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("prior.sqlite");
        let prior = Database::create(&path, CAPTURE_GRANT_SCHEMA)?;
        let today = chrono::Local::now().date_naive().to_string();
        prior.execute("UPDATE daily_clock SET current_day=?1", [&today])?;
        prior.execute("INSERT INTO daily_day(day,cutoff,high_water,opening_limit,tactic_limit,mode)
                       VALUES (?1,123,0,10,10,'maia')", [&today])?;
        prior.execute_batch("CREATE TABLE main.daily_encounter_head(conflict INTEGER)")?;
        drop(prior);
        assert!(Database::migrate_empty_or_current(&path).is_err());
        let prior = Database::open(&path)?;
        assert_eq!(Database::version(&prior)?, CAPTURE_GRANT_SCHEMA);
        assert!(prior.prepare("SELECT * FROM main.daily_encounter").is_err());
        prior.execute_batch("DROP TABLE main.daily_encounter_head")?;
        drop(prior);
        Database::migrate_tactic_storage(&path, &files.path().join("unused"))?;
        Database::migrate_empty_or_current(&path)?;
        let db = Database::init(&path)?;
        assert_eq!(Database::version(&db)?, SCHEMA);
        assert!(db.query_row(
            "SELECT authoring=-1 AND revision=-1 AND cutoff=123
             AND NOT EXISTS(SELECT 1 FROM daily_encounter)
             FROM daily_encounter_head JOIN daily_day USING(day) WHERE day=?1",
            [&today], |row| row.get::<_, bool>(0),
        )?);
        for previous in [None, Some("2000-01-01")] {
            let path = files.path().join(format!("unopened-{previous:?}.sqlite"));
            let prior = Database::create(&path, CAPTURE_GRANT_SCHEMA)?;
            if let Some(day) = previous {
                prior.execute("UPDATE daily_clock SET current_day=?1", [day])?;
                prior.execute("INSERT INTO daily_day(day,cutoff,high_water,opening_limit,tactic_limit,mode)
                               VALUES (?1,123,0,10,10,'maia')", [day])?;
            }
            drop(prior);
            Database::migrate_empty_or_current(&path)?;
            let db = Database::init(&path)?;
            assert!(db.query_row(
                "SELECT count(*)=1 AND min(day)=?1 AND min(authoring)=-1 AND min(revision)=-1
                 FROM daily_encounter_head",
                [&today], |row| row.get::<_, bool>(0),
            )?);
            assert_eq!(db.query_row("SELECT current_day FROM daily_clock", [], |row| row.get::<_, Option<String>>(0))?.as_deref(), previous);
        }
        let fresh = Database::init(&files.path().join("fresh.sqlite"))?;
        check_daily_encounter(&fresh)?;
        assert_eq!(fresh.query_row("SELECT count(*) FROM daily_encounter_head", [], |row| row.get::<_, i64>(0))?, 0);
        Ok(())
    }

    #[test]
    fn capture_expiry_upgrade_preserves_reservations_and_rejects_invalid_layout() -> Result<()> {
        let files = tempfile::tempdir()?;
        for version in [107, 111] {
            let path = files.path().join(format!("already-expired-{version}.sqlite3"));
            let mut db = Database::create(&path, version)?;
            let now = chrono::Utc::now().timestamp();
            db.execute(
                "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
                 VALUES('lost','tactic','lost','white',?1,'lost',json_array('e2e4'),1)",
                [crate::chess::fen(&crate::chess::position("")?)])?;
            db.execute("INSERT INTO learning VALUES('lost',30,3,?1,?2)", (now, now + 30 * 86_400))?;
            crate::capture_recall::restart(&db, "lost", 0)?;
            db.execute("INSERT INTO study_card_holds VALUES('lost','2000-01-01')", [])?;
            db.execute("DELETE FROM queue_pending WHERE card_id='lost'", [])?;
            assert!(crate::capture_recall::waiting(&db, "lost")?);
            for other in ["one", "two", "three"] {
                crate::opening_retry::completed(&db, other)?;
            }
            assert!(!crate::capture_recall::waiting(&db, "lost")?);
            // Run the actual expiry write with the predecessor's persisted schema.
            crate::daily_store::release_tactic_holds(&mut db, "2000-01-01")?;
            let facts = |db: &Connection| db.query_row(
                "SELECT json_array(p.tactic_hold_until,h.until_day,p.due_at,l.due_at,r.after_completion,
                    (SELECT count(*) FROM queue_pending),(SELECT count(*) FROM queue_issued),
                    (SELECT sql FROM sqlite_schema WHERE name='capture_recall_unhold'),
                    (SELECT count(*) FROM sqlite_schema WHERE name='capture_recall_candidates'))
                 FROM prepared_queue p JOIN study_card_holds h ON h.card=p.card_id
                 JOIN capture_recall r USING(card_id) JOIN learning l USING(card_id) WHERE p.card_id='lost'",
                [], |r| r.get::<_,String>(0));
            let before = facts(&db)?;
            assert_eq!(db.query_row("SELECT count(*) FROM queue_pending", [], |r| r.get::<_,i64>(0))?, 0);
            drop(db);
            let failure = Database::migrate_games(&path).expect_err("ambiguous prior release");
            assert!(failure.to_string().contains("abandoned or lost"), "{failure:#}");
            let db = Database::open(&path)?;
            assert_eq!(Database::version(&db)?, version);
            assert_eq!(facts(&db)?, before);
            // An ordinary due review can already be offered without a reservation.
            db.execute("UPDATE learning SET last_at=1,due_at=2 WHERE card_id='lost'", [])?;
            drop(db);
            Database::migrate_games(&path)?;
            let db = Database::init(&path)?;
            assert_eq!(db.query_row("SELECT count(*) FROM queue_pending", [], |r| r.get::<_,i64>(0))?, 0);
        }
        for version in [108, 109, 110, 111] {
            let path = files.path().join(format!("expiry-{version}.sqlite3"));
            let db = Database::create(&path, version)?;
            let dataset_id = dataset(&db)?;
            let original = |db: &Connection| db.query_row(
                "SELECT sql FROM sqlite_schema WHERE name='capture_recall_unhold'",
                [], |r| r.get::<_, String>(0));
            assert!(original(&db)?.contains("capture_recall_waiting"));
            for card in ["issued", "pending", "abandoned"] {
                db.execute(
                    "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
                     VALUES(?1,'tactic',?1,'white',?2,?1,json_array('e2e4'),1)",
                    (card, crate::chess::fen(&crate::chess::position("")?)))?;
                crate::capture_recall::admit_reviewed(&db, card)?;
            }
            db.execute_batch(
                "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at)
                 SELECT card_id,kind,availability_version,0,17 FROM prepared_queue WHERE card_id='pending';
                 INSERT INTO queue_issued(card_id,kind,availability,schedule,issued_at)
                 SELECT card_id,kind,availability_version,schedule_version,19 FROM prepared_queue WHERE card_id='issued';",
            )?;
            // Future-due unheld abandonments without an expired hold remain untouched.
            db.execute("INSERT INTO learning VALUES('abandoned',30,3,1,9999999999)", [])?;
            let reservations = |db: &Connection| db.query_row(
                "SELECT json_array(
                    (SELECT json_group_array(json_array(card_id,availability,available_after,accepted_at)) FROM queue_pending),
                    (SELECT json_group_array(json_array(work,card_id,availability,schedule,issued_at)) FROM queue_issued),
                    (SELECT json_group_array(json_array(card_id,after_completion)) FROM capture_recall ORDER BY card_id),
                    (SELECT json_group_array(json_array(card_id,started_at_completion)) FROM capture_recall_candidates))",
                [], |r| r.get::<_, String>(0));
            let before = reservations(&db)?;
            assert_eq!(db.query_row("SELECT count(*) FROM queue_pending", [], |r| r.get::<_,i64>(0))?, 1);
            assert_eq!(db.query_row("SELECT count(*) FROM queue_issued", [], |r| r.get::<_,i64>(0))?, 1);
            drop(db);
            Database::migrate_games(&path)?;
            Database::migrate_games(&path)?;
            let db = Database::init(&path)?;
            assert_eq!(Database::version(&db)?, SCHEMA);
            assert_eq!(dataset(&db)?, dataset_id);
            assert_eq!(reservations(&db)?, before);
            assert!(original(&db)?.contains("capture_recall_outstanding"));
        }
        let path = files.path().join("invalid-expiry.sqlite3");
        let db = Database::create(&path, 111)?;
        db.execute_batch("DROP VIEW capture_recall_outstanding")?;
        drop(db);
        assert!(Database::migrate_games(&path).is_err());
        let db = Database::open(&path)?;
        assert_eq!(Database::version(&db)?, 111);
        assert!(db.query_row("SELECT instr(sql,'capture_recall_waiting')>0 FROM sqlite_schema
            WHERE name='capture_recall_unhold'", [], |r| r.get::<_,bool>(0))?);
        db.pragma_update(None, "user_version", SCHEMA)?;
        drop(db);
        assert!(Database::init(&path).is_err());
        assert!(Database::migrate_games(&path).is_err());
        Ok(())
    }

    #[test]
    fn mistake_notes_preserve_schema_110_cutoff() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cutoff.sqlite");
        let mut db = Database::create(&path, GAME_TACTICS_CUTOFF_SCHEMA)?;
        let identity = dataset(&db)?;
        db.execute("INSERT INTO jobs(provider,username,operation,status)
                    VALUES ('pgn','Learner','upload','running')", [])?;
        let job = db.last_insert_rowid();
        let pgn = "[White \"Learner\"]\n[Black \"Old\"]\n[Date \"2026.08.31\"]\n\n1. e4 e5 1/2-1/2";
        let game = crate::games::archive_game(crate::chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
        crate::game_pipeline::archive_upload(&mut db, &game, job, 50)?;
        let id: String = db.query_row("SELECT game_id FROM job_games WHERE job_id=?1", [job], |r| r.get(0))?;
        assert!(crate::capture_publication::eligibility::excluded(&db, &id)?);
        db.execute("UPDATE game_tactic_cutoff_revision SET revision=17", [])?;
        db.execute("INSERT INTO game_tactic_cutoff_repair(game_id,after_job,target_excluded,core_done,after_work)
                    VALUES(?1,?2,1,1,17)", (&id,job))?;
        assert!(db.prepare("SELECT * FROM mistake_notes").is_err());
        drop(db);
        Database::migrate_games(&path)?;
        Database::migrate_games(&path)?;
        let db = Database::init(&path)?;
        assert_eq!(Database::version(&db)?, SCHEMA);
        assert_eq!(dataset(&db)?, identity);
        assert!(crate::capture_publication::eligibility::excluded(&db, &id)?);
        assert_eq!(db.query_row("SELECT revision FROM game_tactic_cutoff_revision", [], |r| r.get::<_,i64>(0))?, 17);
        assert!(db.query_row("SELECT target_excluded AND core_done AND NOT reuse_done AND after_work=17
            FROM qualification_repair WHERE game_id=?1", [&id], |r| r.get::<_,bool>(0))?);
        assert_eq!(db.query_row("SELECT after_job,target_excluded FROM game_tactic_cutoff_repair WHERE game_id=?1",
            [&id], |r| Ok((r.get::<_,i64>(0)?,r.get::<_,bool>(1)?)))?, (job,true));
        assert_eq!(db.query_row("SELECT count(*) FROM mistake_notes", [], |r| r.get::<_,i64>(0))?, 0);
        Ok(())
    }

    #[test]
    fn mistake_notes_reject_incomplete_current_schema() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for name in ["mistake_notes","mistake_note_receipts","mistake_import_receipts"] {
            let path = dir.path().join(name);
            let db = Database::init(&path)?;
            db.execute_batch(&format!("DROP TABLE {name}"))?;
            drop(db);
            assert!(Database::init(&path).is_err());
            assert!(Database::migrate_games(&path).is_err());
            assert_eq!(Database::version(&Database::open(&path)?)?, SCHEMA);
        }
        Ok(())
    }

    #[test]
    fn mistake_notes_preserve_schema_109_study() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("predecessor.sqlite");
        let db = Database::create(&path, 109)?;
        let identity = dataset(&db)?;
        db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
            VALUES('old','tactic','Retained','white',?1,'old','[\"e2e4\"]')",
            [crate::chess::fen(&crate::chess::position("")?)])?;
        db.execute("INSERT INTO study_card_annotations(card,version,revision,notes)
            VALUES('old','v',7,'{}')", [])?;
        let before = db.query_row("SELECT count(*) FROM sqlite_schema WHERE name LIKE 'mistake_%'", [], |r| r.get::<_,i64>(0))?;
        assert_eq!(before, 0);
        drop(db);
        Database::migrate_games(&path)?;
        Database::migrate_games(&path)?;
        let db = Database::init(&path)?;
        assert_eq!(dataset(&db)?, identity);
        assert_eq!(db.query_row("SELECT revision FROM study_card_annotations WHERE card='old'", [], |r| r.get::<_,i64>(0))?, 7);
        assert_eq!(db.query_row("SELECT count(*) FROM mistake_notes", [], |r| r.get::<_,i64>(0))?, 0);
        assert_eq!(db.query_row("SELECT count(*) FROM opening_session_receipt", [], |r| r.get::<_,i64>(0))?, 0);
        Ok(())
    }

    #[test]
    fn spar_schema_105_retains_existing_line_game_report_and_evidence() -> Result<()> {
        let dir=tempfile::tempdir()?;
        let path=dir.path().join("spar-review-predecessor.sqlite");
        let db=Database::create(&path,SPAR_SCHEMA)?;
        let dataset=dataset(&db)?;
        db.execute("INSERT INTO spar_lines VALUES('line','white','line-payload')",[])?;
        db.execute("INSERT INTO spar_games VALUES('game',4,'game-payload')",[])?;
        db.execute("INSERT INTO spar_receipts VALUES('request','command','response')",[])?;
        db.execute("INSERT INTO spar_reports VALUES('game',4,'report-payload')",[])?;
        db.execute("INSERT INTO spar_ply_evidence VALUES('game',0,'position','e2e4','mate','evidence')",[])?;
        let original=|db:&Connection| -> Result<String> {
            Ok(db.query_row("SELECT json_array((SELECT payload FROM spar_lines),(SELECT payload FROM spar_games),
                (SELECT response FROM spar_receipts),(SELECT payload FROM spar_reports),(SELECT payload FROM spar_ply_evidence))",[],|row|row.get(0))?)
        };
        let before=original(&db)?;
        drop(db);
        Database::migrate_games(&path)?;
        let db=Database::open(&path)?;
        assert_eq!(Database::version(&db)?,SCHEMA);
        assert_eq!(super::dataset(&db)?,dataset);
        assert_eq!(original(&db)?,before);
        assert_eq!(db.query_row("SELECT count(*) FROM spar_review_runs",[],|row|row.get::<_,i64>(0))?,0);
        assert_eq!(db.query_row("SELECT count(*) FROM spar_review_observations",[],|row|row.get::<_,i64>(0))?,0);
        Ok(())
    }

    #[test]
    fn spar_schema_104_preserves_retained_learning_receipts_and_games() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("spar-predecessor.sqlite");
        let mut db = Database::predecessor(&path, DAILY_QUEUE_PREFERENCES_SCHEMA)?;
        let dataset = dataset(&db)?;
        let fen = crate::chess::fen(&crate::chess::position("")?);
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers) VALUES('tactic','tactic','Predecessor tactic','white',?1,'tactic','[\"e2e4\"]')",
            [fen],
        )?;
        while !crate::queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_test_day(&mut db, chrono::Utc::now().timestamp())?;
        // Current Study reads this nullable column while seeding the predecessor.
        db.execute_batch("ALTER TABLE study ADD COLUMN comparison INTEGER")?;
        let issued = crate::review::next(
            &mut db,
            crate::study::Next {
                after: None,
                dataset: Some(dataset.clone()),
            },
        )?
        .ok_or_else(|| anyhow::anyhow!("missing Study prompt"))?;
        let intent = || crate::study::AnswerIntentV1 {
            attempt: issued.attempt,
            dataset: dataset.clone(),
            action: crate::study::AnswerAction::Play("e2e4".into()),
        };
        let receipt = serde_json::to_value(crate::review::answer(&mut db, intent())?)?;
        assert_eq!(receipt["rating"], "Good");
        db.execute_batch("ALTER TABLE study DROP COLUMN comparison")?;
        let pgn = crate::chess::parse_pgn("[White \"Learner\"]\n[Black \"Opponent\"]\n[Result \"0-1\"]\n\n1. f3 e5 2. g4 Qh4# 0-1",false,1)?.remove(0);
        let candidate = crate::games::archive_game(pgn?, "Learner")?;
        ensure!(
            matches!(
                crate::games::accept_game(&db, &candidate)?,
                crate::games::Acceptance::Added(_)
            ),
            "Expected retained game"
        );
        let preserved = |db: &Connection| -> Result<String> {
            Ok(db.query_row("SELECT json_object(
                'learning',(SELECT json_group_array(json_array(card_id,stability,difficulty,last_at)) FROM learning),
                'attempts',(SELECT json_group_array(json_array(id,card_id,submission,result)) FROM attempts),
                'games',(SELECT json_group_array(id) FROM games),
                'issued',(SELECT count(*) FROM queue_issued),'prepared',(SELECT count(*) FROM prepared_queue))",[],|r|r.get(0))?)
        };
        let before = preserved(&db)?;
        drop(db);
        Database::migrate_games(&path)?;
        let mut db = Database::open(&path)?;
        assert_eq!(dataset, super::dataset(&db)?);
        assert_eq!(Database::version(&db)?, SCHEMA);
        assert_eq!(preserved(&db)?, before);
        let changes = db.total_changes();
        assert_eq!(
            serde_json::to_value(crate::review::answer(&mut db, intent())?)?,
            receipt
        );
        assert_eq!(db.total_changes(), changes);
        assert_eq!(
            db.query_row("SELECT count(*) FROM spar_games", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        assert_eq!(
            db.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))?,
            "ok"
        );
        Ok(())
    }

    use super::*;

    #[test]
    fn stockfish_cache_upgrade_rejects_unsupported_schema_100_without_writes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("predecessor.sqlite3");
        let db = Database::create(&path, OPENING_ROUTE_MISS_SCHEMA)?;
        db.execute_batch("DROP INDEX game_puzzle_study_rebind")?;
        drop(db);

        let error = Database::migrate_games(&path).unwrap_err();
        assert!(error.to_string().contains("earlier candidate layout is unsupported"));
        let db = Database::open_for_migration(&path, Duration::from_secs(2))?;
        assert_eq!(Database::version(&db)?, OPENING_ROUTE_MISS_SCHEMA);
        assert!(!Database::has_legacy_stockfish_cache(&db)?);
        Ok(())
    }

    #[test]
    fn stockfish_cache_upgrade_preserves_malformed_retained_qualification() -> Result<()> {
        let directory = tempfile::tempdir()?;
        for version in [OPENING_ROUTE_MISS_SCHEMA, STOCKFISH_CACHE_SCHEMA] {
            let path = directory.path().join(format!("predecessor-{version}.sqlite3"));
            let db = Database::create(&path, version)?;
            for (game, day) in [("retained", Some("2026.09.01")), ("excluded", None)] {
                crate::games::test_puzzle_game(&db, game, day)?;
                db.execute(
                    "INSERT INTO simple_game_tactic_work(game_id,ply,revision,archive,position_id,played,fen,candidates,legal,exchange_progress)
                     VALUES(?1,0,1,0,?1,'e2e4',?1,'{}','[broken','{broken')",
                    [game],
                )?;
            }
            if version == STOCKFISH_CACHE_SCHEMA {
                db.execute(
                    "INSERT INTO stockfish_cache(digest,frame) VALUES(?1,'{}')",
                    ["a".repeat(64)],
                )?;
            }
            drop(db);

            Database::migrate_games(&path)?;
            Database::migrate_games(&path)?;
            let db = Database::init(&path)?;
            assert_eq!(Database::version(&db)?, SCHEMA);
            assert_eq!(db.query_row("SELECT legal FROM simple_game_tactic_work WHERE game_id='retained'", [], |row| row.get::<_, String>(0))?, "[broken");
            assert!(db.query_row("SELECT exchange_progress='{broken' AND outcome IS NULL AND cutoff_excluded=0
                 FROM simple_game_tactic_work WHERE game_id='retained'", [], |r| r.get::<_, bool>(0))?);
            assert!(crate::capture_publication::eligibility::material_retired(&db, "excluded")?);
            assert!(!db.query_row("SELECT EXISTS(SELECT 1 FROM simple_game_tactic_work WHERE game_id='excluded')",
                [], |r| r.get::<_, bool>(0))?);
            assert!(!Database::has_legacy_stockfish_cache(&db)?);
        }
        let fresh = Database::init(&directory.path().join("fresh.sqlite3"))?;
        assert!(!Database::has_legacy_stockfish_cache(&fresh)?);
        Ok(())
    }

    #[test]
    fn opening_retry_spacing_preserves_schema_102_obligation() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("retry-spacing.sqlite3");
        let db = Database::create(&path, STOCKFISH_SIDECAR_SCHEMA)?;
        let route = crate::catalog::save_opening(&db, &crate::catalog::OpeningInput {
            name: "Retained spacing".into(),
            color: "white".into(),
            route: crate::chess::parse_gap_pgn("1. e4 *")?.main,
            start_at: 0,
        }, None)?;
        let (card, version): (String, String) = db.query_row(
            "SELECT id,answer_version FROM cards WHERE kind='opening'", [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        db.execute("INSERT INTO attempts(card_id) VALUES(?1)", [&card])?;
        let assessment = db.last_insert_rowid();
        db.execute(
            "INSERT INTO opening_route_miss VALUES(?1,'retained',0,0,?2,?3,0,?4,8)",
            (&route, &card, &version, assessment),
        )?;
        db.execute("UPDATE study_completion_clock SET value=10", [])?;
        db.execute("INSERT INTO study_recent_completion VALUES('one',9),('two',10)", [])?;
        drop(db);

        Database::migrate_games(&path)?;
        Database::migrate_games(&path)?;
        let db = Database::open(&path)?;
        let saved = db.query_row(
            "SELECT assessment,after_completion,required_completions FROM opening_route_miss", [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
        )?;
        assert_eq!(saved, (assessment, 8, 3));
        assert_eq!(crate::opening_retry::recent(&db)?.len(), 2);
        assert_eq!(crate::opening_retry::completion_basis(&db)?, 10);
        Ok(())
    }

    #[test]
    fn schema_86_adds_priority_gaps_and_rebases_study_without_reconverting_games() -> Result<()> {
        use crate::{
            chess, daily_store, games, queue_store, review,
            study::{AnswerAction, AnswerIntentV1, Next},
            study_store,
        };
        use anyhow::Context;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("schema86.sqlite3");
        let mut db = Database::create(&path, RESPONSIVE_STUDY_SCHEMA)?;
        assert_eq!(Database::version(&db)?, 86);
        let dataset = dataset(&db)?;
        let now = chrono::Utc::now().timestamp();
        let day = daily_store::day_at(now)?;
        let fen = chess::fen(&chess::position("")?);
        for card in ["a", "b", "c"] {
            db.execute(
                "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                 VALUES(?1,'tactic',?1,'white',?2,?1,'[\"e2e4\"]')",
                (card, &fen),
            )?;
            db.execute("INSERT INTO learning VALUES(?1,1,1,?2,?3)", (card, now - 7*86400, now - 1))?;
        }
        while !queue_store::seed_batch(&mut db)? {}
        Database::add_game_study_queue_fixture(&db)?;
        Database::install_opening_retry(&db, true)?;
        db.execute_batch(&CAPTURE_RECALL.replace("CREATE TABLE", "CREATE TEMP TABLE").replace("CREATE VIEW", "CREATE TEMP VIEW"))?;
        db.execute_batch(&CAPTURE_RECALL_READY.replace("CREATE VIEW", "CREATE TEMP VIEW"))?;
        daily_store::prepare_required_test_day(&mut db, now)?;
        // Current Study reads this nullable column while seeding the predecessor.
        db.execute_batch("ALTER TABLE study ADD COLUMN comparison INTEGER")?;
        let first = review::next_at(
            &mut db,
            Next {
                after: None,
                dataset: None,
            },
            now,
        )?
        .context("missing first prepared review")?;
        let submit = || AnswerIntentV1 {
            attempt: first.attempt,
            dataset: dataset.clone(),
            action: AnswerAction::Play("e2e4".into()),
        };
        let accepted = serde_json::to_value(review::answer(&mut db, submit())?)?;
        daily_store::prepare_required_test_day(&mut db, now)?;
        let active = review::next_at(
            &mut db,
            Next {
                after: Some(first.attempt),
                dataset: Some(dataset.clone()),
            },
            now,
        )?
        .context("missing second prepared review")?;
        assert_ne!(active.attempt, first.attempt);
        let active = serde_json::to_value(study_store::current(&db)?)?;
        db.execute_batch("ALTER TABLE study DROP COLUMN comparison")?;
        let order_basis = |db: &Connection| -> Result<(i64, i64, Option<i64>, Option<i64>)> {
            Ok(db.query_row(
                "SELECT head,revision,basis,captured_revision FROM study_order_state WHERE singleton=1",
                [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?)
        };
        let prepared_target = |db: &Connection| -> Result<(i64, i64, String)> {
            let entry =
                daily_store::order::head(db, &day)?.context("missing remaining prepared target")?;
            Ok((entry.generation, entry.ordinal, entry.card))
        };
        let retained_basis = order_basis(&db)?;
        let retained_target = prepared_target(&db)?;
        assert_eq!(retained_basis.2, Some(retained_basis.1));
        db.execute_batch(
            "DROP VIEW temp.capture_grant_eligible;
             DROP TABLE temp.capture_grant;
             DROP VIEW temp.capture_recall_start;
             DROP VIEW temp.capture_recall_ready_before;
             DROP VIEW temp.capture_recall_waiting;
             DROP VIEW temp.capture_recall_eligible;
             DROP TABLE temp.capture_recall;"
        )?;
        Database::remove_opening_retry_fixture(&db)?;
        Database::remove_game_study_queue_fixture(&db)?;

        let archive = |db: &Connection, pgn| -> Result<String> {
            let pgn = chess::parse_pgn(pgn, false, 1)?.remove(0)?;
            let candidate = games::archive_game(pgn, "Learner")?;
            let games::Acceptance::Added(game) = games::accept_game(db, &candidate)? else {
                anyhow::bail!("expected a new archived game");
            };
            Ok(game)
        };
        let game = archive(
            &db,
            "[White \"Learner\"]\n[Black \"Opponent\"]\n[Result \"1-0\"]\n\n1. e4 c5 1-0",
        )?;
        let replay = games::book_game(&db, &game)?;
        let priority_tables = |db: &Connection| -> Result<i64> {
            Ok(db.query_row(
                "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name IN
                 ('priority_gap_head','priority_gap_stage','priority_gap_row','coverage_game_revision')",
                [], |row| row.get(0),
            )?)
        };
        assert_eq!(priority_tables(&db)?, 0);
        db.execute_batch(
            "CREATE VIEW coverage_game_revision AS SELECT 1 AS singleton,0 AS revision",
        )?;
        drop(db);

        assert!(Database::migrate_games(&path).is_err());
        let db = Database::open(&path)?;
        assert_eq!(Database::version(&db)?, 86);
        assert_eq!(priority_tables(&db)?, 0);
        assert_eq!(order_basis(&db)?, retained_basis);
        db.execute_batch("DROP VIEW coverage_game_revision")?;
        drop(db);

        Database::migrate_games(&path)?;
        let db = Connection::open(&path)?;
        // The first changed Due row dirties the coherent order, then migration
        // explicitly clears its publication and staged bases.
        let rebased_basis = (retained_basis.0, retained_basis.1 + 2, None, None);
        assert_eq!(
            (Database::version(&db)?, order_basis(&db)?),
            (SCHEMA, rebased_basis)
        );
        drop(db);
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        assert_eq!(priority_tables(&db)?, 4);
        assert_eq!(order_basis(&db)?, rebased_basis);
        assert!(daily_store::order::head(&db, &day).unwrap_err().is::<crate::queue::Preparing>());
        assert_eq!(
            db.query_row("SELECT card FROM study_order_entry WHERE generation=?1 AND ordinal=?2",
                (retained_target.0, retained_target.1), |row| row.get::<_, String>(0))?,
            retained_target.2
        );
        assert_eq!(serde_json::to_value(study_store::current(&db)?)?, active);
        let before_replay = db.total_changes();
        assert_eq!(
            serde_json::to_value(review::answer(&mut db, submit())?)?,
            accepted
        );
        assert_eq!(db.total_changes(), before_replay);
        daily_store::prepare_test_day(&mut db, now)?;
        assert_eq!(prepared_target(&db)?.2, retained_target.2);
        let prepared_basis = order_basis(&db)?;
        assert_eq!(games::book_game(&db, &game)?, replay);
        assert_eq!(games::coverage_archive_revision(&db)?, 0);
        archive(
            &db,
            "[White \"Learner\"]\n[Black \"Other\"]\n[Result \"1-0\"]\n\n1. d4 d5 1-0",
        )?;
        assert_eq!(games::coverage_archive_revision(&db)?, 1);
        assert_eq!(order_basis(&db)?, prepared_basis);
        Ok(())
    }

    #[test]
    fn schema_67_holds_published_fork_without_changing_its_saved_content() -> Result<()> {
        use crate::{catalog, chess, full_line::PublishedExercise};
        use rusqlite::params;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let mut db = Database::predecessor(&path, 67)?;
        let fen = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";
        let board = chess::position(fen)?;
        let card = chess::id(&["game-puzzle-v1", "game", "0"]);
        let exercise = PublishedExercise::from_source(
            "exercise",
            &card,
            "3".to_owned(),
            chess::Route {
                fen: fen.to_owned(),
                moves: ["d8h4", "b3g3", "h4d4"].map(str::to_owned).to_vec(),
            },
        )?;
        let tx = db.transaction()?;
        tx.execute(
            "INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome)
             VALUES ('game','w','b','black',zeroblob(8),'fixture','*')",
            [],
        )?;
        assert!(catalog::publish_game_line(
            &tx,
            "game",
            0,
            "d8d4",
            &exercise,
            "Queen fork",
            catalog::GameLineClass::Fork,
        )?);
        let roots = r#"[{"movement":"d8h4","piece":"queen","targets":["e1","d4"]}]"#;
        tx.execute(
            "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots,outcome,verified_move)
             VALUES ('game',0,1,?1,'d8d4',?2,?3,'published','d8h4')",
            params![chess::position_id(&board), fen, roots],
        )?;
        tx.execute(
            "INSERT INTO fork_payoff_recheck(game_id,ply,card,version,awaiting_mate,outcome)
             VALUES ('game',0,?1,'2',0,'published')",
            [&card],
        )?;
        tx.execute("INSERT INTO learning VALUES (?1,1,1,100,900)", [&card])?;
        tx.commit()?;
        drop(db);

        Database::migrate_games(&path)?;
        let db = Database::init(&path)?;
        assert!(!db.query_row(
            "SELECT EXISTS(SELECT 1 FROM active_cards WHERE id=?1)",
            [&card],
            |row| row.get::<_, bool>(0),
        )?);
        assert!(catalog::held_fork_matches(&db, &card, "3")?);
        assert!(db.query_row(
            "SELECT outcome IS NULL FROM fork_payoff_recheck WHERE card=?1",
            [&card],
            |row| row.get::<_, bool>(0),
        )?);
        let archived = db.query_row(
            "SELECT recheck_version,outcome,roots FROM retained_fork_precedence_verdicts
             WHERE game_id='game' AND ply=0",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )?;
        assert_eq!(
            (
                archived.0.as_str(),
                archived.1.as_str(),
                archived.2.as_str()
            ),
            ("2", "published", roots),
        );
        assert_eq!(learning_snapshot(&db, &card)?.unwrap().due_at, 86_500);
        let old = crate::tactic_worker_protocol::Work {
            kind: crate::tactic_worker_protocol::FindingKind::Fork,
            game: "game".into(),
            ply: 0,
            token: chess::id(&[
                &dataset(&db)?,
                "game",
                "0",
                "1",
                "1",
                fen,
                &chess::position_id(&board),
                "d8d4",
                roots,
                "fork",
                "scored-payoff-v1",
                "retained",
                "2",
            ]),
            fen: fen.into(),
            depth: crate::tactic_qualification::DEPTH,
        };
        let submit = |work| {
            crate::capture_publication::prepare_submission(
                &db,
                work,
                &crate::tactic_qualification::Evidence::Terminal,
                &[],
                std::time::Instant::now() + std::time::Duration::from_secs(1),
            )
        };
        let before = db.total_changes();
        assert!(matches!(
            submit(&old)?,
            Some(crate::capture_publication::PreparedMaterial::Committed(outcome)) if outcome == "published"
        ));
        let mut stale = old.clone();
        stale.token.push('0');
        assert!(
            submit(&stale)
                .err()
                .expect("Unaccepted token must be stale")
                .is::<crate::capture_publication::StaleWork>()
        );
        assert_eq!(db.total_changes(), before);

        Ok(())
    }

    #[test]
    fn schema_60_opening_due_projection_preserves_addressed_work() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("study.sqlite3");
        let db = Database::predecessor(&path, 60)?;
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,repertoire_id,answer_version)
             VALUES('opening','opening','Fixture','white','fixture','p','[]','book','v1')",
            [],
        )?;
        db.execute("INSERT INTO learning VALUES('opening',1,1,100,900)", [])?;
        db.execute(
            "INSERT INTO opening_next_study_day VALUES('opening','v1','2026-12-04',400)",
            [],
        )?;
        let work = |db: &Connection| -> Result<String> {
            Ok(db.query_row(
                "SELECT json_array(card_id,kind,active,due_at,rank,reserved,capture_order,
                   availability_version,schedule_version)
                 FROM prepared_queue WHERE card_id='opening'",
                [],
                |row| row.get(0),
            )?)
        };
        let before = work(&db)?;
        let previous_dataset = dataset(&db)?;
        drop(db);
        Database::migrate_games(&path)?;
        Database::migrate_games(&path)?;
        let db = Database::init(&path)?;
        assert_eq!(Database::version(&db)?, SCHEMA);
        assert_eq!(dataset(&db)?, previous_dataset);
        let mut expected: serde_json::Value = serde_json::from_str(&before)?;
        // Rescheduling Learning advances the Queue schedule version while the
        // earlier addressed opening obligation remains the effective due date.
        expected[8] = serde_json::json!(expected[8].as_i64().unwrap() + 1);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&work(&db)?)?, expected);
        let due = || -> Result<(i64, Option<i64>)> {
            Ok(db.query_row(
                "SELECT due_at,opening_due_at FROM prepared_queue WHERE card_id='opening'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        };
        assert_eq!(due()?, (400, Some(400)));
        db.execute(
            "UPDATE learning SET last_at=200,due_at=1200 WHERE card_id='opening'",
            [],
        )?;
        assert_eq!(due()?, (400, Some(400)));
        db.execute(
            "UPDATE opening_next_study_day SET due_at=600 WHERE card='opening'",
            [],
        )?;
        assert_eq!(due()?, (600, Some(600)));
        db.execute(
            "UPDATE opening_next_study_day SET version='obsolete' WHERE card='opening'",
            [],
        )?;
        assert_eq!(due()?, (1200, None));
        db.execute(
            "UPDATE opening_next_study_day SET version='v1' WHERE card='opening'",
            [],
        )?;
        assert_eq!(due()?, (600, Some(600)));
        db.execute(
            "UPDATE cards SET answer_version='v2' WHERE id='opening'",
            [],
        )?;
        assert_eq!(due()?, (1200, None));
        assert!(!has_opening_miss(&db, "opening")?);
        db.execute(
            "INSERT INTO opening_next_study_day VALUES('opening','v2','2026-12-05',800)",
            [],
        )?;
        assert_eq!(due()?, (800, Some(800)));
        db.execute(
            "UPDATE learning SET last_at=300,due_at=700 WHERE card_id='opening'",
            [],
        )?;
        assert_eq!(due()?, (700, Some(800)));
        withdraw_opening_miss(&db, "opening")?;
        assert_eq!(due()?, (700, None));
        Ok(())
    }

    #[test]
    fn schema_47_repertoire_names_keep_their_values_and_start_at_revision_zero() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("repertoires");
        let db = Database::create(&path, 47)?;
        db.execute(
            "INSERT INTO repertoire_choices(repertoire_id,color,example_line)
             VALUES ('retained','black','My repertoire')",
            [],
        )?;
        let previous_dataset = dataset(&db)?;
        drop(db);
        Database::migrate_games(&path)?;
        let db = Database::init(&path)?;
        let book =
            crate::catalog::repertoire(&db, "retained", "black")?.expect("retained repertoire");
        assert_eq!(
            (book.example_line.as_str(), book.name_revision),
            ("My repertoire", 0)
        );
        assert_eq!(dataset(&db)?, previous_dataset);
        assert_eq!(Database::version(&db)?, SCHEMA);
        Ok(())
    }

    #[test]
    fn schema_48_repertoire_names_and_receipts_survive_catalog_upgrade() -> Result<()> {
        use crate::{catalog, chess};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("repertoire-names");
        let mut db = Database::predecessor(&path, 48)?;
        let root = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Original line".into(),
                color: "white".into(),
                route: chess::Route {
                    fen: String::new(),
                    moves: vec!["e2e4".into()],
                },
                start_at: 0,
            },
            None,
        )?;
        let previous_dataset = dataset(&db)?;
        let rename = || {
            (
                root.clone(),
                "white".to_owned(),
                catalog::RenameRepertoire {
                    dataset: previous_dataset.clone(),
                    request: "9cd9c220a0c14a5684d50f74873ada3f".into(),
                    revision: 0,
                    name: "My repertoire".into(),
                },
            )
        };
        let predecessor_tx = db.transaction()?;
        let result = catalog::rename_repertoire_in(&predecessor_tx, rename())?;
        predecessor_tx.commit()?;
        let accepted = serde_json::to_value(result)?;
        assert_eq!(
            accepted,
            serde_json::json!({"status":"saved","name":"My repertoire","revision":1})
        );
        drop(db);

        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        assert_eq!(Database::version(&db)?, SCHEMA);
        assert_eq!(dataset(&db)?, previous_dataset);
        let book = catalog::repertoire(&db, &root, "white")?.expect("retained repertoire");
        assert_eq!(
            (book.example_line.as_str(), book.name_revision),
            ("My repertoire", 1)
        );
        let lines = catalog::repertoire_lines(&db, &root, "white", "")?;
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].name, "Original line");
        assert_eq!(lines[0].repertoire_example, "My repertoire");
        let writes = db.total_changes();
        assert_eq!(
            serde_json::to_value(interactive::commands::apply_repertoire_rename(
                &mut db,
                rename()
            )?)?,
            accepted
        );
        assert_eq!(db.total_changes(), writes);
        Ok(())
    }

    #[test]
    fn schema_46_capture_work_remains_addressable_after_archival_schema() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let db = Database::create(&path, 46)?;
        let fen = "4k3/8/8/n2n4/8/8/8/R2RK3 w - - 0 1";
        db.execute(
            "INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome,played_on)
             VALUES ('game','w','b','white',zeroblob(8),'fixture','*','2026.12.01')",
            [],
        )?;
        db.execute(
            "INSERT INTO missed_captures(game_id,ply,position_id,played_move,captures,fen,detector_version)
             VALUES ('game',0,'position','e1e2','[\"a1a5\"]',?1,1)",
            [fen],
        )?;
        drop(db);
        Database::migrate_games(&path)?;
        let db = Database::init(&path)?;
        assert_eq!(Database::version(&db)?, SCHEMA);
        let work = crate::capture_publication::next(&db, 0)?.expect("retained capture work");
        assert_eq!(work.fen, fen);
        assert_eq!(work.game, "game");
        Ok(())
    }

    #[test]
    fn schema_51_recovers_only_supported_retained_better_captures() -> Result<()> {
        use crate::capture_publication::{self, test_support::fixture_evidence};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("predecessor.sqlite3");
        let db = Database::create(&path, 50)?;
        let dataset_id = dataset(&db)?;
        let fen = "8/ppK2k2/5pb1/5n2/6P1/2P5/PP1B4/4R3 w - - 5 31";
        let board = crate::chess::position(fen)?;
        let position = crate::chess::position_id(&board);
        db.execute_batch(
            "INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome,played_on)
             VALUES ('game','w','b','white',zeroblob(8),'fixture','*','2026.12.01');",
        )?;
        let roots = r#"[{"movement":"c7b8","piece":"king","targets":["a7","b7"]}]"#;
        for ply in [0, 2, 4, 6] {
            db.execute(
                "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
                 VALUES ('game',?1,1,?2,'c7b7',?3,?4)",
                rusqlite::params![ply, position, fen, roots],
            )?;
        }
        let work = crate::tactic_worker_protocol::Work {
            kind: crate::tactic_worker_protocol::FindingKind::Fork,
            game: "game".into(),
            ply: 0,
            token: String::new(),
            fen: fen.into(),
            depth: crate::tactic_qualification::DEPTH,
        };
        let evidence = serde_json::to_string(&fixture_evidence(&work, "g4f5")?)?;
        db.execute(
            "UPDATE fork_findings SET evidence=?1,outcome='best_outside_candidates' WHERE ply<6",
            [&evidence],
        )?;
        db.execute(
            "UPDATE fork_findings SET evidence='malformed' WHERE ply=2",
            [],
        )?;
        db.execute(
            "UPDATE fork_findings SET position_id='wrong' WHERE ply=4",
            [],
        )?;
        let findings = |db: &Connection| -> Result<Vec<_>> {
            Ok(db.prepare(
                "SELECT ply,position_id,outcome,evidence,verified_move FROM fork_findings ORDER BY ply",
            )?.query_map([], |row| Ok((
                row.get::<_, usize>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            )))?.collect::<rusqlite::Result<_>>()?)
        };
        let before = findings(&db)?;
        drop(db);
        Database::migrate_games(&path)?;
        Database::migrate_games(&path)?;
        let mut db = Database::read(&path)?;
        assert_eq!(dataset(&db)?, dataset_id);
        assert_eq!(findings(&db)?, before);
        let review = crate::games::better_captures::read(
            &mut db,
            "game".into(),
            serde_json::from_value(serde_json::json!({"dataset": dataset_id}))?,
        )?;
        assert_eq!(
            serde_json::to_value(review)?["moves"],
            serde_json::json!([{ "ply": 0, "movement": "g4f5" }])
        );
        assert_eq!(capture_publication::next(&db, 0)?.unwrap().ply, 6);
        Ok(())
    }

    #[test]
    fn retained_archives_recover_only_verified_detector_roots_for_fork_review() -> Result<()> {
        for version in [47, 48, 49, 81] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("predecessor.sqlite3");
            let db = Database::create(&path, version)?;
            let dataset = dataset(&db)?;
            db.execute_batch(r#"
            INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome)
            VALUES ('game','w','b','white',zeroblob(8),'fixture','*');

            WITH fixtures(ply,outcome,best) AS (VALUES
                (0,'played_best','a1b3'), (2,'played_best','b1a3'),
                (4,'equivalent','a1b3'), (6,'best_outside_candidates','b1a3'),
                (8,'kept','a1b3'), (10,'published','a1b3')
            )
            INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots,outcome,evidence)
            SELECT 'game',ply,1,'position',best,'sealed',
                   '[{"movement":"h1h8","piece":"rook","targets":["b8","h6"]},{"movement":"a1b3","piece":"knight","targets":["a5","d4"]}]',
                   outcome,json_object('lines',json_array(json_object('first_move',best)))
            FROM fixtures;
        "#)?;
            if version >= 49 {
                // This predecessor already ran fork_review.sql. Its completed
                // qualification published the verified move alongside evidence.
                assert_eq!(
                    db.execute(
                        "UPDATE fork_findings SET verified_move='a1b3' WHERE ply IN (0,8,10)",
                        [],
                    )?,
                    3
                );
            }
            let retained_findings = |db: &Connection| -> Result<Vec<_>> {
                Ok(db.prepare(
                    "SELECT ply,detector_version,position_id,played_move,fen,roots,outcome,evidence
                     FROM fork_findings WHERE game_id='game' ORDER BY ply",
                )?
                .query_map([], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, String>(7)?,
                    ))
                })?
                .collect::<rusqlite::Result<_>>()?)
            };
            let predecessor_findings = retained_findings(&db)?;
            if version >= 48 {
                db.execute_batch(
                    "
                INSERT INTO repertoire_choices(repertoire_id,color,example_line,name_revision)
                VALUES ('retained','white','Saved name',2);
                INSERT INTO repertoire_name_receipts(request,repertoire_id,color,name,revision)
                VALUES ('rename-receipt','retained','white','Saved name',2);
            ",
                )?;
            }
            drop(db);
            Database::migrate_games(&path)?;
            let mut db = Database::read(&path)?;
            assert_eq!(retained_findings(&db)?, predecessor_findings);
            let verified = db
                .prepare(
                    "SELECT verified_move FROM fork_findings WHERE game_id='game' ORDER BY ply",
                )?
                .query_map([], |row| row.get::<_, Option<String>>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(
                verified.iter().map(Option::as_deref).collect::<Vec<_>>(),
                [Some("a1b3"), None, None, None, Some("a1b3"), Some("a1b3")]
            );
            let response = serde_json::to_value(crate::games::fork_review::browse(
                &mut db,
                serde_json::from_value(serde_json::json!({"dataset":dataset}))?,
            )?)?;
            assert_eq!(response["moves"], 3);
            assert_eq!(
                response["rows"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|row| (
                        row["ply"].as_u64().unwrap(),
                        row["movement"].as_str().unwrap()
                    ))
                    .collect::<Vec<_>>(),
                [(0, "a1b3"), (8, "a1b3"), (10, "a1b3")]
            );
            assert_eq!(Database::version(&db)?, SCHEMA);
            if version >= 48 {
                let retained_name = db.query_row(
                "SELECT name,revision FROM repertoire_name_receipts WHERE request='rename-receipt'",
                [], |row| Ok((row.get::<_, String>(0)?,row.get::<_, i64>(1)?)),
            )?;
                assert_eq!(retained_name, ("Saved name".into(), 2));
            }
        }
        Ok(())
    }

    #[test]
    fn study_cutover_preserves_learning_receipts_work_and_playback() -> Result<()> {
        for version in [34, 35, 36] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("predecessor.sqlite3");
            let db = Database::predecessor(&path, version)?;
            let dataset = dataset(&db)?;
            db.execute_batch(r#"
                INSERT INTO cards(id,kind,title,color,fen,position_id,answers,repertoire_id,answer_version) VALUES
                 ('tactic','tactic','Tactic','white','initial','tactic','["e2e4"]',NULL,NULL),
                 ('retry','opening','Retry','white','initial','retry','["e2e4"]','rep','v1'),
                 ('reserved','opening','Reserved','white','initial','reserved','["d2d4"]','rep','v2');
                INSERT INTO learning VALUES ('retry',4.5,3.2,100,900000);
                INSERT INTO attempts(id,card_id) VALUES(11,'tactic'),(12,'retry');
                UPDATE study SET active=11,last_kind='tactic';
                INSERT INTO repeat_obligation VALUES(12,'retry','opening',100,9);
                INSERT INTO deck VALUES(1,'reserved');
                INSERT INTO opening_next_study_day
                  SELECT 'retry',availability_version,'2026-12-02',700000 FROM prepared_queue WHERE card_id='retry';
                INSERT INTO opening_line_run(id,day,segment,practice) VALUES(99,'2026-12-01','{}',0);
                INSERT INTO opening_line_receipt VALUES(99,0,'{"kind":"repeat"}','{"retained":true}');
                UPDATE opening_playback SET speed='slow';
            "#)?;
            if version == 36 {
                db.execute_batch("INSERT INTO approved_opening_edit VALUES('dataset','command','{\"accepted\":true}','applying',NULL)")?;
            }
            let learning: (f64, f64, i64, i64) = db.query_row(
                "SELECT stability,difficulty,last_at,due_at FROM learning WHERE card_id='retry'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            drop(db);
            Database::migrate_games(&path)?;
            Database::migrate_games(&path)?;
            let mut db = Database::init(&path)?;
            assert_eq!(Database::version(&db)?, SCHEMA);
            assert_eq!(super::dataset(&db)?, dataset);
            assert_eq!(
                db.query_row("SELECT delay_ms FROM opening_playback", [], |r| r
                    .get::<_, u16>(0))?,
                500
            );
            // This predecessor crosses schema 108, which explicitly rebases
            // due dates at 97% retention while preserving the assessment.
            let retention = crate::learning_store::retention(&db)?;
            assert_eq!(retention, crate::learning::Retention::try_from(97u8).unwrap());
            let rebased = crate::learning::due_at(learning.0 as f32, learning.2, retention)?;
            assert_ne!(rebased, learning.3);
            assert_eq!(db.query_row("SELECT stability,difficulty,last_at,due_at FROM learning WHERE card_id='retry'", [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?,
                (learning.0, learning.1, learning.2, rebased));
            assert_eq!(
                db.query_row("SELECT count(*) FROM queue_pending", [], |r| r
                    .get::<_, i64>(0))?,
                2
            );
            assert_eq!(
                db.query_row(
                    "SELECT available_after FROM queue_pending WHERE card_id='retry'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                9
            );
            assert_eq!(
                db.query_row("SELECT active FROM study", [], |r| r.get::<_, i64>(0))?,
                11
            );
            assert_eq!(db.query_row("SELECT count(*) FROM study_work w JOIN queue_issued q ON q.work=w.work WHERE w.attempt=11", [], |r| r.get::<_,i64>(0))?, 1);
            assert_eq!(
                db.query_row("SELECT version FROM opening_next_study_day", [], |r| r
                    .get::<_, String>(
                    0
                ))?,
                "v1"
            );
            for table in [
                "deck",
                "repeat_obligation",
                "repeat_order",
                "opening_line_run",
                "opening_review_plan",
                "opening_root_run",
                "study_opening_setup",
                "approved_opening_edit",
            ] {
                assert!(
                    !db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name=?1)",
                        [table],
                        |r| r.get::<_, bool>(0)
                    )?,
                    "{table}"
                );
            }
            let changes = db.total_changes();
            let reply = crate::review::opening_command_at(
                &mut db,
                serde_json::from_value(serde_json::json!({
                    "dataset":dataset,"run":99,"revision":0,"action":{"kind":"repeat"}
                }))?,
                100,
            )?;
            assert_eq!(reply, serde_json::json!({"retained":true}));
            assert_eq!(db.total_changes(), changes);
            assert!(
                crate::review::opening_command_at(
                    &mut db,
                    serde_json::from_value(serde_json::json!({
                        "dataset":dataset,"run":99,"revision":1,"action":{"kind":"repeat"}
                    }))?,
                    100
                )
                .unwrap_err()
                .is::<crate::study::Conflict>()
            );
            if version == 36 {
                let (state, payload, error): (String, String, String) = db.query_row(
                    "SELECT state,payload,error FROM retired_study_edits",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?;
                assert_eq!(state, "failed");
                assert_eq!(payload, r#"{"accepted":true}"#);
                assert!(error.contains("not published"));
            }
        }
        Ok(())
    }

    #[test]
    fn cutover_requeues_unaccepted_direct_opening_and_keeps_accepted_attempts() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("direct.sqlite3");
        let db = Database::predecessor(&path, 36)?;
        db.execute_batch(r#"
            INSERT INTO cards(id,kind,title,color,fen,position_id,answers,repertoire_id,answer_version)
              VALUES('opening','opening','Opening','white','initial','opening','["e2e4"]','rep','v1');
            INSERT INTO attempts(id,card_id,result) VALUES(8,'opening','{"accepted":true}'),(9,'opening',NULL);
            UPDATE study SET active=9,last_kind='opening';
        "#)?;
        drop(db);
        Database::migrate_games(&path)?;
        let db = Database::init(&path)?;
        assert!(
            db.query_row("SELECT active FROM study", [], |r| r
                .get::<_, Option<i64>>(0))?
                .is_none()
        );
        assert_eq!(
            db.query_row("SELECT card_id FROM queue_pending", [], |r| r
                .get::<_, String>(0))?,
            "opening"
        );
        assert_eq!(
            db.query_row("SELECT result FROM attempts WHERE id=8", [], |r| r
                .get::<_, String>(0))?,
            r#"{"accepted":true}"#
        );
        Ok(())
    }

    #[test]
    fn migrated_reserved_opening_uses_the_same_context_consumer() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("reserved-italian.sqlite3");
        let db = Database::predecessor(&path, 36)?;
        let route = crate::chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 4. c3 *")?.main;
        crate::catalog::save_opening(
            &db,
            &crate::catalog::OpeningInput {
                name: "Giuoco Piano".into(),
                color: "white".into(),
                route,
                start_at: 0,
            },
            None,
        )?;
        let now = chrono::Utc::now().timestamp();
        db.execute(
            "INSERT INTO learning SELECT id,5.0,3.0,?1,?2 FROM cards",
            (now - 86400, now + 864000),
        )?;
        let target: String = db.query_row(
            "SELECT id FROM cards WHERE answers=json_array('c2c3')",
            [],
            |r| r.get(0),
        )?;
        db.execute(
            "UPDATE learning SET due_at=?2 WHERE card_id=?1",
            (&target, now - 1),
        )?;
        db.execute("INSERT INTO deck VALUES(1,?1)", [&target])?;
        drop(db);
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        while !crate::queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let issued = crate::review::next_at(
            &mut db,
            crate::study::Next {
                after: None,
                dataset: None,
            },
            now,
        )?
        .unwrap();
        let issued = serde_json::to_value(issued)?;
        assert_eq!(issued["activity_mode"], "opening_line");
        assert_eq!(issued["opening"]["role"], "recall");
        assert_eq!(issued["opening"]["prompts"], 4);
        assert_eq!(
            issued["fen"],
            crate::chess::fen(&crate::chess::position("")?)
        );
        assert_eq!(
            db.query_row("SELECT card_id FROM queue_issued", [], |r| r
                .get::<_, String>(0))?,
            target
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM opening_session_coverage", [], |r| r
                .get::<_, i64>(
                0
            ))?,
            0
        );
        Ok(())
    }

    use rusqlite::config::DbConfig;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn connection_policies_require_no_sql_vm_steps() -> Result<()> {
        let db = Connection::open_in_memory()?;
        // Validate both policy transitions independent of SQLite defaults.
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, false)?;
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, true)?;
        let steps = Arc::new(AtomicUsize::new(0));
        let measured = steps.clone();
        db.progress_handler(
            1,
            Some(move || {
                measured.fetch_add(1, Ordering::Relaxed);
                false
            }),
        );
        Database::configure_connection_policies(&db)?;
        assert_eq!(steps.load(Ordering::Relaxed), 0);
        assert!(db.db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY)?);
        assert!(!db.db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA)?);
        Ok(())
    }
}


#[cfg(test)]
#[test]
fn paste_review_upgrade_preserves_schema_119() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("prior.db");
    let prior = Database::create(&path, TREND_SCHEMA)?;
    let identity = dataset(&prior)?;
    drop(prior);
    Database::migrate_empty_or_current(&path)?;
    let current = Database::init(&path)?;
    assert_eq!(dataset(&current)?, identity);
    assert_eq!(Database::version(&current)?, SCHEMA);
    assert_eq!(current.query_row("SELECT count(*) FROM paste_reviews", [], |r| r.get::<_,i64>(0))?, 0);
    current.execute("INSERT INTO paste_reviews VALUES('browser',?,'review','command','digest',1,'paused',1,0,1,'{}')", [&identity])?;
    install_review_layout(&current)?;
    assert_eq!(current.query_row("SELECT state FROM paste_reviews WHERE browser='browser'", [], |r| r.get::<_,String>(0))?, "paused");
    current.execute_batch("DROP INDEX paste_turn; CREATE INDEX paste_turn ON paste_reviews(due)")?;
    assert!(install_review_layout(&current).is_err());
    drop(current);
    assert!(Database::migrate_games(&path).is_err());
    assert!(Database::migrate_tactic_storage(&path, &dir.path().join("unused")).is_err());
    assert!(Database::init(&path).is_err());
    Ok(())
}

#[cfg(test)]
#[test]
fn integrity_accepts_equivalent_index_layout() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("review.db");
    let db = Database::init(&path)?;
    db.execute_batch("DROP INDEX paste_expiry; CREATE INDEX paste_expiry ON paste_reviews( expires );
        DROP INDEX paste_turn; CREATE INDEX paste_turn ON paste_reviews( turn )
        WHERE state in ( 'running' , 'waiting' );")?;
    drop(db);
    let db = Database::init(&path)?;
    for definition in [
        "CREATE INDEX paste_expiry ON paste_reviews(expires DESC)",
        "CREATE INDEX paste_expiry ON paste_reviews(expires COLLATE NOCASE)",
        "CREATE INDEX paste_expiry ON paste_reviews(expires,turn)",
        "CREATE INDEX paste_expiry ON paste_reviews(expires) WHERE turn>0",
        "CREATE UNIQUE INDEX paste_expiry ON paste_reviews(expires)",
    ] {
        db.execute_batch(&format!("DROP INDEX paste_expiry; {definition};"))?;
        assert!(Database::init(&path).is_err(), "{definition}");
    }
    db.execute_batch("DROP INDEX paste_expiry; CREATE INDEX paste_expiry ON paste_reviews(expires);
        DROP INDEX paste_turn; CREATE INDEX paste_turn ON paste_reviews(turn)
        WHERE state IN ('running','WAITING');")?;
    assert!(Database::init(&path).is_err());
    Ok(())
}

#[cfg(test)]
#[test]
fn integrity_rejects_incomplete_trigger() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("trigger.db");
    let db = Database::init(&path)?;
    let sql: String = db.query_row("SELECT sql FROM sqlite_schema WHERE name='trend_game_changed'", [], |r| r.get(0))?;
    db.execute_batch(&format!("DROP TRIGGER trend_game_changed; {}", sql.replace("revision+1", "revision + 1")))?;
    drop(Database::init(&path)?);
    db.execute_batch("DROP TRIGGER trend_game_changed;
        CREATE TRIGGER trend_game_changed AFTER UPDATE ON trend_game
        WHEN OLD.day<>NEW.day OR OLD.complete<>NEW.complete BEGIN
        UPDATE trend_head SET revision=revision+1; END;")?;
    drop(db);
    assert!(Database::init(&path).is_err(), "a revision without coverage transfer is unsafe");
    assert!(Database::migrate_games(&path).is_err());
    Ok(())
}

#[cfg(test)]
#[test]
fn integrity_migrates_legacy_repair_conservatively() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("legacy.db");
    let mut db = Database::create(&path, 120)?;
    let tx = db.transaction()?;
    for (id, day) in [("legacy", "2026.09.01"), ("old", "2026.08.31")] {
        crate::games::test_puzzle_game(&tx, id, Some(day))?;
        let (_, eligible) = crate::game_pipeline::refresh_eligibility(&tx, id, true)?;
        assert_eq!(eligible, id == "legacy");
    }
    tx.execute("INSERT INTO trend_repair(game) VALUES('legacy')", [])?;
    crate::games::trends::incomplete(&tx, "old")?;
    tx.commit()?;
    drop(db);
    Database::migrate_empty_or_current(&path)?;
    let mut db = Database::init(&path)?;
    assert_eq!(Database::version(&db)?, SCHEMA);
    let tx = db.transaction()?;
    crate::games::trends::redate(&tx)?;
    for mates in [true, false] {
        crate::games::trends::scan(&tx, "legacy", mates, true, std::iter::empty())?;
    }
    tx.commit()?;
    assert_eq!(db.query_row("SELECT count(*) FROM trend_game WHERE failed AND NOT complete", [], |r| r.get::<_,i64>(0))?, 2);
    Ok(())
}

#[cfg(test)]
#[test]
fn integrity_preserves_schema_121_defaults() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("defaults.db");
    let db = Database::create(&path, 121)?;
    db.execute_batch("DROP TABLE coverage_defaults;")?;
    db.execute_batch(&DEFAULTS_LAYOUT.replace("CHECK(revision>=0)", "CHECK( revision >= 0 )"))?;
    db.execute("UPDATE coverage_defaults SET revision=17", [])?;
    drop(db);
    Database::migrate_games(&path)?;
    let db = Database::init(&path)?;
    assert_eq!(Database::version(&db)?, SCHEMA);
    assert_eq!(db.query_row("SELECT revision FROM coverage_defaults", [], |r| r.get::<_,i64>(0))?, 17);
    Ok(())
}

#[cfg(test)]
#[test]
fn impact_upgrade_keeps_review_and_trend_history() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("previous.db");
    let prior = Database::create(&path, REVIEW_SCHEMA)?;
    let identity = dataset(&prior)?;
    prior.execute("INSERT INTO paste_reviews VALUES('browser',?,'review','command','digest',1,'paused',1,0,1,'{}')", [&identity])?;
    prior.execute("INSERT INTO trend_daily VALUES('2026-12-25','Fork',12,2,1)", [])?;
    drop(prior);
    Database::migrate_empty_or_current(&path)?;
    Database::migrate_games(&path)?;
    let current = Database::init(&path)?;
    assert_eq!(dataset(&current)?, identity);
    assert_eq!(Database::version(&current)?, SCHEMA);
    assert_eq!(current.query_row("SELECT count(*) FROM trend_impact", [], |r| r.get::<_,i64>(0))?, 0);
    assert_eq!(current.query_row("SELECT found FROM trend_daily", [], |r|r.get::<_,i64>(0))?,12);
    assert_eq!(current.query_row("SELECT state FROM paste_reviews", [], |r|r.get::<_,String>(0))?,"paused");
    Ok(())
}

#[cfg(test)]
#[test]
fn impact_upgrade_preserves_defaults_and_rejects_incomplete_predecessors() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("defaults.db");
    let prior = Database::create(&path, DEFAULTS_SCHEMA)?;
    prior.execute("UPDATE coverage_defaults SET revision=7", [])?;
    prior.execute_batch("ALTER TABLE coverage_defaults RENAME TO interrupted_defaults")?;
    drop(prior);
    assert!(Database::migrate_games(&path).is_err());
    let interrupted = Connection::open(&path)?;
    assert_eq!(Database::version(&interrupted)?, DEFAULTS_SCHEMA);
    assert!(interrupted.prepare("SELECT * FROM trend_impact").is_err());
    drop(interrupted);
    let path = dir.path().join("retained.db");
    let prior = Database::create(&path, DEFAULTS_SCHEMA)?;
    let identity = dataset(&prior)?;
    prior.execute("UPDATE coverage_defaults SET revision=7", [])?;
    drop(prior);
    Database::migrate_tactic_storage(&path, &dir.path().join("unused"))?;
    Database::migrate_empty_or_current(&path)?;
    let current = Database::init(&path)?;
    assert_eq!(dataset(&current)?, identity);
    assert_eq!(current.query_row("SELECT revision FROM coverage_defaults", [], |r| r.get::<_, i64>(0))?, 7);
    assert_eq!(current.query_row("SELECT count(*) FROM trend_impact", [], |r| r.get::<_, i64>(0))?, 0);
    current.execute_batch("ALTER TABLE trend_impact ADD COLUMN wrong TEXT")?;
    drop(current);
    assert!(Database::migrate_games(&path).is_err());
    assert!(Database::init(&path).is_err());
    Ok(())
}

#[cfg(test)]
#[test]
fn integrity_upgrades_live_impact_and_preserves_coverage() -> Result<()> {
    use crate::games;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("impact.sqlite");
    let db = Database::create(&path, IMPACT_SCHEMA)?;
    let identity = dataset(&db)?;
    let text = "[White \"Learner\"]\n[Black \"Other\"]\n[Result \"1-0\"]\n\n1. e4 e5 1-0";
    let candidate = games::archive_game(crate::chess::parse_pgn(text, false, 1)?.remove(0)?, "Learner")?;
    let games::Acceptance::Added(game) = games::accept_game(&db, &candidate)? else {
        anyhow::bail!("expected an archived game");
    };
    db.execute("INSERT INTO trend_impact VALUES(?1,0,2,'e2e4','d2d4',1,'test',12,7.5,0,0)", [&game])?;
    db.execute("UPDATE coverage_defaults SET revision=29", [])?;
    assert!(db.prepare("SELECT scan FROM trend_repair").is_err());
    drop(db);
    Database::migrate_tactic_storage(&path, &dir.path().join("unused"))?;
    Database::migrate_empty_or_current(&path)?;
    let db = Database::init(&path)?;
    assert_eq!(Database::version(&db)?, SCHEMA);
    assert_eq!(dataset(&db)?, identity);
    db.prepare("SELECT scan FROM trend_repair")?;
    db.prepare("SELECT matched_positions FROM opening_pattern_evidence")?;
    assert_eq!(db.query_row("SELECT swing FROM trend_impact WHERE game=?1", [&game], |r|r.get::<_,f64>(0))?, 7.5);
    assert_eq!(db.query_row("SELECT revision FROM coverage_defaults", [], |r|r.get::<_,i64>(0))?, 29);
    Ok(())
}

#[cfg(test)]
#[test]
fn integrity_impact_accepts_layout_spacing_but_rejects_weakened_constraint() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("layout.sqlite");
    let db = Database::init(&path)?;
    db.execute_batch("DROP TABLE trend_impact")?;
    db.execute_batch(&IMPACT_LAYOUT.replace("game TEXT", "game   TEXT"))?;
    drop(db);
    let db = Database::init(&path)?;
    db.execute_batch("DROP TABLE trend_impact")?;
    db.execute_batch(&IMPACT_LAYOUT.replace("BETWEEN 0 AND 10)", "BETWEEN 0 AND 11)"))?;
    drop(db);
    assert!(Database::init(&path).is_err());
    Ok(())
}

#[cfg(test)]
#[test]
fn integrity_missing_impact_rolls_back_upgrade() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("incomplete.sqlite");
    let db = Database::create(&path, IMPACT_SCHEMA)?;
    db.execute_batch("DROP TABLE trend_impact")?;
    drop(db);
    assert!(Database::migrate_games(&path).is_err());
    let db = Database::open(&path)?;
    assert_eq!(Database::version(&db)?, IMPACT_SCHEMA);
    assert!(db.prepare("SELECT scan FROM trend_repair").is_err());
    Ok(())
}

#[cfg(test)]
#[test]
fn exchange_upgrade_preserves_impact_schema() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("exchange.db");
    let prior = Database::create(&path, IMPACT_SCHEMA)?;
    let identity = dataset(&prior)?;
    assert!(prior.prepare("SELECT * FROM exchange_check").is_err());
    drop(prior);
    Database::migrate_tactic_storage(&path, &dir.path().join("unused"))?;
    let current = Database::init(&path)?;
    assert_eq!(dataset(&current)?, identity);
    check_impact_layout(&current)?;
    check_exchange_layout(&current)?;
    Ok(())
}

#[cfg(test)]
#[test]
fn integrity_exchange_predecessor_retains_projection() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("exchange-123.sqlite");
    let prior = Database::create(&path, EXCHANGE_SCHEMA)?;
    let identity = dataset(&prior)?;
    check_exchange_layout(&prior)?;
    assert!(prior.prepare("SELECT scan FROM trend_repair").is_err());
    drop(prior);
    Database::migrate_tactic_storage(&path, &dir.path().join("unused"))?;
    let current = Database::init(&path)?;
    assert_eq!(Database::version(&current)?, SCHEMA);
    assert_eq!(dataset(&current)?, identity);
    check_exchange_layout(&current)?;
    trend_upgrade::check(&current)?;
    Ok(())
}

#[cfg(test)]
#[test]
fn integrity_exchange_layout_checks_effects() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("exchange-layout.sqlite");
    let db = Database::init(&path)?;
    let original: String = db.query_row(
        "SELECT sql FROM sqlite_schema WHERE name='exchange_remove'", [], |r| r.get(0)
    )?;
    db.execute_batch("DROP TRIGGER exchange_remove")?;
    db.execute_batch(&original.replace("WHERE card=old.card", "where card = old.card"))?;
    drop(db);
    let db = Database::init(&path)?;
    db.execute_batch("DROP TRIGGER exchange_remove")?;
    db.execute_batch(&original.replace("WHERE card=old.card", "WHERE 0"))?;
    drop(db);
    assert!(Database::init(&path).is_err());
    Ok(())
}

#[cfg(test)]
#[test]
fn motif_drill_upgrade_keeps_ordinary_practice() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("drill.db");
    let mut prior = Database::create(&path, EXCHANGE_SCHEMA)?;
    let tx = prior.transaction()?;
    let exercise = crate::full_line::PublishedExercise::from_source(
        "game-puzzle", "retained-drill", "v1".into(),
        crate::chess::Route { fen: "7k/5Q2/6K1/8/8/8/8/8 w - - 0 1".into(), moves: vec!["f7e8".into()] },
    )?;
    crate::full_line_store::publish(&tx, &exercise)?;
    let request = "01234567-0123-4567-89ab-0123456789ab";
    let play = crate::full_line_store::start_game_practice(&tx, request, exercise.key(), "v1")?;
    tx.execute("INSERT INTO game_puzzle_launches VALUES(?1)", [request])?;
    tx.commit()?;
    let identity = dataset(&prior)?;
    check_exchange_layout(&prior)?;
    assert!(prior.prepare("SELECT * FROM game_puzzle_drills").is_err());
    drop(prior);
    Database::migrate_tactic_storage(&path, &dir.path().join("unused"))?;
    let current = Database::init(&path)?;
    assert_eq!(dataset(&current)?, identity);
    check_drill_layout(&current)?;
    assert!(crate::full_line_store::is_game_practice(&current, play)?);
    assert!(!crate::full_line_store::legacy_drill_request(&current, play)?);
    let intent = serde_json::json!({"dataset":identity,"puzzle":exercise.key(),"revision":"v1",
        "practice":true,"request":request});
    let mut current = current;
    assert_eq!(crate::game_puzzles::start(&mut current, serde_json::from_value(intent)?)?.play, play);
    assert_eq!(current.query_row("SELECT count(*) FROM game_puzzle_drills", [], |r| r.get::<_, i64>(0))?, 0);
    Ok(())
}

#[test]
fn practice_upgrade_preserves_pending_motif_and_ordinary_starts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("practice.db");
    let mut prior = Database::create(&path, MOTIF_SCHEMA)?;
    let identity = dataset(&prior)?;
    let tx = prior.transaction()?;
    let exercise = crate::full_line::PublishedExercise::from_source(
        "game-puzzle", "practice-upgrade", "v1".into(),
        crate::chess::Route { fen: "7k/5Q2/6K1/8/8/8/8/8 w - - 0 1".into(), moves: vec!["f7e8".into()] },
    )?;
    crate::full_line_store::publish(&tx, &exercise)?;
    let mut launches = Vec::new();
    for n in 0..3 {
        let request = format!("00000000-0000-0000-0000-{n:012}");
        let play = crate::full_line_store::start_game_practice(&tx, &request, exercise.key(), "v1")?;
        tx.execute("INSERT INTO game_puzzle_launches VALUES(?1)", [&request])?;
        if n == 1 {
            tx.execute("INSERT INTO game_puzzle_drills VALUES(?1)", [play])?;
        }
        launches.push((request, play));
    }
    tx.execute_batch("INSERT INTO contrast_attempt(request,address,issued,progress)
        VALUES(NULL,NULL,'{}','{}'), ('00000000-0000-0000-0000-000000000001','{}','{}','{}')")?;
    let historical = r#"{"rating":"Good","repeat":"None","due_day":"2026-12-31","game_study":"scheduled"}"#;
    tx.execute("UPDATE lichess_plays SET result=?1,ply=1 WHERE id=?2", (historical, launches[2].1))?;
    tx.commit()?;
    drop(prior);
    Database::migrate_games(&path)?;
    let mut current = Database::init(&path)?;
    check_practice_layout(&current)?;
    assert_eq!(current.query_row("SELECT sum(practice),sum(practice=0) FROM contrast_attempt", [],
        |r| Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?)))?, (1,1));
    let before = current.total_changes();
    for (n,(request, play)) in launches.iter().enumerate() {
        let mut intent = serde_json::json!({"dataset":identity,"puzzle":exercise.key(),"revision":"v1",
            "practice":true,"request":request});
        if n == 1 { intent["misses_only"] = true.into(); }
        let replay = crate::game_puzzles::start(&mut current, serde_json::from_value(intent)?)?;
        assert_eq!(replay.play, *play);
        if n == 2 {
            assert_eq!(serde_json::to_value(replay)?["result"]["game_study"], "scheduled");
        }
    }
    assert_eq!(current.total_changes(), before);
    for (_,play) in &launches[..2] {
        let cmd = || crate::full_line::Move {
            dataset: identity.clone(), play:*play, step:0, played:Some("f7e8".to_owned()),
        };
        let surface = || crate::review::FullLineSurface::Tactics { first_card: crate::lichess_play::first_card };
        let solved = crate::review::move_full_line(&mut current, cmd(), surface())?;
        assert!(solved.view.result.unwrap().game_study.is_none());
        let writes = current.total_changes();
        crate::review::move_full_line(&mut current, cmd(), surface())?;
        assert_eq!(current.total_changes(), writes);
    }
    assert_eq!(current.query_row("SELECT count(*) FROM learning", [], |r| r.get::<_,i64>(0))?, 0);
    Ok(())
}

#[test]
fn random_index_resumes_schema_125_and_tracks_shared_qualification() -> Result<()> {
    use crate::db::random_index::{advance, ready};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("random-practice.db");
    let prior = Database::create(&path, PRACTICE_SCHEMA)?;
    let identity = dataset(&prior)?;
    prior.execute_batch(
        "WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<130)
         INSERT INTO lichess_versions(puzzle,version,fen,moves)
         SELECT printf('p%03d',i),'v','not hydrated','[]' FROM seq;
         INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,motif,mate,verified_motif)
         SELECT puzzle,1,puzzle,version,'2026-09-01','Pin',0,'King fork' FROM lichess_versions
         WHERE puzzle GLOB 'p[0-9][0-9][0-9]';
         INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
         VALUES('held','tactic','test','white','unused','test',json_array('e2e4'));
         INSERT INTO game_puzzle_study(puzzle,card,owned,bound_puzzle,bound_version,publication_version,alias_puzzle,alias_version)
         VALUES('p001','held',1,'p001','v','v','p002','v');
         INSERT INTO exchange_check VALUES('held','p001','v','p001',1,'pending',0,'p001','v','p002','v');",
    )?;
    drop(prior);
    Database::migrate_games(&path)?;
    let mut db = Database::init(&path)?;
    assert_eq!(identity, dataset(&db)?);
    assert!(!ready(&db)?);
    let members = |db: &Connection| db.query_row(
        "SELECT count(*) FROM game_puzzle_random_members", [], |r| r.get::<_, i64>(0));
    assert_eq!(members(&db)?, 0);
    let tx = db.transaction()?;
    assert!(!advance(&tx)?);
    assert_eq!(members(&tx)?, 128);
    tx.rollback()?;
    assert_eq!(members(&db)?, 0);
    let tx = db.transaction()?;
    assert!(!advance(&tx)?);
    tx.commit()?;
    drop(db);
    Database::migrate_games(&path)?;
    let mut db = Database::init(&path)?;
    assert!(!ready(&db)?);
    assert_eq!(members(&db)?, 128);
    let withdraw = |db: &mut Connection, game: &str| -> Result<()> {
        let tx = db.transaction()?;
        crate::game_puzzles::withdraw_material(&tx, game, 1)?;
        tx.commit()?;
        Ok(())
    };
    withdraw(&mut db, "p130")?;
    db.execute_batch(
        "INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,motif,mate,verified_motif)
         VALUES('before',1,'p003','v','2026-09-03','ignored',0,'Knight fork');
         UPDATE game_puzzle_collection SET verified_motif='Pin' WHERE game='p129';",
    )?;
    let tx = db.transaction()?;
    assert!(advance(&tx)?);
    tx.commit()?;
    assert!(ready(&db)?);
    assert_eq!(members(&db)?, 130);
    let fork_slots = |db: &Connection| db.query_row(
        "SELECT count(*),max(slot) FROM game_puzzle_random_slots WHERE family='Fork'",
        [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)));
    assert_eq!(fork_slots(&db)?, (126,126));
    assert_eq!(db.query_row("SELECT puzzle FROM game_puzzle_random_slots WHERE family='Pin'",
        [], |r| r.get::<_, String>(0))?, "p129");
    // One shared version can be a verified fork in one game and a pin
    // in another. Neither occurrence address decides the other's family.
    db.execute(
        "INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,motif,mate,verified_motif)
         VALUES('also-pin',1,'p003','v','2026-09-03','ignored',0,'Pin')",
        [],
    )?;
    let shared = |db: &Connection| db.query_row(
        "SELECT count(*) FROM game_puzzle_random_slots WHERE puzzle='p003'",
        [], |r| r.get::<_, i64>(0));
    assert_eq!(shared(&db)?, 2);
    db.execute("UPDATE exchange_check SET status='verified'", [])?;
    assert_eq!(fork_slots(&db)?, (128,128));
    db.execute("UPDATE exchange_check SET status='rejected',alias_puzzle='p003'", [])?;
    assert_eq!(fork_slots(&db)?, (126,126));
    assert_eq!(shared(&db)?, 0);
    db.execute("DELETE FROM exchange_check", [])?;
    assert_eq!(shared(&db)?, 2);
    withdraw(&mut db, "before")?;
    assert_eq!(fork_slots(&db)?, (128,128));
    withdraw(&mut db, "p003")?;
    assert_eq!(fork_slots(&db)?, (127,127));
    assert_eq!(shared(&db)?, 1);
    db.execute("DROP TRIGGER random_close_gap", [])?;
    drop(db);
    assert!(Database::init(&path).is_err());
    Ok(())
}

#[cfg(test)]
#[test]
fn integrity_drill_layout_effects() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("drill-layout.sqlite");
    let db = Database::init(&path)?;
    db.execute_batch("DROP TABLE game_puzzle_drills")?;
    db.execute_batch(&DRILL_LAYOUT.replace("PRIMARY KEY", "primary   key"))?;
    drop(db);
    let db = Database::init(&path)?;
    db.execute_batch("DROP TABLE game_puzzle_drills")?;
    db.execute_batch(&DRILL_LAYOUT.replace(" REFERENCES lichess_plays(id)", ""))?;
    drop(db);
    assert!(Database::init(&path).is_err());
    Ok(())
}

#[cfg(test)]
#[test]
fn integrity_drill_predecessor_preserves_play() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("drill-124.sqlite");
    let mut prior = Database::create(&path, 124)?;
    let tx = prior.transaction()?;
    let exercise = crate::full_line::PublishedExercise::from_source(
        "game-puzzle", "prior-drill", "v1".into(),
        crate::chess::Route { fen: "7k/5Q2/6K1/8/8/8/8/8 w - - 0 1".into(), moves: vec!["f7e8".into()] },
    )?;
    crate::full_line_store::publish(&tx, &exercise)?;
    let request = "01234567-0123-4567-89ab-0123456789ab";
    let play = crate::full_line_store::start_game_practice(&tx, request, exercise.key(), "v1")?;
    tx.execute("INSERT INTO game_puzzle_drills VALUES(?1)", [play])?;
    tx.commit()?;
    let identity = dataset(&prior)?;
    assert!(prior.prepare("SELECT scan FROM trend_repair").is_err());
    drop(prior);
    Database::migrate_tactic_storage(&path, &dir.path().join("unused"))?;
    let current = Database::init(&path)?;
    assert_eq!(Database::version(&current)?, SCHEMA);
    assert_eq!(dataset(&current)?, identity);
    assert!(crate::full_line_store::legacy_drill_request(&current, play)?);
    trend_upgrade::check(&current)?;
    Ok(())
}

#[cfg(test)]
#[test]
fn integrity_drill_migration_rejects_missing_table() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for version in [MOTIF_SCHEMA, PRACTICE_SCHEMA, RANDOM_SCHEMA, SCHEMA] {
        let path = dir.path().join(format!("missing-{version}.sqlite"));
        let db = Database::create(&path, version)?;
        let identity = dataset(&db)?;
        db.execute_batch("DROP TABLE game_puzzle_drills")?;
        drop(db);
        assert!(Database::migrate_tactic_storage(&path, &dir.path().join("unused")).is_err());
        assert!(Database::migrate_games(&path).is_err());
        let db = Database::open(&path)?;
        assert_eq!(Database::version(&db)?, version);
        assert_eq!(dataset(&db)?, identity);
        assert_eq!(db.prepare("SELECT scan FROM trend_repair").is_ok(), version == SCHEMA);
        assert!(db.prepare("SELECT * FROM game_puzzle_drills").is_err());
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn random_and_practice_layouts_ignore_spacing_and_require_effects() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for name in ["drill_miss_receipt", "random_close_gap"] {
        let path = dir.path().join(name);
        let db = Database::init(&path)?;
        let sql: String = db.query_row("SELECT sql FROM sqlite_schema WHERE name=?1", [name], |r| r.get(0))?;
        let kind = if name == "random_close_gap" { "TRIGGER" } else { "TABLE" };
        let install = |ddl: &str| db.execute_batch(&format!("DROP {kind} {name};{ddl};"));
        install(&sql.replace(' ', "   "))?;
        drop(Database::init(&path)?);
        let broken = sql.replace("slot>old.slot", "slot<old.slot").replace("UNIQUE(session,incarnation,revision)", "UNIQUE(session,incarnation)");
        assert_ne!(sql, broken);
        install(&broken)?;
        assert!(Database::init(&path).is_err());
        assert!(Database::migrate_games(&path).is_err());
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn upgrade_126_preserves_random_and_receipt_state() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for damaged in [false, true] {
        let path = dir.path().join(format!("schema-126-{damaged}.db"));
        let db = Database::create(&path, RANDOM_SCHEMA)?;
        let identity = dataset(&db)?;
        let receipt = r#"{"view":null}"#;
        db.execute("INSERT INTO opening_command_archive VALUES(41,2,'{}',?1)", [receipt])?;
        db.execute("UPDATE game_puzzle_random_seed SET game='cursor', ply=7, ready=0", [])?;
        if damaged {
            db.execute_batch("DROP TRIGGER random_close_gap")?;
        }
        drop(db);
        let result = Database::migrate_games(&path);
        if damaged {
            assert!(result.is_err());
            let prior = Database::open(&path)?;
            assert_eq!(Database::version(&prior)?, RANDOM_SCHEMA);
            assert!(prior.prepare("SELECT scan FROM trend_repair").is_err());
            assert!(prior.prepare("SELECT matched_positions FROM opening_pattern_evidence").is_err());
            prior.prepare("SELECT study_label FROM current_opening_catalog_reply")?;
        } else {
            result?;
            Database::migrate_games(&path)?;
            let current = Database::init(&path)?;
            assert_eq!(Database::version(&current)?, SCHEMA);
            current.prepare("SELECT scan FROM trend_repair")?;
            current.prepare("SELECT matched_positions FROM opening_pattern_evidence")?;
            assert!(current.prepare("SELECT study_label FROM current_opening_catalog_reply").is_err());
            check_practice_layout(&current)?;
            check_drill_layout(&current)?;
        }
        let db = Database::open(&path)?;
        assert_eq!(identity, dataset(&db)?);
        assert!(db.prepare("SELECT 1 FROM game_puzzle_random_seed WHERE game='cursor' AND ply=7 AND ready=0")?.exists([])?);
        assert!(db.prepare("SELECT 1 FROM opening_command_archive WHERE run=41 AND revision=2 AND reply=?")?.exists([receipt])?);
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn random_layout_does_not_require_draw_readiness() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    let root = tempfile::tempdir()?;
    let path = root.path().join("random-seed.db");
    let db = Database::init(&path)?;
    db.flush_prepared_statement_cache();
    db.authorizer(Some(|event: AuthContext<'_>| match event.action {
        AuthAction::Read { table_name: "game_puzzle_random_seed", .. } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    random_index::check(&db)?;
    db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    let identity = dataset(&db)?;
    db.execute("DELETE FROM game_puzzle_random_seed", [])?;
    drop(db);
    let mut db = Database::init(&path)?;
    assert_eq!(dataset(&db)?, identity);
    let input = serde_json::from_value(serde_json::json!({"dataset":identity}))?;
    let writes = db.total_changes();
    let error = crate::game_puzzles::random::draw(&mut db, input).err().unwrap();
    assert!(error.is::<crate::optional_read::Unavailable>(), "{error:#}");
    assert_eq!(writes, db.total_changes());
    db.execute_batch("DROP TRIGGER random_close_gap")?;
    drop(db);
    assert!(Database::init(&path).is_err());
    Ok(())
}

#[test]
fn upgrade_127_adds_recoverable_opening_publication() -> Result<()> {
    let dir=tempfile::tempdir()?;
    let path=dir.path().join("prior.db");
    let prior=Database::create(&path,LABEL_SCHEMA)?;
    let original=dataset(&prior)?;
    prior.execute("INSERT INTO games VALUES(1,'example','a','b','white',zeroblob(8),NULL,NULL,'sample','*')",[])?;
    drop(prior);
    Database::migrate_games(&path)?;
    let db=Database::init(&path)?;
    assert_eq!(dataset(&db)?,original);
    assert_eq!(db.query_row("SELECT length(game_ir) FROM games WHERE id='example' AND ordinal=1",[],|r|r.get::<_,i64>(0))?,8);
    db.execute("UPDATE games SET game_ir=zeroblob(3000) WHERE ordinal=1",[])?;
    assert_eq!(Database::version(&db)?,SCHEMA);
    assert!(interactive::opening_authoring::next_addition(&db)?.is_none());
    assert_eq!(db.query_row("PRAGMA integrity_check",[],|r|r.get::<_,String>(0))?,"ok");
    Ok(())
}
