use super::*;
use axum::{body::to_bytes, response::IntoResponse};

#[test]
fn apply_receipt_migration_preserves_count_and_rejects_inconsistent_sources() -> Result<()> {
    for (projection, report, expected) in [
        (None, r#"{"reach":{"a":1.0,"b":0.5}}"#, Some(2)),
        (Some(2), r#"{"reach":{"a":1.0,"b":0.5}}"#, Some(2)),
        (Some(3), r#"{"reach":{"a":1.0,"b":0.5}}"#, None),
        (None, r#"{"reach":{"a":1.0,"a":0.5}}"#, None),
        (None, r#"{"reach":[]}"#, None),
    ] {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("coverage-apply-migration.sqlite3");
        let old = Database::predecessor(&path, 77)?;
        old.execute(
            "INSERT INTO coverage_report VALUES ('proof','book',0,'{}',?1)",
            [report],
        )?;
        old.execute("INSERT INTO applied_forecast VALUES ('accepted','proof')", [])?;
        if let Some(cards) = projection {
            old.execute("INSERT INTO coverage_rank_input VALUES ('proof','{}',?1)", [cards])?;
        }
        drop(old);
        let migrated = Database::migrate_games(&path);
        if let Some(cards) = expected {
            migrated?;
            let db = Database::init(&path)?;
            assert_eq!(apply_receipt(&db, "proof", "accepted")?,
                Some(json!({"id":"proof","command":"accepted","cards":cards})));
        } else {
            assert!(migrated.is_err());
            let db = Connection::open(&path)?;
            assert_eq!(Database::version(&db)?, 77);
            assert_eq!(db.query_row(
                "SELECT report FROM applied_forecast WHERE command='accepted'", [], |r| r.get::<_, String>(0),
            )?, "proof");
        }
    }
    Ok(())
}

#[test]
fn predecessor_report_proves_only_its_original_dataset() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let original = Database::init(&directory.path().join("original.sqlite"))?;
    let replacement = Database::init(&directory.path().join("replacement.sqlite"))?;
    let dataset = crate::db::dataset(&original)?;
    let wrong_dataset = crate::db::dataset(&replacement)?;
    assert_ne!(dataset, wrong_dataset);
    let scan = Scan {
        repertoire: "copied-repertoire".into(),
        color: "white".into(),
        variant: None,
        dataset: None,
        route: chess::parse_gap_pgn("1. e4 *")?.main,
        through: 10,
    };
    let revision = 3;
    let id = predecessor_report_id(&dataset, revision, &scan)?;
    let snapshot = serde_json::to_string(&scan)?;
    for db in [&original, &replacement] {
        db.execute(
            "INSERT INTO coverage_report VALUES(?1,?2,?3,?4,'{}')",
            (&id, &scan.repertoire, revision, &snapshot),
        )?;
    }
    assert_eq!(check_command_dataset(&original, None, &id)?, dataset);
    assert!(
        check_command_dataset(&replacement, None, &id)
            .unwrap_err()
            .is::<crate::db::DatasetMismatch>()
    );
    assert!(
        check_command_dataset(&replacement, Some(&dataset), &id)
            .unwrap_err()
            .is::<crate::db::DatasetMismatch>()
    );
    Ok(())
}

#[test]
fn coverage_pages_do_not_read_learning_or_forecast_and_summary_is_current() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("views.sqlite");
    let db = Database::init(&database)?;
    let scan = Scan {
        variant: None,
        dataset: None,
        repertoire: "fixture".into(),
        color: "white".into(),
        through: 10,
        route: chess::Route {
            fen: "fixture".into(),
            moves: vec![],
        },
    };
    let forecast = Forecast {
        model: ForecastModel::Maia3,
        gaps: (0..65)
            .map(|index| Gap {
                variant_owned: false,
                fen: index.to_string(),
                moves: vec![],
                alternate_routes: vec![],
                probability: 0.01,
            })
            .collect(),
        reach: HashMap::new(),
        paths: vec![
            (vec!["first".into()], 0.25),
            (vec!["first".into(), "second".into()], 0.5),
        ],
        ended: 0.0,
        conflict: 0.0,
        unresolved: 0.25,
    };
    db.execute(
        "INSERT INTO coverage_report VALUES('fixture','fixture',0,?1,?2)",
        (
            serde_json::to_string(&scan)?,
            serde_json::to_string(&forecast)?,
        ),
    )?;
    backfill_views(&db)?;
    let gap_reader = Database::read(&database)?;
    allow_gap_page_reads(&gap_reader);
    for (offset, length) in [(0, 30), (29, 30), (60, 5), (65, 0)] {
        let page = page_view(&gap_reader, "fixture", offset, &[], &|| false)?;
        let gaps = page["gaps"].as_array().unwrap();
        assert_eq!(gaps.len(), length);
        for (index, gap) in gaps.iter().enumerate() {
            assert_eq!(gap["fen"], (offset + index).to_string());
        }
    }
    assert_eq!(selected(&gap_reader, "fixture", 64)?.2.fen, "64");
    // The old combined route made this read before returning the page.
    assert!(studied_coverage(&gap_reader, "fixture").is_err());
    assert_eq!(studied_coverage(&db, "fixture")?, 0.0);
    for card in ["first", "second", "unrelated"] {
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                VALUES(?1,'tactic','fixture','white','fixture',?1,'[]')",
            [card],
        )?;
        db.execute("INSERT INTO learning VALUES(?1,1,1,1,10)", [card])?;
        assert_eq!(
            studied_coverage(&db, "fixture")?,
            if card == "first" { 0.25 } else { 0.75 }
        );
    }
    Ok(())
}

#[tokio::test]
async fn scoped_gap_saves_revalidate_retained_base_and_variant_reports() -> Result<()> {
    use axum::http::StatusCode;
    use std::sync::Arc;
    for linked in [false, true] {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("scoped-gap.sqlite");
        let db = Database::init(&path)?;
        let dataset = crate::db::dataset(&db)?;
        let route = |pgn| -> Result<chess::Route> { Ok(chess::parse_gap_pgn(pgn)?.main) };
        let base = catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Base".into(), color: "white".into(), start_at: 0,
            route: route("1. e4")?,
        }, None)?;
        let variant = linked.then(|| "linked".to_owned());
        if linked {
            db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('linked',?1,'white','Linked')", [&base])?;
        }
        let scan = Scan { repertoire: base.clone(), color: "white".into(), variant: variant.clone(), dataset: None,
            route: chess::Route { fen: STARTING_FEN.into(), moves: vec![] }, through: 10 };
        let revision = revision(&db, &base)?;
        let base_id = base_report_id(&dataset, revision, &scan)?;
        let basis = variant.as_ref().map(|id| crate::opening_variants::basis(&db, &base, "white", id)).transpose()?;
        let id = match &basis { Some(basis) => variant_report_id(&base_id, basis)?, None => base_id };
        let gaps = ["1. e4 e5", "1. e4 c5", "1. e4 d5"].into_iter().map(|pgn| -> Result<Gap> {
            let lead = route(pgn)?;
            Ok(Gap { fen: chess::fen(&chess::board_at(&lead, lead.moves.len())?), variant_owned: false,
                moves: lead.moves, alternate_routes: vec![], probability: 0.5 })
        }).collect::<Result<Vec<_>>>()?;
        let forecast = Forecast { model: ForecastModel::Maia3, gaps, reach: HashMap::new(), paths: vec![],
            ended: 0.0, conflict: 0.0, unresolved: 0.0 };
        db.execute("INSERT INTO coverage_report VALUES(?1,?2,?3,?4,?5)",
            (&id, &base, revision, serde_json::to_string(&scan)?, serde_json::to_string(&forecast)?))?;
        if let Some(basis) = &basis {
            db.execute("INSERT INTO coverage_variant_report VALUES(?1,'linked',?2,?3)", (&id, basis.lines, basis.variant))?;
        }
        Projection::prepare(&forecast)?.insert(&db, &id)?;
        let writer = crate::writer::Writer::start(db, None)?;
        let app = Arc::new(crate::application::Runtime::new(path.clone(), writer.clone(), None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server = tokio::spawn(axum::serve(listener, crate::router(directory.path(), port, app)).into_future());
        let result = async {
            let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(5)).build()?;
            let inspect = async |ordinal: usize| -> Result<Value> {
                let reply = client.get(format!("http://127.0.0.1:{port}/api/coverage/{id}/gap"))
                    .query(&[("dataset", dataset.clone()), ("ordinal", ordinal.to_string())]).send().await?;
                assert_eq!(reply.status(), StatusCode::OK);
                Ok(reply.json().await?)
            };
            let preview_and_save = async |ordinal: usize, pgn: &str| -> Result<(Value, Value)> {
                let draft = if linked { json!({"address":{"kind":"gap","report":id,"gap":ordinal},"pgn":pgn}) }
                    else { json!({"report":id,"gap":ordinal,"pgn":pgn,"anchor":"recorded_lead_in"}) };
                let prefix = if linked { "variants/" } else { "" };
                let mut preview = draft.clone();
                preview["dataset"] = json!(dataset);
                let response = client.post(format!("http://127.0.0.1:{port}/api/coverage/{prefix}preview")).json(&preview).send().await?;
                let status = response.status();
                let prepared: Value = response.json().await?;
                assert_eq!(status, StatusCode::OK, "{linked}: {prepared}");
                let payload = json!({"dataset":dataset,"draft":draft,"command":prepared["command"],"atomic":true});
                let response = client.post(format!("http://127.0.0.1:{port}/api/coverage/{prefix}save")).json(&payload).send().await?;
                let status = response.status();
                let accepted: Value = response.json().await?;
                assert_eq!(status, StatusCode::OK, "{linked}: {accepted}");
                Ok((payload, accepted))
            };
            assert_eq!(inspect(0).await?["status"], "ready");
            // Prepare a genuinely over-budget continuation against the fresh report,
            // then change only a different gap before confirming that batch.
            let reviewed_batch = if !linked {
                let alternatives = ["Nf6", "Na6", "Nh6", "a6", "a5", "b6", "b5", "d6", "d5",
                    "e6", "e5", "f6", "f5", "g6", "g5", "h6", "h5", "Qc7", "Qb6", "Qa5"];
                let mut pgn = "1. e4 c5 2. Nc3 Nc6".to_owned();
                for movement in alternatives { pgn.push_str(&format!(" (2... {movement} 3. Nf3)")); }
                pgn.push_str(" 3. Nf3");
                let draft = json!({"report":id,"gap":1,"pgn":pgn,"anchor":"recorded_lead_in"});
                let mut preview = draft.clone();
                preview["dataset"] = json!(dataset);
                let response = client.post(format!("http://127.0.0.1:{port}/api/coverage/preview")).json(&preview).send().await?;
                let status = response.status();
                let prepared: Value = response.json().await?;
                assert_eq!(status, StatusCode::OK, "{prepared}");
                assert_eq!(prepared["batched"], true, "{prepared}");
                Some(json!({"dataset":dataset,"draft":draft,"command":prepared["command"]}))
            } else { None };
            let (first, receipt) = preview_and_save(0, "1. e4 e5 2. Nf3").await?;
            assert_eq!(inspect(0).await?["status"], "stale");
            assert_eq!(inspect(1).await?["status"], "ready");
            if let Some(batch) = reviewed_batch {
                for _ in 0..2 {
                    let response = client.post(format!("http://127.0.0.1:{port}/api/coverage/save"))
                        .json(&batch).send().await?;
                    let status = response.status();
                    let body: Value = response.json().await?;
                    assert_eq!(status, StatusCode::CONFLICT, "{body}");
                    assert_eq!(body["code"], "stale_gap");
                }
                let read = Database::read(&path)?;
                let command = batch["command"].as_str().unwrap();
                let checkpoints: usize = read.query_row("SELECT count(*) FROM gap_batch WHERE command=?1", [command], |row| row.get(0))?;
                let receipts: usize = read.query_row("SELECT count(*) FROM gap_save_receipt WHERE command=?1", [command], |row| row.get(0))?;
                assert_eq!((checkpoints, receipts), (0, 0));
                assert_eq!(inspect(1).await?["status"], "ready");
            }
            // No new forecast was prepared. The old address still authorizes a current gap.
            let (_, _) = preview_and_save(1, "1. e4 c5 2. Nc3").await?;
            assert_eq!(inspect(1).await?["status"], "stale");
            let prefix = if linked { "variants/" } else { "" };
            let replay: Value = client.post(format!("http://127.0.0.1:{port}/api/coverage/{prefix}save"))
                .json(&first).send().await?.json().await?;
            assert_eq!(replay, receipt);
            if linked {
                // A retained private override may lose its base witness after publication.
                // The selected gap must never expose the unrelated override's move or FEN.
                let draft = json!({"address":{"kind":"gap","report":id,"gap":2},"pgn":"1. e4 d5 2. exd5"});
                let mut preview = draft.clone();
                preview["dataset"] = json!(dataset);
                let url = format!("http://127.0.0.1:{port}/api/coverage/variants/preview");
                let prepared: Value = client.post(&url).json(&preview).send().await?.error_for_status()?.json().await?;
                let hidden = route("1. d4 d5 2. c4")?;
                let hidden_fen = chess::fen(&chess::board_at(&hidden, 2)?);
                writer.foreground(move |db| crate::opening_variants::insert_line(db, "linked", &crate::opening_variants::Line {
                    route: hidden, start_at: 2, replaces: true,
                })).await?;
                let checked = client.get(format!("http://127.0.0.1:{port}/api/coverage/{id}/gap"))
                    .query(&[("dataset", dataset.clone()), ("ordinal", "2".to_owned())]).send().await?;
                let prepared_again = client.post(&url).json(&preview).send().await?;
                let unaccepted = json!({"dataset":dataset,"draft":draft,"command":prepared["command"]});
                let confirmed = client.post(format!("http://127.0.0.1:{port}/api/coverage/variants/save"))
                    .json(&unaccepted).send().await?;
                for response in [checked, prepared_again, confirmed] {
                    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                    let body = response.text().await?;
                    assert!(!body.contains(&hidden_fen) && !body.contains("c2c4"), "private variant diagnostic disclosed: {body}");
                    let error: Value = serde_json::from_str(&body)?;
                    assert_eq!(error["code"], "view_unavailable");
                }
            }
            let connection = Database::read(&path)?;
            let reports: usize = connection.query_row("SELECT count(*) FROM coverage_report", [], |row| row.get(0))?;
            assert_eq!(reports, 1);
            Ok::<_, anyhow::Error>(())
        }.await;
        server.abort();
        result?;
    }
    Ok(())
}

#[tokio::test]
async fn routed_coverage_withholds_retained_answers_and_preserves_unrelated_reports() -> Result<()> {
    use axum::http::StatusCode;
    use std::sync::Arc;

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("coverage-disclosure.sqlite");
    let db = Database::init(&path)?;
    let dataset = crate::db::dataset(&db)?;
    let route = |pgn| -> Result<chess::Route> { Ok(chess::parse_gap_pgn(pgn)?.main) };
    let protected = route("1. e4 c5 2. Nf3 Nc6")?;
    let position = chess::fen(&chess::board_at(&protected, protected.moves.len())?);
    let protected_id = chess::position_id(&chess::position(&position)?);
    let book = catalog::save_opening(&db, &catalog::OpeningInput {
        name: "Sicilian".into(), color: "white".into(), start_at: 0,
        route: route("1. e4 c5 2. Nf3 Nc6 3. Nc3 Nf6 4. Bb5")?,
    }, None)?;
    catalog::save_opening(&db, &catalog::OpeningInput {
        name: "Other line".into(), color: "white".into(), start_at: 0,
        route: route("1. e4 c5 2. Nf3 d6 3. d4")?,
    }, Some(&book))?;
    catalog::save_opening(&db, &catalog::OpeningInput {
        name: "Flexible Sicilian".into(), color: "white".into(), start_at: 0,
        route: route("1. e4 c5 2. Nf3 e6 3. Nc3")?,
    }, Some(&book))?;
    let seed = |lead: chess::Route, moves: Vec<String>, alternatives: Vec<Vec<String>>, through: u32, legacy: bool| -> Result<String> {
        let scan = Scan {
            repertoire: book.clone(), color: "white".into(), variant: None,
            dataset: None, route: lead, through,
        };
        let rev = revision(&db, &book)?;
        let id = if legacy { predecessor_report_id(&dataset, rev, &scan)? } else { base_report_id(&dataset, rev, &scan)? };
        let mut end = scan.route.clone();
        end.moves.extend(moves.iter().cloned());
        let gap = serde_json::from_value(json!({
            "fen": chess::fen(&chess::board_at(&end, end.moves.len())?),
            "moves":moves,"alternate_routes":alternatives,"probability":1.0,
        }))?;
        let forecast = Forecast {
            model: ForecastModel::Maia3, gaps: vec![gap], reach: HashMap::new(),
            paths: vec![], ended: 0.0, conflict: 0.0, unresolved: 0.0,
        };
        db.execute("INSERT INTO coverage_report VALUES(?1,?2,?3,?4,?5)",
            (&id, &book, rev, serde_json::to_string(&scan)?, serde_json::to_string(&forecast)?))?;
        Projection::prepare(&forecast)?.insert(&db, &id)?;
        Ok(id)
    };
    let review = seed(protected.clone(), vec![], vec![], 4, false)?;
    let crosses = seed(protected, vec!["b1c3".into(), "g8f6".into()], vec![], 5, false)?;
    let unrelated = seed(route("1. e4 c5 2. Nf3 d6")?, vec![], vec![], 4, false)?;
    let anchor = route("1. e4 c5")?;
    let representative = route("1. e4 c5 2. Nf3 e6 3. Nc3 Nc6")?;
    let alternative = route("1. e4 c5 2. Nf3 Nc6 3. Nc3 e6")?;
    assert_eq!(
        chess::position_id(&chess::board_at(&representative, representative.moves.len())?),
        chess::position_id(&chess::board_at(&alternative, alternative.moves.len())?),
    );
    let suffix = representative.moves[anchor.moves.len()..].to_vec();
    let transposed = seed(anchor.clone(), suffix.clone(), vec![alternative.moves[anchor.moves.len()..].to_vec()], 6, false)?;
    let legacy = seed(anchor, suffix, vec![], 6, true)?;
    let known_single = seed(route("1. e4 c5 2. Nf3 e6")?, representative.moves[4..].to_vec(), vec![], 6, false)?;
    let draft = json!({"report":review,"gap":0,"pgn":"1. e4 c5 2. Nf3 Nc6 3. c3"});
    let receipt_key = chess::id(&["gap-save-v1", &serde_json::to_string(
        &serde_json::from_value::<crate::gap_edit::Draft>(draft.clone())?,
    )?]);
    let receipt = json!({"command":receipt_key,"lines":["already accepted"]});
    crate::opening_replacement::record_receipt(&db, &receipt_key, &receipt)?;

    let app = Arc::new(crate::application::Runtime::new(
        path.clone(), crate::writer::Writer::start(db, None)?, None,
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(axum::serve(listener, crate::router(directory.path(), port, app)).into_future());
    let result = async {
        let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(4)).build()?;
        let request = async |tail: &str, payload: Option<Value>| -> Result<(StatusCode, Value)> {
            let url = format!("http://127.0.0.1:{port}/api/coverage/{tail}");
            let req = match payload {
                Some(body) => client.post(url).json(&body),
                None => client.get(url),
            };
            let result = req.send().await?;
            Ok((result.status(), result.json().await?))
        };
        let inspect = async |fen: &str| -> Result<(StatusCode, Value)> {
            let response = client.post(format!("http://127.0.0.1:{port}/api/openings/similar-moves"))
                .json(&json!({"dataset":dataset,"fen":fen,"repertoire_id":book,"color":"white"})).send().await?;
            Ok((response.status(), response.json().await?))
        };
        let retired = client.post(format!("http://127.0.0.1:{port}/api/coverage/gaps/review"))
            .json(&json!({"report":review,"gap":0})).send().await?;
        assert_eq!(retired.status(), StatusCode::NOT_FOUND);
        let review_page = format!("{review}/gaps");
        let crossing_page = format!("{crosses}/gaps");
        let unrelated_page = format!("{unrelated}/gaps");
        let transposed_page = format!("{transposed}/gaps");
        let legacy_page = format!("{legacy}/gaps");
        let single_page = format!("{known_single}/gaps");
        let correction = json!({"draft":draft,"position":protected_id});
        let (status, opening) = request(&crossing_page, None).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(opening["gaps"][0]["moves"], json!(["b1c3", "g8f6"]));
        let visible = request(&transposed_page, None).await?.1;
        assert_eq!(visible["gaps"][0]["moves"], json!(["g1f3", "e7e6", "b1c3", "b8c6"]));
        assert_eq!(visible["gaps"][0]["probability"], 1.0);
        assert!(visible["gaps"][0].get("alternate_routes").is_none());
        assert!(request(&legacy_page, None).await?.1["gaps"].is_array());
        assert_eq!(inspect(&position).await?.1["coverage"]["first_move"], "b1c3");
        assert_eq!(request("preview", Some(draft.clone())).await?.1["conflicts"][0]["saved"]["movement"], "b1c3");
        assert!(request("correct", Some(correction.clone())).await?.1["pgn"].as_str().unwrap().contains("Nc3"));

        let mut fixture = Database::open(&path)?;
        let tx = fixture.transaction()?;
        let tactic = chess::Route { fen: position.clone(), moves: vec!["b1c3".into()] };
        let puzzle = catalog::apply_authored_tactic(&tx, &catalog::prepare_tactic(catalog::TacticInput {
            name: "Blind fixture", route: &tactic, answers: &tactic.moves, source: None,
        })?, None)?;
        crate::tactic_capture::bind_solution(&tx, &puzzle)?;
        crate::study_store::issue(&tx, Some((&puzzle.id, "tactic")))?;
        tx.commit()?;

        let hidden = request(&crossing_page, None).await?;
        let protected_basis = hidden.1["disclosure_basis"].as_str().unwrap().to_owned();
        assert_eq!(hidden, (StatusCode::OK, json!({
            "id":crosses,"dataset":dataset,"verified_dataset":dataset,"withheld":true,
            "disclosure_basis":protected_basis,
        })));
        for (page, id) in [(&transposed_page, &transposed), (&legacy_page, &legacy)] {
            assert_eq!(request(page, None).await?, (StatusCode::OK, json!({
                "id":id,"dataset":dataset,"verified_dataset":dataset,"withheld":true,
                "disclosure_basis":protected_basis,
            })));
        }
        assert_eq!(request(&single_page, None).await?.1["gaps"][0]["probability"], 1.0);
        assert_ne!(opening["disclosure_basis"], protected_basis);
        for report in [&review, &crosses, &transposed, &legacy] {
            let tail = format!("{report}/gap?dataset={dataset}&ordinal=0");
            let checked = request(&tail, None).await?;
            assert_eq!(checked.0, StatusCode::OK);
            assert_eq!(checked.1["status"], "withheld");
            assert_eq!(checked.1["disclosure_basis"], protected_basis);
        }
        let tail = format!("{unrelated}/gap?dataset={dataset}&ordinal=0");
        assert_eq!(request(&tail, None).await?.1["status"], "ready");
        assert_eq!(request(&review_page, None).await?.1["gaps"][0]["moves"], json!([]),
            "stopping at the position never names its reply");
        let (status, evidence) = inspect(&position).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(evidence, json!({"status":"withheld"}));
        let mut matching = draft.clone();
        matching["pgn"] = json!("1. e4 c5 2. Nf3 Nc6 3. Nc3");
        let blocked = request("preview", Some(draft.clone())).await?;
        assert!(!blocked.0.is_success());
        assert_eq!(blocked.1["error"], crate::study_disclosure::OpeningAnswerWithheld.to_string());
        assert_eq!(request("preview", Some(matching)).await?, blocked);
        assert_eq!(request("correct", Some(correction)).await?, blocked);
        let other = route("1. e4 c5 2. Nf3 d6")?;
        let other_fen = chess::fen(&chess::board_at(&other, other.moves.len())?);
        assert_eq!(inspect(&other_fen).await?.1["coverage"]["first_move"], "d2d4");
        let unaffected_page = request(&unrelated_page, None).await?.1;
        assert!(unaffected_page["gaps"].is_array());
        assert_eq!(unaffected_page["disclosure_basis"], protected_basis,
            "even an unaffected page cannot extend previously disclosed page sets");
        let unrelated_draft = json!({"report":unrelated,"gap":0,"pgn":"1. e4 c5 2. Nf3 d6 3. d4"});
        assert_eq!(request("preview", Some(unrelated_draft)).await?.1["responses"][0]["status"], "existing");
        assert_eq!(request("save", Some(json!({"draft":draft,"command":receipt_key,"dataset":dataset}))).await?,
            (StatusCode::OK, receipt));
        Ok(())
    }.await;
    server.abort();
    result
}

#[tokio::test]
async fn old_report_preserves_commands_but_cannot_set_a_new_order() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("tempo.sqlite3");
    let mut c = Database::init(&database)?;
    let start = chess::position("")?;
    let scan = Scan {
        variant: None,
        dataset: None,
        repertoire: catalog::save_opening(
            &c,
            &catalog::OpeningInput {
                name: "Test opening".into(),
                color: "white".into(),
                route: chess::Route {
                    fen: chess::fen(&start),
                    moves: vec!["e2e4".into()],
                },
                start_at: 0,
            },
            None,
        )?,
        color: "white".into(),
        route: chess::Route {
            fen: chess::fen(&start),
            moves: vec![],
        },
        through: 2,
    };
    crate::queue_store::seed_batch(&mut c)?;
    let revision = revision(&c, &scan.repertoire)?;
    let mut gap = start.clone();
    for movement in ["e2e4", "e7e5"] {
        use pgn_reader::shakmaty::Position;
        let played = chess::parse_move(&gap, movement)?;
        gap.play_unchecked(played);
    }
    let card: String = c.query_row("SELECT id FROM cards WHERE kind='opening'", [], |row| {
        row.get(0)
    })?;
    let mut report = json!({
        "gaps": [{"fen":chess::fen(&gap), "moves":["e2e4","e7e5"],"probability":1.0}],
        "reach": {card.clone(): 1.0}, "paths":[], "ended":0., "conflict":0., "unresolved":0.
    });
    for id in ["old", "new"] {
        if id == "new" {
            report["model"] = json!(CURRENT_MODEL);
        }
        c.execute(
            "INSERT INTO coverage_report VALUES (?1,?2,?3,?4,?5)",
            (
                id,
                &scan.repertoire,
                revision,
                serde_json::to_string(&scan)?,
                report.to_string(),
            ),
        )?;
    }

    backfill_views(&c)?;
    c.execute("INSERT INTO coverage_rank_input SELECT id,json_extract(report,'$.reach'),1 FROM coverage_report", [])?;
    let accepted = "11111111-1111-4111-8111-111111111111";
    let next = "22222222-2222-4222-8222-222222222222";
    c.execute("INSERT INTO applied_forecast VALUES (?1,'old',1)", [accepted])?;
    let dataset = crate::db::dataset(&c)?;
    let wrong = Database::init(&directory.path().join("wrong.sqlite3"))?;
    wrong.execute(
        "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES(?1,'tactic','Copied row','white',?2,?1,'[]')",
        (&card, chess::fen(&start)),
    )?;
    assert_eq!(
        wrong.execute(
            "UPDATE prepared_queue SET rank_a=7 WHERE card_id=?1",
            [&card]
        )?,
        1
    );
    let wrong_writes = wrong.total_changes();
    let wrong_writer = crate::writer::Writer::start(wrong, None)?;
    let error = apply(
        database.clone(),
        wrong_writer.clone(),
        "new".into(),
        Apply {
            dataset: Some(dataset.clone()),
            command: next.into(),
        },
    )
    .await
    .expect_err("a mismatched writer staged Coverage ranks");
    assert!(error.0.is::<crate::db::DatasetMismatch>(), "{:#}", error.0);
    let after = wrong_writer
        .submit_before(
            false,
            std::time::Instant::now() + std::time::Duration::from_secs(2),
            None,
            |db| Ok(db.total_changes()),
        )?
        .wait()
        .await?;
    assert_eq!(after, wrong_writes);
    let app = std::sync::Arc::new(crate::Runtime::new(
        database.clone(),
        crate::writer::Writer::start(c, None)?,
        Some(crate::uploads::Staging::start(&database)?),
    ));
    let order = |id: &str, command: &str| {
        crate::http_analysis::apply_coverage(
            State(axum::extract::FromRef::from_ref(&app)),
            Path(id.into()),
            Json(Apply {
                dataset: Some(dataset.clone()),
                command: command.into(),
            }),
        )
    };
    for (id, superseded) in [("old", true), ("new", false)] {
        let response = crate::http_analysis::coverage_gaps(
            State(axum::extract::FromRef::from_ref(&app)),
            Path(id.into()),
            axum::extract::Query(Page::default()),
        )
        .await
        .map_err(|error| error.0)?;
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 65_536).await?)?;
        assert_eq!(body["model_superseded"], superseded);
        assert_eq!(body["stale"], false);
    }
    let optional_reads = crate::optional_read::hold_optional_projections(&database).await?;
    let replay = order("old", accepted).await.map_err(|error| error.0)?;
    assert_eq!(replay["command"], accepted);
    let rejected = order("old", next)
        .await
        .expect_err("old report accepted")
        .into_response();
    assert_eq!(rejected.status(), axum::http::StatusCode::CONFLICT);
    let body: Value = serde_json::from_slice(&to_bytes(rejected.into_body(), 65_536).await?)?;
    assert_eq!(body["code"], "coverage_model_superseded");
    let applied = order("new", next).await.map_err(|error| error.0)?;
    assert_eq!(applied["cards"], 1);

    // Lose the rank projection after the accepted transaction. A real
    // HTTP replay must recover the addressed receipt even with the
    // single staging slot held, and must produce no writer changes.
    let held_apply = APPLY.try_acquire()?;
    Database::open(&database)?.execute_batch("DROP TABLE coverage_rank_input")?;
    let writer_changes = |app: &crate::Runtime| app.test_writer().submit(false, |db| Ok(db.total_changes()));
    let before_replay = writer_changes(&app)?.wait().await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let routes = crate::router(directory.path(), port, app.clone());
    let server = tokio::spawn(async move { axum::serve(listener, routes).await });
    let replay = reqwest::Client::builder().timeout(std::time::Duration::from_secs(2)).build()?
        .post(format!("http://127.0.0.1:{port}/api/coverage/new/apply"))
        .json(&json!({"command":next,"dataset":dataset}))
        .send().await;
    server.abort();
    assert_eq!(replay?.error_for_status()?.json::<Value>().await?, applied.0);
    assert_eq!(writer_changes(&app)?.wait().await?, before_replay);
    drop(optional_reads);
    drop(held_apply);

    let draft = json!({"report":"old","gap":0,"pgn":"1. e4 e5 2. Nf3"});
    let preview = crate::http_analysis::preview_gap_edit(
        State(axum::extract::FromRef::from_ref(&app)),
        Json(serde_json::from_value(draft.clone())?),
    )
    .await
    .map_err(|error| error.0)?;
    let save = json!({"draft":draft,"command":preview["command"],"dataset":dataset});
    let submit = || {
        crate::http_analysis::save_gap(
            State(axum::extract::FromRef::from_ref(&app)),
            Json(serde_json::from_value(save.clone()).unwrap()),
        )
    };
    let receipt = submit().await.map_err(|error| error.0)?;
    assert_eq!(submit().await.map_err(|error| error.0)?.0, receipt.0);
    let c = Database::read(&database)?;
    let receipts: i64 = c.query_row("SELECT count(*) FROM gap_save_receipt", [], |row| {
        row.get(0)
    })?;
    assert_eq!(receipts, 1);
    Ok(())
}
