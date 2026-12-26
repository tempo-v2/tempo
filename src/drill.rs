//! Disposable, ungraded repertoire repetitions. Sessions live only in this runtime.
mod position;

use crate::{
    ApiError, application::App, catalog, chess, drill_routes as route, drill_signals, optional_read,
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRef, FromRequest, Request, State},
    response::{IntoResponse, Response},
    routing::post,
};
use pgn_reader::shakmaty::{Chess, Position};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fmt,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const SESSION_LIMIT: usize = 32;
const IDLE_LIMIT: Duration = Duration::from_secs(30 * 60);

#[cfg(test)]
pub(crate) static HTTP_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug)]
pub enum Conflict {
    Expired,
    Revision,
}
impl Conflict {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Expired => "drill_session_expired",
            Self::Revision => "drill_revision_conflict",
        }
    }
}
impl fmt::Display for Conflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Expired => "Drill session expired. Start a new drill.",
            Self::Revision => "This drill has already advanced.",
        })
    }
}
impl std::error::Error for Conflict {}

#[derive(Clone)]
pub(super) struct Service {
    database: PathBuf,
    sessions: Arc<Mutex<HashMap<String, Slot>>>,
}
#[derive(Clone)]
struct Slot {
    touched: Instant,
    state: Arc<Mutex<Option<Session>>>,
}

impl FromRef<App> for Service {
    fn from_ref(app: &App) -> Self {
        app.drill.clone()
    }
}
impl Service {
    fn slot(&self, id: &str, create: bool) -> Result<Arc<Mutex<Option<Session>>>> {
        ensure!(
            id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid drill session"
        );
        let mut slots = self
            .sessions
            .try_lock()
            .map_err(|_| optional_read::Unavailable)?;
        slots.retain(|_, slot| {
            if slot.touched.elapsed() >= IDLE_LIMIT {
                return false;
            }
            // A failed or cancelled start leaves no session. Reclaim its placeholder
            // once the physical reader has released its reference.
            Arc::strong_count(&slot.state) > 1
                || slot.state.try_lock().is_ok_and(|state| state.is_some())
        });
        if let Some(slot) = slots.get_mut(id) {
            slot.touched = Instant::now();
            return Ok(slot.state.clone());
        }
        ensure!(create, Conflict::Expired);
        ensure!(slots.len() < SESSION_LIMIT, optional_read::Unavailable);
        let slot = Slot {
            touched: Instant::now(),
            state: Default::default(),
        };
        slots.insert(id.to_owned(), slot.clone());
        Ok(slot.state)
    }

    pub fn new(database: PathBuf) -> Self {
        Self {
            database,
            sessions: Default::default(),
        }
    }
}
#[derive(Deserialize)]
struct StartRequest {
    session_id: String,
    color: String,
    repertoire_id: Option<String>,
    repertoire_ids: Option<Vec<String>>,
    line: Option<String>,
    dataset: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct Scope(Arc<[String]>);

impl Scope {
    fn new(mut ids: Vec<String>) -> Result<Self> {
        ensure!(
            ids.iter().all(|id| !id.is_empty()),
            "Invalid repertoire filter"
        );
        ids.sort_unstable();
        ids.dedup();
        Ok(Self(ids.into()))
    }

    fn next(&self, db: &Connection, color: &str, after: &str) -> Result<Option<String>> {
        if self.0.is_empty() {
            return catalog::next_repertoire(db, color, after);
        }
        let index = self.0.partition_point(|id| id.as_str() <= after);
        Ok(self.0.get(index).cloned())
    }
}

#[derive(Clone)]
struct Start {
    session_id: String,
    scope: Scope,
    color: String,
    line: Option<String>,
    dataset: Option<String>,
}

#[derive(Deserialize)]
struct Filter {
    #[serde(flatten)]
    cursor: Cursor,
    repertoire_ids: Vec<String>,
}
#[derive(Deserialize, Serialize)]
struct Cursor {
    incarnation: String,
    session_id: String,
    revision: u64,
}
#[derive(Deserialize)]
struct Resume {
    session_id: String,
    incarnation: Option<String>,
}
#[derive(Deserialize)]
struct Move {
    #[serde(flatten)]
    cursor: Cursor,
    uci: String,
}
#[derive(Clone, PartialEq)]
enum Action {
    Move(String),
    Reveal,
    Restart,
    Continue,
    Filter(Scope),
}
#[derive(Clone, Serialize)]
struct Playback {
    before: String,
    moves: Vec<String>,
    reset: bool,
}

#[derive(Clone, Serialize)]
struct View {
    incarnation: String,
    session_id: String,
    revision: u64,
    fen: String,
    color: String,
    status: &'static str,
    legal_moves: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_move: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    revealed_uci: Option<String>,
    repertoire_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    playback: Option<Playback>,
}
#[derive(Clone)]
struct Session {
    source: Start,
    initial_scope: Scope,
    root: Option<route::Root>,
    preparing: Option<Search>,
    prefix: Vec<String>,
    exact_reply: Option<String>,
    board: Chess,
    view: View,
    last_action: Option<Action>,
    last_revision: Option<u64>,
}

// Filter requests carry a list of IDs. Other commands retain their 1 KiB bound.
const FILTER_BODY_LIMIT: usize = 64 * 1024;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(
            "/api/drill/position",
            post(position::resolve).layer(DefaultBodyLimit::max(FILTER_BODY_LIMIT)),
        )
        .route(
            "/api/drill/start",
            post(start).layer(DefaultBodyLimit::max(FILTER_BODY_LIMIT)),
        )
        .route(
            "/api/drill/filter",
            post(filter).layer(DefaultBodyLimit::max(FILTER_BODY_LIMIT)),
        )
        .route(
            "/api/drill/move",
            post(play).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/drill/reveal",
            post(reveal).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/drill/restart",
            post(restart).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/drill/continue",
            post(continue_page).layer(DefaultBodyLimit::max(1024)),
        )
        .route("/api/drill/stop-cursor", post(stop_cursor).layer(DefaultBodyLimit::max(1024)))
        .route("/api/drill/resume", post(resume).layer(DefaultBodyLimit::max(1024)))
        .route(
            "/api/drill/stop",
            post(stop).layer(DefaultBodyLimit::max(1024)),
        )
}

#[derive(Clone)]
struct Search {
    repertoire: String,
    // Starting after an issued repertoire wraps once, ending at that repertoire.
    wrap_at: Option<String>,
    wrapped: bool,
    include_wrap_end: bool,
    roots: Option<route::RootCursor>,
}

impl Search {
    fn advance(&mut self, read: &Read<'_>, source: &Start) -> Result<bool> {
        let mut next = source
            .scope
            .next(read.db, &source.color, &self.repertoire)?;
        if next.is_none() && !self.wrapped && self.wrap_at.is_some() {
            self.wrapped = true;
            next = source.scope.next(read.db, &source.color, "")?;
        }
        let next = next.filter(|id| {
            !self.wrapped
                || self
                    .wrap_at
                    .as_ref()
                    .is_some_and(|last| id < last || (self.include_wrap_end && id == last))
        });
        if let Some(id) = next {
            self.repertoire = id;
            self.roots = None;
            return Ok(true);
        }
        Ok(false)
    }
}

struct Read<'a> {
    draw: fn() -> f64,
    db: &'a Connection,
}
impl Read<'_> {
    fn current(&self, session: &Session, root: &route::Root) -> Result<bool> {
        if !route::current(self.db, &root.repertoire, root)? {
            return Ok(false);
        }
        match &session.exact_reply {
            Some(version) => route::current_reply(self.db, root, &session.board, version),
            None => Ok(true),
        }
    }
    fn moves(&self, root: &route::Root, prefix: &[String]) -> Result<Vec<route::Move>> {
        route::moves(self.db, &root.repertoire, root, prefix)
    }
    fn choose(
        &self,
        root: &route::Root,
        prefix: &[String],
        moves: &[route::Move],
    ) -> Result<usize> {
        if moves.len() == 1 {
            return Ok(0);
        }
        let branches =
            drill_signals::branches(self.db, &root.repertoire, &root.fen, prefix, moves)?;
        ensure!(
            branches.len() == moves.len(),
            "Incomplete drill branch evidence"
        );
        Ok(sample(&branches, (self.draw)()))
    }
}

fn sample(branches: &[drill_signals::Signal], draw: f64) -> usize {
    let n = branches.len() as f64;
    let misses = branches
        .iter()
        .try_fold(0.0, |total, b| b.misses.map(|count| total + count as f64))
        .filter(|total| *total > 0.0);
    let maia = branches
        .iter()
        .try_fold(0.0, |total, b| {
            b.maia
                .filter(|p| p.is_finite() && (0.0..=1.0).contains(p))
                .map(|p| total + p)
        })
        .filter(|sum| *sum > 0.0);
    let mut cumulative = 0.0;
    for (i, b) in branches.iter().enumerate() {
        let miss_share = misses.map(|total| (b.misses.unwrap() as f64 + 1.0) / (total + n));
        let maia_share = maia.map(|total| b.maia.unwrap() / total);
        cumulative += match (maia_share, miss_share) {
            (Some(p), Some(m)) => (p + m) * 0.5,
            (Some(p), None) => 0.99 * p + 0.01 / n,
            (None, Some(m)) => m,
            (None, None) => 1.0 / n,
        };
        if draw < cumulative {
            return i;
        }
    }
    branches.len() - 1
}
impl Session {
    /// Reauthorize the entire response, including automatic replies,
    /// retained reveals and a move's correctness, on every delivery.
    fn check_disclosure(&self, withheld: &[String], stopped: &dyn Fn() -> bool) -> Result<()> {
        if let Some(root) = &self.root
            && !withheld.is_empty()
        {
            // The published exact path checks every move origin below. Its
            // terminal board has no issued reply to expose or grade.
            if self.source.line.is_none() || self.exact_reply.is_some() || self.view.revealed_uci.is_some() {
                crate::study_disclosure::check_opening_positions(
                    &[chess::position_id(&self.board)], withheld,
                )?;
            }
            root.check_disclosure(&self.prefix, withheld, stopped)?;
        }
        Ok(())
    }

    fn new(read: &Read<'_>, source: Start, id: String) -> Result<Self> {
        let mut s = Self {
            board: Chess::default(),
            root: None,
            preparing: None,
            prefix: Vec::new(),
            exact_reply: None,
            view: View {
                incarnation: format!("{:032x}", rand::random::<u128>()),
                session_id: id,
                revision: 0,
                fen: String::new(),
                color: source.color.clone(),
                status: "empty",
                legal_moves: Vec::new(),
                last_move: None,
                revealed_uci: None,
                repertoire_ids: source.scope.0.to_vec(),
                playback: None,
            },
            initial_scope: source.scope.clone(),
            source,
            last_action: None,
            last_revision: None,
        };
        s.reset(read, None, false)?;
        Ok(s)
    }

    fn reset(&mut self, read: &Read<'_>, prior: Option<String>, rotate: bool) -> Result<()> {
        let after = if rotate {
            prior.as_deref().unwrap_or("")
        } else {
            ""
        };
        if self.source.line.is_some() {
            self.preparing = None;
            return self.prepare_page(read);
        }
        self.preparing = match prior.as_ref().filter(|_| !rotate) {
            Some(repertoire) => Some(Search {
                repertoire: repertoire.clone(),
                wrap_at: Some(repertoire.clone()),
                wrapped: false,
                include_wrap_end: false,
                roots: None,
            }),
            None => {
                let mut repertoire = self.source.scope.next(read.db, &self.source.color, after)?;
                let wrapped = repertoire.is_none() && prior.is_some();
                if wrapped {
                    repertoire = self.source.scope.next(read.db, &self.source.color, "")?;
                }
                repertoire.map(|repertoire| Search {
                    repertoire,
                    wrap_at: prior,
                    wrapped,
                    include_wrap_end: true,
                    roots: None,
                })
            }
        };
        self.prepare_page(read)
    }

    fn prepare_page(&mut self, read: &Read<'_>) -> Result<()> {
        self.view.playback = None;
        self.root = None;
        if let Some(line) = &self.source.line {
            let repertoire = self
                .source
                .scope
                .0
                .first()
                .context("Missing exact line repertoire")?;
            self.root = route::exact_root(read.db, repertoire, &self.source.color, line)?;
        }
        if let Some(mut search) = self.preparing.take() {
            match route::root_page(
                read.db,
                &search.repertoire,
                &self.source.color,
                search.roots.take(),
            )? {
                route::RootPage::More(cursor) => {
                    search.roots = Some(cursor);
                    self.preparing = Some(search);
                }
                route::RootPage::Done(Some(root)) => self.root = Some(root),
                route::RootPage::Done(None) => {
                    if search.advance(read, &self.source)? {
                        self.preparing = Some(search);
                    }
                }
            }
        }
        if self.preparing.is_some() {
            self.view.status = "preparing";
            self.view.fen.clear();
            self.view.legal_moves.clear();
            self.view.last_move = None;
            self.view.revealed_uci = None;
            self.prefix.clear();
            return Ok(());
        }
        self.prefix.clear();
        self.view.revealed_uci = None;
        self.view.last_move = None;
        if let Some(root) = &self.root {
            ensure!(root.color == self.source.color, "Invalid repertoire color");
            self.board = chess::position(&root.fen)?;
            self.view.playback = Some(Playback {
                before: chess::fen(&self.board),
                moves: Vec::new(),
                reset: true,
            });
        } else {
            self.board = Chess::default();
        }
        self.offer(read)
    }
    fn advance(&mut self, uci: &str) -> Result<()> {
        ensure!(
            self.prefix.len() < chess::MAX_PLIES,
            "Drill route exceeds move limit"
        );
        let m = chess::parse_move(&self.board, uci)?;
        self.board.play_unchecked(m);
        self.prefix.push(uci.to_owned());
        self.view.last_move = Some(uci.to_owned());
        if let Some(playback) = &mut self.view.playback {
            playback.moves.push(uci.to_owned());
        }
        Ok(())
    }
    fn offer(&mut self, read: &Read<'_>) -> Result<()> {
        let mut playable = false;
        self.exact_reply = None;
        if let Some(last) = self.root.as_ref()
            .and_then(|root| root.terminal_opponent_move(&self.board, &self.prefix))
        {
            self.advance(&last)?;
        } else if let Some(root) = &self.root {
            let next = read.moves(root, &self.prefix)?;
            if !next.is_empty() {
                let i = if chess::color_name(self.board.turn()) != self.source.color {
                    let i = read.choose(root, &self.prefix, &next)?;
                    self.advance(&next[i].uci)?;
                    i
                } else {
                    0
                };
                if self.source.line.is_some() {
                    self.exact_reply = Some(next[i].answer_version.clone());
                }
                playable = true;
            }
        }
        self.view.fen = chess::fen(&self.board);
        self.view.legal_moves = if playable {
            chess::legal(&self.board)
        } else {
            Vec::new()
        };
        self.view.status = if playable {
            "playing"
        } else if self.prefix.is_empty() {
            "empty"
        } else {
            "complete"
        };
        Ok(())
    }
    fn execute(&mut self, read: &Read<'_>, rev: u64, action: Action) -> Result<()> {
        let replay = self.last_action.as_ref() == Some(&action) && self.last_revision == Some(rev);
        ensure!(replay || rev == self.view.revision, Conflict::Revision);
        let current = match &self.root {
            Some(root) if replay || !matches!(action, Action::Filter(_)) => {
                read.current(self, root)?
            }
            _ => false,
        };
        if (current || self.root.is_none()) && replay {
            return Ok(());
        }
        ensure!(
            self.view.revealed_uci.is_none() || !matches!(&action, Action::Restart | Action::Filter(_)),
            Conflict::Revision
        );
        self.view.playback = None;
        if let Action::Filter(scope) = &action {
            ensure!(self.source.dataset.is_none(), Conflict::Revision);
            self.source.scope = scope.clone();
            self.view.repertoire_ids = scope.0.to_vec();
            self.reset(read, None, false)?;
        } else if action == Action::Continue && self.preparing.is_some() {
            self.prepare_page(read)?;
        } else if action == Action::Continue && !replay {
            return Err(Conflict::Revision.into());
        } else if !current || action == Action::Restart {
            let prior = self.root.as_ref().map(|root| root.repertoire.clone());
            self.reset(read, prior, self.view.status == "complete")?;
            if !current && self.view.status == "playing" && action != Action::Restart {
                self.view.status = "reset";
            }
        } else {
            ensure!(
                !matches!(self.view.status, "complete" | "empty"),
                Conflict::Revision
            );
            let root = self.root.as_ref().expect("checked current root");
            let moves = read.moves(root, &self.prefix)?;
            ensure!(!moves.is_empty(), "Drill route unavailable");
            match &action {
                Action::Reveal => self.view.revealed_uci = Some(moves[0].uci.clone()),
                Action::Move(m) if self.view.revealed_uci.as_ref().is_none_or(|guide| guide == m) && moves.iter().any(|movement| &movement.uci == m) => {
                    self.view.playback = Some(Playback {
                        before: self.view.fen.clone(),
                        moves: Vec::new(),
                        reset: false,
                    });
                    self.advance(m)?;
                    self.view.revealed_uci = None;
                    self.offer(read)?;
                }
                Action::Move(_) => {
                    self.view.status = "wrong";
                    if self.view.revealed_uci.is_none() {
                        self.view.revealed_uci = Some(moves[0].uci.clone());
                    }
                }
                Action::Restart | Action::Continue | Action::Filter(_) => unreachable!(),
            }
        }
        self.view.revision += 1;
        self.last_action = Some(action);
        self.last_revision = Some(rev);
        Ok(())
    }
}

// Acquire before the first body frame. SQL operations transfer the same permit
// to their physical worker, which retains it after caller cancellation.
struct Command<T> {
    input: T,
    admission: optional_read::Admission,
    deadline: Instant,
}

impl<T: serde::de::DeserializeOwned + Send, S: Send + Sync> FromRequest<S> for Command<T> {
    type Rejection = Response;
    async fn from_request(request: Request, state: &S) -> Result<Self, Response> {
        Self::receive(request, state, optional_read::Reader::Drill).await
    }
}

impl<T: serde::de::DeserializeOwned + Send> Command<T> {
    async fn receive<S: Send + Sync>(
        request: Request,
        state: &S,
        reader: optional_read::Reader,
    ) -> Result<Self, Response> {
        let deadline = Instant::now() + optional_read::DEADLINE;
        let admission = optional_read::Admission::new(reader, deadline)
            .map_err(|e| ApiError(e).into_response())?;
        let Json(input) =
            tokio::time::timeout_at(deadline.into(), Json::from_request(request, state))
                .await
                .map_err(|_| ApiError(optional_read::Unavailable.into()).into_response())?
                .map_err(IntoResponse::into_response)?;
        Ok(Self {
            input,
            admission,
            deadline,
        })
    }
}

fn publish(
    state: &mut Option<Session>,
    next: Session,
    withheld: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<View> {
    next.check_disclosure(withheld, stopped)?;
    let view = next.view.clone();
    ensure!(!stopped(), optional_read::Unavailable);
    *state = Some(next);
    Ok(view)
}

async fn start(
    State(service): State<Service>,
    Command {
        input, admission, ..
    }: Command<StartRequest>,
) -> Result<Response, ApiError> {
    if !matches!(input.color.as_str(), "white" | "black") {
        return Err(ApiError(anyhow::anyhow!("Invalid drill color")));
    }
    if input.repertoire_id.is_some() && input.repertoire_ids.is_some() {
        return Err(ApiError(anyhow::anyhow!("Send one repertoire filter")));
    }
    let ids = input
        .repertoire_ids
        .unwrap_or_else(|| input.repertoire_id.into_iter().collect());
    if input
        .line
        .as_ref()
        .is_some_and(|line| input.dataset.is_none() || line.is_empty() || line.len() > 128)
        || input.dataset.as_ref().is_some_and(|dataset| {
            dataset.is_empty() || dataset.len() > 64 || ids.len() != 1 || ids[0].len() > 128
        })
    {
        return Err(ApiError(anyhow::anyhow!(
            "Selected recall requires a dataset and one repertoire"
        )));
    }
    let source = Start {
        session_id: input.session_id,
        color: input.color,
        scope: Scope::new(ids).map_err(ApiError)?,
        line: input.line,
        dataset: input.dataset,
    };
    let slot = service.slot(&source.session_id, true).map_err(ApiError)?;
    admission
        .project(
            service.database,
            optional_read::VM_BUDGET,
            move |db, stopped| {
                let mut saved = slot.try_lock().map_err(|_| optional_read::Unavailable)?;
                let tx = db.transaction()?;
                if let Some(expected) = &source.dataset {
                    crate::db::check_dataset(&tx, expected)?;
                }
                let read = Read {
                    draw: rand::random,
                    db: &tx,
                };
                let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
                if let Some(existing) = saved.as_mut() {
                    ensure!(
                        existing.initial_scope == source.scope
                            && existing.source.color == source.color
                            && existing.source.line == source.line
                            && existing.source.dataset == source.dataset,
                        Conflict::Revision
                    );
                    if let Some(root) = &existing.root {
                        if !read.current(existing, root)? {
                            let mut next = existing.clone();
                            next.reset(&read, Some(root.repertoire.clone()), false)?;
                            next.view.revision += 1;
                            next.last_action = None;
                            return publish(&mut saved, next, &withheld, stopped);
                        }
                    }
                    existing.check_disclosure(&withheld, stopped)?;
                    return Ok(existing.view.clone());
                }
                let id = source.session_id.clone();
                publish(&mut saved, Session::new(&read, source, id)?, &withheld, stopped)
            },
            optional_read::encode,
        )
        .await
        .map(crate::json_view::json_view)
        .map_err(ApiError)
}
async fn run(
    service: Service,
    admission: optional_read::Admission,
    cursor: Cursor,
    action: Action,
) -> Result<Response, ApiError> {
    let slot = service.slot(&cursor.session_id, false).map_err(ApiError)?;
    admission
        .project(
            service.database,
            optional_read::VM_BUDGET,
            move |db, stopped| {
                let mut state = slot.try_lock().map_err(|_| optional_read::Unavailable)?;
                let saved = state.as_mut().ok_or(Conflict::Expired)?;
                ensure!(
                    saved.view.incarnation == cursor.incarnation,
                    Conflict::Expired
                );
                let mut next = saved.clone();
                let tx = db.transaction()?;
                if let Some(expected) = &next.source.dataset {
                    crate::db::check_dataset(&tx, expected)?;
                }
                let read = Read {
                    draw: rand::random,
                    db: &tx,
                };
                let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
                // Check before interpreting a guess so correct and incorrect
                // guesses cannot be distinguished at a protected decision.
                next.check_disclosure(&withheld, stopped)?;
                next.execute(&read, cursor.revision, action)?;

                publish(&mut state, next, &withheld, stopped)
            },
            optional_read::encode,
        )
        .await
        .map(crate::json_view::json_view)
        .map_err(ApiError)
}
async fn filter(State(s): State<Service>, cmd: Command<Filter>) -> Result<Response, ApiError> {
    let scope = Scope::new(cmd.input.repertoire_ids).map_err(ApiError)?;
    run(s, cmd.admission, cmd.input.cursor, Action::Filter(scope)).await
}
async fn play(State(s): State<Service>, cmd: Command<Move>) -> Result<Response, ApiError> {
    run(
        s,
        cmd.admission,
        cmd.input.cursor,
        Action::Move(cmd.input.uci),
    )
    .await
}
async fn reveal(State(s): State<Service>, cmd: Command<Cursor>) -> Result<Response, ApiError> {
    run(s, cmd.admission, cmd.input, Action::Reveal).await
}
async fn restart(State(s): State<Service>, cmd: Command<Cursor>) -> Result<Response, ApiError> {
    run(s, cmd.admission, cmd.input, Action::Restart).await
}
async fn continue_page(
    State(s): State<Service>,
    cmd: Command<Cursor>,
) -> Result<Response, ApiError> {
    run(s, cmd.admission, cmd.input, Action::Continue).await
}
/// Read the existing session, including after a lost reply. Unlike Start,
/// this cannot allocate a new session or reset its issued route.
async fn resume(State(service): State<Service>, cmd: Command<Resume>) -> Result<Response, ApiError> {
    let slot = service.slot(&cmd.input.session_id, false).map_err(ApiError)?;
    cmd.admission
        .project(
            service.database,
            optional_read::VM_BUDGET,
            move |db, stopped| {
                let state = slot.try_lock().map_err(|_| optional_read::Unavailable)?;
                let session = state.as_ref().ok_or(Conflict::Expired)?;
                ensure!(
                    cmd.input.incarnation.as_ref().is_none_or(|id| id == &session.view.incarnation),
                    Conflict::Expired
                );
                let tx = db.transaction()?;
                if let Some(expected) = &session.source.dataset {
                    crate::db::check_dataset(&tx, expected)?;
                }
                // Resume is read-only. Refuse a stale presentation without
                // replacing the cursor needed to stop the old repetition.
                if let Some(root) = &session.root {
                    let read = Read { db: &tx, draw: rand::random };
                    ensure!(read.current(session, root)?, Conflict::Expired);
                }
                let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
                session.check_disclosure(&withheld, stopped)?;
                Ok(session.view.clone())
            },
            optional_read::encode,
        )
        .await
        .map(crate::json_view::json_view)
        .map_err(ApiError)
}

// Stop recovery addresses a disposable session, never its exercise. Do
// not allocate, extend the idle lifetime or open a database to return it.
async fn stop_cursor(
    State(service): State<Service>,
    cmd: Command<Resume>,
) -> Result<Json<Cursor>, ApiError> {
    let slots = service.sessions.try_lock().map_err(|_| ApiError(optional_read::Unavailable.into()))?;
    let slot = slots.get(&cmd.input.session_id)
        .filter(|slot| slot.touched.elapsed() < IDLE_LIMIT)
        .ok_or_else(|| ApiError(Conflict::Expired.into()))?;
    let state = slot.state.try_lock().map_err(|_| ApiError(optional_read::Unavailable.into()))?;
    let session = state.as_ref().ok_or_else(|| ApiError(optional_read::Unavailable.into()))?;
    let view = &session.view;
    if cmd.input.incarnation.as_ref().is_some_and(|id| id != &view.incarnation) {
        return Err(ApiError(Conflict::Expired.into()));
    }
    if Instant::now() >= cmd.deadline {
        return Err(ApiError(optional_read::Unavailable.into()));
    }
    Ok(Json(Cursor {
        session_id: cmd.input.session_id,
        incarnation: view.incarnation.clone(),
        revision: view.revision,
    }))
}

async fn stop(
    State(s): State<Service>,
    cmd: Command<Cursor>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let mut slots = s
        .sessions
        .try_lock()
        .map_err(|_| ApiError(optional_read::Unavailable.into()))?;
    let cursor = &cmd.input;
    if let Some(slot) = slots.get(&cursor.session_id) {
        let state = slot
            .state
            .try_lock()
            .map_err(|_| ApiError(optional_read::Unavailable.into()))?;
        let session = state
            .as_ref()
            .ok_or_else(|| ApiError(Conflict::Expired.into()))?;
        if session.view.incarnation != cursor.incarnation {
            return Err(ApiError(Conflict::Expired.into()));
        }
        if session.view.revision != cursor.revision {
            return Err(ApiError(Conflict::Revision.into()));
        }
    }
    if Instant::now() >= cmd.deadline {
        return Err(ApiError(optional_read::Unavailable.into()));
    }
    slots.remove(&cursor.session_id);
    Ok(Json(serde_json::json!({"stopped":true})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use drill_signals::Signal;
    #[tokio::test]
    async fn resume_missing_session_does_not_allocate_a_replacement() -> Result<()> {
        let _drill = HTTP_TEST.lock().await;
        let directory = tempfile::tempdir()?;
        let service = Service::new(directory.path().join("unused.sqlite3"));
        let router = Router::new().route("/resume", post(resume)).with_state(service.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let response = reqwest::Client::new().post(format!("http://127.0.0.1:{port}/resume"))
            .json(&serde_json::json!({"session_id":"a".repeat(32),"incarnation":"old"})).send().await?;
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
        let value: serde_json::Value = response.json().await?;
        assert_eq!(value["code"], "drill_session_expired");
        assert!(service.sessions.lock().unwrap().is_empty());
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn position_ingress_does_not_block_recall() -> Result<()> {
        use serde_json::{Value, json};
        use tokio::io::AsyncWriteExt;
        let _drill = HTTP_TEST.lock().await;
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("rank-admission.sqlite3");
        let db = crate::db::Database::init(&path)?;
        let book = catalog::save_opening(&db, &serde_json::from_value(json!({
            "name":"Recall", "color":"white", "route":{"fen":"", "moves":["e2e4"]}
        }))?, None)?;
        db.execute("INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'", [])?;
        // This registration cannot supply a Drill session registry.
        let ranking = Router::new()
            .route("/position", post(position::resolve))
            .with_state(position::Source(path.clone()));
        let router = Router::new()
            .route("/start", post(start))
            .route("/move", post(play))
            .route("/resume", post(resume))
            .with_state(Service::new(path))
            .merge(ranking);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let client = reqwest::Client::builder().timeout(Duration::from_secs(2)).build()?;
        let send = async |operation: &str, input: &Value| -> Result<Value> {
            let response = client.post(format!("http://{address}/{operation}")).json(input).send().await?;
            ensure!(response.status().is_success(), "{operation} blocked: {}", response.status());
            Ok(response.json().await?)
        };
        let session = send("start", &json!({
            "dataset": crate::db::dataset(&db)?, "session_id":"1".repeat(32),
            "repertoire_ids":[book], "color":"white", "line":book
        })).await?;
        let mut stream = tokio::net::TcpStream::connect(address).await?;
        stream.write_all(format!(
            "POST /position HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{{"
        ).as_bytes()).await?;
        let position = optional_read::Reader::DrillPosition.slot();
        let drill = optional_read::Reader::Drill.slot();
        tokio::time::timeout(Duration::from_secs(1), async {
            while position.available_permits() != 0 && drill.available_permits() != 0 {
                tokio::task::yield_now().await;
            }
        }).await?;
        let cursor = json!({"session_id":session["session_id"],"incarnation":session["incarnation"],
            "revision":session["revision"],"uci":"e2e4"});
        assert_eq!(send("resume", &cursor).await?, session);
        assert_eq!(send("move", &cursor).await?["status"], "complete");
        assert_eq!(position.available_permits(), 0, "position request is still receiving");
        assert_eq!(drill.available_permits(), 1);
        drop(stream);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn blind_positions_fence_live_and_replayed_recall() -> Result<()> {
        use serde_json::{Value, json};
        let _drill = HTTP_TEST.lock().await;
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("blind-recall.sqlite3");
        let mut db = crate::db::Database::init(&path)?;
        let save = |moves: [&str; 3]| -> Result<String> {
            catalog::save_opening(&db, &serde_json::from_value(json!({
                "name":"Recall", "color":"white", "route":{"fen":"", "moves":moves}
            }))?, None)
        };
        let book = save(["e2e4", "e7e5", "g1f3"])?;
        let other = save(["d2d4", "d7d5", "c2c4"])?;
        let terminal = catalog::save_opening(&db, &serde_json::from_value(json!({
            "name":"Terminal", "color":"white", "route":{"fen":"", "moves":["e2e4","e7e5"]}
        }))?, None)?;
        db.execute("INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'", [])?;
        let dataset = crate::db::dataset(&db)?;
        let service = Service::new(path.clone());
        let ranking = Router::new()
            .route("/position", post(position::resolve))
            .with_state(position::Source(path));
        let router = Router::new()
            .route("/start", post(start))
            .route("/move", post(play))
            .route("/reveal", post(reveal))
            .route("/resume", post(resume))
            .route("/restart", post(restart))
            .route("/stop-cursor", post(stop_cursor))
            .route("/stop", post(stop))
            .with_state(service.clone())
            .merge(ranking);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let client = reqwest::Client::builder().timeout(Duration::from_secs(3)).build()?;
        let send = async |operation: &str, input: &Value| -> Result<(reqwest::StatusCode, Value)> {
            let response = client.post(format!("{origin}/{operation}")).json(input).send().await?;
            Ok((response.status(), response.json().await?))
        };
        let ok = async |operation: &str, input: &Value| -> Result<Value> {
            let (status, value) = send(operation, input).await?;
            ensure!(status.is_success(), "{operation}: {value}");
            Ok(value)
        };
        let ranked = ok("position", &json!({
            "dataset":dataset, "repertoire":book, "color":"white", "mode":"review",
            "revision":catalog::game_review_revision(&db, &book, "white")?, "moves":["e2e4","e7e5"]
        })).await?;
        assert_eq!(ranked["best"]["line"], book);
        let launch = |id: &str, rep: &str, line: Value| json!({
            "dataset":dataset, "session_id":id.repeat(32), "color":"white",
            "repertoire_ids":[rep], "line":line
        });
        let cursor = |view: &Value| json!({
            "session_id":view["session_id"],"incarnation":view["incarnation"],"revision":view["revision"]
        });
        let play_move = |view:&Value, uci:&str| {
            let mut input = cursor(view);
            input["uci"] = json!(uci);
            input
        };
        let selected = launch("1", &book, ranked["best"]["line"].clone());
        let first = ok("start", &selected).await?;
        let advance = play_move(&first, "e2e4");
        let active = ok("move", &advance).await?;
        assert_eq!(active["last_move"], "e7e5");
        let revealed = ok("reveal", &cursor(&active)).await?;
        assert_eq!(revealed["revealed_uci"], "g1f3");
        let ongoing = ok("start", &launch("2", &book, json!(book))).await?;
        let pending = ok("move", &play_move(&ongoing, "e2e4")).await?;
        let general = ok("start", &launch("3", &book, Value::Null)).await?;
        crate::opening_disclosure_tests::issue_blind_position(&mut db, &["e2e4", "e7e5"], "g1f3")?;
        let protected = async |operation: &str, input: &Value| -> Result<()> {
            let (status, value) = send(operation, input).await?;
            assert_eq!((status, value["code"].as_str()),
                (reqwest::StatusCode::CONFLICT, Some("opening_answer_withheld")), "{operation}: {value}");
            assert!(!value.to_string().contains("g1f3"));
            Ok(())
        };
        protected("reveal", &cursor(&pending)).await?;
        protected("move", &play_move(&pending, "d2d4")).await?;
        protected("move", &play_move(&pending, "g1f3")).await?;
        protected("restart", &cursor(&pending)).await?;
        protected("move", &play_move(&ongoing, "e2e4")).await?;
        protected("move", &play_move(&general, "e2e4")).await?;
        protected("reveal", &cursor(&active)).await?;
        protected("resume", &cursor(&revealed)).await?;
        assert_eq!(send("stop", &cursor(&active)).await?.0, reqwest::StatusCode::CONFLICT);
        let mut address = json!({"session_id":revealed["session_id"]});
        assert_eq!(ok("stop-cursor", &address).await?, cursor(&revealed));
        address["incarnation"] = json!("old");
        assert_eq!(send("stop-cursor", &address).await?.0, reqwest::StatusCode::CONFLICT);
        address["incarnation"] = revealed["incarnation"].clone();
        assert_eq!(ok("stop-cursor", &address).await?, cursor(&revealed));
        protected("start", &selected).await?;
        protected("start", &launch("4", &book, json!(book))).await?;
        assert_eq!(ok("start", &launch("5", &other, json!(other))).await?["status"], "playing");
        // A blind answer after e4 e5 blocks the exercises above. An exact
        // route ending there only plays the opponent's final move.
        let choice = ok("position", &json!({
            "dataset":dataset, "repertoire":terminal, "color":"white", "mode":"review",
            "revision":catalog::game_review_revision(&db, &terminal, "white")?, "moves":[]
        })).await?;
        assert_eq!(choice["best"]["line"], terminal);
        let start = ok("start", &launch("6", &terminal, choice["best"]["line"].clone())).await?;
        let move_input = play_move(&start, "e2e4");
        let completed = ok("move", &move_input).await?;
        assert_eq!(completed["status"], "complete");
        assert_eq!(completed["last_move"], "e7e5");
        assert_eq!(completed["legal_moves"], json!([]));
        assert!(completed.get("revealed_uci").is_none());
        assert!(!completed.to_string().contains("g1f3"));
        assert_eq!(ok("move", &move_input).await?, completed);
        assert_eq!(ok("resume", &cursor(&completed)).await?, completed);
        for view in [&pending, &revealed, &general] {
            assert_eq!(ok("stop", &cursor(view)).await?["stopped"], true,
                "withheld operations leave the original revision intact and stoppable");
        }
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn selected_line_recalls_its_own_branch_without_writing_learning() -> Result<()> {
        use serde_json::{Value, json};
        let _drill = HTTP_TEST.lock().await;
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("selected-line.sqlite3");
        let conn = crate::db::Database::init(&database)?;
        fn save(
            db: &Connection,
            name: &str,
            repertoire: Option<&str>,
            moves: [&str; 7],
        ) -> Result<String> {
            catalog::save_opening(
                db,
                &serde_json::from_value(json!({
                    "name":name, "color":"white", "route":{"fen":"", "moves":moves}
                }))?,
                repertoire,
            )
        }
        let book = save(
            &conn,
            "Other line",
            None,
            ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "g8f6", "d2d3"],
        )?;
        let line = save(
            &conn,
            "Giuoco Piano",
            Some(&book),
            ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "f8c5", "c2c3"],
        )?;
        conn.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM active_cards WHERE kind='opening'",
            [],
        )?;
        let dataset = crate::db::dataset(&conn)?;
        let revision = catalog::game_review_revision(&conn, &book, "white")?;
        let writer = crate::writer::Writer::start(conn, None)?;
        let app = Arc::new(crate::Runtime::new(database.clone(), writer.clone(), None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let origin = format!("http://127.0.0.1:{port}");
        let root = directory.path().to_owned();
        let server =
            tokio::spawn(
                async move { axum::serve(listener, crate::router(&root, port, app)).await },
            );
        let client = reqwest::Client::new();
        let post = |command: &'static str, body: Value| {
            let client = &client;
            let url = format!("{origin}/api/drill/{command}");
            let origin = &origin;
            async move {
                for attempt in 0..10 {
                    let reply = client
                        .post(&url)
                        .header(reqwest::header::ORIGIN, origin)
                        .json(&body)
                        .send()
                        .await?;
                    if reply.status() != reqwest::StatusCode::SERVICE_UNAVAILABLE || attempt == 9 {
                        return Ok::<_, anyhow::Error>(reply);
                    }
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
                unreachable!()
            }
        };
        let response = |command, body| async move {
            Ok::<_, anyhow::Error>(
                post(command, body)
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await?,
            )
        };
        let play = |view: &Value, uci| {
            response(
                "move",
                json!({
                    "session_id":view["session_id"],"incarnation":view["incarnation"],
                    "revision":view["revision"],"uci":uci
                }),
            )
        };
        let selection = json!({
            "session_id":"f0000000000000000000000000000000","color":"white",
            "repertoire_ids":[book],"line":line,"dataset":dataset
        });
        let mut unbound = selection.clone();
        unbound.as_object_mut().unwrap().remove("dataset");
        let run = async {
            let ranked = response("position", json!({
                "dataset":dataset, "repertoire":book, "color":"white", "mode":"review",
                "revision":revision,"moves":["e2e4","e7e5","g1f3","b8c6","f1c4","f8c5"]
            })).await?;
            assert_eq!(ranked["kind"], "page");
            assert_eq!(ranked["best"]["line"], line);
            assert_eq!(ranked["best"]["exact"], true);
            assert!(ranked["after"].is_null());
            assert_eq!(post("start", unbound).await?.status(), reqwest::StatusCode::BAD_REQUEST);
            for line in [Value::Null, json!(line)] {
                let mut stale = selection.clone();
                stale["line"] = line;
                stale["dataset"] = json!("other-profile");
                let result = post("start", stale).await?;
                assert_eq!(result.status(), reqwest::StatusCode::CONFLICT);
                assert_eq!(result.json::<Value>().await?["code"], "stale_dataset");
            }
            let mut repertoire = selection.clone();
            repertoire["session_id"] = json!("a0000000000000000000000000000000");
            repertoire.as_object_mut().unwrap().remove("line");
            let scoped = response("start", repertoire.clone()).await?;
            assert_eq!(scoped["status"], "playing");
            assert_eq!(response("start", repertoire).await?, scoped);
            assert_eq!(post("filter", json!({
                "session_id":scoped["session_id"], "incarnation":scoped["incarnation"],
                "revision":scoped["revision"], "repertoire_ids":[]
            })).await?.status(), reqwest::StatusCode::CONFLICT);

            let mut view = response("start", selection.clone()).await?;
            view = play(&view, "e2e4").await?;
            assert_eq!(view["last_move"], "e7e5");
            let mut parallel = selection.clone();
            parallel["session_id"] = json!("4".repeat(32));
            let before = response("start", parallel).await?;
            let before = play(&before, "e2e4").await?;
            let reveal = response("reveal", json!({
                "session_id":before["session_id"],"incarnation":before["incarnation"],"revision":before["revision"]
            })).await?;
            assert_eq!(reveal["revealed_uci"], "g1f3");
            let resume_address = json!({"session_id":reveal["session_id"],"incarnation":reveal["incarnation"]});
            let book_for_save = book.clone();
            writer.foreground(move |db| {
                let tx = db.transaction()?;
                save(&tx, "New sibling", Some(&book_for_save), ["e2e4","c7c5","g1f3","d7d6","d2d4","c5d4","f3d4"])?;
                tx.commit()?;
                Ok(())
            }).await?;
            assert_eq!(response("resume", resume_address.clone()).await?, reveal);
            view = play(&view, "g1f3").await?;
            assert_eq!(view["last_move"], "b8c6");
            assert_eq!(response("start", selection.clone()).await?, view);
            for (ply, expected) in [("f1c4", "f8c5"), ("c2c3", "c2c3")] {
                view = play(&view, ply).await?;
                assert_eq!(view["last_move"], expected);
            }
            assert_eq!(view["status"], "complete");
            let read = crate::db::Database::read(&database)?;
            let changed: i64 = read.query_row(
                "SELECT count(*) FROM learning WHERE last_at<>1 OR due_at<>2",
                [],
                |r| r.get(0),
            )?;
            let attempts: i64 =
                read.query_row("SELECT count(*) FROM attempts", [], |r| r.get(0))?;
            assert_eq!((changed, attempts), (0, 0));

            let cursor = |view: &Value| json!({
                "session_id":view["session_id"], "incarnation":view["incarnation"],
                "revision":view["revision"]
            });
            let unavailable_line = line.clone();
            let canonical = writer.foreground(move |db| {
                let canonical: String = db.query_row(
                    "SELECT canonical_route FROM openings WHERE id=?1",
                    [&unavailable_line],
                    |row| row.get(0),
                )?;
                crate::opening_catalog::set_test_canonical_route(db, &unavailable_line, None)?;
                Ok(canonical)
            }).await?;
            assert_eq!(response("stop-cursor", resume_address.clone()).await?, cursor(&reveal));
            let refused = post("resume", resume_address).await?;
            assert_eq!(refused.status(), reqwest::StatusCode::CONFLICT);
            let error = refused.json::<Value>().await?;
            assert_eq!(error["code"], "drill_session_expired");
            assert!(!error.to_string().contains("g1f3"));
            assert_eq!(response("stop", cursor(&reveal)).await?["stopped"], true);
            assert_eq!(response("stop", cursor(&reveal)).await?["stopped"], true);
            view = response("restart", cursor(&view)).await?;
            assert_eq!(view["status"], "empty");
            let restored_line = line.clone();
            writer.foreground(move |db| {
                crate::opening_catalog::set_test_canonical_route(db, &restored_line, Some(&canonical))
            }).await?;
            view = response("restart", cursor(&view)).await?;
            view = play(&view, "e2e4").await?;
            writer.foreground(|db| {
                db.execute("UPDATE metadata SET dataset='other-profile'", [])?;
                Ok(())
            }).await?;
            let move_result = post("move", json!({
                "session_id":view["session_id"], "incarnation":view["incarnation"],
                "revision":view["revision"], "uci":"g1f3"
            })).await?;
            assert_eq!(move_result.status(), reqwest::StatusCode::CONFLICT);
            assert_eq!(move_result.json::<Value>().await?["code"], "stale_dataset");
            assert_eq!(post("start", selection.clone()).await?.status(), reqwest::StatusCode::CONFLICT);

            let restore_dataset = dataset.clone();
            let current_position = chess::position_id(&chess::position(view["fen"].as_str().unwrap())?);
            writer.foreground(move |db| {
                let tx = db.transaction()?;
                tx.execute("UPDATE metadata SET dataset=?1", [&restore_dataset])?;
                let card = tx.query_row(
                    "SELECT id FROM active_opening_position WHERE (repertoire_id,color,position_id)=(?1,'white',?2)",
                    (&book, current_position),
                    |row| row.get::<_, String>(0),
                )?;
                // Withdraw the issued reply while the exact path and its prefix remain published.
                crate::opening_catalog::retire_reply(&tx, &card)?;
                tx.commit()?;
                Ok(())
            }).await?;
            view = play(&view, "g1f3").await?;
            assert_eq!(view["status"], "reset");
            assert_eq!(view["playback"]["moves"], json!([]));

            writer.foreground(move |db| crate::opening_catalog::archive_line(db, &line)).await?;
            view = play(&view, "e2e4").await?;
            assert_eq!(view["status"], "empty");
            assert!(view["legal_moves"].as_array().unwrap().is_empty());

            Ok::<_, anyhow::Error>(())
        }
        .await;
        server.abort();
        writer.close();
        run
    }

    #[tokio::test]
    async fn color_drill_rotates_and_replays_filters_at_the_introduction_boundary() -> Result<()> {
        use serde_json::{Value, json};
        let _drill = HTTP_TEST.lock().await;
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("filtered.sqlite3");
        let db = crate::db::Database::init(&path)?;
        let save = |name: &str, color, moves: &[&str]| {
            let input = serde_json::from_value(json!({
                "name":name, "color":color, "route":{"fen":"","moves":moves}
            }))?;
            catalog::save_opening(&db, &input, None)
        };
        let italian = save("Italian", "white", &["e2e4", "e7e5", "g1f3"])?;
        let gambit = save("King's Gambit", "white", &["e2e4", "e7e5", "f2f4"])?;
        let london = save("London", "white", &["d2d4", "d7d5", "c1f4"])?;
        let black = save("Black", "black", &["e2e4", "c7c5"])?;
        let locked = save("Locked", "white", &["c2c4"])?;
        // Italian's Nf3 exists in the authored catalog but has never been introduced.
        db.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards
             WHERE kind='opening' AND repertoire_id<>?1 AND answers<>'[\"g1f3\"]'",
            [&locked],
        )?;
        let before = db.changes();
        let writer = crate::writer::Writer::start(db, None)?;
        let app = Arc::new(crate::Runtime::new(path.clone(), writer.clone(), None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let root = directory.path().to_owned();
        let server =
            tokio::spawn(
                async move { axum::serve(listener, crate::router(&root, port, app)).await },
            );
        let result = async {
            let url = format!("http://127.0.0.1:{port}/api");
            let client = reqwest::Client::new();
            let post = |action, body: Value| {
                let request_url = format!("{url}/drill/{action}");
                let client = &client;
                async move {
                    for attempt in 0..10 {
                        let reply = client.post(&request_url).json(&body).send().await?;
                        if reply.status() != reqwest::StatusCode::SERVICE_UNAVAILABLE || attempt == 9 {
                            return Ok::<_, reqwest::Error>(reply);
                        }
                        tokio::time::sleep(Duration::from_millis(40)).await;
                    }
                    unreachable!()
                }
            };
            let cursor = |view: &Value| json!({
                "session_id":view["session_id"], "incarnation":view["incarnation"], "revision":view["revision"]
            });
            let body_with = |view: &Value, key: &str, value| {
                let mut body = cursor(view);
                body[key] = value;
                body
            };
            let wait = |mut view: Value| {
                let post = &post;
                let cursor = &cursor;
                async move {
                    for _ in 0..8 {
                        if view["status"] != "preparing" {
                            return Ok::<_, anyhow::Error>(view);
                        }
                        view = post("continue", cursor(&view)).await?.error_for_status()?.json().await?;
                    }
                    anyhow::bail!("Drill preparation did not finish")
                }
            };
            let choices: Value = client.get(format!("{url}/openings/repertoires?learner_color=black"))
                .send().await?.error_for_status()?.json().await?;
            assert_eq!(choices.as_array().unwrap().len(), 1);
            assert_eq!(choices[0]["id"], black);

            let black_view: Value = post("start", json!({
                "session_id":"10000000000000000000000000000000","color":"black"
            })).await?.error_for_status()?.json().await?;
            assert_eq!(black_view["last_move"], "e2e4");

            let start: Value = post("start", json!({
                "session_id":"20000000000000000000000000000000","color":"white"
            })).await?.error_for_status()?.json().await?;
            let mut view = wait(start).await?;
            let mut sampled = Vec::new();
            for _ in 0..4 {
                let hint: Value = post("reveal", cursor(&view)).await?.error_for_status()?.json().await?;
                let first = hint["revealed_uci"].clone();
                let played: Value = post("move", body_with(&hint, "uci", first.clone()))
                    .await?.error_for_status()?.json().await?;
                let (last, complete) = if played["status"] == "complete" {
                    assert_eq!(played["playback"]["moves"], json!(["e2e4"]));
                    (first, played)
                } else {
                    let hint: Value = post("reveal", cursor(&played)).await?.error_for_status()?.json().await?;
                    let answer = hint["revealed_uci"].clone();
                    let complete = post("move", body_with(&hint, "uci", answer.clone()))
                        .await?.error_for_status()?.json().await?;
                    (answer, complete)
                };
                assert_eq!(complete["status"], "complete");
                sampled.push(last);
                view = wait(post("restart", cursor(&complete)).await?.error_for_status()?.json().await?).await?;
            }
            assert_eq!(sampled[0], sampled[3]);
            assert_eq!(sampled[..3].iter().filter_map(Value::as_str).collect::<std::collections::BTreeSet<_>>(),
                ["e2e4", "f2f4", "c1f4"].into_iter().collect());

            let filter = body_with(&view, "repertoire_ids", json!([gambit, italian, gambit]));
            let changed: Value = post("filter", filter.clone()).await?.error_for_status()?.json().await?;
            assert_eq!(changed["incarnation"], view["incarnation"]);
            assert_eq!(changed["revision"].as_u64(), view["revision"].as_u64().map(|r| r + 1));
            let replay: Value = post("filter", filter).await?.error_for_status()?.json().await?;
            assert_eq!(replay, changed);
            for (op, stale) in [("stop", cursor(&view)), ("move", body_with(&view, "uci", json!("e2e4")))] {
                assert_eq!(post(op, stale).await?.status(), reqwest::StatusCode::CONFLICT);
            }
            let mut view = wait(changed).await?;
            for _ in 0..2 {
                let played: Value = post("move", body_with(&view, "uci", json!("e2e4")))
                    .await?.error_for_status()?.json().await?;
                let complete = if played["status"] == "complete" {
                    played
                } else {
                    post("move", body_with(&played, "uci", json!("f2f4")))
                        .await?.error_for_status()?.json().await?
                };
                assert_eq!(complete["status"], "complete");
                view = wait(post("restart", cursor(&complete)).await?.error_for_status()?.json().await?).await?;
            }
            let empty = wait(post("filter", body_with(&view, "repertoire_ids", json!([locked])))
                .await?.error_for_status()?.json().await?).await?;
            assert_eq!(empty["status"], "empty");
            let view = wait(post("filter", body_with(&empty, "repertoire_ids", json!([london])))
                .await?.error_for_status()?.json().await?).await?;
            let hint: Value = post("reveal", cursor(&view)).await?.error_for_status()?.json().await?;
            assert_eq!(hint["revealed_uci"], "d2d4");
            let recovered = wait(post("start", json!({
                "session_id":"30000000000000000000000000000000","color":"white",
                "repertoire_ids":[london]
            })).await?.error_for_status()?.json().await?).await?;
            let hint: Value = post("reveal", cursor(&recovered)).await?.error_for_status()?.json().await?;
            assert_eq!(hint["revealed_uci"], "d2d4");
            let current = crate::db::Database::read(&path)?
                .query_row("SELECT count(*) FROM learning", [], |row| row.get::<_, u64>(0))?;
            assert_eq!(current, before);
            Ok::<_, anyhow::Error>(())
        }.await;
        server.abort();
        result
    }

    #[test]
    fn replay_preserves_branch_and_consumes_zero_learning_or_queue_work() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("drill.sqlite3");
        let writer = crate::db::Database::init(&path)?;
        let line = |reply: &str| {
            serde_json::from_value::<crate::catalog::OpeningInput>(serde_json::json!({
                "name":"Drill fixture","color":"white","route":{"fen":"","moves":["e2e4",reply,"g1f3"]}
            }))
        };
        let repertoire = crate::catalog::save_opening(&writer, &line("e7e5")?, None)?;
        crate::catalog::save_opening(&writer, &line("c7c5")?, Some(&repertoire))?;
        let db = crate::db::Database::read(&path)?;
        db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read {
                table_name: "opening_catalog_head",
                column_name: "repertoire" | "color" | "generation",
            }
            | AuthAction::Read {
                table_name: "repertoire_choices",
                column_name: "repertoire_id" | "color",
            }
            | AuthAction::Read {
                table_name: "opening_catalog_line",
                column_name:
                    "repertoire" | "color" | "generation" | "line" | "drill_root" | "drill_path",
            }
            | AuthAction::Read {
                table_name: "opening_catalog_reply",
                column_name:
                    "repertoire" | "color" | "generation" | "card" | "position" | "quarantined",
            }
            | AuthAction::Read {
                table_name: "active_opening_position",
                column_name:
                    "repertoire_id" | "color" | "position_id" | "id" | "answer_version" | "answers",
            }
            | AuthAction::Read {
                table_name: "cards",
                column_name: "id" | "answer_version" | "answers",
            }
            | AuthAction::Read {
                table_name:
                    "opening_introduction_order"
                    | "opening_introduction_resets"
                    | "opening_line_revision"
                    | "coverage_revision"
                    | "drill_game_misses",
                ..
            } => Authorization::Allow,
            AuthAction::Select | AuthAction::Function { .. } => Authorization::Allow,
            _ => Authorization::Deny,
        }));
        let read = Read {
            draw: rand::random,
            db: &db,
        };
        let src = Start {
            session_id: "test".into(),
            scope: Scope::new(vec![])?,
            line: None,
            dataset: None,
            color: "white".into(),
        };
        let mut s = Session::new(&read, src, "test".into())?;
        assert_eq!(s.view.status, "empty");
        writer.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
            [],
        )?;
        s.execute(&read, 0, Action::Restart)?;
        assert_eq!(s.view.status, "playing");
        s.execute(&read, 1, Action::Move("d2d4".into()))?;
        assert_eq!(s.view.status, "wrong");
        assert!(s.view.playback.is_none());
        s.execute(&read, 2, Action::Reveal)?;
        assert_eq!(s.view.revealed_uci.as_deref(), Some("e2e4"));
        assert!(s.view.playback.is_none());
        let play = Action::Move("e2e4".into());
        let mut late = s.clone();
        late.execute(&read, 3, play.clone())?;
        let mut issued = Some(s.clone());
        assert!(publish(&mut issued, late, &[], &|| true).is_err());
        assert_eq!(issued.unwrap().view.revision, 3);
        s.execute(&read, 3, play.clone())?;
        let first = serde_json::to_value(&s.view)?;
        assert!(matches!(s.view.last_move.as_deref(), Some("e7e5" | "c7c5")));
        let playback = s.view.playback.as_ref().expect("accepted plies");
        assert!(!playback.reset);
        assert_eq!(playback.before, chess::fen(&Chess::default()));
        assert_eq!(
            playback.moves,
            ["e2e4", s.view.last_move.as_deref().unwrap()]
        );
        let mut board = chess::position(&playback.before)?;
        for uci in &playback.moves {
            let movement = chess::parse_move(&board, uci)?;
            board.play_unchecked(movement);
        }
        assert_eq!(chess::fen(&board), s.view.fen);
        s.execute(&read, 3, play)?;
        assert_eq!(serde_json::to_value(&s.view)?, first);
        assert!(s.execute(&read, 3, Action::Restart).is_err());
        s.execute(&read, 4, Action::Move("g1f3".into()))?;
        assert_eq!(s.view.status, "complete");
        let restart = || {
            Session::new(
                &read,
                Start {
                    session_id: "canonical".into(),
                    scope: Scope::new(vec![repertoire.clone()])?,
                    color: "white".into(),
                    line: None,
                    dataset: None,
                },
                "canonical".into(),
            )
        };
        crate::opening_catalog::set_test_canonical_route(&writer, &repertoire, None)?;
        let mut available = restart()?;
        let prefix = ["e2e4".to_owned()];
        let moves = route::moves(&db, &repertoire, available.root.as_ref().unwrap(), &prefix)?;
        assert_eq!(
            moves
                .iter()
                .map(|movement| movement.uci.as_str())
                .collect::<Vec<_>>(),
            ["c7c5"]
        );
        available.execute(&read, 0, Action::Move("e2e4".into()))?;
        assert_eq!(available.view.last_move.as_deref(), Some("c7c5"));

        // More unavailable starts than one discovery page. Having the later
        // prefix check reject each start cannot mask an unfiltered root scan.
        for opening in ["a3", "b3", "c3", "d3", "h3"] {
            let setup = chess::parse_gap_pgn(&format!("1. {opening} e5 *"))?.main;
            crate::catalog::save_opening(
                &writer,
                &crate::catalog::OpeningInput {
                    name: opening.into(),
                    route: chess::Route {
                        fen: chess::fen(&chess::board_at(&setup, 2)?),
                        moves: vec!["g1f3".into()],
                    },
                    start_at: 0,
                    color: "white".into(),
                },
                Some(&repertoire),
            )?;
        }
        writer.execute(
            "UPDATE openings SET canonical_route=NULL WHERE repertoire_id=?1",
            [&repertoire],
        )?;
        writer.execute(
            "UPDATE opening_catalog_line SET drill_root=NULL,drill_path=NULL WHERE repertoire=?1",
            [&repertoire],
        )?;
        assert!(matches!(
            route::root_page(&db, &repertoire, "white", None)?,
            route::RootPage::Done(None)
        ));
        assert_eq!(restart()?.view.status, "empty");

        writer.execute("DELETE FROM learning", [])?;
        s.execute(&read, 5, Action::Restart)?;
        assert_eq!(s.view.status, "empty");
        Ok(())
    }

    #[test]
    fn indexed_opening_readers_skip_retained_unavailable_paths() -> Result<()> {
        use serde_json::{Value, json};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let observe = |unavailable: i64| -> Result<usize> {
            let temp = tempfile::tempdir()?;
            let path = temp.path().join("indexed-opening-membership.sqlite3");
            let mut writer = crate::db::Database::predecessor(&path, 76)?;
            let repertoire = crate::catalog::save_opening(
                &writer,
                &serde_json::from_value(json!({
                    "name":"Healthy sibling", "color":"white",
                    "route":{"fen":"","moves":["e2e4","e7e5","g1f3"]}
                }))?,
                None,
            )?;
            writer.execute(
                "INSERT INTO learning SELECT id,1,1,1,2 FROM active_cards WHERE kind='opening'",
                [],
            )?;
            let canonical = writer.query_row(
                "SELECT canonical_route FROM openings WHERE id=?1",
                [&repertoire],
                |row| row.get::<_, String>(0),
            )?;
            let healthy_root = chess::fen(&Chess::default());
            let oversized = format!("{canonical}{}", " ".repeat(32 * 1024));
            let tx = writer.transaction()?;
            for ix in 0..unavailable {
                let id = format!("unavailable-{ix:04}");
                tx.execute(
                    "INSERT INTO openings(id,repertoire_id,name,color,route,start_at,canonical_route,archived)
                     VALUES (?1,?2,'Unavailable','white',?3,0,?4,1)",
                    (&id, &repertoire, &canonical, (ix % 2 == 0).then_some(oversized.as_str())),
                )?;
                let stored_root = if ix % 2 == 0 {
                    healthy_root.clone()
                } else {
                    format!("!unavailable-{ix:04}")
                };
                tx.execute(
                    "INSERT INTO opening_catalog_line
                     VALUES (?1,'white',0,?2,?3,json_array('e2e4','c7c5'))",
                    (&repertoire, &id, stored_root),
                )?;
            }
            tx.commit()?;
            let revision = crate::catalog::game_review_revision(&writer, &repertoire, "white")?;
            drop(writer);
            crate::db::Database::migrate_games(&path)?;
            let db = crate::db::Database::read(&path)?;
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM opening_catalog_line
                     WHERE repertoire=?1 AND drill_root IS NULL AND drill_path IS NULL",
                    [&repertoire],
                    |row| row.get::<_, i64>(0),
                )?,
                unavailable,
            );
            assert_eq!(
                crate::catalog::game_review_revision(&db, &repertoire, "white")?,
                revision + 1
            );
            let steps = Arc::new(AtomicUsize::new(0));
            let meter = steps.clone();
            db.progress_handler(
                1,
                Some(move || {
                    meter.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            );
            let route::RootPage::Done(Some(root)) =
                route::root_page(&db, &repertoire, "white", None)?
            else {
                anyhow::bail!("missing the healthy indexed Drill root");
            };
            assert_eq!(root.fen, healthy_root);
            let moves = route::moves(&db, &repertoire, &root, &["e2e4".into()])?;
            assert_eq!(
                moves
                    .iter()
                    .map(|movement| movement.uci.as_str())
                    .collect::<Vec<_>>(),
                ["e7e5"]
            );
            assert!(crate::catalog::published_scope_is_incomplete(
                &db,
                &repertoire,
                "white"
            )?);
            assert!(crate::catalog::published_authorizes_prefix(
                &db,
                &repertoire,
                "white",
                &healthy_root,
                &["e2e4".into()],
            )?);
            assert!(!crate::catalog::published_authorizes_prefix(
                &db,
                &repertoire,
                "white",
                &healthy_root,
                &["e2e4".into(), "c7c5".into()],
            )?);
            let dataset = crate::db::dataset(&db)?;
            let browse: Value = serde_json::to_value(crate::opening_browser::read(
                &db,
                serde_json::from_value(json!({
                    "dataset":dataset,"book":{"id":repertoire,"color":"white"},"moves":["e2e4"]
                }))?,
                &[],
                &|| false,
            )?)?;
            assert_eq!(browse["books"][0]["next"], json!(["e7e5"]));
            assert!(browse["books"][0].get("lines").is_none());
            Ok(steps.load(Ordering::Relaxed))
        };

        let small = observe(2)?;
        let grown = observe(1_000)?;
        assert!(
            grown <= small + 512,
            "unavailable paths increased indexed consumer work from {small} to {grown} VM steps"
        );
        Ok(())
    }

    #[test]
    fn increasing_archived_misses_changes_the_reply_in_a_live_repetition() -> Result<()> {
        use crate::{catalog, games::miss_counts, scanner::AuthoredReply};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("fork.sqlite3");
        let writer = crate::db::Database::init(&path)?;
        let line = |reply| {
            serde_json::from_value(serde_json::json!({
                "name":"Fork", "color":"white", "route":{"fen":"","moves":["e2e4",reply,"g1f3"]}
            }))
        };
        let rep = catalog::save_opening(&writer, &line("c7c5")?, None)?;
        catalog::save_opening(&writer, &line("e7e5")?, Some(&rep))?;
        writer.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
            [],
        )?;
        let db = crate::db::Database::read(&path)?;
        let repetitions = || -> Result<Vec<String>> {
            // These quantiles cover the entire normalized Maia range. With either optional
            // model outcome at least one identical draw must switch toward the new misses.
            let draws: [fn() -> f64; 3] = [|| 0.25, || 0.50, || 0.75];
            draws
                .into_iter()
                .map(|draw| {
                    let read = Read { db: &db, draw };
                    let start = Start {
                        color: "white".into(),
                        scope: Scope::new(vec![rep.clone()])?,
                        line: None,
                        dataset: None,
                        session_id: "test".into(),
                    };
                    let mut session = Session::new(&read, start, "test".into())?;
                    session.execute(&read, 0, Action::Move("e2e4".into()))?;
                    Ok(session.view.last_move.expect("opponent response"))
                })
                .collect()
        };
        let misses = |reply: &str, count: i64| -> Result<()> {
            let root = chess::fen(&Chess::default());
            let moves = ["e2e4", reply];
            let mut board = Chess::default();
            for m in moves {
                let parsed = chess::parse_move(&board, m)?;
                board.play_unchecked(parsed);
            }
            let AuthoredReply::Expected { version, .. } =
                catalog::comparison_reply_at(&writer, &chess::position_id(&board), &rep, "white")?
            else {
                anyhow::bail!("missing prepared answer")
            };
            let prefix = miss_counts::prefix_key(&root, moves).finalize();
            writer.execute(
                "INSERT INTO drill_game_misses VALUES(?1,?2,?3,?4)",
                rusqlite::params![rep, prefix.as_bytes(), version, count],
            )?;
            Ok(())
        };
        misses("c7c5", 20)?;
        let before = repetitions()?;
        misses("e7e5", 400)?;
        let after = repetitions()?;
        assert!(
            before
                .iter()
                .zip(after.iter())
                .any(|(a, b)| a == "c7c5" && b == "e7e5"),
            "{before:?} -> {after:?}"
        );
        assert!(
            !before
                .iter()
                .zip(after.iter())
                .any(|(a, b)| a == "e7e5" && b == "c7c5")
        );
        Ok(())
    }

    #[test]
    fn lost_final_page_followed_by_reset_recovers_at_the_new_frontier() -> Result<()> {
        use crate::{catalog, db::Database};
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("pages");
        let db = Database::init(&path)?;
        let mut rep = None;
        for clock in 1..=4 {
            let input = serde_json::from_value(serde_json::json!({
                "name":format!("Start {clock}"), "color":"white",
                "route":{"fen":format!("7k/8/8/8/8/8/P7/4K3 w - - 0 {clock}"),"moves":["a2a3"]}
            }))?;
            let id = catalog::save_opening(&db, &input, rep.as_deref())?;
            rep.get_or_insert(id);
        }
        let repertoire = rep.unwrap();
        db.execute("INSERT INTO learning SELECT id,1,1,1,2 FROM cards", [])?;
        let read = Read {
            db: &db,
            draw: || 0.5,
        };
        let start = Start {
            scope: Scope::new(vec![repertoire.clone()])?,
            line: None,
            dataset: None,
            color: "white".into(),
            session_id: "test".into(),
        };
        let mut session = Session::new(&read, start, "test".into())?;
        assert_eq!(session.view.status, "preparing");
        session.execute(&read, 0, Action::Continue)?;
        assert_eq!(session.view.status, "playing");
        db.execute("DELETE FROM learning", [])?;
        session.execute(&read, 0, Action::Continue)?;
        assert_eq!(session.view.status, "preparing");
        session.execute(&read, session.view.revision, Action::Continue)?;
        assert_eq!(session.view.status, "empty");
        Ok(())
    }

    #[test]
    fn failed_start_reservations_do_not_consume_capacity() -> Result<()> {
        let service = Service::new(PathBuf::new());
        for id in 0..SESSION_LIMIT * 2 {
            drop(service.slot(&format!("{id:032x}"), true)?);
        }
        let pending: Vec<_> = (0..SESSION_LIMIT)
            .map(|id| service.slot(&format!("{id:032x}"), true))
            .collect::<Result<_>>()?;
        assert!(
            service
                .slot(&format!("{:032x}", SESSION_LIMIT), true)
                .is_err()
        );
        drop(pending);
        assert!(
            service
                .slot(&format!("{:032x}", SESSION_LIMIT), true)
                .is_ok()
        );
        Ok(())
    }
    #[test]
    fn branch_draw_uses_only_complete_available_signals() {
        let pair = |a, b, c, d| [Signal { misses: a, maia: b }, Signal { misses: c, maia: d }];
        let blend = pair(Some(1), Some(0.8), Some(5), Some(0.2));
        assert_eq!(sample(&blend, 0.524), 0);
        assert_eq!(sample(&blend, 0.526), 1);
        assert_eq!(
            sample(&pair(Some(0), Some(1.), Some(0), Some(0.)), 0.998),
            1
        );
        for p in [None, Some(f64::NAN), Some(-1.)] {
            assert_eq!(sample(&pair(Some(1), Some(0.8), Some(5), p), 0.26), 1);
        }
        assert_eq!(sample(&pair(Some(0), None, Some(0), None), 0.5001), 1);
        assert_eq!(sample(&pair(Some(400), None, None, None), 0.5001), 1);
        assert_eq!(sample(&pair(Some(400), Some(0.), None, Some(1.)), 0.01), 1);
    }
}
