use rand::Rng;
use serde::{Deserialize, Serialize};

#[derive(Debug)]
pub struct Preparing;
impl std::fmt::Display for Preparing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Study is temporarily unavailable.")
    }
}
impl std::error::Error for Preparing {}

// Selected positions are nonnegative; this priority precedes all spaced work.
pub(crate) const GAME_PUZZLE_MISS_PRIORITY: i64 = -1;

pub(crate) fn is_immediate_priority(after: Option<i64>) -> bool {
    after.is_some_and(|after| after <= GAME_PUZZLE_MISS_PRIORITY)
}

/// Priority values before the game-miss band are one-shot PGN captures.
pub(crate) fn is_capture_priority(after: Option<i64>) -> bool {
    after.is_some_and(|after| after < GAME_PUZZLE_MISS_PRIORITY)
}

pub const COUNT_CAP: usize = 10_000;

// The Settings wire uses JSON numbers, which the browser reads as f64.
pub const MAX_EXACT_BROWSER_INTEGER: u64 = (1 << 53) - 1;

#[derive(Debug, Serialize)]
pub struct NewOpeningSettings {
    pub dataset: String,
    pub revision: i64,
    pub paused: bool,
    pub tactics_paused: bool,
    pub ordering: NewOpeningOrder,
    pub opening_limit: u64,
    pub tactic_limit: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateNewOpeningSettings {
    pub dataset: String,
    pub revision: i64,
    pub paused: bool,
    pub tactics_paused: Option<bool>,
    pub ordering: NewOpeningOrder,
    // Legacy Settings forms never supplied these fields.
    pub opening_limit: Option<u64>,
    pub tactic_limit: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NewOpeningOrder {
    Maia,
    Standard,
}

impl NewOpeningOrder {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Maia => "maia",
            Self::Standard => "standard",
        }
    }
}

pub fn draw_repeat_offset() -> u8 {
    rand::rng().random_range(5..=20)
}
