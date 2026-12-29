//! Exercise the same Current, Next and Answer capabilities bound by the HTTP handlers.
use super::{Writer, study};
use crate::study::{AnswerAction, AnswerIntentV1, Next};
use anyhow::{Context, Result};
use std::time::{Duration, Instant};
use tokio::time::timeout;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn study_progresses_under_optional_pressure() -> Result<()> {
    let _slot = study::CURRENT_STUDY_TEST.lock().await;
    let root = tempfile::tempdir()?;
    let path = root.path().join("writer.sqlite3");
    let mut db = crate::Database::init(&path)?;
    let dataset = crate::db::dataset(&db)?;
    let now = chrono::Utc::now().timestamp();
    let fen = crate::chess::fen(&crate::chess::position("")?);
    for card in ["a", "b"] {
        db.execute(
            r#"INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
               VALUES(?1,'tactic',?1,'white',?2,?1,'["e2e4"]')"#,
            (card, &fen),
        )?;
        db.execute(
            "INSERT INTO learning VALUES(?1,1,1,?2,?2)",
            (card, now - 86400),
        )?;
    }
    while !crate::queue_store::seed_batch(&mut db)? {}
    crate::daily_store::prepare_test_day(&mut db, now)?;
    let writer = Writer::start(db, None)?;
    let next = study::next(writer.clone());
    let answer_writer = writer.clone();
    let answer_path = path.clone();
    let current = study::current(path.clone());
    let issue = |after| {
        (
            Next {
                after,
                dataset: Some(dataset.clone()),
            },
            None,
            None,
        )
    };
    let first = next.execute(issue(None)).await?.context("first card")?;
    let intent = || AnswerIntentV1 {
        dataset: dataset.clone(),
        attempt: first.attempt,
        action: AnswerAction::Play("e2e4".into()),
    };

    // Hold a *general* turn so both lanes are definitely queued before dispatch.
    let (entered, start) = tokio::sync::oneshot::channel();
    let (release, held) = std::sync::mpsc::channel();
    let gate = writer.submit(false, move |_| {
        let _ = entered.send(());
        held.recv_timeout(Duration::from_secs(2))?;
        Ok(())
    })?;
    start.await?;
    let observer = writer.clone();
    let attempt = first.attempt;
    let optional = tokio::spawn(async move {
        observer
            .optional_transaction(Instant::now() + Duration::from_secs(2), move |tx| {
                Ok(tx.query_row(
                    "SELECT result IS NOT NULL FROM attempts WHERE id=?1",
                    [attempt],
                    |row| row.get::<_, bool>(0),
                )?)
            })
            .await
    });
    let wait = Duration::from_secs(1);
    timeout(wait, async {
        while !writer.queued_optional() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let input = intent();
    let acceptance = tokio::spawn(study::answer(answer_writer, answer_path, input));
    timeout(wait, async {
        while writer.queued_study() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let view: serde_json::Value = serde_json::from_slice(&current.execute(()).await?)?;
    assert_eq!(view["attempt"], attempt);
    release.send(())?;
    gate.wait().await?;
    let receipt: serde_json::Value = serde_json::from_slice(&acceptance.await??)?;
    assert_eq!(receipt["rating"], "Good");
    assert!(optional.await??, "Study must precede older optional work");

    // A long SQL statement in a claimed transaction cannot borrow the full job deadline.
    let (begun, running) = tokio::sync::oneshot::channel();
    let pressure = writer.clone();
    let expensive = tokio::spawn(async move {
        pressure
            .optional_transaction(Instant::now() + Duration::from_secs(30), move |tx| {
                tx.execute(
                    "INSERT INTO priority_gap_stage(generation) VALUES('discard')",
                    [],
                )?;
                let _ = begun.send(Instant::now());
                tx.query_row(
                    "WITH RECURSIVE many(n) AS (VALUES(1) UNION ALL
                SELECT n+1 FROM many WHERE n<100000000) SELECT sum(n) FROM many",
                    [],
                    |r| r.get::<_, i64>(0),
                )?;
                Ok(())
            })
            .await
    });
    let started = running.await?;
    let replay = study::answer(writer.clone(), path.clone(), intent());
    let retried = timeout(wait, replay).await??;
    assert_eq!(receipt, serde_json::from_slice::<serde_json::Value>(&retried)?);
    assert!(expensive.await?.is_err());
    eprintln!(
        "Interrupted optional SQL and delivered Answer replay in {:?}",
        started.elapsed()
    );
    let after = Some(attempt);
    let second = next.execute(issue(after)).await?.context("second card")?;
    assert_ne!(second.attempt, attempt);
    // Drop a delivered Next reply and resend only Next.
    assert_eq!(
        next.execute(issue(after)).await?.unwrap().attempt,
        second.attempt
    );
    let read = crate::Database::read(&path)?;
    assert_eq!(
        read.query_row(
            "SELECT count(*) FROM attempts WHERE result IS NOT NULL",
            [],
            |row| row.get::<_, i64>(0)
        )?,
        1
    );
    assert_eq!(
        read.query_row(
            "SELECT count(*) FROM priority_gap_stage WHERE generation='discard'",
            [],
            |row| row.get::<_, i64>(0)
        )?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn tactic_receipt_limits_encoded_json_in_the_projection() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("writer.sqlite3");
    let db = crate::Database::init(&path)?;
    let dataset = crate::db::dataset(&db)?;
    // A valid, authorized payload fits as raw text but exceeds the limit
    // after JSON escaping. Returning an unencoded value would bypass it.
    let reply = "\n".repeat(crate::optional_read::MAX_JSON / 2);
    let result = super::practice::authorize(
        path.clone(), dataset.clone(), reply, |_, _, _| Ok(()),
    ).await;
    assert!(matches!(result, Err(error) if error.is::<crate::optional_read::Unavailable>()));

    // A failed projection still acknowledges the exact committed step.
    let held = super::practice::deliver(
        path.clone(), dataset.clone(),
        super::practice::Address::Move { play: 17, step: 2 },
        "x".repeat(crate::optional_read::MAX_JSON), |_, _, _| Ok(()),
    ).await?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&held)?,
        serde_json::json!({"accepted":true,"dataset":dataset,"play":17,"step":2,"code":"view_unavailable"})
    );
    let shown = super::practice::authorize(path, dataset, "visible", |_, _, _| Ok(())).await?;
    assert_eq!(shown, br#""visible""#);
    Ok(())
}
