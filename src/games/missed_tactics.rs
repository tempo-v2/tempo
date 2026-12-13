//! Games projection of accepted tactic findings. Browsing never advances analysis.
use anyhow::{Result, ensure};
use rusqlite::{Connection, Transaction, params};
use serde::{Deserialize, Serialize};

const PAGE_SIZE: usize = 25;

pub(crate) struct Finding<'a> {
    pub game: &'a str,
    pub ply: usize,
    pub played: &'a str,
    pub motif: &'static str,
    pub continuation: &'a [String],
}

pub(crate) struct MaterialScores {
    pub revision: i64,
    pub played: Option<i64>,
    pub chosen: i64,
    pub best: i64,
}

pub(crate) fn publish(
    tx: &Transaction<'_>,
    finding: Finding<'_>,
    scores: Option<MaterialScores>,
) -> Result<usize> {
    let Finding {
        game,
        ply,
        played,
        motif,
        continuation,
    } = finding;
    let root = continuation
        .first()
        .ok_or_else(|| anyhow::anyhow!("Missing suggested tactic move"))?;
    ensure!(
        played != root && continuation.len() <= 5,
        "Invalid missed tactic"
    );
    let mate = scores.is_none();
    let revision = scores.as_ref().map_or(1, |scores| scores.revision);
    Ok(tx.execute(
        "INSERT INTO missed_game_tactics
         (game_id,ply,revision,mate,played,movement,motif,continuation,played_cp,chosen_cp,best_cp)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
         ON CONFLICT(game_id,ply) DO UPDATE SET revision=excluded.revision,mate=excluded.mate,
            played=excluded.played,movement=excluded.movement,motif=excluded.motif,
            continuation=excluded.continuation,played_cp=excluded.played_cp,
            chosen_cp=excluded.chosen_cp,best_cp=excluded.best_cp
         WHERE excluded.mate>mate OR (excluded.mate=mate AND excluded.revision>revision)",
        params![
            game,
            ply,
            revision,
            mate,
            played,
            root,
            motif,
            serde_json::to_string(continuation)?,
            scores.as_ref().and_then(|s| s.played),
            scores.as_ref().map(|s| s.chosen),
            scores.as_ref().map(|s| s.best)
        ],
    )?)
}

pub(crate) fn withdraw(tx: &Transaction<'_>, game: &str, ply: usize, revision: i64) -> Result<()> {
    tx.execute(
        "DELETE FROM missed_game_tactics WHERE game_id=?1 AND ply=?2 AND revision<=?3 AND mate=0",
        params![game, ply, revision],
    )?;
    Ok(())
}

pub(crate) fn withdraw_material_review(
    tx: &Transaction<'_>, game: &str, ply: usize,
) -> Result<()> {
    super::reconcile_material_review(tx, game, ply, None, None)?;
    withdraw_for_mate(tx, game, ply)
}

pub(crate) fn withdraw_for_mate(tx: &Transaction<'_>, game: &str, ply: usize) -> Result<()> {
    tx.execute(
        "DELETE FROM missed_game_tactics WHERE game_id=?1 AND ply=?2 AND mate=0",
        params![game, ply],
    )?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    dataset: String,
    after_game: Option<String>,
    after_ply: Option<usize>,
}

#[derive(Serialize)]
pub(crate) struct Page {
    dataset: String,
    rows: Vec<Row>,
    more: bool,
}

#[derive(Serialize)]
struct Row {
    id: String,
    white: String,
    black: String,
    ply: usize,
    played: String,
    movement: String,
    motif: String,
    continuation: Vec<String>,
    played_cp: Option<i64>,
    chosen_cp: Option<i64>,
    best_cp: Option<i64>,
}

pub(crate) fn browse(db: &mut Connection, query: Query) -> Result<Page> {
    let snapshot = db.transaction()?;
    let dataset = crate::db::dataset(&snapshot)?;
    ensure!(dataset == query.dataset, super::DatasetChanged);
    ensure!(
        query.after_game.is_some() == query.after_ply.is_some(),
        "Incomplete tactic cursor"
    );
    let after = query.after_game.unwrap_or_default();
    let ply = query.after_ply.unwrap_or(0);
    ensure!(
        after.len() <= 128 && ply < crate::chess::MAX_PLIES,
        "Invalid tactic cursor"
    );
    let mut stmt = snapshot.prepare(
        "SELECT f.game_id,substr(g.white,1,128),substr(g.black,1,128),f.ply,f.played,
                f.movement,f.motif,f.continuation,f.played_cp,f.chosen_cp,f.best_cp
         FROM missed_game_tactics f CROSS JOIN games g ON g.id=f.game_id
         WHERE (f.game_id,f.ply)>(?1,?2) ORDER BY f.game_id,f.ply LIMIT ?3",
    )?;
    let raw = stmt
        .query_map(params![after, ply, PAGE_SIZE + 1], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get::<_, String>(7)?,
                r.get(8)?,
                r.get(9)?,
                r.get(10)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = raw.len() > PAGE_SIZE;
    let rows = raw
        .into_iter()
        .take(PAGE_SIZE)
        .map(
            |(
                id,
                white,
                black,
                ply,
                played,
                movement,
                motif,
                continuation,
                played_cp,
                chosen_cp,
                best_cp,
            )| {
                Ok(Row {
                    id,
                    white,
                    black,
                    ply,
                    played,
                    movement,
                    motif,
                    continuation: serde_json::from_str(&continuation)?,
                    played_cp,
                    chosen_cp,
                    best_cp,
                })
            },
        )
        .collect::<Result<_>>()?;
    Ok(Page {
        dataset,
        rows,
        more,
    })
}

/// The latest accepted verdict, including a verdict with no published content.
pub(crate) fn material_verdict_revision(
    db: &rusqlite::Connection,
    game: &str,
    ply: usize,
) -> anyhow::Result<i64> {
    if crate::db::Database::version(db)? < crate::db::SCHEMA {
        return Ok(0);
    }
    Ok(db.query_row(
        "SELECT coalesce((SELECT revision FROM game_material_review_verdicts WHERE game_id=?1 AND ply=?2), 0)",
        rusqlite::params![game, ply],
        |row| row.get(0),
    )?)
}

pub(crate) fn accept_material_verdict(
    tx: &rusqlite::Transaction<'_>,
    game: &str,
    ply: usize,
    revision: i64,
) -> anyhow::Result<()> {
    tx.execute(
        "INSERT INTO game_material_review_verdicts(game_id,ply,revision) VALUES(?1,?2,?3)
         ON CONFLICT(game_id,ply) DO UPDATE SET revision=excluded.revision
         WHERE excluded.revision>revision",
        rusqlite::params![game, ply, revision],
    )?;
    Ok(())
}
