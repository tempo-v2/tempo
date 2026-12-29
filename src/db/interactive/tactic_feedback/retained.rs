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
    let play = full_line_store::start_practice(&tx, request, "abcde", "v", "v")?.play;
    let pending = full_line_store::start_practice(
        &tx,
        "22222222-2222-2222-2222-222222222222",
        "abcde",
        "v",
        "v",
    )?
    .play;
    tx.commit()?;
    study_store::issue(&db, Some(("root", "tactic")))?;
    let first = study_store::state(&db)?.unwrap();
    // Neither command acceptance nor receipt replay may require disclosure
    // reads on the writer. The independently opened reader must still see
    // each matching exercise and its subsequent settlement.
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    db.flush_prepared_statement_cache();
    db.authorizer(Some(|event: AuthContext<'_>| match event.action {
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
    let cases = [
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
        (format!("tactics/plays/{play}"), Value::Null),
        (format!("tactics/demonstrations/{play}"), Value::Null),
    ];
    let mut expected = vec![];
    for (path, body) in &cases {
        let reply = call(path, body).await?;
        assert_eq!(reply.0, 200, "{path}: {reply:?}");
        assert!(!reply.1.is_null(), "{path}");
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
    let attempt = issue("root").await?;
    let mut failures = vec![];
    let miss = json!({"dataset":dataset,"play":pending,"step":0,"played":null});
    for (path, body) in cases
        .iter()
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
    let resumed = call(&format!("tactics/plays/{pending}"), &Value::Null).await?;
    assert_eq!(resumed.1["correction"]["step"], 1);
    assert_eq!(resumed.1["solution"]["moves"], json!(["e2e4"]));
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
    let result = crate::study_disclosure::check_tactic_root(&reader, &fen);
    assert!(
        matches!(&result,Err(e) if e.is::<crate::study_disclosure::OpeningAnswerWithheld>()),
        "{result:?}"
    );
    Ok(())
}
