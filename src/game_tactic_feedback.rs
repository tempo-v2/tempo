//! Immutable feedback published with a qualified game tactic.
use crate::tactic_qualification::{Evidence, Root, Score};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
pub(crate) struct View {
    depth: u8,
    best: String,
    best_score: Score,
    game: Root,
    tried: Option<Root>,
    best_glyphs: Vec<crate::move_glyphs::Glyph>,
    game_glyphs: Vec<crate::move_glyphs::Glyph>,
    tried_glyphs: Vec<crate::move_glyphs::Glyph>,
    submitted_is_game: bool,
}

// Retain the first accepted comparison at a capture address across rescans.
// A new full-line publication has a distinct version and may not overwrite it.
pub(crate) fn publish_capture(
    db: &Connection, card: &str, fen: &str, best: &str, version: &str,
    played: &str, evidence: &Evidence,
) -> Result<()> {
    insert(db, card, fen, best, version, played, evidence, true)
}

pub(crate) fn publish(
    db: &Connection, card: &str, fen: &str, best: &str, version: &str,
    played: &str, evidence: &Evidence,
) -> Result<()> {
    insert(db, card, fen, best, version, played, evidence, false)
}

fn insert(
    db: &Connection,
    card: &str,
    fen: &str,
    best: &str,
    version: &str,
    played: &str,
    evidence: &Evidence,
    keep_first: bool,
) -> Result<()> {
    let Evidence::Evaluated { depth, lines, .. } = evidence else {
        anyhow::bail!("Missing evaluated tactic scores");
    };
    ensure!(lines.first().is_some_and(|root| root.first_move == best));
    let scores = serde_json::to_string(lines)?;
    // The schema-62 column is required. Archived markup remains untouched.
    let sql = if keep_first {
        "INSERT INTO game_tactic_feedback (card,fen,best,version,played,depth,scores,targets)
         VALUES (?1,?2,?3,?4,?5,?6,?7,'[]')
         ON CONFLICT(card,fen,best,version) DO NOTHING"
    } else {
        "INSERT INTO game_tactic_feedback (card,fen,best,version,played,depth,scores,targets)
         VALUES (?1,?2,?3,?4,?5,?6,?7,'[]')"
    };
    db.execute(sql, params![card, fen, best, version, played, depth, scores])?;
    Ok(())
}

/// Preserve the predecessor capture comparison at the new immutable exercise address.
pub(crate) fn bind_saved_capture_feedback(
    tx: &rusqlite::Transaction<'_>, card: &str, exercise: &crate::full_line::PublishedExercise,
) -> Result<()> {
    let answers = exercise.branches().iter().map(|branch| branch.moves[0].clone()).collect::<Vec<_>>();
    let predecessor = crate::card_revision::capture_feedback_version(&answers)?;
    tx.execute(
        "INSERT INTO game_tactic_feedback(card,fen,best,version,played,depth,scores,targets)
         SELECT card,fen,best,?5,played,depth,scores,'[]' FROM game_tactic_feedback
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
            "SELECT played,depth,scores FROM game_tactic_feedback
         WHERE card=?1 AND fen=?2 AND best=?3 AND version=?4",
            params![card, fen, best, version],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u8>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((played, depth, scores)) = saved else {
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
    fn archived_markup_cannot_gate_comparisons() -> Result<()> {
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
        publish(&db, "card", fen, root, "version", played, &evidence)?;
        let feedback = |attempted| -> Result<_> {
            Ok(serde_json::to_value(read(
                &db, "card", fen, root, "version", attempted,
            )?)?)
        };
        let missed = feedback(Some(played))?;
        assert_eq!(missed["game"]["first_move"], json!(played));
        assert!(missed.get("arrows").is_none() && missed.get("targets").is_none());
        db.execute("UPDATE game_tactic_feedback SET arrows='x',targets='x'", [])?;
        assert_eq!(feedback(Some(played))?, missed);
        assert_eq!(feedback(None)?["best"], root);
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
