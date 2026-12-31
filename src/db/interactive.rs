//! Named interactive queries use the existing read-only slots and budgets.
use crate::{optional_read, writer::Writer};
use anyhow::Result;
use rusqlite::Connection;
use serde::Serialize;
use std::path::PathBuf;

pub(crate) mod commands;
pub(crate) mod practice;
pub(crate) mod move_glyphs;
pub(crate) mod opening_authoring;
pub(crate) mod opening_reads;
pub(crate) mod position_notes;
pub(crate) mod queries;
pub(crate) mod study;
pub(crate) mod tactic_explanation;
pub(crate) mod tactic_feedback;

pub(crate) struct Query<Input, Output> {
    database: PathBuf,
    slot: optional_read::Reader,
    read: fn(&mut Connection, Input) -> Result<Output>,
}

impl<Input: Send + 'static, Output: Serialize + 'static> Query<Input, Output> {
    pub(crate) async fn execute(&self, input: Input) -> Result<Vec<u8>> {
        let read = self.read;
        optional_read::read(self.slot, self.database.clone(), move |db| read(db, input)).await
    }
}

pub(crate) struct Command<Input, Output> {
    writer: Writer,
    apply: fn(&mut Connection, Input) -> Result<Output>,
}

impl<Input: Send + 'static, Output: Send + 'static> Command<Input, Output> {
    pub(crate) async fn execute_before(
        &self,
        input: Input,
        deadline: std::time::Instant,
    ) -> Result<Output> {
        let apply = self.apply;
        self.writer
            .foreground_until(deadline, move |db| apply(db, input))
            .await
    }

    pub(crate) async fn execute(&self, input: Input) -> Result<Output> {
        let apply = self.apply;
        self.writer.foreground(move |db| apply(db, input)).await
    }
}

pub(crate) struct StudyCommand<Input, Output> {
    writer: Writer,
    apply: fn(&mut Connection, Input) -> Result<Output>,
}

impl<Input: Send + 'static, Output: Send + 'static> StudyCommand<Input, Output> {
    pub(crate) async fn execute(&self, input: Input) -> Result<Output> {
        let apply = self.apply;
        self.writer.study(move |db| apply(db, input)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{Arc, atomic::{AtomicUsize, Ordering}},
        time::{Duration, Instant},
    };

    #[tokio::test]
    async fn study_next_issues_before_older_unrelated_writes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = crate::Database::init(&directory.path().join("study.sqlite3"))?;
        let dataset = crate::db::dataset(&db)?;
        let now = chrono::Utc::now().timestamp();
        let fen = crate::chess::fen(&crate::chess::position("")?);
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES('review','tactic','Review','white',?1,'review','[\"e2e4\"]')",
            [&fen],
        )?;
        db.execute("INSERT INTO learning VALUES('review',1,1,?1,?1)", [now - 86_400])?;
        while !crate::queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_test_day(&mut db, now)?;

        let writer = Writer::start(db, None)?;
        let (started, entered) = tokio::sync::oneshot::channel();
        let (release, in_flight) = std::sync::mpsc::channel();
        let active = writer.submit(false, move |_| {
            let _ = started.send(());
            in_flight.recv_timeout(Duration::from_secs(2))?;
            Ok(())
        })?;
        entered.await?;

        let observe_lease = |db: &mut Connection| {
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM queue_issued WHERE card_id='review')",
                [],
                |row| row.get::<_, bool>(0),
            )?)
        };
        let foreground = writer.submit(false, observe_lease)?;
        let background = writer.submit(true, observe_lease)?;
        let next = study::next(writer.clone());
        let delivery = tokio::spawn(async move {
            next.execute((crate::study::Next { after: None, dataset: Some(dataset) }, None, None)).await
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while writer.queued_study() == 0 {
                tokio::task::yield_now().await;
            }
        }).await?;
        assert!(!delivery.is_finished());
        release.send(())?;
        active.wait().await?;
        assert!(delivery.await??.is_some());
        assert!(foreground.wait().await?, "an older general write ran before Study Next");
        assert!(background.wait().await?, "an older background write ran before Study Next");
        Ok(())
    }

    #[tokio::test]
    async fn claimed_tactic_save_delivers_its_receipt_after_the_admission_deadline() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("authoring.sqlite3");
        let db = crate::Database::init(&path)?;
        let input = serde_json::from_value(serde_json::json!({"pgn":"1. e4 e5 2. Nf3 *"}))?;
        let prepared = crate::tactic_import::fixture(input)?;
        let (sql_entered, sql) = tokio::sync::oneshot::channel();
        let steps = Arc::new(AtomicUsize::new(0));
        let observed_steps = steps.clone();
        let mut sql_entered = Some(sql_entered);
        db.progress_handler(1, Some(move || {
            observed_steps.fetch_add(1, Ordering::Relaxed);
            if let Some(entered) = sql_entered.take() {
                let _ = entered.send(Instant::now());
            }
            false
        }));
        let (entered, claimed) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let mut entered = Some(entered);
        db.commit_hook(Some(move || {
            let Some(entered) = entered.take() else {
                return false;
            };
            let _ = entered.send(Instant::now());
            held.recv_timeout(Duration::from_secs(3)).is_err()
        }));
        let writer = Writer::start(db, None)?;
        let (blocker_started, running) = tokio::sync::oneshot::channel();
        let (unblock, blocked) = std::sync::mpsc::channel();
        let blocker = writer.submit(false, move |_| {
            let _ = blocker_started.send(());
            blocked.recv_timeout(Duration::from_secs(3))?;
            Ok(())
        })?;
        tokio::time::timeout(Duration::from_secs(2), running).await??;
        let save = commands::save_tactic(writer.clone());
        let started = Instant::now();
        let deadline = started + Duration::from_millis(500);
        let delivery = tokio::spawn(async move { save.execute_before(prepared, deadline).await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while writer.queued_foreground() == 0 && !delivery.is_finished() {
                tokio::task::yield_now().await;
            }
        }).await?;
        assert_eq!(writer.queued_foreground(), 1);
        let queued = Instant::now();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(steps.load(Ordering::Relaxed), 0, "queued Save ran SQLite work");
        unblock.send(())?;
        blocker.wait().await?;
        let sql_started = tokio::time::timeout(Duration::from_secs(2), sql).await??;
        let commit_started = tokio::time::timeout(Duration::from_secs(2), claimed).await??;
        let work = steps.load(Ordering::Relaxed);
        assert!(work > 0);
        tokio::time::sleep_until((deadline + Duration::from_millis(30)).into()).await;
        let abandoned = delivery.is_finished();
        release.send(())?;
        let outcome = tokio::time::timeout(Duration::from_secs(2), delivery).await??;
        eprintln!(
            "Tactic Save queue wait at least {:?}, SQLite handling {:?} ({work} VM steps), commit window {:?}",
            sql_started.duration_since(queued),
            commit_started.duration_since(sql_started),
            commit_started.elapsed()
        );
        assert!(!abandoned, "the claimed write lost its receipt delivery at the admission deadline");
        let receipt = outcome?;
        let card = receipt["id"].as_str().expect("save response has a card identity");
        let db = crate::Database::read(&path)?;
        let count: i64 = db.query_row(
            "SELECT count(*) FROM tactic_import_provenance WHERE card_id=?1",
            [card],
            |row| row.get(0),
        )?;
        assert_eq!(count, 1);
        Ok(())
    }
}

#[cfg(test)]
mod optional_isolation;
