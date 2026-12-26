//! The archived source date governs automation. Once excluded, material and
//! line work on that game remains retired even after a date correction.
//! Import supplies the canonical Games fact. Pending readiness is a rebuildable
//! projection; a bounded worker repairs only a game whose chronology changed.
#[cfg(test)]
use crate::db;
use crate::{games, scanner::Detector};
use anyhow::Result;
use chrono::NaiveDate;
use rusqlite::{Connection, OptionalExtension, Transaction, params};

const CUT: NaiveDate = NaiveDate::from_ymd_opt(2026, 9, 1).unwrap();
const TABLES: &[(&str, &str)] = &[
    ("simple_game_tactic_work", "id"),
    ("capture_qualification", "ply"),
    ("capture_answer_recheck", "ply"),
    ("fork_findings", "ply"),
    ("fork_payoff_recheck", "ply"),
    ("line_tactic_findings", "id"),
    ("job_games", "job_id"),
];

pub(crate) fn install(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("game_tactics_cutoff.sql"))?;
    let mut statement = db.prepare("SELECT id FROM games ORDER BY ordinal")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let game: String = row.get(0)?;
        if !games::archived_source_day(db, &game)?.is_some_and(|date| date >= CUT) {
            db.execute(
                "INSERT INTO game_tactic_cutoff_exclusions(game_id) VALUES (?1)",
                [&game],
            )?;
        }
    }
    for &(table, _) in TABLES {
        let jobs = if table == "job_games" {
            "AND job_id IN (SELECT id FROM jobs WHERE tactic_detector IS NOT NULL)"
        } else {
            ""
        };
        db.execute(
            &format!(
                "UPDATE {table} SET cutoff_excluded=1 WHERE game_id IN
            (SELECT game_id FROM game_tactic_cutoff_exclusions) {jobs}"
            ),
            [],
        )?;
    }
    db.execute(
        "UPDATE game_puzzle_reuse_pending SET cutoff_excluded=1 WHERE work IN
        (SELECT id FROM simple_game_tactic_work WHERE cutoff_excluded=1)",
        [],
    )?;
    db.execute_batch(include_str!("game_tactics_cutoff_indexes.sql"))?;
    db.execute_batch("UPDATE capture_status SET unresolved=(SELECT count(*) FROM capture_qualification
        WHERE outcome IS NULL AND cutoff_excluded=0), retrying=(SELECT count(*) FROM capture_qualification
        WHERE outcome IS NULL AND cutoff_excluded=0 AND last_error IS NOT NULL);
        UPDATE fork_status SET unresolved=(SELECT count(*) FROM fork_findings WHERE outcome IS NULL AND cutoff_excluded=0);
        UPDATE capture_answer_recheck_status SET unresolved=(SELECT count(*) FROM capture_answer_recheck WHERE outcome IS NULL AND cutoff_excluded=0);")?;
    Ok(())
}

/// The tactic scope applies the fixed rule to the Games-owned archived source
/// day. Runner and qualification flags are only indexed projections of scope. Historical schema code is used for finite
/// migration and predecessor fixtures, never an alternative live selector.
pub(crate) fn excluded(db: &Connection, game: &str) -> Result<bool> {
    #[cfg(test)]
    if db::Database::version(db)? < db::GAME_TACTICS_CUTOFF_SCHEMA {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_tactic_cutoff_exclusions WHERE game_id=?1)",
        [game],
        |row| row.get(0),
    )?)
}

/// The material and line families share a permanent per-game exclusion. Other
/// algorithms still follow the current source day, including after corrections.
fn material_retired(db: &Connection, game: &str) -> Result<bool> {
    #[cfg(test)]
    if db::Database::version(db)? < db::TACTIC_STORAGE_SCHEMA {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM retired_material_game WHERE game_id=?1)",
        [game],
        |r| r.get(0),
    )?)
}

pub(crate) fn material_excluded(db: &Connection, game: &str) -> Result<bool> {
    Ok(excluded(db, game)? || material_retired(db, game)?)
}

fn subject_to_retirement(detector: Detector) -> bool {
    match detector {
        Detector::Simple | Detector::Line(_) => true,
        Detector::Repertoire | Detector::Capture | Detector::Fork | Detector::Mate => false,
    }
}

pub(crate) fn detector_excluded(db: &Connection, game: &str, detector: Detector) -> Result<bool> {
    if detector == Detector::Repertoire {
        return Ok(false);
    }
    if subject_to_retirement(detector) {
        material_excluded(db, game)
    } else {
        excluded(db, game)
    }
}

pub(crate) fn refresh(tx: &Transaction<'_>, game: &str, added: bool) -> Result<bool> {
    #[cfg(test)]
    if db::Database::version(tx)? < db::GAME_TACTICS_CUTOFF_SCHEMA {
        return Ok(true);
    }
    let previous = excluded(tx, game)?;
    let excluded = !games::archived_source_day(tx, game)?.is_some_and(|day| day >= CUT);
    if excluded != previous {
        if excluded {
            if crate::db::Database::version(tx)? >= crate::db::TACTIC_STORAGE_SCHEMA {
                tx.execute(
                    "INSERT INTO retired_material_game(game_id) VALUES(?1) ON CONFLICT DO NOTHING",
                    [game],
                )?;
            }
            tx.execute(
                "INSERT INTO game_tactic_cutoff_exclusions(game_id) VALUES (?1)",
                [game],
            )?;
        } else {
            tx.execute(
                "DELETE FROM game_tactic_cutoff_exclusions WHERE game_id=?1",
                [game],
            )?;
        }
        if !added {
            tx.execute(
                "UPDATE game_tactic_cutoff_revision SET revision=revision+1 WHERE singleton=1",
                [],
            )?;
            tx.execute(
                "INSERT INTO game_tactic_cutoff_repair(game_id,target_excluded) VALUES (?1,?2)
                 ON CONFLICT(game_id) DO UPDATE SET after_job=0,core_done=0,after_work=0,reuse_done=0,target_excluded=excluded.target_excluded",
                params![game,excluded],
            )?;
        }
    }
    Ok(!excluded)
}

pub(crate) fn pending(db: &Connection) -> Result<bool> {
    #[cfg(test)]
    if db::Database::version(db)? < db::GAME_TACTICS_CUTOFF_SCHEMA {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_tactic_cutoff_repair WHERE core_done=0)",
        [],
        |row| row.get(0),
    )?)
}

/// One bounded transaction updates an addressed game's stale work flags.
/// Each row can update at most one count or one reuse flag. A change during
/// repair changes the target; the next indexed turn reads the new target.
pub(crate) struct RunnerRepair {
    pub(crate) game: String,
    pub(crate) after_job: i64,
    target: bool,
    retired: bool,
}

impl RunnerRepair {
    pub(crate) fn excluded(&self, detector: Detector) -> bool {
        self.target || self.retired && subject_to_retirement(detector)
    }
}

pub(crate) fn advance(tx: &Transaction<'_>) -> Result<Option<RunnerRepair>> {
    let game: Option<(String, i64)> = tx
        .query_row(
            "SELECT game_id,after_job FROM game_tactic_cutoff_repair WHERE core_done=0 ORDER BY game_id LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((game, after_job)) = game else {
        return Ok(None);
    };
    let target = excluded(tx, &game)?;
    let retired = material_retired(tx, &game)?;
    if retired && tx.execute(
        "DELETE FROM line_tactic_findings WHERE id IN (
            SELECT id FROM line_tactic_findings INDEXED BY line_retire_pending
            WHERE game_id=?1 AND outcome IS NULL LIMIT 24)",
        [&game],
    )? > 0 {
        return Ok(None);
    }
    for &(table, key) in TABLES.iter().filter(|(table, _)| *table != "job_games") {
        // A corrected source day cannot reopen material pending disposal in
        // the independent reuse worker. All other families track current scope.
        let target = target || retired && matches!(table, "simple_game_tactic_work" | "line_tactic_findings");
        let mut page=tx.prepare(&format!("SELECT {key} FROM {table} INDEXED BY {table}_cutoff_repair WHERE game_id=?1 AND cutoff_excluded=(NOT ?2) LIMIT 24"))?;
        let keys = page
            .query_map(params![game, target], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for address in &keys {
            if key == "id" {
                tx.execute(
                    &format!("UPDATE {table} SET cutoff_excluded=?2 WHERE id=?1"),
                    params![address, target],
                )?;
            } else {
                tx.execute(
                    &format!("UPDATE {table} SET cutoff_excluded=?3 WHERE game_id=?1 AND ply=?2"),
                    params![game, address, target],
                )?;
            }
        }
        if !keys.is_empty() {
            return Ok(None);
        }
    }
    Ok(Some(RunnerRepair {
        game,
        after_job,
        target,
        retired,
    }))
}

pub(crate) fn save_runner_repair(
    tx: &Transaction<'_>,
    repair: &RunnerRepair,
    after_job: Option<i64>,
) -> Result<()> {
    if let Some(after_job) = after_job {
        tx.execute(
            "UPDATE game_tactic_cutoff_repair SET after_job=?2 WHERE game_id=?1",
            params![repair.game, after_job],
        )?;
    } else {
        tx.execute(
            "UPDATE game_tactic_cutoff_repair SET core_done=1 WHERE game_id=?1",
            [&repair.game],
        )?;
        tx.execute(
            "DELETE FROM game_tactic_cutoff_repair WHERE game_id=?1 AND reuse_done=1",
            [&repair.game],
        )?;
    }
    Ok(())
}

/// Optional retained-collection projection progresses independently of core
/// qualification, even when the retained-collection storage is unavailable.
pub(crate) fn reuse_pending(db: &Connection) -> Result<bool> {
    #[cfg(test)]
    if db::Database::version(db)? < db::GAME_TACTICS_CUTOFF_SCHEMA {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_tactic_cutoff_repair WHERE reuse_done=0)",
        [],
        |r| r.get(0),
    )?)
}

/// Remove at most 24 work rows and 24 prior generations per turn. Return
/// completed addresses whose last reuse obligation was removed, for payload
/// release by the publication owner within this same transaction.
pub(crate) fn advance_reuse(tx: &Transaction<'_>) -> Result<Vec<i64>> {
    let mut released = Vec::new();
    let marker:Option<(String,i64)>=tx.query_row("SELECT game_id,after_work FROM game_tactic_cutoff_repair WHERE reuse_done=0 ORDER BY game_id LIMIT 1",[],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((game, after_work)) = marker else {
        return Ok(released);
    };
    let retired = material_retired(tx, &game)?;
    let target = excluded(tx, &game)?;
    let mut page=tx.prepare("SELECT id FROM simple_game_tactic_work INDEXED BY simple_tactic_cutoff_game_work WHERE game_id=?1 AND id>?2 ORDER BY id LIMIT 24")?;
    let work = page
        .query_map(params![game, after_work], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut remaining = 24;
    for id in &work {
        if retired {
            let removed = tx.execute("DELETE FROM game_puzzle_reuse_pending WHERE work=?1", [id])?;
            let pending: bool = tx.query_row(
                "SELECT outcome IS NULL FROM simple_game_tactic_work WHERE id=?1",
                [id], |r| r.get(0),
            )?;
            if pending {
                // Never depend on an unbounded FK cascade after engine changes.
                remaining -= tx.execute(
                    "DELETE FROM simple_tactic_previous_generation WHERE work=?1 AND generation IN (
                       SELECT generation FROM simple_tactic_previous_generation WHERE work=?1 LIMIT ?2)",
                    params![id, remaining],
                )?;
                if remaining == 0 {
                    return Ok(released);
                }
                tx.execute("DELETE FROM simple_game_tactic_work WHERE id=?1", [id])?;
            } else if removed > 0 {
                released.push(*id);
            }
            continue;
        }
        tx.execute("UPDATE game_puzzle_reuse_pending SET cutoff_excluded=?2 WHERE work=?1 AND cutoff_excluded<>?2",params![id,target])?;
    }
    if let Some(last) = work.last() {
        tx.execute(
            "UPDATE game_tactic_cutoff_repair SET after_work=?2 WHERE game_id=?1",
            params![game, last],
        )?;
    } else {
        tx.execute(
            "UPDATE game_tactic_cutoff_repair SET reuse_done=1 WHERE game_id=?1",
            [&game],
        )?;
        tx.execute(
            "DELETE FROM game_tactic_cutoff_repair WHERE game_id=?1 AND core_done=1",
            [&game],
        )?;
    }
    Ok(released)
}

pub(crate) const STATUS_REPAIR_PAGE: usize = 24;

/// Only currently eligible games with a pending projection may temporarily
/// hide eligible work. The extra row signals that a bounded status read cannot
/// establish absence across the remaining repair addresses.
pub(crate) fn dirty_eligible(db: &Connection, reuse: bool) -> Result<Vec<(String, i64)>> {
    #[cfg(test)]
    if db::Database::version(db)? < db::GAME_TACTICS_CUTOFF_SCHEMA {
        return Ok(Vec::new());
    }
    let sql = if reuse {
        "SELECT game_id,after_work FROM game_tactic_cutoff_repair INDEXED BY tactic_cutoff_reuse_eligible WHERE reuse_done=0 AND target_excluded=0 ORDER BY game_id LIMIT ?1"
    } else {
        "SELECT game_id,after_work FROM game_tactic_cutoff_repair INDEXED BY tactic_cutoff_core_eligible WHERE core_done=0 AND target_excluded=0 ORDER BY game_id LIMIT ?1"
    };
    let mut statement = db.prepare_cached(sql)?;
    Ok(statement
        .query_map([STATUS_REPAIR_PAGE + 1], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Predecessor test fixtures exercise old persisted receipts before migration.
/// The serving binary admits only the current schema.
pub(crate) fn query(db: &Connection, sql: &str) -> Result<String> {
    #[cfg(test)]
    if db::Database::version(db)? < db::GAME_TACTICS_CUTOFF_SCHEMA {
        return Ok(sql
            .replace("cutoff_excluded=0 AND ", "")
            .replace("AND cutoff_excluded=0", "")
            .replace(" INDEXED BY simple_tactic_census", ""));
    }
    let _ = db;
    Ok(sql.to_owned())
}

pub(crate) fn revision(db: &Connection) -> Result<i64> {
    #[cfg(test)]
    if db::Database::version(db)? < db::GAME_TACTICS_CUTOFF_SCHEMA {
        return Ok(0);
    }
    Ok(db.query_row(
        "SELECT revision FROM game_tactic_cutoff_revision WHERE singleton=1",
        [],
        |r| r.get(0),
    )?)
}

/// Historical migration fixtures deliberately reconstruct a schema predating
/// the cutoff. Restore the actual earlier indexes/triggers as well as columns.
/// This helper never participates in migration or serving.
#[cfg(test)]
pub(crate) fn remove_fixture(db: &Connection) -> Result<()> {
    // Several historical fixture teardown helpers run together. Only rewind
    // this schema once, before any dependent tables are removed.
    let installed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='game_tactic_cutoff_exclusions')",
        [],
        |r| r.get(0),
    )?;
    if !installed {
        return Ok(());
    }
    let indexes = include_str!("game_tactics_cutoff_indexes.sql");
    let prior: std::collections::BTreeSet<_> = indexes
        .lines()
        .filter_map(|line| {
            line.strip_prefix("DROP INDEX ")
                .map(|name| name.trim_end_matches(';'))
        })
        .collect();
    let mut restore = Vec::new();
    for line in indexes
        .lines()
        .filter(|line| line.starts_with("CREATE INDEX "))
    {
        let name = line.split_whitespace().nth(2).expect("fixture index name");
        db.execute_batch(&format!("DROP INDEX {name};"))?;
        if prior.contains(name) {
            restore.push(
                line.replace(" WHERE cutoff_excluded=0 AND ", " WHERE ")
                    .replace(" WHERE cutoff_excluded=0;", ";"),
            );
        }
    }
    db.execute_batch(
        "DROP INDEX IF EXISTS line_retire_pending;
        DROP TABLE IF EXISTS retired_material_game;
        DROP TRIGGER capture_qualification_cutoff_status;
        DROP TRIGGER fork_findings_cutoff_status;
        DROP TRIGGER capture_answer_recheck_cutoff_status;
        DROP TRIGGER capture_status_transition;
        DROP TRIGGER fork_status_transition;
        DROP TRIGGER capture_answer_recheck_done;
        DROP TABLE game_tactic_cutoff_retired_seals;
        DROP TABLE game_tactic_cutoff_repair;
        DROP TABLE game_tactic_cutoff_revision;
        DROP TABLE game_tactic_cutoff_exclusions;",
    )?;
    for &(table, _) in TABLES {
        db.execute_batch(&format!("ALTER TABLE {table} DROP COLUMN cutoff_excluded;"))?;
    }
    db.execute_batch("ALTER TABLE game_puzzle_reuse_pending DROP COLUMN cutoff_excluded;")?;
    for sql in restore {
        db.execute_batch(&sql)?;
    }
    let fork = include_str!("fork_findings.sql");
    for (name, end) in [
        ("capture_status_transition", "CREATE TABLE fork_status"),
        ("fork_status_transition", "DROP INDEX jobs_visible_latest"),
    ] {
        let start = format!("CREATE TRIGGER {name}");
        let body = fork
            .split_once(&start)
            .expect("predecessor trigger")
            .1
            .split_once(end)
            .expect("trigger boundary")
            .0;
        db.execute_batch(&format!("{start}{body}"))?;
    }
    let name = "CREATE TRIGGER capture_answer_recheck_done";
    let body = include_str!("capture_answer_recheck.sql")
        .split_once(name)
        .expect("predecessor trigger")
        .1;
    db.execute_batch(&format!("{name}{body}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn material_retirement_survives_date_correction_and_bounded_repair() -> Result<()> {
        use crate::game_pipeline::{advance_tactic_reuse, advance_tactic_scope};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("retire");
        let mut db = db::Database::init(&path)?;
        games::test_puzzle_game(&db, "old", Some("2026.09.01"))?;
        games::test_puzzle_game(&db, "other", Some("2026.09.01"))?;
        db.execute_batch(
            "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<28)
             INSERT INTO simple_game_tactic_work(id,game_id,ply,revision,archive,position_id,played,fen,candidates,legal)
             SELECT x,CASE WHEN x=28 THEN 'other' ELSE 'old' END,x,1,0,'p','e2e4','f','{}','[]' FROM n;
             UPDATE simple_game_tactic_work SET outcome='published',engine='saved' WHERE id=27;
             INSERT INTO game_puzzle_reuse_pending(work,archive) SELECT id,0 FROM simple_game_tactic_work;
             WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<70)
             INSERT INTO simple_tactic_previous_generation SELECT 1,x,5 FROM n;
             INSERT INTO simple_tactic_previous_generation VALUES(27,1,3);
             INSERT INTO line_tactic_findings(game_id,ply,detector,detector_version,position_id,played_move,fen,roots)
             SELECT game_id,ply,'pin',1,position_id,played,fen,'[]' FROM simple_game_tactic_work;
             UPDATE line_tactic_findings SET outcome='kept',learner_mate=1 WHERE ply=27;
             INSERT INTO jobs(id,provider,username,operation,status,tactic_detector) VALUES
               (1,'archive','','simple_tactics_new','queued','simple_tactics'),
               (2,'archive','','mate_new','queued','mate'),
               (3,'archive','','collection_material_live','queued','simple_tactics'),
               (4,'archive','','pin_all','queued','pin');
             INSERT INTO job_games(job_id,game_id,cutoff_excluded) SELECT id,'old',1 FROM jobs;",
        )?;
        let tx = db.transaction()?;
        tx.execute("UPDATE games SET played_on='2026.08.31' WHERE id='old'", [])?;
        assert!(!refresh(&tx, "old", false)?);
        tx.commit()?;
        // The date can change again before a single repair turn has run.
        let tx = db.transaction()?;
        tx.execute("UPDATE games SET played_on='2026.09.01' WHERE id='old'", [])?;
        assert!(refresh(&tx, "old", false)?);
        assert!(!detector_excluded(&tx, "old", Detector::Mate)?);
        assert!(detector_excluded(&tx, "old", Detector::Simple)?);
        assert!(detector_excluded(&tx, "old", Detector::Line(crate::chess::line_tactics::Family::Pin))?);
        tx.commit()?;
        let tx = db.transaction()?;
        advance_tactic_scope(&tx)?;
        advance_tactic_reuse(&tx)?;
        tx.commit()?;
        let count = |db: &Connection, sql: &str| db.query_row(sql, [], |r| r.get::<_, usize>(0));
        assert_eq!(count(&db, "SELECT count(*) FROM simple_tactic_previous_generation")?, 47);
        assert_eq!(count(&db, "SELECT count(*) FROM line_tactic_findings")?, 4);
        drop(db);
        let mut db = db::Database::init(&path)?;
        for _ in 0..10 {
            let tx = db.transaction()?;
            if pending(&tx)? { advance_tactic_scope(&tx)?; }
            if reuse_pending(&tx)? { advance_tactic_reuse(&tx)?; }
            tx.commit()?;
        }
        assert!(!pending(&db)? && !reuse_pending(&db)?);
        assert_eq!(count(&db, "SELECT count(*) FROM simple_game_tactic_work")?, 2);
        assert_eq!(count(&db, "SELECT count(*) FROM simple_game_tactic_work WHERE id=27 AND outcome='published' AND engine IS NULL")?, 1);
        assert_eq!(count(&db, "SELECT count(*) FROM simple_tactic_previous_generation WHERE work=27")?, 1);
        assert_eq!(count(&db, "SELECT count(*) FROM game_puzzle_reuse_pending")?, 1);
        assert_eq!(count(&db, "SELECT count(*) FROM game_puzzle_reuse_pending WHERE work=28")?, 1);
        assert_eq!(count(&db, "SELECT count(*) FROM line_tactic_findings")?, 2);
        assert_eq!(count(&db, "SELECT count(*) FROM line_tactic_findings WHERE learner_mate=1")?, 1);
        assert_eq!(count(&db, "SELECT count(*) FROM job_games WHERE scanned=1")?, 0);
        assert_eq!(count(&db, "SELECT count(*) FROM job_games WHERE cutoff_excluded=1")?, 3);
        assert_eq!(crate::job_store::pending_tactic_game(&db, 2)?.as_deref(), Some("old"));
        assert!(!material_excluded(&db, "other")?);
        Ok(())
    }

    #[test]
    fn repair_qualification_updates_seek_exact_keys_and_reuse_failure_cannot_undo_repair()
    -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("qualification-repair"))?;
        games::test_puzzle_game(&db, "addressed", Some("2026.08.31"))?;
        db.execute(
            "INSERT INTO game_tactic_cutoff_exclusions VALUES('addressed')",
            [],
        )?;
        db.execute(
            "INSERT INTO game_tactic_cutoff_repair(game_id) VALUES('addressed')",
            [],
        )?;
        db.execute_batch("WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<48)
         INSERT INTO simple_game_tactic_work(game_id,ply,revision,archive,position_id,played,fen,candidates,legal,cutoff_excluded)
         SELECT 'addressed',0,x,1,'fixture','e2e4','fixture','{}','[]',x>24 FROM n;")?;
        let measure = |db: &mut Connection| -> Result<usize> {
            let steps = Arc::new(AtomicUsize::new(0));
            let counter = steps.clone();
            db.progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            );
            let tx = db.transaction()?;
            crate::game_pipeline::advance_tactic_scope(&tx)?;
            tx.commit()?;
            db.progress_handler(0, None::<fn() -> bool>);
            Ok(steps.load(Ordering::Relaxed))
        };
        let baseline = measure(&mut db)?;
        db.execute(
            "UPDATE simple_game_tactic_work SET cutoff_excluded=0 WHERE revision<=24",
            [],
        )?;
        db.execute_batch("WITH RECURSIVE n(x) AS (VALUES(49) UNION ALL SELECT x+1 FROM n WHERE x<16000)
         INSERT INTO simple_game_tactic_work(game_id,ply,revision,archive,position_id,played,fen,candidates,legal,cutoff_excluded)
         SELECT 'addressed',0,x,1,'fixture','e2e4','fixture','{}','[]',1 FROM n;")?;
        let grown = measure(&mut db)?;
        println!("qualification repair VM steps: {baseline}, {grown}");
        assert!(
            grown <= baseline + 500 && grown < 6000,
            "{baseline} versus {grown}"
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM simple_game_tactic_work WHERE cutoff_excluded=0",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            0
        );
        // Qualification and Runner repair stay independent even when the
        // optional reuse projection itself is unavailable.
        let work: i64 = db.query_row(
            "SELECT min(id) FROM simple_game_tactic_work WHERE game_id='addressed'",
            [],
            |r| r.get(0),
        )?;
        db.execute(
            "INSERT INTO game_puzzle_reuse_pending(work,archive) VALUES(?1,1)",
            [work],
        )?;
        db.execute(
            "UPDATE simple_game_tactic_work SET cutoff_excluded=0 WHERE id=?1",
            [work],
        )?;
        db.execute("INSERT INTO jobs(id,provider,username,operation,status,tactic_detector) VALUES(1,'archive','','mate_new','done','mate')",[])?;
        db.execute(
            "INSERT INTO job_games(job_id,game_id) VALUES(1,'addressed')",
            [],
        )?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "game_puzzle_reuse_pending",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        while pending(&db)? {
            let tx = db.transaction()?;
            crate::game_pipeline::advance_tactic_scope(&tx)?;
            tx.commit()?;
        }
        assert!(reuse_pending(&db)?);
        let tx = db.transaction()?;
        assert!(advance_reuse(&tx).is_err());
        tx.rollback()?;
        let tx = db.transaction()?;
        assert!(
            crate::capture_publication::simplest::advance_collection_reuse(
                &tx,
                0,
                crate::capture_publication::CollectionAdmission::RecentAndArchive
            )
            .is_err()
        );
        tx.rollback()?;
        assert!(db.query_row(
            "SELECT cutoff_excluded FROM job_games WHERE job_id=1",
            [],
            |r| r.get::<_, bool>(0)
        )?);
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        let tx = db.transaction()?;
        advance_reuse(&tx)?;
        tx.commit()?;
        assert!(db.query_row(
            "SELECT cutoff_excluded FROM game_puzzle_reuse_pending WHERE work=?1",
            [work],
            |r| r.get::<_, bool>(0)
        )?);
        assert!(!pending(&db)?);
        Ok(())
    }

    #[test]
    fn repair_pages_ignore_unrelated_jobs_and_bound_same_game_assignments() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("repair"))?;
        games::test_puzzle_game(&db, "addressed", Some("2026.08.31"))?;
        db.execute(
            "INSERT INTO game_tactic_cutoff_exclusions VALUES ('addressed')",
            [],
        )?;
        db.execute(
            "INSERT INTO game_tactic_cutoff_repair(game_id) VALUES ('addressed')",
            [],
        )?;
        db.execute_batch(
            "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<100)
            INSERT INTO jobs(id,provider,username,operation,status,tactic_detector)
            SELECT x,'archive','','compare_new','done',CASE WHEN x=100 THEN 'mate' END FROM n;
            INSERT INTO job_games(job_id,game_id) SELECT id,'addressed' FROM jobs;",
        )?;
        let measure = |db: &mut Connection| -> Result<usize> {
            db.execute("UPDATE game_tactic_cutoff_repair SET after_job=0", [])?;
            let steps = Arc::new(AtomicUsize::new(0));
            let counter = steps.clone();
            db.progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            );
            let tx = db.transaction()?;
            crate::game_pipeline::advance_tactic_scope(&tx)?;
            tx.commit()?;
            db.progress_handler(0, None::<fn() -> bool>);
            Ok(steps.load(Ordering::Relaxed))
        };
        let baseline = measure(&mut db)?;
        assert_eq!(
            db.query_row("SELECT after_job FROM game_tactic_cutoff_repair", [], |r| r
                .get::<_, i64>(0))?,
            24
        );
        db.execute_batch(
            "WITH RECURSIVE n(x) AS (VALUES(101) UNION ALL SELECT x+1 FROM n WHERE x<65636)
            INSERT INTO jobs(id,provider,username,operation,status,tactic_detector)
            SELECT x,'archive','','mate_new','done','mate' FROM n;",
        )?;
        let grown = measure(&mut db)?;
        println!("repair VM steps before and after 65,536 unrelated jobs: {baseline}, {grown}");
        assert!(
            grown <= baseline + 200 && grown < 3000,
            "{baseline} versus {grown} VM steps"
        );
        let mut turns = 0;
        while pending(&db)? {
            let tx = db.transaction()?;
            crate::game_pipeline::advance_tactic_scope(&tx)?;
            tx.commit()?;
            turns += 1;
            assert!(turns <= 6);
        }
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM job_games WHERE cutoff_excluded=1",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            1
        );
        assert_eq!(
            db.query_row(
                "SELECT cutoff_excluded FROM job_games WHERE job_id=100",
                [],
                |r| r.get::<_, bool>(0)
            )?,
            true
        );
        Ok(())
    }
}
