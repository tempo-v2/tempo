#[test]
fn manual_upload_cancels_during_whitespace_validation() -> anyhow::Result<()> {
    let checks = std::cell::Cell::new(0);
    let stopped = || {
        checks.set(checks.get() + 1);
        checks.get() == 3
    };
    let pgn = format!("{}1. e4 *", "\u{2003}".repeat(32 * 1024));
    let upload = || ("dataset".to_owned(), "01234567-89ab-cdef-0123-456789abcdef".to_owned());
    let (dataset, request) = upload();
    let cancelled = UploadIdentity::new(dataset, request, "Learner", &pgn, &stopped);
    assert!(
        matches!(cancelled, Err(error) if error.is::<game_payload_store::Unavailable>()),
        "Upload validation did not stop inside the whitespace prefix"
    );
    let (dataset, request) = upload();
    let identity = UploadIdentity::new(dataset, request, "Learner", &pgn, &|| false)?;
    let (dataset, request) = upload();
    let trimmed = UploadIdentity::new(dataset, request, "Learner", pgn.trim(), &|| false)?;
    assert_ne!(identity.fingerprint, trimmed.fingerprint);
    Ok(())
}

fn start(db: &mut Connection, input: NewJob) -> Result<i64> {
    super::start(db, input, &crate::jobs::Admission::Enabled)
}

use super::*;
use crate::db::Database;
use std::{path::Path, time::Duration};

fn original_games_db(path: &Path) -> Result<Connection> {
    let db = Connection::open(path)?;
    db.execute_batch("PRAGMA journal_mode=WAL;")?;
    // The original Tactics table acquired source_url in a later schema.
    db.execute_batch(
        &include_str!("schema.sql").replace("game_ply INTEGER, source_url TEXT", "game_ply INTEGER"),
    )?;
    db.execute_batch(include_str!("opening_order.sql"))?;
    db.pragma_update(None, "application_id", 0x544d5032)?;
    db.execute("INSERT INTO metadata VALUES ('retained-games')", [])?;
    Ok(db)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_unscanned_games_migrate_and_resume_through_the_current_worker() -> Result<()> {
    use crate::{chess, uploads::Staging, writer::Writer};

    for version in [0, 1] {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("legacy-games.sqlite3");
        let old = original_games_db(&path)?;
        if version == 1 {
            old.execute_batch(include_str!("opening_policy.sql"))?;
        }
        assert_eq!(Database::version(&old)?, version);

        let fen = "4k3/8/8/n2n4/8/8/8/R2RK3 w - - 0 1";
        let pending = chess::Route { fen: fen.into(), moves: vec!["e1e2".into()] };
        let scanned = chess::Route { fen: fen.into(), moves: vec!["e1d2".into()] };
        for (id, route) in [("pending", &pending), ("scanned", &scanned)] {
            old.execute(
                "INSERT INTO games(id,white,black,learner_color,route,played_on)
                     VALUES (?1,'Learner','Opponent','white',?2,'2026.12.01')",
                params![id, serde_json::to_string(route)?],
            )?;
        }
        old.execute_batch(
            "INSERT INTO jobs(id,provider,username,operation,cursor,status,added,found)
                 VALUES (41,'pgn','Learner','upload','123','done',2,1),
                        (42,'archive','','scan',NULL,'done',0,0);
                 INSERT INTO job_games(job_id,game_id,scanned)
                 VALUES(41,'pending',0),(41,'scanned',1),(42,'pending',0);",
        )?;
        drop(old);

        Database::migrate_games(&path)?;
        let db = Database::init(&path)?;
        assert_eq!(crate::db::dataset(&db)?, "retained-games");
        let original: (String, String, String, usize, usize) = db.query_row(
            "SELECT operation,cursor,status,added,found FROM jobs WHERE id=41",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )?;
        assert_eq!(original, ("upload".into(), "123".into(), "done".into(), 2, 1));
        let old_links = db.prepare(
            "SELECT job_id,game_id,scanned FROM job_games WHERE job_id IN (41,42)
                 ORDER BY job_id,game_id",
        )?.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, bool>(2)?))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(old_links, [(41, "pending".into(), false), (41, "scanned".into(), true),
            (42, "pending".into(), false)]);
        let children = db.prepare(
            "SELECT j.operation,j.parent_id,g.game_id,g.scanned FROM jobs j
                 JOIN job_games g ON g.job_id=j.id WHERE j.parent_id IN (41,42)
                 ORDER BY j.operation",
        )?.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?,
                row.get::<_, bool>(3)?))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(children, [("capture_new".into(), 41, "pending".into(), false),
            ("compare_new".into(), 41, "pending".into(), false)]);
        assert_eq!(crate::games::book_game(&db, "pending")?.0.route(), pending);

        let writer = Writer::start(db, None)?;
        let (stop, _) = tokio::sync::watch::channel(false);
        let (staging, reclaimer) = Staging::start_joinable(&path, writer.clone(), stop.subscribe())?;
        let worker = crate::start_games(&path, &writer, &staging, stop.subscribe())
            .context("could not start the Games worker")?;
        let progress = tokio::time::timeout(Duration::from_secs(8), async {
            let db = Database::read(&path)?;
            loop {
                let (done, failed) = db.query_row(
                    "SELECT count(*) FILTER(WHERE j.status='done' AND g.scanned=1),
                            count(*) FILTER(WHERE j.status='failed')
                         FROM jobs j JOIN job_games g ON g.job_id=j.id WHERE j.parent_id=41",
                    [],
                    |row| Ok((row.get::<_, usize>(0)?, row.get::<_, usize>(1)?)),
                )?;
                ensure!(failed == 0, "retained detector child failed");
                if done == 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            let findings = db.prepare("SELECT game_id,ply FROM missed_captures ORDER BY game_id,ply")?
                .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, usize>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            ensure!(findings == [("pending".into(), 0)], "unexpected preserved work {findings:?}");
            Ok::<_, anyhow::Error>(())
        }).await;
        stop.send_replace(true);
        let worker_result = worker.thread.join().expect("Games worker panicked");
        let reclaimer_result = reclaimer.join().expect("Games reclaimer panicked");
        writer.close();
        worker_result?;
        reclaimer_result?;
        progress.context("retained detector children did not complete")??;
    }
    Ok(())
}

#[test]
fn upload_receipt_migration_preserves_predecessor_jobs_and_inline_payloads() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("retained.sqlite3");
    let db = crate::Database::predecessor(&path, 79)?;
    let dataset = crate::db::dataset(&db)?;
    db.execute_batch("
            INSERT INTO jobs(id,provider,username,operation,status,payload,cursor)
            VALUES (41,'pgn','Learner','upload','running','1. e4 *','19');
            INSERT INTO jobs(id,provider,username,operation,status,upload_file,window_offset)
            VALUES (42,'pgn','Learner','upload','queued','aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',43);
        ")?;
    drop(db);
    let uploads = path.with_extension("uploads");
    std::fs::create_dir(&uploads)?;
    let sidecar = uploads.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let source_bytes = b"[White \"Learner\"]\n[Black \"Other\"]\n\n1. e4 *";
    std::fs::write(&sidecar, source_bytes)?;
    crate::Database::migrate_games(&path)?;
    assert_eq!(std::fs::read(&sidecar)?, source_bytes);

    let mut db = crate::Database::init(&path)?;
    let retained: (String, String, String) = db.query_row(
        "SELECT status,game_payload_id,cursor FROM jobs WHERE id=41", [],
        |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    )?;
    assert_eq!(retained, ("running".into(),"legacy-41".into(),"19".into()));
    let staged: (String, i64) = db.query_row(
        "SELECT game_payload_id,window_offset FROM jobs WHERE id=42", [],
        |row| Ok((row.get(0)?,row.get(1)?)),
    )?;
    assert_eq!(staged, ("legacy-42".into(),43));
    assert_eq!(crate::game_payload_store::read_chunk(&db, "legacy-41", 0)?, b"1. e4 *");
    assert_eq!(crate::game_payload_store::read_chunk(&db, "legacy-42", 0)?, source_bytes);
    let identity = UploadIdentity::new(
        dataset, "aaaaaaaa-0000-4000-8000-000000000006".into(),
        "Learner", "1. c4 *", &|| false,
    )?;
    assert!(identity.receipt(&db)?.is_none());
    crate::game_payload_store::stage_fixture(
        &mut db, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", crate::game_payload_store::Kind::Pgn, b"1. c4 *",
    )?;
    let receipt = accept_upload(&mut db, &identity, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", &Admission::Enabled)?;
    assert!(receipt.id > 42);
    assert_eq!(
        accept_upload(&mut db, &identity, "cccccccccccccccccccccccccccccccc", &Admission::Unavailable)?.id,
        receipt.id,
    );
    let count: i64 = db.query_row("SELECT count(*) FROM jobs", [], |row| row.get(0))?;
    assert_eq!(count, 3);
    Ok(())
}

#[test]
fn archive_cooldown_preserves_checkpoints_and_other_ready_jobs() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut db = Database::init(&directory.path().join("paced.sqlite3"))?;
    db.execute_batch(
        "INSERT INTO jobs(id,provider,username,operation,status,archive_scan_child,tactic_detector,cursor)
             VALUES(1,'archive','','scan','queued',0,NULL,NULL),
                   (2,'archive','','capture_all','queued',1,'capture','saved-detector-checkpoint'),
                   (3,'archive','','compare_all','queued',1,NULL,'saved-compare-checkpoint'),
                   (4,'lichess','player','new','queued',0,NULL,NULL);
             UPDATE jobs SET deferred_intake='detector' WHERE id=2;
             UPDATE jobs SET deferred_intake='feeder' WHERE id=3;",
    )?;
    assert_eq!(claim(&mut db, None, true, false)?.unwrap().id, 4);
    assert!(claim(&mut db, None, true, false)?.is_none());
    assert!(claim(&mut db, None, true, true)?.unwrap().archive_maintenance);
    let job = claim(&mut db, None, true, true)?.unwrap();
    assert_eq!(job.id, 2);
    assert_eq!(
        db.query_row("SELECT cursor FROM jobs WHERE id=?1", [job.id], |row| row.get::<_, String>(0))?,
        "saved-detector-checkpoint"
    );
    let job = claim(&mut db, None, true, true)?.unwrap();
    assert_eq!(job.id, 3);
    assert_eq!(
        db.query_row("SELECT cursor FROM jobs WHERE id=?1", [job.id], |row| row.get::<_, String>(0))?,
        "saved-compare-checkpoint"
    );
    Ok(())
}

#[test]
fn queued_turns_migrate_and_rotate_in_durable_order() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("legacy-ready-order.sqlite3");
    let old = original_games_db(&path)?;
    old.execute_batch(include_str!("opening_policy.sql"))?;
    old.execute_batch(include_str!("game_pipeline.sql"))?;
    old.execute_batch(include_str!("prepared_queue.sql"))?;
    assert_eq!(Database::version(&old)?, 3);
    old.execute_batch(
        "INSERT INTO jobs(provider,username,operation,status) VALUES
             ('archive','','scan','running'), ('archive','','scan','queued'),
             ('archive','','scan','queued')",
    )?;
    drop(old);
    Database::migrate_games(&path)?;
    let mut db = Database::init(&path)?;
    assert_eq!(recover_running(&mut db)?, 1);

    assert_eq!(next(&mut db, None, true)?.unwrap().id, 1);
    let tx = db.transaction()?;
    yield_turn(&tx, 1, Some("checkpoint"), 1)?;
    tx.commit()?;
    assert_eq!(next(&mut db, None, true)?.unwrap().id, 2);
    let failed = FailedTurn {
        job_id: 2,
        message: "fixture".into(),
    };
    assert_eq!(next(&mut db, Some(&failed), true)?.unwrap().id, 3);
    retry(&mut db, 2)?;
    complete(&mut db, 3, "archive", "", None)?;

    let resumed = next(&mut db, None, true)?.unwrap();
    assert_eq!(resumed.id, 1);
    assert_eq!(
        db.query_row("SELECT cursor FROM jobs WHERE id=?1", [resumed.id], |row| {
            row.get::<_, String>(0)
        })?,
        "checkpoint"
    );
    assert_eq!(
        views(&db)?.iter().find(|job| job.id == 1).unwrap().rejected,
        1
    );
    assert_eq!(next(&mut db, None, true)?.unwrap().id, 2);
    Ok(())
}

#[test]
fn mate_maintenance_retry_does_not_compete_for_foreground_admission() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut db = Database::init(&directory.path().join("runner.sqlite3"))?;
    db.execute_batch(
        "INSERT INTO jobs(provider,username,operation,status) VALUES
               ('pgn','one','upload','queued'), ('pgn','two','upload','queued'),
               ('pgn','three','upload','queued'), ('pgn','four','upload','queued'),
               ('archive','','mate_audit','failed'), ('archive','','mate_backfill','failed'),
               ('pgn','five','upload','failed');",
    )?;
    assert!(!user_job_capacity_available(&db)?);
    retry(&mut db, 5)?;
    retry(&mut db, 6)?;
    assert!(retry(&mut db, 7).is_err());
    let status = |id| -> Result<String> {
        Ok(
            db.query_row("SELECT status FROM jobs WHERE id=?1", [id], |row| {
                row.get(0)
            })?,
        )
    };
    assert_eq!(status(5)?, "queued");
    assert_eq!(status(6)?, "queued");
    assert_eq!(status(7)?, "failed");
    Ok(())
}

#[test]
fn admission_work_excludes_children_and_finished_jobs() -> Result<()> {
    use crate::jobs::StartJob;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    };

    let directory = tempfile::tempdir()?;
    let mut db = Database::init(&directory.path().join("admission.sqlite3"))?;
    let scan = || {
        NewJob::Command(StartJob {
            provider: "archive".into(),
            operation: "scan".into(),
        })
    };
    let first = start(&mut db, scan())?;
    let measure = |db: &Connection| -> Result<[usize; 3]> {
        let steps = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&steps);
        db.progress_handler(
            1,
            Some(move || {
                counter.fetch_add(1, Relaxed);
                false
            }),
        );
        check_user_job_capacity(db)?;
        let capacity = steps.swap(0, Relaxed);
        assert_eq!(active_user_job(db, "archive", "scan", "")?, Some(first));
        let hit = steps.swap(0, Relaxed);
        assert_eq!(active_user_job(db, "lichess", "new", "Fixture")?, None);
        let miss = steps.load(Relaxed);
        db.progress_handler(0, None::<fn() -> bool>);
        Ok([capacity, hit, miss])
    };
    let small = measure(&db)?;
    db.execute_batch(
        "WITH RECURSIVE n(i) AS (VALUES(2) UNION ALL SELECT i+1 FROM n WHERE i<100001)
             INSERT INTO jobs(id,parent_id,provider,username,operation,status)
             SELECT i,CASE WHEN i%2=0 THEN i END,'archive','','scan',
                    CASE WHEN i%2=0 THEN 'queued' ELSE 'done' END FROM n;",
    )?;
    let large = measure(&db)?;
    eprintln!("Games admission SQL steps [capacity, hit, miss]: {small:?} -> {large:?}");
    assert!(small.into_iter().chain(large).all(|steps| steps <= 100));
    assert_eq!(start(&mut db, scan())?, first);

    db.execute_batch(
        "INSERT INTO jobs(provider,username,operation,status) VALUES
            ('pgn','Fixture','upload','queued'), ('pgn','Fixture','upload','queued'),
            ('pgn','Fixture','upload','queued'), ('pgn','Fixture','upload','failed');",
    )?;
    let failed = db.last_insert_rowid();
    assert_eq!(
        start(&mut db, scan()).unwrap_err().to_string(),
        "the import queue is full"
    );
    assert_eq!(
        retry(&mut db, failed).unwrap_err().to_string(),
        "the import queue is full"
    );
    complete(&mut db, first, "archive", "", None)?;
    retry(&mut db, failed)?;
    Ok(())
}

#[test]
fn recent_job_remains_visible_alongside_prior_failures() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let db = Database::init(&directory.path().join("views.sqlite3"))?;
    for _ in 0..12 {
        db.execute("INSERT INTO jobs(provider,username,operation,status) VALUES ('pgn','Learner','upload','failed')", [])?;
    }
    db.execute("INSERT INTO jobs(provider,username,operation,status) VALUES ('archive','','scan','queued')", [])?;
    let jobs = views(&db)?;
    assert_eq!(jobs[0].status, "queued");
    assert_eq!(jobs.iter().filter(|job| job.status == "failed").count(), 12);
    Ok(())
}

#[test]
fn registered_accounts_share_sync_and_retry_admission() -> Result<()> {
    for name in ["chesscom", "lichess"] {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("sync.sqlite3"))?;
        save_settings(&mut db, [(name.to_owned(), "player".to_owned())].into())?;
        save_game_sync_settings(&db, GameSyncSettings { enabled: true })?;
        admit_daily_sync(&mut db, chrono::NaiveDate::from_ymd_opt(2026, 11, 29).unwrap())?;
        let jobs = views(&db)?;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].provider, name);
        let id = jobs[0].id;
        assert!(game_payload_store::output_held(&db, id)?);
        db.execute("UPDATE jobs SET status='failed' WHERE id=?1", [id])?;
        assert!(!game_payload_store::output_held(&db, id)?);
        retry(&mut db, id)?;
        assert!(game_payload_store::output_held(&db, id)?);
        assert_eq!(views(&db)?[0].status, "queued");
    }
    Ok(())
}

#[test]
fn daily_sync_uses_the_existing_import_slot_and_survives_restart() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("sync.sqlite3");
    let mut db = Database::init(&path)?;
    let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 29).unwrap();
    let tomorrow = day.succ_opt().unwrap();
    save_settings(
        &mut db,
        [("lichess".to_owned(), "player".to_owned())].into(),
    )?;
    admit_daily_sync(&mut db, day)?;
    assert!(views(&db)?.is_empty());
    let manual = start(
        &mut db,
        NewJob::Command(crate::jobs::StartJob {
            provider: "lichess".to_owned(),
            operation: "new".to_owned(),
        }),
    )?;
    save_game_sync_settings(&db, GameSyncSettings { enabled: true })?;
    admit_daily_sync(&mut db, day)?;
    drop(db);

    let mut db = Database::open(&path)?;
    admit_daily_sync(&mut db, day)?;
    admit_daily_sync(&mut db, tomorrow)?;
    assert_eq!(
        views(&db)?.iter().map(|job| job.id).collect::<Vec<_>>(),
        [manual]
    );

    db.execute("UPDATE jobs SET status='failed' WHERE id=?1", [manual])?;
    admit_daily_sync(&mut db, day)?;
    assert_eq!(views(&db)?.len(), 1);
    admit_daily_sync(&mut db, tomorrow)?;
    let jobs = views(&db)?;
    assert_eq!(jobs.len(), 2);
    assert_eq!(
        (&*jobs[0].provider, &*jobs[0].operation),
        ("lichess", "new")
    );
    assert_eq!((&*jobs[1].status, jobs[1].id), ("failed", manual));
    Ok(())
}

#[test]
fn daily_sync_waits_for_an_incremental_import_with_a_frozen_window() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut db = Database::init(&root.path().join("sync.sqlite3"))?;
    let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 29).unwrap();
    save_settings(
        &mut db,
        [("lichess".to_owned(), "player".to_owned())].into(),
    )?;
    save_game_sync_settings(&db, GameSyncSettings { enabled: true })?;
    let manual = start(
        &mut db,
        NewJob::Command(crate::jobs::StartJob {
            provider: "lichess".to_owned(),
            operation: "new".to_owned(),
        }),
    )?;
    db.execute("UPDATE jobs SET status='running' WHERE id=?1", [manual])?;
    admit_daily_sync(&mut db, day)?;
    assert_eq!(
        db.query_row("SELECT count(*) FROM daily_game_sync", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    db.execute(
        "UPDATE jobs SET status='queued',cursor='{}' WHERE id=?1",
        [manual],
    )?;
    admit_daily_sync(&mut db, day)?;
    assert_eq!(views(&db)?.len(), 1);

    db.execute("UPDATE jobs SET status='done' WHERE id=?1", [manual])?;
    admit_daily_sync(&mut db, day)?;
    let jobs = views(&db)?;
    assert_eq!(jobs.len(), 2);
    assert_eq!((&*jobs[0].operation, &*jobs[0].status), ("new", "queued"));
    Ok(())
}
