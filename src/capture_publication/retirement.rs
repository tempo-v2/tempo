//! Addressed Tactics and collection cleanup. Scope supplies the game and
//! current exclusion decisions. These operations never consult runner state,
//! derive policy from dates, or advance a scope checkpoint.
use super::simplest;
use anyhow::Result;
use rusqlite::{Transaction, params};

/// Return true only once no qualification work remains to repair for this game.
/// At most 24 addressed rows in one table change per turn. Collection storage
/// is not required for qualification or runner progress.
pub(crate) fn qualification_ready(
    tx: &Transaction<'_>,
    game: &str,
    excluded: bool,
    retired: bool,
) -> Result<bool> {
    if retired
        && tx.execute(
            "DELETE FROM line_tactic_findings WHERE id IN (
            SELECT id FROM line_tactic_findings INDEXED BY line_retire_pending
            WHERE game_id=?1 AND outcome IS NULL LIMIT 24)",
            [game],
        )? > 0
    {
        return Ok(false);
    }
    // A date correction may arrive before collection disposal. Keep all
    // retired records ineligible even while that independent repair is pending.
    for (table, key, target) in [
        ("simple_game_tactic_work", "id", excluded || retired),
        ("capture_qualification", "ply", excluded),
        ("capture_answer_recheck", "ply", excluded),
        ("fork_findings", "ply", excluded),
        ("fork_payoff_recheck", "ply", excluded),
        ("line_tactic_findings", "id", excluded || retired),
    ] {
        let mut page = tx.prepare(&format!(
            "SELECT {key} FROM {table} INDEXED BY {table}_cutoff_repair
             WHERE game_id=?1 AND cutoff_excluded=(NOT ?2) LIMIT 24"
        ))?;
        let keys = page
            .query_map(params![game, target], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for address in &keys {
            if key == "id" {
                tx.execute(
                    &format!("UPDATE {table} SET cutoff_excluded=?2 WHERE id=?1"),
                    params![address, target],
                )?;
            } else {
                tx.execute(
                    &format!("UPDATE {table} SET cutoff_excluded=?3 WHERE game_id=?1 AND ply=?2"),
                    params![game, address, target],
                )?;
            }
        }
        if !keys.is_empty() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// At most 24 addressed work rows, one reuse request and one indexed
/// prior-generation existence probe per row. Never delete an accepted cursor
/// or its generation history. A failed release rolls back with the checkpoint.
pub(crate) fn repair_collection(
    tx: &Transaction<'_>,
    game: &str,
    after_work: i64,
    excluded: bool,
    retired: bool,
) -> Result<Option<i64>> {
    let mut page = tx.prepare(
        "SELECT id FROM simple_game_tactic_work INDEXED BY simple_tactic_cutoff_game_work
         WHERE game_id=?1 AND id>?2 ORDER BY id LIMIT 24",
    )?;
    let work = page
        .query_map(params![game, after_work], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for &id in &work {
        if !retired {
            tx.execute(
                "UPDATE game_puzzle_reuse_pending SET cutoff_excluded=?2
                 WHERE work=?1 AND cutoff_excluded<>?2",
                params![id, excluded],
            )?;
            continue;
        }
        tx.execute("DELETE FROM game_puzzle_reuse_pending WHERE work=?1", [id])?;
        if tx.execute(
            "DELETE FROM simple_game_tactic_work
             WHERE id=?1 AND outcome IS NULL AND cursor=0 AND generation=0 AND exchange_step=0
               AND NOT EXISTS(SELECT 1 FROM simple_tactic_previous_generation WHERE work=?1)",
            [id],
        )? == 0
        {
            tx.execute(
                "UPDATE simple_game_tactic_work SET outcome='retired',cutoff_excluded=1
                 WHERE id=?1 AND outcome IS NULL",
                [id],
            )?;
            simplest::release_reuse_payload(tx, id)?;
        }
    }
    Ok(work.last().copied())
}
