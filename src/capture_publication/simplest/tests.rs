use super::*;
use std::time::Duration;

fn apply(tx: &Transaction<'_>, work: &Work, prepared: &Prepared, permit: PublicationPermit, now: i64) -> Result<String> {
    super::apply(tx, work, prepared, permit, now).map(|(outcome, _)| outcome)
}

const FORK_AND_CAPTURE: &str = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";

pub(super) fn scores(board: &Chess, values: &[(&str, i32)]) -> Vec<Root> {
    let side = if board.turn() == Color::White {
        Side::White
    } else {
        Side::Black
    };
    let mut lines = chess::legal(board)
        .into_iter()
        .map(|first_move| {
            let learner_cp = values
                .iter()
                .find(|(root, _)| *root == first_move)
                .map_or(-500, |(_, cp)| *cp);
            let white = if side == Side::White {
                learner_cp
            } else {
                -learner_cp
            };
            Root {
                first_move,
                score: Score::Centipawns { white },
            }
        })
        .collect::<Vec<_>>();
    lines.sort_by_key(|line| std::cmp::Reverse(line.score.order(side)));
    lines
}

#[test]
fn compact_receipts_keep_replay_and_release_only_after_accepted_reuse() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("receipts.sqlite3");
    let mut db = db::Database::init(&path)?;
    let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
    let board = chess::position(fen)?;
    let finding = SimpleFinding {
        exchange: None, ply: 0, position: chess::position_id(&board), fen: fen.into(),
        played: "e1e2".into(), legal: chess::legal(&board), captures: vec!["a1a5".into()],
        forks: vec![], lines: vec![],
    };
    let frame = serde_json::to_string(&scores(&board, &[("a1a5", 400)]))?;
    let compact = |db: &Connection, id| -> Result<bool> {
        Ok(db.query_row(
            "SELECT candidates='{}' AND legal='[]' AND scores='[]' AND engine IS NULL
                 AND followups IS NULL AND exchange_progress IS NULL AND exchange_variations IS NULL
                 AND outcome='kept' FROM simple_game_tactic_work WHERE id=?1",
            [id], |row| row.get(0),
        )?)
    };
    let tx = db.transaction()?;
    for (game, revision) in [("current", 2), ("reserved", 1), ("unavailable", 1)] {
        games::test_puzzle_game(&tx, game, Some("2026.12.26"))?;
        assert_eq!(record(&tx, revision, game, &finding, false)?, 1);
        let id = tx.last_insert_rowid();
        let original = occurrence(&tx, id)?.context("new search")?;
        assert_eq!(serde_json::from_str::<Value>(&original.candidates)?,
            json!({"captures":["a1a5"],"forks":[],"lines":[]}));
        assert_eq!(original.legal, finding.legal);
        tx.execute(
            "UPDATE simple_game_tactic_work SET cursor=?2,scores=?3,engine='fixture',review_saved=1,
                 exchange_progress='{}',exchange_variations='[]',followups='[]',generation=1 WHERE id=?1",
            params![id, finding.legal.len(), frame],
        )?;
        tx.execute("INSERT INTO simple_tactic_previous_generation VALUES(?1,0,1)", [id])?;
        if game == "reserved" {
            tx.execute("INSERT INTO game_puzzle_reuse_pending(work,archive) VALUES(?1,0)", [id])?;
        }
        let work = occurrence(&tx, id)?.context("scored search")?.work;
        let verdict = if revision == 2 { Prepared::Shared(None, false) } else { Prepared::Finish(None) };
        tx.flush_prepared_statement_cache();
        if game != "reserved" {
            tx.authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read { table_name: "game_puzzle_reuse_pending", .. } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
        }
        assert_eq!(apply(&tx, &work, &verdict, PublicationPermit::Granted, 0)?, "kept");
        tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert_eq!(compact(&tx, id)?, game == "current");
        if game == "reserved" {
            advance_collection_reuse(&tx, 0, CollectionAdmission::RecentOnly)?;
            assert!(compact(&tx, id)?);
            let shared: String = tx.query_row(
                "SELECT scores FROM simple_game_tactic_work WHERE game_id=?1 AND collection_detector_revision=1",
                [game], |r| r.get(0),
            )?;
            assert_eq!(shared, frame);
        }
        let before = tx.total_changes();
        for accepted in [&work, &original.work] {
            assert!(matches!(prepare(&tx, accepted, &Evidence::Terminal, &[],
                Instant::now() + Duration::from_secs(2))?, Prepared::Replay(_)));
            assert_eq!(apply(&tx, accepted, &verdict, PublicationPermit::Probe, 0)?, "kept");
        }
        assert_eq!(tx.total_changes(), before);
        let mut stale = original.work;
        stale.kind = FindingKind::Simple { id, cursor: 2, generation: 0 };
        assert!(matches!(addressed(&tx, &stale), Err(e) if e.is::<StaleWork>()));
    }
    tx.commit()?;
    Ok(())
}

#[test]
fn permanent_material_retirement_fences_late_receipts_and_reintake() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("retirement.sqlite3"))?;
    let tx = db.transaction()?;
    let game = "corrected-date";
    games::test_puzzle_game(&tx, game, Some("2026.12.26"))?;
    let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
    let board = chess::position(fen)?;
    let finding = SimpleFinding {
        exchange: None, ply: 0, position: chess::position_id(&board), fen: fen.into(),
        played: "e1e2".into(), legal: chess::legal(&board), captures: vec!["a1a5".into()],
        forks: vec![], lines: vec![],
    };
    record(&tx, 2, game, &finding, false)?;
    let id = tx.last_insert_rowid();
    let prior: Work = serde_json::from_value(offer(&tx, 0, CollectionAdmission::RecentOnly)?["work"].clone())?;
    apply(&tx, &prior, &Prepared::Restart, PublicationPermit::Probe, 0)?;
    let accepted = occurrence(&tx, id)?.context("restarted search")?.work;
    let score = Prepared::Score {
        scores: serde_json::to_string(&scores(&board, &[])[..1])?,
        engine: "fixture".into(),
        variations: None,
    };
    apply(&tx, &accepted, &score, PublicationPermit::Probe, 1)?;
    let work = occurrence(&tx, id)?.context("next root")?.work;
    tx.execute("INSERT INTO retired_material_game(game_id) VALUES(?1)", [game])?;
    let before = tx.total_changes();
    assert!(offer(&tx, 2, CollectionAdmission::RecentOnly)?["work"].is_null());
    assert_eq!(record(&tx, 3, game, &finding, false)?, 0);
    assert_eq!(record_collection(&tx, 1, game, &finding, false, false)?.changed, 0);
    assert!(matches!(retry(&tx, &work, Failure::Busy, 0), Err(e) if e.is::<StaleWork>()));
    assert!(matches!(apply(&tx, &work, &Prepared::Shared(None, false), PublicationPermit::Granted, 0),
        Err(e) if e.is::<StaleWork>()));
    assert_eq!(tx.total_changes(), before);
    assert_eq!(tx.execute(COMPACT_RECEIPT, (id, "retired"))?, 1);
    let before = tx.total_changes();
    let deadline = Instant::now() + Duration::from_secs(2);
    for receipt in [&prior, &accepted] {
        assert!(matches!(prepare(&tx, receipt, &Evidence::Terminal, &[], deadline)?,
            Prepared::Replay(value) if value == "kept"));
        assert_eq!(apply(&tx, receipt, &score, PublicationPermit::Probe, 2)?, "kept");
        retry(&tx, receipt, Failure::Busy, 2)?;
    }
    assert!(matches!(prepare(&tx, &work, &Evidence::Terminal, &[], deadline),
        Err(e) if e.is::<StaleWork>()));
    assert!(matches!(retry(&tx, &work, Failure::Busy, 2), Err(e) if e.is::<StaleWork>()));
    assert!(matches!(apply(&tx, &work, &score, PublicationPermit::Probe, 2),
        Err(e) if e.is::<StaleWork>()));
    assert_eq!(reuse_shared_frame(&tx, id, true)?, 0);
    assert_eq!(tx.total_changes(), before);
    Ok(())
}

#[test]
fn collection_permissions_do_not_read_runner_control_or_gate_ordinary_work() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("collection-admission.sqlite3");
    let mut db = db::Database::init(&path)?;
    let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
    let board = chess::position(fen)?;
    let finding = SimpleFinding {
        exchange: None,
        ply: 0,
        position: chess::position_id(&board),
        fen: fen.into(),
        played: "e1e2".into(),
        legal: chess::legal(&board),
        captures: vec!["a1a5".into()],
        forks: vec![],
        lines: vec![],
    };
    let tx = db.transaction()?;
    for game in ["collection", "ordinary", "recent-reuse", "archive-reuse"] {
        games::test_puzzle_game(&tx, game, None)?;
    }
    record_collection(&tx, 1, "collection", &finding, true, false)?;
    record(&tx, 1, "ordinary", &finding, true)?;
    tx.execute("UPDATE simple_game_tactic_work SET review_saved=1 WHERE game_id='ordinary'", [])?;
    for (game, archive) in [("recent-reuse", false), ("archive-reuse", true)] {
        record(&tx, 1, game, &finding, archive)?;
        tx.execute(
            "INSERT INTO game_puzzle_reuse_pending(work,archive)
                 SELECT id,?2 FROM simple_game_tactic_work WHERE game_id=?1 AND revision=1",
            params![game, archive],
        )?;
    }
    tx.execute("UPDATE simple_tactic_phase SET reviewed_first=1", [])?;
    tx.execute("UPDATE simple_tactic_scheduling SET fresh_turns=?1 WHERE review_saved=1", [FRESH_TURNS])?;
    tx.commit()?;

    // Install the authorizer on a fresh connection so statement preparation
    // detects every attempt to read the Runner's private archive control.
    drop(db);
    let mut db = db::Database::open(&path)?;
    let reads = Arc::new(AtomicUsize::new(0));
    let denied = Arc::clone(&reads);
    db.authorizer(Some(move |context: AuthContext<'_>| match context.action {
        AuthAction::Read { table_name: "game_puzzle_archive", .. } => {
            denied.fetch_add(1, Ordering::Relaxed);
            Authorization::Deny
        }
        _ => Authorization::Allow,
    }));
    let offered = |permission| -> Result<String> {
        let reply = super::super::worker_shared_offer(&db, 0, permission)?;
        let work: Work = serde_json::from_value(reply["work"].clone())?;
        Ok(work.game)
    };
    assert_eq!(offered(CollectionAdmission::RecentOnly)?, "ordinary");
    assert_eq!(offered(CollectionAdmission::RecentAndArchive)?, "collection");
    let tx = db.transaction()?;
    let fallback = advance_collection_reuse(&tx, 1, CollectionAdmission::RecentOnly)?;
    assert_eq!((fallback.findings, fallback.searches), (1, 0));
    let count_pending = || -> Result<i64> {
        Ok(tx.query_row("SELECT count(*) FROM game_puzzle_reuse_pending", [], |row| row.get(0))?)
    };
    assert_eq!(count_pending()?, 1);
    let fresh_created: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM simple_game_tactic_work WHERE game_id='recent-reuse' AND collection_detector_revision IS NOT NULL)",
        [], |row| row.get(0),
    )?;
    assert!(fresh_created, "Unavailable score reuse must leave its own scoring admission");
    let fallback = advance_collection_reuse(&tx, 1, CollectionAdmission::RecentAndArchive)?;
    assert_eq!((fallback.findings, fallback.searches), (1, 0));
    assert_eq!(count_pending()?, 0);
    let replay = advance_collection_reuse(&tx, 1, CollectionAdmission::RecentAndArchive)?;
    assert_eq!((replay.findings, replay.searches), (0, 0));
    tx.commit()?;
    assert_eq!(reads.load(Ordering::Relaxed), 0, "Qualification read Runner archive control");
    Ok(())
}

#[test]
fn collection_intake_honors_the_mate_verdict_and_owner_operations() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    // Runtime authorization can identify a table read but not which Rust
    // owner issued SQL when both paths share the same transaction.
    let production = include_str!("../simplest.rs");
    for foreign_table in ["game_mate_findings", "game_puzzle_collection"] {
        assert!(!production.contains(foreign_table), "Intake accessed foreign table {foreign_table}");
    }

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("collection-intake.sqlite3");
    let db = db::Database::init(&path)?;
    let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
    let board = chess::position(fen)?;
    let finding = SimpleFinding {
        exchange: None,
        ply: 0,
        position: chess::position_id(&board),
        fen: fen.into(),
        played: "e1e2".into(),
        legal: chess::legal(&board),
        captures: vec!["a1a5".into()],
        forks: vec![],
        lines: vec![],
    };
    for game in ["suppressed", "recipe", "withdrawn", "protected", "fenced"] {
        games::test_puzzle_game(&db, game, None)?;
    }
    for game in ["suppressed", "recipe"] {
        db.execute("INSERT INTO tactics(id,name,route,game_id,game_ply) VALUES
                (?1,'Changed capture display title','{}',?1,0)", [game])?;
        db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers,played_move)
                VALUES (?1,'tactic','Hanging piece','white',?2,?3,'[\"a1a5\"]','e1e2')",
            params![game, fen, finding.position])?;
    }
    let tx = db.unchecked_transaction()?;
    for (game, title) in [("saved-line-a", "Old fork label"), ("saved-line-b", "Edited presentation")] {
        let movement = "a1a5".to_owned();
        let exercise = crate::full_line::PublishedExercise::from_source(
            "game-puzzle-fixture", game, "version".into(),
            chess::Route { fen: fen.into(), moves: vec![movement.clone()] },
        )?.with_branches(vec![crate::full_line::Branch {
            moves: vec![movement.clone()], endings: Vec::new(), checkmate_finish: false,
        }])?;
        catalog::publish_game_discovery(
            &tx, game, 0, &finding.played, &exercise, &[movement], title,
        )?;
    }
    tx.commit()?;
    db.execute("INSERT INTO game_mate_findings(game_id,ply,position_id,distance,outcome)
            VALUES ('suppressed',0,?1,1,'covered')", [&finding.position])?;
    let suppressed = game_mates::has_accepted_mate(&db, "suppressed", 0)?;
    let recipe = game_mates::has_accepted_mate(&db, "recipe", 0)?;
    assert!(suppressed);
    assert!(!recipe);
    drop(db);

    let mut db = db::Database::open(&path)?;
    db.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Read { table_name: "game_mate_findings" | "learning" | "attempts" | "prepared_queue", .. }
        | AuthAction::Read { table_name: "tactics", column_name: "name" }
        | AuthAction::Read { table_name: "cards", column_name: "title" } =>
            Authorization::Deny,
        _ => Authorization::Allow,
    }));
    let tx = db.transaction()?;
    assert_eq!(record_collection(&tx, 1, "suppressed", &finding, false, suppressed)?.changed, 0);
    assert_eq!(record_collection(&tx, 1, "recipe", &finding, false, recipe)?.changed, 1);
    assert_eq!(record_collection(&tx, 1, "recipe", &finding, false, recipe)?.changed, 0);
    assert!(!game_puzzles::has_occurrence(&tx, "suppressed", 0)?);
    assert!(!game_puzzles::has_occurrence(&tx, "recipe", 0)?);
    let work: Work = serde_json::from_value(offer(&tx, 0, CollectionAdmission::RecentOnly)?["work"].clone())?;
    assert_eq!(work.game, "recipe");
    assert_eq!(apply(&tx, &work, &Prepared::Collection(None), PublicationPermit::Probe, 0)?, "kept");
    for (game, mate) in [("withdrawn", false), ("protected", true)] {
        assert_eq!(record_collection(&tx, 1, game, &finding, false, false)?.changed, 1);
        let branch = crate::full_line::Branch {
            moves: vec!["a1a5".into()], endings: Vec::new(), checkmate_finish: false,
        };
        game_puzzles::publish(&tx, game, 0, None, PuzzleTheme::HangingPiece, &finding.played, fen, vec![branch], mate)?;
        let offered = offer(&tx, 0, CollectionAdmission::RecentOnly)?;
        let work: Work = serde_json::from_value(offered["work"].clone())?;
        assert_eq!(work.game, game);
        assert_eq!(apply(&tx, &work, &Prepared::Collection(None), PublicationPermit::Probe, 0)?, "kept");
        assert!(game_puzzles::has_occurrence(&tx, game, 0)?, "Retained failures leave accepted membership intact");
        let before = tx.total_changes();
        assert_eq!(apply(&tx, &work, &Prepared::Collection(None), PublicationPermit::Probe, 0)?, "kept");
        assert_eq!(tx.total_changes(), before);
    }
    assert_eq!(record_collection(&tx, 1, "fenced", &finding, false, false)?.changed, 1);
    let work: Work = serde_json::from_value(offer(&tx, 0, CollectionAdmission::RecentOnly)?["work"].clone())?;
    assert_eq!(work.game, "fenced");
    catalog::accept_material_verdict(&tx, "fenced", 0, 2)?;
    games::missed_tactics::accept_material_verdict(&tx, "fenced", 0, 2)?;
    let lesson = CollectionLesson::captures(PuzzleTheme::HangingPiece, vec!["a1a5".into()]);
    assert_eq!(apply(&tx, &work, &Prepared::Collection(Some(lesson)), PublicationPermit::Probe, 0)?, "kept");
    assert!(!game_puzzles::has_occurrence(&tx, "fenced", 0)?);
    assert!(!catalog::active_game_material(&tx, "fenced", 0)?);
    tx.commit()?;
    Ok(())
}

#[test]
fn collection_excludes_found_and_collects_missed_with_exact_score_resume() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("material.sqlite3");
    let mut db = db::Database::init(&path)?;
    let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
    let board = chess::position(fen)?;
    let roots = scores(&board, &[("a1a5", 400)]);
    let legal = chess::legal(&board);
    for (name, played, found) in [("found", "a1a5", true), ("missed", "e1e2", false)] {
        let tx = db.transaction()?;
        games::test_puzzle_game(&tx, name, None)?;
        let finding = SimpleFinding {
            exchange: None,
            ply: 0, position: chess::position_id(&board), fen: fen.into(), played: played.into(),
            legal: legal.clone(), captures: vec!["a1a5".into()], forks: vec![], lines: vec![],
        };
        assert_eq!(record_collection(&tx, 1, name, &finding, true, false)?.changed, 1);
        assert_eq!(record_collection(&tx, 1, name, &finding, true, false)?.changed, 0);
        tx.commit()?;
        let mut completed = false;
        for index in 0..=legal.len() {
            let next = offer(&db, 0, CollectionAdmission::RecentAndArchive)?;
            let work: Work = serde_json::from_value(next["work"].clone())?;
            let evidence = if let Some(root) = next["root"].as_str() {
                Evidence::Evaluated {
                    depth: DEPTH, engine: "fixture".into(),
                    lines: roots.iter().filter(|line| line.first_move == root).cloned().collect(),
                }
            } else {
                Evidence::Terminal
            };
            assert_eq!(work.game, name);
            let prepared = prepare(&db, &work, &evidence, &[], Instant::now() + Duration::from_secs(2))?;
            let tx = db.transaction()?;
            let before = tx.total_changes();
            completed = match apply(&tx, &work, &prepared, PublicationPermit::Probe, 0) {
                Ok(outcome) => {
                    assert_ne!(outcome, "published", "Retained collection requires Queue pacing");
                    false
                }
                Err(error) if error.is::<super::super::NeedsPacing>() => {
                    assert_eq!(tx.total_changes(), before, "The probe leaves the receipt and offers intact");
                    assert!(!game_puzzles::has_occurrence(&tx, name, 0)?);
                    apply(&tx, &work, &prepared, PublicationPermit::Granted, 0)? == "published"
                }
                Err(error) => return Err(error),
            };
            let before = tx.total_changes();
            apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
            assert_eq!(tx.total_changes(), before, "A committed unit replays with zero writes");
            tx.commit()?;
            if index == 0 {
                db.execute("UPDATE game_puzzle_archive SET paused=1", [])?;
                assert!(offer(&db, 0, CollectionAdmission::RecentOnly)?["work"].is_null());
                drop(db);
                db = db::Database::open(&path)?;
                assert!(offer(&db, 0, CollectionAdmission::RecentOnly)?["work"].is_null());
                db.execute("UPDATE game_puzzle_archive SET paused=0", [])?;
            }
        }
        assert_eq!(completed, !found);
        assert_eq!(game_puzzles::has_occurrence(&db, name, 0)?, !found);
        assert_eq!(catalog::active_game_material(&db, name, 0)?, !found);
        assert_eq!(catalog::material_verdict_revision(&db, name, 0)?, 1);
    }
    for (table, expected) in [
        ("tactics", 1), ("cards", 1), ("learning", 0), ("prepared_queue", 1),
        ("attempts", 0), ("missed_game_tactics", 1),
    ] {
        assert_eq!(db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get::<_, i64>(0))?, expected, "{table}");
    }
    Ok(())
}

#[test]
fn current_mate_precedence_commits_without_practice_membership_lookup() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("mate-review.sqlite3"))?;
    let tx = db.transaction()?;
    let game = "mate-review";
    let fen = "4k3/8/3K4/2Q5/8/8/8/8 w - - 0 1";
    let board = chess::position(fen)?;
    let played = "d6c6";
    let prior = vec!["d6e6".into()];
    games::test_puzzle_game(&tx, game, None)?;
    games::missed_tactics::publish(
        &tx, games::missed_tactics::Finding {
            game, ply: 0, played, motif: "Earlier material", continuation: &prior,
        }, games::missed_tactics::Verdict::Material { revision: 1, scores: None },
    )?;
    game_puzzles::publish(&tx, game, 0, None, PuzzleTheme::Unclassified, played, fen, vec![
        crate::full_line::Branch { moves: prior, endings: vec![], checkmate_finish: false },
    ], false)?;
    let legal = chess::legal(&board);
    record(&tx, 2, game, &SimpleFinding {
        exchange: None, ply: 0, position: chess::position_id(&board), fen: fen.into(),
        played: played.into(), legal: legal.clone(), captures: vec![], forks: vec![], lines: vec![],
    }, false)?;
    let id = tx.last_insert_rowid();
    let frame: Vec<_> = legal.into_iter().map(|movement| Root {
        score: if movement == "c5f5" { Score::Mate { winner: Side::White, moves: 2 } }
            else { Score::Centipawns { white: 0 } },
        first_move: movement,
    }).collect();
    tx.execute("UPDATE simple_game_tactic_work SET cursor=?2,scores=?3,engine='fixture' WHERE id=?1",
        params![id, frame.len(), serde_json::to_string(&frame)?])?;
    let work = occurrence(&tx, id)?.context("Current material work")?.work;
    let prepared = prepare(&tx, &work, &Evidence::Terminal, &[], Instant::now() + Duration::from_secs(5))?;
    assert!(matches!(prepared, Prepared::Shared(None, true)));
    tx.flush_prepared_statement_cache();
    let withdrawal = AtomicBool::new(false);
    tx.authorizer(Some(move |context: AuthContext<'_>| match context.action {
        AuthAction::Select => {
            withdrawal.store(false, Relaxed);
            Authorization::Allow
        }
        AuthAction::Delete { table_name: "game_puzzle_collection" } => {
            withdrawal.store(true, Relaxed);
            Authorization::Allow
        }
        AuthAction::Read { table_name: "game_puzzle_collection", .. } if !withdrawal.load(Relaxed) =>
            Authorization::Deny,
        _ => Authorization::Allow,
    }));
    assert!(game_puzzles::has_mate_occurrence(&tx, game, 0).is_err());
    assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?, "kept");
    assert!(game_mates::has_material_mate(&tx, game, 0, fen, played)?);
    assert_eq!(tx.query_row("SELECT count(*) FROM missed_game_tactics WHERE game_id=?1",
        [game], |row| row.get::<_, i64>(0))?, 0);
    let before = tx.total_changes();
    assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?, "kept");
    assert_eq!(tx.total_changes(), before);
    tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    assert!(!game_puzzles::has_occurrence(&tx, game, 0)?);
    tx.commit()?;
    Ok(())
}

#[test]
fn retained_collection_mate_withdrawal_uses_queue_pacing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("retained-mate-pacing.sqlite3"))?;
    let tx = db.transaction()?;
    let game = "retained-mate";
    games::test_puzzle_game(&tx, game, None)?;
    let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
    let board = chess::position(fen)?;
    let finding = SimpleFinding {
        exchange: None, ply: 0, position: chess::position_id(&board), fen: fen.into(),
        played: "e1e2".into(), legal: chess::legal(&board), captures: vec!["a1a5".into()],
        forks: vec![], lines: vec![],
    };
    assert_eq!(record_collection(&tx, 1, game, &finding, false, false)?.changed, 1);
    let card = chess::id(&["game-puzzle-v1", game, "0"]);
    let exercise = crate::full_line::PublishedExercise::from_source(
        "game", &card, "saved-material".into(),
        chess::Route { fen: fen.into(), moves: finding.captures.clone() },
    )?.with_branches(vec![crate::full_line::Branch {
        moves: finding.captures.clone(), endings: vec![], checkmate_finish: false,
    }])?;
    crate::game_tactic_publication::publish_saved_material(
        &tx, game, 0, &finding.played, "Hanging piece", Some(PuzzleTheme::HangingPiece), &exercise,
    )?;
    let work: Work = serde_json::from_value(offer(&tx, 0, CollectionAdmission::RecentOnly)?["work"].clone())?;
    let prepared = Prepared::Shared(None, true);
    let before = tx.total_changes();
    let result = apply(&tx, &work, &prepared, PublicationPermit::Probe, 0);
    assert!(matches!(result, Err(error) if error.is::<super::super::NeedsPacing>()));
    assert_eq!(tx.total_changes(), before);
    assert!(catalog::active_game_material(&tx, game, 0)?);
    assert!(!game_mates::has_material_mate(&tx, game, 0, fen, &finding.played)?);

    assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Granted, 0)?, "kept");
    assert!(!catalog::active_game_material(&tx, game, 0)?);
    assert!(!game_puzzles::has_occurrence(&tx, game, 0)?);
    assert!(game_mates::has_material_mate(&tx, game, 0, fen, &finding.played)?);
    let before = tx.total_changes();
    assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?, "kept");
    assert_eq!(tx.total_changes(), before);
    tx.commit()?;
    Ok(())
}

#[test]
fn same_piece_found_verdict_is_fixed_before_study_enrollment() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("found-capture.sqlite3"))?;
    let tx = db.transaction()?;
    let game = "found-capture";
    let fen = "6k1/8/8/R2q4/8/8/8/3RK3 w - - 0 1";
    let board = chess::position(fen)?;
    let best = "d1d5";
    let played = "a5d5";
    let finding = SimpleFinding {
        exchange: None, ply: 0, position: chess::position_id(&board), fen: fen.into(),
        played: played.into(), legal: chess::legal(&board), captures: vec![best.into(), played.into()],
        forks: vec![], lines: vec![],
    };
    games::test_puzzle_game(&tx, game, None)?;
    record(&tx, 2, game, &finding, false)?;
    let id = tx.last_insert_rowid();
    let frame = scores(&board, &[(best, 650), (played, 300)]);
    tx.execute("UPDATE simple_game_tactic_work SET cursor=?2,scores=?3,engine='fixture' WHERE id=?1",
        params![id, frame.len(), serde_json::to_string(&frame)?])?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let work = occurrence(&tx, id)?.context("Review work")?.work;
    let prepared = prepare(&tx, &work, &Evidence::Terminal, &[], deadline)?;
    assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?, "kept");
    let miss_count = || tx.query_row("SELECT count(*) FROM missed_game_tactics WHERE game_id=?1",
        [game], |row| row.get::<_, i64>(0));
    assert_eq!(miss_count()?, 0);
    assert!(!game_puzzles::has_occurrence(&tx, game, 0)?);

    let pending = occurrence(&tx, id)?.context("Unpublished Study work")?.work;
    assert_eq!(apply(&tx, &pending, &Prepared::Restart, PublicationPermit::Probe, 0)?, "kept");
    assert!(matches!(load_exchange_progress(&tx, id)?.reviewed, Some(exchange::ReviewedMotif::Ordinary)));
    tx.execute("UPDATE simple_game_tactic_work SET cursor=?2,scores=?3,engine='second fixture' WHERE id=?1",
        params![id, frame.len(), serde_json::to_string(&frame)?])?;
    let pending = occurrence(&tx, id)?.context("Rescored Study work")?.work;
    let prepared = prepare(&tx, &pending, &Evidence::Terminal, &[], deadline)?;
    assert_eq!(apply(&tx, &pending, &prepared, PublicationPermit::Granted, 0)?, "kept");
    assert_eq!(miss_count()?, 0);
    assert!(!game_puzzles::has_occurrence(&tx, game, 0)?);
    assert!(!catalog::active_game_material(&tx, game, 0)?);
    assert_eq!(catalog::material_verdict_revision(&tx, game, 0)?, 2);
    tx.commit()?;
    Ok(())
}

#[test]
fn retained_collection_settles_catalog_independently_of_games_review() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("retained-independent.sqlite3"))?;
    let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
    let board = chess::position(fen)?;
    let finding = SimpleFinding {
        exchange: None, ply: 0, position: chess::position_id(&board), fen: fen.into(),
        played: "e1e2".into(), legal: chess::legal(&board), captures: vec!["a1a5".into()],
        forks: vec![], lines: vec![],
    };
    for (game, newer) in [("newer-review", true), ("unavailable-review", false)] {
        let tx = db.transaction()?;
        games::test_puzzle_game(&tx, game, None)?;
        record_collection(&tx, 1, game, &finding, false, false)?;
        if newer {
            games::missed_tactics::publish(&tx, games::missed_tactics::Finding {
                game, ply: 0, played: &finding.played, motif: "Current verdict", continuation: &finding.captures,
            }, games::missed_tactics::Verdict::Material { revision: 2, scores: None })?;
            games::missed_tactics::accept_material_verdict(&tx, game, 0, 2)?;
        }
        tx.commit()?;
        let work: Work = serde_json::from_value(offer(&db, 0, CollectionAdmission::RecentOnly)?["work"].clone())?;
        let prepared = Prepared::Collection(Some(CollectionLesson::captures(PuzzleTheme::HangingPiece, finding.captures.clone())));
        if !newer {
            db.flush_prepared_statement_cache();
            db.authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read { table_name: "missed_game_tactics", .. } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
        }
        let tx = db.transaction()?;
        assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Granted, 0)?, "published");
        tx.commit()?;
        let tx = db.transaction()?;
        let before = tx.total_changes();
        assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?, "published");
        assert_eq!(tx.total_changes(), before);
        tx.commit()?;
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert_eq!(catalog::material_verdict_revision(&db, game, 0)?, 1);
        assert_eq!(games::missed_tactics::material_verdict_revision(&db, game, 0)?, if newer { 2 } else { 0 });
        assert!(catalog::active_game_material(&db, game, 0)?);
        assert!(game_puzzles::has_occurrence(&db, game, 0)?);
        if newer {
            assert_eq!(db.query_row("SELECT motif FROM missed_game_tactics WHERE game_id=?1", [game],
                |row| row.get::<_, String>(0))?, "Current verdict");
        }
    }
    Ok(())
}

#[test]
fn review_only_exchange_commits_and_replays_without_catalog() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("review-only-exchange.sqlite3");
    let mut db = db::Database::init(&path)?;
    let game = "review-only-exchange";
    let fen = "6k1/8/4p3/3q4/8/8/8/3R2K1 w - - 0 1";
    let played = "g1f1";
    let board = chess::position(fen)?;
    let tx = db.transaction()?;
    games::test_puzzle_game(&tx, game, None)?;
    record(&tx, 2, game, &SimpleFinding {
        exchange: None, ply: 0, position: chess::position_id(&board), fen: fen.into(),
        played: played.into(), legal: chess::legal(&board), captures: vec![], forks: vec![],
        lines: vec![],
    }, false)?;
    let id = tx.last_insert_rowid();
    let frame = scores(&board, &[("d1d5", 100), ("g1h2", 75), (played, -100)]);
    tx.execute("UPDATE simple_game_tactic_work SET cursor=?2,scores=?3,engine='fixture' WHERE id=?1",
        params![id, frame.len(), serde_json::to_string(&frame)?])?;
    tx.commit()?;

    let work = occurrence(&db, id)?.context("Games review work")?.work;
    let prepared = Prepared::SharedReview {
        review: Review { missed: Some(Missed {
            motif: "Winning exchange", moves: vec!["d1d5".into(), "e6d5".into()],
            played_cp: Some(-100), chosen_cp: 100, best_cp: 100,
        }), ..Review::default() },
        gain: Some(4), may_enroll: false, motif: exchange::ReviewedMotif::Exchange,
    };
    db.flush_prepared_statement_cache();
    db.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Insert { table_name: "catalog_game_material_verdicts" } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    let tx = db.transaction()?;
    assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?, "kept");
    tx.commit()?;
    let tx = db.transaction()?;
    let before = tx.total_changes();
    assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?, "kept");
    assert_eq!(tx.total_changes(), before);
    tx.commit()?;
    let read_review = |db: &Connection| -> Result<(String, i16, i64)> {
        Ok(db.query_row(
            "SELECT m.movement,e.material_gain,m.best_cp FROM missed_game_tactics m
                 JOIN game_review_exercise e ON e.game=m.game_id AND e.ply=m.ply
                 WHERE m.game_id=?1 AND m.ply=0", [game],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?)
    };
    let accepted = read_review(&db)?;
    assert_eq!(accepted, ("d1d5".into(), 4, 100));
    assert_eq!(games::missed_tactics::material_verdict_revision(&db, game, 0)?, 2);
    assert_eq!(catalog::material_verdict_revision(&db, game, 0)?, 0);

    let seal = occurrence(&db, id)?.context("Separate Catalog verdict work")?.work;
    let prepared = prepare(&db, &seal, &Evidence::Terminal, &[], Instant::now() + Duration::from_secs(5))?;
    assert!(matches!(prepared, Prepared::Shared(None, false)));
    let tx = db.transaction()?;
    assert!(apply(&tx, &seal, &prepared, PublicationPermit::Probe, 0).is_err());
    tx.rollback()?;
    assert_eq!(read_review(&db)?, accepted);

    db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    let tx = db.transaction()?;
    assert_eq!(apply(&tx, &seal, &prepared, PublicationPermit::Probe, 0)?, "kept");
    tx.commit()?;
    assert_eq!(read_review(&db)?, accepted);
    assert_eq!(catalog::material_verdict_revision(&db, game, 0)?, 2);
    assert!(!game_puzzles::has_occurrence(&db, game, 0)?);
    assert!(!catalog::active_game_material(&db, game, 0)?);
    Ok(())
}

#[test]
fn qualified_exchange_enrolls_without_a_matching_games_projection() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("optional-review-link.sqlite3"))?;
    let fen = "6k1/8/4p3/R2q4/8/8/8/3R2K1 w - - 0 1";
    let board = chess::position(fen)?;
    let root = "d1d5";
    let played = "g1f1";
    let alternative = "a5d5";
    let proof = vec![root.into(), "e6d5".into(), alternative.into()];
    let frame = scores(&board, &[(root, 100), (alternative, 80), (played, -100)]);
    for (game, variation, deny_projection) in [
        ("unavailable", proof.clone(), true),
        ("divergent", vec![root.into()], false),
        ("compatible", proof.clone(), false),
    ] {
        let tx = db.transaction()?;
        games::test_puzzle_game(&tx, game, None)?;
        record(&tx, 2, game, &SimpleFinding {
            exchange: None, ply: 0, position: chess::position_id(&board), fen: fen.into(),
            played: played.into(), legal: chess::legal(&board), captures: vec![], forks: vec![], lines: vec![],
        }, false)?;
        let id = tx.last_insert_rowid();
        tx.execute("UPDATE simple_game_tactic_work SET cursor=?2,review_saved=1,scores=?3,engine='fixture' WHERE id=?1",
            params![id, frame.len(), serde_json::to_string(&frame)?])?;
        games::missed_tactics::publish(&tx, games::missed_tactics::Finding {
            game, ply: 0, played, motif: "Winning exchange", continuation: &variation,
        }, games::missed_tactics::Verdict::Material { revision: 2, scores: None })?;
        games::missed_tactics::accept_material_verdict(&tx, game, 0, 2)?;
        tx.commit()?;
        let pending = occurrence(&db, id)?.context("Paced exchange lesson")?.work;
        let lesson = Prepared::Shared(Some(SharedLesson {
            comparison: ComparisonAddress::Capture,
            theme: PuzzleTheme::WinningExchange,
            branches: [root, alternative].into_iter().map(|answer| crate::full_line::Branch {
                moves: vec![answer.into()], endings: vec![], checkmate_finish: false,
            }).collect(),
            demonstrations: vec![
                game_tactic_feedback::Demonstration { moves: proof.clone(), gain: 5 },
                game_tactic_feedback::Demonstration { moves: vec![alternative.into(), "e6d5".into(), root.into()], gain: 5 },
            ],
            evidence: Evidence::Evaluated { depth: DEPTH, engine: "fixture".into(), lines: frame.clone() },
        }), false);
        if deny_projection {
            db.flush_prepared_statement_cache();
            db.authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read { table_name: "missed_game_tactics", .. } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
        }
        let tx = db.transaction()?;
        assert_eq!(apply(&tx, &pending, &lesson, PublicationPermit::Granted, 0)?, "published");
        tx.commit()?;
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert!(catalog::active_game_material(&db, game, 0)?);
        assert!(game_puzzles::has_occurrence(&db, game, 0)?);
        assert_eq!(db.query_row("SELECT continuation FROM missed_game_tactics WHERE game_id=?1", [game],
            |row| row.get::<_, String>(0))?, serde_json::to_string(&variation)?);
        assert_eq!(db.query_row("SELECT EXISTS(SELECT 1 FROM game_review_exercise WHERE game=?1 AND puzzle IS NOT NULL)",
            [game], |row| row.get::<_, bool>(0))?, game == "compatible");
        if game == "compatible" {
            let card = chess::id(&["game-puzzle-v1", game, "0"]);
            let exercise = crate::full_line_store::game_exercise_for_card(&db, &card)?.context("Accepted exercise")?;
            assert_eq!(exercise.route().moves, [root]);
            for accepted in [root, alternative] {
                crate::study_store::issue(&db, Some((&card, "tactic")))?;
                let state = crate::study_store::state(&db)?.context("Issued Study activity")?;
                let play = crate::full_line_store::for_review(&db, state)?.context("Issued full-line play")?;
                let dataset = db::dataset(&db)?;
                let reply = crate::review::move_full_line(&mut db, crate::full_line::Move {
                    dataset, play, step: 0, played: Some(accepted.into()),
                }, crate::review::FullLineSurface::Study)?;
                let result = serde_json::to_value(reply)?;
                assert_eq!(result["result"]["rating"], "Good");
                assert_eq!(result["solution"]["moves"][0], accepted);
            }
        }
    }
    Ok(())
}

#[test]
fn near_best_safe_capture_remains_visible_without_a_unique_study_answer() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("safe-capture.sqlite3"))?;
    let tx = db.transaction()?;
    let game = "safe-capture";
    let fen = "6k1/r7/4p3/3r4/5N2/8/8/R5K1 w - - 0 1";
    let board = chess::position(fen)?;
    let quiet = "g1f2";
    let clean = "a1a7";
    let exchange = "f4d5";
    assert!(chess::clean_piece_capture(&board, chess::parse_move(&board, clean)?));
    let finding = SimpleFinding {
        exchange: Some(crate::scanner::ExchangeCandidates {
            start: fen.into(), history: vec![], complete: true,
            roots: vec![crate::scanner::ExchangeCandidate { gain: 2, witness: vec![exchange.into(), "e6d5".into()] }],
        }),
        ply: 0, position: chess::position_id(&board), fen: fen.into(), played: quiet.into(),
        legal: chess::legal(&board), captures: vec![clean.into()], forks: vec![], lines: vec![],
    };
    games::test_puzzle_game(&tx, game, None)?;
    record(&tx, 2, game, &finding, false)?;
    let id = tx.last_insert_rowid();
    let frame = scores(&board, &[(exchange, 400), (clean, 390), (quiet, 100)]);
    tx.execute("UPDATE simple_game_tactic_work SET cursor=?2,scores=?3,engine='fixture' WHERE id=?1",
        params![id, frame.len(), serde_json::to_string(&frame)?])?;
    let work = occurrence(&tx, id)?.context("Current material work")?.work;
    let prepared = prepare(&tx, &work, &Evidence::Terminal, &[], Instant::now() + Duration::from_secs(5))?;
    tx.flush_prepared_statement_cache();
    tx.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Read { table_name: "game_puzzle_collection", .. } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    assert!(game_puzzles::has_mate_occurrence(&tx, game, 0).is_err());
    assert_eq!(apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?, "kept");
    tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    assert_eq!(tx.query_row("SELECT movement FROM missed_game_tactics WHERE game_id=?1",
        [game], |row| row.get::<_, String>(0))?, clean);
    assert!(!catalog::active_game_material(&tx, game, 0)?);
    assert!(!game_puzzles::has_occurrence(&tx, game, 0)?);
    tx.commit()?;
    Ok(())
}

#[test]
fn current_review_keeps_better_captures_during_retained_catalog_settlement() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("material-review.sqlite3"))?;
    let game = "review";
    let fen = "4k3/2q5/1B2n3/7r/6N1/8/8/4R1K1 w - - 0 1";
    let board = chess::position(fen)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let finding = SimpleFinding {
        exchange: None, ply: 0, position: chess::position_id(&board), fen: fen.into(),
        played: "g1f1".into(), legal: chess::legal(&board), captures: vec!["b6c7".into()],
        forks: forks::roots(&board, deadline)?, lines: vec![],
    };
    let tx = db.transaction()?;
    games::test_puzzle_game(&tx, game, None)?;
    record(&tx, 1, game, &finding, false)?;
    let prior = tx.last_insert_rowid();
    record(&tx, 2, game, &finding, false)?;
    let current = tx.last_insert_rowid();
    let card = chess::id(&["game-puzzle-v1", game, "0"]);
    let saved = crate::full_line::PublishedExercise::from_source(
        "game", &card, "old".into(), chess::Route { fen: fen.into(), moves: finding.captures.clone() },
    )?.with_branches(vec![crate::full_line::Branch {
        moves: finding.captures.clone(), endings: vec![], checkmate_finish: false,
    }])?;
    crate::game_tactic_publication::publish_saved_material(
        &tx, game, 0, &finding.played, "Old explanation", None, &saved,
    )?;
    let frame = scores(&board, &[("b6c7", 400), ("g4f6", 0)]);
    for id in [prior, current] {
        tx.execute(
            "UPDATE simple_game_tactic_work SET cursor=?2,scores=?3,engine='fixture',review_saved=?4 WHERE id=?1",
            params![id, frame.len() + usize::from(id == prior), serde_json::to_string(&frame)?, id == prior],
        )?;
    }
    let last_probe = 2 * (exchange::DEFENSE_LIMIT + exchange::TEACHING_LIMIT);
    tx.execute("UPDATE simple_game_tactic_work SET exchange_step=?2 WHERE id=?1", params![current, last_probe])?;
    let work = occurrence(&tx, current)?.context("Current material work")?.work;
    let accepted = prepare(&tx, &work, &Evidence::Terminal, &[], deadline)?;
    assert_eq!(apply(&tx, &work, &accepted, PublicationPermit::Probe, 0)?, "kept");
    assert_eq!(tx.query_row("SELECT movement FROM game_better_captures WHERE game_id=?1", [game],
        |row| row.get::<_, String>(0))?, "b6c7");
    assert_eq!(catalog::material_verdict_revision(&tx, game, 0)?, 0);
    assert_eq!(games::missed_tactics::material_verdict_revision(&tx, game, 0)?, 2);
    assert_eq!(tx.query_row("SELECT exchange_step FROM simple_game_tactic_work WHERE id=?1",
        [current], |row| row.get::<_, usize>(0))?, last_probe + 1);
    let prior = occurrence(&tx, prior)?.context("Retained material work")?.work;
    assert_eq!(apply(&tx, &prior, &Prepared::Finish(None), PublicationPermit::Granted, 0)?, "kept");
    assert_eq!(catalog::material_verdict_revision(&tx, game, 0)?, 1);
    assert!(!catalog::active_game_material(&tx, game, 0)?);
    assert_eq!(tx.query_row("SELECT revision FROM missed_game_tactics WHERE game_id=?1", [game],
        |row| row.get::<_, i64>(0))?, 2);
    assert_eq!(tx.query_row("SELECT count(*) FROM game_review_exercise WHERE game=?1 AND puzzle IS NOT NULL", [game],
        |row| row.get::<_, i64>(0))?, 0);
    tx.commit()?;
    Ok(())
}

#[test]
fn direct_capture_at_thirty_beats_the_higher_scored_fork() -> Result<()> {
    let board = chess::position(FORK_AND_CAPTURE)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let candidates = Candidates {
        exchange: None,
        captures: vec!["d8d4".into()],
        forks: forks::roots(&board, deadline)?,
        lines: Vec::new(),
    };
    for (gap, expected) in [(30, "d8d4"), (31, "d8h4")] {
        let lines = scores(&board, &[("d8h4", 400), ("d8d4", 400 - gap)]);
        let (choice, best, _) = best_material(&board, &candidates, &lines, "a7a6", false, deadline)?
            .context("Expected a material opportunity")?;
        assert_eq!(choice.payoff.movements[0], expected);
        assert_eq!(best, 400);
    }
    let equivalent_play = scores(&board, &[("d8h4", 400), ("d8d4", 375), ("a7a6", 370)]);
    assert!(best_material(&board, &candidates, &equivalent_play, "a7a6", false, deadline)?.is_none());
    Ok(())
}

#[test]
fn ready_archive_continuation_gets_a_turn_after_eight_fresh_commits() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("scheduler.sqlite3");
    let mut db = db::Database::init(&path)?;
    let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
    let board = chess::position(fen)?;
    let finding = SimpleFinding {
        exchange: None,
        ply: 0,
        position: chess::position_id(&board),
        fen: fen.into(),
        played: "e1e2".into(),
        legal: chess::legal(&board),
        captures: vec!["a1a5".into()],
        forks: Vec::new(),
        lines: Vec::new(),
    };
    let enqueue = |db: &mut Connection, game, archive| -> Result<()> {
        let tx = db.transaction()?;
        games::test_puzzle_game(&tx, game, None)?;
        assert_eq!(record(&tx, 1, game, &finding, archive)?, 1);
        tx.commit()?;
        Ok(())
    };
    let step = |db: &mut Connection, game| -> Result<Work> {
        let offered = offer(db, 0, CollectionAdmission::RecentAndArchive)?;
        let work: Work = serde_json::from_value(offered["work"].clone())?;
        assert_eq!(work.game, game);
        let root = offered["root"].as_str().context("Scored root offer")?;
        let evidence = Evidence::Evaluated {
            depth: DEPTH,
            engine: "fixture".into(),
            lines: scores(&board, &[("a1a5", 400)])
                .into_iter()
                .filter(|line| line.first_move == root)
                .collect(),
        };
        let prepared = prepare(
            db,
            &work,
            &evidence,
            &[],
            Instant::now() + Duration::from_secs(5),
        )?;
        let tx = db.transaction()?;
        apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
        let after = tx.total_changes();
        apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
        assert_eq!(
            tx.total_changes(),
            after,
            "An exact retry cannot spend a turn"
        );
        tx.commit()?;
        Ok(work)
    };

    enqueue(&mut db, "archive-started", true)?;
    step(&mut db, "archive-started")?;
    enqueue(&mut db, "archive-new", true)?;
    for game in ["fresh-1", "fresh-2", "fresh-3"] {
        enqueue(&mut db, game, false)?;
    }
    for _ in 0..8 {
        step(&mut db, "fresh-1")?;
    }
    drop(db);
    let mut db = db::Database::init(&path)?;
    let archive = step(&mut db, "archive-started")?;
    assert!(matches!(
        archive.kind,
        FindingKind::Simple { cursor: 1, .. }
    ));
    step(&mut db, "fresh-1")?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_study_and_game_review_get_turns_across_both_origins() -> Result<()> {
    use crate::{tactic_worker_protocol as wire, tactic_worker_socket, writer::Writer};
    use tokio::net::UnixStream;

    let directory = tempfile::tempdir_in("/tmp")?;
    let path = directory.path().join("fairness.sqlite3");
    let mut db = db::Database::init(&path)?;
    let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
    let board = chess::position(fen)?;
    let finding = SimpleFinding {
        exchange: None,
        ply: 0,
        position: chess::position_id(&board),
        fen: fen.into(),
        played: "e1e2".into(),
        legal: chess::legal(&board),
        captures: vec!["a1a5".into()],
        forks: vec![],
        lines: vec![],
    };
    let evaluated = |root: &str| Evidence::Evaluated {
        depth: DEPTH,
        engine: "fixture".into(),
        lines: scores(&board, &[("a1a5", 400)])
            .into_iter()
            .filter(|line| line.first_move == root)
            .collect(),
    };
    let now = chrono::Utc::now().timestamp();
    let game_day = chrono::Utc::now().date_naive().to_string();
    let ready = [
        ("fresh-study-1", false, true),
        ("fresh-study-2", false, true),
        ("archive-study-1", true, true),
        ("archive-study-2", true, true),
        ("archive-study-3", true, true),
        ("fresh-review", false, false),
        ("archive-review", true, false),
    ];
    for (game, archive, reviewed) in ready {
        let tx = db.transaction()?;
        games::test_puzzle_game(&tx, game, Some(&game_day))?;
        record(&tx, 1, game, &finding, archive)?;
        let id = tx.last_insert_rowid();
        if reviewed {
            for evidence in finding.legal.iter().map(|root| evaluated(root))
                .chain([Evidence::Terminal])
            {
                let work = occurrence(&tx, id)?.context("Seeded occurrence")?.work;
                let prepared = prepare(&tx, &work, &evidence, &[], Instant::now() + Duration::from_secs(5))?;
                apply(&tx, &work, &prepared, PublicationPermit::Probe, now)?;
            }
        }
        tx.commit()?;
    }
    // A saturated Study-phase quantum is possible with fresh fork follow-up turns.
    db.execute(
        "UPDATE simple_tactic_scheduling SET fresh_turns=?1 WHERE review_saved=1",
        [FRESH_TURNS],
    )?;
    assert!(matches!(
        crate::queue_store::maintenance_order(&db, now)?,
        crate::queue_store::MaintenanceOrder::Preparing
    ));
    let writer = Writer::start(db, None)?;
    let (_shutdown, stop) = tokio::sync::watch::channel(false);
    let _handoff = tactic_worker_socket::start(&path, writer.clone(), stop)?;
    let reader = db::Database::read(&path)?;
    let request = |message| {
        let socket = wire::socket_path(&path);
        async move {
            let mut stream = UnixStream::connect(socket).await?;
            wire::send(&mut stream, &message).await?;
            Ok::<Value, anyhow::Error>(wire::read(&mut stream).await?)
        }
    };
    let next = || async {
        let offer = request(wire::Request::NextShared).await?;
        let work: Work = serde_json::from_value(offer["work"].clone())?;
        let evidence = if let Some(root) = offer["root"].as_str() {
            serde_json::to_value(evaluated(root))?
        } else {
            offer["evidence"].clone()
        };
        Ok::<_, anyhow::Error>((work, evidence))
    };
    let submit = |work, evidence| request(wire::Request::Submit { work, evidence, followups: vec![] });
    let defer = |work| request(wire::Request::Retry { work, error: Failure::Busy });

    let (archive, evidence) = next().await?;
    assert_eq!(archive.game, "archive-study-1");
    assert_eq!(submit(archive.clone(), evidence).await?["status"], "queue_deferred");
    assert_eq!(next().await?.0.token, archive.token);
    assert_eq!(defer(archive).await?["status"], "ok");

    let (fresh_review, evidence) = next().await?;
    assert_eq!(fresh_review.game, "fresh-review");
    assert!(matches!(fresh_review.kind, FindingKind::Simple { cursor: 0, .. }));
    assert_eq!(submit(fresh_review.clone(), evidence.clone()).await?["status"], "ok");
    assert_eq!(submit(fresh_review, evidence).await?["status"], "ok");

    let (fresh_study, evidence) = next().await?;
    assert_eq!(fresh_study.game, "fresh-study-1");
    assert_eq!(submit(fresh_study.clone(), evidence).await?["status"], "queue_deferred");
    assert_eq!(defer(fresh_study).await?["status"], "ok");

    let mut review_saved = false;
    let mut archive_review_served = false;
    for _ in 0..(2 * finding.legal.len() + 12) {
        let (work, evidence) = next().await?;
        let game = work.game.as_str();
        let reply = submit(work.clone(), evidence).await?;
        if reply["status"] == "queue_deferred" {
            assert_eq!(defer(work).await?["status"], "ok");
        } else {
            assert_eq!(reply["status"], "ok", "{reply}");
            archive_review_served |= game == "archive-review";
            review_saved = games::missed_tactics::material_verdict_revision(&reader, "fresh-review", 0)? > 0;
            if review_saved {
                break;
            }
        }
    }
    assert!(archive_review_served, "The review phase must honor the archive quantum");
    assert!(review_saved, "Games must review a new position under held Queue");
    let movement: String = reader.query_row(
        "SELECT movement FROM missed_game_tactics WHERE game_id='fresh-review' AND ply=0",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(movement, "a1a5");
    assert_eq!(reader.query_row("SELECT count(*) FROM tactics", [], |row| row.get::<_, usize>(0))?, 0);

    writer.foreground(move |db| {
        while !crate::queue_store::seed_batch(db)? {}
        crate::daily_store::prepare_test_day(db, now)
    }).await?;
    let (study, evidence) = next().await?;
    assert_eq!(evidence["status"], "terminal");
    assert_ne!(study.game, "archive-review");
    let accepted = submit(study, evidence).await?;
    assert_eq!(accepted, json!({"status":"ok","outcome":"published"}));
    Ok(())
}

#[test]
fn games_review_is_independent_and_retained_publishers_use_accepted_verdicts() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("simplest.sqlite3");
    let mut writer = db::Database::init(&path)?;
    let pgn = "[White \"Learner\"]\n[Black \"Opponent\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"4k3/2q5/1B2n3/7r/6N1/8/8/4R1K1 w - - 0 1\"]\n\n1. Kf1 1/2-1/2";
    let archived = games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
    let games::Acceptance::Added(game) = games::accept_game(&writer, &archived)? else {
        panic!("fixture game is new");
    };
    let fen = "4k3/2q5/1B2n3/7r/6N1/8/8/4R1K1 w - - 0 1";
    let board = chess::position(fen)?;
    let legal = chess::legal(&board);
    let deadline = Instant::now() + Duration::from_secs(5);
    let finding = SimpleFinding {
        exchange: None,
        ply: 0,
        position: chess::position_id(&board),
        fen: fen.into(),
        played: "g1f1".into(),
        legal,
        captures: vec!["b6c7".into()],
        forks: forks::roots(&board, deadline)?,
        lines: line_tactics::roots(&board, line_tactics::Family::Pin, deadline)?,
    };
    let fork = finding
        .forks
        .iter()
        .find(|root| root.movement == "g4f6")
        .context("The position has a real fork competitor")?;
    let pin = finding
        .lines
        .iter()
        .find(|root| root.movement == "b6c7")
        .context("The position has a legal pin capture")?;
    assert!(
        line_tactics::prove(&board, pin, deadline)?
            .context("Proved pin")?
            .payoff
            .forced_plies
            < forks::payoff(&board, fork, deadline)?
                .context("Proved fork")?
                .forced_plies
    );
    let tx = writer.transaction()?;
    assert_eq!(record(&tx, 1, &game, &finding, false)?, 1);
    tx.commit()?;
    let mut replay = None;
    loop {
        let next = offer(&writer, 0, CollectionAdmission::RecentAndArchive)?;
        let work: Work = serde_json::from_value(next["work"].clone())?;
        let evidence = if let Some(root) = next["root"].as_str() {
            Evidence::Evaluated {
                engine: "fixture".into(),
                depth: DEPTH,
                lines: scores(&board, &[("g4f6", 400), ("b6c7", 370)])
                    .into_iter()
                    .filter(|line| line.first_move == root)
                    .collect(),
            }
        } else {
            Evidence::Terminal
        };
        let prepared = prepare(&writer, &work, &evidence, &[], deadline)?;
        let reviewed = matches!(prepared, Prepared::Review(_));
        let tx = writer.transaction()?;
        apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
        tx.commit()?;
        if reviewed {
            break;
        }
        if replay.is_none() {
            replay = Some((work, evidence));
            drop(writer);
            writer = db::Database::init(&path)?;
            let (old, evidence) = replay.as_ref().unwrap();
            assert!(matches!(
                prepare(&writer, old, evidence, &[], deadline)?,
                Prepared::Replay(_)
            ));
        }
    }
    let dataset = db::dataset(&writer)?;
    let mut reader = db::Database::read(&path)?;
    reader.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Read {
            table_name: "metadata" | "games" | "missed_game_tactics" | "game_review_exercise",
            ..
        }
        | AuthAction::Select
        | AuthAction::Function { .. }
        | AuthAction::Transaction { .. } => Authorization::Allow,
        _ => Authorization::Deny,
    }));
    let page = games::missed_tactics::browse(
        &mut reader,
        serde_json::from_value(json!({"dataset":dataset}))?,
    )?;
    let page = serde_json::to_value(page)?;
    assert_eq!(page["rows"].as_array().unwrap().len(), 1);
    assert!(page["rows"][0].get("exercise").is_none());
    let next = offer(&writer, 0, CollectionAdmission::RecentAndArchive)?;
    let work: Work = serde_json::from_value(next["work"].clone())?;
    let prepared = prepare(&writer, &work, &Evidence::Terminal, &[], deadline)?;
    assert!(matches!(prepared, Prepared::Finish(None)));
    let tx = writer.transaction()?;
    apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
    tx.commit()?;
    assert_eq!(
        writer.query_row("SELECT count(*) FROM tactics", [], |row| row
            .get::<_, usize>(0))?,
        0
    );

    // A saved predecessor lane may deliver a different answer after the new verdict.
    let tx = writer.transaction()?;
    let legacy = crate::scanner::LineFinding {
        ply: 0,
        position: finding.position.clone(),
        fen: fen.into(),
        played: finding.played.clone(),
        roots: finding.lines,
    };
    super::super::record_line(&tx, "pin", 1, &game, &legacy)?;
    tx.commit()?;
    let legacy_work =
        super::super::next(&writer, 0)?.context("Expected retained line offer")?;
    let legacy_evidence = super::super::test_support::fixture_evidence(&legacy_work, "b6c7")?;
    assert_eq!(
        super::super::submit(&mut writer, &legacy_work, &legacy_evidence, deadline)?,
        "kept"
    );
    assert_eq!(
        writer.query_row("SELECT count(*) FROM tactics", [], |row| row
            .get::<_, usize>(0))?,
        0
    );
    let tx = writer.transaction()?;
    games::record_capture(
        &tx,
        &game,
        crate::scanner::CAPTURE_V1,
        &crate::scanner::CaptureFinding {
            ply: 0,
            position: finding.position.clone(),
            fen: fen.into(),
            played: finding.played.clone(),
            captures: vec!["b6c7".into()],
        },
    )?;
    super::super::record_fork(
        &tx,
        super::super::ForkFinding {
            game: &game,
            ply: 0,
            detector_version: 1,
            position: &finding.position,
            played: &finding.played,
            fen,
            roots: &finding.forks,
        },
    )?;
    tx.commit()?;

    for kind in [FindingKind::Capture, FindingKind::Fork] {
        let (table, root) = match kind {
            FindingKind::Capture => ("capture_qualification", "b6c7"),
            FindingKind::Fork => ("fork_findings", "g4f6"),
            _ => unreachable!(),
        };
        let work = super::super::next(&writer, 0)?.context("Saved predecessor offer")?;
        assert_eq!(work.kind, kind);
        let evidence = super::super::test_support::fixture_evidence(&work, root)?;
        writer.flush_prepared_statement_cache();
        writer.authorizer(Some(move |context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name: "simple_game_tactic_work", .. } => Authorization::Deny,
            AuthAction::Insert { .. } | AuthAction::Delete { .. } => Authorization::Deny,
            AuthAction::Update { table_name, .. }
                if table_name != table
                    && table_name != "capture_status"
                    && table_name != "fork_status" =>
            {
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        // The former publication gate must fail under this exact policy.
        let old_gate = writer.query_row(
            "SELECT EXISTS(SELECT 1 FROM simple_game_tactic_work
                 WHERE game_id=?1 AND ply=?2 AND outcome IS NOT NULL)",
            params![game, 0],
            |row| row.get::<_, bool>(0),
        );
        assert!(old_gate.is_err(), "the predecessor read must be denied");
        assert_eq!(
            super::super::submit(&mut writer, &work, &evidence, deadline)?,
            "kept",
        );
        let saved: (String, Option<String>) = writer.query_row(
            &format!("SELECT outcome,evidence FROM {table} WHERE game_id=?1 AND ply=0"),
            [&game],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(
            saved,
            ("kept".into(), Some(serde_json::to_string(&evidence)?))
        );
        let before = writer.total_changes();
        assert_eq!(
            super::super::submit(&mut writer, &work, &evidence, deadline)?,
            "kept",
        );
        assert_eq!(writer.total_changes(), before);
    }
    Ok(())
}
