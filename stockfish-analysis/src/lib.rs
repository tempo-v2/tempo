//! Bounded, read-only position analysis using a local Stockfish executable.
mod uci;

use serde::{Deserialize, Serialize};
use shakmaty::{CastlingMode, Chess, Color, EnPassantMode, Position, fen::Fen, uci::UciMove};
use std::{
    collections::{BTreeMap, HashSet},
    future::{Future, pending},
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
    thread,
    time::{Duration, Instant},
};
use tokio::{
    runtime,
    sync::{Semaphore, oneshot},
};

const DEADLINE: Duration = Duration::from_secs(5);
const MAX_FEN_BYTES: usize = 256;
const MAX_HISTORY_PLIES: usize = 1024;
// Stockfish supports up to 256 MultiPV lines, enough for every standard-chess root.
const MAX_ROOTS: usize = 256;
const MODE: CastlingMode = CastlingMode::Standard;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub fen: String,
    #[serde(default)]
    pub options: Options,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Options {
    pub coverage: Coverage,
    pub depth: u8,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            coverage: Coverage::All {},
            depth: 10,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Coverage {
    All {},
    Top { count: u8 },
    Moves { moves: Vec<String> },
    BestOf { moves: Vec<String> },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Analysis {
    Evaluated {
        engine: String,
        depth: u8,
        lines: Vec<Line>,
    },
    Terminal {
        outcome: Terminal,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Terminal {
    Checkmate { winner: Side },
    Stalemate,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    White,
    Black,
}

impl From<Color> for Side {
    fn from(color: Color) -> Self {
        match color {
            Color::White => Self::White,
            Color::Black => Self::Black,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Line {
    pub first_move: String,
    pub variation: Vec<String>,
    pub score: Score,
}

/// Engine estimates are relative to White. Mate distance is in moves.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Score {
    Centipawns { white: i32 },
    Mate { winner: Side, moves: u32 },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Error {
    InvalidRequest { reason: &'static str },
    Busy,
    EngineUnavailable,
    Timeout,
    Cancelled,
    Protocol,
    Incomplete,
}

/// An optional cache lookup or write failed before yielding a definitive result.
#[derive(Debug)]
pub struct CacheUnavailable;

pub type CacheFuture<'a, T> =
    std::pin::Pin<Box<dyn Future<Output = Result<T, CacheUnavailable>> + Send + 'a>>;

#[derive(Deserialize)]
pub struct CachedAnalysis {
    pub frame: Analysis,
    pub stored_at: Option<u64>,
}

impl CachedAnalysis {
    fn age(&self) -> Option<Duration> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?;
        now.checked_sub(Duration::from_secs(self.stored_at?))
    }
}

pub trait AnalysisCache: Send + Sync {
    fn get(&self, key: String, until: Instant) -> CacheFuture<'_, Option<CachedAnalysis>>;
    fn put(&self, key: String, frame: Analysis, until: Instant) -> CacheFuture<'_, ()>;
}

#[derive(PartialEq, Eq)]
struct ExecutableIdentity {
    device: u64,
    inode: u64,
    bytes: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl From<std::fs::Metadata> for ExecutableIdentity {
    fn from(value: std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            device: value.dev(),
            inode: value.ino(),
            bytes: value.len(),
            modified: (value.mtime(), value.mtime_nsec()),
            changed: (value.ctime(), value.ctime_nsec()),
        }
    }
}

type CacheFlights = BTreeMap<String, Weak<tokio::sync::Mutex<()>>>;
type RecentAnalyses = std::collections::VecDeque<(String, Analysis)>;

#[derive(Clone)]
pub struct Stockfish {
    executable: Arc<PathBuf>,
    slot: Arc<Semaphore>,
    cache: Option<Arc<dyn AnalysisCache>>,
    executable_identity: Option<Arc<(ExecutableIdentity, [u8; 32])>>,
    flights: Arc<Mutex<CacheFlights>>,
    recent: Arc<Mutex<RecentAnalyses>>,
}

impl Stockfish {
    /// Use one instance (or its clones) per host composition. The executable is host setup.
    pub fn new(executable: PathBuf) -> Self {
        Self {
            executable: Arc::new(executable),
            slot: Arc::new(Semaphore::new(1)),
            cache: None,
            executable_identity: None,
            flights: Arc::default(),
            recent: Arc::default(),
        }
    }

    /// Compose the optional managed cache once, before admitting requests.
    pub fn with_cache(mut self, cache: Arc<dyn AnalysisCache>) -> Self {
        use sha2::{Digest, Sha256};
        use std::io::Read;
        const MAX_ENGINE_BYTES: u64 = 256 * 1024 * 1024;
        self.executable_identity = (|| {
            let file = std::fs::File::open(self.executable.as_ref()).ok()?;
            let identity = ExecutableIdentity::from(file.metadata().ok()?);
            let mut file = file.take(MAX_ENGINE_BYTES + 1);
            let mut hash = Sha256::new();
            let count = std::io::copy(&mut file, &mut hash).ok()?;
            let checked = ExecutableIdentity::from(file.get_ref().metadata().ok()?);
            (count <= MAX_ENGINE_BYTES && checked == identity)
                .then(|| Arc::new((identity, hash.finalize().into())))
        })();
        self.cache = Some(cache);
        self
    }

    fn current_digest(&self) -> Option<[u8; 32]> {
        let (identity, digest) = self.executable_identity.as_deref()?;
        let current = ExecutableIdentity::from(std::fs::metadata(self.executable.as_ref()).ok()?);
        (*identity == current).then_some(*digest)
    }

    /// A separate physical slot that can reuse finished analysis from other lanes.
    pub fn separate_lane(&self) -> Self {
        Self {
            slot: Arc::new(Semaphore::new(1)),
            flights: Arc::default(),
            ..self.clone()
        }
    }

    pub async fn analyze(&self, request: Request) -> Result<Analysis, Error> {
        self.analyze_until(request, pending()).await
    }

    /// A completed cancellation waits for subprocess cleanup. Dropping the caller's
    /// future also cancels the work, and the worker retains the slot through cleanup.
    pub async fn analyze_until(
        &self,
        request: Request,
        cancel: impl Future<Output = ()>,
    ) -> Result<Analysis, Error> {
        self.analyze_before(request, Instant::now() + DEADLINE, cancel).await
    }

    /// Carry a shorter caller budget through cache, flight, and physical search.
    pub async fn analyze_before(
        &self,
        request: Request,
        deadline: Instant,
        cancel: impl Future<Output = ()>,
    ) -> Result<Analysis, Error> {
        let deadline = deadline.min(Instant::now() + DEADLINE);
        let (board, search) = Search::validate(request)?;
        self.run(board, search, deadline, cancel).await
    }

    /// Score every legal move at one exact depth within the caller’s deadline.
    pub async fn score_roots_until(
        &self,
        fen: String,
        depth: u8,
        deadline: Instant,
        frames: tokio::sync::mpsc::Sender<Analysis>,
        cancel: impl Future<Output = ()>,
    ) -> Result<Analysis, Error> {
        let (board, search) = Search::validate_history_with_limit(
            Request { fen, options: Options { coverage: Coverage::All {}, depth } },
            &[],
            20,
        )?;
        if search.lines == 0 { return self.run(board, search, deadline, cancel).await; }
        let [result] = self.run_positions([(board, search)], deadline, cancel, Some(frames)).await?;
        Ok(result)
    }

    /// Analyze the final position of a bounded, legally replayed game prefix.
    pub async fn analyze_with_history(
        &self,
        request: Request,
        moves: &[String],
        expected_fen: &str,
    ) -> Result<Analysis, Error> {
        let deadline = Instant::now() + DEADLINE;
        let (board, search) = Search::validate_history(request, moves)?;
        if Fen::from_position(&board, EnPassantMode::Legal).to_string() != expected_fen {
            return Err(Error::InvalidRequest { reason: "game history reaches a different position" });
        }
        self.run(board, search, deadline, pending()).await
    }

    /// Report-only root evidence from a committed legal history, with the
    /// same quick all-root or exact restricted-root search contract.
    pub async fn report_roots_until(
        &self, request: Request, moves: &[String], expected_fen: &str,
        quick_min_depth: Option<u8>, deadline: Instant, cancel: impl Future<Output = ()>,
    ) -> Result<Analysis, Error> {
        // Exact all-root confirmation uses the same depth as Move analysis.
        let (board, mut search) = if quick_min_depth.is_none() && request.options.depth == 20
            && matches!(request.options.coverage, Coverage::All {}) {
            Search::validate_history_with_limit(request, moves, 20)?
        } else {
            Search::validate_history(request, moves)?
        };
        if Fen::from_position(&board, EnPassantMode::Legal).to_string() != expected_fen {
            return Err(Error::InvalidRequest { reason: "game history reaches a different position" });
        }
        if let Some(minimum) = quick_min_depth {
            if minimum == 0 || minimum > search.depth || search.restricted {
                return Err(Error::InvalidRequest { reason: "invalid quick report profile" });
            }
            search.quick_min_depth = Some(minimum);
        }
        self.run(board, search, deadline, cancel).await
    }

    /// Quick all-root analysis under a deadline received from the operation owner.
    pub async fn quick_roots_until(
        &self,
        fen: String,
        deadline: Instant,
        depth_range: std::ops::RangeInclusive<u8>,
        cancel: impl Future<Output = ()>,
    ) -> Result<Analysis, Error> {
        let (board, search) = Search::quick(fen, &depth_range)?;
        self.run(board, search, deadline, cancel).await
    }

    pub async fn quick_root_pair_until(
        &self,
        [first, second]: [String; 2],
        deadline: Instant,
        depth_range: std::ops::RangeInclusive<u8>,
        cancel: impl Future<Output = ()>,
    ) -> Result<[Analysis; 2], Error> {
        let positions = [
            Search::quick(first, &depth_range)?,
            Search::quick(second, &depth_range)?,
        ];
        if positions.iter().any(|(_, search)| search.lines == 0) {
            return Err(Error::InvalidRequest {
                reason: "expected two playable solver positions",
            });
        }
        self.run_positions(positions, deadline, cancel, None).await
    }

    /// Compare the best move from each position at the same completed depth.
    pub async fn best_pair_until(
        &self,
        fens: [String; 2],
        depth: u8,
        deadline: Instant,
        cancel: impl Future<Output = ()>,
    ) -> Result<[Analysis; 2], Error> {
        let [first, second] = fens.map(|fen| {
            Search::validate(Request {
                fen,
                options: Options { depth, coverage: Coverage::Top { count: 1 } },
            })
        });
        let positions = [first?, second?];
        if positions.iter().any(|(_, search)| search.lines != 1) {
            return Err(Error::InvalidRequest { reason: "expected two playable positions" });
        }
        self.run_positions(positions, deadline, cancel, None).await
    }

    async fn run(
        &self,
        board: Chess,
        search: Search,
        deadline: Instant,
        cancel: impl Future<Output = ()>,
    ) -> Result<Analysis, Error> {
        if Instant::now() >= deadline {
            return Err(Error::Timeout);
        }
        if search.lines == 0 {
            return Ok(Analysis::Terminal {
                outcome: if board.is_check() {
                    Terminal::Checkmate {
                        winner: (!board.turn()).into(),
                    }
                } else {
                    Terminal::Stalemate
                },
            });
        }
        let [result] = self
            .run_positions([(board, search)], deadline, cancel, None)
            .await?;
        Ok(result)
    }

    async fn run_positions<const N: usize>(
        &self,
        positions: [(Chess, Search); N],
        deadline: Instant,
        cancel: impl Future<Output = ()>,
        frames: Option<tokio::sync::mpsc::Sender<Analysis>>,
    ) -> Result<[Analysis; N], Error> {
        if Instant::now() >= deadline {
            return Err(Error::Timeout);
        }
        let mut progress = tempo_activity_wire::EngineAdmission::new(N as u64);
        tokio::pin!(cancel);
        let digest = self.current_digest();
        let keys = positions.each_ref().map(|(_, search)| {
            digest.map(|engine| search.cache_key(engine))
        });
        // A paired request must never hold one position while waiting for
        // another lane. Single-position requests share one flight per key.
        let _flight = if N == 1 {
            if let Some(key) = &keys[0] {
                let slot = {
                    let mut flights = self.flights.lock().unwrap();
                    flights.retain(|_, slot| slot.strong_count() > 0);
                    let entry = flights.entry(key.clone()).or_default();
                    entry.upgrade().unwrap_or_else(|| {
                        let slot = Arc::new(tokio::sync::Mutex::new(()));
                        *entry = Arc::downgrade(&slot);
                        slot
                    })
                };
                tokio::select! {
                    biased;
                    () = &mut cancel => return Err(Error::Cancelled),
                    guard = tokio::time::timeout_at(deadline.into(), slot.lock_owned()) => {
                        Some(guard.map_err(|_| Error::Timeout)?)
                    }
                }
            } else {
                None
            }
        } else {
            None
        };
        let mut result: [Option<Analysis>; N] = std::array::from_fn(|_| None);
        let mut pending = Vec::with_capacity(N);
        let mut addresses = Vec::with_capacity(N);
        for (index, (board, search)) in positions.into_iter().enumerate() {
            let key = keys[index].clone();
            if let (Some(cache), Some(key)) = (&self.cache, &key) {
                let until = deadline.min(Instant::now() + Duration::from_millis(30));
                let recent = self.recent.lock().unwrap().iter()
                    .find(|(digest, _)| digest == key).map(|(_, frame)| frame.clone());
                use tempo_activity_wire::{CacheHit, Operation, Outcome, timing};
                let cached = match recent {
                    Some(frame) => Some((frame, CacheHit::Memory)),
                    None => {
                        let start = Instant::now();
                        tokio::select! {
                            biased;
                            () = &mut cancel => return Err(Error::Cancelled),
                            cached = tokio::time::timeout_at(until.into(), cache.get(key.clone(), until)) => {
                                let outcome = match &cached {
                                    Ok(Ok(_)) => Outcome::Ok,
                                    Ok(Err(_)) => Outcome::Failed,
                                    Err(_) => Outcome::Timeout,
                                };
                                timing(Operation::StockfishCacheLookupDelivery, outcome, start.elapsed());
                                cached.ok().and_then(Result::ok).flatten().map(|entry| {
                                    let age = entry.age();
                                    (entry.frame, CacheHit::Disk { age })
                                })
                            },
                        }
                    },
                };
                if let Some((frame, hit)) = cached.filter(|(frame, _)| {
                    self.current_digest() == digest && search.accepts_cached(&board, frame)
                }) {
                    result[index] = Some(frame);
                    progress.reused(hit);
                    continue;
                }
            }
            addresses.push((index, key));
            pending.push((board, search));
        }
        if !pending.is_empty() {
            let completed = self.search_positions(pending, deadline, &mut cancel, progress, frames).await?;
            for ((index, key), frame) in addresses.into_iter().zip(completed) {
                if let (Some(cache), Some(key)) = (&self.cache, key) {
                    if self.current_digest() == digest
                        && serde_json::to_vec(&frame).is_ok_and(|bytes| bytes.len() <= 32768)
                    {
                        {
                            let mut recent = self.recent.lock().unwrap();
                            recent.retain(|(digest, _)| digest != &key);
                            if recent.len() == 32 {
                                recent.pop_front();
                            }
                            recent.push_back((key.clone(), frame.clone()));
                        }
                        use tempo_activity_wire::{Operation, Outcome, timing};
                        let start = Instant::now();
                        let until = deadline.min(start + Duration::from_millis(30));
                        let write = tokio::time::timeout_at(until.into(), cache.put(key, frame.clone(), until)).await;
                        let outcome = match write {
                            Ok(Ok(())) => Outcome::Ok,
                            Ok(Err(_)) => Outcome::Failed,
                            Err(_) => Outcome::Timeout,
                        };
                        timing(Operation::StockfishCacheWriteDelivery, outcome, start.elapsed());
                    }
                }
                result[index] = Some(frame);
            }
        }
        Ok(result.map(|frame| frame.expect("each requested position has a result")))
    }

    async fn search_positions(
        &self,
        positions: Vec<(Chess, Search)>,
        deadline: Instant,
        cancel: impl Future<Output = ()>,
        mut progress: tempo_activity_wire::EngineAdmission,
        frames: Option<tokio::sync::mpsc::Sender<Analysis>>,
    ) -> Result<Vec<Analysis>, Error> {
        use tempo_activity_wire::{timing, Operation, Outcome};
        let slot = self
            .slot
            .clone()
            .try_acquire_owned()
            .map_err(|_| {
                timing(Operation::StockfishAdmission, Outcome::Busy, Duration::ZERO);
                Error::Busy
            })?;
        let executable = self.executable.clone();
        let (mut reply, mut result) = oneshot::channel();
        let (stop, mut cancelled) = oneshot::channel();
        // The engine and permit must outlive the caller's executor if it shuts down.
        thread::Builder::new()
            .name("tempo-stockfish".to_owned())
            .spawn(move || {
                let wait = progress.start();
                let activity = tempo_activity_wire::PhysicalWork::start_after(Operation::Stockfish, wait);
                let analysis = runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| Error::EngineUnavailable)
                    .and_then(|worker| {
                        worker.block_on(uci::analyze(&executable, positions, deadline, frames, async {
                            tokio::select! {
                                _ = &mut cancelled => {}
                                _ = reply.closed() => {}
                            }
                        }))
                    });
                drop(slot);
                let outcome = match &analysis {
                    Ok(_) => Outcome::Ok,
                    Err(Error::Timeout) => Outcome::Timeout,
                    Err(Error::Cancelled) => Outcome::Cancelled,
                    Err(_) => Outcome::Failed,
                };
                activity.finish(outcome);
                progress.finish(analysis.is_ok());
                let _ = reply.send(analysis);
            })
            .map_err(|_| Error::EngineUnavailable)?;
        tokio::pin!(cancel);
        tokio::select! {
            biased;
            analysis = &mut result => analysis.map_err(|_| Error::Protocol)?,
            () = &mut cancel => {
                let _ = stop.send(());
                result.await.map_err(|_| Error::Protocol)?
            }
        }
    }
}

struct Search {
    depth: u8,
    lines: usize,
    roots: HashSet<UciMove>,
    restricted: bool,
    quick_min_depth: Option<u8>,
    position_command: String,
}

impl Search {
    fn quick(fen: String, depth: &std::ops::RangeInclusive<u8>) -> Result<(Chess, Self), Error> {
        if *depth.start() == 0 || depth.is_empty() {
            return Err(Error::InvalidRequest {
                reason: "invalid quick depth range",
            });
        }
        let (board, mut search) = Self::validate(Request {
            fen,
            options: Options {
                coverage: Coverage::All {},
                depth: *depth.end(),
            },
        })?;
        search.quick_min_depth = Some(*depth.start());
        Ok((board, search))
    }

    fn validate(request: Request) -> Result<(Chess, Search), Error> {
        Self::validate_history(request, &[])
    }

    fn validate_history(request: Request, moves: &[String]) -> Result<(Chess, Search), Error> {
        Self::validate_history_with_limit(request, moves, 18)
    }

    fn validate_history_with_limit(
        Request { fen, options }: Request,
        moves: &[String],
        max_depth: u8,
    ) -> Result<(Chess, Search), Error> {
        let invalid = |reason| Error::InvalidRequest { reason };
        let fields = fen.split_ascii_whitespace();
        if fen.len() > MAX_FEN_BYTES
            || !fen
                .bytes()
                .all(|byte| (byte.is_ascii_graphic() && byte != b'_') || byte == b' ')
            || fields.clone().count() != 6
        {
            return Err(invalid("expected a complete standard-chess FEN"));
        }
        let mut counters = fields.clone().rev();
        let fullmove = counters.next().unwrap_or_default();
        let halfmove = counters.next().unwrap_or_default();
        if !fullmove.bytes().all(|byte| byte.is_ascii_digit())
            || !fullmove.bytes().any(|byte| byte != b'0')
            || !halfmove.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(invalid("invalid FEN move counters"));
        }
        let fen: Fen = fen
            .parse()
            .map_err(|_| invalid("invalid standard-chess FEN"))?;
        let mut board: Chess = fen
            .into_position(MODE)
            .map_err(|_| invalid("invalid standard-chess position"))?;
        // Shakmaty also accepts variant encodings and normalizes some malformed
        // fields. The standard placement and castling fields must round-trip.
        let standard_fen = Fen::from_position(&board, EnPassantMode::Legal).to_string();
        let standard_fields = standard_fen.split_ascii_whitespace();
        if fields
            .step_by(2)
            .take(2)
            .ne(standard_fields.step_by(2).take(2))
        {
            return Err(invalid(
                "expected standard piece placement and castling fields",
            ));
        }
        // The command carries both the initial FEN and the replayed position.
        let counters_supported = |board: &Chess| {
            board.halfmoves() <= 32_767 && board.fullmoves().get() <= 100_000
        };
        if !counters_supported(&board) {
            return Err(invalid("FEN counters exceed Stockfish limits"));
        }
        let mut position_command = format!("position fen {standard_fen}");
        if moves.len() > MAX_HISTORY_PLIES {
            return Err(invalid("game history exceeds the ply limit"));
        }
        if !moves.is_empty() {
            position_command.push_str(" moves");
        }
        for movement in moves {
            if !(4..=5).contains(&movement.len()) {
                return Err(invalid("invalid UCI history move"));
            }
            let uci: UciMove = movement.parse().map_err(|_| invalid("invalid UCI history move"))?;
            let play = uci.to_move(&board).map_err(|_| invalid("illegal UCI history move"))?;
            position_command.push(' ');
            position_command.push_str(&UciMove::from_move(play, MODE).to_string());
            board.play_unchecked(play);
        }
        position_command.push('\n');
        // These are the Stockfish 19 limits for the FEN counters.
        if !counters_supported(&board) {
            return Err(invalid("FEN counters exceed Stockfish limits"));
        }
        if !(1..=max_depth).contains(&options.depth) {
            return Err(invalid("depth outside the supported range"));
        }
        let legal: HashSet<_> = board
            .legal_moves()
            .into_iter()
            .map(|play| UciMove::from_move(play, MODE))
            .collect();
        let strongest_only = matches!(&options.coverage, Coverage::BestOf { .. });
        let (roots, lines, restricted) = match options.coverage {
            Coverage::All {} => {
                let count = legal.len();
                (legal, count, false)
            }
            Coverage::Top { count } if (1..=10).contains(&count) => {
                let count = usize::from(count).min(legal.len());
                (legal, count, false)
            }
            Coverage::Top { .. } => return Err(invalid("top count must be between 1 and 10")),
            Coverage::Moves { moves } | Coverage::BestOf { moves } => {
                if moves.is_empty() || moves.len() > MAX_ROOTS {
                    return Err(invalid("expected a nonempty set of legal moves"));
                }
                let mut roots = HashSet::with_capacity(moves.len());
                for play in moves {
                    let play = play
                        .parse::<UciMove>()
                        .map_err(|_| invalid("invalid UCI move"))?;
                    if !legal.contains(&play) || !roots.insert(play) {
                        return Err(invalid("candidate moves must be legal and distinct"));
                    }
                }
                let count = if strongest_only { 1 } else { roots.len() };
                (roots, count, true)
            }
        };
        Ok((
            board,
            Search {
                depth: options.depth,
                lines,
                roots,
                restricted,
                quick_min_depth: None,
                position_command,
            },
        ))
    }

    fn cache_key(&self, engine: [u8; 32]) -> String {
        use sha2::{Digest, Sha256};
        // Managed Stockfish uses embedded networks and fixed UCI options.
        let position = Sha256::digest(self.position_command.as_bytes());
        let mut analysis = Sha256::new();
        analysis.update(b"tempo-stockfish-v1\0threads=1\0hash=16\0");
        analysis.update(position);
        analysis.update(engine);
        analysis.update((self.lines as u32).to_be_bytes());
        analysis.update([self.quick_min_depth.unwrap_or(0)]);
        analysis.update(self.command());
        format!("{:x}", analysis.finalize())
    }

    fn accepts_cached(&self, board: &Chess, analysis: &Analysis) -> bool {
        let Analysis::Evaluated { engine, depth, lines } = analysis else {
            return false;
        };
        let mut seen = HashSet::new();
        engine.starts_with("Stockfish ") && engine.len() <= 138
            && (self.quick_min_depth.unwrap_or(self.depth)..=self.depth).contains(depth)
            && lines.len() == self.lines
            && lines.iter().all(|line| {
                (!matches!(line.score, Score::Mate { moves: 0, .. }))
                    && (self.quick_min_depth.is_none() || line.variation.len() == 1)
                    && uci::parse_variation(board, line.variation.iter().map(String::as_str))
                        .is_ok_and(|(root, variation)| {
                            self.roots.contains(&root) && root.to_string() == line.first_move
                                && variation == line.variation && seen.insert(root)
                        })
            })
    }

    fn command(&self) -> String {
        let mut command = format!("go depth {}", self.depth);
        if self.quick_min_depth.is_some() {
            command.push_str(" movetime 200 nodes 200000");
        }
        if self.restricted {
            let mut roots: Vec<_> = self.roots.iter().map(ToString::to_string).collect();
            roots.sort_unstable();
            command.push_str(" searchmoves ");
            command.push_str(&roots.join(" "));
        }
        command.push('\n');
        command
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;

    const START: &str = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";

    fn request() -> Request {
        Request {
            fen: START.into(),
            options: Options {
                coverage: Coverage::Moves { moves: vec!["e7e5".into()] },
                depth: 14,
            },
        }
    }

    #[test]
    fn analysis_address_is_stable_across_root_order_and_distinguishes_search_inputs() {
        let search = |fen: &str, roots: &[&str], depth| {
            Search::validate(Request {
                fen: fen.into(),
                options: Options {
                    depth,
                    coverage: Coverage::Moves { moves: roots.iter().map(|root| (*root).into()).collect() },
                },
            }).unwrap().1
        };
        let engine = [1; 32];
        let baseline = search(START, &["e2e4", "d2d4"], 10).cache_key(engine);
        assert_eq!(baseline.len(), 64);
        assert_eq!(baseline, search(START, &["d2d4", "e2e4"], 10).cache_key(engine));
        assert_ne!(baseline, search(START, &["e2e4", "d2d4"], 11).cache_key(engine));
        assert_ne!(baseline, search(START, &["e2e4"], 10).cache_key(engine));
        assert_ne!(baseline, search(START, &["e2e4", "d2d4"], 10).cache_key([2; 32]));
        assert_ne!(baseline, search(&START.replace("0 1", "1 1"), &["e2e4", "d2d4"], 10).cache_key(engine));

        let (board, with_history) = Search::validate_history(request(), &["e2e4".into()]).unwrap();
        let position = Fen::from_position(&board, EnPassantMode::Legal).to_string();
        assert_ne!(with_history.cache_key(engine), search(&position, &["e7e5"], 14).cache_key(engine));
    }

    #[test]
    fn restricted_roots_use_the_position_after_legal_history() {
        let Ok((board, search)) = Search::validate_history(request(), &["e2e4".into()]) else {
            panic!("legal history and root were rejected");
        };
        assert_eq!(board.turn(), Color::Black);
        assert_eq!(search.position_command, format!("position fen {START} moves e2e4\n"));
        assert_eq!(search.command(), "go depth 14 searchmoves e7e5\n");
        assert!(Search::validate(request()).is_err());
        assert!(Search::validate_history(request(), &["e7e5".into()]).is_err());
        assert!(Search::validate_history(request(), &["e2e4\n".into()]).is_err());
        assert!(Search::validate_history(request(), &vec!["e2e4".into(); 1025]).is_err());
    }
}
