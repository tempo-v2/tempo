//! Learning's independent schedule. No ordinary card or daily allowance writes.
use anyhow::Result;
use chrono::{Days, NaiveDate};
use rusqlite::{Connection, OptionalExtension};

pub(crate) struct Schedule {
    stage: usize,
    pub due: String,
    after: i64,
    spacing: usize,
    evidence: String,
}
impl Schedule {
    pub fn graduated(&self) -> bool {
        self.stage == 5
    }
    pub fn retry(&self) -> bool {
        self.spacing > 0
    }
    pub fn spaced(&self, recent: &[(String, i64)]) -> bool {
        recent
            .iter()
            .take_while(|(_, seq)| *seq > self.after)
            .count()
            >= self.spacing
    }
}

pub(crate) fn read(db: &Connection, key: &str) -> Result<Option<Schedule>> {
    Ok(db
        .query_row(
            "SELECT stage,due,after_completion,spacing,evidence FROM contrast_learning WHERE id=?1",
            [key],
            |r| {
                Ok(Schedule {
                    stage: r.get(0)?,
                    due: r.get(1)?,
                    after: r.get(2)?,
                    spacing: r.get(3)?,
                    evidence: r.get(4)?,
                })
            },
        )
        .optional()?)
}

pub(crate) fn active(db: &Connection, key: &str, evidence: &str) -> Result<Option<Schedule>> {
    let saved = read(db, key)?;
    if let Some(schedule) = &saved
        && schedule.graduated()
        && !evidence.is_empty()
    {
        let current: [Option<u64>; 2] = serde_json::from_str(evidence)?;
        let prior: [Option<u64>; 2] = if schedule.evidence.is_empty() {
            [None; 2]
        } else {
            serde_json::from_str(&schedule.evidence)?
        };
        if current.into_iter().zip(prior).any(|(new, old)| new > old) {
            return Ok(None);
        }
    }
    Ok(saved)
}

pub(crate) fn assess(
    db: &Connection,
    key: &str,
    evidence: &str,
    passed: bool,
    day: &str,
    clock: i64,
) -> Result<()> {
    let prior = active(db, key, evidence)?.map_or(0, |s| s.stage);
    let (stage, due, spacing) = if passed {
        let due = [1, 3, 7, 21]
            .get(prior)
            .map(|&days| -> Result<String> {
                Ok((day.parse::<NaiveDate>()? + Days::new(days)).to_string())
            })
            .transpose()?
            .unwrap_or_default();
        ((prior + 1).min(5), due, 0)
    } else {
        (0, String::new(), rand::random_range(3..=15))
    };
    db.execute("INSERT INTO contrast_learning VALUES(?1,?2,?3,?4,?5,?6)
        ON CONFLICT(id) DO UPDATE SET stage=excluded.stage,due=excluded.due,
        after_completion=excluded.after_completion,spacing=excluded.spacing,evidence=excluded.evidence",
        (key,stage,due,clock,spacing,evidence))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Database, opening_retry};

    #[test]
    fn comparison_spacing_graduation_and_reactivation() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("pair.sqlite");
        let db = Database::init(&path)?;
        let today = "2026-12-26";
        assess(&db, "pair", "[null,0]", false, today, 0)?;
        let spacing = read(&db, "pair")?.unwrap().spacing;
        assert!((3..=15).contains(&spacing));
        for _ in 0..18 {
            opening_retry::completed(&db, "same")?;
        }
        drop(db);
        let db = Database::init(&path)?;
        let s = read(&db, "pair")?.unwrap();
        assert_eq!(s.spacing, spacing);
        for i in 1..spacing {
            assert!(!s.spaced(&opening_retry::recent(&db)?));
            opening_retry::completed(&db, &i.to_string())?;
        }
        assert!(s.spaced(&opening_retry::recent(&db)?));
        let mut day = today.to_string();
        for days in [1, 3, 7, 21] {
            assess(&db, "pair", "[null,0]", true, &day, 30)?;
            let s = read(&db, "pair")?.unwrap();
            day = (day.parse::<NaiveDate>()? + Days::new(days)).to_string();
            assert_eq!(s.due, day);
            assert!(!s.retry() && !s.graduated());
        }
        assess(&db, "pair", "[null,0]", true, &day, 40)?;
        assert!(active(&db, "pair", "[null,0]")?.unwrap().graduated());
        assert!(active(&db, "pair", "")?.unwrap().graduated());
        assert!(active(&db, "pair", "[0,null]")?.is_none());
        assert!(active(&db, "pair", "[null,1]")?.is_none());
        assess(&db, "pair", "[null,1]", true, &day, 50)?;
        assert_eq!(read(&db, "pair")?.unwrap().stage, 1);
        Ok(())
    }

    #[test]
    fn missing_comparison_head_keeps_startup_and_next_available() -> Result<()> {
        use crate::{catalog, chess, daily_store, db, queue_store, review, study::Next};
        let files = tempfile::tempdir()?;
        let path = files.path().join("missing-head.sqlite");
        let mut db = Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        let now = chrono::Utc::now().timestamp();
        catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Ordinary".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn("1. Nf3 *")?.main,
                start_at: 0,
            },
            None,
        )?;
        db.execute(
            "INSERT INTO learning SELECT id,5,3,?1,?2 FROM active_cards",
            (now - 86_400, now - 1),
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        assert_eq!(db.execute("DELETE FROM contrast_head", [])?, 1);
        drop(db);

        let mut db = Database::init(&path)?;
        assert_eq!(db::dataset(&db)?, dataset);
        assert_eq!(db.total_changes(), 0);
        let next = Next {
            after: None,
            dataset: Some(dataset),
        };
        let issued = serde_json::to_value(review::next_at(&mut db, next, now)?.unwrap())?;
        assert_eq!(issued["kind"], "opening");
        assert_eq!(issued["opening"]["role"], "scheduled");
        assert_eq!(
            db.query_row("SELECT count(*) FROM contrast_head", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        drop(db);

        // Stopped verification has the same projection independence as serving.
        Database::migrate_tactic_storage(&path, &files.path().join("unused"))?;
        Database::migrate_empty_or_current(&path)?;
        let db = Database::open(&path)?;
        assert_eq!(db.query_row("SELECT count(*) FROM contrast_head", [], |r| r.get::<_, i64>(0))?, 0);
        db.execute_batch(
            "INSERT INTO contrast_head(singleton,generation) VALUES(1,0);
                          ALTER TABLE contrast_head DROP COLUMN day",
        )?;
        drop(db);
        assert!(Database::init(&path).is_err());
        assert!(Database::migrate_empty_or_current(&path).is_err());
        assert!(Database::migrate_tactic_storage(&path, &files.path().join("unused")).is_err());
        Ok(())
    }

    #[test]
    fn contrast_upgrade_preserves_114_and_is_atomic() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("predecessor.sqlite");
        let prior = Database::predecessor(&path, 114)?;
        let dataset = crate::db::dataset(&prior)?;
        prior.execute_batch("CREATE TABLE contrast_receipt(conflict INTEGER)")?;
        drop(prior);
        assert!(Database::migrate_empty_or_current(&path).is_err());
        let prior = Database::open(&path)?;
        assert_eq!(Database::version(&prior)?, 114);
        assert!(prior.prepare("SELECT comparison FROM study").is_err());
        prior.execute_batch("DROP TABLE contrast_receipt")?;
        drop(prior);
        Database::migrate_empty_or_current(&path)?;
        Database::migrate_empty_or_current(&path)?;
        let db = Database::init(&path)?;
        assert_eq!(crate::db::dataset(&db)?, dataset);
        assert_eq!(Database::version(&db)?, crate::db::SCHEMA);
        assert!(crate::contrast::current(&db)?.is_none());
        assert_eq!(
            db.query_row("SELECT count(*) FROM contrast_learning", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    }
}
