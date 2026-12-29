//! Paste review accepts a validated, disposable main line. No archive, grade or
//! attempt is opened here. Study supplies only its current disclosure boundary.
use crate::http_result::{ApiError, ViewResult};
use crate::{
    catalog, chess, db, opening_book, opening_edges, opening_variants,
    optional_read::{self, Reader, Unavailable},
};
use anyhow::{Result, ensure};
use axum::{Json, response::IntoResponse};
use pgn_reader::shakmaty::Position;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub(crate) type Disclosure = fn(&Connection) -> Result<Vec<String>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    dataset: String,
    color: String,
    fen: String,
    moves: Vec<String>,
    practice: Option<Practice>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Practice {
    revision: String,
    ply: usize,
    // Explicit null means reveal. A missing field is never a reveal.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    movement: Option<String>,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Covered,
    Gap,
    Miss,
    Unavailable,
    Unsupported,
}

#[derive(Serialize, Debug)]
struct Preview {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    withheld: bool,
    kind: Kind,
    ply: usize,
    answers: Vec<String>,
    revision: String,
}

// Linked lines have no opponent-edge index. Prepare their effective published
// moves once per authoring basis on a separate bounded optional worker. This
// cache contains no game, attempt or disclosure state. It cannot authorize a
// response until the indexed reader checks both clocks in its own snapshot.
#[derive(PartialEq, Eq)]
struct Basis {
    path: PathBuf,
    dataset: String,
    color: String,
    revision: i64,
}

#[derive(Default)]
struct Branches {
    edges: HashMap<String, BTreeSet<String>>,
    replies: HashMap<String, BTreeSet<String>>,
}
type Ready = Arc<(Basis, Branches)>;
static READY: Mutex<Option<Ready>> = Mutex::new(None);

fn prepare(db: &Connection, basis: Basis, stopped: &dyn Fn() -> bool) -> Result<Ready> {
    if let Some(saved) = READY.try_lock().map_err(|_| Unavailable)?.as_ref()
        && saved.0 == basis
    {
        return Ok(saved.clone());
    }
    let mut linked = Branches::default();
    let mut remaining = 64_000usize;
    opening_variants::visit_color_book_routes(db, &basis.color, stopped, |route, start_at| {
        chess::visit_route(&route, |ply, board, mv| {
            ensure!(!stopped() && remaining > 0, Unavailable);
            remaining -= 1;
            let position = chess::position_id(board);
            linked
                .edges
                .entry(position.clone())
                .or_default()
                .insert(chess::uci(mv));
            if ply >= start_at && chess::color_name(board.turn()) == basis.color {
                linked
                    .replies
                    .entry(position)
                    .or_default()
                    .insert(chess::uci(mv));
            }
            Ok(())
        })
    })?;
    ensure!(!stopped(), Unavailable);
    let ready = Arc::new((basis, linked));
    *READY.try_lock().map_err(|_| Unavailable)? = Some(ready.clone());
    Ok(ready)
}

enum Lookup {
    Complete(Preview),
    Cold(Basis, Input),
}

fn snapshot(
    db: &Connection,
    path: PathBuf,
    input: Input,
    prepared: Option<Ready>,
    disclosure: Disclosure,
    stopped: &dyn Fn() -> bool,
) -> Result<Lookup> {
    ensure!(
        matches!(input.color.as_str(), "white" | "black")
            && input.fen.len() <= 256
            && (1..=chess::MAX_PLIES).contains(&input.moves.len()),
        "Invalid game"
    );
    ensure!(db::dataset(db)? == input.dataset, "Tempo library changed");
    let revision = opening_book::game_revision(db)?;
    // opening_edges indexes only canonical standard-start routes.
    if chess::fen(&chess::position(&input.fen)?) != chess::fen(&chess::position("")?) {
        return Ok(Lookup::Complete(Preview {
            withheld: false,
            kind: Kind::Unsupported,
            ply: 0,
            answers: Vec::new(),
            revision: revision.to_string(),
        }));
    }
    let basis = Basis {
        path,
        dataset: input.dataset.clone(),
        color: input.color.clone(),
        revision,
    };
    let cached = match prepared {
        Some(ready) => {
            ensure!(ready.0 == basis, Unavailable);
            Some(ready)
        }
        None => READY
            .try_lock()
            .map_err(|_| Unavailable)?
            .as_ref()
            .filter(|r| r.0 == basis)
            .cloned(),
    };
    let empty = Branches::default();
    let branches = if let Some(ready) = &cached {
        &ready.1
    } else {
        // Ordinary books need only the indexed lane, even under optional load.
        let ids = catalog::repertoire_ids_for_color(db, &input.color)?;
        ensure!(ids.len() <= catalog::REPERTOIRE_PAGE, Unavailable);
        for id in ids {
            ensure!(!stopped(), Unavailable);
            if opening_variants::has_unlisted_coverage_variant(db, &id, &input.color, 0)? {
                return Ok(Lookup::Cold(basis, input));
            }
        }
        &empty
    };
    let withheld = disclosure(db)?;
    Ok(Lookup::Complete(compare(
        db, input, revision, branches, &withheld, stopped,
    )?))
}

#[cfg(test)]
thread_local! {
    pub(super) static DISPATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) async fn read(
    path: PathBuf,
    input: Input,
    received_at: Instant,
    disclosure: Disclosure,
) -> ViewResult {
    read_with_clock(path, input, received_at, disclosure, |_| Instant::now()).await
}

async fn read_with_clock(
    path: PathBuf,
    input: Input,
    received_at: Instant,
    disclosure: Disclosure,
    delivered_at: impl Fn(Reader) -> Instant,
) -> ViewResult {
    let (view, until) = resolve(path, input, received_at, disclosure, delivered_at).await?;
    let response = Json(view).into_response();
    if Instant::now() >= until {
        return Err(ApiError(Unavailable.into()));
    }
    Ok(response)
}

pub(crate) async fn departure(
    path: PathBuf,
    dataset: String,
    color: String,
    fen: String,
    moves: Vec<String>,
    start: Instant,
    disclosure: Disclosure,
) -> Result<(String, usize, String), ApiError> {
    let (view, _) = resolve(
        path,
        Input {
            dataset,
            color,
            fen,
            moves,
            practice: None,
        },
        start,
        disclosure,
        |_| Instant::now(),
    )
    .await?;
    let kind = match view.kind {
        Kind::Miss => "miss",
        Kind::Gap => "gap",
        Kind::Covered => "covered",
        _ => return Err(ApiError(Unavailable.into())),
    };
    Ok((kind.into(), view.ply, view.revision))
}

async fn resolve(
    path: PathBuf,
    mut input: Input,
    received_at: Instant,
    disclosure: Disclosure,
    delivered_at: impl Fn(Reader) -> Instant,
) -> Result<(Preview, Instant), ApiError> {
    #[cfg(test)]
    DISPATCHES.set(DISPATCHES.get() + 1);
    let deadline = received_at + Duration::from_secs(4);
    let mut prepared = None;
    // At most one cold preparation and one fresh lookup. Any revision race
    // fails closed instead of serving obsolete replies or spinning.
    loop {
        let until = deadline.min(Reader::PastePreview.deadline());
        if Instant::now() >= until {
            return Err(ApiError(Unavailable.into()));
        }
        let database = path.clone();
        let lookup = optional_read::project_before(
            Reader::PastePreview,
            path.clone(),
            until,
            optional_read::VM_BUDGET,
            move |db, stopped| {
                let tx = db.transaction()?;
                snapshot(&tx, database, input, prepared, disclosure, stopped)
            },
            |view, _, _| Ok(view),
        )
        .await;
        // A completed worker error can be buffered past the same cutoff as a value.
        if delivered_at(Reader::PastePreview) >= until {
            return Err(ApiError(Unavailable.into()));
        }
        let (basis, game) = match lookup.map_err(ApiError)? {
            Lookup::Complete(view) => {
                if Instant::now() >= until {
                    return Err(ApiError(Unavailable.into()));
                }
                return Ok((view, until));
            }
            Lookup::Cold(basis, game) => (basis, game),
        };
        input = game;
        let ready = optional_read::project_before(
            Reader::PasteBranches,
            path.clone(),
            deadline,
            optional_read::VM_BUDGET,
            move |db, stopped| {
                let tx = db.transaction()?;
                ensure!(
                    db::dataset(&tx)? == basis.dataset
                        && opening_book::game_revision(&tx)? == basis.revision,
                    Unavailable
                );
                prepare(&tx, basis, stopped)
            },
            |ready, _, _| Ok(ready),
        )
        .await;
        if delivered_at(Reader::PasteBranches) >= deadline {
            return Err(ApiError(Unavailable.into()));
        }
        prepared = Some(ready.map_err(ApiError)?);
    }
}

fn compare(
    db: &Connection,
    input: Input,
    revision: i64,
    linked: &Branches,
    withheld: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<Preview> {
    let color = match input.color.as_str() {
        "white" => "white",
        "black" => "black",
        _ => anyhow::bail!("Choose White or Black."),
    };
    ensure!(
        input.fen.len() <= 256 && !input.moves.is_empty(),
        "Invalid game"
    );
    let route = chess::Route {
        fen: input.fen,
        moves: input.moves,
    };
    let books = catalog::repertoire_ids_for_color(db, color)?;
    ensure!(books.len() <= catalog::REPERTOIRE_PAGE, Unavailable);
    let mut result = Preview {
        withheld: false,
        kind: Kind::Covered,
        ply: route.moves.len(),
        answers: vec![],
        revision: revision.to_string(),
    };
    // Continue validating the tail after the first departure. No further book
    // reads or alternative answers are allowed after this stop.
    chess::visit_route(&route, |ply, board, mv| {
        ensure!(!stopped(), Unavailable);
        let played = chess::uci(mv);
        ensure!(played == route.moves[ply], "Expected canonical moves");
        if result.kind != Kind::Covered {
            return Ok(());
        }
        let position = chess::position_id(board);
        if withheld.contains(&position) {
            result.withheld = true;
            result.kind = Kind::Unavailable;
            result.ply = 0;
            return Ok(());
        }
        let branches = linked.edges.get(&position);
        if branches.is_some_and(|moves| moves.contains(&played)) {
            return Ok(());
        }
        let has = |id: &str, movement: Option<&str>| -> Result<bool> {
            ensure!(!stopped(), Unavailable);
            Ok(!opening_edges::support(db, id, color, &position, movement, 1)?.is_empty())
        };
        for id in &books {
            if has(id, Some(&played))? {
                return Ok(());
            }
        }
        result.ply = ply;
        result.kind = Kind::Gap;
        if chess::color_name(board.turn()) != color {
            return Ok(());
        }
        let mut answers = linked.replies.get(&position).cloned().unwrap_or_default();
        let mut ungraded = Vec::new();
        for id in &books {
            if !has(id, None)? {
                continue;
            }
            if let Some(reply) = catalog::coverage_reply_move(db, id, color, &position)? {
                ensure!(has(id, Some(&reply))?, Unavailable);
                chess::parse_move(board, &reply)?;
                answers.insert(reply);
            } else {
                ungraded.push(id);
            }
        }
        if answers.is_empty() {
            // Distinguish a terminal marker from setup-only support only if
            // no independent repertoire supplies a published reply.
            if branches.is_some() {
                result.kind = Kind::Unavailable;
                return Ok(());
            }
            let moves = chess::legal(board);
            for id in ungraded {
                for legal in &moves {
                    if has(id, Some(legal))? {
                        result.kind = Kind::Unavailable;
                        return Ok(());
                    }
                }
            }
        } else {
            result.kind = Kind::Miss;
            result.answers = answers.into_iter().collect();
        }
        Ok(())
    })?;
    match input.practice {
        None => result.answers.clear(),
        Some(practice)
            if practice.revision != result.revision
                || practice.ply != result.ply
                || result.kind != Kind::Miss =>
        {
            result.kind = Kind::Unavailable;
            result.answers.clear();
            result.ply = 0;
        }
        Some(practice) => {
            if let Some(attempt) = practice.movement
                && !result.answers.contains(&attempt)
            {
                result.answers.clear();
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests;
