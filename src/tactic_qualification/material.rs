//! Pure material proof selection shared by Games review and Spar report qualification.
use crate::{
    chess::{self, PuzzleTheme, forks, line_tactics},
    tactic_qualification,
    tactic_worker_protocol::{Root, Score, Side},
};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::{Chess, Color, Position};
use std::time::Instant;

pub(crate) struct CandidateView<'a> {
    pub(crate) captures: &'a [String],
    pub(crate) forks: &'a [forks::ForkRoot],
    pub(crate) lines: &'a [line_tactics::Root],
}

#[derive(Debug)]
pub(crate) struct ProofUnavailable;
impl std::fmt::Display for ProofUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Material proof unavailable")
    }
}
impl std::error::Error for ProofUnavailable {}

pub(crate) fn allows_short_mate(board: &Chess, answer: &str, deadline: Instant) -> Result<bool> {
    let after = board.clone().play(chess::parse_move(board, answer)?)?;
    chess::mates::has_short_mate(&after, deadline).map_err(|_| ProofUnavailable.into())
}

pub(crate) fn safe_material_route(
    board: &Chess,
    moves: &[String],
    endings: &[String],
    deadline: Instant,
) -> Result<bool> {
    let mut board = board.clone();
    for (ply, movement) in moves.iter().enumerate() {
        if ply % 2 == 0 && allows_short_mate(&board, movement, deadline)? {
            return Ok(false);
        }
        if ply + 1 == moves.len() {
            for ending in endings {
                if allows_short_mate(&board, ending, deadline)? {
                    return Ok(false);
                }
            }
        }
        board = board.clone().play(chess::parse_move(&board, movement)?)?;
    }
    Ok(true)
}

pub(crate) enum Motif {
    Capture,
    Fork(forks::ForkRoot),
    Line(line_tactics::Kind),
}

impl Motif {
    pub(crate) fn collection_theme(&self) -> PuzzleTheme {
        match self {
            Self::Capture => PuzzleTheme::HangingPiece,
            Self::Fork(root) => PuzzleTheme::Fork(root.piece),
            Self::Line(kind) => PuzzleTheme::Line(*kind),
        }
    }

    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Capture => "Hanging piece",
            Self::Fork(_) => "Fork",
            Self::Line(kind) => kind.label(),
        }
    }

    fn order(&self) -> u16 {
        match self {
            Self::Capture => 0,
            Self::Line(kind) => 1 + kind.route_preference(),
            Self::Fork(_) => 5,
        }
    }
}

pub(crate) struct Choice {
    pub(crate) motif: Motif,
    pub(crate) payoff: forks::Payoff,
    pub(crate) arrows: Vec<[String; 2]>,
    pub(crate) cp: i64,
}

impl Choice {
    fn rank(&self) -> (bool, usize, i64, &str, &[String], u16) {
        (
            !matches!(self.motif, Motif::Capture),
            self.payoff.forced_plies,
            -self.cp,
            &self.payoff.movements[0],
            &self.payoff.movements,
            self.motif.order(),
        )
    }
}

pub(crate) fn best_material(
    board: &Chess,
    candidates: CandidateView<'_>,
    lines: &[Root],
    played: &str,
    allow_found: bool,
    deadline: Instant,
) -> Result<Option<(Choice, i64, i64)>> {
    select_material(board, candidates, lines, played, allow_found, false, deadline)
}

/// Use the same full score frame and proof rules, but require the witness
/// at the played root. The preferred lesson can be a different material win.
pub(crate) fn played_material(
    board: &Chess,
    candidates: CandidateView<'_>,
    lines: &[Root],
    played: &str,
    deadline: Instant,
) -> Result<Option<Motif>> {
    Ok(select_material(board, candidates, lines, played, true, true, deadline)?
        .map(|(choice, _, _)| choice.motif))
}

fn select_material(
    board: &Chess,
    candidates: CandidateView<'_>,
    lines: &[Root],
    played: &str,
    allow_found: bool,
    played_only: bool,
    deadline: Instant,
) -> Result<Option<(Choice, i64, i64)>> {
    let side = if board.turn() == Color::White {
        Side::White
    } else {
        Side::Black
    };
    let cp = |score: Score| match score {
        Score::Centipawns { .. } => Some(score.order(side).1),
        Score::Mate { .. } => None,
    };
    let Some(best) = lines.first().and_then(|root| cp(root.score)) else {
        return Ok(None);
    };
    let played_score = lines
        .iter()
        .find(|line| line.first_move == played)
        .context("Missing scored game move")?
        .score;
    if !allow_found
        && cp(played_score)
            .is_some_and(|played| best - played <= tactic_qualification::EQUIVALENT_CP)
    {
        return Ok(None);
    }

    let eligible = lines.iter().filter_map(|line| {
        if played_only && line.first_move != played { return None; }
        cp(line.score)
            .filter(|score| best - score <= tactic_qualification::EQUIVALENT_CP)
            .map(|score| (&line.first_move, score))
    });
    let chosen = select_proof(board, candidates, eligible, deadline)?;
    Ok(chosen.map(|choice| (choice, best, played_score.order(side).1)))
}

/// A predecessor verdict already names the unique winning root. No
/// comparison score is needed to rank proofs of that one move.
pub(crate) fn verified_root(
    board: &Chess, candidates: CandidateView<'_>, best: &str, deadline: Instant,
) -> Result<Option<Choice>> {
    select_proof(board, candidates, std::iter::once((&best.to_owned(), 0)), deadline)
}

fn select_proof<'a>(
    board: &Chess, candidates: CandidateView<'_>,
    eligible: impl Iterator<Item = (&'a String, i64)> + Clone, deadline: Instant,
) -> Result<Option<Choice>> {
    let mut chosen: Option<Choice> = None;
    let mut consider = |choice: Choice| {
        if chosen
            .as_ref()
            .is_none_or(|previous| choice.rank() < previous.rank())
        {
            chosen = Some(choice);
        }
    };
    for (movement, cp) in eligible.clone() {
        if candidates.captures.contains(movement) && !allows_short_mate(board, movement, deadline)?
        {
            let capture = chess::parse_move(board, movement)?;
            if chess::clean_piece_capture(board, capture)
                && !board.clone().play(capture)?.is_stalemate()
            {
                consider(Choice {
                    motif: Motif::Capture,
                    arrows: Vec::new(),
                    cp,
                    payoff: forks::Payoff {
                        movements: vec![movement.clone()],
                        forced_plies: 1,
                        endings: Vec::new(),
                        gain: 0,
                        clean: true,
                    },
                });
            }
        }
    }
    if chosen.is_none() {
        let mut material = None::<Choice>;
        let mut consider = |choice: Choice| {
            if material
                .as_ref()
                .is_none_or(|previous| choice.rank() < previous.rank())
            {
                material = Some(choice);
            }
        };
        for (movement, cp) in eligible {
            ensure!(Instant::now() < deadline, ProofUnavailable);
            if allows_short_mate(board, movement, deadline)? {
                continue;
            }
            for line in candidates
                .lines
                .iter()
                .filter(|line| &line.movement == movement)
            {
                if let Some(proof) =
                    line_tactics::prove(board, line, deadline).map_err(|_| ProofUnavailable)?
                {
                    consider(Choice {
                        motif: Motif::Line(line.kind),
                        payoff: proof.payoff,
                        arrows: proof.arrows,
                        cp,
                    });
                }
            }
            for fork in candidates
                .forks
                .iter()
                .filter(|fork| &fork.movement == movement)
            {
                if let Some(payoff) =
                    forks::payoff(board, fork, deadline).map_err(|_| ProofUnavailable)?
                {
                    consider(Choice {
                        motif: Motif::Fork(fork.clone()),
                        payoff,
                        arrows: Vec::new(),
                        cp,
                    });
                }
            }
        }
        chosen = material;
    }
    if let Some(choice) = &mut chosen
        && matches!(choice.motif, Motif::Capture)
    {
        // A capture made safe by the motif is still a one-move win. Attribute
        // it to the motif only when Chess proves that effect at the same root.
        let movement = &choice.payoff.movements[0];
        if let Some((kind, proof)) = capture_line(board, candidates.lines, movement, deadline)? {
            choice.motif = Motif::Line(kind);
            choice.arrows = proof.arrows;
            choice.payoff = proof.payoff;
        }
    }
    Ok(chosen)
}

/// Attribute an already accepted clean capture to a line tactic only when
/// Chess proves a one-ply payoff at this exact root.
pub(crate) fn capture_line(
    board: &Chess,
    lines: &[line_tactics::Root],
    movement: &str,
    deadline: Instant,
) -> Result<Option<(line_tactics::Kind, line_tactics::Proof)>> {
    let mut attributed = None;
    for root in lines.iter().filter(|root| root.movement == movement) {
        if attributed
            .as_ref()
            .is_some_and(|(kind, _): &(line_tactics::Kind, _)| {
                kind.route_preference() <= root.kind.route_preference()
            })
        {
            continue;
        }
        if let Some(proof) =
            line_tactics::prove(board, root, deadline).map_err(|_| ProofUnavailable)?
            && proof.payoff.forced_plies == 1
        {
            attributed = Some((root.kind, proof));
        }
    }
    Ok(attributed)
}
