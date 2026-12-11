use super::*;
use rusqlite::Connection;

const SICILIAN_LEAD: [&str; 4] = ["e2e4", "c7c5", "g1f3", "b8c6"];

fn white_line(name: &str, moves: &[&str]) -> catalog::OpeningInput {
    catalog::OpeningInput {
        name: name.into(),
        color: "white".into(),
        start_at: 0,
        route: chess::Route {
            fen: "".into(),
            moves: moves.iter().map(|movement| (*movement).into()).collect(),
        },
    }
}

fn issue_blind_reply(db: &mut Connection) -> Result<()> {
    issue_blind_position(db, &SICILIAN_LEAD, "b1c3")
}

pub(crate) fn issue_blind_position(
    db: &mut Connection,
    lead: &[&str],
    movement: &str,
) -> Result<()> {
    let tx = db.transaction()?;
    let route = white_line("Lead", lead).route;
    let blind_route = chess::Route {
        fen: chess::fen(&chess::board_at(&route, lead.len())?),
        moves: vec![movement.into()],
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
    Ok(())
}

#[tokio::test]
async fn library_page_and_additive_save_withhold_active_opening_reply() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("opening-disclosure.sqlite3");
    let db = Database::init(&database)?;
    let dataset = db::dataset(&db)?;
    let prefix = SICILIAN_LEAD;
    let saved_moves = [&prefix[..], &["b1c3", "g8f6", "f1b5"]].concat();
    let unrelated = ["d2d4", "d7d5", "c2c4"];
    let book = catalog::save_opening(&db, &white_line("Saved line", &saved_moves), None)?;
    let other_book = catalog::save_opening(&db, &white_line("Other book", &unrelated), None)?;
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
            let mut body = serde_json::to_value(white_line(name, moves)).unwrap();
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
        issue_blind_reply(&mut fixture)?;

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
        assert_eq!(page(&other_book, visible_cursor).await?, held_page);

        let mut during_lead_in = request(6, "Protected lead-in", &saved_moves);
        during_lead_in["start_at"] = json!(6);
        assert_eq!(send(&during_lead_in).await?, held_page);
        assert_eq!(send(&replay).await?, accepted);
        assert_eq!(counts()?, before);
        let retained = study_disclosure::withheld_opening_positions(&fixture)?;

        let opposite_reply = ["e2e4", "c7c5", "g1f3", "d7d6", "d2d4"];
        let independent = send(&request(5, "Another continuation", &opposite_reply)).await?;
        assert_eq!(independent.0, StatusCode::OK, "{independent:?}");
        assert_eq!(counts()?, (before.0 + 1, before.1 + 1));
        assert_eq!(study_disclosure::withheld_opening_positions(&fixture)?, retained);
        Ok(())
    }.await;
    server.abort();
    result
}

#[tokio::test]
async fn library_paging_rejects_an_old_basis_before_a_safe_later_cursor() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("library-basis.sqlite3");
    let db = Database::init(&database)?;
    let dataset = db::dataset(&db)?;
    let protected = [&SICILIAN_LEAD[..], &["b1c3"]].concat();
    let safe = chess::Route {
        fen: chess::fen(&chess::position("")?),
        moves: ["e2e4", "e7e5", "g1f3"].map(String::from).to_vec(),
    };
    let book = catalog::save_opening(&db, &white_line("Mixed repertoire", &protected), None)?;
    let other = catalog::save_opening(
        &db,
        &white_line("Unrelated repertoire", &["d2d4", "d7d5", "c2c4"]),
        None,
    )?;
    // Place a safe cursor at the page boundary after the protected route,
    // and one safe row after the cursor. No Study attempt exists yet.
    db.execute(
        "WITH RECURSIVE pages(n) AS (
             SELECT 1 UNION ALL SELECT n+1 FROM pages WHERE n<100
         )
         INSERT INTO openings(id,repertoire_id,name,color,route,canonical_route,start_at)
         SELECT ?1 || printf('-%03d',n), ?1, 'Public line ' || n, 'white', ?2, ?2, 0
         FROM pages",
        rusqlite::params![book, serde_json::to_string(&safe)?],
    )?;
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
        let page = async |repertoire: &str, after: &str, basis: Option<&str>| -> Result<(StatusCode, Value)> {
            let mut request = client
                .get(format!("http://127.0.0.1:{port}/api/openings/repertoires/{repertoire}/white/lines"))
                .query(&[("dataset", dataset.as_str()), ("after", after)]);
            if let Some(basis) = basis {
                request = request.query(&[("disclosure_basis", basis)]);
            }
            let response = request.send().await?;
            let status = response.status();
            let diagnostic = response.headers().get("x-tempo-read-diagnostic").cloned();
            let body: Value = response.json().await?;
            anyhow::ensure!(status != StatusCode::SERVICE_UNAVAILABLE,
                "Library page unavailable: {body}; {diagnostic:?}");
            Ok((status, body))
        };
        let (status, first) = page(&book, "", Some("")).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(first["rows"].as_array().unwrap().len(), 100);
        assert_eq!(first["rows"][0]["route"]["moves"], json!(protected));
        let old_basis = first["disclosure_basis"].as_str().unwrap();
        let later_cursor = first["rows"][99]["id"].as_str().unwrap();
        let (status, later) = page(&book, later_cursor, Some(old_basis)).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(later["disclosure_basis"], old_basis);
        assert_eq!(later["rows"][0]["route"]["moves"], json!(safe.moves));
        assert_eq!(page(&book, later_cursor, None).await?, (StatusCode::OK, later["rows"].clone()));

        let mut fixture = Database::open(&database)?;
        issue_blind_reply(&mut fixture)?;
        assert_eq!(
            page(&book, later_cursor, Some(old_basis)).await?,
            (StatusCode::OK, json!({"kind":"changed"})),
            "a still-public cursor cannot append to an older disclosure basis"
        );
        let legacy = page(&book, later_cursor, None).await?;
        assert_eq!(legacy.0, StatusCode::CONFLICT);
        assert_eq!(legacy.1["code"], "opening_answer_withheld");
        let (status, unrelated_first) = page(&other, "", Some("")).await?;
        assert_eq!(status, StatusCode::OK);
        let current_basis = unrelated_first["disclosure_basis"].as_str().unwrap();
        assert_ne!(current_basis, old_basis);
        assert_eq!(
            page(&book, later_cursor, Some(current_basis)).await?,
            (StatusCode::OK, json!({"kind":"page", "rows":later["rows"], "disclosure_basis":current_basis})),
            "a fresh basis still reaches the unrelated page beyond the safe cursor"
        );
        let protected_first = page(&book, "", Some("")).await?;
        assert_eq!(protected_first.0, StatusCode::CONFLICT);
        assert_eq!(protected_first.1["code"], "opening_answer_withheld");
        Ok(())
    }.await;
    server.abort();
    result
}

fn edit_request(dataset: &str, line: &str, revision: i64, moves: &[&str]) -> Value {
    json!({"kind":"edit_route","dataset":dataset,"line_id":line,"revision":revision,"moves":moves})
}

#[tokio::test]
async fn direct_route_edit_withholds_guesses_and_replays_accepted_receipts() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("route-edit-disclosure.sqlite3");
    let db = Database::init(&database)?;
    let dataset = db::dataset(&db)?;
    let original = [&SICILIAN_LEAD[..], &["b1c3", "g8f6", "f1b5"]].concat();
    let accepted_route = [&SICILIAN_LEAD[..], &["b1c3", "e7e6", "d2d4"]].concat();
    let line = catalog::save_opening(&db, &white_line("Sicilian", &original), None)?;
    let other = catalog::save_opening(
        &db,
        &white_line("Queen's Gambit", &["d2d4", "d7d5", "c2c4"]),
        None,
    )?;
    let accepted_request = edit_request(
        &dataset,
        &line,
        opening_replacement::revision(&db, &line)?,
        &accepted_route,
    );
    let other_request = edit_request(
        &dataset,
        &other,
        opening_replacement::revision(&db, &other)?,
        &["d2d4", "g8f6", "c2c4"],
    );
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
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()?;
        let url = format!("http://127.0.0.1:{port}/api/openings/edit");
        let post = async |body: &Value| -> Result<(StatusCode, Value)> {
            let response = client.post(&url).json(body).send().await?;
            Ok((response.status(), response.json().await?))
        };
        let accepted = post(&accepted_request).await?;
        assert_eq!(accepted.0, StatusCode::OK, "{accepted:?}");
        let line = accepted.1["id"].as_str().unwrap();
        let revision = accepted.1["revision"].as_i64().unwrap();
        let mut fixture = Database::open(&database)?;
        issue_blind_reply(&mut fixture)?;
        let disclosure = study_disclosure::withheld_opening_positions(&fixture)?;
        let receipts = || {
            fixture.query_row("SELECT count(*) FROM gap_save_receipt", [], |row| {
                row.get::<_, i64>(0)
            })
        };
        let before = receipts()?;
        let alternative = [&SICILIAN_LEAD[..], &["c2c3", "d7d6", "d2d4"]].concat();
        let matching = [&SICILIAN_LEAD[..], &["b1c3", "d7d6", "d2d4"]].concat();
        let different = post(&edit_request(&dataset, line, revision, &alternative)).await?;
        let same = post(&edit_request(&dataset, line, revision, &matching)).await?;
        assert_eq!(
            (
                different.0,
                different.1["code"].as_str(),
                same.0,
                same.1["code"].as_str()
            ),
            (
                StatusCode::CONFLICT,
                Some("opening_answer_withheld"),
                StatusCode::CONFLICT,
                Some("opening_answer_withheld")
            ),
            "direct route edit must not distinguish protected replies"
        );
        assert_eq!(same, different);
        assert_eq!(post(&accepted_request).await?, accepted);
        assert_eq!(receipts()?, before);
        assert_eq!(post(&other_request).await?.0, StatusCode::OK);
        assert_eq!(receipts()?, before + 1);
        assert_eq!(
            study_disclosure::withheld_opening_positions(&fixture)?,
            disclosure
        );
        Ok(())
    }
    .await;
    server.abort();
    result
}

#[test]
fn direct_route_edit_rechecks_disclosure_after_preparation() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut db = Database::init(&directory.path().join("route-edit-study-race.sqlite3"))?;
    let dataset = db::dataset(&db)?;
    let original = [&SICILIAN_LEAD[..], &["b1c3", "g8f6", "f1b5"]].concat();
    let next = [&SICILIAN_LEAD[..], &["b1c3", "e7e6", "d2d4"]].concat();
    let line = catalog::save_opening(&db, &white_line("Sicilian", &original), None)?;
    let request = edit_request(
        &dataset,
        &line,
        opening_replacement::revision(&db, &line)?,
        &next,
    );
    let mut request = request.as_object().unwrap().clone();
    request.remove("kind");
    let input: opening_edit::Edit = serde_json::from_value(Value::Object(request))?;
    let opening_edit::RouteEditDelivery::Prepared(prepared) =
        input.prepare_or_replay(&db, &|| false)?
    else {
        anyhow::bail!("Expected fresh route preparation");
    };
    issue_blind_reply(&mut db)?;
    let before = db.total_changes();
    let failure = opening_edit::apply(&mut db, prepared)
        .expect_err("a newly protected route must never commit");
    assert!(
        failure.is::<study_disclosure::OpeningAnswerWithheld>(),
        "{failure:#}"
    );
    assert_eq!(db.total_changes(), before);
    Ok(())
}

#[tokio::test]
async fn queued_opening_replacement_withholds_fresh_and_retained_guesses() -> Result<()> {
    use opening_reply_edit::ReplaceReply;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()?;
    for pending_move in ["b1c3", "c2c3"] {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("queued-replacement.sqlite3");
        let mut db = Database::init(&database)?;
        let dataset = db::dataset(&db)?;
        let moves = [&SICILIAN_LEAD[..], &["b1c3", "g8f6", "f1b5"]].concat();
        let line = catalog::save_opening(&db, &white_line("Sicilian", &moves), None)?;
        let revision = opening_replacement::revision(&db, &line)?;
        let request = |number: u8, movement: &str| ReplaceReply {
            dataset: dataset.clone(),
            request: format!("15d4d01b-2eca-474a-8a4b-21deaf7700{number:02x}"),
            line_id: line.clone(),
            revision,
            ply: SICILIAN_LEAD.len(),
            movement: movement.into(),
            preview: Some("a".repeat(64)),
        };
        let mut previously_previewed = request(1, "c2c3");
        previously_previewed.preview = None;
        let preview = study_card_actions::preview_opening_replacement(
            &mut db,
            previously_previewed.clone(),
            &|| false,
        )?;
        let study_card_actions::OpeningReplacementPreview::Ready { basis, .. } = preview else {
            anyhow::bail!("expected preview before issuance");
        };
        previously_previewed.preview = Some(basis);
        let pending = request(2, pending_move);
        assert!(matches!(
            opening_reply_job::submit(&mut db, pending.clone(), true)?,
            opening_reply_job::Submission::Pending(_)
        ));
        issue_blind_reply(&mut db)?;
        let writer = writer::Writer::start(db, None)?;
        let (shutdown, stop) = tokio::sync::watch::channel(false);
        let (wake, worker) = opening_reply_job::start(database.clone(), writer.clone(), stop)?;
        let app = Arc::new(
            Runtime::new(database.clone(), writer, None)
                .with_opening_reply_worker(Some(wake.clone())),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server =
            tokio::spawn(axum::serve(listener, router(directory.path(), port, app)).into_future());
        let result = async {
            let edit = format!("http://127.0.0.1:{port}/api/openings/edit");
            let post = async |command: &ReplaceReply| -> Result<(StatusCode, Value)> {
                let mut body = serde_json::to_value(command)?;
                body["kind"] = json!("replace_reply");
                let response = client.post(&edit).json(&body).send().await?;
                Ok((response.status(), response.json().await?))
            };
            let status = async |command: &ReplaceReply| -> Result<Value> {
                let id = command.command_id();
                Ok(client
                    .get(format!("{edit}/status"))
                    .query(&[("dataset", dataset.as_str()), ("command", id.as_str())])
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?)
            };
            let first = request(3, "b1c3");
            let second = request(4, "c2c3");
            let holding = post(&first).await?;
            let alternate = post(&second).await?;
            let previewed = post(&previously_previewed).await?;
            assert_eq!(
                (
                    holding.0,
                    alternate.0,
                    previewed.0,
                    holding.1["code"].as_str()
                ),
                (
                    StatusCode::CONFLICT,
                    StatusCode::CONFLICT,
                    StatusCode::CONFLICT,
                    Some("opening_answer_withheld")
                ),
                "fresh guesses and a prior preview must all be refused before admission"
            );
            assert_eq!(holding, alternate);
            assert_eq!(holding, previewed);
            for command in [first, second, previously_previewed] {
                assert_eq!(status(&command).await?, json!({"kind":"missing"}));
            }

            let observed = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let reply = status(&pending).await?;
                    if reply["kind"] != "pending" {
                        break Ok::<Value, anyhow::Error>(reply);
                    }
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            })
            .await??;
            let expected =
                json!({"kind":"failed","code":holding.1["code"],"error":holding.1["error"]});
            assert_eq!(
                observed, expected,
                "the retained worker must not compare the protected guess"
            );
            assert_eq!(
                post(&pending).await?,
                holding,
                "an exact admitted retry resolves its terminal result"
            );
            let inspect = Database::read(&database)?;
            assert_eq!(opening_replacement::revision(&inspect, &line)?, revision);
            assert_eq!(
                inspect.query_row("SELECT count(*) FROM opening_reply_job", [], |row| row
                    .get::<_, i64>(0))?,
                1
            );
            Ok::<(), anyhow::Error>(())
        }
        .await;
        server.abort();
        let _ = shutdown.send(true);
        wake.notify();
        tokio::task::spawn_blocking(move || worker.join().expect("opening reply worker panicked"))
            .await?;
        result?;
    }
    Ok(())
}


#[tokio::test]
async fn routed_tactic_disclosure_reads_only_the_current_issued_position() -> Result<()> {
    use full_line::{Branch, Move, PublishedExercise};
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::atomic::{AtomicBool, Ordering};

    let directory = tempfile::tempdir()?;
    let database = directory.path().join("tactic-disclosure.sqlite3");
    let db = Database::init(&database)?;
    let dataset = db::dataset(&db)?;
    let mut fixture = Database::open(&database)?;
    issue_blind_reply(&mut fixture)?;
    let denied = Arc::new(std::sync::Mutex::new(Vec::new()));
    let allow_catalog_publication = Arc::new(AtomicBool::new(false));
    db.flush_prepared_statement_cache();
    db.authorizer(Some({
        let denied = denied.clone();
        let allow_catalog_publication = allow_catalog_publication.clone();
        move |event: AuthContext<'_>| match event.action {
            AuthAction::Read {
                table_name,
                column_name,
                ..
            } if matches!(
                (table_name, column_name),
                ("study_work", _)
                    | ("attempts", "issued_answers" | "submission")
                    | ("lichess_plays", "branch" | "final_move")
                    | ("lichess_versions", "moves" | "branches")
                    | ("lichess_moves", "action")
            ) || (table_name == "lichess_cards"
                && !allow_catalog_publication.load(Ordering::Relaxed)) =>
            {
                denied
                    .lock()
                    .unwrap()
                    .push(format!("{table_name}.{column_name}"));
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }
    }));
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
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()?;
        let save =
            async |number, color: &str, fen: &str, moves: &[&str]| -> Result<(StatusCode, Value)> {
                let response = client
                    .post(format!("http://127.0.0.1:{port}/api/openings"))
                    .json(&json!({
                        "name": "Tactical disclosure fixture", "color": color, "start_at": 0,
                        "route": {"fen": fen, "moves": moves},
                        "dataset": dataset, "destination": {"kind": "new"},
                        "request": format!("f8019d47-76aa-4636-9e09-1c7cafef00{number:02x}")
                    }))
                    .send()
                    .await?;
                Ok((response.status(), response.json().await?))
            };
        let save_visible = async |number, fen: &str, movement: &str| {
            // Disclosure must not need current publication. An accepted Catalog write
            // may consult it independently after passing the disclosure check.
            allow_catalog_publication.store(true, Ordering::Relaxed);
            let result = save(number, "black", fen, &[movement]).await;
            allow_catalog_publication.store(false, Ordering::Relaxed);
            result
        };
        let withheld = |(status, body): (StatusCode, Value)| {
            assert_eq!(
                (status, body["code"].as_str()),
                (StatusCode::CONFLICT, Some("opening_answer_withheld")),
                "the authoring response must withhold the issued position; denied reads: {:?}",
                denied.lock().unwrap()
            );
        };
        let ordinary = [&SICILIAN_LEAD[..], &["b1c3"]].concat();
        withheld(save(1u8, "white", "", &ordinary).await?);

        let root = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";
        let exercise = PublishedExercise::from_source(
            "fixture",
            "tactical-disclosure",
            "1".into(),
            chess::Route {
                fen: root.into(),
                moves: vec!["d8d4".into()],
            },
        )?
        .with_branches(vec![
            Branch {
                moves: vec!["d8d4".into()],
                endings: vec![],
                checkmate_finish: false,
            },
            Branch {
                moves: ["d8h4", "g2g3", "h4d4"].map(String::from).to_vec(),
                endings: vec![],
                checkmate_finish: false,
            },
        ])?;
        let tx = fixture.transaction()?;
        full_line_store::publish(&tx, &exercise)?;
        let card = full_line_store::register_card(&tx, &exercise, "Issued alternate branch")?;
        study_store::issue(&tx, Some((&card, "tactic")))?;
        tx.commit()?;
        let attempt = study_store::state(&fixture)?.unwrap();
        let play = full_line_store::for_review(&fixture, attempt)?.unwrap();
        withheld(save(2u8, "black", root, &["d8h4"]).await?);

        let movement = |step, played: &str| Move {
            dataset: dataset.clone(),
            play,
            step,
            played: Some(played.into()),
        };
        let first = review::move_full_line(
            &mut fixture,
            movement(0, "d8h4"),
            review::FullLineSurface::Study,
        )?;
        assert_eq!(first.view.step, 2);
        assert!(first.view.result.is_none());
        assert_ne!(
            chess::position_id(&chess::position(root)?),
            chess::position_id(&chess::position(&first.view.fen)?)
        );
        withheld(save(3u8, "black", &first.view.fen, &["h4d4"]).await?);
        let (status, saved) = save_visible(4u8, root, "d8h4").await?;
        assert_eq!(
            status,
            StatusCode::OK,
            "the previous position is now available: {saved}"
        );

        let receipt: String = fixture.query_row(
            "SELECT reply FROM lichess_moves WHERE play=?1 AND step=0",
            [play],
            |row| row.get(0),
        )?;
        fixture.execute(
            "UPDATE lichess_moves SET reply=json_set(reply,'$.step',4) WHERE play=?1 AND step=0",
            [play],
        )?;
        let (status, malformed) = save(5u8, "white", "", &["d2d4"]).await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(malformed["code"], study::Conflict::Attempt.code());
        fixture.execute("DELETE FROM lichess_moves WHERE play=?1 AND step=0", [play])?;
        let (status, missing) = save(5u8, "white", "", &["d2d4"]).await?;
        assert_eq!((status, missing), (StatusCode::CONFLICT, malformed));

        // Restore the exact receipt so the terminal move follows the ordinary retained path.
        fixture.execute(
            "INSERT INTO lichess_moves VALUES (?1,0,?2,?3)",
            (
                play,
                serde_json::to_string(&study::AnswerAction::Play("d8h4".into()))?,
                &receipt,
            ),
        )?;
        let finished = review::move_full_line(
            &mut fixture,
            movement(2, "h4d4"),
            review::FullLineSurface::Study,
        )?;
        assert!(finished.view.result.is_some());
        let (status, saved) = save_visible(6u8, &first.view.fen, "h4d4").await?;
        assert_eq!(
            status,
            StatusCode::OK,
            "the finished position is available: {saved}"
        );
        assert!(denied.lock().unwrap().is_empty());
        assert_eq!(
            fixture.query_row("SELECT count(*) FROM gap_save_receipt", [], |row| row
                .get::<_, i64>(0))?,
            2
        );
        Ok::<(), anyhow::Error>(())
    }
    .await;
    server.abort();
    result
}
