//! Stopped upgrade only. Build a disposable compact image, preserving hidden
//! rowids (including opening receipt watermarks), then install by SQLite backup.
//! A failed stage never advances the source. SQLite rolls back an interrupted
//! backup on the registered inode. The managed installer owns archive readback.
use super::{
    Database, CAPTURE_GRANT_SCHEMA, CONTRAST_SCHEMA, MISSED_ONLY_SCHEMA, OPENING_EDGE_SCHEMA, SCHEMA, TACTIC_STORAGE_SCHEMA, missed_only,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{
    Connection,
    backup::{Backup, StepResult},
};
use std::{
    io::Read,
    path::Path,
    time::{Duration, Instant},
};

pub(super) const INSTALL: &str = "
CREATE TABLE qualification_repair(
    game_id TEXT PRIMARY KEY REFERENCES games(id) ON DELETE CASCADE,
    target_excluded INTEGER NOT NULL CHECK(target_excluded IN (0,1)),
    core_done INTEGER NOT NULL DEFAULT 0 CHECK(core_done IN (0,1)),
    reuse_done INTEGER NOT NULL DEFAULT 0 CHECK(reuse_done IN (0,1)),
    after_work INTEGER NOT NULL DEFAULT 0
) STRICT, WITHOUT ROWID;
INSERT INTO qualification_repair SELECT game_id,target_excluded,core_done,reuse_done,after_work FROM game_tactic_cutoff_repair;
CREATE INDEX qualification_core_pending ON qualification_repair(game_id) WHERE core_done=0;
CREATE INDEX qualification_reuse_pending ON qualification_repair(game_id) WHERE reuse_done=0;
CREATE INDEX qualification_core_eligible ON qualification_repair(game_id) WHERE core_done=0 AND target_excluded=0;
CREATE INDEX qualification_reuse_eligible ON qualification_repair(game_id) WHERE reuse_done=0 AND target_excluded=0;
CREATE TABLE retired_material_game(game_id TEXT PRIMARY KEY REFERENCES games(id)) WITHOUT ROWID;
INSERT INTO retired_material_game SELECT game_id FROM game_tactic_cutoff_exclusions;
CREATE INDEX line_retire_pending ON line_tactic_findings(game_id) WHERE outcome IS NULL;";
const SIMPLE: &str = "simple_game_tactic_work";
const LINE: &str = "line_tactic_findings";

pub(super) fn check_layout(db: &Connection) -> Result<()> {
    ensure!(db.query_row("SELECT 2=(SELECT count(*) FROM main.sqlite_schema
      WHERE name IN ('simple_game_tactic_work','line_tactic_findings') AND type='table' AND instr(sql,'AUTOINCREMENT')>0)
      AND EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name='line_retire_pending' AND type='index')",[],|r|r.get::<_,bool>(0))?,
      "Missing material retirement layout");
    db.prepare("SELECT game_id FROM main.retired_material_game")?;
    db.prepare("SELECT game_id,target_excluded,core_done,reuse_done,after_work FROM main.qualification_repair")?;
    Ok(())
}

// Keep the 114 edge backfill and comparison install atomic. A released
// schema 115 already has its edge generations and must not rebuild them.
fn upgrade_study_storage(db: &mut Connection) -> Result<()> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if Database::version(&tx)? == TACTIC_STORAGE_SCHEMA {
        super::opening_edge_upgrade::upgrade(&tx)?;
    }
    let version = Database::version(&tx)?;
    match version {
        OPENING_EDGE_SCHEMA => super::install_contrast(&tx)?,
        CONTRAST_SCHEMA | CAPTURE_GRANT_SCHEMA => super::check_contrast_layout(&tx)?,
        _ => anyhow::bail!("Expected schema 115 through 117"),
    }
    if version < CAPTURE_GRANT_SCHEMA {
        tx.execute_batch(super::CAPTURE_GRANT)?;
    }
    super::check_capture_grant(&tx)?;
    tx.execute_batch(super::DAILY_ENCOUNTER)?;
    // The current Study day may not have opened yet on this installation.
    // Suppress personalization on the local cutover date, even with a stale clock.
    tx.execute(
        "INSERT INTO daily_encounter_head(day,authoring,revision) VALUES(?1,-1,-1)",
        [chrono::Local::now().date_naive().to_string()],
    )?;
    super::check_daily_encounter(&tx)?;
    tx.pragma_update(None, "user_version", super::DAILY_ENCOUNTER_SCHEMA)?;
    tx.commit()?;
    Ok(())
}

impl Database {
    pub fn migrate_empty_or_current(path: &Path) -> Result<()> {
        // Resume stopped payload and missed-only conversions without allowing
        // serving connections to open an interrupted database.
        let db = Self::open_for_migration(path, Duration::from_secs(2))?;
        let version = Self::version(&db)?;
        ensure!(
            version <= SCHEMA || version == missed_only::INCOMPLETE,
            "this Tempo database requires a newer release"
        );
        if version < TACTIC_STORAGE_SCHEMA || version == missed_only::INCOMPLETE {
            for table in [SIMPLE, LINE] {
                if db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name=?1)",
                    [table],
                    |r| r.get::<_, bool>(0),
                )? {
                    ensure!(
                        !db.query_row(&format!("SELECT EXISTS(SELECT 1 FROM {table})"), [], |r| r
                            .get::<_, bool>(0))?,
                        "Use managed migrate-tactic-storage with a verified predecessor archive"
                    );
                }
            }
        }
        drop(db);
        Self::migrate_games(path)
    }

    pub fn migrate_tactic_storage(path: &Path, backup: &Path) -> Result<()> {
        let db = Self::open(path)?;
        if matches!(
            Self::version(&db)?,
            TACTIC_STORAGE_SCHEMA | OPENING_EDGE_SCHEMA | CONTRAST_SCHEMA | CAPTURE_GRANT_SCHEMA | super::DAILY_ENCOUNTER_SCHEMA | super::TREND_SCHEMA | super::REVIEW_SCHEMA | super::DEFAULTS_SCHEMA | super::IMPACT_SCHEMA | super::EXCHANGE_SCHEMA | super::MOTIF_SCHEMA | super::PRACTICE_SCHEMA | super::RANDOM_SCHEMA | super::LABEL_SCHEMA
        ) {
            drop(db);
            return Self::migrate_games(path);
        }
        if Self::version(&db)? == SCHEMA {
            missed_only::require_layout(&db)?;
            check_layout(&db)?;
            super::check_capture_grant(&db)?;
            super::check_daily_encounter(&db)?;
            super::trend_upgrade::check(&db)?;
            super::check_review_layout(&db)?;
            super::check_defaults_layout(&db)?;
            super::check_impact_layout(&db)?;
            super::check_exchange_layout(&db)?;
            super::check_drill_layout(&db)?;
            super::check_practice_layout(&db)?;
            crate::db::random_index::check(&db)?;
            return super::check_contrast_layout(&db);
        }
        ensure!(
            Self::version(&db)? == MISSED_ONLY_SCHEMA,
            "Expected schema 113 predecessor"
        );
        missed_only::require_layout(&db)?;
        ensure!(
            db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r
                .get::<_, i64>(0))?
                == 0,
            "Busy predecessor"
        );
        verify_backup(path, backup)?;
        drop(db);
        Self::migrate_games(path)
    }

    pub(crate) fn migrate_games(path: &Path) -> Result<()> {
        // Resume interrupted conversions before requiring a complete database.
        Self::migrate_prior(path)?;
        let mut db = Self::open(path)?;
        let prior = Self::version(&db)?;
        if matches!(prior, super::TREND_SCHEMA | super::REVIEW_SCHEMA | super::DEFAULTS_SCHEMA | super::IMPACT_SCHEMA | super::EXCHANGE_SCHEMA | super::MOTIF_SCHEMA | super::PRACTICE_SCHEMA | super::RANDOM_SCHEMA | super::LABEL_SCHEMA) {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            ensure!(Self::version(&tx)? == prior);
            super::check_capture_grant(&tx)?;
            super::check_daily_encounter(&tx)?;
            super::check_contrast_layout(&tx)?;
            if prior < super::LABEL_SCHEMA { super::install_schema_127(&tx)?; }
            super::pgn_schema::install(&tx)?;
            super::trend_upgrade::check(&tx)?;
            if prior == super::TREND_SCHEMA {
                super::install_review_layout(&tx)?;
            } else {
                super::check_review_layout(&tx)?;
            }
            if prior >= super::DEFAULTS_SCHEMA {
                super::check_defaults_layout(&tx)?;
            } else {
                super::install_defaults_layout(&tx)?;
            }
            if prior >= super::IMPACT_SCHEMA {
                super::check_impact_layout(&tx)?;
            } else {
                super::install_impact_layout(&tx)?;
            }
            if prior >= super::EXCHANGE_SCHEMA {
                super::check_exchange_layout(&tx)?;
            } else {
                super::install_exchange_layout(&tx)?;
            }
            if prior >= super::MOTIF_SCHEMA {
                super::check_drill_layout(&tx)?;
            } else {
                tx.execute_batch(super::DRILL_LAYOUT)?;
            }
            if prior >= super::PRACTICE_SCHEMA {
                super::check_practice_layout(&tx)?;
            } else {
                super::install_practice_layout(&tx)?;
            }
            if prior >= super::RANDOM_SCHEMA {
                super::random_index::check(&tx)?;
            } else {
                super::random_index::install(&tx)?;
            }
            tx.pragma_update(None, "user_version", SCHEMA)?;
            tx.commit()?;
            return Ok(());
        }
        if matches!(
            Self::version(&db)?,
            TACTIC_STORAGE_SCHEMA | OPENING_EDGE_SCHEMA | CONTRAST_SCHEMA | CAPTURE_GRANT_SCHEMA
        ) {
            upgrade_study_storage(&mut db)?;
        }
        if Self::version(&db)? == super::DAILY_ENCOUNTER_SCHEMA {
            return super::trend_upgrade::upgrade(&mut db);
        }
        if Self::version(&db)? == SCHEMA {
            super::check_capture_grant(&db)?;
            super::check_daily_encounter(&db)?;
            super::trend_upgrade::check(&db)?;
            super::check_review_layout(&db)?;
            super::check_defaults_layout(&db)?;
            super::check_impact_layout(&db)?;
            super::check_exchange_layout(&db)?;
            super::check_drill_layout(&db)?;
            super::check_practice_layout(&db)?;
            crate::db::random_index::check(&db)?;
            return super::check_contrast_layout(&db);
        }
        ensure!(
            Self::version(&db)? == MISSED_ONLY_SCHEMA,
            "Unexpected predecessor"
        );
        let deadline = Instant::now() + Duration::from_secs(900);
        let parent = path.canonicalize()?;
        let parent = parent.parent().context("Database has no parent")?;
        let mut stage = anonymous_stage(parent, std::fs::metadata(path)?.len())?;
        stage.progress_handler(32768, Some(move || Instant::now() >= deadline));
        let version = || db.pragma_query_value(None, "data_version", |r| r.get::<_, i64>(0));
        let basis = version()?;
        build(&mut stage, path)?;
        check_layout(&stage)?;
        missed_only::require_layout(&stage)?;
        ensure!(
            stage.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))? == "ok",
            "Bad compact image"
        );
        ensure!(
            !stage.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0)
            )?,
            "Foreign key mismatch"
        );
        let bytes = stage.query_row(
            "SELECT page_size*page_count FROM pragma_page_size,pragma_page_count",
            [],
            |r| r.get::<_, u64>(0),
        )?;
        ensure!(
            fs2::available_space(parent)? > 2 * bytes + (1 << 30),
            "Insufficient staging space"
        );
        ensure!(basis == version()?, "Predecessor changed during compaction");
        let backup = Backup::new(&stage, &mut db)?;
        loop {
            ensure!(
                Instant::now() < deadline,
                "Tactic storage migration deadline exceeded"
            );
            match backup.step(1024)? {
                StepResult::Done => break,
                StepResult::More => continue,
                _ => anyhow::bail!("Database busy during installation"),
            }
        }
        drop(backup);
        missed_only::require_layout(&db)?;
        ensure!(
            db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r
                .get::<_, i64>(0))?
                == 0,
            "Busy after publication"
        );
        check_layout(&db)?;
        upgrade_study_storage(&mut db)?;
        super::trend_upgrade::upgrade(&mut db)
    }
}

/// SQLite's Unix VFS unlinks a temporary main database as soon as it
/// opens the file. A killed process therefore leaves no stage to discover
/// or mistake for a resumable image. Check both storage locations because
/// the installer can run with a temporary directory on a different volume.
fn anonymous_stage(parent: &Path, source_bytes: u64) -> Result<Connection> {
    let temp = std::env::var_os("SQLITE_TMPDIR")
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let reserve = 1_u64 << 30;
    ensure!(
        fs2::available_space(parent)? > reserve
            && fs2::available_space(temp)? > source_bytes.saturating_add(reserve),
        "Insufficient temporary space for compact image"
    );
    Ok(Connection::open("")?)
}

fn verify_backup(path: &Path, backup: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let mut source = std::fs::File::open(path)?;
    let mut copy = std::fs::File::open(backup)?;
    let a = source.metadata()?;
    let b = copy.metadata()?;
    ensure!(
        b.is_file() && (a.dev(), a.ino()) != (b.dev(), b.ino()) && a.len() == b.len(),
        "Expected distinct stopped backup"
    );
    let mut left = vec![0; 1024 * 1024];
    let mut right = left.clone();
    let mut offset = 0;
    while offset < a.len() {
        let n = left.len().min((a.len() - offset) as usize);
        source.read_exact(&mut left[..n])?;
        copy.read_exact(&mut right[..n])?;
        // sqlite3_backup rewrites journal mode, change counter, schema cookie,
        // version-valid-for and last writer library version.
        if offset == 0 {
            for range in [18..20, 24..28, 40..44, 92..100] {
                left[range.clone()].copy_from_slice(&right[range]);
            }
        }
        ensure!(
            left[..n] == right[..n],
            "Archive does not match stopped database at {offset}"
        );
        offset += n as u64;
    }
    Ok(())
}

fn build(db: &mut Connection, path: &Path) -> Result<()> {
    db.execute_batch(
        "PRAGMA foreign_keys=OFF; PRAGMA trusted_schema=OFF; PRAGMA journal_mode=OFF;
        PRAGMA synchronous=OFF; PRAGMA application_id=0x544d5032;",
    )?;
    db.execute(
        "ATTACH DATABASE ?1 AS prior",
        [path.to_str().context("Invalid database path")?],
    )?;
    let catalog = db
        .prepare(
            r"SELECT type,name,sql FROM prior.sqlite_schema WHERE sql IS NOT NULL
        AND name NOT LIKE 'sqlite\_%' ESCAPE '\' ORDER BY rowid",
        )?
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (kind, name, sql) in &catalog {
        if kind != "table" {
            continue;
        }
        let mut create = sql.clone();
        if [SIMPLE, LINE].contains(&name.as_str()) && !create.contains("AUTOINCREMENT") {
            create = create.replacen(
                "id INTEGER PRIMARY KEY,",
                "id INTEGER PRIMARY KEY AUTOINCREMENT,",
                1,
            );
        }
        db.execute_batch(&create)
            .with_context(|| format!("Creating {name}"))?;
        copy_table(db, name).with_context(|| format!("Copying {name}"))?;
    }
    db.execute_batch(
        "DELETE FROM sqlite_sequence;
        INSERT INTO sqlite_sequence(rowid,name,seq) SELECT rowid,name,seq FROM prior.sqlite_sequence
        WHERE name NOT IN ('line_tactic_findings','simple_game_tactic_work');",
    )?;
    for table in [SIMPLE, LINE] {
        db.execute(&format!("INSERT INTO sqlite_sequence(name,seq) SELECT ?1,coalesce(max(id),0) FROM prior.{table}"),[table])?;
    }
    for (kind, name, sql) in &catalog {
        if kind != "table" {
            db.execute_batch(sql)
                .with_context(|| format!("Restoring {name}"))?;
        }
    }
    db.execute_batch(INSTALL)?;
    db.pragma_update(None, "user_version", TACTIC_STORAGE_SCHEMA)?;
    db.execute_batch("DETACH DATABASE prior;")?;
    Ok(())
}

fn copy_table(db: &Connection, name: &str) -> Result<()> {
    ensure!(
        name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'),
        "Unexpected table name"
    );
    let rowid = db.query_row(
        "SELECT NOT wr FROM pragma_table_list WHERE schema='prior' AND name=?1",
        [name],
        |r| r.get::<_, bool>(0),
    )?;
    let mut cols = db
        .prepare("SELECT name FROM pragma_table_xinfo(?1,'prior') WHERE hidden=0 ORDER BY cid")?
        .query_map([name], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if rowid {
        cols.insert(0, "rowid".into());
    }
    let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let fields = cols.iter().map(|c| quote(c)).collect::<Vec<_>>().join(",");
    let excluded =
        "EXISTS(SELECT 1 FROM prior.game_tactic_cutoff_exclusions e WHERE e.game_id=w.game_id)";
    let checkpoint = "(w.cursor>0 OR w.exchange_step>0 OR w.generation>0 OR EXISTS(
        SELECT 1 FROM prior.simple_tactic_previous_generation g WHERE g.work=w.id))";
    let terminal = format!(
        "({excluded} OR (w.outcome IS NOT NULL AND NOT EXISTS(SELECT 1 FROM prior.game_puzzle_reuse_pending p WHERE p.work=w.id)))"
    );
    let values=cols.iter().map(|c| {
        let field=format!("w.{}",quote(c));
        match (name,c.as_str()) {
            (LINE,"evidence")=>format!("CASE WHEN w.outcome IS NULL THEN {field} END"),
            (SIMPLE,"outcome")=>format!("CASE WHEN w.outcome IS NULL AND {excluded} THEN 'retired' ELSE w.outcome END"),
            (SIMPLE,"candidates")=>format!("CASE WHEN {terminal} THEN '{{}}' ELSE json_remove(w.candidates,'$.position','$.fen','$.played','$.ply','$.legal') END"),
            (SIMPLE,"legal"|"scores")=>format!("CASE WHEN {terminal} THEN '[]' ELSE {field} END"),
            (SIMPLE,"followups"|"engine"|"exchange_variations"|"exchange_progress")=>format!("CASE WHEN NOT ({terminal}) THEN {field} END"),
            _=>field,
        }
    }).collect::<Vec<_>>().join(",");
    let predicate = match name {
        SIMPLE => format!("WHERE w.outcome IS NOT NULL OR NOT {excluded} OR {checkpoint}"),
        LINE => format!("WHERE w.outcome IS NOT NULL OR NOT {excluded}"),
        "game_puzzle_reuse_pending" => String::from(
            "WHERE NOT EXISTS(SELECT 1 FROM prior.simple_game_tactic_work s JOIN prior.game_tactic_cutoff_exclusions e ON e.game_id=s.game_id WHERE s.id=w.work)",
        ),
        _ => String::new(),
    };
    db.execute(&format!("INSERT INTO main.\"{name}\" ({fields}) SELECT {values} FROM prior.\"{name}\" w {predicate}"),[])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anonymous_stage_interruption_preserves_source_and_fences_future_schema() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("interrupted");
        drop(Database::predecessor(&path, MISSED_ONLY_SCHEMA)?);
        let before = std::fs::read(&path)?;
        {
            let mut stage = anonymous_stage(root.path(), before.len() as u64)?;
            assert!(stage.path().unwrap_or_default().is_empty());
            // Force a disk spill before interrupting SQLite during construction.
            stage.execute_batch("PRAGMA cache_size=8; CREATE TABLE spill(b); INSERT INTO spill VALUES(zeroblob(1048576)); DROP TABLE spill;")?;
            stage.progress_handler(250, Some(|| true));
            let failure = build(&mut stage, &path).unwrap_err();
            assert_eq!(
                failure
                    .downcast_ref::<rusqlite::Error>()
                    .and_then(|e| e.sqlite_error_code()),
                Some(rusqlite::ErrorCode::OperationInterrupted)
            );
        }
        assert_eq!(before, std::fs::read(&path)?);
        assert!(
            std::fs::read_dir(root.path())?
                .all(|entry| entry.is_ok_and(|entry| entry.path() == path))
        );
        Database::migrate_empty_or_current(&path)?;
        let db = Database::init(&path)?;
        db.pragma_update(None, "user_version", SCHEMA + 1)?;
        drop(db);
        let error = Database::migrate_empty_or_current(&path).unwrap_err();
        assert!(error.to_string().contains("requires a newer release"));
        assert_eq!(Database::version(&Connection::open(&path)?)?, SCHEMA + 1);
        Ok(())
    }

    #[test]
    fn archive_fence_survivors_and_nonreusable_addresses() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("live");
        let archive = root.path().join("archive");
        // Managed cleanup accepts only the fully converted missed-only image.
        let old = root.path().join("pre-missed");
        drop(Database::predecessor(
            &old,
            crate::db::CAPTURE_EXPIRY_SCHEMA,
        )?);
        std::fs::copy(&old, &archive)?;
        assert!(
            Database::migrate_tactic_storage(&old, &archive)
                .unwrap_err()
                .to_string()
                .contains("Expected schema 113 predecessor")
        );
        assert_eq!(std::fs::read(&archive)?, std::fs::read(&old)?);
        let db = Database::predecessor(&path, MISSED_ONLY_SCHEMA)?;
        crate::games::test_puzzle_game(&db, "past", None)?;
        crate::games::test_puzzle_game(&db, "current", Some("2026.09.01"))?;
        db.execute_batch(r#"
        INSERT INTO game_tactic_cutoff_exclusions VALUES ('past');
        INSERT INTO simple_game_tactic_work(id,game_id,ply,revision,archive,position_id,played,fen,candidates,legal,scores,cursor,outcome)
          VALUES (1,'current',1,2,0,'p','m','f','{"ply":1,"lines":[]}', '["m"]','[1]',1,NULL),
                 (2,'past',1,2,0,'p','m','f','{}','["m"]','[2]',1,'published'),
                 (3,'current',2,1,0,'p','m','f','{}','["m"]','[3]',1,'kept'),
                 (8,'past',2,1,0,'p','m','f','{}','["m"]','[8]',1,NULL);
        INSERT INTO game_puzzle_reuse_pending(work,archive) VALUES (2,0),(3,0),(8,0);
        INSERT INTO simple_tactic_previous_generation VALUES (2,0,1),(8,0,1);
        INSERT INTO line_tactic_findings(id,game_id,ply,detector,detector_version,position_id,played_move,fen,roots,outcome,evidence,learner_mate)
          VALUES (1,'past',1,'pin',1,'p','m','f','[]','kept','raw',1),
                 (9,'past',2,'pin',1,'p','m','f','[]',NULL,NULL,0);
        "#)?;
        drop(db);
        assert!(Database::migrate_empty_or_current(&path).is_err());
        assert!(Database::migrate_tactic_storage(&path, &path).is_err());
        std::fs::copy(&path, &archive)?;
        let copy = Database::open(&archive)?;
        copy.execute("UPDATE line_tactic_findings SET evidence='bad'", [])?;
        drop(copy);
        assert!(Database::migrate_tactic_storage(&path, &archive).is_err());
        assert_eq!(
            Database::version(&Database::open(&path)?)?,
            MISSED_ONLY_SCHEMA
        );
        std::fs::copy(&path, &archive)?;
        Database::migrate_tactic_storage(&path, &archive)?;
        Database::migrate_empty_or_current(&path)?;
        let db = Database::init(&path)?;
        let check = |q: &str| -> Result<()> {
            ensure!(db.query_row(q, [], |r| r.get::<_, bool>(0))?, "{q}");
            Ok(())
        };
        check("SELECT count(*)=4 FROM simple_game_tactic_work")?;
        check(
            "SELECT candidates=json_object('lines',json_array()) AND scores='[1]' AND cursor=1 FROM simple_game_tactic_work WHERE id=1",
        )?;
        check(
            "SELECT scores='[]' AND outcome='published' FROM simple_game_tactic_work WHERE id=2",
        )?;
        check("SELECT scores='[3]' FROM simple_game_tactic_work WHERE id=3")?;
        check("SELECT count(*)=1 AND min(work)=3 FROM game_puzzle_reuse_pending")?;
        check(
            "SELECT count(*)=2 AND min(work)=2 AND max(work)=8 FROM simple_tactic_previous_generation",
        )?;
        check(
            "SELECT count(*)=1 AND learner_mate=1 AND evidence IS NULL FROM line_tactic_findings",
        )?;
        check(
            "SELECT scores='[]' AND cursor=1 AND outcome='retired' FROM simple_game_tactic_work WHERE id=8",
        )?;
        check("SELECT seq=8 FROM sqlite_sequence WHERE name='simple_game_tactic_work'")?;
        db.execute("INSERT INTO line_tactic_findings(game_id,ply,detector,detector_version,position_id,played_move,fen,roots)
            VALUES ('current',1,'pin',1,'p','m','f','[]')",[])?;
        assert_eq!(db.last_insert_rowid(), 10);
        assert_eq!(
            Database::version(&Database::read(&archive)?)?,
            MISSED_ONLY_SCHEMA
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "contrast_upgrade.rs"]
mod contrast_upgrade;
