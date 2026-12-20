//! Atomic composition for one addressed Catalog publication or activation.
//! Producers provide an operation; Learning decides whether its own retained
//! obligation applies, and Queue receives only the resulting typed facts.
use anyhow::Result;
use rand::Rng;
use rusqlite::Transaction;

fn apply<T>(tx: &Transaction<'_>, card: &str, operation: impl FnOnce() -> Result<T>) -> Result<T> {
    let before_version = crate::full_line_store::published_version(tx, card)?;
    let before_active = crate::catalog::study_available(tx, card)?;
    let result = operation()?;
    let version = crate::full_line_store::published_version(tx, card)?;
    let active = crate::catalog::study_available(tx, card)?;
    if before_version != version || before_active != active {
        use crate::capture_recall::PublicationDecision;
        match crate::capture_recall::publication_intent(tx, card, version.as_deref(), active)? {
            PublicationDecision::Unchanged => {},
            PublicationDecision::Unavailable => crate::queue_store::suspend_publication(tx, card)?,
            PublicationDecision::Available(obligation) => crate::queue_store::sync_capture_recall(tx, &obligation, true)?,
            PublicationDecision::Confirmed { version, generation } => {
                crate::queue_store::resume_confirmed_publication(tx, card, &version, generation)?;
            }
            PublicationDecision::NeedsSpacing(intent) => {
                let basis = crate::opening_retry::completion_basis(tx)?;
                let obligation = crate::capture_recall::accept_publication(tx, &intent, basis, rand::rng().random_range(3..=15))?;
                crate::queue_store::sync_capture_recall(tx, &obligation, true)?;
            }
        }
    }
    Ok(result)
}

pub(crate) fn publish_game_line(tx: &Transaction<'_>, game: &str, ply: usize, played: &str, exercise: &crate::full_line::PublishedExercise, answers: &[String], label: &str) -> Result<()> {
    let card = crate::catalog::game_study_candidate(tx, game, ply.try_into()?)?.unwrap_or_else(|| crate::chess::id(&["game-puzzle-v1", game, &ply.to_string()]));
    apply(tx, &card, || crate::catalog::publish_game_discovery(tx, game, ply, played, exercise, answers, label))
}
pub(crate) fn publish_capture(tx: &Transaction<'_>, game: &str, ply: usize, fen: &str, played: &str, answers: &[String]) -> Result<()> {
    let card = crate::catalog::game_study_candidate(tx, game, ply.try_into()?)?.unwrap_or_else(|| crate::chess::id(&["game-puzzle-v1", game, &ply.to_string()]));
    apply(tx, &card, || crate::catalog::apply_simple_game_capture(tx, game, ply, fen, played, answers))
}
pub(crate) fn qualify(tx: &Transaction<'_>, game: &str, ply: usize, fen: &str, played: &str, answers: Option<&[String]>) -> Result<crate::catalog::GameTacticQualification> {
    let card = crate::catalog::game_study_candidate(tx, game, ply.try_into()?)?.unwrap_or_else(|| crate::chess::id(&["game-puzzle-v1", game, &ply.to_string()]));
    apply(tx, &card, || crate::catalog::qualify_game_tactic(tx, game, ply, fen, played, answers))
}
pub(crate) fn bind(tx: &Transaction<'_>, card: &str, exercise: &crate::full_line::PublishedExercise) -> Result<()> {
    apply(tx, card, || crate::full_line_store::bind_existing_card(tx, exercise, card))
}
pub(crate) fn register_game_card(tx: &Transaction<'_>, puzzle: &str, version: &str) -> Result<String> {
    let card = format!("full-line:{}", crate::chess::id(&[puzzle]));
    apply(tx, &card, || crate::full_line_store::register_game_study_card(tx, puzzle, version))
}
pub(crate) fn restore_card(tx: &Transaction<'_>, card: &str) -> Result<usize> {
    apply(tx, card, || Ok(tx.execute("UPDATE cards SET retired=0 WHERE id=?1 AND quarantined=0", [card])?))
}
pub(crate) fn finish_deferred(tx: &Transaction<'_>, card: &str, qualified: bool) -> Result<()> {
    apply(tx, card, || crate::catalog::finish_deferred_game_capture(tx, card, qualified))
}
pub(crate) fn release_fork(tx: &Transaction<'_>, card: &str, previous: &str, exercise: &crate::full_line::PublishedExercise, label: &str) -> Result<bool> {
    apply(tx, card, || crate::catalog::release_rechecked_fork(tx, card, previous, exercise, label))
}
pub(crate) fn revise_fork(tx: &Transaction<'_>, card: &str, exercise: &crate::full_line::PublishedExercise, label: &str) -> Result<()> {
    apply(tx, card, || crate::catalog::revise_game_fork(tx, card, exercise, label))
}
pub(crate) fn replace_fork(tx: &Transaction<'_>, card: &str, ply: usize, fen: String, answers: &[String]) -> Result<()> {
    apply(tx, card, || crate::catalog::replace_game_fork_with_capture(tx, card, ply, fen, answers))
}
pub(crate) fn release_retained(tx: &Transaction<'_>, card: &str) -> Result<()> {
    apply(tx, card, || crate::catalog::release_retained_game_tactic(tx, card))
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use crate::{capture_recall, capture_recall_backfill, db::Database};
    use rusqlite::Connection;
    fn card(db: &Connection, id: &str, _: bool, _: bool) -> Result<()> {
        db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured,retired) VALUES(?1,'tactic',?1,'white','start',?1,'[]',1,0)", [id])?;
        db.execute("INSERT INTO lichess_versions(puzzle,version,fen,moves) VALUES(?1,'v1','start','[]')", [id])?;
        db.execute("INSERT INTO lichess_cards(puzzle,version,card) VALUES(?1,'v1',?1)", [id])?;
        Ok(())
    }
#[test]
fn source_neutral_publication_rebinds_only_the_addressed_learning() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = Database::init(&tmp.path().join("publication-composition.sqlite3"))?;
    card(&db, "x", true, false)?;
    card(&db, "unrelated", true, false)?;
    db.execute("INSERT INTO learning VALUES('x',2.5,3.5,100,200)", [])?;
    let tx = db.transaction()?;
    let initial = capture_recall_backfill::turn(&tx)?;
    let old = initial.covered.iter().find(|item| item.card == "x").unwrap().clone();
    crate::queue_store::sync_capture_recall(&tx, &capture_recall::queue_availability(&old), true)?;
    tx.execute("INSERT INTO lichess_versions(puzzle,version,fen,moves) VALUES('x','v2','start','[]')", [])?;
    super::apply(&tx, "x", || {
        tx.execute("UPDATE lichess_cards SET version='v2' WHERE card='x'", [])?;
        Ok(())
    })?;
    let updated = capture_recall::get(&tx, "x")?.unwrap();
    assert_eq!(updated.version, "v2");
    assert_ne!(updated.generation, old.generation);
    assert_eq!(tx.query_row("SELECT due_at FROM learning WHERE card_id='x'", [], |r| r.get::<_,i64>(0))?, 200);
    super::apply(&tx, "x", || {
        tx.execute("UPDATE cards SET title='unrelated label' WHERE id='unrelated'", [])?;
        Ok(())
    })?;
    assert_eq!(capture_recall::get(&tx, "x")?.unwrap().generation, updated.generation);
    tx.commit()?;
    Ok(())
}

#[test]
fn withdrawn_binding_fences_unissued_work_but_preserves_issued_identity() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = Database::init(&tmp.path().join("publication-withdrawal.sqlite3"))?;
    card(&db, "x", true, false)?;
    db.execute("INSERT INTO learning VALUES('x',2.5,3.5,100,200)", [])?;
    let tx = db.transaction()?;
    let initial = capture_recall_backfill::turn(&tx)?;
    let old = initial.covered[0].clone();
    crate::queue_store::sync_capture_recall(&tx, &capture_recall::queue_availability(&old), true)?;
    tx.execute("INSERT INTO attempts(card_id) VALUES('x')", [])?;
    let attempt = tx.last_insert_rowid();
    capture_recall::bind_issued(&tx, attempt, &old)?;
    super::apply(&tx, "x", || { tx.execute("DELETE FROM lichess_cards WHERE card='x'", [])?; Ok(()) })?;
    assert!(crate::capture_recall_queue::get(&tx, "x")?.is_none());
    assert!(capture_recall::get(&tx, "x")?.is_some());
    assert_eq!(capture_recall::issued(&tx, attempt)?.unwrap().0, old.generation);
    tx.execute("INSERT INTO lichess_versions(puzzle,version,fen,moves) VALUES('x','v2','start','[]')", [])?;
    super::apply(&tx, "x", || { tx.execute("INSERT INTO lichess_cards(puzzle,version,card) VALUES('x','v2','x')", [])?; Ok(()) })?;
    let revised = capture_recall::get(&tx, "x")?.unwrap();
    assert_eq!(revised.version, "v2");
    assert_ne!(revised.generation, old.generation);
    assert!(!capture_recall::complete(&tx, &old)?);
    assert_eq!(crate::capture_recall_queue::get(&tx, "x")?.unwrap().generation, revised.generation);
    tx.commit()?;
    Ok(())
}

}

pub(crate) fn withdraw_game(tx: &Transaction<'_>, game: &str, ply: usize) -> Result<bool> {
    let card = crate::catalog::game_study_candidate(tx, game, ply.try_into()?)?.unwrap_or_else(|| crate::chess::id(&["game-puzzle-v1", game, &ply.to_string()]));
    apply(tx, &card, || crate::catalog::withdraw_game_material_at(tx, game, ply))
}
pub(crate) fn retire(tx: &Transaction<'_>, card: &str) -> Result<()> {
    apply(tx, card, || crate::catalog::retire_unverified_game_tactic(tx, card))
}
