use super::{tests::scores, *};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use std::time::Duration;

fn record_recheck(
    tx: &Transaction<'_>,
    game: &str,
    finding: &SimpleFinding,
    frame: Option<(&str, &str, Option<&str>)>,
) -> Result<(usize, usize)> {
    let intake = stage_recheck(tx, game, finding, frame, None)?;
    let admitted = admit_rechecks(tx)?;
    assert_eq!(admitted.searches, intake.1 as u64);
    Ok(intake)
}

const FEN: &str = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";

fn example(fen: &str, played: &str, captures: &[&str]) -> Result<SimpleFinding> {
    let board = chess::position(fen)?;
    Ok(SimpleFinding {
        exchange: None,
        ply: 0,
        position: chess::position_id(&board),
        fen: fen.into(),
        played: played.into(),
        legal: chess::legal(&board),
        captures: captures.iter().map(|s| s.to_string()).collect(),
        forks: vec![],
        lines: vec![],
    })
}

fn trend(db: &Connection, game: &str) -> Result<(String, String, String)> {
    Ok(db.query_row(
        "SELECT motif,outcome,solution FROM trend_fact WHERE game=?1 AND ply=0",
        [game],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?)
}

fn deny_variation_read(db: &Connection) {
    db.flush_prepared_statement_cache();
    db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Read {
            table_name: "simple_game_tactic_work",
            column_name: "exchange_variations",
        } => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    assert!(
        db.prepare("SELECT exchange_variations FROM simple_game_tactic_work WHERE id=1")
            .is_err()
    );
}

fn deny_unrelated(db: &Connection) {
    db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Read { table_name, .. }
            if !matches!(
                table_name,
                "metadata"
                    | "games"
                    | "game_mate_findings"
                    | "game_material_mate_facts"
                    | "simple_tactic_scheduling"
                    | "simple_tactic_phase"
                    | "simple_game_tactic_work"
                    | "retired_material_game"
                    | "game_tactic_cutoff_exclusions"
                    | "trend_fact"
                    | "trend_game"
                    | "trend_head"
                    | "trend_wait"
                    | "trend_coverage"
                    | "trend_daily"
                    | "trend_redate"
            ) =>
        {
            Authorization::Deny
        }
        AuthAction::Insert { table_name }
        | AuthAction::Update { table_name, .. }
        | AuthAction::Delete { table_name }
            if !table_name.starts_with("trend_")
                && !matches!(
                    table_name,
                    "simple_tactic_scheduling" | "simple_tactic_phase" | "simple_game_tactic_work"
                ) =>
        {
            Authorization::Deny
        }
        _ => Authorization::Allow,
    }));
}

#[test]
fn analytics_recheck_reuses_scores_without_training_or_reopening_review() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("trends.sqlite3"))?;
    let board = chess::position(FEN)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    for (game, played, other, expected) in [
        ("direct", "a1a5", 100, "found"),
        ("tied", "e1e2", 370, "equivalent"),
        ("miss", "e1e2", 369, "missed"),
        ("negative", "e1e2", 500, ""),
    ] {
        let finding = example(FEN, played, &["a1a5"])?;
        let encoded = serde_json::to_string(&scores(&board, &[("a1a5", 400), ("e1e2", other)]))?;
        let frame = Some(("fixture", encoded.as_str(), None));
        let tx = db.transaction()?;
        games::test_puzzle_game(&tx, game, Some("2026.09.01"))?;
        assert_eq!(record(&tx, 2, game, &finding, true)?, 1);
        let id = tx.last_insert_rowid();
        assert_eq!(record_recheck(&tx, game, &finding, frame)?, (0, 0));
        let original = occurrence(&tx, id)?.context("Original missing")?;
        settle_receipt(&tx, id, &original, "kept")?;
        assert_eq!(record_recheck(&tx, game, &finding, frame)?, (1, 0));
        assert_eq!(record_recheck(&tx, game, &finding, frame)?, (0, 0));
        tx.commit()?;

        db.execute_batch("CREATE TEMP VIEW game_mate_findings AS SELECT game_id,game_ply AS ply FROM main.tactics")?;
        db.flush_prepared_statement_cache();
        deny_unrelated(&db);
        let offered = offer(&db, 0, CollectionAdmission::RecentAndArchive)?;
        let work: Work = serde_json::from_value(offered["work"].clone())?;
        assert_ne!(work.token, original.work.token);
        assert_eq!(offered["evidence"]["status"], "terminal");
        // Negative control: routing mate precedence through Catalog must fail.
        let bad = prepare(&db, &work, &Evidence::Terminal, &[], deadline)
            .err()
            .context("Forbidden Catalog access")?;
        assert!(bad.to_string().contains("tactics"), "{bad:#}");
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        db.execute_batch("DROP VIEW temp.game_mate_findings")?;
        db.flush_prepared_statement_cache();
        deny_unrelated(&db);
        let prepared = prepare(&db, &work, &Evidence::Terminal, &[], deadline)?;
        let tx = db.transaction()?;
        let before = tx.total_changes();
        let (result, admissions) = apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
        assert_eq!(result, "kept");
        assert_eq!(admissions.searches, 0);
        assert!(tx.total_changes() - before <= crate::catalog::ONLINE_WRITE_LIMIT as u64);
        let saved = tx.total_changes();
        apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
        assert_eq!(tx.total_changes(), saved);
        assert!(
            matches!(prepare(&tx,&original.work,&Evidence::Terminal,&[],deadline)?,Prepared::Replay(o) if o=="kept")
        );
        let (motif, outcome, solution) = trend(&tx, game)?;
        assert_eq!(outcome, expected);
        assert_eq!(
            motif,
            if expected.is_empty() {
                ""
            } else {
                "Hanging piece"
            }
        );
        assert_eq!(solution, if expected.is_empty() { "" } else { "a1a5" });
        tx.commit()?;
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    }
    let tx = db.transaction()?;
    let finding = example(FEN, "e1e2", &["a1a5"])?;
    games::test_puzzle_game(&tx, "partial", Some("2026.09.01"))?;
    assert_eq!(
        record_recheck(&tx, "partial", &finding, Some(("fixture", "[]", None)))?,
        (1, finding.legal.len())
    );
    games::test_puzzle_game(&tx, "retired", Some("2026.12.01"))?;
    tx.execute("INSERT INTO retired_material_game VALUES ('retired')", [])?;
    assert_eq!(record_recheck(&tx, "retired", &finding, None)?, (0, 0));
    Ok(())
}

#[test]
fn current_review_counts_proved_alternatives_without_requiring_a_puzzle() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("alternative.sqlite3"))?;
    let fen = "r1b1k1nr/p1p2p1p/1p1pp1p1/8/8/2NQ3q/PPPK1P2/4RB2 w kq - 0 28";
    let finding = example(fen, "d3h3", &["f1h3", "d3h3"])?;
    let frame = scores(&chess::position(fen)?, &[("f1h3", 650), ("d3h3", 300)]);
    let tx = db.transaction()?;
    games::test_puzzle_game(&tx, "alt", Some("2026.09.01"))?;
    record(&tx, 2, "alt", &finding, false)?;
    let id = tx.last_insert_rowid();
    tx.execute(
        "UPDATE simple_game_tactic_work SET scores=?2,cursor=?3,engine='fixture' WHERE id=?1",
        params![id, serde_json::to_string(&frame)?, frame.len()],
    )?;
    let work = occurrence(&tx, id)?.unwrap().work;
    let prepared = prepare(
        &tx,
        &work,
        &Evidence::Terminal,
        &[],
        Instant::now() + Duration::from_secs(5),
    )?;
    apply(&tx, &work, &prepared, PublicationPermit::Probe, 1)?;
    assert_eq!(trend(&tx, "alt")?.1, "found");
    assert_eq!(trend(&tx, "alt")?.2, "d3h3");

    // Either rook wins the same bishop. Only the c-rook uses a proved
    // one-ply pin, even when the other capture has the better score.
    let fen = "4k3/4n3/8/2RbR3/8/8/8/K3R3 w - - 0 1";
    let board = chess::position(fen)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    for (preferred, played, expected) in
        [("c5d5", "e5d5", "Hanging piece"), ("e5d5", "c5d5", "Pin")]
    {
        let mut finding = example(fen, played, &[])?;
        let candidates = chess::material_candidates(&board, deadline)?;
        finding.captures = candidates.captures;
        finding.forks = candidates.forks;
        finding.lines = candidates.lines;
        assert!(finding.lines.iter().any(|line| line.movement == played));
        let frame = scores(&board, &[(preferred, 650), (played, 600)]);
        games::test_puzzle_game(&tx, played, Some("2026.09.01"))?;
        assert_eq!(record(&tx, 2, played, &finding, false)?, 1);
        let id = tx.last_insert_rowid();
        tx.execute(
            "UPDATE simple_game_tactic_work SET scores=?2,cursor=?3,engine='fixture' WHERE id=?1",
            params![id, serde_json::to_string(&frame)?, frame.len()],
        )?;
        let work = occurrence(&tx, id)?.unwrap().work;
        let prepared = prepare(&tx, &work, &Evidence::Terminal, &[], deadline)?;
        apply(&tx, &work, &prepared, PublicationPermit::Probe, 1)?;
        assert_eq!(
            games::missed_tactics::material_verdict_revision(&tx, played, 0)?,
            2
        );
        assert!(occurrence(&tx, id)?.unwrap().review_saved);
        assert!(trend(&tx, played).is_err());
        let offered = offer(&tx, 0, CollectionAdmission::RecentAndArchive)?;
        let check: Work = serde_json::from_value(offered["work"].clone())?;
        assert_eq!(check.game, played);
        assert_ne!(check.token, work.token);
        let prepared = prepare(&tx, &check, &Evidence::Terminal, &[], deadline)?;
        apply(&tx, &check, &prepared, PublicationPermit::Probe, 0)?;
        assert_eq!(
            trend(&tx, played)?,
            (expected.into(), "found".into(), played.into())
        );
    }
    assert!(
        !tx.prepare("SELECT 1 FROM missed_game_tactics")?
            .exists([])?
    );
    assert!(
        !tx.prepare("SELECT 1 FROM game_puzzle_collection")?
            .exists([])?
    );
    Ok(())
}

#[test]
fn every_line_and_fork_family_is_graded_by_the_played_move() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("families.sqlite3"))?;
    let deadline = Instant::now() + Duration::from_secs(20);
    for (motif, fen, root, other) in [
        ("Skewer", "4q3/8/8/4k3/8/8/8/R6K w - - 0 1", "a1e1", "a1a2"),
        ("Pin", "4k3/8/8/4n3/8/8/8/R6K w - - 0 1", "a1e1", "a1a2"),
        (
            "Discovered attack",
            "8/q7/8/8/8/3k4/N7/R1K5 w - - 0 1",
            "a2b4",
            "c1d1",
        ),
        (
            "Discovered check",
            "k7/4b3/8/8/1q6/8/N7/R6K w - - 0 1",
            "a2b4",
            "a2c3",
        ),
        (
            "Fork",
            "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15",
            "d8h4",
            "a7a6",
        ),
    ] {
        let board = chess::position(fen)?;
        for (played, score, outcome) in [
            (root, 0, "found"),
            (other, 370, "equivalent"),
            (other, 369, "missed"),
        ] {
            let mut finding = example(fen, played, &[])?;
            let candidates = chess::material_candidates(&board, deadline)?;
            finding.forks = candidates.forks;
            finding.lines = candidates.lines;
            finding.captures = candidates.captures;
            let frame = serde_json::to_string(&scores(&board, &[(root, 400), (other, score)]))?;
            let tx = db.transaction()?;
            let game = format!("{motif}-{outcome}");
            games::test_puzzle_game(&tx, &game, Some("2026.09.01"))?;
            assert_eq!(
                record_recheck(&tx, &game, &finding, Some(("fixture", &frame, None)))?,
                (1, 0)
            );
            let work = occurrence(&tx, tx.last_insert_rowid())?.unwrap().work;
            let prepared = prepare(&tx, &work, &Evidence::Terminal, &[], deadline)?;
            apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
            assert_eq!(
                trend(&tx, &game)?,
                (motif.into(), outcome.into(), root.into()),
                "{game}"
            );
            tx.commit()?;
        }
    }
    Ok(())
}

#[test]
fn shortest_mate_proof_supersedes_material_even_for_a_played_alternate() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("mate.sqlite3"))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    for (fen, played) in [
        ("6k1/5ppp/8/8/8/8/8/R3R1K1 w - - 0 1", "e1e8"),
        ("4k3/8/3K4/2Q5/8/8/8/8 w - - 0 1", "c5f5"),
    ] {
        let board = chess::position(fen)?;
        let finding = crate::scanner::MateFinding {
            ply: 0,
            position: chess::position_id(&board),
            fen: fen.into(),
            played: played.into(),
            proof: chess::mates::prove(&board, deadline)?.unwrap(),
            covered: false,
        };
        let tx = db.transaction()?;
        games::test_puzzle_game(&tx, played, Some("2026.09.01"))?;
        games::trends::record_live(
            &tx,
            played,
            0,
            2,
            played,
            Some(Verdict {
                motif: Family::Fork,
                outcome: Outcome::Missed,
                solution: "a1a2",
            }),
        )?;
        game_mates::publish_shared(&tx, played, &finding)?;
        assert_eq!(
            trend(&tx, played)?,
            ("Mate".into(), "found".into(), played.into())
        );
        assert!(
            !tx.prepare("SELECT 1 FROM game_puzzle_collection")?
                .exists([])?
        );
        let before = tx.total_changes();
        game_mates::publish_shared(&tx, played, &finding)?;
        assert_eq!(tx.total_changes(), before);
        tx.commit()?;
    }
    Ok(())
}

#[test]
fn winning_exchange_checks_the_played_alternative_before_credit() -> Result<()> {
    use crate::scanner::{ExchangeCandidate, ExchangeCandidates};
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("exchange.sqlite3"))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let fen = "6k1/8/4p3/R2q4/8/8/8/3R2K1 w - - 0 1";
    let board = chess::position(fen)?;
    let frame = serde_json::to_string(&scores(
        &board,
        &[("a5d5", 400), ("d1d5", 385), ("g1h2", 370), ("g1f1", 369)],
    ))?;
    let variations = json!({"a5d5":["a5d5","e6d5","d1d5","g8f7","g1g2"],
                          "d1d5":["d1d5","e6d5","a5d5","g8f7","g1g2"]});
    let encoded = variations.to_string();
    for (played, result, probes) in [
        ("a5d5", "found", 1),
        ("d1d5", "found", 2),
        ("g1h2", "equivalent", 1),
        ("g1f1", "missed", 1),
    ] {
        let mut finding = example(fen, played, &[])?;
        finding.exchange = Some(ExchangeCandidates {
            start: fen.into(),
            history: vec![],
            complete: true,
            roots: ["a5d5", "d1d5"]
                .into_iter()
                .map(|movement| ExchangeCandidate {
                    gain: 5,
                    witness: vec![movement.into()],
                })
                .collect(),
        });
        let mut tx = db.transaction()?;
        games::test_puzzle_game(&tx, played, Some("2026.09.01"))?;
        if probes == 2 {
            record(&tx, 2, played, &finding, false)?;
            tx.execute("UPDATE simple_game_tactic_work SET scores=?2,cursor=?3,engine='fixture',exchange_variations=?4 WHERE id=?1",
                params![tx.last_insert_rowid(), frame, finding.legal.len(), encoded])?;
        } else {
            assert_eq!(
                record_recheck(
                    &tx,
                    played,
                    &finding,
                    Some(("fixture", &frame, Some(&encoded)))
                )?,
                (1, 0)
            );
        }
        for probe_no in 0..probes {
            if probe_no == 1 {
                let offered = offer(&tx, 0, CollectionAdmission::RecentAndArchive)?;
                let work: Work = serde_json::from_value(offered["work"].clone())?;
                let prepared = prepare(&tx, &work, &Evidence::Terminal, &[], deadline)?;
                assert!(matches!(prepared, Prepared::SharedReview { .. }));
                // A verified primary need not imply that the other root has a
                // usable witness. Keep the primary and its verified defense.
                let (_, id, _) = addressed(&tx, &work)?;
                for (deny_stage, bad) in [
                    (true, None),
                    (false, None),
                    (false, Some(json!(["a5d5"]))),
                    (false, Some(json!(["d1d5", "a1a7"]))),
                ] {
                    tx.execute_batch("SAVEPOINT partial_exchange")?;
                    if deny_stage {
                        tx.execute_batch(
                            "CREATE TEMP TRIGGER deny_stage BEFORE INSERT
                            ON trend_recheck_stage BEGIN SELECT RAISE(ABORT,'unavailable'); END;",
                        )?;
                    }
                    let mut partial = json!({"a5d5":variations["a5d5"]});
                    if let Some(pv) = bad {
                        partial[played] = pv;
                    }
                    tx.execute(
                        "UPDATE simple_game_tactic_work SET exchange_variations=?2 WHERE id=?1",
                        params![id, partial.to_string()],
                    )?;
                    let prepared = prepare(&tx, &work, &Evidence::Terminal, &[], deadline)?;
                    deny_variation_read(&tx);
                    let (status, admissions) =
                        apply(&tx, &work, &prepared, PublicationPermit::Probe, 1)?;
                    tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
                    assert_eq!(status, "kept");
                    assert!(occurrence(&tx, id)?.unwrap().review_saved);
                    assert_eq!(
                        games::missed_tactics::material_verdict_revision(&tx, played, 0)?,
                        2
                    );
                    assert!(trend(&tx, played).is_err());
                    assert_eq!(admissions.searches, u64::from(deny_stage));
                    let before = tx.total_changes();
                    assert_eq!(
                        apply(&tx, &work, &prepared, PublicationPermit::Probe, 1)?
                            .1
                            .searches,
                        0
                    );
                    assert_eq!(tx.total_changes(), before);
                    assert_eq!(rechecks_pending(&tx)?, !deny_stage);
                    assert_eq!(admit_rechecks(&tx)?.searches, u64::from(!deny_stage));
                    let next = offer(&tx, 0, CollectionAdmission::RecentAndArchive)?;
                    let check: Work = serde_json::from_value(next["work"].clone())?;
                    let (saved, _, cursor) = addressed(&tx, &check)?;
                    assert_ne!(check.token, work.token);
                    assert_eq!(cursor, finding.legal.len() - 1);
                    let prefix: Vec<Root> = serde_json::from_str(&saved.scores)?;
                    assert_eq!(prefix.len(), cursor);
                    assert!(
                        prefix
                            .iter()
                            .zip(&saved.legal)
                            .all(|(root, uci)| root.first_move == *uci)
                    );
                    assert_eq!(next["root"], played);
                    assert_eq!(next["exchange_variation"], true);
                    assert!(
                        tx.prepare(
                            "SELECT 1 FROM simple_game_tactic_work WHERE game_id=?1 AND archive=1
                        AND json_extract(exchange_variations,'$.a5d5[0]')='a5d5'
                        AND json_type(exchange_variations,'$.d1d5') IS NULL
                        AND json_array_length(exchange_progress,'$.checked')=1"
                        )?
                        .exists([played])?
                    );
                    tx.execute_batch("ROLLBACK TO partial_exchange; RELEASE partial_exchange")?;
                }
                // Fail the separate receipt after the first defense is proved.
                tx.execute_batch(
                    "CREATE TEMP TRIGGER deny_recheck BEFORE INSERT
                    ON simple_game_tactic_work WHEN NEW.archive=1
                    BEGIN SELECT RAISE(ABORT,'unavailable'); END;",
                )?;
                deny_variation_read(&tx);
                apply(&tx, &work, &prepared, PublicationPermit::Probe, 1)?;
                tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
                assert_eq!(
                    games::missed_tactics::material_verdict_revision(&tx, played, 0)?,
                    2
                );
                assert!(trend(&tx, played).is_err());
                assert!(rechecks_pending(&tx)?);
                assert!(admit_rechecks(&tx).is_err());
                tx.commit()?;
                tx = db.transaction()?;
                // The ordinary review can settle and compact its receipt.
                let next = offer(&tx, 1, CollectionAdmission::RecentAndArchive)?;
                let ordinary: Work = serde_json::from_value(next["work"].clone())?;
                let finish = prepare(&tx, &ordinary, &Evidence::Terminal, &[], deadline)?;
                apply(&tx, &ordinary, &finish, PublicationPermit::Probe, 1)?;
                assert!(
                    tx.prepare(
                        "SELECT 1 FROM simple_game_tactic_work WHERE game_id=?1
                    AND revision=2 AND outcome IS NOT NULL AND scores='[]'"
                    )?
                    .exists([played])?
                );
                tx.execute_batch("DROP TRIGGER deny_recheck")?;
                assert_eq!(admit_rechecks(&tx)?.searches, 0);
                assert!(!rechecks_pending(&tx)?);
                assert!(
                    tx.prepare(
                        "SELECT 1 FROM simple_game_tactic_work WHERE game_id=?1
                    AND archive=1 AND scores=?2 AND cursor=json_array_length(legal)
                    AND engine='fixture' AND exchange_variations=?3
                    AND json_array_length(exchange_progress,'$.checked')=1"
                    )?
                    .exists(params![played, frame, encoded])?
                );
                let before = tx.total_changes();
                apply(&tx, &work, &prepared, PublicationPermit::Probe, 1)?;
                assert_eq!(tx.total_changes(), before);
            }
            let offered = offer(&tx, 0, CollectionAdmission::RecentAndArchive)?;
            let work: Work = serde_json::from_value(offered["work"].clone())?;
            let prepared = prepare(&tx, &work, &Evidence::Terminal, &[], deadline)?;
            assert!(matches!(
                prepared,
                Prepared::ExchangeCheckpoint {
                    queues_probe: true,
                    ..
                }
            ));
            apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
            assert!(trend(&tx, played).is_err());
            let probe = offer(&tx, 0, CollectionAdmission::RecentAndArchive)?;
            let work: Work = serde_json::from_value(probe["work"].clone())?;
            let evidence = Evidence::Evaluated {
                depth: DEPTH,
                engine: "fixture".into(),
                lines: vec![Root {
                    first_move: "g8f7".into(),
                    score: Score::Centipawns { white: 400 },
                }],
            };
            let followup = ScoredPosition {
                fen: probe["exchange_probe"]["fen"].as_str().unwrap().into(),
                evidence: json!(["g8f7", "g1h1"]),
            };
            let accepted = prepare(&tx, &work, &evidence, &[followup], deadline)?;
            apply(&tx, &work, &accepted, PublicationPermit::Probe, 0)?;
        }
        let offered = offer(&tx, 0, CollectionAdmission::RecentAndArchive)?;
        let work: Work = serde_json::from_value(offered["work"].clone())?;
        let prepared = prepare(&tx, &work, &Evidence::Terminal, &[], deadline)?;
        apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
        assert_eq!(
            trend(&tx, played)?,
            (
                "Winning exchange".into(),
                result.into(),
                if result == "found" { played } else { "a5d5" }.into()
            )
        );
        tx.commit()?;
    }
    Ok(())
}

#[test]
fn staged_frames_prefer_compatible_evidence_and_recheck_eligibility() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("staged.sqlite3"))?;
    let frame = serde_json::to_string(&scores(&chess::position(FEN)?, &[("a1a5", 400)]))?;
    let finding = example(FEN, "e1e2", &["a1a5"])?;
    let tx = db.transaction()?;
    // A mate accepted after staging vetoes even an entirely unscored
    // recheck, both at paced admission and on subsequent attempts to stage.
    let game = "late-mate";
    games::test_puzzle_game(&tx, game, Some("2026.09.01"))?;
    assert_eq!(
        stage_recheck(&tx, game, &finding, None, None)?,
        (1, finding.legal.len())
    );
    game_mates::accept_material_mate(&tx, game, finding.ply, &finding.fen, &finding.played)?;
    assert_eq!(admit_rechecks(&tx)?.searches, 0);
    assert!(!rechecks_pending(&tx)?);
    assert!(offer(&tx, 0, CollectionAdmission::RecentAndArchive)?["work"].is_null());
    assert_eq!(stage_recheck(&tx, game, &finding, None, None)?, (0, 0));
    let game = "late-result";
    games::test_puzzle_game(&tx, game, Some("2026.09.01"))?;
    assert_eq!(
        stage_recheck(&tx, game, &finding, None, None)?,
        (1, finding.legal.len())
    );
    games::trends::record_live(&tx, game, finding.ply, 2, &finding.played, None)?;
    assert_eq!(admit_rechecks(&tx)?.searches, 0);
    assert!(!rechecks_pending(&tx)?);
    assert!(offer(&tx, 0, CollectionAdmission::RecentAndArchive)?["work"].is_null());
    for i in 0..10 {
        let game = format!("g{i}");
        games::test_puzzle_game(&tx, &game, Some("2026.09.01"))?;
        let live = Some(("live", if i == 0 { "[]" } else { frame.as_str() }, None));
        let backup = Some(("prior", frame.as_str(), None));
        assert_eq!(stage_recheck(&tx, &game, &finding, live, backup)?, (1, 0));
    }
    assert!(rechecks_pending(&tx)?);
    assert!(
        !tx.prepare("SELECT 1 FROM simple_game_tactic_work")?
            .exists([])?
    );
    tx.execute("INSERT INTO retired_material_game VALUES ('g2')", [])?;
    assert_eq!(admit_rechecks(&tx)?.searches, 0);
    assert!(rechecks_pending(&tx)?);
    assert_eq!(
        tx.query_row("SELECT count(*) FROM simple_game_tactic_work", [], |r| {
            r.get::<_, usize>(0)
        })?,
        7
    );
    assert!(
        tx.prepare("SELECT 1 FROM simple_game_tactic_work WHERE game_id='g0' AND engine='prior'")?
            .exists([])?
    );
    assert!(
        tx.prepare("SELECT 1 FROM simple_game_tactic_work WHERE game_id='g1' AND engine='live'")?
            .exists([])?
    );
    assert!(
        !tx.prepare("SELECT 1 FROM simple_game_tactic_work WHERE game_id='g2'")?
            .exists([])?
    );
    tx.commit()?;
    let tx = db.transaction()?;
    admit_rechecks(&tx)?;
    tx.rollback()?;
    let tx = db.transaction()?;
    assert!(rechecks_pending(&tx)?);
    admit_rechecks(&tx)?;
    assert!(!rechecks_pending(&tx)?);
    assert_eq!(
        tx.query_row("SELECT count(*) FROM simple_game_tactic_work", [], |r| {
            r.get::<_, usize>(0)
        })?,
        9
    );
    Ok(())
}

#[test]
fn verified_nonpreferred_roots_count_the_played_family() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("alternate.sqlite3"))?;
    let deadline = Instant::now() + Duration::from_secs(15);
    for (fen, preferred, played, expected) in [
        (
            "4k3/8/8/n6n/8/8/8/R3K2R w - - 0 1",
            "a1a5",
            "h1h5",
            "Hanging piece",
        ),
        (
            "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15",
            "d8d4",
            "d8h4",
            "Fork",
        ),
        ("4k3/8/8/4n2n/8/8/8/R5KR w - - 0 1", "h1h5", "a1e1", "Pin"),
    ] {
        let board = chess::position(fen)?;
        let mut finding = example(fen, played, &[])?;
        let candidates = chess::material_candidates(&board, deadline)?;
        finding.captures = candidates.captures;
        finding.forks = candidates.forks;
        finding.lines = candidates.lines;
        let frame = serde_json::to_string(&scores(&board, &[(preferred, 400), (played, 370)]))?;
        let tx = db.transaction()?;
        games::test_puzzle_game(&tx, played, Some("2026.09.01"))?;
        record(&tx, 2, played, &finding, false)?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "UPDATE simple_game_tactic_work SET scores=?2,cursor=?3,engine='fixture' WHERE id=?1",
            params![id, frame, finding.legal.len()],
        )?;
        let work = occurrence(&tx, id)?.unwrap().work;
        let prepared = prepare(&tx, &work, &Evidence::Terminal, &[], deadline)?;
        deny_variation_read(&tx);
        apply(&tx, &work, &prepared, PublicationPermit::Probe, 1)?;
        tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert_eq!(
            games::missed_tactics::material_verdict_revision(&tx, played, 0)?,
            2
        );
        assert!(trend(&tx, played).is_err());
        let offered = offer(&tx, 0, CollectionAdmission::RecentAndArchive)?;
        let work: Work = serde_json::from_value(offered["work"].clone())?;
        let prepared = prepare(&tx, &work, &Evidence::Terminal, &[], deadline)?;
        apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
        assert_eq!(
            trend(&tx, played)?,
            (expected.into(), "found".into(), played.into()),
            "{played}"
        );
        tx.commit()?;
    }
    Ok(())
}

#[test]
fn unavailable_alternate_variation_retries_only_the_played_exchange() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("retry-variation.sqlite3"))?;
    let tx = db.transaction()?;
    let game = "alternate-exchange";
    let fen = "6k1/r7/4p3/3r4/5N2/8/8/R5K1 w - - 0 1";
    let board = chess::position(fen)?;
    let played = "f4d5";
    let mut finding = example(fen, played, &["a1a7"])?;
    finding.exchange = Some(crate::scanner::ExchangeCandidates {
        start: fen.into(),
        history: vec![],
        complete: true,
        roots: vec![crate::scanner::ExchangeCandidate {
            gain: 2,
            witness: vec![played.into(), "e6d5".into()],
        }],
    });
    games::test_puzzle_game(&tx, game, Some("2026.09.01"))?;
    record(&tx, 2, game, &finding, false)?;
    let id = tx.last_insert_rowid();
    let frame = scores(&board, &[("a1a7", 400), (played, 390)]);
    tx.execute("UPDATE simple_game_tactic_work SET cursor=?2,scores=?3,engine='fixture',exchange_variations=?4 WHERE id=?1",
        params![id, frame.len(), serde_json::to_string(&frame)?, r#"{"f4d5":["f4d5","e6d5"]}"#])?;
    let work = occurrence(&tx, id)?.unwrap().work;
    // A variation for another root cannot witness the played exchange.
    // Keep that known line through the one missing restricted search.
    for variations in [
        json!({"a1a7":["a1a7"]}),
        json!({"a1a7":["a1a7"], "f4d5":["a1a7"]}),
        json!({"a1a7":["a1a7"], "f4d5":["f4d5","a1a7"]}),
        json!({"a1a7":["a1a7"], "f4d5":[]}),
    ] {
        tx.execute_batch("SAVEPOINT absent_witness")?;
        tx.execute(
            "UPDATE simple_game_tactic_work SET exchange_variations=?2 WHERE id=?1",
            params![id, variations.to_string()],
        )?;
        let prepared = prepare(
            &tx,
            &work,
            &Evidence::Terminal,
            &[],
            Instant::now() + Duration::from_secs(5),
        )?;
        apply(&tx, &work, &prepared, PublicationPermit::Probe, 1)?;
        assert_eq!(admit_rechecks(&tx)?.searches, 1);
        let next = offer(&tx, 0, CollectionAdmission::RecentAndArchive)?;
        assert_eq!(next["root"], played);
        assert_eq!(next["exchange_variation"], true);
        assert!(
            tx.prepare(
                "SELECT 1 FROM simple_game_tactic_work WHERE game_id=?1 AND archive=1
            AND json_extract(exchange_variations,'$.a1a7[0]')='a1a7'
            AND json_type(exchange_variations,'$.f4d5') IS NULL"
            )?
            .exists([game])?
        );
        tx.execute_batch("ROLLBACK TO absent_witness; RELEASE absent_witness")?;
    }
    deny_variation_read(&tx);
    let prepared = prepare(
        &tx,
        &work,
        &Evidence::Terminal,
        &[],
        Instant::now() + Duration::from_secs(5),
    )?;
    // An identical position at a different occurrence has its own receipt.
    tx.execute_batch("SAVEPOINT other_game")?;
    games::test_puzzle_game(&tx, "other", Some("2026.09.01"))?;
    record(&tx, 2, "other", &finding, false)?;
    let other_id = tx.last_insert_rowid();
    tx.execute(
        "UPDATE simple_game_tactic_work SET cursor=?2,scores=?3,engine='fixture' WHERE id=?1",
        params![other_id, frame.len(), serde_json::to_string(&frame)?],
    )?;
    let other = occurrence(&tx, other_id)?.unwrap().work;
    let before = tx.total_changes();
    assert!(apply(&tx, &other, &prepared, PublicationPermit::Probe, 1).is_err());
    assert_eq!(tx.total_changes(), before);
    tx.execute_batch("ROLLBACK TO other_game; RELEASE other_game")?;
    apply(&tx, &work, &prepared, PublicationPermit::Probe, 1)?;
    tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    assert!(occurrence(&tx, id)?.unwrap().review_saved);
    assert_eq!(
        games::missed_tactics::material_verdict_revision(&tx, game, 0)?,
        2
    );
    assert!(trend(&tx, game).is_err());
    assert_eq!(admit_rechecks(&tx)?.searches, 1);
    let next = offer(&tx, 0, CollectionAdmission::RecentAndArchive)?;
    assert_eq!(next["root"], played);
    assert_eq!(next["exchange_variation"], true);
    let check: Work = serde_json::from_value(next["work"].clone())?;
    let (saved, _, cursor) = addressed(&tx, &check)?;
    assert_eq!(cursor, frame.len() - 1);
    let prefix: Vec<Root> = serde_json::from_str(&saved.scores)?;
    assert_eq!(prefix.len(), cursor);
    assert!(
        prefix
            .iter()
            .zip(&saved.legal)
            .all(|(root, uci)| root.first_move == *uci)
    );
    Ok(())
}

#[test]
fn predecessor_reviews_preserve_the_near_best_short_circuit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("retained.sqlite3"))?;
    let board = chess::position(FEN)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    for (game, played, other, miss) in [
        ("converted", "a1a5", 100, false),
        ("tied", "e1e2", 370, false),
        ("miss", "e1e2", 369, true),
    ] {
        let tx = db.transaction()?;
        games::test_puzzle_game(&tx, game, Some("2026.09.01"))?;
        let finding = example(FEN, played, &["a1a5"])?;
        record(&tx, 1, game, &finding, false)?;
        let id = tx.last_insert_rowid();
        let lines = scores(&board, &[("a1a5", 400), ("e1e2", other)]);
        tx.execute(
            "UPDATE simple_game_tactic_work SET scores=?2,cursor=?3,engine='fixture' WHERE id=?1",
            params![id, serde_json::to_string(&lines)?, lines.len()],
        )?;
        let found = occurrence(&tx, id)?.unwrap();
        let candidates = serde_json::from_str(&found.candidates)?;
        // Controlled negative. Turning on full proof for a predecessor would
        // consume the expired proof deadline even for already equivalent play.
        if !miss {
            assert!(
                best_material(&board, &candidates, &lines, played, true, Instant::now()).is_err()
            );
            assert!(
                best_material(&board, &candidates, &lines, played, false, Instant::now())?
                    .is_none()
            );
        }
        let prepared = prepare(&tx, &found.work, &Evidence::Terminal, &[], deadline)?;
        let Prepared::Review(review) = &prepared else {
            anyhow::bail!("Missing predecessor review")
        };
        assert_eq!(review.opportunity.is_some(), miss);
        assert!(!review.defer_alternative);
        apply(&tx, &found.work, &prepared, PublicationPermit::Probe, 0)?;
        assert_eq!(
            tx.prepare("SELECT 1 FROM trend_fact WHERE game=?1")?
                .exists([game])?,
            miss
        );
        if miss {
            assert_eq!(trend(&tx, game)?.1, "missed");
        }
        assert!(
            !tx.prepare("SELECT 1 FROM simple_game_tactic_work WHERE game_id=?1 AND revision<>1")?
                .exists([game])?
        );
        tx.commit()?;
    }
    Ok(())
}

#[test]
fn unresolved_played_exchange_is_not_equivalence_to_a_verified_fork() -> Result<()> {
    use crate::scanner::{ExchangeCandidate, ExchangeCandidates};
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("unresolved.sqlite3"))?;
    let fen = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";
    let board = chess::position(fen)?;
    let frame = serde_json::to_string(&scores(
        &board,
        &[("d8h4", 400), ("d8d4", 380), ("a7a6", 370)],
    ))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    for played in ["d8d4", "a7a6"] {
        let tx = db.transaction()?;
        games::test_puzzle_game(&tx, played, Some("2026.09.01"))?;
        let mut finding = example(fen, played, &[])?;
        finding.forks = forks::roots(&board, deadline)?
            .into_iter()
            .filter(|f| f.movement == "d8h4")
            .collect();
        finding.exchange = Some(ExchangeCandidates {
            start: fen.into(),
            history: vec![],
            complete: true,
            roots: vec![ExchangeCandidate {
                gain: 3,
                witness: vec!["d8d4".into()],
            }],
        });
        // The one-ply variation cannot establish survival after the exchange.
        let variations = r#"{"d8d4":["d8d4"]}"#;
        assert_eq!(
            record_recheck(
                &tx,
                played,
                &finding,
                Some(("fixture", &frame, Some(variations)))
            )?,
            (1, 0)
        );
        let work = occurrence(&tx, tx.last_insert_rowid())?.unwrap().work;
        let prepared = prepare(&tx, &work, &Evidence::Terminal, &[], deadline)?;
        let Prepared::SharedReview { review, .. } = &prepared else {
            anyhow::bail!("Expected the verified fork")
        };
        assert_eq!(review.opportunity.as_ref().unwrap().motif, Family::Fork);
        assert_eq!(review.unresolved, played == "d8d4");
        apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
        if played == "d8d4" {
            assert!(
                !tx.prepare("SELECT 1 FROM trend_fact WHERE game=?1")?
                    .exists([played])?
            );
        } else {
            assert_eq!(trend(&tx, played)?.1, "equivalent");
        }
        tx.commit()?;
    }
    Ok(())
}

#[test]
fn staged_recheck_reuses_every_root_except_the_missing_exchange_variation() -> Result<()> {
    use crate::scanner::{ExchangeCandidate, ExchangeCandidates};
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("missing-variation.sqlite3"))?;
    let fen = "6k1/8/4p3/R2q4/8/8/8/3R2K1 w - - 0 1";
    let mut finding = example(fen, "a5d5", &[])?;
    finding.legal.sort_unstable();
    finding.exchange = Some(ExchangeCandidates {
        start: fen.into(),
        history: vec![],
        complete: true,
        roots: ["a5d5", "d1d5"]
            .into_iter()
            .map(|root| ExchangeCandidate {
                gain: 5,
                witness: vec![root.into()],
            })
            .collect(),
    });
    let lines = scores(&chess::position(fen)?, &[("a5d5", 400), ("d1d5", 385)]);
    let frame = serde_json::to_string(&lines)?;
    let prior = r#"{"d1d5":["d1d5","e6d5","a5d5","g8f7","g1g2"]}"#;
    let tx = db.transaction()?;
    games::test_puzzle_game(&tx, "archive", Some("2026.09.01"))?;
    assert_eq!(
        stage_recheck(
            &tx,
            "archive",
            &finding,
            Some(("fixture", &frame, Some(prior))),
            None
        )?,
        (1, 1)
    );
    assert_eq!(admit_rechecks(&tx)?.searches, 1);
    let offer_next = || offer(&tx, 0, CollectionAdmission::RecentAndArchive);
    let next = offer_next()?;
    assert_eq!(next["root"], "a5d5");
    assert_eq!(next["exchange_variation"], true);
    let work: Work = serde_json::from_value(next["work"].clone())?;
    let (found, id, cursor) = addressed(&tx, &work)?;
    assert_eq!(cursor, finding.legal.len() - 1);
    let prefix: Vec<Root> = serde_json::from_str(&found.scores)?;
    assert_eq!(prefix.len(), cursor);
    assert!(
        prefix
            .iter()
            .zip(&found.legal)
            .all(|(line, root)| line.first_move == *root)
    );
    let evidence = Evidence::Evaluated {
        depth: DEPTH,
        engine: "fixture".into(),
        lines: lines
            .into_iter()
            .filter(|line| line.first_move == "a5d5")
            .collect(),
    };
    let followup = ScoredPosition {
        fen: fen.into(),
        evidence: json!(["a5d5", "e6d5", "d1d5", "g8f7", "g1g2"]),
    };
    let prepared = prepare(
        &tx,
        &work,
        &evidence,
        &[followup],
        Instant::now() + Duration::from_secs(5),
    )?;
    apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
    let before = tx.total_changes();
    apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
    assert_eq!(tx.total_changes(), before);
    let final_work = occurrence(&tx, id)?.unwrap();
    assert_eq!(final_work.work.token, work.token);
    assert_eq!(final_work.cursor, finding.legal.len());
    assert_eq!(offer_next()?["evidence"]["status"], "terminal");
    Ok(())
}

#[test]
fn partial_score_prefix_resumes_only_unverified_roots_before_qualification() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = db::Database::init(&dir.path().join("prefix.sqlite3"))?;
    let mut finding = example(FEN, "e1e2", &["a1a5"])?;
    finding.legal.sort_unstable();
    let mut lines = scores(&chess::position(FEN)?, &[("a1a5", 400)]);
    lines.sort_by(|a, b| a.first_move.cmp(&b.first_move));
    let cursor = lines.len() - 2;
    assert!(lines[..cursor].iter().any(|r| r.first_move == "a1a5"));
    let partial = serde_json::to_string(&lines[..cursor])?;
    let full = serde_json::to_string(&lines)?;
    let tx = db.transaction()?;
    let game = "partial";
    games::test_puzzle_game(&tx, game, Some("2026.09.01"))?;
    assert_eq!(
        stage_recheck(&tx, game, &finding, None, Some(("archive", &partial, None)))?,
        (1, 2)
    );
    assert_eq!(admit_rechecks(&tx)?.searches, 2);
    let deadline = Instant::now() + Duration::from_secs(10);
    for (offset, line) in lines[cursor..].iter().enumerate() {
        let next = offer(&tx, 0, CollectionAdmission::RecentAndArchive)?;
        assert_eq!(next["root"], line.first_move);
        let work: Work = serde_json::from_value(next["work"].clone())?;
        let (stored, _, at) = addressed(&tx, &work)?;
        assert_eq!(at, cursor + offset);
        assert_eq!(stored.scores, serde_json::to_string(&lines[..at])?);
        assert!(prepare(&tx, &work, &Evidence::Terminal, &[], deadline).is_err());
        let evidence = |engine: &str| Evidence::Evaluated {
            depth: DEPTH,
            engine: engine.to_owned(),
            lines: vec![line.clone()],
        };
        assert!(matches!(
            prepare(&tx, &work, &evidence("other"), &[], deadline)?,
            Prepared::Restart
        ));
        let prepared = prepare(&tx, &work, &evidence("archive"), &[], deadline)?;
        apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
        assert!(
            !tx.prepare("SELECT 1 FROM trend_fact WHERE game=?1")?
                .exists([game])?
        );
    }
    let next = offer(&tx, 0, CollectionAdmission::RecentAndArchive)?;
    let work: Work = serde_json::from_value(next["work"].clone())?;
    assert_eq!(addressed(&tx, &work)?.0.scores, full);
    let prepared = prepare(&tx, &work, &Evidence::Terminal, &[], deadline)?;
    apply(&tx, &work, &prepared, PublicationPermit::Probe, 0)?;
    assert_eq!(
        trend(&tx, game)?,
        ("Hanging piece".into(), "missed".into(), "a1a5".into())
    );
    games::test_puzzle_game(&tx, "complete", Some("2026.09.01"))?;
    assert_eq!(
        stage_recheck(
            &tx,
            "complete",
            &finding,
            Some(("live", &partial, None)),
            Some(("archive", &full, None))
        )?,
        (1, 0)
    );
    assert!(
        tx.prepare("SELECT 1 FROM trend_recheck_stage WHERE game='complete' AND engine='archive'")?
            .exists([])?
    );
    for (id, engine, invalid) in [
        (
            "duplicate",
            "live",
            vec![lines[0].clone(), lines[0].clone()],
        ),
        ("gap", "live", vec![lines[0].clone(), lines[2].clone()]),
        ("unknown", "", lines[..cursor].to_vec()),
    ] {
        games::test_puzzle_game(&tx, id, Some("2026.09.01"))?;
        let encoded = serde_json::to_string(&invalid)?;
        assert_eq!(
            stage_recheck(&tx, id, &finding, Some((engine, &encoded, None)), None)?,
            (1, lines.len())
        );
    }
    Ok(())
}
