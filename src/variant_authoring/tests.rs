use super::*;
use crate::{Database, Runtime, router};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::{
    future::IntoFuture,
    os::unix::fs::{MetadataExt, PermissionsExt},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

#[derive(Default)]
struct ComparisonGate {
    evaluate: AtomicBool,
    hold: AtomicBool,
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

async fn comparison_engine(
    database: &std::path::Path,
    gate: Option<Arc<ComparisonGate>>,
) -> Result<(u32, Arc<AtomicUsize>, tokio::task::JoinHandle<()>)> {
    use crate::tactic_worker_protocol as wire;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let socket = wire::engine_path(database);
    let parent = socket.parent().context("Missing engine socket directory")?;
    std::fs::create_dir(parent)?;
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    let owner = std::fs::metadata(database)?.uid();
    let listener = tokio::net::UnixListener::bind(socket)?;
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut input = String::new();
            if BufReader::new(&mut stream)
                .read_line(&mut input)
                .await
                .is_err()
            {
                continue;
            }
            let request: wire::EngineRequest = serde_json::from_str(&input).unwrap();
            assert!(matches!(
                request.mode,
                wire::EngineMode::CompareReplies { .. }
            ));
            count.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &gate {
                if gate.hold.swap(false, Ordering::SeqCst) {
                    gate.started.notify_one();
                    gate.release.notified().await;
                }
            }
            let reply = if gate.as_ref().is_some_and(|g| g.evaluate.load(Ordering::SeqCst)) {
                let wire::EngineMode::CompareReplies { moves, .. } = request.mode else { unreachable!() };
                let score = wire::Score::Centipawns { white: 32 };
                let best = wire::Root { first_move: moves[0].clone(), score: score.clone() };
                let lines = moves.into_iter().map(|first_move| {
                    let mut variation = vec![first_move.clone()];
                    if first_move == "d2d4" {
                        variation.extend(["e5d4".to_string(), "f3d4".to_string()]);
                    }
                    wire::ReplyLine { first_move, variation, score: score.clone() }
                }).collect();
                wire::ReplyComparison::Evaluated {
                    engine: "fixture".into(), depth: wire::REPLY_COMPARISON_DEPTH, best, lines,
                }
            } else {
                wire::ReplyComparison::Busy
            };
            let _ = wire::send(&mut stream, &reply).await;
        }
    });
    Ok((owner, calls, server))
}

fn seed_gap(
    db: &Connection,
    id: &str,
    base: &str,
    variant: &str,
    pgn: &str,
    variant_owned: bool,
) -> Result<()> {
    let scan_basis = basis(db, base, "white", variant)?;
    let route = chess::parse_gap_pgn(pgn)?.main;
    let fen = chess::fen(&chess::board_at(&route, route.moves.len())?);
    let gap =
        json!({"fen":fen,"moves":route.moves,"probability":1.,"variant_owned":variant_owned});
    let scan = json!({"repertoire":base,"color":"white","variant":variant,
        "through":4,"route":{"fen":chess::fen(&chess::position("")?),"moves":[]}});
    let report = json!({"model":"maia3-5m-1500-history-v1","gaps":[gap],"reach":{},"paths":[],
        "ended":0.,"conflict":0.,"unresolved":0.});
    db.execute(
        "INSERT INTO coverage_report VALUES(?1,?2,?3,?4,?5)",
        (
            id,
            base,
            scan_basis.replies,
            scan.to_string(),
            report.to_string(),
        ),
    )?;
    db.execute(
        "INSERT INTO coverage_variant_report VALUES(?1,?2,?3,?4)",
        (id, variant, scan_basis.lines, scan_basis.variant),
    )?;
    crate::coverage::backfill_views(db)
}

#[test]
fn multi_branch_override_rejects_a_conflicting_shared_tail() -> Result<()> {
    let root = tempfile::tempdir()?;
    let db = Database::init(&root.path().join("variant-tail.sqlite"))?;
    let base = catalog::save_opening(&db, &catalog::OpeningInput {
        name: "Base".into(), color: "white".into(), start_at: 0,
        route: chess::parse_gap_pgn("1. Nf3 d5 2. g3 c5 3. Bg2")?.main,
    }, None)?;
    catalog::save_opening(&db, &catalog::OpeningInput {
        name: "Base second branch".into(), color: "white".into(), start_at: 0,
        route: chess::parse_gap_pgn("1. Nf3 c5 2. c4 Nc6 3. Nc3")?.main,
    }, Some(&base))?;
    db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('variant',?1,'white','Fixture')", [&base])?;
    let dataset = crate::db::dataset(&db)?;
    let draft = |pgn: &str| Draft { pgn: pgn.into(), address: Address::Override {
        base: base.clone(), color: "white".into(), variant: "variant".into(), ply: 2,
    } };
    let single = prepare_edit(&db, &draft("1. Nf3 c5 2. g3 d5 3. d4"), dataset.clone(), &|| false)?;
    assert!(single.shared_reentry, "legacy single-override preview retains its shared-reentry behavior");
    let result = prepare_edit(&db, &draft("1. Nf3 c5 2. g3 d5 3. Bg2 (3. d4)"), dataset, &|| false);
    assert!(result.is_err_and(|error| error.to_string().contains("Review the shared tail in the base repertoire")));
    assert_eq!(db.query_row("SELECT count(*) FROM opening_variant_line", [], |r| r.get::<_, usize>(0))?, 0);
    Ok(())
}

#[tokio::test]
async fn multi_branch_variant_write_stages_beyond_one_transaction() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut db = Database::init(&root.path().join("variant-budget.sqlite"))?;
    let route = chess::parse_gap_pgn("1. e4 e5 2. Nf3")?.main;
    let base = catalog::save_opening(&db, &catalog::OpeningInput {
        name: "Fixture".into(), color: "white".into(), start_at: 0, route: route.clone(),
    }, None)?;
    let variant = "budget-fixture";
    db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES(?1,?2,'white','Fixture')", (variant, &base))?;
    let override_route = chess::parse_gap_pgn("1. d4")?.main;
    let position = chess::board_at(&override_route, 1)?;
    let mut lines = Vec::new();
    for opponent in position.legal_moves() {
        let mut next = position.clone();
        let opponent_uci = chess::uci(opponent);
        next.play_unchecked(opponent);
        let reply = chess::parse_move(&next, "g1f3")?;
        next.play_unchecked(reply);
        for continuation in next.legal_moves().into_iter().take(7) {
            let mut final_board = next.clone();
            let continuation_uci = chess::uci(continuation);
            final_board.play_unchecked(continuation);
            let final_reply = final_board.legal_moves().into_iter().next().context("Fixture reply")?;
            lines.push(Line { route: chess::Route { fen: route.fen.clone(),
                moves: vec!["d2d4".into(), opponent_uci.clone(), "g1f3".into(), continuation_uci, chess::uci(final_reply)] },
                start_at: 0, replaces: true });
        }
    }
    let (lines, _) = prepare_lines(&db, &base, "white", variant, lines, true, &|| false)?;
    assert!(lines.len() > catalog::ONLINE_WRITE_LIMIT);
    let dataset = crate::db::dataset(&db)?;
    let initial_basis = basis(&db, &base, "white", variant)?;
    let before = db.total_changes();
    let edit = || Edit {
        dataset:dataset.clone(), base: base.clone(), color: "white".into(), variant: variant.into(),
        basis: initial_basis.clone(), mutation: Mutation::WriteVariant(lines.clone()),
        command: "over-budget".into(), destination: "variant".into(), comparison: None,
        variant_name: "Fixture".into(), shared_reentry: false, addressed_positions: BTreeSet::new(), priority: None,
    };
    let result = commit_save(&mut db, edit(), "fixture-draft", Address::Gap { report: "fixture".into(), gap: 0 });
    assert!(result.is_err_and(|error| error.is::<catalog::OverBudget>()));
    assert!(db.total_changes() - before < catalog::ONLINE_WRITE_LIMIT as u64,
        "rolled-back writes count against the physical transaction budget");
    assert_eq!(basis(&db, &base, "white", variant)?, initial_basis);
    assert_eq!(db.query_row("SELECT count(*) FROM opening_variant_line WHERE variant=?1", [variant], |row| row.get::<_, usize>(0))?, 0);
    assert!(crate::opening_replacement::receipt(&db, "over-budget")?.is_none());
    let batch = publication::Batch::new(edit(),"fixture-draft".into(),Address::Gap {report:"fixture".into(),gap:0}, &||false)?;
    // Simulate an earlier interrupted stage that indexed 129 hidden routes.
    db.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<129)
        INSERT INTO opening_variant_line(variant,id,route,start_at,replaces,first_epoch)
        SELECT ?1,printf('temp%d',i),?2,0,1,1 FROM n",(variant,serde_json::to_string(&route)?))?;
    db.execute("INSERT INTO opening_variant_position(variant,position,line,first_epoch)
        SELECT variant,'hidden',id,first_epoch FROM opening_variant_line WHERE variant=?1",[variant])?;
    assert!(!opening_variants::has_local_coverage_address(&db,variant,"hidden")?);
    let writer=crate::writer::Writer::start(db,None)?;
    let receipt=publication::publish(writer.clone(),batch).await?;
    assert_eq!(receipt["command"],"over-budget");
    let db=Database::read(&root.path().join("variant-budget.sqlite"))?;
    assert_eq!(db.query_row("SELECT count(*) FROM opening_variant_line l JOIN opening_variant v ON v.id=l.variant WHERE l.variant=?1 AND l.first_epoch<=v.published_epoch AND l.archived=0",[variant],|r|r.get::<_,usize>(0))?,lines.len());
    assert_eq!(basis(&db,&base,"white",variant)?.variant,initial_basis.variant+1);
    assert!(!opening_variants::has_local_coverage_address(&db,variant,"hidden")?);
    let ids=db.prepare("SELECT id FROM opening_variant_line WHERE variant=?1 AND archived=0")?
        .query_map([variant],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(ids.len(),lines.len());
    let mut removal=edit();
    removal.command="remove-many".into();
    removal.basis=basis(&db,&base,"white",variant)?;
    removal.mutation=Mutation::ArchiveVariant(ids);
    let batch=publication::Batch::new(removal,"remove".into(),Address::Gap {report:"fixture".into(),gap:0},&||false)?;
    publication::publish(writer.clone(),batch).await?;
    writer.close();
    assert!(opening_variants::replacement_page(&db,variant,&[],&||false)?.0.is_empty());
    Ok(())
}

#[tokio::test]
async fn variant_removal_protects_the_saved_lead_in_at_preview_and_write_claim() -> Result<()> {
    let root = tempfile::tempdir()?;
    let database = root.path().join("variant-removal.sqlite");
    let db = Database::init(&database)?;
    let dataset = crate::db::dataset(&db)?;
    let route = |pgn| -> Result<chess::Route> { Ok(chess::parse_gap_pgn(pgn)?.main) };
    let base = catalog::save_opening(&db, &catalog::OpeningInput {
        name: "Queen's Gambit".into(), color: "white".into(), start_at: 0,
        route: route("1. d4 d5 2. c4 e6 3. Nc3")?,
    }, None)?;
    catalog::save_opening(&db, &catalog::OpeningInput {
        name: "King's Indian".into(), color: "white".into(), start_at: 0,
        route: route("1. d4 Nf6 2. c4 g6 3. Nc3")?,
    }, Some(&base))?;
    let variant = "removal-fixture";
    db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES(?1,?2,'white','Fixture')",
        (variant, &base))?;
    let hidden = route("1. d4 d5 2. c4 e6 3. Nf3")?;
    let public = route("1. d4 Nf6 2. c4 g6 3. Nf3")?;
    for candidate in [&hidden, &public] {
        let (line, _) = opening_variants::prepare_line(&db, &base, "white", variant, Line {
            start_at: 4, route: candidate.clone(), replaces: true,
        }, &|| false)?;
        opening_variants::insert_line(&db, variant, &line)?;
    }
    let preferred = |candidate: &chess::Route| -> Result<Value> {
        let target = chess::position_id(&chess::board_at(candidate, 4)?);
        Ok(json!({"address":{"kind":"remove","base":base,"color":"white","variant":variant,
            "position":target,"dataset":dataset,"alternate":candidate.moves[4]},"pgn":""}))
    };
    let hidden_draft = preferred(&hidden)?;
    let public_draft = preferred(&public)?;
    let mut wrong_draft = hidden_draft.clone();
    wrong_draft["address"]["alternate"] = json!("b1c3");
    let prior = basis(&db, &base, "white", variant)?;
    let writer = crate::writer::Writer::start(db, None)?;
    let app = Arc::new(Runtime::new(database.clone(), writer.clone(), None));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(axum::serve(listener, router(root.path(), port, app)).into_future());
    let result = async {
        let http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(5)).build()?;
        let post = async |action: &str, input: &Value| -> Result<(StatusCode, Value)> {
            let mut body = input.clone();
            if action == "preview" && body.get("dataset").is_none() {
                body["dataset"] = json!(dataset);
            }
            let response = http.post(format!("http://127.0.0.1:{port}/api/coverage/variants/{action}"))
                .json(&body).send().await?;
            Ok((response.status(), response.json().await?))
        };
        let old_profile = Database::init(&root.path().join("previous-profile.sqlite"))?;
        let old_dataset = crate::db::dataset(&old_profile)?;
        assert_eq!(catalog::save_opening(&old_profile, &catalog::OpeningInput {
            name: "Queen's Gambit".into(), color: "white".into(), start_at: 0,
            route: route("1. d4 d5 2. c4 e6 3. Nc3")?,
        }, None)?, base);
        old_profile.execute("INSERT INTO opening_variant(id,base,color,name) VALUES(?1,?2,'white','Earlier profile')",
            (variant, &base))?;
        let list_url = format!("http://127.0.0.1:{port}/api/coverage/variants/{variant}");
        let missing = http.get(&list_url).send().await?;
        assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
        let crossed = http.get(&list_url).query(&[("dataset", &old_dataset)]).send().await?;
        assert_eq!(crossed.status(), StatusCode::CONFLICT, "a request from the old profile cannot read the active profile's replacement routes");
        let crossed = crossed.json::<Value>().await?;
        assert_eq!(crossed["code"], "variant_dataset_changed");
        assert!(crossed.get("replacements").is_none());
        let catalog_url = format!("http://127.0.0.1:{port}/api/coverage/variants/{base}/white");
        assert_eq!(http.get(&catalog_url).send().await?.status(), StatusCode::BAD_REQUEST);
        let crossed_catalog = http.get(&catalog_url).query(&[("dataset", &old_dataset)]).send().await?;
        assert_eq!(crossed_catalog.status(), StatusCode::CONFLICT, "a request from the old profile cannot read the active profile's variant names");
        let crossed_catalog = crossed_catalog.json::<Value>().await?;
        assert_eq!(crossed_catalog["code"], "variant_dataset_changed");
        assert!(crossed_catalog.get("variants").is_none());
        let visible_catalog = http.get(&catalog_url).query(&[("dataset", &dataset)]).send().await?
            .error_for_status()?.json::<Value>().await?;
        assert_eq!(visible_catalog["dataset"], dataset);
        assert_eq!(visible_catalog["variants"][0]["name"], "Fixture");
        let visible = http.get(&list_url).query(&[("dataset", &dataset)]).send().await?
            .error_for_status()?.json::<Value>().await?;
        assert_eq!(visible["dataset"], dataset);
        assert_eq!(visible["replacements"].as_array().unwrap().len(), 2);
        assert!(visible["replacements"].as_array().unwrap().iter().any(|row| row["alternate"] == "g1f3"));

        let mut foreign = json!({"address":{"kind":"override","base":base,"color":"white","variant":variant,"ply":4},
            "pgn":"1. d4 d5 2. c4 e6 3. Nf3"});
        let missing = http.post(format!("http://127.0.0.1:{port}/api/coverage/variants/preview"))
            .json(&foreign).send().await?;
        assert_eq!(missing.status(), StatusCode::UNPROCESSABLE_ENTITY);
        foreign["dataset"] = json!("different-dataset");
        let (status, rejection) = post("preview", &foreign).await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(rejection["code"], "variant_dataset_changed");
        assert!(rejection.get("variant_name").is_none());
        let (status, preview) = post("preview", &hidden_draft).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(preview["removes"], 1);
        let save = json!({"draft":hidden_draft,"command":preview["command"],"dataset":dataset});
        let staged = serde_json::from_value::<Save>(save.clone())?;
        let draft_id = draft_identity(&staged.draft)?;
        let PreparedSave::Pending(edit) = prepare_save(&mut Database::read(&database)?, &staged, &draft_id, &|| false)? else {
            anyhow::bail!("Expected an unsettled removal");
        };
        let protected_fen = chess::fen(&chess::board_at(&hidden, 2)?);
        writer.foreground(move |db| {
            let tx = db.transaction()?;
            let route = chess::Route { fen: protected_fen, moves: vec!["c2c4".into()] };
            let puzzle = catalog::apply_authored_tactic(&tx, &catalog::prepare_tactic(catalog::TacticInput {
                name: "Protected removal lead-in", route: &route, answers: &route.moves, source: None,
            })?, None)?;
            crate::tactic_capture::bind_solution(&tx, &puzzle)?;
            crate::study_store::issue(&tx, Some((&puzzle.id, "tactic")))?;
            tx.commit()?;
            Ok(())
        }).await?;
        let address = staged.draft.address;
        let blocked = writer.foreground(move |db| commit_save(db, edit, &draft_id, address)).await;
        assert!(matches!(blocked, Err(error) if error.is::<OpeningAnswerWithheld>()),
            "a prepared removal must check the saved lead-in at write claim");

        let denied = post("preview", &hidden_draft).await?;
        assert_eq!(denied.0, StatusCode::CONFLICT);
        assert_eq!(denied.1["code"], "opening_answer_withheld");
        assert_eq!(post("preview", &wrong_draft).await?, denied, "wrong alternate must disclose the same outcome");
        assert_eq!(post("save", &save).await?, denied);
        let db = Database::read(&database)?;
        assert_eq!(basis(&db, &base, "white", variant)?, prior);
        assert!(crate::opening_replacement::receipt(&db, save["command"].as_str().unwrap())?.is_none());

        let (status, preview) = post("preview", &public_draft).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(preview["removes"], 1);
        let public_save = json!({"draft":public_draft,"command":preview["command"],"dataset":dataset});
        let accepted = post("save", &public_save).await?;
        assert_eq!(accepted.0, StatusCode::OK);
        assert_eq!(post("save", &public_save).await?, accepted);
        Ok(())
    }.await;
    server.abort();
    result
}

#[tokio::test]
async fn http_variant_saves_are_fenced_and_replay_without_publishing_cards() -> Result<()> {
    let root = tempfile::Builder::new().prefix("tv").tempdir_in("/tmp")?;
    let database = root.path().join("variant-http.sqlite");
    let db = Database::init(&database)?;
    let route = chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bc4")?.main;
    let base = catalog::save_opening(
        &db,
        &catalog::OpeningInput {
            name: "Italian".into(),
            color: "white".into(),
            route,
            start_at: 0,
        },
        None,
    )?;
    let count = |db: &Connection| {
        db.query_row("SELECT count(*) FROM cards", [], |row| row.get::<_, i64>(0))
    };
    let original_cards = count(&db)?;
    let writer = crate::writer::Writer::start(db, None)?;
    let gate = Arc::new(ComparisonGate::default());
    let (owner, engine_calls, engine) = comparison_engine(&database, Some(gate.clone())).await?;
    let app =
        Arc::new(Runtime::new(database.clone(), writer.clone(), None).with_test_engine(owner));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server =
        tokio::spawn(axum::serve(listener, router(root.path(), port, app)).into_future());
    let result = async {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()?;
        let dataset = crate::db::dataset(&Database::read(&database)?)?;
        let post = |suffix: &str, mut input: Value| {
            if suffix == "/preview" { input["dataset"] = json!(dataset); }
            http.post(format!(
                "http://127.0.0.1:{port}/api/coverage/variants{suffix}"
            ))
            .json(&input)
            .send()
        };
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        writer.foreground(|db| {
            db.flush_prepared_statement_cache();
            db.authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read { table_name: "coverage_revision" | "opening_line_revision", .. } =>
                    Authorization::Deny,
                _ => Authorization::Allow,
            }));
            Ok(())
        }).await?;
        let create = json!({"dataset":dataset,"name":"Ruy Lopez","base":base,"color":"white"});
        let created = post("", create.clone()).await?;
        assert_eq!(created.status(), StatusCode::OK, "Create required a base revision read");
        let variant = created.json::<Value>().await?;
        assert_eq!(variant["dataset"], dataset);
        assert_eq!(variant["revision"], 0);
        assert_eq!(post("", create.clone()).await?.error_for_status()?.json::<Value>().await?, variant);
        writer.foreground(|db| {
            db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
            Ok(())
        }).await?;
        let draft = json!({"address":{"kind":"override","base":base,"color":"white",
            "variant":variant["id"],"ply":4},"pgn":"1. e4 e5 2. Nf3 Nc6 3. Bb5"});
        let compare_draft = draft.clone();
        let variant_id = variant["id"].as_str().unwrap();
        let comparison = Reader::VariantCompare.slot().try_acquire()?;
        assert_eq!(
            post("/compare", json!({"draft":draft,"command":"not-admitted","dataset":dataset}))
                .await?.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        let browse = |address: String| {
            http.get(format!("http://127.0.0.1:{port}/api/coverage/variants/{address}"))
                .query(&[("dataset", &dataset)]).send()
        };
        let (preview, variants, replacements) = tokio::try_join!(
            post("/preview", draft.clone()),
            browse(format!("{base}/white")),
            browse(variant_id.to_owned())
        )?;
        let preview = preview.error_for_status()?.json::<Value>().await?;
        let variants = variants.error_for_status()?.json::<Value>().await?;
        let replacements = replacements.error_for_status()?.json::<Value>().await?;
        assert_eq!(variants["dataset"], dataset, "variant list must identify its dataset");
        assert_eq!(variants["variants"][0]["id"], variant["id"]);
        assert_eq!(replacements["replacements"], json!([]));
        drop(comparison);
        assert_eq!(preview["moves"], json!(["Bc4", "Bb5"]));
        let command = json!({"command":preview["command"],"draft":draft,"dataset":preview["dataset"]});
        let compared = post("/compare", command.clone())
            .await?.error_for_status()?.json::<Value>().await?;
        assert_eq!(compared["evaluation"]["status"], "busy");
        assert_eq!(compared["command"], command["command"]);
        assert_eq!(compared["dataset"], command["dataset"]);
        assert_eq!(engine_calls.load(Ordering::SeqCst), 1);
        let intent = serde_json::from_value::<Save>(command.clone())?;
        let draft_id = draft_identity(&intent.draft)?;
        let PreparedSave::Pending(edit) = prepare_save(
            &mut Database::read(&database)?,
            &intent,
            &draft_id,
            &|| false,
        )? else {
            anyhow::bail!("Expected an unaccepted edit for the original dataset");
        };
        let mut abandoned_draft = compare_draft.clone();
        abandoned_draft["pgn"] = json!("1. e4 e5 2. Nf3 Nc6 3. d3");
        let abandoned_preview = post("/preview", abandoned_draft.clone())
            .await?.error_for_status()?.json::<Value>().await?;
        let abandoned = json!({
            "draft": abandoned_draft, "command": abandoned_preview["command"], "dataset": dataset,
        });
        let uncommitted = serde_json::from_value::<Save>(abandoned.clone())?;
        let abandoned_id = draft_identity(&uncommitted.draft)?;
        let PreparedSave::Pending(in_flight) = prepare_save(
            &mut Database::read(&database)?, &uncommitted, &abandoned_id, &|| false,
        )? else {
            anyhow::bail!("Expected a competing staged save for the same current basis");
        };
        let abandon = json!({"discard": abandoned.clone()});
        assert!(serde_json::from_value::<Save>(abandon.clone()).is_err(),
                "the predecessor Save envelope must reject a discard");
        let discarded = post("/save", abandon.clone())
            .await?.error_for_status()?.json::<Value>().await?;
        assert_eq!(discarded["discarded"], true);
        for field in ["dataset", "address", "draft", "command"] {
            assert_eq!(discarded[field], abandoned_preview[field]);
        }
        let later_save = writer.foreground(move |db| {
            commit_save(db, in_flight, &abandoned_id, uncommitted.draft.address)
        }).await?;
        assert_eq!(later_save, discarded, "a preprepared save cannot commit after discard");
        assert!(crate::opening_replacement::receipt(
            &Database::read(&database)?, discarded["command"].as_str().unwrap()
        )?.is_none(), "legacy successful-receipt lookup must not return a discard");
        assert_eq!(post("/save", abandon).await?.error_for_status()?.json::<Value>().await?, discarded);
        assert_eq!(post("/save", abandoned).await?.error_for_status()?.json::<Value>().await?, discarded);
        let optional_reads = crate::optional_read::hold_optional_projections(&database).await?;
        let accepted = post("/save", command.clone())
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        assert_eq!(accepted["destination"], "variant");
        assert_eq!(post("/save", command.clone()).await?.error_for_status()?.json::<Value>().await?, accepted);
        drop(optional_reads);
        let after_acceptance = json!({"discard": command.clone()});
        assert_eq!(post("/save", after_acceptance).await?.error_for_status()?.json::<Value>().await?,
                   accepted, "discard must recover acceptance if the save won");
        let other_path = root.path().join("other-dataset.sqlite");
        let other_db = Database::init(&other_path)?;
        let other_dataset = crate::db::dataset(&other_db)?;
        assert_ne!(other_dataset, accepted["dataset"]);
        let other_opening = catalog::OpeningInput {
            name: "Italian".into(), color: "white".into(), start_at: 0,
            route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bc4")?.main
        };
        assert_eq!(catalog::save_opening(&other_db, &other_opening, None)?, base);
        // Another dataset can hold a copied receipt. The dataset fence
        // must precede receipt recovery as well as edit validation.
        let accepted_id = accepted["command"].as_str().unwrap();
        crate::opening_replacement::record_receipt(&other_db, accepted_id, &accepted)?;
        let other_writer = crate::writer::Writer::start(other_db, None)?;
        let (other_owner, other_engine_calls, other_engine) = comparison_engine(&other_path, None).await?;
        let other_app = Arc::new(Runtime::new(other_path.clone(), other_writer.clone(), None)
            .with_test_engine(other_owner));
        let other_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let other_port = other_listener.local_addr()?.port();
        let other_server = tokio::spawn(
            axum::serve(other_listener, router(root.path(), other_port, other_app)).into_future()
        );
        let mismatch = async {
            let reply = http.post(format!("http://127.0.0.1:{other_port}/api/coverage/variants/save"))
                .json(&command).send().await?;
            Ok::<_, reqwest::Error>((reply.status(), reply.json::<Value>().await?))
        }.await;
        let wrong_create = async {
            let reply = http.post(format!("http://127.0.0.1:{other_port}/api/coverage/variants"))
                .json(&create).send().await?;
            Ok::<_, reqwest::Error>((reply.status(), reply.json::<Value>().await?))
        }.await;
        let wrong_compare = http.post(format!("http://127.0.0.1:{other_port}/api/coverage/variants/compare"))
            .json(&command).send().await;
        let other_variants = http.get(format!("http://127.0.0.1:{other_port}/api/coverage/variants/{base}/white"))
            .query(&[("dataset", &other_dataset)]).send().await;
        other_server.abort();
        other_engine.abort();
        let other_variants = other_variants?.error_for_status()?.json::<Value>().await?;
        assert_eq!(other_variants["dataset"], other_dataset);
        assert_ne!(other_variants["dataset"], variants["dataset"]);
        assert_eq!(other_variants["variants"], json!([]));
        let wrong_compare = wrong_compare?;
        assert_eq!(wrong_compare.status(), StatusCode::CONFLICT);
        assert_eq!(wrong_compare.json::<Value>().await?["code"], "variant_dataset_changed");
        assert_eq!(other_engine_calls.load(Ordering::SeqCst), 0);
        let (create_status, create_mismatch) = wrong_create?;
        assert_eq!(create_status, StatusCode::CONFLICT, "variant creation crossed datasets");
        assert_eq!(create_mismatch["code"], "variant_dataset_changed");
        assert_eq!(Database::read(&other_path)?.query_row(
            "SELECT COUNT(*) FROM opening_variant", [], |row| row.get::<_, usize>(0)
        )?, 0);
        let (status, mismatch) = mismatch?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(mismatch["code"], "variant_dataset_changed");
        let wrong_writer = other_writer
            .foreground(move |db| commit_save(db, edit, &draft_id, intent.draft.address))
            .await
            .unwrap_err();
        assert!(wrong_writer.is::<DatasetChanged>());
        assert_eq!(
            post("/save", command.clone())
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?,
            accepted
        );
        let mut wrong = command;
        wrong["draft"]["pgn"] = json!("1. e4 e5 2. Nf3 Nc6 3. d4");
        assert!(!post("/save", wrong).await?.status().is_success());
        let db = Database::read(&database)?;
        assert_eq!(count(&db)?, original_cards);
        let id = variant["id"].as_str().unwrap();
        assert_eq!(basis(&db, &base, "white", id)?.variant, 1);
        let db = Database::open(&database)?;
        seed_gap(
            &db,
            "report",
            &base,
            id,
            "1. e4 e5 2. Nf3 Nc6 3. Bb5 a6",
            true,
        )?;
        let fill = json!({"address":{"kind":"gap","report":"report","gap":0},
            "pgn":"1. e4 e5 2. Nf3 Nc6 3. Bb5 a6 4. Ba4"});
        let preview = post("/preview", fill.clone())
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        assert_eq!(preview["destination"], "variant");
        let unrelated = chess::parse_gap_pgn("1. e4 e5 2. Nf3 d6 3. d4")?.main;
        catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Philidor".into(),
                color: "white".into(),
                route: unrelated,
                start_at: 0,
            },
            Some(&base),
        )?;
        assert_eq!(
            post("/save", json!({"draft":fill,"command":preview["command"],"dataset":preview["dataset"]}))
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        db.execute("DELETE FROM coverage_gap_page", [])?;
        db.execute("DELETE FROM coverage_view", [])?;
        seed_gap(
            &db,
            "shared",
            &base,
            id,
            "1. e4 e5 2. Nf3 d6 3. d4 exd4",
            false,
        )?;
        let shared = json!({"address":{"kind":"gap","report":"shared","gap":0},
            "pgn":"1. e4 e5 2. Nf3 d6 3. d4 exd4 4. Nxd4"});
        let preview = post("/preview", shared.clone())
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        assert_eq!(preview["destination"], "base");
        let shared = post(
            "/save",
            json!({"draft":shared,"command":preview["command"],"dataset":preview["dataset"]}),
        )
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
        assert_eq!(shared["destination"], "base");
        assert_eq!(basis(&db, &base, "white", id)?.variant, 1);
        let cards_after_shared = count(&db)?;
        db.execute("DELETE FROM coverage_gap_page", [])?;
        db.execute("DELETE FROM coverage_view", [])?;
        seed_gap(&db, "ruy", &base, id, "1. e4 e5 2. Nf3 Nc6 3. Bb5 a6", true)?;
        let fill = json!({"address":{"kind":"gap","report":"ruy","gap":0},
            "pgn":"1. e4 e5 2. Nf3 Nc6 3. Bb5 a6 4. Ba4"});
        let preview = post("/preview", fill.clone())
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        let envelope = json!({"draft":fill,"command":preview["command"],"dataset":preview["dataset"]});
        let duplicate = serde_json::from_value::<Save>(envelope.clone())?;
        let draft_id = draft_identity(&duplicate.draft)?;
        let preparing_draft = draft_id.clone();
        let address = duplicate.draft.address.clone();
        let duplicate_database = database.clone();
        let (paused_tx, paused_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let racing = tokio::task::spawn_blocking(move || -> Result<PreparedSave> {
            let mut reader = Database::read(&duplicate_database)?;
            let mut paused_tx = Some(paused_tx);
            reader.authorizer(Some(move |context: AuthContext<'_>| {
                if matches!(context.action, AuthAction::Read { table_name: "coverage_report", .. }) {
                    if let Some(paused_tx) = paused_tx.take() {
                        if paused_tx.send(()).is_err()
                            || resume_rx.recv_timeout(std::time::Duration::from_secs(5)).is_err()
                        {
                            return Authorization::Deny;
                        }
                    }
                }
                Authorization::Allow
            }));
            prepare_save(&mut reader, &duplicate, &preparing_draft, &|| false)
        });
        // The duplicate has missed the receipt and is about to read its
        // report. Commit the same command through the mounted HTTP router.
        tokio::time::timeout(std::time::Duration::from_secs(5), paused_rx).await??;
        let optional_slot = crate::optional_read::Reader::Coverage.slot().try_acquire()?;
        let first = post("/save", envelope.clone()).await;
        resume_tx.send(())?;
        let fill = first?.error_for_status()?.json::<Value>().await?;
        let PreparedSave::Pending(edit) = racing.await?? else {
            anyhow::bail!("Expected the duplicate's pinned preparation snapshot");
        };
        let recovered = writer.foreground(move |db| commit_save(db, edit, &draft_id, address)).await?;
        assert_eq!(recovered, fill);
        assert_eq!(
            post("/save", envelope).await?.error_for_status()?.json::<Value>().await?,
            fill
        );
        drop(optional_slot);
        for field in ["dataset", "address", "draft", "command", "destination"] {
            assert_eq!(fill[field], preview[field], "accepted {field} must match preview");
            assert!(!fill[field].is_null());
        }
        assert_eq!(fill["destination"], "variant");
        assert_eq!(basis(&db, &base, "white", id)?.variant, 2);
        assert_eq!(count(&db)?, cards_after_shared);
        let italian = catalog::authored_reply_position(
            &db, &base, "white",
            &chess::position_id(&chess::board_at(&chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6")?.main, 4)?),
        )?.unwrap();
        assert_eq!(italian.movement, "f1c4");
        let replacements = browse(id.to_owned()).await?.error_for_status()?.json::<Value>().await?;
        let row = &replacements["replacements"][0];
        assert_eq!(row["movement"], "Bb5");
        assert_eq!(row["alternate"], "f1b5");
        assert_eq!(replacements["dataset"], dataset);
        let removed_draft = json!({"address":{"kind":"remove","base":base,"color":"white","variant":id,
            "position":row["position"],"dataset":replacements["dataset"],"alternate":row["alternate"]},"pgn":""});
        let mut wrong_dataset = removed_draft.clone();
        wrong_dataset["address"]["dataset"] = json!(other_dataset);
        let wrong_preview = post("/preview", wrong_dataset.clone()).await?;
        assert_eq!(wrong_preview.status(), StatusCode::CONFLICT, "removal preview used another dataset's row");
        assert_eq!(wrong_preview.json::<Value>().await?["code"], "variant_dataset_changed");
        let wrong_command = super::command(
            &dataset, &serde_json::from_value(wrong_dataset.clone())?, &basis(&db, &base, "white", id)?
        )?;
        let wrong_save = post("/save", json!({"draft":wrong_dataset,"command":wrong_command,"dataset":dataset})).await?;
        assert_eq!(wrong_save.status(), StatusCode::CONFLICT);
        assert_eq!(wrong_save.json::<Value>().await?["code"], "variant_dataset_changed");
        let preview = post("/preview", removed_draft.clone()).await?.error_for_status()?.json::<Value>().await?;
        assert_eq!(preview["address"], removed_draft["address"]);
        assert_eq!(preview["removes"], 2);
        post("/save", json!({"draft":removed_draft,"command":preview["command"],"dataset":preview["dataset"]})).await?.error_for_status()?;
        assert_eq!(basis(&db, &base, "white", id)?.variant, 3);
        assert_eq!(count(&db)?, cards_after_shared);
        let opening = |pgn| -> Result<catalog::OpeningInput> {
            Ok(catalog::OpeningInput {
                name: "Shared ownership regression".into(), color: "white".into(), start_at: 0,
                route: chess::parse_gap_pgn(pgn)?.main,
            })
        };
        let shared_base = catalog::save_opening(&db, &opening("1. Nf3 d5")?, None)?;
        catalog::save_opening(&db, &opening("1. Nf3 c5 2. c4")?, Some(&shared_base))?;
        catalog::save_opening(&db, &opening("1. Nf3 Nf6 2. g3 d5 3. Bg2 c5")?, Some(&shared_base))?;
        let variant = post("", json!({
            "dataset":dataset,"name":"Local endpoint","base":shared_base,"color":"white"
        })).await?.error_for_status()?.json::<Value>().await?;
        let variant_id = variant["id"].as_str().unwrap();
        opening_variants::insert_line(&db, variant_id, &Line {
            route: chess::parse_gap_pgn("1. Nf3 c5 2. g3 d5")?.main, start_at: 2, replaces: true,
        })?;
        db.execute("DELETE FROM coverage_gap_page", [])?;
        db.execute("DELETE FROM coverage_view", [])?;
        seed_gap(&db, "shared-crossing", &shared_base, variant_id, "1. Nf3 d5", false)?;

        let crossing_pgn = "1. Nf3 d5 2. g3 c5 3. Bg2 Nf6";
        let crossing = chess::parse_gap_pgn(crossing_pgn)?.main;
        // The last position has rejoined shared coverage. Its ownership
        // must not mask the local learner reply earlier in the paste.
        let book = resolve(&db, &shared_base, "white", variant_id, &|| false)?;
        assert!(matches!(book.scope(&crossing, "white")?, Scope::Shared(_)));
        let crossed_position = chess::position_id(&chess::board_at(&crossing, 4)?);
        assert!(!book.replies.contains_key(&crossed_position));
        let prior_basis = basis(&db, &shared_base, "white", variant_id)?;
        let draft = json!({"address":{"kind":"gap","report":"shared-crossing","gap":0},"pgn":crossing_pgn});
        let exact = super::command(&dataset, &serde_json::from_value(draft.clone())?, &prior_basis)?;
        let rejected_preview = post("/preview", draft.clone()).await?;
        assert!(
            !rejected_preview.status().is_success(),
            "shared preview accepted the variant-local reply before later shared re-entry"
        );
        assert_eq!(
            rejected_preview.json::<Value>().await?["error"],
            "This continuation enters the variant. Save the shared segment first."
        );
        let rejected_save = post("/save", json!({"dataset":dataset,"command":exact,"draft":draft})).await?;
        assert!(!rejected_save.status().is_success());
        assert_eq!(
            rejected_save.json::<Value>().await?["error"],
            "This continuation enters the variant. Save the shared segment first."
        );
        assert_eq!(basis(&db, &shared_base, "white", variant_id)?, prior_basis);
        assert!(
            catalog::current_opening_reply(&db, &shared_base, &crossed_position)?.is_none()
        );
        let trimmed = json!({"address":{"kind":"gap","report":"shared-crossing","gap":0},"pgn":"1. Nf3 d5 2. g3"});
        let preview = post("/preview", trimmed.clone()).await?.error_for_status()?.json::<Value>().await?;
        assert_eq!(preview["destination"], "base");
        let saved = post("/save", json!({
            "dataset":dataset,"draft":trimmed,"command":preview["command"]
        })).await?.error_for_status()?.json::<Value>().await?;
        assert_eq!(saved["destination"], "base");

        let preview = post("/preview", compare_draft.clone()).await?.error_for_status()?.json::<Value>().await?;
        assert_eq!(preview["moves"], json!(["Bc4", "Bb5"]));
        let expected = json!({"draft":compare_draft,"command":preview["command"],"dataset":preview["dataset"]});
        let changed = catalog::prepare_opening(&opening("1. e4 e5 2. Nf3 Nc6 3. Be2")?)?;
        let reply_position = changed.cards.last().context("Missing replacement reply")?.position.clone();
        let edit_base = base.clone();
        writer.foreground(move |db| {
            let tx = db.transaction()?;
            let choices = [(reply_position, "f1e2".into())].into();
            let plan = crate::opening_replacement::plan(&tx, &edit_base, "white", &choices, &[changed])?;
            crate::db::interactive::opening_authoring::apply_replacement(&tx, &edit_base, &plan)?;
            tx.commit()?;
            Ok(())
        }).await?;

        let stale = post("/compare", expected).await?;
        assert_eq!(stale.status(), StatusCode::CONFLICT, "comparison dispatched after the base reply changed");
        assert_eq!(stale.json::<Value>().await?["code"], "stale_gap");
        assert_eq!(engine_calls.load(Ordering::SeqCst), 1);
        let current = post("/preview", compare_draft.clone()).await?.error_for_status()?.json::<Value>().await?;
        assert_eq!(current["moves"], json!(["Be2", "Bb5"]));
        let fresh = post("/compare", json!({
            "draft":compare_draft,"command":current["command"],"dataset":current["dataset"]
        })).await?.error_for_status()?.json::<Value>().await?;
        assert_eq!(fresh["evaluation"]["status"], "busy");
        assert_eq!(fresh["command"], current["command"]);
        assert_eq!(engine_calls.load(Ordering::SeqCst), 2);

        let mut replacement = compare_draft.clone();
        replacement["pgn"] = json!("1. e4 e5 2. Nf3 Nc6 3. d4");
        let next = post("/preview", replacement.clone()).await?.error_for_status()?.json::<Value>().await?;
        post("/save", json!({"draft":replacement,"command":next["command"],"dataset":next["dataset"]}))
            .await?.error_for_status()?;
        let stale = post("/preview", removed_draft.clone()).await?;
        assert_eq!(stale.status(), StatusCode::CONFLICT, "removal preview substituted the current alternate");
        assert_eq!(stale.json::<Value>().await?["code"], "stale_gap");
        let new_basis = basis(&db, &base, "white", id)?;
        let stale_command = super::command(&dataset, &serde_json::from_value(removed_draft.clone())?, &new_basis)?;
        let stale_save = post("/save", json!({"draft":removed_draft,"command":stale_command,"dataset":dataset})).await?;
        assert_eq!(stale_save.status(), StatusCode::CONFLICT);
        assert_eq!(stale_save.json::<Value>().await?["code"], "stale_gap");
        assert_eq!(basis(&db, &base, "white", id)?, new_basis);
        let replacement = browse(id.into()).await?.error_for_status()?.json::<Value>().await?;
        assert_eq!(replacement["replacements"][0]["alternate"], "d2d4");

        let mut public = compare_draft.clone();
        public["pgn"] = json!("1. e4 e5 2. Nf3 d6 3. c3 c5 4. d4");
        let public_preview = post("/preview", public.clone()).await?.error_for_status()?.json::<Value>().await?;
        post("/save", json!({"draft":public,"command":public_preview["command"],"dataset":dataset}))
            .await?.error_for_status()?;
        let mut alternate = compare_draft;
        alternate["pgn"] = json!("1. e4 e5 2. Nf3 Nc6 3. d4");
        let addressed = serde_json::from_value::<Draft>(alternate.clone())?;
        let observed = basis(&db, &base, "white", id)?;
        let envelope = json!({"draft":alternate,"command":super::command(&dataset,&addressed,&observed)?,
            "dataset":dataset});
        let staged = serde_json::from_value::<Save>(envelope.clone())?;
        let draft_id = draft_identity(&staged.draft)?;
        let PreparedSave::Pending(staged_edit) = prepare_save(
            &mut Database::read(&database)?, &staged, &draft_id, &|| false,
        )? else {
            anyhow::bail!("Expected a fresh variant save preparation");
        };
        let position = chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6")?.main;
        let board = chess::board_at(&position, position.moves.len())?;
        let protected_route = chess::Route { fen: chess::fen(&board), moves: vec!["f1e2".into()] };
        for (report, lead) in [
            ("protected-variant", "1. e4 e5 2. Nf3 Nc6 3. d4 a6"),
            ("protected-decision", "1. e4 e5 2. Nf3 Nc6"),
        ] {
            db.execute("DELETE FROM coverage_gap_page", [])?;
            db.execute("DELETE FROM coverage_view", [])?;
            seed_gap(&db, report, &base, id, lead, true)?;
        }
        let occupied = async {
            tokio::time::timeout(std::time::Duration::from_secs(2), gate.started.notified()).await?;
            let result = writer.foreground(move |db| {
                let tx = db.transaction()?;
                let puzzle = catalog::apply_authored_tactic(&tx, &catalog::prepare_tactic(catalog::TacticInput {
                    name: "Variant disclosure fixture", route: &protected_route,
                    answers: &protected_route.moves, source: None,
                })?, None)?;
                crate::tactic_capture::bind_solution(&tx, &puzzle)?;
                crate::study_store::issue(&tx, Some((&puzzle.id, "tactic")))?;
                tx.commit()?;
                Ok(())
            }).await;
            gate.release.notify_one();
            result
        };
        gate.hold.store(true, Ordering::SeqCst);
        let (late, activated) = tokio::join!(post("/compare", envelope.clone()), occupied);
        activated?;
        let late = late?;
        assert_eq!(late.status(), StatusCode::CONFLICT);
        let withheld = late.json::<Value>().await?;
        assert_eq!(withheld["code"], "opening_answer_withheld");
        assert_eq!(engine_calls.load(Ordering::SeqCst), 3);

        let protected = browse(id.into()).await?.error_for_status()?.json::<Value>().await?;
        assert_eq!(protected["withheld"], true);
        let remaining = protected["replacements"].as_array().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0]["alternate"], "c2c3", "an unrelated override stays available");
        assert_eq!(remaining[0]["route"]["moves"], json!(["e2e4", "e7e5", "g1f3", "d7d6", "c2c3"]));
        let still_public = post("/preview", public).await?.error_for_status()?.json::<Value>().await?;
        assert_eq!(still_public["moves"], json!(["d4", "c3"]));
        let mut matching = alternate.clone();
        matching["pgn"] = json!("1. e4 e5 2. Nf3 Nc6 3. Be2");
        for draft in [
            matching,
            alternate,
            json!({"address":{"kind":"gap","report":"protected-variant","gap":0},
                "pgn":"1. e4 e5 2. Nf3 Nc6 3. d4 a6 4. Nc3"}),
            json!({"address":{"kind":"gap","report":"protected-decision","gap":0},
                "pgn":"1. e4 e5 2. Nf3 d6 3. c3"}),
        ] {
            let preview = post("/preview", draft.clone()).await?;
            assert_eq!(preview.status(), StatusCode::CONFLICT);
            assert_eq!(preview.json::<Value>().await?, withheld);
            if draft["address"]["kind"] == "override" {
                let current = serde_json::from_value::<Draft>(draft.clone())?;
                let command = super::command(&dataset, &current, &observed)?;
                for operation in ["/compare", "/save"] {
                    let reply = post(operation, json!({"draft":draft,"command":command,"dataset":dataset})).await?;
                    assert_eq!(reply.status(), StatusCode::CONFLICT);
                    assert_eq!(reply.json::<Value>().await?, withheld);
                }
            }
        }
        assert_eq!(engine_calls.load(Ordering::SeqCst), 3, "an active blind exercise starts no follow-up engine work");
        let staged_address = staged.draft.address;
        let blocked = writer.foreground(move |db| commit_save(db, staged_edit, &draft_id, staged_address))
            .await.unwrap_err();
        assert!(blocked.is::<OpeningAnswerWithheld>());
        assert_eq!(basis(&db, &base, "white", id)?, observed, "no withheld candidate wrote content");
        let accepted_replay = json!({"draft":{"address":accepted["address"],"pgn":"1. e4 e5 2. Nf3 Nc6 3. Bb5"},
            "command":accepted["command"],"dataset":dataset});
        assert_eq!(post("/save", accepted_replay).await?.error_for_status()?.json::<Value>().await?, accepted);

        // The override itself is visible. Only the engine continuation
        // exposes the decision after 3.d4 exd4, issued during analysis.
        writer.foreground(|db| crate::study_store::issue(db, None)).await?;
        gate.evaluate.store(true, Ordering::SeqCst);
        let allowed = post("/compare", envelope.clone()).await?.error_for_status()?.json::<Value>().await?;
        let lines = allowed["evaluation"]["lines"].as_array().context("comparison lines")?;
        assert!(lines.iter().any(|line| line["variation"] == json!(["d2d4","e5d4","f3d4"])));
        let later = chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. d4 exd4")?.main;
        let later_board = chess::board_at(&later, later.moves.len())?;
        let later_route = chess::Route { fen: chess::fen(&later_board), moves: vec!["f3d4".into()] };
        gate.hold.store(true, Ordering::SeqCst);
        let issue_during_search = async {
            tokio::time::timeout(std::time::Duration::from_secs(2), gate.started.notified()).await?;
            let result = writer.foreground(move |db| {
                let tx = db.transaction()?;
                let puzzle = catalog::apply_authored_tactic(&tx, &catalog::prepare_tactic(catalog::TacticInput {
                    name: "Analysis continuation", route: &later_route, answers: &later_route.moves, source: None,
                })?, None)?;
                crate::tactic_capture::bind_solution(&tx, &puzzle)?;
                crate::study_store::issue(&tx, Some((&puzzle.id, "tactic")))?;
                tx.commit()?;
                Ok(())
            }).await;
            gate.release.notify_one();
            result
        };
        let (returned, issued) = tokio::join!(post("/compare", envelope.clone()), issue_during_search);
        issued?;
        let returned = returned?;
        assert_eq!(returned.status(), StatusCode::CONFLICT, "comparison exposed an engine continuation");
        assert_eq!(returned.json::<Value>().await?, withheld);
        writer.foreground(|db| crate::study_store::issue(db, None)).await?;
        let restored = post("/compare", envelope).await?.error_for_status()?.json::<Value>().await?;
        assert_eq!(restored, allowed);
        assert_eq!(basis(&db, &base, "white", id)?, observed);
        Ok(())
    }
    .await;
    server.abort();
    engine.abort();
    result
}
