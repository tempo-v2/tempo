//! Qualification from addressed Stockfish evidence and legal material witnesses.
use crate::{
    chess::{
        self,
        exchanges::{self, MAX_PLIES},
    },
    full_line::Branch,
    game_tactic_feedback::Demonstration,
    scanner::ExchangeCandidates,
    tactic_qualification::{EQUIVALENT_CP, Root, Score},
    tactic_worker_protocol::{ExchangeProbe, Side},
};
use anyhow::Result;
use pgn_reader::shakmaty::{Chess, Position, Square};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Instant};

pub(super) const DEFENSE_LIMIT: usize = 24;
pub(super) const TEACHING_LIMIT: usize = 64;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Checked {
    pub probe: ExchangeProbe,
    pub root: Root,
    pub variation: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ReviewedMotif {
    Ordinary,
    Exchange,
    ReviewOnly,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Progress {
    #[serde(default)]
    pub(super) reviewed: Option<ReviewedMotif>,
    pub pending: Option<ExchangeProbe>,
    pub checked: Vec<Checked>,
}

pub(super) enum Conclusion {
    Inapplicable,
    Unresolved,
    Probe(ExchangeProbe),
    Review { demonstration: Demonstration, may_enroll: bool },
    Ready(Vec<Branch>, Vec<Demonstration>),
}

fn cp(root: &Root, side: Side) -> Option<i64> {
    match root.score {
        Score::Centipawns { .. } => Some(root.score.order(side).1),
        Score::Mate { .. } => None,
    }
}

pub(super) fn conclude(
    board: &Chess,
    candidates: &ExchangeCandidates,
    lines: &[Root],
    variations: &BTreeMap<String, Vec<String>>,
    checked: &[Checked],
    teaching: bool,
    deadline: Instant,
) -> Result<Conclusion> {
    let side = if board.turn().is_white() {
        Side::White
    } else {
        Side::Black
    };
    let Some(best) = lines.first().and_then(|root| cp(root, side)) else {
        return Ok(Conclusion::Inapplicable);
    };
    let near: Vec<_> = lines
        .iter()
        .take_while(|root| cp(root, side).is_some_and(|score| best - score <= EQUIVALENT_CP))
        .collect();
    let mut exchange_roots = Vec::new();
    for root in &near {
        if let Some(proof) = candidates.roots.iter().find(|proof| {
            proof.gain >= 1 && proof.witness.first() == Some(&root.first_move)
        }) {
            let target = chess::parse_move(board, &root.first_move)?.to();
            exchange_roots.push((*root, target, proof.gain));
        }
    }
    let Some((_, target, _)) = exchange_roots.first() else {
        return Ok(Conclusion::Inapplicable);
    };
    if claimable_draw(board, candidates)? {
        return Ok(Conclusion::Unresolved);
    }
    let covers_near_best = exchange_roots.len() == near.len()
        && exchange_roots.iter().all(|(_, square, _)| square == target);
    let mut demos = Vec::new();
    for (root, target, local_gain) in exchange_roots {
        let proof = match variations.get(&root.first_move) {
            Some(pv) if !super::allows_short_mate(board, &root.first_move, deadline)? => {
                qualify_demo(board, target, local_gain, pv, checked, side)?
            }
            _ => QualifiedDemo::Unresolved,
        };
        match proof {
            QualifiedDemo::Verified(demonstration) if !teaching || !covers_near_best => {
                return Ok(Conclusion::Review {
                    demonstration,
                    may_enroll: covers_near_best && root.first_move == lines[0].first_move,
                });
            }
            QualifiedDemo::Verified(demonstration) => demos.push(demonstration),
            QualifiedDemo::Probe(probe) => return Ok(Conclusion::Probe(probe)),
            QualifiedDemo::Unresolved if teaching && covers_near_best => return Ok(Conclusion::Unresolved),
            QualifiedDemo::Unresolved => {}
        }
    }
    if demos.is_empty() {
        return Ok(Conclusion::Unresolved);
    }
    let mut branches = Vec::with_capacity(demos.len());
    let original = exchanges::balance(board, board.turn());
    for proof in &demos {
        let moves = &proof.moves;
        let target = chess::parse_move(board, &moves[0])?.to();
        let mut accepted = 1;
        let mut endings = Vec::new();
        let mut position = board.clone();
        for (ply, movement) in moves.iter().take(7).enumerate() {
            if ply > 0 && ply % 2 == 0 {
                let mut ranked = Vec::new();
                for root in chess::legal(&position) {
                    let probe = ExchangeProbe {
                        fen: chess::fen(&position),
                        roots: vec![root],
                        defense: false,
                    };
                    let Some(result) = checked.iter().find(|entry| entry.probe == probe) else {
                        if checked.iter().filter(|entry| !entry.probe.defense).count()
                            < TEACHING_LIMIT
                        {
                            return Ok(Conclusion::Probe(probe));
                        }
                        break;
                    };
                    ranked.push(result);
                }
                if ranked.len() != position.legal_moves().len() {
                    break;
                }
                ranked.sort_unstable_by_key(|result| {
                    std::cmp::Reverse(result.root.score.order(side))
                });
                let Some(best) = ranked.first().and_then(|result| cp(&result.root, side)) else {
                    break;
                };
                let near: Vec<_> = ranked
                    .iter()
                    .take_while(|result| {
                        cp(&result.root, side).is_some_and(|score| best - score <= EQUIVALENT_CP)
                    })
                    .collect();
                if !near
                    .iter()
                    .any(|result| result.root.first_move == *movement)
                    || super::allows_short_mate(&position, movement, deadline)?
                {
                    break;
                }
                if near.len() > 1 {
                    if near.len() > 9 {
                        break;
                    }
                    for other in near
                        .into_iter()
                        .filter(|result| result.root.first_move != *movement)
                    {
                        let candidate = chess::parse_move(&position, &other.root.first_move)?;
                        let mut after = position.clone();
                        after.play_unchecked(candidate);
                        if !on_square(candidate, target)
                            || after
                                .legal_moves()
                                .into_iter()
                                .any(|reply| on_square(reply, target))
                            || super::allows_short_mate(
                                &position,
                                &other.root.first_move,
                                deadline,
                            )?
                            || !demonstration(&position, &other.variation, target, original)?
                                .is_some_and(|proof| proof.moves.len() == 1)
                        {
                            endings.clear();
                            break;
                        }
                        endings.push(other.root.first_move.clone());
                    }
                    if !endings.is_empty() {
                        accepted = ply + 1;
                    }
                    break;
                }
                accepted = ply + 1;
            }
            position.play_unchecked(chess::parse_move(&position, movement)?);
        }
        branches.push(Branch {
            moves: moves[..accepted].to_vec(),
            endings,
            checkmate_finish: false,
        });
    }
    Ok(Conclusion::Ready(branches, demos))
}

pub(super) enum QualifiedDemo {
    Verified(Demonstration),
    Probe(ExchangeProbe),
    Unresolved,
}

/// Independently prove an equivalent played root. The review can accept
/// that conversion even when no teaching branches will ever be published.
pub(super) fn played_exchange(
    board: &Chess, candidates: &ExchangeCandidates, played: &str,
    variations: &BTreeMap<String, Vec<String>>, checked: &[Checked], deadline: Instant,
) -> Result<QualifiedDemo> {
    let Some(candidate) = candidates.roots.iter().find(|candidate| {
        candidate.gain > 0 && candidate.witness.first().is_some_and(|movement| movement == played)
    }) else { return Ok(QualifiedDemo::Unresolved) };
    let Some(pv) = variations.get(played) else { return Ok(QualifiedDemo::Unresolved) };
    if claimable_draw(board, candidates)? || super::allows_short_mate(board, played, deadline)? {
        return Ok(QualifiedDemo::Unresolved);
    }
    let side = if board.turn().is_white() { Side::White } else { Side::Black };
    let target = chess::parse_move(board, played)?.to();
    qualify_demo(board, target, candidate.gain, pv, checked, side)
}

fn qualify_demo(
    board: &Chess,
    target: Square,
    local_gain: i16,
    pv: &[String],
    checked: &[Checked],
    side: Side,
) -> Result<QualifiedDemo> {
    let original = exchanges::balance(board, board.turn());
    let Some(demo) = demonstration(board, pv, target, original)?
        .filter(|proof| proof.gain <= local_gain) else {
        return Ok(QualifiedDemo::Unresolved);
    };
    let mut position = board.clone();
    for ply in 0..=demo.moves.len() {
        let movement = demo.moves.get(ply);
        if ply % 2 == 1 {
            let legal = position.legal_moves();
            // The principal variation checks the counterplay after the exchange.
            // While a recapture remains available, test declining it separately.
            if movement.is_some() || legal.iter().any(|&reply| on_square(reply, target)) {
                let mut roots = legal.into_iter().filter(|&reply| !on_square(reply, target))
                    .map(chess::uci).collect::<Vec<_>>();
                roots.sort_unstable();
                if !roots.is_empty() {
                    let probe = ExchangeProbe { fen: chess::fen(&position), roots, defense: true };
                    let Some(result) = checked.iter().find(|entry| entry.probe == probe) else {
                        return Ok(if checked.iter().filter(|entry| entry.probe.defense).count() < DEFENSE_LIMIT {
                            QualifiedDemo::Probe(probe)
                        } else {
                            QualifiedDemo::Unresolved
                        });
                    };
                    if cp(&result.root, side).is_none()
                        || !survives(&position, &result.variation, board.turn(), original, demo.gain)?
                    {
                        return Ok(QualifiedDemo::Unresolved);
                    }
                }
            }
        }
        if let Some(movement) = movement {
            position.play_unchecked(chess::parse_move(&position, movement)?);
        }
    }
    Ok(QualifiedDemo::Verified(demo))
}

fn claimable_draw(board: &Chess, candidates: &ExchangeCandidates) -> Result<bool> {
    if board.halfmoves() >= 100 {
        return Ok(true);
    }
    let key = chess::position_id(board);
    let mut previous = chess::position(&candidates.start)?;
    let mut matches = usize::from(chess::position_id(&previous) == key);
    for movement in &candidates.history {
        previous.play_unchecked(chess::parse_move(&previous, movement)?);
        matches += usize::from(chess::position_id(&previous) == key);
    }
    Ok(chess::fen(&previous) != chess::fen(board) || matches >= 3)
}

fn on_square(movement: pgn_reader::shakmaty::Move, target: Square) -> bool {
    movement.is_capture() && movement.to() == target
}

pub(crate) fn demonstration(
    board: &Chess,
    pv: &[String],
    target: Square,
    original: i16,
) -> Result<Option<Demonstration>> {
    let mut position = board.clone();
    let mut moves = Vec::new();
    for movement in pv {
        let parsed = chess::parse_move(&position, movement)?;
        if !on_square(parsed, target) {
            if position.is_check() {
                return Ok(None);
            }
            break;
        }
        if moves.len() == MAX_PLIES {
            return Ok(None);
        }
        position.play_unchecked(parsed);
        moves.push(movement.clone());
    }
    let gain = exchanges::balance(&position, board.turn()) - original;
    if moves.is_empty()
        || gain < 1
        || !survives(&position, &pv[moves.len()..], board.turn(), original, gain)?
    {
        return Ok(None);
    }
    Ok(Some(Demonstration { moves, gain }))
}

fn survives(
    board: &Chess,
    variation: &[String],
    learner: pgn_reader::shakmaty::Color,
    original: i16,
    gain: i16,
) -> Result<bool> {
    let mut position = board.clone();
    for movement in variation {
        if position.is_game_over() {
            return Ok(position.is_checkmate() && position.turn() != learner);
        }
        position.play_unchecked(chess::parse_move(&position, movement)?);
    }
    if position.is_game_over() {
        return Ok(position.is_checkmate() && position.turn() != learner);
    }
    Ok(variation.len() >= 2 && !position.is_check()
        && exchanges::balance(&position, learner) - original >= gain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::ExchangeCandidate;
    use std::time::Duration;

    #[test]
    fn supplied_continuation_can_refute_a_gain_after_two_plies() -> Result<()> {
        let fen = "6k1/8/4p3/3r4/1n3N2/8/1Q6/4K3 w - - 0 1";
        let board = chess::position(fen)?;
        let root = chess::parse_move(&board, "f4d5")?;
        let target = root.to();
        let original = exchanges::balance(&board, board.turn());
        let pv = ["f4d5", "b4d3", "e1f1", "d3b2"].map(str::to_owned);
        assert!(demonstration(&board, &pv, target, original)?.is_none());
        Ok(())
    }

    #[test]
    fn a_proved_line_cannot_overstate_the_gain_that_survives_counterplay() -> Result<()> {
        let board = chess::position("6k1/8/4p3/3r4/5N2/8/1P2K3/1r6 w - - 0 1")?;
        let target = chess::parse_move(&board, "f4d5")?.to();
        let original = exchanges::balance(&board, board.turn());
        let pv = ["f4d5", "b1b2", "e2f3"].map(str::to_owned);
        assert!(demonstration(&board, &pv, target, original)?.is_none());
        Ok(())
    }

    #[test]
    fn refuted_primary_exchange_does_not_hide_a_sound_near_best_capture() -> Result<()> {
        let fen = "6k1/8/4p3/R2q4/8/8/8/1r1R1NK1 w - - 0 1";
        let board = chess::position(fen)?;
        let primary = "a5d5";
        let alternative = "d1d5";
        let score = |movement: &str, white| Root {
            first_move: movement.into(), score: Score::Centipawns { white },
        };
        let frame = [score(primary, 100), score(alternative, 80), score("g1f2", 40)];
        let line = |first: &str, follow: &str| [first, "e6d5", follow, "g8f7", "g1g2"].map(str::to_owned).to_vec();
        let variations = BTreeMap::from([
            (primary.into(), line(primary, alternative)),
            (alternative.into(), line(alternative, primary)),
        ]);
        let candidates = ExchangeCandidates {
            start: fen.into(), history: Vec::new(), complete: true,
            roots: [primary, alternative].into_iter().map(|root| ExchangeCandidate {
                gain: 5, witness: variations[root][..3].to_vec(),
            }).collect(),
        };
        let mut checked = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        for continuation in [["b1d1", "g1f2"], ["b1b2", "g1h1"]] {
            let Conclusion::Probe(probe) = conclude(&board, &candidates, &frame, &variations, &checked, false, deadline)? else {
                anyhow::bail!("expected the strongest off-square reply for each root");
            };
            assert!(probe.roots.iter().any(|movement| movement == continuation[0]));
            checked.push(Checked {
                probe, root: score(continuation[0], 100), variation: continuation.map(str::to_owned).to_vec(),
            });
        }
        let Conclusion::Review { demonstration, may_enroll } =
            conclude(&board, &candidates, &frame, &variations, &checked, false, deadline)? else {
                anyhow::bail!("the second exchange should qualify for Games review");
            };
        assert_eq!(demonstration.moves, variations[alternative][..3]);
        assert_eq!(demonstration.gain, 5);
        assert!(!may_enroll);
        Ok(())
    }

    #[test]
    fn complete_later_evidence_grades_recaptures_and_quiet_ties_stop_at_the_previous_decision()
    -> Result<()> {
        let fen = "6k1/8/4pn2/2pb4/4PN2/8/8/3R2K1 w - - 0 1";
        let position = chess::position(fen)?;
        let pv = ["e4d5", "f6d5", "f4d5", "e6d5", "d1d5", "g8f7", "d5d3"].map(str::to_owned);
        let candidates = ExchangeCandidates {
            start: fen.into(),
            history: vec![],
            complete: true,
            roots: vec![ExchangeCandidate {
                gain: 3,
                witness: pv[..5].to_vec(),
            }],
        };
        let score = |first_move: String, white| Root {
            first_move,
            score: Score::Centipawns { white },
        };
        let variations = BTreeMap::from([("e4d5".into(), pv.to_vec())]);
        for (has_quiet_tie, quiet_root_gap, teaching) in [
            (false, None, true), (true, None, true), (false, Some(-30), true),
            (false, Some(29), false), (false, Some(30), false),
            (false, Some(31), false), (false, None, false),
        ] {
            let mut roots = vec![score("e4d5".into(), 488)];
            if let Some(gap) = quiet_root_gap {
                roots.push(score("g1f2".into(), 488 + gap));
                roots.sort_unstable_by_key(|root| std::cmp::Reverse(root.score.order(Side::White)));
            }
            let root_tie = quiet_root_gap.is_some();
            let mut checked = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut finished = false;
            for _ in 0..=DEFENSE_LIMIT + TEACHING_LIMIT {
                match conclude(
                    &position,
                    &candidates,
                    &roots,
                    &variations,
                    &checked,
                    teaching,
                    deadline,
                )? {
                    Conclusion::Inapplicable if quiet_root_gap == Some(31) => {
                        finished = true;
                        break;
                    }
                    Conclusion::Review { demonstration, may_enroll } => {
                        assert_ne!(quiet_root_gap, Some(31));
                        assert!(root_tie || !teaching);
                        assert_eq!(may_enroll, !root_tie);
                        assert_eq!(demonstration.moves, pv[..5]);
                        finished = true;
                        break;
                    }
                    Conclusion::Ready(branches, demo) => {
                        assert!(!root_tie && teaching);
                        assert_eq!(demo[0].moves, pv[..5]);
                        assert_eq!(branches[0].moves.len(), if has_quiet_tie { 1 } else { 5 });
                        finished = true;
                        break;
                    }
                    Conclusion::Probe(probe) => {
                        assert!(teaching || probe.defense, "Games must not request an optional teaching probe");
                        let mut probe_position = chess::position(&probe.fen)?;
                        let first = probe.roots[0].clone();
                        let expected =
                            if probe_position
                                .board()
                                .piece_at(Square::F4)
                                .is_some_and(|piece| {
                                    piece.color.is_white()
                                        && piece.role == pgn_reader::shakmaty::Role::Knight
                                })
                            {
                                "f4d5"
                            } else {
                                "d1d5"
                            };
                        probe_position.play_unchecked(chess::parse_move(&probe_position, &first)?);
                        let mut variation = vec![first.clone()];
                        if probe.defense {
                            let next = probe_position
                                .legal_moves()
                                .into_iter()
                                .max_by_key(|&movement| {
                                    let next = probe_position.clone().play(movement).unwrap();
                                    exchanges::balance(&next, position.turn())
                                })
                                .expect("fixture reply");
                            variation.push(chess::uci(next));
                        }
                        let white = if has_quiet_tie || first == expected {
                            100
                        } else {
                            0
                        };
                        checked.push(Checked {
                            probe,
                            root: score(first, white),
                            variation,
                        });
                    }
                    _ => anyhow::bail!("fixture evidence must produce a graded or shortened route"),
                }
            }
            assert!(finished);
        }
        Ok(())
    }
}
