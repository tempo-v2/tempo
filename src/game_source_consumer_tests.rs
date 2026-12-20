//! Real Games-source Study consumer checks on disposable databases.
use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use crate::{chess,daily_store,db::Database,queue_store::{self,TacticSource},review,study::{Next,AnswerAction,AnswerIntentV1},study_store};

fn game_card(db:&rusqlite::Connection,id:&str,day:&str,due:Option<i64>)->Result<()> {
    let fen=chess::fen(&chess::position("")?);
    db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers,source_game_id,source_ply) VALUES(?1,'tactic',?1,'white',?2,?1,json_array('e2e4'),?1,0)",(id,fen))?;
    db.execute("INSERT INTO game_puzzle_day(card,played_day) VALUES(?1,?2)",(id,day))?;
    if let Some(due)=due { db.execute("INSERT INTO learning VALUES(?1,2.5,3.5,?2,?3)",(id,due-86400,due))?; }
    Ok(())
}

#[test]
fn games_next_uses_prepared_head_and_resumes_active_without_live_date_reads()->Result<()> {
    let dir=tempfile::tempdir()?;
    let path=dir.path().join("games-prepared.sqlite3");
    let mut db=Database::init(&path)?;
    let now=Utc::now().timestamp(); let day=daily_store::day_at(now)?;
    game_card(&db,"due",&day,Some(now-20))?;
    game_card(&db,"unseen",&day,None)?;
    while !queue_store::seed_batch(&mut db)? {}
    daily_store::prepare_test_day(&mut db,now)?;
    daily_store::order::prepare_test(&mut db,now)?; daily_store::order::prepare_test_sources(&mut db,now)?;
    let dataset=crate::db::dataset(&db)?; drop(db);
    let mut consumer=Database::open(&path)?;
    consumer.authorizer(Some(|ctx:AuthContext<'_>| match ctx.action {
        AuthAction::Read {table_name:"game_puzzle_day" | "games",..} => Authorization::Deny,
        _=>Authorization::Allow,
    }));
    let next=|| Next {after:None,dataset:Some(dataset.clone())};
    let first=review::next_requested(&mut consumer,(next(),Some(TacticSource::Games)))?.context("prepared due game")?;
    assert_eq!(study_store::test_attempt_card(&consumer,first.attempt)?,"due");
    let resumed=review::next_requested(&mut consumer,(next(),Some(TacticSource::Games)))?.context("active game resumes")?;
    assert_eq!(resumed.attempt,first.attempt);
    consumer.authorizer(None::<fn(AuthContext<'_>)->Authorization>);
    review::answer(&mut consumer,AnswerIntentV1 {dataset:dataset.clone(),attempt:first.attempt,action:AnswerAction::Play("e2e4".into())})?;
    daily_store::order::prepare_test(&mut consumer,now)?; daily_store::order::prepare_test_sources(&mut consumer,now)?;
    let second=review::next_requested(&mut consumer,(Next {after:Some(first.attempt),dataset:Some(dataset)},Some(TacticSource::Games)))?.context("prepared unseen game")?;
    assert_eq!(study_store::test_attempt_card(&consumer,second.attempt)?,"unseen");
    Ok(())
}

#[test]
fn failed_games_preparation_keeps_ordinary_study_available()->Result<()> {
    let dir=tempfile::tempdir()?; let mut db=Database::init(&dir.path().join("games-unavailable.sqlite3"))?;
    let now=Utc::now().timestamp(); let day=daily_store::day_at(now)?;
    game_card(&db,"held-game",&day,None)?;
    db.execute("INSERT INTO study_card_holds VALUES('held-game',?1)",[&day])?;
    let fen=chess::fen(&chess::position("")?);
    db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers) VALUES('ordinary','tactic','ordinary','white',?1,'ordinary',json_array('e2e4'))",[fen])?;
    db.execute("INSERT INTO learning VALUES('ordinary',2.5,3.5,?1,?2)",(now-172800,now-86400))?;
    while !queue_store::seed_batch(&mut db)? {}
    daily_store::prepare_test_day(&mut db,now)?; daily_store::order::prepare_test(&mut db,now)?; daily_store::order::prepare_test_sources(&mut db,now)?;
    db.execute("UPDATE queue_games_window_state SET head=NULL,scan_pending=1 WHERE singleton=1",[])?;
    let dataset=crate::db::dataset(&db)?;
    let selected=review::next(&mut db,Next {after:None,dataset:Some(dataset)})?.context("ordinary work must survive unavailable Games preparation")?;
    assert_eq!(study_store::test_attempt_card(&db,selected.attempt)?,"ordinary");
    Ok(())
}

#[test]
fn missing_games_head_returns_preparing_without_scanning_live_game_dates()->Result<()> {
    let dir=tempfile::tempdir()?; let path=dir.path().join("games-missing-head.sqlite3");
    let mut db=Database::init(&path)?; let now=Utc::now().timestamp(); let day=daily_store::day_at(now)?;
    game_card(&db,"unseen",&day,None)?;
    while !queue_store::seed_batch(&mut db)? {}
    daily_store::prepare_test_day(&mut db,now)?; daily_store::order::prepare_test(&mut db,now)?; daily_store::order::prepare_test_sources(&mut db,now)?;
    db.execute("UPDATE queue_games_window_state SET head=NULL,scan_pending=1 WHERE singleton=1",[])?;
    let dataset=crate::db::dataset(&db)?; drop(db);
    let mut consumer=Database::open(&path)?;
    consumer.authorizer(Some(|ctx:AuthContext<'_>| match ctx.action {
        AuthAction::Read {table_name:"prepared_queue",column_name:"game_played_day",..} => Authorization::Deny,
        AuthAction::Read {table_name:"game_puzzle_day" | "games",..} => Authorization::Deny,
        _=>Authorization::Allow,
    }));
    let result=review::next_requested(&mut consumer,(Next {after:None,dataset:Some(dataset)},Some(TacticSource::Games)));
    let error=result.err().context("missing Games head must report preparing")?;
    assert!(error.is::<daily_store::Preparing>(),"missing head must not fall back to live source scan: {error:#}");
    Ok(())
}

#[test]
fn crossed_future_due_fences_unseen_until_new_head_is_prepared()->Result<()> {
    let dir=tempfile::tempdir()?; let mut db=Database::init(&dir.path().join("games-future.sqlite3"))?;
    let now=Utc::now().timestamp(); let day=daily_store::day_at(now)?;
    game_card(&db,"future",&day,Some(now+3600))?;
    game_card(&db,"unseen",&day,None)?;
    while !queue_store::seed_batch(&mut db)? {}
    daily_store::prepare_test_day(&mut db,now)?; daily_store::order::prepare_test(&mut db,now)?; daily_store::order::prepare_test_sources(&mut db,now)?;
    let dataset=crate::db::dataset(&db)?;
    // Simulate passage across the saved wake instant without wall-clock sleep.
    db.execute("UPDATE queue_games_window_state SET next_due=?1 WHERE singleton=1",[now-1])?;
    let request=|| Next {after:None,dataset:Some(dataset.clone())};
    let error=review::next_requested(&mut db,(request(),Some(TacticSource::Games))).err().context("crossed due must fence old head")?;
    assert!(error.is::<daily_store::Preparing>(),"unexpected error: {error:#}");
    db.execute("UPDATE learning SET due_at=?2 WHERE card_id=?1",("future",now-1))?;
    daily_store::prepare_test_day(&mut db,now)?; daily_store::order::prepare_test(&mut db,now)?; daily_store::order::prepare_test_sources(&mut db,now)?;
    let selected=review::next_requested(&mut db,(request(),Some(TacticSource::Games)))?.context("crossed due is prepared")?;
    assert_eq!(study_store::test_attempt_card(&db,selected.attempt)?,"future");
    Ok(())
}
