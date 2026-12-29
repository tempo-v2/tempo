use super::{clean_piece_capture, forks, limit::Limit, parse_move, uci, value};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::{
    Bitboard, Chess, EnPassantMode, FromSetup, Move, Piece, Position, Rank, Role, Square, attacks,
};
use serde::{Deserialize, Serialize};
use std::time::Instant;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Family {
    Skewer,
    Pin,
    Discovery,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Skewer,
    Pin,
    DiscoveredAttack,
    DiscoveredCheck,
}

impl Kind {
    pub(crate) fn family(self) -> Family {
        match self {
            Self::Skewer => Family::Skewer,
            Self::Pin => Family::Pin,
            Self::DiscoveredAttack | Self::DiscoveredCheck => Family::Discovery,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Skewer => "Skewer",
            Self::Pin => "Pin",
            Self::DiscoveredAttack => "Discovered attack",
            Self::DiscoveredCheck => "Discovered check",
        }
    }

    /// Stable order for describing an identical, independently proved route.
    pub(crate) fn route_preference(self) -> u16 {
        match self {
            Self::Skewer => 0,
            Self::Pin => 1,
            Self::DiscoveredCheck => 2,
            Self::DiscoveredAttack => 3,
        }
    }
}

/// One legal candidate per move and kind. The immutable board identifies its
/// geometry, so the sealed record stays bounded even for the largest move list.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Root {
    pub movement: String,
    pub kind: Kind,
}

#[derive(Debug)]
pub(crate) struct Proof {
    pub payoff: forks::Payoff,
    pub arrows: Vec<[String; 2]>,
    pub direct_captures: Vec<String>,
}

#[derive(Clone, Copy)]
pub(super) struct Ray {
    pub(super) slider: Square,
    pub(super) front: Square,
    pub(super) rear: Square,
}

#[derive(Clone, Copy)]
pub(super) enum Geometry {
    Ray(Ray),
    PinnedRecapture { pinner: Square, defender: Square },
    Discovery { slider: Square, target: Square },
}

struct ProvedGeometry {
    payoff: forks::Payoff,
    arrow: [Square; 2],
    targets: Bitboard,
}

#[derive(Clone, Copy)]
enum RequiredReply {
    Any,
    RevealedAttack,
    ExposesRear(Ray),
}

fn deadline_check(deadline: impl Limit) -> Result<()> {
    ensure!(deadline.visit(), "Line tactic proof timed out");
    Ok(())
}

pub(crate) fn roots_for_move(
    board: &Chess,
    movement: Move,
    families: &[Family],
    deadline: Instant,
) -> Result<Vec<Root>> {
    let mut after = board.clone();
    after.play_unchecked(movement);
    let mut roots = Vec::new();
    for &family in families {
        deadline_check(deadline)?;
        let mut candidates = geometries(board, &after, movement, family);
        candidates.sort_unstable_by_key(|(kind, _)| *kind);
        candidates.dedup_by_key(|(kind, _)| *kind);
        roots.extend(candidates.into_iter().map(|(kind, _)| Root {
            movement: uci(movement),
            kind,
        }));
    }
    Ok(roots)
}

pub(crate) fn roots(board: &Chess, family: Family, deadline: Instant) -> Result<Vec<Root>> {
    deadline_check(deadline)?;
    let mut roots = Vec::new();
    for movement in board.legal_moves() {
        roots.extend(roots_for_move(board, movement, &[family], deadline)?);
    }
    roots.sort_unstable_by(|a, b| (&a.movement, a.kind).cmp(&(&b.movement, b.kind)));
    Ok(roots)
}

fn select(
    board: &Chess,
    root: &Root,
    deadline: impl Limit,
) -> Result<Option<(Geometry, ProvedGeometry)>> {
    deadline_check(deadline)?;
    let movement = parse_move(board, &root.movement)?;
    ensure!(
        uci(movement) == root.movement,
        "Noncanonical line tactic move"
    );
    let after = board.clone().play(movement)?;
    let mut selected: Option<(Geometry, ProvedGeometry)> = None;
    for (kind, geometry) in geometries(board, &after, movement, root.kind.family()) {
        deadline_check(deadline)?;
        if kind != root.kind {
            continue;
        }
        let Some(proof) = prove_geometry(board, &after, movement, geometry, deadline)? else {
            continue;
        };
        if selected.as_ref().is_none_or(|(_, previous)| {
            (
                proof.payoff.forced_plies,
                &proof.payoff.movements,
                proof.arrow,
            ) < (
                previous.payoff.forced_plies,
                &previous.payoff.movements,
                previous.arrow,
            )
        }) {
            selected = Some((geometry, proof));
        }
    }
    Ok(selected)
}

/// The exact geometry which survived the payoff proof, before reducing it to a display arrow.
pub(super) fn witness(
    board: &Chess,
    root: &Root,
    limit: impl Limit,
) -> Result<Option<(Geometry, forks::Payoff, Bitboard)>> {
    Ok(select(board, root, limit)?.map(|(geometry, proof)| (geometry, proof.payoff, proof.targets)))
}

pub(crate) fn prove(board: &Chess, root: &Root, deadline: Instant) -> Result<Option<Proof>> {
    let Some((
        _,
        ProvedGeometry {
            payoff,
            arrow,
            targets,
        },
    )) = select(board, root, deadline)?
    else {
        return Ok(None);
    };
    let movement = parse_move(board, &root.movement)?;
    let mut direct_captures = Vec::new();
    for capture in board.legal_moves() {
        deadline_check(deadline)?;
        if capture != movement
            && targets.contains(capture.to())
            && clean_piece_capture(board, capture)
            && !board.clone().play(capture)?.is_stalemate()
        {
            direct_captures.push(uci(capture));
        }
    }
    direct_captures.sort_unstable();
    Ok(Some(Proof {
        payoff,
        arrows: vec![arrow.map(|square| square.to_string())],
        direct_captures,
    }))
}

fn geometries(before: &Chess, after: &Chess, root: Move, family: Family) -> Vec<(Kind, Geometry)> {
    let mover = before.turn();
    let own_sliders = after.board().by_color(mover) & after.board().sliders();
    let vacated = before.board().occupied() & !after.board().occupied();
    let mut found = Vec::new();
    for slider in own_sliders {
        if family == Family::Discovery {
            if before.board().piece_at(slider) != after.board().piece_at(slider) {
                continue;
            }
            let targets = after.board().attacks_from(slider) & after.board().by_color(!mover);
            for target in targets {
                if (attacks::between(slider, target) & vacated).any()
                    && legal_threat(after, slider, target)
                {
                    let kind = if after.board().role_at(target) == Some(Role::King) {
                        Kind::DiscoveredCheck
                    } else {
                        Kind::DiscoveredAttack
                    };
                    found.push((kind, Geometry::Discovery { slider, target }));
                }
            }
            continue;
        }
        let original = if before.board().piece_at(slider) == after.board().piece_at(slider) {
            Some(slider)
        } else if let Move::Castle { rook, .. } = root {
            Some(rook)
        } else {
            root.from()
                .filter(|&from| before.board().sliders().contains(from))
        };
        for ray in rays(after, slider) {
            let front = ray_value(after.board().role_at(ray.front).expect("front piece"));
            let rear = ray_value(after.board().role_at(ray.rear).expect("rear piece"));
            let kind = match family {
                Family::Skewer if front > rear => Kind::Skewer,
                Family::Pin if front < rear => Kind::Pin,
                _ => continue,
            };
            if !original.is_some_and(|from| {
                rays(before, from).any(|prior| prior.front == ray.front && prior.rear == ray.rear)
            }) {
                found.push((kind, Geometry::Ray(ray)));
            }
        }
    }
    if family == Family::Pin && root.is_capture() {
        let target = root.to();
        let defenders = after
            .board()
            .attacks_to(target, !mover, after.board().occupied())
            & !after.board().kings();
        let king = after.board().king_of(!mover).expect("defender king");
        for defender in defenders {
            if let Some(pinner) = checks_after_capture(after, defender, target).single_square()
                && attacks::between(pinner, king).contains(defender)
                && before.board().by_color(mover).contains(pinner)
                && before.board().sliders().contains(pinner)
                && rays(before, pinner).any(|ray| ray.front == defender && ray.rear == king)
            {
                found.push((Kind::Pin, Geometry::PinnedRecapture { pinner, defender }));
            }
        }
    }
    found
}

fn ray_value(role: Role) -> u8 {
    if role == Role::King {
        u8::MAX
    } else {
        value(role)
    }
}

fn rays(board: &Chess, slider: Square) -> impl Iterator<Item = Ray> + '_ {
    let position = board.board();
    let piece = position.piece_at(slider).expect("known slider");
    let occupied = position.occupied();
    let enemy = position.by_color(!piece.color);
    let front = position.attacks_from(slider) & enemy;
    front.into_iter().flat_map(move |front| {
        let rear = if legal_threat(board, slider, front) {
            attacks::attacks(slider, piece, occupied.without(front)) & enemy
        } else {
            Bitboard::EMPTY
        };
        rear.into_iter()
            .filter(move |&rear| attacks::between(slider, rear).contains(front))
            .map(move |rear| Ray {
                slider,
                front,
                rear,
            })
    })
}

fn legal_threat(board: &Chess, from: Square, target: Square) -> bool {
    let position = board.board();
    let Some(piece) = position.piece_at(from) else {
        return false;
    };
    if !position.by_color(!piece.color).contains(target)
        || !position.attacks_from(from).contains(target)
    {
        return false;
    }
    if position.role_at(target) == Some(Role::King) {
        return board.turn() != piece.color && board.checkers().contains(from);
    }
    checks_after_capture(board, from, target).is_empty()
}

/// Geometric capture candidates already identify both pieces. Test king safety
/// on that capture's occupancy, removing the captured unit from the attack set.
fn checks_after_capture(board: &Chess, from: Square, target: Square) -> Bitboard {
    let position = board.board();
    let piece = position.piece_at(from).expect("capture candidate");
    let king = if piece.role == Role::King {
        target
    } else {
        position
            .king_of(piece.color)
            .expect("capturing side's king")
    };
    board
        .king_attackers(king, !piece.color, position.occupied().without(from))
        .without(target)
}

fn prove_geometry(
    before: &Chess,
    after: &Chess,
    root: Move,
    geometry: Geometry,
    deadline: impl Limit,
) -> Result<Option<ProvedGeometry>> {
    match geometry {
        Geometry::Ray(
            ray @ Ray {
                slider,
                front,
                rear,
            },
        ) => {
            let targets = Bitboard::from_square(front).with(rear);
            let required = if after.board().role_at(rear) == Some(Role::King) {
                if !pin_denies_escape(after, ray, deadline)? {
                    return Ok(None);
                }
                RequiredReply::Any
            } else {
                RequiredReply::ExposesRear(ray)
            };
            Ok(
                payoff_through(after, root, (slider, targets), None, required, deadline)?.map(
                    |(payoff, targets)| ProvedGeometry {
                        payoff,
                        arrow: [slider, front],
                        targets,
                    },
                ),
            )
        }
        Geometry::PinnedRecapture { pinner, defender } => {
            Ok(
                capture_at_root(after, root, std::iter::once(defender), deadline)?.map(|payoff| {
                    ProvedGeometry {
                        payoff,
                        arrow: [pinner, defender],
                        targets: Bitboard::from_square(root.to()),
                    }
                }),
            )
        }
        Geometry::Discovery { slider, target } => {
            let check = after.board().role_at(target) == Some(Role::King);
            if check
                && root.is_capture()
                && let Some(payoff) = capture_at_root(
                    after,
                    root,
                    recaptures_constrained_by_check(after, root.to(), slider),
                    deadline,
                )?
            {
                return Ok(Some(ProvedGeometry {
                    payoff,
                    arrow: [slider, target],
                    targets: Bitboard::from_square(root.to()),
                }));
            }
            let own = after.board().by_color(before.turn());
            let enemy = after.board().by_color(after.turn()) & !after.board().kings();
            let occupied = after.board().occupied();
            let primary = if check {
                let piece = after.board().piece_at(slider).expect("revealed slider");
                (attacks::attacks(slider, piece, occupied.without(target)) & enemy)
                    .into_iter()
                    .filter(|&rear| attacks::between(slider, rear).contains(target))
                    .collect()
            } else {
                Bitboard::from_square(target)
            };
            let mut secondary = root.from().filter(|_| !root.is_castle()).and_then(|from| {
                let to = root.to();
                if !own.contains(to) || to == slider {
                    return None;
                }
                let targets: Bitboard = (after.board().attacks_from(to) & enemy)
                    .into_iter()
                    .filter(|&victim| {
                        legal_threat(after, to, victim) && !legal_threat(before, from, victim)
                    })
                    .collect();
                targets.any().then_some((to, targets))
            });
            if check && let Some((attacker, targets)) = secondary {
                let restricted =
                    check_restricted_targets(after, slider, attacker, targets, deadline)?;
                secondary = restricted.any().then_some((attacker, restricted));
            }
            let required = if check {
                RequiredReply::Any
            } else {
                RequiredReply::RevealedAttack
            };
            Ok(payoff_through(
                after,
                root,
                (slider, primary),
                secondary,
                required,
                deadline,
            )?
            .map(|(payoff, targets)| ProvedGeometry {
                payoff,
                arrow: [slider, target],
                targets,
            }))
        }
    }
}

fn capture_at_root(
    after: &Chess,
    root: Move,
    denied_defenders: impl Iterator<Item = Square>,
    deadline: impl Limit,
) -> Result<Option<forks::Payoff>> {
    let target = root.to();
    let board = after.board();
    let attacker = board
        .piece_at(target)
        .expect("root capture has been played");
    let root_gain = forks::material_gain(root);
    let mut best_defense: Option<i16> = None;
    for from in denied_defenders {
        deadline_check(deadline)?;
        let defender = board.piece_at(from).expect("named recapturing piece");
        let promotion = promotion_gain(defender, target);
        let lost = i16::from(value(attacker.role)) + promotion;
        // The pinned or checking slider remains a potential retaker when
        // computing this upper bound. Counting a merely geometric retake
        // can withhold a proof, but cannot invent an advantage for the motif.
        let retake = if defender.role == Role::King {
            0
        } else {
            board
                .attacks_to(target, attacker.color, board.occupied().without(from))
                .into_iter()
                .map(|square| {
                    let piece = board.piece_at(square).expect("geometric retaker");
                    i16::from(value(defender.role)) + promotion + promotion_gain(piece, target)
                })
                .max()
                .unwrap_or(0)
        };
        let gain = root_gain - lost + retake;
        best_defense = Some(best_defense.map_or(gain, |previous| previous.min(gain)));
    }
    let Some(best_defense) = best_defense else {
        return Ok(None);
    };
    let payoff = forks::verify_conversion(after, vec![uci(root)], root_gain, 0, false, deadline)?;
    Ok(payoff.filter(|proof| proof.gain > best_defense))
}

fn promotion_gain(piece: Piece, target: Square) -> i16 {
    if piece.role == Role::Pawn && piece.color.relative_rank(target.rank()) == Rank::Eighth {
        i16::from(value(Role::Queen) - value(Role::Pawn))
    } else {
        0
    }
}

fn recaptures_constrained_by_check(
    board: &Chess,
    target: Square,
    slider: Square,
) -> impl Iterator<Item = Square> + '_ {
    board
        .board()
        .attacks_to(target, board.turn(), board.board().occupied())
        .into_iter()
        .filter(move |&defender| {
            checks_after_capture(board, defender, target).single_square() == Some(slider)
        })
}

fn position_without_slider(board: &Chess, slider: Square) -> Option<Chess> {
    let mut setup = board.to_setup(EnPassantMode::Always);
    setup.board.discard_piece_at(slider);
    setup.castling_rights.discard(slider);
    Chess::from_setup(setup, board.castles().mode()).ok()
}

fn uses_slider_square(reply: Move, from: Square, slider: Square) -> bool {
    reply.is_castle() || reply.to() == slider || attacks::between(from, reply.to()).contains(slider)
}

/// The exact pin must deny a move that would let its victim escape the slider.
fn pin_denies_escape(board: &Chess, ray: Ray, deadline: impl Limit) -> Result<bool> {
    let Some(without_slider) = position_without_slider(board, ray.slider) else {
        return Ok(false);
    };
    let slider = board.board().piece_at(ray.slider).expect("pinning piece");
    for reply in without_slider.legal_moves() {
        deadline_check(deadline)?;
        if reply.from() != Some(ray.front)
            || uses_slider_square(reply, ray.front, ray.slider)
            || attacks::aligned(ray.slider, ray.rear, reply.to())
            || board.is_legal(reply)
        {
            continue;
        }
        let escaped = without_slider.clone().play(reply)?;
        if !attacks::attacks(ray.slider, slider, escaped.board().occupied()).contains(reply.to()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A second threat belongs to the discovery only if the opened check removes
/// a defense. Keep the remaining checkers, and disregard moves that become
/// physically possible only because the revealed slider's square was emptied.
fn check_restricted_targets(
    board: &Chess,
    slider: Square,
    attacker: Square,
    targets: Bitboard,
    deadline: impl Limit,
) -> Result<Bitboard> {
    let Some(without_slider) = position_without_slider(board, slider) else {
        return Ok(Bitboard::EMPTY);
    };
    let mut restricted = Bitboard::EMPTY;
    for reply in without_slider.legal_moves() {
        deadline_check(deadline)?;
        let Some(from) = reply.from() else { continue };
        if uses_slider_square(reply, from, slider) || board.is_legal(reply) {
            continue;
        }
        let victim = match reply {
            Move::EnPassant { from, to } => Square::from_coords(to.file(), from.rank()),
            _ => reply.to(),
        };
        if reply.is_capture() && victim == attacker {
            return Ok(targets);
        }
        if targets.contains(from)
            && !legal_threat(&without_slider.clone().play(reply)?, attacker, reply.to())
        {
            restricted.add(from);
        }
        // A different piece may interpose between the attacker and a
        // stationary victim. Credit only the threat this reply blocks.
        for target in targets.without(from) {
            if attacks::between(attacker, target).contains(reply.to()) {
                restricted.add(target);
            }
        }
    }
    Ok(restricted)
}

/// A legal reply must leave a certified win on one of this motif's targets.
/// Required reply evidence establishes that the named ray changes the payoff.
fn payoff_through(
    after: &Chess,
    root: Move,
    primary: (Square, Bitboard),
    secondary: Option<(Square, Bitboard)>,
    required: RequiredReply,
    deadline: impl Limit,
) -> Result<Option<(forks::Payoff, Bitboard)>> {
    let mut hardest: Option<forks::Payoff> = None;
    let mut forced_plies = 0;
    let mut clean = true;
    let mut witnessed = matches!(required, RequiredReply::Any);
    let mut won = Bitboard::EMPTY;
    let captures = |movement: Move, (attacker, targets): (Square, Bitboard)| {
        movement.from() == Some(attacker) && targets.contains(movement.to())
    };
    for reply in after.legal_moves() {
        deadline_check(deadline)?;
        let wins = forks::connected_payoffs(
            after,
            root,
            reply,
            // Every defense must concede a positive conversion from the
            // named attack even without material the root already captured.
            0,
            |capture| {
                captures(capture, primary)
                    || secondary.is_some_and(|target| captures(capture, target))
            },
            deadline,
        )?;
        if !witnessed {
            witnessed = match required {
                RequiredReply::Any => true,
                RequiredReply::RevealedAttack => secondary.is_none_or(|target| {
                    wins.iter().all(|(capture, _)| !captures(*capture, target))
                }),
                RequiredReply::ExposesRear(ray) => {
                    reply.from() == Some(ray.front)
                        && !reply.is_castle()
                        && wins.iter().any(|(capture, _)| capture.to() == ray.rear)
                        && !legal_threat(&after.clone().play(reply)?, ray.slider, reply.to())
                }
            };
        }
        for (capture, _) in &wins {
            won.add(capture.to());
        }
        let Some(best) = forks::preferred_payoff(wins) else {
            return Ok(None);
        };
        clean &= best.clean;
        forced_plies = forced_plies.max(best.forced_plies);
        if hardest.as_ref().is_none_or(|previous| {
            (best.gain, best.clean, &best.movements)
                < (previous.gain, previous.clean, &previous.movements)
        }) {
            hardest = Some(best);
        }
    }
    if !witnessed {
        return Ok(None);
    }
    Ok(hardest.map(|mut line| {
        line.clean = clean;
        line.forced_plies = forced_plies;
        (line, won)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chess::position;
    use std::time::Duration;

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    #[test]
    fn legal_line_tactics_win_their_connected_targets() -> Result<()> {
        for (kind, fen, movement, final_move, arrow) in [
            (
                Kind::Skewer,
                "4q3/8/8/4k3/8/8/8/R6K w - - 0 1",
                "a1e1",
                "e1e8",
                ["e1", "e5"],
            ),
            (
                Kind::Pin,
                "4k3/8/8/4n3/8/8/8/R6K w - - 0 1",
                "a1e1",
                "e1e5",
                ["e1", "e5"],
            ),
            (
                Kind::Pin,
                "4k3/8/4n3/8/3q4/2B5/8/4R2K w - - 0 1",
                "c3d4",
                "c3d4",
                ["e1", "e6"],
            ),
            (
                Kind::DiscoveredAttack,
                "8/q7/8/8/8/3k4/N7/R1K5 w - - 0 1",
                "a2b4",
                "a1a7",
                ["a1", "a7"],
            ),
            (
                Kind::DiscoveredCheck,
                "k7/4b3/8/8/1q6/8/N7/R6K w - - 0 1",
                "a2b4",
                "a2b4",
                ["a1", "a8"],
            ),
        ] {
            let mut board = position(fen)?;
            let candidates = roots(&board, kind.family(), deadline())?;
            assert!(candidates.windows(2).all(|pair| pair[0] != pair[1]));
            let root = candidates
                .into_iter()
                .find(|r| r.movement == movement && r.kind == kind)
                .unwrap_or_else(|| panic!("{} {movement} should be a candidate", kind.label()));
            let round_trip: Root = serde_json::from_slice(&serde_json::to_vec(&root)?)?;
            let proof = prove(&board, &round_trip, deadline())?
                .unwrap_or_else(|| panic!("{} {movement} should win material", kind.label()));
            assert!(proof.payoff.gain > 0);
            assert_eq!(proof.payoff.movements.first().unwrap(), movement);
            assert_eq!(proof.payoff.movements.last().unwrap(), final_move);
            assert_eq!(proof.arrows, vec![arrow.map(str::to_owned)]);
            for movement in &proof.payoff.movements {
                let played = parse_move(&board, movement)?;
                board = board.play(played)?;
            }
        }
        Ok(())
    }

    #[test]
    fn one_legal_refutation_prevents_a_payoff_and_expiry_is_a_failure() -> Result<()> {
        let board = position("8/4q3/8/4k3/8/8/8/R6K w - - 0 1")?;
        let root = roots(&board, Family::Skewer, deadline())?
            .into_iter()
            .find(|r| r.movement == "a1e1")
            .expect("skewer geometry");
        let mut defense = board.clone();
        for movement in ["a1e1", "e5d6", "e1e7", "d6e7"] {
            let movement = parse_move(&defense, movement)?;
            defense = defense.play(movement)?;
        }
        assert!(defense.is_insufficient_material());
        assert!(prove(&board, &root, deadline())?.is_none());
        assert!(roots(&board, Family::Skewer, Instant::now()).is_err());
        assert!(prove(&board, &root, Instant::now()).is_err());
        Ok(())
    }

    #[test]
    fn relative_line_threats_respect_the_sliders_own_pin() -> Result<()> {
        for (pieces, family) in [("qb6", Family::Pin), ("bq6", Family::Skewer)] {
            let pinned = position(&format!("4r2k/8/8/8/8/{pieces}/4R3/4K3 w - - 0 1"))?;
            assert!(parse_move(&pinned, "e2e3").is_ok());
            assert!(
                !roots(&pinned, family, deadline())?
                    .iter()
                    .any(|r| r.movement == "e2e3")
            );
            let unpinned = position(&format!("7k/8/8/8/8/{pieces}/4R3/4K3 w - - 0 1"))?;
            assert!(
                roots(&unpinned, family, deadline())?
                    .iter()
                    .any(|r| r.movement == "e2e3")
            );
        }
        Ok(())
    }

    #[test]
    fn discovery_requires_a_vacated_ray_and_identifies_the_stationary_checker() -> Result<()> {
        let unpinned = position("4r2k/8/8/1q6/8/8/4B3/4K3 w - - 0 1")?;
        assert!(parse_move(&unpinned, "e1d1").is_ok());
        assert!(
            !roots(&unpinned, Family::Discovery, deadline())?
                .iter()
                .any(|r| r.movement == "e1d1")
        );
        let direct = position("4q3/8/8/4k3/8/8/8/R6K w - - 0 1")?;
        assert!(
            !roots(&direct, Family::Discovery, deadline())?
                .iter()
                .any(|r| r.movement == "a1e1")
        );

        let double = position("k7/8/8/8/8/8/B7/R6K w - - 0 1")?;
        let movement = parse_move(&double, "a2d5")?;
        assert_eq!(double.clone().play(movement)?.checkers().count(), 2);
        assert!(
            roots(&double, Family::Discovery, deadline())?
                .iter()
                .any(|r| r.movement == "a2d5" && r.kind == Kind::DiscoveredCheck)
        );
        Ok(())
    }

    #[test]
    fn simpler_legal_captures_address_the_proved_target() -> Result<()> {
        let board = position("1Q6/q7/8/8/8/3k4/N7/R1K5 w - - 0 1")?;
        let root = Root {
            movement: "a2b4".to_owned(),
            kind: Kind::DiscoveredAttack,
        };
        let proof = prove(&board, &root, deadline())?.expect("the discovered attack can win a7");
        assert_eq!(proof.direct_captures, ["b8a7"]);
        Ok(())
    }

    #[test]
    fn discovered_check_must_affect_the_defense_of_the_movers_target() -> Result<()> {
        let root = Root {
            movement: "a2b4".to_owned(),
            kind: Kind::DiscoveredCheck,
        };
        let defended = position("k7/8/8/3n4/8/8/N7/R6K w - - 0 1")?;
        let proof =
            prove(&defended, &root, deadline())?.expect("the discovered check prevents Nxb4");
        assert_eq!(proof.payoff.movements.last().unwrap(), "b4d5");

        let already_pinned = position("k7/8/8/3r4/8/8/N5B1/R6K w - - 0 1")?;
        assert!(roots(&already_pinned, Family::Discovery, deadline())?.contains(&root));
        assert!(prove(&already_pinned, &root, deadline())?.is_none());
        Ok(())
    }

    #[test]
    fn discovered_check_denies_interposition_on_the_movers_threat_ray() -> Result<()> {
        let root = Root {
            movement: "a2d5".to_owned(),
            kind: Kind::DiscoveredCheck,
        };
        for (fen, defense, interposes) in [
            ("2B5/1np5/k7/8/8/8/B7/R6K w - - 0 1", "c7c6", true),
            ("2B5/1n1p4/k7/8/8/8/B7/R6K w - - 0 1", "d7d6", false),
        ] {
            let board = position(fen)?;
            assert!(roots(&board, Family::Discovery, deadline())?.contains(&root));
            let after = board.clone().play(parse_move(&board, &root.movement)?)?;
            assert_eq!(after.checkers().single_square(), Some(Square::A1));
            assert!(parse_move(&after, defense).is_err());
            let without_check =
                position_without_slider(&after, Square::A1).expect("remove the revealed rook");
            let defended = without_check
                .clone()
                .play(parse_move(&without_check, defense)?)?;
            assert_eq!(legal_threat(&defended, Square::D5, Square::B7), !interposes);
            let proof = prove(&board, &root, deadline())?;
            if interposes {
                let mut replies: Vec<_> = after.legal_moves().into_iter().map(uci).collect();
                replies.sort_unstable();
                assert_eq!(replies, ["a6b5", "a6b6"]);
                let proof = proof.expect("the opened check prevents a legal ray interposition");
                assert_eq!(proof.payoff.movements.last().unwrap(), "d5b7");
                assert_eq!(proof.payoff.gain, 3);
            } else {
                assert!(
                    proof.is_none(),
                    "a move outside the threat ray changes no capture"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn an_earlier_capture_cannot_pay_for_a_losing_skewer_exchange() -> Result<()> {
        let root = Root {
            movement: "a1e1".to_owned(),
            kind: Kind::Skewer,
        };
        let refuted = position("8/4p3/8/4k3/6P1/8/p6K/R3q3 w - - 0 1")?;
        assert!(roots(&refuted, Family::Skewer, deadline())?.contains(&root));
        let mut defense = refuted.clone();
        for movement in ["a1e1", "e5d6", "e1e7", "d6e7"] {
            let movement = parse_move(&defense, movement)?;
            defense = defense.play(movement)?;
        }
        assert!(prove(&refuted, &root, deadline())?.is_none());

        let profitable = position("4q3/8/8/4k3/8/8/8/R3n2K w - - 0 1")?;
        let proof =
            prove(&profitable, &root, deadline())?.expect("the skewer wins the queen after Rxe1+");
        assert_eq!(proof.payoff.movements.last().unwrap(), "e1e8");
        assert_eq!(proof.payoff.gain, 9);
        Ok(())
    }

    #[test]
    fn a_root_capture_needs_more_gain_than_an_equivalent_unconstrained_recapture() -> Result<()> {
        for (kind, fen, root, legal_recapture, constrained_recapture) in [
            (
                Kind::Pin,
                "4k3/5q2/6B1/4n3/8/8/p6P/4R2K w - - 0 1",
                "g6f7",
                "e8f7",
                "e5f7",
            ),
            (
                Kind::DiscoveredCheck,
                "8/4b3/8/8/kq6/8/N7/R6K w - - 0 1",
                "a2b4",
                "a4b4",
                "e7b4",
            ),
        ] {
            let board = position(fen)?;
            let after = board.clone().play(parse_move(&board, root)?)?;
            assert!(parse_move(&after, legal_recapture).is_ok());
            assert!(parse_move(&after, constrained_recapture).is_err());
            let root = Root {
                movement: root.to_owned(),
                kind,
            };
            assert!(roots(&board, kind.family(), deadline())?.contains(&root));
            assert!(
                prove(&board, &root, deadline())?.is_none(),
                "{} recapture is incidental",
                kind.label()
            );
        }
        Ok(())
    }

    #[test]
    fn an_absolute_pin_does_not_get_credit_for_a_trapped_front_piece() -> Result<()> {
        let root = Root {
            movement: "a7a8".to_owned(),
            kind: Kind::Pin,
        };
        for fen in [
            "1n5k/R2p4/p1p5/8/8/8/8/7K w - - 0 1",
            "1n5k/R2p4/p1pn4/1n6/8/3PPP2/8/7K w - - 0 1",
        ] {
            let board = position(fen)?;
            assert!(roots(&board, Family::Pin, deadline())?.contains(&root));
            assert!(
                prove(&board, &root, deadline())?.is_none(),
                "the trapped b8 knight has no escape to deny in {fen}"
            );
        }
        let unpinned = position("1n6/R2p3k/p1p5/8/8/8/8/7K w - - 0 1")?;
        let after = unpinned
            .clone()
            .play(parse_move(&unpinned, &root.movement)?)?;
        assert!(
            after
                .legal_moves()
                .iter()
                .all(|reply| reply.from() != Some(Square::B8))
        );
        Ok(())
    }

    #[test]
    fn credible_front_escapes_can_leave_a_profitable_rear_capture() -> Result<()> {
        for (kind, fen, front_escape) in [
            (Kind::Pin, "7k/8/3r4/2n1P3/3P4/8/1BP4P/7K w - - 0 1", "c5b7"),
            (
                Kind::Skewer,
                "7k/8/3n4/2r1P3/8/8/1BP4P/7K w - - 0 1",
                "c5c6",
            ),
        ] {
            let board = position(fen)?;
            let root = Root {
                movement: "b2a3".to_owned(),
                kind,
            };
            assert!(roots(&board, kind.family(), deadline())?.contains(&root));
            let after = board.clone().play(parse_move(&board, &root.movement)?)?;
            let defended = after.clone().play(parse_move(&after, front_escape)?)?;
            assert!(parse_move(&defended, "a3d6").is_ok());
            assert!(
                prove(&board, &root, deadline())?.is_some(),
                "{} has a connected ray payoff",
                kind.label()
            );
        }
        Ok(())
    }

    #[test]
    fn a_trapped_front_piece_does_not_establish_a_skewer_payoff() -> Result<()> {
        let board = position("7k/8/2pn4/1brpP3/2p5/8/1BP4P/7K w - - 0 1")?;
        let root = Root {
            movement: "b2a3".to_owned(),
            kind: Kind::Skewer,
        };
        assert!(roots(&board, Family::Skewer, deadline())?.contains(&root));
        let after = board.clone().play(parse_move(&board, &root.movement)?)?;
        assert!(
            after
                .legal_moves()
                .iter()
                .all(|reply| reply.from() != Some(Square::C5))
        );
        assert!(prove(&board, &root, deadline())?.is_none());
        Ok(())
    }
}
