//! Typed engine evidence and validation shared by independent consumers.
use crate::tactic_worker_protocol::{Root, Score, Side};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::{Chess, Color, Position};
use serde::{Deserialize, Serialize};
use std::{cmp::Ordering, collections::HashSet};

// Scores on the private engine interface are relative to White. Consumers
// compare them from the side to move, keeping mate distance separate from CP.
impl Score {
    pub(crate) fn order(self, side: Side) -> (i8, i64) {
        match self {
            Self::Centipawns { white } => (
                0,
                i64::from(white) * if side == Side::White { 1 } else { -1 },
            ),
            Self::Mate { winner, moves } if winner == side => (1, -i64::from(moves)),
            Self::Mate { moves, .. } => (-1, i64::from(moves)),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Evidence {
    Evaluated {
        engine: String,
        depth: u8,
        lines: Vec<Root>,
    },
    Terminal,
}

/// Validate an exact common-depth frame, including coverage and mover-relative order.
pub(crate) fn validated_roots<'a>(
    board: &Chess,
    expected: &[String],
    expected_depth: u8,
    evidence: &'a Evidence,
) -> Result<&'a [Root]> {
    let legal: HashSet<_> = expected.iter().map(String::as_str).collect();
    let Evidence::Evaluated {
        engine,
        depth,
        lines,
    } = evidence
    else {
        anyhow::bail!("No complete tactic evaluation")
    };
    ensure!(
        *depth == expected_depth && !engine.is_empty() && engine.len() <= 128,
        "Unexpected tactic evaluation identity"
    );
    ensure!(
        lines
            .iter()
            .all(|root| !matches!(root.score, Score::Mate { moves: 0, .. })),
        "Invalid mate score"
    );
    let scored = lines
        .iter()
        .map(|line| line.first_move.as_str())
        .collect::<HashSet<_>>();
    ensure!(
        scored.len() == lines.len()
            && scored.len() == legal.len()
            && scored.iter().all(|root| legal.contains(*root)),
        "Incomplete tactic root coverage"
    );
    let side = match board.turn() {
        Color::White => Side::White,
        Color::Black => Side::Black,
    };
    ensure!(!lines.is_empty(), "No legal tactic roots");
    ensure!(
        lines.windows(2).all(
            |pair| pair[0].score.order(side).cmp(&pair[1].score.order(side)) != Ordering::Less
        ),
        "Tactic roots are out of order"
    );
    Ok(lines)
}
