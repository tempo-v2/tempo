//! The automated game-tactic scope is fixed by the user's archived source date.
//! Import supplies the canonical Games fact. Pending readiness is a rebuildable
//! projection; a bounded worker repairs only a game whose chronology changed.
#[cfg(test)]
use crate::db;
use crate::games;
use anyhow::Result;
use chrono::NaiveDate;
use rusqlite::{Connection, OptionalExtension, Transaction, params};

const CUT: NaiveDate = NaiveDate::from_ymd_opt(2026, 9, 1).unwrap();
const TABLES: &[(&str, &str)] = &[
    ("simple_game_tactic_work", "id"),
    ("capture_qualification", "ply"),
    ("capture_answer_recheck", "ply"),
    ("fork_findings", "ply"),
    ("fork_payoff_recheck", "ply"),
    ("line_tactic_findings", "id"),
    ("job_games", "job_id"),
];

pub(crate) fn install(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("game_tactics_cutoff.sql"))?;
    let mut statement = db.prepare("SELECT id FROM games ORDER BY ordinal")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let game: String = row.get(0)?;
        if !games::archived_source_day(db, &game)?.is_some_and(|date| date >= CUT) {
            db.execute(
                "INSERT INTO game_tactic_cutoff_exclusions(game_id) VALUES (?1)",
                [&game],
            )?;
        }
    }
    for &(table, _) in TABLES {
        let jobs = if table == "job_games" {
            "AND job_id IN (SELECT id FROM jobs WHERE tactic_detector IS NOT NULL)"
        } else {
            ""
        };
        db.execute(
            &format!(
                "UPDATE {table} SET cutoff_excluded=1 WHERE game_id IN
            (SELECT game_id FROM game_tactic_cutoff_exclusions) {jobs}"
            ),
            [],
        )?;
    }
    db.execute_batch("UPDATE capture_status SET unresolved=(SELECT count(*) FROM capture_qualification
        WHERE outcome IS NULL AND cutoff_excluded=0), retrying=(SELECT count(*) FROM capture_qualification
        WHERE outcome IS NULL AND cutoff_excluded=0 AND last_error IS NOT NULL);
        UPDATE fork_status SET unresolved=(SELECT count(*) FROM fork_findings WHERE outcome IS NULL AND cutoff_excluded=0);
        UPDATE capture_answer_recheck_status SET unresolved=(SELECT count(*) FROM capture_answer_recheck WHERE outcome IS NULL AND cutoff_excluded=0);")?;
    Ok(())
}

/// This is a Games-owned fact; the qualification queues' flags are only
/// indexed projections of the fact. Historical schema code is used for finite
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

pub(crate) fn refresh(tx: &Transaction<'_>, game: &str, added: bool) -> Result<bool> {
    #[cfg(test)]
    if db::Database::version(tx)? < db::GAME_TACTICS_CUTOFF_SCHEMA {
        return Ok(true);
    }
    let previous = excluded(tx, game)?;
    let excluded = !games::archived_source_day(tx, game)?.is_some_and(|day| day >= CUT);
    if excluded != previous {
        if excluded {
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
            tx.execute(
                "INSERT OR IGNORE INTO game_tactic_cutoff_repair(game_id) VALUES (?1)",
                [game],
            )?;
        }
    }
    Ok(!excluded)
}

pub(crate) fn pending(db: &Connection) -> Result<bool> {
    #[cfg(test)]
    if db::Database::version(db)? < db::GAME_TACTICS_CUTOFF_SCHEMA {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_tactic_cutoff_repair)",
        [],
        |row| row.get(0),
    )?)
}

/// One bounded transaction updates an addressed game's stale work flags.
/// Each row can update at most one count or one reuse flag. A change during
/// repair changes the target; the next indexed turn reads the new target.
pub(crate) fn advance(tx: &Transaction<'_>) -> Result<()> {
    let game: Option<String> = tx
        .query_row(
            "SELECT game_id FROM game_tactic_cutoff_repair ORDER BY game_id LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let Some(game) = game else {
        return Ok(());
    };
    let target = excluded(tx, &game)?;
    for &(table, key) in TABLES {
        let jobs = if table == "job_games" {
            "AND job_id IN (SELECT id FROM jobs WHERE tactic_detector IS NOT NULL)"
        } else {
            ""
        };
        let changed = tx.execute(&format!("UPDATE {table} SET cutoff_excluded=?2 WHERE game_id=?1
            AND {key} IN (SELECT {key} FROM {table} WHERE game_id=?1 AND cutoff_excluded=(NOT ?2) {jobs} LIMIT 24)"),
            params![game, target])?;
        if changed > 0 {
            return Ok(());
        }
    }
    tx.execute(
        "DELETE FROM game_tactic_cutoff_repair WHERE game_id=?1",
        [game],
    )?;
    Ok(())
}

/// Predecessor test fixtures exercise old persisted receipts before migration.
/// The serving binary admits only the current schema.
pub(crate) fn query(db: &Connection, sql: &str) -> Result<String> {
    #[cfg(test)]
    if db::Database::version(db)? < db::GAME_TACTICS_CUTOFF_SCHEMA {
        return Ok(sql
            .replace("cutoff_excluded=0 AND ", "")
            .replace("AND cutoff_excluded=0", "")
            .replace(" INDEXED BY simple_tactic_census", "")
            .replace(
                "(done.scanned=1 OR done.cutoff_excluded=1)",
                "done.scanned=1",
            ));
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

/// Set the retired scope for an already sealed observation. No fresh work was
/// performed for this retired game, and its saved candidate remains available.
pub(crate) fn retain_excluded_finding(
    tx: &Transaction<'_>,
    game: &str,
    observation: &crate::scanner::Observation,
) -> Result<()> {
    use crate::scanner::Observation;
    let (table, ply) = match observation {
        Observation::Fork { ply, .. } => ("fork_findings", *ply),
        Observation::Capture(finding) => ("capture_qualification", finding.ply),
        Observation::Simple(finding) => ("simple_game_tactic_work", finding.ply),
        Observation::Material(finding) => ("line_tactic_findings", finding.ply),
        _ => return Ok(()),
    };
    tx.execute(
        &format!(
            "UPDATE {table} SET cutoff_excluded=1 WHERE game_id=?1 AND ply=?2 AND cutoff_excluded=0"
        ),
        params![game, ply],
    )?;
    Ok(())
}
