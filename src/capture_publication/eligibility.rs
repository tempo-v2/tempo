//! Tactics owns automated qualification eligibility and its local projections.
//! Games supplies the archived day. No Runner assignments or cursors are inputs.
#[cfg(test)]
use crate::db;
use anyhow::Result;
use chrono::NaiveDate;
use rusqlite::{Connection, OptionalExtension, Transaction, params};

pub(crate) fn eligible(day: Option<NaiveDate>) -> bool {
    day.is_some_and(|day| day >= NaiveDate::from_ymd_opt(2026, 9, 1).unwrap())
}

/// The tactic scope applies the fixed rule to the Games-owned archived source
/// day. Runner and qualification flags are only indexed projections of scope. Historical schema code is used for finite
/// migration and predecessor fixtures, never an alternative live selector.
pub(crate) fn excluded(db: &Connection, game: &str) -> Result<bool> {
    #[cfg(test)]
    if db::Database::version(db)? < db::GAME_TACTICS_CUTOFF_SCHEMA {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_tactic_cutoff_exclusions WHERE game_id=?1)",
        [game],
        |row| row.get(0),
    )?)
}

/// The material and line families share a permanent per-game exclusion. Other
/// algorithms still follow the current source day, including after corrections.
pub(crate) fn material_retired(db: &Connection, game: &str) -> Result<bool> {
    #[cfg(test)]
    if db::Database::version(db)? < db::TACTIC_STORAGE_SCHEMA {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM retired_material_game WHERE game_id=?1)",
        [game],
        |r| r.get(0),
    )?)
}

pub(crate) fn material_excluded(db: &Connection, game: &str) -> Result<bool> {
    Ok(excluded(db, game)? || material_retired(db, game)?)
}

pub(crate) fn refresh(
    tx: &Transaction<'_>,
    game: &str,
    day: Option<NaiveDate>,
    added: bool,
) -> Result<bool> {
    #[cfg(test)]
    if db::Database::version(tx)? < db::GAME_TACTICS_CUTOFF_SCHEMA {
        return Ok(true);
    }
    let previous = excluded(tx, game)?;
    let excluded = !eligible(day);
    if excluded != previous {
        if excluded {
            if crate::db::Database::version(tx)? >= crate::db::TACTIC_STORAGE_SCHEMA {
                tx.execute(
                    "INSERT INTO retired_material_game(game_id) VALUES(?1) ON CONFLICT DO NOTHING",
                    [game],
                )?;
            }
            tx.execute(
                "INSERT INTO game_tactic_cutoff_exclusions(game_id) VALUES (?1)",
                [game],
            )?;
        } else {
            tx.execute(
                "DELETE FROM game_tactic_cutoff_exclusions WHERE game_id=?1",
                [game],
            )?;
        }
        if !added {
            tx.execute(
                "UPDATE game_tactic_cutoff_revision SET revision=revision+1 WHERE singleton=1",
                [],
            )?;
            if crate::db::Database::version(tx)? >= crate::db::TACTIC_STORAGE_SCHEMA {
                tx.execute(
                "INSERT INTO qualification_repair(game_id,target_excluded) VALUES (?1,?2)
                 ON CONFLICT(game_id) DO UPDATE SET core_done=0,after_work=0,reuse_done=0,target_excluded=excluded.target_excluded",
                params![game,excluded],
            )?;
            }
        }
    }
    Ok(!excluded)
}

pub(crate) fn pending(db: &Connection) -> Result<bool> {
    #[cfg(test)]
    if db::Database::version(db)? < db::TACTIC_STORAGE_SCHEMA {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM qualification_repair WHERE core_done=0)",
        [],
        |row| row.get(0),
    )?)
}

pub(crate) fn repair_qualification(tx: &Transaction<'_>) -> Result<()> {
    let game: Option<String> = tx
        .query_row(
            "SELECT game_id FROM qualification_repair WHERE core_done=0 ORDER BY game_id LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(game) = game
        && super::retirement::qualification_ready(
            tx,
            &game,
            excluded(tx, &game)?,
            material_retired(tx, &game)?,
        )?
    {
        tx.execute(
            "UPDATE qualification_repair SET core_done=1 WHERE game_id=?1",
            [&game],
        )?;
        tx.execute(
            "DELETE FROM qualification_repair WHERE game_id=?1 AND reuse_done=1",
            [&game],
        )?;
    }
    Ok(())
}

/// Optional retained-collection projection progresses independently of core
/// qualification, even when the retained-collection storage is unavailable.
pub(crate) fn reuse_pending(db: &Connection) -> Result<bool> {
    #[cfg(test)]
    if db::Database::version(db)? < db::TACTIC_STORAGE_SCHEMA {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM qualification_repair WHERE reuse_done=0)",
        [],
        |r| r.get(0),
    )?)
}

pub(crate) struct ReuseRepair {
    pub(crate) game: String,
    pub(crate) after_work: i64,
    pub(crate) target: bool,
    pub(crate) retired: bool,
}

pub(crate) fn next_reuse_repair(tx: &Transaction<'_>) -> Result<Option<ReuseRepair>> {
    let marker: Option<(String, i64)> = tx.query_row(
        "SELECT game_id,after_work FROM qualification_repair WHERE reuse_done=0 ORDER BY game_id LIMIT 1",
        [], |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional()?;
    let Some((game, after_work)) = marker else {
        return Ok(None);
    };
    Ok(Some(ReuseRepair {
        retired: material_retired(tx, &game)?,
        target: excluded(tx, &game)?,
        game,
        after_work,
    }))
}

pub(crate) fn save_reuse_repair(
    tx: &Transaction<'_>,
    repair: &ReuseRepair,
    next: Option<i64>,
) -> Result<()> {
    let game = &repair.game;
    if let Some(last) = next {
        tx.execute(
            "UPDATE qualification_repair SET after_work=?2 WHERE game_id=?1",
            params![game, last],
        )?;
    } else {
        tx.execute(
            "UPDATE qualification_repair SET reuse_done=1 WHERE game_id=?1",
            [&game],
        )?;
        tx.execute(
            "DELETE FROM qualification_repair WHERE game_id=?1 AND core_done=1",
            [&game],
        )?;
    }
    Ok(())
}

pub(crate) const STATUS_REPAIR_PAGE: usize = 24;

/// Only currently eligible games with a pending projection may temporarily
/// hide eligible work. The extra row signals that a bounded status read cannot
/// establish absence across the remaining repair addresses.
pub(crate) fn dirty_eligible(db: &Connection, reuse: bool) -> Result<Vec<(String, i64)>> {
    #[cfg(test)]
    if db::Database::version(db)? < db::TACTIC_STORAGE_SCHEMA {
        return Ok(Vec::new());
    }
    let sql = if reuse {
        "SELECT game_id,after_work FROM qualification_repair INDEXED BY qualification_reuse_eligible WHERE reuse_done=0 AND target_excluded=0 ORDER BY game_id LIMIT ?1"
    } else {
        "SELECT game_id,after_work FROM qualification_repair INDEXED BY qualification_core_eligible WHERE core_done=0 AND target_excluded=0 ORDER BY game_id LIMIT ?1"
    };
    let mut statement = db.prepare_cached(sql)?;
    Ok(statement
        .query_map([STATUS_REPAIR_PAGE + 1], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Predecessor test fixtures exercise old persisted receipts before migration.
/// The serving binary admits only the current schema.
pub(super) fn query(db: &Connection, sql: &str) -> Result<String> {
    #[cfg(test)]
    if db::Database::version(db)? < db::GAME_TACTICS_CUTOFF_SCHEMA {
        return Ok(sql
            .replace("cutoff_excluded=0 AND ", "")
            .replace("AND cutoff_excluded=0", "")
            .replace(" INDEXED BY simple_tactic_census", ""));
    }
    let _ = db;
    Ok(sql.to_owned())
}

pub(crate) fn revision(db: &Connection) -> Result<i64> {
    #[cfg(test)]
    if db::Database::version(db)? < db::GAME_TACTICS_CUTOFF_SCHEMA {
        return Ok(0);
    }
    Ok(db.query_row(
        "SELECT revision FROM game_tactic_cutoff_revision WHERE singleton=1",
        [],
        |r| r.get(0),
    )?)
}
