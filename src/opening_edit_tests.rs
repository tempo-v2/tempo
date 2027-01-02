use super::*;
fn authored(db: &Connection, name: &str, moves: &str, rep: Option<&str>) -> Result<String> {
    catalog::save_opening(
        db,
        &catalog::OpeningInput {
            name: name.into(),
            color: "white".into(),
            start_at: 0,
            route: chess::Route {
                fen: String::new(),
                moves: moves.split_whitespace().map(str::to_string).collect(),
            },
        },
        rep,
    )
}

fn command(db: &Connection, line: &str, revision: i64, moves: &str) -> Result<Prepared> {
    Edit {
        dataset: db::dataset(db)?,
        line_id: line.into(),
        revision,
        moves: moves.split_whitespace().map(str::to_string).collect(),
    }
    .prepare_route(db)
}

#[test]
fn route_edit_stops_during_saved_route_validation() -> Result<()> {
    let files = tempfile::tempdir()?;
    let db = db::Database::init(&files.path().join("route-edit-stop.db"))?;
    let moves = "e2e4 e7e5 g1f3 b8c6 f1b5";
    let line = authored(&db, "Fixture", moves, None)?;
    let command = || -> Result<Edit> {
        Ok(Edit {
            dataset: db::dataset(&db)?,
            revision: opening_replacement::revision(&db, &line)?,
            line_id: line.clone(),
            moves: moves.split_whitespace().map(str::to_owned).collect(),
        })
    };
    let before = db.total_changes();
    let checks = std::cell::Cell::new(0);
    let cancelled = command()?.prepare_or_replay(&db, &|| {
        checks.set(checks.get() + 1);
        checks.get() == 3
    });
    assert!(
        matches!(cancelled, Err(error) if error.is::<crate::writer::Unavailable>()),
        "Saved route edit did not stop during move validation"
    );
    assert!(matches!(
        command()?.prepare_or_replay(&db, &|| false)?,
        RouteEditDelivery::Prepared(_)
    ));
    assert_eq!(db.total_changes(), before);
    Ok(())
}

#[test]
fn shared_reply_locates_one_current_authored_route() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("shared.db"))?;
    let root = authored(&db, "Piano", "e2e4 e7e5 g1f3", None)?;
    let sibling = authored(&db, "Sicilian", "e2e4 c7c5 g1f3", Some(&root))?;
    let card: String = db.query_row(
        "SELECT id FROM active_cards WHERE repertoire_id=?1 AND answers=json_array('e2e4')",
        [&root],
        |row| row.get(0),
    )?;
    let dataset = db::dataset(&db)?;
    let Located::Editable { id, ply, .. } = locate(
        &mut db,
        Locate {
            dataset: dataset.clone(),
            card: card.clone(),
            version: None,
        },
    )?
    else {
        anyhow::bail!("A shared reply should open an editor");
    };
    assert_eq!(id, root.min(sibling));
    assert_eq!(ply, 0);
    let route: String = db.query_row(
        "SELECT canonical_route FROM openings WHERE id=?1",
        [&id],
        |row| row.get(0),
    )?;
    let oversized = route + &" ".repeat(catalog::MAX_PUBLISHED_ROUTE_BYTES);
    for unavailable in [None, Some(oversized)] {
        db.execute("UPDATE openings SET canonical_route=?2 WHERE id=?1", (&id, unavailable))?;
        let writes = db.total_changes();
        assert!(matches!(
            locate(&db, Locate { dataset: dataset.clone(), card: card.clone(), version: None })?,
            Located::Unavailable
        ));
        assert_eq!(db.total_changes(), writes);
    }
    Ok(())
}

#[test]
fn reactivating_an_archived_route_preserves_the_editing_lines_label() -> Result<()> {
    for sibling_name in ["Alpha", "Beta"] {
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("labels.db"))?;
        let root = authored(&db, "Alpha", "e2e4 e7e5", None)?;
        let sibling = authored(&db, sibling_name, "e2e4 c7c5", Some(&root))?;
        let revision = opening_replacement::revision(&db, &root)?;
        let first = command(&db, &root, revision, "e2e4 e7e5 g1f3")?;
        apply(&mut db, first)?;
        let revision = opening_replacement::revision(&db, &root)?;
        let second = command(&db, &sibling, revision, "e2e4 e7e5")?;
        let original: String = db.query_row(
            "UPDATE openings SET canonical_route=NULL WHERE id=?1 RETURNING route",
            [&root],
            |row| row.get(0),
        )?;
        let before = opening_replacement::revision(&db, &root)?;
        let blocked = command(&db, &sibling, revision, "e2e4 e7e5")?;
        assert!(matches!(
            apply(&mut db, blocked),
            Err(error) if matches!(error.downcast_ref::<Rejected>(), Some(Rejected::Invalid(_)))
        ));
        assert_eq!(opening_replacement::revision(&db, &root)?, before);
        db.execute("UPDATE openings SET canonical_route=?2 WHERE id=?1", (&root, original))?;
        let receipt = apply(&mut db, second)?;
        assert_eq!(receipt["id"], root);
        let seen = db.total_changes();
        let replay = command(&db, &sibling, revision, "e2e4 e7e5")?;
        assert_eq!(apply(&mut db, replay)?, receipt);
        assert_eq!(db.total_changes(), seen);
        let active = catalog::openings(&db, "")?;
        assert_eq!(
            active.iter().find(|row| row.id == root).unwrap().name,
            sibling_name
        );
        assert_eq!(
            db.query_row("SELECT name FROM openings WHERE id=?1", [&root], |r| r
                .get::<_, String>(
                0
            ))?,
            "Alpha"
        );
        let revision = opening_replacement::revision(&db, &root)?;
        let next = command(&db, &root, revision, "e2e4 e7e5 g1f3 b8c6")?;
        let next_id = apply(&mut db, next)?;
        let active = catalog::openings(&db, "")?;
        assert_eq!(
            active
                .iter()
                .find(|row| row.id == next_id["id"])
                .unwrap()
                .name,
            sibling_name
        );
    }
    Ok(())
}

fn learning_row(db: &Connection, card: &str) -> Result<(f64, f64, i64, i64)> {
    Ok(db.query_row("SELECT stability,difficulty,last_at,due_at FROM learning WHERE card_id=?1", [card],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?)
}

#[test]
fn trimmed_migrated_conflicts_retire_exact_replies_and_keep_their_holds() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("conflicts.db");
    let old = Connection::open(&path)?;
    // In the original schema only Games had a source URL. Tactics
    // acquired it during the later source migration.
    old.execute_batch(
        &include_str!("schema.sql")
            .replace("game_ply INTEGER, source_url TEXT", "game_ply INTEGER"),
    )?;
    old.pragma_update(None, "application_id", 0x544d5032)?;
    old.execute("INSERT INTO metadata VALUES('legacy')", [])?;
    let mut ids = vec![];
    let mut position = String::new();
    for (id, reply) in [("alpha", "g1f3"), ("beta", "f1c4")] {
        let route = chess::Route {
            fen: String::new(),
            moves: ["e2e4", "e7e5", reply].map(str::to_owned).to_vec(),
        };
        old.execute(
            "INSERT INTO openings VALUES(?1,'alpha',?1,'white',?2,0)",
            (id, serde_json::to_string(&route)?),
        )?;
        let plan = catalog::prepare_opening(&catalog::OpeningInput {
            name: id.into(),
            color: "white".into(),
            route,
            start_at: 0,
        })?;
        for card in &plan.cards {
            old.execute("INSERT OR IGNORE INTO cards(id,kind,title,color,fen,position_id,answers,repertoire_id,answer_version,context)
                    VALUES (?1,'opening',?2,'white',?3,?4,?5,'alpha',?6,?7)",
                (card.id("alpha"),id,&card.fen,&card.position,&card.answers,&card.version,&card.context_json()?))?;
        }
        let last = plan.cards.last().unwrap();
        position = last.position.clone();
        ids.push(last.id("alpha"));
    }
    old.execute("INSERT INTO learning VALUES(?1,3.0,2.0,100,200)", [&ids[0]])?;
    drop(old);
    db::Database::migrate_games(&path)?;
    let mut db = db::Database::init(&path)?;
    let retained = learning_row(&db, &ids[0])?;
    assert_eq!((retained.0, retained.1, retained.2), (3.0, 2.0, 100));
    let state = |db: &Connection, id: &str| {
        db.query_row(
            "SELECT quarantined,opening_retired FROM cards WHERE id=?1",
            [id],
            |r| Ok((r.get::<_, bool>(0)?, r.get::<_, bool>(1)?)),
        )
    };
    for id in &ids {
        assert_eq!(state(&db, id)?, (true, false));
    }
    for (index, (line, trimmed)) in [("alpha", "e2e4 e7e5"), ("beta", "e2e4")]
        .into_iter()
        .enumerate()
    {
        let revision = opening_replacement::revision(&db, "alpha")?;
        let remove = command(&db, line, revision, trimmed)?;
        let receipt = apply(&mut db, remove)?;
        assert_eq!(state(&db, &ids[index])?, (true, true));
        let current = catalog::current_opening_reply(&db, "alpha", &position)?;
        if index == 0 {
            assert_eq!(current.unwrap().id, ids[1]);
        } else {
            assert!(current.is_none());
            let short = receipt["id"].as_str().unwrap();
            let revision = receipt["revision"].as_i64().unwrap();
            let restore = command(&db, short, revision, "e2e4 e7e5 g1f3")?;
            assert!(
                apply(&mut db, restore)
                    .unwrap_err()
                    .is::<catalog::OpeningConflict>()
            );
            assert_eq!(state(&db, &ids[0])?, (true, true));
            let alternative = command(&db, short, revision, "e2e4 e7e5 b1c3")?;
            apply(&mut db, alternative)?;
            let accepted = catalog::current_opening_reply(&db, "alpha", &position)?.unwrap();
            assert!(!accepted.quarantined);
            assert_eq!(accepted.answers, "[\"b1c3\"]");
        }
    }
    assert_eq!(learning_row(&db, &ids[0])?, retained);
    Ok(())
}

#[test]
fn edit_migrated_line_preserves_shared_replies_and_replays_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("repertoire.db");
    let old = db::Database::predecessor(&path, 43)?;
    let id = authored(&old, "Italian", "e2e4 e7e5 g1f3 b8c6 f1c4", None)?;
    let sibling = authored(&old, "Petroff", "e2e4 e7e5 g1f3 g8f6", Some(&id))?;
    let old_card: String = old.query_row(
        "SELECT id FROM cards WHERE answers=json_array('f1c4')",
        [],
        |r| r.get(0),
    )?;
    old.execute(
        "INSERT INTO learning VALUES(?1,4.5,3.2,100,900000)",
        [&old_card],
    )?;
    drop(old);
    db::Database::migrate_games(&path)?;
    let mut db = db::Database::init(&path)?;
    let retained = learning_row(&db, &old_card)?;
    assert_eq!((retained.0, retained.1, retained.2), (4.5, 3.2, 100));
    let rev = opening_replacement::revision(&db, &id)?;
    let unchanged = command(&db, &id, rev, "e2e4 e7e5 g1f3 b8c6 f1c4")?;
    assert!(apply(&mut db, unchanged).is_err());
    let competing = command(&db, &id, rev, "e2e4 e7e5 g1f3")?;
    let different_reply = "e2e4 e7e5 g1f3 d7d6 f1b5";
    let first = command(&db, &id, rev, different_reply)?;
    let retry = command(&db, &id, rev, different_reply)?;
    let receipt = apply(&mut db, first)?;
    assert_eq!(receipt["revision"], rev + 2);
    let after = db.total_changes();
    assert_eq!(apply(&mut db, retry)?, receipt);
    assert_eq!(db.total_changes(), after);
    assert!(apply(&mut db, competing).unwrap_err().is::<Rejected>());
    let next = receipt["id"].as_str().unwrap();
    let lines = catalog::openings(&db, "")?;
    assert_eq!(lines.len(), 2);
    assert!(lines.iter().any(|line| line.id == sibling));
    let replaced = lines.iter().find(|line| line.id == next).unwrap();
    assert_eq!(replaced.name, "Italian");
    assert_eq!(replaced.route.moves.last().unwrap(), "f1b5");
    assert_eq!(replaced.revision, receipt["revision"].as_i64().unwrap());
    assert!(db.query_row("SELECT opening_retired=1 FROM cards WHERE id=?1", [&old_card], |r| r.get::<_,bool>(0))?);
    assert_eq!(learning_row(&db, &old_card)?, retained);
    let conflict = command(&db, next, replaced.revision, "d2d4 d7d5");
    assert!(matches!(
        conflict.err().unwrap().downcast_ref::<Rejected>(),
        Some(Rejected::Invalid(_))
    ));
    assert_eq!(opening_replacement::revision(&db, &id)?, replaced.revision);
    let shorten = command(&db, next, replaced.revision, "e2e4")?;
    let shortened = apply(&mut db, shorten)?;
    assert!(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM active_cards WHERE answers=json_array('g1f3'))",
        [],
        |r| r.get::<_, bool>(0)
    )?);
    let extend = command(
        &db,
        shortened["id"].as_str().unwrap(),
        shortened["revision"].as_i64().unwrap(),
        "e2e4 c7c5",
    )?;
    apply(&mut db, extend)?;
    Ok(())
}

#[test]
fn long_lead_in_edit_and_predecessor_trim_bound_physical_writes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("long-edit.db"))?;
    let mut moves = ["g1f3", "g8f6", "f3g1", "f6g8"].repeat(40)
        .into_iter().map(str::to_owned).collect::<Vec<_>>();
    let start_at = moves.len();
    moves.extend(["e2e4".to_owned(), "e7e5".to_owned()]);
    let line = catalog::save_opening(&db, &catalog::OpeningInput {
        name: "Long lead-in".into(),
        color: "white".into(),
        start_at,
        route: chess::Route { fen: String::new(), moves: moves.clone() },
    }, None)?;
    let dataset = db::dataset(&db)?;
    let revision = opening_replacement::revision(&db, &line)?;
    let request = |moves| Edit {
        dataset: dataset.clone(), line_id: line.clone(), revision, moves,
    };
    let edge_count = |db: &Connection| db.query_row(
        "SELECT count(*) FROM opening_line_edge WHERE line=?1",
        [&line], |row| row.get::<_, usize>(0),
    );
    assert_eq!(edge_count(&db)?, moves.len() + 1);
    // SQLite counts physical writes even when the edit rolls back.
    moves.push("g1f3".into());
    let edit = request(moves).prepare_route(&db)?;
    let before = db.total_changes();
    let rejected = apply(&mut db, edit).unwrap_err();
    assert!(db.total_changes() - before <= catalog::ONLINE_WRITE_LIMIT as u64);
    assert!(matches!(rejected.downcast_ref::<Rejected>(), Some(Rejected::OverBudget)));
    assert_eq!(opening_replacement::revision(&db, &line)?, revision);
    let trim = || request(Vec::new());
    let RouteEditDelivery::Prepared(plan) = trim().prepare_or_replay_trim(&db, &|| false)? else {
        anyhow::bail!("Unaccepted trim must prepare");
    };
    let before = db.total_changes();
    let receipt = apply(&mut db, plan)?;
    assert!(db.total_changes() - before <= catalog::ONLINE_WRITE_LIMIT as u64);
    assert_eq!(receipt["archived"], true);
    assert_eq!(edge_count(&db)?, start_at + 3);
    assert!(!db.query_row("SELECT EXISTS(SELECT 1 FROM authored_openings WHERE id=?1)",
        [&line], |row| row.get::<_, bool>(0))?);
    let before = db.total_changes();
    let RouteEditDelivery::Replay(replayed) = trim().prepare_or_replay_trim(&db, &|| false)? else {
        anyhow::bail!("Accepted predecessor trim must replay");
    };
    assert_eq!(replayed["id"], receipt["id"]);
    assert_eq!(replayed["revision"], receipt["revision"]);
    assert_eq!(db.total_changes(), before);
    Ok(())
}

#[test]
fn denied_combined_edit_never_spends_more_than_its_physical_row_budget() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("budget.db"))?;
    let old=chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bb5 a6 4. Ba4 Nf6 5. O-O Be7 6. Re1 b5 7. Bb3 d6 8. c3 O-O 9. h3 Nb8 10. d4 Nbd7 11. Nbd2 Bb7 12. Bc2 Re8 13. Nf1 Bf8 14. Ng3 g6 15. Bg5 h6 16. Bd2 *")?.main;
    let id = authored(&db, "Spanish", &old.moves.join(" "), None)?;
    let rev = opening_replacement::revision(&db, &id)?;
    let new = chess::parse_gap_pgn("1. e4 c5 2. Nf3 d6 3. d4 cxd4 4. Nxd4 Nf6 5. Nc3 a6 6. Be3 e6 7. f3 b5 8. Qd2 Nbd7 9. O-O-O Bb7 10. g4 h6 11. h4 b4 12. Na4 Qa5 13. b3 Nc5 14. a3 Nxa4 15. bxa4 Qxa4 16. axb4 *")?.main.moves.join(" ");
    let probe = command(&db, &id, rev, &new)?;
    {
        // Negative control: removing the shared write allowance from
        // retirement and publication permits more than 128 physical writes.
        let tx = db.transaction()?;
        let before = tx.total_changes();
        tx.execute("UPDATE openings SET archived=1 WHERE id=?1", [&id])?;
        for card in &probe.removed {
            opening_catalog::retire_reply(&tx, card)?;
            crate::queue_store::cancel(&tx, card)?;
        }
        catalog::apply_opening(&tx, probe.next.as_ref().unwrap(), Some(&id), false)?;
        assert!(tx.total_changes() - before > catalog::ONLINE_WRITE_LIMIT as u64);
        tx.rollback()?;
    }
    let change = command(&db, &id, rev, &new)?;
    let before = db.total_changes();
    let rejection = apply(&mut db, change).unwrap_err();
    assert!(matches!(
        rejection.downcast_ref::<Rejected>(),
        Some(Rejected::OverBudget)
    ));
    // SQLite total_changes includes trigger work even on rolled-back writes.
    assert!(db.total_changes() - before <= catalog::ONLINE_WRITE_LIMIT as u64);
    assert_eq!(opening_replacement::revision(&db, &id)?, rev);
    assert_eq!(catalog::openings(&db, "")?[0].id, id);

    // The new trim path must share the writer's single physical allowance,
    // even when all authored learner replies would be retired.
    let card = probe.removed.iter().next().expect("retiring a learner reply");
    db.execute("INSERT INTO learning VALUES(?1,4.5,3.2,100,900000)", [card])?;
    let retained = learning_row(&db, card)?;
    let receipts: i64 = db.query_row("SELECT count(*) FROM gap_save_receipt", [], |r| r.get(0))?;
    let trim = Edit { dataset: db::dataset(&db)?, line_id: id.clone(), revision: rev, moves: vec![] };
    let RouteEditDelivery::Prepared(plan) = trim.prepare_or_replay_trim(&db, &|| false)? else {
        anyhow::bail!("No trim receipt should exist before editing");
    };
    let before = db.total_changes();
    let rejection = apply(&mut db, plan).unwrap_err();
    assert!(matches!(rejection.downcast_ref::<Rejected>(), Some(Rejected::OverBudget)));
    assert!(db.total_changes() - before <= catalog::ONLINE_WRITE_LIMIT as u64);
    assert_eq!(opening_replacement::revision(&db, &id)?, rev);
    assert_eq!(catalog::openings(&db, "")?[0].id, id);
    assert_eq!(db.query_row("SELECT count(*) FROM gap_save_receipt", [], |r| r.get::<_, i64>(0))?, receipts);
    assert_eq!(learning_row(&db, card)?, retained);
    assert!(!db.query_row("SELECT opening_retired FROM cards WHERE id=?1", [card], |r| r.get::<_, bool>(0))?);

    let shorter = &old.moves[..old.moves.len() - 2];
    let dataset = db::dataset(&db)?;
    let request = || Edit { dataset: dataset.clone(), line_id: id.clone(), revision: rev, moves: shorter.to_vec() };
    let RouteEditDelivery::Prepared(plan) = request().prepare_or_replay_trim(&db, &|| false)? else {
        anyhow::bail!("New trim should prepare");
    };
    let before = db.total_changes();
    let receipt = apply(&mut db, plan)?;
    assert!(db.total_changes() - before <= catalog::ONLINE_WRITE_LIMIT as u64);
    let before = db.total_changes();
    let RouteEditDelivery::Replay(replayed) = request().prepare_or_replay_trim(&db, &|| false)? else {
        anyhow::bail!("Accepted trim should replay");
    };
    assert_eq!(replayed["id"], receipt["id"]);
    assert_eq!(replayed["revision"], receipt["revision"]);
    assert_eq!(db.total_changes(), before);
    assert_eq!(learning_row(&db, card)?, retained);
    Ok(())
}

#[test]
fn predecessor_edit_can_only_replay_exact_accepted_receipt() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = db::Database::init(&dir.path().join("replay.db"))?;
    let id = authored(&db, "First reply", "e2e4", None)?;
    let revision = opening_replacement::revision(&db, &id)?;
    let mut old = Edit {
        dataset: db::dataset(&db)?,
        line_id: id,
        revision,
        moves: vec!["d2d4".into()],
    };
    assert!(matches!(
        old.replay_predecessor(&db)
            .unwrap_err()
            .downcast_ref::<Rejected>(),
        Some(Rejected::Superseded)
    ));
    let hash = old.command_id("saved-line-edit-v1")?;
    let receipt = json!({"id":"previous-edit","revision":revision + 2,"requeued":0});
    opening_replacement::record_receipt(&db, &hash, &receipt)?;
    let writes = db.total_changes();
    assert_eq!(old.replay_predecessor(&db)?, receipt);
    assert_eq!(db.total_changes(), writes);
    old.moves[0] = "g1f3".into();
    assert!(matches!(
        old.replay_predecessor(&db)
            .unwrap_err()
            .downcast_ref::<Rejected>(),
        Some(Rejected::Superseded)
    ));
    Ok(())
}

#[test]
fn unrelated_catalog_routes_are_never_parsed_and_failed_writes_roll_back() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("paths.db"))?;
    let id = authored(&db, "Italian", "e2e4 e7e5 g1f3", None)?;
    let sibling = authored(&db, "Sicilian", "e2e4 c7c5", Some(&id))?;
    db.execute("UPDATE openings SET canonical_route=json_object('fen','poison','moves',json_array('invalid')) WHERE id=?1",[sibling])?;
    // Negative control: the existing repertoire-wide replacement planner
    // fails on the poisoned sibling; the addressed editor must succeed.
    assert!(opening_replacement::plan(&db, &id, "white", &Default::default(), &[]).is_err());
    let rev = opening_replacement::revision(&db, &id)?;
    db.execute_batch("CREATE TRIGGER fail_edit BEFORE INSERT ON gap_save_receipt BEGIN SELECT RAISE(ABORT,'injected receipt failure');END;")?;
    let change = command(&db, &id, rev, "e2e4 e7e6 f1c4")?;
    assert!(
        apply(&mut db, change)
            .unwrap_err()
            .to_string()
            .contains("injected receipt failure")
    );
    assert_eq!(opening_replacement::revision(&db, &id)?, rev);
    assert_eq!(
        db.query_row("SELECT count(*) FROM active_cards", [], |r| r
            .get::<_, usize>(0))?,
        2
    );
    db.execute_batch("DROP TRIGGER fail_edit")?;
    let change = command(&db, &id, rev, "e2e4 e7e6 f1c4")?;
    apply(&mut db, change)?;
    Ok(())
}
