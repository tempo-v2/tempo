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

/// Learning supplies Queue's authoritative work availability, not its
/// internal attempt or lifecycle state. No requirement explicitly permits
/// ordinary selection; otherwise the supplied completion threshold applies.
pub(crate) fn queue_availability(obligation: &Obligation) -> crate::recall_availability::QueueAvailability {
    crate::recall_availability::QueueAvailability {
        card: obligation.card.clone(),
        version: obligation.version.clone(),
        generation: obligation.generation,
        completion_requirement: match obligation.phase {
            Phase::Introduction => None,
            Phase::Confirmation => Some(crate::recall_availability::CompletionRequirement {
                after_completion: obligation.after_completion, required: obligation.required,
            }),
        },
    }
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

/// Fence a superseded publication without altering issued identities or grades.
/// The caller owns the transaction and projects the returned generation to Queue.
pub(crate) fn replace_version(db: &Connection, current: &Obligation, version: &str, after: i64, required: u8) -> Result<Option<Obligation>> {
    ensure!(!version.is_empty() && after >= 0 && (3..=15).contains(&required), "Invalid recall version transition");
    let removed = db.execute("DELETE FROM capture_recall WHERE generation=?1 AND card=?2 AND version=?3", (current.generation, &current.card, &current.version))?;
    if removed == 0 { return Ok(None); }
    match current.phase {
        Phase::Introduction => { create_introduction(db, &current.card, version)?; }
        Phase::Confirmation => { create_confirmation(db, &current.card, version, after, required)?; }
    }
    get(db, &current.card)
}

/// A stale accepted answer cannot clear a newer obligation.
pub(crate) fn complete(db: &Connection, current: &Obligation) -> Result<bool> {
    db.execute_batch("SAVEPOINT capture_recall_complete")?;
    let result: Result<bool> = (|| {
        let removed = db.execute("DELETE FROM capture_recall WHERE generation=?1 AND card=?2 AND version=?3 AND phase='confirmation'", (current.generation, &current.card, &current.version))? == 1;
        if removed {
            db.execute("INSERT INTO capture_recall_confirmed(card,version,generation) VALUES(?1,?2,?3)
                ON CONFLICT(card) DO UPDATE SET version=excluded.version,generation=excluded.generation
                WHERE excluded.generation>capture_recall_confirmed.generation",
                (&current.card, &current.version, current.generation))?;
        }
        Ok(removed)
    })();
    match result {
        Ok(value) => { db.execute_batch("RELEASE capture_recall_complete")?; Ok(value) }
        Err(error) => { db.execute_batch("ROLLBACK TO capture_recall_complete; RELEASE capture_recall_complete")?; Err(error) }
    }
}

/// Exact published version previously confirmed by a blind Study solution.
pub(crate) fn confirmed(db: &Connection, card: &str, version: &str) -> Result<bool> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM capture_recall_confirmed WHERE card=?1 AND version=?2)", (card, version), |row| row.get(0))?)
}

/// Bind an affirmative exact confirmation to a newly issued ordinary review.
pub(crate) fn bind_confirmed_issued(db: &Connection, attempt: i64, card: &str, version: &str) -> Result<()> {
    db.execute(
        "INSERT INTO capture_recall_confirmed_issued(attempt,card,version,generation)
         SELECT ?1,card,version,generation FROM capture_recall_confirmed
         WHERE card=?2 AND version=?3 AND NOT EXISTS(SELECT 1 FROM capture_recall WHERE card=?2)",
        (attempt, card, version),
    )?;
    Ok(())
}

/// Only the exact confirmation known when issued can authorize an ordinary
/// review; any newer pending obligation wins over the older attempt.
pub(crate) fn issued_confirmation_is_current(db: &Connection, attempt: i64, card: &str, version: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM capture_recall_confirmed_issued i JOIN capture_recall_confirmed c
         ON (c.card,c.version,c.generation)=(i.card,i.version,i.generation)
         WHERE i.attempt=?1 AND i.card=?2 AND i.version=?3
         AND NOT EXISTS(SELECT 1 FROM capture_recall WHERE card=?2))",
        (attempt, card, version), |row| row.get(0),
    )?)
}

/// Learning's decision about one authoritative publication change. Queue is
/// given only these typed facts, never Learning storage or lifecycle policy.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum PublicationDecision {
    Unchanged,
    Unavailable,
    Available(crate::recall_availability::QueueAvailability),
    Confirmed { version: String, generation: i64 },
    NeedsSpacing(PublicationIntent),
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct PublicationIntent { card: String, version: String, current: Option<Obligation> }

pub(crate) fn publication_intent(db: &Connection, card: &str, new_version: Option<&str>, active: bool) -> Result<PublicationDecision> {
    let current = get(db, card)?;
    let confirmed: Option<(String, i64)> = db.query_row(
        "SELECT version,generation FROM capture_recall_confirmed WHERE card=?1",
        [card], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    if current.is_none() && confirmed.is_none() { return Ok(PublicationDecision::Unchanged); }
    let Some(version) = new_version.filter(|_| active) else { return Ok(PublicationDecision::Unavailable); };
    if let Some(obligation) = current {
        if obligation.version == version { return Ok(PublicationDecision::Available(queue_availability(&obligation))); }
        return Ok(PublicationDecision::NeedsSpacing(PublicationIntent { card: card.to_owned(), version: version.to_owned(), current: Some(obligation) }));
    }
    let (prior_version, generation) = confirmed.expect("confirmed state checked");
    if prior_version == version { return Ok(PublicationDecision::Confirmed { version: prior_version, generation }); }
    Ok(PublicationDecision::NeedsSpacing(PublicationIntent { card: card.to_owned(), version: version.to_owned(), current: None }))
}

pub(crate) fn accept_publication(db: &Connection, intent: &PublicationIntent, completion_basis: i64, required: u8) -> Result<crate::recall_availability::QueueAvailability> {
    if let Some(current) = &intent.current {
        return replace_version(db, current, &intent.version, completion_basis, required)?
            .map(|obligation| queue_availability(&obligation)).ok_or_else(|| anyhow::anyhow!("Learning publication transition changed"));
    }
    ensure!(create_confirmation(db, &intent.card, &intent.version, completion_basis, required)?, "Learning publication transition changed");
    Ok(queue_availability(&get(db, &intent.card)?.ok_or_else(|| anyhow::anyhow!("Learning publication transition missing"))?))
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

/// Return addressed Learning facts for independent practice assessment.
/// The storage adapter supplies facts; the pure Learning policy decides.
pub(crate) fn independent_practice_facts(db: &Connection, card: &str) -> Result<(bool, bool)> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM capture_recall_epoch WHERE card=?1), EXISTS(SELECT 1 FROM capture_recall WHERE card=?1)",
        [card], |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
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
    fn issued_confirmation_is_fenced_by_a_newer_obligation() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE cards(id TEXT PRIMARY KEY) STRICT; CREATE TABLE attempts(id INTEGER PRIMARY KEY) STRICT; INSERT INTO cards VALUES('a'); INSERT INTO attempts VALUES(1),(2);")?;
        db.execute_batch(include_str!("capture_recall.sql"))?;
        create_confirmation(&db, "a", "v1", 0, 3)?;
        let prior = get(&db, "a")?.unwrap();
        assert!(complete(&db, &prior)?);
        bind_confirmed_issued(&db, 1, "a", "v1")?;
        assert!(issued_confirmation_is_current(&db, 1, "a", "v1")?);
        assert!(!issued_confirmation_is_current(&db, 2, "a", "v1")?, "an unbound predecessor cannot use later evidence");
        create_confirmation(&db, "a", "v1", 1, 3)?;
        assert!(!issued_confirmation_is_current(&db, 1, "a", "v1")?, "newer same-version work fences the older attempt");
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
        assert!(confirmed(&db, "a", "v1")?);
        assert!(!confirmed(&db, "a", "v2")?);
        assert!(!complete(&db, &newer)?);
        assert!(confirmed(&db, "a", "v1")?);
        assert!(matches!(publication_intent(&db, "a", Some("v1"), false)?, PublicationDecision::Unavailable));
        assert!(matches!(publication_intent(&db, "a", Some("v1"), true)?, PublicationDecision::Confirmed { .. }));
        let PublicationDecision::NeedsSpacing(intent) = publication_intent(&db, "a", Some("v2"), true)? else { panic!("changed version must require recall") };
        let revised = accept_publication(&db, &intent, 30, 3)?;
        assert_eq!(revised.version, "v2");
        assert!(!complete(&db, &newer)?);
        assert_eq!(get(&db, "a")?.unwrap().generation, revised.generation);
        assert!(matches!(publication_intent(&db, "unrelated", Some("v1"), true)?, PublicationDecision::Unchanged));
        Ok(())
    }
}
