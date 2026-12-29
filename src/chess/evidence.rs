//! Legal evidence for one supplied decision. No selection, source information,
//! scoring, history lookup or control over the sequence being demonstrated.
use super::{
    exchanges, fen, forks,
    limit::{Limit, ProofBudget},
    line_tactics::{self, Geometry, Kind},
    mates, parse_move, position_id, route_crosses_positions, strict_position, uci,
};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::{Chess, Move, Position, Role, Square, attacks};
use serde::Serialize;

#[derive(Serialize, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Pattern {
    Mate {
        distance: u8,
        net: KingNet,
    },
    Pin {
        slider: String,
        front: String,
        rear: String,
        denied_retake: bool,
    },
    Skewer {
        slider: String,
        front: String,
        rear: String,
    },
    DiscoveredCheck {
        material: Vec<String>,
        slider: String,
        through: String,
        target: String,
    },
    DiscoveredAttack {
        slider: String,
        through: String,
        target: String,
    },
    Fork {
        targets: [String; 2],
    },
    HangingPiece {
        target: String,
    },
    WinningExchange {
        victim: String,
        target: String,
        gain: i16,
        sequence: Vec<String>,
    },
}

#[derive(Serialize, Debug)]
pub(crate) struct KingNet {
    king: String,
    flights: Vec<String>,
    blocked: Vec<String>,
    covered: Vec<[String; 2]>,
    other_replies: usize,
    checkers: Vec<String>,
}

#[derive(Serialize, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Contrast {
    EscapesMate {
        tried: String,
        defense: String,
        distance: u8,
    },
    Recapture {
        tried: String,
        defense: String,
    },
    Stalemate {
        tried: String,
    },
    AllowsMate {
        tried: String,
        defense: String,
    },
    CheaperExchange {
        tried: String,
        sequence: Vec<String>,
        gain: i16,
    },
}

#[derive(Serialize, Debug)]
pub(crate) struct Frame {
    pub relative_ply: usize,
    fen: String,
    balance: i16,
    #[serde(skip_serializing_if = "Option::is_none")]
    net: Option<KingNet>,
}

pub(crate) struct Evidence {
    pub pattern: Pattern,
    pub contrast: Option<Contrast>,
    pub frames: Vec<Frame>,
    pub moves: Vec<String>,
}

impl Evidence {
    /// Only the delivered frames and variations expose moves. A king flight
    /// is a reply even if playback ends on the board that offers it.
    pub(crate) fn shows_move_from(
        &self,
        positions: &[String],
        limit: &ProofBudget<'_>,
    ) -> Result<bool> {
        if positions.is_empty() {
            return Ok(false);
        }
        for frame in &self.frames {
            ensure!(limit.visit());
            // The Mate pattern repeats the first defender frame's net.
            if (frame.relative_ply < self.moves.len()
                || frame
                    .net
                    .as_ref()
                    .is_some_and(|net| !net.flights.is_empty()))
                && positions.contains(&position_id(&strict_position(&frame.fen)?))
            {
                return Ok(true);
            }
        }
        let start = &self.frames.first().context("Missing initial frame")?.fen;
        let crosses = |moves| {
            route_crosses_positions(
                &super::Route {
                    fen: start.clone(),
                    moves,
                },
                positions,
                &|| {
                    ensure!(limit.visit());
                    Ok(())
                },
            )
        };
        if let Pattern::WinningExchange { sequence, .. } = &self.pattern
            && crosses(sequence.clone())?
        {
            return Ok(true);
        }
        match &self.contrast {
            Some(
                Contrast::EscapesMate { tried, defense, .. }
                | Contrast::Recapture { tried, defense }
                | Contrast::AllowsMate { tried, defense },
            ) => crosses(vec![tried.clone(), defense.clone()]),
            Some(Contrast::CheaperExchange { sequence, .. }) => crosses(sequence.clone()),
            // The trial alone starts on the already checked initial frame.
            Some(Contrast::Stalemate { .. }) | None => Ok(false),
        }
    }
}

fn net(board: &Chess) -> Result<KingNet> {
    let defender = board.turn();
    let pieces = board.board();
    let king = pieces.king_of(defender).context("Missing king")?;
    let mut net = KingNet {
        king: king.to_string(),
        flights: vec![],
        blocked: vec![],
        covered: vec![],
        other_replies: 0,
        checkers: board
            .checkers()
            .into_iter()
            .map(|s| s.to_string())
            .collect(),
    };
    for reply in board.legal_moves() {
        if reply.role() == Role::King {
            // A castle's internal destination is the rook's starting square.
            let landing = if reply.is_castle() {
                board
                    .clone()
                    .play(reply)?
                    .board()
                    .king_of(defender)
                    .context("Missing king after castling")?
            } else {
                reply.to()
            };
            net.flights.push(landing.to_string());
        } else {
            net.other_replies += 1;
        }
    }
    for to in attacks::king_attacks(king) {
        if pieces.color_at(to) == Some(defender) {
            net.blocked.push(to.to_string());
        } else if !net.flights.contains(&to.to_string()) {
            // Remove the king from its original square to expose x-rays.
            if let Some(guard) = pieces
                .attacks_to(to, !defender, pieces.occupied().without(king))
                .into_iter()
                .next()
            {
                net.covered.push([guard.to_string(), to.to_string()]);
            }
        }
    }
    Ok(net)
}

fn line(
    board: &Chess,
    after: &Chess,
    root: Move,
    limit: &ProofBudget<'_>,
) -> Result<Option<Pattern>> {
    for kind in [
        Kind::Skewer,
        Kind::Pin,
        Kind::DiscoveredCheck,
        Kind::DiscoveredAttack,
    ] {
        let key = line_tactics::Root {
            movement: uci(root),
            kind,
        };
        let Some((geometry, targets)) = line_tactics::witness(board, &key, limit)? else {
            continue;
        };
        let pattern = match geometry {
            Geometry::Ray(ray) => {
                let [slider, front, rear] =
                    [ray.slider, ray.front, ray.rear].map(|s| s.to_string());
                if kind == Kind::Pin {
                    Pattern::Pin {
                        slider,
                        front,
                        rear,
                        denied_retake: false,
                    }
                } else {
                    Pattern::Skewer {
                        slider,
                        front,
                        rear,
                    }
                }
            }
            Geometry::PinnedRecapture { pinner, defender } => Pattern::Pin {
                slider: pinner.to_string(),
                front: defender.to_string(),
                rear: after
                    .board()
                    .king_of(after.turn())
                    .context("Missing king")?
                    .to_string(),
                denied_retake: true,
            },
            Geometry::Discovery { slider, target } => {
                let vacant = board.board().occupied() & !after.board().occupied();
                let Some(gap) = (attacks::between(slider, target) & vacant)
                    .into_iter()
                    .next()
                else {
                    continue;
                };
                let [slider, through, target] = [slider, gap, target].map(|s| s.to_string());
                if kind == Kind::DiscoveredCheck {
                    // Every defense concedes a capture from this set. Never
                    // turn the proof's representative variation into a guide.
                    let material = (targets & after.board().by_color(after.turn()))
                        .into_iter()
                        .map(|at| at.to_string())
                        .collect();
                    Pattern::DiscoveredCheck {
                        material,
                        slider,
                        through,
                        target,
                    }
                } else {
                    Pattern::DiscoveredAttack {
                        slider,
                        through,
                        target,
                    }
                }
            }
        };
        return Ok(Some(pattern));
    }
    Ok(None)
}

fn identify(
    board: &Chess,
    after: &Chess,
    root: Move,
    limit: &ProofBudget<'_>,
    exchange: &mut exchanges::Budget<&ProofBudget<'_>>,
) -> Result<Option<Pattern>> {
    if after.is_checkmate() {
        return Ok(Some(Pattern::Mate {
            distance: 1,
            net: net(after)?,
        }));
    }
    if after.is_game_over() {
        return Ok(None);
    }
    if matches!(mates::replies(after, limit)?, mates::Replies::Forced(..))
        && mates::finish(board, limit, false)?.is_none()
    {
        return Ok(Some(Pattern::Mate {
            distance: 2,
            net: net(after)?,
        }));
    }
    if let Some(found) = line(board, after, root, limit)? {
        return Ok(Some(found));
    }
    if let Some(fork) = forks::root_for_move(board, root, limit)?
        && forks::payoff(board, &fork, limit)?.is_some()
    {
        return Ok(Some(Pattern::Fork {
            targets: fork.targets,
        }));
    }
    if super::clean_capture_before(board, root, limit)? {
        return Ok(Some(Pattern::HangingPiece {
            target: root.to().to_string(),
        }));
    }
    if root.is_capture()
        && let exchanges::Result::Settled { gain, moves } =
            exchanges::evaluate(board, root, exchange)
        && gain > 0
    {
        let victim = match root {
            Move::EnPassant { from, to } => Square::from_coords(to.file(), from.rank()),
            _ => root.to(),
        };
        return Ok(Some(Pattern::WinningExchange {
            victim: victim.to_string(),
            target: root.to().to_string(),
            gain,
            sequence: moves,
        }));
    }
    Ok(None)
}

fn difference(
    board: &Chess,
    attempted: &str,
    root: Move,
    pattern: &Pattern,
    limit: &ProofBudget<'_>,
    exchange: &mut exchanges::Budget<&ProofBudget<'_>>,
) -> Result<Option<Contrast>> {
    let movement = parse_move(board, attempted)?;
    let tried = uci(movement);
    if movement == root || tried != attempted {
        return Ok(None);
    }
    let after = board.clone().play(movement)?;
    if after.is_checkmate() {
        return Ok(None);
    }
    if after.is_stalemate() {
        return Ok(Some(Contrast::Stalemate { tried }));
    }
    if let Some(defense) = mates::finish(&after, limit, false)? {
        return Ok(Some(Contrast::AllowsMate { tried, defense }));
    }
    if let Pattern::Mate { distance, .. } = pattern {
        let reply = if *distance == 1 {
            after.legal_moves().first().copied()
        } else if let mates::Replies::Refuted(reply) = mates::replies(&after, limit)? {
            Some(reply)
        } else {
            None
        };
        return Ok(reply.map(|reply| Contrast::EscapesMate {
            tried,
            defense: uci(reply),
            distance: *distance,
        }));
    }
    if movement.is_capture() && movement.to() == root.to() {
        if let Pattern::WinningExchange { gain: best, .. } = pattern
            && let exchanges::Result::Settled { gain, moves } =
                exchanges::evaluate(board, movement, exchange)
            && gain < *best
        {
            return Ok(Some(Contrast::CheaperExchange {
                tried,
                sequence: moves,
                gain,
            }));
        }
        if matches!(
            pattern,
            Pattern::HangingPiece { .. }
                | Pattern::Pin {
                    denied_retake: true,
                    ..
                }
        ) && let Some(reply) = after
            .legal_moves()
            .into_iter()
            .find(|m| m.is_capture() && m.to() == root.to())
            // A pinned defender does not rule out another legal recapture.
            && !board.clone().play(root)?.legal_moves().iter()
                .any(|m| m.is_capture() && m.to() == root.to())
        {
            return Ok(Some(Contrast::Recapture {
                tried,
                defense: uci(reply),
            }));
        }
    }
    Ok(None)
}

/// Inspect only the prescribed root and the optional trial. Never substitute
/// the proof's own preferred line for an issued defense or accepted branch.
pub(crate) fn verify(
    route: &super::Route,
    attempted: Option<&str>,
    limit: &ProofBudget<'_>,
) -> Result<Option<Evidence>> {
    ensure!(limit.visit() && !route.moves.is_empty() && route.moves.len() <= super::MAX_PLIES);
    let board = strict_position(&route.fen)?;
    let root = parse_move(&board, &route.moves[0])?;
    let after = board.clone().play(root)?;
    let mut exchange = exchanges::Budget {
        plies: exchanges::MAX_PLIES,
        remaining: exchanges::MAX_NODES,
        deadline: limit,
    };
    let Some(pattern) = identify(&board, &after, root, limit, &mut exchange)? else {
        return Ok(None);
    };
    let learner = board.turn();
    let baseline = exchanges::balance(&board, learner);
    let mut current = board.clone();
    let mut frames = vec![];
    let moves: Vec<_> = route
        .moves
        .iter()
        .take(exchanges::MAX_PLIES)
        .cloned()
        .collect();
    for relative_ply in 0..=moves.len() {
        ensure!(limit.visit());
        let show_net = matches!(pattern, Pattern::Mate { .. }) && current.turn() != learner;
        frames.push(Frame {
            relative_ply,
            fen: fen(&current),
            balance: exchanges::balance(&current, learner) - baseline,
            net: if show_net { Some(net(&current)?) } else { None },
        });
        if let Some(next) = moves.get(relative_ply) {
            let movement = parse_move(&current, next)?;
            ensure!(uci(movement) == *next);
            current.play_unchecked(movement);
        }
    }
    let contrast = attempted.and_then(|trial| {
        difference(&board, trial, root, &pattern, limit, &mut exchange)
            .ok()
            .flatten()
    });
    Ok(Some(Evidence {
        pattern,
        contrast,
        frames,
        moves,
    }))
}

#[cfg(test)]
mod tests;
