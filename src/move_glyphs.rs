//! Optional display judgments. Nothing in issuance or assessment reads these values.
use crate::{
    chess,
    tactic_evidence::{Evidence, validated_roots},
    tactic_worker_protocol::{Score, Side},
};
use anyhow::Result;
use pgn_reader::shakmaty::{Chess, Color, Position};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(crate) const DEPTH: u8 = 10;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Glyph {
    Blunder,
    Sacrifice,
    OnlyMove,
    WhiteSlight,
    BlackSlight,
    WhiteBetter,
    BlackBetter,
    WhiteWinning,
    BlackWinning,
}

#[derive(Default, Serialize)]
pub(crate) struct View {
    #[serde(rename = "move")]
    movement: Vec<Glyph>,
    played: Vec<Glyph>,
}

fn point_of_view(color: Color, white: i32) -> i64 {
    i64::from(white) * if color == Color::White { 1 } else { -1 }
}

fn mate_for(color: Color, winner: Side) -> bool {
    matches!(
        (color, winner),
        (Color::White, Side::White) | (Color::Black, Side::Black)
    )
}

fn winning_chances(color: Color, score: Score) -> f64 {
    match score {
        Score::Centipawns { white } => {
            let cp = point_of_view(color, white).clamp(-1000, 1000) as f64;
            100.0 / (1.0 + (-0.00368208 * cp).exp())
        }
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

fn winning(color: Color, score: Score) -> bool {
    match score {
        Score::Centipawns { white } => point_of_view(color, white) >= 300,
        Score::Mate { winner, .. } => mate_for(color, winner),
    }
}

fn evaluation(score: Score) -> Option<Glyph> {
    use Glyph::*;
    Some(match score {
        Score::Centipawns { white: 300.. }
        | Score::Mate {
            winner: Side::White,
            ..
        } => WhiteWinning,
        Score::Centipawns { white: ..=-300 }
        | Score::Mate {
            winner: Side::Black,
            ..
        } => BlackWinning,
        Score::Centipawns { white: 150..=299 } => WhiteBetter,
        Score::Centipawns { white: -299..=-150 } => BlackBetter,
        Score::Centipawns { white: 50..=149 } => WhiteSlight,
        Score::Centipawns { white: -149..=-50 } => BlackSlight,
        _ => return None,
    })
}

pub(crate) fn comparison_glyphs(color: Color, best: Score, score: Score) -> Vec<Glyph> {
    let mut glyphs = Vec::new();
    if winning_chances(color, best) - winning_chances(color, score) >= 30.0 {
        glyphs.push(Glyph::Blunder);
    }
    glyphs.extend(evaluation(score));
    glyphs
}

pub(crate) fn classify(board: &Chess, evidence: &Evidence) -> Result<BTreeMap<String, Vec<Glyph>>> {
    let legal = chess::legal(board);
    let lines = validated_roots(board, &legal, DEPTH, evidence)?;
    let color = board.turn();
    let best = lines[0].score;
    let best_chances = winning_chances(color, best);
    let unique = legal.len() == 1
        || best_chances >= 50.0
            && lines[1..].iter().all(|line| {
                best_chances - winning_chances(color, line.score) >= 20.0
                    && !equivalent(best, line.score)
                    && !winning(color, line.score)
            });
    Ok(lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let glyphs = comparison_glyphs(color, best, line.score);
            let mut glyphs = glyphs;
            if index == 0 && unique {
                glyphs.insert(0, Glyph::OnlyMove);
            }
            (line.first_move.clone(), glyphs)
        })
        .collect())
}

pub(crate) fn read(db: &Connection, disclosed: chess::MoveContext) -> Result<View> {
    let board = chess::position(&disclosed.fen)?;
    let mut glyphs = db
        .query_row(
            "SELECT glyphs FROM move_glyph_evidence WHERE fen=?1 AND rules=1",
            [chess::fen(&board)],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|encoded| serde_json::from_str::<BTreeMap<String, Vec<Glyph>>>(&encoded))
        .transpose()?
        .unwrap_or_default();
    let mut movement = glyphs.remove(&disclosed.movement).unwrap_or_default();
    if board.legal_moves().len() == 1 && !movement.contains(&Glyph::OnlyMove) {
        movement.insert(0, Glyph::OnlyMove);
    }
    if db
        .query_row(
            "SELECT sacrifice.proved FROM move_glyph_sacrifice sacrifice
             JOIN move_glyph_evidence root USING (fen,rules,engine)
             WHERE sacrifice.fen=?1 AND sacrifice.rules=1 AND sacrifice.movement=?2",
            (chess::fen(&board), &disclosed.movement),
            |row| row.get::<_, bool>(0),
        )
        .optional()?
        == Some(true)
    {
        movement.insert(0, Glyph::Sacrifice);
    }
    let played = disclosed
        .played
        .filter(|played| *played != disclosed.movement)
        .and_then(|played| glyphs.remove(&played))
        .unwrap_or_default();
    Ok(View { movement, played })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tactic_worker_protocol::Root;

    #[test]
    fn severe_loss_and_evaluation_are_from_the_movers_perspective() {
        let cp = |white| Score::Centipawns { white };
        assert_eq!(
            comparison_glyphs(Color::Black, cp(-400), cp(160)),
            [Glyph::Blunder, Glyph::WhiteBetter]
        );
        assert_eq!(
            comparison_glyphs(Color::White, cp(450), cp(300)),
            [Glyph::WhiteWinning]
        );
        let mate = |moves| Score::Mate {
            winner: Side::White,
            moves,
        };
        assert_eq!(
            comparison_glyphs(Color::White, mate(1), mate(3)),
            [Glyph::WhiteWinning]
        );
    }

    #[test]
    fn only_move_requires_complete_coverage_and_no_sound_alternative() -> Result<()> {
        let board = chess::position("")?;
        let legal = chess::legal(&board);
        let frame = |runner_up| Evidence::Evaluated {
            engine: "fixture".into(),
            depth: DEPTH,
            lines: legal
                .iter()
                .enumerate()
                .map(|(index, movement)| Root {
                    first_move: movement.clone(),
                    score: Score::Centipawns {
                        white: match index {
                            0 => 460,
                            1 => runner_up,
                            _ => 0,
                        },
                    },
                })
                .collect(),
        };
        assert!(classify(&board, &frame(0))?[&legal[0]].contains(&Glyph::OnlyMove));
        assert!(!classify(&board, &frame(320))?[&legal[0]].contains(&Glyph::OnlyMove));
        let mut incomplete = frame(0);
        if let Evidence::Evaluated { lines, .. } = &mut incomplete {
            lines.pop();
        }
        assert!(classify(&board, &incomplete).is_err());
        Ok(())
    }
}
