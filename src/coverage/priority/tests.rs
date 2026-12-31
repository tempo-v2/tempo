use super::*;

#[test]
fn a_combined_address_loses_authority_when_another_repertoire_fills_the_gap() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Database::init(&dir.path().join("obsolete-gap.sqlite3"))?;
    let save = |label: &str, pgn: &str, destination: Option<&str>| -> Result<String> {
        catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: label.into(),
                color: "white".into(),
                route: chess::parse_gap_pgn(pgn)?.main,
                start_at: 0,
            },
            destination,
        )
    };
    let first = save("Italian", "1. e4 e5 2. Nf3", None)?;
    let second = save("Queen pawn", "1. d4 d5 2. c4", None)?;
    let lead_in = chess::parse_gap_pgn("1. e4 c5")?.main;
    let position = chess::position_id(&chess::board_at(&lead_in, 2)?);
    let mut row = RankedGap::combined(GapEvidence {
        position,
        color: "white".into(),
        maia: Some(0.12),
        encounters: None,
        weighted: 0.,
        exposure: 0.,
        last_played: None,
        games: None,
        forecast_incomplete: false,
        proof: Some(BTreeSet::new()),
        route: lead_in,
        destination: None,
        destinations: Vec::new(),
        variant_witnesses: Vec::new(),
    });
    row.authority = Some(AuthoringBasis::capture(&db)?);
    db.execute("INSERT INTO priority_gap_stage(generation,next_ordinal,published) VALUES('snapshot',1,1)", [])?;
    db.execute(
        "INSERT INTO priority_gap_row VALUES('snapshot',0,?1)",
        [serde_json::to_string(&row)?],
    )?;
    assert!(selected(&db, "snapshot", 0, &second, &|| false).is_ok());
    let before_c5 = chess::parse_gap_pgn("1. e4")?.main;
    db.execute(
        "INSERT INTO coverage_exclusion VALUES('white',?1,'c7c5',?2,?3,1,1)",
        (
            chess::position_id(&chess::board_at(&before_c5, 1)?),
            &first,
            serde_json::to_string(&before_c5)?,
        ),
    )?;
    let mut legacy = serde_json::to_value(&row)?;
    legacy["authority"] = serde_json::to_value(AuthoringBasis::capture(&db)?)?;
    legacy.as_object_mut().unwrap().remove("archive_input");
    db.execute(
        "UPDATE priority_gap_row SET payload=?1 WHERE generation='snapshot'",
        [legacy.to_string()],
    )?;
    assert!(
        selected(&db, "snapshot", 0, &second, &|| false)
            .is_err_and(|e| e.is::<catalog::Stale>())
    );
    db.execute(
        "UPDATE priority_gap_row SET payload=?1 WHERE generation='snapshot'",
        [serde_json::to_string(&row)?],
    )?;
    db.execute(
        "UPDATE coverage_exclusion_revision SET revision=revision+1",
        [],
    )?;
    assert!(
        selected(&db, "snapshot", 0, &second, &|| false)
            .is_err_and(|e| e.is::<catalog::Stale>())
    );
    db.execute("DELETE FROM coverage_exclusion WHERE target=?1", [&first])?;
    let unrelated = catalog::OpeningInput {
        name: "Other color".into(),
        color: "black".into(),
        start_at: 1,
        route: chess::parse_gap_pgn("1. c4 e5")?.main,
    };
    catalog::save_opening(&db, &unrelated, None)?;
    db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('queen-variant',?1,'white','Queen variant')", [&second])?;
    crate::opening_variants::insert_line(
        &db,
        "queen-variant",
        &crate::opening_variants::Line {
            route: chess::parse_gap_pgn("1. d4 d5 2. Nf3")?.main,
            start_at: 2,
            replaces: true,
        },
    )?;
    // This old ranking row is usable after an unrelated edit, even with
    // neither report preparation nor archive/model evidence available.
    db.authorizer(Some(
        |context: rusqlite::hooks::AuthContext<'_>| match context.action {
            rusqlite::hooks::AuthAction::Read {
                table_name,
                column_name,
                ..
            } if matches!(
                table_name,
                "games" | "coverage_report" | "priority_gap_head"
            ) || (table_name == "opening_variant_line" && column_name == "route") =>
            {
                rusqlite::hooks::Authorization::Deny
            }
            _ => rusqlite::hooks::Authorization::Allow,
        },
    ));
    assert!(selected(&db, "snapshot", 0, &second, &|| false).is_ok());
    db.authorizer(
        None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>,
    );
    let continuation = catalog::OpeningInput {
        name: "Against the Sicilian".into(),
        color: "white".into(),
        start_at: 2,
        route: chess::parse_gap_pgn("1. e4 c5 2. Nf3")?.main,
    };
    catalog::save_opening(&db, &continuation, Some(&first))?;
    assert!(
        matches!(selected(&db, "snapshot", 0, &second, &|| false), Err(error) if error.is::<catalog::Stale>())
    );
    Ok(())
}

#[tokio::test]
async fn retired_priority_generation_rejects_fresh_use_and_replays_an_accepted_save()
-> Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("retained-horizon.sqlite");
    let db = Database::init(&path)?;
    let fen = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
    let root = Route {
        fen: fen.into(),
        moves: vec!["e2e4".into()],
    };
    let repertoire = catalog::save_opening(
        &db,
        &catalog::OpeningInput {
            name: "White from ten".into(),
            color: "white".into(),
            start_at: 0,
            route: root.clone(),
        },
        None,
    )?;
    let mut lead_in = root;
    lead_in.moves.push("c7c5".into());
    let position = chess::position_id(&chess::board_at(&lead_in, 2)?);
    let row = json!({"position":position,"color":"white","score":1.0,"maia":null,"encounters":1,
        "reached_anchor":1,"distinct_games":1,"provisional":true,"proof":[]});
    db.execute("INSERT INTO priority_gap_stage(generation,next_ordinal,published) VALUES('retained',1,1)", [])?;
    db.execute(
        "INSERT INTO priority_gap_row VALUES('retained',0,?1)",
        [serde_json::to_string(&row)?],
    )?;
    let dataset = db::dataset(&db)?;
    let draft = json!({"report":"retained","gap":0,"priority_repertoire":repertoire,
        "pgn":format!("[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. e4 c5 2. Nf3 *")});
    let command = chess::id(&[
        "gap-save-v1",
        &serde_json::to_string(&serde_json::from_value::<crate::gap_edit::Draft>(
            draft.clone(),
        )?)?,
    ]);
    let receipt = json!({"command":command,"lines":["accepted line"]});
    crate::opening_replacement::record_receipt(&db, &command, &receipt)?;
    let writer = writer::Writer::start(Database::open(&path)?, None)?;
    let mut fresh = Vec::new();
    fresh.push(matches!(inspect(path.clone(), Address {
        dataset: dataset.clone(), generation: "retained".into(), ordinal: 0,
    }, |_| Ok(vec![])).await, Err(error) if error.0.is::<catalog::Stale>()));
    let (stop, _) = tokio::sync::watch::channel(false);
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
    fresh.push(
        matches!(crate::gap_edit::preview(path.clone(), slots.clone(), stop, crate::gap_edit::ReadAdmission::preview()?,
        serde_json::from_value(draft.clone())?, |_| Ok(vec![])).await,
        Err(error) if error.0.is::<catalog::Stale>()),
    );
    let replay = crate::gap_edit::save(
        path,
        writer,
        slots,
        serde_json::from_value(json!({"dataset":dataset,"command":command,"draft":draft}))?,
        |_| Ok(vec![]),
    )
    .await
    .map_err(|error| error.0)?;
    assert_eq!(replay.0, receipt);
    assert_eq!(
        fresh,
        [true, true],
        "retained inspect and preview must each be stale"
    );
    Ok(())
}

fn stage_gap(db: &Connection, generation: &str, route: &Route) -> Result<()> {
    let forecast = json!({
        "model":super::super::CURRENT_MODEL,
        "sides":{
            "white":{"totals":{"covered":0.,"open":1.,"outside":0.,"ended":0.,"unresolved":0.},
                "gaps":[{"moves":route.moves,"probability":1.}]},
            "black":{"totals":{"covered":0.,"open":0.,"outside":0.,"ended":1.,"unresolved":0.},"gaps":[]}
        }
    });
    let model = combined::ModelReport::decode(&serde_json::to_vec(&forecast)?)?;
    let (mut gaps, _) = combined::projection(
        combined::capture(db, &|| false)?,
        Some(model),
        None,
        &|| false,
    )?;
    assert_eq!(gaps.len(), 1);
    let mut row = RankedGap::combined(gaps.remove(0));
    row.authority = Some(AuthoringBasis::capture(db)?);
    db.execute(
        "INSERT INTO priority_gap_stage(generation,next_ordinal,published) VALUES(?1,1,1)",
        [generation],
    )?;
    db.execute(
        "INSERT INTO priority_gap_row VALUES(?1,0,?2)",
        (generation, serde_json::to_string(&row)?),
    )?;
    Ok(())
}

#[tokio::test]
async fn retained_gap_accepts_another_variant_after_scoped_exclusion() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("variant-gap.sqlite3");
    let db = Database::init(&path)?;
    let base = catalog::save_opening(
        &db,
        &catalog::OpeningInput {
            name: "Queen pawn".into(),
            color: "white".into(),
            route: chess::parse_gap_pgn("1. d4 d5 2. c4")?.main,
            start_at: 0,
        },
        None,
    )?;
    let before = chess::parse_gap_pgn("1. e4")?.main;
    let after = chess::parse_gap_pgn("1. e4 c5")?.main;
    for id in ["a", "b"] {
        db.execute(
            "INSERT INTO opening_variant(id,base,color,name) VALUES(?1,?2,'white',?1)",
            (id, &base),
        )?;
        crate::opening_variants::insert_line(
            &db,
            id,
            &crate::opening_variants::Line {
                route: before.clone(),
                start_at: 0,
                replaces: true,
            },
        )?;
    }
    let mark = |target: &str| -> Result<()> {
        db.execute(
            "INSERT INTO coverage_exclusion VALUES('white',?1,'c7c5',?2,?3,1,1)",
            (
                chess::position_id(&chess::board_at(&before, 1)?),
                target,
                serde_json::to_string(&before)?,
            ),
        )?;
        db.execute(
            "UPDATE coverage_exclusion_revision SET revision=revision+1",
            [],
        )?;
        Ok(())
    };
    let dataset = db::dataset(&db)?;
    let inspect_status = |generation: &'static str| {
        let address = Address {
            dataset: dataset.clone(),
            generation: generation.into(),
            ordinal: 0,
        };
        let path = path.clone();
        async move {
            let response = inspect(path, address, |_| Ok(vec![]))
                .await
                .map_err(|error| error.0)?;
            let body: Value = serde_json::from_slice(
                &axum::body::to_bytes(response.into_body(), 128 * 1024).await?,
            )?;
            Ok::<_, anyhow::Error>(body["status"].clone())
        }
    };
    stage_gap(&db, "before", &after)?;
    mark("a")?;
    stage_gap(&db, "after", &after)?;
    catalog::save_opening(
        &db,
        &catalog::OpeningInput {
            name: "Other color".into(),
            color: "black".into(),
            route: chess::parse_gap_pgn("1. c4 e5")?.main,
            start_at: 1,
        },
        None,
    )?;
    for generation in ["before", "after"] {
        assert_eq!(inspect_status(generation).await?, "ready");
        selected(&db, generation, 0, "b", &|| false)?;
        assert!(
            selected(&db, generation, 0, "a", &|| false)
                .is_err_and(|e| e.is::<catalog::Stale>())
        );
    }
    mark("b")?;
    for generation in ["before", "after"] {
        assert_eq!(inspect_status(generation).await?, "stale");
        assert!(
            selected(&db, generation, 0, &base, &|| false)
                .is_err_and(|e| e.is::<catalog::Stale>())
        );
    }
    Ok(())
}

#[tokio::test]
async fn priority_save_settles_changed_destinations_and_recovers_exact_receipts() -> Result<()>
{
    let fixture = [
        ("accepted", "e5", "Nc6"),
        ("marked", "c5", "d6"),
        ("deleted", "e6", "d5"),
    ];
    let mut failures = Vec::new();
    for linked in [false, true] {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("priority-save.sqlite");
        let db = Database::init(&path)?;
        let mut base = None;
        for (_, first, second) in fixture {
            let input = catalog::OpeningInput {
                name: "White repertoire".into(),
                color: "white".into(),
                start_at: 0,
                route: chess::parse_gap_pgn(&format!("1. e4 {first} 2. Nf3 {second}"))?.main,
            };
            let line = catalog::save_opening(&db, &input, base.as_deref())?;
            base.get_or_insert(line);
        }
        let base = base.unwrap();
        let variant = "local-white";
        let (target, preview_endpoint, save_endpoint, second_move) = if linked {
            db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES(?1,?2,'white','Local White')", (variant, &base))?;
            for (_, first, second) in fixture {
                crate::opening_variants::insert_line(
                    &db,
                    variant,
                    &crate::opening_variants::Line {
                        route: chess::parse_gap_pgn(&format!("1. e4 {first} 2. Nc3 {second}"))?
                            .main,
                        start_at: 2,
                        replaces: true,
                    },
                )?;
            }
            (variant, "variants/preview", "variants/save", "Nc3")
        } else {
            (base.as_str(), "preview", "save", "Nf3")
        };
        let dataset = db::dataset(&db)?;
        let writer = writer::Writer::start(Database::open(&path)?, None)?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let app = std::sync::Arc::new(crate::Runtime::new(path, writer.clone(), None));
        let server = tokio::spawn(
            axum::serve(listener, crate::router(folder.path(), port, app)).into_future(),
        );
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()?;
        let post = |endpoint: &str, body: Value| {
            client
                .post(format!("http://127.0.0.1:{port}/api/coverage/{endpoint}"))
                .json(&body)
                .send()
        };
        let run = async {
            let mut accepted = None;
            for (ordinal, (generation, first, second)) in fixture.into_iter().enumerate() {
                let lead = format!("1. e4 {first} 2. {second_move} {second}");
                let route = chess::parse_gap_pgn(&lead)?.main;
                stage_gap(&db, generation, &route)?;
                let pgn = if ordinal == 0 {
                    format!("{lead} 3. g3 h6 (3... Nf6 4. Bg2) 4. Bg2")
                } else { format!("{lead} 3. g3") };
                let mut followups = Vec::new();
                if ordinal == 0 {
                    for (index, reply) in ["h6", "Nf6"].into_iter().enumerate() {
                        let followup = chess::parse_gap_pgn(&format!("{lead} 3. g3 {reply}"))?.main;
                        let position = chess::position_id(&chess::board_at(&followup, followup.moves.len())?);
                        let mut row = published_gap(&db, generation, 0)?;
                        row.position = position.clone();
                        row.route = Some(followup);
                        db.execute("INSERT INTO priority_gap_row VALUES(?1,?2,?3)",
                            (generation, index + 1, serde_json::to_string(&row)?))?;
                        followups.push(position);
                    }
                    db.execute("UPDATE priority_gap_stage SET next_ordinal=3 WHERE generation=?1", [generation])?;
                }
                let inspect_address = |index: usize| client.get(format!("http://127.0.0.1:{port}/api/coverage/priority/gap"))
                    .query(&[("dataset", dataset.clone()), ("generation", generation.to_owned()), ("ordinal", index.to_string())])
                    .send();
                for index in 1..=followups.len() {
                    let result: Value = inspect_address(index).await?.error_for_status()?.json().await?;
                    assert_eq!(result["status"], "ready");
                }
                let draft = if linked {
                    json!({"address":{"kind":"priority","report":generation,"gap":0,"variant":target},"pgn":pgn})
                } else {
                    json!({"report":generation,"gap":0,"pgn":pgn,"priority_repertoire":target})
                };
                let mut preview_input = draft.clone();
                if linked {
                    preview_input["dataset"] = json!(dataset);
                }
                let preview: Value = post(preview_endpoint, preview_input).await?.error_for_status()?.json().await?;
                if linked {
                    assert_eq!(preview["destination"], "variant");
                } else {
                    assert_eq!(preview["new_replies"], if ordinal == 0 { 3 } else { 1 });
                }
                let save = json!({"dataset":dataset,"command":preview["command"],"draft":draft});
                if ordinal == 0 {
                    let receipt: Value = post(save_endpoint, save.clone()).await?.error_for_status()?.json().await?;
                    assert_eq!(receipt["command"], save["command"]);
                    for (index, position) in followups.iter().enumerate() {
                        if linked {
                            assert!(crate::opening_variants::has_local_coverage_address(&db, variant, position)?);
                        } else {
                            let reply = catalog::current_opening_reply(&db, &base, position)?.unwrap();
                            assert_eq!(serde_json::from_str::<Value>(&reply.answers)?, json!(["f1g2"]));
                        }
                        let result: Value = inspect_address(index + 1).await?.error_for_status()?.json().await?;
                        assert_eq!(result["status"], "stale");
                        assert_eq!(result["position"], *position);
                        assert_eq!(result["ordinal"], index + 1);
                        assert!(result.get("route").is_none());
                    }
                    accepted = Some((save.clone(), receipt));
                }
                if ordinal <= 1 {
                    post("exclusions", json!({
                        "dataset":dataset,
                        "command":format!("12345678-1234-4234-8234-{ordinal:012}"),
                        "revision":ordinal,
                        "excluded":true,
                        "color":"white",
                        "route":route,
                        "movement":"g2g3",
                        "target":target,
                    })).await?.error_for_status()?;
                }
                if ordinal == 0 {
                    continue;
                }
                if ordinal == 2 {
                    let deleted = base.clone();
                    writer.foreground(move |db| {
                        ensure!(db.execute("DELETE FROM repertoire_choices WHERE repertoire_id=?1 AND color='white'", [deleted])? == 1);
                        Ok(())
                    }).await?;
                }
                let failed = post(save_endpoint, save.clone()).await?;
                let status = failed.status();
                let body: Value = failed.json().await?;
                let expected = if ordinal == 1 {
                    "Restore this move to coverage before saving it here."
                } else {
                    "This destination is no longer available. Choose another repertoire."
                };
                if status != reqwest::StatusCode::CONFLICT
                    || body["code"] != "stale_gap"
                    || body["error"] != expected
                {
                    failures.push((linked, generation, status, body));
                }
                assert!(crate::opening_replacement::receipt(&db, save["command"].as_str().unwrap())?.is_none());
                let (original, receipt) = accepted.as_ref().unwrap();
                let replay: Value = post(save_endpoint, original.clone()).await?.error_for_status()?.json().await?;
                assert_eq!(&replay, receipt);
            }
            assert_eq!(db.query_row("SELECT count(*) FROM gap_save_receipt", [], |row| row.get::<_, usize>(0))?, 1);
            Ok::<_, anyhow::Error>(())
        }.await;
        server.abort();
        run?;
    }
    assert!(
        failures.is_empty(),
        "Unexpected save response: {failures:?}"
    );
    Ok(())
}

#[tokio::test]
async fn ranked_list_and_inspection_withhold_evidence_from_any_contributing_route() -> Result<()>
{
    fn first_owner_protected(_: &Connection) -> Result<Vec<String>> {
        Ok(vec![position_after("1. Nf3 d5")?])
    }
    fn secondary_scope_protected(_: &Connection) -> Result<Vec<String>> {
        Ok(vec![position_after("1. d4 d5")?])
    }
    fn unprotected(_: &Connection) -> Result<Vec<String>> {
        Ok(vec![])
    }
    fn position_after(pgn: &str) -> Result<String> {
        let route = chess::parse_gap_pgn(pgn)?.main;
        Ok(chess::position_id(&chess::board_at(
            &route,
            route.moves.len(),
        )?))
    }
    async fn body(response: ViewResult) -> Result<Value> {
        let response = response.map_err(|error| error.0)?;
        Ok(serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 128 * 1024).await?,
        )?)
    }

    let folder = tempfile::tempdir()?;
    let path = folder.path().join("disclosure.sqlite");
    let db = Database::init(&path)?;
    let captured = basis(&db)?;
    let save_opening = |name, pgn| -> Result<String> {
        catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: String::from(name),
                color: "white".into(),
                start_at: 0,
                route: chess::parse_gap_pgn(pgn)?.main,
            },
            None,
        )
    };
    save_opening("Knight opening", "1. Nf3 d5 2. d4")?;
    save_opening("Queen's pawn", "1. d4 Nf6 2. Nf3")?;
    save_opening("Sicilian", "1. e4 c5 2. Nc3")?;
    let route_a = chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6")?.main;
    let route_b = chess::parse_gap_pgn("1. d4 Nf6 2. Nf3 d5")?.main;
    let route_c = chess::parse_gap_pgn("1. d4 d5 2. Nf3 Nf6")?.main;
    let position = position_after("1. Nf3 d5 2. d4 Nf6")?;
    let other = chess::parse_gap_pgn("1. e4 c5")?.main;
    let mut rows = [
        RankedGap::combined(GapEvidence {
            position,
            color: "white".into(),
            maia: Some(0.9),
            encounters: Some(3),
            weighted: 3.,
            exposure: 4.,
            last_played: Some("2026-12-10".parse()?),
            games: Some(4),
            forecast_incomplete: false,
            proof: Some(BTreeSet::from([
                chess::position_id(&chess::board_at(&route_a, 2)?),
                chess::position_id(&chess::board_at(&route_c, 2)?),
            ])),
            route: route_b,
            destination: None,
            destinations: vec![0, 1],
            variant_witnesses: Vec::new(),
        }),
        RankedGap::combined(GapEvidence {
            position: position_after("1. e4 c5")?,
            color: "white".into(),
            maia: Some(0.2),
            encounters: Some(1),
            weighted: 1.,
            exposure: 4.,
            last_played: Some("2026-12-10".parse()?),
            games: Some(4),
            forecast_incomplete: false,
            proof: Some(BTreeSet::new()),
            route: other,
            destination: None,
            destinations: vec![2],
            variant_witnesses: Vec::new(),
        }),
    ];
    assert!((rows[0].score - (3. + 0.9) / 5.).abs() < 1e-8);
    assert_eq!(score(None, Some(4), Some(1), 0.5, 2.5), 0.2);
    let mut fallback = serde_json::from_value::<RankedGap>(serde_json::to_value(&rows[0])?)?;
    fallback.opponent_first = false;
    fallback.last_played = None;
    fallback.encounters = Some(0);
    fallback.score = score(Some(0.9), Some(4), Some(0), 0., 2.5);
    assert_eq!(fallback.score, 20. * 0.9 / 24.);
    assert!(fallback.score > rows[1].score);
    assert!(compare_rows(&rows[1], &fallback).is_lt());
    assert!(compare_rows(&rows[0], &rows[1]).is_lt());
    for row in &mut rows {
        row.authority = Some(AuthoringBasis::capture(&db)?);
    }
    db.execute("INSERT INTO priority_gap_stage(generation,next_ordinal,published) VALUES('snapshot',?1,1)", [rows.len()])?;
    db.execute(
        "INSERT INTO priority_gap_head VALUES(1,'snapshot',?1,?2,?3)",
        (
            serde_json::to_string(&captured)?,
            r#"{"sides":[]}"#,
            rows.len(),
        ),
    )?;
    for (ordinal, row) in rows.iter().enumerate() {
        db.execute(
            "INSERT INTO priority_gap_row VALUES('snapshot',?1,?2)",
            (ordinal, serde_json::to_string(row)?),
        )?;
    }
    let page = |offset| Page {
        dataset: captured.dataset.clone(),
        generation: Some("snapshot".into()),
        offset,
    };
    let address = || Address {
        dataset: captured.dataset.clone(),
        generation: "snapshot".into(),
        ordinal: 0,
    };
    let open = body(list(path.clone(), page(0), unprotected).await).await?;
    assert_eq!(open["gaps"][0]["destinations"], json!([0, 1]));
    assert_eq!(open["gaps"][0]["distinct_games"], 3);
    assert_eq!(open["gaps"][0]["last_played"], "2026-12-10");
    let inspected = body(inspect(path.clone(), address(), unprotected).await).await?;
    assert_eq!(inspected["position"], rows[0].position);
    for withheld in [
        first_owner_protected as super::super::WithheldPositions,
        secondary_scope_protected,
    ] {
        let private = body(list(path.clone(), page(0), withheld).await).await?;
        assert_eq!(private["gaps"][0], json!({"withheld":true}));
        assert_eq!(private["gaps"][1], open["gaps"][1]);
        let paged = body(list(path.clone(), page(1), withheld).await).await?;
        assert_eq!(paged["gaps"], json!([open["gaps"][1]]));
        assert_eq!(
            body(inspect(path.clone(), address(), withheld).await).await?,
            json!({"status":"withheld"})
        );
    }

    // A row whose contributing paths exceeded the proof budget is
    // withheld anywhere Study is protecting an answer.
    rows[1].proof = None;
    db.execute(
        "UPDATE priority_gap_row SET payload=?1 WHERE generation='snapshot' AND ordinal=1",
        [serde_json::to_string(&rows[1])?],
    )?;
    let private = body(list(path.clone(), page(1), first_owner_protected).await).await?;
    assert_eq!(private["gaps"], json!([{"withheld":true}]));
    let inspect_address = Address {
        ordinal: 1,
        ..address()
    };
    assert_eq!(
        body(inspect(path, inspect_address, first_owner_protected).await).await?,
        json!({"status":"withheld"})
    );
    Ok(())
}
