//! Learning persistence and the explicit global rescheduling operation.
use crate::learning::{self, Retention};
use anyhow::{Result, ensure};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

// Explicit administrative operation; reject atomically rather than holding
// the interactive writer indefinitely. No catalog or Study history is read.
const BATCH_ROWS: usize = 256;
pub(crate) const LIVE_BUDGET: Duration = Duration::from_millis(750);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    dataset: String,
    revision: i64,
    retention_percent: Retention,
}

#[derive(Debug)]
pub(crate) enum SettingsConflict {
    Dataset,
    Revision,
}

impl SettingsConflict {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Dataset => "learning_settings_dataset_changed",
            Self::Revision => "learning_settings_conflict",
        }
    }
}

impl std::fmt::Display for SettingsConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dataset => f.write_str("Dataset changed; reload retention setting."),
            Self::Revision => f.write_str("Retention setting changed; reload before saving."),
        }
    }
}
impl std::error::Error for SettingsConflict {}

pub(crate) fn retention(db: &Connection) -> Result<Retention> {
    let percent = db.query_row("SELECT retention_percent FROM learning_settings WHERE singleton=1", [], |r| r.get::<_,u8>(0))?;
    Retention::try_from(percent).map_err(anyhow::Error::msg)
}

pub(crate) fn settings(db: &Connection) -> Result<Settings> {
    Ok(Settings {
        dataset: crate::db::dataset(db)?,
        revision: db.query_row("SELECT revision FROM learning_settings WHERE singleton=1", [], |r| r.get(0))?,
        retention_percent: retention(db)?,
    })
}

pub(crate) fn save(db: &Connection, input: Settings, deadline: Instant) -> Result<(Settings, bool)> {
    let saved = settings(db)?;
    ensure!(input.dataset == saved.dataset, SettingsConflict::Dataset);
    // An identical replay is harmless; a stale different save cannot revert a newer value.
    if input.retention_percent == saved.retention_percent { return Ok((saved,false)); }
    ensure!(input.revision == saved.revision, SettingsConflict::Revision);
    reschedule(db, input.retention_percent, Some(deadline))?;
    db.execute("UPDATE learning_settings SET retention_percent=?1,revision=revision+1 WHERE singleton=1", [u8::from(input.retention_percent)])?;
    ensure!(Instant::now() < deadline, "Rescheduling exceeded its budget; no changes were saved.");
    Ok((settings(db)?, true))
}

pub(crate) fn migrate(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("learning_settings.sql"))?;
    db.execute_batch(include_str!("learning_assessment_revision.sql"))?;
    reschedule(db, retention(db)?, None)
}

fn reschedule(db: &Connection, retention: Retention, deadline: Option<Instant>) -> Result<()> {
    let mut first = db.prepare("SELECT card_id,stability,last_at,due_at FROM learning ORDER BY card_id LIMIT ?1")?;
    let mut following = db.prepare("SELECT card_id,stability,last_at,due_at FROM learning WHERE card_id>?1 ORDER BY card_id LIMIT ?2")?;
    let mut update = db.prepare("UPDATE learning SET due_at=?2 WHERE card_id=?1")?;
    let mut after = None::<String>;
    loop {
        ensure!(deadline.is_none_or(|d| Instant::now() < d), "Rescheduling exceeded its budget; no changes were saved.");
        let read_row = |r: &rusqlite::Row<'_>| {
            Ok((r.get::<_,String>(0)?,r.get::<_,f32>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?))
        };
        let rows = match &after {
            Some(card) => following.query_map((card, BATCH_ROWS), read_row)?.collect::<rusqlite::Result<Vec<_>>>()?,
            None => first.query_map([BATCH_ROWS], read_row)?.collect::<rusqlite::Result<Vec<_>>>()?,
        };
        for (card, stability, last, old_due) in &rows {
            ensure!(deadline.is_none_or(|d| Instant::now() < d), "Rescheduling exceeded its budget; no changes were saved.");
            let due = learning::due_at(*stability, *last, retention)?;
            if due != *old_due { update.execute((card,due))?; }
        }
        if rows.len() < BATCH_ROWS { break; }
        after = rows.last().map(|row| row.0.clone());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Database, queue_store, review, study, writer::Writer};
    use rusqlite::params;

    fn card(db: &Connection, id: &str, captured: bool, now: i64) -> Result<()> {
        let fen = crate::chess::fen(&crate::chess::position("")?);
        db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
            VALUES(?1,'tactic',?1,'white',?2,?1,'[\"e2e4\"]',?3)", (id,fen,captured))?;
        db.execute("INSERT INTO learning VALUES(?1,10.0,3.0,?2,?3)", params![id,now-5*86400,now+5*86400])?;
        Ok(())
    }

    #[tokio::test]
    async fn settings_change_reschedules_both_sources_and_real_next_uses_new_due_basis() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("retention.sqlite");
        let mut db = Database::init(&path)?;
        let now = chrono::Utc::now().timestamp();
        card(&db,"a",false,now)?;
        card(&db,"b",true,now)?;
        while !queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_test_day(&mut db,now)?;
        let basis: i64 = db.query_row("SELECT high_water FROM daily_day", [], |r|r.get(0))?;
        let before = settings(&db)?;
        assert_eq!(u8::from(before.retention_percent),97);
        let writer = Writer::start(db,None)?;
        let command = crate::db::interactive::commands::save_learning_settings(writer.clone());
        let mut change = before.clone();
        change.retention_percent = Retention::try_from(99).unwrap();
        let accepted = command.execute(change.clone()).await?;
        assert_eq!(accepted.revision, before.revision + 1);
        assert_eq!(command.execute(change).await?.revision,accepted.revision);
        let mut stale = before.clone();
        stale.retention_percent = Retention::try_from(90).unwrap();
        assert!(command.execute(stale).await.is_err());
        writer.foreground(move |db| {
            assert_eq!(settings(db)?.retention_percent,accepted.retention_percent);
            assert_eq!(db.query_row("SELECT high_water FROM daily_day",[],|r|r.get::<_,i64>(0))?,basis);
            let expected = learning::due_at(10.0,now-5*86400,accepted.retention_percent)?;
            assert_eq!(db.query_row("SELECT count(*) FROM learning WHERE stability=10 AND difficulty=3 AND last_at=?1 AND due_at=?2", (now-5*86400,expected),|r|r.get::<_,i64>(0))?,2);
            assert_eq!(db.query_row("SELECT count(*) FROM attempts",[],|r|r.get::<_,i64>(0))?,0);
            // Controlled negative probe: withholding the new schedule watermark
            // makes the former frozen plan miss both newly due reviews. Restore
            // the owner projection and exercise the actual Next consumer.
            let watermark: i64 = db.query_row("SELECT sequence FROM review_schedule_rebase",[],|r|r.get(0))?;
            assert!(watermark > basis);
            db.execute("DELETE FROM review_schedule_rebase", [])?;
            crate::daily_store::prepare_test_day(db,now)?;
            let missing: i64 = db.query_row("SELECT count(*) FROM daily_due d JOIN daily_day y ON y.day=d.day AND y.due_head=d.generation",[],|r|r.get(0))?;
            assert_eq!(missing,0);
            queue_store::review_schedule_changed(db)?;
            crate::daily_store::prepare_test_day(db,now)?;
            let published: i64 = db.query_row("SELECT count(*) FROM daily_due d JOIN daily_day y ON y.day=d.day AND y.due_head=d.generation WHERE d.card_id IN ('a','b')",[],|r|r.get(0))?;
            assert_eq!(published,2);
            let next = review::next_at(db,study::Next{after:None,dataset:Some(accepted.dataset.clone())},now)?.expect("newly due review must issue today");
            let chosen = crate::study_store::test_attempt_card(db,next.attempt)?;
            let result = review::answer(db,study::AnswerIntentV1{attempt:next.attempt,dataset:accepted.dataset.clone(),action:study::AnswerAction::Play("e2e4".into())})?;
            assert_eq!(serde_json::to_value(result)?["rating"],"Good");
            let prior = crate::db::prior_review(db,&chosen)?.unwrap();
            let actual_due: i64 = db.query_row("SELECT due_at FROM learning WHERE card_id=?1",[chosen],|r|r.get(0))?;
            assert_eq!(actual_due,learning::due_at(prior.stability,prior.last_at,accepted.retention_percent)?);
            Ok(())
        }).await?;
        Ok(())
    }

    #[tokio::test]
    async fn settings_reschedule_more_than_ten_thousand_cards_and_rollback_on_timeout() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("large-retention.sqlite");
        let mut db = Database::init(&path)?;
        let now = chrono::Utc::now().timestamp();
        crate::daily_store::prepare_test_day(&mut db,now)?;
        let fen = crate::chess::fen(&crate::chess::position("")?);
        db.execute("WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<10001)
            INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                SELECT printf('card-%05d',n),'tactic','fixture','white',?1,printf('pos-%05d',n),'[]' FROM ids", [&fen])?;
        db.execute("INSERT INTO learning SELECT id,10.0,3.0,?1,?2 FROM cards", (now,now+86400))?;
        let saved = settings(&db)?;
        let writer = Writer::start(db,None)?;
        let command = crate::db::interactive::commands::save_learning_settings(writer.clone());
        let mut change = saved.clone();
        change.retention_percent = Retention::try_from(90).unwrap();
        let started = Instant::now();
        let accepted = command.execute(change).await?;
        eprintln!("Rescheduled 10001 reviewed cards in {:?}", started.elapsed());
        let expected = learning::due_at(10.,now,accepted.retention_percent)?;
        let revision = accepted.revision;
        let watermark = writer.foreground(move |db| {
            assert_eq!(db.query_row("SELECT count(*) FROM learning WHERE due_at=?1 AND last_at=?2 AND stability=10 AND difficulty=3", (expected,now), |r|r.get::<_,i64>(0))?,10001);
            // The earlier indexed rows are updated before the slow row stalls.
            // SQLite's progress interrupt must roll the whole command back.
            db.execute_batch("CREATE TEMP TRIGGER slow_schedule BEFORE UPDATE OF due_at ON learning
                WHEN new.card_id='card-00257' BEGIN
                  SELECT (WITH RECURSIVE slow(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM slow WHERE n<1000000000) SELECT sum(n) FROM slow);
                END;")?;
            Ok(db.query_row("SELECT sequence FROM review_schedule_rebase",[],|r|r.get::<_,i64>(0))?)
        }).await?;
        let mut rejected = accepted;
        rejected.retention_percent = Retention::try_from(99).unwrap();
        let failure = command.execute(rejected).await.unwrap_err();
        assert!(failure.downcast_ref::<crate::writer::Unavailable>().is_some(), "{failure:#}");
        writer.foreground(move |db| {
            assert_eq!(settings(db)?.revision,revision);
            assert_eq!(db.query_row("SELECT sequence FROM review_schedule_rebase",[],|r|r.get::<_,i64>(0))?,watermark);
            assert_eq!(u8::from(settings(db)?.retention_percent),90);
            assert_eq!(db.query_row("SELECT count(*) FROM learning WHERE due_at=?1 AND last_at=?2 AND stability=10 AND difficulty=3", (expected,now), |r|r.get::<_,i64>(0))?,10001);
            Ok(())
        }).await?;
        Ok(())
    }

    #[test]
    fn schema_107_reschedules_existing_memory_without_changing_last_review() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("pred.sqlite");
        let now = chrono::Utc::now().timestamp();
        let db=Database::predecessor(&path,107)?;
        card(&db,"a",false,now)?;
        card(&db,"b",true,now)?;
        db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers,repertoire_id,answer_version)
            VALUES('o','opening','Opening','white','fixture','o','[]','book','v1')", [])?;
        db.execute("INSERT INTO learning VALUES('o',10.0,3.0,?1,?2)", (now-5*86400,now+5*86400))?;
        let basis=crate::opening_learning_store::basis(&db,"o")?;
        drop(db);
        Database::migrate_games(&path)?;
        Database::migrate_games(&path)?;
        let db=Database::init(&path)?;
        let target=retention(&db)?;
        assert_eq!(u8::from(target),97);
        let due=learning::due_at(10.,now-5*86400,target)?;
        assert_eq!(db.query_row("SELECT count(*) FROM learning WHERE stability=10 AND difficulty=3 AND last_at=?1 AND due_at=?2",(now-5*86400,due),|r|r.get::<_,i64>(0))?,3);
        assert_eq!(crate::opening_learning_store::basis(&db,"o")?,basis);
        db.execute("UPDATE learning SET last_at=last_at+1 WHERE card_id='o'", [])?;
        assert_ne!(crate::opening_learning_store::basis(&db,"o")?,basis);
        assert_eq!(db.query_row("SELECT count(*) FROM attempts",[],|r|r.get::<_,i64>(0))?,0);
        Ok(())
    }
}
