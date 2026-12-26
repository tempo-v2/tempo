//! Durable control of the two collection-only archive lanes.
use super::*;

const LANES: [(&str, Detector); 2] = [
    ("collection_mate_all", Detector::Mate),
    ("collection_material_all", Detector::Simple),
];

const LIVE_LANES: [(&str, Detector); 2] = [
    ("collection_mate_live", Detector::Mate),
    ("collection_material_live", Detector::Simple),
];

pub(crate) fn collection_op(operation: &str) -> bool {
    collection_detector(operation).is_some()
}

pub(crate) fn collection_archive_op(operation: &str) -> bool {
    LANES.iter().any(|(name, _)| *name == operation)
}

pub(super) fn collection_detector(operation: &str) -> Option<(Detector, bool)> {
    LANES
        .iter()
        .chain(&LIVE_LANES)
        .find(|(name, _)| *name == operation)
        .map(|(_, detector)| (*detector, true))
}

fn checkpoint(after: i64, through: i64) -> String {
    serde_json::json!({"v2": {
        "through": through, "after_ordinal": after, "legacy_after_id": null
    }})
    .to_string()
}

fn enqueue_lanes(
    tx: &Transaction<'_>,
    lanes: [(&str, Detector); 2],
    cursor: &str,
) -> Result<[i64; 2]> {
    let mut jobs = [0; 2];
    for (slot, (operation, detector)) in jobs.iter_mut().zip(lanes) {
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
        *slot = tx.last_insert_rowid();
    }
    Ok(jobs)
}

fn seed_puzzle_collection_in(tx: &Transaction<'_>, admissions: &mut QueueAdmissions) -> Result<bool> {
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
    let [mate, material] = enqueue_lanes(tx, LANES, &checkpoint(0, through))?;
    admissions.scan_jobs += 2;
    tx.execute(
        "UPDATE game_puzzle_archive SET mate_job=?1,material_job=?2 WHERE singleton=1",
        params![mate, material],
    )?;
    Ok(true)
}

#[cfg(test)]
pub(crate) fn seed_puzzle_collection(tx: &Transaction<'_>) -> Result<bool> {
    seed_puzzle_collection_in(tx, &mut QueueAdmissions::default())
}

pub(crate) fn advance_puzzle_intake(tx: &Transaction<'_>) -> Result<QueueAdmissions> {
    let mut admissions = QueueAdmissions::default();
    // Accepted collection jobs keep their saved scope. New games already
    // enter the shared material and mate lanes through ordinary intake.
    if crate::db::Database::version(tx)? >= crate::db::GAME_MATERIAL_VERDICT_SCHEMA {
        return Ok(admissions);
    }
    seed_puzzle_collection_in(tx, &mut admissions)?;
    let (cutoff, mate, material): (i64, Option<i64>, Option<i64>) = tx.query_row(
        "SELECT through_ordinal,live_mate_job,live_material_job FROM game_puzzle_archive WHERE singleton=1",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let through = crate::games::archive_end(tx)?;
    if through > cutoff {
        if let (Some(mate), Some(material)) = (mate, material) {
            for job in [mate, material] {
                let prior: Option<i64> = tx.query_row(
                    "SELECT json_extract(cursor,'$.v2.through') FROM jobs WHERE id=?1 AND status='done'",
                    [job], |row| row.get(0),
                ).optional()?;
                if let Some(prior) = prior.filter(|prior| *prior < through) {
                    let reopened = tx.execute(
                        "UPDATE jobs SET status='queued',deferred_intake='detector',cursor=?2,
                            ready_order=(SELECT last_order+1 FROM job_ready_clock WHERE singleton=1)
                         WHERE id=?1 AND status='done'",
                        params![job, checkpoint(prior, through)],
                    )?;
                    admissions.scan_jobs += reopened as u64;
                }
            }
        } else {
            let [mate, material] = enqueue_lanes(tx, LIVE_LANES, &checkpoint(cutoff, through))?;
            admissions.scan_jobs += 2;
            tx.execute("UPDATE game_puzzle_archive SET live_mate_job=?1,live_material_job=?2 WHERE singleton=1",
                params![mate, material])?;
        }
    }
    Ok(admissions)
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

/// The retained detector lease can be drained even if archive control is unavailable.
pub(super) fn draining_collection_job(db: &Connection) -> Result<Option<i64>> {
    let Some(job) = game_payload_store::fresh_detector_owner(db)? else {
        return Ok(None);
    };
    let operation: Option<String> = db.query_row(
        "SELECT operation FROM jobs WHERE id=?1 AND status='queued' AND deferred_intake IS NULL",
        [job],
        |row| row.get(0),
    ).optional()?;
    Ok(operation.as_deref().filter(|op| collection_archive_op(op)).map(|_| job))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PuzzleArchiveControl {
    dataset: String,
    revision: i64,
    paused: bool,
    #[serde(default)]
    retry_recent: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ArchiveScanPhase {
    Idle,
    Previous,
    Pausing,
    Paused,
    Failed,
    Scanning,
    Scanned,
}

pub(crate) struct ArchiveScanStatus {
    pub phase: ArchiveScanPhase,
    pub revision: i64,
    pub recent_failed: bool,
    pub retained_controls: bool,
    pub retained_paused: bool,
}

pub(crate) fn archive_scan_status(db: &Connection) -> Result<ArchiveScanStatus> {
    let (paused, revision, mate_job, mate, material_job, material, recent_failed):
        (bool, i64, Option<i64>, Option<String>, Option<i64>, Option<String>, bool) = db.query_row(
        "SELECT c.paused,c.revision,m.id,m.status,s.id,s.status,
                coalesce(lm.status='failed',0) OR coalesce(ls.status='failed',0)
         FROM game_puzzle_archive c LEFT JOIN jobs m ON m.id=c.mate_job
         LEFT JOIN jobs s ON s.id=c.material_job LEFT JOIN jobs lm ON lm.id=c.live_mate_job
         LEFT JOIN jobs ls ON ls.id=c.live_material_job WHERE c.singleton=1",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?)),
    )?;
    let draining = |job, state| match (job, state) {
        (_, Some("running")) => Ok(true),
        (Some(job), Some("queued")) => game_payload_store::output_held(db, job),
        _ => Ok(false),
    };
    let retained_phase = match (paused, mate.as_deref(), material.as_deref()) {
        (_, None, None) => ArchiveScanPhase::Idle,
        (_, Some("done") | None, Some("done") | None) => ArchiveScanPhase::Scanned,
        (true, mate, material)
            if draining(mate_job, mate)? || draining(material_job, material)? =>
        {
            ArchiveScanPhase::Pausing
        }
        (true, _, _) => ArchiveScanPhase::Paused,
        (_, Some("failed"), _) | (_, _, Some("failed")) => ArchiveScanPhase::Failed,
        _ => ArchiveScanPhase::Scanning,
    };
    let retained_controls = !matches!(retained_phase, ArchiveScanPhase::Idle | ArchiveScanPhase::Scanned);
    let phase = if crate::db::Database::version(db)? >= crate::db::GAME_MATERIAL_VERDICT_SCHEMA && !retained_controls {
        match super::tactic_scan_progress(db)?.scan {
            "scanning" => ArchiveScanPhase::Scanning,
            "failed" => ArchiveScanPhase::Failed,
            "scanned" => ArchiveScanPhase::Scanned,
            "previous" => ArchiveScanPhase::Previous,
            "missing" if retained_phase == ArchiveScanPhase::Scanned => ArchiveScanPhase::Previous,
            _ => retained_phase,
        }
    } else {
        retained_phase
    };
    Ok(ArchiveScanStatus { phase, revision, recent_failed, retained_controls, retained_paused: paused })
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct PuzzleArchiveReceipt {
    revision: i64,
    paused: bool,
}

pub(crate) fn puzzle_archive_control(
    db: &mut Connection,
    input: PuzzleArchiveControl,
) -> Result<PuzzleArchiveReceipt> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    crate::db::check_dataset(&tx, &input.dataset)?;
    let (paused, revision, last_recent, mate, material): (bool, i64, bool, Option<i64>, Option<i64>) = tx.query_row(
        "SELECT paused,revision,last_recent_retry,CASE WHEN ?1 THEN live_mate_job ELSE mate_job END,
             CASE WHEN ?1 THEN live_material_job ELSE material_job END
         FROM game_puzzle_archive WHERE singleton=1",
        [input.retry_recent],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
    )?;
    if input.revision.checked_add(1) == Some(revision)
        && (input.retry_recent || input.paused == paused)
        && input.retry_recent == last_recent
    {
        return Ok(PuzzleArchiveReceipt { revision, paused });
    }
    ensure!(input.revision == revision, crate::study::Conflict::Submission);
    let next_paused = if input.retry_recent { paused } else { input.paused };
    tx.execute(
        "UPDATE game_puzzle_archive SET paused=?1,revision=revision+1,last_recent_retry=?2 WHERE singleton=1",
        params![next_paused, input.retry_recent],
    )?;
    let mut admissions = QueueAdmissions::default();
    if input.retry_recent || !next_paused {
        for job in [mate, material].into_iter().flatten() {
            let retried = tx.query_row(
                "UPDATE jobs SET status='queued',error=NULL WHERE id=?1 AND status='failed' RETURNING tactic_detector",
                [job], |row| row.get::<_, Option<String>>(0),
            ).optional()?;
            if let Some(detector) = retried {
                readmit_released_detector(&tx, job, detector.as_deref())?;
                admissions.scan_jobs += 1;
            }
        }
    }
    tx.commit()?;
    admissions.emit();
    Ok(PuzzleArchiveReceipt {
        revision: revision + 1,
        paused: next_paused,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_retained_jobs_do_not_control_a_current_archive_scan() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = crate::Database::init(&dir.path().join("archive-controls.sqlite3"))?;
        let tx = db.transaction()?;
        seed_puzzle_collection(&tx)?;
        tx.execute(
            "UPDATE jobs SET status='done' WHERE id IN (
                SELECT mate_job FROM game_puzzle_archive UNION SELECT material_job FROM game_puzzle_archive
             )", [],
        )?;
        tx.commit()?;
        let scan = start(&mut db, NewJob::Command(StartJob {
            provider: "archive".into(), operation: "scan".into(),
        }), &Admission::Enabled)?;
        let scanning = archive_scan_status(&db)?;
        assert_eq!(scanning.phase, ArchiveScanPhase::Scanning);
        assert!(!scanning.retained_controls);
        db.execute("UPDATE jobs SET status='failed' WHERE id=?1", [scan])?;
        let failed = archive_scan_status(&db)?;
        assert_eq!(failed.phase, ArchiveScanPhase::Failed);
        assert!(!failed.retained_controls);
        Ok(())
    }

    #[test]
    fn paused_preseal_turn_drains_and_failed_collection_seal_releases_the_ordinary_slot()
    -> Result<()> {
        use crate::game_payload_store::Kind;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("collection-output.sqlite3");
        let mut db = crate::Database::init(&path)?;
        let dataset = crate::db::dataset(&db)?;
        let tx = db.transaction()?;
        seed_puzzle_collection(&tx)?;
        tx.commit()?;
        let admitted = claim(&mut db, None, true, true)?.unwrap();
        assert_eq!(admitted.operation, "collection_mate_all");
        assert!(game_payload_store::output_held(&db, admitted.id)?);
        assert_eq!(
            puzzle_archive_control(
                &mut db,
                PuzzleArchiveControl {
                    dataset,
                    revision: 0,
                    paused: true,
                    retry_recent: false,
                }
            )?,
            PuzzleArchiveReceipt { revision: 1, paused: true }
        );
        assert_eq!(archive_scan_status(&db)?.phase, ArchiveScanPhase::Pausing);
        let tx = db.transaction()?;
        yield_turn(&tx, admitted.id, None, 0)?;
        tx.commit()?;
        // Runner status and ready-head selection must obtain the lease via
        // the payload owner's addressed query, not as a private SQL join.
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
        db.flush_prepared_statement_cache();
        let reads_jobs = AtomicBool::new(false);
        db.authorizer(Some(move |context: AuthContext<'_>| match context.action {
            AuthAction::Select => {
                reads_jobs.store(false, Relaxed);
                Authorization::Allow
            }
            AuthAction::Read { table_name: "jobs", .. } => {
                reads_jobs.store(true, Relaxed);
                Authorization::Allow
            }
            AuthAction::Read { table_name: "game_output_lease", column_name: "job" }
                if context.accessor.is_none() && reads_jobs.load(Relaxed) => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        assert_eq!(archive_scan_status(&db)?.phase, ArchiveScanPhase::Pausing);
        assert!(db.query_row(
            "SELECT game_payload_id IS NULL FROM jobs WHERE id=?1",
            [admitted.id],
            |row| row.get::<_, bool>(0)
        )?);
        let reopened = claim(&mut db, None, true, true)?.unwrap();
        assert_eq!(
            reopened.id, admitted.id,
            "An admitted pre-seal turn still drains"
        );
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);

        crate::games::test_puzzle_game(&db, "game", None)?;
        let bytes = b"test detector seal";
        game_payload_store::reserve_output(
            &db,
            reopened.id,
            "retired-seal",
            "game",
            Kind::Detector,
            bytes.len(),
        )?;
        game_payload_store::append(&mut db, "retired-seal", 0, bytes)?;
        let tx = db.transaction()?;
        seal_detector(&tx, reopened.id, "game", "retired-seal")?;
        tx.commit()?;
        assert_eq!(claim(&mut db, None, true, true)?.unwrap().id, reopened.id);
        let tx = db.transaction()?;
        fail_turn(
            &tx,
            &FailedTurn {
                job_id: reopened.id,
                message: "injected collection failure".into(),
            },
        )?;
        tx.commit()?;
        assert!(!game_payload_store::output_parked(&db, reopened.id)?);
        assert!(crate::uploads::reclaim_payload(&mut db, &[], 0)?);
        assert!(!game_payload_store::output_held(&db, reopened.id)?);
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status,detector_version,deferred_intake,tactic_detector)
             VALUES('archive','','mate_new','queued',1,'detector','mate')", [],
        )?;
        let expected = db.last_insert_rowid();
        assert_eq!(claim(&mut db, None, true, true)?.unwrap().id, expected);
        Ok(())
    }

    #[test]
    fn failed_unattached_complete_proposal_is_reclaimed_before_ordinary_admission() -> Result<()> {
        use crate::game_payload_store::Kind;
        let dir = tempfile::tempdir()?;
        let mut db = crate::Database::init(&dir.path().join("unattached.sqlite3"))?;
        let tx = db.transaction()?;
        seed_puzzle_collection(&tx)?;
        tx.commit()?;
        let job = claim(&mut db, None, true, true)?.unwrap();
        let bytes = b"completed detector proposal";
        game_payload_store::reserve_output(
            &db,
            job.id,
            "complete",
            "game",
            Kind::Detector,
            bytes.len(),
        )?;
        game_payload_store::append(&mut db, "complete", 0, bytes)?;
        {
            // The predecessor failure settlement leaves a completed but
            // unattached proposal charged. Roll back the controlled probe.
            let tx = db.transaction()?;
            tx.execute("UPDATE jobs SET status='failed' WHERE id=?1", [job.id])?;
            assert!(matches!(
                game_payload_store::reclaim(&tx, &[], 0)?,
                game_payload_store::Reclaim::Idle
            ));
            assert!(game_payload_store::output_held(&tx, job.id)?);
        }
        let tx = db.transaction()?;
        fail_turn(
            &tx,
            &FailedTurn {
                job_id: job.id,
                message: "failure before sealing".into(),
            },
        )?;
        tx.commit()?;
        assert!(crate::uploads::reclaim_payload(&mut db, &[], 0)?);
        assert!(!game_payload_store::output_held(&db, job.id)?);
        assert!(game_payload_store::output_available(&db, "detector")?);
        let dataset = crate::db::dataset(&db)?;
        puzzle_archive_control(
            &mut db,
            PuzzleArchiveControl {
                dataset,
                revision: 0,
                paused: true,
                retry_recent: false,
            },
        )?;
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status,detector_version,deferred_intake,tactic_detector)
             VALUES('archive','','mate_new','queued',1,'detector','mate')", [],
        )?;
        let expected = db.last_insert_rowid();
        assert_eq!(claim(&mut db, None, true, true)?.unwrap().id, expected);
        Ok(())
    }

    #[test]
    fn recent_lane_retry_preserves_the_saved_cursor_and_archive_pause() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("recent.sqlite3");
        let mut db = crate::Database::predecessor(&path, crate::db::GAME_PUZZLE_COLLECTION_SCHEMA)?;
        let dataset = crate::db::dataset(&db)?;
        crate::games::test_puzzle_game(&db, "recent", None)?;
        let tx = db.transaction()?;
        advance_puzzle_intake(&tx)?;
        tx.commit()?;
        puzzle_archive_control(
            &mut db,
            PuzzleArchiveControl {
                dataset: dataset.clone(),
                revision: 0,
                paused: true,
                retry_recent: false,
            },
        )?;
        let job: i64 = db.query_row("SELECT live_mate_job FROM game_puzzle_archive", [], |r| {
            r.get(0)
        })?;
        let cursor = checkpoint(1, 1);
        db.execute(
            "UPDATE jobs SET status='failed',cursor=?2 WHERE id=?1",
            params![job, cursor],
        )?;
        db.execute("UPDATE jobs SET status='done' WHERE id IN (
            SELECT mate_job FROM game_puzzle_archive UNION SELECT material_job FROM game_puzzle_archive
        )", [])?;
        drop(db);
        crate::Database::migrate_games(&path)?;
        let mut db = crate::Database::open(&path)?;
        assert!(archive_scan_status(&db)?.recent_failed);
        let retry = || PuzzleArchiveControl {
            dataset: dataset.clone(),
            revision: 1,
            paused: false,
            retry_recent: true,
        };
        let accepted = puzzle_archive_control(&mut db, retry())?;
        assert_eq!(accepted, PuzzleArchiveReceipt { revision: 2, paused: true });
        let status = archive_scan_status(&db)?;
        assert!(!status.recent_failed);
        assert_eq!(status.phase, ArchiveScanPhase::Previous);
        assert!(status.retained_paused);
        assert_eq!(
            puzzle_archive_control(&mut db, retry())?,
            accepted
        );
        let actual = db.query_row("SELECT status,cursor FROM jobs WHERE id=?1", [job], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        assert_eq!(actual, ("queued".into(), cursor));
        Ok(())
    }

    #[test]
    fn unavailable_collection_control_does_not_block_ordinary_claims() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let dir = tempfile::tempdir()?;
        let mut db = crate::Database::init(&dir.path().join("jobs.sqlite3"))?;
        let tx = db.transaction()?;
        seed_puzzle_collection(&tx)?;
        tx.commit()?;
        db.execute(
            "INSERT INTO jobs(provider,operation,username,status)
            VALUES ('archive','scan','','queued')",
            [],
        )?;
        let expected = db.last_insert_rowid();
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "game_puzzle_archive",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        assert!(
            puzzle_archive_paused(&db).is_err(),
            "Test must actually deny the optional read"
        );
        assert_eq!(claim(&mut db, None, true, true)?.unwrap().id, expected);
        Ok(())
    }

    #[test]
    fn unavailable_collection_control_still_drains_the_holder_before_ordinary_detector_admission()
    -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("holder.sqlite3");
        let mut db = crate::Database::init(&path)?;
        let dataset = crate::db::dataset(&db)?;
        let tx = db.transaction()?;
        seed_puzzle_collection(&tx)?;
        tx.commit()?;
        let holder = claim(&mut db, None, true, true)?.unwrap();
        assert_eq!(holder.operation, "collection_mate_all");
        puzzle_archive_control(&mut db, PuzzleArchiveControl {
            dataset,
            revision: 0,
            paused: true,
            retry_recent: false,
        })?;
        let tx = db.transaction()?;
        yield_turn(&tx, holder.id, None, 0)?;
        tx.commit()?;
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status,detector_version,deferred_intake,tactic_detector)
             VALUES('archive','','mate_new','queued',1,'detector','mate')",
            [],
        )?;
        let ordinary = db.last_insert_rowid();
        drop(db);

        let mut db = crate::Database::open(&path)?;
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name: "game_puzzle_archive", .. } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        assert!(puzzle_archive_paused(&db).is_err());
        assert!(!game_payload_store::output_available(&db, "detector")?);
        assert_eq!(claim(&mut db, None, true, true)?.map(|job| job.id), Some(holder.id));
        complete(&mut db, holder.id, &holder.provider, &holder.username, None)?;
        assert!(game_payload_store::output_available(&db, "detector")?);
        assert_eq!(claim(&mut db, None, true, true)?.map(|job| job.id), Some(ordinary));
        complete(&mut db, ordinary, "archive", "", None)?;
        assert!(claim(&mut db, None, true, true)?.is_none(), "No unadmitted archive turn may start");
        Ok(())
    }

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
                retry_recent: false,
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
            retry_recent: false,
        };
        let accepted = puzzle_archive_control(&mut db, pause())?;
        assert_eq!(accepted, PuzzleArchiveReceipt { revision: 1, paused: true });
        assert_eq!(archive_scan_status(&db)?.phase, ArchiveScanPhase::Paused);
        assert_eq!(puzzle_archive_control(&mut db, pause())?, accepted);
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
                    retry_recent: false,
                }
            )?,
            PuzzleArchiveReceipt { revision: 2, paused: false }
        );
        assert_eq!(archive_scan_status(&db)?.phase, ArchiveScanPhase::Scanning);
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

/// A schema-112 archive job might still deliver a seal that needs an ordinary
/// v1 frame. Do not dispose of that input while its job can still resume.
pub(crate) fn check_material_upgrade(db: &Connection) -> Result<()> {
    ensure!(!db.query_row(
        "SELECT EXISTS(SELECT 1 FROM jobs WHERE operation IN (?1,?2)
         AND detector_version=1 AND status<>'done')",
        (LANES[1].0, LIVE_LANES[1].0), |row| row.get::<_, bool>(0),
    )?, "A retained material collection scan still requires its original score frames");
    Ok(())
}
