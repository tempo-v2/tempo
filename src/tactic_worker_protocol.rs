use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const LIMIT: usize = 64 * 1024;
pub const CACHE_CLIENT_TIMEOUT: Duration = Duration::from_millis(30);

/// Cache peers share the host monotonic clock. Forward the remaining budget
/// by absolute address so a connection queued at the listener cannot renew it.
pub fn cache_clock() -> io::Result<u64> {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // clock_gettime initializes the supplied time on success.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, time.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let time = unsafe { time.assume_init() };
    Ok((time.tv_sec as u64).saturating_mul(1_000_000_000).saturating_add(time.tv_nsec as u64))
}

pub fn cache_expires(remaining: Duration) -> io::Result<u64> {
    Ok(cache_clock()?.saturating_add(remaining.min(CACHE_CLIENT_TIMEOUT).as_nanos() as u64))
}
pub const ENGINE_REQUEST_BYTES: usize = 1024;
// Up to 1,024 UCI plies plus the initial and final FENs.
pub const HISTORY_REQUEST_BYTES: usize = 12 * 1024;
pub const PREVIEW_MILLIS: u16 = 10_000;
pub const CONFIRM_MILLIS: u16 = 60_000;
pub const ENGINE_BUSY_FRAME: &[u8] = br#"{"status":"busy"}"#;
pub const TACTIC_QUALIFICATION_DEPTH: u8 = 10;
pub const FORK_COMPARISON_DEPTH: u8 = 14;
pub const TACTIC_FOLLOWUP_LIMIT: usize = 3;
pub const QUICK_MIN_DEPTH: u8 = 6;
pub const QUICK_MAX_DEPTH: u8 = 12;
pub const QUICK_MAX_MILLIS: u16 = 1500;

pub fn socket_path(database: &Path) -> PathBuf {
    database.with_extension("tq").join("io")
}

/// Check the configured worker directory and return the expected peer UID.
pub fn private_directory_owner(database: &Path) -> io::Result<u32> {
    let work = socket_path(database);
    let directory = fs::symlink_metadata(work.parent().expect("worker path has a parent"))?;
    let owner = fs::metadata(database)?.uid();
    if directory.is_dir() && directory.mode() & 0o777 == 0o700 && directory.uid() == owner {
        Ok(owner)
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unsafe tactic worker directory",
        ))
    }
}

pub fn glyph_path(database: &Path) -> PathBuf {
    socket_path(database).with_file_name("glyph")
}

pub fn status_path(database: &Path) -> PathBuf {
    socket_path(database).with_file_name("status")
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    #[default]
    Capture,
    Fork,
    Line(i64),
    Simple { id: i64, cursor: usize, generation: i64 },
}

impl FindingKind {
    fn is_capture(&self) -> bool {
        *self == Self::Capture
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Work {
    #[serde(default, skip_serializing_if = "FindingKind::is_capture")]
    pub kind: FindingKind,
    pub game: String,
    pub ply: usize,
    pub token: String,
    pub fen: String,
    pub depth: u8,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PositionHistory {
    pub start: String,
    pub moves: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExchangeProbe {
    pub fen: String,
    pub roots: Vec<String>,
    pub defense: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    CacheGet { key: String, expires: u64 },
    CachePut { key: String, frame: Value, expires: u64 },
    NextRetained,
    NextShared,
    Status,
    GlyphStatus,
    GlyphNext,
    GlyphSubmit {
        work: GlyphWork,
        frame: Option<Value>,
        defense: Option<ScoredPosition>,
    },
    Submit {
        work: Work,
        evidence: Value,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        followups: Vec<ScoredPosition>,
    },
    Retry {
        work: Work,
        error: Failure,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ScoredPosition {
    pub fen: String,
    pub evidence: Value,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SubmitReply {
    Ok { outcome: Verdict },
    InvalidEvidence,
    StaleWork,
    QueueDeferred,
    NeedPosition { fen: String },
    NeedForkComparison { roots: Vec<String> },
    Retry { error: Failure },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Kept,
    Narrowed,
    Revised,
    Published,
    Equivalent,
    BestOutsideCandidates,
    PlayedBest,
    MatePrecedence,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    Busy,
    EngineUnavailable,
    Timeout,
    Cancelled,
    Protocol,
    Incomplete,
    InvalidRequest,
    InvalidEvidence,
}

pub async fn read<T: serde::de::DeserializeOwned>(
    stream: &mut (impl AsyncRead + Unpin),
) -> io::Result<T> {
    let mut bytes = Vec::new();
    read_frame(stream, &mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(test)]
pub async fn read_test_engine_request(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<EngineRequest> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut frame = Vec::new();
    BufReader::new(stream.take(ENGINE_REQUEST_BYTES as u64 + 1)).read_until(b'\n', &mut frame).await?;
    Ok(serde_json::from_slice(&frame)?)
}

pub async fn read_frame(
    stream: &mut (impl AsyncRead + Unpin),
    bytes: &mut Vec<u8>,
) -> io::Result<()> {
    stream.take(LIMIT as u64 + 1).read_to_end(bytes).await?;
    if bytes.len() > LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Tactic message exceeds byte limit",
        ));
    }
    Ok(())
}

pub fn encode_frame<T: Serialize>(message: &T) -> io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(message)?;
    if bytes.len() > LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Tactic message exceeds byte limit",
        ));
    }
    Ok(bytes)
}

pub async fn send_frame(stream: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> io::Result<()> {
    stream.write_all(bytes).await?;
    stream.shutdown().await
}

pub async fn send<T: Serialize>(
    stream: &mut (impl AsyncWrite + Unpin),
    message: &T,
) -> io::Result<()> {
    send_frame(stream, &encode_frame(message)?).await
}

pub fn engine_path(database: &Path) -> PathBuf {
    socket_path(database).with_file_name("engine")
}

pub fn review_path(database: &Path) -> PathBuf {
    socket_path(database).with_file_name("review")
}

pub fn impact_path(database: &Path) -> PathBuf {
    socket_path(database).with_file_name("impact")
}

pub fn lesson_path(database: &Path) -> PathBuf {
    socket_path(database).with_file_name("lesson")
}

pub fn verification_path(database: &Path) -> PathBuf {
    socket_path(database).with_file_name("verify")
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    White,
    Black,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Score {
    Centipawns { white: i32 },
    Mate { winner: Side, moves: u32 },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Root {
    pub first_move: String,
    pub score: Score,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EngineRequest {
    pub fen: String,
    #[serde(default, skip_serializing_if = "EngineMode::is_default")]
    pub mode: EngineMode,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineMode {
    #[default]
    TopFive,
    ScoredRoots,
    LineReviewRoots,
    MoveAnalysisRoots,
    LessonLines { remaining_ms: u16 },
    CompareReplies {
        moves: [String; 2],
        remaining_ms: u16,
    },
    QuickRoots {
        remaining_ms: u16,
    },
    HistoryRoots {
        history: PositionHistory,
        depth: u8,
        remaining_ms: u16,
    },
    SparRoots {
        history: PositionHistory,
        root: Option<String>,
        remaining_ms: u16,
    },
    QuickRootPair {
        second_fen: String,
        remaining_ms: u16,
    },
    ThreatPair {
        second_fen: String,
        remaining_ms: u16,
    },
}
impl EngineMode {
    fn is_default(&self) -> bool {
        matches!(self, Self::TopFive)
    }
}

pub const LINE_REVIEW_DEPTH: u8 = 8;
pub const MOVE_ANALYSIS_DEPTH: u8 = 20;
pub const MOVE_ANALYSIS_SECONDS: u64 = 90;
pub const REPLY_COMPARISON_MAX_MILLIS: u16 = 5000;
pub const REPLY_COMPARISON_DEPTH: u8 = 8;
pub const REPLY_COMPARISON_PLIES: usize = 5;
pub const THREAT_DEPTH: u8 = 10;
pub const THREAT_MAX_MILLIS: u16 = 5000;

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum ThreatPairReply {
    Evaluated { roots: [Root; 2] },
    Busy,
    Unavailable,
}

#[derive(Deserialize, Serialize)]
pub struct ReplyLine {
    pub first_move: String,
    pub score: Score,
    pub variation: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReplyComparison {
    Evaluated {
        engine: String,
        depth: u8,
        best: Root,
        lines: Vec<ReplyLine>,
    },
    Busy,
    Unavailable,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum EngineReply {
    Ranked {
        first_moves: Vec<String>,
    },
    Evaluated {
        engine: String,
        depth: u8,
        lines: Vec<Root>,
    },
    Terminal,
    Busy,
    Unavailable,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum QuickRootsReply {
    Evaluated {
        engine: String,
        depth: u8,
        lines: Vec<Root>,
    },
    // Empty struct variants apply deny_unknown_fields to status-only replies.
    Busy {},
    Unavailable {},
    Incomplete {},
    Malformed {},
    TimedOut {},
    Invalid {},
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum SparRootsReply {
    Evaluated { engine: String, depth: u8, lines: Vec<ReplyLine> },
    Busy {},
    Unavailable {},
    Incomplete {},
    Malformed {},
    TimedOut {},
    Invalid {},
}

#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum QuickRootPairReply {
    Compared { frames: [QuickRootsReply; 2] },
    Failure(QuickRootsReply),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GlyphWork {
    pub source: u8,
    pub row: i64,
    pub ply: usize,
    pub fen: Option<String>,
    pub movement: Option<String>,
    pub cached_engine: Option<String>,
    pub defense_fen: Option<String>,
}

pub fn stockfish_cache_path(database: &Path) -> PathBuf {
    socket_path(database).with_file_name("sf-cache")
}
