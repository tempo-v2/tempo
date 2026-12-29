//! Disposable repertoire repetitions with durable first blind misses.
pub(crate) mod ingress;
pub(crate) mod position;
mod storage;
pub(crate) use storage::Writer;
use crate::{
    catalog, chess, drill_routes as route, drill_signals, optional_read,
};
use anyhow::{Context, Result, ensure};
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
    MissAccepted,
    Expired,
    Revision,
}
impl Conflict {
    pub fn code(&self) -> &'static str {
        match self {
            Self::MissAccepted => "drill_miss_accepted",
            Self::Expired => "drill_session_expired",
            Self::Revision => "drill_revision_conflict",
        }
    }
}
impl fmt::Display for Conflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MissAccepted => "Miss saved for Study. Start a new drill.",
            Self::Expired => "Drill session expired. Start a new drill.",
            Self::Revision => "This drill has already advanced.",
        })
    }
}
impl std::error::Error for Conflict {}

#[derive(Clone)]
pub(super) struct Service {
    registry: Registry,
    misses: Writer,
}

#[derive(Clone)]
struct Registry {
    database: PathBuf,
    sessions: Arc<Mutex<HashMap<String, Slot>>>,
}
#[derive(Clone)]
struct Slot {
    touched: Instant,
    state: Arc<Mutex<Option<Session>>>,
}

impl Registry {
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
}

impl Service {
    pub(crate) fn with_misses(database: PathBuf, misses: Writer) -> Self {
        Self {
            registry: Registry { database, sessions: Default::default() },
            misses,
        }
    }
}
#[derive(Deserialize)]
pub(crate) struct StartRequest {
    #[serde(default)]
    general: bool,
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
    filterable: bool,
}

#[derive(Deserialize)]
pub(crate) struct Filter {
    #[serde(flatten)]
    cursor: Cursor,
    repertoire_ids: Vec<String>,
}
#[derive(Deserialize, Serialize)]
pub(crate) struct Cursor {
    incarnation: String,
    session_id: String,
    revision: u64,
}
#[derive(Deserialize)]
pub(crate) struct Resume {
    session_id: String,
    incarnation: Option<String>,
}
#[derive(Deserialize)]
pub(crate) struct Move {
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
    had_miss_or_reveal: bool,
    repertoire_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    playback: Option<Playback>,
}
#[derive(Clone)]
struct Session {
    issued_dataset: String,
    source: Start,
    initial_scope: Scope,
    root: Option<route::Root>,
    preparing: Option<Search>,
    prefix: Vec<String>,
    exact_reply: Option<(String, Option<i64>)>,
    board: Chess,
    view: View,
    last_action: Option<Action>,
    last_revision: Option<u64>,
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
            Some((version, epoch)) => Ok(route::current_reply(self.db, root, &session.board, version)?
                && route::selected_reply_epoch(self.db, root, &session.board, version)? == *epoch),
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

    fn new(read: &Read<'_>, source: Start, issued_dataset: String) -> Result<Self> {
        let mut s = Self {
            issued_dataset,
            board: Chess::default(),
            root: None,
            preparing: None,
            prefix: Vec::new(),
            exact_reply: None,
            view: View {
                incarnation: format!("{:032x}", rand::random::<u128>()),
                session_id: source.session_id.clone(),
                revision: 0,
                fen: String::new(),
                color: source.color.clone(),
                status: "empty",
                legal_moves: Vec::new(),
                last_move: None,
                revealed_uci: None,
                had_miss_or_reveal: false,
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
        self.view.had_miss_or_reveal = false;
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
                let version = next[i].answer_version.clone();
                let root = self.root.as_ref().expect("issued route");
                let epoch = route::selected_reply_epoch(read.db, root, &self.board, &version)?;
                ensure!(self.source.line.is_none() || epoch.is_some(), Conflict::Expired);
                self.exact_reply = Some((version, epoch));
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
    fn execute(&mut self, read: &Read<'_>, rev: u64, action: Action) -> Result<Option<String>> {
        let mut missed = None;
        let replay = self.last_action.as_ref() == Some(&action) && self.last_revision == Some(rev);
        ensure!(replay || rev == self.view.revision, Conflict::Revision);
        let current = match &self.root {
            Some(root) if replay || !matches!(action, Action::Filter(_)) => {
                read.current(self, root)?
            }
            _ => false,
        };
        if (current || self.root.is_none()) && replay {
            return Ok(None);
        }
        ensure!(
            self.view.revealed_uci.is_none() || !matches!(&action, Action::Restart | Action::Filter(_)),
            Conflict::Revision
        );
        self.view.playback = None;
        if let Action::Filter(scope) = &action {
            ensure!(self.source.filterable, Conflict::Revision);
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
            let played = match &action {
                Action::Move(m) => {
                    let movement = chess::parse_move(&self.board, m)?;
                    ensure!(chess::uci(movement) == *m, "Invalid Drill move");
                    Some(m.as_str())
                }
                Action::Reveal => None,
                Action::Restart | Action::Continue | Action::Filter(_) => unreachable!(),
            };
            let accepted = moves.iter().map(|item| item.uci.clone()).collect::<Vec<_>>();
            let passed = chess::answer_matches(&accepted, played);
            use crate::practice::Purpose;
            let purpose = if self.view.revealed_uci.is_some() {
                Purpose::Ungraded
            } else {
                Purpose::Practice
            };
            if purpose.grades(passed) {
                missed = Some(moves[0].uci.clone());
            }
            match &action {
                Action::Reveal => {
                    self.view.had_miss_or_reveal = true;
                    self.view.revealed_uci = Some(moves[0].uci.clone());
                }
                Action::Move(m) if passed && self.view.revealed_uci.as_ref().is_none_or(|guide| guide == m) => {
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
                    self.view.had_miss_or_reveal = true;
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
        Ok(missed)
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

#[cfg(test)]
mod tests;
