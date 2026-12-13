//! Immutable feedback published with a qualified game tactic.
use crate::tactic_qualification::{Evidence, Root, Score};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::{Position, Square};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
pub(crate) struct View {
    depth: u8,
    best: String,
    targets: Vec<String>,
    arrows: Vec<[String; 2]>,
    best_score: Score,
    game: Root,
    tried: Option<Root>,
    best_glyphs: Vec<crate::move_glyphs::Glyph>,
    game_glyphs: Vec<crate::move_glyphs::Glyph>,
    tried_glyphs: Vec<crate::move_glyphs::Glyph>,
    submitted_is_game: bool,
}

enum Markup<'a> {
    Capture,
    Targets(&'a [String]),
    Arrows(&'a [[String; 2]]),
}

pub(crate) fn publish_capture(
    db: &Connection,
    card: &str,
    fen: &str,
    best: &str,
    version: &str,
    played: &str,
    evidence: &Evidence,
) -> Result<()> {
    insert(db, card, fen, best, version, played, evidence, Markup::Capture)
}

pub(crate) fn publish(
    db: &Connection,
    card: &str,
    fen: &str,
    best: &str,
    version: &str,
    played: &str,
    evidence: &Evidence,
    targets: &[String],
) -> Result<()> {
    insert(
        db, card, fen, best, version, played, evidence, Markup::Targets(targets),
    )
}

pub(crate) fn publish_with_arrows(
    db: &Connection,
    card: &str,
    fen: &str,
    best: &str,
    version: &str,
    played: &str,
    evidence: &Evidence,
    arrows: &[[String; 2]],
) -> Result<()> {
    ensure!(arrows.len() <= 2, "Too many tactic arrows");
    if !arrows.is_empty() {
        let mut position = crate::chess::position(fen)?;
        let color = position.turn();
        let root = crate::chess::parse_move(&position, best)?;
        position.play_unchecked(root);
        let board = position.board();
        for (i, arrow @ [from, to]) in arrows.iter().enumerate() {
            let from = Square::from_ascii(from.as_bytes())?;
            let to = Square::from_ascii(to.as_bytes())?;
            ensure!(
                !arrows[..i].contains(arrow)
                    && board.color_at(to) == Some(!color)
                    && board.attacks_to(to, color, board.occupied()).contains(from),
                "Invalid tactic arrow"
            );
        }
    }
    insert(
        db,
        card,
        fen,
        best,
        version,
        played,
        evidence,
        Markup::Arrows(arrows),
    )
}

fn insert(
    db: &Connection,
    card: &str,
    fen: &str,
    best: &str,
    version: &str,
    played: &str,
    evidence: &Evidence,
    markup: Markup<'_>,
) -> Result<()> {
    let Evidence::Evaluated { depth, lines, .. } = evidence else {
        anyhow::bail!("Missing evaluated tactic scores");
    };
    ensure!(lines.first().is_some_and(|root| root.first_move == best));
    let scores = serde_json::to_string(lines)?;
    match markup {
        Markup::Capture => {
            // A rescan can requalify an already issued capture with deeper scores.
            // Its issued answer address still identifies the first accepted feedback.
            db.execute(
                "INSERT INTO game_tactic_feedback (card,fen,best,version,played,depth,scores,targets)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,'[]')
                 ON CONFLICT(card,fen,best,version) DO NOTHING",
                params![card, fen, best, version, played, depth, scores],
            )?;
        }
        Markup::Arrows(arrows) => {
            db.execute(
                "INSERT INTO game_tactic_feedback (card,fen,best,version,played,depth,scores,targets,arrows)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,'[]',?8)",
                params![card, fen, best, version, played, depth, scores, serde_json::to_string(arrows)?],
            )?;
        }
        Markup::Targets(targets) => {
            // Schema 62 publication also uses this encoding during stopped migration.
            db.execute(
                "INSERT INTO game_tactic_feedback (card,fen,best,version,played,depth,scores,targets)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![card, fen, best, version, played, depth, scores, serde_json::to_string(targets)?],
            )?;
        }
    }
    Ok(())
}

/// Preserve the predecessor capture comparison at the new immutable exercise address.
pub(crate) fn bind_saved_capture_feedback(
    tx: &rusqlite::Transaction<'_>, card: &str, exercise: &crate::full_line::PublishedExercise,
) -> Result<()> {
    let answers = exercise.branches().iter().map(|branch| branch.moves[0].clone()).collect::<Vec<_>>();
    let predecessor = crate::card_revision::capture_feedback_version(&answers)?;
    tx.execute(
        "INSERT INTO game_tactic_feedback(card,fen,best,version,played,depth,scores,targets,arrows)
         SELECT card,fen,best,?5,played,depth,scores,targets,arrows FROM game_tactic_feedback
         WHERE card=?1 AND fen=?2 AND best=?3 AND version=?4
         ON CONFLICT(card,fen,best,version) DO NOTHING",
        params![card, exercise.route().fen, exercise.route().moves[0], predecessor, exercise.version()],
    )?;
    Ok(())
}

pub(crate) fn read(
    db: &Connection,
    card: &str,
    fen: &str,
    best: &str,
    version: &str,
    attempted: Option<&str>,
) -> Result<Option<View>> {
    let saved = db
        .query_row(
            "SELECT played,depth,scores,targets,arrows FROM game_tactic_feedback
         WHERE card=?1 AND fen=?2 AND best=?3 AND version=?4",
            params![card, fen, best, version],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u8>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((played, depth, scores, targets, arrows)) = saved else {
        return Ok(None);
    };
    let lines: Vec<Root> = serde_json::from_str(&scores)?;
    let mut lines = lines.into_iter();
    let best = lines
        .next()
        .filter(|root| root.first_move == best)
        .ok_or_else(|| anyhow::anyhow!("Missing best tactic score"))?;
    let mut game = (played == best.first_move).then(|| best.clone());
    let mut tried = None;
    for root in lines {
        if root.first_move == played {
            game = Some(root);
        } else if Some(root.first_move.as_str()) == attempted {
            tried = Some(root);
        }
    }
    let game = game.ok_or_else(|| anyhow::anyhow!("Missing played tactic score"))?;
    let position = crate::chess::position(fen)?;
    let color = position.turn();
    let (targets, arrows) = if attempted.is_some() {
        let targets: Vec<String> = serde_json::from_str(&targets)?;
        let arrows: Vec<[String; 2]> = if let Some(arrows) = arrows {
            serde_json::from_str(&arrows)?
        } else if targets.is_empty() {
            Vec::new()
        } else {
            let root = crate::chess::parse_move(&position, &best.first_move)?;
            let origin = root.to().to_string();
            targets
                .iter()
                .map(|target| [origin.clone(), target.clone()])
                .collect()
        };
        ensure!(
            arrows.len() <= 2
                && (arrows.len() < 2 || arrows[0] != arrows[1])
                && arrows
                    .iter()
                    .flatten()
                    .all(|square| Square::from_ascii(square.as_bytes()).is_ok()),
            "Invalid saved tactic arrows"
        );
        (targets, arrows)
    } else {
        (Vec::new(), Vec::new())
    };
    let glyphs = |score| crate::move_glyphs::comparison_glyphs(color, best.score, score);
    let game_glyphs = glyphs(game.score);
    let tried_glyphs = tried
        .as_ref()
        .map_or_else(Vec::new, |line| glyphs(line.score));
    Ok(Some(View {
        best_glyphs: glyphs(best.score),
        game_glyphs,
        tried_glyphs,
        submitted_is_game: attempted == Some(played.as_str()),
        depth,
        best: best.first_move,
        targets,
        arrows,
        best_score: best.score,
        game,
        tried,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn saves_only_attacks_from_the_specified_origin() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(include_str!("game_tactic_feedback.sql"))?;
        db.execute_batch(include_str!("game_tactic_feedback_arrows.sql"))?;
        let fen = "k7/8/8/3p4/8/8/N7/R6K w - - 0 1";
        let root = "a2c3";
        let played = "h1g1";
        let evidence = Evidence::Evaluated {
            depth: 10,
            engine: "test".into(),
            lines: vec![
                Root {
                    first_move: root.into(),
                    score: Score::Centipawns { white: 300 },
                },
                Root {
                    first_move: played.into(),
                    score: Score::Centipawns { white: 0 },
                },
            ],
        };
        let save = |arrows: &[[String; 2]]| {
            publish_with_arrows(&db, "card", fen, root, "version", played, &evidence, arrows)
        };
        assert!(save(&[["c3".into(), "a8".into()]]).is_err());
        assert_eq!(db.total_changes(), 0);
        let arrows = [["a1".into(), "a8".into()], ["c3".into(), "d5".into()]];
        assert_eq!(serde_json::to_vec(&arrows)?.len(), 25);
        save(&arrows)?;
        let feedback = |attempted| -> Result<_> {
            Ok(serde_json::to_value(read(
                &db, "card", fen, root, "version", attempted,
            )?)?)
        };
        let missed = feedback(Some(played))?;
        assert_eq!(missed["arrows"], json!(arrows));
        assert_eq!(missed["targets"], json!([]));
        assert_eq!(feedback(None)?["arrows"], json!([]));
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Demonstration {
    pub(crate) moves: Vec<String>,
    pub(crate) gain: i16,
}

pub(crate) fn read_demonstration(
    db: &Connection, puzzle: &str, version: &str, root: &str,
) -> Result<Option<Demonstration>> {
    let saved: Option<String> = db.query_row(
        "SELECT demonstration FROM game_tactic_demonstrations WHERE puzzle=?1 AND version=?2 AND root=?3",
        params![puzzle, version, root], |row| row.get(0),
    ).optional()?;
    Ok(saved.as_deref().map(serde_json::from_str).transpose()?)
}

pub(crate) fn publish_demonstrations(
    tx: &rusqlite::Transaction<'_>,
    exercise: &crate::full_line::PublishedExercise,
    demonstrations: &[Demonstration],
) -> Result<()> {
    ensure!(demonstrations.len() == exercise.branches().len(), "Missing branch demonstration");
    for (branch, proof) in exercise.branches().iter().zip(demonstrations) {
        ensure!(
            proof.gain >= 1 && proof.moves.starts_with(&branch.moves)
                && proof.moves.len() <= crate::chess::exchanges::MAX_PLIES,
            "Invalid exchange demonstration"
        );
        crate::chess::board_at(&crate::chess::Route {
            fen: exercise.route().fen.clone(), moves: proof.moves.clone(),
        }, proof.moves.len())?;
        tx.execute(
            "INSERT INTO game_tactic_demonstrations VALUES(?1,?2,?3,?4)
             ON CONFLICT DO NOTHING",
            params![exercise.key(), exercise.version(), branch.moves[0], serde_json::to_string(proof)?],
        )?;
    }
    Ok(())
}
