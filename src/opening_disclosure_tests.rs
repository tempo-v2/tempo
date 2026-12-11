use super::*;

#[tokio::test]
async fn library_page_and_additive_save_withhold_active_opening_reply() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("opening-disclosure.sqlite3");
    let db = Database::init(&database)?;
    let dataset = db::dataset(&db)?;
    let prefix = ["e2e4", "c7c5", "g1f3", "b8c6"];
    let saved_moves = [&prefix[..], &["b1c3", "g8f6", "f1b5"]].concat();
    let unrelated = ["d2d4", "d7d5", "c2c4"];
    let input = |name: &str, moves: &[&str]| catalog::OpeningInput {
        name: name.into(),
        color: "white".into(),
        start_at: 0,
        route: chess::Route {
            fen: "".into(),
            moves: moves.iter().map(|movement| (*movement).into()).collect(),
        },
    };
    let book = catalog::save_opening(&db, &input("Saved line", &saved_moves), None)?;
    let other_book = catalog::save_opening(&db, &input("Other book", &unrelated), None)?;
    let app = Arc::new(Runtime::new(
        database.clone(),
        writer::Writer::start(db, None)?,
        None,
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server =
        tokio::spawn(axum::serve(listener, router(directory.path(), port, app)).into_future());
    let result = async {
        let client = reqwest::Client::builder().timeout(Duration::from_secs(3)).build()?;
        let root = format!("http://127.0.0.1:{port}/api/openings");
        let page = async |repertoire: &str, after: &str| -> Result<(StatusCode, Value)> {
            let response = client
                .get(format!("{root}/repertoires/{repertoire}/white/lines"))
                .query(&[("dataset", dataset.as_str()), ("after", after)])
                .send()
                .await?;
            Ok((response.status(), response.json().await?))
        };
        let send = async |body: &Value| -> Result<(StatusCode, Value)> {
            let response = client.post(&root).json(body).send().await?;
            Ok((response.status(), response.json().await?))
        };
        let request = |number: u8, name: &str, moves: &[&str]| {
            let mut body = serde_json::to_value(input(name, moves)).unwrap();
            body["dataset"] = json!(dataset);
            body["destination"] = json!({"kind":"existing","repertoire_id":book});
            body["request"] = json!(format!("f8019d47-76aa-4636-9e09-1c7cafee00{number:02x}"));
            body
        };
        let (status, visible) = page(&book, "").await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(visible[0]["route"]["moves"], json!(saved_moves));
        let hidden_id = visible[0]["id"].as_str().unwrap();
        let (status, unrelated_page) = page(&other_book, "").await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(unrelated_page[0]["route"]["moves"], json!(unrelated));
        let visible_cursor = unrelated_page[0]["id"].as_str().unwrap();

        let same = [&prefix[..], &["b1c3"]].concat();
        let alternative = [&prefix[..], &["c2c3"]].concat();
        let replay = request(1, "First accepted save", &same);
        let accepted = send(&replay).await?;
        assert_eq!(accepted.0, StatusCode::OK, "{accepted:?}");
        let ordinary_conflict = send(&request(2, "Alternative", &alternative)).await?;
        assert_eq!(ordinary_conflict.0, StatusCode::CONFLICT);
        assert_eq!(ordinary_conflict.1["replies"], json!({"saved":"Nc3","proposed":"c3"}));

        let mut fixture = Database::open(&database)?;
        let tx = fixture.transaction()?;
        let lead = input("Lead", &prefix).route;
        let blind_route = chess::Route {
            fen: chess::fen(&chess::board_at(&lead, prefix.len())?),
            moves: vec!["b1c3".into()],
        };
        let puzzle = catalog::apply_authored_tactic(
            &tx,
            &catalog::prepare_tactic(catalog::TacticInput {
                name: "Blind at a future opening ply",
                route: &blind_route,
                answers: &blind_route.moves,
                source: None,
            })?,
            None,
        )?;
        tactic_capture::bind_solution(&tx, &puzzle)?;
        study_store::issue(&tx, Some((&puzzle.id, "tactic")))?;
        tx.commit()?;

        let counts = || -> Result<(i64, i64)> {
            Ok(fixture.query_row(
                "SELECT (SELECT count(*) FROM authored_openings), (SELECT count(*) FROM gap_save_receipt)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        };
        let before = counts()?;
        let held_page = page(&book, "").await?;
        let matching = send(&request(3, "Matching", &same)).await?;
        let differing = send(&request(4, "Different", &alternative)).await?;
        assert_eq!(
            (held_page.0, matching.0, differing.0, differing.1["code"].as_str()),
            (StatusCode::CONFLICT, StatusCode::CONFLICT, StatusCode::CONFLICT, Some("opening_answer_withheld")),
            "Library and both Save proposals must withhold the reply"
        );
        assert_eq!(held_page.1["code"], "opening_answer_withheld");
        assert_eq!(matching, held_page);
        assert_eq!(differing, held_page);
        assert_eq!(page(&book, hidden_id).await?, held_page);
        assert_eq!(page(&book, "unknown").await?, held_page);
        assert_eq!(page(&other_book, "").await?, (StatusCode::OK, unrelated_page.clone()));
        assert_eq!(page(&other_book, visible_cursor).await?, (StatusCode::OK, json!([])));

        let mut during_lead_in = request(6, "Protected lead-in", &saved_moves);
        during_lead_in["start_at"] = json!(6);
        assert_eq!(send(&during_lead_in).await?, held_page);
        assert_eq!(send(&replay).await?, accepted);
        assert_eq!(counts()?, before);
        let retained = study_card_actions::withheld_opening_positions(&fixture)?;

        let opposite_reply = ["e2e4", "c7c5", "g1f3", "d7d6", "d2d4"];
        let independent = send(&request(5, "Another continuation", &opposite_reply)).await?;
        assert_eq!(independent.0, StatusCode::OK, "{independent:?}");
        assert_eq!(counts()?, (before.0 + 1, before.1 + 1));
        assert_eq!(study_card_actions::withheld_opening_positions(&fixture)?, retained);
        Ok(())
    }.await;
    server.abort();
    result
}
