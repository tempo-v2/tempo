//! A draw is disposable. Only the existing versioned practice Start can issue a play.
use super::full_line_store;
use crate::db::random_index;
use crate::{games::trends, optional_read::Unavailable};
use anyhow::{Result, ensure};
use rand::Rng;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Draw {
    pub(super) dataset: String,
    pub(super) weights: Option<String>,
    pub(super) previous: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct Reply {
    pub(super) dataset: String,
    pub(super) weights: Vec<(String, u32)>,
    pub(super) entry: Option<Address>,
}

#[derive(Serialize)]
pub(super) struct Address {
    pub(super) dataset: String,
    pub(super) puzzle: String,
    revision: String,
    pub(super) played_day: String,
    motif: String,
    game: String,
    ply: usize,
}

pub(crate) fn draw(db: &mut Connection, input: Draw) -> Result<Reply> {
    select(db, input, |limit| rand::rng().random_range(0..limit))
}

pub(super) fn select(
    db: &mut Connection,
    input: Draw,
    mut pick: impl FnMut(u64) -> u64,
) -> Result<Reply> {
    let tx = db.transaction()?;
    let Draw {
        dataset,
        weights,
        previous,
    } = input;
    ensure!(
        dataset.len() <= 256 && previous.as_ref().is_none_or(|id| id.len() <= 100),
        "Invalid draw"
    );
    full_line_store::check_dataset(&tx, &dataset)?;
    ensure!(random_index::ready(&tx)?, Unavailable);
    // The tab echoes its initial distribution. This only chooses practice content,
    // never authorizes access, credit or a version change.
    let weights = match weights {
        Some(encoded) => {
            ensure!(encoded.len() <= 1024, "Invalid weights");
            serde_json::from_str(&encoded)?
        }
        None => trends::practice::recent_misses(&tx, &dataset)?,
    };
    ensure!(
        weights.len() <= 9
            && weights.iter().enumerate().all(|(i, (name, n))| *n > 0
                && trends::family(name) == name
                && !weights[..i].iter().any(|(other, _)| other == name)),
        "Invalid weights"
    );
    let mut last = tx.prepare(
        "SELECT slot FROM game_puzzle_random_slots WHERE family=?1 ORDER BY slot DESC LIMIT 1",
    )?;
    let mut total = 0;
    let mut pools = Vec::new();
    for (name, count) in &weights {
        if let Some(size) = last.query_row([name], |r| r.get::<_, u64>(0)).optional()? {
            total += u64::from(*count);
            pools.push((total, name, size));
        }
    }
    let entry = if total == 0 {
        None
    } else {
        let ticket = pick(total);
        let (_, family, size) = pools
            .into_iter()
            .find(|(end, _, _)| ticket < *end)
            .ok_or(Unavailable)?;
        let skip = if let Some(id) = previous.filter(|_| size > 1) {
            tx.query_row(
                "SELECT slot FROM game_puzzle_random_slots WHERE puzzle=?1 AND family=?2",
                (&id, family),
                |r| r.get::<_, u64>(0),
            )
            .optional()?
        } else {
            None
        };
        let mut slot = 1 + pick(size - u64::from(skip.is_some()));
        if skip.is_some_and(|excluded| slot >= excluded) {
            slot += 1;
        }
        Some(tx.query_row(
            "SELECT c.puzzle,c.version,c.played_day,c.verified_motif,c.game,c.ply
            FROM game_puzzle_random_slots s CROSS JOIN game_puzzle_collection c
            ON c.game=s.game AND c.ply=s.ply WHERE s.family=?1 AND s.slot=?2",
            (family, slot),
            |r| {
                Ok(Address {
                    dataset: dataset.clone(),
                    puzzle: r.get(0)?,
                    revision: r.get(1)?,
                    played_day: r.get(2)?,
                    motif: r.get(3)?,
                    game: r.get(4)?,
                    ply: r.get(5)?,
                })
            },
        )?)
    };
    Ok(Reply {
        entry,
        dataset,
        weights,
    })
}
