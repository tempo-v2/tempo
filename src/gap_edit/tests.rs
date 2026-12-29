use super::*;

fn issue_blind_tactic(c: &mut Connection, route: &chess::Route) -> Result<()> {
    let tx = c.transaction()?;
    let puzzle = catalog::apply_authored_tactic(&tx, &catalog::prepare_tactic(catalog::TacticInput {
        name: "Blind coverage fixture", route, answers: &route.moves, source: None,
    })?, None)?;
    crate::tactic_capture::bind_solution(&tx, &puzzle)?;
    crate::study_store::issue(&tx, Some((&puzzle.id, "tactic")))?;
    tx.commit()?;
    Ok(())
}

async fn protect_at_writer_claim<T: Send + 'static>(
    writer: &writer::Writer,
    protected: chess::Route,
    background: bool,
    request: impl std::future::Future<Output = T> + Send + 'static,
) -> Result<T> {
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let prior = writer.submit(false, move |c| {
        let _ = entered.send(());
        blocked.recv_timeout(std::time::Duration::from_secs(4))?;
        issue_blind_tactic(c, &protected)
    })?;
    waiting.await?;
    let running = tokio::spawn(request);
    let queued = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while if background { writer.queued_background() } else { writer.queued_foreground() } == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }).await;
    release.send(())?;
    prior.wait().await?;
    queued?;
    Ok(running.await?)
}

#[tokio::test]
async fn gap_save_rechecks_at_first_write_and_keeps_checkpoint_and_receipt_authority() -> Result<()> {
    for batched in [false, true] {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("writer-claim.sqlite");
        let db = Database::init(&path)?;
        let dataset = crate::db::dataset(&db)?;
        let pgn = if batched {
            "1. Nf3 d5 2. Ng5 Nd7 3. a3 f5 4. Ra2 Ngf6 5. h4 e6 6. Rh3 e5 7. a4 h5 8. Ne4 Ke7 9. g3 Ng4 10. Nd6 f4 11. d4 a5 12. Ra1 e4 13. b4 Rh7 14. Ne8 b6 15. Ba3 g5 *"
        } else {
            "1. Nf3 d5 2. Ng5 *"
        };
        let route = chess::parse_gap_pgn(pgn)?.main;
        let repertoire = catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Retained opening".into(), color: "white".into(), start_at: 0,
            route: route.clone(),
        }, None)?;
        db.execute("UPDATE openings SET archived=1 WHERE id=?1", [&repertoire])?;
        db.execute("UPDATE cards SET opening_retired=1 WHERE repertoire_id=?1", [&repertoire])?;

        let fen = chess::fen(&chess::position("")?);
        let scan = json!({"repertoire":repertoire,"color":"white","route":{"fen":fen,"moves":[]},"through":1});
        let forecast = json!({"model":"maia3-5m-1500-history-v1","gaps":[{"fen":fen,"moves":[],"probability":1.0}],"reach":{},"paths":[],"ended":0.0,"conflict":0.0,"unresolved":0.0});
        let before = coverage::revision(&db, &repertoire)?;
        db.execute("INSERT INTO coverage_report VALUES('scan',?1,?2,?3,?4)",
            (&repertoire, before, scan.to_string(), forecast.to_string()))?;
        coverage::backfill_views(&db)?;
        let draft = Draft { report: "scan".into(), gap: 0, pgn: pgn.into(), anchor: None, priority_repertoire: None };
        let initial = build(&db, draft.clone())?;
        assert_eq!(initial.batched, batched);
        let command = initial.command.clone();
        let writer = writer::Writer::start(db, None)?;
        let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let deliver = || save(path.clone(), writer.clone(), slots.clone(), Save {
            draft: draft.clone(), dataset: Some(dataset.clone()), command: command.clone(), atomic: false,
        }, crate::study_disclosure::withheld_opening_positions);
        if batched {
            let refused = save(path.clone(), writer.clone(), slots.clone(), Save {
                draft: draft.clone(), dataset: Some(dataset.clone()), command: command.clone(), atomic: true,
            }, crate::study_disclosure::withheld_opening_positions).await;
            assert!(matches!(refused, Err(error) if error.0.is::<catalog::OverBudget>()));
            let current = Database::read(&path)?;
            assert_eq!(coverage::revision(&current, &repertoire)?, before);
            assert!(receipt(&current, &command)?.is_none());
            assert!(!has_checkpoint(&current, &command)?);
        }
        let protected = chess::Route {
            fen: chess::fen(&chess::board_at(&route, 2)?),
            moves: vec![route.moves[2].clone()],
        };
        let refusal = protect_at_writer_claim(&writer, protected.clone(), batched, deliver()).await?;
        assert!(matches!(refusal, Err(error) if error.0.is::<crate::study_disclosure::OpeningAnswerWithheld>()),
            "the queued save must not publish its first effect during blind Study; batched={batched}");
        let db = Database::read(&path)?;
        assert_eq!(coverage::revision(&db, &repertoire)?, before);
        assert!(receipt(&db, &command)?.is_none());
        assert!(!has_checkpoint(&db, &command)?);
        drop(db);

        writer.foreground(|c| crate::study_store::issue(c, None)).await?;
        let accepted = if batched {
            assert!(writer.foreground(move |c| batch_turn(c, &initial, &[], |_| Ok(()))).await?.is_none());
            writer.foreground(move |c| issue_blind_tactic(c, &protected)).await?;
            deliver().await.map_err(|error| error.0)?.0
        } else {
            let receipt = deliver().await.map_err(|error| error.0)?.0;
            writer.foreground(move |c| issue_blind_tactic(c, &protected)).await?;
            receipt
        };
        assert_eq!(deliver().await.map_err(|error| error.0)?.0, accepted);
        let db = Database::read(&path)?;
        assert_eq!(receipt(&db, &command)?, Some(accepted));
        assert!(!has_checkpoint(&db, &command)?);
        writer.close();
    }
    Ok(())
}

#[test]
fn fresh_unanchored_gap_rejects_a_branch_that_misses_the_gap() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let db = Database::init(&directory.path().join("gap-branches.sqlite"))?;
    let route = chess::parse_gap_pgn("1. e4 c5 2. Nf3")?.main;
    let repertoire = catalog::save_opening(&db, &catalog::OpeningInput {
        name: "Fixture".into(), color: "white".into(), start_at: 0, route: route.clone(),
    }, None)?;
    let lead = chess::Route { fen: route.fen, moves: route.moves[..2].to_vec() };
    let fen = chess::fen(&chess::board_at(&lead, 2)?);
    let scan = json!({"repertoire":repertoire,"color":"white","route":lead,"through":2});
    let forecast = json!({"model":"maia3-5m-1500-history-v1","gaps":[{"fen":fen,"moves":[],"probability":1.0}],"reach":{},"paths":[],"ended":0.0,"conflict":0.0,"unresolved":0.0});
    db.execute("INSERT INTO coverage_report VALUES('scan',?1,?2,?3,?4)",
        (&repertoire, coverage::revision(&db, &repertoire)?, scan.to_string(), forecast.to_string()))?;
    coverage::backfill_views(&db)?;
    let draft = Draft { report: "scan".into(), gap: 0, pgn: "1. e4 c5 (1... e5 2. Nf3) 2. Nf3".into(), anchor: None, priority_repertoire: None };
    assert!(build(&db, draft.clone()).is_err_and(|error| error.to_string().contains("Every imported branch must reach this gap")));
    let accepted = Draft { pgn: "1. e4 c5 2. Nf3".into(), ..draft };
    assert_eq!(build(&db, accepted)?.plans.len(), 1);
    Ok(())
}

#[test]
fn repeated_pasted_reply_keeps_the_transposed_route_visible() -> Result<()> {
    let authored = chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Nc3 Nf6 4. Bb5 *")?.main;
    let canonical = chess::position_id(&chess::board_at(&authored, 6)?);
    let same = chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Nc3 Nf6 4. d4 *")?.main;
    let other = chess::parse_gap_pgn("1. Nf3 Nc6 2. e4 e5 3. Nc3 Nf6 4. d4 *")?.main;
    let plan = |route| {
        catalog::prepare_opening(&catalog::OpeningInput {
            name: "Fixture".into(),
            color: "white".into(),
            route,
            start_at: 6,
        })
    };
    let saved = plan(authored.clone())?;
    let same = plan(same)?;
    let other = plan(other)?;
    let conflict = describe_conflict(
        &canonical,
        &[&same.cards[0], &other.cards[0]],
        Some(&catalog::CurrentOpeningReply {
            id: String::new(),
            version: saved.cards[0].version.clone(),
            quarantined: false,
            answers: saved.cards[0].answers.clone(),
        }),
        Some(chess::Route {
            fen: authored.fen,
            moves: authored.moves[..6].to_vec(),
        }),
    )?;
    assert_eq!(conflict.proposed.len(), 1);
    assert!(conflict.transposition);
    assert!(
        conflict.proposed[0]
            .line
            .as_deref()
            .unwrap()
            .starts_with("1. e4")
    );
    assert!(
        conflict.proposed[0]
            .alternate_line
            .as_deref()
            .unwrap()
            .starts_with("1. Nf3")
    );
    Ok(())
}

#[tokio::test]
async fn replacement_preview_and_confirmation_ignore_additive_checkpoints() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    fn without_additive_checkpoints(db: &Connection) -> Result<Vec<String>> {
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Read { table_name: "gap_batch", .. }
            | AuthAction::Insert { table_name: "gap_batch" }
            | AuthAction::Update { table_name: "gap_batch", .. }
            | AuthAction::Delete { table_name: "gap_batch" } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        crate::study_disclosure::withheld_opening_positions(db)
    }

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("replacement-without-batch.sqlite");
    let db = Database::init(&path)?;
    let (draft, choices, repertoire, position) = reply_replacement_fixture(&db)?;
    let dataset = crate::db::dataset(&db)?;
    let writer = writer::Writer::start(db, None)?;
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
    let (shutdown, _) = tokio::sync::watch::channel(false);
    let view = preview(
        path.clone(),
        slots.clone(),
        shutdown,
        Preview { draft: draft.clone(), replacements: choices.clone() },
        without_additive_checkpoints,
    )
    .await
    .map_err(|error| error.0)?
    .0;
    assert_eq!(view["replacement"]["over_budget"], false);
    let request = confirmed_replacement(draft, choices, dataset, &view)?;
    let command = request.command.clone();
    let result = replace(path.clone(), writer, slots, request, without_additive_checkpoints)
        .await
        .map_err(|error| error.0)?
        .0;
    assert_eq!(result["command"], command);
    let db = Database::read(&path)?;
    assert_eq!(receipt(&db, &command)?, Some(result));
    let saved = catalog::current_opening_reply(&db, &repertoire, &position)?.unwrap();
    assert_eq!(first_reply(&saved.answers)?, "f1c4");
    Ok(())
}

#[tokio::test]
async fn replacement_preview_rejects_equal_revisions_from_a_different_dataset() -> Result<()> {
    fn switch_database(db: &Connection) -> Result<Vec<String>> {
        let original_dataset = crate::db::dataset(db)?;
        let path = std::path::Path::new(db.path().context("Missing test database path")?);
        let replacement = path.with_extension("replacement");
        if replacement.exists() {
            std::fs::rename(replacement, path)?;
            assert_eq!(crate::db::dataset(db)?, original_dataset);
        }
        crate::study_disclosure::withheld_opening_positions(db)
    }

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("active.sqlite");
    let substitute = path.with_extension("replacement");
    let db = Database::init(&path)?;
    let (draft, choices, repertoire, _) = reply_replacement_fixture(&db)?;
    let original_dataset = crate::db::dataset(&db)?;
    let revision = coverage::revision(&db, &repertoire)?;
    let line_revision = opening_replacement::revision(&db, &repertoire)?;
    db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    drop(db);
    std::fs::copy(&path, &substitute)?;
    let copied = Database::init(&substitute)?;
    let replacement_dataset = "copied-gap-preview-dataset";
    assert_ne!(original_dataset, replacement_dataset);
    copied.execute("UPDATE metadata SET dataset=?1", [replacement_dataset])?;
    copied.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    drop(copied);

    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
    let (shutdown, _) = tokio::sync::watch::channel(false);
    let result = preview(
        path.clone(),
        slots,
        shutdown,
        Preview { draft, replacements: choices },
        switch_database,
    )
    .await;
    let current = Database::read(&path)?;
    assert_eq!(crate::db::dataset(&current)?, replacement_dataset);
    assert_eq!(coverage::revision(&current, &repertoire)?, revision);
    assert_eq!(opening_replacement::revision(&current, &repertoire)?, line_revision);
    assert!(
        matches!(result, Err(error) if error.0.is::<crate::db::DatasetMismatch>()),
        "the replacement preview must reject a different dataset even when both revisions match"
    );
    Ok(())
}

#[tokio::test]
async fn oversized_replacement_is_rejected_before_any_write() -> Result<()> {
    use std::fmt::Write;

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("oversized-replacement.sqlite");
    let db = Database::init(&path)?;
    let (mut draft, choices, repertoire, position) = reply_replacement_fixture(&db)?;
    let dataset = crate::db::dataset(&db)?;
    let route = chess::parse_gap_pgn(&draft.pgn)?.main;
    let board = chess::board_at(&route, route.moves.len())?;
    let mut moves = board.legal_moves().into_iter();
    let main = moves.next().context("Test position needs a Black reply")?;
    let mut pgn = draft.pgn.trim_end_matches('*').to_owned();
    write!(pgn, "{}", pgn_reader::SanPlus::from_move(board.clone(), main))?;
    for movement in moves {
        let mut after = board.clone();
        let reply = pgn_reader::SanPlus::from_move_and_play_unchecked(&mut after, movement);
        if let Some(continuation) = after.legal_moves().into_iter().next() {
            let continuation = pgn_reader::SanPlus::from_move(after, continuation);
            write!(pgn, " ({reply} {continuation})")?;
        }
    }
    pgn.push_str(" *");
    draft.pgn = pgn;
    db.execute_batch(
        "CREATE TRIGGER oversized_replacement_must_not_start BEFORE UPDATE OF archived ON openings
             WHEN OLD.archived=0 AND NEW.archived=1
             BEGIN SELECT RAISE(ABORT,'oversized replacement reached its first write'); END;",
    )?;
    let writer = writer::Writer::start(db, None)?;
    let app = std::sync::Arc::new(crate::Runtime::new(
        path.clone(),
        writer.clone(),
        Some(crate::uploads::Staging::start(&path)?),
    ));
    let view = crate::http_analysis::preview_gap_edit(
        State(axum::extract::FromRef::from_ref(&app)),
        Json(Preview { draft: draft.clone(), replacements: choices.clone() }),
    )
    .await
    .map_err(|error| error.0)?
    .0;
    assert_eq!(view["replacement"]["over_budget"], true);
    assert_eq!(view["replacement"]["impact"].as_array().unwrap().len(), 1);
    let request = confirmed_replacement(draft, choices, dataset, &view)?;
    let command = request.command.clone();
    let before = writer.foreground(|db| Ok(db.total_changes())).await?;
    let error = crate::http_analysis::replace_gap(
        State(axum::extract::FromRef::from_ref(&app)),
        Json(request),
    )
    .await
    .err()
    .context("An oversized replacement must be rejected")?;
    assert!(
        error.0.is::<opening_replacement::OverBudget>(),
        "expected the typed budget refusal before the first write, received: {:#}",
        error.0,
    );
    assert_eq!(writer.foreground(|db| Ok(db.total_changes())).await?, before);
    let db = Database::read(&path)?;
    assert!(receipt(&db, &command)?.is_none());
    let saved = catalog::current_opening_reply(&db, &repertoire, &position)?.unwrap();
    assert_eq!(first_reply(&saved.answers)?, "f1b5");
    Ok(())
}

fn reply_replacement_fixture(
    db: &Connection,
) -> Result<(Draft, opening_replacement::Choices, String, String)> {
    let lead = "1. e4 e5 2. Nf3 Nc6";
    let route = chess::parse_gap_pgn(&format!("{lead} 3. Bb5 *"))?.main;
    let board = chess::board_at(&route, 4)?;
    let repertoire = catalog::save_opening(
        db,
        &catalog::OpeningInput {
            name: "Saved reply".into(),
            color: "white".into(),
            route: route.clone(),
            start_at: 4,
        },
        None,
    )?;
    let draft = Draft {
        report: "replacement-scan".into(),
        gap: 0,
        pgn: format!("{lead} 3. Bc4 *"),
        anchor: None,
        priority_repertoire: None,
    };
    let scan = json!({
        "repertoire": repertoire, "color": "white",
        "route": { "fen": route.fen, "moves": [] }, "through": 5,
    });
    let forecast = json!({
        "model": "maia3-5m-1500-history-v1",
        "gaps": [{ "fen": chess::fen(&board), "moves": route.moves[..4], "probability": 1.0 }],
        "reach": {}, "paths": [], "ended": 0.0, "conflict": 0.0, "unresolved": 0.0,
    });
    db.execute(
        "INSERT INTO coverage_report VALUES (?1,?2,?3,?4,?5)",
        (&draft.report, &repertoire, coverage::revision(db, &repertoire)?,
            scan.to_string(), forecast.to_string()),
    )?;
    coverage::backfill_views(db)?;
    let position = chess::position_id(&board);
    let choices = opening_replacement::Choices::from([(position.clone(), "f1c4".into())]);
    Ok((draft, choices, repertoire, position))
}

fn confirmed_replacement(
    draft: Draft,
    choices: opening_replacement::Choices,
    dataset: String,
    view: &Value,
) -> Result<Replace> {
    let replacement = &view["replacement"];
    Ok(serde_json::from_value(json!({
        "draft": draft, "dataset": dataset, "replacements": choices,
        "command": replacement["command"], "revision": replacement["revision"],
        "line_revision": replacement["line_revision"],
    }))?)
}

#[tokio::test]
async fn preview_and_save_caro_kann_replacement_with_variations() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("fixture.db");
    let c = Database::init(&database)?;
    let lead = "1. e4 c6 2. d4 d5 3. Nc3 dxe4 4. Nxe4 Nf6 5. Nxf6+ exf6 6. Nf3 Bd6";
    let old = chess::parse_gap_pgn(&format!("{lead} 7. Bc4 O-O 8. Be3 Bg4"))?.main;
    let repertoire = catalog::save_opening(
        &c,
        &catalog::OpeningInput {
            name: "Saved continuation".into(),
            color: "black".into(),
            route: old.clone(),
            start_at: 13,
        },
        None,
    )?;
    for continuation in [
        "7. Be3 O-O 8. Be2 Re8",
        "7. Be3 O-O 8. Bd3 Re8 9. c3 Be6",
    ] {
        let route =
            chess::parse_gap_pgn(&format!("{lead} {continuation}"))?.main;
        let start_at = route.moves.len() - 1;
        catalog::save_opening(
            &c,
            &catalog::OpeningInput {
                name: "Existing reply".into(),
                color: "black".into(),
                route,
                start_at,
            },
            Some(&repertoire),
        )?;
    }
    let draft = Draft {
        report: "caro-kann-scan".into(),
        gap: 0,
        pgn: format!(
            "{lead} 7. Be3 O-O 8. Bd3 (8. Qd2 Re8) (8. Be2 Re8) (8. Bc4 Re8) \
                 8... Re8 9. Qd2 (9. O-O Be6) (9. c3 Be6) 9... Be6 \
                 10. O-O-O (10. O-O) (10. a3) (10. c4) 10... Bxa2 \
                 11. b3 (11. h4 a5) (11. c4 Na6) (11. g4 Na6) 11... Ba3#"
        ),
        anchor: None,
        priority_repertoire: None,
    };
    let incoming = chess::parse_gap_pgn(&draft.pgn)?.main;
    let anchor = chess::board_at(&incoming, 13)?;
    let scan = json!({
        "repertoire": repertoire, "color": "black",
        "route": {"fen": incoming.fen, "moves": []}, "through": 15,
    });
    let forecast = json!({
        "model": "maia3-5m-1500-history-v1",
        "gaps": [{"fen": chess::fen(&anchor), "moves": incoming.moves[..13], "probability": 1.0}],
        "reach": {}, "paths": [], "ended": 0.0, "conflict": 0.0, "unresolved": 0.0,
    });
    c.execute(
        "INSERT INTO coverage_report VALUES (?1,?2,?3,?4,?5)",
        (
            &draft.report,
            &repertoire,
            coverage::revision(&c, &repertoire)?,
            scan.to_string(),
            forecast.to_string(),
        ),
    )?;
    coverage::backfill_views(&c)?;

    let position = chess::position_id(&chess::board_at(&old, 15)?);
    let choices = opening_replacement::Choices::from([(position.clone(), "f8e8".into())]);
    let original = catalog::current_opening_reply(&c, &repertoire, &position)?.unwrap();
    c.execute("INSERT INTO learning VALUES (?1,1,1,1,2)", [&original.id])?;

    let mut old_edit = build(&c, draft.clone())?;
    assert!(stage(&mut old_edit, &choices)[0].valid);
    let old_plan = opening_replacement::plan(&c, &repertoire, "black", &choices, &old_edit.plans)?;
    assert!(!opening_authoring::replacement_fits(&c, &old_plan, catalog::ONLINE_WRITE_LIMIT)?);

    let dataset = crate::db::dataset(&c)?;
    let app = std::sync::Arc::new(crate::Runtime::new(
        database.clone(),
        writer::Writer::start(c, None)?,
        Some(crate::uploads::Staging::start(&database)?),
    ));
    let view = crate::http_analysis::preview_gap_edit(
        State(axum::extract::FromRef::from_ref(&app)),
        Json(Preview {
            draft: draft.clone(),
            replacements: choices.clone(),
        }),
    )
    .await
    .map_err(|error| error.0)?
    .0;
    assert_eq!(view["new_replies"], 10);
    assert_eq!(view["conflicts"], json!([]));
    assert_eq!(view["replacement"]["impact"].as_array().unwrap().len(), 1);
    assert_eq!(view["replacement"]["over_budget"], false);

    let confirmation = json!({
        "draft": draft, "dataset": dataset, "replacements": choices,
        "command": view["replacement"]["command"], "revision": view["replacement"]["revision"],
        "line_revision": view["replacement"]["line_revision"],
    });
    let save = || {
        crate::http_analysis::replace_gap(
            State(axum::extract::FromRef::from_ref(&app)),
            Json(serde_json::from_value(confirmation.clone()).unwrap()),
        )
    };
    let db = Connection::open(&database)?;
    let learning_count = || db.query_row("SELECT count(*) FROM learning", [], |row| row.get::<_, u64>(0));
    let original_learning_count = learning_count()?;
    let original_revision = coverage::revision(&db, &repertoire)?;
    let queued = || db.query_row(
        "SELECT active FROM prepared_queue WHERE card_id=?1",
        [&original.id],
        |row| row.get::<_, bool>(0),
    );
    let original_queued = queued()?;
    db.execute_batch(
        "CREATE TABLE fixture_write_overrun(n INTEGER);
             CREATE TRIGGER fixture_write_overrun AFTER INSERT ON gap_save_receipt BEGIN
                 INSERT INTO fixture_write_overrun
                 WITH RECURSIVE rows(n) AS (VALUES(1) UNION ALL SELECT n + 1 FROM rows WHERE n < 257)
                 SELECT n FROM rows;
             END;",
    )?;
    let rejected = save().await;
    assert!(matches!(rejected, Err(error) if error.0.is::<opening_replacement::OverBudget>()));
    let after = catalog::current_opening_reply(&db, &repertoire, &position)?.unwrap();
    assert_eq!(after.id, original.id);
    assert_eq!(queued()?, original_queued);
    assert_eq!(coverage::revision(&db, &repertoire)?, original_revision);
    assert!(receipt(&db, view["replacement"]["command"].as_str().unwrap())?.is_none());

    db.execute_batch("DROP TRIGGER fixture_write_overrun; DROP TABLE fixture_write_overrun")?;
    let accepted = save().await.map_err(|error| error.0)?.0;
    assert!(!queued()?);
    assert_eq!(learning_count()?, original_learning_count);
    assert_eq!(db.query_row("SELECT due_at FROM learning WHERE card_id = ?1", [&original.id], |row| row.get::<_, i64>(0))?, 2);
    let data_version = || db.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0));
    let accepted_version = data_version()?;
    assert_eq!(accepted, save().await.map_err(|error| error.0)?.0);
    assert_eq!(data_version()?, accepted_version);

    let reply = catalog::current_opening_reply(&db, &repertoire, &position)?.unwrap();
    assert_eq!(first_reply(&reply.answers)?, "f8e8");
    for row in view["responses"].as_array().unwrap() {
        let position = row["position"].as_str().unwrap();
        let current = catalog::current_opening_reply(&db, &repertoire, position)?.unwrap();
        assert_eq!(first_reply(&current.answers)?, row["move"].as_str().unwrap());
    }
    Ok(())
}

#[tokio::test]
async fn preview_and_replace_transposed_reply_preserves_history_and_replays() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("fixture.db");
    let mut c = Database::init(&database)?;
    let main = |pgn| Ok::<_, anyhow::Error>(chess::parse_gap_pgn(pgn)?.main);
    let original = main("1. e4 e5 2. Nf3 Nc6 3. Nc3 Nf6 4. Bb5 a6 5. Bxc6 *")?;
    let repertoire = catalog::save_opening(
        &c,
        &catalog::OpeningInput {
            name: "Old line".into(),
            color: "white".into(),
            route: original.clone(),
            start_at: 0,
        },
        None,
    )?;
    let sibling = main("1. e4 e5 2. Nf3 Nc6 3. Nc3 Nf6 4. Bb5 h6 5. a3 *")?;
    let sibling = catalog::save_opening(
        &c,
        &catalog::OpeningInput {
            name: "Retained suffix".into(),
            color: "white".into(),
            route: sibling,
            start_at: 0,
        },
        Some(&repertoire),
    )?;
    let independent = chess::Route {
        fen: chess::fen(&chess::board_at(&original, 8)?),
        moves: vec!["b5c6".into()],
    };
    catalog::save_opening(
        &c,
        &catalog::OpeningInput {
            name: "Same reply from a separate setup".into(),
            color: "white".into(),
            route: independent.clone(),
            start_at: 0,
        },
        Some(&repertoire),
    )?;
    let context_only = catalog::save_opening(
        &c,
        &catalog::OpeningInput {
            name: "Historical lead-in only".into(),
            color: "white".into(),
            route: original.clone(),
            start_at: 8,
        },
        Some(&repertoire),
    )?;
    let old_position = chess::position_id(&chess::board_at(&original, 6)?);
    let old_id: String = c.query_row(
        "SELECT id FROM cards WHERE position_id=?1 AND repertoire_id=?2",
        (&old_position, &repertoire),
        |row| row.get(0),
    )?;
    c.execute("INSERT INTO learning VALUES (?1,1,1,1,2)", [&old_id])?;
    // A historical accepted answer remains immutable after authoring changes.
    let receipt = serde_json::to_string(&crate::study::AnswerReceipt::Versioned {
        v1: crate::study::AnswerResultV1 {
            feedback_title: None,
            action: crate::study::AnswerAction::Play("f1b5".into()),
            rating: crate::learning::Rating::Good,
            repeat: crate::study::RepeatDisposition::None,
            answers: vec!["f1b5".into()],
        },
    })?;
    let attempt: i64 = c.query_row("INSERT INTO attempts(card_id,issued_answers,result) VALUES(?1,json_array('f1b5'),?2) RETURNING id", (&old_id,receipt), |row| row.get(0))?;
    let dataset = crate::db::dataset(&c)?;
    let draft = Draft {
        report: "scan".into(),
        gap: 0,
        pgn: "1. Nf3 Nc6 2. e4 e5 3. Nc3 Nf6 4. d4 *".into(),
        anchor: None,
        priority_repertoire: None,
    };
    let route = main(&draft.pgn)?;
    let anchor = chess::board_at(&route, 2)?;
    let scan = json!({"repertoire":repertoire,"color":"white","route":{"fen":chess::fen(&chess::position("")?),"moves":[]},"through":6});
    let forecast = json!({"model":"maia3-5m-1500-history-v1","gaps":[{"fen":chess::fen(&anchor),"moves":["g1f3","b8c6"],"probability":1.0}],"reach":{},"paths":[],"ended":0.0,"conflict":0.0,"unresolved":0.0});
    c.execute(
        "INSERT INTO coverage_report VALUES (?1,?2,?3,?4,?5)",
        (
            &draft.report,
            &repertoire,
            coverage::revision(&c, &repertoire)?,
            scan.to_string(),
            forecast.to_string(),
        ),
    )?;
    coverage::backfill_views(&c)?;
    let cancelled_draft = draft.clone();
    let cancelled = prepare_gap(
        database.clone(),
        &std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
        preparation_deadline(),
        None,
        move |snapshot, stopped| {
            use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
            use std::{cell::Cell, sync::{Arc, atomic::{AtomicBool, Ordering}}};

            let searching = Arc::new(AtomicBool::new(false));
            let observed = searching.clone();
            snapshot.authorizer(Some(move |event: AuthContext<'_>| {
                if matches!(event.action, AuthAction::Read {
                    table_name: "active_opening_routes", column_name: "start_at",
                }) {
                    observed.store(true, Ordering::Relaxed);
                }
                Authorization::Allow
            }));
            let checks = Cell::new(0);
            let cancelled = || {
                if searching.load(Ordering::Relaxed) {
                    checks.set(checks.get() + 1);
                }
                // Cancel during the saved-route replay. A post-search
                // conflict check alone cannot reach this checkpoint.
                stopped() || checks.get() >= 3
            };
            build_until(snapshot, cancelled_draft, &cancelled).map(|_| ())
        },
    ).await;
    assert!(
        matches!(cancelled, Err(error) if error.0.is::<writer::Unavailable>()),
        "Gap preparation did not stop during saved-route replay"
    );
    let candidate = build(&c, draft.clone())?;
    assert_eq!(candidate.conflicts.len(), 1);
    assert!(candidate.conflicts[&old_position].transposition);
    assert_eq!(
        candidate.conflicts[&old_position]
            .saved
            .as_ref()
            .unwrap()
            .reply,
        "4. Bb5"
    );
    let unrelated = serde_json::to_string(&main("1. e4 *")?)?;
    c.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<2000)
             INSERT INTO openings(id,repertoire_id,name,color,route,start_at)
             SELECT printf('!fixture-%04d',i),?1,'Other line','white',?2,0 FROM n",
        (&repertoire, unrelated),
    )?;
    let limited = build(&c, draft.clone())?;
    let from_record = &limited.conflicts[&old_position];
    assert!(from_record.saved_route_limited);
    assert!(from_record.saved_route_recorded);
    assert!(from_record.transposition);
    assert_eq!(
        from_record.saved.as_ref().unwrap().line,
        candidate.conflicts[&old_position]
            .saved
            .as_ref()
            .unwrap()
            .line
    );
    c.execute(
        "UPDATE openings SET archived=1 WHERE id GLOB '!fixture-*'",
        [],
    )?;

    let clean = build(
        &c,
        Draft {
            pgn: draft.pgn.replace("4. d4", "4. Bb5"),
            ..draft.clone()
        },
    )?;
    assert!(!clean.has_conflicts);
    assert_eq!(clean.preview["new_replies"], 1);

    let alternatives = build(
        &c,
        Draft {
            pgn: draft.pgn.replace("4. d4", "4. d4 (4. Bc4)"),
            ..draft.clone()
        },
    )?;
    assert_eq!(alternatives.conflicts[&old_position].proposed.len(), 2);

    let choices = opening_replacement::Choices::from([(old_position.clone(), "d2d4".into())]);
    let replacement_input = Preview { draft: draft.clone(), replacements: choices.clone() };
    let cancelled = prepare_gap(
        database.clone(),
        &std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
        preparation_deadline(),
        None,
        move |snapshot, stopped| {
            use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
            use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

            let mut edit = build_until(snapshot, replacement_input.draft.clone(), stopped)?;
            assert!(stage(&mut edit, &replacement_input.replacements)[0].valid);
            let reading_sources = Arc::new(AtomicBool::new(false));
            let observed = reading_sources.clone();
            snapshot.authorizer(Some(move |event: AuthContext<'_>| {
                if matches!(event.action, AuthAction::Read {
                    table_name: "authored_openings", column_name: "start_at",
                }) {
                    observed.store(true, Ordering::Relaxed);
                }
                Authorization::Allow
            }));
            let cancelled = || stopped() || reading_sources.load(Ordering::Relaxed);
            plan_replacement(snapshot, &replacement_input, &edit, &cancelled).map(|_| ())
        },
    ).await;
    assert!(
        matches!(cancelled, Err(error) if error.0.is::<writer::Unavailable>()),
        "Gap preparation did not stop during replacement source capture"
    );

    let mut edition = build(&c, draft.clone())?;
    assert!(stage(&mut edition, &choices)[0].valid);
    let inline = opening_replacement::plan(&c, &repertoire, "white", &choices, &edition.plans)?;
    assert!(!opening_authoring::replacement_fits(&c, &inline, catalog::ONLINE_WRITE_LIMIT)?);
    let replacement = plan_replacement(
        &c,
        &Preview { draft: draft.clone(), replacements: choices.clone() },
        &edition,
        &|| false,
    )?;
    assert_eq!(replacement.impact.len(), 2);
    assert!(opening_authoring::replacement_fits(
        &c,
        &replacement,
        catalog::ONLINE_WRITE_LIMIT
    )?);
    let before = edition.revision;
    edition.command = replacement_id(&draft, &choices, before, replacement.line_revision)?;
    let confirmation = json!({"draft":draft,"dataset":dataset,"replacements":choices,"command":edition.command,"revision":before,"line_revision":replacement.line_revision});

    let line_revision = opening_replacement::revision(&c, &repertoire)?;
    let equivalent = catalog::save_opening(
        &c,
        &catalog::OpeningInput {
            name: "Same route under a different title".into(),
            color: "white".into(),
            route: original.clone(),
            start_at: 0,
        },
        Some(&repertoire),
    )?;
    assert_eq!(equivalent, repertoire);
    assert_eq!(
        opening_replacement::revision(&c, &repertoire)?,
        line_revision
    );
    let other = catalog::save_opening(
        &c,
        &catalog::OpeningInput {
            name: "Continue from a different authoring ply".into(),
            color: "white".into(),
            route: original.clone(),
            start_at: 2,
        },
        Some(&repertoire),
    )?;
    assert_ne!(other, repertoire);
    assert!(
        commit_replacement(&mut c, edition, replacement, |_| Ok(()))
            .unwrap_err()
            .is::<Stale>()
    );
    assert_eq!(coverage::revision(&c, &repertoire)?, before);

    let writer = writer::Writer::start(c, None)?;
    let app = std::sync::Arc::new(crate::Runtime::new(
        database.clone(), writer.clone(),
        Some(crate::uploads::Staging::start(&database)?),
    ));
    let request = |value: Value| serde_json::from_value::<Replace>(value).unwrap();
    let old = crate::http_analysis::replace_gap(
        State(axum::extract::FromRef::from_ref(&app)),
        Json(request(confirmation.clone())),
    )
    .await;
    assert!(old.err().unwrap().0.is::<Stale>());
    let view = crate::http_analysis::preview_gap_edit(
        State(axum::extract::FromRef::from_ref(&app)),
        Json(Preview {
            draft: draft.clone(),
            replacements: choices.clone(),
        }),
    )
    .await
    .map_err(|e| e.0)?
    .0;
    assert_eq!(view["replacement"]["impact"].as_array().unwrap().len(), 3);
    let confirmed = json!({"draft":draft,"dataset":dataset,"replacements":choices,"command":view["replacement"]["command"],"revision":view["replacement"]["revision"],"line_revision":view["replacement"]["line_revision"]});
    let sibling_route = main("1. e4 e5 2. Nf3 Nc6 3. Nc3 Nf6 4. Bb5 h6")?;
    let protected = chess::Route {
        fen: chess::fen(&chess::board_at(&sibling_route, 8)?),
        moves: vec!["a2a3".into()],
    };
    let race = protect_at_writer_claim(&writer, protected, false, crate::http_analysis::replace_gap(
        State(axum::extract::FromRef::from_ref(&app)),
        Json(request(confirmed.clone())),
    )).await?;
    assert!(matches!(race, Err(error) if error.0.is::<crate::study_disclosure::OpeningAnswerWithheld>()),
        "the writer must recheck a newly protected sibling route before replacement");
    let refused = crate::http_analysis::replace_gap(
        State(axum::extract::FromRef::from_ref(&app)),
        Json(request(confirmed.clone())),
    ).await;
    assert!(matches!(refused, Err(error) if error.0.is::<crate::study_disclosure::OpeningAnswerWithheld>()),
        "preparation must withhold an impacted branch beyond the selected conflict route");
    let snapshot = Database::read(&database)?;
    assert_eq!(coverage::revision(&snapshot, &repertoire)?, before);
    assert!(opening_replacement::receipt(&snapshot, confirmed["command"].as_str().unwrap())?.is_none());
    drop(snapshot);
    writer.foreground(|c| crate::study_store::issue(c, None)).await?;

    let first = crate::http_analysis::replace_gap(
        State(axum::extract::FromRef::from_ref(&app)),
        Json(request(confirmed.clone())),
    )
    .await
    .map_err(|e| e.0)?
    .0;
    let retry = crate::http_analysis::replace_gap(
        State(axum::extract::FromRef::from_ref(&app)),
        Json(request(confirmed)),
    )
    .await
    .map_err(|e| e.0)?
    .0;
    assert_eq!(first, retry);
    let mut c = Database::open(&database)?;
    for id in [&repertoire, &other, &sibling] {
        assert!(
            c.query_row("SELECT archived FROM openings WHERE id=?1", [id], |row| row
                .get::<_, bool>(0))?
        );
    }
    assert_eq!(
        c.query_row(
            "SELECT count(*) FROM openings WHERE archived=0",
            [],
            |row| row.get::<_, usize>(0)
        )?,
        6
    );
    assert_eq!(
        catalog::current_opening_reply(&c, &repertoire, &old_position)?
            .unwrap()
            .answers,
        r#"["d2d4"]"#
    );
    assert!(c.query_row(
        "SELECT opening_retired FROM cards WHERE id=?1",
        [&old_id],
        |row| row.get::<_, bool>(0)
    )?);
    assert_eq!(
        c.query_row(
            "SELECT due_at FROM learning WHERE card_id=?1",
            [&old_id],
            |row| row.get::<_, i64>(0)
        )?,
        2
    );
    let surviving_position = chess::position_id(&chess::position(&independent.fen)?);
    let surviving =
        catalog::current_opening_reply(&c, &repertoire, &surviving_position)?.unwrap();
    assert_eq!(surviving.answers, r#"["b5c6"]"#);
    let routes = catalog::reply_contexts(
        &c,
        &repertoire,
        "white",
        BTreeMap::from([(surviving_position.clone(), surviving.version)]),
    )?;
    let surviving_route = &routes.routes[&surviving_position];
    assert_eq!(
        chess::position_id(&chess::board_at(
            surviving_route,
            surviving_route.moves.len()
        )?),
        surviving_position
    );
    assert!(!c.query_row(
        "SELECT archived FROM openings WHERE id=?1",
        [&context_only],
        |row| row.get::<_, bool>(0)
    )?);
    let input = json!({"dataset":dataset,"attempt":attempt,"played":"f1b5"});
    let intent: crate::study::AnswerWire = serde_json::from_value(input)?;
    let before = c.total_changes();
    let study = crate::review::answer(&mut c, intent.into())?;
    assert_eq!(serde_json::to_value(study)?["rating"], "Good");
    assert_eq!(c.total_changes(), before);
    Ok(())
}

#[test]
fn predecessor_gap_resume_only_reads_its_checkpoint_and_owned_catalog_fact() {
    let (_, tail) = include_str!("../gap_edit.rs")
        .split_once("fn predecessor_prefix(")
        .unwrap();
    let (predecessor, _) = tail.split_once("fn checkpoint(").unwrap();
    let compact: String = predecessor.chars().filter(|ch| !ch.is_whitespace()).collect();
    let methods: Vec<_> = compact
        .match_indices('.')
        .filter_map(|(offset, _)| {
            let suffix = &compact[offset + 1..];
            let end = suffix.find(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')?;
            (end != 0 && suffix[end..].starts_with('(')).then_some(&suffix[..end])
        })
        .collect();
    assert_eq!(methods, ["query_row", "get", "optional", "len", "iter", "map", "collect"]);
    // The only Connection uses are its declaration, the addressed
    // checkpoint read, and the call into the Catalog owner.
    let connection_mentions = predecessor
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
        .filter(|token| *token == "db")
        .count();
    assert_eq!(connection_mentions, 3);
    assert!(compact.contains(
        "db.query_row(\"SELECTlineFROMgap_batchWHEREcommand=?1ANDresolved_linesISNULL\",[&edit.command],"
    ));
    assert!(compact.contains("catalog::retained_gap_line_id(db,plan,&edit.repertoire)"));
}

#[test]
fn batch_checkpoint_and_receipt_follow_committed_opening_rows() -> Result<()> {
    let directory =
        std::env::temp_dir().join(format!("tempo-gap-{:x}", rand::random::<u128>()));
    std::fs::create_dir(&directory)?;
    let result = (|| {
        test_checkpoints(&directory.join("active.db"), RetainedLine::Active)?;
        test_checkpoints(&directory.join("archived.db"), RetainedLine::Archived)?;
        test_checkpoints(&directory.join("aliased.db"), RetainedLine::Aliased)
    })();
    std::fs::remove_dir_all(directory)?;
    result
}

#[test]
fn preview_batches_restored_replies_and_resumes_after_checkpoint() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("restore.db");
    let mut db = Database::init(&path)?;
    let pgn = "1. Nf3 d5 2. Ng5 Nd7 3. a3 f5 4. Ra2 Ngf6 5. h4 e6 6. Rh3 e5 7. a4 h5 8. Ne4 Ke7 9. g3 Ng4 10. Nd6 f4 11. d4 a5 12. Ra1 e4 13. b4 Rh7 14. Ne8 b6 15. Ba3 g5 *";
    let line = catalog::OpeningInput {
        name: "Saved opening".into(),
        color: "white".into(),
        start_at: 0,
        route: chess::parse_gap_pgn(pgn)?.main,
    };
    let repertoire = catalog::save_opening(&db, &line, None)?;
    // A previously replaced route with fifteen retained, retired replies.
    db.execute("UPDATE openings SET archived=1 WHERE id=?1", [&repertoire])?;
    assert_eq!(
        db.execute(
            "UPDATE cards SET opening_retired=1 WHERE repertoire_id=?1",
            [&repertoire]
        )?,
        15
    );
    let fen = chess::fen(&chess::position("")?);
    let scan = json!({"repertoire":repertoire,"color":"white","route":{"fen":fen,"moves":[]},"through":1});
    let forecast = json!({"model":"maia3-5m-1500-history-v1","gaps":[{"fen":fen,"moves":[],"probability":1.0}],"reach":{},"paths":[],"ended":0.0,"conflict":0.0,"unresolved":0.0});
    db.execute(
        "INSERT INTO coverage_report VALUES('scan',?1,?2,?3,?4)",
        (
            &repertoire,
            coverage::revision(&db, &repertoire)?,
            scan.to_string(),
            forecast.to_string(),
        ),
    )?;
    coverage::backfill_views(&db)?;
    let draft = Draft {
        report: "scan".into(),
        gap: 0,
        pgn: pgn.into(),
        anchor: None,
        priority_repertoire: None,
    };
    let edit = build(&db, draft.clone())?;
    assert!(
        edit.batched,
        "Restoration must enter the bounded batch path"
    );
    let before = db.total_changes();
    assert!(batch_turn(&mut db, &edit, &[], |_| Ok(()))?.is_none());
    assert!(db.total_changes() - before <= catalog::ONLINE_WRITE_LIMIT as u64);
    let initial = checkpoint(&db, &edit, &[])?.unwrap();
    assert!((1..15).contains(&initial.card));
    drop(db);
    {
        let db = Database::init(&path)?;
        let resumed = build(&db, draft.clone())?;
        let command = resumed.command.clone();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        let _entered = runtime.enter();
        let writer = writer::Writer::start(db, None)?;
        let expired = apply_batches(&writer, &path, resumed, std::time::Instant::now(), |_| Ok(()));
        assert!(expired.unwrap_err().is::<writer::Unavailable>());
        let db = Database::read(&path)?;
        let retained = build(&db, draft.clone())?;
        assert_eq!(checkpoint(&db, &retained, &[])?.unwrap().card, initial.card);
        assert!(receipt(&db, &command)?.is_none());
    }
    let mut db = Database::init(&path)?;
    let resumed = build(&db, draft)?;
    let receipt = loop {
        let before = db.total_changes();
        let prior = checkpoint(&db, &resumed, &[])?.unwrap().card;
        let outcome = batch_turn(&mut db, &resumed, &[], |_| Ok(()))?;
        assert!(db.total_changes() - before <= catalog::ONLINE_WRITE_LIMIT as u64);
        if let Some(receipt) = outcome {
            break receipt;
        }
        assert!(checkpoint(&db, &resumed, &[])?.unwrap().card > prior);
    };
    let before = db.total_changes();
    assert_eq!(batch_turn(&mut db, &resumed, &[], |_| Ok(()))?, Some(receipt));
    assert_eq!(db.total_changes(), before);
    Ok(())
}

#[test]
fn large_gap_batch_keeps_projection_writes_inside_each_turn() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut db = Database::init(&temp.path().join("batch.sqlite3"))?;
    let opening = |fen: &str, moves: &str| catalog::OpeningInput {
        name: "Fixture".into(),
        color: "white".into(),
        route: chess::Route {
            fen: fen.into(),
            moves: moves.split_whitespace().map(str::to_owned).collect(),
        },
        start_at: 0,
    };
    let repertoire = catalog::save_opening(
        &db,
        &opening(
            "rnbqkbnr/pppp1ppp/8/4p3/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2",
            "g1f3",
        ),
        None,
    )?;
    let plan = catalog::prepare_opening(&opening(
        "",
        "g1f3 d7d5 f3g5 b8d7 a2a3 f7f5 a1a2 g8f6 h2h4 e7e6 h1h3 e6e5 a3a4 h7h5 g5e4
             e8e7 g2g3 f6g4 e4d6 f5f4 d2d4 a7a5 a2a1 e5e4 b2b4 h8h7 d6e8 b7b6 c1a3 g7g5
             c2c3 a8a7 e2e3 c8b7 f1a6 h7h6 e1d2 g4f6 a3c1 d7e5 d2e1 e5c6 b1a3 e7e6 c1b2
             f6d7 d1d3 f8g7 a1c1 c6b8 c1d1 d7e5 e1d2 e5f3 d2c2 b6b5 h3h1 e6f5 h1h2 g7f6
             a3b1 f6h8 b2a1 d8f6 b1d2 f6g6 e8f6 c7c5 d1c1 a7a8 h2g2 f3g1 f6h7 b8d7 d3e2
             g6b6 c1b1 c5c4 e2d3 g5g4 c2d1 f4f3 b1c1 d7f6 d2b3 b6d6 g2h2 h8g7 h7f8 g7h8
             f8e6 h6h7",
    ))?;
    let baseline = db.total_changes();
    assert!(
        catalog::apply_opening(&db, &plan, Some(&repertoire), true)
            .unwrap_err()
            .is::<catalog::OverBudget>()
    );
    assert_eq!(db.total_changes(), baseline);
    let edit = Edit {
        dataset: crate::db::dataset(&db)?,
        revision: coverage::revision(&db, &repertoire)?,
        repertoire,
        command: "large-batch".into(),
        plans: vec![plan],
        batched: true,
        has_conflicts: false,
        preview: Value::Null,
        anchor: String::new(),
        revalidated_scope: false,
        priority_line_revision: None,
            priority_basis: None,
        recorded_moves: None,
        conflicts: BTreeMap::new(),
    };
    // BEFORE INSERT also sees attempts suppressed by ON CONFLICT. A
    // total_changes check alone cannot detect replaying a staged prefix.
    db.execute_batch(
        "CREATE TEMP TRIGGER reject_repeated_edge BEFORE INSERT ON main.opening_line_edge
             WHEN EXISTS(SELECT 1 FROM opening_line_edge
                         WHERE (line,generation,ply)=(NEW.line,NEW.generation,NEW.ply))
             BEGIN SELECT RAISE(ABORT, 'reinserted a staged position edge'); END;"
    )?;
    let mut turns = Vec::new();
    let mut checkpoints = Vec::new();
    let receipt = loop {
        let before = db.total_changes();
        let outcome = batch_turn(&mut db, &edit, &[], |_| Ok(()))?;
        turns.push(db.total_changes() - before);
        if let Some(receipt) = outcome {
            break receipt;
        }
        checkpoints.push(checkpoint(&db, &edit, &[])?.unwrap().card);
    };
    assert_eq!(checkpoints, [2, 15, 28, 41], "writes per turn: {turns:?}");
    assert_eq!(turns, [113, 118, 118, 118, 53]);
    assert!(
        turns
            .into_iter()
            .all(|writes| writes <= catalog::ONLINE_WRITE_LIMIT as u64)
    );
    let before = db.total_changes();
    assert_eq!(batch_turn(&mut db, &edit, &[], |_| Ok(()))?, Some(receipt));
    assert_eq!(db.total_changes(), before);

    // Ordinary publication must continue an incomplete checkpoint too.
    let partial = catalog::prepare_opening(&opening("", "g1f3 g8f6 g2g3"))?;
    let (id, _) = catalog::opening_destination(&db, &partial, Some(&edit.repertoire))?;
    let tx = db.transaction()?;
    assert!(crate::opening_edges::reserve(&tx, &edit.repertoire, &partial.color, &id)?);
    crate::opening_edges::write(&tx, &edit.repertoire, &partial.color, &id, &partial.edges[..2], 0)?;
    assert_eq!(catalog::apply_opening(&tx, &partial, Some(&edit.repertoire), true)?, id);
    assert_eq!(crate::opening_edges::count(&tx, &edit.repertoire, &partial.color, &id)?, partial.edges.len());
    tx.commit()?;
    Ok(())
}

#[test]
fn schema43_partial_first_line_preserves_progress_and_indexes_prefix_on_resume() -> Result<()> {
    for stale in [true, false] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("gap.db");
        let old = Database::predecessor(&path, 43)?;
        let source = catalog::OpeningInput {
            name: "Knights".into(),
            color: "white".into(),
            start_at: 0,
            route: chess::Route {
                fen: String::new(),
                moves: vec!["g1f3".into()],
            },
        };
        let repertoire = catalog::save_opening(&old, &source, None)?;
        let initial_revision = coverage::revision(&old, &repertoire)?;
        let plan = catalog::prepare_opening(&catalog::OpeningInput {
            route: chess::Route {
                fen: String::new(),
                moves: ["g1f3", "g8f6", "f3g1", "f6g8"]
                    .into_iter()
                    .cycle()
                    .take(52)
                    .map(String::from)
                    .collect(),
            },
            ..source
        })?;
        // These are the persisted effects of the first schema-43 writer
        // turn: 24 accepted replies, a checkpoint, and no published line.
        for card in &plan.cards[..24] {
            old.execute("INSERT OR IGNORE INTO cards(id,kind,title,color,fen,position_id,answers,repertoire_id,answer_version,context)
                    VALUES(?1,'opening','Knights','white',?2,?3,?4,?5,?6,?7)",
                (&card.id(&repertoire),&card.fen,&card.position,&card.answers,&repertoire,&card.version,&card.context))?;
        }
        let confirmed = coverage::revision(&old, &repertoire)?;
        old.execute(
            "INSERT INTO gap_batch(command,revision,line,card,total,resolved_lines)
                        VALUES('pending',?1,0,24,1,'[]')",
            [confirmed],
        )?;
        drop(old);
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        let edit = Edit {
            dataset: crate::db::dataset(&db)?,
            repertoire,
            revision: initial_revision,
            command: "pending".into(),
            plans: vec![plan],
            batched: true,
            has_conflicts: false,
            preview: Value::Null,
            anchor: String::new(),
            revalidated_scope: false,
            priority_line_revision: None,
            priority_basis: None,
            recorded_moves: None,
            conflicts: BTreeMap::new(),
        };
        let progress = checkpoint(&db, &edit, &[])?.unwrap();
        assert_eq!((progress.line, progress.card, progress.indexed), (0, 24, 0));
        if stale {
            catalog::save_opening(
                &db,
                &catalog::OpeningInput {
                    name: "Elsewhere".into(),
                    color: "white".into(),
                    start_at: 0,
                    route: chess::Route {
                        fen: String::new(),
                        moves: ["g1f3", "d7d5", "d2d4"].map(String::from).to_vec(),
                    },
                },
                Some(&edit.repertoire),
            )?;
            let before = db.total_changes();
            let failure = batch_turn(&mut db, &edit, &[], |_| Ok(())).unwrap_err();
            let interrupted = failure.downcast_ref::<Interrupted>().unwrap();
            assert_eq!(
                (interrupted.0, interrupted.1),
                (0, confirmed - initial_revision)
            );
            assert_eq!(db.total_changes(), before);
        } else {
            assert!(batch_turn(&mut db, &edit, &[], |_| Ok(()))?.is_none());
            assert_eq!(coverage::revision(&db, &edit.repertoire)?, confirmed);
            let indexed = checkpoint(&db, &edit, &[])?.unwrap();
            assert_eq!((indexed.line, indexed.card, indexed.indexed), (0, 24, 24));
            let accepted = batch_turn(&mut db, &edit, &[], |_| Ok(()))?.unwrap();
            let line = accepted["lines"][0].as_str().unwrap();
            for card in &edit.plans[0].cards {
                assert!(db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM opening_reply_line WHERE card=?1 AND line=?2)",
                    (card.id(&edit.repertoire), line),
                    |row| row.get::<_, bool>(0)
                )?);
            }
            assert_eq!(batch_turn(&mut db, &edit, &[], |_| Ok(()))?, Some(accepted));
        }
    }
    Ok(())
}

enum RetainedLine {
    Active,
    Archived,
    Aliased,
}

fn test_checkpoints(path: &std::path::Path, retained: RetainedLine) -> Result<()> {
    let previous = Database::predecessor(path, 43)?;
    let opening = |name: &str, moves: &[&str]| catalog::OpeningInput {
        name: name.into(),
        color: "white".into(),
        route: chess::Route {
            fen: String::new(),
            moves: moves.iter().map(|m| (*m).into()).collect(),
        },
        start_at: 0,
    };
    let repertoire = catalog::save_opening(&previous, &opening("Original", &["e2e4"]), None)?;
    let dataset = crate::db::dataset(&previous)?;
    let revision = coverage::revision(&previous, &repertoire)?;
    let make_edit = || -> Result<Edit> {
        Ok(Edit {
            dataset: dataset.clone(),
            revision,
            repertoire: repertoire.clone(),
            command: "fixture".into(),
            plans: vec![
                catalog::prepare_opening(&opening("First", &["e2e4", "e7e5", "g1f3"]))?,
                catalog::prepare_opening(&opening("Second", &["e2e4", "c7c5", "g1f3"]))?,
            ],
            batched: true,
            has_conflicts: false,
            preview: Value::Null,
            anchor: String::new(),
            revalidated_scope: false,
            priority_line_revision: None,
            priority_basis: None,
            recorded_moves: None,
            conflicts: BTreeMap::new(),
        })
    };
    let edit = make_edit()?;
    // The predecessor persisted the first finished line and a cursor
    // without a list of accepted line IDs.
    let current_id =
        catalog::apply_opening(&previous, &edit.plans[0], Some(&edit.repertoire), true)?;
    let predecessor_id = catalog::legacy_opening_id(&edit.plans[0], Some(&edit.repertoire));
    assert_ne!(current_id, predecessor_id);
    let archived = matches!(retained, RetainedLine::Archived);
    let alias_of = if matches!(retained, RetainedLine::Aliased) {
        // Historical consolidation keeps the exact completed ID as an
        // alias. The representative is deliberately a different row.
        previous.execute(
            "INSERT INTO openings(id,repertoire_id,name,color,route,start_at,line_key,canonical_route,alias_of)
                 SELECT ?1,repertoire_id,name,color,route,start_at,line_key,canonical_route,id
                 FROM openings WHERE id=?2",
            (&predecessor_id, &current_id),
        )?;
        Some(current_id)
    } else {
        previous.execute(
            "UPDATE openings SET id=?1,archived=?2 WHERE id=?3",
            (&predecessor_id, archived, current_id),
        )?;
        None
    };
    let retained_revision = coverage::revision(&previous, &edit.repertoire)?;
    previous.execute(
        "INSERT INTO gap_batch(command,revision,line,card,total,resolved_lines)
             VALUES(?1,?2,1,0,2,NULL)",
        (
            &edit.command,
            retained_revision,
        ),
    )?;
    drop(previous);
    Database::migrate_games(path)?;
    let c = Database::init(path)?;
    assert_eq!(
        c.query_row(
            "SELECT archived,alias_of FROM openings WHERE id=?1",
            [&predecessor_id],
            |row| Ok((row.get::<_, bool>(0)?, row.get::<_, Option<String>>(1)?)),
        )?,
        (archived, alias_of)
    );
    assert!(receipt(&c, &edit.command)?.is_none());
    assert_eq!(
        predecessor_prefix(&c, &edit)?.as_slice(),
        std::slice::from_ref(&predecessor_id)
    );
    let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(5);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_time()
        .build()?;
    let _enter = runtime.enter();
    let (_stop, stopping) = tokio::sync::watch::channel(false);
    let start_writer = || {
        crate::writer::Writer::start_joinable(Database::open(path)?, None, stopping.clone())
    };
    let (writer, thread) = start_writer()?;
    c.execute_batch(
        "CREATE TRIGGER reject_gap_receipt BEFORE INSERT ON gap_save_receipt
            BEGIN SELECT RAISE(ABORT, 'interrupted'); END;",
    )?;
    let error = apply_batches(&writer, path, make_edit()?, deadline(), |_| Ok(())).unwrap_err();
    assert!(error.to_string().contains("interrupted"));
    assert_eq!(checkpoint(&c, &edit, &[predecessor_id.clone()])?.unwrap().line, 1);
    assert_eq!(coverage::revision(&c, &edit.repertoire)?, retained_revision);
    c.execute_batch("DROP TRIGGER reject_gap_receipt;")?;
    writer.close();
    thread.join().expect("predecessor fixture writer")?;
    let (writer, thread) = start_writer()?;
    let accepted = apply_batches(&writer, path, make_edit()?, deadline(), |_| Ok(()))?;
    assert_eq!(accepted["lines"][0], predecessor_id);
    let persisted_suffix: String =
        c.query_row("SELECT id FROM openings WHERE name='Second'", [], |r| {
            r.get(0)
        })?;
    assert_eq!(accepted["lines"][1], persisted_suffix);
    assert_eq!(receipt(&c, &edit.command)?, Some(accepted.clone()));
    assert!(checkpoint(&c, &edit, &[])?.is_none());
    assert_eq!(apply_batches(&writer, path, make_edit()?, deadline(), |_| Ok(()))?, accepted);
    assert_eq!(coverage::revision(&c, &edit.repertoire)?, retained_revision + 1);
    writer.close();
    thread.join().expect("reopened fixture writer")?;
    Ok(())
}
