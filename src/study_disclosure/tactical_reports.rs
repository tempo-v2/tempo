use crate::{catalog, chess, db, game_ir::Mainline, study_store, writer};
use anyhow::Result;
use serde_json::{Value, json};
use std::time::Duration;

#[tokio::test]
async fn blind_tactic_withholds_only_matching_game_reports() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("tactical-reports.sqlite");
    let mut db = db::Database::init(&path)?;
    let dataset = db::dataset(&db)?;
    let route = chess::parse_gap_pgn("1. e4 e5 2. Qh5 Nc6 3. Bc4 Nf6 4. d3 *")?.main;
    let solution = chess::Route {
        fen: chess::fen(&chess::board_at(&route, 6)?),
        moves: vec!["h5f7".into()],
    };
    let tx = db.transaction()?;
    let puzzle = catalog::apply_authored_tactic(
        &tx,
        &catalog::prepare_tactic(catalog::TacticInput {
            name: "Blind mate",
            route: &solution,
            answers: &solution.moves,
            source: None,
        })?,
        None,
    )?;
    crate::tactic_capture::bind_solution(&tx, &puzzle)?;
    let unrelated = chess::parse_gap_pgn("1. e4 *")?.main;
    catalog::apply_authored_tactic(
        &tx,
        &catalog::prepare_tactic(catalog::TacticInput {
            name: "Other tactic",
            route: &unrelated,
            answers: &unrelated.moves,
            source: None,
        })?,
        None,
    )?;
    for id in ["game", "other"] {
        tx.execute(
            "INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome)
            VALUES (?1,'w','b','white',?2,?1,'*')",
            (id, Mainline::validate(&route)?.encode()),
        )?;
    }
    tx.execute_batch(
        r#"
        INSERT INTO game_better_captures VALUES ('game',6,'h5f7'),('other',4,'h5e5');
        INSERT INTO game_fork_review VALUES ('game',6,'queen','h5f7');
        INSERT INTO missed_game_tactics VALUES
            ('game',6,1,1,'d2d3','h5f7','Mate','["h5f7"]',NULL,NULL,NULL),
            ('other',4,1,1,'f1c4','f1c4','Mate','["f1c4","g8f6","h5f7"]',NULL,NULL,NULL);
        INSERT INTO trend_fact VALUES ('game',6,1,'d2d3','Mate','missed','h5f7',1,'2026-10-12');
    "#,
    )?;
    let revision: i64 = tx.query_row("SELECT revision FROM trend_head", [], |r| r.get(0))?;
    tx.commit()?;
    let writer = writer::Writer::start(db, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let app = std::sync::Arc::new(crate::Runtime::new(path, writer.clone(), None));
    let server =
        tokio::spawn(axum::serve(listener, crate::router(dir.path(), port, app)).into_future());
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()?;
    let read = async |endpoint: &str| -> Result<(u16, Value)> {
        let r = client
            .get(format!(
                "http://127.0.0.1:{port}/api/games/{endpoint}dataset={dataset}"
            ))
            .send()
            .await?;
        Ok((r.status().as_u16(), r.json().await?))
    };
    let opportunities =
        format!("tactical-opportunities?start=2026-10-01&end=2026-10-31&revision={revision}&");
    let reports = [
        "archive/game/better-captures?",
        "forks?",
        "missed-tactics?",
        "missed-tactics?after_game=game&after_ply=6&",
        &opportunities,
    ];
    let mut initial = vec![];
    for report in reports {
        let reply = read(report).await?;
        assert!(
            reply.0 == 200 && reply.1.to_string().contains("h5f7"),
            "{report} {reply:?}"
        );
        initial.push(reply);
    }
    let library = async || -> Result<Value> {
        let response = client
            .get(format!("http://127.0.0.1:{port}/api/tactics"))
            .send()
            .await?;
        Ok(response.error_for_status()?.json().await?)
    };
    let before = library().await?;
    assert!(before.to_string().contains("h5f7"));
    writer
        .foreground(move |db| study_store::issue(db, Some((&puzzle.id, "tactic"))))
        .await?;
    let during = library().await?;
    let mut hidden = vec![];
    for report in reports {
        let (status, body) = read(report).await?;
        hidden.push((
            status,
            body["code"].clone(),
            body.to_string().contains("h5f7"),
        ));
    }
    assert_eq!(
        read("archive/game?").await?.1["route"]["moves"],
        json!(route.moves)
    );
    assert_eq!(
        read("archive/other/better-captures?").await?.1["moves"][0]["movement"],
        "h5e5"
    );
    assert_eq!(read("forks?piece=rook&").await?.1["rows"], json!([]));
    writer.foreground(|db| study_store::issue(db, None)).await?;
    for (report, expected) in reports.into_iter().zip(initial) {
        assert_eq!(read(report).await?, expected);
    }
    assert_eq!(library().await?, before);
    server.abort();
    writer.close();
    assert_eq!(
        hidden,
        vec![(409, json!("opening_answer_withheld"), false); reports.len()]
    );
    assert!(during.to_string().contains("Other tactic"));
    assert!(
        !during.to_string().contains("h5f7") && !during.to_string().contains("Blind mate"),
        "{during}"
    );
    Ok(())
}
