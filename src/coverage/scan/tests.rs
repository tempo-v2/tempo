use super::*;

#[test]
fn coverage_drains_with_a_saturated_shared_pool() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("pool.sqlite");
    let db = Database::init(&path)?;
    let day = crate::daily_store::day_at(chrono::Utc::now().timestamp())?;
    let wrong = format!("{}-other", db::dataset(&db)?);
    let scan = Scan {
        repertoire: "test".into(), color: "white".into(), variant: None,
        dataset: Some(wrong.clone()), through: 2,
        route: chess::Route { fen: chess::fen(&chess::position("")?), moves: vec![] },
    };
    let (_stop, shutdown) = watch::channel(false);
    let (writer, thread) = crate::writer::Writer::start_joinable(db, None, shutdown.clone())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all().max_blocking_threads(1).build()?;
    let result = runtime.block_on(async {
        let (release, hold) = std::sync::mpsc::channel();
        let (started, ready) = tokio::sync::oneshot::channel();
        let occupied = tokio::task::spawn_blocking(move || {
            let _ = started.send(());
            let _ = hold.recv_timeout(Duration::from_secs(5));
        });
        ready.await?;
        // Both real consumers must reach the dataset fence without a
        // model invocation, then release their slots before pool relief.
        let admission = ScanAdmission::reserve()?;
        let outcome = tokio::time::timeout(Duration::from_secs(2), async {
            let scan_error = prepare(path.clone(), writer.clone(), shutdown, admission, scan)
                .await.unwrap_err();
            assert!(scan_error.0.is::<db::DatasetMismatch>());
            let nightly = super::super::priority::run_nightly_until(
                path, writer.clone(), wrong, day, Instant::now() + Duration::from_secs(2),
            ).await;
            assert!(nightly.unwrap_err().is::<db::DatasetMismatch>());
            super::super::drain().await;
            assert!(!occupied.is_finished());
        }).await;
        release.send(())?;
        occupied.await?;
        outcome?;
        Ok::<_, anyhow::Error>(())
    });
    writer.close();
    thread.join().unwrap()?;
    result
}

#[tokio::test]
async fn report_publication_respects_lock_caller_and_study() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization, TransactionOperation};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("publication.sqlite");
    let db = Database::init(&path)?;
    db.busy_timeout(Duration::from_secs(4))?;
    let plan = catalog::prepare_opening(&catalog::OpeningInput {
        name: "Queen's pawn".into(), color: "white".into(), start_at: 0,
        route: chess::parse_gap_pgn("1. d4")?.main,
    })?;
    let scan = Scan {
        repertoire: catalog::apply_opening(&db, &plan, None, true)?,
        color: "white".into(), variant: None, dataset: Some(db::dataset(&db)?), through: 2,
        route: chess::Route { fen: chess::fen(&chess::position("")?), moves: vec![] },
    };
    let bytes = serde_json::to_vec(&json!({
        "model":CURRENT_MODEL, "gaps":[], "reach":{}, "paths":[],
        "ended":1., "conflict":0., "unresolved":0.
    }))?;
    let (_owner, caller) = watch::channel(());
    let (_service, shutdown) = watch::channel(false);
    let life = Lifetime { deadline: Instant::now() + Duration::from_secs(10), caller, shutdown };
    let (disconnect, disconnected) = watch::channel(());
    let mut disconnect = Some(disconnect);
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let mut entered = Some(entered);
    let (release, hold) = std::sync::mpsc::channel();
    db.authorizer(Some(move |ctx: AuthContext<'_>| {
        if let AuthAction::Transaction { operation } = ctx.action {
            match operation {
                TransactionOperation::Begin => {
                    if let Some(signal) = entered.take() {
                        let _ = signal.send(());
                        let _ = hold.recv_timeout(Duration::from_secs(2));
                    }
                }
                TransactionOperation::Rollback => {}
                // COMMIT is prepared after the application-level guard.
                _ => drop(disconnect.take()),
            }
        }
        Authorization::Allow
    }));
    let (writer, thread) = crate::writer::Writer::start_joinable(db, None, life.shutdown.clone())?;
    let captured = snapshot(&path, &scan, &life)?;
    let lock = Connection::open(&path)?;
    lock.execute_batch("BEGIN IMMEDIATE")?;
    let blocked = publish(&writer, scan.clone(), captured, life.clone(), &bytes);
    tokio::pin!(blocked);
    tokio::select! {
        result = &mut blocked => anyhow::bail!("Publication skipped BEGIN: {result:?}"),
        signal = tokio::time::timeout(Duration::from_secs(2), waiting) => signal??,
    }
    let study = writer.study(|db| Ok(db.query_row("SELECT count(*) FROM coverage_report", [], |r| r.get::<_, i64>(0))?));
    tokio::pin!(study);
    tokio::select! {
        biased;
        _ = &mut study => anyhow::bail!("Study ran before writer release"),
        _ = tokio::task::yield_now() => {}
    }
    assert_eq!(writer.queued_study(), 1);
    release.send(())?;
    let (busy, count) = tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(&mut blocked, &mut study)
    }).await?;
    assert!(matches!(busy.unwrap_err().downcast_ref::<ScanFailure>(), Some(ScanFailure::Busy)));
    assert_eq!(count?, 0);
    lock.execute_batch("ROLLBACK")?;

    let cancelled = Lifetime { caller: disconnected, ..life.clone() };
    let captured = snapshot(&path, &scan, &cancelled)?;
    let error = publish(&writer, scan.clone(), captured, cancelled, &bytes).await.unwrap_err();
    assert!(matches!(error.downcast_ref::<ScanFailure>(), Some(ScanFailure::Cancelled)));
    let retry = snapshot(&path, &scan, &life)?;
    assert!(retry.input.is_some());
    let id = publish(&writer, scan.clone(), retry, life.clone(), &bytes).await?;
    let cached = snapshot(&path, &scan, &life)?;
    assert_eq!(cached.id, id);
    assert!(cached.input.is_none());
    assert_eq!(lock.query_row(
        "SELECT count(*) FROM coverage_report JOIN coverage_view ON coverage_view.report_id=coverage_report.id JOIN coverage_rank_input USING(report_id)",
        [], |r| r.get::<_, i64>(0))?, 1);
    writer.close();
    thread.join().unwrap()?;
    Ok(())
}

#[test]
fn forecast_uses_effective_replies_and_rejects_predecessor_cache() -> Result<()> {
    use crate::opening_catalog;

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("forecast-input.sqlite");
    let db = Database::init(&path)?;
    let plan = |pgn| {
        catalog::prepare_opening(&catalog::OpeningInput {
            name: "Queen's pawn".into(),
            color: "white".into(),
            start_at: 0,
            route: chess::parse_gap_pgn(pgn)?.main,
        })
    };
    let active_plan = plan("1. d4")?;
    let repertoire = catalog::apply_opening(&db, &active_plan, None, true)?;
    let retained = plan("1. c4")?;
    let held = opening_catalog::stage_reply_payload(&db, &repertoire, "Held", "white", &retained.cards[0])?;
    db.execute("UPDATE cards SET quarantined=1 WHERE id=?1", [&held])?;
    let generation = opening_catalog::head(&db, &repertoire, "white")?;
    opening_catalog::stage_reply(&db, &repertoire, "white", generation, &held, None)?;
    db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('linked',?1,'white','Linked')", [&repertoire])?;
    let dataset = db::dataset(&db)?;
    let active = catalog::current_opening_reply(&db, &repertoire, &active_plan.cards[0].position)?.unwrap();
    let (_owner, caller) = watch::channel(());
    let (_service, shutdown) = watch::channel(false);
    let life = Lifetime { deadline: Instant::now() + Duration::from_secs(5), caller, shutdown };

    for variant in [None, Some("linked".into())] {
        let scan = Scan {
            repertoire: repertoire.clone(), color: "white".into(),
            variant, dataset: Some(dataset.clone()), through: 2,
            route: chess::Route { fen: chess::fen(&chess::position("")?), moves: vec![] },
        };
        let rev = revision(&db, &repertoire)?;
        let mut old_id = super::super::predecessor_report_id(&dataset, rev, &scan)?;
        if let Some(variant) = &scan.variant {
            let basis = crate::opening_variants::basis(&db, &repertoire, "white", variant)?;
            old_id = super::super::variant_report_id(&old_id, &basis)?;
            db.execute("INSERT INTO coverage_report VALUES(?1,?2,?3,?4,'{}')",
                (&old_id, &repertoire, rev, serde_json::to_string(&scan)?))?;
            db.execute("INSERT INTO coverage_variant_report VALUES(?1,?2,?3,?4)",
                (&old_id, variant, basis.lines, basis.variant))?;
        } else {
            db.execute("INSERT INTO coverage_report VALUES(?1,?2,?3,?4,'{}')",
                (&old_id, &repertoire, rev, serde_json::to_string(&scan)?))?;
            assert_eq!(super::super::check_command_dataset(&db, None, &old_id)?, dataset);
        }
        let captured = snapshot(&path, &scan, &life)?;
        assert_ne!(captured.id, old_id);
        let input: serde_json::Value = serde_json::from_slice(&captured.input.context("Reused obsolete forecast")?)?;
        let cards = input["cards"].as_array().unwrap();
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["answers"], json!(["d2d4"]));
        assert_eq!(cards[0]["quarantined"], false);
        if scan.variant.is_none() {
            assert_eq!(cards[0]["id"], active.id);
        }
        assert!(!super::super::fresh(&db, &old_id, &scan, rev)?);
        db.execute("INSERT INTO coverage_report VALUES(?1,?2,?3,?4,'{}')",
            (&captured.id, &repertoire, rev, serde_json::to_string(&scan)?))?;
        assert!(snapshot(&path, &scan, &life)?.input.is_none());
    }
    Ok(())
}

fn seed_local_gap(db: &Connection, id: &str, scan: &Scan, moves: &[String]) -> Result<()> {
    let variant = scan.variant.as_deref().unwrap();
    let basis = crate::opening_variants::basis(db, &scan.repertoire, &scan.color, variant)?;
    let lead = chess::Route {
        fen: scan.route.fen.clone(),
        moves: scan.route.moves.iter().chain(moves).cloned().collect(),
    };
    let fen = chess::fen(&chess::board_at(&lead, lead.moves.len())?);
    let forecast = serde_json::from_value::<Forecast>(json!({
        "model":CURRENT_MODEL, "gaps":[{"fen":fen,"moves":moves,"probability":1.0,"variant_owned":true}],
        "reach":{},"paths":[],"ended":0.,"conflict":0.,"unresolved":0.
    }))?;
    db.execute(
        "INSERT INTO coverage_report VALUES(?1,?2,?3,?4,?5)",
        (
            id,
            &scan.repertoire,
            basis.replies,
            serde_json::to_string(scan)?,
            serde_json::to_string(&forecast)?,
        ),
    )?;
    db.execute(
        "INSERT INTO coverage_variant_report VALUES(?1,?2,?3,?4)",
        (id, variant, basis.lines, basis.variant),
    )?;
    Projection::prepare(&forecast)?.insert(db, id)
}

fn preview_admission() -> Result<crate::optional_read::Admission> {
    let reader = crate::optional_read::Reader::VariantPreview;
    crate::optional_read::Admission::new(reader, reader.deadline())
}

fn variant_preview(value: serde_json::Value, dataset: &str) -> Result<crate::variant_authoring::Preview> {
    Ok(crate::variant_authoring::Preview { draft: serde_json::from_value(value)?, dataset: dataset.into() })
}

#[tokio::test]
async fn variant_scan_and_gap_save_require_an_authored_route_witness() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("variant-ownership.sqlite");
    let db = Database::init(&path)?;
    let route = |pgn| Ok::<_, anyhow::Error>(chess::parse_gap_pgn(pgn)?.main);
    let opening = catalog::OpeningInput {
        name: "Italian".into(),
        color: "white".into(),
        start_at: 0,
        route: route("1. e4 e5 2. Nf3 Nc6 3. Bc4")?,
    };
    let base = catalog::save_opening(&db, &opening, None)?;
    let dataset = db::dataset(&db)?;
    let other_path = folder.path().join("another-dataset.sqlite");
    let other = Database::init(&other_path)?;
    let other_dataset = db::dataset(&other)?;
    assert_ne!(dataset, other_dataset);
    assert_eq!(catalog::save_opening(&other, &opening, None)?, base);
    for db in [&db, &other] {
        db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('variant',?1,'white','Variant')", [&base])?;
    }

    let (_owner, caller) = watch::channel(());
    let (_service, shutdown) = watch::channel(false);
    let life = Lifetime {
        deadline: Instant::now() + Duration::from_secs(5),
        caller,
        shutdown,
    };
    let start = |pgn| -> Result<String> {
        let route = route(pgn)?;
        Ok(chess::fen(&chess::board_at(&route, route.moves.len())?))
    };
    let scan_from = |fen: String, move_: &str| Scan {
        repertoire: base.clone(),
        color: "white".into(),
        variant: Some("variant".into()),
        dataset: Some(dataset.clone()),
        through: 6,
        route: chess::Route {
            fen,
            moves: vec![move_.into()],
        },
    };
    let draft = |report: &str, fen: &str, pgn: &str| {
        json!({
            "address":{"kind":"gap","report":report,"gap":0},
            "pgn":format!(r#"[SetUp "1"]
[FEN "{fen}"]

{pgn}"#)
        })
    };

    let mut pinned = scan_from(start("1. e4")?, "e7e5");
    let original = snapshot(&path, &pinned, &life)?;
    let worker_input: serde_json::Value = serde_json::from_slice(&original.input.unwrap())?;
    assert!(worker_input.get("dataset").is_none());
    assert!(
        matches!(snapshot(&other_path, &pinned, &life), Err(error)
            if error.is::<crate::opening_variants::DatasetChanged>()),
        "A variant scan reached another dataset with the same repertoire and variant IDs"
    );
    pinned.dataset = Some(other_dataset);
    let addressed = snapshot(&other_path, &pinned, &life)?;
    assert_ne!(original.id, addressed.id);
    pinned.dataset = None;
    assert!(
        matches!(snapshot(&other_path, &pinned, &life), Err(error)
            if error.is::<crate::opening_variants::DatasetChanged>()),
        "A variant scan accepted a missing dataset"
    );

    let flank = start("1. c4")?;
    let unrelated = scan_from(flank.clone(), "e7e5");
    let forecast = snapshot(&path, &unrelated, &life);
    assert!(
        matches!(forecast, Err(error) if error.is::<crate::opening_variants::UnownedScope>())
    );
    // An old report's owner flag cannot authorize an edit on its own.
    seed_local_gap(&db, "unrelated", &unrelated, &[])?;
    let rejected = crate::variant_authoring::preview(
        path.clone(), preview_admission()?,
        variant_preview(draft("unrelated", &flank, "1... e5 2. Nc3"), &dataset)?,
    )
    .await;
    assert!(
        matches!(rejected, Err(error) if error.0.is::<crate::opening_variants::UnownedScope>())
    );
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM opening_variant_line", [], |row| row
            .get::<_, usize>(
            0
        ))?,
        0
    );

    crate::opening_variants::insert_line(
        &db,
        "variant",
        &crate::opening_variants::Line {
            route: route("1. e4 e5 2. Nf3 Nc6 3. Bb5")?,
            start_at: 4,
            replaces: true,
        },
    )?;
    let ruy = start("1. e4 e5 2. Nf3 Nc6 3. Bb5")?;
    let local = scan_from(ruy.clone(), "a7a6");
    let forecast: serde_json::Value =
        serde_json::from_slice(&snapshot(&path, &local, &life)?.input.unwrap())?;
    assert_eq!(forecast["variant_owned"], true);
    seed_local_gap(&db, "local", &local, &[])?;
    let draft = draft("local", &ruy, "3... a6 4. Ba4");
    let writer = crate::writer::Writer::start(db, None)?;
    let Json(preview) =
        crate::variant_authoring::preview(path.clone(), preview_admission()?, variant_preview(draft.clone(), &dataset)?)
            .await
            .map_err(|error| error.0)?;
    assert_eq!(preview["destination"], "variant");
    let Json(accepted) = crate::variant_authoring::save(
        path.clone(),
        writer,
        serde_json::from_value(
            json!({"draft":draft,"command":preview["command"],"dataset":preview["dataset"]}),
        )?,
    )
    .await
    .map_err(|error| error.0)?;
    assert_eq!(accepted["destination"], "variant");
    let db = Database::read(&path)?;
    let position = start("1. e4 e5 2. Nf3 Nc6")?;
    let replacement = chess::position_id(&chess::position(&position)?);
    // A save from the exact local FEN recovered an authored lead-in so
    // removing the explicit replacement also finds its continuation.
    assert_eq!(
        crate::opening_variants::removal(&db, "variant", &replacement, "f1b5", &|| false, |_| Ok(()))?.len(),
        2
    );
    shared_transposition_can_save_to_local_endpoint().await
}

async fn shared_transposition_can_save_to_local_endpoint() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("forecast-ownership.sqlite");
    let db = Database::init(&path)?;
    let route = |pgn| Ok::<_, anyhow::Error>(chess::parse_gap_pgn(pgn)?.main);
    let opening = |pgn| {
        Ok::<_, anyhow::Error>(catalog::OpeningInput {
            name: "Base".into(),
            color: "white".into(),
            start_at: 0,
            route: route(pgn)?,
        })
    };
    let base = catalog::save_opening(&db, &opening("1. Nf3 d5 2. g3")?, None)?;
    catalog::save_opening(&db, &opening("1. Nf3 c5 2. c4")?, Some(&base))?;
    db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('variant',?1,'white','Variant')", [&base])?;
    let local = route("1. Nf3 c5 2. g3 d5")?;
    crate::opening_variants::insert_line(
        &db,
        "variant",
        &crate::opening_variants::Line {
            route: local.clone(),
            start_at: 2,
            replaces: true,
        },
    )?;
    let dataset = db::dataset(&db)?;
    let scan = Scan {
        repertoire: base,
        color: "white".into(),
        variant: Some("variant".into()),
        dataset: Some(dataset.clone()),
        through: 3,
        route: route("1. Nf3 d5 2. g3")?,
    };
    let (_owner, caller) = watch::channel(());
    let (_service, shutdown) = watch::channel(false);
    let life = Lifetime {
        deadline: Instant::now() + Duration::from_secs(5),
        caller,
        shutdown,
    };
    let payload: serde_json::Value =
        serde_json::from_slice(&snapshot(&path, &scan, &life)?.input.unwrap())?;
    assert_eq!(payload["variant_owned"], false);
    let positions = payload["local"].as_array().unwrap();
    for ply in 2..=4 {
        let fen = chess::fen(&chess::board_at(&local, ply)?);
        // Includes the deliberate replacement, the following opponent
        // position, and the endpoint without a saved learner response.
        assert!(positions.contains(&json!(fen)));
    }
    let endpoint = chess::position_id(&chess::board_at(&local, 4)?);
    assert!(
        !payload["cards"]
            .as_array()
            .unwrap()
            .iter()
            .any(|card| card["id"] == endpoint)
    );

    let moves = ["c7c5".into()];
    seed_local_gap(&db, "transposed", &scan, &moves)?;
    let writer = crate::writer::Writer::start(db, None)?;
    let draft = json!({
        "address":{"kind":"gap","report":"transposed","gap":0},
        "pgn":"1. Nf3 d5 2. g3 c5 3. Bg2"
    });
    let Json(preview) =
        crate::variant_authoring::preview(path.clone(), preview_admission()?, variant_preview(draft.clone(), &dataset)?)
            .await
            .map_err(|error| error.0)?;
    assert_eq!(preview["destination"], "variant");
    let Json(receipt) = crate::variant_authoring::save(
        path,
        writer,
        serde_json::from_value(json!({
            "draft":draft,"command":preview["command"],"dataset":preview["dataset"]
        }))?,
    )
    .await
    .map_err(|error| error.0)?;
    assert_eq!(receipt["destination"], "variant");
    Ok(())
}

#[tokio::test]
async fn variant_reentry_follows_changed_shared_coverage_without_restoring_discarded_moves()
-> Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("shared-reentry.sqlite");
    let db = Database::init(&path)?;
    let route = |pgn| Ok::<_, anyhow::Error>(chess::parse_gap_pgn(pgn)?.main);
    let input = |pgn| {
        Ok::<_, anyhow::Error>(catalog::OpeningInput {
            name: "Base line".into(),
            color: "white".into(),
            route: route(pgn)?,
            start_at: 0,
        })
    };
    let base = catalog::save_opening(&db, &input("1. Nf3 d5 2. g3 c5 3. Bg2")?, None)?;
    catalog::save_opening(&db, &input("1. Nf3 c5 2. c4 Nc6 3. Nc3")?, Some(&base))?;
    for variant in ["new", "retained"] {
        db.execute(
            "INSERT INTO opening_variant(id,base,color,name) VALUES(?1,?2,'white',?1)",
            (variant, &base),
        )?;
    }
    let pgn = "1. Nf3 c5 2. g3 d5 3. Bg2";
    let old_route = route(pgn)?;
    crate::opening_variants::insert_line(
        &db,
        "retained",
        &crate::opening_variants::Line {
            route: old_route.clone(),
            start_at: 2,
            replaces: true,
        },
    )?;
    let dataset = db::dataset(&db)?;
    let writer = crate::writer::Writer::start(db, None)?;
    let draft = json!({
        "address":{"kind":"override","base":base,"color":"white","variant":"new","ply":2},
        "pgn":pgn
    });
    let Json(preview) =
        crate::variant_authoring::preview(path.clone(), preview_admission()?, variant_preview(draft.clone(), &dataset)?)
            .await
            .map_err(|error| error.0)?;
    assert_eq!(preview["shared_reentry"], true);
    let Json(accepted) = crate::variant_authoring::save(
        path.clone(),
        writer.clone(),
        serde_json::from_value(
            json!({"draft":draft,"command":preview["command"],"dataset":preview["dataset"]}),
        )?,
    )
    .await
    .map_err(|error| error.0)?;
    assert_eq!(accepted["destination"], "variant");
    let lead = route("1. Nf3 c5 2. g3 d5")?;
    let position = chess::position_id(&chess::board_at(&lead, lead.moves.len())?);
    let (_owner, caller) = watch::channel(());
    let (_service, shutdown) = watch::channel(false);
    let life = Lifetime {
        deadline: Instant::now() + Duration::from_secs(5),
        caller,
        shutdown,
    };
    let forecast_input = |variant: &str| -> Result<(String, serde_json::Value)> {
        let scan = Scan {
            repertoire: base.clone(),
            color: "white".into(),
            variant: Some(variant.into()),
            dataset: Some(dataset.clone()),
            route: lead.clone(),
            through: 6,
        };
        let snapshot = snapshot(&path, &scan, &life)?;
        let request: serde_json::Value = serde_json::from_slice(&snapshot.input.unwrap())?;
        let card = request["cards"]
            .as_array()
            .unwrap()
            .iter()
            .find(|card| card["id"] == position)
            .cloned()
            .unwrap_or_default();
        if !card.is_null() {
            assert!(request["shared"].as_array().unwrap().contains(&card["fen"]));
            assert!(!request["local"].as_array().unwrap().contains(&card["fen"]));
        }
        Ok((snapshot.id, card))
    };
    let stored = |variant: &str| -> Result<chess::Route> {
        let db = Database::read(&path)?;
        let encoded: String = db.query_row(
            "SELECT route FROM opening_variant_line WHERE variant=?1",
            [variant],
            |row| row.get(0),
        )?;
        Ok(serde_json::from_str(&encoded)?)
    };
    assert_eq!(stored("new")?, lead);
    assert_eq!(stored("retained")?, old_route);
    let retained_child = route("1. Nf3 c5 2. g3 d5 3. Bg2 Nc6 4. O-O")?;
    let mut child_lead = retained_child.clone();
    child_lead.moves.pop();
    writer
        .foreground(move |db| {
            crate::opening_variants::insert_line(
                db,
                "retained",
                &crate::opening_variants::Line {
                    route: retained_child,
                    start_at: 6,
                    replaces: false,
                },
            )
        })
        .await?;
    let scan = Scan {
        repertoire: base.clone(),
        color: "white".into(),
        variant: Some("retained".into()),
        dataset: Some(dataset.clone()),
        route: child_lead,
        through: 6,
    };
    let child_snapshot: serde_json::Value =
        serde_json::from_slice(&snapshot(&path, &scan, &life)?.input.unwrap())?;
    assert_eq!(child_snapshot["variant_owned"], false);
    let mut before = Vec::new();
    for variant in ["new", "retained"] {
        let (report, card) = forecast_input(variant)?;
        assert_eq!(card["answers"], json!(["f1g2"]));
        before.push(report);
    }

    let changed = catalog::prepare_opening(&input("1. Nf3 d5 2. g3 c5 3. Bh3")?)?;
    let edit_base = base.clone();
    let edit_position = position.clone();
    let shared = writer
        .foreground(move |db| {
            let tx = db.transaction()?;
            let choices = [(edit_position, "f1h3".into())].into();
            let plan = crate::opening_replacement::plan(
                &tx,
                &edit_base,
                "white",
                &choices,
                &[changed],
            )?;
            let lines = crate::db::interactive::opening_authoring::apply_replacement(
                &tx, &edit_base, &plan,
            )?;
            tx.commit()?;
            Ok(lines)
        })
        .await?;
    for (variant, previous_report) in ["new", "retained"].into_iter().zip(before) {
        let (report, card) = forecast_input(variant)?;
        assert_ne!(report, previous_report);
        assert_eq!(card["answers"], json!(["f1h3"]));
    }

    writer
        .foreground(move |db| {
            for line in shared {
                crate::opening_catalog::archive_line(db, &line)?;
            }
            Ok(())
        })
        .await?;
    assert!(forecast_input("new")?.1.is_null());
    assert_eq!(stored("new")?, lead);
    Ok(())
}

#[tokio::test]
async fn the_parent_deadline_reaps_a_child_blocked_on_model_input() -> Result<()> {
    let (_owner, caller) = watch::channel(());
    let (_service, shutdown) = watch::channel(false);
    let folder = tempfile::tempdir()?;
    let pid = folder.path().join("model.pid");
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "echo $$ > \"$1\"; exec /bin/sleep 60", "model"])
        .arg(&pid);
    let life = Lifetime {
        deadline: Instant::now() + Duration::from_millis(300),
        caller,
        shutdown,
    };
    let error = evaluate(command, &vec![0; 1024 * 1024], &life, None)
        .await
        .unwrap_err();
    assert!(matches!(error.downcast_ref(), Some(ScanFailure::Timeout)));
    let pid = std::fs::read_to_string(pid)?;
    assert!(
        !std::process::Command::new("ps")
            .args(["-p", pid.trim()])
            .output()?
            .status
            .success()
    );
    Ok(())
}
