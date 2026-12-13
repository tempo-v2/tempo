//! Qualification from addressed Stockfish evidence and legal material witnesses.
use crate::{
    chess::{
        self,
        exchanges::{self, MAX_PLIES},
    },
    full_line::Branch,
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

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Progress {
    pub pending: Option<ExchangeProbe>,
    pub checked: Vec<Checked>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Demonstration {
    pub moves: Vec<String>,
    pub gain: i16,
}

pub(super) enum Conclusion {
    Inapplicable,
    Unresolved,
    Probe(ExchangeProbe),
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
    let Some(primary) = near.first() else {
        return Ok(Conclusion::Inapplicable);
    };
    if !candidates
        .roots
        .iter()
        .any(|root| root.witness.first() == Some(&primary.first_move))
    {
        return Ok(Conclusion::Inapplicable);
    }
    if claimable_draw(board, candidates)? {
        return Ok(Conclusion::Unresolved);
    }
    let target = chess::parse_move(board, &primary.first_move)?.to();
    let original = exchanges::balance(board, board.turn());
    let mut demos = Vec::new();
    let mut forced = Vec::new();
    for root in near {
        if !candidates
            .roots
            .iter()
            .any(|proof| proof.gain >= 1 && proof.witness.first() == Some(&root.first_move))
            || chess::parse_move(board, &root.first_move)?.to() != target
        {
            return Ok(Conclusion::Unresolved);
        }
        let Some(pv) = variations.get(&root.first_move) else {
            return Ok(Conclusion::Unresolved);
        };
        if super::allows_short_mate(board, &root.first_move, deadline)? {
            return Ok(Conclusion::Unresolved);
        }
        let Some(demo) = demonstration(board, pv, target, original)? else {
            return Ok(Conclusion::Unresolved);
        };
        let mut position = board.clone();
        for (ply, movement) in demo.moves.iter().enumerate() {
            if ply % 2 == 1 {
                let mut roots = position
                    .legal_moves()
                    .into_iter()
                    .filter(|movement| !on_square(*movement, target))
                    .map(chess::uci)
                    .collect::<Vec<_>>();
                roots.sort_unstable();
                if !roots.is_empty() {
                    let probe = ExchangeProbe {
                        fen: chess::fen(&position),
                        roots,
                        defense: true,
                    };
                    let Some(result) = checked.iter().find(|entry| entry.probe == probe) else {
                        return Ok(
                            if checked.iter().filter(|entry| entry.probe.defense).count()
                                < DEFENSE_LIMIT
                            {
                                Conclusion::Probe(probe)
                            } else {
                                Conclusion::Unresolved
                            },
                        );
                    };
                    if cp(&result.root, side).is_none()
                        || !survives(&position, &result.variation, board.turn(), original)?
                    {
                        return Ok(Conclusion::Unresolved);
                    }
                }
            }
            position.play_unchecked(chess::parse_move(&position, movement)?);
        }
        // A declining reply before the next recapture also needs validation.
        if demo.moves.len() % 2 == 1
            && position
                .legal_moves()
                .into_iter()
                .any(|movement| on_square(movement, target))
        {
            let mut roots = position
                .legal_moves()
                .into_iter()
                .filter(|movement| !on_square(*movement, target))
                .map(chess::uci)
                .collect::<Vec<_>>();
            roots.sort_unstable();
            if !roots.is_empty() {
                let probe = ExchangeProbe {
                    fen: chess::fen(&position),
                    roots,
                    defense: true,
                };
                let Some(result) = checked.iter().find(|entry| entry.probe == probe) else {
                    return Ok(
                        if checked.iter().filter(|entry| entry.probe.defense).count()
                            < DEFENSE_LIMIT
                        {
                            Conclusion::Probe(probe)
                        } else {
                            Conclusion::Unresolved
                        },
                    );
                };
                if cp(&result.root, side).is_none()
                    || !survives(&position, &result.variation, board.turn(), original)?
                {
                    return Ok(Conclusion::Unresolved);
                }
            }
        }
        forced.push(demo.moves.clone());
        demos.push(demo);
    }
    let mut branches = Vec::with_capacity(demos.len());
    for moves in forced {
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

fn demonstration(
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
        || !survives(&position, &pv[moves.len()..], board.turn(), original)?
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
) -> Result<bool> {
    let mut position = board.clone();
    for ply in 0..=2 {
        if position.is_game_over() {
            return Ok(position.is_checkmate() && position.turn() != learner);
        }
        if ply == 2 {
            return Ok(exchanges::balance(&position, learner) - original >= 1);
        }
        let Some(movement) = variation.get(ply) else {
            return Ok(false);
        };
        position.play_unchecked(chess::parse_move(&position, movement)?);
    }
    unreachable!()
}
