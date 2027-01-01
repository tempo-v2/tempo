use super::*;
use crate::chess::Route;
use std::{
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

fn route(fen: &str, line: &str) -> Route {
    Route {
        fen: fen.into(),
        moves: line.split_whitespace().map(str::to_owned).collect(),
    }
}

fn proof(fen: &str, line: &str, tried: Option<&str>) -> Result<Evidence> {
    let stop = AtomicBool::new(false);
    let limit = ProofBudget::new(Instant::now() + Duration::from_secs(2), &stop);
    verify(&route(fen, line), tried, &limit)?.with_context(|| format!("No proof for {fen} {line}"))
}

#[test]
fn legal_witnesses_and_issued_defenses() -> Result<()> {
    for (kind, fen, root) in [
        ("pin", "4k3/8/8/4n3/8/8/8/R6K w - - 0 1", "a1e1"),
        ("pin", "4k3/8/4n3/8/3q4/2B5/8/4R2K w - - 0 1", "c3d4"),
        ("skewer", "4q3/8/8/4k3/8/8/8/R6K w - - 0 1", "a1e1"),
        (
            "discovered_attack",
            "8/q7/8/8/8/3k4/N7/R1K5 w - - 0 1",
            "a2b4",
        ),
        (
            "discovered_check",
            "k7/4b3/8/8/1q6/8/N7/R6K w - - 0 1",
            "a2b4",
        ),
        ("fork", "8/p7/8/1Nn2r2/8/5k2/8/6K1 w - - 0 1", "b5d4"),
        (
            "winning_exchange",
            "6k1/8/4p3/3r4/5N2/8/8/6K1 w - - 0 1",
            "f4d5",
        ),
        (
            "hanging_piece",
            "6k1/p7/8/3r4/5N2/8/8/6K1 w - - 0 1",
            "f4d5",
        ),
    ] {
        let facts = proof(fen, root, None)?;
        let p = serde_json::to_value(facts.pattern)?;
        assert_eq!(p["kind"], kind, "{fen} {p}");
        if root == "c3d4" {
            assert_eq!(p["denied_retake"], true);
            assert_eq!(p["front"], "e6");
        }
        if kind == "winning_exchange" {
            assert_eq!(p["gain"], 2);
        }
        assert!(facts.contrast.is_none());
    }
    // The rook can recapture on b4, but the pinned knight cannot.
    // Both candidate captures permit the same rook reply and net result.
    let pinned = proof(
        "1rk5/8/2n5/8/Rb6/8/8/1RR4K w - - 0 1",
        "a4b4 b8b4 b1b4",
        Some("b1b4"),
    )?;
    assert!(matches!(
        pinned.pattern,
        Pattern::Pin { slider, front, rear, denied_retake: true }
        if slider == "c1" && front == "c6" && rear == "c8"
    ));
    assert!(pinned.contrast.is_none());
    let ep = proof("7k/8/8/3pP3/8/p7/8/7K w - d6 0 40", "e5d6", None)?;
    assert!(
        matches!(ep.pattern, Pattern::WinningExchange { victim, target, gain:1, sequence }
        if victim == "d5" && target == "d6" && sequence == ["e5d6"])
    );
    let discovered = proof("k7/8/8/3n4/8/8/N7/R6K w - - 0 1", "a2b4", None)?;
    assert!(
        matches!(discovered.pattern, Pattern::DiscoveredCheck { material, .. } if material == ["d5"])
    );
    // The same geometry becomes a draw without the spare pawn.
    for (fen, root) in [
        ("8/8/8/1Nn2r2/8/5k2/8/6K1 w - - 0 1", "b5d4"),
        ("6k1/8/8/3r4/5N2/8/8/6K1 w - - 0 1", "f4d5"),
    ] {
        let stop = AtomicBool::new(false);
        let limit = ProofBudget::new(Instant::now() + Duration::from_secs(2), &stop);
        let board = strict_position(fen)?;
        let movement = parse_move(&board, root)?;
        let after = board.clone().play(movement)?;
        let mut exchange = exchanges::Budget {
            plies: exchanges::MAX_PLIES,
            remaining: exchanges::MAX_NODES,
            deadline: &limit,
        };
        assert!(identify(&board, &after, movement, &limit, &mut exchange)?.is_none());
        let lesson = verify(&route(fen, root), None, &limit)?;
        if root == "b5d4" {
            let only_check = lesson.expect("Nd4+ still requires a reply");
            assert!(matches!(only_check.pattern, Pattern::Check));
            let replies = &only_check.frames[1].replies;
            assert_eq!(replies.len(), after.legal_moves().len());
            assert!(
                replies
                    .iter()
                    .all(|r| r.capture.is_none() && r.forced.is_none() && r.extra_target.is_none())
            );
        } else {
            assert!(lesson.is_none());
        }
    }
    let fen = "3k4/8/3K4/2Q5/8/8/8/8 w - - 0 1";
    for line in ["c5d5 d8c8 d5a8", "c5d5 d8e8 d5g8"] {
        let facts = proof(fen, line, Some("c5a5"))?;
        assert_eq!(facts.moves.join(" "), line);
        let Pattern::Mate { distance: 2, net } = facts.pattern else {
            panic!("expected mate in two")
        };
        assert_eq!(net.flights, ["c8", "e8"]);
        assert_eq!(net.other_replies, 0);
        assert!(net.covered.contains(&["d6".to_owned(), "d7".to_owned()]));
        assert!(facts.frames[3].net.as_ref().unwrap().flights.is_empty());
        assert!(matches!(
            facts.contrast,
            Some(Contrast::EscapesMate { distance: 2, .. })
        ));
    }
    let castle = proof(
        "4k2r/8/R7/8/8/7Q/8/1RK5 w k - 0 1",
        "a6a7 e8g8 h3h7",
        Some("a6b6"),
    )?;
    let Pattern::Mate { distance: 2, net } = castle.pattern else {
        panic!("expected mate after castling")
    };
    assert_eq!(net.flights, ["d8", "f8", "g8"]);
    assert_eq!(net.other_replies, 7);
    assert_eq!(castle.frames[3].net.as_ref().unwrap().king, "g8");
    let queen = "rnbqkbnr/pppp2pp/8/4p3/8/2N1p3/PPPP1PPP/R1BQKBNR w KQkq - 0 1";
    let fork = proof(queen, "d1h5", None)?;
    assert!(matches!(fork.pattern, Pattern::Fork { .. }));
    let frame = serde_json::to_value(&fork.frames[1])?;
    let replies = frame["replies"].as_array().expect("all check evasions");
    assert_eq!(replies.len(), 2);
    for reply in replies {
        assert_eq!(reply["capture"], "h5e5");
        match reply["reply"].as_str() {
            Some("g7g6") => assert_eq!(reply["extra_target"], "h8"),
            Some("e8e7") => {
                assert_eq!(reply["forced"], "e7f7");
                assert!(reply["extra_target"].is_null());
            }
            _ => panic!("unexpected defense"),
        }
    }
    let retained = proof(queen, "d1h5 e8e7 h5e5", Some("d1e2"))?;
    assert_eq!(serde_json::to_value(&retained.frames[1])?, frame);
    assert_eq!(retained.moves, ["d1h5", "e8e7", "h5e5"]);
    let quiet = proof("6k1/p7/8/3r4/5N2/8/8/6K1 w - - 0 1", "f4d5", None)?;
    assert!(
        serde_json::to_value(&quiet.frames[1])?
            .get("replies")
            .is_none()
    );
    let plain = proof("4k3/p7/8/8/8/8/8/R6K w - - 0 1", "a1e1", None)?;
    assert!(matches!(plain.pattern, Pattern::Check));
    assert_eq!(plain.frames[1].replies.len(), 4);
    assert!(plain.frames[1].replies.iter().all(|r| r.capture.is_none()));
    let both = "6k1/5ppp/8/8/8/8/8/R3R1K1 w - - 0 1";
    assert!(proof(both, "a1a8", Some("e1e8"))?.contrast.is_none());
    assert!(proof(both, "a1a8", Some("a1b8"))?.contrast.is_none());
    let black = proof("r3r1k1/8/8/8/8/8/5PPP/6K1 b - - 0 1", "a8a1", None)?;
    assert!(matches!(black.pattern, Pattern::Mate { distance: 1, .. }));
    let stop = AtomicBool::new(false);
    let budget = ProofBudget::new(Instant::now() + Duration::from_secs(1), &stop);
    assert!(
        verify(
            &route(&crate::chess::fen(&crate::chess::position("")?), "e2e4"),
            None,
            &budget
        )?
        .is_none()
    );
    assert!(verify(&route(fen, "c5d5 a1a8"), None, &budget).is_err());
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(verify(&route(fen, "c5d5"), None, &budget).is_err());
    assert!(
        verify(
            &route(fen, "c5d5"),
            None,
            &ProofBudget::new(Instant::now(), &AtomicBool::new(false))
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn countercheck_exchange_is_a_variation_not_a_forced_reply() -> Result<()> {
    let fen = "4kb1r/ppp2ppp/8/3r3b/3n4/3N3P/PPP1BPP1/R1BKR3 b - - 0 1";
    let facts = proof(fen, "h5e2", None)?;
    let examples = &facts.frames[0].outcomes;
    assert_eq!(examples.len(), 1);
    assert_eq!(examples[0].moves, ["h5e2", "e1e2", "d4e2", "d1e2"]);
    assert_eq!(examples[0].gain, 2);
    assert_eq!(facts.frames[1].replies.len(), 2);
    let stop = AtomicBool::new(false);
    let limit = ProofBudget::new(Instant::now() + Duration::from_secs(2), &stop);
    let paths = [
        route(fen, "d1d2 f8e7 e1e2 d4e2 d2e2 e8d8 c1e3").moves,
        vec!["a1a8".into()],
    ];
    let enriched = explain(&route(fen, "h5e2"), None, &limit, &paths)?.unwrap();
    assert_eq!(enriched.moves, ["h5e2"]);
    let examples = &enriched.frames[0].outcomes;
    assert_eq!(examples.len(), 2);
    assert!(examples[0].engine);
    assert_eq!(examples[0].gain, 2);
    let mut board = strict_position(fen)?;
    for m in &examples[0].moves[..4] {
        board.play_unchecked(parse_move(&board, m)?);
    }
    assert!(enriched.shows_move_from(&[position_id(&board)], &limit)?);
    Ok(())
}

#[test]
fn principal_variations_stop_at_the_exchange_or_mate() -> Result<()> {
    let fen = "4kb1r/ppp2ppp/8/3r3b/3n4/3N3P/PPP1BPP1/R1BKR3 b - - 0 1";
    let stop = AtomicBool::new(false);
    let limit = ProofBudget::new(Instant::now() + Duration::from_secs(2), &stop);
    let paths = [
        route(
            fen,
            "e1e2 d4e2 d1e2 f8e7 c1e3 b7b6 a2a4 e8d7 c2c4 d5d6 d3e5 d7e8 e5d3 d6c6",
        )
        .moves,
        route(
            fen,
            "d1d2 e8d8 e1e2 d4e2 d2e2 f8e7 c1e3 d8c8 a1e1 e7g5 e2f1 g5e3 d3b4 d5a5",
        )
        .moves,
    ];
    let enriched = explain(&route(fen, "h5e2"), Some("d4e2"), &limit, &paths)?.unwrap();
    let examples = &enriched.frames[0].outcomes;
    assert_eq!(examples.len(), 2);
    assert!(examples.iter().all(|line| line.engine && line.gain == 2));
    assert_eq!(examples[0].moves.len(), 4);
    assert_eq!(examples[1].moves.len(), 6);
    let board = strict_position(fen)?;
    assert!(witness(&board, &route(fen, "h5e2 e1e2 d4e2").moves, true, &limit).is_err());
    // The first +1 at ply 2 drops to -4 before the bishop recovers the rook.
    let recovery = route(
        "r7/p6k/1B6/8/8/8/7P/RK6 w - - 0 1",
        "a1a7 h7h8 b1c1 h8g8 c1d1 a8a7 b6a7 g8h8 d1e1",
    );
    let position = strict_position(&recovery.fen)?;
    assert!(witness(&position, &recovery.moves[..8], true, &limit).is_err());
    let settled = witness(&position, &recovery.moves, true, &limit)?;
    assert_eq!(settled.moves, recovery.moves[..7]);
    assert_eq!(settled.gain, 1);
    let mate_fen = "3k4/8/3K4/2Q5/8/8/8/8 w - - 0 1";
    // The same legal finish at ply 15 must be omitted, never shortened.
    let late = route(
        mate_fen,
        "c5b5 d8c8 b5c5 c8d8 c5b5 d8c8 b5c5 c8d8 c5b5 d8c8 b5c5 c8d8 c5d5 d8c8 d5a8",
    );
    let mut position = strict_position(mate_fen)?;
    for token in &late.moves {
        position.play_unchecked(parse_move(&position, token)?);
    }
    assert!(position.is_checkmate());
    assert!(witness(&strict_position(mate_fen)?, &late.moves, true, &limit).is_err());
    let mate = proof(mate_fen, "c5d5 d8c8 d5a8", None)?;
    assert!(mate.frames[0].outcomes[0].mate);
    Ok(())
}
