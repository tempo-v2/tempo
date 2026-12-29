mod disclosure;

fn read(db: &mut Connection, query: Query) -> Result<Value> {
    super::read(&db.transaction()?, &[], query)
}
use super::*;

fn save_main_line(db: &Connection) -> Result<String> {
    Ok(catalog::save_opening(
        db,
        &catalog::OpeningInput {
            name: "Italian".into(),
            color: "white".into(),
            route: chess::Route {
                fen: String::new(),
                moves: ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4"]
                    .map(str::to_owned)
                    .to_vec(),
            },
            start_at: 0,
        },
        None,
    )?)
}

fn archive(db: &Connection, name: &str, moves: &str) -> Result<String> {
    let day = Local::now().format("%Y.%m.%d");
    let text = format!(
        "[White \"Learner\"]\n[Black \"{name}\"]\n[Date \"{day}\"]\n[Result \"1-0\"]\n\n{moves} 1-0"
    );
    let game = games::archive_game(chess::parse_pgn(&text, false, 1)?.remove(0)?, "Learner")?;
    let games::Acceptance::Added(id) = games::accept_game(db, &game)? else {
        anyhow::bail!("expected a new archived game");
    };
    games::record_import(db, &id, &game, games::ImportSource::Lichess)?;
    Ok(id)
}

fn query(scope: &Scope, provider: Option<&str>, pattern: Option<&str>) -> Query {
    Query {
        scope: scope.clone(),
        days: 30,
        provider: provider.map(str::to_owned),
        offset: 0,
        pattern: pattern.map(str::to_owned),
    }
}

#[test]
fn game_preparation_only_reads_needed_archive_facts() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("archive-facts.sqlite");
    let db = db::Database::init(&path)?;
    let scope = Scope {
        dataset: db::dataset(&db)?,
        repertoire: save_main_line(&db)?,
        color: "white".into(),
    };
    let game = archive(&db, "Opponent", "1. e4 e5 2. Nc3")?;
    db.execute(
        "UPDATE games SET source_url='https://example.invalid/metadata' WHERE id=?1",
        [&game],
    )?;
    let origin = games::miss_origin(&db, &game)?;
    assert_eq!(
        origin.source_url.as_deref(),
        Some("https://example.invalid/metadata")
    );
    let day = origin.chronology.source_date.unwrap();
    let later = day.parse::<NaiveDate>()?.succ_opt().unwrap().to_string();
    let through = basis(&db, &scope, Source::Games)?.through;
    let book = PatternBook::capture_for_patterns(&db, &scope.repertoire, &scope.color, &|| false)?;
    let reader = db::Database::read(&path)?;
    reader.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Read {
            table_name: "games",
            column_name:
                "id" | "ordinal" | "learner_color" | "white" | "black" | "played_on" | "occurrence"
                | "game_ir",
        } => Authorization::Allow,
        AuthAction::Read {
            table_name: "games",
            ..
        } => Authorization::Deny,
        _ => Authorization::Allow,
    }));

    let (cursor, rows) = game_page(&reader, &scope, &book, 0, through, &day, &|| false)?;
    assert_eq!(cursor, through);
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].kind, rows[0].day.as_str()), ("miss", day.as_str()));
    assert_eq!(rows[0].reference, game);

    let (cursor, rows) = game_page(&reader, &scope, &book, 0, through, &later, &|| false)?;
    assert_eq!(cursor, through);
    assert!(rows.is_empty());
    Ok(())
}

#[test]
fn game_patterns_freshness_tracks_only_the_evidence_facts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("archive-freshness.sqlite");
    let mut db = db::Database::init(&path)?;
    let scope = Scope {
        dataset: db::dataset(&db)?,
        repertoire: save_main_line(&db)?,
        color: "white".into(),
    };
    let today = Local::now().date_naive();
    let oldest = date_floor(today, 30).parse::<NaiveDate>()?;
    let prior = oldest.pred_opt().unwrap();
    let candidate = |metadata: &str| -> Result<games::Candidate> {
        let text = format!(
            "[White \"Learner\"]\n[Black \"Opponent\"]\n[Date \"{}\"]\n{metadata}[Result \"1-0\"]\n\n1. e4 e5 2. Nc3 1-0",
            oldest.format("%Y.%m.%d"),
        );
        games::archive_game(chess::parse_pgn(&text, false, 1)?.remove(0)?, "Learner")
    };
    let game = {
        let tx = db.transaction()?;
        let candidate = candidate("")?;
        let games::Acceptance::Added(game) = games::accept_game(&tx, &candidate)? else {
            anyhow::bail!("expected a new archived game");
        };
        games::record_import(&tx, &game, &candidate, games::ImportSource::Lichess)?;
        tx.commit()?;
        game
    };
    let enrich = |db: &mut Connection, metadata: &str| -> Result<()> {
        let candidate = candidate(metadata)?;
        let tx = db.transaction()?;
        assert!(matches!(
            games::accept_game(&tx, &candidate)?,
            games::Acceptance::Existing(id) if id == game
        ));
        games::record_import(&tx, &game, &candidate, games::ImportSource::Lichess)?;
        tx.commit()?;
        Ok(())
    };
    let stop = || false;
    let book = PatternBook::capture_for_patterns(&db, &scope.repertoire, &scope.color, &stop)?;
    let prepare = |db: &Connection| -> Result<()> {
        let revision = basis(db, &scope, Source::Games)?;
        let (cursor, rows) =
            game_page(db, &scope, &book, 0, revision.through, "0001-01-01", &stop)?;
        assert!(publish(
            db,
            &scope,
            Source::Games,
            &revision,
            cursor,
            "ready",
            &rows
        )?);
        Ok(())
    };
    let mut reader = db::Database::read(&path)?;
    prepare(&db)?;
    let baseline = read(&mut reader, query(&scope, Some("lichess"), None))?;
    assert_eq!(baseline["games"], json!({"state":"ready", "evaluated":1}));
    let pattern = baseline["rows"][0]["id"].as_str().unwrap();
    let examples =
        |reader: &mut Connection| read(reader, query(&scope, Some("lichess"), Some(pattern)));
    let initial_examples = examples(&mut reader)?;
    assert_eq!(initial_examples["examples"][0]["label"], "Opponent");
    assert_eq!(initial_examples["examples"][0]["day"], oldest.to_string());
    let archive_before = games::archive(&reader, serde_json::from_value(json!({}))?)?;

    enrich(&mut db, "[Link \"https://lichess.org/test\"]\n")?;
    let archive_after = games::archive(
        &reader,
        serde_json::from_value(json!({"known_basis": archive_before.basis}))?,
    )?;
    assert_ne!(archive_after.basis, archive_before.basis);
    assert!(archive_after.rows.is_some());
    let url_unchanged = read(&mut reader, query(&scope, Some("lichess"), None))? == baseline
        && examples(&mut reader)? == initial_examples;
    prepare(&db)?;
    let before_round = read(&mut reader, query(&scope, Some("lichess"), None))?;

    enrich(&mut db, "[Round \"12\"]\n[WhiteElo \"1800\"]\n")?;
    assert_eq!(
        db.query_row(
            "SELECT json_extract(occurrence,'$[3]') FROM games WHERE id=?1",
            [&game],
            |row| row.get::<_, String>(0),
        )?,
        "12"
    );
    let round_unchanged = read(&mut reader, query(&scope, Some("lichess"), None))? == before_round
        && examples(&mut reader)? == initial_examples;
    prepare(&db)?;
    let before_alias = read(&mut reader, query(&scope, Some("lichess"), None))?;
    db.execute(
        "UPDATE games SET white='Learner alias' WHERE id=?1",
        [&game],
    )?;
    let learner_name_unchanged = read(&mut reader, query(&scope, Some("lichess"), None))?
        == before_alias
        && examples(&mut reader)? == initial_examples;
    assert_eq!(
        (url_unchanged, round_unchanged, learner_name_unchanged),
        (true, true, true),
        "URL, Round and learner name should leave a ready report and its evidence current"
    );

    enrich(
        &mut db,
        &format!("[UTCDate \"{}\"]\n", prior.format("%Y.%m.%d")),
    )?;
    let stale = read(&mut reader, query(&scope, Some("lichess"), None))?;
    assert_eq!(stale["games"]["state"], "preparing");
    prepare(&db)?;
    let refreshed = read(&mut reader, query(&scope, Some("lichess"), None))?;
    assert_eq!(refreshed["games"], json!({"state":"ready", "evaluated":0}));
    assert_eq!(refreshed["rows"], json!([]));
    Ok(())
}

fn start_study(db: &mut Connection, scope: &Scope, now: i64) -> Result<Value> {
    let position = chess::position_id(&chess::position("")?);
    let tx = db.transaction()?;
    let card = tx.query_row(
        "SELECT id FROM active_opening_position WHERE (repertoire_id,color,position_id)=(?1,?2,?3)",
        params![scope.repertoire, scope.color, position],
        |row| row.get::<_, String>(0),
    )?;
    let view = serde_json::to_value(opening_line::start(&tx, &card, 1, now)?)?;
    tx.commit()?;
    Ok(view)
}

fn study_action(db: &mut Connection, view: &Value, action: Value, now: i64) -> Result<Value> {
    let receipt = crate::review::opening_command_at(
        db,
        serde_json::from_value(
            json!({"dataset":view["dataset"], "run":view["opening"]["run"],
            "revision":view["opening"]["revision"], "action":action}),
        )?,
        now,
    )?;
    Ok(receipt["view"].clone())
}

fn prepare_study_page(db: &Connection, scope: &Scope, cursor: i64) -> Result<i64> {
    let revision = basis(db, scope, Source::Study)?;
    let (next, evidence) = study_page(db, scope, cursor, revision.through, "0001-01-01")?;
    let state = if next == revision.through {
        "ready"
    } else {
        "preparing"
    };
    assert!(publish(
        db,
        scope,
        Source::Study,
        &revision,
        next,
        state,
        &evidence
    )?);
    Ok(next)
}

#[test]
fn study_patterns_freshness_tracks_graded_plays_in_the_selected_scope() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("study-freshness.sqlite");
    let mut db = db::Database::init(&path)?;
    let scope = Scope {
        dataset: db::dataset(&db)?,
        repertoire: save_main_line(&db)?,
        color: "white".into(),
    };
    let other = Scope {
        repertoire: catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Queen's pawn".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn("1. d4 *")?.main,
                start_at: 0,
            },
            None,
        )?,
        ..scope.clone()
    };
    assert_ne!(scope.repertoire, other.repertoire);
    let now = chrono::Utc::now().timestamp();
    let mut reader = db::Database::read(&path)?;
    let play = |movement: &str| json!({"kind":"play", "movement":movement});
    let leave = json!({"kind":"leave"});
    let prompt = start_study(&mut db, &scope, now)?;
    let missed = study_action(&mut db, &prompt, play("d2d4"), now)?;
    assert_eq!(missed["opening"]["feedback"]["rating"], "Again");
    prepare_study_page(&db, &scope, 0)?;
    let baseline = read(&mut reader, query(&scope, None, None))?;
    assert_eq!(baseline["study"], json!({"state":"ready", "evaluated":1}));
    let pattern = baseline["rows"][0]["id"].as_str().unwrap();
    let snapshot = |reader: &mut Connection| -> Result<_> {
        Ok((
            read(reader, query(&scope, None, None))?,
            read(reader, query(&scope, None, Some(pattern)))?,
        ))
    };
    let baseline = snapshot(&mut reader)?;
    assert_eq!(baseline.1["examples"][0]["played"], "d4");

    let corrected = study_action(&mut db, &missed, play("e2e4"), now)?;
    let correction_unchanged = snapshot(&mut reader)? == baseline;
    prepare_study_page(&db, &scope, 0)?;
    study_action(&mut db, &corrected, leave.clone(), now)?;
    let leave_unchanged = snapshot(&mut reader)? == baseline;
    prepare_study_page(&db, &scope, 0)?;
    let prompt = start_study(&mut db, &scope, now)?;
    let revealed = study_action(&mut db, &prompt, json!({"kind":"reveal"}), now)?;
    assert_eq!(revealed["opening"]["feedback"]["rating"], "Again");
    let reveal_unchanged = snapshot(&mut reader)? == baseline;
    let corrected = study_action(&mut db, &revealed, play("e2e4"), now)?;
    study_action(&mut db, &corrected, leave.clone(), now)?;
    prepare_study_page(&db, &scope, 0)?;
    let prompt = start_study(&mut db, &other, now)?;
    let correct = study_action(&mut db, &prompt, play("d2d4"), now)?;
    assert_eq!(correct["opening"]["feedback"]["rating"], "Good");
    let other_unchanged = snapshot(&mut reader)? == baseline;
    assert_eq!(
        (
            correction_unchanged,
            leave_unchanged,
            reveal_unchanged,
            other_unchanged
        ),
        (true, true, true, true),
        "a correction, Leave, Reveal and graded play in another repertoire should preserve the report and its examples"
    );
    study_action(&mut db, &correct, leave, now)?;

    let previously_ready = basis(&db, &scope, Source::Study)?.through;
    let other_run = correct["opening"]["run"].as_i64().unwrap();
    db.execute(
        "WITH RECURSIVE n(i) AS (VALUES(1000) UNION ALL SELECT i+1 FROM n WHERE i<1064)
         INSERT INTO opening_session_receipt(run,revision,action,reply,play_repertoire,play_color)
         SELECT ?1,i,'{}','invalid JSON',?2,?3 FROM n",
        params![other_run, other.repertoire, other.color],
    )?;
    assert_eq!(snapshot(&mut reader)?, baseline);
    let prompt = start_study(&mut db, &scope, now)?;
    let missed = study_action(&mut db, &prompt, play("d2d4"), now)?;
    assert_eq!(missed["opening"]["feedback"]["rating"], "Again");
    let stale = snapshot(&mut reader)?;
    assert_eq!(stale.0["study"]["state"], "preparing");
    assert_eq!(stale.1["study_state"], "preparing");
    let current = basis(&db, &scope, Source::Study)?.through;
    assert!(current > previously_ready + 64);
    assert_eq!(prepare_study_page(&db, &scope, previously_ready)?, current);
    let refreshed = snapshot(&mut reader)?;
    assert_eq!(
        refreshed.0["study"],
        json!({"state":"ready", "evaluated":2})
    );
    assert_eq!(refreshed.0["rows"][0]["study"], 2);
    assert_eq!(refreshed.1["examples"].as_array().unwrap().len(), 2);
    Ok(())
}

#[test]
fn prepared_patterns_group_repeated_moves_and_keep_sources_independent() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("patterns.sqlite");
    let mut db = db::Database::init(&path)?;
    let scope = Scope {
        dataset: db::dataset(&db)?,
        repertoire: save_main_line(&db)?,
        color: "white".into(),
    };
    for (name, moves) in [
        ("One", "1. e4 e5 2. Nc3"),
        ("Two", "1. e4 e5 2. Nc3 Nf6"),
        ("Three", "1. e4 e5 2. Bc4"),
        ("Four", "1. e4 e5 2. Nf3 Nf6 3. Nxe5"),
        ("Five", "1. e4 e5 2. Nf3 Nf6 3. d3"),
        ("Six", "1. e4 e5 2. Nf3 d6 3. d4"),
        ("Seven", "1. e4 e5 2. Nf3 Nc6 3. Bc4"),
        ("Eight", "1. e4 e5 2. Nf3 Nc6 3. Bc4 Nf6 4. d3"),
    ] {
        archive(&db, name, moves)?;
    }
    let game_basis = basis(&db, &scope, Source::Games)?;
    let book = PatternBook::capture_for_patterns(&db, &scope.repertoire, &scope.color, &|| false)?;
    let today = Local::now().date_naive().to_string();
    let (cursor, rows) = game_page(&db, &scope, &book, 0, game_basis.through, &today, &|| false)?;
    assert_eq!(cursor, game_basis.through);
    let missed = rows.iter().find(|row| row.kind == "miss").unwrap();
    let study_basis = basis(&db, &scope, Source::Study)?;
    let study = Evidence {
        occurrence: 1,
        day: today,
        kind: "miss",
        pattern: missed.pattern.clone(),
        position: missed.position.clone(),
        expected: missed.expected.clone(),
        played: "Nc3".into(),
        reference: "1".into(),
        ..Evidence::default()
    };
    publish(
        &db,
        &scope,
        Source::Study,
        &study_basis,
        0,
        "ready",
        &[study],
    )?;
    let before = read(&mut db, query(&scope, None, None))?;
    assert_eq!(before["games"]["state"], "preparing");
    assert_eq!(before["study"]["evaluated"], 1);
    assert!(publish(
        &db,
        &scope,
        Source::Games,
        &game_basis,
        cursor,
        "ready",
        &rows
    )?);

    db.execute_batch(
        "WITH RECURSIVE seq(n) AS (
        VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<105001)
        INSERT INTO opening_pattern_evidence
        SELECT 'unrelated','black','study',n,'other','2026-12-04','','miss','other',
               'other','','e4','d4','','',NULL,'[]' FROM seq",
    )?;
    db.execute(
        "WITH RECURSIVE seq(n) AS (
        VALUES(2) UNION ALL SELECT n+1 FROM seq WHERE n<105002)
        INSERT INTO opening_pattern_evidence
        SELECT ?1,?2,'study',n,?3,?4,'','miss','earlier','earlier','','e4','d4','','',NULL,'[]'
          FROM seq",
        params![
            scope.repertoire,
            scope.color,
            study_basis.revision,
            date_floor(Local::now().date_naive(), 61)
        ],
    )?;
    let mut reader = db::Database::read(&path)?;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    reader.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Read {
            table_name:
                "games" | "game_archive_basis" | "attempts" | "opening_session_run" | "learning",
            ..
        } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    };
    let steps = Arc::new(AtomicU32::new(0));
    let work = steps.clone();
    reader.progress_handler(
        100,
        Some(move || work.fetch_add(100, Ordering::Relaxed) >= 5_000),
    );
    let report = read(&mut reader, query(&scope, None, None))?;
    assert_eq!(report["games"]["evaluated"], 8);
    assert!(steps.load(Ordering::Relaxed) < 5_000);
    reader.progress_handler(0, None::<fn() -> bool>);
    let rows = report["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["kind"], "miss");
    assert_eq!(rows[0]["games"], 3);
    assert_eq!(rows[0]["study"], 1);
    assert_eq!(rows[0]["move_count"], 2);
    assert_eq!(rows[1]["kind"], "gap");
    assert_eq!(rows[1]["games"], 3);
    assert_eq!(rows[1]["move_count"], 2);
    assert_eq!(rows[2]["kind"], "extension");
    assert_eq!(rows[2]["games"], 1);
    let examples = read(
        &mut reader,
        query(&scope, Some("lichess"), rows[0]["id"].as_str()),
    )?;
    assert_eq!(
        examples["moves"][0],
        json!({"games":2,"study":1,"played":"Nc3"})
    );
    let pgn = read(&mut reader, query(&scope, Some("pgn"), None))?;
    assert_eq!(pgn["games"]["evaluated"], 0);
    assert_eq!(pgn["study"]["evaluated"], 1);

    let mut failed_source = db::Database::read(&path)?;
    failed_source.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Read {
            table_name: "game_source_basis",
            ..
        } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    let partial = read(&mut failed_source, query(&scope, None, None))?;
    assert_eq!(partial["games"]["state"], "unavailable");
    assert_eq!(partial["study"]["state"], "ready");
    assert_eq!(partial["study"]["evaluated"], 1);
    let partial_examples = read(
        &mut failed_source,
        query(&scope, None, rows[0]["id"].as_str()),
    )?;
    assert_eq!(partial_examples["games_state"], "unavailable");
    assert_eq!(partial_examples["study_state"], "ready");

    let unchanged_archive = games::pattern_high_water(&db)?;
    db.execute("UPDATE game_import_details SET source='pgn' WHERE game_id=(SELECT id FROM games WHERE black='One')", [])?;
    assert_eq!(games::pattern_high_water(&db)?, unchanged_archive);
    let source_changed = read(&mut reader, query(&scope, Some("pgn"), None))?;
    assert_eq!(source_changed["games"]["state"], "preparing");
    assert_eq!(source_changed["study"]["evaluated"], 1);
    let revised = basis(&db, &scope, Source::Games)?;
    let (cursor, rows) = game_page(
        &db,
        &scope,
        &book,
        0,
        revised.through,
        &date_floor(Local::now().date_naive(), 30),
        &|| false,
    )?;
    publish(&db, &scope, Source::Games, &revised, cursor, "ready", &rows)?;
    let addressed_pattern = report["rows"][0]["id"].as_str().unwrap();
    db.execute(
        "WITH RECURSIVE seq(n) AS (
        VALUES(100) UNION ALL SELECT n+1 FROM seq WHERE n<105100)
        INSERT INTO opening_pattern_evidence
        SELECT ?1,?2,'games',n,?3,?4,'lichess','miss',?5,'other-source','','e4','d4','','',NULL,'[]'
          FROM seq",
        params![
            scope.repertoire,
            scope.color,
            revised.revision,
            Local::now().date_naive().to_string(),
            addressed_pattern
        ],
    )?;
    let steps = Arc::new(AtomicU32::new(0));
    let work = steps.clone();
    reader.progress_handler(
        100,
        Some(move || work.fetch_add(100, Ordering::Relaxed) >= 5_000),
    );
    let ready = read(&mut reader, query(&scope, Some("pgn"), None))?;
    assert_eq!(ready["games"]["evaluated"], 1);
    assert_eq!(ready["study"]["evaluated"], 1);
    db.execute(
        "WITH RECURSIVE seq(n) AS (
        VALUES(106000) UNION ALL SELECT n+1 FROM seq WHERE n<211000)
        INSERT INTO opening_pattern_evidence
        SELECT ?1,?2,'study',n,?3,?4,'','none',?5,'same-position','','Nf3','Nf3','','',NULL,'[]'
          FROM seq",
        params![
            scope.repertoire,
            scope.color,
            study_basis.revision,
            Local::now().date_naive().to_string(),
            addressed_pattern
        ],
    )?;
    let ready_examples = read(
        &mut reader,
        query(&scope, Some("pgn"), Some(addressed_pattern)),
    )?;
    assert_eq!(ready_examples["examples"].as_array().unwrap().len(), 2);
    assert_eq!(
        ready_examples["moves"],
        json!([{"games":1,"study":1,"played":"Nc3"}])
    );
    assert!(steps.load(Ordering::Relaxed) < 5_000);
    reader.progress_handler(0, None::<fn() -> bool>);

    archive(&db, "New", "1. e4 e5 2. Nc3 Nc6")?;
    assert!(!publish(
        &db,
        &scope,
        Source::Games,
        &revised,
        cursor,
        "ready",
        &[]
    )?);
    let stale = read(&mut reader, query(&scope, None, None))?;
    assert_eq!(stale["games"]["state"], "preparing");
    assert_eq!(stale["study"]["evaluated"], 105_002);
    assert_eq!(stale["rows"][0]["study"], 1);
    Ok(())
}

#[test]
fn patterns_schema_migrates_without_rewriting_saved_repertoires() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("predecessor.sqlite");
    let mut db = db::Database::predecessor(&path, 65)?;
    db.execute_batch(db::STUDY_SUMMARY_BUCKET)?;
    db::Database::add_opening_focus_fixture(&db)?;
    let scope = Scope {
        dataset: db::dataset(&db)?,
        repertoire: save_main_line(&db)?,
        color: "white".into(),
    };
    let now = chrono::Utc::now().timestamp();
    let issued = start_study(&mut db, &scope, now)?;
    // The current helper issued the attempt, but schema 65 projected no bucket.
    db.execute_batch("UPDATE attempts SET summary_bucket=NULL;")?;
    db::Database::with_opening_receipt_fixture(&mut db, |db| {
        let missed = study_action(db, &issued, json!({"kind":"play","movement":"d2d4"}), now)?;
        assert_eq!(missed["opening"]["feedback"]["rating"], "Again");
        let corrected = study_action(db, &missed, json!({
            "kind":"play", "movement":missed["opening"]["guide"],
        }), now)?;
        study_action(db, &corrected, json!({"kind":"leave"}), now)?;
        Ok(())
    })?;
    let receipts = |db: &Connection| -> Result<Vec<(i64, String, String)>> {
        Ok(db
            .prepare("SELECT rowid,action,reply FROM opening_session_receipt ORDER BY rowid")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?)
    };
    let original = receipts(&db)?;
    assert_eq!(original.len(), 3);
    db.execute_batch("ALTER TABLE attempts DROP COLUMN summary_bucket;")?;
    db::Database::remove_opening_focus_fixture(&db)?;
    drop(db);
    db::Database::migrate_games(&path)?;
    let mut db = db::Database::init(&path)?;
    assert_eq!(db::dataset(&db)?, scope.dataset);
    assert!(catalog::repertoire(&db, &scope.repertoire, &scope.color)?.is_some());
    assert_eq!(receipts(&db)?, original);
    let legacy = original[2].0;
    assert_eq!(basis(&db, &scope, Source::Study)?.through, legacy);
    assert_eq!(prepare_study_page(&db, &scope, 0)?, legacy);
    let report = read(&mut db, query(&scope, None, None))?;
    assert_eq!(report["study"], json!({"state":"ready", "evaluated":1}));
    let examples = read(
        &mut db,
        query(&scope, None, report["rows"][0]["id"].as_str()),
    )?;
    assert_eq!(examples["examples"][0]["played"], "d4");
    Ok(())
}

#[test]
fn route_setup_moves_are_not_prepared_answers() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("branch.sqlite");
    let db = db::Database::init(&path)?;
    let repertoire = catalog::save_opening(
        &db,
        &catalog::OpeningInput {
            name: "Only the branch".into(),
            color: "white".into(),
            route: chess::Route {
                fen: String::new(),
                moves: ["e2e4", "e7e5", "g1f3"].map(str::to_owned).to_vec(),
            },
            start_at: 2,
        },
        None,
    )?;
    let scope = Scope {
        dataset: db::dataset(&db)?,
        repertoire,
        color: "white".into(),
    };
    archive(&db, "Setup varies", "1. d4")?;
    archive(&db, "Prepared move varies", "1. e4 e5 2. Nc3")?;
    let book = PatternBook::capture_for_patterns(&db, &scope.repertoire, &scope.color, &|| false)?;
    let (cursor, rows) = game_page(
        &db,
        &scope,
        &book,
        0,
        2,
        &Local::now().date_naive().to_string(),
        &|| false,
    )?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].kind, "none");
    assert_eq!(rows[1].kind, "miss");
    let reply =
        catalog::authored_reply_position(&db, &scope.repertoire, "white", &rows[1].position)?
            .unwrap();
    assert_eq!(
        rows[1].pattern,
        chess::id(&["miss", &rows[1].position, &reply.version])
    );
    let save = |name: &str, pgn: &str, start_at, repertoire: Option<&str>| {
        catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: name.into(),
                color: "white".into(),
                route: chess::parse_gap_pgn(pgn)?.main,
                start_at,
            },
            repertoire,
        )
    };
    let transposed = Scope {
        repertoire: save(
            "Only castling is authored",
            "1. Nf3 d5 2. g3 Nf6 3. Bg2 c5 4. O-O *",
            6,
            None,
        )?,
        ..scope
    };
    save(
        "Other move order authors Bg2",
        "1. g3 Nf6 2. Nf3 d5 3. Bg2 *",
        0,
        Some(&transposed.repertoire),
    )?;
    let setup_game = archive(&db, "Setup transposition", "1. Nf3 d5 2. g3 Nf6 3. d3")?;
    let authored_game = archive(&db, "Authored transposition", "1. g3 Nf6 2. Nf3 d5 3. d3")?;
    let terminal_game = archive(
        &db,
        "After the lead-in",
        "1. Nf3 d5 2. g3 Nf6 3. Bg2 c5 4. d3",
    )?;
    let check = || -> Result<Vec<Evidence>> {
        let reader = db::Database::read(&path)?;
        let book = PatternBook::capture_for_patterns(
            &reader,
            &transposed.repertoire,
            &transposed.color,
            &|| false,
        )?;
        let through = basis(&reader, &transposed, Source::Games)?.through;
        Ok(game_page(
            &reader,
            &transposed,
            &book,
            cursor,
            through,
            "0001-01-01",
            &|| false,
        )?
        .1)
    };
    let rows = check()?;
    assert_eq!(rows.len(), 3);
    assert_eq!(
        (rows[0].reference.as_str(), rows[0].kind),
        (setup_game.as_str(), "none")
    );
    assert_eq!(
        (rows[1].reference.as_str(), rows[1].kind),
        (authored_game.as_str(), "miss")
    );
    assert_eq!(rows[1].expected, "Bg2");
    assert_eq!(
        (rows[2].reference.as_str(), rows[2].kind),
        (terminal_game.as_str(), "miss")
    );
    assert_eq!(rows[2].expected, "O-O");
    let replay = crate::game_opening_review::read(
        &db::Database::read(&path)?.transaction()?,
        &[],
        crate::game_feedback::Pair {
            game: setup_game,
            repertoire: transposed.repertoire.clone(),
        },
        serde_json::from_value(json!({"dataset": &transposed.dataset}))?,
        &|| false,
    )?;
    let replay = serde_json::to_value(replay)?;
    assert_eq!(replay["outcome"], "departure");
    assert_eq!(replay["prepared"], json!(["Bg2"]));

    save(
        "Author Bg2 in the first move order",
        "1. Nf3 d5 2. g3 Nf6 3. Bg2 *",
        4,
        Some(&transposed.repertoire),
    )?;
    let rows = check()?;
    assert_eq!((rows[0].kind, rows[1].kind), ("miss", "miss"));
    assert_eq!(rows[0].pattern, rows[1].pattern);
    Ok(())
}

#[test]
fn game_preparation_requires_an_authored_continuation_for_gaps() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("authored-gap.sqlite");
    let db = db::Database::init(&path)?;
    let moves = ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "f8c5", "d2d3"];
    let save = |name: &str, moves: &[&str], start_at, repertoire: Option<&str>| {
        catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: name.into(),
                color: "white".into(),
                route: chess::Route {
                    fen: String::new(),
                    moves: moves.iter().map(|m| (*m).to_owned()).collect(),
                },
                start_at,
            },
            repertoire,
        )
    };
    let scope = Scope {
        dataset: db::dataset(&db)?,
        repertoire: save("Branch with a lead-in", &moves, 4, None)?,
        color: "white".into(),
    };
    let setup_departure = archive(&db, "Setup departure", "1. e4 c5 2. Nf3")?;
    let authored_departure = archive(
        &db,
        "Authored departure",
        "1. e4 e5 2. Nf3 Nc6 3. Bc4 Nf6 4. d3",
    )?;
    let check = || -> Result<Vec<Evidence>> {
        let reader = db::Database::read(&path)?;
        let book =
            PatternBook::capture_for_patterns(&reader, &scope.repertoire, &scope.color, &|| false)?;
        let through = basis(&reader, &scope, Source::Games)?.through;
        Ok(game_page(&reader, &scope, &book, 0, through, "0001-01-01", &|| false)?.1)
    };

    let rows = check()?;
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (rows[0].reference.as_str(), rows[0].kind),
        (setup_departure.as_str(), "none")
    );
    assert_eq!(
        (rows[1].reference.as_str(), rows[1].kind),
        (authored_departure.as_str(), "gap")
    );
    assert_eq!((rows[1].played.as_str(), rows[1].ply), ("Nf6", Some(6)));

    let replay = crate::game_opening_review::read(
        &db::Database::read(&path)?.transaction()?,
        &[],
        crate::game_feedback::Pair {
            game: setup_departure,
            repertoire: scope.repertoire.clone(),
        },
        serde_json::from_value(json!({"dataset": &scope.dataset}))?,
        &|| false,
    )?;
    let replay = serde_json::to_value(replay)?;
    assert_eq!(replay["outcome"], "departure");
    assert_eq!(replay["played"], "c5");

    save(
        "Earlier line ends here",
        &moves[..1],
        0,
        Some(&scope.repertoire),
    )?;
    assert_eq!(check()?[0].kind, "none");

    save(
        "Earlier authorized start",
        &moves,
        0,
        Some(&scope.repertoire),
    )?;
    let rows = check()?;
    assert_eq!(
        (rows[0].kind, rows[0].played.as_str(), rows[0].ply),
        ("gap", "c5", Some(2))
    );
    assert_eq!(rows[1].kind, "gap");
    Ok(())
}

#[tokio::test]
async fn opening_patterns_writer_respects_deadline_and_keeps_shared_lock_budget() -> Result<()> {
    tokio::task::spawn_blocking(|| -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("patterns.sqlite");
        let db = db::Database::init(&path)?;
        let scope = Scope {
            dataset: db::dataset(&db)?,
            repertoire: save_main_line(&db)?,
            color: "white".into(),
        };
        let mut blocker = db::Database::open(&path)?;
        let reader = db::Database::read(&path)?;
        db.busy_timeout(Duration::from_secs(2))?;
        let (sent, entered) = std::sync::mpsc::channel();
        db.update_hook(Some(move |_, _: &str, table: &str, _| {
            if table == "opening_pattern_progress" {
                let _ = sent.send(());
                thread::sleep(Duration::from_millis(40));
            }
        }));
        let writer = writer::Writer::start(db, None)?;
        let (_stop, shutdown) = watch::channel(false);
        let attempt = |deadline| {
            turn(
                &reader,
                &writer,
                &scope,
                Source::Study,
                &mut BookCache(None),
                &shutdown,
                deadline,
            )
        };
        let lock = blocker.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = Instant::now();
        assert!(attempt(now + TURN).unwrap_err().is::<writer::Unavailable>());
        assert!(now.elapsed() < Duration::from_secs(1));
        assert!(entered.try_recv().is_err());
        drop(lock);
        assert!(
            attempt(Instant::now() + Duration::from_millis(20))
                .unwrap_err()
                .is::<writer::Unavailable>()
        );
        entered.try_recv()?;
        assert_eq!(
            reader.query_row("SELECT count(*) FROM opening_pattern_progress", [], |r| r
                .get::<_, i64>(
                0
            ))?,
            0
        );
        writer.background_until(Instant::now() + TURN, |db| {
            assert!(db.is_autocommit());
            assert_eq!(
                db.pragma_query_value(None, "busy_timeout", |r| r.get::<_, u64>(0))?,
                2000
            );
            Ok(())
        })
    })
    .await?
}

#[tokio::test]
async fn opening_patterns_writer_rejects_a_different_dataset_with_the_same_basis() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = db::Database::init(&dir.path().join("source.sqlite3"))?;
    let writer_path = dir.path().join("writer.sqlite3");
    let target = db::Database::init(&writer_path)?;
    let scope = Scope {
        dataset: db::dataset(&source)?,
        repertoire: save_main_line(&source)?,
        color: "white".into(),
    };
    assert_ne!(scope.dataset, db::dataset(&target)?);
    assert_eq!(scope.repertoire, save_main_line(&target)?);
    let planned = basis(&source, &scope, Source::Study)?;
    assert!(planned == basis(&target, &scope, Source::Study)?);
    let seed_expired = |db: &Connection, scope: &Scope| -> Result<()> {
        db.execute(
            "INSERT INTO opening_pattern_evidence
             VALUES (?1,?2,'study',1,'expired','2000-01-01','','none','','','','','','','',NULL,'[]')",
            (&scope.repertoire, &scope.color),
        )?;
        Ok(())
    };
    seed_expired(&target, &scope)?;
    let target_writer = writer::Writer::start(target, None)?;

    let (publication, reclamation) = tokio::task::spawn_blocking(move || -> Result<_> {
        let (_stop, shutdown) = watch::channel(false);
        let turn_on_writer = || {
            turn(
                &source,
                &target_writer,
                &scope,
                Source::Study,
                &mut BookCache(None),
                &shutdown,
                Instant::now() + TURN,
            )
        };
        let publication = turn_on_writer();

        // The second turn sees ready progress and takes the cleanup path.
        assert!(publish(
            &source,
            &scope,
            Source::Study,
            &planned,
            planned.through,
            "ready",
            &[],
        )?);
        seed_expired(&source, &scope)?;
        let reclamation = turn_on_writer();
        Ok((publication, reclamation))
    })
    .await??;

    assert_eq!(
        [publication, reclamation]
            .map(|result| matches!(result, Err(error) if error.is::<db::DatasetMismatch>())),
        [true, true],
        "both Patterns writer paths must reject a different dataset even when the basis matches"
    );
    let reader = db::Database::read(&writer_path)?;
    assert_eq!(
        reader.query_row(
            "SELECT (SELECT count(*) FROM opening_pattern_progress),
                    (SELECT count(*) FROM opening_pattern_evidence WHERE basis='expired')",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )?,
        (0, 1)
    );
    Ok(())
}

#[tokio::test]
async fn optional_writer_patterns_expire_with_study_waiting() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("turn.sqlite");
    let mut db = db::Database::init(&path)?;
    let dataset = db::dataset(&db)?;
    let scope = Scope {
        dataset: dataset.clone(),
        repertoire: save_main_line(&db)?,
        color: "white".into(),
    };
    let now = chrono::Utc::now().timestamp();
    db.execute(
        r#"INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
           VALUES('a','tactic','a','white',?1,'a','["e2e4"]')"#,
        [chess::fen(&chess::position("")?)],
    )?;
    db.execute("INSERT INTO learning VALUES('a',1,1,?1,?1)", [now - 86400])?;
    while !crate::queue_store::seed_batch(&mut db)? {}
    crate::daily_store::prepare_test_day(&mut db, now)?;

    let (entered, mut start) = tokio::sync::mpsc::channel(1);
    let (release, held) = std::sync::mpsc::channel();
    db.update_hook(Some(move |_, _: &str, table: &str, _| {
        if table == "opening_pattern_progress" {
            let _ = entered.try_send(());
            let _ = held.recv_timeout(Duration::from_secs(2));
        }
    }));
    let writer = writer::Writer::start(db, None)?;
    let reader = db::Database::read(&path)?;
    let report = writer.clone();
    let publication = tokio::task::spawn_blocking(move || {
        let (_stop, shutdown) = watch::channel(false);
        turn(
            &reader,
            &report,
            &scope,
            Source::Study,
            &mut BookCache(None),
            &shutdown,
            Instant::now() + TURN,
        )
    });
    let wait = Duration::from_secs(1);
    assert_eq!(tokio::time::timeout(wait, start.recv()).await?, Some(()));
    let next = db::interactive::study::next(writer.clone());
    let study = tokio::spawn(async move {
        next.execute((
            crate::study::Next {
                after: None,
                dataset: Some(dataset),
            },
            None,
            None,
        ))
        .await
    });
    tokio::time::timeout(wait, async {
        while writer.queued_study() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    tokio::time::sleep(Duration::from_millis(75)).await;
    assert!(!study.is_finished());
    release.send(())?;
    let result = publication.await?;
    assert!(tokio::time::timeout(wait, study).await???.is_some());
    let read = db::Database::read(&path)?;
    assert_eq!(
        read.query_row("SELECT count(*) FROM opening_pattern_progress", [], |r| r
            .get::<_, i64>(
            0
        ))?,
        0
    );
    assert!(result.unwrap_err().is::<writer::Unavailable>());
    Ok(())
}

#[tokio::test]
async fn optional_writer_patterns_shutdown_preserves_expired_evidence() -> Result<()> {
    tokio::task::spawn_blocking(|| -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("shutdown.sqlite");
        let db = db::Database::init(&path)?;
        let scope = Scope {
            dataset: db::dataset(&db)?,
            repertoire: save_main_line(&db)?,
            color: "white".into(),
        };
        let planned = basis(&db, &scope, Source::Study)?;
        assert!(publish(
            &db,
            &scope,
            Source::Study,
            &planned,
            planned.through,
            "ready",
            &[]
        )?);
        db.execute(
            "INSERT INTO opening_pattern_evidence
             VALUES (?1,?2,'study',1,'expired','2000-01-01','','none','','','','','','','',NULL,'[]')",
            (&scope.repertoire, &scope.color),
        )?;
        let shutdown = writer::report_tests::cancel_on_write(&db, "opening_pattern_evidence");
        let writer = writer::Writer::start(db, None)?;
        let read = db::Database::read(&path)?;
        let result = turn(
            &read,
            &writer,
            &scope,
            Source::Study,
            &mut BookCache(None),
            &shutdown,
            Instant::now() + TURN,
        );
        assert!(*shutdown.borrow());
        assert_eq!(
            read.query_row("SELECT count(*) FROM opening_pattern_evidence", [], |r| r
                .get::<_, i64>(
                0
            ))?,
            1
        );
        assert!(result.unwrap_err().is::<writer::Unavailable>());
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn retained_worker_recaptures_routes_after_edit() -> Result<()> {
    tokio::task::spawn_blocking(|| -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("retained-book.sqlite");
        let db = db::Database::init(&path)?;
        let scope = Scope {
            dataset: db::dataset(&db)?,
            repertoire: save_main_line(&db)?,
            color: "white".into(),
        };
        let game = archive(&db, "Opponent", "1. e4 c5 2. Nc3")?;
        let editor = db::Database::open(&path)?;
        let reader = db::Database::read(&path)?;
        let writer = writer::Writer::start(db, None)?;
        let (_keep, shutdown) = watch::channel(false);
        let mut cache = BookCache(None);
        let mut prepare = || -> Result<(String, String)> {
            assert!(turn(&reader, &writer, &scope, Source::Games,
                &mut cache, &shutdown, Instant::now() + TURN)?);
            let current = basis(&reader, &scope, Source::Games)?;
            Ok(reader.query_row(
                "SELECT kind,played FROM opening_pattern_evidence
                 WHERE reference=?1 AND basis=?2",
                (&game, current.revision), |r| Ok((r.get(0)?, r.get(1)?)))?)
        };
        assert_eq!(prepare()?, ("gap".into(), "c5".into()));
        catalog::save_opening(&editor, &catalog::OpeningInput {
            name: "Sicilian".into(),
            color: "white".into(),
            route: chess::parse_gap_pgn("1. e4 c5 2. Nf3 *")?.main,
            start_at: 0,
        }, Some(&scope.repertoire))?;
        assert_eq!(prepare()?, ("miss".into(), "Nc3".into()));
        Ok(())
    }).await?
}
