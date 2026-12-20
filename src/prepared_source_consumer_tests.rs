//! Real source-Next checks against the prepared-plan boundary.
use anyhow::Result;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use crate::{chess, daily_store, db::Database, queue_store, review, study};

#[test]
fn games_next_with_missing_prepared_source_never_reads_live_candidates() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("games-source-authority.sqlite");
    let mut db = Database::init(&path)?;
    let now = chrono::Utc::now().timestamp();
    let day = daily_store::day_at(now)?;
    let fen = chess::fen(&chess::position("")?);
    db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers) VALUES('game','tactic','game','white',?1,'game',json_array('e2e4'))", [&fen])?;
    while !queue_store::seed_batch(&mut db)? {}
    db.execute("UPDATE prepared_queue SET tactic_source='games',game_played_day=?1,due_at=?2 WHERE card_id='game'", (&day,now-1))?;
    daily_store::prepare_test_day(&mut db, now)?;
    db.execute("UPDATE study_order_state SET basis=NULL", [])?;
    drop(db);
    let mut db = Database::open(&path)?;
    let forbidden = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = forbidden.clone();
    db.authorizer(Some(move |context: AuthContext<'_>| match context.action {
        AuthAction::Read { table_name:"prepared_queue", column_name:"game_played_day", .. } => {
            observed.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
            Authorization::Deny
        }
        _ => Authorization::Allow,
    }));
    let error = match review::next_requested(&mut db, (
        study::Next { after:None, dataset:None }, Some(queue_store::TacticSource::Games),
    )) {
        Ok(_) => anyhow::bail!("missing prepared source unexpectedly issued work"),
        Err(error) => error,
    };
    assert!(error.is::<daily_store::Preparing>());
    assert_eq!(forbidden.load(std::sync::atomic::Ordering::Relaxed),0,
        "A missing prepared source must not query live Games candidates");
    db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    Ok(())
}
