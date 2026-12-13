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
        "[White \"Opponent\"]\n[Black \"Learner\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{FEN}\"]\n\n15... Re6 1/2-1/2"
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
    let verdict = apply(&tx, work, prepared, PublicationPermit::Granted, 0)?;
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
        if matches!(
            order,
            AcceptanceOrder::BeforeMigration | AcceptanceOrder::BeforeReviewCommit
        ) {
            assert!(review_rows(&mut db)?.is_empty(), "{order:?}");
        } else {
            assert_eq!(review_rows(&mut db)?[0]["movement"], CAPTURE, "{order:?}");
        }

        let next = offer(&db, 0, CollectionAdmission::RecentAndArchive)?;
        let lesson: Work = serde_json::from_value(next["work"].clone())?;
        let prepared_lesson = prepare(&db, &lesson, &Evidence::Terminal, &[], test_deadline())?;
        if order == AcceptanceOrder::BeforeLessonCommit {
            assert!(matches!(prepared_lesson, Prepared::Finish(Some(_))));
            accept_mate(&mut db)?;
            assert!(review_rows(&mut db)?.is_empty(), "{order:?}");
        }
        let outcome = apply_shared(&mut db, &lesson, &prepared_lesson)?;
        if order == AcceptanceOrder::AfterLessonCommit {
            assert_eq!(outcome, "published");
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
fn schema_95_migration_preserves_empty_verdict_authority_without_worker_replay() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("db");
    let mut db = db::Database::predecessor(&path, 95)?;
    let tx = db.transaction()?;
    games::test_puzzle_game(&tx, "settled", None)?;
    games::test_puzzle_game(&tx, "pending", None)?;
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
