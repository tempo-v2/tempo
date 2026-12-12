use super::*;
use tokio::sync::oneshot;

async fn until_ready(mut read: impl AsyncFnMut() -> Result<bool>) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !read().await? {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        anyhow::Ok(())
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn games_archive_and_comparison_progress_during_held_and_failed_book_capture() -> Result<()> {
    assert_book_checkpoint_is_atomic(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn book_worker_checkpoint_rolls_back_again_learning_repeat_and_chain() -> Result<()> {
    assert_book_checkpoint_is_atomic(true).await
}

async fn assert_book_checkpoint_is_atomic(introduced: bool) -> Result<()> {
    use rusqlite::{OptionalExtension, hooks::{AuthAction, AuthContext, Authorization}};

    const RUN: &str = "6be1d298-2fc0-4c64-85cf-6ca1746dd38d";
    let root = tempfile::tempdir()?;
    let database = root.path().join("book-isolation.sqlite3");
    let db = Database::init(&database)?;
    let dataset = db::dataset(&db)?;
    let date = (chrono::Local::now().date_naive() - chrono::Days::new(1)).format("%Y.%m.%d");
    let pgn = |opponent: &str| {
        format!(
            "[White \"Learner\"]\n[Black \"{opponent}\"]\n[Date \"{date}\"]\n[Result \"1-0\"]\n\n1. e4 e5 2. Nf3 Nc6 1-0\n"
        )
    };
    let seed = providers::upload_record(std::io::Cursor::new(pgn("Backfill")), 0, "Learner")?
        .context("Seed PGN is empty")?
        .0
        .context("Seed PGN is invalid")?;
    games::accept_game(&db, &seed)?;
    let writer = writer::Writer::start(db, None)?;
    let staging = uploads::Staging::start(&database)?;
    let app = Arc::new(Runtime::new(
        database.clone(),
        writer.clone(),
        Some(staging.clone()),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(axum::serve(listener, router(root.path(), port, app)).into_future());
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()?;
    let url = |endpoint: &str| format!("http://127.0.0.1:{port}/api/{endpoint}");
    let get = async |endpoint: &str| -> Result<Value> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let response = client.get(url(endpoint)).send().await?;
            if response.status() == StatusCode::SERVICE_UNAVAILABLE && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(30)).await;
            } else {
                return Ok(response.error_for_status()?.json().await?);
            }
        }
    };
    let post = async |endpoint: &str, body: Value| -> Result<Value> {
        Ok(client
            .post(url(endpoint))
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    };
    let opening = post(
        "openings",
        json!({
            "name": "Isolation fixture", "color": "white",
            "route": {"fen": "", "moves": ["e2e4", "e7e5", "f1c4"]},
        }),
    )
    .await?;
    let repertoire = opening["id"].as_str().context("Missing repertoire root")?;
    let target: String = Database::read(&database)?.query_row(
        "SELECT id FROM active_cards WHERE repertoire_id=?1 AND answers=json_array('f1c4')",
        [repertoire], |row| row.get(0),
    )?;
    if introduced {
        let target = target.clone();
        writer.foreground(move |db| {
            let now = chrono::Utc::now().timestamp();
            db.execute("INSERT INTO learning VALUES(?1,3.5,4.5,?2,?3)",
                (&target, now - 86_400, now + 86_400))?;
            Ok(())
        }).await?;
    }
    let memory = || -> Result<_> {
        let db = Database::read(&database)?;
        Ok((db::learning_snapshot(&db, &target)?, crate::opening_learning_store::basis(&db, &target)?))
    };
    let prior_learning = memory()?;
    assert_eq!(prior_learning.1.0, introduced);
    let selected = if introduced { "selected_again" } else { "selected_introduction" };
    let completed = if introduced { "again" } else { "introduction_priority" };
    let command = json!({"dataset":dataset, "run":RUN});
    let status_path = format!("openings/book-backfill?dataset={dataset}");
    let status = post("openings/book-backfill/prepare", command.clone()).await?;
    ensure!(status["state"] == "preparing");

    let (entered, held) = oneshot::channel();
    let (release, hold) = std::sync::mpsc::channel();
    let (failed, mut fault_observed) = oneshot::channel();
    let configure = Box::new(move |db: &Connection| {
        let mut entry = Some(entered);
        let mut fault = Some(failed);
        db.authorizer(Some(move |action: AuthContext<'_>| {
            if matches!(
                action.action,
                AuthAction::Read {
                    table_name: "active_opening_routes",
                    ..
                }
            ) {
                if let Some(entered) = entry.take() {
                    let _ = entered.send(());
                    let _ = hold.recv_timeout(Duration::from_secs(12));
                }
                if let Some(failed) = fault.take() {
                    let _ = failed.send(());
                }
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }));
    });
    let (shutdown, stop) = tokio::sync::watch::channel(false);
    let (games, recovery) =
        start_game_workers(&database, &writer, Some(&staging), stop, Some(configure));
    let games = games.context("Games worker did not start")?.thread;
    let recovery = recovery.context("Book recovery did not start")?;
    let archive_and_compare = async |opponent: &str| -> Result<()> {
        let upload_deadline = Instant::now() + Duration::from_secs(3);
        let request = format!("00000000-0000-4000-8000-{:012x}", rand::random::<u64>() & 0xffffffffffff);
        let job: Value = loop {
            let response = client
                .post(url("games/uploads"))
                .json(&json!({"dataset":dataset,"request":request,"username":"Learner","pgn":pgn(opponent)}))
                .send()
                .await?;
            if response.status() == StatusCode::SERVICE_UNAVAILABLE
                && Instant::now() < upload_deadline
            {
                tokio::time::sleep(Duration::from_millis(30)).await;
            } else {
                break response.error_for_status()?.json().await?;
            }
        };
        until_ready(async || {
            let jobs = get("games/jobs").await?;
            Ok(jobs
                .as_array()
                .context("Missing jobs")?
                .iter()
                .any(|entry| {
                    entry["id"] == job["id"] && entry["status"] == "done" && entry["added"] == 1
                }))
        })
        .await?;
        let archive = get("games").await?;
        let game = archive
            .as_array()
            .context("Missing archive")?
            .iter()
            .find(|entry| entry["black"] == opponent)
            .and_then(|entry| entry["id"].as_str())
            .context("Imported game is missing")?;
        let feedback = format!("games/archive/{game}/feedback/{repertoire}");
        let feedback_status = format!("{feedback}?dataset={dataset}");
        let current = get(&feedback_status).await?;
        post(
            &feedback,
            json!({"dataset":dataset, "revision":current["revision"], "generation":current["generation"]}),
        )
        .await?;
        until_ready(async || {
            let state = get(&feedback_status).await?;
            Ok(state["current"] == true && state["report"].is_object())
        })
        .await
    };

    let isolated = async {
        tokio::time::timeout(Duration::from_secs(4), held).await??;
        archive_and_compare("While capture is held").await?;
        ensure!(get(&status_path).await?["scanned"] == 0);
        ensure!(
            matches!(
                fault_observed.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ),
            "Book preparation resumed before independent Games work completed"
        );
        release.send(())?;
        tokio::time::timeout(Duration::from_secs(4), fault_observed).await??;
        archive_and_compare("After capture failed").await?;
        ensure!(get(&status_path).await?["state"] == "preparing");
        anyhow::Ok(())
    }
    .await;
    shutdown.send_replace(true);
    let _ = release.send(());
    tokio::task::spawn_blocking(move || {
        recovery.join().expect("Book worker panicked");
        games.join().expect("Games worker panicked")
    })
    .await??;
    isolated?;

    let (shutdown, stop) = tokio::sync::watch::channel(false);
    let recovery = book_miss::start(database.clone(), writer.clone(), stop, None)?;
    let prepared = until_ready(async || Ok(get(&status_path).await?["state"] == "ready")).await;
    shutdown.send_replace(true);
    tokio::task::spawn_blocking(move || recovery.join().expect("Book worker panicked")).await?;
    prepared?;
    let status = get(&status_path).await?;
    ensure!(
        status["scanned"] == 1,
        "Resume crossed the frozen archive boundary"
    );
    ensure!(status["counts"]["backfill"][selected] == 1);

    writer
        .submit(false, |db| {
            db.execute_batch(
                "CREATE TEMP TRIGGER interrupt_book_receipt
            BEFORE INSERT ON opening_miss_receipts
            BEGIN SELECT raise(ABORT, 'Interrupted opening miss Apply'); END;",
            )?;
            Ok(())
        })?
        .wait()
        .await?;
    post("openings/book-backfill/apply", command).await?;
    let (shutdown, stop) = tokio::sync::watch::channel(false);
    let recovery = book_miss::start(database.clone(), writer.clone(), stop, None)?;
    let read_exact = || -> Result<Option<String>> {
        let db = Database::read(&database)?;
        Ok(db.query_row(
            "SELECT finalized FROM book_miss_item WHERE run=?1",
            [RUN],
            |row| row.get(0),
        )?)
    };
    let interrupted = until_ready(async || Ok(read_exact()?.is_some())).await;
    shutdown.send_replace(true);
    tokio::task::spawn_blocking(move || recovery.join().expect("Book worker panicked")).await?;
    interrupted?;
    let finalized = read_exact()?.context("Apply lost its finalized request")?;
    let unaccepted = || -> Result<(usize, usize, usize, usize, usize, usize, String)> {
        let db = Database::read(&database)?;
        Ok(db.query_row(
            "SELECT (SELECT count(*) FROM opening_miss_receipts),
                    (SELECT count(*) FROM opening_miss_requests),
                    (SELECT count(*) FROM opening_priority),
                    (SELECT count(*) FROM attempts),
                    (SELECT count(*) FROM queue_pending),
                    (SELECT count(*) FROM book_miss_chain), result
             FROM book_miss_item WHERE run=?1",
            [RUN],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?)),
        )?)
    };
    let before_acceptance = (0, 0, 0, 0, 0, 0, selected.to_owned());
    assert_eq!(unaccepted()?, before_acceptance);
    assert_eq!(memory()?, prior_learning);

    let (at_checkpoint, checkpoint_reached) = oneshot::channel();
    writer.foreground(move |db| {
        // The Again fault fires only after the accepted assessment, exact
        // retry and newly rated Learning state are linked to the receipt and chain.
        let ready = if introduced {
            "NEW.result='again' AND EXISTS (
                SELECT 1 FROM opening_miss_receipts r
                JOIN opening_miss_requests request ON request.original=r.request
                JOIN attempts a ON a.id=r.assessment AND a.assessment_kind='external_opening_miss'
                JOIN opening_priority g ON g.id=r.goal AND g.target=a.card_id
                JOIN learning l ON l.card_id=a.card_id
                JOIN opening_learning_revision v ON v.card=a.card_id
                JOIN queue_pending q ON q.card_id=a.card_id AND q.obligation=a.id
                JOIN book_miss_chain b ON b.run=NEW.run AND b.card=a.card_id
                WHERE b.accepted_version=v.revision AND v.revision=b.original_version+1
                  AND l.last_at=json_extract(r.receipt,'$.rating.after.last_at')
               )"
        } else {
            "NEW.result='introduction_priority' AND EXISTS(SELECT 1 FROM opening_miss_receipts)"
        };
        db.execute_batch(&format!(
            "DROP TRIGGER interrupt_book_receipt;
             CREATE TEMP TABLE book_checkpoint_probe(hit INTEGER);
             CREATE TEMP TRIGGER interrupt_book_checkpoint BEFORE UPDATE OF result ON book_miss_item
             WHEN {ready}
             BEGIN
               INSERT INTO book_checkpoint_probe VALUES(1);
               SELECT raise(ABORT, 'Interrupted Book checkpoint after receipt');
             END;"
        ))?;
        let mut at_checkpoint = Some(at_checkpoint);
        db.update_hook(Some(move |_, _: &str, table: &str, _| {
            if table == "book_checkpoint_probe" && let Some(at_checkpoint) = at_checkpoint.take() {
                let _ = at_checkpoint.send(());
            }
        }));
        Ok(())
    }).await?;
    let (shutdown, stop) = tokio::sync::watch::channel(false);
    let recovery = book_miss::start(database.clone(), writer.clone(), stop, None)?;
    let reached = tokio::time::timeout(Duration::from_secs(4), checkpoint_reached).await;
    shutdown.send_replace(true);
    tokio::task::spawn_blocking(move || recovery.join().expect("Book worker panicked")).await?;
    reached??;
    assert_eq!(unaccepted()?, before_acceptance, "Book checkpoint failure leaked an accepted miss");
    assert_eq!(memory()?, prior_learning, "Book checkpoint failure changed Learning");
    ensure!(read_exact()?.as_deref() == Some(finalized.as_str()));
    writer.foreground(|db| {
        db.update_hook(None::<fn(rusqlite::hooks::Action, &str, &str, i64)>);
        db.execute_batch("DROP TRIGGER interrupt_book_checkpoint; DROP TABLE book_checkpoint_probe;")?;
        Ok(())
    }).await?;

    let (shutdown, stop) = tokio::sync::watch::channel(false);
    let recovery = book_miss::start(database.clone(), writer.clone(), stop, None)?;
    let finished = until_ready(async || Ok(get(&status_path).await?["state"] == "done")).await;
    shutdown.send_replace(true);
    tokio::task::spawn_blocking(move || recovery.join().expect("Book worker panicked")).await?;
    finished?;
    ensure!(read_exact()?.as_deref() == Some(finalized.as_str()));
    let accepted = || -> Result<(String, String, i64, i64, String)> {
        let db = Database::read(&database)?;
        Ok(db.query_row(
            "SELECT r.receipt,i.detail,
                    (SELECT count(*) FROM opening_miss_requests),
                    (SELECT count(*) FROM opening_priority),i.result
             FROM opening_miss_receipts r CROSS JOIN book_miss_item i WHERE i.run=?1",
            [RUN],
            |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?)),
        )?)
    };
    let settled = accepted()?;
    assert_eq!((settled.2, settled.3, settled.4.as_str()), (1, 1, completed));
    let accepted_learning = memory()?;
    let effects = || -> Result<(usize, usize, usize, Option<(i64, i64, i64)>)> {
        let db = Database::read(&database)?;
        let counts: (usize, usize, usize) = db.query_row(
            "SELECT (SELECT count(*) FROM attempts),
                    (SELECT count(*) FROM queue_pending),
                    (SELECT count(*) FROM book_miss_chain)", [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let chain = db.query_row(
            "SELECT q.obligation,b.original_version,b.accepted_version
             FROM queue_pending q JOIN book_miss_chain b ON b.card=q.card_id
             WHERE q.card_id=?1 AND b.run=?2", (&target, RUN),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional()?;
        Ok((counts.0, counts.1, counts.2, chain))
    };
    let accepted_effects = effects()?;
    if introduced {
        let receipt: Value = serde_json::from_str(&settled.0)?;
        assert_eq!(receipt["learning_effect"], "again");
        assert_ne!(accepted_learning.0, prior_learning.0);
        assert_eq!(accepted_learning.1, (true, prior_learning.1.1 + 1));
        let assessment = receipt["assessment_id"].as_i64().context("Missing Again assessment")?;
        assert_eq!(accepted_effects,
            (1, 1, 1, Some((assessment, prior_learning.1.1, accepted_learning.1.1))));
    } else {
        assert_eq!(accepted_effects, (0, 0, 0, None));
        assert_eq!(accepted_learning, prior_learning);
    }
    assert_eq!(Database::read(&database)?.query_row(
        "SELECT count(*) FROM opening_miss_receipts", [], |row| row.get::<_, usize>(0),
    )?, 1);

    // Re-present the exact finalized work as a retained checkpoint. Only
    // the Book checkpoint may be rebuilt from the immutable accepted receipt.
    writer.foreground(move |db| {
        db.execute("UPDATE book_miss_item SET result=?2 WHERE run=?1", (RUN, selected))?;
        db.execute("UPDATE book_miss_run SET phase='applying' WHERE run=?1", [RUN])?;
        Ok(())
    }).await?;
    let (shutdown, stop) = tokio::sync::watch::channel(false);
    let recovery = book_miss::start(database.clone(), writer, stop, None)?;
    let replayed = until_ready(async || Ok(get(&status_path).await?["state"] == "done")).await;
    shutdown.send_replace(true);
    tokio::task::spawn_blocking(move || recovery.join().expect("Book worker panicked")).await?;
    replayed?;
    assert_eq!(accepted()?, settled);
    assert_eq!(memory()?, accepted_learning);
    assert_eq!(effects()?, accepted_effects);
    assert_eq!(Database::read(&database)?.query_row(
        "SELECT count(*) FROM opening_miss_receipts", [], |row| row.get::<_, usize>(0),
    )?, 1);
    ensure!(read_exact()?.as_deref() == Some(finalized.as_str()));
    server.abort();
    Ok(())
}

#[test]
fn games_checkpoints_a_held_provider_after_the_launcher_runtime_stops() -> Result<()> {
    use std::io::Write;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let root = tempfile::tempdir()?;
    let database = root.path().join("games.sqlite3");
    let mut db = Database::init(&database)?;
    let launcher = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let listener = launcher.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let window = format!("http://{}/held", listener.local_addr()?);
    let cursor = json!({"from":0,"through":1000,"next":0,"windows":[window]});
    db.execute("INSERT INTO settings(provider,username) VALUES ('lichess','Learner')", [])?;
    let job = crate::job_store::start(
        &mut db,
        crate::job_store::NewJob::Command(crate::job_store::StartJob {
            provider: "lichess".into(),
            operation: "all".into(),
        }),
        &crate::job_store::Admission::Enabled,
    )?;
    db.execute(
        "UPDATE jobs SET cursor=?2 WHERE id=?1",
        (job, cursor.to_string()),
    )?;
    let writer = writer::Writer::start(db, None)?;
    let staging = uploads::Staging::start(&database)?;
    let (shutdown, stop) = tokio::sync::watch::channel(false);
    let games = {
        let _entered = launcher.enter();
        start_games(&database, &writer, &staging, stop)
    };
    let games = games.context("Games worker did not start")?.thread;
    let request = launcher.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (stream, _) = listener.accept().await?;
            let mut request = BufReader::new(stream);
            let mut line = String::new();
            request.read_line(&mut line).await?;
            ensure!(line.starts_with("GET /held "));
            Ok::<_, anyhow::Error>(request.into_inner().into_std()?)
        })
        .await?
    });
    drop(listener);
    drop(launcher);
    let mut provider = request?;
    provider.set_nonblocking(false)?;
    provider.set_write_timeout(Some(Duration::from_secs(2)))?;
    provider.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;

    let deadline = Instant::now() + Duration::from_secs(5);
    let read = Database::read(&database)?;
    loop {
        let saved: i64 = read.query_row(
            "SELECT json_extract(cursor,'$.next') FROM jobs WHERE id=?1",
            [job],
            |row| row.get(0),
        )?;
        if saved == 1 {
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "Games did not checkpoint its active turn"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    shutdown.send_replace(true);
    while !games.is_finished() {
        ensure!(Instant::now() < deadline, "Games did not stop");
        std::thread::sleep(Duration::from_millis(10));
    }
    games
        .join()
        .expect("Games worker panicked after launcher shutdown")?;
    Ok(())
}

#[test]
fn failed_claimed_games_recovery_commit_fails_the_worker_during_shutdown() -> Result<()> {
    use rusqlite::{ErrorCode, TransactionBehavior::Immediate};

    let root = tempfile::tempdir()?;
    let database = root.path().join("games.sqlite3");
    let db = Database::init(&database)?;
    assert_eq!(
        db.query_row("PRAGMA journal_mode=DELETE", [], |row| row
            .get::<_, String>(0))?,
        "delete"
    );
    db.execute(
        "INSERT INTO jobs(provider,username,operation,status) VALUES('lichess','Learner','all','running')",
        [],
    )?;
    let job = db.last_insert_rowid();
    let mut holder = Database::open(&database)?;
    let hold = holder.transaction()?;
    assert_eq!(
        hold.query_row("SELECT status FROM jobs WHERE id=?1", [job], |row| row
            .get::<_, String>(
            0
        ))?,
        "running"
    );
    let mut probe = Database::open_with_busy_timeout(&database, Duration::ZERO)?;
    let writer = writer::Writer::start(db, None)?;
    let staging = uploads::Staging::start(&database)?;
    let (shutdown, stop) = tokio::sync::watch::channel(false);
    let games = start_games(&database, &writer, &staging, stop)
        .context("Games worker did not start")?
        .thread;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match probe.transaction_with_behavior(Immediate) {
            Ok(transaction) => transaction.rollback()?,
            Err(error) if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) => break,
            Err(error) => return Err(error.into()),
        }
        ensure!(
            Instant::now() < deadline,
            "Games never claimed its recovery transaction"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    shutdown.send_replace(true);
    while !games.is_finished() {
        ensure!(
            Instant::now() < deadline,
            "Games never surfaced the failed commit"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let error = games.join().expect("Games worker panicked").unwrap_err();
    assert!(error.is::<rusqlite::Error>(), "{error:#}");
    assert!(
        error
            .to_string()
            .contains("Games job recovery failed while stopping"),
        "{error:#}"
    );
    hold.rollback()?;
    assert_eq!(
        holder.query_row("SELECT status FROM jobs WHERE id=?1", [job], |row| row
            .get::<_, String>(
            0
        ))?,
        "running"
    );
    Ok(())
}
