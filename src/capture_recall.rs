//! Addressed, versioned Learning obligations for captured-puzzle recall.
//! Callers own the transaction and replay receipt; these operations never read
//! Queue state, attempts, catalog metadata, or Learning schedules.
use anyhow::{ensure, Result};
use rusqlite::{Connection, OptionalExtension};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Phase { Introduction, Confirmation }

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Obligation {
    pub generation: i64,
    pub card: String,
    pub version: String,
    pub phase: Phase,
    pub after_completion: i64,
    pub required: u8,
}

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Obligation> {
    let phase: String = row.get(3)?;
    let phase = match phase.as_str() {
        "introduction" => Phase::Introduction,
        "confirmation" => Phase::Confirmation,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    Ok(Obligation { generation: row.get(0)?, card: row.get(1)?, version: row.get(2)?, phase,
        after_completion: row.get(4)?, required: row.get(5)? })
}

/// Insert an introduction marker before an exercise is issued. Its placeholder
/// spacing has no meaning until the first terminal assessment.
pub(crate) fn create_introduction(db: &Connection, card: &str, version: &str) -> Result<bool> {
    ensure!(!card.is_empty() && !version.is_empty(), "Invalid recall obligation");
    Ok(db.execute("INSERT OR IGNORE INTO capture_recall(card,version,phase,after_completion,required) VALUES(?1,?2,'introduction',0,3)", (card, version))? == 1)
}

/// Create a confirmation from already introduced retained data.
pub(crate) fn create_confirmation(db: &Connection, card: &str, version: &str, after: i64, required: u8) -> Result<bool> {
    ensure!(!card.is_empty() && !version.is_empty() && after >= 0 && (3..=15).contains(&required), "Invalid recall obligation");
    Ok(db.execute("INSERT OR IGNORE INTO capture_recall(card,version,phase,after_completion,required) VALUES(?1,?2,'confirmation',?3,?4)", (card, version, after, required))? == 1)
}

pub(crate) fn get(db: &Connection, card: &str) -> Result<Option<Obligation>> {
    Ok(db.query_row("SELECT generation,card,version,phase,after_completion,required FROM capture_recall WHERE card=?1", [card], row).optional()?)
}

/// Replace only the obligation named by the accepted miss. Caller must wrap in
/// the same transaction as assessment and receipt; rollback restores the old row.
fn replace_confirmation(db: &Connection, current: &Obligation, after: i64, required: u8) -> Result<Option<Obligation>> {
    ensure!(after >= 0 && (3..=15).contains(&required), "Invalid recall spacing");
    db.execute_batch("SAVEPOINT capture_recall_restart")?;
    let result: Result<Option<Obligation>> = (|| {
        let removed = db.execute("DELETE FROM capture_recall WHERE generation=?1 AND card=?2 AND version=?3", (current.generation, &current.card, &current.version))?;
        if removed == 0 { return Ok(None); }
        create_confirmation(db, &current.card, &current.version, after, required)?;
        get(db, &current.card)
    })();
    match result {
        Ok(value) => { db.execute_batch("RELEASE capture_recall_restart")?; Ok(value) }
        Err(error) => { db.execute_batch("ROLLBACK TO capture_recall_restart; RELEASE capture_recall_restart")?; Err(error) }
    }
}

/// Set the first confirmation basis after a terminal introduction.
pub(crate) fn begin_confirmation(db: &Connection, current: &Obligation, after: i64, required: u8) -> Result<Option<Obligation>> {
    ensure!(current.phase == Phase::Introduction, "Expected introduction");
    replace_confirmation(db, current, after, required)
}

/// An accepted miss restarts only a confirmation obligation.
pub(crate) fn restart(db: &Connection, current: &Obligation, after: i64, required: u8) -> Result<Option<Obligation>> {
    ensure!(current.phase == Phase::Confirmation, "Expected confirmation");
    replace_confirmation(db, current, after, required)
}

/// A stale accepted answer cannot clear a newer obligation.
pub(crate) fn complete(db: &Connection, current: &Obligation) -> Result<bool> {
    Ok(db.execute("DELETE FROM capture_recall WHERE generation=?1 AND card=?2 AND version=?3", (current.generation, &current.card, &current.version))? == 1)
}

/// Snapshot the exact Learning obligation at issuance, in the issue transaction.
pub(crate) fn bind_issued(db: &Connection, attempt: i64, obligation: &Obligation) -> Result<()> {
    db.execute("INSERT INTO capture_recall_issued(attempt,generation,card,version) VALUES(?1,?2,?3,?4)",
        (attempt, obligation.generation, &obligation.card, &obligation.version))?;
    Ok(())
}

/// Read an immutable issuance identity without interpreting attempt state.
pub(crate) fn issued(db: &Connection, attempt: i64) -> Result<Option<(i64, String, String)>> {
    Ok(db.query_row("SELECT generation,card,version FROM capture_recall_issued WHERE attempt=?1", [attempt],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).optional()?)
}

/// Remember a play's exact Learning identity independently of later enrollment.
/// A present row with no identity records an unresolved or ungated start.
pub(crate) fn bind_game_play(db: &Connection, play: i64, obligation: Option<&Obligation>) -> Result<()> {
    db.execute("INSERT INTO capture_recall_game_play(play,generation,card,version) VALUES(?1,?2,?3,?4)",
        (play, obligation.map(|o| o.generation), obligation.map(|o| o.card.as_str()), obligation.map(|o| o.version.as_str())))?;
    Ok(())
}

pub(crate) fn game_play(db: &Connection, play: i64) -> Result<Option<(i64,String,String)>> {
    Ok(db.query_row("SELECT generation,card,version FROM capture_recall_game_play WHERE play=?1 AND generation IS NOT NULL", [play],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?)
}

/// At most `limit` ordered addresses for one threshold and completion cutoff.
pub(crate) fn candidates(db: &Connection, required: u8, cutoff: i64, after: (i64,i64), limit: usize) -> Result<Vec<Obligation>> {
    ensure!((3..=15).contains(&required) && (1..=16).contains(&limit), "Invalid recall page");
    let mut query = db.prepare_cached("SELECT generation,card,version,phase,after_completion,required FROM capture_recall INDEXED BY capture_recall_spacing WHERE phase='confirmation' AND required=?1 AND after_completion<?2 AND (after_completion,generation)>(?3,?4) ORDER BY after_completion,generation LIMIT ?5")?;
    let rows = query.query_map((required, cutoff, after.0, after.1, limit as i64), row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Recent completions are distinct cards, newest first, from Queue's bounded
/// completion evidence. Exclude the target before applying the saved threshold.
pub(crate) fn ready(obligation: &Obligation, recent: &[(String, i64)]) -> bool {
    obligation.phase == Phase::Confirmation && recent.iter().filter(|(card, _)| card != &obligation.card)
        .nth(usize::from(obligation.required) - 1)
        .is_some_and(|(_, sequence)| *sequence > obligation.after_completion)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn game_play_snapshot_retains_original_generation() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE cards(id TEXT PRIMARY KEY) STRICT; CREATE TABLE attempts(id INTEGER PRIMARY KEY) STRICT; CREATE TABLE lichess_plays(id INTEGER PRIMARY KEY) STRICT; INSERT INTO cards VALUES('a'); INSERT INTO lichess_plays VALUES(1),(2);")?;
        db.execute_batch(include_str!("capture_recall.sql"))?;
        create_confirmation(&db, "a", "v1", 0, 3)?;
        let old = get(&db, "a")?.unwrap();
        bind_game_play(&db, 1, Some(&old))?;
        bind_game_play(&db, 2, None)?;
        let newer = restart(&db, &old, 1, 3)?.unwrap();
        assert_ne!(newer.generation, old.generation);
        assert_eq!(game_play(&db, 1)?, Some((old.generation,"a".into(),"v1".into())));
        assert_eq!(game_play(&db, 2)?, None);
        Ok(())
    }
    #[test]
    fn generation_fences_stale_completions_and_spacing_excludes_self() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE cards(id TEXT PRIMARY KEY) STRICT; CREATE TABLE attempts(id INTEGER PRIMARY KEY) STRICT; INSERT INTO cards VALUES('a'); INSERT INTO attempts VALUES(1);")?;
        db.execute_batch(include_str!("capture_recall.sql"))?;
        assert!(create_introduction(&db, "a", "v1")?);
        assert!(!create_introduction(&db, "a", "v1")?);
        let intro = get(&db, "a")?.unwrap();
        assert!(!ready(&intro, &[("b".into(),13),("c".into(),12),("d".into(),11)]));
        let first = begin_confirmation(&db, &intro, 10, 3)?.unwrap();
        bind_issued(&db, 1, &intro)?;
        assert_eq!(issued(&db, 1)?, Some((intro.generation, "a".into(), "v1".into())));
        assert!(!complete(&db, &intro)?);
        assert!(!ready(&first, &[("a".into(),14),("b".into(),13),("c".into(),12)]));
        assert!(ready(&first, &[("a".into(),15),("b".into(),14),("c".into(),13),("d".into(),12)]));
        assert_eq!(candidates(&db, 3, 11, (0,0), 16)?.len(), 1);
        let newer = restart(&db, &first, 20, 3)?.unwrap();
        assert_ne!(first.generation, newer.generation);
        assert!(!complete(&db, &first)?);
        assert!(complete(&db, &newer)?);
        Ok(())
    }
}
