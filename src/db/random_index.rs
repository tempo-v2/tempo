//! Store maintains a dense 1-based slot range for every eligible family.
//! The narrow address mirror lets exchange qualification recheck an exact
//! primary or alias without opening the collection or a Study projection.
//! Each deletion fills its single gap from the tail. Only a completed seed
//! can serve draws, and normal writes maintain either side of its cursor.
use crate::tactic_family;
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction};

const PAGE: usize = 128;

fn layout() -> String {
    // Compile the same closed taxonomy used by the trend producer into
    // the two publication triggers. No caller labels enter the DDL.
    let mut case = String::from("CASE new.verified_motif");
    for (label, family) in tactic_family::FAMILIES {
        case.push_str(&format!(" WHEN '{label}' THEN '{family}'"));
    }
    case.push_str(" ELSE 'Unclassified' END");
    let mut families = std::collections::BTreeSet::from(["Unclassified"]);
    families.extend(tactic_family::FAMILIES.iter().map(|&(_, family)| family));
    let values = families
        .into_iter()
        .map(|family| format!("('{family}')"))
        .collect::<Vec<_>>()
        .join(",");
    include_str!("random_index.sql")
        .replace("{family}", &case)
        .replace("{families}", &values)
}

pub(crate) fn install(db: &Connection) -> Result<()> {
    db.execute_batch(&layout())?;
    db.execute(
        "INSERT INTO game_puzzle_random_seed VALUES(1,'',-1,NOT EXISTS(SELECT 1 FROM game_puzzle_collection))",
        [],
    )?;
    check(db)
}

pub(crate) fn check(db: &Connection) -> Result<()> {
    let mut schema = db.prepare("SELECT sql FROM main.sqlite_schema WHERE name=?1")?;
    for statement in layout().trim().split("\n\n") {
        let name = statement.split_whitespace().nth(2).unwrap();
        let sql: String = schema.query_row([name], |row| row.get(0))?;
        ensure!(
            super::layout_tokens(&sql) == super::layout_tokens(statement.trim_end_matches(';')),
            "Unexpected random practice layout for {name}"
        );
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn remove_fixture(db: &Connection) -> Result<()> {
    for statement in layout().trim().rsplit("\n\n") {
        let mut parts = statement.split_whitespace().skip(1);
        let kind = parts.next().unwrap();
        let name = parts.next().unwrap();
        db.execute_batch(&format!("DROP {kind} IF EXISTS {name};"))?;
    }
    Ok(())
}

pub(crate) fn ready(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT ready FROM game_puzzle_random_seed WHERE singleton=1",
        [],
        |r| r.get(0),
    ).optional()?.unwrap_or(false))
}

/// Run after DELETE RETURNING has yielded the withdrawn address. This keeps
/// collection deletion independent of secondary lookups while preparing SQL.
pub(crate) fn withdraw(tx: &Transaction<'_>, game: &str, ply: usize) -> Result<()> {
    // Stopped predecessor cleanup also removes occurrences, before this
    // projection exists. Its surviving rows are seeded after migration.
    let version = super::Database::version(tx)?;
    if version <= super::PRACTICE_SCHEMA || version == super::missed_only::INCOMPLETE {
        return Ok(());
    }
    tx.execute(
        "DELETE FROM game_puzzle_random_members WHERE game=?1 AND ply=?2",
        (game, ply),
    )?;
    Ok(())
}

pub(crate) fn advance(tx: &Transaction<'_>) -> Result<bool> {
    let (mut game, mut ply, done): (String, i64, bool) = tx.query_row(
        "SELECT game,ply,ready FROM game_puzzle_random_seed WHERE singleton=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if done {
        return Ok(true);
    }
    let mut page = tx.prepare(
        "SELECT game,ply,puzzle,version,verified_motif FROM game_puzzle_collection
         WHERE (game,ply)>(?1,?2) ORDER BY game,ply LIMIT ?3",
    )?;
    let mut rows = page.query((&game, ply, PAGE))?;
    let mut insert = tx.prepare(
        "INSERT INTO game_puzzle_random_members VALUES(?1,?2,?3,?4,?5)
         ON CONFLICT(game,ply) DO NOTHING",
    )?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        game = row.get(0)?;
        ply = row.get(1)?;
        let motif: String = row.get(4)?;
        insert.execute((
            &game,
            ply,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            tactic_family::family(&motif),
        ))?;
        count += 1;
    }
    let complete = count < PAGE;
    tx.execute(
        "UPDATE game_puzzle_random_seed SET game=?1,ply=?2,ready=?3 WHERE singleton=1",
        (game, ply, complete),
    )?;
    Ok(complete)
}
