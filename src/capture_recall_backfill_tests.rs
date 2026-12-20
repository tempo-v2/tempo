use anyhow::Result;
use crate::{capture_recall::{self, Phase}, capture_recall_backfill, db::Database};
use rusqlite::Connection;

fn card(db: &Connection, id: &str, published: bool, retired: bool) -> Result<()> {
    db.execute(
        "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured,retired)
         VALUES(?1,'tactic',?1,'white','start',?1,'[]',1,?2)", (id, retired),
    )?;
    if published { publish(db, id)?; }
    Ok(())
}

fn publish(db: &Connection, id: &str) -> Result<()> {
    db.execute("INSERT INTO lichess_versions(puzzle,version,fen,moves) VALUES(?1,'v1','start','[]')", [id])?;
    db.execute("INSERT INTO lichess_cards(puzzle,version,card) VALUES(?1,'v1',?1)", [id])?;
    Ok(())
}

#[test]
fn backfill_pages_preserve_history_and_defer_unavailable_addresses() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("capture-backfill.sqlite3");
    let mut db = Database::init(&path)?;
    for (id, published, retired) in [("a",true,false),("b",true,false), ("c",false,false),
        ("d",true,true),("e",true,false)] {
        card(&db,id,published,retired)?;
    }
    db.execute("INSERT INTO learning VALUES('a',2.5,3.5,100,200)", [])?;
    db.execute("INSERT INTO study_card_holds VALUES('b',NULL)", [])?;
    let before: (f64,f64,i64,i64) = db.query_row(
        "SELECT stability,difficulty,last_at,due_at FROM learning WHERE card_id='a'", [],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
    )?;
    let tx = db.transaction()?;
    let first = capture_recall_backfill::turn(&tx)?;
    assert_eq!((first.examined, first.scan_done, first.deferred), (4,false,2));
    assert_eq!(first.covered.len(), 2);
    tx.commit()?;
    assert_eq!(capture_recall::get(&db,"a")?.unwrap().phase,Phase::Confirmation);
    assert_eq!(capture_recall::get(&db,"b")?.unwrap().phase,Phase::Introduction);
    assert!(capture_recall::get(&db,"c")?.is_none());
    assert!(capture_recall::get(&db,"d")?.is_none());
    drop(db);
    let mut db = Database::open(&path)?;
    let tx = db.transaction()?;
    let second = capture_recall_backfill::turn(&tx)?;
    assert_eq!((second.examined,second.scan_done,second.deferred),(1,true,0));
    tx.commit()?;
    let after: (f64,f64,i64,i64) = db.query_row(
        "SELECT stability,difficulty,last_at,due_at FROM learning WHERE card_id='a'", [],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
    )?;
    assert_eq!(before,after);
    assert_eq!(db.query_row("SELECT count(*) FROM learning", [], |r| r.get::<_,i64>(0))?, 1);
    assert_eq!(db.query_row("SELECT count(*) FROM attempts", [], |r| r.get::<_,i64>(0))?, 0);
    assert_eq!(db.query_row("SELECT count(*) FROM study_card_holds WHERE card='b'", [], |r| r.get::<_,i64>(0))?,1);
    publish(&db,"c")?;
    let tx = db.transaction()?;
    let retry = capture_recall_backfill::turn(&tx)?;
    assert_eq!((retry.examined,retry.deferred),(1,0));
    assert!(retry.covered.iter().any(|item| item.card=="c"));
    tx.commit()?;
    assert_eq!(capture_recall::get(&db,"c")?.unwrap().phase, Phase::Introduction);
    let before_idle = db.total_changes();
    let idle = capture_recall_backfill::turn(&db)?;
    assert_eq!(idle.examined, 0);
    assert_eq!(db.total_changes(), before_idle);
    let tx = db.transaction()?;
    assert_eq!(crate::publication_composition::restore_card(&tx, "d")?, 1);
    tx.commit()?;
    let resumed = capture_recall_backfill::turn(&db)?;
    assert!(resumed.covered.iter().any(|item| item.card == "d"));
    Ok(())
}

#[test]
fn rollback_keeps_cursor_and_obligations_unchanged() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = Database::init(&tmp.path().join("rollback.sqlite3"))?;
    card(&db,"x",true,false)?;
    let tx = db.transaction()?;
    let first = capture_recall_backfill::turn(&tx)?;
    assert_eq!(first.covered.len(),1);
    tx.rollback()?;
    assert!(capture_recall::get(&db,"x")?.is_none());
    let tx = db.transaction()?;
    let repeated = capture_recall_backfill::turn(&tx)?;
    assert_eq!(repeated.covered.len(),1);
    assert_eq!(repeated.covered[0].card,"x");
    tx.commit()?;
    Ok(())
}

#[test]
fn republished_capture_replaces_only_the_old_obligation() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = Database::init(&tmp.path().join("republished.sqlite3"))?;
    card(&db, "x", true, false)?;
    db.execute("INSERT INTO learning VALUES('x',2.5,3.5,100,200)", [])?;
    let tx = db.transaction()?;
    let first = capture_recall_backfill::turn(&tx)?;
    let old = first.covered[0].clone();
    crate::queue_store::sync_capture_recall(&tx, &capture_recall::queue_availability(&old), true)?;
    tx.execute("INSERT INTO attempts(card_id) VALUES('x')", [])?;
    let attempt = tx.last_insert_rowid();
    capture_recall::bind_issued(&tx, attempt, &old)?;
    tx.execute("INSERT INTO lichess_versions(puzzle,version,fen,moves) VALUES('x','v2','start','[]')", [])?;
    tx.execute("UPDATE lichess_cards SET version='v2' WHERE card='x'", [])?;
    capture_recall::require_publication_intake(&tx, "x")?;
    tx.commit()?;
    let tx = db.transaction()?;
    let next = capture_recall_backfill::turn(&tx)?;
    let new = next.covered[0].clone();
    crate::queue_store::sync_capture_recall(&tx, &capture_recall::queue_availability(&new), true)?;
    assert_eq!(new.version, "v2");
    assert_eq!(new.phase, Phase::Confirmation);
    assert_ne!(new.generation, old.generation);
    assert!(!capture_recall::complete(&tx, &old)?);
    assert_eq!(capture_recall::issued(&tx, attempt)?.unwrap().0, old.generation);
    assert_eq!(tx.query_row("SELECT due_at FROM learning WHERE card_id='x'", [], |r| r.get::<_,i64>(0))?, 200);
    tx.commit()?;
    Ok(())
}

#[test]
fn confirmed_same_version_is_not_reintroduced_by_intake_retry() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = Database::init(&tmp.path().join("confirmed-retry.sqlite3"))?;
    card(&db, "x", true, false)?;
    db.execute("INSERT INTO learning VALUES('x',2.5,3.5,100,200)", [])?;
    let tx = db.transaction()?;
    let first = capture_recall_backfill::turn(&tx)?;
    let obligation = &first.covered[0];
    crate::queue_store::sync_capture_recall(&tx, &capture_recall::queue_availability(obligation), true)?;
    assert!(capture_recall::complete(&tx, obligation)?);
    crate::queue_store::suspend_publication(&tx, "x")?;
    capture_recall::require_publication_intake(&tx, "x")?;
    tx.commit()?;
    let tx = db.transaction()?;
    let retry = capture_recall_backfill::turn(&tx)?;
    assert_eq!(retry.examined, 1);
    assert!(retry.covered.is_empty());
    assert_eq!(retry.confirmed.len(), 1);
    for (card, version, generation) in &retry.confirmed {
        crate::queue_store::resume_confirmed_publication(&tx, card, version, *generation)?;
    }
    assert!(tx.query_row("SELECT EXISTS(SELECT 1 FROM queue_capture_recall_coverage WHERE card='x' AND version='v1')", [], |r| r.get::<_,bool>(0))?);
    assert!(capture_recall::get(&tx, "x")?.is_none());
    assert!(capture_recall::confirmed(&tx, "x", "v1")?);
    tx.commit()?;
    Ok(())
}

#[test]
fn intake_lanes_rotate_with_continuous_addressed_work() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = Database::init(&tmp.path().join("intake-fairness.sqlite3"))?;
    for index in 1..=12 {
        let id = format!("card-{index:02}");
        card(&db, &id, true, false)?;
        capture_recall::require_intake(&db, index, &id)?;
        capture_recall::require_publication_intake(&db, &id)?;
    }
    for _ in 0..3 {
        let tx = db.transaction()?;
        let turn = capture_recall_backfill::turn(&tx)?;
        assert!(turn.examined > 0);
        tx.commit()?;
    }
    assert_eq!(db.query_row("SELECT count(*) FROM capture_recall_required_intake", [], |r| r.get::<_,i64>(0))?, 8);
    assert_eq!(db.query_row("SELECT count(*) FROM capture_recall_publication_intake", [], |r| r.get::<_,i64>(0))?, 8);
    assert!(!db.query_row("SELECT cursor FROM capture_recall_backfill_state WHERE singleton=1", [], |r| r.get::<_,String>(0))?.is_empty(), "historical scan cannot starve behind accepted commands");
    Ok(())
}

#[test]
fn solved_intent_sleeps_when_retired_and_resumes_on_publication() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = Database::init(&tmp.path().join("dormant.sqlite3"))?;
    card(&db, "x", true, true)?;
    db.execute("UPDATE capture_recall_backfill_state SET scan_done=1 WHERE singleton=1", [])?;
    capture_recall::require_solved_intake(&db, 123, "x", "v1", 0, 3)?;
    crate::queue_store::track_capture_intake(&db, 123)?;
    capture_recall_backfill::turn(&db)?;
    let basis = crate::opening_retry::completion_basis(&db)?;
    crate::opening_retry::completed(&db, "while-inactive")?;
    assert_eq!(crate::opening_retry::completion_basis(&db)?, basis);
    assert_eq!(capture_recall::intake_status(&db)?, capture_recall::IntakeStatus::Complete);
    capture_recall_backfill::turn(&db)?; // Settle the bounded scheduling rotation.
    let before = db.total_changes();
    capture_recall_backfill::turn(&db)?;
    assert_eq!(db.total_changes(), before);
    let tx = db.transaction()?;
    assert_eq!(crate::publication_composition::restore_card(&tx, "x")?, 1);
    tx.commit()?;
    crate::opening_retry::completed(&db, "before-wakeup")?;
    assert_eq!(crate::opening_retry::completion_basis(&db)?, basis);
    for _ in 0..3 { capture_recall_backfill::turn(&db)?; }
    let work = capture_recall::get(&db, "x")?.unwrap();
    assert_eq!(work.phase, Phase::Confirmation);
    assert_eq!((work.after_completion, work.required), (0,3));
    Ok(())
}

#[test]
fn solved_intake_rejects_partial_or_out_of_range_facts_atomically() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = Database::init(&tmp.path().join("intake-constraints.sqlite3"))?;
    for sql in [
        "INSERT INTO capture_recall_required_intake(attempt,card,version) VALUES(1,'x','v1')",
        "INSERT INTO capture_recall_required_intake(attempt,card,version,basis,required,generation) VALUES(1,'x','v1',0,2,0)",
        "INSERT INTO capture_recall_required_intake(attempt,card,version,basis,required,generation) VALUES(1,'x','v1',-1,3,0)",
    ] { assert!(db.execute(sql, []).is_err()); }
    assert_eq!(db.query_row("SELECT count(*) FROM capture_recall_required_intake", [], |r| r.get::<_,i64>(0))?, 0);
    capture_recall::require_solved_intake(&db, 1, "x", "v1", 0, 3)?;
    assert!(capture_recall::require_solved_intake(&db, 1, "x", "v1", 0, 3).is_err());
    assert_eq!(db.query_row("SELECT count(*) FROM capture_recall_required_intake", [], |r| r.get::<_,i64>(0))?, 1);
    Ok(())
}

#[test]
fn superseded_solved_intents_do_not_starve_other_intake() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = Database::init(&tmp.path().join("superseded.sqlite3"))?;
    db.execute("UPDATE capture_recall_backfill_state SET scan_done=1 WHERE singleton=1", [])?;
    for n in 0..5 {
        let id = format!("stale-{n}");
        card(&db, &id, true, false)?;
        capture_recall::require_solved_intake(&db, n+1, &id, "old", 0, 3)?;
        capture_recall::require_publication_intake(&db, &id)?;
    }
    card(&db, "later", true, false)?;
    capture_recall::require_solved_intake(&db, 6, "later", "v1", 0, 3)?;
    for _ in 0..8 { capture_recall_backfill::turn(&db)?; }
    assert_eq!(db.query_row("SELECT count(*) FROM capture_recall_required_intake", [], |r| r.get::<_,i64>(0))?, 0);
    assert_eq!(capture_recall::get(&db, "later")?.unwrap().phase, Phase::Confirmation);
    for n in 0..5 { assert_eq!(capture_recall::get(&db, &format!("stale-{n}"))?.unwrap().version, "v1"); }
    Ok(())
}

#[test]
fn astra_replaced_solved_intent_makes_progress() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = Database::init(&tmp.path().join("intake.sqlite3"))?;
    card(&db,"x",true,false)?;
    db.execute("UPDATE capture_recall_backfill_state SET scan_done=1",[])?;
    capture_recall::require_solved_intake(&db, 123, "x", "v1", 0, 3)?;
    db.execute("INSERT INTO lichess_versions(puzzle,version,fen,moves) VALUES('x','v2','start','[]')", [])?;
    db.execute("UPDATE lichess_cards SET version='v2' WHERE card='x'", [])?;
    capture_recall::require_publication_intake(&db,"x")?;
    for _ in 0..24 {
        let tx=db.transaction()?;
        let _=capture_recall_backfill::turn(&tx)?;
        tx.commit()?;
    }
    let state:(i64,i64)=db.query_row("SELECT (SELECT count(*) FROM capture_recall_required_intake),(SELECT count(*) FROM capture_recall_publication_intake)", [], |r|Ok((r.get(0)?,r.get(1)?)))?;
    assert_eq!((capture_recall::get(&db,"x")?.map(|o|o.version),state), (Some("v2".into()),(0,0)));
    Ok(())
}

#[test]
fn astra_accepted_intake_survives_scan_cursor_failure() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    let tmp=tempfile::tempdir()?;
    let db=Database::init(&tmp.path().join("cursor.sqlite3"))?;
    card(&db,"x",true,false)?;
    capture_recall::require_solved_intake(&db,123,"x","v1",0,3)?;
    db.authorizer(Some(|ctx:AuthContext<'_>|match ctx.action {
        AuthAction::Read {table_name:"capture_recall_backfill_state",column_name:"cursor"}=>Authorization::Deny,
        _=>Authorization::Allow
    }));
    let result=capture_recall_backfill::turn(&db);
    assert!(capture_recall::get(&db,"x")?.is_some(),"addressed work blocked by historical cursor: {result:?}");
    Ok(())
}

#[test]
fn unresolved_active_publication_sleeps_without_writes_until_new_publication() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = Database::init(&tmp.path().join("unresolved.sqlite3"))?;
    db.execute("INSERT INTO tactics(id,name,route) VALUES('x','x','')", [])?;
    card(&db, "x", false, false)?;
    db.execute("UPDATE capture_recall_backfill_state SET scan_done=1", [])?;
    capture_recall::require_solved_intake(&db, 901, "x", "v1", 0, 3)?;
    capture_recall::require_publication_intake(&db, "x")?;
    for _ in 0..8 { capture_recall_backfill::turn(&db)?; }
    assert_eq!(capture_recall::intake_status(&db)?, capture_recall::IntakeStatus::Pending);
    let before = db.total_changes();
    for _ in 0..4 { capture_recall_backfill::turn(&db)?; }
    assert_eq!(db.total_changes(), before);
    let tx = db.transaction()?;
    crate::publication_composition::retire_authored_tactic(&tx, "x")?;
    tx.commit()?;
    for _ in 0..6 { capture_recall_backfill::turn(&db)?; }
    assert_eq!(capture_recall::intake_status(&db)?, capture_recall::IntakeStatus::Complete);
    let before = db.total_changes();
    for _ in 0..4 { capture_recall_backfill::turn(&db)?; }
    assert_eq!(db.total_changes(), before);
    let tx = db.transaction()?;
    crate::publication_composition::restore_card(&tx, "x")?;
    tx.commit()?;
    publish(&db, "x")?;
    capture_recall::require_publication_intake(&db, "x")?;
    for _ in 0..6 { capture_recall_backfill::turn(&db)?; }
    assert_eq!(capture_recall::get(&db, "x")?.unwrap().phase, Phase::Confirmation);
    Ok(())
}

#[test]
fn failed_mid_scan_does_not_block_accepted_intake() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    let tmp = tempfile::tempdir()?;
    let db = Database::init(&tmp.path().join("scan-failure.sqlite3"))?;
    card(&db, "a-unavailable", false, false)?;
    for n in 0..4 {
        let id = format!("required-{n}");
        card(&db, &id, true, false)?;
        capture_recall::require_solved_intake(&db, n+1, &id, "v1", 0, 3)?;
    }
    db.execute("UPDATE capture_recall_intake_scheduler SET next_lane=2", [])?;
    db.authorizer(Some(|ctx:AuthContext<'_>| match ctx.action {
        AuthAction::Insert { table_name } if table_name == "capture_recall_backfill_pending" => Authorization::Deny,
        _ => Authorization::Allow,
    }));
    let result = capture_recall_backfill::turn(&db)?;
    assert_eq!(result.covered.len(), 4);
    assert_eq!(db.query_row("SELECT count(*) FROM capture_recall_required_intake", [], |r| r.get::<_,i64>(0))?, 0);
    assert_eq!(db.query_row("SELECT cursor FROM capture_recall_backfill_state", [], |r| r.get::<_,String>(0))?, "");
    Ok(())
}

#[test]
fn one_new_required_receipt_per_turn_does_not_starve_historical_scan() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = Database::init(&tmp.path().join("arrival-fairness.sqlite3"))?;
    card(&db, "a-history", true, false)?;
    for n in 0..8 {
        let id = format!("receipt-{n}");
        card(&db, &id, true, false)?;
        db.execute("UPDATE cards SET tactic_captured=0 WHERE id=?1", [&id])?;
        capture_recall::require_solved_intake(&db, n+1, &id, "v1", 0, 3)?;
        capture_recall_backfill::turn(&db)?;
    }
    assert!(capture_recall::get(&db, "a-history")?.is_some());
    Ok(())
}
