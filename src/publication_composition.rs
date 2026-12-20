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
    if (before_version != version || before_active != active)
        && matches!(crate::catalog::capture_intake_fact(tx, card)?, crate::catalog::CaptureIntakeFact::Captured)
    {
        // A changed captured target may predate Learning enrollment,
        // or have a dormant accepted-intake receipt. Queue addressed recovery
        // alongside publication so both cases resume after a finished scan.
        crate::capture_recall::require_publication_intake(tx, card)?;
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
                let target = crate::catalog::verified_tactic_target(tx, card, version.as_deref().ok_or_else(|| anyhow::anyhow!("Missing published version"))?)?.ok_or_else(|| anyhow::anyhow!("Published target unavailable"))?;
                let obligation = crate::capture_recall::accept_publication(tx, &intent, &target, basis, rand::rng().random_range(3..=15))?;
                crate::queue_store::sync_capture_recall(tx, &obligation, true)?;
            }
        }
    }
    Ok(result)
}

pub(crate) fn publish_game_line(tx: &Transaction<'_>, game: &str, ply: usize, played: &str, exercise: &crate::full_line::PublishedExercise, answers: &[String], label: &str) -> Result<String> {
    let card = crate::catalog::game_publication_target(tx, game, ply)?;
    apply(tx, card.as_str(), || crate::catalog::publish_game_discovery(tx, game, ply, played, exercise, answers, label))?;
    Ok(card.as_str().to_owned())
}
pub(crate) fn apply_planned_game_line(tx: &Transaction<'_>, publication: crate::catalog::GameLinePublication<'_, '_>) -> Result<String> {
    let card = publication.target();
    apply(tx, card.as_str(), || publication.apply())?;
    Ok(card.as_str().to_owned())
}
pub(crate) fn publish_capture(tx: &Transaction<'_>, game: &str, ply: usize, fen: &str, played: &str, answers: &[String]) -> Result<String> {
    let card = crate::catalog::game_publication_target(tx, game, ply)?;
    apply(tx, card.as_str(), || crate::catalog::apply_simple_game_capture(tx, game, ply, fen, played, answers))?;
    Ok(card.as_str().to_owned())
}
pub(crate) fn qualify(tx: &Transaction<'_>, game: &str, ply: usize, fen: &str, played: &str, answers: Option<&[String]>) -> Result<crate::catalog::GameTacticQualification> {
    let card = crate::catalog::game_publication_target(tx, game, ply)?;
    apply(tx, card.as_str(), || crate::catalog::qualify_game_tactic(tx, game, ply, fen, played, answers))
}
pub(crate) fn bind(tx: &Transaction<'_>, card: &str, exercise: &crate::full_line::PublishedExercise) -> Result<()> {
    apply(tx, card, || crate::full_line_store::bind_existing_card(tx, exercise, card))
}
pub(crate) fn register_game_card(tx: &Transaction<'_>, puzzle: &str, version: &str) -> Result<String> {
    let card = crate::full_line_store::game_study_target(puzzle);
    apply(tx, card.as_str(), || crate::full_line_store::register_game_study_card(tx, puzzle, version))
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
pub(crate) fn replace_fork(tx: &Transaction<'_>, card: &str, ply: usize, fen: String, answers: &[String]) -> Result<()> {
    apply(tx, card, || crate::catalog::replace_game_fork_with_capture(tx, card, ply, fen, answers))
}
pub(crate) fn release_retained(tx: &Transaction<'_>, card: &str) -> Result<()> {
    apply(tx, card, || crate::catalog::release_retained_game_tactic(tx, card))
}

pub(crate) fn retire_authored_tactic(tx: &Transaction<'_>, card: &str) -> Result<()> {
    apply(tx, card, || crate::catalog::retire_authored_tactic(tx, card))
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

#[test]
fn game_publication_owner_addresses_a_retained_noncanonical_card() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = Database::init(&tmp.path().join("owner-address.sqlite3"))?;
    crate::games::test_puzzle_game(&db, "game", None)?;
    card(&db, "owner-selected-card", true, false)?;
    db.execute("INSERT INTO tactics(id,name,route,game_id,game_ply) VALUES('owner-selected-card','test','{}','game',7)", [])?;
    db.execute("INSERT INTO learning VALUES('owner-selected-card',2.5,3.5,100,200)", [])?;
    let tx = db.transaction()?;
    let initial = capture_recall_backfill::turn(&tx)?;
    let old = initial.covered[0].clone();
    crate::queue_store::sync_capture_recall(&tx, &capture_recall::queue_availability(&old), true)?;
    assert_eq!(crate::catalog::game_publication_target(&tx, "game", 7)?.as_str(), "owner-selected-card");
    assert!(super::withdraw_game(&tx, "game", 7)?);
    assert!(crate::capture_recall_queue::get(&tx, "owner-selected-card")?.is_none());
    assert!(capture_recall::get(&tx, "owner-selected-card")?.is_some());
    assert_eq!(tx.query_row("SELECT due_at FROM learning WHERE card_id='owner-selected-card'", [], |r| r.get::<_,i64>(0))?, 200);
    tx.commit()?;
    Ok(())
}

#[test]
fn game_publisher_uses_catalog_generated_target_without_interpreting_it() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = Database::init(&tmp.path().join("owner-generated.sqlite3"))?;
    crate::games::test_puzzle_game(&db, "generated-game", None)?;
    let id = crate::catalog::game_publication_target(&db, "generated-game", 7)?.as_str().to_owned();
    let fen = "4k3/8/8/8/8/8/8/R6K w - - 0 1";
    db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured) VALUES(?1,'tactic','captured','white',?2,'pos','[\"a1a8\"]',1)", (&id,fen))?;
    capture_recall::create_introduction(&db, &id, "old-version")?;
    let original = capture_recall::get(&db, &id)?.unwrap();
    let route = crate::chess::Route { fen: fen.to_owned(), moves: vec!["a1a8".to_owned()] };
    let exercise = crate::full_line::PublishedExercise::from_source("exercise", &id, "new-version".into(), route)?;
    let tx = db.transaction()?;
    super::publish_game_line(&tx, "generated-game", 7, "a1a2", &exercise, &["a1a8".to_owned()], "Lesson")?;
    let current = capture_recall::get(&tx, &id)?.unwrap();
    assert_eq!(current.version, "new-version");
    assert_ne!(current.generation, original.generation);
    tx.commit()?;
    Ok(())
}

#[test]
fn ordinary_game_publication_does_not_read_capture_learning() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("ordinary-game.sqlite3");
    let db = Database::init(&path)?;
    crate::games::test_puzzle_game(&db, "game", None)?;
    let id = crate::catalog::game_publication_target(&db, "game", 7)?.as_str().to_owned();
    let route = crate::chess::Route { fen: "4k3/8/8/8/8/8/8/R6K w - - 0 1".into(), moves: vec!["a1a8".into()] };
    let exercise = crate::full_line::PublishedExercise::from_source("exercise", &id, "version".into(), route)?;
    drop(db);
    let mut db = Database::open(&path)?;
    db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
        AuthAction::Read { table_name, .. } | AuthAction::Insert { table_name }
        | AuthAction::Update { table_name, .. } | AuthAction::Delete { table_name }
            if matches!(table_name, "capture_recall" | "capture_recall_epoch" | "capture_recall_confirmed" | "capture_recall_address" | "capture_recall_issued" | "capture_recall_confirmed_issued") => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    let tx = db.transaction()?;
    super::publish_game_line(&tx, "game", 7, "a1a2", &exercise, &["a1a8".into()], "Lesson")?;
    tx.commit()?;
    assert!(crate::catalog::study_available(&db, &id)?);
    Ok(())
}

#[test]
fn saved_game_publication_uses_retained_catalog_address() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = Database::init(&tmp.path().join("retained-game.sqlite3"))?;
    crate::games::test_puzzle_game(&db, "game", Some("2026-12-06"))?;
    let card = "retained-noncanonical";
    let fen = "4k3/8/8/8/8/8/8/R6K w - - 0 1";
    let route = crate::chess::Route { fen: fen.into(), moves: vec!["a1a8".into()] };
    let old = crate::full_line::PublishedExercise::from_source("exercise", card, "old".into(), route.clone())?;
    let new = crate::full_line::PublishedExercise::from_source("exercise", card, "new".into(), route.clone())?
        .with_branches(vec![crate::full_line::Branch { moves: route.moves.clone(), endings: vec![], checkmate_finish: false }])?;
    db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured) VALUES(?1,'tactic','capture','white',?2,'position','[\"a1a8\"]',1)", (card,fen))?;
    db.execute("INSERT INTO tactics(id,name,route,game_id,game_ply) VALUES(?1,'old',?2,'game',7)", (card,serde_json::to_string(&route)?))?;
    let tx = db.transaction()?;
    crate::full_line_store::bind_existing_card(&tx, &old, card)?;
    let target = crate::catalog::verified_tactic_target(&tx, card, "old")?.unwrap();
    capture_recall::create_confirmation_verified(&tx, &target, 0, 3)?;
    let prior = capture_recall::get(&tx, card)?.unwrap();
    crate::queue_store::sync_capture_recall(&tx, &capture_recall::queue_availability(&prior), true)?;
    crate::game_tactic_publication::publish_saved_material(&tx, "game", 7, "a1a2", "Lesson", None, &new)?;
    let current = capture_recall::get(&tx, card)?.unwrap();
    assert_eq!(current.version, "new");
    assert_ne!(current.generation, prior.generation);
    assert_eq!(tx.query_row("SELECT played_day FROM game_puzzle_day WHERE card=?1", [card], |r| r.get::<_,String>(0))?, "2026-12-06");
    assert_eq!(crate::capture_recall_queue::get(&tx, card)?.unwrap().generation, current.generation);
    tx.commit()?;
    Ok(())
}

}

pub(crate) fn withdraw_game(tx: &Transaction<'_>, game: &str, ply: usize) -> Result<bool> {
    let card = crate::catalog::game_publication_target(tx, game, ply)?;
    apply(tx, card.as_str(), || crate::catalog::withdraw_game_material_at(tx, game, ply))
}
