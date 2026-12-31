use super::*;
use axum::{
    ServiceExt,
    body::Body,
    http::{Request, StatusCode},
};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

async fn response<S>(mut routes: S, request: Request<Body>) -> Result<axum::response::Response>
where
    S: ServiceExt<
            Request<Body>,
            Response = axum::response::Response,
            Error = std::convert::Infallible,
        >,
{
    Ok(routes.call(request).await?)
}

const MATE_FEN: &str = "7k/5Q2/6K1/8/8/8/8/8 w - - 0 1";

#[tokio::test]
async fn browse_filters_seek_across_retained_pages_without_other_state() -> Result<()> {
    use anyhow::Context;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let root = tempfile::tempdir()?;
    let path = root.path().join("filters.sqlite3");
    let mut db = crate::Database::predecessor(&path, 96)?;
    let dataset = crate::db::dataset(&db)?;
    let tx = db.transaction()?;
    // The predecessor had no first-piece projection. Its exact version
    // supplies the canonical solver move, even when the motif is misleading.
    let chessboard = chess::position(MATE_FEN)?;
    let proof =
        chess::mates::prove(&chessboard, Instant::now() + Duration::from_secs(2))?.unwrap();
    let exercise = PublishedExercise::from_source(
        "game-puzzle",
        "retained",
        "1".into(),
        Route {
            fen: MATE_FEN.into(),
            moves: proof.routes[0].clone(),
        },
    )?;
    full_line_store::publish(&tx, &exercise)?;
    tx.execute(
        "WITH RECURSIVE seq(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM seq WHERE i<62)
             INSERT INTO lichess_versions(puzzle,version,fen,moves)
             SELECT printf('game-puzzle:retained-%03d',i),version,fen,moves FROM seq
                    CROSS JOIN lichess_versions WHERE puzzle=?1",
        [exercise.key()],
    )?;
    tx.execute(
        "WITH RECURSIVE seq(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM seq WHERE i<62)
             INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,found,motif,mate)
             SELECT printf('game-%03d',i),0,printf('game-puzzle:retained-%03d',i),'1',
                    CASE WHEN i=0 THEN '' WHEN i<30 THEN '2022-01-01' ELSE '2023-01-01' END,
                    i<31, 'Archived presentation label',1 FROM seq",
        [],
    )?;
    let capture = PublishedExercise::from_source(
        "game-puzzle",
        "retained-capture",
        "1".into(),
        Route {
            fen: "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1".into(),
            moves: vec!["a1a5".into()],
        },
    )?;
    full_line_store::publish(&tx, &capture)?;
    tx.execute(
        "INSERT INTO game_puzzle_collection
             VALUES ('capture',0,?1,'1','2022-01-01',1,'Mate in 17',0)",
        [capture.key()],
    )?;
    tx.commit()?;
    drop(db);
    crate::Database::migrate_games(&path)?;
    crate::Database::migrate_games(&path)?;

    let noise = crate::Database::open(&path)?;
    assert_eq!(
        noise.query_row(
            "SELECT motif FROM archived_game_puzzle_membership WHERE game='game-029'",
            [],
            |row| row.get::<_, String>(0),
        )?,
        "Archived presentation label",
    );
    assert_eq!(
        noise.query_row(
            "SELECT verified_motif FROM archived_game_puzzle_membership WHERE game='capture'",
            [],
            |row| row.get::<_, String>(0),
        )?,
        "Hanging piece",
    );
    // These synthetic addresses have no archived game. Load their migrated
    // filter values into the browse fixture after verifying the audit copy.
    noise.execute("INSERT INTO game_puzzle_collection SELECT game,ply,puzzle,version,played_day,motif,mate,first_piece,verified_motif FROM archived_game_puzzle_membership", [])?;
    noise.execute(
        "WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<12000)
             INSERT INTO lichess_versions(puzzle,version,fen,moves)
             SELECT printf('date-noise-%05d',i),'1','irrelevant fen','bad moves' FROM seq
             UNION ALL
             SELECT printf('piece-noise-%05d',i),'1','irrelevant fen','bad moves' FROM seq",
        [],
    )?;
    noise.execute(
        "INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,motif,mate,first_piece,verified_motif)
             SELECT puzzle,0,puzzle,version,'2024-01-01','old',0,'queen','Mate in 1'
             FROM lichess_versions WHERE puzzle GLOB 'date-noise-*'
             UNION ALL
             SELECT puzzle,0,puzzle,version,'2022-01-01','old',0,'king','Mate in 1'
             FROM lichess_versions WHERE puzzle GLOB 'piece-noise-*'",
        [],
    )?;
    let mut guarded = crate::Database::read(&path)?;
    // Keep one-time SQLite schema loading outside of the statement budget.
    // dataset() prepares and drops its own statement.
    assert_eq!(crate::db::dataset(&guarded)?, dataset);
    guarded.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Read {
            table_name: "game_puzzle_collection",
            ..
        }
        | AuthAction::Read {
            table_name: "metadata",
            column_name: "dataset",
        }
        | AuthAction::Select
        | AuthAction::Recursive
        | AuthAction::Transaction { .. }
        | AuthAction::Function {
            function_name: "min",
        } => Authorization::Allow,
        _ => Authorization::Deny,
    }));
    let steps = Arc::new(AtomicUsize::new(0));
    let progress = steps.clone();
    guarded.progress_handler(
        100,
        Some(move || progress.fetch_add(100, Ordering::Relaxed) > 4_000),
    );
    let filtered = |after| Browse {
        dataset: dataset.clone(),
        motif: Some("Mate in 1".into()),
        piece: Some(Piece::Queen),
        through: Some("2022-01-01".into()),
        after,
        ..Browse::default()
    };
    let obsolete = serde_json::to_string(&("2025-01-01", "other-game", 0))?;
    assert!(matches!(browse(&mut guarded, filtered(Some(obsolete))).err()
        .and_then(|err| err.downcast::<Conflict>().ok()), Some(Conflict::PuzzleCursor)));
    let page = browse(&mut guarded, filtered(None)).context("Read the first bounded page")?;
    assert_eq!(page.motifs, ["Hanging piece", "Mate in 1"]);
    assert_eq!(page.rows.len(), 25);
    assert_eq!(page.rows[0].game, "game-029");
    assert!(
        page.rows
            .iter()
            .all(|row| row.first_piece == "queen")
    );
    let after = page.next.clone().expect("a second matching page");
    steps.store(0, Ordering::Relaxed);
    let mut cursor: serde_json::Value = serde_json::from_str(&after)?;
    cursor[1] = "2025-01-01".into();
    let newer_cursor = serde_json::to_string(&cursor)?;
    assert_eq!(
        serde_json::to_value(
            browse(&mut guarded, filtered(Some(newer_cursor)))
                .context("Read with a newer cursor")?,
        )?,
        serde_json::to_value(page)?,
    );
    steps.store(0, Ordering::Relaxed);
    let second = browse(&mut guarded, filtered(Some(after.clone())))
        .context("Continue the same bounded date")?;
    assert_eq!(
        second
            .rows
            .iter()
            .map(|row| row.game.as_str())
            .collect::<Vec<_>>(),
        ["game-004", "game-003", "game-002", "game-001"]
    );
    assert!(second.next.is_none());
    steps.store(0, Ordering::Relaxed);
    assert!(
        browse(
            &mut guarded,
            Browse {
                piece: Some(Piece::Rook),
                ..filtered(None)
            }
        )
        .context("Read with an excluded first piece")?
        .rows
        .is_empty()
    );

    let writer = crate::writer::Writer::start(crate::Database::open(&path)?, None)?;
    let routes = crate::router(
        root.path(),
        0,
        Arc::new(crate::application::Runtime::new(path, writer.clone(), None)),
    );
    let mut url = reqwest::Url::parse("http://127.0.0.1/api/tactics/game-puzzles")?;
    url.query_pairs_mut()
        .append_pair("dataset", &dataset)
        .append_pair("motif", "Mate in 1")
        .append_pair("piece", "queen")
        .append_pair("through", "2022-01-01")
        .append_pair("after", &after);
    let request = Request::builder()
        .uri(format!("{}?{}", url.path(), url.query().unwrap()))
        .header("host", "127.0.0.1:0")
        .body(Body::empty())?;
    let reply = response(routes, request).await?;
    assert_eq!(reply.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(reply.into_body(), 16_384).await?;
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes)?,
        serde_json::to_value(second)?
    );
    writer.close();
    Ok(())
}

#[tokio::test]
async fn mounted_practice_is_blind_replayable_and_independent_of_archive_and_study()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("collection.sqlite3");
    let mut db = crate::Database::init(&path)?;
    let dataset = crate::db::dataset(&db)?;
    let board = chess::position(MATE_FEN)?;
    let proof = chess::mates::prove(&board, Instant::now() + Duration::from_secs(2))?.unwrap();
    let accepted = proof.routes.last().unwrap()[0].clone();
    assert!(proof.routes.len() > 1);
    let tx = db.transaction()?;
    let legacy = PublishedExercise::from_source(
        "legacy-game", "older-game", "v1".into(),
        Route { fen: MATE_FEN.into(), moves: proof.routes[0].clone() },
    )?.with_branches(proof.routes.iter().map(|moves| Branch {
        moves: moves.clone(), endings: Vec::new(), checkmate_finish: true,
    }).collect())?;
    let legacy_card = crate::catalog::apply_tactic(&tx, &crate::catalog::prepare_tactic(crate::catalog::TacticInput {
        name: "Saved game tactic", route: legacy.route(), answers: &legacy.route().moves,
        source: Some(("older-game", 7, &accepted)),
    })?)?;
    full_line_store::bind_existing_card(&tx, &legacy, &legacy_card)?;
    crate::games::test_puzzle_game(&tx, "older-game", Some("2022-01-01"))?;
    tx.execute("INSERT INTO position_notes VALUES ('older-game',7,1,'Private game note')", [])?;
    publish_mate(
        &tx,
        "older-game",
        Some("2022-01-01".parse()?),
        &crate::scanner::MateFinding {
            ply: 7,
            position: chess::position_id(&board),
            fen: MATE_FEN.into(),
            played: "g6h6".into(),
            covered: false,
            proof,
        },
    )?;
    let two_fen = "4k3/8/3K4/2Q5/8/8/8/8 w - - 0 1";
    let two_board = chess::position(two_fen)?;
    let two_proof = chess::mates::prove(&two_board, Instant::now() + Duration::from_secs(2))?.unwrap();
    assert_eq!(two_proof.distance, 2);
    publish_mate(&tx, "two-move-game", Some("2022-01-02".parse()?), &crate::scanner::MateFinding {
        ply: 7, position: chess::position_id(&two_board), fen: two_fen.into(),
        played: "d6c6".into(), covered: false, proof: two_proof,
    })?;
    tx.commit()?;
    // Keep one real, unrelated waiting capture reservation throughout the
    // mounted game practice and ordinary Study operations.
    db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
            VALUES('unrelated-capture','tactic','Captured puzzle','white',?1,'capture-control',?2,1)",
        (MATE_FEN, json!([accepted]).to_string()))?;
    crate::capture_recall::restart(&db, "unrelated-capture", 0)?;
    crate::queue_store::enqueue_capture_recall(&db, "unrelated-capture", 0)?;
    // The Store trigger bodies are prepared even for game card addresses.
    // Their actual addressed projection writes must be zero throughout
    // this mounted practice, settlement, replay and Study continuation.
    db.execute_batch("CREATE TRIGGER forbid_capture_candidate_insert BEFORE INSERT ON capture_recall_candidates
            BEGIN SELECT RAISE(ABORT,'Game practice changed a captured confirmation'); END;
            CREATE TRIGGER forbid_capture_candidate_update BEFORE UPDATE ON capture_recall_candidates
            BEGIN SELECT RAISE(ABORT,'Game practice changed a captured confirmation'); END;
            CREATE TRIGGER forbid_capture_candidate_delete BEFORE DELETE ON capture_recall_candidates
            BEGIN SELECT RAISE(ABORT,'Game practice changed a captured confirmation'); END;")?;

    // SQLite authorizes the nullable review FK at prepare time. Prove the
    // actual practice insert jumps over that read with a NULL review.
    let attempt_root: i64 = db.query_row(
        "SELECT rootpage FROM sqlite_schema WHERE name='attempts'",
        [],
        |row| row.get(0),
    )?;
    let mut explain =
        db.prepare(&format!("EXPLAIN {}", full_line_store::START_GAME_PRACTICE_SQL))?;
    let instructions = explain
        .query_map(("example", "version"), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let read = instructions
        .iter()
        .find(|(_, opcode, _, page)| opcode == "OpenRead" && *page == attempt_root)
        .unwrap();
    let guard = instructions
        .iter()
        .rev()
        .find(|(pc, opcode, _, jump)| *pc < read.0 && opcode == "IsNull" && *jump > read.0)
        .unwrap();
    assert!(
        instructions
            .iter()
            .any(|(_, opcode, _, target)| opcode == "Null" && *target == guard.2)
    );
    drop(explain);

    let settling = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let study_accepting = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let issuing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let issuance = issuing.clone();
    let phase = settling.clone();
    let study_phase = study_accepting.clone();
    let deny = move |ctx: AuthContext<'_>| {
        // The publication and play identity suffice to accept Start. Board
        // detail is resolved independently after the writer returns.
        if issuance.load(std::sync::atomic::Ordering::SeqCst)
            && matches!(ctx.action, AuthAction::Read { table_name: "lichess_versions", column_name: "moves" })
        {
            return Authorization::Deny;
        }
        let terminal = phase.load(std::sync::atomic::Ordering::Relaxed);
        // Only the later real Study acceptance may advance the bounded
        // completion facts used by the unrelated waiting confirmation.
        if study_phase.load(std::sync::atomic::Ordering::Relaxed) && matches!(ctx.action,
            AuthAction::Update { table_name: "study_completion_clock", column_name: "value" }
            | AuthAction::Insert { table_name: "study_recent_completion" }
            | AuthAction::Update { table_name: "study_recent_completion", column_name: "completed" }) {
            return Authorization::Allow;
        }
        if let Some(allowed) = crate::capture_recall::candidate_projection_access(ctx) {
            return if terminal && allowed { Authorization::Allow } else { Authorization::Deny };
        }
        match ctx.action {
            AuthAction::Read { table_name: "capture_recall_candidates" | "capture_recall_candidate_input", .. } =>
                Authorization::Deny,
            AuthAction::Read { table_name: "attempts", column_name: "id" } => Authorization::Allow,
            AuthAction::Read { table_name: "games" | "jobs" | "game_puzzle_archive", .. } =>
                Authorization::Deny,
            AuthAction::Read {
                table_name: "cards" | "learning" | "attempts" | "prepared_queue"
                    | "lichess_cards" | "game_puzzle_study" | "game_puzzle_tactics_grade",
                ..
            } if !terminal => Authorization::Deny,
            AuthAction::Insert { table_name: "game_puzzle_drills" } if !terminal => Authorization::Allow,
            // An accepted miss may persist the addressed ungraded correction.
            AuthAction::Insert { table_name: "tactic_correction" } if terminal => Authorization::Allow,
            // SQLite prepares triggered statements before testing WHEN.
            // Only these opening-only trigger bodies get that permission.
            AuthAction::Insert { .. } | AuthAction::Update { .. } | AuthAction::Delete { .. }
                if terminal && matches!(ctx.accessor,
                    Some("opening_catalog_card_insert" | "coverage_card_insert"
                        | "opening_study_branches_new_replies" | "opening_study_branches_changed_replies"
                        | "opening_learning_revision_insert" | "opening_learning_revision_update"
                        | "record_opening_introduction" | "opening_next_study_day_version")
                ) => Authorization::Allow,
            AuthAction::Insert { table_name }
            | AuthAction::Update { table_name, .. }
            | AuthAction::Delete { table_name }
                if !matches!(table_name,
                    "lichess_plays" | "lichess_moves" | "lichess_starts" | "game_puzzle_launches"
                ) && !(terminal && matches!(table_name,
                    "cards" | "lichess_cards" | "learning" | "attempts" | "prepared_queue"
                    | "game_puzzle_study" | "game_puzzle_tactics_grade" | "game_puzzle_day"
                    | "daily_clock" | "daily_due" | "daily_day" | "daily_new"
                    | "daily_new_size" | "daily_due_size"
                    | "study_order_state" | "study_order_entry" | "queue_pending"
                    | "queue_issued" | "queue_state" | "study" | "study_work" | "queue_opening_pass"
                    | "opening_game_lease"
                )) => {
                    eprintln!("Unexpected write to {table_name} via {:?}", ctx.accessor);
                    Authorization::Deny
                }
            _ => Authorization::Allow,
        }
    };
    // A fresh handle prevents statement-cache hits from bypassing the authorizer.
    let mut guarded = crate::Database::open(&path)?;
    guarded.authorizer(Some(deny));
    let page = serde_json::to_value(browse(
        &mut guarded,
        Browse {
            dataset: dataset.clone(),
            ..Browse::default()
        },
    )?)?;
    assert_eq!(page["rows"][0]["game"], "two-move-game");
    assert!(page["rows"][0].get("route").is_none());
    assert!(page["rows"][0].get("solution").is_none());
    assert!(
        guarded
            .query_row("SELECT count(*) FROM games", [], |row| row.get::<_, i64>(0))
            .is_err()
    );

    // Even the terminal capability cannot access the private projection
    // directly; only exact Store trigger expansion is permitted.
    settling.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(guarded.prepare("SELECT card_id FROM capture_recall_candidates").is_err());
    assert!(guarded.prepare("DELETE FROM capture_recall_candidates").is_err());
    settling.store(false, std::sync::atomic::Ordering::Relaxed);
    guarded.flush_prepared_statement_cache();
    let writer = crate::writer::Writer::start(guarded, None)?;
    let app = Arc::new(crate::application::Runtime::new(
        path.clone(),
        writer.clone(),
        None,
    ));
    let routes = crate::router(root.path(), 0, app);
    let request = |url: String, body: Option<Value>| {
        let routes = routes.clone();
        async move {
            let request = Request::builder().uri(url).header("host", "127.0.0.1:0");
            let request = match body {
                Some(body) => request
                    .method("POST")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))?,
                None => request.body(Body::empty())?,
            };
            let reply = response(routes, request).await?;
            let status = reply.status();
            let bytes = axum::body::to_bytes(reply.into_body(), 16_384).await?;
            Ok::<_, anyhow::Error>((status, serde_json::from_slice::<Value>(&bytes)?))
        }
    };
    let send = |url, body| {
        let reply = request(url, body);
        async move {
            let (status, value) = reply.await?;
            assert_eq!(status, StatusCode::OK, "{value}");
            Ok::<_, anyhow::Error>(value)
        }
    };
    assert_eq!(
        send(
            format!("/api/tactics/game-puzzles?dataset={dataset}"),
            None
        )
        .await?,
        page
    );
    let row = &page["rows"][1];
    let start = json!({"dataset":dataset,"puzzle":row["puzzle"],"revision":row["revision"],
        "practice":true,"request":"01234567-0123-4567-89ab-0123456789ab"});
    let held = crate::optional_read::Reader::TacticReceipt.slot().acquire().await?;
    issuing.store(true, std::sync::atomic::Ordering::SeqCst);
    let accepted_start = send("/api/tactics/game-puzzles/start".into(), Some(start.clone())).await?;
    drop(held);
    let first = send(
        "/api/tactics/game-puzzles/start".into(),
        Some(start.clone()),
    )
    .await?;
    assert_eq!(accepted_start, json!({"dataset":dataset,"accepted":true,
        "code":"view_unavailable","request":start["request"],"play":first["play"]}));
    issuing.store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(first["solution"].is_null());
    assert_eq!(first["mode"], "practice");
    assert_eq!(
        send("/api/tactics/game-puzzles/start".into(), Some(start)).await?,
        first
    );
    let count = |db: &Connection, name: &str| -> Result<i64> {
        Ok(db.query_row(&format!("SELECT count(*) FROM {name}"), [], |row| row.get(0))?)
    };
    assert_eq!(count(&db, "learning")?, 0, "Start is blind and ungraded");
    assert_eq!(count(&db, "queue_pending")?, 1, "Only the unrelated capture is pending");
    let drill = json!({"dataset":dataset,"puzzle":row["puzzle"],"revision":row["revision"],
        "practice":true,"misses_only":true,"request":"01234567-0123-4567-89ab-0123456789aa"});
    let exercise = send("/api/tactics/game-puzzles/start".into(), Some(drill.clone())).await?;
    assert_eq!(send("/api/tactics/game-puzzles/start".into(), Some(drill)).await?, exercise);
    let answer = json!({"dataset":dataset,"play":exercise["play"],"step":0,"played":accepted});
    let correct = send("/api/tactics/plays/move".into(), Some(answer.clone())).await?;
    assert_eq!(correct["result"]["rating"], "Good");
    assert!(correct["result"]["game_study"].is_null());
    assert_eq!(send("/api/tactics/plays/move".into(), Some(answer)).await?, correct);
    assert_eq!(count(&db, "learning")?, 0);
    assert_eq!(count(&db, "game_puzzle_tactics_grade")?, 0);
    assert_eq!(count(&db, "queue_pending")?, 1);
    let two_page = send(format!("/api/tactics/game-puzzles?dataset={dataset}"), None).await?;
    let two = &two_page["rows"][0];
    let two_start = send("/api/tactics/game-puzzles/start".into(), Some(json!({
        "dataset":dataset,"puzzle":two["puzzle"],"revision":two["revision"],
        "practice":true,"request":"01234567-0123-4567-89ab-0123456789ae"
    }))).await?;
    let partial = send("/api/tactics/plays/move".into(), Some(json!({
        "dataset":dataset,"play":two_start["play"],"step":0,"played":"c5f2"
    }))).await?;
    assert!(partial["result"].is_null() && partial["solution"].is_null());
    assert_eq!(count(&db, "learning")?, 0);
    assert_eq!(count(&db, "attempts")?, 0);
    let opening_revision = |db: &Connection| -> Result<i64> {
        Ok(db.query_row("SELECT source FROM opening_study_branch_basis", [], |row| row.get(0))?)
    };
    let before_openings = opening_revision(&db)?;
    let command = json!({"dataset":dataset,"play":first["play"],"step":0,"played":accepted});
    let solved = send("/api/tactics/plays/move".into(), Some(command.clone())).await?;
    assert_eq!(solved["result"]["rating"], "Good");
    assert!(solved["result"]["game_study"].is_null());
    assert!(solved["result"]["due_day"].is_null());
    assert_eq!(
        send("/api/tactics/plays/move".into(), Some(command)).await?,
        solved
    );
    settling.store(true, std::sync::atomic::Ordering::Relaxed);
    let first_play = first["play"].as_i64().unwrap();
    let feedback = request(format!("/api/study/tactic-feedback/{first_play}?dataset={dataset}"), None).await?;
    let glyphs = request(format!("/api/move-glyphs/study/{first_play}?dataset={dataset}&step=0"), None).await?;
    let answer = request("/api/study/answer".into(), Some(json!({
        "dataset":dataset, "attempt":first_play, "played":null,
    }))).await?;
    let note = request(format!("/api/study/notes/{first_play}?dataset={dataset}"), None).await?;
    assert_eq!(
        (feedback, glyphs, (answer.0, &answer.1["code"]), (note.0, &note.1["code"])),
        ((StatusCode::OK, Value::Null), (StatusCode::OK, Value::Null),
         (StatusCode::CONFLICT, &json!("stale_attempt")), (StatusCode::NOT_FOUND, &json!("note_missing"))),
        "A Tactics play cannot authorize Study receipt or note access",
    );
    assert_eq!(count(&db, "learning")?, 0);
    assert_eq!(count(&db, "attempts")?, 0);
    assert_eq!(count(&db, "game_puzzle_tactics_grade")?, 0);
    assert_eq!(count(&db, "queue_pending")?, 1, "Only the unrelated capture is pending");

    let play_again = send("/api/tactics/game-puzzles/start".into(), Some(json!({
        "dataset":dataset,"puzzle":row["puzzle"],"revision":row["revision"],
        "practice":true,"request":"01234567-0123-4567-89ab-0123456789ac"
    }))).await?;
    let reveal = json!({"dataset":dataset,"play":play_again["play"],"step":0,"played":null});
    let missed = send("/api/tactics/plays/move".into(), Some(reveal.clone())).await?;
    assert_eq!(missed["result"]["rating"], "Again");
    assert_eq!(missed["result"]["game_study"], "review_queued");
    assert_eq!(send("/api/tactics/plays/move".into(), Some(reveal)).await?, missed);
    assert_eq!(count(&db, "attempts")?, 0);
    assert_eq!(count(&db, "game_puzzle_tactics_grade")?, 1);
    assert_eq!(count(&db, "queue_pending")?, 2, "Game miss plus the unrelated capture");
    let pending = |db: &Connection| -> Result<i64> {
        Ok(db.query_row("SELECT obligation FROM queue_pending WHERE card_id=?1", [&legacy_card], |row| row.get(0))?)
    };
    assert_eq!(pending(&db)?, -play_again["play"].as_i64().unwrap());
    assert_eq!(db.query_row("SELECT play FROM game_puzzle_tactics_grade", [], |row| row.get::<_, i64>(0))?, play_again["play"].as_i64().unwrap());
    assert_eq!(db.query_row("SELECT card FROM game_puzzle_study", [], |row| row.get::<_, String>(0))?, legacy_card);
    let prior = crate::db::learning_snapshot(&db, &legacy_card)?;
    assert!(prior.is_some());
    db.execute(
        "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES('ordinary','tactic','Game puzzle','white',?1,?2,?3)",
        (MATE_FEN, chess::position_id(&board), r#"["f7e8"]"#),
    )?;
    let now = chrono::Utc::now().timestamp();
    while !crate::queue_store::seed_batch(&mut db)? {}
    crate::daily_store::prepare_test_day(&mut db, now)?;
    let selected = send("/api/study/next".into(), Some(json!({"dataset":dataset,"after":null}))).await?;
    assert_eq!(selected["activity_mode"], "full_line");
    let attempt = selected["attempt"].as_i64().unwrap();
    assert!(attempt > 0);
    assert_eq!(count(&db, "attempts")?, 1);
    let play = crate::full_line_store::for_review(&db, attempt)?.unwrap();
    let study = crate::full_line_store::resume(&db, play)?;
    assert_eq!(study.puzzle, legacy.key());
    assert_eq!(crate::study_store::test_attempt_card(&db, attempt)?, legacy_card);
    assert!(study.solution.is_none());
    assert_eq!(count(&db, "queue_pending")?, 1, "Only the unrelated capture is pending");
    settling.store(false, std::sync::atomic::Ordering::Relaxed);
    let another = send("/api/tactics/game-puzzles/start".into(), Some(json!({
        "dataset":dataset,"puzzle":row["puzzle"],"revision":row["revision"],
        "practice":true,"misses_only":true,"request":"01234567-0123-4567-89ab-0123456789ad"
    }))).await?;
    settling.store(true, std::sync::atomic::Ordering::Relaxed);
    let newer_miss = json!({"dataset":dataset,"play":another["play"],"step":0,"played":"f7f6"});
    let wrong = send("/api/tactics/plays/move".into(), Some(newer_miss.clone())).await?;
    assert_eq!(wrong, json!({"dataset":dataset,"play":another["play"],"step":0,
        "accepted":true,"code":"opening_answer_withheld"}));
    assert_eq!(crate::db::learning_snapshot(&db, &legacy_card)?, prior);
    let current_miss = pending(&db)?;
    assert_eq!(current_miss, -another["play"].as_i64().unwrap());
    let completion_clock = |db: &Connection| -> Result<i64> {
        Ok(db.query_row("SELECT value FROM study_completion_clock", [], |row| row.get(0))?)
    };
    assert_eq!(completion_clock(&db)?, 0, "Game practice is not a completed Study card");
    study_accepting.store(true, std::sync::atomic::Ordering::Relaxed);
    let solved_in_study = send("/api/study/puzzle-move".into(), Some(json!({
        "dataset":dataset,"play":play,"step":0,"played":accepted
    }))).await?;
    study_accepting.store(false, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(solved_in_study["result"]["rating"], "Good");
    let restored = send("/api/tactics/plays/move".into(), Some(newer_miss)).await?;
    assert_eq!(restored["result"]["game_study"], "review_queued");
    assert_eq!(completion_clock(&db)?, 1, "Accepted Study advances exactly one completion");
    let note = send(format!("/api/study/notes/{attempt}?dataset={dataset}"), None).await?;
    assert_eq!(note["text"], "Private game note");
    assert_eq!(pending(&db)?, current_miss, "Finishing earlier work preserves the newer miss");
    assert_eq!(count(&db, "game_puzzle_tactics_grade")?, 1);
    assert_eq!(opening_revision(&db)?, before_openings);
    assert_eq!(count(&db, "opening_learning_revision")?, 0);
    assert_eq!(count(&db, "opening_introduction_order")?, 0);
    assert_eq!(count(&db, "capture_recall_candidates")?, 1);
    assert_eq!(db.query_row("SELECT card_id,started_at_completion FROM capture_recall_candidates", [],
        |row| Ok((row.get::<_,String>(0)?,row.get::<_,Option<i64>>(1)?)))?, ("unrelated-capture".into(),Some(0)));
    assert!(crate::capture_recall::waiting(&db, "unrelated-capture")?);
    writer.close();
    Ok(())
}
fn publish_test_mate(tx: &Transaction<'_>, game: &str, day: &str) -> Result<()> {
    let board = chess::position(MATE_FEN)?;
    let proof = chess::mates::prove(&board, Instant::now() + Duration::from_secs(2))?.unwrap();
    publish_mate(tx, game, Some(day.parse()?), &crate::scanner::MateFinding {
        ply: 7, position: chess::position_id(&board), fen: MATE_FEN.into(),
        played: "g6h6".into(), covered: false, proof,
    })
}

fn corrected_date_fences_game_offer(source: Option<crate::queue_store::TacticSource>) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("game-date.sqlite3");
    let mut db = crate::Database::init(&path)?;
    let dataset = crate::db::dataset(&db)?;
    let now = chrono::Utc::now().timestamp();
    let day = crate::learning::day_at(now)?;
    let first_day = crate::daily_store::game_puzzle_start(&day)?;
    let recent = day.parse::<chrono::NaiveDate>()?.pred_opt().unwrap().to_string();
    let expired = first_day.parse::<chrono::NaiveDate>()?.pred_opt().unwrap().to_string();
    let tx = db.transaction()?;
    publish_test_mate(&tx, "corrected", &recent)?;
    assert!(prepare_study(&tx, &first_day, &day)?);
    let (puzzle, version, card): (String, String, String) = tx.query_row(
        "SELECT p.puzzle,p.version,s.card FROM game_puzzle_collection p JOIN game_puzzle_study s USING(puzzle)",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    tx.commit()?;

    let launch = || Start {
        misses_only: false,
        dataset: dataset.clone(), puzzle: puzzle.clone(), revision: version.clone(),
        request: "12345678-9012-3456-7890-123456789012".into(), practice: true,
    };
    let issued = serde_json::to_value(start(&mut db, launch())?)?;
    while !crate::queue_store::seed_batch(&mut db)? {}
    crate::daily_store::prepare_test_day(&mut db, now)?;
    assert_eq!(crate::daily_store::order::head(&db, &day)?.unwrap().card, card);

    let mut publisher = crate::Database::open(&path)?;
    publisher.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Read { table_name, .. } | AuthAction::Insert { table_name }
        | AuthAction::Update { table_name, .. } | AuthAction::Delete { table_name }
            if matches!(table_name, "learning" | "attempts" | "games" | "jobs"
                | "game_puzzle_study_seed" | "queue_pending" | "queue_issued" | "queue_state") =>
        {
            Authorization::Deny
        }
        _ => Authorization::Allow,
    }));
    let correct = |db: &mut Connection, date: &str| -> Result<()> {
        let tx = db.transaction()?;
        publish_test_mate(&tx, "corrected", date)?;
        tx.commit()?;
        Ok(())
    };
    correct(&mut publisher, &expired)?;
    let changes = publisher.total_changes();
    correct(&mut publisher, &expired)?;
    assert_eq!(publisher.total_changes(), changes, "Publication replay writes nothing");
    let changes = db.total_changes();
    assert_eq!(serde_json::to_value(start(&mut db, launch())?)?, issued);
    assert_eq!(db.total_changes(), changes, "Start keeps its issued receipt across a date correction");

    let next = || crate::study::Next { dataset: Some(dataset.clone()), after: None };
    if source.is_none() {
        match crate::review::next_at(&mut db, next(), now) {
            Ok(None) => (),
            Err(error) if error.is::<crate::review::Preparing>() => (),
            Ok(Some(_)) => panic!("The published Daily order offered a game with a corrected expired date"),
            Err(error) => return Err(error),
        }
        crate::daily_store::prepare_test_day(&mut db, now)?;
    }
    let offer = if source.is_none() {
        crate::review::next_at(&mut db, next(), now)?
    } else {
        crate::review::next_requested(&mut db, (next(), source))?
    };
    assert!(offer.is_none(), "Queue offered a game with a corrected expired date");
    assert_eq!(
        db.query_row(
            "SELECT p.version,q.game_played_day,i.played_day FROM game_puzzle_collection p
                 JOIN game_puzzle_study_intake i USING(puzzle) JOIN prepared_queue q ON q.card_id=?2
                 WHERE p.puzzle=?1",
            (&puzzle, &card), |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)),
        )?,
        (version, expired.clone(), expired),
    );
    assert_eq!(db.query_row("SELECT count(*) FROM attempts", [], |row| row.get::<_, i64>(0))?, 0);

    correct(&mut publisher, &recent)?;
    let offer = if source.is_none() {
        crate::daily_store::prepare_test_day(&mut db, now)?;
        crate::review::next_at(&mut db, next(), now)?
    } else {
        crate::review::next_requested(&mut db, (next(), source))?
    }.unwrap();
    assert_eq!(crate::study_store::test_attempt_card(&db, offer.attempt)?, card);
    Ok(())
}

fn corrected_retained_date_fences_game_offer(
    source: Option<crate::queue_store::TacticSource>, replace_recipe: bool,
) -> Result<()> {
    use crate::game_tactic_publication::{QualifiedGameTactic, publish_qualified_game_tactic};
    use crate::games::missed_tactics::Verdict;

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("retained-date.sqlite3");
    let now = chrono::Utc::now().timestamp();
    let day = crate::learning::day_at(now)?;
    let recent = day.parse::<chrono::NaiveDate>()?.pred_opt().unwrap();
    let expired = crate::daily_store::game_puzzle_start(&day)?
        .parse::<chrono::NaiveDate>()?.pred_opt().unwrap();
    let game = "retained-correction";
    let label = PuzzleTheme::MateInOne.label();
    let proof = chess::mates::prove(&chess::position(MATE_FEN)?, Instant::now() + Duration::from_secs(2))?.unwrap();
    assert!(proof.routes.len() > 1);
    let movement = "g6h6";
    let exercise = |version: &str, count| PublishedExercise::from_source(
        "exercise", "retained-date", version.to_owned(), Route { fen: MATE_FEN.into(), moves: proof.routes[0].clone() },
    )?.with_branches(proof.routes.iter().take(count).map(|moves| Branch {
        moves: moves.clone(), endings: vec![], checkmate_finish: true,
    }).collect());
    let old = exercise("1", 1)?;
    let revised = exercise("2", 2)?;
    let current = if replace_recipe { &revised } else { &old };

    let mut predecessor = crate::Database::predecessor(&path, crate::db::GAME_MATERIAL_VERDICT_SCHEMA)?;
    let tx = predecessor.transaction()?;
    crate::games::test_puzzle_game(&tx, game, Some(&recent.to_string()))?;
    let card = crate::catalog::apply_tactic(&tx, &crate::catalog::prepare_tactic(crate::catalog::TacticInput {
        name: label, route: old.route(), answers: &old.route().moves,
        source: Some((game, 7, movement)),
    })?)?;
    full_line_store::bind_existing_card(&tx, &old, &card)?;
    crate::catalog::extend_game_puzzle_recency(&tx, &card, Some(recent))?;
    tx.execute(
        "INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,found,motif,mate,first_piece,verified_motif)
             VALUES(?1,7,?2,?3,?4,0,?5,1,'queen',?5)",
        (game, old.key(), old.version(), recent.to_string(), label),
    )?;
    tx.execute("INSERT INTO learning VALUES(?1,2.0,3.0,?2,?3)", (&card, now - 172800, now - 86400))?;
    tx.commit()?;
    drop(predecessor);
    crate::Database::migrate_games(&path)?;

    let mut db = crate::Database::init(&path)?;
    let dataset = crate::db::dataset(&db)?;
    let schedule = crate::db::learning_snapshot(&db, &card)?;
    assert!(schedule.is_some());
    assert!(study_binding(&db, old.key())?.is_none());
    let launch = || Start {
        misses_only: false,
        dataset: dataset.clone(), puzzle: old.key().to_owned(), revision: old.version().to_owned(),
        request: "12345678-9012-3456-7890-123456789012".into(), practice: true,
    };
    let issued = serde_json::to_value(start(&mut db, launch())?)?;
    while !crate::queue_store::seed_batch(&mut db)? {}
    crate::daily_store::prepare_test_day(&mut db, now)?;
    assert_eq!(crate::daily_store::order::head(&db, &day)?.unwrap().card, card);

    let mut publisher = crate::Database::open(&path)?;
    publisher.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Update {
            table_name: "game_puzzle_study", column_name: "publication_current" | "needs_rebind",
        } if context.accessor == Some("fence_revised_full_line_game_study") => Authorization::Allow,
        AuthAction::Read { table_name, .. } | AuthAction::Insert { table_name }
        | AuthAction::Update { table_name, .. } | AuthAction::Delete { table_name }
            if matches!(table_name, "attempts" | "game_puzzle_study_seed" | "game_puzzle_tactics_grade" | "jobs") => {
                eprintln!("Retained publication crossed {table_name} via {:?}", context.accessor);
                Authorization::Deny
            }
        AuthAction::Insert { table_name } | AuthAction::Update { table_name, .. }
        | AuthAction::Delete { table_name } if matches!(table_name, "learning" | "game_puzzle_study") => {
            eprintln!("Retained publication wrote {table_name} via {:?}", context.accessor);
            Authorization::Deny
        }
        _ => Authorization::Allow,
    }));
    let correct = |db: &mut Connection, date: chrono::NaiveDate, replace: bool| -> Result<()> {
        let tx = db.transaction()?;
        publish_qualified_game_tactic(&tx, QualifiedGameTactic {
            game, ply: 7, played: movement, label, theme: PuzzleTheme::MateInOne, day: Some(date),
            exercise: current, demonstration: &current.route().moves, material_gain: None,
            verdict: Verdict::Mate, existing_study_card: (!replace).then_some(card.as_str()),
        })?;
        tx.commit()?;
        Ok(())
    };
    correct(&mut publisher, expired, replace_recipe)?;
    let writes = publisher.total_changes();
    correct(&mut publisher, expired, false)?;
    assert_eq!(publisher.total_changes(), writes, "Re-linking the accepted correction writes nothing");
    assert_eq!(serde_json::to_value(start(&mut db, launch())?)?, issued);
    assert_eq!(db.query_row(
        "SELECT (SELECT count(*) FROM game_puzzle_study), (SELECT count(*) FROM game_puzzle_tactics_grade),
                    (SELECT count(*) FROM attempts), (SELECT count(*) FROM queue_pending), (SELECT count(*) FROM queue_issued)",
        [], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?, row.get::<_, i64>(4)?)),
    )?, (0, 0, 0, 0, 0));
    let next = || crate::study::Next { dataset: Some(dataset.clone()), after: None };
    let offer = |db: &mut Connection, when| if source.is_none() {
        crate::review::next_at(db, next(), when)
    } else {
        crate::review::next_requested(db, (next(), source))
    };
    match offer(&mut db, now) {
        Ok(None) => (),
        Err(error) if source.is_none() && error.is::<crate::review::Preparing>() => (),
        Ok(Some(_)) => panic!("An already scheduled game remained eligible after its accepted date correction"),
        Err(error) => return Err(error),
    }
    let check_at = if source.is_none() && replace_recipe {
        assert!(db.query_row(
            "SELECT p.availability_version>d.high_water FROM prepared_queue p CROSS JOIN daily_day d
                 WHERE p.card_id=?1 AND d.day=?2", (&card, &day), |row| row.get::<_, bool>(0),
        )?, "The revised exercise stays beyond the current day's prepared intake fence");
        crate::learning::next_study_day(now)?.0
    } else {
        now
    };
    crate::daily_store::prepare_test_day(&mut db, check_at)?;
    assert!(offer(&mut db, check_at)?.is_none(),
        "An already scheduled game remained eligible after its accepted date correction");
    assert_eq!(db.query_row(
        "SELECT game_played_day FROM prepared_queue WHERE card_id=?1", [&card], |row| row.get::<_, String>(0),
    )?, expired.to_string());
    assert_eq!(crate::db::learning_snapshot(&db, &card)?, schedule);

    correct(&mut publisher, recent, false)?;
    crate::daily_store::prepare_test_day(&mut db, check_at)?;
    let restored = offer(&mut db, check_at)?.unwrap();
    assert_eq!(crate::study_store::test_attempt_card(&db, restored.attempt)?, card);
    let crate::study::Activity::FullLine { puzzle, .. } = restored.activity else {
        panic!("The recovered card must retain its verified full line");
    };
    let issued_version = full_line_store::load(&db, puzzle.play)?.version;
    assert_eq!(issued_version, current.version());
    Ok(())
}

#[test]
fn corrected_game_date_fences_prepared_daily_next_before_intake() -> Result<()> {
    corrected_date_fences_game_offer(None)?;
    for replace_recipe in [false, true] {
        corrected_retained_date_fences_game_offer(None, replace_recipe)?;
    }
    Ok(())
}

#[test]
fn corrected_game_date_fences_explicit_games_backlog_before_intake() -> Result<()> {
    let games = Some(crate::queue_store::TacticSource::Games);
    corrected_date_fences_game_offer(games)?;
    for replace_recipe in [false, true] {
        corrected_retained_date_fences_game_offer(games, replace_recipe)?;
    }
    Ok(())
}

#[test]
fn capture_confirmation_preserves_newer_game_miss() -> Result<()> {
    confirm_with_newer_miss(true)?;
    confirm_with_newer_miss(false)
}

fn confirm_with_newer_miss(correct: bool) -> Result<()> {
    use crate::study::{GamePuzzleStudyEffect, Next};
    let directory = tempfile::tempdir()?;
    let mut db = crate::Database::init(&directory.path().join("shared-game.sqlite3"))?;
    let dataset = crate::db::dataset(&db)?;
    let now = chrono::Utc::now().timestamp();
    let today = crate::learning::day_at(now)?;
    let newest = today.parse::<chrono::NaiveDate>()?;
    let oldest = newest.pred_opt().unwrap();
    let movement = "f7e8";
    let route = Route { fen: MATE_FEN.into(), moves: vec![movement.into()] };
    let exercise = PublishedExercise::from_source("exercise", "shared", "1".into(), route)?
        .with_branches(vec![Branch { moves: vec![movement.into()], endings: vec![], checkmate_finish: true }])?;
    let tx = db.transaction()?;
    let card = crate::catalog::apply_tactic(&tx, &crate::catalog::prepare_tactic(crate::catalog::TacticInput {
        name: "Shared game lesson", route: exercise.route(), answers: &exercise.route().moves,
        source: Some(("earlier", 7, movement)),
    })?)?;
    full_line_store::bind_existing_card(&tx, &exercise, &card)?;
    for (game, day) in [("earlier", oldest), ("later", newest)] {
        link_exercise(&tx, game, 7, Some(day), "Shared game lesson", Some(PuzzleTheme::MateInOne), "g6h6", &exercise, false)?;
    }
    assert!(prepare_study(&tx, &crate::daily_store::game_puzzle_start(&today)?, &today)?);
    assert_eq!(study_binding(&tx, exercise.key())?.unwrap().card, card);

    tx.execute("UPDATE cards SET tactic_captured=1 WHERE id=?1", [&card])?;
    tx.commit()?;
    while !crate::queue_store::seed_batch(&mut db)? {}
    let finish = |db: &mut Connection, id, played| -> Result<_> {
        let play = start(db, Start {
            misses_only: false,
            dataset: dataset.clone(), puzzle: exercise.key().into(), revision: exercise.version().into(),
            request: format!("00000000-0000-0000-0000-{id:012}"), practice: true,
        })?;
        Ok(crate::review::move_full_line_at(db, crate::full_line::Move {
            dataset: dataset.clone(), play: play.play, step: 0, played,
        }, crate::review::FullLineSurface::Tactics { first_card: crate::lichess_play::first_card }, now)?
            .view.result.unwrap().game_study)
    };

    assert!(matches!(finish(&mut db, 1, None)?, Some(GamePuzzleStudyEffect::ReviewQueued)));
    for other in ["a", "b", "c"] {
        crate::opening_retry::completed(&db, other)?;
    }
    crate::daily_store::prepare_test_day(&mut db, now)?;
    let active = crate::review::next_at(&mut db, Next { dataset: Some(dataset.clone()), after: None }, now)?.unwrap();
    assert!(crate::capture_recall::granted(&db, &card, active.attempt)?);
    let play = full_line_store::for_review(&db, active.attempt)?.unwrap();
    assert!(matches!(finish(&mut db, 2, None)?, Some(GamePuzzleStudyEffect::ReviewQueued)));
    let pending = |db: &Connection| -> Result<Option<(i64,bool,i64,i64)>> {
        Ok(db.query_row(
            "SELECT obligation,immediate,available_after,accepted_at FROM queue_pending WHERE card_id=?1",
            [&card], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        ).optional()?)
    };
    let newer = pending(&db)?;
    assert!(matches!(newer, Some((id, true, _, _)) if id < 0));
    for replay in [false, true] {
        let changes = db.total_changes();
        let result = crate::review::move_full_line_at(&mut db, crate::full_line::Move {
            dataset: dataset.clone(), play, step: 0, played: correct.then(|| movement.into()),
        }, crate::review::FullLineSurface::Study, now + 60)?;
        assert!(result.view.result.is_some());
        assert_eq!(crate::capture_recall::needs_confirmation(&db, &card)?, !correct);
        assert_eq!(pending(&db)?, newer, "confirmation changed a newer miss");
        if replay { assert_eq!(db.total_changes(), changes); }
    }
    Ok(())
}

#[test]
fn shared_occurrences_keep_one_card_and_the_newest_exact_date_until_the_last_withdrawal() -> Result<()> {
    use crate::study::{GamePuzzleStudyEffect, Next};
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    let directory = tempfile::tempdir()?;
    let mut db = crate::Database::init(&directory.path().join("shared-game.sqlite3"))?;
    let dataset = crate::db::dataset(&db)?;
    let now = chrono::Utc::now().timestamp();
    let today = crate::learning::day_at(now)?;
    let newest = today.parse::<chrono::NaiveDate>()?;
    let oldest = newest.pred_opt().unwrap();
    let movement = "f7e8";
    let route = Route { fen: MATE_FEN.into(), moves: vec![movement.into()] };
    let exercise = PublishedExercise::from_source("exercise", "shared", "1".into(), route)?
        .with_branches(vec![Branch { moves: vec![movement.into()], endings: vec![], checkmate_finish: true }])?;
    let tx = db.transaction()?;
    let card = crate::catalog::apply_tactic(&tx, &crate::catalog::prepare_tactic(crate::catalog::TacticInput {
        name: "Shared game lesson", route: exercise.route(), answers: &exercise.route().moves,
        source: Some(("earlier", 7, movement)),
    })?)?;
    full_line_store::bind_existing_card(&tx, &exercise, &card)?;
    for (game, day) in [("earlier", oldest), ("later", newest)] {
        link_exercise(&tx, game, 7, Some(day), "Shared game lesson", Some(PuzzleTheme::MateInOne), "g6h6", &exercise, false)?;
    }
    assert!(prepare_study(&tx, &crate::daily_store::game_puzzle_start(&today)?, &today)?);
    assert_eq!(study_binding(&tx, exercise.key())?.unwrap().card, card);
    publish(&tx, "unbound", 7, None, PuzzleTheme::Unclassified, "g6h6", MATE_FEN,
        exercise.branches().to_vec(), false)?;
    tx.commit()?;

    let withdraw = |db: &mut Connection, game: &str, enrolled: bool| -> Result<()> {
        let tx = db.transaction()?;
        tx.flush_prepared_statement_cache();
        let deleting = AtomicBool::new(false);
        tx.authorizer(Some(move |context: AuthContext<'_>| match context.action {
            AuthAction::Select => {
                deleting.store(false, Relaxed);
                Authorization::Allow
            }
            AuthAction::Delete { table_name: "game_puzzle_collection" } => {
                deleting.store(true, Relaxed);
                Authorization::Allow
            }
            AuthAction::Read { table_name: "game_puzzle_collection", .. } if !deleting.load(Relaxed) =>
                Authorization::Deny,
            AuthAction::Read { table_name, .. } | AuthAction::Insert { table_name }
            | AuthAction::Update { table_name, .. } | AuthAction::Delete { table_name }
                if !enrolled && matches!(table_name, "attempts" | "learning" | "cards" | "lichess_cards"
                    | "prepared_queue" | "queue_pending" | "queue_issued" | "daily_clock" | "daily_day") =>
                Authorization::Deny,
            _ => Authorization::Allow,
        }));
        assert!(has_occurrence(&tx, game, 7).is_err());
        withdraw_material(&tx, game, 7)?;
        let writes = tx.total_changes();
        withdraw_material(&tx, game, 7)?;
        assert_eq!(tx.total_changes(), writes, "A repeated withdrawal has no effects");
        tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        tx.commit()?;
        Ok(())
    };
    withdraw(&mut db, "unbound", false)?;
    assert!(!has_occurrence(&db, "unbound", 7)?);

    let finish = |db: &mut Connection, id, played| -> Result<_> {
        let play = start(db, Start {
            misses_only: false,
            dataset: dataset.clone(), puzzle: exercise.key().into(), revision: exercise.version().into(),
            request: format!("00000000-0000-0000-0000-{id:012}"), practice: true,
        })?;
        Ok(crate::review::move_full_line_at(db, crate::full_line::Move {
            dataset: dataset.clone(), play: play.play, step: 0, played,
        }, crate::review::FullLineSurface::Tactics { first_card: crate::lichess_play::first_card }, now)?
            .view.result.unwrap().game_study)
    };
    assert!(matches!(finish(&mut db, 1, Some(movement.into()))?, None));
    assert!(matches!(finish(&mut db, 2, None)?, Some(GamePuzzleStudyEffect::ReviewQueued)));
    let projection = |db: &Connection| -> Result<(String, bool, i64)> {
        Ok(db.query_row(
            "SELECT p.game_played_day,p.game_recency_exempt,
                    (SELECT count(*) FROM queue_pending WHERE card_id=p.card_id AND immediate=1)
                 FROM prepared_queue p WHERE p.card_id=?1",
            [&card], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?)
    };
    assert_eq!(projection(&db)?, (today.clone(), true, 1));
    withdraw(&mut db, "earlier", true)?;
    assert_eq!(projection(&db)?, (today.clone(), true, 1));
    assert!(matches!(finish(&mut db, 3, Some(movement.into()))?, None));

    while !crate::queue_store::seed_batch(&mut db)? {}
    crate::daily_store::prepare_test_day(&mut db, now)?;
    let active = crate::review::next_at(&mut db, Next { dataset: Some(dataset.clone()), after: None }, now)?.unwrap();
    assert_eq!(crate::study_store::test_attempt_card(&db, active.attempt)?, card);
    let play = full_line_store::for_review(&db, active.attempt)?.unwrap();
    assert_eq!(db.query_row(
        "SELECT count(*) FROM queue_issued WHERE card_id=?1 AND immediate=1", [&card], |row| row.get::<_, i64>(0),
    )?, 1);
    withdraw(&mut db, "later", true)?;
    assert_eq!(projection(&db)?, (today, false, 0));
    assert_eq!(db.query_row(
        "SELECT count(*) FROM queue_issued WHERE card_id=?1 AND immediate=1", [&card], |row| row.get::<_, i64>(0),
    )?, 0);
    let snapshot = crate::db::learning_snapshot(&db, &card)?;
    let settled = crate::review::move_full_line_at(&mut db, crate::full_line::Move {
        dataset, play, step: 0, played: Some(movement.into()),
    }, crate::review::FullLineSurface::Study, now + 60)?;
    assert!(settled.view.result.is_some());
    // The reused card remains independently available after collection withdrawal.
    assert_ne!(crate::db::learning_snapshot(&db, &card)?, snapshot);
    assert_eq!(db.query_row("SELECT count(*) FROM game_puzzle_tactics_grade", [], |row| row.get::<_, i64>(0))?, 1);
    Ok(())
}

#[test]
fn retained_versions_of_one_shared_exercise_settle_without_grading_the_current_card() -> Result<()> {
    use crate::study::{GamePuzzleStudyEffect, FullLineOutcome};

    let directory = tempfile::tempdir()?;
    let mut db = crate::Database::init(&directory.path().join("shared-versions.sqlite3"))?;
    let dataset = crate::db::dataset(&db)?;
    let now = chrono::Utc::now().timestamp();
    let day = crate::learning::day_at(now)?.parse()?;
    let proof = chess::mates::prove(&chess::position(MATE_FEN)?, Instant::now() + Duration::from_secs(2))?.unwrap();
    let branches = |count| proof.routes.iter().take(count).map(|moves| Branch {
        moves: moves.clone(), endings: vec![], checkmate_finish: true,
    }).collect();
    assert!(proof.routes.len() > 1);
    let movement = &proof.routes[0][0];
    let exercise = |version, count| PublishedExercise::from_source("exercise", "versioned", version,
        Route { fen: MATE_FEN.into(), moves: proof.routes[0].clone() },
    )?.with_branches(branches(count));
    let old = exercise("1".into(), 1)?;
    let current = exercise("2".into(), 2)?;
    let tx = db.transaction()?;
    let card = crate::catalog::apply_tactic(&tx, &crate::catalog::prepare_tactic(crate::catalog::TacticInput {
        name: "Shared game lesson", route: old.route(), answers: &old.route().moves,
        source: Some(("earlier", 7, movement)),
    })?)?;
    full_line_store::bind_existing_card(&tx, &old, &card)?;
    link_exercise(&tx, "earlier", 7, Some(day), "Shared game lesson", Some(PuzzleTheme::MateInOne), "g6h6", &old, false)?;
    assert_eq!(enroll_issued(&tx, old.key(), old.version())?.as_deref(), Some(card.as_str()));
    crate::catalog::revise_game_fork(&tx, &card, &current, "Shared game lesson")?;
    link_exercise(&tx, "later", 7, Some(day), "Shared game lesson", Some(PuzzleTheme::MateInOne), "g6h6", &current, false)?;
    tx.commit()?;

    let settle = |db: &mut Connection, id, version: &str| -> Result<FullLineOutcome> {
        let play = start(db, Start {
            misses_only: false,
            dataset: dataset.clone(), puzzle: current.key().into(), revision: version.into(),
            request: format!("00000000-0000-0000-0000-{id:012}"), practice: true,
        })?;
        let command = || crate::full_line::Move {
            dataset: dataset.clone(), play: play.play, step: 0, played: None,
        };
        let response = |db: &mut Connection| crate::review::move_full_line_at(db, command(),
            crate::review::FullLineSurface::Tactics { first_card: crate::lichess_play::first_card }, now);
        let settled = response(db)?;
        let writes = db.total_changes();
        assert_eq!(serde_json::to_value(response(db)?.view)?, serde_json::to_value(&settled.view)?);
        assert_eq!(db.total_changes(), writes);
        Ok(settled.view.result.unwrap())
    };
    let obsolete = settle(&mut db, 1, old.version())?;
    assert!(matches!(obsolete.rating, crate::learning::Rating::Again));
    assert!(matches!(obsolete.game_study, Some(GamePuzzleStudyEffect::Unavailable)));
    assert!(crate::db::learning_snapshot(&db, &card)?.is_none());
    let new = settle(&mut db, 2, current.version())?;
    assert!(matches!(new.game_study, Some(GamePuzzleStudyEffect::ReviewQueued)));
    assert!(crate::db::learning_snapshot(&db, &card)?.is_some());
    assert_eq!(db.query_row(
        "SELECT count(*) FROM game_puzzle_tactics_grade WHERE card=?1", [&card], |row| row.get::<_, i64>(0),
    )?, 1);
    assert_eq!(db.query_row(
        "SELECT publication_version FROM game_puzzle_study WHERE puzzle=?1 AND card=?2",
        (current.key(), &card), |row| row.get::<_, String>(0),
    )?, current.version());
    Ok(())
}

#[test]
fn listing_the_canonical_exercise_transfers_the_alias_enrollment_and_keeps_the_daily_grade() -> Result<()> {
    use crate::study::GamePuzzleStudyEffect;

    let directory = tempfile::tempdir()?;
    let mut db = crate::Database::init(&directory.path().join("canonical-address.sqlite3"))?;
    let dataset = crate::db::dataset(&db)?;
    let now = chrono::Utc::now().timestamp();
    let today = crate::learning::day_at(now)?;
    let newer = today.parse::<chrono::NaiveDate>()?;
    let older = crate::daily_store::game_puzzle_start(&today)?
        .parse::<chrono::NaiveDate>()?.pred_opt().unwrap();
    let oldest = older.pred_opt().unwrap();
    let movement = "f7e8";
    let exercise = |key| PublishedExercise::from_source("exercise", key, "1".into(), Route {
        fen: MATE_FEN.into(), moves: vec![movement.into()],
    })?.with_branches(vec![Branch { moves: vec![movement.into()], endings: vec![], checkmate_finish: true }]);
    let canonical = exercise("canonical")?;
    let alias = exercise("alias")?;
    let tx = db.transaction()?;
    let card = crate::catalog::apply_tactic(&tx, &crate::catalog::prepare_tactic(crate::catalog::TacticInput {
        name: "Shared game lesson", route: canonical.route(), answers: &canonical.route().moves,
        source: Some(("earlier", 7, movement)),
    })?)?;
    full_line_store::bind_existing_card(&tx, &canonical, &card)?;
    full_line_store::publish(&tx, &alias)?;
    link_exercise(&tx, "earlier", 7, Some(newer), "Shared game lesson", Some(PuzzleTheme::MateInOne), "g6h6", &alias, false)?;
    tx.commit()?;
    let finish = |db: &mut Connection, id, exercise: &PublishedExercise, played| -> Result<_> {
        let play = start(db, Start {
            misses_only: false,
            dataset: dataset.clone(), puzzle: exercise.key().into(), revision: exercise.version().into(),
            request: format!("00000000-0000-0000-0000-{id:012}"), practice: true,
        })?;
        Ok(crate::review::move_full_line_at(db, crate::full_line::Move {
            dataset: dataset.clone(), play: play.play, step: 0, played,
        }, crate::review::FullLineSurface::Tactics { first_card: crate::lichess_play::first_card }, now)?
            .view.result.unwrap().game_study)
    };
    assert!(matches!(finish(&mut db, 1, &alias, Some(movement.into()))?, None));
    assert!(matches!(finish(&mut db, 2, &alias, None)?, Some(GamePuzzleStudyEffect::ReviewQueued)));
    let pending = |db: &Connection| -> Result<i64> {
        Ok(db.query_row("SELECT obligation FROM queue_pending WHERE card_id=?1 AND immediate=1", [&card], |r| r.get(0))?)
    };
    let played_day = |db: &Connection| -> Result<String> {
        Ok(db.query_row("SELECT game_played_day FROM prepared_queue WHERE card_id=?1", [&card], |r| r.get(0))?)
    };
    let obligation = pending(&db)?;
    let learned = crate::db::learning_snapshot(&db, &card)?;
    let tx = db.transaction()?;
    link_exercise(&tx, "later", 7, Some(older), "Shared game lesson", Some(PuzzleTheme::MateInOne), "g6h6", &canonical, false)?;
    assert_eq!(played_day(&tx)?, today, "An older canonical occurrence cannot replace the live newer alias date");
    assert!(prepare_study(&tx, &crate::daily_store::game_puzzle_start(&today)?, &today)?);
    tx.commit()?;
    assert_eq!(pending(&db)?, obligation);
    assert!(study_binding(&db, alias.key())?.is_none());
    assert_eq!(study_binding(&db, canonical.key())?.unwrap().card, card);
    assert_eq!(played_day(&db)?, today, "An older canonical occurrence cannot replace the live newer alias date");
    assert!(matches!(finish(&mut db, 3, &canonical, Some(movement.into()))?, None));
    assert!(matches!(finish(&mut db, 4, &alias, Some(movement.into()))?, None));
    assert_eq!(pending(&db)?, obligation);
    assert!(matches!(finish(&mut db, 5, &alias, None)?, Some(GamePuzzleStudyEffect::ReviewQueued)));
    assert_ne!(pending(&db)?, obligation);
    assert!(study_binding(&db, alias.key())?.is_none());
    let obligation = pending(&db)?;
    let tx = db.transaction()?;
    link_exercise(&tx, "earlier", 7, Some(oldest), "Shared game lesson", Some(PuzzleTheme::MateInOne), "g6h6", &alias, false)?;
    tx.commit()?;
    assert_eq!(played_day(&db)?, older.to_string());
    assert_eq!(pending(&db)?, obligation);

    let tx = db.transaction()?;
    // The canonical card was sourced from earlier. This occurrence
    // therefore has no active tactic at the local game/ply.
    assert!(!crate::catalog::active_game_material(&tx, "later", 7)?);
    crate::game_tactic_publication::exclude_material(&tx, "later", 7)?;
    assert!(!has_occurrence(&tx, "later", 7)?);
    assert!(crate::catalog::study_available(&tx, &card)?);
    tx.commit()?;
    assert_eq!(played_day(&db)?, oldest.to_string());
    assert_eq!(pending(&db)?, obligation);
    assert!(matches!(finish(&mut db, 6, &alias, Some(movement.into()))?, None));
    assert!(matches!(finish(&mut db, 7, &alias, None)?, Some(GamePuzzleStudyEffect::ReviewQueued)));
    let tx = db.transaction()?;
    // The Catalog operation reports withdrawal to composition. It
    // cannot itself dispatch Queue commands. Existing projection triggers
    // still fence obsolete immediate work in the same transaction.
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    tx.flush_prepared_statement_cache();
    tx.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Delete { table_name: "queue_pending" | "queue_issued" }
            if ctx.accessor.is_none() => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    assert_eq!(exclude_training(&tx, "earlier", 7)?.as_deref(), Some(card.as_str()));
    tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    tx.rollback()?;
    assert!(crate::catalog::study_available(&db, &card)?);
    let tx = db.transaction()?;
    crate::game_tactic_publication::exclude_material(&tx, "earlier", 7)?;
    assert!(!crate::catalog::study_available(&tx, &card)?);
    tx.commit()?;
    assert!(!study_binding(&db, canonical.key())?.unwrap().current);
    assert_eq!(db.query_row("SELECT count(*) FROM queue_pending WHERE card_id=?1", [&card], |r| r.get::<_, i64>(0))?, 0);
    assert_eq!(crate::db::learning_snapshot(&db, &card)?, learned);
    assert_eq!(db.query_row("SELECT count(*) FROM game_puzzle_tactics_grade", [], |r| r.get::<_, i64>(0))?, 1);
    Ok(())
}

#[test]
fn exhausted_intake_recovers_a_live_alias_when_the_new_canonical_version_is_unlisted() -> Result<()> {
    use crate::study::{GamePuzzleStudyEffect, Next};
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("alias-rebind.sqlite3");
    let mut db = crate::Database::init(&path)?;
    let dataset = crate::db::dataset(&db)?;
    let now = chrono::Utc::now().timestamp();
    let day = crate::learning::day_at(now)?;
    let first = crate::daily_store::game_puzzle_start(&day)?;
    let recent = day.parse::<chrono::NaiveDate>()?.pred_opt().unwrap();
    let proof = chess::mates::prove(&chess::position(MATE_FEN)?, Instant::now() + Duration::from_secs(2))?.unwrap();
    assert!(proof.routes.len() > 1);
    let movement = &proof.routes[0][0];
    let exercise = |key, version: &str, count| PublishedExercise::from_source(
        "exercise", key, version.to_owned(), Route { fen: MATE_FEN.into(), moves: proof.routes[0].clone() },
    )?.with_branches(proof.routes.iter().take(count).map(|moves| Branch {
        moves: moves.clone(), endings: vec![], checkmate_finish: true,
    }).collect());
    let alias = exercise("alias", "a1", 1)?;
    let canonical = exercise("canonical", "v1", 1)?;
    let revised = exercise("canonical", "v2", 2)?;
    let tx = db.transaction()?;
    let original_card = crate::catalog::apply_tactic(&tx, &crate::catalog::prepare_tactic(crate::catalog::TacticInput {
        name: "Shared game lesson", route: canonical.route(), answers: &canonical.route().moves,
        source: Some(("earlier", 7, movement)),
    })?)?;
    full_line_store::bind_existing_card(&tx, &canonical, &original_card)?;
    full_line_store::publish(&tx, &alias)?;
    link_exercise(&tx, "earlier", 7, Some(recent), "Shared game lesson", Some(PuzzleTheme::MateInOne), "g6h6", &alias, false)?;
    assert!(prepare_study(&tx, &first, &day)?);
    link_exercise(&tx, "later", 7, Some(recent), "Shared game lesson", Some(PuzzleTheme::MateInOne), "g6h6", &canonical, false)?;
    assert!(prepare_study(&tx, &first, &day)?);
    assert!(!prepare_study(&tx, &first, &day)?);
    tx.commit()?;

    let finish = |db: &mut Connection, id, played| -> Result<_> {
        let play = start(db, Start {
            misses_only: false,
            dataset: dataset.clone(), puzzle: canonical.key().to_owned(), revision: canonical.version().to_owned(),
            request: format!("00000000-0000-0000-0000-{id:012}"), practice: true,
        })?;
        let result = crate::review::move_full_line_at(db, crate::full_line::Move {
            dataset: dataset.clone(), play: play.play, step: 0, played,
        }, crate::review::FullLineSurface::Tactics { first_card: crate::lichess_play::first_card }, now)?;
        Ok(result.view.result.unwrap().game_study)
    };
    assert!(matches!(finish(&mut db, 1, Some(movement.clone()))?, None));
    assert!(matches!(finish(&mut db, 2, None)?, Some(GamePuzzleStudyEffect::ReviewQueued)));
    let schedule = crate::db::learning_snapshot(&db, &original_card)?;
    let pending = |db: &Connection| -> Result<i64> {
        Ok(db.query_row("SELECT count(*) FROM queue_pending WHERE card_id=?1 AND immediate=1", [&original_card], |r| r.get(0))?)
    };
    assert_eq!(pending(&db)?, 1);

    let mut worker = crate::Database::open(&path)?;
    let deleting = AtomicBool::new(false);
    worker.authorizer(Some(move |context: AuthContext<'_>| match context.action {
        AuthAction::Select => {
            deleting.store(false, Relaxed);
            Authorization::Allow
        }
        AuthAction::Delete { table_name: "game_puzzle_collection" } => {
            deleting.store(true, Relaxed);
            Authorization::Allow
        }
        AuthAction::Read { table_name: "game_puzzle_collection", .. } if !deleting.load(Relaxed) =>
            Authorization::Deny,
        _ => Authorization::Allow,
    }));
    let tx = worker.transaction()?;
    crate::catalog::revise_game_fork(&tx, &original_card, &revised, "Independent revision")?;
    tx.commit()?;
    assert_eq!(pending(&db)?, 0);
    assert!(exact_study_publication(&db, canonical.key(), canonical.version())?.is_some());
    assert!(exact_study_publication(&db, revised.key(), revised.version())?.is_none());

    let tx = worker.transaction()?;
    assert!(has_occurrence(&tx, "later", 7).is_err());
    withdraw_material(&tx, "later", 7)?;
    let writes = tx.total_changes();
    withdraw_material(&tx, "later", 7)?;
    assert_eq!(tx.total_changes(), writes, "A repeated withdrawal has no effects");
    tx.commit()?;
    assert!(exact_study_publication(&db, canonical.key(), canonical.version())?.is_none());
    assert!(exact_study_publication(&db, alias.key(), alias.version())?.is_some());
    assert_eq!(pending(&db)?, 0);

    let tx = worker.transaction()?;
    assert!(prepare_study(&tx, &first, &day)?, "The canonical withdrawal must preserve the pending exact alias rebind");
    assert!(!prepare_study(&tx, &first, &day)?, "The exact rebind is consumed once");
    tx.commit()?;
    let recovered = study_binding(&db, alias.key())?.expect("The live alias must reenter Study automatically");
    assert!(recovered.owned && recovered.current);
    assert_ne!(recovered.card, original_card);
    assert_eq!(crate::db::learning_snapshot(&db, &original_card)?, schedule);
    assert_eq!(pending(&db)?, 0);
    assert!(crate::db::learning_snapshot(&db, &recovered.card)?.is_none());

    while !crate::queue_store::seed_batch(&mut db)? {}
    crate::daily_store::prepare_test_day(&mut db, now)?;
    let next = crate::review::next_at(&mut db, Next { dataset: Some(dataset), after: None }, now)?.unwrap();
    assert_eq!(crate::study_store::test_attempt_card(&db, next.attempt)?, recovered.card);
    let crate::study::Activity::FullLine { puzzle, .. } = next.activity else {
        panic!("Study must issue the still-published alias's full verified exercise");
    };
    assert_eq!(puzzle.puzzle, alias.key());
    assert_eq!(full_line_store::load(&db, puzzle.play)?.version, alias.version());
    Ok(())
}

#[test]
fn game_intake_offers_recent_puzzles_after_regular_work_and_captures() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut db = crate::Database::init(&directory.path().join("intake.sqlite3"))?;
    let now = chrono::Utc::now().timestamp();
    let day = crate::learning::day_at(now)?;
    let first = crate::daily_store::game_puzzle_start(&day)?;
    let previous = first.parse::<chrono::NaiveDate>()?.pred_opt().unwrap().to_string();
    let tx = db.transaction()?;
    publish_test_mate(&tx, "outside", &previous)?;
    publish_test_mate(&tx, "inside", &first)?;
    for (id, captured) in [("ordinary",false),("captured",true)] {
        tx.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
                 VALUES(?1,'tactic',?1,'white',?2,?3,?4,?5)",
            params![id,MATE_FEN,chess::position_id(&chess::position(MATE_FEN)?),r#"["f7e8"]"#,captured],
        )?;
    }
    prepare_study(&tx, &first, &day)?;
    tx.commit()?;
    assert_eq!(db.query_row(
        "SELECT c.source_game_id FROM game_puzzle_study s JOIN cards c ON c.id=s.card",
        [], |row| row.get::<_, String>(0),
    )?, "inside");
    let dataset = crate::db::dataset(&db)?;
    let mut after = None;
    while !crate::queue_store::seed_batch(&mut db)? {}
    for expected in ["ordinary","captured","inside"] {
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let review = crate::review::next_at(&mut db, crate::study::Next {
            dataset: Some(dataset.clone()), after,
        }, now)?.unwrap();
        let card = crate::study_store::test_attempt_card(&db, review.attempt)?;
        if expected == "inside" {
            assert_eq!(db.query_row(
                "SELECT source_game_id FROM cards WHERE id=?1", [&card],
                |row| row.get::<_, String>(0),
            )?, expected);
            assert!(matches!(review.activity, crate::study::Activity::FullLine { .. }));
            break;
        }
        assert_eq!(card, expected);
        crate::review::answer(&mut db, crate::study::AnswerIntentV1 {
            dataset: dataset.clone(), attempt: review.attempt,
            action: crate::study::AnswerAction::Play("f7e8".into()),
        })?;
        after = Some(review.attempt);
    }
    Ok(())
}

#[test]
fn game_study_migration_enables_unfinished_launches_and_preserves_completed_receipts() -> Result<()> {
    for version in [
        crate::db::GAME_PUZZLE_COLLECTION_SCHEMA,
        crate::db::GAME_MATERIAL_VERDICT_SCHEMA,
    ] {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("retained.sqlite3");
        let mut db = crate::Database::predecessor(&path, version)?;
        let tx = db.transaction()?;
        let exercise = PublishedExercise::from_source(
            "game-puzzle", "retained-test", "v1".into(),
            Route { fen: MATE_FEN.into(), moves: vec!["f7e8".into()] },
        )?;
        full_line_store::publish(&tx, &exercise)?;
        tx.execute(
            "INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,found,motif,mate)
                 VALUES('retained',7,?1,'v1','2025-01-01',0,'Mate',1)",
            [exercise.key()],
        )?;
        for (id, result) in [
            (1, Some(r#"{"rating":"Good","repeat":"None","due_day":null}"#)),
            (2, None),
            (3, None),
        ] {
            tx.execute(
                "INSERT INTO lichess_plays(id,puzzle,version,mode,ply,result)
                     VALUES(?1,?2,'v1','practice',?3,?4)",
                params![id,exercise.key(),i64::from(result.is_some()),result],
            )?;
            let request = id.to_string();
            tx.execute("INSERT INTO lichess_starts VALUES(?1,?2,1,?3,'v1')",
                params![request,exercise.key(),id])?;
            if id != 3 {
                tx.execute("INSERT INTO game_puzzle_launches VALUES(?1)", [request])?;
            }
        }
        tx.commit()?;
        drop(db);
        crate::Database::migrate_games(&path)?;
        let db = crate::Database::init(&path)?;
        assert_eq!(db.query_row("SELECT id FROM lichess_plays WHERE game_study=1", [],
            |row| row.get::<_,i64>(0))?, 2);
        assert!(full_line_store::load(&db, 1)?.result.is_some());
        assert_eq!(db.query_row("SELECT count(*) FROM learning", [],
            |row| row.get::<_,i64>(0))?, 0);
        assert_eq!(db.query_row("SELECT count(*) FROM game_puzzle_tactics_grade", [],
            |row| row.get::<_,i64>(0))?, 0);
    }
    Ok(())
}

#[test]
fn older_game_reenters_normal_scheduling_and_next_day_can_grade_again() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut db = crate::Database::init(&directory.path().join("old-game.sqlite3"))?;
    let now = chrono::Utc::now().timestamp();
    let tomorrow = crate::learning::next_study_day(now)?.0;
    let tx = db.transaction()?;
    publish_test_mate(&tx, "older", "2022-01-01")?;
    tx.commit()?;
    let dataset = crate::db::dataset(&db)?;
    let (puzzle, revision): (String, String) = db.query_row(
        "SELECT puzzle,version FROM game_puzzle_collection", [],
        |row| Ok((row.get(0)?,row.get(1)?)),
    )?;
    let finish = |db: &mut Connection, when, id| -> Result<serde_json::Value> {
        let started = start(db, Start {
            misses_only: false,
            dataset: dataset.clone(), puzzle: puzzle.clone(), revision: revision.clone(),
            request: format!("00000000-0000-0000-0000-{id:012}"), practice: true,
        })?;
        let reply = crate::review::move_full_line_at(db, crate::full_line::Move {
            dataset: dataset.clone(), play: started.play, step: 0, played: None,
        }, crate::review::FullLineSurface::Tactics {
            first_card: crate::lichess_play::first_card,
        }, when)?;
        Ok(serde_json::to_value(reply.view.result)?)
    };
    assert_eq!(finish(&mut db, now, 1)?["game_study"], "review_queued");
    assert_eq!(finish(&mut db, now, 2)?["game_study"], "review_queued");
    assert_eq!(finish(&mut db, tomorrow, 3)?["game_study"], "review_queued");
    let (day_count, due): (i64, i64) = db.query_row(
        "SELECT (SELECT count(*) FROM game_puzzle_tactics_grade),due_at FROM learning", [],
        |row| Ok((row.get(0)?,row.get(1)?)),
    )?;
    assert_eq!(day_count, 2);

    let review_day = crate::learning::next_study_day(due)?.0;
    while !crate::queue_store::seed_batch(&mut db)? {}
    crate::daily_store::prepare_test_day(&mut db, review_day)?;
    let review = crate::review::next_at(&mut db, crate::study::Next {
        dataset: Some(dataset), after: None,
    }, review_day)?.unwrap();
    let crate::study::Activity::FullLine { puzzle: issued, .. } = review.activity else {
        panic!("The scheduled game should retain its full line");
    };
    assert_eq!(issued.puzzle, puzzle);
    Ok(())
}

#[test]
fn legacy_card_due_exemption_tracks_current_collection_publication() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut db = crate::Database::init(&directory.path().join("legacy-game.sqlite3"))?;
    let now = chrono::Utc::now().timestamp();
    let day = crate::learning::day_at(now)?;
    let oldest = crate::daily_store::game_puzzle_start(&day)?;
    let played_day = oldest.parse::<chrono::NaiveDate>()?.pred_opt().unwrap();
    let route = Route { fen: MATE_FEN.into(), moves: vec!["f7e8".into()] };
    let branch = Branch {
        moves: route.moves.clone(),
        endings: Vec::new(),
        checkmate_finish: true,
    };
    let legacy = PublishedExercise::from_source("legacy-game", "legacy", "v1".into(), route)?
        .with_branches(vec![branch.clone()])?;
    let tx = db.transaction()?;
    let plan = crate::catalog::prepare_tactic(crate::catalog::TacticInput {
        name: "Legacy game puzzle",
        route: legacy.route(),
        answers: &legacy.route().moves,
        source: Some(("legacy", 7, "f7e8")),
    })?;
    let card = crate::catalog::apply_tactic(&tx, &plan)?;
    full_line_store::bind_existing_card(&tx, &legacy, &card)?;
    crate::catalog::publish_game_puzzle_day(&tx, &card, Some(played_day))?;
    tx.execute(
        "INSERT INTO learning VALUES(?1,2.0,3.0,?2,?3)",
        (&card, now - 300, now - 60),
    )?;
    tx.commit()?;

    let prepare_due = |db: &mut Connection, when| -> Result<bool> {
        while !crate::queue_store::seed_batch(db)? {}
        crate::daily_store::prepare_test_day(db, when)?;
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM daily_due q
                    JOIN daily_day d ON (d.day,d.due_head)=(q.day,q.generation)
                    WHERE d.day=?1 AND q.card_id=?2)",
            (&crate::learning::day_at(when)?, &card),
            |row| row.get(0),
        )?)
    };
    let publish_collection = |db: &mut Connection| -> Result<()> {
        let tx = db.transaction()?;
        publish(
            &tx, "legacy", 7, Some(played_day), PuzzleTheme::MateInOne, "g6h6", MATE_FEN,
            vec![branch.clone()], false,
        )?;
        let (puzzle, version): (String, String) = tx.query_row(
            "SELECT puzzle,version FROM game_puzzle_collection WHERE (game,ply)=('legacy',7)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(enroll_issued(&tx, &puzzle, &version)?.as_deref(), Some(card.as_str()));
        assert!(!study_binding(&tx, &puzzle)?.unwrap().owned);
        tx.commit()?;
        Ok(())
    };
    let original_due = prepare_due(&mut db, now)?;
    publish_collection(&mut db)?;
    let enrolled_due = prepare_due(&mut db, now)?;

    let tx = db.transaction()?;
    withdraw_material(&tx, "legacy", 7)?;
    tx.commit()?;
    assert!(crate::catalog::study_available(&db, &card)?);
    let withdrawn_due = prepare_due(&mut db, now)?;

    db.execute("DELETE FROM prepared_queue WHERE card_id=?1", [&card])?;
    db.execute("UPDATE prepared_queue_state SET ready=0,cursor=''", [])?;
    // Today's sequence fence can exclude a newly seeded projection for
    // unrelated reasons. Read Due after rollover as well.
    let tomorrow = crate::learning::next_study_day(now)?.0;
    let reseeded_due = prepare_due(&mut db, tomorrow)?;
    assert_eq!(
        [original_due, enrolled_due, withdrawn_due, reseeded_due],
        [false, true, false, false],
        "An aged legacy card requires current collection authority before and after reseeding",
    );
    let dataset = crate::db::dataset(&db)?;
    assert!(crate::review::next_at(&mut db, crate::study::Next {
        dataset: Some(dataset.clone()), after: None,
    }, tomorrow)?.is_none());

    publish_collection(&mut db)?;
    assert!(prepare_due(&mut db, tomorrow)?);
    assert_eq!(
        db.query_row(
            "SELECT stability,difficulty,last_at,due_at FROM learning WHERE card_id=?1",
            [&card],
            |row| Ok((row.get::<_, f64>(0)?, row.get::<_, f64>(1)?, row.get(2)?, row.get(3)?)),
        )?,
        (2.0, 3.0, now - 300, now - 60),
    );
    let review = crate::review::next_at(&mut db, crate::study::Next {
        dataset: Some(dataset), after: None,
    }, tomorrow)?.unwrap();
    assert_eq!(crate::study_store::test_attempt_card(&db, review.attempt)?, card);
    assert!(matches!(review.activity, crate::study::Activity::FullLine { .. }));
    Ok(())
}

#[test]
fn independent_legacy_revisions_fence_game_study_and_recover_current_publication() -> Result<()> {
    use crate::catalog;
    use crate::study::GamePuzzleStudyEffect;

    for replace in [false, true] {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("legacy-revision.sqlite3");
        let mut db = crate::Database::init(&path)?;
        let dataset = crate::db::dataset(&db)?;
        let now = chrono::Utc::now().timestamp();
        let day = crate::learning::day_at(now)?;
        let first_day = crate::daily_store::game_puzzle_start(&day)?;
        let played_day = day.parse::<chrono::NaiveDate>()?.pred_opt().unwrap();
        let board = chess::position(MATE_FEN)?;
        let proof = chess::mates::prove(&board, Instant::now() + Duration::from_secs(2))?.unwrap();
        let branch = |index: usize| Branch {
            moves: proof.routes[index].clone(),
            endings: Vec::new(),
            checkmate_finish: true,
        };
        let first = &proof.routes[0][0];
        let route = Route { fen: MATE_FEN.into(), moves: proof.routes[0].clone() };
        let legacy = PublishedExercise::from_source("legacy-game", "legacy", "v1".into(), route.clone())?
            .with_branches(vec![branch(0)])?;
        let revised = PublishedExercise::from_source("legacy-game", "legacy", "v2".into(), route)?
            .with_branches(vec![branch(0), branch(1)])?;

        let tx = db.transaction()?;
        let card = catalog::apply_tactic(&tx, &catalog::prepare_tactic(catalog::TacticInput {
            name: "Legacy game puzzle",
            route: legacy.route(),
            answers: &legacy.route().moves,
            source: Some(("legacy", 7, first)),
        })?)?;
        full_line_store::bind_existing_card(&tx, &legacy, &card)?;
        publish(&tx, "legacy", 7, Some(played_day), PuzzleTheme::MateInOne, "g6h6", MATE_FEN, vec![branch(0)], false)?;
        let (puzzle, version): (String, String) = tx.query_row(
            "SELECT puzzle,version FROM game_puzzle_collection WHERE (game,ply)=('legacy',7)",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert!(prepare_study(&tx, &first_day, &day)?);
        assert!(!prepare_study(&tx, &first_day, &day)?);
        assert_eq!(study_binding(&tx, &puzzle)?.unwrap().card, card);
        tx.commit()?;

        let projection = |db: &Connection| -> Result<(bool, bool)> {
            Ok(db.query_row(
                "SELECT game_recency_exempt,EXISTS(SELECT 1 FROM queue_pending WHERE card_id=?1 AND immediate=1)
                     FROM prepared_queue WHERE card_id=?1",
                [&card], |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        };
        let reseed = |db: &mut Connection| -> Result<()> {
            db.execute("DELETE FROM prepared_queue WHERE card_id=?1", [&card])?;
            db.execute("UPDATE prepared_queue_state SET ready=0,cursor=''", [])?;
            while !crate::queue_store::seed_batch(db)? {}
            Ok(())
        };
        reseed(&mut db)?;
        assert_eq!(projection(&db)?, (true, false));
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let active = crate::review::next_at(&mut db, crate::study::Next {
            dataset: Some(dataset.clone()), after: None,
        }, now)?.unwrap();
        assert_eq!(crate::study_store::test_attempt_card(&db, active.attempt)?, card);
        let active_play = full_line_store::for_review(&db, active.attempt)?.unwrap();

        let finish = |db: &mut Connection, request, played| -> Result<_> {
            let started = start(db, Start {
                misses_only: false,
                dataset: dataset.clone(), puzzle: puzzle.clone(), revision: version.clone(),
                request: format!("00000000-0000-0000-0000-{request:012}"), practice: true,
            })?;
            Ok(crate::review::move_full_line_at(db, crate::full_line::Move {
                dataset: dataset.clone(), play: started.play, step: 0, played,
            }, crate::review::FullLineSurface::Tactics {
                first_card: crate::lichess_play::first_card,
            }, now)?.view.result.unwrap().game_study)
        };
        assert!(matches!(finish(&mut db, 1, Some(first.clone()))?, None));
        assert!(matches!(finish(&mut db, 2, None)?, Some(GamePuzzleStudyEffect::ReviewQueued)));
        assert_eq!(projection(&db)?, (true, true));
        let learning = crate::db::learning_snapshot(&db, &card)?;

        let mut restricted = crate::Database::open(&path)?;
        restricted.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read { table_name: "game_puzzle_collection" | "game_puzzle_study_intake", .. }
            | AuthAction::Insert { table_name: "game_puzzle_study_intake" }
            | AuthAction::Update { table_name: "game_puzzle_study_intake", .. }
            | AuthAction::Delete { table_name: "game_puzzle_study_intake" } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let tx = restricted.transaction()?;
        if replace {
            catalog::replace_game_fork_with_capture(&tx, &card, 7, MATE_FEN.into(), &legacy.route().moves)?;
        } else {
            // The leading move remains valid, but the issued full solution changes.
            catalog::revise_game_fork(&tx, &card, &revised, "Revised full line")?;
        }
        tx.commit()?;
        assert_eq!(full_line_store::published_version(&db, &card)?.as_deref(), (!replace).then_some("v2"));
        assert_eq!(projection(&db)?, (false, false), "The old game's Study effects must stop at the exact binding");
        assert_eq!(crate::db::learning_snapshot(&db, &card)?, learning);

        let settled = crate::review::move_full_line_at(&mut db, crate::full_line::Move {
            dataset: dataset.clone(), play: active_play, step: 0, played: None,
        }, crate::review::FullLineSurface::Study, now)?;
        assert!(matches!(settled.view.result.unwrap().rating, crate::learning::Rating::Again));
        assert_eq!(crate::db::learning_snapshot(&db, &card)?, learning);
        crate::review::complete_test_correction(&mut db, &dataset, active.attempt)?;
        assert_eq!(crate::db::learning_snapshot(&db, &card)?, learning);

        reseed(&mut db)?;
        assert_eq!(projection(&db)?, (false, false));
        crate::daily_store::prepare_test_day(&mut db, now)?;
        assert!(crate::review::next_at(&mut db, crate::study::Next {
            dataset: Some(dataset.clone()), after: Some(active.attempt),
        }, now)?.is_none());

        let tx = db.transaction()?;
        assert!(prepare_study(&tx, &first_day, &day)?, "The cursor has already passed the occurrence");
        let recovered = study_binding(&tx, &puzzle)?.unwrap();
        assert!(recovered.owned && recovered.current);
        assert_ne!(recovered.card, card);
        assert!(!prepare_study(&tx, &first_day, &day)?);
        tx.commit()?;
        assert_eq!(projection(&db)?, (false, false));
        assert_eq!(crate::db::learning_snapshot(&db, &card)?, learning);
        assert!(crate::db::learning_snapshot(&db, &recovered.card)?.is_none());

        crate::daily_store::prepare_test_day(&mut db, now)?;
        let next = crate::review::next_at(&mut db, crate::study::Next {
            dataset: Some(dataset), after: None,
        }, now)?.unwrap();
        assert_eq!(crate::study_store::test_attempt_card(&db, next.attempt)?, recovered.card);
        let crate::study::Activity::FullLine { puzzle: issued, .. } = next.activity else {
            panic!("Study must introduce the recovered collection solution");
        };
        assert_eq!(issued.puzzle, puzzle);
    }
    Ok(())
}

#[test]
fn game_study_exhausted_cursor_does_not_scan_the_recent_archive() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let directory = tempfile::tempdir()?;
    let mut db = crate::Database::init(&directory.path().join("intake-bound.sqlite3"))?;
    db.execute_batch(
        "WITH RECURSIVE sample(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM sample WHERE n<10000)
             INSERT INTO lichess_versions(puzzle,version,fen,moves) SELECT printf('g%05d',n),'v','x','[]' FROM sample;
             INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,motif,mate)
             SELECT puzzle,0,puzzle,version,'2026-12-13','fixture',0 FROM lichess_versions;
             UPDATE game_puzzle_study_seed SET played_day='2026-12-13',game='g10000',ply=0;",
    )?;
    let steps = Arc::new(AtomicUsize::new(0));
    let counter = steps.clone();
    db.progress_handler(1, Some(move || {
        counter.fetch_add(1, Ordering::Relaxed);
        false
    }));
    let tx = db.transaction()?;
    assert!(!prepare_study(&tx, "2026-09-15", "2026-12-13")?);
    tx.commit()?;
    assert!(steps.load(Ordering::Relaxed) < 300, "Idle seed must seek past its cursor");
    Ok(())
}

#[test]
fn retired_or_superseded_game_publications_do_not_accept_stale_study_work() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut db = crate::Database::init(&root.path().join("version.sqlite3"))?;
    let day = "2026-12-13";
    let board = chess::position(MATE_FEN)?;
    let proof = chess::mates::prove(&board, Instant::now()+Duration::from_secs(2))?.unwrap();
    let first = Branch { moves: proof.routes[0].clone(), endings: Vec::new(), checkmate_finish: true };
    let alternate = Branch { moves: proof.routes[1].clone(), endings: Vec::new(), checkmate_finish: true };
    let tx = db.transaction()?;
    publish(&tx, "versioned", 7, Some(day.parse()?), PuzzleTheme::MateInOne, "g6h6", MATE_FEN,
        vec![first.clone()], false)?;
    let (puzzle, version): (String, String) = tx.query_row(
        "SELECT puzzle,version FROM game_puzzle_collection", [], |row| Ok((row.get(0)?,row.get(1)?)),
    )?;
    let card = enroll_issued(&tx, &puzzle, &version)?.unwrap();
    tx.execute("UPDATE cards SET retired=1 WHERE id=?1", [&card])?;
    assert!(enroll_issued(&tx, &puzzle, &version)?.is_none());
    assert!(!crate::catalog::study_available(&tx, &card)?);
    tx.execute("UPDATE cards SET retired=0 WHERE id=?1", [&card])?;
    assert!(crate::queue_store::admit_practice_miss(&tx, &card, crate::queue_store::PracticeMiss::for_play(123)?, 1)?);
    tx.commit()?;
    let now = chrono::Utc::now().timestamp();
    let dataset = crate::db::dataset(&db)?;
    while !crate::queue_store::seed_batch(&mut db)? {}
    crate::daily_store::prepare_test_day(&mut db, now)?;
    let study = crate::review::next_at(&mut db, crate::study::Next {
        dataset: Some(dataset.clone()), after: None,
    }, now)?.unwrap();
    let old_play = full_line_store::for_review(&db, study.attempt)?.unwrap();
    let tx = db.transaction()?;
    assert!(crate::queue_store::admit_practice_miss(&tx, &card, crate::queue_store::PracticeMiss::for_play(124)?, 2)?);
    publish(&tx, "versioned", 7, Some(day.parse()?), PuzzleTheme::MateInOne, "g6h6", MATE_FEN,
        vec![first.clone(),alternate], false)?;
    assert!(!crate::catalog::study_available(&tx, &card)?);
    assert!(enroll_issued(&tx, &puzzle, &version)?.is_none());
    assert_eq!(tx.query_row("SELECT count(*) FROM queue_pending", [], |row| row.get::<_,i64>(0))?, 0);
    let published = study_publication(&tx, &puzzle, None)?.unwrap().version;
    assert_ne!(published, version);
    tx.commit()?;

    // Grade the current republication before the optional worker sees it.
    let started = start(&mut db, Start {
        misses_only: false,
        dataset: dataset.clone(), puzzle, revision: published.clone(),
        request: "00000000-0000-0000-0000-000000000099".to_owned(), practice: true,
    })?;
    let reply = crate::review::move_full_line_at(&mut db, crate::full_line::Move {
        dataset: dataset.clone(), play: started.play, step: 0, played: None,
    }, crate::review::FullLineSurface::Tactics { first_card: crate::lichess_play::first_card },
    chrono::Utc::now().timestamp())?;
    assert!(matches!(reply.view.result.unwrap().game_study, Some(crate::study::GamePuzzleStudyEffect::ReviewQueued)));
    assert!(crate::catalog::study_available(&db, &card)?);
    assert_eq!(full_line_store::published_version(&db, &card)?.as_deref(), Some(published.as_str()));
    let schedule = |db: &Connection| -> Result<(i64, f32)> {
        Ok(db.query_row("SELECT due_at,stability FROM learning WHERE card_id=?1", [&card],
            |row| Ok((row.get(0)?,row.get(1)?)))?)
    };
    let before = schedule(&db)?;
    let reveal = crate::full_line::Move { dataset, play: old_play, step: 0, played: None };
    let old = crate::review::move_full_line_at(
        &mut db, reveal, crate::review::FullLineSurface::Study, now,
    )?;
    assert!(matches!(old.view.result.unwrap().rating, crate::learning::Rating::Again));
    assert_eq!(schedule(&db)?, before, "An older Study board cannot grade the replacement");
    assert_eq!(db.query_row("SELECT obligation FROM queue_pending WHERE card_id=?1", [&card], |row| row.get::<_,i64>(0))?, -started.play);
    Ok(())
}

#[test]
fn drill_miss_survives_restart_and_a_correct_drill() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("drill.sqlite3");
    let mut db = crate::Database::init(&path)?;
    let tx = db.transaction()?;
    publish_test_mate(&tx, "drill", "2022-01-01")?;
    tx.commit()?;
    let dataset = crate::db::dataset(&db)?;
    let (puzzle, revision): (String, String) = db.query_row(
        "SELECT puzzle,version FROM game_puzzle_collection", [], |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let launch = |id, misses_only| Start {
        dataset: dataset.clone(), puzzle: puzzle.clone(), revision: revision.clone(),
        practice: true, misses_only, request: format!("00000000-0000-0000-0000-{id:012}"),
    };
    let miss = start(&mut db, launch(1, true))?.play;
    assert!(start(&mut db, launch(1, false)).is_err());
    let solve = start(&mut db, launch(2, true))?.play;
    drop(db);
    let mut db = crate::Database::init(&path)?;
    let finish = |db: &mut Connection, play, played| -> Result<serde_json::Value> {
        let reply = crate::review::move_full_line(db, crate::full_line::Move {
            dataset: dataset.clone(), play, step: 0, played,
        }, crate::review::FullLineSurface::Tactics { first_card: crate::lichess_play::first_card })?;
        Ok(serde_json::to_value(reply.view.result)?)
    };
    let result = finish(&mut db, miss, None)?;
    assert_eq!(result["rating"], "Again");
    assert_eq!(result["game_study"], "review_queued");
    assert_eq!(finish(&mut db, miss, None)?, result);
    let state = |db: &Connection| db.query_row(
        "SELECT stability,difficulty,due_at,(SELECT count(*) FROM queue_pending) FROM learning",
        [], |r| Ok((r.get::<_, f32>(0)?, r.get::<_, f32>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?)),
    );
    let before = state(&db)?;
    assert_eq!(before.3, 1);
    let correct = finish(&mut db, solve, Some("f7e8".into()))?;
    assert_eq!(correct["rating"], "Good");
    assert!(correct["game_study"].is_null());
    assert_eq!(state(&db)?, before);
    Ok(())
}

#[tokio::test]
async fn random_draw_uses_recent_misses_and_only_addressed_history() -> Result<()> {
    use chrono::{Days, Local};
    let root = tempfile::tempdir()?;
    let path = root.path().join("random.sqlite3");
    let mut db = crate::Database::init(&path)?;
    let dataset = crate::db::dataset(&db)?;
    let today = Local::now().date_naive();
    for (age, motif, misses) in [
        (0, "Fork", 2),
        (29, "Fork", 1),
        (30, "Pin", 100),
        (0, "Pin", 1),
        (0, "Mate", 70),
    ] {
        db.execute(
            "INSERT INTO trend_daily VALUES(?,?,99,?,88)",
            ((today - Days::new(age)).to_string(), motif, misses),
        )?;
    }
    let fresh = || random::Draw {
        dataset: dataset.clone(),
        weights: None,
        previous: None,
    };
    assert!(random::draw(&mut db, fresh())?.entry.is_none());
    for (id, theme) in [("a", "Knight fork"), ("b", "Bishop fork"), ("c", "Pin")] {
        db.execute(
            "INSERT INTO lichess_versions(puzzle,version,fen,moves) VALUES(?,'1','unreadable','unreadable')",
            [id],
        )?;
        db.execute("INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,motif,mate,verified_motif)
            VALUES(?1,1,?1,'1','2020-01-01','irrelevant',0,?2)",(id,theme))?;
    }
    drop(db);
    let mut db = Connection::open(&path)?;
    // Negative control: a hidden solution lookup under the real aggregate must fail.
    db.execute_batch("CREATE TEMP VIEW trend_daily AS SELECT * FROM main.trend_daily
        WHERE EXISTS(SELECT 1 FROM lichess_versions)")?;
    let guard = |ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Read {
            table_name:
                "metadata"
                | "trend_daily"
                | "trend_head"
                | "trend_repair"
                | "trend_pending"
                | "game_puzzle_collection"
                | "game_puzzle_random_slots"
                | "game_puzzle_random_seed",
            ..
        }
        | AuthAction::Select
        | AuthAction::Function { .. }
        | AuthAction::Transaction { .. } => Authorization::Allow,
        _ => Authorization::Deny,
    };
    db.authorizer(Some(guard));
    let denied = random::draw(&mut db, fresh()).err().unwrap();
    assert!(denied.to_string().contains("authorized") || denied.to_string().contains("prohibited"), "{denied}");
    drop(db);
    let mut db = Connection::open(&path)?;
    db.authorizer(Some(guard));
    for ticket in 0..4 {
        let mut draws = [(4, ticket), (if ticket == 3 { 1 } else { 2 }, 0)].into_iter();
        let result = random::select(&mut db, fresh(), |limit| {
            let (expected, value) = draws.next().unwrap();
            assert_eq!(limit, expected);
            value
        })?;
        assert_eq!(
            result.weights,
            vec![("Fork".into(), 3), ("Mate".into(), 70), ("Pin".into(), 1)]
        );
        let address = result.entry.unwrap();
        assert_eq!(address.played_day, "2020-01-01");
        assert_eq!(address.puzzle, if ticket == 3 { "c" } else { "a" });
    }
    drop(db);
    let mut db = Connection::open(&path)?;
    db.execute("DELETE FROM trend_daily", [])?;
    assert!(random::draw(&mut db, fresh())?.entry.is_none());
    let resume = random::Draw {
        weights: Some(json!([["Fork", 3]]).to_string()),
        previous: Some("a".into()),
        ..fresh()
    };
    assert_eq!(
        random::draw(&mut db, resume)?.entry.unwrap().puzzle,
        "b"
    );
    db.execute(
        "INSERT INTO trend_daily VALUES(?,'Pin',0,1,0)",
        [today.to_string()],
    )?;
    drop(db);
    let writer = crate::writer::Writer::start(crate::Database::open(&path)?, None)?;
    let routes = crate::router(
        root.path(),
        0,
        Arc::new(crate::application::Runtime::new(path, writer.clone(), None)),
    );
    let reply = response(
        routes,
        Request::builder()
            .uri(format!(
                "/api/tactics/game-puzzles/random?dataset={dataset}"
            ))
            .header("host", "127.0.0.1:0")
            .body(Body::empty())?,
    )
    .await?;
    assert_eq!(reply.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&axum::body::to_bytes(reply.into_body(), 4096).await?)?;
    assert_eq!(body["entry"]["dataset"], dataset);
    assert_eq!(body["entry"]["puzzle"], "c");
    assert_eq!(body["weights"], json!([["Pin", 1]]));
    writer.close();
    Ok(())
}
