//! Exercise the predecessor receipt and the shared publication writer in both orders.
use super::*;
use crate::{
    capture_publication::{
        self,
        test_support::{fixture_evidence, test_deadline},
    },
    scanner::CaptureFinding,
};

const FEN: &str = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";
const PLAYED: &str = "e8e6";
const CAPTURE: &str = "d8d4";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AcceptanceOrder {
    BeforeMigration,
    BeforeReviewCommit,
    BeforeLessonCommit,
    AfterLessonCommit,
}

fn open_fixture(path: &std::path::Path) -> Result<(Connection, String, Work, Evidence)> {
    let mut db = db::Database::predecessor(path, db::OPENING_CORRECTION_SCHEMA)?;
    let pgn = format!(
        "[White \"Opponent\"]\n[Date \"2026.12.01\"]\n[Black \"Learner\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{FEN}\"]\n\n15... Re6 1/2-1/2"
    );
    let archived = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
    let games::Acceptance::Added(game) = games::accept_game(&db, &archived)? else {
        anyhow::bail!("fixture must archive a new game");
    };
    let board = chess::position(FEN)?;
    assert!(chess::mates::prove(&board, test_deadline())?.is_none());
    games::record_capture(
        &db,
        &game,
        1,
        &CaptureFinding {
            ply: 0,
            position: chess::position_id(&board),
            fen: FEN.into(),
            played: PLAYED.into(),
            captures: vec![CAPTURE.into()],
        },
    )?;
    let tx = db.transaction()?;
    assert!(matches!(
        catalog::qualify_game_tactic(&tx, &game, 0, FEN, PLAYED, Some(&[CAPTURE.into()]))?,
        catalog::GameTacticQualification::Published
    ));
    tx.execute(
        "UPDATE capture_qualification SET outcome='narrowed',evidence='null' WHERE game_id=?1",
        [&game],
    )?;
    tx.execute(
        "INSERT INTO capture_answer_recheck(game_id,ply) VALUES(?1,0)",
        [&game],
    )?;
    tx.commit()?;
    let legacy = capture_publication::next(&db, 0)?.context("predecessor work")?;
    let mut evidence = fixture_evidence(&legacy, CAPTURE)?;
    let Evidence::Evaluated { lines, .. } = &mut evidence else {
        unreachable!()
    };
    assert_eq!(lines[0].first_move, CAPTURE);
    lines[0].score = Score::Mate {
        winner: Side::Black,
        moves: 4,
    };
    Ok((db, game, legacy, evidence))
}

fn finish_root_scores(db: &mut Connection, game: &str) -> Result<Work> {
    let board = chess::position(FEN)?;
    let tx = db.transaction()?;
    record(
        &tx,
        1,
        game,
        &SimpleFinding {
            exchange: None,
            ply: 0,
            position: chess::position_id(&board),
            fen: FEN.into(),
            played: PLAYED.into(),
            legal: chess::legal(&board),
            captures: vec![CAPTURE.into()],
            forks: Vec::new(),
            lines: Vec::new(),
        },
        true,
    )?;
    tx.commit()?;
    loop {
        let next = offer(db, 0, CollectionAdmission::RecentAndArchive)?;
        let work: Work = serde_json::from_value(next["work"].clone())?;
        let Some(movement) = next["root"].as_str() else {
            return Ok(work);
        };
        let evidence = Evidence::Evaluated {
            depth: DEPTH,
            engine: "deep-fixture".to_owned(),
            lines: vec![Root {
                first_move: movement.to_owned(),
                score: Score::Centipawns {
                    white: if movement == CAPTURE { -400 } else { 0 },
                },
            }],
        };
        let prepared = prepare(db, &work, &evidence, &[], test_deadline())?;
        assert!(matches!(prepared, Prepared::Score { .. }));
        apply_shared(db, &work, &prepared)?;
    }
}

fn apply_shared(db: &mut Connection, work: &Work, prepared: &Prepared) -> Result<String> {
    let tx = db.transaction()?;
    let (verdict, _) = apply(&tx, work, prepared, PublicationPermit::Granted, 0)?;
    tx.commit()?;
    Ok(verdict)
}

fn review_rows(db: &mut Connection) -> Result<Vec<Value>> {
    let dataset = db::dataset(db)?;
    let page =
        games::missed_tactics::browse(db, serde_json::from_value(json!({"dataset": dataset}))?)?;
    Ok(serde_json::to_value(page)?["rows"]
        .as_array()
        .unwrap()
        .clone())
}

#[test]
fn retained_mate_receipt_fences_review_and_catalog_in_both_orders() -> Result<()> {
    for order in [
        AcceptanceOrder::BeforeMigration,
        AcceptanceOrder::BeforeReviewCommit,
        AcceptanceOrder::BeforeLessonCommit,
        AcceptanceOrder::AfterLessonCommit,
    ] {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("db");
        let (mut db, game, legacy, mate) = open_fixture(&path)?;
        let accept_mate = |db: &mut Connection| -> Result<()> {
            assert_eq!(
                capture_publication::submit(db, &legacy, &mate, test_deadline())?,
                "mate_precedence",
                "{order:?}",
            );
            Ok(())
        };
        if order == AcceptanceOrder::BeforeMigration {
            accept_mate(&mut db)?;
        }
        drop(db);
        db::Database::migrate_games(&path)?;
        let mut db = db::Database::init(&path)?;
        let review = finish_root_scores(&mut db, &game)?;
        let prepared_review = prepare(&db, &review, &Evidence::Terminal, &[], test_deadline())?;
        if order == AcceptanceOrder::BeforeReviewCommit {
            accept_mate(&mut db)?;
        }
        apply_shared(&mut db, &review, &prepared_review)?;
        let visible = review_rows(&mut db)?;
        if matches!(order, AcceptanceOrder::BeforeMigration | AcceptanceOrder::BeforeReviewCommit) {
            assert!(visible.is_empty(), "{order:?}");
        } else {
            assert_eq!(visible[0]["movement"], CAPTURE, "{order:?}");
            assert!(visible[0]["exercise"].is_object(), "Migrated review links the accepted exercise");
        }

        let next = offer(&db, 0, CollectionAdmission::RecentAndArchive)?;
        let lesson: Work = serde_json::from_value(next["work"].clone())?;
        let prepared_lesson = prepare(&db, &lesson, &Evidence::Terminal, &[], test_deadline())?;
        if order == AcceptanceOrder::BeforeLessonCommit {
            assert!(matches!(prepared_lesson, Prepared::Finish(Some(_))));
            accept_mate(&mut db)?;
            assert!(review_rows(&mut db)?.is_empty(), "{order:?}");
        }
        let card = chess::id(&["game-puzzle-v1", &game, "0"]);
        let migrated_version = crate::full_line_store::published_version(&db, &card)?;
        if order == AcceptanceOrder::AfterLessonCommit {
            assert!(migrated_version.is_some());
            assert_eq!(catalog::material_verdict_revision(&db, &game, 0)?, 0);
        }
        let outcome = apply_shared(&mut db, &lesson, &prepared_lesson)?;
        if order == AcceptanceOrder::AfterLessonCommit {
            assert_eq!(outcome, "published");
            assert_eq!(catalog::material_verdict_revision(&db, &game, 0)?, 1);
            assert_eq!(crate::full_line_store::published_version(&db, &card)?, migrated_version);
            assert!(catalog::active_game_material(&db, &game, 0)?);
            accept_mate(&mut db)?;
        } else {
            assert_eq!(outcome, "kept", "{order:?}");
        }
        assert!(review_rows(&mut db)?.is_empty(), "{order:?}");
        assert!(!catalog::active_game_material(&db, &game, 0)?, "{order:?}");
        let original_mate: String = db.query_row(
            "SELECT mate_evidence FROM capture_answer_recheck WHERE game_id=?1 AND ply=0",
            [&game],
            |row| row.get(0),
        )?;
        assert_eq!(
            serde_json::from_str::<Value>(&original_mate)?,
            serde_json::to_value(&mate)?
        );
        let before_replay = db.total_changes();
        accept_mate(&mut db)?;
        assert_eq!(db.total_changes(), before_replay);
    }
    Ok(())
}

#[test]
fn retained_long_mate_excludes_current_material_trend_in_both_orders() -> Result<()> {
    for mate_first in [false, true] {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("db");
        let (db, game, legacy, mate) = open_fixture(&path)?;
        drop(db);
        db::Database::migrate_games(&path)?;
        let mut db = db::Database::init(&path)?;
        let board = chess::position(FEN)?;
        let tx = db.transaction()?;
        let finding = SimpleFinding {
            exchange: None,
            ply: 0,
            position: chess::position_id(&board),
            fen: FEN.into(),
            played: PLAYED.into(),
            legal: chess::legal(&board),
            captures: vec![CAPTURE.into()],
            forks: vec![],
            lines: vec![],
        };
        assert_eq!(record(&tx, 2, &game, &finding, true)?, 1);
        let id = tx.last_insert_rowid();
        let scores = tests::scores(&board, &[(CAPTURE, 400), (PLAYED, 0)]);
        tx.execute(
            "UPDATE simple_game_tactic_work SET scores=?2,cursor=?3,engine='fixture' WHERE id=?1",
            params![id, serde_json::to_string(&scores)?, scores.len()],
        )?;
        let work = occurrence(&tx, id)?.context("current material")?.work;
        let prepared = prepare(&tx, &work, &Evidence::Terminal, &[], test_deadline())?;
        tx.commit()?;
        let accept_mate = |db: &mut Connection| -> Result<()> {
            assert_eq!(capture_publication::submit(db, &legacy, &mate, test_deadline())?, "mate_precedence");
            Ok(())
        };
        if mate_first {
            accept_mate(&mut db)?;
        }
        apply_shared(&mut db, &work, &prepared)?;
        if !mate_first {
            assert!(db.prepare("SELECT 1 FROM trend_fact WHERE game=?1 AND ply=0
                AND revision=2 AND first AND outcome='missed'")?.exists([&game])?);
            accept_mate(&mut db)?;
        }
        assert!(review_rows(&mut db)?.is_empty());
        assert!(db.prepare("SELECT 1 FROM trend_fact WHERE game=?1 AND ply=0
            AND revision>2 AND revision<100 AND NOT first AND motif='' AND outcome=''")?
            .exists([&game])?, "mate first: {mate_first}");
        assert!(!db.prepare("SELECT 1 FROM trend_daily WHERE missed>0")?.exists([])?);
        let before = db.total_changes();
        accept_mate(&mut db)?;
        apply_shared(&mut db, &work, &prepared)?;
        assert_eq!(db.total_changes(), before);
    }
    Ok(())
}

#[test]
fn schema_95_migration_preserves_empty_verdict_authority_without_worker_replay() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("db");
    let mut db = db::Database::predecessor(&path, 95)?;
    let tx = db.transaction()?;
    games::test_puzzle_game(&tx, "settled", None)?;
    games::test_puzzle_game(&tx, "pending", Some("2026-12-01"))?;
    let board = chess::position(FEN)?;
    let finding = SimpleFinding {
        exchange: None,
        ply: 0,
        position: chess::position_id(&board),
        fen: FEN.into(),
        played: PLAYED.into(),
        legal: chess::legal(&board),
        captures: vec![CAPTURE.into()],
        forks: Vec::new(),
        lines: Vec::new(),
    };
    record(&tx, 1, "settled", &finding, false)?;
    record(&tx, 1, "pending", &finding, true)?;
    tx.execute(
        "UPDATE simple_game_tactic_work SET review_saved=1,outcome='kept' WHERE game_id='settled'",
        [],
    )?;
    tx.commit()?;
    drop(db);
    db::Database::migrate_games(&path)?;
    db::Database::migrate_games(&path)?;
    let db = db::Database::init(&path)?;
    assert_eq!(games::missed_tactics::material_verdict_revision(&db, "settled", 0)?, 1);
    assert_eq!(catalog::material_verdict_revision(&db, "settled", 0)?, 1);
    assert_eq!(games::missed_tactics::material_verdict_revision(&db, "pending", 0)?, 0);
    assert_eq!(catalog::material_verdict_revision(&db, "pending", 0)?, 0);
    assert_eq!(db.query_row("SELECT count(*) FROM missed_game_tactics", [], |r| r.get::<_, i64>(0))?, 0);
    let pending: Work = serde_json::from_value(offer(&db, 0, CollectionAdmission::RecentAndArchive)?["work"].clone())?;
    assert_eq!(pending.game, "pending");
    assert!(matches!(pending.kind, FindingKind::Simple { cursor: 0, generation: 0, .. }));
    Ok(())
}

#[test]
fn older_scored_mate_fences_both_destinations() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("db");
    let (db, game, legacy, _) = open_fixture(&path)?;
    drop(db);
    db::Database::migrate_games(&path)?;
    let mut db = db::Database::init(&path)?;
    let review = finish_root_scores(&mut db, &game)?;
    let FindingKind::Simple { id, .. } = review.kind else {
        unreachable!()
    };
    let occurrence = occurrence(&db, id)?.context("scored fixture")?;
    let mut scores: Vec<Root> = serde_json::from_str(&occurrence.scores)?;
    scores.iter_mut().find(|root| root.first_move == CAPTURE).unwrap().score =
        Score::Mate { winner: Side::Black, moves: 4 };
    let tx = db.transaction()?;
    tx.execute(
        "UPDATE simple_game_tactic_work SET scores=?2 WHERE id=?1",
        params![id, serde_json::to_string(&scores)?],
    )?;
    games::missed_tactics::accept_material_verdict(&tx, &game, 0, 2)?;
    tx.commit()?;

    let prepared = prepare(&db, &review, &Evidence::Terminal, &[], test_deadline())?;
    apply_shared(&mut db, &review, &prepared)?;
    assert!(game_mates::has_material_mate(&db, &game, 0, FEN, PLAYED)?);
    assert_eq!(games::missed_tactics::material_verdict_revision(&db, &game, 0)?, 2);
    let mut legacy_evidence = fixture_evidence(&legacy, CAPTURE)?;
    if let Evidence::Evaluated { lines, .. } = &mut legacy_evidence {
        lines[0].score = Score::Centipawns { white: -500 };
    }
    assert_eq!(capture_publication::submit(&mut db, &legacy, &legacy_evidence, test_deadline())?, "kept");

    let work: Work = serde_json::from_value(offer(&db, 0, CollectionAdmission::RecentAndArchive)?["work"].clone())?;
    let tx = db.transaction()?;
    catalog::accept_material_verdict(&tx, &game, 0, 2)?;
    tx.commit()?;
    let prepared = prepare(&db, &work, &Evidence::Terminal, &[], test_deadline())?;
    apply_shared(&mut db, &work, &prepared)?;
    assert!(!catalog::active_game_material(&db, &game, 0)?);
    assert_eq!(catalog::material_verdict_revision(&db, &game, 0)?, 2);
    Ok(())
}

#[test]
fn exact_mate_survives_material_withdrawal() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut db = db::Database::init(&temp.path().join("db"))?;
    let fen = "7k/5Q2/6K1/8/8/8/8/8 w - - 0 1";
    let pgn = format!("[White \"Learner\"]\n[Black \"Opponent\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. Qe7 1-0");
    let archived = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
    let games::Acceptance::Added(game) = games::accept_game(&db, &archived)? else {
        anyhow::bail!("fixture must archive a new game");
    };
    let board = chess::position(fen)?;
    let proof = chess::mates::prove(&board, test_deadline())?.context("exact mate")?;
    let tx = db.transaction()?;
    game_mates::accept_material_mate(&tx, &game, 0, fen, "f7e7")?;
    game_mates::publish(&tx, &game, &crate::scanner::MateFinding {
        ply: 0, fen: fen.into(), played: "f7e7".into(),
        position: chess::position_id(&board), proof, covered: false,
    })?;
    assert!(tx.prepare("SELECT 1 FROM trend_fact WHERE game=?1 AND ply=0
        AND motif='Mate' AND outcome='missed' AND first")?.exists([&game])?);
    assert!(!catalog::active_game_material(&tx, &game, 0)?);
    assert!(!catalog::withdraw_game_material_at(&tx, &game, 0)?);
    let retired: bool = tx.query_row(
        "SELECT retired FROM tactics WHERE game_id=?1 AND game_ply=0",
        [&game], |row| row.get(0),
    )?;
    assert!(!retired);
    tx.commit()?;
    Ok(())
}

#[test]
fn accepted_exact_mate_replays_without_practice_reads() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("mate-receipt.sqlite3"))?;
    let fen = "7k/5Q2/6K1/8/8/8/8/8 w - - 0 1";
    let pgn = format!("[White \"Learner\"]\n[Black \"Opponent\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. Qg7# 1-0");
    let archived = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
    let games::Acceptance::Added(game) = games::accept_game(&db, &archived)? else {
        anyhow::bail!("Expected an archived mate opportunity");
    };
    let board = chess::position(fen)?;
    let proof = chess::mates::prove(&board, test_deadline())?.context("Exact mate")?;
    let finding = crate::scanner::MateFinding {
        ply: 0, fen: fen.into(), played: "f7g7".into(), position: chess::position_id(&board), proof, covered: false,
    };
    let tx = db.transaction()?;
    assert_eq!(game_mates::publish_shared(&tx, &game, &finding)?, 1);
    game_mates::accept_material_mate(&tx, &game, 0, fen, &finding.played)?;
    assert!(tx.prepare("SELECT 1 FROM trend_fact WHERE game=?1 AND ply=0
        AND motif='Mate' AND outcome='found' AND first")?.exists([&game])?);
    assert!(!game_puzzles::has_mate_occurrence(&tx, &game, 0)?);
    assert!(tx.query_row("SELECT outcome='played' AND card IS NULL FROM game_mate_findings WHERE game_id=?1 AND ply=0", [&game],
        |row| row.get::<_, bool>(0))?);
    for table in ["tactics", "cards", "game_mate_cards", "prepared_queue", "learning"] {
        assert_eq!(tx.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get::<_, i64>(0))?, 0, "{table}");
    }
    tx.commit()?;
    db.flush_prepared_statement_cache();
    db.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Read { table_name: "game_puzzle_collection", .. } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    assert!(game_puzzles::has_mate_occurrence(&db, &game, 0).is_err());
    let tx = db.transaction()?;
    let before = tx.total_changes();
    assert_eq!(game_mates::publish_shared(&tx, &game, &finding)?, 0);
    assert_eq!(tx.total_changes(), before);
    tx.commit()?;
    Ok(())
}

#[test]
fn exchange_root_variation_is_addressed_and_fenced_by_engine_generation() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut db = db::Database::init(&temp.path().join("db"))?;
    let fen = "6k1/8/4p3/3r4/5N2/8/8/6K1 w - - 0 1";
    let board = chess::position(fen)?;
    let root = "f4d5";
    let mut legal = chess::legal(&board);
    let index = legal.iter().position(|movement| movement == root).unwrap();
    legal.swap(0, index);
    let tx = db.transaction()?;
    games::test_puzzle_game(&tx, "exchange", None)?;
    record(&tx, 2, "exchange", &SimpleFinding {
        ply: 0, played: "g1f1".into(), position: chess::position_id(&board),
        fen: fen.into(), legal, captures: vec![], forks: vec![], lines: vec![],
        exchange: Some(crate::scanner::ExchangeCandidates {
            start: fen.into(), history: vec![], complete: true,
            roots: vec![crate::scanner::ExchangeCandidate {
                gain: 2, witness: vec![root.into(), "e6d5".into()],
            }],
        }),
    }, false)?;
    tx.commit()?;
    let reply = offer(&db, 0, CollectionAdmission::RecentAndArchive)?;
    assert_eq!(reply["exchange_variation"], true);
    assert_eq!(reply["history"]["start"], fen);
    let work: Work = serde_json::from_value(reply["work"].clone())?;
    let score = |engine: &str, root: &str| Evidence::Evaluated {
        depth: DEPTH, engine: engine.into(),
        lines: vec![Root { first_move: root.into(), score: Score::Centipawns { white: 10 } }],
    };
    let variation = |moves| ScoredPosition { fen: fen.into(), evidence: moves };
    assert!(prepare(&db, &work, &score("v1", root), &[variation(json!([root, "a1a2"]))], test_deadline()).is_err());
    let prepared = prepare(&db, &work, &score("v1", root), &[variation(json!([root, "e6d5"]))], test_deadline())?;
    apply_shared(&mut db, &work, &prepared)?;
    let persisted = |db: &Connection| -> Result<Option<String>> {
        Ok(db.query_row("SELECT exchange_variations FROM simple_game_tactic_work", [], |row| row.get(0))?)
    };
    assert_eq!(persisted(&db)?, Some(json!({(root):[root,"e6d5"]}).to_string()));
    let next = offer(&db, 0, CollectionAdmission::RecentAndArchive)?;
    let second_root = next["root"].as_str().context("next legal root")?;
    let second: Work = serde_json::from_value(next["work"].clone())?;
    let prepared = prepare(&db, &second, &score("v2", second_root), &[], test_deadline())?;
    assert!(matches!(prepared, Prepared::Restart));
    apply_shared(&mut db, &second, &prepared)?;
    assert_eq!(persisted(&db)?, None);
    Ok(())
}

#[test]
fn shared_fork_enrollment_keeps_the_games_verdict_and_uses_one_version() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut db = db::Database::init(&temp.path().join("fork"))?;
    let fen = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";
    let root = "d8h4";
    let board = chess::position(fen)?;
    let game = "verified-fork";
    games::test_puzzle_game(&db, game, None)?;
    let finding = SimpleFinding {
        exchange: None, ply: 0, position: chess::position_id(&board), fen: fen.into(),
        played: "a7a6".into(), legal: chess::legal(&board), captures: vec![],
        forks: forks::roots(&board, test_deadline())?, lines: vec![],
    };
    let tx = db.transaction()?;
    record(&tx, 2, game, &finding, false)?;
    tx.commit()?;
    let mut payoff = false;
    for _ in 0..=finding.legal.len() + 4 {
        let offered = offer(&db, 0, CollectionAdmission::RecentAndArchive)?;
        if offered["work"].is_null() { break; }
        let work: Work = serde_json::from_value(offered["work"].clone())?;
        let evidence = if let Some(movement) = offered["root"].as_str() {
            let Evidence::Evaluated { depth, engine, mut lines } =
                fixture_evidence(&work, root)? else { unreachable!() };
            lines.retain(|line| line.first_move == movement);
            Evidence::Evaluated { depth, engine, lines }
        } else {
            Evidence::Terminal
        };
        let mut prepared = prepare(&db, &work, &evidence, &[], test_deadline())?;
        if let Prepared::NeedPosition(next) = prepared {
            payoff = true;
            let score_at = Work { fen: next.clone(), depth: crate::tactic_worker_protocol::TACTIC_QUALIFICATION_DEPTH, ..work.clone() };
            let scored = fixture_evidence(&score_at, "h4d4")?;
            prepared = prepare(&db, &work, &evidence, &[ScoredPosition {
                fen: next, evidence: serde_json::to_value(scored)?,
            }], test_deadline())?;
        }
        apply_shared(&mut db, &work, &prepared)?;
        if matches!(prepared, Prepared::SharedReview { .. }) {
            assert_eq!(db.query_row("SELECT motif FROM missed_game_tactics WHERE game_id=?1", [game],
                |row| row.get::<_, String>(0))?, "Fork");
            db.execute("UPDATE missed_game_tactics SET motif='Verified fork' WHERE game_id=?1", [game])?;
        }
        let before = db.total_changes();
        apply_shared(&mut db, &work, &prepared)?;
        assert_eq!(db.total_changes(), before);
    }
    assert!(payoff);
    let card = chess::id(&["game-puzzle-v1", game, "0"]);
    let (puzzle, version, title): (String, String, String) = db.query_row(
        "SELECT l.puzzle,l.version,t.name FROM game_puzzle_collection c
         JOIN lichess_cards l USING(puzzle,version) JOIN tactics t ON t.id=l.card
         JOIN game_review_exercise g ON g.game=c.game AND g.ply=c.ply AND g.version=l.version AND g.puzzle=l.puzzle
         WHERE c.game=?1 AND l.card=?2", params![game, card],
        |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    )?;
    assert_eq!(title, "Queen fork");
    let dataset = db::dataset(&db)?;
    let play = game_puzzles::start(&mut db, serde_json::from_value(json!({
        "dataset": dataset, "puzzle": puzzle, "revision": version,
        "request": "11111111-1111-4111-a111-000000000998", "practice": true,
    }))?)?;
    crate::study_store::issue(&db, Some((&card, "tactic")))?;
    let attempt = crate::study_store::state(&db)?.context("Study attempt")?;
    let study = crate::full_line_store::for_review(&db, attempt)?.context("Study play")?;
    assert_ne!(study, play.play);
    assert_eq!(crate::full_line_store::load(&db, study)?.puzzle, puzzle);
    assert_eq!(play.puzzle, puzzle);
    Ok(())
}

#[test]
fn shared_exchange_publishes_the_same_version_for_games_study_and_collection() -> Result<()> {
    use crate::{full_line, full_line_store, game_puzzles, review, study_store};
    let temp = tempfile::tempdir()?;
    let mut db = db::Database::init(&temp.path().join("db"))?;
    let basic = "6k1/8/4p3/3q4/8/8/8/3R2K1 w - - 0 1";
    let mut fixtures = vec![(false, "Kf1", basic, "d1d5", 2), (true, "Rxd5", basic, "d1d5", 2)];
    if std::env::var_os("TEMPO_TEST_ANALYSIS").is_some()
        && std::env::var_os("TEMPO_TEST_STOCKFISH").is_some()
    {
        fixtures.push((false, "Kf2", "6k1/p6p/4pn2/3b4/4PN2/8/8/3R2K1 w - - 0 1", "e4d5", 5));
        fixtures.push((false, "Kf1", "6k1/8/4p3/3r4/5N2/8/8/6K1 w - - 0 1", "f4d5", 0));
    }
    let mut game_ids = Vec::new();
    for (index, (found, played_san, fen, best, demonstration_plies)) in fixtures.into_iter().enumerate() {
        let day = chrono::Utc::now().date_naive().format("%Y.%m.%d");
        let pgn = format!("[White \"Learner\"]\n[Black \"Opponent\"]\n[UTCDate \"{day}\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. {played_san} 1/2-1/2");
        let archived = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        let games::Acceptance::Added(game) = games::accept_game(&db, &archived)? else {
            anyhow::bail!("fixture must archive a new game");
        };
        game_ids.push(game.clone());
        let bytes = crate::game_pipeline::prepare_tactics(
            &db, &game, crate::scanner::Detector::Simple, 2, test_deadline(),
        )?;
        let mut findings = serde_json::Deserializer::from_slice(&bytes).into_iter::<crate::scanner::Observation>();
        let Some(Ok(crate::scanner::Observation::Simple(finding))) = findings.next() else {
            anyhow::bail!("missing exchange fixture");
        };
        let tx = db.transaction()?;
        record(&tx, 2, &game, &finding, false)?;
        tx.commit()?;
        for _ in 0..250 {
            let offered = offer(&db, 0, CollectionAdmission::RecentAndArchive)?;
            if offered["work"].is_null() { break; }
            let work: Work = serde_json::from_value(offered["work"].clone())?;
            let mut followups = Vec::new();
            let evidence = if let Some(root) = offered["root"].as_str() {
                exchange_fixture_score(fen, &[root.into()], best, &mut followups, offered["exchange_variation"] == true)?
            } else if let Some(probe) = offered.get("exchange_probe") {
                let probe: crate::tactic_worker_protocol::ExchangeProbe = serde_json::from_value(probe.clone())?;
                exchange_fixture_score(&probe.fen, &probe.roots, best, &mut followups, true)?
            } else {
                Evidence::Terminal
            };
            let prepared = prepare(&db, &work, &evidence, &followups, test_deadline())?;
            let accepted = apply_shared(&mut db, &work, &prepared)?;
            if matches!(prepared, Prepared::SharedReview { .. }) && demonstration_plies != 0 {
                assert!(!catalog::active_game_material(&db, &game, 0)?);
                assert!(!game_puzzles::has_occurrence(&db, &game, 0)?);
                let visible_review = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM missed_game_tactics WHERE game_id=?1 AND ply=0)",
                    [&game], |r| r.get::<_, bool>(0),
                )?;
                assert_eq!(visible_review, !found, "{played_san} at {fen}");
            }
            let before = db.total_changes();
            let replayed = prepare(&db, &work, &evidence, &followups, test_deadline())?;
            assert!(matches!(replayed, Prepared::Replay(_)));
            let _ = accepted;
            assert_eq!(db.total_changes(), before);
        }
        if demonstration_plies == 0 {
            assert!(!game_puzzles::has_occurrence(&db, &game, 0)?);
            assert!(!catalog::active_game_material(&db, &game, 0)?);
            use rusqlite::OptionalExtension;
            let review: Option<(String, Option<String>, i16)> = db.query_row(
                "SELECT r.movement,e.puzzle,e.material_gain FROM missed_game_tactics r
                 JOIN game_review_exercise e ON (r.game_id,r.ply)=(e.game,e.ply) WHERE r.game_id=?1",
                [&game], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            ).optional()?;
            if let Some((movement, puzzle, gain)) = review {
                assert_eq!(movement, best);
                assert_eq!(puzzle, None);
                assert!(gain >= 1);
            }
            continue;
        }
        let card = chess::id(&["game-puzzle-v1", &game, "0"]);
        if found {
            assert!(!game_puzzles::has_occurrence(&db, &game, 0)?);
            assert!(!catalog::active_game_material(&db, &game, 0)?);
            assert_eq!(db.query_row("SELECT count(*) FROM missed_game_tactics WHERE game_id=?1", [&game], |r| r.get::<_, i64>(0))?, 0);
            continue;
        }
        let (puzzle, version, theme, piece): (String, String, String, String) = db.query_row(
            "SELECT c.puzzle,c.version,c.verified_motif,c.first_piece FROM game_puzzle_collection c
             JOIN lichess_cards s USING(puzzle,version) WHERE c.game=?1 AND c.ply=0 AND s.card=?2",
            params![game, card], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        assert_eq!(theme, "Winning exchange");
        assert_eq!(piece, if best == "d1d5" { "rook" } else { "pawn" });
        let exercise = full_line_store::game_exercise(&db, &puzzle, &version)?.context("shared exercise")?;
        let route = &exercise.route().moves;
        let saved: String = db.query_row(
            "SELECT demonstration FROM game_tactic_demonstrations WHERE puzzle=?1 AND version=?2 AND root=?3",
            params![puzzle, version, best], |row| row.get(0),
        )?;
        let proof: crate::game_tactic_feedback::Demonstration = serde_json::from_str(&saved)?;
        assert!(proof.moves.len() >= demonstration_plies, "expected a full exchange demonstration: {proof:?}");
        assert!(proof.moves.starts_with(route));
        let active_review: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM missed_game_tactics WHERE game_id=?1)", [&game], |r| r.get(0),
        )?;
        assert_eq!(active_review, !found);
        let dataset = db::dataset(&db)?;
        let practice = game_puzzles::start(&mut db, serde_json::from_value(json!({
            "dataset":dataset,"puzzle":puzzle,"revision":version,
            "request": format!("11111111-1111-4111-a111-{index:012}"),
            "practice":true,
        }))?)?;
        assert!(practice.solution.is_none());
        let attempts: i64 = db.query_row("SELECT count(*) FROM attempts", [], |r| r.get(0))?;
        for step in (0..route.len()).step_by(2) {
            let reply = review::move_full_line(&mut db, full_line::Move {
                dataset: dataset.clone(), play: practice.play, step: step as i64, played: Some(route[step].clone()),
            }, review::FullLineSurface::Tactics { first_card: |_| panic!("practice must stay ungraded") })?;
            if step + 1 == route.len() {
                assert_eq!(serde_json::to_value(reply)?["result"]["rating"], "Good");
            }
        }
        assert_eq!(db.query_row("SELECT count(*) FROM attempts", [], |r| r.get::<_, i64>(0))?, attempts);
        study_store::issue(&db, Some((&card, "tactic")))?;
        let study_play = full_line_store::for_review(&db, study_store::state(&db)?.unwrap())?.unwrap();
        assert_ne!(practice.play, study_play);
        let issued = full_line_store::load(&db, study_play)?;
        assert_eq!(issued.puzzle, puzzle);
        for step in (0..route.len()).step_by(2) {
            let reply = review::move_full_line(&mut db, full_line::Move {
                dataset: dataset.clone(), play: study_play, step: step as i64, played: Some(route[step].clone()),
            }, review::FullLineSurface::Study)?;
            if step + 1 == route.len() {
                assert_eq!(serde_json::to_value(reply)?["result"]["rating"], "Good");
            }
        }
    }
    assert_ne!(game_ids[0], game_ids[1]);
    Ok(())
}

fn exchange_fixture_score(
    fen: &str, roots: &[String], best: &str, followups: &mut Vec<ScoredPosition>, variation: bool,
) -> Result<Evidence> {
    use std::{io::Write, process::{Command, Stdio}};
    if let (Some(cli), Some(engine)) = (std::env::var_os("TEMPO_TEST_ANALYSIS"), std::env::var_os("TEMPO_TEST_STOCKFISH")) {
        let mut child = Command::new(cli).arg(engine).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
        write!(child.stdin.take().context("Stockfish CLI input")?, "{}", json!({
            "fen":fen,"options":{"depth":DEPTH,"coverage":{"kind":"best_of","moves":roots}},
        }))?;
        let output = child.wait_with_output()?;
        ensure!(output.status.success(), "Stockfish failed: {}", String::from_utf8_lossy(&output.stdout));
        let mut raw: Value = serde_json::from_slice(&output.stdout)?;
        let line = raw["lines"][0].as_object_mut().context("Stockfish root variation")?;
        let mut moves = line.remove("variation").context("Stockfish variation")?;
        if variation {
            moves.as_array_mut().context("Stockfish variation moves")?.truncate(14);
            followups.push(ScoredPosition { fen: fen.into(), evidence: moves });
        }
        return Ok(serde_json::from_value(raw)?);
    }
    let mut board = chess::position(fen)?;
    let selected = roots[0].clone();
    if variation {
        let mut moves = vec![selected.clone()];
        board.play_unchecked(chess::parse_move(&board, &selected)?);
        if selected == best {
            for movement in ["e6d5", "g1f2", "g8f7"] {
                board.play_unchecked(chess::parse_move(&board, movement)?);
                moves.push(movement.into());
            }
        } else if let Some(reply) = chess::legal(&board).into_iter().find(|reply| {
            chess::parse_move(&board, reply).is_ok_and(|movement| !movement.is_capture())
        }) {
            moves.push(reply);
        }
        followups.push(ScoredPosition { fen: fen.into(), evidence: json!(moves) });
    }
    Ok(Evidence::Evaluated {
        depth: DEPTH, engine: "fixture".into(),
        lines: vec![Root { first_move: selected.clone(),
            score: Score::Centipawns { white: if selected == best { 100 } else { 0 } } }],
    })
}
