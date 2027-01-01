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
    Check,
    Continuation,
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub outcomes: Vec<Outcome>,
    fen: String,
    balance: i16,
    #[serde(skip_serializing_if = "Option::is_none")]
    net: Option<KingNet>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    replies: Vec<CheckReply>,
}

pub(crate) struct Evidence {
    pub pattern: Pattern,
    pub contrast: Option<Contrast>,
    pub frames: Vec<Frame>,
    pub moves: Vec<String>,
}

#[derive(Serialize, Debug)]
struct CheckReply {
    reply: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    capture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    forced: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    extra_target: Option<String>,
}

// After a capture with check, a further target is common only if the same
// piece can take it after every evasion. This says nothing about later play.
fn common_target(
    checked: &Chess,
    from: Square,
    defenses: &[Move],
    limit: &ProofBudget<'_>,
) -> Result<Option<String>> {
    for target in checked.board().attacks_from(from) & checked.board().by_color(checked.turn()) {
        if !matches!(
            checked.board().role_at(target),
            Some(Role::Queen | Role::Rook)
        ) {
            continue;
        }
        let mut common = true;
        for &defense in defenses {
            ensure!(limit.visit());
            let next = checked.clone().play(defense)?;
            if defense.from() == Some(target)
                || !next
                    .legal_moves()
                    .iter()
                    .any(|m| m.from() == Some(from) && m.to() == target && m.is_capture())
            {
                common = false;
                break;
            }
        }
        if common {
            return Ok(Some(target.to_string()));
        }
    }
    Ok(None)
}

fn check_replies(
    after: &Chess,
    root: Move,
    pattern: &Pattern,
    limit: &ProofBudget<'_>,
) -> Result<Vec<CheckReply>> {
    let mut replies = vec![];
    for reply in after.legal_moves() {
        ensure!(limit.visit());
        let mut fact = CheckReply {
            reply: uci(reply),
            capture: None,
            forced: None,
            extra_target: None,
        };
        // Only illustrate captures connected to the proved motif. Never
        // substitute this explanation for the issued line or rank defenses.
        if matches!(
            pattern,
            Pattern::Fork { .. } | Pattern::Skewer { .. } | Pattern::DiscoveredCheck { .. }
        ) {
            let wins = forks::connected_payoffs(
                after,
                root,
                reply,
                forks::material_gain(root),
                |m| match pattern {
                    Pattern::Fork { targets } => {
                        m.from() == Some(root.to()) && targets.contains(&m.to().to_string())
                    }
                    Pattern::Skewer { rear, slider, .. } => {
                        *rear == m.to().to_string()
                            && m.from().is_some_and(|s| s.to_string() == *slider)
                    }
                    Pattern::DiscoveredCheck { material, .. } => {
                        material.contains(&m.to().to_string())
                    }
                    _ => false,
                },
                limit,
            )?;
            if let Some((capture, _)) = wins.into_iter().find(|(_, p)| p.movements.len() == 3) {
                fact.capture = Some(uci(capture));
                let taken = after.clone().play(reply)?.play(capture)?;
                if taken.is_check() {
                    let defenses = taken.legal_moves();
                    if let [only] = defenses.as_slice() {
                        fact.forced = Some(uci(*only));
                    }
                    if !defenses.is_empty() {
                        fact.extra_target = common_target(&taken, capture.to(), &defenses, limit)?;
                    }
                }
            }
        }
        replies.push(fact);
    }
    Ok(replies)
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
            // A displayed evasion, the connected capture and its forced
            // answer each disclose a move from a different board.
            for reply in &frame.replies {
                let moves = std::iter::once(&reply.reply)
                    .chain(reply.capture.iter())
                    .chain(reply.forced.iter())
                    .cloned()
                    .collect();
                if route_crosses_positions(
                    &super::Route {
                        fen: frame.fen.clone(),
                        moves,
                    },
                    positions,
                    &|| {
                        ensure!(limit.visit());
                        Ok(())
                    },
                )? {
                    return Ok(true);
                }
            }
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
        for outcome in &self.frames[0].outcomes {
            if crosses(outcome.moves.clone())? {
                return Ok(true);
            }
        }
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
// A witness describes just this variation. Never certify a forced material
// gain from a restricted capture tree or a principal variation.
#[derive(Serialize, Debug)]
pub(crate) struct Outcome {
    moves: Vec<String>,
    gain: i16,
    engine: bool,
    mate: bool,
}

fn witness(
    board: &Chess,
    moves: &[String],
    engine: bool,
    limit: &ProofBudget<'_>,
) -> Result<Outcome> {
    ensure!((2..=16).contains(&moves.len()));
    let mut current = board.clone();
    let mut end = 0;
    let mut pause = None;
    let baseline = exchanges::balance(board, board.turn());
    let mut delta = 0;
    for (index, token) in moves.iter().enumerate() {
        ensure!(limit.visit() && !current.is_game_over());
        let m = parse_move(&current, token)?;
        ensure!(uci(m) == *token);
        let evasion = current.is_check();
        current.play_unchecked(m);
        let material_changed = m.is_capture() || m.promotion().is_some();
        if material_changed {
            delta = exchanges::balance(&current, board.turn()) - baseline;
            // A later recovery needs its own two quiet plies.
            if pause.is_some_and(|(_, gain)| delta < gain) {
                pause = None;
            }
        }
        if evasion || material_changed || current.is_check() {
            end = index + 1;
        } else if engine && end >= 2 && index + 1 >= end + 2 && pause.is_none() && delta > 0 {
            pause = Some((end, delta));
        }
    }
    let mate = current.is_checkmate() && current.turn() != board.turn();
    let final_gain = delta;
    let gain = if mate {
        final_gain
    } else {
        ensure!(!current.is_game_over() && !current.is_check() && final_gain > 0);
        if engine {
            let (stop, delta) = pause.context("No settled exchange")?;
            ensure!(final_gain >= delta);
            end = stop;
            delta
        } else {
            ensure!(end >= 2);
            final_gain
        }
    };
    // Verify the entire PV, but never present a truncated payoff.
    ensure!(end <= exchanges::MAX_PLIES);
    Ok(Outcome {
        moves: moves[..end].to_vec(),
        gain,
        engine,
        mate,
    })
}

pub(crate) fn verify(
    route: &super::Route,
    attempted: Option<&str>,
    limit: &ProofBudget<'_>,
) -> Result<Option<Evidence>> {
    explain(route, attempted, limit, &[])
}

pub(crate) fn explain(
    route: &super::Route,
    attempted: Option<&str>,
    limit: &ProofBudget<'_>,
    lines: &[Vec<String>],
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
    let pattern = match identify(&board, &after, root, limit, &mut exchange)? {
        Some(pattern) => pattern,
        // A legal check alone does not prove a fork or a material win.
        None if after.is_check() && !after.is_game_over() => Pattern::Check,
        None if !lines.is_empty() || route.moves.len() > 1 => Pattern::Continuation,
        None => return Ok(None),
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
            outcomes: vec![],
            replies: vec![],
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
    let mut contrast = attempted.and_then(|trial| {
        difference(&board, trial, root, &pattern, limit, &mut exchange)
            .ok()
            .flatten()
    });
    // Preserve the issued replay and any trial contrast even if the
    // remaining proof budget cannot finish the optional examples.
    if after.is_check() && !after.is_checkmate() {
        frames[1].replies = check_replies(&after, root, &pattern, limit).unwrap_or_default();
    }
    let outcomes = &mut frames[0].outcomes;
    for pv in lines.iter().take(2) {
        let mut path = vec![uci(root)];
        path.extend(pv.iter().take(15).cloned());
        if let Ok(example) = witness(&board, &path, true, limit) {
            outcomes.push(example);
        }
    }
    if let Ok(example) = witness(&board, &moves, false, limit)
        && !outcomes.iter().any(|o| o.moves[1] == example.moves[1])
        && (example.mate || !current.legal_moves().iter().any(|m| m.is_capture()))
    {
        outcomes.push(example);
    }
    // Split at the defense before asking the existing single-square
    // evaluator. A king flight elsewhere need not invalidate a recapture.
    if root.is_capture() && !after.is_game_over() {
        for reply in after.legal_moves() {
            if outcomes.len() >= 4 || !limit.visit() {
                break;
            }
            if !reply.is_capture()
                || reply.to() != root.to()
                || outcomes.iter().any(|o| o.moves[1] == uci(reply))
            {
                continue;
            }
            let defended = after.clone().play(reply)?;
            let mut best = None;
            for take in defended.legal_moves() {
                if take.is_capture()
                    && take.to() == reply.to()
                    && let exchanges::Result::Settled { moves: tail, .. } =
                        exchanges::evaluate(&defended, take, &mut exchange)
                {
                    let mut path = vec![uci(root), uci(reply)];
                    path.extend(tail);
                    if let Ok(example) = witness(&board, &path, false, limit)
                        && best
                            .as_ref()
                            .is_none_or(|old: &Outcome| example.gain > old.gain)
                    {
                        best = Some(example);
                    }
                }
            }
            if let Some(example) = best {
                outcomes.push(example);
            }
        }
    }
    if contrast.is_none()
        && let Some(tried) = attempted
        && let Some(example) = outcomes.first()
        && !example.mate
        && tried != route.moves[0]
        && let Ok(trial) = parse_move(&board, tried)
        && trial.is_capture()
        && trial.to() == root.to()
        && let exchanges::Result::Settled { gain, moves } =
            exchanges::evaluate(&board, trial, &mut exchange)
        && gain < example.gain
    {
        contrast = Some(Contrast::CheaperExchange {
            tried: tried.to_owned(),
            sequence: moves,
            gain,
        });
    }
    if matches!(pattern, Pattern::Continuation) && outcomes.is_empty() {
        return Ok(None);
    }
    Ok(Some(Evidence {
        pattern,
        contrast,
        frames,
        moves,
    }))
}

#[cfg(test)]
mod tests;
