//! The whole-book verifier's published, display-only observations.
use crate::{catalog::MissTarget, opening_book};
use anyhow::Result;
use chrono::NaiveDate;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
pub struct Cue {
    pub day: String,
    pub movement: String,
}

pub fn latest(db: &Connection, card: &str, position: &str, version: &str) -> Result<Option<Cue>> {
    Ok(db
        .query_row(
            "SELECT day,played FROM verified_game_departure
         WHERE book=?1 AND card=?2 AND position=?3 AND version=?4
         ORDER BY day DESC,game DESC,ply DESC LIMIT 1",
            params![opening_book::game_revision(db)?, card, position, version],
            |r| {
                Ok(Cue {
                    day: r.get(0)?,
                    movement: r.get(1)?,
                })
            },
        )
        .optional()?)
}

pub fn upgrade(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("game_departure.sql"))?;
    let revision = opening_book::revision(db)?;
    let unchanged_run: Option<String> = db
        .query_row(
            "SELECT run FROM book_miss_run WHERE singleton=1 AND authoring=?1",
            [revision],
            |r| r.get(0),
        )
        .optional()?;
    // Predecessor commands retain the verifier's captured authoring revision.
    // A previously processed game has no new command. Its run is sufficient
    // only when authoring has remained unchanged since that run began.
    let mut after: i64 = 0;
    let mut page = db.prepare(
        "SELECT rowid,run,detail,CASE WHEN preview IS NULL THEN NULL WHEN json_valid(preview) THEN
        CASE WHEN json_type(preview,'$.command.expected.authoring_revision')='integer'
        THEN json_extract(preview,'$.command.expected.authoring_revision') ELSE -1 END ELSE -1 END
        FROM book_miss_item WHERE rowid>?1 ORDER BY rowid LIMIT 24",
    )?;
    #[derive(Deserialize)]
    struct Origin {
        source_date: String,
    }
    #[derive(Deserialize)]
    struct Verified {
        origin: Origin,
        target: MissTarget,
        played_uci: String,
        ply: usize,
    }
    loop {
        let prior = after;
        let mut rows = page.query([after])?;
        while let Some(row) = rows.next()? {
            after = row.get(0)?;
            let run: String = row.get(1)?;
            let detail: String = row.get(2)?;
            let basis = row
                .get::<_, Option<i64>>(3)?
                .or_else(|| (unchanged_run.as_ref() == Some(&run)).then_some(revision));
            if basis == Some(revision)
                && let Ok(v) = serde_json::from_str::<Verified>(&detail)
                && let Ok(source_day) = v.origin.source_date.parse::<NaiveDate>()
            {
                db.execute(
                    "UPDATE book_miss_item SET verified_book=?1,verified_card=?2,
                    verified_position=?3,verified_version=?4,verified_ply=?5,verified_move=?6,verified_source_day=?7
                    WHERE rowid=?8",
                    params![
                        revision,
                        v.target.card_id,
                        v.target.position_id,
                        v.target.answer_version,
                        v.ply,
                        v.played_uci,
                        source_day.to_string(),
                        after
                    ],
                )?;
            }
        }
        if prior == after {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
