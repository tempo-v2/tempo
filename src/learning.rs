use anyhow::Result;
use chrono::{DateTime, Local};
use fsrs::{FSRS, MemoryState};

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub enum Rating {
    Good,
    Again,
}

impl Rating {
    pub fn label(self) -> &'static str {
        match self {
            Self::Good => "Good",
            Self::Again => "Again",
        }
    }
}

pub struct PriorReview {
    pub stability: f32,
    pub difficulty: f32,
    pub last_at: i64,
}

pub struct ReviewSchedule {
    pub stability: f32,
    pub difficulty: f32,
    pub due_at: i64,
}

pub fn schedule(rating: Rating, prior: Option<PriorReview>, now: i64, retention: Retention) -> Result<ReviewSchedule> {
    let elapsed = prior.as_ref().map_or(0, |prior| {
        let date = |time| {
            DateTime::from_timestamp(time, 0)
                .unwrap()
                .with_timezone(&Local)
                .date_naive()
        };
        (date(now) - date(prior.last_at)).num_days().max(0) as u32
    });
    let memory = prior.map(|prior| MemoryState {
        stability: prior.stability,
        difficulty: prior.difficulty,
    });
    let states = FSRS::default().next_states(memory, retention.probability(), elapsed)?;
    let item = match rating {
        Rating::Good => states.good,
        Rating::Again => states.again,
    };
    let due_at = due_at(item.memory.stability, now, retention)?;
    Ok(ReviewSchedule {
        stability: item.memory.stability,
        difficulty: item.memory.difficulty,
        due_at,
    })
}

/// One policy for every reviewed target, independent of source or content.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct Retention(u8);

impl TryFrom<u8> for Retention {
    type Error = &'static str;
    fn try_from(value: u8) -> std::result::Result<Self, Self::Error> {
        if (70..=99).contains(&value) { Ok(Self(value)) }
        else { Err("Target retention must be 70–99 percent.") }
    }
}
impl From<Retention> for u8 {
    fn from(value: Retention) -> Self { value.0 }
}
impl Retention {
    fn probability(self) -> f32 { f32::from(self.0) / 100.0 }
}

/// Recalculate an interval from unchanged memory state, not a fabricated grade.
pub fn due_at(stability: f32, last_at: i64, retention: Retention) -> Result<i64> {
    anyhow::ensure!(stability.is_finite() && stability > 0.0, "Invalid Learning stability");
    let interval = FSRS::default().next_interval(Some(stability), retention.probability(), 3);
    anyhow::ensure!(interval.is_finite(), "Invalid Learning interval");
    last_at.checked_add(i64::from(interval.round().max(1.0) as u32) * 86_400)
        .ok_or_else(|| anyhow::anyhow!("Learning due date overflow"))
}

pub fn day_at(now: i64) -> Result<String> {
    Ok(DateTime::from_timestamp(now, 0)
        .ok_or_else(|| anyhow::anyhow!("Invalid study time"))?
        .with_timezone(&Local)
        .date_naive()
        .to_string())
}

pub fn next_study_day(now: i64) -> Result<(i64, String)> {
    due_in_zone(now, 1, &Local)
}

fn due_in_zone<T: chrono::TimeZone>(now: i64, days: u8, zone: &T) -> Result<(i64, String)> {
    use chrono::Days;
    let today = DateTime::from_timestamp(now, 0)
        .ok_or_else(|| anyhow::anyhow!("Invalid acceptance time"))?
        .with_timezone(zone)
        .date_naive();
    let day = today
        .checked_add_days(Days::new(u64::from(days)))
        .ok_or_else(|| anyhow::anyhow!("Invalid due day"))?;
    let midnight = day.and_hms_opt(0, 0, 0).unwrap();
    for minute in 0..2880 {
        let local = midnight + chrono::Duration::minutes(minute);
        if let Some(due) = zone.from_local_datetime(&local).earliest() {
            return Ok((due.timestamp(), day.to_string()));
        }
    }
    anyhow::bail!("No representable local due instant")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_retention_uses_one_day_floor_and_shorter_intervals() -> Result<()> {
        let low = Retention::try_from(90).unwrap();
        let high = Retention::try_from(97).unwrap();
        let mut now = 1_800_000_000;
        let mut prior = None;
        for expected in [1, 2, 4, 7, 13, 22] {
            let result = schedule(Rating::Good, prior, now, high)?;
            assert_eq!((result.due_at-now)/86_400, expected);
            assert_eq!(due_at(result.stability, now, high)?, result.due_at);
            assert!(due_at(result.stability, now, low)? >= result.due_at);
            prior = Some(PriorReview { stability: result.stability, difficulty: result.difficulty, last_at: now });
            now = result.due_at;
        }
        Ok(())
    }
}
