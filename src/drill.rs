//! Disposable, ungraded repertoire repetitions. Sessions live only in this runtime.
use crate::{
    ApiError, application::App, chess, drill_routes as route, drill_signals, optional_read,
};
use anyhow::{Result, ensure};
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
#[derive(Clone, Deserialize)]
struct Start {
    session_id: String,
    repertoire_id: String,
    color: String,
}
#[derive(Deserialize)]
struct Cursor {
    incarnation: String,
    session_id: String,
    revision: u64,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    playback: Option<Playback>,
}
#[derive(Clone)]
struct Session {
    source: Start,
    root: Option<route::Root>,
    preparing: Option<route::RootCursor>,
    prefix: Vec<String>,
    board: Chess,
    view: View,
    last_action: Option<Action>,
    last_revision: Option<u64>,
}

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/drill/start", post(start))
        .route("/api/drill/move", post(play))
        .route("/api/drill/reveal", post(reveal))
        .route("/api/drill/restart", post(restart))
        .route("/api/drill/continue", post(continue_page))
        .route("/api/drill/stop", post(stop))
        .layer(DefaultBodyLimit::max(1024))
}

struct Read<'a> {
    draw: fn() -> f64,
    db: &'a Connection,
    repertoire: &'a str,
    color: &'a str,
}
impl Read<'_> {
    fn root_page(&self, cursor: Option<route::RootCursor>) -> Result<route::RootPage> {
        route::root_page(self.db, self.repertoire, self.color, cursor)
    }
    fn current(&self, root: &route::Root) -> Result<bool> {
        route::current(self.db, self.repertoire, root)
    }
    fn moves(&self, root: &route::Root, prefix: &[String]) -> Result<Vec<route::Move>> {
        route::moves(self.db, self.repertoire, root, prefix)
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
        let branches = drill_signals::branches(self.db, self.repertoire, &root.fen, prefix, moves)?;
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
    fn new(read: &Read<'_>, source: Start, id: String) -> Result<Self> {
        let mut s = Self {
            board: Chess::default(),
            root: None,
            preparing: None,
            prefix: Vec::new(),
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
                playback: None,
            },
            source,
            last_action: None,
            last_revision: None,
        };
        s.reset(read)?;
        Ok(s)
    }
    fn reset(&mut self, read: &Read<'_>) -> Result<()> {
        self.preparing = None;
        self.prepare_page(read)
    }
    fn prepare_page(&mut self, read: &Read<'_>) -> Result<()> {
        self.view.playback = None;
        self.root = match read.root_page(self.preparing.take())? {
            route::RootPage::More(cursor) => {
                self.root = None;
                self.preparing = Some(cursor);
                self.view.status = "preparing";
                self.view.fen.clear();
                self.view.legal_moves.clear();
                self.view.last_move = None;
                self.view.revealed_uci = None;
                self.prefix.clear();
                return Ok(());
            }
            route::RootPage::Done(root) => root,
        };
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
        if let Some(root) = &self.root {
            let next = read.moves(root, &self.prefix)?;
            if !next.is_empty() {
                if chess::color_name(self.board.turn()) != self.source.color {
                    let i = read.choose(root, &self.prefix, &next)?;
                    self.advance(&next[i].uci)?;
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
        let current = match &self.root {
            Some(root) => read.current(root)?,
            None => false,
        };
        let replay = self.last_action.as_ref() == Some(&action) && self.last_revision == Some(rev);
        if (current || self.root.is_none()) && replay {
            return Ok(());
        }
        ensure!(replay || rev == self.view.revision, Conflict::Revision);
        self.view.playback = None;
        if action == Action::Continue && self.preparing.is_some() {
            self.prepare_page(read)?;
        } else if action == Action::Continue && !replay {
            return Err(Conflict::Revision.into());
        } else if !current || action == Action::Restart {
            self.reset(read)?;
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
                Action::Move(m) if moves.iter().any(|movement| &movement.uci == m) => {
                    self.view.playback = Some(Playback {
                        before: self.view.fen.clone(),
                        moves: Vec::new(),
                        reset: false,
                    });
                    self.advance(m)?;
                    self.view.revealed_uci = None;
                    self.offer(read)?;
                }
                Action::Move(_) => self.view.status = "wrong",
                Action::Restart | Action::Continue => unreachable!(),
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
        let deadline = Instant::now() + optional_read::DEADLINE;
        let admission = optional_read::Admission::new(optional_read::Reader::Drill, deadline)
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

fn publish(state: &mut Option<Session>, next: Session, stopped: &dyn Fn() -> bool) -> Result<View> {
    let view = next.view.clone();
    ensure!(!stopped(), optional_read::Unavailable);
    *state = Some(next);
    Ok(view)
}

async fn start(
    State(service): State<Service>,
    Command {
        input: source,
        admission,
        ..
    }: Command<Start>,
) -> Result<Response, ApiError> {
    if !matches!(source.color.as_str(), "white" | "black") || source.repertoire_id.is_empty() {
        return Err(ApiError(anyhow::anyhow!("Invalid repertoire")));
    }
    let slot = service.slot(&source.session_id, true).map_err(ApiError)?;
    admission
        .project(
            service.database,
            optional_read::VM_BUDGET,
            move |db, stopped| {
                let mut saved = slot.try_lock().map_err(|_| optional_read::Unavailable)?;
                let tx = db.transaction()?;
                let rep = source.repertoire_id.clone();
                let color = source.color.clone();
                let read = Read {
                    draw: rand::random,
                    db: &tx,
                    repertoire: &rep,
                    color: &color,
                };
                if let Some(existing) = saved.as_mut() {
                    ensure!(
                        existing.source.repertoire_id == rep
                            && existing.source.color == source.color,
                        Conflict::Revision
                    );
                    if let Some(root) = &existing.root {
                        if !read.current(root)? {
                            let mut next = existing.clone();
                            next.reset(&read)?;
                            next.view.revision += 1;
                            next.last_action = None;
                            return publish(&mut saved, next, stopped);
                        }
                    }
                    return Ok(existing.view.clone());
                }
                let id = source.session_id.clone();
                publish(&mut saved, Session::new(&read, source, id)?, stopped)
            },
            optional_read::encode,
        )
        .await
        .map(crate::application::json_view)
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
                let read = Read {
                    draw: rand::random,
                    db: &tx,
                    repertoire: &saved.source.repertoire_id,
                    color: &saved.source.color,
                };
                next.execute(&read, cursor.revision, action)?;

                publish(&mut state, next, stopped)
            },
            optional_read::encode,
        )
        .await
        .map(crate::application::json_view)
        .map_err(ApiError)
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
                table_name: "opening_catalog_line",
                column_name: "repertoire" | "color" | "generation" | "drill_root" | "drill_path",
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
            repertoire: &repertoire,
            color: "white",
        };
        let src = Start {
            session_id: "test".into(),
            repertoire_id: repertoire.clone(),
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
        assert!(publish(&mut issued, late, &|| true).is_err());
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
        writer.execute("DELETE FROM learning", [])?;
        s.execute(&read, 5, Action::Restart)?;
        assert_eq!(s.view.status, "empty");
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
                    let read = Read {
                        db: &db,
                        repertoire: &rep,
                        color: "white",
                        draw,
                    };
                    let start = Start {
                        color: "white".into(),
                        repertoire_id: rep.clone(),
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
            repertoire: &repertoire,
            color: "white",
            draw: || 0.5,
        };
        let start = Start {
            repertoire_id: repertoire.clone(),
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
