//! Shared engine scale, in points from the mover's perspective. Not calibrated odds.
use crate::tactic_worker_protocol::{Score, Side};
use pgn_reader::shakmaty::Color;

pub(crate) fn chances(cp: i64) -> f64 {
    100.0 / (1.0 + (-0.00368208 * cp.clamp(-1000, 1000) as f64).exp())
}

pub(crate) fn point_of_view(color: Color, white: i32) -> i64 {
    i64::from(white) * if color == Color::White { 1 } else { -1 }
}

pub(crate) fn mate_for(color: Color, winner: Side) -> bool {
    matches!(
        (color, winner),
        (Color::White, Side::White) | (Color::Black, Side::Black)
    )
}

pub(crate) fn winning_chances(color: Color, score: Score) -> f64 {
    match score {
        Score::Centipawns { white } => chances(point_of_view(color, white)),
        Score::Mate { winner, .. } => {
            if mate_for(color, winner) {
                100.0
            } else {
                0.0
            }
        }
    }
}

pub(crate) fn equivalent(best: Score, other: Score) -> bool {
    match (best, other) {
        (Score::Centipawns { white: a }, Score::Centipawns { white: b }) => a.abs_diff(b) <= 30,
        (Score::Mate { winner: a, .. }, Score::Mate { winner: b, .. }) => a == b,
        _ => false,
    }
}

pub(crate) fn sound(color: Color, best: Score, score: Score) -> bool {
    winning_chances(color, score) >= 50.0 && equivalent(best, score)
}
