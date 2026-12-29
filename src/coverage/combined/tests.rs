use super::*;
use serde_json::json;

fn save(
    db: &Connection,
    label: &str,
    pgn: &str,
    color: &str,
    start_at: usize,
    target: Option<&str>,
) -> Result<String> {
    catalog::save_opening(
        db,
        &catalog::OpeningInput {
            name: label.into(),
            color: color.into(),
            route: chess::parse_gap_pgn(pgn)?.main,
            start_at,
        },
        target,
    )
}

fn black(db: &Connection) -> Result<Side> {
    capture(db, &|| false)?
        .into_iter()
        .find(|side| side.color == "black")
        .ok_or_else(|| anyhow::anyhow!("Missing Black coverage"))
}

fn today() -> Encounter {
    let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
    Encounter::new(day, day)
}

fn archive_game(db: &Connection, route: &str, day: &str, opponent: &str) -> Result<()> {
    let game = format!(
        "[White \"{opponent}\"]\n[Black \"Learner\"]\n[Date \"{}\"]\n[Result \"1-0\"]\n\n{route} 1-0",
        day.replace('-', ".")
    );
    let parsed = chess::parse_pgn(&game, false, 1)?.remove(0);
    let candidate = games::archive_game(parsed?, "Learner")?;
    ensure!(matches!(
        games::accept_game(db, &candidate)?,
        games::Acceptance::Added(_)
    ));
    Ok(())
}

#[test]
fn published_union_skips_the_slav_e4_gap_and_counts_each_recent_game_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("union.sqlite");
    let db = crate::Database::init(&path)?;
    let slav = save(&db, "Slav", "1. d4 d5 2. c4 c6", "black", 3, None)?;
    let sicilian = save(&db, "Sicilian", "1. e4 c5 2. Nf3 d6", "black", 1, None)?;
    save(
        &db,
        "Duplicate Sicilian",
        "1. e4 c5 2. Nf3 d6",
        "black",
        1,
        None,
    )?;
    db.execute(
        "INSERT INTO opening_variant(id,base,color,name) VALUES('linked',?1,'black','Linked')",
        [&sicilian],
    )?;
    archive_game(&db, "1. e4 c5 2. Nc3 Nc6", "2026-12-10", "First")?;
    archive_game(&db, "1. e4 c5 2. Nc3 g6", "2026-11-11", "Second")?;
    archive_game(&db, "1. e4 c5 2. Nc3 Nc6", "2026-11-10", "Old")?;
    archive_game(&db, "1. e4 e5", "2026-12-10", "Deviation")?;
    archive_game(&db, "1. e4 c5 2. Nf3", "2026-12-10", "Ended")?;

    // An irrelevant name and private Study state are outside the replay's inputs.
    db.execute("UPDATE games SET white='Renamed' WHERE white='First'", [])?;
    let side = black(&db)?;
    let through = games::pattern_high_water(&db)?;
    let revision = games::coverage_archive_revision(&db)?;
    save(&db, "Unrelated White", "1. Nf3", "white", 0, None)?;
    let book = &crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
    let mut archive_db = crate::Database::open(&path)?;
    archive_db.authorizer(Some(|context: rusqlite::hooks::AuthContext<'_>| {
        use rusqlite::hooks::{AuthAction, Authorization};
        match context.action {
            AuthAction::Read {
                table_name: "coverage_game_revision",
                column_name: "singleton" | "revision",
                ..
            }
            | AuthAction::Read {
                table_name: "games",
                column_name:
                    "ordinal" | "id" | "learner_color" | "occurrence" | "played_on" | "game_ir",
                ..
            } => Authorization::Allow,
            AuthAction::Read { .. }
            | AuthAction::Insert { .. }
            | AuthAction::Delete { .. }
            | AuthAction::Update { .. } => Authorization::Deny,
            _ => Authorization::Allow,
        }
    }));
    assert!(crate::opening_book::revision(&archive_db).is_err());
    let observed = archive(
        &mut archive_db,
        std::slice::from_ref(&side),
        "2026-12-10",
        through,
        revision,
        book,
        &|| false,
    )?;
    archive_game(&db, "1. e4 c5 2. Nc3 e6", "2026-12-10", "New arrival")?;
    assert!(matches!(
        archive(
            &mut archive_db,
            std::slice::from_ref(&side),
            "2026-12-10",
            through,
            revision,
            book,
            &|| false,
        ),
        Err(error) if error.is::<catalog::Stale>()
    ));
    let (rows, summary) = projection(vec![side], None, Some(observed), &|| false)?;
    assert_eq!(rows.len(), 1);
    let expected = chess::parse_gap_pgn("1. e4 c5 2. Nc3")?.main;
    assert_eq!(
        rows[0].position,
        chess::position_id(&chess::board_at(&expected, 3)?)
    );
    assert_eq!(rows[0].encounters, Some(2));
    assert_eq!(rows[0].games, Some(4));
    assert_eq!(rows[0].last_played, Some(today().day));
    assert!((rows[0].weighted - (1. + 2f64.powf(-29. / 7.))).abs() < 1e-10);
    assert!((rows[0].exposure - rows[0].weighted - 2.).abs() < 1e-10);
    assert_eq!(
        serde_json::to_value(&summary[0])?["games"],
        json!({"covered":0,"open":2,"outside":0,"ended":1,"unresolved":0,"deviated":1,"total":4})
    );

    let d4 = chess::parse_gap_pgn("1. d4")?.main;
    let side = black(&db)?;
    let mut observed = Archive::default();
    let played = chess::parse_gap_pgn("1. d4 d5")?.main;
    observed.observe(
        &side,
        &crate::game_ir::Mainline::validate(&played)?,
        today(),
        &Default::default(),
        &|| false,
    )?;
    assert_eq!(
        observed.evidence.gaps.len(),
        1,
        "a lead-in is not an authored learner reply"
    );
    assert_eq!(
        observed.evidence.gaps.keys().next().unwrap().1,
        chess::position_id(&chess::board_at(&d4, 1)?)
    );
    assert!(side.targets.iter().any(|target| target.id == slav));
    Ok(())
}

#[test]
fn recent_departures_include_extensions_and_exclude_later_book_corrections() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = crate::Database::init(&dir.path().join("departures.sqlite"))?;
    let base = save(&db, "Sicilian", "1. e4 c5", "black", 1, None)?;
    save(&db, "Slav", "1. d4 d5 2. c4 c6", "black", 3, None)?;
    db.execute(
        "INSERT INTO opening_variant(id,base,color,name) VALUES('linked',?1,'black','Classical')",
        [&base],
    )?;
    let alternate = opening_variants::Line {
        route: chess::parse_gap_pgn("1. e4 e5")?.main,
        start_at: 1,
        replaces: true,
    };
    opening_variants::insert_line(&db, "linked", &alternate)?;
    let played =
        crate::game_ir::Mainline::validate(&chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6")?.main)?;
    let mut daily = crate::opening_book::Cache::default();
    let verifier = daily.current(&db, crate::opening_book::game_revision(&db)?, &|| false)?;
    assert!(matches!(
        verifier.evaluate(&played, Color::Black, &|| false)?,
        crate::opening_book::Decision::NoMiss { .. }
    ));
    let old = games::coverage_archive_revision(&db)?;
    archive_game(&db, "1. e4 e5 2. Nf3 Nc6", "2026-11-19", "Linked")?;
    archive_game(&db, "1. e4 c5 2. Nc3", "2026-12-10", "Today")?;
    archive_game(&db, "1. d4 d5 2. Nf3 Nf6", "2026-11-26", "Setup")?;
    archive_game(&db, "1. e4 c5 2. Nf3 d6", "2026-12-03", "Last week")?;
    archive_game(&db, "1. d4 d5 2. c4 e6", "2026-12-10", "Correction")?;
    let revision = games::coverage_archive_revision(&db)?;
    assert_eq!(revision, old + 5);
    let side = black(&db)?;
    let book = &crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
    let correction = chess::parse_gap_pgn("1. d4 d5 2. c4 e6")?.main;
    assert!(matches!(
        book.evaluate(
            &crate::game_ir::Mainline::validate(&correction)?,
            Color::Black,
            &|| false
        )?,
        crate::opening_book::Decision::Miss { ply: 3, .. }
    ));
    let mut followed = Archive::default();
    let line = chess::parse_gap_pgn("1. d4 d5 2. c4 c6")?.main;
    followed.observe(
        &side,
        &crate::game_ir::Mainline::validate(&line)?,
        today(),
        book,
        &|| false,
    )?;
    assert_eq!(followed.evidence.gaps.len(), 1);
    let fallback = followed.evidence.gaps.values().next().unwrap();
    assert_eq!(fallback.games, 1);
    assert_eq!(fallback.weighted, 0.);
    let through = games::pattern_high_water(&db)?;
    let observed = archive(
        &mut db,
        std::slice::from_ref(&side),
        "2026-12-10",
        through,
        revision,
        book,
        &|| false,
    )?;
    assert_eq!(observed.totals["black"].deviated, 1);
    let (mut gaps, _) = projection(vec![side], None, Some(observed), &|| false)?;
    gaps.sort_by_key(|g| g.last_played);
    assert_eq!(gaps.len(), 4);
    let linked = gaps.remove(0);
    assert_eq!(linked.weighted, 0.125);
    assert_eq!(
        linked.route.moves,
        chess::parse_gap_pgn("1. e4 e5 2. Nf3")?.main.moves
    );
    revalidate(
        &db,
        "black",
        &linked.route,
        &linked.position,
        &linked.variant_witnesses,
        &|| false,
    )?;
    assert_eq!(gaps[0].weighted, 0.25);
    assert_eq!(
        gaps[0].route.moves,
        chess::parse_gap_pgn("1. d4 d5 2. Nf3")?.main.moves
    );
    revalidate(
        &db,
        "black",
        &gaps[0].route,
        &gaps[0].position,
        &[],
        &|| false,
    )?;
    assert_eq!(gaps[1].weighted, 0.5);
    assert_eq!(gaps[2].weighted, 1.);
    assert_eq!(gaps[2].exposure, 2.875);
    assert_eq!(gaps[2].last_played, Some(today().day));

    let white = save(&db, "Knight", "1. Nf3 d5 2. g3", "white", 0, None)?;
    let retained = "1. Nf3 Nf6 2. d4 d5 3. g3 e6 4. Bg2";
    save(&db, "Fianchetto", retained, "white", 0, Some(&white))?;
    db.execute(
        "INSERT INTO opening_variant(id,base,color,name) VALUES('rejoin',?1,'white','Rejoin')",
        [&white],
    )?;
    opening_variants::insert_line(
        &db,
        "rejoin",
        &opening_variants::Line {
            route: chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6 3. g3")?.main,
            start_at: 2,
            replaces: true,
        },
    )?;
    let game = crate::game_ir::Mainline::validate(
        &chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6 3. g3 e6 4. Bh3")?.main,
    )?;
    let mut daily = crate::opening_book::Cache::default();
    let verifier = daily.current(&db, crate::opening_book::game_revision(&db)?, &|| false)?;
    let crate::opening_book::Decision::Miss {
        route, target, ply, ..
    } = verifier.evaluate(&game, Color::White, &|| false)?
    else {
        anyhow::bail!("expected inherited correction after variant reentry");
    };
    assert_eq!(ply, 6);
    assert_eq!(target.expected_uci, "f1g2");
    let published: String = db.query_row(
        "SELECT route FROM active_opening_routes WHERE id=?1 AND repertoire_id=?2",
        (&route.line, &white),
        |row| row.get(0),
    )?;
    let published: chess::Route = serde_json::from_str(&published)?;
    assert_eq!(route.moves, chess::parse_gap_pgn(retained)?.main.moves);
    assert!(published.moves.starts_with(&route.moves));
    assert_eq!(
        route.root,
        chess::position_id(&chess::position(&published.fen)?)
    );
    let book = crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
    assert!(matches!(
        book.coverage_departure(&Chess::default(), Color::White, game.moves().take(20)),
        Some(crate::opening_book::CoverageDeparture::LearnerMiss)
    ));
    let mut archive = Archive::default();
    let side = capture(&db, &|| false)?.remove(0);
    archive.observe(&side, &game, today(), &book, &|| false)?;
    assert_eq!(archive.totals["white"].deviated, 1);
    assert!(archive.evidence.gaps.is_empty());

    // A hold before the shared position affects the canonical approach,
    // not a linked move order that never reached that decision.
    let canonical = chess::parse_gap_pgn(retained)?.main;
    let held = chess::position_id(&chess::board_at(&canonical, 2)?);
    let bypass = chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6 3. g3 e6 4. Bg2 c5")?.main;
    assert_ne!(held, chess::position_id(&chess::board_at(&bypass, 2)?));
    let hold = |value: bool| -> Result<()> {
        assert_eq!(db.execute(
            "UPDATE opening_catalog_reply SET quarantined=?1 WHERE card IN
                 (SELECT id FROM current_opening_cards WHERE repertoire_id=?2 AND position_id=?3)",
            (value, &white, &held),
        )?, 1);
        Ok(())
    };
    hold(true)?;
    let shared = opening_variants::resolve(&db, &white, "white", "rejoin", &|| false)?;
    let entry = chess::position_id(&chess::board_at(&bypass, 4)?);
    assert!(shared.shared_fen(&entry).is_some());
    let mut fresh = crate::opening_book::Cache::default();
    let verifier = fresh.current(&db, crate::opening_book::game_revision(&db)?, &|| false)?;
    assert!(matches!(
        verifier.evaluate(&game, Color::White, &|| false)?,
        crate::opening_book::Decision::Miss { ply: 6, .. }
    ));
    let canonical_miss = crate::game_ir::Mainline::validate(
        &chess::parse_gap_pgn("1. Nf3 Nf6 2. d4 d5 3. g3 e6 4. Bh3")?.main,
    )?;
    assert!(matches!(
        verifier.evaluate(&canonical_miss, Color::White, &|| false)?,
        crate::opening_book::Decision::Miss { ply: 6, .. }
    ));
    let held_book = crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
    let held_side = capture(&db, &|| false)?.remove(0);
    let mut observed = Archive::default();
    for path in [&canonical, &bypass] {
        let played = crate::game_ir::Mainline::validate(path)?;
        observed.observe(&held_side, &played, today(), &held_book, &|| false)?;
    }
    assert_eq!(observed.totals["white"].totals.unresolved, 1);
    let gap = observed.evidence.gaps.values().next().unwrap();
    assert_eq!(gap.route.as_ref().unwrap().moves, bypass.moves);
    assert_eq!(gap.weighted, 1.);
    hold(false)?;
    // Reaching a held reply after the reentry still stops Coverage.
    assert_eq!(db.execute(
        "UPDATE opening_catalog_reply SET quarantined=1 WHERE card IN
             (SELECT id FROM current_opening_cards WHERE repertoire_id=?1 AND answers=json_array('f1g2'))",
        [&white],
    )?, 1);
    let held_book = crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
    let held_side = capture(&db, &|| false)?.remove(0);
    let mut observed = Archive::default();
    let played = crate::game_ir::Mainline::validate(&bypass)?;
    observed.observe(&held_side, &played, today(), &held_book, &|| false)?;
    assert_eq!(observed.totals["white"].totals.unresolved, 1);
    assert!(observed.evidence.gaps.is_empty());
    db.execute(
        "UPDATE opening_catalog_reply SET quarantined=0 WHERE card IN
             (SELECT id FROM current_opening_cards WHERE repertoire_id=?1 AND answers=json_array('f1g2'))",
        [&white],
    )?;

    // The same reentry can reach another linked reply, saved via the
    // base move order. Neither the replacement nor its tail is a miss.
    opening_variants::insert_line(
        &db,
        "rejoin",
        &opening_variants::Line {
            route: chess::parse_gap_pgn("1. Nf3 Nf6 2. d4 d5 3. g3 e6 4. Bh3")?.main,
            start_at: 6,
            replaces: true,
        },
    )?;
    opening_variants::insert_line(
        &db,
        "rejoin",
        &opening_variants::Line {
            route: chess::parse_gap_pgn("1. Nf3 Nf6 2. d4 d5 3. g3 e6 4. Bh3 c5 5. O-O")?.main,
            start_at: 8,
            replaces: false,
        },
    )?;
    let verifier = daily.current(&db, crate::opening_book::game_revision(&db)?, &|| false)?;
    let book = crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
    let side = capture(&db, &|| false)?.remove(0);
    for (pgn, expected_ply) in [
        ("1. Nf3 d5 2. d4 Nf6 3. g3 e6 4. Bh3 b6", 7),
        ("1. Nf3 d5 2. d4 Nf6 3. g3 e6 4. Bh3 c5 5. O-O b6", 9),
    ] {
        let route = chess::parse_gap_pgn(pgn)?.main;
        let game = crate::game_ir::Mainline::validate(&route)?;
        assert!(matches!(
            verifier.evaluate(&game, Color::White, &|| false)?,
            crate::opening_book::Decision::NoMiss { .. }
        ));
        assert!(matches!(
            book.coverage_departure(&Chess::default(), Color::White, game.moves().take(20)),
            Some(crate::opening_book::CoverageDeparture::Opponent { ply, .. }) if ply == expected_ply
        ));
        let mut observed = Archive::default();
        observed.observe(&side, &game, today(), &book, &|| false)?;
        let gap = observed.evidence.gaps.values().next().unwrap();
        assert_eq!(gap.weighted, 1.);
        assert_eq!(gap.route.as_ref().unwrap().moves, route.moves);
    }
    // After the second override the game rejoins yet another retained
    // path. The correction must use that path, even on the first move order.
    let second_base = "1. Nf3 Nf6 2. d4 d5 3. g3 c5 4. Bh3 e6 5. O-O Nc6 6. c3";
    save(&db, "Second reentry", second_base, "white", 0, Some(&white))?;
    opening_variants::insert_line(
        &db,
        "rejoin",
        &opening_variants::Line {
            route: chess::parse_gap_pgn("1. Nf3 Nf6 2. d4 d5 3. g3 e6 4. Bh3 c5")?.main,
            start_at: 6,
            replaces: true,
        },
    )?;
    let game = crate::game_ir::Mainline::validate(
        &chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6 3. g3 e6 4. Bh3 c5 5. O-O Nc6 6. c4")?.main,
    )?;
    let verifier = daily.current(&db, crate::opening_book::game_revision(&db)?, &|| false)?;
    let crate::opening_book::Decision::Miss { route, ply: 10, .. } =
        verifier.evaluate(&game, Color::White, &|| false)?
    else {
        anyhow::bail!("expected inherited correction after two linked reentries");
    };
    assert_eq!(route.moves, chess::parse_gap_pgn(second_base)?.main.moves);
    let book = crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
    assert!(matches!(
        book.coverage_departure(&Chess::default(), Color::White, game.moves().take(20)),
        Some(crate::opening_book::CoverageDeparture::LearnerMiss)
    ));
    Ok(())
}

#[test]
fn linked_reentry_keeps_inherited_setup_until_opponent_departure() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = crate::Database::init(&dir.path().join("inherited-setup.sqlite"))?;
    let base = save(&db, "Knight", "1. Nf3 d5 2. g3", "white", 0, None)?;
    save(
        &db,
        "Fianchetto",
        "1. Nf3 Nf6 2. d4 d5 3. g3 e6 4. Bg2",
        "white",
        6,
        Some(&base),
    )?;
    db.execute(
        "INSERT INTO opening_variant(id,base,color,name) VALUES('linked',?1,'white','Linked')",
        [&base],
    )?;
    opening_variants::insert_line(
        &db,
        "linked",
        &opening_variants::Line {
            route: chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6 3. g3")?.main,
            start_at: 2,
            replaces: true,
        },
    )?;
    let route = chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6 3. g3 c5")?.main;
    let game = crate::game_ir::Mainline::validate(&route)?;
    let replay = || -> Result<(Side, Archive)> {
        let book = crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
        let side = capture(&db, &|| false)?.remove(0);
        let mut observed = Archive::default();
        observed.observe(&side, &game, today(), &book, &|| false)?;
        Ok((side, observed))
    };
    let (side, observed) = replay()?;
    let (gaps, _) = projection(vec![side], None, Some(observed), &|| false)?;
    assert_eq!(gaps.len(), 1);
    let gap = &gaps[0];
    assert_eq!(gap.route, route);
    assert_eq!(gap.weighted, 1.);
    save(&db, "Unrelated", "1. e4", "white", 0, None)?;
    assert!(
        revalidate(
            &db,
            "white",
            &route,
            &gap.position,
            &gap.variant_witnesses,
            &|| false
        )
        .unwrap_err()
        .is::<catalog::Stale>()
    );
    let mut prefix = route.clone();
    let movement = prefix.moves.pop().unwrap();
    db.execute(
        "INSERT INTO coverage_exclusion VALUES('white',?1,?2,'linked',?3,1,1)",
        (
            chess::position_id(&chess::board_at(&prefix, prefix.moves.len())?),
            movement,
            serde_json::to_string(&prefix)?,
        ),
    )?;
    let (_, marked) = replay()?;
    assert_eq!(marked.totals["white"].totals.outside, 1);
    assert!(marked.evidence.gaps.is_empty());
    Ok(())
}

#[test]
fn scoped_opponent_mark_follows_the_surviving_setup() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = crate::Database::init(&dir.path().join("setup-mark.sqlite"))?;
    let knight = save(&db, "Knight", "1. Nf3", "white", 0, None)?;
    let setup = save(&db, "Setup", "1. Nf3 d5 2. g3", "white", 2, None)?;
    save(&db, "Other", "1. e4 e5 2. Nf3", "white", 2, None)?;
    let route = chess::parse_gap_pgn("1. Nf3 c5")?.main;
    let game = crate::game_ir::Mainline::validate(&route)?;
    let book = crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
    // Both the authored reply and the exact setup supply Nf3. Declining
    // c5 for just the authored reply leaves the setup eligible.
    let mut lead = route.clone();
    lead.moves.pop();
    db.execute(
        "INSERT INTO coverage_exclusion VALUES('white',?1,'c7c5',?2,?3,1,1)",
        (
            chess::position_id(&chess::board_at(&lead, 1)?),
            &knight,
            serde_json::to_string(&lead)?,
        ),
    )?;
    let mut observed = Archive::default();
    let side = capture(&db, &|| false)?.remove(0);
    observed.observe(&side, &game, today(), &book, &|| false)?;
    let gap = observed.evidence.gaps.values().next().unwrap();
    assert_eq!(gap.weighted, 1.);
    let position = chess::position_id(&chess::board_at(&route, 2)?);
    revalidate(&db, "white", &route, &position, &[], &|| false)?;
    db.execute(
        "INSERT INTO coverage_exclusion SELECT color,position,movement,?1,route,1,1 FROM coverage_exclusion WHERE target=?2",
        (&setup, &knight),
    )?;
    let side = capture(&db, &|| false)?.remove(0);
    let mut excluded = Archive::default();
    excluded.observe(&side, &game, today(), &book, &|| false)?;
    assert!(excluded.evidence.gaps.is_empty());
    assert!(revalidate(&db, "white", &route, &position, &[], &|| false).is_err());
    db.execute("DELETE FROM coverage_exclusion", [])?;
    for (ply, target) in [knight, setup].iter().enumerate() {
        let mut prefix = route.clone();
        prefix.moves.truncate(ply);
        db.execute(
            "INSERT INTO coverage_exclusion VALUES('white',?1,?2,?3,?4,1,1)",
            (
                chess::position_id(&chess::board_at(&route, ply)?),
                &route.moves[ply],
                target,
                serde_json::to_string(&prefix)?,
            ),
        )?;
        let side = capture(&db, &|| false)?.remove(0);
        let mut observed = Archive::default();
        observed.observe(&side, &game, today(), &book, &|| false)?;
        assert_eq!(observed.evidence.gaps.len(), 1 - ply);
        assert_eq!(observed.totals["white"].totals.outside as usize, ply);
    }
    Ok(())
}

#[test]
fn retained_setup_cannot_bypass_a_new_linked_reply() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = crate::Database::init(&dir.path().join("setup-recheck.sqlite"))?;
    save(&db, "Setup", "1. Nf3 d5 2. g3 Nf6 3. Bg2", "white", 4, None)?;
    save(&db, "Knight", "1. Nf3", "white", 0, None)?;
    let base = save(&db, "Queen", "1. d4", "white", 0, None)?;
    let route = chess::parse_gap_pgn("1. Nf3 d5 2. g3 c5")?.main;
    let game = crate::game_ir::Mainline::validate(&route)?;
    let replay = || -> Result<Archive> {
        let side = capture(&db, &|| false)?.remove(0);
        let book = crate::opening_book::Book::capture_for_coverage(&db, &|| false)?;
        let mut observed = Archive::default();
        observed.observe(&side, &game, today(), &book, &|| false)?;
        Ok(observed)
    };
    let observed = replay()?;
    let ((_, position), gap) = observed.evidence.gaps.iter().next().unwrap();
    assert_eq!(gap.weighted, 1.);
    let recheck = || revalidate(&db, "white", &route, position, &[], &|| false);
    recheck()?;
    db.execute(
        "INSERT INTO opening_variant(id,base,color,name) VALUES('alt',?1,'white','Alternate')",
        [&base],
    )?;
    recheck()?;
    opening_variants::insert_line(
        &db,
        "alt",
        &opening_variants::Line {
            route: chess::parse_gap_pgn("1. Nf3 d5 2. d4")?.main,
            start_at: 0,
            replaces: true,
        },
    )?;
    let fresh = replay()?;
    assert_eq!(fresh.totals["white"].deviated, 1);
    assert!(fresh.evidence.gaps.is_empty());
    assert!(recheck().unwrap_err().is::<catalog::Stale>());
    Ok(())
}

#[test]
fn london_gap_tracks_the_repertoires_that_played_nf6() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = crate::Database::init(&dir.path().join("london.sqlite"))?;
    let kid = save(&db, "Indian", "1. d4 Nf6 2. c4 g6", "black", 1, None)?;
    let slav = save(&db, "Slav", "1. d4 d5", "black", 1, None)?;
    let lead = chess::parse_gap_pgn("1. d4 Nf6")?.main;
    let game =
        crate::game_ir::Mainline::validate(&chess::parse_gap_pgn("1. d4 Nf6 2. Bf4 d5")?.main)?;
    let observe = || -> Result<_> {
        let mut archive = Archive::default();
        archive.observe(&black(&db)?, &game, today(), &Default::default(), &|| false)?;
        let t = &archive.totals["black"].totals;
        Ok((t.open, t.outside, t.ended, archive.evidence.gaps.len()))
    };
    let mark = |target: &str| -> Result<()> {
        db.execute(
            "INSERT INTO coverage_exclusion VALUES('black',?1,'c1f4',?2,?3,1,1)",
            (
                chess::position_id(&chess::board_at(&lead, 2)?),
                target,
                serde_json::to_string(&lead)?,
            ),
        )?;
        Ok(())
    };
    mark(&slav)?;
    assert_eq!(observe()?, (1, 0, 0, 1));
    db.execute("DELETE FROM coverage_exclusion WHERE target=?1", [&slav])?;
    mark(&kid)?;
    assert_eq!(observe()?, (0, 1, 0, 0));
    save(&db, "New Indian", "1. d4 Nf6 2. Bf4 d5", "black", 1, None)?;
    assert_eq!(observe()?, (0, 0, 1, 0));
    Ok(())
}

#[test]
fn scoped_mark_cuts_one_contributor_and_global_mark_cuts_the_branch() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = crate::Database::init(&dir.path().join("marks.sqlite"))?;
    let main = save(&db, "King pawn", "1. e4 c5 2. Nf3 d6", "black", 1, None)?;
    let other = save(&db, "Queen pawn", "1. d4 d5", "black", 1, None)?;
    let start = chess::Route {
        fen: STARTING_FEN.into(),
        moves: vec![],
    };
    let position = chess::position_id(&Chess::default());
    let played = crate::game_ir::Mainline::validate(&chess::parse_gap_pgn("1. e4 c5")?.main)?;
    let set = |target: &str| -> Result<()> {
        db.execute(
            "INSERT INTO coverage_exclusion VALUES('black',?1,'e2e4',?2,?3,1,1)",
            (&position, target, serde_json::to_string(&start)?),
        )?;
        Ok(())
    };
    set(&other)?;
    let mut totals = Archive::default();
    totals.observe(&black(&db)?, &played, today(), &Default::default(), &|| {
        false
    })?;
    assert_eq!(
        totals.totals["black"].totals.ended, 1,
        "Sicilian still covers e4"
    );
    db.execute("DELETE FROM coverage_exclusion", [])?;
    set(&main)?;
    db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('slav-variant',?1,'black','Linked')", [&other])?;
    let route = chess::parse_gap_pgn("1. e4")?.main;
    let side = black(&db)?;
    let (destinations, _, _) = side.destinations(&route)?;
    assert_eq!(
        destinations
            .into_iter()
            .map(|index| side.targets[index].id.as_str())
            .collect::<Vec<_>>(),
        [other.as_str(), "slav-variant"]
    );
    let mut totals = Archive::default();
    totals.observe(&black(&db)?, &played, today(), &Default::default(), &|| {
        false
    })?;
    assert_eq!(
        totals.totals["black"].totals.open, 1,
        "a marked scope may no longer furnish its reply"
    );
    set("")?;
    let mut totals = Archive::default();
    totals.observe(&black(&db)?, &played, today(), &Default::default(), &|| {
        false
    })?;
    assert_eq!(totals.totals["black"].totals.outside, 1);
    assert!(totals.evidence.gaps.is_empty());
    Ok(())
}

#[test]
fn archive_and_model_share_the_live_proof_budget() -> Result<()> {
    // Vary the pawn distances across fourteen independent moves. Each
    // route reaches a distinct White gap after eighteen positions.
    fn route(bits: u16) -> chess::Route {
        let mut moves = Vec::new();
        for (index, file) in ('a'..='h').enumerate() {
            let white_double = file == 'f' || bits & (1 << (2 * index)) != 0;
            let black_double = file == 'f' || bits & (1 << (2 * index + 1)) != 0;
            let white = if white_double { '4' } else { '3' };
            let black = if black_double { '5' } else { '6' };
            moves.push(format!("{file}2{file}{white}"));
            moves.push(format!("{file}7{file}{black}"));
        }
        moves.extend(["g1f3".into(), "g8f6".into()]);
        chess::Route {
            fen: STARTING_FEN.into(),
            moves,
        }
    }

    let mut side = Side {
        color: "white".into(),
        targets: vec![Target {
            id: "first".into(),
            name: "First".into(),
            variant: false,
            base: "first".into(),
            basis: None,
        }],
        through: PRIORITY_HORIZON,
        variant_witnesses: BTreeMap::new(),
        target_count: 1,
        rules: BTreeMap::new(),
    };
    let route_for_row = |index: u16| route((index & 1023) | ((index >> 10) << 12));
    let mut archive = Archive::default();
    for index in 0..8000 {
        let mut game = route_for_row(index);
        chess::visit_route(&game, |_, board, movement| {
            if board.turn() == Color::White {
                let fen = chess::fen(board);
                side.rules
                    .entry(chess::position_key(&fen).into())
                    .or_default()
                    .authored
                    .entry(chess::uci(movement))
                    .or_default()
                    .insert(0);
            }
            Ok(())
        })?;
        // All routes have the same eighteen-ply prefix length and game
        // replay checks the gap only when the learner actually moves.
        let terminal = chess::board_at(&game, game.moves.len())?;
        game.moves.push(chess::legal(&terminal).remove(0));
        archive.observe(
            &side,
            &crate::game_ir::Mainline::validate(&game)?,
            today(),
            &Default::default(),
            &|| false,
        )?;
    }
    let retained: usize = archive
        .evidence
        .gaps
        .values()
        .filter_map(|gap| gap.proof.as_ref().map(BTreeSet::len))
        .sum();
    assert_eq!(archive.evidence.gaps.len(), 8000);
    assert_eq!(
        retained,
        MAX_PROOF_POSITIONS / 18 * 18,
        "archive proof retained before projection"
    );

    let position = |route: &chess::Route| -> Result<_> {
        Ok(chess::position_id(&chess::board_at(
            route,
            route.moves.len(),
        )?))
    };
    let duplicate = route_for_row(0);
    let duplicate_position = position(&duplicate)?;
    let model_only = route_for_row(8000);
    let model_position = position(&model_only)?;
    let forecast = Forecast {
        totals: Totals {
            open: 1.,
            ..Totals::default()
        },
        gaps: vec![
            Predicted {
                moves: model_only.moves,
                probability: 0.75,
            },
            Predicted {
                moves: duplicate.moves,
                probability: 0.25,
            },
        ],
    };
    let (rows, _) = projection(
        vec![side],
        Some(BTreeMap::from([("white".into(), forecast)])),
        Some(archive),
        &|| false,
    )?;
    assert_eq!(rows.len(), 8001);
    assert_eq!(
        rows.iter()
            .filter_map(|row| row.proof.as_ref().map(BTreeSet::len))
            .sum::<usize>(),
        retained
    );
    let model_row = rows
        .iter()
        .find(|row| row.position == model_position)
        .unwrap();
    assert_eq!(model_row.maia, Some(0.75));
    assert_eq!(model_row.encounters, Some(0));
    assert!(model_row.proof.is_none());
    let shared = rows
        .iter()
        .find(|row| row.position == duplicate_position)
        .unwrap();
    assert_eq!(shared.maia, Some(0.25));
    assert_eq!(shared.encounters, Some(1));
    assert_eq!(shared.proof.as_ref().map(BTreeSet::len), Some(18));
    Ok(())
}

#[test]
fn distinct_game_routes_join_at_transpositions_and_require_all_contributing_proof() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let db = crate::Database::init(&dir.path().join("transposes.sqlite"))?;
    save(&db, "Knight", "1. Nf3 d5 2. d4", "white", 0, None)?;
    save(&db, "Pawn", "1. d4 Nf6 2. Nf3", "white", 0, None)?;
    let side = capture(&db, &|| false)?.remove(0);
    let mut observed = Archive::default();
    for pgn in ["1. Nf3 d5 2. d4 Nf6 3. c4", "1. d4 Nf6 2. Nf3 d5 3. c4"] {
        let route = chess::parse_gap_pgn(pgn)?.main;
        observed.observe(
            &side,
            &crate::game_ir::Mainline::validate(&route)?,
            today(),
            &Default::default(),
            &|| false,
        )?;
    }
    let first = chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6")?.main;
    let model: Forecast = serde_json::from_value(json!({
        "totals":{"covered":0.,"open":0.35,"outside":0.,"ended":0.,"unresolved":0.65},
        "gaps":[{"moves":first.moves,"probability":0.35}]
    }))?;
    let (rows, _) = projection(
        vec![side],
        Some(BTreeMap::from([("white".into(), model)])),
        Some(observed),
        &|| false,
    )?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].encounters, Some(2));
    assert_eq!(rows[0].games, Some(2));
    assert_eq!(rows[0].maia, Some(0.35));
    assert!(rows[0].forecast_incomplete);
    assert!(
        rows[0]
            .proof
            .as_ref()
            .unwrap()
            .contains(&chess::position_id(&chess::board_at(
                &chess::parse_gap_pgn("1. d4 Nf6")?.main,
                2
            )?))
    );
    Ok(())
}
