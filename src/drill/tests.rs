use super::*;
use super::ingress::*;
use crate::http_result::ApiError;
use axum::extract::FromRef;
use axum::{Router, routing::post};
use drill_signals::Signal;
#[tokio::test]
async fn resume_missing_session_does_not_allocate_a_replacement() -> Result<()> {
    let _drill = HTTP_TEST.lock().await;
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("unused.sqlite3");
    let writer = crate::writer::Writer::start(crate::db::Database::init(&path)?, None)?;
    let service = Service::with_misses(path, Writer::new(writer));
    let router = Router::new().route("/resume", post(resume)).with_state(service.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let response = reqwest::Client::new().post(format!("http://127.0.0.1:{port}/resume"))
        .json(&serde_json::json!({"session_id":"a".repeat(32),"incarnation":"old"})).send().await?;
    assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
    let value: serde_json::Value = response.json().await?;
    assert_eq!(value["code"], "drill_session_expired");
    assert!(service.registry.sessions.lock().unwrap().is_empty());
    server.abort();
    Ok(())
}

#[tokio::test]
async fn position_ingress_does_not_block_recall() -> Result<()> {
    use serde_json::{Value, json};
    use tokio::io::AsyncWriteExt;
    // Production registration must accept only Drill state. Position
    // ranking below also mounts without any registry at all.
    let _: Router<Service> = crate::http_drill::routes();
    fn typed_rejection<T: axum::extract::FromRequest<Service, Rejection = ApiError>>() {}
    typed_rejection::<Command<Resume>>();
    typed_rejection::<Ranking>();
    let _drill = HTTP_TEST.lock().await;
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("rank-admission.sqlite3");
    let db = crate::db::Database::init(&path)?;
    let book = catalog::save_opening(&db, &serde_json::from_value(json!({
        "name":"Recall", "color":"white", "route":{"fen":"", "moves":["e2e4"]}
    }))?, None)?;
    db.execute("INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'", [])?;
    // This registration cannot supply a Drill session registry.
    let service = Service::with_misses(path.clone(), Writer::new(crate::writer::Writer::start(crate::db::Database::open(&path)?, None)?));
    // Each mounted handler must work with only its own opaque operation.
    let router = Router::new()
        .route("/position", post(resolve))
        .with_state(storage::Source::from_ref(&service))
        .merge(Router::new().route("/start", post(start))
            .with_state(storage::Begin::from_ref(&service)))
        .merge(Router::new().route("/move", post(play))
            .with_state(storage::Advance::from_ref(&service)))
        .merge(Router::new().route("/resume", post(resume))
            .with_state(storage::Recover::from_ref(&service)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let client = reqwest::Client::builder().timeout(Duration::from_secs(2)).build()?;
    let send = async |operation: &str, input: &Value| -> Result<Value> {
        let response = client.post(format!("http://{address}/{operation}")).json(input).send().await?;
        ensure!(response.status().is_success(), "{operation} blocked: {}", response.status());
        Ok(response.json().await?)
    };
    let session = send("start", &json!({
        "dataset": crate::db::dataset(&db)?, "session_id":"1".repeat(32),
        "repertoire_ids":[book], "color":"white", "line":book
    })).await?;
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    stream.write_all(format!(
        "POST /position HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{{"
    ).as_bytes()).await?;
    let position = optional_read::Reader::DrillPosition.slot();
    let drill = optional_read::Reader::Drill.slot();
    tokio::time::timeout(Duration::from_secs(1), async {
        while position.available_permits() != 0 && drill.available_permits() != 0 {
            tokio::task::yield_now().await;
        }
    }).await?;
    let cursor = json!({"session_id":session["session_id"],"incarnation":session["incarnation"],
        "revision":session["revision"],"uci":"e2e4"});
    assert_eq!(send("resume", &cursor).await?, session);
    let completed = send("move", &cursor).await?;
    assert_eq!(completed["status"], "complete");
    assert_eq!(completed["had_miss_or_reveal"], false);
    assert_eq!(send("move", &cursor).await?, completed);
    assert_eq!(send("resume", &cursor).await?, completed);
    assert_eq!(position.available_permits(), 0, "position request is still receiving");
    assert_eq!(drill.available_permits(), 1);
    drop(stream);
    server.abort();
    Ok(())
}

#[tokio::test]
async fn blind_positions_fence_live_and_replayed_recall() -> Result<()> {
    use serde_json::{Value, json};
    let _drill = HTTP_TEST.lock().await;
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("blind-recall.sqlite3");
    let mut db = crate::db::Database::init(&path)?;
    let save = |moves: [&str; 3]| -> Result<String> {
        catalog::save_opening(&db, &serde_json::from_value(json!({
            "name":"Recall", "color":"white", "route":{"fen":"", "moves":moves}
        }))?, None)
    };
    let book = save(["e2e4", "e7e5", "g1f3"])?;
    let other = save(["d2d4", "d7d5", "c2c4"])?;
    let terminal = catalog::save_opening(&db, &serde_json::from_value(json!({
        "name":"Terminal", "color":"white", "route":{"fen":"", "moves":["e2e4","e7e5"]}
    }))?, None)?;
    db.execute("INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'", [])?;
    let dataset = crate::db::dataset(&db)?;
    let service = Service::with_misses(path.clone(), Writer::new(crate::writer::Writer::start(crate::db::Database::open(&path)?, None)?));
    let ranking = Router::new()
        .route("/position", post(resolve))
        .with_state(storage::Source::from_ref(&service));
    let router = Router::new()
        .route("/start", post(start))
        .route("/move", post(play))
        .route("/reveal", post(reveal))
        .route("/resume", post(resume))
        .route("/restart", post(restart))
        .route("/stop-cursor", post(stop_cursor))
        .route("/stop", post(stop))
        .with_state(service.clone())
        .merge(ranking);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let client = reqwest::Client::builder().timeout(Duration::from_secs(3)).build()?;
    let send = async |operation: &str, input: &Value| -> Result<(reqwest::StatusCode, Value)> {
        let response = client.post(format!("{origin}/{operation}")).json(input).send().await?;
        Ok((response.status(), response.json().await?))
    };
    let ok = async |operation: &str, input: &Value| -> Result<Value> {
        let (status, value) = send(operation, input).await?;
        ensure!(status.is_success(), "{operation}: {value}");
        Ok(value)
    };
    let ranked = ok("position", &json!({
        "dataset":dataset, "repertoire":book, "color":"white", "mode":"review",
        "revision":catalog::game_review_revision(&db, &book, "white")?, "moves":["e2e4","e7e5"]
    })).await?;
    assert_eq!(ranked["best"]["line"], book);
    let launch = |id: &str, rep: &str, line: Value| json!({
        "dataset":dataset, "session_id":id.repeat(32), "color":"white",
        "repertoire_ids":[rep], "line":line
    });
    let cursor = |view: &Value| json!({
        "session_id":view["session_id"],"incarnation":view["incarnation"],"revision":view["revision"]
    });
    let play_move = |view:&Value, uci:&str| {
        let mut input = cursor(view);
        input["uci"] = json!(uci);
        input
    };
    let selected = launch("1", &book, ranked["best"]["line"].clone());
    let first = ok("start", &selected).await?;
    let advance = play_move(&first, "e2e4");
    let active = ok("move", &advance).await?;
    assert_eq!(active["last_move"], "e7e5");
    let revealed = ok("reveal", &cursor(&active)).await?;
    assert_eq!(revealed["revealed_uci"], "g1f3");
    let ongoing = ok("start", &launch("2", &book, json!(book))).await?;
    let pending = ok("move", &play_move(&ongoing, "e2e4")).await?;
    let general = ok("start", &launch("3", &book, Value::Null)).await?;
    let another = ok("start", &launch("7", &book, json!(book))).await?;
    let blind = ok("move", &play_move(&another, "e2e4")).await?;
    let lost = play_move(&blind, "d2d4");
    // Drop the response body before the browser can process the correction.
    drop(client.post(format!("{origin}/move")).json(&lost).send().await?.error_for_status()?);
    crate::opening_disclosure_tests::issue_blind_position(&mut db, &["e2e4", "e7e5"], "g1f3")?;
    let protected = async |operation: &str, input: &Value| -> Result<()> {
        let (status, value) = send(operation, input).await?;
        assert_eq!((status, value["code"].as_str()),
            (reqwest::StatusCode::CONFLICT, Some("opening_answer_withheld")), "{operation}: {value}");
        assert!(!value.to_string().contains("g1f3"));
        Ok(())
    };
    protected("reveal", &cursor(&pending)).await?;
    protected("move", &play_move(&pending, "d2d4")).await?;
    protected("move", &play_move(&pending, "g1f3")).await?;
    protected("restart", &cursor(&pending)).await?;
    protected("move", &play_move(&ongoing, "e2e4")).await?;
    protected("move", &play_move(&general, "e2e4")).await?;
    // Another tab now protects both saved corrections. Exact retries
    // confirm acceptance without disclosing the answer or regrading.
    for (operation, input) in [("move", lost), ("reveal", cursor(&active))] {
        let (status, receipt) = send(operation, &input).await?;
        assert_eq!((status, receipt["code"].as_str()),
            (reqwest::StatusCode::CONFLICT, Some("drill_miss_accepted")), "{receipt}");
        assert!(!receipt.to_string().contains("g1f3"));
        assert!(receipt.get("revealed_uci").is_none());
    }
    assert_eq!(db.query_row("SELECT count(*) FROM drill_miss_receipt", [],
        |row| row.get::<_, i64>(0))?, 2);
    protected("move", &play_move(&active, "d2d4")).await?;
    protected("resume", &cursor(&revealed)).await?;
    assert_eq!(send("stop", &cursor(&active)).await?.0, reqwest::StatusCode::CONFLICT);
    let mut address = json!({"session_id":revealed["session_id"]});
    assert_eq!(ok("stop-cursor", &address).await?, cursor(&revealed));
    address["incarnation"] = json!("old");
    assert_eq!(send("stop-cursor", &address).await?.0, reqwest::StatusCode::CONFLICT);
    address["incarnation"] = revealed["incarnation"].clone();
    assert_eq!(ok("stop-cursor", &address).await?, cursor(&revealed));
    protected("start", &selected).await?;
    protected("start", &launch("4", &book, json!(book))).await?;
    assert_eq!(ok("start", &launch("5", &other, json!(other))).await?["status"], "playing");
    // A blind answer after e4 e5 blocks the exercises above. An exact
    // route ending there only plays the opponent's final move.
    let choice = ok("position", &json!({
        "dataset":dataset, "repertoire":terminal, "color":"white", "mode":"review",
        "revision":catalog::game_review_revision(&db, &terminal, "white")?, "moves":[]
    })).await?;
    assert_eq!(choice["best"]["line"], terminal);
    let start = ok("start", &launch("6", &terminal, choice["best"]["line"].clone())).await?;
    let move_input = play_move(&start, "e2e4");
    let completed = ok("move", &move_input).await?;
    assert_eq!(completed["status"], "complete");
    assert_eq!(completed["last_move"], "e7e5");
    assert_eq!(completed["legal_moves"], json!([]));
    assert!(completed.get("revealed_uci").is_none());
    assert!(!completed.to_string().contains("g1f3"));
    assert_eq!(ok("move", &move_input).await?, completed);
    assert_eq!(ok("resume", &cursor(&completed)).await?, completed);
    for view in [&pending, &revealed, &general] {
        assert_eq!(ok("stop", &cursor(view)).await?["stopped"], true,
            "withheld operations leave the original revision intact and stoppable");
    }
    server.abort();
    Ok(())
}

#[tokio::test]
async fn selected_line_grades_only_blind_misses_and_recovers_receipts() -> Result<()> {
    use serde_json::{Value, json};
    let _drill = HTTP_TEST.lock().await;
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("selected-line.sqlite3");
    let conn = crate::db::Database::init(&database)?;
    fn save(
        db: &Connection,
        name: &str,
        repertoire: Option<&str>,
        moves: [&str; 7],
    ) -> Result<String> {
        catalog::save_opening(
            db,
            &serde_json::from_value(json!({
                "name":name, "color":"white", "route":{"fen":"", "moves":moves}
            }))?,
            repertoire,
        )
    }
    let book = save(
        &conn,
        "Other line",
        None,
        ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "g8f6", "d2d3"],
    )?;
    let line = save(
        &conn,
        "Giuoco Piano",
        Some(&book),
        ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "f8c5", "c2c3"],
    )?;
    conn.execute(
        "INSERT INTO learning SELECT id,1,1,1,2 FROM active_cards WHERE kind='opening'",
        [],
    )?;
    let dataset = crate::db::dataset(&conn)?;
    let revision = catalog::game_review_revision(&conn, &book, "white")?;
    let writer = crate::writer::Writer::start(conn, None)?;
    let app = Arc::new(crate::Runtime::new(database.clone(), writer.clone(), None));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let origin = format!("http://127.0.0.1:{port}");
    let root = directory.path().to_owned();
    let server =
        tokio::spawn(
            async move { axum::serve(listener, crate::router(&root, port, app)).await },
        );
    let client = reqwest::Client::new();
    let post = |command: &'static str, body: Value| {
        let client = &client;
        let url = format!("{origin}/api/drill/{command}");
        let origin = &origin;
        async move {
            for attempt in 0..10 {
                let reply = client
                    .post(&url)
                    .header(reqwest::header::ORIGIN, origin)
                    .json(&body)
                    .send()
                    .await?;
                if reply.status() != reqwest::StatusCode::SERVICE_UNAVAILABLE || attempt == 9 {
                    return Ok::<_, anyhow::Error>(reply);
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            unreachable!()
        }
    };
    let response = |command, body| async move {
        Ok::<_, anyhow::Error>(
            post(command, body)
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?,
        )
    };
    let play = |view: &Value, uci| {
        response(
            "move",
            json!({
                "session_id":view["session_id"],"incarnation":view["incarnation"],
                "revision":view["revision"],"uci":uci
            }),
        )
    };
    let selection = json!({
        "session_id":"f0000000000000000000000000000000","color":"white",
        "repertoire_ids":[book],"line":line,"dataset":dataset
    });
    let mut unbound = selection.clone();
    unbound.as_object_mut().unwrap().remove("dataset");
    let run = async {
        let ranked = response("position", json!({
            "dataset":dataset, "repertoire":book, "color":"white", "mode":"review",
            "revision":revision,"moves":["e2e4","e7e5","g1f3","b8c6","f1c4","f8c5"]
        })).await?;
        assert_eq!(ranked["kind"], "page");
        assert_eq!(ranked["best"]["line"], line);
        assert_eq!(ranked["best"]["exact"], true);
        assert!(ranked["after"].is_null());
        assert_eq!(post("start", unbound).await?.status(), reqwest::StatusCode::BAD_REQUEST);
        for line in [Value::Null, json!(line)] {
            let mut stale = selection.clone();
            stale["line"] = line;
            stale["dataset"] = json!("other-profile");
            let result = post("start", stale).await?;
            assert_eq!(result.status(), reqwest::StatusCode::CONFLICT);
            assert_eq!(result.json::<Value>().await?["code"], "stale_dataset");
        }
        let mut repertoire = selection.clone();
        repertoire["session_id"] = json!("a0000000000000000000000000000000");
        repertoire.as_object_mut().unwrap().remove("line");
        let scoped = response("start", repertoire.clone()).await?;
        assert_eq!(scoped["status"], "playing");
        assert_eq!(response("start", repertoire).await?, scoped);
        assert_eq!(post("filter", json!({
            "session_id":scoped["session_id"], "incarnation":scoped["incarnation"],
            "revision":scoped["revision"], "repertoire_ids":[]
        })).await?.status(), reqwest::StatusCode::CONFLICT);

        let mut view = response("start", selection.clone()).await?;
        view = play(&view, "e2e4").await?;
        assert_eq!(view["last_move"], "e7e5");
        let mut parallel = selection.clone();
        parallel["session_id"] = json!("4".repeat(32));
        let before = response("start", parallel).await?;
        let before = play(&before, "e2e4").await?;
        let reveal = response("reveal", json!({
            "session_id":before["session_id"],"incarnation":before["incarnation"],"revision":before["revision"]
        })).await?;
        assert_eq!(reveal["revealed_uci"], "g1f3");
        let resume_address = json!({"session_id":reveal["session_id"],"incarnation":reveal["incarnation"]});
        let book_for_save = book.clone();
        writer.foreground(move |db| {
            let tx = db.transaction()?;
            save(&tx, "New sibling", Some(&book_for_save), ["e2e4","c7c5","g1f3","d7d6","d2d4","c5d4","f3d4"])?;
            tx.commit()?;
            Ok(())
        }).await?;
        assert_eq!(response("resume", resume_address.clone()).await?, reveal);
        view = play(&view, "g1f3").await?;
        assert_eq!(view["last_move"], "b8c6");
        assert_eq!(response("start", selection.clone()).await?, view);
        for (ply, expected) in [("f1c4", "f8c5"), ("c2c3", "c2c3")] {
            view = play(&view, ply).await?;
            assert_eq!(view["last_move"], expected);
        }
        assert_eq!(view["status"], "complete");
        let read = crate::db::Database::read(&database)?;
        let changed: i64 = read.query_row(
            "SELECT count(*) FROM learning WHERE last_at<>1 OR due_at<>2",
            [],
            |r| r.get(0),
        )?;
        let attempts: i64 =
            read.query_row("SELECT count(*) FROM attempts", [], |r| r.get(0))?;
        assert_eq!((changed, attempts), (1, 1));
        assert_eq!(read.query_row(
            "SELECT count(*) FROM drill_miss_receipt d
             JOIN opening_route_miss m ON (m.assessment,m.card,m.answer_version)=(d.id,d.card,d.version)
             JOIN opening_next_study_day n ON (n.card,n.version)=(d.card,d.version)
             WHERE m.line=?1 AND m.ply=2 AND m.required_completions BETWEEN 3 AND 15",
            [&line], |r| r.get::<_, i64>(0))?, 1);

        let cursor = |view: &Value| json!({
            "session_id":view["session_id"], "incarnation":view["incarnation"],
            "revision":view["revision"]
        });
        // Re-deliver an interrupted reveal. A different miss on the same
        // physical route must not erase its existing retry.
        assert_eq!(response("reveal",cursor(&before)).await?, reveal);
        let mut wrong_start = selection.clone();
        wrong_start["session_id"] = json!("b".repeat(32));
        let wrong_first = response("start",wrong_start).await?;
        writer.foreground(|db| {
            db.execute_batch("CREATE TEMP TRIGGER deny_drill_receipt BEFORE INSERT ON drill_miss_receipt
                BEGIN SELECT RAISE(ABORT,'receipt failure'); END;")?;
            Ok(())
        }).await?;
        let mut rejected = cursor(&wrong_first);
        rejected["uci"] = json!("d2d4");
        assert!(!post("move",rejected).await?.status().is_success());
        writer.foreground(|db| {
            db.execute_batch("DROP TRIGGER temp.deny_drill_receipt")?;
            Ok(())
        }).await?;
        assert_eq!(response("resume",cursor(&wrong_first)).await?,wrong_first);
        assert_eq!(read.query_row("SELECT count(*) FROM attempts",[], |r| r.get::<_,i64>(0))?,1);
        assert_eq!(read.query_row("SELECT count(*) FROM learning WHERE last_at<>1 OR due_at<>2",[],
            |r| r.get::<_,i64>(0))?,1);
        let wrong = play(&wrong_first,"d2d4").await?;
        assert_eq!(wrong["status"],"wrong");
        assert_eq!(play(&wrong_first,"d2d4").await?, wrong);
        let corrected = play(&wrong,"e2e4").await?;
        assert_eq!(corrected["last_move"],"e7e5");
        assert_eq!(read.query_row("SELECT count(*) FROM drill_miss_receipt",[],
            |r| r.get::<_,i64>(0))?,2);
        assert_eq!(read.query_row("SELECT ply FROM opening_route_miss WHERE line=?1",
            [&line], |r| r.get::<_,i64>(0))?,2);
        assert_eq!(read.query_row("SELECT count(*) FROM opening_next_study_day",[],
            |r| r.get::<_,i64>(0))?,2);
        assert_eq!(response("stop",cursor(&corrected)).await?["stopped"],true);
        let mut retry = cursor(&wrong_first);
        retry["uci"] = json!("d2d4");
        let recovered = post("move",retry.clone()).await?;
        assert_eq!(recovered.status(),reqwest::StatusCode::CONFLICT);
        assert_eq!(recovered.json::<Value>().await?["code"],"drill_miss_accepted");
        retry["uci"] = json!("a2a3");
        assert_eq!(post("move",retry).await?.json::<Value>().await?["code"],"drill_session_expired");
        assert_eq!(read.query_row("SELECT count(*) FROM attempts",[], |r| r.get::<_,i64>(0))?,2);
        let unavailable_line = line.clone();
        let canonical = writer.foreground(move |db| {
            let canonical: String = db.query_row(
                "SELECT canonical_route FROM openings WHERE id=?1",
                [&unavailable_line],
                |row| row.get(0),
            )?;
            crate::opening_catalog::set_test_canonical_route(db, &unavailable_line, None)?;
            Ok(canonical)
        }).await?;
        assert_eq!(response("stop-cursor", resume_address.clone()).await?, cursor(&reveal));
        let refused = post("resume", resume_address).await?;
        assert_eq!(refused.status(), reqwest::StatusCode::CONFLICT);
        let error = refused.json::<Value>().await?;
        assert_eq!(error["code"], "drill_session_expired");
        assert!(!error.to_string().contains("g1f3"));
        assert_eq!(response("stop", cursor(&reveal)).await?["stopped"], true);
        assert_eq!(response("stop", cursor(&reveal)).await?["stopped"], true);
        view = response("restart", cursor(&view)).await?;
        assert_eq!(view["status"], "empty");
        let restored_line = line.clone();
        writer.foreground(move |db| {
            crate::opening_catalog::set_test_canonical_route(db, &restored_line, Some(&canonical))
        }).await?;
        view = response("restart", cursor(&view)).await?;
        view = play(&view, "e2e4").await?;
        // Legacy general starts have no client dataset. They still pin
        // the issuing database and cannot grade after reidentification.
        let legacy = json!({"session_id":"7".repeat(32),"color":"white"});
        let general = response("start",legacy.clone()).await?;
        assert_eq!(general["status"], "playing");
        let bound = json!({"session_id":"8".repeat(32),"color":"white","general":true,"dataset":dataset});
        let selected_general = response("start",bound.clone()).await?;
        let mut filter = cursor(&selected_general);
        filter["repertoire_ids"] = json!([book]);
        let filtered = response("filter",filter).await?;
        assert_eq!(filtered["status"], "playing");
        writer.foreground(|db| {
            db.execute("UPDATE metadata SET dataset='other-profile'", [])?;
            Ok(())
        }).await?;
        for (op, input) in [
            ("reveal", cursor(&general)), ("resume", cursor(&general)), ("start", legacy),
            ("start", bound), ("reveal", cursor(&filtered)),
            ("reveal", cursor(&before)), // stopped selected session with copied receipt
        ] {
            let result = post(op,input).await?;
            assert_eq!(result.status(),reqwest::StatusCode::CONFLICT, "{op}");
            assert_eq!(result.json::<Value>().await?["code"],"stale_dataset", "{op}");
        }
        assert_eq!(read.query_row("SELECT count(*) FROM attempts",[], |r| r.get::<_,i64>(0))?,2);
        let move_result = post("move", json!({
            "session_id":view["session_id"], "incarnation":view["incarnation"],
            "revision":view["revision"], "uci":"g1f3"
        })).await?;
        assert_eq!(move_result.status(), reqwest::StatusCode::CONFLICT);
        assert_eq!(move_result.json::<Value>().await?["code"], "stale_dataset");
        assert_eq!(post("start", selection.clone()).await?.status(), reqwest::StatusCode::CONFLICT);

        let restore_dataset = dataset.clone();
        let current_position = chess::position_id(&chess::position(view["fen"].as_str().unwrap())?);
        writer.foreground(move |db| {
            let tx = db.transaction()?;
            tx.execute("UPDATE metadata SET dataset=?1", [&restore_dataset])?;
            let card = tx.query_row(
                "SELECT id FROM active_opening_position WHERE (repertoire_id,color,position_id)=(?1,'white',?2)",
                (&book, current_position),
                |row| row.get::<_, String>(0),
            )?;
            // Withdraw the issued reply while the exact path and its prefix remain published.
            crate::opening_catalog::retire_reply(&tx, &card)?;
            tx.commit()?;
            Ok(())
        }).await?;
        view = play(&view, "d2d4").await?;
        assert_eq!(read.query_row("SELECT count(*) FROM drill_miss_receipt",[],
            |r| r.get::<_,i64>(0))?,2);
        assert_eq!(view["status"], "reset");
        assert_eq!(view["playback"]["moves"], json!([]));

        writer.foreground(move |db| crate::opening_catalog::archive_line(db, &line)).await?;
        view = play(&view, "e2e4").await?;
        assert_eq!(view["status"], "empty");
        assert!(view["legal_moves"].as_array().unwrap().is_empty());

        Ok::<_, anyhow::Error>(())
    }
    .await;
    server.abort();
    writer.close();
    run
}

#[tokio::test]
async fn color_drill_rotates_and_replays_filters_at_the_introduction_boundary() -> Result<()> {
    use serde_json::{Value, json};
    let _drill = HTTP_TEST.lock().await;
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("filtered.sqlite3");
    let db = crate::db::Database::init(&path)?;
    let save = |name: &str, color, moves: &[&str]| {
        let input = serde_json::from_value(json!({
            "name":name, "color":color, "route":{"fen":"","moves":moves}
        }))?;
        catalog::save_opening(&db, &input, None)
    };
    let italian = save("Italian", "white", &["e2e4", "e7e5", "g1f3"])?;
    let gambit = save("King's Gambit", "white", &["e2e4", "e7e5", "f2f4"])?;
    let london = save("London", "white", &["d2d4", "d7d5", "c1f4"])?;
    let black = save("Black", "black", &["e2e4", "c7c5"])?;
    let locked = save("Locked", "white", &["c2c4"])?;
    // Italian's Nf3 exists in the authored catalog but has never been introduced.
    db.execute(
        "INSERT INTO learning SELECT id,1,1,1,2 FROM cards
             WHERE kind='opening' AND repertoire_id<>?1 AND answers<>'[\"g1f3\"]'",
        [&locked],
    )?;
    let before = db.changes();
    let writer = crate::writer::Writer::start(db, None)?;
    let app = Arc::new(crate::Runtime::new(path.clone(), writer.clone(), None));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let root = directory.path().to_owned();
    let server =
        tokio::spawn(
            async move { axum::serve(listener, crate::router(&root, port, app)).await },
        );
    let result = async {
        let url = format!("http://127.0.0.1:{port}/api");
        let client = reqwest::Client::new();
        let post = |action, body: Value| {
            let request_url = format!("{url}/drill/{action}");
            let client = &client;
            async move {
                for attempt in 0..10 {
                    let reply = client.post(&request_url).json(&body).send().await?;
                    if reply.status() != reqwest::StatusCode::SERVICE_UNAVAILABLE || attempt == 9 {
                        return Ok::<_, reqwest::Error>(reply);
                    }
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
                unreachable!()
            }
        };
        let cursor = |view: &Value| json!({
            "session_id":view["session_id"], "incarnation":view["incarnation"], "revision":view["revision"]
        });
        let body_with = |view: &Value, key: &str, value| {
            let mut body = cursor(view);
            body[key] = value;
            body
        };
        let wait = |mut view: Value| {
            let post = &post;
            let cursor = &cursor;
            async move {
                for _ in 0..8 {
                    if view["status"] != "preparing" {
                        return Ok::<_, anyhow::Error>(view);
                    }
                    view = post("continue", cursor(&view)).await?.error_for_status()?.json().await?;
                }
                anyhow::bail!("Drill preparation did not finish")
            }
        };
        let choices: Value = client.get(format!("{url}/openings/repertoires?learner_color=black"))
            .send().await?.error_for_status()?.json().await?;
        assert_eq!(choices.as_array().unwrap().len(), 1);
        assert_eq!(choices[0]["id"], black);

        let black_view: Value = post("start", json!({
            "session_id":"10000000000000000000000000000000","color":"black"
        })).await?.error_for_status()?.json().await?;
        assert_eq!(black_view["last_move"], "e2e4");

        let start: Value = post("start", json!({
            "session_id":"20000000000000000000000000000000","color":"white"
        })).await?.error_for_status()?.json().await?;
        let mut view = wait(start).await?;
        let mut sampled = Vec::new();
        for _ in 0..4 {
            let hint: Value = post("reveal", cursor(&view)).await?.error_for_status()?.json().await?;
            let first = hint["revealed_uci"].clone();
            let played: Value = post("move", body_with(&hint, "uci", first.clone()))
                .await?.error_for_status()?.json().await?;
            let (last, complete) = if played["status"] == "complete" {
                assert_eq!(played["playback"]["moves"], json!(["e2e4"]));
                (first, played)
            } else {
                let hint: Value = post("reveal", cursor(&played)).await?.error_for_status()?.json().await?;
                let answer = hint["revealed_uci"].clone();
                let complete = post("move", body_with(&hint, "uci", answer.clone()))
                    .await?.error_for_status()?.json().await?;
                (answer, complete)
            };
            assert_eq!(complete["status"], "complete");
            assert_eq!(complete["had_miss_or_reveal"], true);
            sampled.push(last);
            view = wait(post("restart", cursor(&complete)).await?.error_for_status()?.json().await?).await?;
            assert_eq!(view["had_miss_or_reveal"], false);
        }
        assert_eq!(sampled[0], sampled[3]);
        assert_eq!(sampled[..3].iter().filter_map(Value::as_str).collect::<std::collections::BTreeSet<_>>(),
            ["e2e4", "f2f4", "c1f4"].into_iter().collect());

        let filter = body_with(&view, "repertoire_ids", json!([gambit, italian, gambit]));
        let changed: Value = post("filter", filter.clone()).await?.error_for_status()?.json().await?;
        assert_eq!(changed["incarnation"], view["incarnation"]);
        assert_eq!(changed["revision"].as_u64(), view["revision"].as_u64().map(|r| r + 1));
        let replay: Value = post("filter", filter).await?.error_for_status()?.json().await?;
        assert_eq!(replay, changed);
        for (op, stale) in [("stop", cursor(&view)), ("move", body_with(&view, "uci", json!("e2e4")))] {
            assert_eq!(post(op, stale).await?.status(), reqwest::StatusCode::CONFLICT);
        }
        let mut view = wait(changed).await?;
        for _ in 0..2 {
            let played: Value = post("move", body_with(&view, "uci", json!("e2e4")))
                .await?.error_for_status()?.json().await?;
            let complete = if played["status"] == "complete" {
                played
            } else {
                post("move", body_with(&played, "uci", json!("f2f4")))
                    .await?.error_for_status()?.json().await?
            };
            assert_eq!(complete["status"], "complete");
            view = wait(post("restart", cursor(&complete)).await?.error_for_status()?.json().await?).await?;
        }
        let empty = wait(post("filter", body_with(&view, "repertoire_ids", json!([locked])))
            .await?.error_for_status()?.json().await?).await?;
        assert_eq!(empty["status"], "empty");
        let view = wait(post("filter", body_with(&empty, "repertoire_ids", json!([london])))
            .await?.error_for_status()?.json().await?).await?;
        let hint: Value = post("reveal", cursor(&view)).await?.error_for_status()?.json().await?;
        assert_eq!(hint["revealed_uci"], "d2d4");
        let recovered = wait(post("start", json!({
            "session_id":"30000000000000000000000000000000","color":"white",
            "repertoire_ids":[london]
        })).await?.error_for_status()?.json().await?).await?;
        let hint: Value = post("reveal", cursor(&recovered)).await?.error_for_status()?.json().await?;
        assert_eq!(hint["revealed_uci"], "d2d4");
        let current = crate::db::Database::read(&path)?
            .query_row("SELECT count(*) FROM learning", [], |row| row.get::<_, u64>(0))?;
        assert_eq!(current, before);
        Ok::<_, anyhow::Error>(())
    }.await;
    server.abort();
    result
}

#[test]
fn replay_preserves_branch_and_consumes_zero_learning_or_queue_work() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("drill.sqlite3");
    let writer = crate::db::Database::init(&path)?;
    let line = |reply: &str| {
        serde_json::from_value::<crate::catalog::OpeningInput>(serde_json::json!({
            "name":"Drill fixture","color":"white","route":{"fen":"","moves":["e2e4",reply,"g1f3"]}
        }))
    };
    let repertoire = crate::catalog::save_opening(&writer, &line("e7e5")?, None)?;
    crate::catalog::save_opening(&writer, &line("c7c5")?, Some(&repertoire))?;
    let db = crate::db::Database::read(&path)?;
    db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Read {
            table_name: "opening_catalog_head",
            column_name: "repertoire" | "color" | "generation",
        }
        | AuthAction::Read {
            table_name: "repertoire_choices",
            column_name: "repertoire_id" | "color",
        }
        | AuthAction::Read {
            table_name: "opening_catalog_line",
            column_name:
                "repertoire" | "color" | "generation" | "line" | "drill_root" | "drill_path",
        }
        | AuthAction::Read {
            table_name: "opening_catalog_reply",
            column_name:
                "repertoire" | "color" | "generation" | "card" | "position" | "quarantined",
        }
        | AuthAction::Read {
            table_name: "active_opening_position",
            column_name:
                "repertoire_id" | "color" | "position_id" | "id" | "answer_version" | "answers",
        }
        | AuthAction::Read {
            table_name: "cards",
            column_name: "id" | "answer_version" | "answers",
        }
        | AuthAction::Read {
            table_name:
                "opening_introduction_order"
                | "opening_introduction_resets"
                | "opening_line_revision"
                | "coverage_revision"
                | "drill_game_misses",
            ..
        } => Authorization::Allow,
        AuthAction::Select | AuthAction::Function { .. } => Authorization::Allow,
        _ => Authorization::Deny,
    }));
    let read = Read {
        draw: rand::random,
        db: &db,
    };
    let src = Start {
        session_id: "test".into(),
        scope: Scope::new(vec![])?,
        line: None,
        filterable: true,
        color: "white".into(),
    };
    let mut s = Session::new(&read, src, crate::db::dataset(&writer)?)?;
    assert_eq!(s.view.status, "empty");
    writer.execute(
        "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
        [],
    )?;
    s.execute(&read, 0, Action::Restart)?;
    assert_eq!(s.view.status, "playing");
    s.execute(&read, 1, Action::Move("d2d4".into()))?;
    assert_eq!(s.view.status, "wrong");
    assert!(s.view.had_miss_or_reveal);
    assert!(s.view.playback.is_none());
    s.execute(&read, 2, Action::Reveal)?;
    assert_eq!(s.view.revealed_uci.as_deref(), Some("e2e4"));
    assert!(s.view.playback.is_none());
    let play = Action::Move("e2e4".into());
    let mut late = s.clone();
    late.execute(&read, 3, play.clone())?;
    let mut issued = Some(s.clone());
    assert!(publish(&mut issued, late, &[], &|| true).is_err());
    assert_eq!(issued.unwrap().view.revision, 3);
    s.execute(&read, 3, play.clone())?;
    let first = serde_json::to_value(&s.view)?;
    assert!(matches!(s.view.last_move.as_deref(), Some("e7e5" | "c7c5")));
    let playback = s.view.playback.as_ref().expect("accepted plies");
    assert!(!playback.reset);
    assert_eq!(playback.before, chess::fen(&Chess::default()));
    assert_eq!(
        playback.moves,
        ["e2e4", s.view.last_move.as_deref().unwrap()]
    );
    let mut board = chess::position(&playback.before)?;
    for uci in &playback.moves {
        let movement = chess::parse_move(&board, uci)?;
        board.play_unchecked(movement);
    }
    assert_eq!(chess::fen(&board), s.view.fen);
    s.execute(&read, 3, play)?;
    assert_eq!(serde_json::to_value(&s.view)?, first);
    assert!(s.execute(&read, 3, Action::Restart).is_err());
    s.execute(&read, 4, Action::Move("g1f3".into()))?;
    assert_eq!(s.view.status, "complete");
    assert!(s.view.had_miss_or_reveal);
    assert!(s.view.revealed_uci.is_none());
    let restart = || {
        Session::new(
            &read,
            Start {
                session_id: "canonical".into(),
                scope: Scope::new(vec![repertoire.clone()])?,
                color: "white".into(),
                line: None,
                filterable: true,
            },
            crate::db::dataset(&writer)?,
        )
    };
    crate::opening_catalog::set_test_canonical_route(&writer, &repertoire, None)?;
    let mut available = restart()?;
    let prefix = ["e2e4".to_owned()];
    let moves = route::moves(&db, &repertoire, available.root.as_ref().unwrap(), &prefix)?;
    assert_eq!(
        moves
            .iter()
            .map(|movement| movement.uci.as_str())
            .collect::<Vec<_>>(),
        ["c7c5"]
    );
    available.execute(&read, 0, Action::Move("e2e4".into()))?;
    assert_eq!(available.view.last_move.as_deref(), Some("c7c5"));

    // More unavailable starts than one discovery page. Having the later
    // prefix check reject each start cannot mask an unfiltered root scan.
    for opening in ["a3", "b3", "c3", "d3", "h3"] {
        let setup = chess::parse_gap_pgn(&format!("1. {opening} e5 *"))?.main;
        crate::catalog::save_opening(
            &writer,
            &crate::catalog::OpeningInput {
                name: opening.into(),
                route: chess::Route {
                    fen: chess::fen(&chess::board_at(&setup, 2)?),
                    moves: vec!["g1f3".into()],
                },
                start_at: 0,
                color: "white".into(),
            },
            Some(&repertoire),
        )?;
    }
    writer.execute(
        "UPDATE openings SET canonical_route=NULL WHERE repertoire_id=?1",
        [&repertoire],
    )?;
    writer.execute(
        "UPDATE opening_catalog_line SET drill_root=NULL,drill_path=NULL WHERE repertoire=?1",
        [&repertoire],
    )?;
    assert!(matches!(
        route::root_page(&db, &repertoire, "white", None)?,
        route::RootPage::Done(None)
    ));
    assert_eq!(restart()?.view.status, "empty");

    writer.execute("DELETE FROM learning", [])?;
    s.execute(&read, 5, Action::Restart)?;
    assert_eq!(s.view.status, "empty");
    Ok(())
}

#[test]
fn indexed_opening_readers_skip_retained_unavailable_paths() -> Result<()> {
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let observe = |unavailable: i64| -> Result<usize> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("indexed-opening-membership.sqlite3");
        let mut writer = crate::db::Database::predecessor(&path, 76)?;
        let repertoire = crate::catalog::save_opening(
            &writer,
            &serde_json::from_value(json!({
                "name":"Healthy sibling", "color":"white",
                "route":{"fen":"","moves":["e2e4","e7e5","g1f3"]}
            }))?,
            None,
        )?;
        writer.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM active_cards WHERE kind='opening'",
            [],
        )?;
        let canonical = writer.query_row(
            "SELECT canonical_route FROM openings WHERE id=?1",
            [&repertoire],
            |row| row.get::<_, String>(0),
        )?;
        let healthy_root = chess::fen(&Chess::default());
        let oversized = format!("{canonical}{}", " ".repeat(32 * 1024));
        let tx = writer.transaction()?;
        for ix in 0..unavailable {
            let id = format!("unavailable-{ix:04}");
            tx.execute(
                "INSERT INTO openings(id,repertoire_id,name,color,route,start_at,canonical_route,archived)
                     VALUES (?1,?2,'Unavailable','white',?3,0,?4,1)",
                (&id, &repertoire, &canonical, (ix % 2 == 0).then_some(oversized.as_str())),
            )?;
            let stored_root = if ix % 2 == 0 {
                healthy_root.clone()
            } else {
                format!("!unavailable-{ix:04}")
            };
            tx.execute(
                "INSERT INTO opening_catalog_line
                     VALUES (?1,'white',0,?2,?3,json_array('e2e4','c7c5'))",
                (&repertoire, &id, stored_root),
            )?;
        }
        tx.commit()?;
        let revision = crate::catalog::game_review_revision(&writer, &repertoire, "white")?;
        drop(writer);
        crate::db::Database::migrate_games(&path)?;
        let db = crate::db::Database::read(&path)?;
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM opening_catalog_line
                     WHERE repertoire=?1 AND drill_root IS NULL AND drill_path IS NULL",
                [&repertoire],
                |row| row.get::<_, i64>(0),
            )?,
            unavailable,
        );
        assert_eq!(
            crate::catalog::game_review_revision(&db, &repertoire, "white")?,
            revision + 1
        );
        let steps = Arc::new(AtomicUsize::new(0));
        let meter = steps.clone();
        db.progress_handler(
            1,
            Some(move || {
                meter.fetch_add(1, Ordering::Relaxed);
                false
            }),
        );
        let route::RootPage::Done(Some(root)) =
            route::root_page(&db, &repertoire, "white", None)?
        else {
            anyhow::bail!("missing the healthy indexed Drill root");
        };
        assert_eq!(root.fen, healthy_root);
        let moves = route::moves(&db, &repertoire, &root, &["e2e4".into()])?;
        assert_eq!(
            moves
                .iter()
                .map(|movement| movement.uci.as_str())
                .collect::<Vec<_>>(),
            ["e7e5"]
        );
        assert!(crate::catalog::published_scope_is_incomplete(
            &db,
            &repertoire,
            "white"
        )?);
        assert!(crate::catalog::published_authorizes_prefix(
            &db,
            &repertoire,
            "white",
            &healthy_root,
            &["e2e4".into()],
        )?);
        assert!(!crate::catalog::published_authorizes_prefix(
            &db,
            &repertoire,
            "white",
            &healthy_root,
            &["e2e4".into(), "c7c5".into()],
        )?);
        let dataset = crate::db::dataset(&db)?;
        let browse: Value = serde_json::to_value(crate::opening_browser::read(
            &db,
            serde_json::from_value(json!({
                "dataset":dataset,"book":{"id":repertoire,"color":"white"},"moves":["e2e4"]
            }))?,
            &[],
            &|| false,
        )?)?;
        assert_eq!(browse["books"][0]["next"], json!(["e7e5"]));
        assert!(browse["books"][0].get("lines").is_none());
        Ok(steps.load(Ordering::Relaxed))
    };

    let small = observe(2)?;
    let grown = observe(1_000)?;
    assert!(
        grown <= small + 512,
        "unavailable paths increased indexed consumer work from {small} to {grown} VM steps"
    );
    Ok(())
}

#[test]
fn increasing_archived_misses_changes_the_reply_in_a_live_repetition() -> Result<()> {
    use crate::{catalog, games::miss_counts, scanner::AuthoredReply};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("fork.sqlite3");
    let writer = crate::db::Database::init(&path)?;
    let line = |reply| {
        serde_json::from_value(serde_json::json!({
            "name":"Fork", "color":"white", "route":{"fen":"","moves":["e2e4",reply,"g1f3"]}
        }))
    };
    let rep = catalog::save_opening(&writer, &line("c7c5")?, None)?;
    catalog::save_opening(&writer, &line("e7e5")?, Some(&rep))?;
    writer.execute(
        "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
        [],
    )?;
    let db = crate::db::Database::read(&path)?;
    let repetitions = || -> Result<Vec<String>> {
        // These quantiles cover the entire normalized Maia range. With either optional
        // model outcome at least one identical draw must switch toward the new misses.
        let draws: [fn() -> f64; 3] = [|| 0.25, || 0.50, || 0.75];
        draws
            .into_iter()
            .map(|draw| {
                let read = Read { db: &db, draw };
                let start = Start {
                    color: "white".into(),
                    scope: Scope::new(vec![rep.clone()])?,
                    line: None,
                    filterable: true,
                    session_id: "test".into(),
                };
                let mut session = Session::new(&read, start, crate::db::dataset(&db)?)?;
                session.execute(&read, 0, Action::Move("e2e4".into()))?;
                Ok(session.view.last_move.expect("opponent response"))
            })
            .collect()
    };
    let misses = |reply: &str, count: i64| -> Result<()> {
        let root = chess::fen(&Chess::default());
        let moves = ["e2e4", reply];
        let mut board = Chess::default();
        for m in moves {
            let parsed = chess::parse_move(&board, m)?;
            board.play_unchecked(parsed);
        }
        let AuthoredReply::Expected { version, .. } =
            catalog::comparison_reply_at(&writer, &chess::position_id(&board), &rep, "white")?
        else {
            anyhow::bail!("missing prepared answer")
        };
        let prefix = miss_counts::prefix_key(&root, moves).finalize();
        writer.execute(
            "INSERT INTO drill_game_misses VALUES(?1,?2,?3,?4)",
            rusqlite::params![rep, prefix.as_bytes(), version, count],
        )?;
        Ok(())
    };
    misses("c7c5", 20)?;
    let before = repetitions()?;
    misses("e7e5", 400)?;
    let after = repetitions()?;
    assert!(
        before
            .iter()
            .zip(after.iter())
            .any(|(a, b)| a == "c7c5" && b == "e7e5"),
        "{before:?} -> {after:?}"
    );
    assert!(
        !before
            .iter()
            .zip(after.iter())
            .any(|(a, b)| a == "e7e5" && b == "c7c5")
    );
    Ok(())
}

#[test]
fn lost_final_page_followed_by_reset_recovers_at_the_new_frontier() -> Result<()> {
    use crate::{catalog, db::Database};
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("pages");
    let db = Database::init(&path)?;
    let mut rep = None;
    for clock in 1..=4 {
        let input = serde_json::from_value(serde_json::json!({
            "name":format!("Start {clock}"), "color":"white",
            "route":{"fen":format!("7k/8/8/8/8/8/P7/4K3 w - - 0 {clock}"),"moves":["a2a3"]}
        }))?;
        let id = catalog::save_opening(&db, &input, rep.as_deref())?;
        rep.get_or_insert(id);
    }
    let repertoire = rep.unwrap();
    db.execute("INSERT INTO learning SELECT id,1,1,1,2 FROM cards", [])?;
    let read = Read {
        db: &db,
        draw: || 0.5,
    };
    let start = Start {
        scope: Scope::new(vec![repertoire.clone()])?,
        line: None,
        filterable: true,
        color: "white".into(),
        session_id: "test".into(),
    };
    let mut session = Session::new(&read, start, crate::db::dataset(&db)?)?;
    assert_eq!(session.view.status, "preparing");
    session.execute(&read, 0, Action::Continue)?;
    assert_eq!(session.view.status, "playing");
    db.execute("DELETE FROM learning", [])?;
    session.execute(&read, 0, Action::Continue)?;
    assert_eq!(session.view.status, "preparing");
    session.execute(&read, session.view.revision, Action::Continue)?;
    assert_eq!(session.view.status, "empty");
    Ok(())
}

#[test]
fn failed_start_reservations_do_not_consume_capacity() -> Result<()> {
    let service = Registry { database: PathBuf::new(), sessions: Default::default() };
    for id in 0..SESSION_LIMIT * 2 {
        drop(service.slot(&format!("{id:032x}"), true)?);
    }
    let pending: Vec<_> = (0..SESSION_LIMIT)
        .map(|id| service.slot(&format!("{id:032x}"), true))
        .collect::<Result<_>>()?;
    assert!(
        service
            .slot(&format!("{:032x}", SESSION_LIMIT), true)
            .is_err()
    );
    drop(pending);
    assert!(
        service
            .slot(&format!("{:032x}", SESSION_LIMIT), true)
            .is_ok()
    );
    Ok(())
}
#[test]
fn branch_draw_uses_only_complete_available_signals() {
    let pair = |a, b, c, d| [Signal { misses: a, maia: b }, Signal { misses: c, maia: d }];
    let blend = pair(Some(1), Some(0.8), Some(5), Some(0.2));
    assert_eq!(sample(&blend, 0.524), 0);
    assert_eq!(sample(&blend, 0.526), 1);
    assert_eq!(
        sample(&pair(Some(0), Some(1.), Some(0), Some(0.)), 0.998),
        1
    );
    for p in [None, Some(f64::NAN), Some(-1.)] {
        assert_eq!(sample(&pair(Some(1), Some(0.8), Some(5), p), 0.26), 1);
    }
    assert_eq!(sample(&pair(Some(0), None, Some(0), None), 0.5001), 1);
    assert_eq!(sample(&pair(Some(400), None, None, None), 0.5001), 1);
    assert_eq!(sample(&pair(Some(400), Some(0.), None, Some(1.)), 0.01), 1);
}
