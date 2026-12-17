use rand::Rng;
use serde::{Deserialize, Serialize};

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
