//! Organize verified facts. Only the presentation client chooses words and colors.
use crate::chess::evidence::{Contrast, Evidence, Frame, Pattern};
use serde::Serialize;

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Principle {
    CountEscapes,
    TestDefender,
    LookThroughTarget,
    FindDoubleAttack,
    UncoverLine,
    CountTrades,
}

#[derive(Serialize)]
pub(crate) struct Lesson {
    pattern: Pattern,
    recognition: Principle,
    moves: Vec<String>,
    frames: Vec<Frame>,
    contrast: Option<Contrast>,
}

pub(crate) fn compose(evidence: Evidence) -> Lesson {
    let Evidence {
        pattern,
        contrast,
        frames,
        moves,
    } = evidence;
    let recognition = match pattern {
        Pattern::Check | Pattern::Mate { .. } => Principle::CountEscapes,
        Pattern::HangingPiece { .. } | Pattern::Pin { .. } => Principle::TestDefender,
        Pattern::Skewer { .. } => Principle::LookThroughTarget,
        Pattern::Fork { .. } => Principle::FindDoubleAttack,
        Pattern::DiscoveredCheck { .. } | Pattern::DiscoveredAttack { .. } => {
            Principle::UncoverLine
        }
        Pattern::Continuation | Pattern::WinningExchange { .. } => Principle::CountTrades,
    };
    Lesson {
        pattern,
        recognition,
        moves,
        frames,
        contrast,
    }
}
