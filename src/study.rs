use crate::{chess, learning::Rating};
use opening_study::{Phase, Role};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ActivityAddress {
    Contrast { id: i64 },
    Opening {
        run: i64,
        revision: i64,
    },
    Tactic {
        attempt: i64,
        play: Option<i64>,
        step: Option<i64>,
        answered: bool,
    },
}

pub(crate) struct IssuedCard {
    pub address: ActivityAddress,
    pub card: String,
    pub version: String,
    pub kind: &'static str,
    pub shown: bool,
    pub work: Option<i64>,
    pub opening_day: Option<String>,
}

#[derive(Debug)]
pub enum Conflict {
    Dataset,
    Submission,
    Attempt,
    PackChanged,
    PuzzleChanged,
    PuzzleCursor,
    IllegalMove,
    FullSolution,
    ExternalAssessment,
}

impl Conflict {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Dataset => "stale_dataset",
            Self::Submission => "answer_conflict",
            Self::Attempt => "stale_attempt",
            Self::PackChanged => "pack_changed",
            Self::PuzzleChanged => "puzzle_changed",
            Self::PuzzleCursor => "stale_puzzle_cursor",
            Self::IllegalMove => "illegal_move",
            Self::FullSolution => "refresh_required",
            Self::ExternalAssessment => "wrong_assessment_surface",
        }
    }
}

impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Dataset => "The Study dataset changed.",
            Self::Submission => "This card already has a different accepted answer.",
            Self::Attempt => "This attempt is no longer available.",
            Self::PackChanged => "The puzzle catalog changed. Reload the pack.",
            Self::PuzzleCursor => "Reload the first page of game puzzles.",
            Self::PuzzleChanged => "This puzzle changed. Reload the game puzzle list.",
            Self::IllegalMove => "That move is illegal in this position.",
            Self::ExternalAssessment => "This assessment belongs to an external missed move.",
            Self::FullSolution => "Reload Tempo to continue the full puzzle.",
        })
    }
}
impl std::error::Error for Conflict {}

#[derive(Deserialize)]
pub struct Next {
    pub after: Option<i64>,
    pub dataset: Option<String>,
}

#[derive(Deserialize)]
pub struct AnswerWire {
    attempt: i64,
    dataset: String,
    // The predecessor browser sends null for an explicit reveal.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    played: Option<String>,
}

impl From<AnswerWire> for AnswerIntentV1 {
    fn from(wire: AnswerWire) -> Self {
        Self {
            attempt: wire.attempt,
            dataset: wire.dataset,
            action: wire.played.map_or(AnswerAction::Reveal, AnswerAction::Play),
        }
    }
}

pub struct AnswerIntentV1 {
    pub attempt: i64,
    pub dataset: String,
    pub action: AnswerAction,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AnswerAction {
    Play(String),
    Reveal,
}

impl AnswerAction {
    pub fn played(&self) -> Option<&str> {
        match self {
            Self::Play(value) => Some(value),
            Self::Reveal => None,
        }
    }

    pub fn canonical(&self, fen: &str) -> anyhow::Result<Self> {
        match self {
            Self::Play(value) => Ok(Self::Play(chess::uci(chess::parse_move(
                &chess::position(fen)?,
                value,
            )?))),
            Self::Reveal => Ok(Self::Reveal),
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum RepeatDisposition {
    None,
    Placed(u8),
    Deferred,
}

#[derive(Serialize, Deserialize)]
pub struct AnswerResultV1 {
    pub action: AnswerAction,
    pub rating: Rating,
    pub repeat: RepeatDisposition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback_title: Option<String>,
    pub answers: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub enum AnswerReceipt {
    Versioned { v1: AnswerResultV1 },
    Legacy(Accepted),
}

impl AnswerReceipt {
    /// Preserve a correct alternative. Misses and reveals replay the first accepted answer.
    pub(crate) fn solution(
        &self,
        fen: &str,
        original: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        let (answers, correct, played) = match self {
            Self::Versioned { v1 } => (
                &v1.answers,
                matches!(v1.rating, Rating::Good),
                v1.action.played().map(str::to_owned),
            ),
            Self::Legacy(result) => (
                &result.answers,
                result.rating == "Good",
                original.map(serde_json::from_str::<Option<String>>).transpose()?.flatten(),
            ),
        };
        let submitted = played
            .filter(|_| correct)
            .and_then(|played| {
                chess::position(fen)
                    .ok()
                    .and_then(|board| chess::parse_move(&board, &played).ok())
            })
            .map(chess::uci)
            .filter(|played| answers.contains(played));
        Ok(submitted.or_else(|| answers.first().cloned()))
    }

    pub fn view(
        self,
        fen: &str,
        original: Option<&str>,
        played_in_game: Option<String>,
    ) -> anyhow::Result<AcceptedView> {
        let display_move = self.solution(fen, original)?;
        let (result, feedback_title) = match self {
            Self::Versioned { v1 } => {
                let repeat_after = match v1.repeat {
                    RepeatDisposition::Placed(offset) => Some(offset),
                    RepeatDisposition::None | RepeatDisposition::Deferred => None,
                };
                (
                    Accepted {
                        rating: v1.rating.label().into(),
                        repeat_after,
                        answers: v1.answers,
                        played_in_game,
                    },
                    v1.feedback_title,
                )
            }
            Self::Legacy(result) => (result, None),
        };
        Ok(AcceptedView {
            replay_fen: None,
            correction: None,
            result,
            display_move,
            feedback_title,
        })
    }

    pub fn verify(
        &self,
        fen: &str,
        original: Option<&str>,
        action: &AnswerAction,
    ) -> anyhow::Result<()> {
        let matches = match self {
            Self::Versioned { v1 } => action
                .canonical(fen)
                .is_ok_and(|supplied| supplied == v1.action),
            Self::Legacy(_) => original == Some(&serde_json::to_string(&action.played())?),
        };
        anyhow::ensure!(matches, Conflict::Submission);
        Ok(())
    }
}

#[derive(Serialize)]
pub struct Review {
    pub attempt: i64,
    pub dataset: String,
    pub kind: String,
    pub title: String,
    pub color: String,
    pub fen: String,
    pub legal: Vec<String>,
    pub editable: bool,
    pub study_day: String,
    #[serde(flatten)]
    pub activity: Activity,
}

#[derive(Serialize)]
#[serde(tag = "activity_mode", rename_all = "snake_case")]
pub enum Activity {
    Contrast { contrast: serde_json::Value },
    SingleAnswer {
        result: Option<AcceptedView>,
    },
    OpeningLine {
        result: (),
        opening: OpeningLineView,
    },
    FullLine {
        // Preserve the top-level null expected by browsers from the prior release.
        result: (),
        puzzle: FullLineView,
    },
}

#[derive(Serialize)]
pub struct OpeningFeedback {
    pub before: String,
    pub moves: Vec<String>,
    pub correct: bool,
    pub shown: Option<String>,
    pub rating: Option<Rating>,
}

#[derive(Serialize)]
pub struct OpeningLineView {
    pub run: i64,
    pub revision: i64,
    pub phase: Phase,
    pub role: Option<Role>,
    pub index: usize,
    pub prompts: usize,
    pub feedback: Option<OpeningFeedback>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settled_feedback: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repertoire_nudge: Option<bool>,
    pub assessment: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guide: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_move: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arrival: Option<chess::Route>,
}

#[derive(Serialize, Deserialize)]
pub struct FullLineOutcome {
    pub rating: Rating,
    pub repeat: RepeatDisposition,
    pub due_day: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_study: Option<GamePuzzleStudyEffect>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GamePuzzleStudyEffect {
    Scheduled,
    ReviewQueued,
    AlreadyCounted,
    Unavailable,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CorrectionPlayback {
    pub before: String,
    pub moves: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CorrectionView {
    #[serde(skip)]
    pub(crate) replayed: bool,
    pub step: usize,
    pub fen: String,
    pub guide: Option<String>,
    pub last_move: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playback: Option<CorrectionPlayback>,
}

#[derive(Serialize, Deserialize)]
pub struct FullLineView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correction: Option<CorrectionView>,
    pub dataset: String,
    pub play: i64,
    pub puzzle: String,
    pub step: i64,
    pub mode: String,
    pub fen: String,
    pub color: String,
    pub legal: Vec<String>,
    pub last_move: Option<String>,
    pub result: Option<FullLineOutcome>,
    pub solution: Option<chess::Route>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payoff: Option<bool>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Accepted {
    pub rating: String,
    pub repeat_after: Option<u8>,
    pub answers: Vec<String>,
    pub played_in_game: Option<String>,
}

// The accepted reply keeps the predecessor wire encoding.
#[derive(Serialize)]
pub struct AcceptedView {
    // Delivery metadata only. Never serialized into the receipt or wire view.
    #[serde(skip)]
    pub(crate) replay_fen: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub correction: Option<CorrectionView>,
    #[serde(flatten)]
    result: Accepted,
    display_move: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    feedback_title: Option<String>,
}

impl AcceptedView {
    pub(crate) fn missed(&self) -> bool { self.result.rating == "Again" }
}

pub enum NextState {
    Current,
    Select,
}

pub struct IssuedAnswer {
    pub card: String,
    pub fen: String,
    pub answers: Vec<String>,
    pub action: AnswerAction,
}

pub enum AnswerState {
    Replayed(AcceptedView),
    Pending(IssuedAnswer),
}

pub(crate) fn check_dataset(provided: Option<&str>, stored: &str) -> Result<(), Conflict> {
    if provided == Some(stored) {
        Ok(())
    } else {
        Err(Conflict::Dataset)
    }
}

pub(crate) fn should_select(active: Option<i64>, accepted: bool, after: Option<i64>) -> bool {
    match active {
        Some(attempt) => accepted && after == Some(attempt),
        None => after.is_none(),
    }
}

pub(crate) struct SettledTacticRoot {
    pub card: String,
    pub fen: String,
    pub best: String,
    pub version: String,
    pub tried: Option<String>,
}

/// A disclosed decision from an immutable issued exercise. Never used for selection.
pub(crate) struct AnalysisDecision {
    pub route: chess::Route,
    pub ply: usize,
    pub color: String,
    pub target: Option<(String, String)>,
    pub repertoire: Option<String>,
}
