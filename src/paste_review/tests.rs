use super::*;
use crate::application::{review_command as command, review_status as status};
use db::Database;
fn request(db: &Connection) -> Result<Input> {
    let route = chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6")?.main;
    Ok(serde_json::from_value(json!({
     "dataset":db::dataset(db)?,"browser":"b7e80662-545b-403f-b9aa-dca483762b7d",
     "review":"d33164ac-f233-4432-a152-036ec1086474","command":"27247c90-4cc9-4aac-855b-7c935a7962cc","issued":now(),
     "fen":route.fen,"moves":route.moves,"color":"white","records":[],
     "boundary":{"kind":"gap","ply":0,"revision":opening_book::game_revision(db)?.to_string()}
    }))?)
}
fn selected(db: &Connection, at: i64) -> Result<Work> {
    match pick(db, at)? {
        Dispatch::Stage(work) => Ok(work),
        _ => anyhow::bail!("missing review"),
    }
}
#[test]
fn repeated_contention_restart_and_stale_completion() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("review.db");
    let db = Database::init(&path)?;
    let mut input = request(&db)?;
    let prepared = Job::prepare(&mut input)?;
    let start = decide(&db, "start", &input, "start".into(), Some(prepared))?.unwrap();
    let writes = db.total_changes();
    let replay = decide(&db, "start", &input, "start".into(), None)?.unwrap();
    assert_eq!(replay.expires, start.expires);
    assert_eq!(db.total_changes(), writes);
    let mut at = now();
    for expected in [1, 2, 4, 8, 15, 15, 15, 15, 15, 15, 15, 15] {
        let mut work = selected(&db, at)?;
        let (progress, delay) = work.job.advance(0, Err(StageError::Busy));
        assert_eq!((progress, delay), (false, 1000 * expected));
        assert_eq!(publish(&db, &work, progress, delay, at)?, 1);
        at += delay;
        assert!(matches!(pick(&db, at - 1)?, Dispatch::Idle));
        assert_eq!(get(&db, &input.address)?.unwrap().expires, start.expires);
    }
    assert!(at - input.issued > 120000);
    let mut work = selected(&db, at)?;
    let (progress, delay) = work.job.advance(0, Ok(json!({"loss":140})));
    publish(&db, &work, progress, delay, at)?;
    drop(db);
    let db = Database::init(&path)?;
    let mut held = selected(&db, at)?;
    assert!(held.job.records[0].confirm);
    input.expected = Some(input.command.clone());
    input.command = "pause".into();
    decide(&db, "pause", &input, "paused".into(), None)?.unwrap();
    assert_eq!(publish(&db, &held, true, 0, at)?, 0);
    assert!(matches!(pick(&db, at)?, Dispatch::Idle));
    input.expected = Some(input.command.clone());
    input.command = "resume".into();
    decide(&db, "resume", &input, "resumed".into(), None)?.unwrap();
    assert_eq!(publish(&db, &held, true, 0, at)?, 0);
    held = selected(&db, at)?;
    assert_eq!(held.job.next(), Some(0));
    assert!(held.job.records[0].confirm);
    for index in 0..2 {
        let mut w = selected(&db, at)?;
        assert_eq!(w.job.next(), Some(index));
        w.job.advance(index, Ok(json!({"loss":0})));
        assert_eq!(publish(&db, &w, true, 0, at)?, 1);
    }
    assert_eq!(get(&db, &input.address)?.unwrap().state, "complete");
    let mut next = request(&db)?;
    next.revalidate = true;
    next.previous = Some(input.address.review.clone());
    next.address.review = "replacement".into();
    next.command = "replace".into();
    let job = Job::prepare(&mut next)?;
    let replacement = decide(&db, "start", &next, "replace".into(), Some(job))?.unwrap();
    assert_eq!(replacement.expires, at + DAY);
    assert_eq!(publish(&db, &held, true, 0, at)?, 0);
    assert!(decide(&db, "clear", &input, "clear".into(), None)?.is_err());
    assert!(matches!(
        pick(&db, replacement.expires)?,
        Dispatch::Expire(_)
    ));
    Ok(())
}
#[tokio::test]
async fn accepted_without_worker_reopens_and_replays() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("review.db");
    let db = Database::init(&path)?;
    let input = request(&db)?;
    let address = input.address.clone();
    let body = serde_json::to_value(&input)?;
    let writer = Writer::start(db, None)?;
    let invoke = |input| {
        command(
            path.clone(),
            writer.clone(),
            "start".into(),
            input,
            Instant::now(),
        )
    };
    assert_eq!(invoke(input).await.map_err(|e| e.0)?.status(), Code::OK);
    assert!(step(path.clone(), &writer).await?);
    let before = get(&Database::read(&path)?, &address)?.unwrap();

    assert_eq!(before.state, "waiting");
    let observer = Database::read(&path)?;
    let version = || observer.query_row("pragma data_version", [], |r| r.get::<_, i64>(0));
    let baseline = version()?;
    let mut foreign = address.clone();
    foreign.dataset = "foreign".into();
    let mismatch = status(path.clone(), foreign.clone())
        .await
        .map_err(|e| e.0)?;
    assert_eq!(mismatch.status(), Code::PRECONDITION_FAILED);
    for action in ["start", "pause", "resume", "clear"] {
        let mut control: Input = serde_json::from_value(body.clone())?;
        control.address = foreign.clone();
        let reply = command(
            path.clone(),
            writer.clone(),
            action.into(),
            control,
            Instant::now(),
        )
        .await
        .map_err(|e| e.0)?;
        assert_eq!(reply.status(), Code::PRECONDITION_FAILED);
    }
    assert_eq!(
        invoke(serde_json::from_value(body)?)
            .await
            .map_err(|e| e.0)?
            .status(),
        Code::OK
    );
    assert_eq!(
        status(path.clone(), address.clone())
            .await
            .map_err(|e| e.0)?
            .status(),
        Code::OK
    );
    assert_eq!(version()?, baseline);
    let after = get(&Database::read(&path)?, &address)?.unwrap();

    assert_eq!(
        (after.generation, after.expires),
        (before.generation, before.expires)
    );

    // A failed disclosure projection cannot veto Pause or its receipt.
    let mut pause = request(&observer)?;
    pause.expected = Some(before.command);
    pause.command = "105d8f82-5410-4572-9d60-13589aa55915".into();
    let packet = serde_json::to_value(&pause)?;
    for _ in 0..2 {
        let reply = super::command(
            path.clone(),
            writer.clone(),
            "pause".into(),
            serde_json::from_value(packet.clone())?,
            Instant::now(),
            |_| anyhow::bail!("disclosure unavailable"),
        )
        .await
        .map_err(|e| e.0)?;
        let bytes = axum::body::to_bytes(reply.into_body(), 16384).await?;
        let receipt: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(receipt["command"], pause.command);
        assert_eq!(receipt["state"], "paused");
        assert_eq!(receipt["withheld"], true);
        assert!(receipt.get("records").is_none());
        assert_eq!(
            get(&observer, &address)?.unwrap().generation,
            before.generation + 1
        );
    }
    Ok(())
}

#[tokio::test]
async fn background_completes_after_browser_exits_and_worker_returns() -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("r.db");
    let db = Database::init(&path)?;
    let mut input = request(&db)?;
    input.records = Some(vec![
        Some(Record {
            done: true,
            ..Default::default()
        }),
        Some(Record {
            confirm: true,
            ..Default::default()
        }),
    ]);
    input.migrated_expires = Some(now() + 300000);
    let address = input.address.clone();
    let writer = Writer::start(db, None)?;
    let receipt = command(
        path.clone(),
        writer.clone(),
        "start".into(),
        input,
        Instant::now(),
    )
    .await
    .map_err(|e| e.0)?;
    assert_eq!(receipt.status(), Code::OK);
    drop(receipt);
    assert!(step(path.clone(), &writer).await?);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(path.with_extension("tq"))?;
    let peer = tokio::net::UnixListener::bind(wire::review_path(&path))?;
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run(path.clone(), writer, shutdown));
    tokio::time::timeout(Duration::from_secs(8), async {
        let (mut socket, _) = peer.accept().await?;
        let request = wire::read_test_engine_request(&mut socket).await?;
        assert!(matches!(
            request.mode,
            wire::EngineMode::HistoryRoots { depth: 20, .. }
        ));
        let board = chess::strict_position(&request.fen)?;
        let lines = chess::legal(&board)
            .into_iter()
            .map(|first_move| wire::ReplyLine {
                variation: vec![first_move.clone()],
                first_move,
                score: wire::Score::Centipawns { white: 10 },
            })
            .collect();
        wire::send(
            &mut socket,
            &wire::SparRootsReply::Evaluated {
                engine: "test".into(),
                depth: 20,
                lines,
            },
        )
        .await?;
        let observer = Database::read(&path)?;
        loop {
            let row = get(&observer, &address)?.unwrap();
            if row.state == "complete" {
                let job: Job = serde_json::from_str(&row.payload)?;
                assert_eq!(job.records.len(), 2);
                assert!(job.records.iter().all(|r| r.done));
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    stop.send_replace(true);
    task.await?;
    Ok(())
}

#[test]
fn dispatch_rotates_without_game_or_learning_access() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("slots.db");
    let db = Database::init(&path)?;
    let mut first = request(&db)?;
    let mut second = request(&db)?;
    second.address.browser = "1f78853a-c7f3-4027-b737-16777d205ab9".into();
    for input in [&mut first, &mut second] {
        let job = Job::prepare(input)?;
        decide(&db, "start", input, "new".into(), Some(job))?.unwrap();
    }
    drop(db);
    let db = Connection::open(&path)?;
    db.authorizer(Some(|event: AuthContext<'_>| match event.action {
        AuthAction::Select
        | AuthAction::Function { .. }
        | AuthAction::Read {
            table_name: "paste_reviews",
            ..
        }
        | AuthAction::Read {
            table_name: "metadata",
            column_name: "dataset",
            ..
        }
        | AuthAction::Update {
            table_name: "paste_reviews",
            ..
        } => Authorization::Allow,
        _ => Authorization::Deny,
    }));
    assert!(db.prepare("SELECT id FROM games").is_err());
    let at = now();
    let mut turn = selected(&db, at)?;
    assert_eq!(turn.address.browser, first.address.browser);
    let (advanced, delay) = turn.job.advance(0, Ok(json!({"loss":0})));
    assert_eq!(publish(&db, &turn, advanced, delay, at)?, 1);
    assert_eq!(selected(&db, at)?.address.browser, second.address.browser);
    assert_eq!(db.total_changes(), 1);
    Ok(())
}

#[tokio::test]
async fn retained_report_respects_current_blind_positions() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("retained.sqlite");
    let db = Database::init(&path)?;
    let route = chess::parse_gap_pgn("1. f3 e5 2. g4 Nc6 *")?.main;
    for (card, ply, answer) in [
        ("mate", 3, "d8h4"),
        ("other", 2, "g2g3"),
        ("book", 0, "e2e4"),
    ] {
        let board = chess::board_at(&route, ply)?;
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES(?1,'tactic','Blind',?2,?3,?4,?5)",
            params![
                card,
                chess::color_name(board.turn()),
                chess::fen(&board),
                chess::position_id(&board),
                json!([answer]).to_string()
            ],
        )?;
    }
    let mut start = serde_json::to_value(request(&db)?)?;
    start["moves"] = json!(route.moves);
    start["color"] = json!("black");
    start["migrated_expires"] = json!(now() + DAY);
    start["records"] = json!([{"done":true},{"done":true,"hit":{
        "best":"d8h4","mate":"missed","bestScore":{"kind":"mate","winner":"black","moves":1},
        "playedScore":{"kind":"centipawns","white":20},"secondScore":{"kind":"centipawns","white":15}
    }}]);
    let address = serde_json::to_value(serde_json::from_value::<Address>(start.clone())?)?;
    let preview =
        json!({"fen":route.fen,"moves":route.moves,"dataset":start["dataset"],"color":"black"});
    let writer = Writer::start(db, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let app = std::sync::Arc::new(crate::Runtime::new(path.clone(), writer.clone(), None));
    let server =
        tokio::spawn(axum::serve(listener, crate::router(dir.path(), port, app)).into_future());
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()?;
    let post = async |endpoint: &str, body: &Value| -> Result<Value> {
        Ok(client
            .post(format!("http://127.0.0.1:{port}/api/games/{endpoint}"))
            .json(body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    };
    let issue = async |card: &'static str| -> Result<()> {
        writer
            .foreground(move |db| crate::study_store::issue(db, Some((card, "tactic"))))
            .await
    };
    let saved = post("review/start", &start).await?;
    assert_eq!(saved["records"][1]["hit"]["best"], "d8h4");
    let observer = Database::read(&path)?;
    let version = || observer.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0));
    issue("other").await?;
    assert_eq!(post("review/status", &address).await?, saved);
    issue("mate").await?;
    let before = version()?;
    let withheld = json!({"state":"complete","expires":saved["expires"],"command":saved["command"],
        "fen":route.fen,"moves":route.moves,"color":"black","withheld":true});
    assert_eq!(post("review/status", &address).await?, withheld);
    assert_eq!(post("review/start", &start).await?, withheld);
    assert_eq!(version()?, before);
    let mut fresh = start.clone();
    fresh["browser"] = json!("06cf04fd-98ba-4c84-bc3f-384d1378eb30");
    assert_eq!(post("review/start", &fresh).await?, withheld);
    issue("book").await?;
    assert_eq!(post("review/status", &address).await?, withheld);
    assert_eq!(post("preview", &preview).await?["withheld"], true);
    writer
        .foreground(|db| crate::study_store::issue(db, None))
        .await?;
    assert_eq!(post("review/status", &address).await?, saved);
    assert_eq!(post("review/start", &start).await?, saved);
    server.abort();
    writer.close();
    Ok(())
}

const PROJECTION_COMMAND: &str = "1c6efd74-e13a-445e-bf43-1660ddc20950";

pub(super) fn assert_projection_slot(command: &str) {
    if command == PROJECTION_COMMAND {
        assert_eq!(
            Reader::PasteReview.slot().available_permits(),
            0,
            "report outside reader slot"
        );
        assert!(
            PROJECTION_READER.replace(false),
            "projection left disclosure worker"
        );
    }
}

thread_local! {
    static PROJECTION_READER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[tokio::test]
async fn paste_delivery_keeps_reader_through_projection() -> Result<()> {
    fn disclose(_: &Connection) -> Result<Vec<String>> {
        PROJECTION_READER.set(true);
        Ok(vec!["unrelated".into()])
    }
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("projection.sqlite");
    let db = Database::init(&path)?;
    let mut input = request(&db)?;
    input.command = PROJECTION_COMMAND.into();
    let body = serde_json::to_value(&input)?;
    let writer = Writer::start(db, None)?;
    for _ in 0..2 {
        let response = super::command(
            path.clone(),
            writer.clone(),
            "start".into(),
            serde_json::from_value(body.clone())?,
            Instant::now(),
            disclose,
        )
        .await
        .map_err(|e| e.0)?;
        let bytes = axum::body::to_bytes(response.into_body(), 16384).await?;
        assert!(serde_json::from_slice::<Value>(&bytes)?["records"].is_array());
    }
    let response = super::status(path, input.address, disclose)
        .await
        .map_err(|e| e.0)?;
    let bytes = axum::body::to_bytes(response.into_body(), 16384).await?;
    assert!(serde_json::from_slice::<Value>(&bytes)?["records"].is_array());
    writer.close();
    Ok(())
}

#[tokio::test]
async fn paste_projection_stops_at_ply_and_expired_admission_preserves_acceptance() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("expired.sqlite");
    let db = Database::init(&path)?;
    let mut input = request(&db)?;
    let job = Job::prepare(&mut input)?;
    let calls = std::cell::Cell::new(0);
    let error = job
        .overlaps(&["unrelated".into()], &|| {
            calls.set(calls.get() + 1);
            calls.get() >= 2
        })
        .unwrap_err();
    assert!(error.is::<optional_read::Unavailable>());
    assert_eq!(calls.get(), 2);

    let row = decide(&db, "start", &input, "digest".into(), Some(job))?.unwrap();
    let expected =
        json!({"state":row.state,"command":row.command,"expires":row.expires,"withheld":true});
    let response = accepted(
        path,
        input.address.dataset.clone(),
        row,
        Instant::now(),
        |_| panic!("expired projection ran"),
    )
    .await;
    let bytes = axum::body::to_bytes(response.into_body(), 512).await?;
    assert_eq!(serde_json::from_slice::<Value>(&bytes)?, expected);
    assert_eq!(get(&db, &input.address)?.unwrap().command, input.command);
    Ok(())
}

#[test]
fn scheduled_but_unevaluated_turns_do_not_withhold_the_report() -> Result<()> {
    let root = tempfile::tempdir()?;
    let db = Database::init(&root.path().join("partial.db"))?;
    let mut input = request(&db)?;
    let mut job = Job::prepare(&mut input)?;
    assert_eq!(job.turns, [0, 2]);
    job.records[0].done = true;
    let route = chess::Route { fen: job.fen.clone(), moves: job.moves.clone() };
    let position = |ply| -> Result<String> { Ok(chess::position_id(&chess::board_at(&route, ply)?)) };
    let initial = decide(&db, "start", &input, "partial".into(), Some(job))?.unwrap();
    let mut retained: Job = serde_json::from_str(&initial.payload)?;
    let writes = db.total_changes();
    let deliver = |job: &Job, ply| -> Result<Value> {
        let mut row = get(&db, &input.address)?.unwrap();
        row.payload = serde_json::to_string(job)?;
        row.response(Some(vec![position(ply)?]), &|| false)
    };
    for failures in [0, 2] {
        retained.records[1].failures = failures;
        let result = deliver(&retained, 2)?;
        assert_eq!(result["records"], json!([{"done":true,"hit":null},null]));
        assert_eq!(result["command"], initial.command);
        assert_eq!(deliver(&retained, 0)?["withheld"], true);
    }
    for confirm in [true, false] {
        retained.records[1] = Record { confirm, done: !confirm, ..Record::default() };
        assert_eq!(deliver(&retained, 2)?["withheld"], true);
        assert!(deliver(&retained, 3)?["records"].is_array());
    }
    retained.turns.pop();
    assert_eq!(deliver(&retained, 2)?["withheld"], true);
    assert_eq!(db.total_changes(), writes);
    Ok(())
}
