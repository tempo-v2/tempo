use super::*;

fn progress(cohort: i64, sequence: u64, completed: u64) -> Event {
    Event::Progress(Progress {
        operation: Operation::ForkScan,
        cohort,
        version: 1,
        scope: 10,
        sequence,
        completed,
        total: Some(10),
        state: ProgressState::Running,
    })
}

#[test]
fn rollup_uses_committed_absolute_counts_and_wall_clock_throughput() {
    let mut state = State::default();
    state.accept(0, progress(1, 1, 2), false);
    state.accept(0, progress(2, 2, 0), false);
    assert!(state.snapshot(0).progress[0].eta_seconds.is_none());
    state.accept(6, progress(1, 3, 4), false);
    state.accept(6, progress(2, 4, 2), false);
    state.accept(6, progress(2, 4, 9), false);
    state.accept(6, progress(1, 2, 1), false);
    state.accept(6, progress(3, 5, 10), true);
    let snapshot = state.snapshot(6);
    assert_eq!(snapshot.progress.len(), 1);
    let group = &snapshot.progress[0];
    assert_eq!(
        (group.completed, group.total, group.eta_seconds),
        (6, Some(20), Some(21))
    );
    assert_eq!(state.snapshot(100).progress[0].state, "stale");
    assert!(state.snapshot(100).progress[0].eta_seconds.is_none());
}

#[test]
fn silent_running_cohort_suppresses_eta_until_it_reports_again() {
    let mut state = State::default();
    state.accept(1, progress(1, 1, 0), false);
    state.accept(60, progress(2, 2, 0), false);
    state.accept(90, progress(2, 3, 3), false);

    let group = &state.snapshot(91).progress[0];
    assert_eq!(group.state, "running");
    assert!(group.eta_seconds.is_some());

    let group = &state.snapshot(92).progress[0];
    assert_eq!(group.state, "stale");
    assert_eq!(
        (group.completed, group.total, group.cohorts),
        (3, Some(20), 2)
    );
    assert_eq!(group.eta_seconds, None);

    state.accept(93, progress(1, 4, 1), false);
    let group = &state.snapshot(93).progress[0];
    assert_eq!(group.state, "running");
    assert_eq!(
        (group.completed, group.total, group.cohorts),
        (4, Some(20), 2)
    );
    assert!(group.eta_seconds.is_some());
}

#[test]
fn unfinished_cohorts_stay_in_the_rollup_while_other_jobs_run() {
    let mut state = State::default();
    let Event::Progress(mut paused) = progress(1, 1, 4) else {
        unreachable!()
    };
    paused.state = ProgressState::Paused;
    state.accept(0, Event::Progress(paused), false);
    state.accept(5, progress(2, 2, 0), false);
    state.accept(10, progress(2, 3, 3), false);
    let group = &state.snapshot(10).progress[0];
    assert_eq!(
        (
            group.completed,
            group.total,
            group.cohorts,
            group.eta_seconds
        ),
        (7, Some(20), 2, None)
    );
}

#[test]
fn completed_cohorts_cannot_block_new_progress_at_capacity() {
    let mut state = State::default();
    for i in 0..COHORTS as i64 {
        let Event::Progress(mut event) = progress(i, 1, 10) else {
            unreachable!()
        };
        event.state = ProgressState::Done;
        state.accept(0, Event::Progress(event), false);
    }
    state.accept(5, progress(COHORTS as i64, 1, 2), false);
    assert_eq!(state.snapshot(5).progress[0].completed, 2);
    assert_eq!(state.cohorts.len(), COHORTS);
    assert!(!state.snapshot(5).truncated);
}

#[test]
fn concurrent_context_observations_never_lose_an_identity_change() {
    for different in [false, true] {
        let identity = Identity::default();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|workers| {
            workers.spawn(|| {
                barrier.wait();
                identity.observe("first");
            });
            workers.spawn(|| {
                barrier.wait();
                identity.observe(if different { "other" } else { "first" });
            });
        });
        assert!(identity.dataset().is_some());
        assert_eq!(identity.changed.load(Ordering::Acquire), different);
    }
}

#[tokio::test]
async fn mounted_activity_reads_only_its_optional_snapshot() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let database = temp.path().join("test.sqlite3");
    let connection = crate::Database::init(&database)?;
    let dataset = crate::db::dataset(&connection)?;
    connection.execute(
        "CREATE TABLE activity_write_probe (id INTEGER PRIMARY KEY)",
        [],
    )?;
    let mut lock_connection = rusqlite::Connection::open(&database)?;
    let view = Collector::start(&database).unwrap();
    let writer = crate::writer::Writer::start(connection, None)?;
    let runtime = Arc::new(crate::application::Runtime::new(
        database,
        writer.clone(),
        None,
    ));
    let Event::Progress(mut observation) = progress(1, 1, 4) else {
        unreachable!()
    };
    observation.operation = Operation::SkewerScan;
    tempo_activity_wire::emit(Event::EngineBacklog(EngineBacklog { searches: 31, ..EngineBacklog::default() }));
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = server.local_addr()?;
    let app =
        crate::router(temp.path(), address.port(), runtime).layer(Extension(view.view.clone()));
    let worker = tokio::spawn(async move { axum::serve(server, app).await });
    let client = reqwest::Client::new();
    let result = async {
        let valid = format!("http://{address}/api/activity?dataset={dataset}");
        assert_eq!(
            client.get(&valid).send().await?.status(),
            StatusCode::PRECONDITION_REQUIRED
        );
        let context: serde_json::Value = client
            .get(format!("http://{address}/api/context"))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(context["dataset"], dataset);
        let response = client
            .get(format!("http://{address}/api/activity?dataset=other"))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);

        let write = |db: &mut rusqlite::Connection| {
            crate::writer::bounded_transaction(
                db,
                Instant::now() + Duration::from_secs(2),
                |tx| {
                    tx.execute("INSERT INTO activity_write_probe VALUES (1)", [])?;
                    Ok(())
                },
            )
        };
        let lock = lock_connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let error = writer.foreground(write).await.unwrap_err();
        let sqlite = error
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error)
            .expect("the original SQLite lock error must reach the caller");
        assert_eq!(sqlite.code, rusqlite::ErrorCode::DatabaseBusy);
        let count = |db: &rusqlite::Connection| {
            db.query_row("SELECT COUNT(*) FROM activity_write_probe", [], |row| {
                row.get::<_, i64>(0)
            })
        };
        assert_eq!(count(&lock)?, 0);
        lock.rollback()?;
        writer.foreground(write).await?;
        assert_eq!(count(&lock_connection)?, 1);

        let (scan_jobs, scan_games) = writer.foreground(|db| {
            let start = || crate::job_store::NewJob::Command(crate::job_store::StartJob {
                provider: "archive".into(),
                operation: "scan".into(),
            });
            let job = crate::job_store::start(db, start(), &crate::job_store::Admission::Enabled)?;
            assert_eq!(crate::job_store::start(db, start(), &crate::job_store::Admission::Enabled)?, job);
            assert_eq!(crate::job_store::next(db, None, true)?.expect("archive scan").id, job);
            db.execute_batch(
                "CREATE TEMP TRIGGER refuse_scan_checkpoint
                     BEFORE UPDATE OF archive_scan_plan ON main.jobs
                     BEGIN SELECT RAISE(ABORT,'scan checkpoint rejected'); END;",
            )?;
            assert!(crate::game_pipeline::start_scan(db, job, "fixture").is_err());
            db.execute_batch("DROP TRIGGER refuse_scan_checkpoint")?;
            crate::game_pipeline::start_scan(db, job, "fixture")?;
            assert!(crate::game_pipeline::start_scan(db, job, "fixture").is_err());
            let children: u64 = db.query_row(
                "SELECT count(*) FROM jobs WHERE parent_id=?1", [job], |row| row.get(0),
            )?;
            assert!(children > 1);

            let feeder = crate::job_store::next(db, None, true)?.expect("archive feeder");
            assert_eq!(feeder.operation, "compare_all");
            crate::job_store::complete(db, feeder.id, "archive", "", None)?;
            let detector = crate::job_store::next(db, None, true)?.expect("archive detector");
            assert!(detector.operation != "compare_all");
            let tx = db.transaction()?;
            crate::job_store::fail_turn(&tx, &crate::job_store::FailedTurn {
                job_id: detector.id,
                message: "detector interrupted".into(),
            })?;
            tx.commit()?;
            crate::job_store::retry(db, job)?;
            assert!(crate::job_store::retry(db, job).is_err());

            db.execute(
                "INSERT INTO jobs(provider,username,operation,status) VALUES ('pgn','Learner','upload','running')",
                [],
            )?;
            let upload = db.last_insert_rowid();
            let game = |moves| {
                let text = format!(
                    "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Other\"]\n[Result \"1-0\"]\n\n1. {moves} 1-0"
                );
                crate::games::archive_game(crate::chess::parse_pgn(&text, false, 1)?.remove(0)?, "Learner")
            };
            let first = game("e4 e5")?;
            let second = game("d4 d5")?;
            crate::game_pipeline::archive_upload(db, &first, upload, 41)?;
            let (lane, lanes): (i64, u64) = db.query_row(
                "SELECT min(id),count(*) FROM jobs WHERE parent_id=?1",
                [upload],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert!(lanes > 1);
            let tx = db.transaction()?;
            crate::job_store::complete_scan_game(&tx, lane, &first.game.id, false)?;
            crate::job_store::complete_in(&tx, lane, "archive", "", None)?;
            tx.commit()?;

            db.execute("UPDATE jobs SET status='running' WHERE id=?1", [upload])?;
            crate::game_pipeline::archive_upload(db, &second, upload, 85)?;
            let reopened: bool = db.query_row(
                "SELECT status='queued' AND EXISTS(
                         SELECT 1 FROM job_games WHERE job_id=jobs.id AND game_id=?2 AND scanned=0
                     ) FROM jobs WHERE id=?1",
                rusqlite::params![lane, second.game.id],
                |row| row.get(0),
            )?;
            assert!(reopened);
            db.execute("UPDATE jobs SET status='running' WHERE id=?1", [upload])?;
            crate::game_pipeline::archive_upload(db, &second, upload, 85)?;

            // Archive expansion and retry, then fresh import lanes and one reopened lane.
            Ok((children + 2 + lanes + 1, 2 * lanes))
        }).await?;
        // A busy mounted Maia request reports the shared admission site,
        // even when this HTTP route bypasses Spar's convenience entry.
        let held = crate::opening_maia::test_hold().await;
        let admission: serde_json::Value = client
            .post(format!("http://{address}/api/openings/maia"))
            .json(&crate::chess::Route {
                fen: crate::chess::fen(&crate::chess::position("")?),
                moves: vec![],
            })
            .send().await?.error_for_status()?.json().await?;
        drop(held);
        assert_eq!(admission["kind"], "busy");

        // The progress marker follows the committed writer emissions on
        // the same observation stream so a partially drained snapshot
        // cannot be mistaken for an incorrect admission count.
        tempo_activity_wire::emit(Event::Progress(observation));

        let seen = tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                let response = client.get(&valid).send().await?;
                if response.status() == StatusCode::SERVICE_UNAVAILABLE {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    continue;
                }
                assert_eq!(response.status(), StatusCode::OK);
                let body: serde_json::Value = response.json().await?;
                let writer_busy = body["services"].as_array().is_some_and(|items| {
                    items.iter().any(|item| {
                        item["name"] == "Writer outcomes"
                            && item["busy"].as_u64().is_some_and(|busy| busy > 0)
                            && item["last_sqlite_code"] == sqlite.extended_code
                    })
                });
                let enqueued = |operation: &str| body["history"].as_array().into_iter().flatten()
                    .filter_map(|minute| minute["enqueued"][operation].as_u64())
                    .sum::<u64>();
                let reported_scan_jobs = enqueued("scan_job_admission");
                let reported_scan_games = enqueued("scan_game_admission");
                if writer_busy
                    && body["stockfish_backlog"]["searches"] == 31
                    && let Some(item) = body["progress"].as_array().and_then(|items| {
                        items.iter().find(|item| {
                            item["name"] == "Skewer detection" && item["completed"] == 4
                        })
                    })
                {
                    let admission = body["services"].as_array().unwrap().iter()
                        .find(|row| row["name"] == "Opening model admission")
                        .expect("missing Maia admission observation");
                    assert_eq!(admission["category"], "Model Analysis");
                    assert_eq!(admission["file"], "src/opening_maia.rs");
                    assert_eq!(admission["symbol"], "opening_maia::read_before_deadline");
                    assert!(admission["busy"].as_u64().is_some_and(|busy| busy > 0));
                    assert_eq!(reported_scan_jobs, scan_jobs);
                    assert_eq!(reported_scan_games, scan_games);
                    return Ok::<_, anyhow::Error>(item.clone());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await??;
        assert_eq!(seen["name"], "Skewer detection");
        Ok(())
    }
    .await;
    worker.abort();
    writer.close();
    result
}
