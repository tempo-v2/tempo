//! Qualification policy for generated tactics.
pub(crate) mod material;
use crate::chess;
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::{Chess, Color, Position};

pub const DEPTH: u8 = crate::tactic_worker_protocol::TACTIC_QUALIFICATION_DEPTH;
pub(crate) const EQUIVALENT_CP: i64 = 30;
const DECISIVE_CAPTURE_CP: i64 = 300;

pub use crate::tactic_evidence::Evidence;
pub(crate) use crate::tactic_evidence::validated_roots;
pub use crate::tactic_worker_protocol::{Root, Score};

impl Score {
    fn equivalent_to(self, other: Self) -> bool {
        match (self, other) {
            (Self::Centipawns { white: a }, Self::Centipawns { white: b }) => {
                (i64::from(a) - i64::from(b)).abs() <= EQUIVALENT_CP
            }
            (Self::Mate { winner: a, .. }, Self::Mate { winner: b, .. }) => a == b,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision<'a> {
    Unique(&'a str),
    EquivalentAlternatives,
    BestOutsideCandidates(&'a str),
}

/// Each proposal must be a legal root. Every legal root competes, whatever its motif.
pub fn qualify<'a>(
    board: &Chess,
    candidates: &[String],
    evidence: &'a Evidence,
) -> Result<Decision<'a>> {
    Ok(unique_decision(
        board,
        candidates,
        qualification_frame(board, candidates, evidence)?,
    ))
}

/// Captures that teach the same material win can share an issued answer set.
pub(crate) fn qualify_capture<'a>(
    board: &Chess,
    candidates: &[String],
    played: &str,
    evidence: &'a Evidence,
) -> Result<(Decision<'a>, Option<Vec<String>>)> {
    qualify_capture_at_depth(board, candidates, played, evidence, DEPTH)
}

pub(crate) fn qualify_capture_at_depth<'a>(
    board: &Chess,
    candidates: &[String],
    played: &str,
    evidence: &'a Evidence,
    depth: u8,
) -> Result<(Decision<'a>, Option<Vec<String>>)> {
    let lines = qualification_frame_at_depth(board, candidates, evidence, depth)?;
    let ordinary = unique_decision(board, candidates, lines);
    let group = same_piece_answers(board, candidates, lines)?.filter(|group| !group.iter().any(|root| root == played));
    Ok((ordinary, group))
}

/// Compare a complete, already validated score frame for one material gain.
pub(crate) fn same_piece_answers(board: &Chess, candidates: &[String], lines: &[Root]) -> Result<Option<Vec<String>>> {
    let best = &lines[0];
    let decisive = |score| match score {
        Score::Centipawns { white } => {
            let mover = if board.turn() == Color::White { 1 } else { -1 };
            mover * i64::from(white) >= DECISIVE_CAPTURE_CP
        }
        Score::Mate { .. } => false,
    };
    if !decisive(best.score) || !candidates.contains(&best.first_move) {
        return Ok(None);
    }

    let target = chess::parse_move(board, &best.first_move)?.to();
    let mut group = Vec::new();
    for root in lines.iter().take_while(|root| decisive(root.score)) {
        let movement = chess::parse_move(board, &root.first_move)?;
        if movement.to() == target && chess::clean_piece_capture(board, movement) {
            group.push(root.first_move.clone());
        }
    }
    let one_lesson = group.len() >= 2
        && group.first() == Some(&best.first_move)
        && lines
            .iter()
            .take_while(|root| best.score.equivalent_to(root.score))
            .all(|root| group.contains(&root.first_move));
    if one_lesson {
        group[1..].sort_unstable();
        return Ok(Some(group));
    }
    Ok(None)
}

fn qualification_frame<'a>(
    board: &Chess,
    candidates: &[String],
    evidence: &'a Evidence,
) -> Result<&'a [Root]> {
    qualification_frame_at_depth(board, candidates, evidence, DEPTH)
}

fn qualification_frame_at_depth<'a>(
    board: &Chess,
    candidates: &[String],
    evidence: &'a Evidence,
    depth: u8,
) -> Result<&'a [Root]> {
    let legal = chess::legal(board);
    let lines = validated_roots(board, &legal, depth, evidence)?;
    ensure!(
        !candidates.is_empty() && candidates.iter().all(|root| legal.contains(root)),
        "Invalid tactic candidate set"
    );
    Ok(lines)
}

fn unique_decision<'a>(board: &Chess, candidates: &[String], lines: &'a [Root]) -> Decision<'a> {
    let best = &lines[0];
    let solver = match board.turn() {
        Color::White => crate::tactic_worker_protocol::Side::White,
        Color::Black => crate::tactic_worker_protocol::Side::Black,
    };
    if matches!(best.score, Score::Mate { winner, .. } if winner != solver) {
        return Decision::BestOutsideCandidates(&best.first_move);
    }
    if lines
        .iter()
        .skip(1)
        .any(|line| best.score.equivalent_to(line.score))
    {
        return Decision::EquivalentAlternatives;
    }
    if !candidates.contains(&best.first_move) {
        return Decision::BestOutsideCandidates(&best.first_move);
    }
    Decision::Unique(&best.first_move)
}

pub(crate) fn leads_by_clear_margin(lines: &[Root], movement: &str) -> bool {
    lines.first().is_some_and(|best| {
        best.first_move == movement
            && lines[1..]
                .iter()
                .all(|other| !best.score.equivalent_to(other.score))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tactic_worker_protocol::Side;

    fn roots(
        fen: &str,
        best: &str,
        alternate: &str,
        best_score: Score,
        other: Score,
        rest: Score,
    ) -> Result<Evidence> {
        let mut legal = chess::legal(&chess::position(fen)?);
        legal.sort_by_key(|root| match root.as_str() {
            root if root == best => 0,
            root if root == alternate => 1,
            _ => 2,
        });
        Ok(Evidence::Evaluated {
            engine: "fixture".into(),
            depth: DEPTH,
            lines: legal
                .into_iter()
                .map(|first_move| {
                    let score = if first_move == best {
                        best_score
                    } else if first_move == alternate {
                        other
                    } else {
                        rest
                    };
                    Root { first_move, score }
                })
                .collect(),
        })
    }

    #[test]
    fn same_piece_capture_floor_is_inclusive_for_either_mover() -> Result<()> {
        for (fen, best, alternate, played, sign) in [
            (
                "r1b1k1nr/p1p2p1p/1p1pp1p1/8/8/2NQ3q/PPPK1P2/4RB2 w kq - 0 28",
                "f1h3",
                "d3h3",
                "d2d1",
                1,
            ),
            (
                "4rb2/pppk1p2/2nq3Q/8/8/1P1PP1P1/P1P2P1P/R1B1K1NR b KQ - 0 28",
                "f8h6",
                "d6h6",
                "d7d8",
                -1,
            ),
        ] {
            let cp = |score| Score::Centipawns {
                white: sign * score,
            };
            let board = chess::position(fen)?;
            let candidates = vec![best.to_owned(), alternate.to_owned()];
            let at_floor = roots(fen, best, alternate, cp(650), cp(300), cp(0))?;
            assert_eq!(
                qualify_capture(&board, &candidates, played, &at_floor)?.1,
                Some(candidates.clone())
            );
            let below_floor = roots(fen, best, alternate, cp(650), cp(299), cp(0))?;
            assert_eq!(
                qualify_capture(&board, &candidates, played, &below_floor)?.1,
                None
            );
            assert_eq!(
                qualify_capture(&board, &candidates, alternate, &at_floor)?.1,
                None
            );
            let competing = roots(fen, best, alternate, cp(650), cp(640), cp(620))?;
            assert_eq!(
                qualify_capture(&board, &candidates, played, &competing)?.1,
                None
            );
        }
        Ok(())
    }

    #[test]
    fn equal_or_larger_countercapture_disqualifies_an_alternate() -> Result<()> {
        let fen = "4r1k1/5q2/8/4N3/8/8/8/4QRK1 w - - 0 1";
        let board = chess::position(fen)?;
        let candidates = vec!["f1f7".into(), "e5f7".into()];
        let cp = |white| Score::Centipawns { white };
        let evidence = roots(fen, "f1f7", "e5f7", cp(650), cp(400), cp(0))?;
        assert!(chess::clean_piece_capture(
            &board,
            chess::parse_move(&board, "f1f7")?
        ));
        assert!(!chess::clean_piece_capture(
            &board,
            chess::parse_move(&board, "e5f7")?
        ));
        assert_eq!(
            qualify_capture(&board, &candidates, "e1e2", &evidence)?,
            (Decision::Unique("f1f7"), None)
        );
        Ok(())
    }

    #[test]
    fn compares_every_root_at_the_inclusive_boundary_for_either_color() -> Result<()> {
        for (color, best, quiet, sign) in [("w", "e2e4", "c2c3", 1), ("b", "e7e5", "c7c6", -1)] {
            let fen = format!("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR {color} KQkq - 0 1");
            for gap in [29, 30, 31] {
                let evidence = roots(
                    &fen,
                    best,
                    quiet,
                    Score::Centipawns { white: sign * gap },
                    Score::Centipawns { white: 0 },
                    Score::Centipawns { white: -100 * sign },
                )?;
                assert_eq!(
                    qualify(&chess::position(&fen)?, &[best.into()], &evidence)?,
                    if gap <= 30 {
                        Decision::EquivalentAlternatives
                    } else {
                        Decision::Unique(best)
                    }
                );
                if gap == 31 {
                    assert_eq!(
                        qualify(&chess::position(&fen)?, &[quiet.into()], &evidence)?,
                        Decision::BestOutsideCandidates(best)
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn slower_forced_mate_is_an_equivalent_solution() -> Result<()> {
        let fen = "6k1/5ppp/8/8/8/8/8/R3R1K1 w - - 0 1";
        let best = "e1e8";
        let alternate = "a1a8";
        let mate = |moves| Score::Mate {
            winner: Side::White,
            moves,
        };
        let evidence = roots(
            fen,
            best,
            alternate,
            mate(1),
            mate(3),
            Score::Centipawns { white: 1200 },
        )?;
        assert_eq!(
            qualify(&chess::position(fen)?, &[best.into()], &evidence)?,
            Decision::EquivalentAlternatives
        );
        let mut evidence = roots(
            fen,
            best,
            alternate,
            mate(1),
            Score::Centipawns { white: 1200 },
            Score::Centipawns { white: 900 },
        )?;
        assert_eq!(
            qualify(&chess::position(fen)?, &[best.into()], &evidence)?,
            Decision::Unique(best)
        );
        let Evidence::Evaluated { lines, .. } = &mut evidence else {
            unreachable!()
        };
        lines.pop();
        assert!(qualify(&chess::position(fen)?, &[best.into()], &evidence).is_err());
        Ok(())
    }
}
