use super::{uci, value};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::{Bitboard, Chess, Move, Position, Role, Square, attacks};
use serde::{Deserialize, Serialize};
use std::time::Instant;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ForkPiece {
    Knight,
    Rook,
    Pawn,
    Bishop,
    Queen,
    King,
}

impl ForkPiece {
    pub fn label(self) -> &'static str {
        match self {
            Self::Knight => "Knight fork",
            Self::Rook => "Rook fork",
            Self::Pawn => "Pawn fork",
            Self::Bishop => "Bishop fork",
            Self::Queen => "Queen fork",
            Self::King => "King fork",
        }
    }
}

const PIECES: [(Role, ForkPiece); 6] = [
    (Role::Knight, ForkPiece::Knight),
    (Role::Rook, ForkPiece::Rook),
    (Role::Pawn, ForkPiece::Pawn),
    (Role::Bishop, ForkPiece::Bishop),
    (Role::Queen, ForkPiece::Queen),
    (Role::King, ForkPiece::King),
];

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ForkRoot {
    pub movement: String,
    pub piece: ForkPiece,
    pub targets: [String; 2],
}

fn threatened(board: &Chess, square: Square) -> Bitboard {
    let piece = board.board().piece_at(square).expect("forking piece");
    attacks::attacks(square, piece, board.board().occupied()) & board.board().by_color(!piece.color)
}

pub(super) fn material_gain(movement: Move) -> i16 {
    i16::from(movement.capture().map_or(0, value))
        + movement
            .promotion()
            .map_or(0, |role| i16::from(value(role)) - 1)
}

/// A direct fork wins on a threatened square on the next move, even
/// allowing an immediate legal recapture. Each reply must concede a win.
fn direct_fork(board: &Chess, root: Move, deadline: Instant) -> Result<Option<[Square; 2]>> {
    let square = root.to();
    let mut after = board.clone();
    after.play_unchecked(root);
    let targets = threatened(&after, square);
    let new_targets = targets & !threatened(board, root.from().expect("non-castling move"));
    if targets.count() < 2 || new_targets.is_empty() {
        return Ok(None);
    }
    let check = targets & after.board().kings();
    let replies = after.legal_moves();
    if replies.is_empty() {
        return Ok(None);
    }
    let mut conceded = Vec::with_capacity(replies.len());
    let mut winning_targets = Bitboard::EMPTY;
    for reply in replies {
        ensure!(Instant::now() < deadline, "Games fork scan timed out");
        if reply.capture().is_some() && reply.to() == square {
            return Ok(None);
        }
        let mut continuation = after.clone();
        continuation.play_unchecked(reply);
        let mut wins = Bitboard::EMPTY;
        for capture in continuation.legal_moves() {
            if capture.from() != Some(square)
                || capture.capture().is_none()
                || !targets.contains(capture.to())
                || reply.from() == Some(capture.to())
            {
                continue;
            }
            let mut taken = continuation.clone();
            taken.play_unchecked(capture);
            let responses = taken.legal_moves();
            let recapture = responses
                .into_iter()
                .filter(|response| response.to() == capture.to() && response.capture().is_some())
                .map(material_gain)
                .max()
                .unwrap_or(0);
            let gain = material_gain(capture) - recapture;
            if gain > 0 && material_gain(root) - material_gain(reply) + gain > 0 {
                wins.add(capture.to());
            }
        }
        if wins.is_empty() {
            return Ok(None);
        }
        winning_targets |= wins;
        conceded.push(wins);
    }
    for first in winning_targets | check {
        for second in (winning_targets | check).into_iter().filter(|&s| s > first) {
            let pair = Bitboard::from_square(first) | Bitboard::from_square(second);
            if !(pair & new_targets).is_empty()
                && conceded.iter().all(|wins| !(*wins & pair).is_empty())
            {
                return Ok(Some([first, second]));
            }
        }
    }
    Ok(None)
}

#[derive(Debug)]
pub struct Payoff {
    pub movements: Vec<String>,
    pub forced_plies: usize,
    pub endings: Vec<String>,
    pub gain: i16,
    pub clean: bool,
}

pub fn verified_targets(board: &Chess, fork: &ForkRoot) -> Result<[String; 2]> {
    let root = super::parse_move(board, &fork.movement)?;
    let after = board.clone().play(root)?;
    let attacked = threatened(&after, root.to());
    let [first, second] = &fork.targets;
    ensure!(
        first != second && attacked.contains(first.parse()?) && attacked.contains(second.parse()?),
        "Fork targets do not match the qualified move"
    );
    Ok(fork.targets.clone())
}

/// Find immediate wins of an attacked piece, including the actual game move.
pub fn direct_captures(board: &Chess, fork: &ForkRoot, deadline: Instant) -> Result<Vec<String>> {
    let root = super::parse_move(board, &fork.movement)?;
    let after = board.clone().play(root)?;
    let targets = threatened(&after, root.to());
    let mut captures = Vec::new();
    for movement in board.legal_moves() {
        ensure!(Instant::now() < deadline, "Direct capture proof timed out");
        if movement != root
            && targets.contains(movement.to())
            && super::clean_piece_capture(board, movement)
            && !board.clone().play(movement)?.is_stalemate()
        {
            captures.push(uci(movement));
        }
    }
    Ok(captures)
}

/// Prove a connected payoff for every legal defense of the scored root.
/// Present one verified teaching line, not a weaker cooperative defense.
pub fn payoff(board: &Chess, fork: &ForkRoot, deadline: Instant) -> Result<Option<Payoff>> {
    let root = super::parse_move(board, &fork.movement)?;
    let square = root.to();
    let named = Bitboard::from_square(fork.targets[0].parse()?)
        | Bitboard::from_square(fork.targets[1].parse()?);
    let after = board.clone().play(root)?;
    let preferred = payoff_through(&after, root, named, true, deadline)?;
    if preferred.is_some() {
        return Ok(preferred);
    }
    payoff_through(&after, root, threatened(&after, square), false, deadline)
}

/// Test a scored continuation on the post-defense board. A checking move
/// can uncover a capture that was blocked when the fork was first detected.
pub fn scored_capture(
    board: &Chess,
    prefix: &[String],
    capture: &str,
    deadline: Instant,
) -> Result<Option<Payoff>> {
    let root = super::parse_move(board, &prefix[0])?;
    let after = board.clone().play(root)?;
    let reply = super::parse_move(&after, &prefix[1])?;
    let defended = after.play(reply)?;
    let movement = super::parse_move(&defended, capture)?;
    let taken = defended.play(movement)?;
    if taken.is_checkmate() {
        return Ok(Some(Payoff {
            movements: vec![prefix[0].clone(), prefix[1].clone(), capture.to_owned()],
            forced_plies: 3,
            endings: vec![],
            gain: 0,
            clean: true,
        }));
    }
    if movement.from() != Some(root.to()) || !movement.is_capture() {
        return Ok(None);
    }
    let route = vec![prefix[0].clone(), prefix[1].clone(), capture.to_owned()];
    let gain = material_gain(root) - material_gain(reply) + material_gain(movement);
    verify_conversion(&taken, route, gain, material_gain(reply), true, deadline)
}

fn payoff_through(
    board: &Chess,
    root: Move,
    targets: Bitboard,
    named_only: bool,
    deadline: Instant,
) -> Result<Option<Payoff>> {
    let mut hardest: Option<Payoff> = None;
    let mut always_clean = named_only;
    let mut forced_plies = 0;
    for reply in board.legal_moves() {
        ensure!(Instant::now() < deadline, "Fork payoff proof timed out");
        let wins = connected_payoffs(
            board,
            root,
            reply,
            material_gain(root),
            |movement| movement.from() == Some(root.to()) && targets.contains(movement.to()),
            deadline,
        )?;
        let Some(best) = preferred_payoff(wins) else {
            return Ok(None);
        };
        always_clean &= best.clean;
        forced_plies = forced_plies.max(best.forced_plies);
        if hardest.as_ref().is_none_or(|previous| {
            (best.gain, best.clean, &best.movements)
                < (previous.gain, previous.clean, &previous.movements)
        }) {
            hardest = Some(best);
        }
    }
    Ok(hardest.map(|mut line| {
        line.clean = always_clean;
        line.forced_plies = forced_plies;
        line
    }))
}

/// Certify wins on a motif's own targets after one legal defense. A square
/// vacated by the original victim cannot stand in for that victim.
pub(super) fn connected_payoffs(
    after_root: &Chess,
    root: Move,
    reply: Move,
    root_gain: i16,
    connected: impl Fn(Move) -> bool,
    deadline: Instant,
) -> Result<Vec<(Move, Payoff)>> {
    let defended = after_root.clone().play(reply)?;
    let prior_loss = material_gain(reply);
    let mut wins = Vec::new();
    for movement in defended.legal_moves() {
        ensure!(Instant::now() < deadline, "Tactic payoff proof timed out");
        if !movement.is_capture() || reply.from() == Some(movement.to()) || !connected(movement) {
            continue;
        }
        let taken = defended.clone().play(movement)?;
        let route = vec![uci(root), uci(reply), uci(movement)];
        let gain = root_gain - prior_loss + material_gain(movement);
        if let Some(proof) = verify_conversion(&taken, route, gain, prior_loss, false, deadline)? {
            wins.push((movement, proof));
        }
    }
    Ok(wins)
}

pub(super) fn preferred_payoff(mut wins: Vec<(Move, Payoff)>) -> Option<Payoff> {
    wins.sort_unstable_by(|(_, a), (_, b)| {
        (a.movements.len(), !a.clean, -a.gain, &a.movements).cmp(&(
            b.movements.len(),
            !b.clean,
            -b.gain,
            &b.movements,
        ))
    });
    let mut wins = wins.into_iter().map(|(_, payoff)| payoff);
    let mut best = wins.next()?;
    if best.movements.len() == 3 {
        best.endings.extend(
            wins.take_while(|other| {
                other.movements.len() == 3 && (other.clean, other.gain) == (best.clean, best.gain)
            })
            .map(|other| other.movements[2].clone()),
        );
    }
    Some(best)
}

/// Account for all immediate counterplay. If retaining the material depends
/// on a connected retake, expose that retake as the final solver move.
pub(super) fn verify_conversion(
    board: &Chess,
    mut route: Vec<String>,
    gain: i16,
    prior_loss: i16,
    engine_ranks_retakes: bool,
    deadline: Instant,
) -> Result<Option<Payoff>> {
    ensure!(
        Instant::now() < deadline,
        "Tactic counterplay proof timed out"
    );
    if board.is_checkmate() {
        return Ok((gain > 0).then_some(Payoff {
            forced_plies: route.len(),
            movements: route,
            endings: vec![],
            gain,
            clean: true,
        }));
    }
    if drawn(board) {
        return Ok(None);
    }
    let mut lower_bound = gain;
    let mut clean = prior_loss < i16::from(value(Role::Knight));
    let mut continuation: Option<(i16, String, Vec<String>)> = None;
    for counter in board.legal_moves() {
        ensure!(
            Instant::now() < deadline,
            "Tactic counterplay proof timed out"
        );
        let disputed = board.clone().play(counter)?;
        if disputed.is_game_over() {
            return Ok(None);
        }
        let loss = material_gain(counter);
        clean &= loss < i16::from(value(Role::Knight));
        if gain > loss {
            lower_bound = lower_bound.min(gain - loss);
            continue;
        }
        let mut retakes = Vec::new();
        for retake in disputed.legal_moves() {
            ensure!(
                Instant::now() < deadline,
                "Tactic counterplay proof timed out"
            );
            if !retake.is_capture() || retake.to() != counter.to() {
                continue;
            }
            let retained = disputed.clone().play(retake)?;
            if drawn(&retained) {
                continue;
            }
            let converted_gain = gain - loss + material_gain(retake);
            let net = if retained.is_checkmate() {
                converted_gain
            } else {
                let counter = counterplay(&retained, deadline)?;
                if counter == i16::MAX {
                    continue;
                }
                converted_gain - counter
            };
            if net > 0 {
                retakes.push((net, uci(retake)));
            }
        }
        retakes.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let Some((net, _)) = retakes.first() else {
            return Ok(None);
        };
        lower_bound = lower_bound.min(*net);
        let next = uci(counter);
        if continuation
            .as_ref()
            .is_none_or(|(best, reply, _)| (*net, &next) < (*best, reply))
        {
            let retakes = retakes
                .iter()
                .take_while(|(other, _)| engine_ranks_retakes || other == net)
                .map(|(_, movement)| movement.clone())
                .collect();
            continuation = Some((*net, next, retakes));
        }
    }
    if lower_bound <= 0 {
        return Ok(None);
    }
    let mut endings = vec![];
    if let Some((_, counter, retakes)) = continuation {
        clean = false;
        route.extend([counter, retakes[0].clone()]);
        endings.extend(retakes.into_iter().skip(1));
    }
    Ok(Some(Payoff {
        forced_plies: route.len(),
        movements: route,
        endings,
        gain: lower_bound,
        clean,
    }))
}

fn drawn(board: &Chess) -> bool {
    board.is_insufficient_material() || board.is_stalemate()
}

fn counterplay(board: &Chess, deadline: Instant) -> Result<i16> {
    let mut counter = 0;
    for reply in board.legal_moves() {
        ensure!(
            Instant::now() < deadline,
            "Tactic counterplay proof timed out"
        );
        counter = counter.max(material_gain(reply));
        let mut after = board.clone();
        after.play_unchecked(reply);
        if after.is_game_over() {
            counter = i16::MAX;
        }
    }
    Ok(counter)
}

pub(super) fn root_for_move(
    board: &Chess,
    movement: Move,
    deadline: Instant,
) -> Result<Option<ForkRoot>> {
    if movement.is_castle() {
        return Ok(None);
    }
    let role = movement.promotion().unwrap_or(movement.role());
    let Some((_, piece)) = PIECES.iter().find(|(candidate, _)| *candidate == role) else {
        return Ok(None);
    };
    verify_root(board, movement, *piece, deadline)
}

fn verify_root(
    board: &Chess,
    movement: Move,
    piece: ForkPiece,
    deadline: Instant,
) -> Result<Option<ForkRoot>> {
    ensure!(Instant::now() < deadline, "Games fork scan timed out");
    Ok(
        direct_fork(board, movement, deadline)?.map(|targets| ForkRoot {
            movement: uci(movement),
            piece,
            targets: targets.map(|square| square.to_string()),
        }),
    )
}

pub fn roots(board: &Chess, deadline: Instant) -> Result<Vec<ForkRoot>> {
    let legal = board.legal_moves();
    let mut roots = Vec::new();
    for (role, piece) in PIECES {
        for movement in legal.iter().copied().filter(|movement| {
            !movement.is_castle() && movement.promotion().unwrap_or(movement.role()) == role
        }) {
            if let Some(root) = verify_root(board, movement, piece, deadline)? {
                roots.push(root);
            }
        }
    }
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chess::position;
    use std::time::Duration;

    #[test]
    fn a_countercapture_requiring_a_retaker_extends_the_displayed_line() -> Result<()> {
        let board = position("3qk3/p7/8/3R4/5N2/8/8/7K b - - 0 1")?;
        let prefix = vec!["d1d4".to_owned(), "c8b7".to_owned(), "d4d5".to_owned()];
        let exercise = verify_conversion(
            &board,
            prefix,
            1,
            0,
            false,
            Instant::now() + Duration::from_secs(1),
        )?
        .expect("The knight can retake the queen after it captures the rook");
        assert_eq!(exercise.movements[3..], ["d8d5", "f4d5"]);
        assert!(!exercise.clean);
        Ok(())
    }

    #[test]
    fn taking_the_last_piece_into_stalemate_is_not_a_payoff() -> Result<()> {
        let board = position("7k/6b1/5KQ1/8/8/8/8/8 w - - 0 1")?;
        let movement = super::super::parse_move(&board, "g6g7")?;
        assert!(board.clone().play(movement)?.is_checkmate());
        let stalemate = position("7k/5b2/6K1/5Q2/8/8/8/8 w - - 0 1")?;
        let movement = super::super::parse_move(&stalemate, "f5f7")?;
        assert!(stalemate.clone().play(movement)?.is_stalemate());
        let material = material_gain(movement);
        let taken = stalemate.play(movement)?;
        assert!(
            verify_conversion(
                &taken,
                vec!["f5f7".into()],
                material,
                0,
                false,
                Instant::now() + Duration::from_secs(1),
            )?
            .is_none()
        );
        Ok(())
    }

    #[test]
    fn a_mating_capture_keeps_its_actual_material_gain() -> Result<()> {
        let board = position("7k/6b1/5KQ1/8/8/8/8/8 w - - 0 1")?;
        let capture = super::super::parse_move(&board, "g6g7")?;
        let material = material_gain(capture);
        let taken = board.play(capture)?;
        let payoff = verify_conversion(
            &taken,
            vec!["g6g7".into()],
            material,
            0,
            false,
            Instant::now() + Duration::from_secs(1),
        )?
        .expect("A material-winning mate has no counterplay");
        assert_eq!(payoff.gain, 3);
        Ok(())
    }

    #[test]
    fn a_legal_defense_that_draws_the_exchange_blocks_the_payoff() -> Result<()> {
        let without_extra_material = position("8/8/8/1Nn2r2/8/5k2/8/6K1 w - - 0 1")?;
        let with_extra_material = position("8/p7/8/1Nn2r2/8/5k2/8/6K1 w - - 0 1")?;
        let fork = || ForkRoot {
            movement: "b5d4".into(),
            piece: ForkPiece::Knight,
            targets: ["f3".into(), "f5".into()],
        };
        let deadline = || Instant::now() + Duration::from_secs(1);
        assert!(payoff(&without_extra_material, &fork(), deadline())?.is_none());
        assert!(payoff(&with_extra_material, &fork(), deadline())?.is_some());
        Ok(())
    }

    #[test]
    fn detects_all_forking_pieces_in_rollout_order() -> Result<()> {
        for (piece, fen, movement) in [
            (
                ForkPiece::Knight,
                "8/8/8/1Nn2r2/8/5k2/8/6K1 w - - 0 1",
                "b5d4",
            ),
            (ForkPiece::Rook, "8/n5R1/8/8/8/8/1K6/3r3k w - - 0 1", "g7h7"),
            (
                ForkPiece::Pawn,
                "8/8/4k1n1/8/5PK1/1r6/8/8 w - - 0 1",
                "f4f5",
            ),
            (
                ForkPiece::Bishop,
                "8/8/7K/8/1k3B2/6r1/5n2/8 w - - 0 1",
                "f4d6",
            ),
            (
                ForkPiece::Queen,
                "2Q5/8/3k4/6r1/8/4K3/8/2n5 w - - 0 1",
                "c8d8",
            ),
            (ForkPiece::King, "6r1/6n1/4K3/8/8/8/k7/8 w - - 0 1", "e6f7"),
            (
                ForkPiece::Queen,
                "3k4/P7/1K6/n7/8/5r2/8/8 w - - 0 1",
                "a7a8q",
            ),
        ] {
            let findings = roots(&position(fen)?, Instant::now() + Duration::from_secs(1))?;
            assert!(
                findings
                    .iter()
                    .any(|root| root.movement == movement && root.piece == piece),
                "{piece:?} {movement} missing from {findings:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_defused_geometric_forks_and_unsafe_king_captures() -> Result<()> {
        for (fen, movement) in [
            // The black bishop can take the forking knight.
            ("8/8/8/1Nn1br2/8/5k2/8/6K1 w - - 0 1", "b5d4"),
            // The rook guards the knight's square, so the king cannot capture there.
            ("6r1/6n1/4K3/8/8/8/k7/8 w - - 0 1", "e6f6"),
            // The knight cannot move away from the line pin.
            ("6k1/8/8/8/2r5/2N5/8/2K5 w - - 0 1", "c3e4"),
        ] {
            let findings = roots(&position(fen)?, Instant::now() + Duration::from_secs(1))?;
            assert!(findings.iter().all(|root| root.movement != movement));
        }
        Ok(())
    }
}
