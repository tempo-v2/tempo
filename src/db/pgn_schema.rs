//! Stopped upgrade. Preserve every game ordinal, correction, index and trigger.
//! Foreign keys are checked before publication, including inbound references.
use super::*;
use rusqlite::config::DbConfig;

pub(super) fn install(db: &Connection) -> Result<()> {
    ensure!(!db.is_autocommit(), "PGN upgrade requires a transaction");
    let fk = DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY;
    let enabled = db.db_config(fk)?;
    let legacy: bool = db.pragma_query_value(None, "legacy_alter_table", |r| r.get(0))?;
    db.set_db_config(fk, false)?;
    let result = (|| -> Result<()> {
        db.pragma_update(None, "legacy_alter_table", true)?;
        for (name, old, new) in [
            (
                "game_payload",
                "WHEN 'pgn' THEN 67108864",
                "WHEN 'pgn' THEN size",
            ),
            (
                "game_payload_chunk",
                "ordinal BETWEEN 0 AND 255",
                "ordinal >= 0",
            ),
            (
                "games",
                "length(game_ir) BETWEEN 8 AND 2213",
                "length(game_ir) >= 8",
            ),
            (
                "tactic_correction",
                "total BETWEEN 1 AND 1024",
                "total >= 1",
            ),
        ] {
            let sql: String = db.query_row(
                "SELECT sql FROM sqlite_schema WHERE type='table' AND name=?1",
                [name],
                |r| r.get(0),
            )?;
            ensure!(sql.contains(old), "Unexpected {name} PGN schema");
            let (_, body) = sql
                .split_once('(')
                .ok_or_else(|| anyhow::anyhow!("Missing table definition"))?;
            let objects = db.prepare("SELECT sql FROM sqlite_schema WHERE tbl_name=?1 AND type IN ('index','trigger') AND sql IS NOT NULL ORDER BY rowid")?
                .query_map([name],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            db.execute_batch(&format!("CREATE TABLE pgn_upgrade ({}; INSERT INTO pgn_upgrade SELECT * FROM {name}; DROP TABLE {name}; ALTER TABLE pgn_upgrade RENAME TO {name};",body.replace(old,new)))?;
            for object in objects {
                db.execute_batch(&object)?;
            }
        }
        db.execute_batch(OPENING_ADDITION)?;
        ensure!(
            !db.prepare("PRAGMA foreign_key_check")?.exists([])?,
            "Invalid PGN upgrade reference"
        );
        Ok(())
    })();
    db.set_db_config(fk, enabled)?;
    db.pragma_update(None, "legacy_alter_table", legacy)?;
    result
}
