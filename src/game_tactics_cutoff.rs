//! Runner maps accepted detector operations to Tactics eligibility and
//! tracks assignment repair only. Tactics never consults this checkpoint.
use crate::{
    capture_publication::eligibility::{excluded, material_excluded, material_retired},
    scanner::Detector,
};
#[cfg(test)]
use crate::{db, games};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Transaction, params};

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

pub(crate) fn schedule_repair(tx: &Transaction<'_>, game: &str, excluded: bool) -> Result<()> {
    tx.execute(
        "INSERT INTO game_tactic_cutoff_repair(game_id,target_excluded) VALUES (?1,?2)
         ON CONFLICT(game_id) DO UPDATE SET after_job=0,core_done=0,target_excluded=excluded.target_excluded",
        params![game,excluded],
    )?;
    Ok(())
}

pub(crate) fn pending(db: &Connection) -> Result<bool> {
    #[cfg(test)]
    if db::Database::version(db)? < db::GAME_TACTICS_CUTOFF_SCHEMA {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_tactic_cutoff_repair)",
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
    pub(crate) target: bool,
    pub(crate) retired: bool,
}

impl RunnerRepair {
    pub(crate) fn excluded(&self, detector: Detector) -> bool {
        self.target || self.retired && subject_to_retirement(detector)
    }
}

pub(crate) fn next_repair(tx: &Transaction<'_>) -> Result<Option<RunnerRepair>> {
    let game: Option<(String, i64)> = tx
        .query_row(
            "SELECT game_id,after_job FROM game_tactic_cutoff_repair ORDER BY game_id LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((game, after_job)) = game else {
        return Ok(None);
    };
    let target = excluded(tx, &game)?;
    let retired = material_retired(tx, &game)?;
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
            "DELETE FROM game_tactic_cutoff_repair WHERE game_id=?1",
            [&repair.game],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture_publication::eligibility::{self, reuse_pending};
    use crate::game_pipeline::refresh_eligibility;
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
             UPDATE simple_game_tactic_work SET cursor=2,engine='accepted' WHERE id=2;
             UPDATE simple_game_tactic_work SET generation=1,engine='prior' WHERE id=3;
             UPDATE simple_game_tactic_work SET exchange_step=1,exchange_progress='accepted' WHERE id=4;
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
        assert!(!refresh_eligibility(&tx, "old", false)?.1);
        tx.commit()?;
        // The date can change again before a single repair turn has run.
        let tx = db.transaction()?;
        tx.execute("UPDATE games SET played_on='2026.09.01' WHERE id='old'", [])?;
        assert!(refresh_eligibility(&tx, "old", false)?.1);
        assert!(!detector_excluded(&tx, "old", Detector::Mate)?);
        assert!(detector_excluded(&tx, "old", Detector::Simple)?);
        assert!(detector_excluded(
            &tx,
            "old",
            Detector::Line(crate::chess::line_tactics::Family::Pin)
        )?);
        tx.commit()?;
        let tx = db.transaction()?;
        advance_tactic_scope(&tx)?;
        advance_tactic_reuse(&tx)?;
        tx.commit()?;
        let count = |db: &Connection, sql: &str| db.query_row(sql, [], |r| r.get::<_, usize>(0));
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM simple_tactic_previous_generation"
            )?,
            71
        );
        assert_eq!(count(&db, "SELECT count(*) FROM line_tactic_findings")?, 4);
        drop(db);
        let mut db = db::Database::init(&path)?;
        for _ in 0..10 {
            let tx = db.transaction()?;
            if eligibility::pending(&tx)? {
                advance_tactic_scope(&tx)?;
            }
            if pending(&tx)? {
                crate::game_pipeline::advance_assignments(&tx)?;
            }
            if reuse_pending(&tx)? {
                advance_tactic_reuse(&tx)?;
            }
            tx.commit()?;
        }
        assert!(!pending(&db)? && !eligibility::pending(&db)? && !reuse_pending(&db)?);
        assert_eq!(
            count(&db, "SELECT count(*) FROM simple_game_tactic_work")?,
            6
        );
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM simple_game_tactic_work WHERE id BETWEEN 1 AND 4 AND outcome='retired' AND cutoff_excluded=1 AND engine IS NULL AND exchange_progress IS NULL"
            )?,
            4
        );
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM simple_game_tactic_work WHERE (id=2 AND cursor=2) OR (id=3 AND generation=1) OR (id=4 AND exchange_step=1)"
            )?,
            3
        );
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM simple_tactic_previous_generation WHERE work=1 AND cursor=5"
            )?,
            70
        );
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM simple_game_tactic_work WHERE id=27 AND outcome='published' AND engine IS NULL"
            )?,
            1
        );
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM simple_tactic_previous_generation WHERE work=27"
            )?,
            1
        );
        assert_eq!(
            count(&db, "SELECT count(*) FROM game_puzzle_reuse_pending")?,
            1
        );
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM game_puzzle_reuse_pending WHERE work=28"
            )?,
            1
        );
        assert_eq!(count(&db, "SELECT count(*) FROM line_tactic_findings")?, 2);
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM line_tactic_findings WHERE learner_mate=1"
            )?,
            1
        );
        assert_eq!(
            count(&db, "SELECT count(*) FROM job_games WHERE scanned=1")?,
            0
        );
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM job_games WHERE cutoff_excluded=1"
            )?,
            3
        );
        assert_eq!(
            crate::job_store::pending_tactic_game(&db, 2)?.as_deref(),
            Some("old")
        );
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
        db.execute(
            "INSERT INTO qualification_repair(game_id,target_excluded) VALUES('addressed',1)",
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
        while pending(&db)? || eligibility::pending(&db)? {
            let tx = db.transaction()?;
            crate::game_pipeline::advance_tactic_scope(&tx)?;
            crate::game_pipeline::advance_assignments(&tx)?;
            tx.commit()?;
        }
        assert!(reuse_pending(&db)?);
        let tx = db.transaction()?;
        assert!(crate::game_pipeline::advance_tactic_reuse(&tx).is_err());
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
        crate::game_pipeline::advance_tactic_reuse(&tx)?;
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
            crate::game_pipeline::advance_assignments(&tx)?;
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
            crate::game_pipeline::advance_assignments(&tx)?;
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
