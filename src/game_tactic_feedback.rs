//! Immutable feedback published with a qualified game tactic.
use crate::tactic_qualification::{Evidence, Root, Score};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

#[derive(Serialize)]
pub(crate) struct View {
    depth: u8,
    best: String,
    targets: Vec<String>,
    best_score: Score,
    game: Root,
    tried: Option<Root>,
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
    let Evidence::Evaluated { depth, lines, .. } = evidence else {
        anyhow::bail!("Missing evaluated tactic scores");
    };
    ensure!(lines.first().is_some_and(|root| root.first_move == best) && played != best);
    db.execute(
        "INSERT INTO game_tactic_feedback VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            card,
            fen,
            best,
            version,
            played,
            depth,
            serde_json::to_string(lines)?,
            serde_json::to_string(targets)?
        ],
    )?;
    Ok(())
}

pub(crate) fn read(
    db: &Connection,
    card: &str,
    fen: &str,
    best: &str,
    version: &str,
    attempted: &str,
) -> Result<Option<View>> {
    let saved = db
        .query_row(
            "SELECT played,depth,scores,targets FROM game_tactic_feedback
         WHERE card=?1 AND fen=?2 AND best=?3 AND version=?4",
            params![card, fen, best, version],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u8>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((played, depth, scores, targets)) = saved else {
        return Ok(None);
    };
    let lines: Vec<Root> = serde_json::from_str(&scores)?;
    let mut lines = lines.into_iter();
    let best = lines
        .next()
        .filter(|root| root.first_move == best)
        .ok_or_else(|| anyhow::anyhow!("Missing best tactic score"))?;
    let mut game = None;
    let mut tried = None;
    for root in lines {
        if root.first_move == played {
            game = Some(root);
        } else if root.first_move == attempted {
            tried = Some(root);
        }
    }
    let game = game.ok_or_else(|| anyhow::anyhow!("Missing played tactic score"))?;
    ensure!(
        played == attempted || tried.is_some(),
        "Missing tried tactic score"
    );
    Ok(Some(View {
        depth,
        best: best.first_move,
        targets: serde_json::from_str(&targets)?,
        best_score: best.score,
        game,
        tried,
    }))
}
