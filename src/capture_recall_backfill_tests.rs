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
    assert_eq!((retry.examined,retry.deferred),(2,1));
    assert!(retry.covered.iter().any(|item| item.card=="c"));
    tx.commit()?;
    assert_eq!(capture_recall::get(&db,"c")?.unwrap().phase, Phase::Introduction);
    let tx = db.transaction()?;
    let retry_again = capture_recall_backfill::turn(&tx)?;
    assert_eq!((retry_again.examined,retry_again.deferred),(1,1));
    tx.commit()?;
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
