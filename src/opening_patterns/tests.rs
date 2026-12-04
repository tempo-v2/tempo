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
               'other','','e4','d4','','',NULL FROM seq",
    )?;
    db.execute(
        "WITH RECURSIVE seq(n) AS (
        VALUES(2) UNION ALL SELECT n+1 FROM seq WHERE n<105002)
        INSERT INTO opening_pattern_evidence
        SELECT ?1,?2,'study',n,?3,?4,'','miss','earlier','earlier','','e4','d4','','',NULL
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
        SELECT ?1,?2,'games',n,?3,?4,'lichess','miss',?5,'other-source','','e4','d4','','',NULL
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
        SELECT ?1,?2,'study',n,?3,?4,'','none',?5,'same-position','','Nf3','Nf3','','',NULL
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
    let db = db::Database::predecessor(&path, 65)?;
    let repertoire = save_main_line(&db)?;
    let dataset = db::dataset(&db)?;
    drop(db);
    db::Database::migrate_games(&path)?;
    let db = db::Database::init(&path)?;
    assert_eq!(db::dataset(&db)?, dataset);
    assert!(catalog::repertoire(&db, &repertoire, "white")?.is_some());
    assert_eq!(
        db.query_row("SELECT count(*) FROM opening_pattern_evidence", [], |r| r
            .get::<_, i64>(
            0
        ))?,
        0
    );
    Ok(())
}

#[test]
fn route_setup_moves_are_not_prepared_answers() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = db::Database::init(&dir.path().join("branch.sqlite"))?;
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
    let (_, rows) = game_page(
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
        &mut db::Database::read(&path)?,
        crate::game_feedback::Pair {
            game: setup_departure,
            repertoire: scope.repertoire.clone(),
        },
        Default::default(),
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

#[test]
fn opening_patterns_writer_respects_deadline_and_keeps_shared_lock_budget() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("patterns.sqlite");
    let mut db = db::Database::init(&path)?;
    let mut blocker = db::Database::init(&path)?;
    let lock = blocker.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    db.busy_timeout(Duration::from_secs(2))?;
    let entered = std::cell::Cell::new(false);
    let blocked = write_before(&mut db, Instant::now() + Duration::from_secs(1), |_| {
        entered.set(true);
        Ok(())
    });
    assert!(blocked.is_err());
    assert!(!entered.get());
    drop(lock);

    let deadline = Instant::now() + Duration::from_millis(30);
    let expired = write_before(&mut db, deadline, |tx| {
        entered.set(true);
        tx.execute("INSERT INTO opening_pattern_progress VALUES ('fixture','white','games','fixture',0,0,'ready')", [])?;
        thread::sleep(
            deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(1),
        );
        Ok(())
    });
    assert!(entered.get());
    assert!(
        expired
            .unwrap_err()
            .is::<crate::optional_read::Unavailable>()
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM opening_pattern_progress", [], |row| {
            row.get::<_, i64>(0)
        })?,
        0
    );
    assert_eq!(
        db.pragma_query_value(None, "busy_timeout", |row| row.get::<_, u64>(0))?,
        2000
    );
    Ok(())
}
