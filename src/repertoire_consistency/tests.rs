use super::*;
use crate::db::Database;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

// These fixtures deliberately contend for the same process-wide route permits.
static COMPARISON_FIXTURE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn route_admission() -> Result<optional_read::Admission> {
    optional_read::Admission::new(optional_read::Reader::RepertoireReviewRoutes, Instant::now() + READ_TIME)
}

fn opening(db: &Connection, name: &str, pgn: &str, destination: Option<&str>) -> Result<String> {
    let input = catalog::OpeningInput {
        name: name.into(),
        color: "white".into(),
        route: chess::parse_gap_pgn(pgn)?.main,
        start_at: 0,
    };
    catalog::save_opening(db, &input, destination)
}

fn request(db: &Connection, repertoire: String) -> Result<ScanRequest> {
    Ok(ScanRequest {
        selection: Selection {
            dataset: db::dataset(db)?,
            repertoire,
            color: "white".into(),
        },
        after: None,
    })
}

#[tokio::test]
async fn save_and_replay_survive_busy_optional_projections() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let database = folder.path().join("repertoire-review.sqlite");
    let mut db = Database::init(&database)?;
    let repertoire = opening(&db, "First", "1. Nf3 Nc6 2. e4 e5 *", None)?;
    opening(&db, "Second", "1. Nf3 Nf6 2. d4 e5 3. dxe5 *", Some(&repertoire))?;
    let input = request(&db, repertoire)?;
    let pairs = scan_repertoire(&mut db, input, &|| false)?.pairs;
    let pair = pairs.into_iter().find(|pair| {
        pair.replies.iter().any(|reply| reply.san == "e4")
            && pair.replies.iter().any(|reply| reply.san == "d4")
    }).context("expected adjacent authored replies")?;
    let keep = pair.replies.iter().position(|reply| reply.san == "e4").unwrap();
    let edit = Edit { address: pair.address, keep };
    let command = edit.identity()?;
    let writer = writer::Writer::start(db, None)?;
    let _optional = crate::optional_read::hold_optional_projections(&database).await?;
    let submit = || save(database.clone(), writer.clone(), Confirm {
        command: command.clone(), edit: edit.clone(),
    });
    let accepted = submit().await.map_err(|error| error.0)?.0;
    assert_eq!(accepted["command"], command);
    assert_eq!(submit().await.map_err(|error| error.0)?.0, accepted);
    Ok(())
}

#[tokio::test]
async fn scan_and_addressed_pair_routes_withhold_blind_study_answer() -> Result<()> {
    let _exclusive = COMPARISON_FIXTURE.lock().await;
    let folder = tempfile::tempdir()?;
    let database = folder.path().join("review-disclosure.sqlite");
    let mut db = Database::init(&database)?;
    let repertoire = opening(&db, "First", "1. Nf3 Nc6 2. e4 e5 *", None)?;
    opening(&db, "Second", "1. Nf3 Nf6 2. d4 e5 3. dxe5 *", Some(&repertoire))?;
    let input = request(&db, repertoire.clone())?;
    let report = scan_repertoire(&mut db, input, &|| false)?;
    let before = serde_json::to_value(&report)?;
    let pair = report.pairs.into_iter().find(|pair| pair.replies.iter().any(|reply| reply.san == "e4")
        && pair.replies.iter().any(|reply| reply.san == "d4")).context("comparison fixture")?;
    let replies = load_pair(&db, &pair.address)?;
    assert!(routes(database.clone(), route_admission()?, pair.address.clone()).await.is_ok());
    let protected_route = chess::Route { fen: replies[0].fen.clone(), moves: vec![replies[0].movement.clone()] };
    let tx = db.transaction()?;
    let puzzle = catalog::apply_authored_tactic(&tx, &catalog::prepare_tactic(catalog::TacticInput {
        name: "Blind comparison fixture", route: &protected_route, answers: &protected_route.moves, source: None,
    })?, None)?;
    crate::tactic_capture::bind_solution(&tx, &puzzle)?;
    crate::study_store::issue(&tx, Some((&puzzle.id, "tactic")))?;
    tx.commit()?;
    let protected = &pair.address.positions[0];
    let withheld = crate::study_disclosure::withheld_opening_positions(&db)?;
    assert!(withheld.contains(protected));
    let input = request(&db, repertoire)?;
    let filtered = scan_repertoire(&mut db, input, &|| false)?;
    assert!(filtered.pairs.iter().all(|pair| !pair.address.positions.contains(protected)));
    let result = routes(database.clone(), route_admission()?, pair.address.clone()).await;
    assert!(matches!(result, Err(error) if matches!(error.0.downcast_ref::<Rejected>(), Some(Rejected::Withheld))));
    let result = analyze(database.clone(), None, ComparisonTurn::reserve().unwrap(), pair.address).await;
    assert!(matches!(result, Err(error) if matches!(error.0.downcast_ref::<Rejected>(), Some(Rejected::Withheld))));
    let dataset = db::dataset(&db)?;
    let writer = writer::Writer::start(db, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let app = std::sync::Arc::new(crate::Runtime::new(database, writer.clone(), None));
    let server = tokio::spawn(axum::serve(listener, crate::router(folder.path(), port, app)).into_future());
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(5)).build()?;
    let current = async || -> Result<Value> {
        let response = client.get(format!("http://127.0.0.1:{port}/api/openings/consistency/disclosure")).send().await?;
        assert_eq!(response.status().as_u16(), 200);
        Ok(response.json().await?)
    };
    let hidden = current().await?;
    assert_eq!(hidden, json!({"dataset":dataset, "disclosure_basis":crate::opening_disclosure::basis(&withheld), "legacy_drafts_allowed":false}));
    assert_eq!(serde_json::to_value(filtered)?["disclosure_basis"], hidden["disclosure_basis"]);
    assert_ne!(before["disclosure_basis"], hidden["disclosure_basis"]);
    writer.foreground(|db| crate::study_store::issue(db, None)).await?;
    assert_eq!(current().await?, json!({"dataset":dataset, "disclosure_basis":before["disclosure_basis"], "legacy_drafts_allowed":true}));
    server.abort();
    writer.close();
    Ok(())
}

#[tokio::test]
async fn engine_comparison_withholds_a_protected_downstream_variation() -> Result<()> {
    let _exclusive = COMPARISON_FIXTURE.lock().await;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use tokio::io::{AsyncBufReadExt, BufReader};
    let folder = tempfile::Builder::new().prefix("tc").tempdir_in("/tmp")?;
    let database = folder.path().join("review.sqlite");
    let mut db = Database::init(&database)?;
    let repertoire = opening(&db, "First", "1. Nf3 Nc6 2. e4 e5 *", None)?;
    opening(&db, "Second", "1. Nf3 Nf6 2. d4 e5 3. dxe5 *", Some(&repertoire))?;
    let input = request(&db, repertoire)?;
    let pair = scan_repertoire(&mut db, input, &|| false)?.pairs.into_iter()
        .find(|pair| pair.replies.iter().any(|reply| reply.san == "e4") && pair.replies.iter().any(|reply| reply.san == "d4"))
        .context("comparison fixture")?;
    let replies = load_pair(&db, &pair.address)?;
    fn variation(fen: &str, movement: &str) -> Result<Vec<String>> {
        let mut board = chess::position(fen)?;
        let first = chess::parse_move(&board, movement)?;
        board.play_unchecked(first);
        let second = board.legal_moves().into_iter().next().context("opponent reply")?;
        board.play_unchecked(second);
        let third = board.legal_moves().into_iter().next().context("solver reply")?;
        Ok(vec![movement.into(), chess::uci(second), chess::uci(third)])
    }
    let first_variation = variation(&replies[0].fen, &replies[0].movement)?;
    let pre_move = chess::board_at(&chess::Route { fen: replies[0].fen.clone(), moves: first_variation[..2].to_vec() }, 2)?;
    assert!(!pair.address.positions.contains(&chess::position_id(&pre_move)));
    let protected_route = chess::Route { fen: chess::fen(&pre_move), moves: vec![first_variation[2].clone()] };
    let socket = wire::engine_path(&database);
    let parent = socket.parent().context("fixture socket parent")?;
    std::fs::create_dir(parent)?;
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    let owner = std::fs::metadata(&database)?.uid();
    let listener = tokio::net::UnixListener::bind(socket)?;
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut text = String::new();
            BufReader::new(&mut stream).read_line(&mut text).await.unwrap();
            let request: wire::EngineRequest = serde_json::from_str(&text).unwrap();
            let wire::EngineMode::CompareReplies { moves, .. } = request.mode else { panic!("unexpected engine mode") };
            let score = wire::Score::Centipawns { white: 0 };
            let lines = moves.iter().map(|movement| wire::ReplyLine {
                first_move: movement.clone(), score, variation: variation(&request.fen, movement).unwrap(),
            }).collect();
            wire::send(&mut stream, &wire::ReplyComparison::Evaluated {
                engine: "fixture".into(), depth: wire::REPLY_COMPARISON_DEPTH,
                best: wire::Root { first_move: moves[0].clone(), score }, lines,
            }).await.unwrap();
        }
    });
    let endpoint = opening_engine::Endpoint::new(&database, owner);
    let response = analyze(database.clone(), Some(endpoint.clone()), ComparisonTurn::reserve().unwrap(), pair.address.clone()).await.map_err(|error| error.0)?;
    let payload: Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 64 * 1024).await?)?;
    assert_eq!(payload["status"], "compared");
    let tx = db.transaction()?;
    let puzzle = catalog::apply_authored_tactic(&tx, &catalog::prepare_tactic(catalog::TacticInput {
        name: "Blind downstream fixture", route: &protected_route, answers: &protected_route.moves, source: None,
    })?, None)?;
    crate::tactic_capture::bind_solution(&tx, &puzzle)?;
    crate::study_store::issue(&tx, Some((&puzzle.id, "tactic")))?;
    tx.commit()?;
    assert!(load_pair(&db, &pair.address).is_ok(), "roots stay authorized");
    let result = analyze(database, Some(endpoint), ComparisonTurn::reserve().unwrap(), pair.address).await;
    server.abort();
    assert!(matches!(result, Err(error) if matches!(error.0.downcast_ref::<Rejected>(), Some(Rejected::Withheld))));
    Ok(())
}

#[tokio::test]
async fn pair_routes_return_exact_targets_and_refuse_a_changed_pair_basis() -> Result<()> {
    let _exclusive = COMPARISON_FIXTURE.lock().await;
    let folder = tempfile::tempdir()?;
    let database = folder.path().join("review-target-basis.sqlite");
    let mut db = Database::init(&database)?;
    let repertoire = opening(&db, "First", "1. Nf3 Nc6 2. e4 e5 *", None)?;
    opening(&db, "Second", "1. Nf3 Nf6 2. d4 e5 3. dxe5 *", Some(&repertoire))?;
    let input = request(&db, repertoire.clone())?;
    let pair = scan_repertoire(&mut db, input, &|| false)?.pairs.into_iter()
        .find(|pair| pair.replies.iter().any(|reply| reply.san == "e4") && pair.replies.iter().any(|reply| reply.san == "d4"))
        .context("comparison fixture")?;
    let reply = routes(database.clone(), route_admission()?, pair.address.clone()).await.map_err(|e| e.0)?;
    let payload: Value = serde_json::from_slice(&axum::body::to_bytes(reply.into_body(), 64 * 1024).await?)?;
    let targets: [catalog::OpeningReplyTarget; 2] = serde_json::from_value(payload["targets"].clone())?;
    let replies = load_pair(&db, &pair.address)?;
    for (index, target) in targets.iter().enumerate() {
        let addressed = catalog::opening_comparison_reply(&db, target)?.context("exact published target")?;
        assert_eq!(addressed.version, replies[index].version);
        assert_eq!(addressed.movement, replies[index].movement);
    }
    opening(&db, "Changed report basis", "1. Nf3 d5 2. g3", Some(&repertoire))?;
    let denied = routes(database, route_admission()?, pair.address).await;
    assert!(matches!(denied, Err(error) if matches!(error.0.downcast_ref::<Rejected>(), Some(Rejected::Stale))));
    Ok(())
}

#[test]
fn scan_reads_only_authored_scope_and_versions() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("fixture.sqlite");
    let db = Database::init(&path)?;
    let repertoire = opening(&db, "First", "1. Nf3 Nc6 2. e4 e5 *", None)?;
    let scan = request(&db, repertoire.clone())?;
    let second = request(&db, repertoire.clone())?;
    let withheld=crate::study_disclosure::withheld_opening_positions(&db)?;
    let mut read = Database::read(&path)?;
    let authored = |context: AuthContext<'_>| match context.action {
        AuthAction::Read {
            table_name: "metadata",
            column_name: "dataset",
        }
        | AuthAction::Read {
            table_name: "repertoire_choices",
            column_name: "repertoire_id" | "color",
        }
        | AuthAction::Read {
            table_name: "coverage_revision" | "opening_line_revision",
            column_name: "repertoire" | "revision",
        }
        | AuthAction::Read {
            table_name: "cards",
            column_name: "id" | "fen" | "answers" | "answer_version",
        }
        | AuthAction::Read {
            table_name: "active_opening_position",
            column_name: "id" | "repertoire_id" | "color" | "position_id" | "answers" | "answer_version",
        }
        | AuthAction::Read {
            table_name: "opening_catalog_head",
            column_name: "repertoire" | "color" | "generation",
        }
        | AuthAction::Read {
            table_name: "opening_catalog_reply",
            column_name: "repertoire" | "color" | "generation" | "card" | "position" | "quarantined",
        }
        | AuthAction::Select
        | AuthAction::Transaction { .. }
        | AuthAction::Function { .. } => Authorization::Allow,
        _ => Authorization::Deny,
    };
    read.authorizer(Some(authored));
    let wanted = |pair: &&Pair| {
        pair.replies
            .iter()
            .map(|reply| reply.san.as_str())
            .collect::<std::collections::BTreeSet<_>>()
            == ["d4", "e4"].into_iter().collect()
    };
    assert!(
        scan_authored(&mut read, scan, &withheld, &|| false)?
            .pairs
            .iter()
            .all(|pair| !wanted(&pair))
    );
    opening(
        &db,
        "Variation",
        "1. Nf3 Nf6 2. d4 e5 3. dxe5 *",
        Some(&repertoire),
    )?;
    opening(
        &db,
        "Another route",
        "1. Nf3 Nf6 2. d4 g6 3. c4 *",
        Some(&repertoire),
    )?;
    let expected = scan_authored(&mut read, second, &withheld, &|| false)?;
    assert_eq!(expected.pairs.iter().filter(wanted).count(), 1);
    assert_eq!(expected.pairs.iter().find(wanted).unwrap().distance, 4);

    let other = opening(&db, "Other book", "1. e4 e5 2. Nf3 Nc6 3. Bc4 *", None)?;
    db.execute("INSERT INTO learning SELECT id,1,2,3,4 FROM cards WHERE repertoire_id=?1 AND kind='opening'", [other])?;
    let after = scan_authored(&mut read, request(&db, repertoire.clone())?, &withheld, &|| false)?;
    assert_eq!(
        serde_json::to_value(expected)?,
        serde_json::to_value(&after)?
    );
    assert_eq!(read.total_changes(), 0);
    // Count even a denied read whose error was swallowed by optional work.
    let mut full = Database::read(&path)?;
    let forbidden = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts = forbidden.clone();
    full.authorizer(Some(move |context: AuthContext<'_>| match context.action {
        AuthAction::Read { table_name: "study", column_name: "comparison" | "active" | "singleton" }
        | AuthAction::Read { table_name: "opening_session_current", column_name: "" } => Authorization::Allow,
        _ => match authored(context) {
            Authorization::Allow => Authorization::Allow,
            _ => {
                eprintln!("unauthorized scan access: {:?}", context.action);
                attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Authorization::Deny
            }
        },
    }));
    let report = scan_repertoire(&mut full, request(&db, repertoire)?, &|| false)?;
    assert_eq!(forbidden.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert_eq!(serde_json::to_value(report)?, serde_json::to_value(&after)?);
    assert_eq!(full.total_changes(), 0);
    Ok(())
}

#[test]
fn refuses_edits_that_remove_the_reply_being_kept() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("fixture.sqlite");
    let mut db = Database::init(&path)?;
    let repertoire = opening(&db, "Sole route", "1. Nf3 Nf6 2. Ng1 Nc6 3. e4 *", None)?;
    let scan = request(&db, repertoire)?;
    let report = scan_repertoire(&mut db, scan, &|| false)?;
    let pair = report
        .pairs
        .into_iter()
        .find(|pair| {
            pair.replies.iter().any(|reply| reply.san == "Nf3")
                && pair.replies.iter().any(|reply| reply.san == "e4")
        })
        .context("expected pair")?;
    let keep = pair
        .replies
        .iter()
        .position(|reply| reply.san == "e4")
        .unwrap();
    let edit = Edit {
        address: pair.address,
        keep,
    };
    let error = edit
        .prepare(&db, &|| false)
        .err()
        .context("the surviving source is required")?;
    assert!(error.is::<opening_replacement::SourceWouldDisappear>());
    Ok(())
}

#[test]
fn ranks_comparable_scores_from_the_repertoire_side() {
    let cp = |white| wire::Score::Centipawns { white };
    let board = |saved, alternative, best| BoardEvidence {
        saved: Line {
            score: cp(saved),
            variation: String::new(),
        },
        alternative: Line {
            score: cp(alternative),
            variation: String::new(),
        },
        best: cp(best),
        best_san: String::new(),
        gain_cp: None,
    };
    let fixture = [board(-20, -30, -49), board(25, -25, -30)];
    assert!(matches!(
        assess(&fixture, wire::Side::Black),
        Assessment::Prefer { keep: 0 }
    ));
    let either = [board(-20, -30, -51), board(25, -25, -30)];
    assert!(matches!(
        assess(&either, wire::Side::Black),
        Assessment::Mixed
    ));
    let split = [board(-40, -30, -49), board(-30, 20, -30)];
    assert!(matches!(
        assess(&split, wire::Side::Black),
        Assessment::EachFavorsOwn
    ));
}

#[test]
fn addressed_pairs_and_cursors_cannot_escape_scan_scope() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("fixture.sqlite");
    let mut db = Database::init(&path)?;
    let line = "1. e4 c5 2. Nf3 Nc6 3. d4 cxd4 4. Nxd4 *";
    let first_book = opening(&db, "First book", line, None)?;
    let second_book = opening(&db, "Second book", line, None)?;
    let first = Basis::read(&db, request(&db, first_book)?.selection)?;
    let second = Basis::read(&db, request(&db, second_book)?.selection)?;
    assert_eq!((first.replies, first.lines), (second.replies, second.lines));
    let route = chess::parse_gap_pgn(line)?.main;
    let mut positions =
        [0, 6].map(|ply| chess::position_id(&chess::board_at(&route, ply).unwrap()));
    positions.sort();
    let pair = Address {
        basis: first.clone(),
        positions: positions.clone(),
    };
    assert!(matches!(
        load_pair(&db, &pair)
            .err()
            .and_then(|error| error.downcast().ok()),
        Some(Rejected::Invalid)
    ));
    let next = ScanRequest {
        selection: second.selection,
        after: Some(ScanPage {
            basis: first,
            cursor: similarity::PairCursor {
                distance: 4,
                positions,
            },
        }),
    };
    assert!(matches!(
        scan_repertoire(&mut db, next, &|| false)
            .err()
            .and_then(|error| error.downcast().ok()),
        Some(Rejected::Stale)
    ));
    Ok(())
}

#[tokio::test]
async fn nearby_replies_resolve_snapshot_addresses_and_skip_unrelated_books() -> Result<()> {
    let _exclusive = COMPARISON_FIXTURE.lock().await;
    use axum::body::to_bytes;
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("fixture.sqlite");
    let mut db = Database::init(&path)?;
    let save = |name: &str, text: &str, book: Option<&str>| {
        catalog::save_opening(&db, &catalog::OpeningInput {
            name: name.into(),
            color: "black".into(),
            route: chess::parse_gap_pgn(text)?.main,
            start_at: 0,
        }, book)
    };
    let root = "1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 4. c3 Nf6 5. d4 exd4 6. cxd4 Bb4+ 7. Nc3 Nxe4";
    let first = format!("{root} 8. O-O Bxc3 9. bxc3 d5 *");
    let second = format!("{root} 8. Kf1 d5 *");
    let book = save("Castled", &first, None)?;
    let route = chess::parse_gap_pgn(&first)?.main;
    let fen = chess::fen(&chess::board_at(&route, 15)?);
    let different = chess::parse_gap_pgn(&second)?.main;
    let different_fen = chess::fen(&chess::board_at(&different, 15)?);
    let dataset = db::dataset(&db)?;
    let admit = || {
        let reader = optional_read::Reader::RepertoireSimilarity;
        optional_read::Admission::new(reader, reader.deadline())
    };
    let nearby = || async {
        let request = serde_json::from_value(json!({
            "dataset": dataset, "fen": fen, "repertoire_id": book, "color": "black", "nearby": true,
        }))?;
        let response = crate::application::read_similar_openings(path.clone(), admit()?, request).await.map_err(|error| error.0)?;
        let bytes = to_bytes(response.into_body(), 64 * 1024).await?;
        Ok::<Value, anyhow::Error>(serde_json::from_slice(&bytes)?)
    };
    let before = nearby().await?;
    assert!(before["nearby"].as_array().unwrap().iter()
        .all(|example| example["example"]["fen"] != different_fen));
    save("King moved", &second, Some(&book))?;
    let expected = nearby().await?;
    let match_d5 = expected["nearby"].as_array().unwrap().iter()
        .find(|example| example["example"]["fen"] == different_fen)
        .context("find d5 at the nearby position before the king-side castling alternative")?;
    assert_eq!(expected["coverage"]["first_move"], "b4c3");
    assert_eq!(match_d5["san"], "d5");
    let target: catalog::OpeningReplyTarget = serde_json::from_value(match_d5["target"].clone())?;
    let current: catalog::OpeningReplyTarget = serde_json::from_value(expected["current"].clone())?;

    let foreign = save("Unrelated", "1. d4 d5 2. c4 e6 *", None)?;
    db.execute("INSERT INTO learning SELECT id,1,2,3,4 FROM cards WHERE repertoire_id=?1", [foreign])?;
    assert_eq!(nearby().await?, expected);

    let read = Database::read(&path)?;
    read.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Read {
            table_name: "cards",
            column_name: "id" | "kind" | "color" | "repertoire_id" | "fen" | "answers" | "answer_version",
        }
        | AuthAction::Read {
            table_name: "opening_catalog_head",
            column_name: "repertoire" | "color" | "generation",
        }
        | AuthAction::Read {
            table_name: "opening_catalog_reply",
            column_name: "repertoire" | "color" | "generation" | "card" | "epoch" | "quarantined",
        }
        | AuthAction::Select
        | AuthAction::Function { .. } => Authorization::Allow,
        _ => Authorization::Deny,
    }));
    assert_eq!(catalog::opening_comparison_reply(&read, &current)?.unwrap().movement, "b4c3");
    assert_eq!(catalog::opening_comparison_reply(&read, &target)?.unwrap().movement, "d7d5");
    let stale = catalog::OpeningReplyTarget { version: "opening:0:stale".into(), ..target };
    assert!(catalog::opening_comparison_reply(&read, &stale)?.is_none());
    assert_eq!(read.total_changes(), 0);

    let compare = |targets| CompareTargets { dataset: dataset.clone(), targets };
    let stale_response = crate::application::compare_published_replies(path.clone(), None, ComparisonTurn::reserve().unwrap(), compare([current.clone(), stale])).await;
    assert!(stale_response.err().is_some_and(|error| matches!(error.0.downcast_ref(), Some(Rejected::Stale))));
    let target = serde_json::from_value(match_d5["target"].clone())?;
    let without_worker = crate::application::compare_published_replies(
        path.clone(), None, ComparisonTurn::reserve().unwrap(), compare([current.clone(), target]),
    ).await.map_err(|error| error.0)?;
    let bytes = to_bytes(without_worker.into_body(), 1024).await?;
    assert_eq!(serde_json::from_slice::<Value>(&bytes)?["status"], "unavailable");
    assert_eq!(nearby().await?, expected);

    // The independently issued tactic has the same canonical position as
    // the other repertoire reply. Its Study answer must stay behind disclosure.
    let hidden_fen = match_d5["example"]["fen"].as_str().unwrap();
    let hidden_route = chess::Route { fen: hidden_fen.into(), moves: vec!["d7d5".into()] };
    let tx = db.transaction()?;
    let tactic = catalog::apply_authored_tactic(
        &tx,
        &catalog::prepare_tactic(catalog::TacticInput {
            name: "Blind reply",
            route: &hidden_route,
            answers: &hidden_route.moves,
            source: None,
        })?,
        None,
    )?;
    crate::study_store::issue(&tx, Some((&tactic.id, "tactic")))?;
    tx.commit()?;

    let input = |fen: &str| serde_json::from_value::<similarity::BrowseRequest>(json!({
        "dataset": dataset, "fen": fen, "repertoire_id": book, "color": "black", "nearby": true,
    }));
    // Controlled negative probe of the producer contract. Omitting the
    // application's withholding facts really would expose the saved reply.
    let unguarded = serde_json::to_value(input(&fen)?.read(&db, &[], &|| false)?)?;
    assert_eq!(unguarded, expected);

    let guarded = Database::read(&path)?;
    guarded.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Read {
            table_name: "metadata" | "repertoire_choices" | "coverage_revision" |
                "active_opening_position" | "opening_catalog_head" | "opening_catalog_reply" |
                "cards" | "catalog_visible_cards" | "current_opening_cards",
            ..
        } | AuthAction::Select | AuthAction::Function { .. } => Authorization::Allow,
        _ => Authorization::Deny,
    }));
    assert!(guarded.query_row("SELECT count(*) FROM learning", [], |row| row.get::<_, i64>(0)).is_err());
    let scoped = serde_json::to_value(input(&fen)?.read(&guarded, &[], &|| false)?)?;
    assert_eq!(scoped, expected);
    let reply = similarity::PositionReplyRequest {
        dataset: dataset.clone(), repertoire: book.clone(), color: "black".into(), fen: fen.clone(),
    }.read(&guarded, &[])?;
    assert!(matches!(reply, similarity::PositionReply::Saved { first_move, .. } if first_move == "b4c3"));
    let changes = db.total_changes();
    let filtered = nearby().await?;
    assert_eq!(filtered["current"], expected["current"]);
    assert!(filtered["nearby"].as_array().unwrap().iter()
        .all(|example| example["example"]["fen"] != hidden_fen));
    let withheld = crate::application::read_similar_openings(path.clone(), admit()?, input(hidden_fen)?)
        .await.map_err(|error| error.0)?;
    let bytes = to_bytes(withheld.into_body(), 1024).await?;
    assert_eq!(serde_json::from_slice::<Value>(&bytes)?, json!({"status":"withheld"}));
    let target = serde_json::from_value(match_d5["target"].clone())?;
    let hidden = crate::application::compare_published_replies(path, None, ComparisonTurn::reserve().unwrap(), compare([current, target])).await;
    assert!(hidden.err().is_some_and(|error| matches!(error.0.downcast_ref(), Some(Rejected::Withheld))));
    assert_eq!(db.total_changes(), changes);
    assert_eq!(crate::study_store::blind_position(&db)?.map(|(_, value)| value),
        Some(chess::position_id(&chess::position(hidden_fen)?)));
    Ok(())
}

#[tokio::test]
async fn cross_offers_bound_position_lookups_in_large_repertoires() -> Result<()> {
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering::Relaxed}};

    let folder = tempfile::tempdir()?;
    let path = folder.path().join("offers.sqlite");
    let db = Database::init(&path)?;
    let first = opening(&db, "First", "1. e4 a5 2. Nf3 *", None)?;
    for reply in ["b5", "c5", "d5", "e5", "f5"] {
        opening(&db, "First", &format!("1. e4 {reply} 2. Nf3 *"), Some(&first))?;
    }
    let second = opening(&db, "Second", "1. e4 Na6 2. Nc3 *", None)?;
    for reply in ["Nc6", "Nf6", "Nh6"] {
        opening(&db, "Second", &format!("1. e4 {reply} 2. Nc3 *"), Some(&second))?;
    }
    db.execute("INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'", [])?;
    crate::contrast_discovery::publish_without_labels(&path).await?;
    let selection = request(&db, first.clone())?.selection;
    let measure = || -> Result<(Value, usize)> {
        let mut read = Database::read(&path)?;
        let steps = Arc::new(AtomicUsize::new(0));
        let counter = steps.clone();
        read.progress_handler(1, Some(move || {
            counter.fetch_add(1, Relaxed) >= READ_STEPS as usize
        }));
        let result = practice_offers(&mut read, OffersRequest {
            selection: selection.clone(), addresses: vec![],
        }, &|| false)?;
        read.progress_handler(0, None::<fn() -> bool>);
        eprintln!("offers={} steps={}", result.cross_pairs.len(), steps.load(Relaxed));
        assert_eq!(result.cross_pairs.len(), 24);
        assert_eq!(read.total_changes(), 0);
        Ok((serde_json::to_value(result)?, steps.load(Relaxed)))
    };
    let (expected, baseline) = measure()?;

    // Fill the same generation with unrelated, unintroduced reply rows.
    // Rebuild against the new authoring clock before measuring again.
    assert_eq!(db.execute(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<4096)
         INSERT INTO cards(id,kind,title,color,fen,position_id,answers,repertoire_id,answer_version)
         SELECT '!extra-'||i,'opening','','white',
                'rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1',
                '!position-'||i,'[\"e2e4\"]',?1,'unintroduced' FROM n",
        [&first],
    )?, 4096);
    crate::contrast_discovery::publish_without_labels(&path).await?;
    let (actual, grown) = measure()?;
    assert_eq!(actual, expected);
    eprintln!("24 cross offers, SQLite VM steps before={baseline} after={grown}");
    assert_eq!(grown, baseline, "unrelated replies increased lookup work");
    Ok(())
}

#[tokio::test]
async fn comparison_offers_start_from_both_repertoires_and_respect_blind_study() -> Result<()> {
    for cross in [true, false] {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("compare.sqlite");
        let mut db = Database::init(&path)?;
        let first = opening(&db, "First", "1. e4 e5 2. Nf3 *", None)?;
        let second = opening(
            &db,
            "Second",
            "1. e4 e6 2. Nc3 *",
            (!cross).then_some(first.as_str()),
        )?;
        db.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
            [],
        )?;
        crate::contrast_discovery::publish_without_labels(&path).await?;
        let published = |db: &Connection| -> Result<String> {
            let (count, id) = db.query_row(
                "SELECT count(*), min(id) FROM contrast_pair
                 WHERE generation=(SELECT generation FROM contrast_head WHERE singleton=1)",
                [], |r| Ok((r.get::<_, usize>(0)?, r.get::<_, String>(1)?)),
            )?;
            assert_eq!(count, 1);
            Ok(id)
        };
        let id = published(&db)?;
        let duplicate = if cross {
            let duplicate = opening(&db, "Duplicate", "1. e4 e5 2. Nf3 *", None)?;
            assert_ne!(duplicate, first);
            db.execute(
                "INSERT INTO learning SELECT id,1,1,1,2 FROM cards
                 WHERE kind='opening' AND repertoire_id=?1",
                [&duplicate],
            )?;
            crate::contrast_discovery::publish_without_labels(&path).await?;
            assert_eq!(published(&db)?, id);
            duplicate
        } else {
            first.clone()
        };
        let pair = crate::contrast_discovery::load(&db, &id)?.context("introduced pair")?;
        let [a, _] = &pair.boards;
        let mut addresses = Vec::new();
        for repertoire in [&first, &second, &duplicate]
            .into_iter()
            .take(if cross { 3 } else { 1 })
        {
            let input = request(&db, repertoire.clone())?;
            let selection = input.selection.clone();
            let scan = scan_repertoire(&mut db, input, &|| false)?;
            if !cross {
                let address = &scan.pairs[0].address;
                let reject = |db: &mut Connection, addresses| practice_offers(db, OffersRequest {
                    selection: selection.clone(), addresses,
                }, &|| false).err().context("expected rejection");
                assert!(matches!(reject(&mut db, vec![address.clone();25])?.downcast_ref(), Some(Rejected::Invalid)));
                let mut wrong = address.clone();
                wrong.basis.selection.repertoire.push('x');
                assert!(matches!(reject(&mut db, vec![wrong])?.downcast_ref(), Some(Rejected::Invalid)));
                let mut stale = address.clone();
                stale.basis.replies += 1;
                assert!(matches!(reject(&mut db, vec![stale])?.downcast_ref(), Some(Rejected::Stale)));
            }
            let result = practice_offers(&mut db, OffersRequest {
                selection,
                addresses: scan.pairs.iter().map(|pair| pair.address.clone()).collect(),
            }, &|| false)?;
            let offers = result.cross_pairs;
            let address = if cross {
                assert_eq!(offers.len(), 1);
                serde_json::to_value(&offers[0].address)?
            } else {
                assert!(offers.is_empty());
                let index = *result.available.first().context("same repertoire")?;
                let offer = &scan.pairs[index];
                serde_json::to_value(&offer.address)?
            };
            assert_eq!(practice(&db, &address)?.id, pair.id);
            addresses.push(address);
        }
        if cross {
            // The pair is still published. Removing just this address must
            // revoke its Start without affecting a different repertoire.
            let tx = db.transaction()?;
            tx.execute("DELETE FROM contrast_cross WHERE repertoire=?1", [&duplicate])?;
            assert!(matches!(practice(&tx, &addresses[2]).unwrap_err().downcast_ref(),
                Some(Rejected::Stale)));
            assert_eq!(practice(&tx, &addresses[0])?.id, id);
            tx.rollback()?;
        }
        let route = chess::Route {
            fen: a.fen.clone(),
            moves: vec![a.answer.clone()],
        };
        let tx = db.transaction()?;
        let puzzle = catalog::apply_authored_tactic(
            &tx,
            &catalog::prepare_tactic(catalog::TacticInput {
                name: "Blind comparison",
                route: &route,
                answers: &route.moves,
                source: None,
            })?,
            None,
        )?;
        crate::tactic_capture::bind_solution(&tx, &puzzle)?;
        crate::study_store::issue(&tx, Some((&puzzle.id, "tactic")))?;
        tx.commit()?;
        for address in addresses {
            if !cross {
                let address: Address = serde_json::from_value(address.clone())?;
                let stale = OffersRequest {
                    selection: address.basis.selection.clone(),
                    addresses: vec![address],
                };
                let hidden = practice_offers(&mut db, stale, &|| false).err().context("withheld offer")?;
                assert!(matches!(hidden.downcast_ref(), Some(Rejected::Withheld)));
            }
            let error = practice(&db, &address).unwrap_err();
            assert!(matches!(
                error.downcast_ref::<Rejected>(),
                Some(Rejected::Withheld)
            ));
        }
        let input = request(&db, first)?;
        let selection = input.selection.clone();
        let scan = scan_repertoire(&mut db, input, &|| false)?;
        let filtered = practice_offers(&mut db, OffersRequest {
            selection, addresses: scan.pairs.into_iter().map(|pair| pair.address).collect(),
        }, &|| false)?;
        assert!(filtered.cross_pairs.is_empty());
        assert!(filtered.available.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn same_book_practice_requires_both_selected_introductions() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("same-book.sqlite");
    let mut db = Database::init(&path)?;
    let book = |name: &str| -> Result<String> {
        let id = opening(&db, name, "1. e4 e5 2. Nf3 *", None)?;
        opening(&db, name, "1. e4 e6 2. Nc3 *", Some(&id))?;
        Ok(id)
    };
    let mut books = [book("First")?, book("Second")?];
    books.sort();
    let [original, duplicate] = books;
    assert_ne!(original, duplicate);
    db.execute("INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'", [])?;
    crate::contrast_discovery::publish_without_labels(&path).await?;
    let addresses = |db: &mut Connection, rep: &str| -> Result<Address> {
        let input = request(db, rep.into())?;
        let mut scan = scan_repertoire(db, input, &|| false)?;
        assert_eq!(scan.pairs.len(), 1);
        Ok(scan.pairs.pop().unwrap().address)
    };
    let a = addresses(&mut db, &original)?;
    let b = addresses(&mut db, &duplicate)?;
    let offers = |db: &mut Connection, address: &Address| -> Result<Vec<usize>> {
        let result = practice_offers(db, OffersRequest {
            selection: address.basis.selection.clone(),
            addresses: vec![address.clone()],
        }, &|| false)?;
        assert!(result.cross_pairs.is_empty());
        Ok(result.available)
    };
    let start = |db: &mut Connection, address: &Address, request: u8| {
        let input = json!({"dataset":address.basis.selection.dataset,
            "request":format!("00000000-0000-4000-8000-{request:012}"),"address":address});
        crate::review::contrast_command(db, (input, true))
    };
    let pair = practice(&db, &serde_json::to_value(&a)?)?;
    crate::contrast_learning::assess(&db, &pair.id, &pair.evidence, true, "2026-12-26", 1)?;
    let schedule = |db: &Connection| db.query_row(
        "SELECT stage,due,after_completion,spacing,evidence FROM contrast_learning WHERE id=?1",
        [&pair.id], |r| Ok((r.get::<_,i64>(0)?, r.get::<_,String>(1)?, r.get::<_,i64>(2)?,
                           r.get::<_,i64>(3)?, r.get::<_,String>(4)?)),
    );
    let before = schedule(&db)?;
    assert_eq!(offers(&mut db, &b)?, [0]);
    let started = start(&mut db, &b, 1)?;
    assert!(started["contrast"]["id"].as_i64().unwrap() > 0);
    assert_eq!(started["contrast"]["practice"], true);
    let reset = crate::opening_learning_store::reset_revision(&db, &duplicate)?;
    db.execute("DELETE FROM learning WHERE card_id IN
                (SELECT id FROM cards WHERE repertoire_id=?1)", [&duplicate])?;
    assert!(crate::opening_learning_store::reset_revision(&db, &duplicate)? > reset);
    crate::contrast_discovery::publish_without_labels(&path).await?;
    let available = offers(&mut db, &b)?;
    let denied = start(&mut db, &b, 2);
    assert!(available.is_empty() && denied.is_err(), "offered {available:?}, Start {denied:?}");
    assert!(matches!(denied.unwrap_err().downcast_ref(), Some(Rejected::Stale)));
    assert_eq!(offers(&mut db, &a)?, [0]);
    let started = start(&mut db, &a, 3)?;
    assert!(started["contrast"]["id"].as_i64().unwrap() > 0);
    assert_eq!(started["contrast"]["practice"], true);
    assert_eq!(practice(&db, &serde_json::to_value(&a)?)?.id, pair.id);
    assert_eq!(schedule(&db)?, before);
    Ok(())
}

#[tokio::test]
async fn comparison_bounds_incomplete_bodies_before_dispatch() -> Result<()> {
    let _exclusive = COMPARISON_FIXTURE.lock().await;
    use axum::{body::Body, extract::Request, http::{StatusCode, header}, response::Response};
    use optional_read::Reader::*;
    async fn send<S>(mut router: S, request: Request) -> Result<Response>
    where
        S: axum::ServiceExt<Request, Response = Response, Error = std::convert::Infallible>,
    {
        Ok(router.call(request).await?)
    }
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("admission.sqlite");
    let db = Database::init(&database)?;
    let app = std::sync::Arc::new(crate::Runtime::new(database, writer::Writer::start(db, None)?, None));
    let router = crate::router(directory.path(), 0, app);
    let opening_post = |path: &str, body| {
        let request = Request::post(format!("/api/openings/{path}"))
            .header(header::HOST, "127.0.0.1:0")
            .header(header::CONTENT_TYPE, "application/json")
            .body(body).unwrap();
        send(router.clone(), request)
    };
    let incomplete = || Body::from_stream(futures_util::stream::pending::<
        Result<axum::body::Bytes, std::io::Error>,
    >());
    for (path, other) in [
        ("similar-moves", "consistency/reply"),
        ("consistency/reply", "similar-moves"),
    ] {
        let mut pending = Box::pin(opening_post(path, incomplete()));
        assert!(pending.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop())).is_pending());
        let slot = RepertoireSimilarity.slot();
        assert_eq!(slot.available_permits(), 0, "unadmitted {path} body");
        let busy = tokio::time::timeout(Duration::from_millis(100), opening_post(other, incomplete())).await??;
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(slot.available_permits(), 0);
        drop(pending);
        assert_eq!(slot.available_permits(), 1, "cancelled {path} body");
        let expired = tokio::time::timeout(
            optional_read::DEADLINE + Duration::from_millis(500),
            opening_post(path, incomplete()),
        ).await??;
        assert_eq!(expired.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(slot.available_permits(), 1, "expired {path} body");
        assert_eq!(opening_post(other, Body::from("{")).await?.status(), StatusCode::BAD_REQUEST);
    }
    let post = |suffix: &str, body| opening_post(&format!("consistency/{suffix}"), body);
    let mut reads = Vec::new();
    for (suffix, reader) in [
        ("scan", RepertoireReviewScan),
        ("offers", RepertoireReviewOffers),
        ("routes", RepertoireReviewRoutes),
        ("preview", RepertoireReviewPreview),
    ] {
        let mut pending = Box::pin(post(suffix, incomplete()));
        assert!(pending.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop())).is_pending());
        assert_eq!(reader.slot().available_permits(), 0, "unadmitted {suffix} body");
        let busy = tokio::time::timeout(Duration::from_millis(100), post(suffix, incomplete())).await??;
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
        reads.push((suffix, reader, pending));
    }
    for (suffix, reader, pending) in reads {
        let expired = tokio::time::timeout(READ_TIME + Duration::from_millis(500), pending).await??;
        assert_eq!(expired.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reader.slot().available_permits(), 1);
        assert_eq!(post(suffix, Body::from("{")).await?.status(), StatusCode::BAD_REQUEST);
    }
    for (suffix, other) in [("engine", "compare"), ("compare", "engine")] {
        let mut pending = Box::pin(post(suffix, incomplete()));
        assert!(pending.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop())).is_pending());
        let busy = tokio::time::timeout(Duration::from_millis(100), post(other, incomplete())).await??;
        assert_eq!(busy.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(busy.into_body(), 256).await?;
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&bytes)?["status"], "busy");
        if suffix == "compare" {
            let expired = tokio::time::timeout(ANALYSIS_TIME + Duration::from_millis(500), pending).await??;
            assert_eq!(expired.status(), StatusCode::SERVICE_UNAVAILABLE);
        } else {
            drop(pending);
        }
        assert_eq!(post(suffix, Body::from("{")).await?.status(), StatusCode::BAD_REQUEST);
    }
    Ok(())
}

#[tokio::test]
async fn comparison_forwards_remaining_budget() -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    use tokio::io::{AsyncBufReadExt, BufReader};
    let folder = tempfile::Builder::new().prefix("tc").tempdir_in("/tmp")?;
    let database = folder.path().join("budget.sqlite");
    std::fs::File::create(&database)?;
    let socket = wire::engine_path(&database);
    std::fs::create_dir(socket.parent().unwrap())?;
    let listener = tokio::net::UnixListener::bind(socket)?;
    let endpoint = opening_engine::Endpoint::new(&database, std::fs::metadata(&database)?.uid());
    let peer = async {
        let (mut stream, _) = listener.accept().await?;
        let mut text = String::new();
        BufReader::new(&mut stream).read_line(&mut text).await?;
        wire::send(&mut stream, &wire::ReplyComparison::Unavailable).await?;
        Ok::<_, anyhow::Error>(serde_json::from_str::<Value>(&text)?)
    };
    let deadline = tokio::time::Instant::now() + Duration::from_millis(750);
    let (_, frame) = tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(
            opening_engine::compare_replies(
                Some(&endpoint), "fixture".into(), ["e2e4".into(), "d2d4".into()], deadline,
            ),
            peer,
        )
    }).await?;
    let mode = &frame?["mode"]["compare_replies"];
    assert!(matches!(mode["remaining_ms"].as_u64(), Some(1..=750)), "{mode}");
    Ok(())
}
