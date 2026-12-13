//! Durable control of the two collection-only archive lanes.
use super::*;

const LANES: [(&str, Detector); 2] = [
    ("collection_mate_all", Detector::Mate),
    ("collection_material_all", Detector::Simple),
];

pub(crate) fn collection_op(operation: &str) -> bool {
    collection_detector(operation).is_some()
}

pub(super) fn collection_detector(operation: &str) -> Option<(Detector, bool)> {
    LANES
        .iter()
        .find(|(name, _)| *name == operation)
        .map(|(_, detector)| (*detector, true))
}

pub(crate) fn seed_puzzle_collection(tx: &Transaction<'_>) -> Result<bool> {
    let (through, paused, existing): (i64, bool, Option<i64>) = tx.query_row(
        "SELECT through_ordinal,paused,mate_job FROM game_puzzle_archive WHERE singleton=1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if existing.is_some() {
        return Ok(true);
    }
    if paused {
        return Ok(false);
    }
    let cursor = serde_json::json!({"v2": {
        "through": through, "after_ordinal": 0, "legacy_after_id": null
    }})
    .to_string();
    let mut jobs = Vec::with_capacity(LANES.len());
    for (operation, detector) in LANES {
        tx.execute(
            "INSERT INTO jobs(provider,username,operation,status,detector_version,deferred_intake,
                intake_visible,archive_scan_child,tactic_detector,cursor)
             VALUES ('archive','',?1,'queued',?2,'detector',0,1,?3,?4)",
            params![
                operation,
                detector.current_version(),
                detector.tactic().map(|kind| kind.key),
                cursor
            ],
        )?;
        jobs.push(tx.last_insert_rowid());
    }
    tx.execute(
        "UPDATE game_puzzle_archive SET mate_job=?1,material_job=?2 WHERE singleton=1",
        params![jobs[0], jobs[1]],
    )?;
    Ok(true)
}

pub(crate) fn puzzle_archive_paused(db: &Connection) -> Result<bool> {
    Ok(
        crate::db::Database::version(db)? >= crate::db::GAME_PUZZLE_COLLECTION_SCHEMA
            && db.query_row(
                "SELECT paused FROM game_puzzle_archive WHERE singleton=1",
                [],
                |row| row.get(0),
            )?,
    )
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PuzzleArchiveQuery {
    dataset: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PuzzleArchiveControl {
    dataset: String,
    revision: i64,
    paused: bool,
}

#[derive(serde::Serialize)]
pub(crate) struct PuzzleArchiveStatus {
    phase: &'static str,
    revision: i64,
}

pub(crate) fn puzzle_archive_status(
    db: &mut Connection,
    query: PuzzleArchiveQuery,
) -> Result<PuzzleArchiveStatus> {
    let tx = db.transaction()?;
    crate::full_line_store::check_dataset(&tx, &query.dataset)?;
    state(&tx)
}

fn state(db: &Connection) -> Result<PuzzleArchiveStatus> {
    let (paused, revision, mate, material, draining): (bool, i64, Option<String>, Option<String>, bool) = db.query_row(
        "SELECT c.paused,c.revision,m.status,s.status,
                coalesce(m.status='running' OR (m.status='queued' AND m.game_payload_id IS NOT NULL),0) OR
                coalesce(s.status='running' OR (s.status='queued' AND s.game_payload_id IS NOT NULL),0)
         FROM game_puzzle_archive c LEFT JOIN jobs m ON m.id=c.mate_job
         LEFT JOIN jobs s ON s.id=c.material_job WHERE c.singleton=1",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
    )?;
    let phase = match (paused, mate.as_deref(), material.as_deref()) {
        (true, _, _) if draining => "pausing",
        (true, _, _) => "paused",
        (_, Some("failed"), _) | (_, _, Some("failed")) => "failed",
        (_, Some("done"), Some("done")) => {
            let pending: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM simple_game_tactic_work INDEXED BY simple_collection_archive_pending
                 WHERE collection_detector_revision IS NOT NULL AND archive=1 AND outcome IS NULL) OR EXISTS(SELECT 1 FROM game_puzzle_reuse_pending)", [], |row| row.get(0),
            )?;
            if pending { "qualifying" } else { "complete" }
        }
        _ => "scanning",
    };
    Ok(PuzzleArchiveStatus { phase, revision })
}

pub(crate) fn puzzle_archive_control(
    db: &mut Connection,
    input: PuzzleArchiveControl,
) -> Result<PuzzleArchiveStatus> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    crate::full_line_store::check_dataset(&tx, &input.dataset)?;
    let (paused, revision, mate, material): (bool, i64, Option<i64>, Option<i64>) = tx.query_row(
        "SELECT paused,revision,mate_job,material_job FROM game_puzzle_archive WHERE singleton=1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    if input.revision.checked_add(1) == Some(revision) && input.paused == paused {
        return state(&tx);
    }
    ensure!(
        input.revision == revision,
        crate::study::Conflict::Submission
    );
    tx.execute(
        "UPDATE game_puzzle_archive SET paused=?1,revision=revision+1 WHERE singleton=1",
        [input.paused],
    )?;
    if !input.paused {
        for job in [mate, material].into_iter().flatten() {
            let detector: Option<String> = tx.query_row(
                "UPDATE jobs SET status='queued',error=NULL WHERE id=?1 AND status='failed' RETURNING tactic_detector",
                [job], |row| row.get(0),
            ).optional()?.flatten();
            if let Some(detector) = detector {
                readmit_released_detector(&tx, job, Some(&detector))?;
            }
        }
    }
    let status = state(&tx)?;
    tx.commit()?;
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paused_collection_does_not_consume_user_job_capacity() -> Result<()> {
        let work = tempfile::tempdir()?;
        let mut db = crate::Database::init(&work.path().join("jobs.sqlite3"))?;
        let dataset = crate::db::dataset(&db)?;
        let tx = db.transaction()?;
        seed_puzzle_collection(&tx)?;
        tx.commit()?;
        puzzle_archive_control(
            &mut db,
            PuzzleArchiveControl {
                dataset,
                revision: 0,
                paused: true,
            },
        )?;
        db.execute_batch(
            "INSERT INTO jobs(provider,username,operation,status) VALUES
             ('pgn','one','upload','queued'),('pgn','two','upload','queued'),('pgn','three','upload','queued');",
        )?;
        let public_job = start(
            &mut db,
            NewJob::Command(StartJob {
                provider: "archive".into(),
                operation: "scan".into(),
            }),
            &Admission::Enabled,
        )?;
        assert!(public_job > 0);
        assert!(!user_job_capacity_available(&db)?);
        assert_eq!(views(&db)?.len(), 4);
        Ok(())
    }

    #[test]
    fn migration_preserves_jobs_and_pause_survives_restart_without_reseeding() -> Result<()> {
        let work = tempfile::tempdir()?;
        let path = work.path().join("migration.sqlite3");
        let db = crate::Database::predecessor(&path, 95)?;
        crate::games::test_puzzle_game(&db, "before-cutoff", None)?;
        let dataset = crate::db::dataset(&db)?;
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status)
                    VALUES ('lichess','learner','new','done')",
            [],
        )?;
        let through = crate::games::archive_end(&db)?;
        drop(db);
        crate::Database::migrate_games(&path)?;
        let mut db = crate::Database::open(&path)?;
        assert_eq!(
            db.query_row("SELECT count(*) FROM jobs", [], |row| row.get::<_, i64>(0))?,
            1
        );
        crate::games::test_puzzle_game(&db, "after-cutoff", None)?;
        let tx = db.transaction()?;
        assert!(seed_puzzle_collection(&tx)?);
        tx.commit()?;
        let pause = || PuzzleArchiveControl {
            dataset: dataset.clone(),
            revision: 0,
            paused: true,
        };
        assert_eq!(puzzle_archive_control(&mut db, pause())?.phase, "paused");
        assert_eq!(puzzle_archive_control(&mut db, pause())?.revision, 1);
        drop(db);
        let mut db = crate::Database::open(&path)?;
        assert!(claim(&mut db, None, true, true)?.is_none());
        assert_eq!(
            puzzle_archive_control(
                &mut db,
                PuzzleArchiveControl {
                    dataset,
                    revision: 1,
                    paused: false,
                }
            )?
            .phase,
            "scanning"
        );
        let job = claim(&mut db, None, true, true)?.unwrap();
        assert!(collection_op(&job.operation));
        let cursor: String =
            db.query_row("SELECT cursor FROM jobs WHERE id=?1", [job.id], |row| {
                row.get(0)
            })?;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&cursor)?["v2"]["through"],
            through
        );
        assert_eq!(recover_running(&mut db)?, 1);
        let same = claim(&mut db, None, true, true)?.unwrap();
        assert_eq!(same.id, job.id);
        let tx = db.transaction()?;
        assert!(seed_puzzle_collection(&tx)?);
        assert_eq!(
            tx.query_row("SELECT count(*) FROM jobs", [], |row| row.get::<_, i64>(0))?,
            3
        );
        Ok(())
    }
}
