use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
    mpsc,
};

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(3)
}

#[tokio::test]
async fn publication_rejects_expired_cancelled_and_stale_work() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("publish.sqlite");
    let db = Database::init(&path)?;
    let reader = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
    let captured = basis(&db)?;
    let day = captured.day.clone();
    let dataset = captured.dataset.clone();
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let writes = Arc::new(AtomicUsize::new(0));
    let observed = writes.clone();
    db.update_hook(Some(move |_, _: &str, table: &str, _| {
        if table == "priority_gap_head" {
            match observed.fetch_add(1, Ordering::SeqCst) {
                // Pause after SQLite changed the head, before commit.
                1 => std::thread::sleep(Duration::from_millis(60)),
                2 => {
                    stop.send_replace(true);
                }
                _ => {}
            }
        }
    }));
    let (writer, thread) = writer::Writer::start_joinable(db, None, shutdown)?;
    let head = || {
        reader.query_row("SELECT generation FROM priority_gap_head", [], |r| {
            r.get::<_, String>(0)
        })
    };
    publish(&writer, deadline(), captured, None, vec![], vec![]).await?;
    let previous = head()?;
    assert!(claim(&writer, day.clone(), deadline()).await?);
    let mut stale = basis(&reader)?;
    stale.archive += 1;
    let rejected = publish(
        &writer,
        deadline(),
        stale,
        Some(day.clone()),
        vec![],
        vec![],
    )
    .await
    .unwrap_err();
    assert!(rejected.is::<catalog::Stale>());
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    for expected in [2, 3] {
        let result = publish(
            &writer,
            deadline(),
            basis(&reader)?,
            Some(day.clone()),
            vec!["{}".to_owned(); 97],
            vec![],
        )
        .await;
        assert!(result.is_err());
        assert_eq!(writes.load(Ordering::SeqCst), expected);
        assert_eq!(head()?, previous);
        assert_eq!(nightly_state(&reader)?.unwrap()["status"], "preparing");
        assert_eq!(
            reader.query_row(
                "SELECT count(*) FROM priority_gap_stage WHERE published=0 AND next_ordinal=97",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            1
        );
        assert_eq!(
            reader.query_row("SELECT count(*) FROM priority_gap_row", [], |r| r
                .get::<_, i64>(0))?,
            97
        );
    }
    writer.close();
    thread.join().unwrap()?;
    let response = list(
        path,
        Page {
            dataset,
            offset: 0,
            generation: Some(previous.clone()),
        },
        |_| Ok(vec![]),
    )
    .await
    .map_err(|e| e.0)?;
    let report: Value =
        serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 8192).await?)?;
    assert_eq!(report["status"], "ready");
    assert_eq!(report["generation"], previous);
    Ok(())
}

#[tokio::test]
async fn nightly_expiry_preserves_recoverable_claim_and_drains_worker() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("nightly.sqlite");
    let db = Database::init(&path)?;
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    db::FIRST_SETUP_STEP.set(Some(Box::new(move || {
        cancel.send_replace(true);
    })));
    assert!(preparation_reader(&path, deadline(), cancelled.clone()).is_err());
    assert!(*cancelled.borrow());
    let captured = basis(&db)?;
    let day = captured.day.clone();
    let dataset = captured.dataset.clone();
    db.execute(
        "INSERT INTO coverage_nightly VALUES(1,?1,'preparing')",
        [&day],
    )?;
    let reader = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, hold) = mpsc::channel();
    let mut entered = Some(entered);
    db.update_hook(Some(move |_, _: &str, table: &str, _| {
        if table == "coverage_nightly"
            && let Some(signal) = entered.take()
        {
            let _ = signal.send(());
            let _ = hold.recv_timeout(Duration::from_secs(3));
        }
    }));
    let (_stop, shutdown) = tokio::sync::watch::channel(false);
    let (writer, thread) = writer::Writer::start_joinable(db, None, shutdown)?;
    assert!(
        run_nightly_until(
            path.clone(),
            writer.clone(),
            dataset.clone(),
            day.clone(),
            Instant::now()
        )
        .await
        .is_err()
    );
    let until = Instant::now() + Duration::from_millis(250);
    let waiter = tokio::spawn(run_nightly_until(
        path,
        writer.clone(),
        dataset,
        day.clone(),
        until,
    ));
    tokio::time::timeout(Duration::from_secs(2), waiting).await??;
    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());
    tokio::time::sleep_until(until.into()).await;
    assert!(PREPARATION.try_acquire().is_err());
    assert!(
        tokio::time::timeout(Duration::from_millis(10), drain())
            .await
            .is_err()
    );
    release.send(())?;
    tokio::time::timeout(Duration::from_secs(2), drain()).await?;
    assert!(nightly_due(&reader, &day)?);
    assert!(claim(&writer, day.clone(), deadline()).await?);
    publish(
        &writer,
        deadline(),
        captured,
        Some(day.clone()),
        vec![],
        vec![],
    )
    .await?;
    assert_eq!(nightly_state(&reader)?.unwrap()["status"], "ready");
    assert!(!nightly_due(&reader, &day)?);
    assert!(!claim(&writer, day, deadline()).await?);
    writer.close();
    thread.join().unwrap()?;
    Ok(())
}

#[tokio::test]
async fn nightly_writer_interruption_retries_before_day_end() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("retry.sqlite");
    let db = Database::init(&path)?;
    let reader = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
    let day = basis(&db)?.day;
    db.execute_batch("CREATE TABLE study_probe(id INTEGER PRIMARY KEY)")?;
    let mut heads = 0;
    db.update_hook(Some(move |_, _: &str, table: &str, _| {
        if table == "priority_gap_head" {
            heads += 1;
            if heads == 2 {
                // Only the first nightly head switch exceeds the writer budget.
                std::thread::sleep(Duration::from_millis(60));
            }
        }
    }));
    let (_stop, shutdown) = tokio::sync::watch::channel(false);
    let (writer, thread) = writer::Writer::start_joinable(db, None, shutdown)?;
    let head = || {
        reader.query_row("SELECT generation FROM priority_gap_head", [], |r| {
            r.get::<_, String>(0)
        })
    };
    publish(&writer, deadline(), basis(&reader)?, None, vec![], vec![]).await?;
    let previous = head()?;
    let until = deadline();
    let interrupted = nightly_turn(&writer, day.clone(), until, async {
        let captured = basis(&reader)?;
        // Keep preparation suspended until an independent Study write commits.
        tokio::time::timeout(
            Duration::from_secs(1),
            writer.study(|db| {
                db.execute("INSERT INTO study_probe VALUES(1)", [])?;
                Ok(())
            }),
        )
        .await??;
        publish(
            &writer,
            until,
            captured,
            Some(day.clone()),
            vec!["{}".into()],
            vec![],
        )
        .await
    })
    .await
    .unwrap_err();
    assert!(interrupted.is::<writer::Unavailable>());
    assert!(Instant::now() < until);
    assert_eq!(head()?, previous);
    assert!(nightly_due(&reader, &day)?);
    assert_eq!(nightly_state(&reader)?.unwrap()["status"], "preparing");
    assert_eq!(
        reader.query_row("SELECT id FROM study_probe", [], |r| r.get::<_, i64>(0))?,
        1
    );
    assert_eq!(
        reader.query_row(
            "SELECT count(*) FROM priority_gap_stage WHERE published=0 AND next_ordinal=1",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        1
    );

    let retry = deadline();
    nightly_turn(
        &writer,
        day.clone(),
        retry,
        publish(
            &writer,
            retry,
            basis(&reader)?,
            Some(day.clone()),
            vec![],
            vec![],
        ),
    )
    .await?;
    assert_ne!(head()?, previous);
    assert_eq!(nightly_state(&reader)?.unwrap()["status"], "ready");
    assert!(!nightly_due(&reader, &day)?);
    assert_eq!(
        reader.query_row("SELECT count(*) FROM priority_gap_row", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    writer.close();
    thread.join().unwrap()?;
    Ok(())
}

#[tokio::test]
async fn nightly_terminal_failure_finishes_the_day() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("terminal.sqlite");
    let db = Database::init(&path)?;
    let reader = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
    let day = basis(&db)?.day;
    let (_stop, shutdown) = tokio::sync::watch::channel(false);
    let (writer, thread) = writer::Writer::start_joinable(db, None, shutdown)?;
    let error = nightly_turn(&writer, day.clone(), deadline(), async {
        Err(db::DatasetMismatch.into())
    })
    .await
    .unwrap_err();
    assert!(error.is::<db::DatasetMismatch>());
    assert_eq!(nightly_state(&reader)?.unwrap()["status"], "unavailable");
    assert!(!nightly_due(&reader, &day)?);
    writer.close();
    thread.join().unwrap()?;
    Ok(())
}

#[tokio::test]
async fn nightly_reader_interruption_retries_before_day_end() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("reader-retry.sqlite");
    let db = Database::init(&path)?;
    let reader = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
    let day = basis(&db)?.day;
    let (_stop, shutdown) = tokio::sync::watch::channel(false);
    let (writer, thread) = writer::Writer::start_joinable(db, None, shutdown)?;
    let until = Instant::now() + WORK_LIMIT;
    let error = nightly_turn(&writer, day.clone(), until, async {
        db::FIRST_SETUP_STEP.set(Some(Box::new(|| {
            std::thread::sleep(Duration::from_millis(2050));
        })));
        preparation_reader(&path, until, writer.stopping())?;
        Ok(())
    })
    .await
    .unwrap_err();
    assert!(error.is::<SetupExpired>());
    assert!(Instant::now() < until);
    assert!(nightly_due(&reader, &day)?);
    assert_eq!(nightly_state(&reader)?.unwrap()["status"], "preparing");

    // Force a real SQLITE_BUSY on a reader without blocking the claim writer.
    let busy = dir.path().join("busy.sqlite");
    let lock = Connection::open(&busy)?;
    lock.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE")?;
    let retry = deadline();
    let error = nightly_turn(&writer, day.clone(), retry, async {
        preparation_reader(&busy, retry, writer.stopping())?;
        Ok(())
    })
    .await
    .unwrap_err();
    lock.execute_batch("ROLLBACK")?;
    assert_eq!(
        error
            .downcast_ref::<rusqlite::Error>()
            .and_then(|e| e.sqlite_error_code()),
        Some(rusqlite::ErrorCode::DatabaseBusy)
    );
    assert!(nightly_due(&reader, &day)?);

    let retry = deadline();
    nightly_turn(&writer, day.clone(), retry, async {
        let captured = basis(&preparation_reader(&path, retry, writer.stopping())?)?;
        publish(&writer, retry, captured, Some(day.clone()), vec![], vec![]).await
    })
    .await?;
    assert_eq!(nightly_state(&reader)?.unwrap()["status"], "ready");
    assert!(!nightly_due(&reader, &day)?);
    writer.close();
    thread.join().unwrap()?;
    Ok(())
}
