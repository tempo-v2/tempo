use crate::{chess, db, full_line_store, study_store, writer};
use anyhow::Result;
use serde_json::{Value, json};
use std::{future::IntoFuture, sync::Arc, time::Duration};

#[tokio::test]
async fn retained_tactic_details_and_retries_wait_for_matching_study_settlement() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("retained.sqlite");
    let mut db = db::Database::init(&path)?;
    let dataset = db::dataset(&db)?;
    let fen = chess::fen(&chess::position("")?);
    let later = chess::fen(&chess::board_at(
        &chess::Route {
            fen: fen.clone(),
            moves: vec!["e2e4".into(), "e7e5".into()],
        },
        2,
    )?);
    for (id, position, movement) in [("root", &fen, "e2e4"), ("later", &later, "g1f3")] {
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
            VALUES(?1,'tactic','History','white',?2,?3,json_array(?4))",
            (
                id,
                position,
                chess::position_id(&chess::position(position)?),
                movement,
            ),
        )?;
    }
    let scores = json!([{"first_move":"e2e4","score":{"kind":"centipawns","white":500}},
                        {"first_move":"f2f3","score":{"kind":"centipawns","white":0}}]);
    db.execute(
        "INSERT INTO game_tactic_feedback(card,fen,best,version,played,depth,scores,targets)
                VALUES('root',?1,'e2e4','','f2f3',10,?2,'[]')",
        (&fen, scores.to_string()),
    )?;
    let request = "11111111-1111-1111-1111-111111111111";
    let tx = db.transaction()?;
    tx.execute("INSERT INTO lichess_versions(puzzle,version,fen,moves) VALUES('abcde','v',?1,json_array('e2e4'))",[&fen])?;
    tx.execute(
        "INSERT INTO game_tactic_demonstrations VALUES('abcde','v','e2e4',?1)",
        [json!({"moves":["e2e4","e7e5","g1f3"],"gain":1}).to_string()],
    )?;
    let play = full_line_store::start_practice(&tx, request, "abcde", "v", "v")?;
    let pending = full_line_store::start_practice(
        &tx,
        "22222222-2222-2222-2222-222222222222",
        "abcde",
        "v",
        "v",
    )?;
    let line = chess::Route {
        fen: fen.clone(),
        moves: ["e2e4", "e7e5", "g1f3", "b8c6", "f1b5"].map(String::from).to_vec(),
    };
    for (id, color, ply) in [("reply", "black", 1), ("future", "white", 4)] {
        let board = chess::board_at(&line, ply)?;
        tx.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES(?1,'tactic','History',?2,?3,?4,json_array(?5))",
            (id, color, chess::fen(&board), chess::position_id(&board), &line.moves[ply]),
        )?;
    }
    tx.execute(
        "INSERT INTO lichess_versions(puzzle,version,fen,moves) VALUES('fghij','v',?1,?2)",
        (&fen, serde_json::to_string(&line.moves)?),
    )?;
    let long = full_line_store::start_practice(
        &tx, "33333333-3333-3333-3333-333333333333", "fghij", "v", "v",
    )?;
    tx.execute(
        "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
         SELECT 'line',kind,title,color,fen,position_id,answers FROM cards WHERE id='root'",
        [],
    )?;
    tx.execute("INSERT INTO lichess_cards(puzzle,version,card) VALUES('abcde','v','line')", [])?;
    tx.commit()?;
    study_store::issue(&db, Some(("root", "tactic")))?;
    let first = study_store::state(&db)?.unwrap();
    // The same historical root is reachable by three address formats. Only
    // the retained opening receipt is needed, independent of its old run data.
    db.execute(
        "INSERT INTO move_glyph_evidence(fen,rules,engine,glyphs) VALUES (?1,1,'test',?2)",
        (&fen, json!({"e2e4":["white_better"],"f2f3":["blunder"]}).to_string()),
    )?;
    db.execute(
        "INSERT INTO opening_session_run(work,target,attempt,day,exercise,state,settled)
         VALUES(1,'root',?1,'2026-01-01','{}','{}',1)",
        [first],
    )?;
    let old_run = db.last_insert_rowid();
    db.execute(
        "INSERT INTO opening_session_receipt(run,revision,action,reply) VALUES(?1,0,?2,?3)",
        (old_run, json!({"kind":"reveal"}).to_string(), json!({"view":{"opening":{
            "phase":"accepted","feedback":{"before":fen,"moves":["e2e4"]}}}}).to_string()),
    )?;
    // Neither command acceptance nor receipt replay may require disclosure
    // reads on the writer. The independently opened reader must still see
    // each matching exercise and its subsequent settlement.
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    db.flush_prepared_statement_cache();
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let replay_only = Arc::new(AtomicBool::new(false));
    let guard = replay_only.clone();
    db.authorizer(Some(move |event: AuthContext<'_>| match event.action {
        AuthAction::Read { table_name: "study_answer_archive", .. }
        | AuthAction::Read { table_name: "lichess_versions", column_name: "moves", .. }
        | AuthAction::Read { table_name: "lichess_moves" | "tactic_correction_receipt", column_name: "reply", .. }
            if guard.load(SeqCst) => Authorization::Deny,
        AuthAction::Read { table_name: "opening_session_current", .. } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    let writer = writer::Writer::start(db, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let app = Arc::new(crate::Runtime::new(path, writer.clone(), None));
    let server =
        tokio::spawn(axum::serve(listener, crate::router(dir.path(), port, app)).into_future());
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(4))
        .build()?;
    let call = async |path: &str, body: &Value| -> Result<(u16, Value)> {
        let url = format!("http://127.0.0.1:{port}/api/{path}");
        let req = if body.is_null() {
            client.get(url).query(&[("dataset", &dataset)])
        } else {
            client.post(url).json(body)
        };
        let reply = req.send().await?;
        Ok((reply.status().as_u16(), reply.json().await?))
    };
    let movement = |play| json!({"dataset":dataset,"play":play,"step":0,"played":"e2e4"});
    let mut cases = vec![
        (
            "study/answer".to_owned(),
            json!({"dataset":dataset,"attempt":first,"played":"f2f3"}),
        ),
        (
            "study/answer-correction".into(),
            json!({"dataset":dataset,"activity":first,"step":0,"played":"e2e4"}),
        ),
        ("tactics/plays/move".into(), movement(play)),
        (
            "tactics/plays".into(),
            json!({"dataset":dataset,"request":request,"puzzle":"abcde","revision":"v","practice":true}),
        ),
        (format!("study/tactic-feedback/{first}"), Value::Null),
        (format!("move-glyphs/study/{first}?step=0"), Value::Null),
        (format!("move-glyphs/puzzle/{play}?step=0"), Value::Null),
        (format!("move-glyphs/opening/{old_run}?step=1"), Value::Null),
        (format!("tactics/plays/{play}"), Value::Null),
        (format!("tactics/demonstrations/{play}"), Value::Null),
    ];
    let mut expected = vec![];
    for (path, body) in &cases {
        let reply = call(path, body).await?;
        assert_eq!(reply.0, 200, "{path}: {reply:?}");
        assert!(!reply.1.is_null(), "{path}");
        if path.starts_with("move-glyphs/") {
            assert_eq!(reply.1["move"], json!(["white_better"]), "{path}");
            assert_eq!(reply.1["played"], if path.contains("/study/") { json!(["blunder"]) } else { json!([]) });
        }
        expected.push(reply);
    }
    let issue = async |card: &'static str| -> Result<i64> {
        writer
            .foreground(move |db| {
                study_store::issue(db, Some((card, "tactic")))?;
                Ok(study_store::state(db)?.unwrap())
            })
            .await
    };
    let settle = async |attempt: i64, played: &str| -> Result<()> {
        let reply = call(
            "study/answer",
            &json!({"dataset":dataset,"attempt":attempt,"played":played}),
        )
        .await?;
        assert_eq!(reply.1["rating"], "Good", "{reply:?}");
        Ok(())
    };
    let review = issue("line").await?;
    let study_play = writer.foreground(move |db| {
        Ok(full_line_store::for_review(db, review)?.unwrap())
    }).await?;
    for (index, (path, body)) in [
        ("study/puzzle-move", json!({"dataset":dataset,"play":study_play,"step":0,"played":null})),
        ("study/puzzle-correction", json!({"dataset":dataset,"activity":study_play,"step":0,"played":"e2e4"})),
    ].into_iter().enumerate() {
        let reply = call(path, &body).await?;
        assert_eq!(reply.0, 200, "{path}: {reply:?}");
        cases.insert(4 + index, (path.into(), body));
        expected.insert(4 + index, reply);
    }
    let attempt = issue("root").await?;
    let changes = async || writer.foreground(|db| Ok(db.total_changes())).await;
    let before = changes().await?;
    let commands = [
        json!({"attempt":first}),
        json!({"activity":first,"step":0}),
        json!({"play":play,"step":0}),
        json!({"request":request,"play":play}),
        json!({"play":study_play,"step":0}),
        json!({"activity":study_play,"step":0}),
    ];
    let check_accepted = async |code: &str| -> Result<()> {
        for ((path, body), address) in cases.iter().zip(&commands) {
            let mut held = json!({"dataset":dataset,"accepted":true,"code":code});
            held.as_object_mut().unwrap().extend(address.as_object().unwrap().clone());
            assert_eq!(call(path, body).await?, (200, held), "{path}");
        }
        assert_eq!(changes().await?, before);
        Ok(())
    };
    // Once the command is known, the writer must not reconstruct the view.
    writer.foreground(|db| { db.flush_prepared_statement_cache(); Ok(()) }).await?;
    replay_only.store(true, SeqCst);
    let mut lost = vec![];
    for (path, body) in cases.iter().take(commands.len()) {
        let (status, reply) = call(path, body).await?;
        if status != 200 || reply["accepted"] != true {
            lost.push((path.to_owned(), status));
        }
    }
    assert!(lost.is_empty(), "writer required replay detail: {lost:?}");
    check_accepted("opening_answer_withheld").await?;
    {
        let _held = crate::optional_read::Reader::TacticReceipt.slot().acquire().await?;
        check_accepted("view_unavailable").await?;
    }
    for (path, body) in cases.iter().take(commands.len()) {
        let mut changed = body.clone();
        if path == "tactics/plays" {
            changed["revision"] = json!("changed");
        } else {
            changed["played"] = json!("a2a3");
        }
        let (status, reply) = call(path, &changed).await?;
        assert_eq!(status, 409, "{path}: {reply}");
        assert_ne!(reply["accepted"], true);
    }
    assert_eq!(changes().await?, before);
    let mut failures = vec![];
    replay_only.store(false, SeqCst);
    // Authenticated malformed detail is unavailable. Never run the command again.
    let fixture = rusqlite::Connection::open(dir.path().join("retained.sqlite"))?;
    for (index, table, key) in [(1, "tactic_correction_receipt", "kind='answer' AND activity"),
        (2, "lichess_moves", "play"), (4, "lichess_moves", "play"),
        (5, "tactic_correction_receipt", "kind='puzzle' AND activity")] {
        let (path, body) = &cases[index];
        let id = body["activity"].as_i64().or_else(|| body["play"].as_i64()).unwrap();
        let row = format!("{table} WHERE {key}=?1 AND step=0");
        let saved: String = fixture.query_row(&format!("SELECT reply FROM {row}"), [id], |r| r.get(0))?;
        let update = format!("UPDATE {table} SET reply=?2 WHERE {key}=?1 AND step=0");
        fixture.execute(&update, (id, "{}"))?;
        let mut held = json!({"dataset":dataset,"accepted":true,"code":"view_unavailable"});
        held.as_object_mut().unwrap().extend(commands[index].as_object().unwrap().clone());
        assert_eq!(call(path, body).await?, (200, held));
        fixture.execute(&update, (id, saved))?;
    }
    assert_eq!(changes().await?, before);
    let miss = json!({"dataset":dataset,"play":pending,"step":0,"played":null});
    for (path, body) in cases
        .iter().skip(commands.len())
        .chain([&("tactics/plays/move".into(), miss.clone())])
    {
        let (status, reply) = call(path, body).await?;
        if path == "tactics/plays/move" {
            if status != 200
                || reply
                    != json!({"dataset":dataset,"play":body["play"],"step":0,"accepted":true,"code":"opening_answer_withheld"})
            {
                failures.push((path.clone(), status));
            }
        } else if status != 409
            || reply.get("move").is_some() || reply.get("played").is_some()
            || reply["code"] != "opening_answer_withheld"
            || reply.to_string().contains("e2e4")
        {
            failures.push((path.clone(), status));
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
    assert!(
        writer
            .foreground(move |db| Ok(full_line_store::load(db, pending)?.result.is_some()))
            .await?
    );
    let correction = json!({"dataset":dataset,"activity":pending,"step":0,"played":"e2e4"});
    for _ in 0..2 {
        assert_eq!(
            call("tactics/plays/correction", &correction).await?,
            (
                200,
                json!({"dataset":dataset,"activity":pending,"step":0,"accepted":true,"code":"opening_answer_withheld"})
            )
        );
    }
    settle(attempt, "e2e4").await?;
    let attempt = issue("later").await?;
    for ((path, body), before) in cases.iter().zip(&expected) {
        let reply = call(path, body).await?;
        if path.contains("demonstrations") {
            assert_eq!(
                (reply.0, &reply.1["code"]),
                (409, &json!("opening_answer_withheld"))
            );
        } else {
            assert_eq!(&reply, before, "{path}");
        }
    }
    settle(attempt, "g1f3").await?;
    let settled = changes().await?;
    for ((path, body), before) in cases.iter().zip(expected) {
        assert_eq!(call(path, body).await?, before, "{path}");
    }
    assert_eq!(
        call("tactics/plays/move", &miss).await?.1["result"]["rating"],
        "Again"
    );
    let restored = call("tactics/plays/correction", &correction).await?;
    assert_eq!(restored.0, 200);
    assert_eq!(restored.1["playback"]["moves"], json!(["e2e4"]));
    assert_eq!(changes().await?, settled);
    let resumed = call(&format!("tactics/plays/{pending}"), &Value::Null).await?;
    assert_eq!(resumed.1["correction"]["step"], 1);
    assert_eq!(resumed.1["solution"]["moves"], json!(["e2e4"]));
    // A correction receipt exposes just its playback and next guide. The
    // finished play and miss receipt expose the entire issued solution.
    let long_miss = json!({"dataset":dataset,"play":long,"step":0,"played":null});
    let early = json!({"dataset":dataset,"activity":long,"step":0,"played":"e2e4"});
    let late = json!({"dataset":dataset,"activity":long,"step":2,"played":"g1f3"});
    let correct = "tactics/plays/correction";
    let detail = format!("tactics/plays/{long}");
    let attempt = issue("future").await?;
    let held = call("tactics/plays/move", &long_miss).await?;
    assert_eq!(held.1["code"], "opening_answer_withheld");
    assert_eq!(call(&detail, &Value::Null).await?.0, 409);
    let shown = call(correct, &early).await?;
    assert_eq!(shown.1["playback"]["moves"], json!(["e2e4","e7e5"]), "{shown:?}");
    assert_eq!(shown.1["guide"], "g1f3");
    assert_eq!(call(correct, &early).await?, shown);
    assert_eq!(call(correct, &late).await?.1["code"], "opening_answer_withheld");
    settle(attempt, "f1b5").await?;
    let next = call(correct, &late).await?;
    assert_eq!(next.1["guide"], "f1b5");
    for (card, played) in [("root", "e2e4"), ("reply", "e7e5"), ("later", "g1f3")] {
        let attempt = issue(card).await?;
        assert_eq!(call(correct, &early).await?.1["code"], "opening_answer_withheld");
        if card != "later" {
            assert_eq!(call(correct, &late).await?, next);
        }
        settle(attempt, played).await?;
        assert_eq!(call(correct, &early).await?, shown);
    }
    assert_eq!(call(&detail, &Value::Null).await?.1["solution"]["moves"], json!(line.moves));
    assert_eq!(call("tactics/plays/move", &long_miss).await?.1["solution"]["moves"], json!(line.moves));
    server.abort();
    writer.close();
    Ok(())
}

#[test]
fn ordinary_tactic_disclosure_needs_only_active_position_facts() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("scope.sqlite");
    let db = db::Database::init(&path)?;
    let fen = chess::fen(&chess::position("")?);
    db.execute(
        "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
        VALUES('root','tactic','','white',?1,'root',json_array('e2e4'))",
        [&fen],
    )?;
    study_store::issue(&db, Some(("root", "tactic")))?;
    let reader = db::Database::read_with_busy_timeout(&path, Duration::ZERO)?;
    reader.authorizer(Some(|event: AuthContext<'_>| match event.action {
        AuthAction::Read {
            table_name,
            column_name,
        } if matches!(
            (table_name, column_name),
            ("opening_session_current", "")
                | ("study", "active" | "comparison" | "singleton")
                | ("attempts", "id" | "result" | "card_id")
                | ("lichess_plays", "id" | "review" | "ply" | "result" | "mode")
                | ("cards", "id" | "kind" | "fen")
        ) =>
        {
            Authorization::Allow
        }
        AuthAction::Read { .. }
        | AuthAction::Insert { .. }
        | AuthAction::Delete { .. }
        | AuthAction::Update { .. } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    // An unrelated route must stop at cancellation before parsing the
    // next move, even when there is no more SQL to interrupt.
    let route = chess::Route {
        fen: chess::fen(&chess::board_at(
            &chess::Route { fen: fen.clone(), moves: vec!["e2e4".into()] }, 1,
        )?),
        moves: vec!["e7e5".into(), "invalid".into()],
    };
    let visited = std::cell::Cell::new(0);
    let interrupted = crate::study_disclosure::check_tactic_route(&reader, &route, &|| {
        visited.set(visited.get() + 1);
        visited.get() == 2
    });
    assert!(matches!(interrupted, Err(e) if e.is::<crate::optional_read::Unavailable>()));
    assert_eq!(visited.get(), 2);
    // Delivery authorization may read active Study facts only. The earlier
    // hidden root does not occur in this playback or its guide.
    let issued = chess::Route {
        fen: fen.clone(),
        moves: ["e2e4", "e7e5", "g1f3", "b8c6", "f1b5"].map(String::from).to_vec(),
    };
    let view = crate::study::CorrectionView {
        step: 4,
        fen: chess::fen(&chess::board_at(&issued, 4)?),
        guide: Some(issued.moves[4].clone()),
        last_move: Some(issued.moves[3].clone()),
        playback: Some(crate::study::CorrectionPlayback {
            before: chess::fen(&chess::board_at(&issued, 2)?),
            moves: issued.moves[2..4].to_vec(),
        }),
    };
    crate::study_disclosure::check_correction(&reader, &view, &|| false)?;
    let result = crate::study_disclosure::check_tactic_root(&reader, &fen);
    assert!(
        matches!(&result,Err(e) if e.is::<crate::study_disclosure::OpeningAnswerWithheld>()),
        "{result:?}"
    );
    Ok(())
}
