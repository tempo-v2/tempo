//! One expiring job per browser. Only this runner dispatches analysis. Browser
//! status reads never claim work. Every stage is fenced by the command generation.
use crate::{
    chess, db,
    http_result::{ApiError, ViewResult},
    opening_book,
    opening_engine::ReviewEndpoint,
    optional_read::{self, Reader},
    paste_book::{self, Disclosure},
    paste_engine::{StageError, evaluate_stage},
    tactic_worker_protocol as wire,
    writer::Writer,
};
use anyhow::{Result, ensure};
use axum::{
    Json,
    http::StatusCode as Code,
    response::{IntoResponse, Response},
};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::sync::watch;

const DAY: i64 = 86_400_000;
const MAX_REVIEWS: i64 = 32;
fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
#[cfg(test)]
thread_local! { pub(super) static DISPATCHES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)}; }

#[derive(Serialize, Deserialize, Clone)]
pub(crate) struct Address {
    dataset: String,
    browser: String,
    review: String,
}
impl Address {
    fn valid(&self) -> bool {
        self.dataset.len() <= 256
            && [&self.browser, &self.review]
                .iter()
                .all(|s| uuid::Uuid::parse_str(s).is_ok() && s.len() == 36)
    }
}
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
struct Boundary {
    kind: String,
    ply: usize,
    revision: String,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Input {
    #[serde(flatten)]
    address: Address,
    command: String,
    issued: i64,
    expected: Option<String>,
    previous: Option<String>,
    fen: Option<String>,
    moves: Option<Vec<String>>,
    color: Option<String>,
    boundary: Option<Boundary>,
    records: Option<Vec<Option<Record>>>,
    migrated_expires: Option<i64>,
    #[serde(default)]
    revalidate: bool,
}
#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default, deny_unknown_fields)]
struct Record {
    done: bool,
    confirm: bool,
    failures: u32,
    hit: Option<Value>,
}
#[derive(Serialize, Deserialize)]
struct Job {
    version: u8,
    fen: String,
    moves: Vec<String>,
    color: String,
    boundary: Boundary,
    turns: Vec<usize>,
    records: Vec<Record>,
    backoff: u8,
}
fn candidate(hit: &Value) -> bool {
    matches!(hit["mate"].as_str(), Some("allowed" | "missed"))
        || hit["loss"].as_i64().is_some_and(|loss| loss >= 100)
}
impl Job {
    fn prepare(input: &mut Input) -> Result<Self> {
        let color = input.color.take().unwrap_or_default();
        let route = chess::Route {
            fen: input.fen.take().unwrap_or_default(),
            moves: input.moves.take().unwrap_or_default(),
        };
        ensure!(
            matches!(color.as_str(), "white" | "black")
                && !route.moves.is_empty()
                && chess::strict_position(&route.fen).is_ok()
        );
        let boundary = input
            .boundary
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing boundary"))?;
        ensure!(
            boundary.ply <= route.moves.len()
                && matches!(boundary.kind.as_str(), "gap" | "miss" | "covered")
        );
        let start = boundary.ply + usize::from(boundary.kind == "miss");
        let mut turns = vec![];
        let mut records = vec![];
        let mut saved = input.records.take().unwrap_or_default();
        ensure!(saved.is_empty() || input.migrated_expires.is_some());
        chess::visit_route(&route, |ply, board, played| {
            ensure!(chess::uci(played) == route.moves[ply]);
            if ply >= start && chess::color_name(board.turn()) == color {
                let mut entry = saved
                    .get_mut(turns.len())
                    .and_then(Option::take)
                    .unwrap_or_default();
                ensure!(!(entry.done && entry.confirm));
                if let Some(hit) = &entry.hit {
                    let best = hit["best"].as_str().unwrap_or_default();
                    ensure!(
                        entry.done
                            && candidate(hit)
                            && best != route.moves[ply]
                            && chess::legal(board).iter().any(|m| m == best)
                    );
                    // Retain only the finite legacy score shape, never embedded metadata.
                    let score = |v: &Value| -> Result<Value> {
                        Ok(serde_json::to_value(
                            serde_json::from_value::<wire::Score>(v.clone())?,
                        )?)
                    };
                    let loss = hit["loss"].as_i64();
                    let mate = hit["mate"].as_str();
                    ensure!(matches!(
                        (loss, mate),
                        (Some(100..), None) | (None, Some("missed" | "allowed"))
                    ));
                    entry.hit = Some(
                        json!({"best":best,"loss":loss,"mate":mate,"bestScore":score(&hit["bestScore"])?,"playedScore":score(&hit["playedScore"])?,"secondScore":score(&hit["secondScore"])?}),
                    );
                }
                entry.failures = 0;
                records.push(entry);
                turns.push(ply);
            }
            Ok(())
        })?;
        ensure!(saved.len() <= turns.len());
        Ok(Self {
            version: 1,
            fen: route.fen,
            moves: route.moves,
            color,
            boundary,
            turns,
            records,
            backoff: 0,
        })
    }
    // Book comparison gives evidence through the first departure. Beyond
    // that, only evaluated turns disclose a recommendation or assessment.
    // Hits contain a single root move and scores, never a continuation.
    fn overlaps(&self, positions: &[String], stopped: &dyn Fn() -> bool) -> Result<bool> {
        if positions.is_empty() {
            return Ok(false);
        }
        let route = chess::Route {
            fen: self.fen.clone(),
            moves: self.moves.clone(),
        };
        ensure!(self.turns.len() == self.records.len() && self.boundary.ply <= self.moves.len());
        ensure!(matches!(self.boundary.kind.as_str(), "gap" | "miss" | "covered"));
        let start = self.boundary.ply + usize::from(self.boundary.kind == "miss");
        let mut index = 0;
        let mut hidden = false;
        chess::visit_route(&route, |ply, board, _| {
            ensure!(!stopped(), optional_read::Unavailable);
            let evaluated = if ply >= start && chess::color_name(board.turn()) == self.color {
                ensure!(self.turns.get(index) == Some(&ply));
                let entry = &self.records[index];
                index += 1;
                entry.done || entry.confirm
            } else {
                false
            };
            if (ply <= self.boundary.ply || evaluated)
                && positions.contains(&chess::position_id(board))
            {
                hidden = true;
            }
            Ok(())
        })?;
        ensure!(index == self.turns.len());
        Ok(hidden)
    }

    fn next(&self) -> Option<usize> {
        self.records
            .iter()
            .enumerate()
            .filter(|(_, r)| !r.done && r.failures < 2)
            .min_by_key(|(_, r)| r.failures)
            .map(|(i, _)| i)
    }
    fn state(&self) -> &'static str {
        if self.records.iter().all(|r| r.done) {
            "complete"
        } else if self.next().is_none() {
            "failed"
        } else if self.backoff > 0 {
            "waiting"
        } else {
            "running"
        }
    }
    fn advance(&mut self, index: usize, result: Result<Value, StageError>) -> (bool, i64) {
        let entry = &mut self.records[index];
        match result {
            Err(StageError::Busy | StageError::Unavailable) => {
                let wait = [1, 2, 4, 8, 15][usize::from(self.backoff.min(4))];
                self.backoff = self.backoff.saturating_add(1);
                return (false, wait * 1000);
            }
            Err(StageError::Failed) => entry.failures += 1,
            Err(StageError::Invalid) => entry.failures = 2,
            Ok(hit) => {
                self.backoff = 0;
                if !entry.confirm && candidate(&hit) {
                    entry.confirm = true;
                    entry.failures = 0;
                } else {
                    entry.done = true;
                    entry.confirm = false;
                    entry.hit = candidate(&hit).then_some(hit);
                }
                return (true, 0);
            }
        }
        self.backoff = 0;
        (false, 0)
    }
}
struct Row {
    review: String,
    command: String,
    digest: String,
    generation: i64,
    state: String,
    expires: i64,
    payload: String,
}
impl Row {
    fn response(self, positions: Option<Vec<String>>, stopped: &dyn Fn() -> bool) -> Result<Value> {
        #[cfg(test)]
        tests::assert_projection_slot(&self.command);
        ensure!(!stopped(), optional_read::Unavailable);
        if self.state == "cleared" {
            return Ok(json!({"state":"cleared","command":self.command}));
        }
        let job: Job = serde_json::from_str(&self.payload)?;
        if positions.is_none_or(|hidden| job.overlaps(&hidden, stopped).unwrap_or(true)) {
            ensure!(!stopped(), optional_read::Unavailable);
            return Ok(
                json!({"state":self.state,"expires":self.expires,"command":self.command,
                "fen":job.fen,"moves":job.moves,"color":job.color,"withheld":true}),
            );
        }
        let mut records = Vec::with_capacity(job.records.len());
        for entry in job.records {
            ensure!(!stopped(), optional_read::Unavailable);
            records.push(if entry.done {
                json!({"done":true,"hit":entry.hit})
            } else if entry.confirm {
                json!({"confirm":true})
            } else {
                Value::Null
            });
        }
        Ok(
            json!({"state":self.state,"expires":self.expires,"command":self.command,"records":records,
            "fen":job.fen,"moves":job.moves,"color":job.color,"boundary":job.boundary}),
        )
    }
}
fn get(db: &Connection, a: &Address) -> Result<Option<Row>> {
    Ok(db.query_row("SELECT review,command,digest,generation,state,expires,payload FROM paste_reviews WHERE browser=? AND dataset=? AND expires>?",params![a.browser,a.dataset,now()],|r|Ok(Row{review:r.get(0)?,command:r.get(1)?,digest:r.get(2)?,generation:r.get(3)?,state:r.get(4)?,expires:r.get(5)?,payload:r.get(6)?})).optional()?)
}
fn rejection(status: Code) -> Response {
    let code = match status {
        Code::NOT_FOUND => "review_absent",
        Code::UNPROCESSABLE_ENTITY => "review_invalid",
        Code::PRECONDITION_FAILED => "review_dataset_changed",
        Code::GONE => "review_expired",
        Code::CONFLICT => "review_conflict",
        _ => return status.into_response(),
    };
    (status, Json(json!({"code":code}))).into_response()
}
// Status and exact command replay resolve and project in a single admitted
// snapshot. A different command only probes existence before preparation.
async fn lookup(
    path: PathBuf,
    a: Address,
    replay: Option<(String, String)>,
    deadline: Instant,
    disclosure: Disclosure,
) -> Result<Result<Vec<u8>, Code>> {
    optional_read::project_before(
        Reader::PasteReview,
        path,
        deadline.min(Reader::PasteReview.deadline()),
        optional_read::VM_BUDGET,
        move |db, stopped| {
            let tx = db.transaction()?;
            if db::dataset(&tx)? != a.dataset {
                return Ok(Err(Code::PRECONDITION_FAILED));
            }
            let Some(row) = get(&tx, &a)? else {
                return Ok(Err(Code::NOT_FOUND));
            };
            if let Some((command, digest)) = replay {
                if row.command != command {
                    return Ok(Err(Code::NOT_FOUND));
                }
                if row.digest != digest {
                    return Ok(Err(Code::CONFLICT));
                }
            }
            if row.review != a.review {
                return Ok(Err(Code::CONFLICT));
            }
            let positions = if row.state == "cleared" {
                None
            } else {
                disclosure(&tx).ok()
            };
            Ok(Ok(row.response(positions, stopped)?))
        },
        |value, deadline, cancelled| {
            Ok(match value {
                Ok(reply) => Ok(optional_read::encode(reply, deadline, cancelled)?),
                Err(code) => Err(code),
            })
        },
    )
    .await
}
pub(crate) async fn status(path: PathBuf, a: Address, disclosure: Disclosure) -> ViewResult {
    if !a.valid() {
        return Ok(Code::UNPROCESSABLE_ENTITY.into_response());
    }
    match lookup(path, a, None, Reader::PasteReview.deadline(), disclosure)
        .await
        .map_err(ApiError)?
    {
        Ok(bytes) => Ok(crate::json_view::json_view(bytes)),
        Err(code) => Ok(rejection(code)),
    }
}
type Decision = Result<Row, Code>;
fn decide(
    db: &Connection,
    action: &str,
    input: &Input,
    digest: String,
    prepared: Option<Job>,
) -> Result<Decision> {
    let a = &input.address;
    let at = now();
    if db::dataset(db)? != a.dataset {
        return Ok(Err(Code::PRECONDITION_FAILED));
    }
    let current = get(db, a)?;
    if let Some(row) = current.as_ref()
        && row.command == input.command
    {
        return Ok(if row.digest == digest {
            Ok(current.unwrap())
        } else {
            Err(Code::CONFLICT)
        });
    }
    let generation = current.as_ref().map_or(1, |r| r.generation + 1);
    let (state, expires, payload) = if action == "start" {
        if current
            .as_ref()
            .is_some_and(|r| Some(&r.review) != input.previous.as_ref() || r.review == a.review)
        {
            return Ok(Err(Code::CONFLICT));
        }
        let Some(job) = prepared else {
            return Ok(Err(Code::CONFLICT));
        };
        if opening_book::game_revision(db)?.to_string() != job.boundary.revision {
            return Ok(Err(Code::CONFLICT));
        }
        if current.is_none()
            && db.query_row("SELECT count(*) FROM paste_reviews", [], |r| {
                r.get::<_, i64>(0)
            })? >= MAX_REVIEWS
        {
            return Ok(Err(Code::SERVICE_UNAVAILABLE));
        }
        let expires = if input.revalidate {
            let Some(prior) = current.as_ref().filter(|r| r.state != "cleared") else {
                return Ok(Err(Code::GONE));
            };
            let old: Job = serde_json::from_str(&prior.payload)?;
            if (old.fen, old.moves, old.color)
                != (job.fen.clone(), job.moves.clone(), job.color.clone())
            {
                return Ok(Err(Code::CONFLICT));
            }
            prior.expires
        } else {
            input.migrated_expires.unwrap_or(at + DAY).min(at + DAY)
        };
        if expires <= at {
            return Ok(Err(Code::GONE));
        }
        let paused = input.revalidate && current.as_ref().is_some_and(|r| r.state == "paused");
        let state = if paused && job.next().is_some() {
            "paused"
        } else {
            job.state()
        };
        (state, expires, serde_json::to_string(&job)?)
    } else {
        let Some(row) = current else {
            return Ok(Err(Code::NOT_FOUND));
        };
        if row.review != a.review || row.state == "cleared" {
            return Ok(Err(Code::CONFLICT));
        }
        if action == "clear" {
            ("cleared", at + DAY, String::new())
        } else {
            if input.expected.as_ref() != Some(&row.command) {
                return Ok(Err(Code::CONFLICT));
            }
            let mut job: Job = serde_json::from_str(&row.payload)?;
            match action {
                "pause" if matches!(row.state.as_str(), "running" | "waiting") => {
                    ("paused", row.expires, row.payload)
                }
                "resume" if matches!(row.state.as_str(), "failed" | "paused") => {
                    job.backoff = 0;
                    for entry in &mut job.records {
                        entry.failures = 0;
                    }
                    (job.state(), row.expires, serde_json::to_string(&job)?)
                }
                _ => return Ok(Err(Code::CONFLICT)),
            }
        }
    };
    let row = Row {
        review: a.review.clone(),
        command: input.command.clone(),
        digest,
        generation,
        state: state.into(),
        expires,
        payload,
    };
    db.execute("INSERT OR REPLACE INTO paste_reviews(browser,dataset,review,command,digest,generation,state,expires,due,turn,payload)
 VALUES(?,?,?,?,?,?,?,?,?,(SELECT coalesce(max(turn),0)+1 FROM paste_reviews),?)",
 params![a.browser,a.dataset,a.review,row.command,row.digest,generation,state,expires,at,row.payload])?;
    Ok(Ok(row))
}
pub(crate) async fn command(
    path: PathBuf,
    writer: Writer,
    action: String,
    mut input: Input,
    start: Instant,
    disclosure: Disclosure,
) -> ViewResult {
    #[cfg(test)]
    DISPATCHES.set(DISPATCHES.get() + 1);
    if !input.address.valid()
        || uuid::Uuid::parse_str(&input.command).is_err()
        || !matches!(action.as_str(), "start" | "pause" | "resume" | "clear")
    {
        return Ok(Code::UNPROCESSABLE_ENTITY.into_response());
    }
    let digest =
        blake3::hash(&serde_json::to_vec(&(&action, &input)).map_err(|e| ApiError(e.into()))?)
            .to_hex()
            .to_string();
    let deadline = start + Duration::from_secs(5);
    match lookup(
        path.clone(),
        input.address.clone(),
        Some((input.command.clone(), digest.clone())),
        deadline,
        disclosure,
    )
    .await
    .map_err(ApiError)?
    {
        Ok(bytes) => return Ok(crate::json_view::json_view(bytes)),
        Err(Code::NOT_FOUND) => {}
        Err(code) => return Ok(rejection(code)),
    }
    let at = now();
    if !(at - DAY..=at + 300000).contains(&input.issued)
        || input.migrated_expires.is_some_and(|expires| expires <= at)
    {
        return Ok(rejection(Code::GONE));
    }
    let prepared = if action == "start" {
        let Ok(job) = Job::prepare(&mut input) else {
            return Ok(rejection(Code::UNPROCESSABLE_ENTITY));
        };
        let (kind, ply, revision) = paste_book::departure(
            path.clone(),
            input.address.dataset.clone(),
            job.color.clone(),
            job.fen.clone(),
            job.moves.clone(),
            start,
            disclosure,
        )
        .await?;
        if job.boundary
            != (Boundary {
                kind,
                ply,
                revision,
            })
        {
            return Ok(rejection(Code::CONFLICT));
        }
        Some(job)
    } else {
        None
    };
    let dataset = input.address.dataset.clone();
    let result = writer
        .foreground_until(deadline, move |db| {
            crate::writer::bounded_transaction(db, deadline, |tx| {
                decide(tx, &action, &input, digest, prepared)
            })
        })
        .await
        .map_err(ApiError)?;
    match result {
        Ok(row) => Ok(accepted(path, dataset, row, deadline, disclosure).await),
        Err(code) => Ok(rejection(code)),
    }
}

// The writer has already committed, possibly by racing a duplicate. Only
// the small receipt is available without an admitted projection.
async fn accepted(
    path: PathBuf,
    dataset: String,
    row: Row,
    deadline: Instant,
    disclosure: Disclosure,
) -> Response {
    if row.state == "cleared" {
        return Json(json!({"state":"cleared","command":row.command})).into_response();
    }
    let receipt =
        json!({"state":row.state,"command":row.command,"expires":row.expires,"withheld":true});
    let delivery = optional_read::project_before(
        Reader::PasteReview,
        path,
        deadline.min(Reader::PasteReview.deadline()),
        optional_read::VM_BUDGET,
        move |db, stopped| {
            let tx = db.transaction()?;
            ensure!(db::dataset(&tx)? == dataset);
            row.response(disclosure(&tx).ok(), stopped)
        },
        optional_read::encode,
    )
    .await;
    match delivery {
        Ok(bytes) => crate::json_view::json_view(bytes),
        Err(_) => Json(receipt).into_response(),
    }
}

struct Work {
    address: Address,
    generation: i64,
    job: Job,
}
enum Dispatch {
    Idle,
    Expire(String),
    Stage(Work),
}
fn pick(db: &Connection, at: i64) -> Result<Dispatch> {
    if let Some(browser) = db
        .query_row(
            "SELECT browser FROM paste_reviews WHERE expires<=? ORDER BY expires LIMIT 1",
            [at],
            |r| r.get(0),
        )
        .optional()?
    {
        return Ok(Dispatch::Expire(browser));
    }
    let dataset = db::dataset(db)?;
    let selected = db
        .query_row(
            "SELECT browser,review,generation,payload FROM paste_reviews
 WHERE state IN ('running','waiting') AND dataset=? AND due<=? AND expires>? ORDER BY turn LIMIT 1",
            params![dataset, at, at],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, String>(3)?)),
        )
        .optional()?;
    let Some((browser, review, generation, payload)) = selected else {
        return Ok(Dispatch::Idle);
    };
    let job: Job = serde_json::from_str(&payload)?;
    ensure!(job.version == 1);
    Ok(Dispatch::Stage(Work {
        address: Address {
            browser,
            review,
            dataset,
        },
        generation,
        job,
    }))
}
fn publish(db: &Connection, work: &Work, progress: bool, delay: i64, at: i64) -> Result<usize> {
    let a = &work.address;
    Ok(db.execute("UPDATE paste_reviews SET payload=?,state=?,due=?,turn=(SELECT max(turn)+1 FROM paste_reviews),
 generation=generation+1,expires=CASE WHEN ? THEN ? ELSE expires END
 WHERE browser=? AND dataset=? AND review=? AND generation=? AND expires>? AND state IN ('running','waiting')",
 params![serde_json::to_string(&work.job)?,work.job.state(),at+delay,progress,at+DAY,a.browser,a.dataset,a.review,work.generation,at])?)
}
async fn step(path: PathBuf, writer: &Writer) -> Result<bool> {
    let database = path.clone();
    let dispatch =
        optional_read::read_value(Reader::PasteDispatch, path, |db, _| pick(db, now())).await?;
    let mut work = match dispatch {
        Dispatch::Idle => return Ok(false),
        Dispatch::Expire(browser) => {
            writer
                .optional_transaction(Instant::now() + Duration::from_millis(250), move |tx| {
                    tx.execute(
                        "DELETE FROM paste_reviews WHERE browser=? AND expires<=?",
                        params![browser, now()],
                    )?;
                    Ok(())
                })
                .await?;
            return Ok(true);
        }
        Dispatch::Stage(work) => work,
    };
    let job = &mut work.job;
    let index = job
        .next()
        .ok_or_else(|| anyhow::anyhow!("No pending review turn"))?;
    let ply = job.turns[index];
    let depth = if job.records[index].confirm { 20 } else { 12 };
    let endpoint = wire::private_directory_owner(&database)
        .ok()
        .map(|owner| ReviewEndpoint::new(&database, owner));
    let search = evaluate_stage(
        endpoint.as_ref(),
        job.fen.clone(),
        job.moves[..ply].to_vec(),
        job.moves[ply].clone(),
        depth,
    );
    tokio::pin!(search);
    // Close this exact socket on pause, expiry or replacement. The companion
    // retains physical admission through subprocess termination.
    let generation = work.generation;
    let cancelled = async {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let a = work.address.clone();
            let current=optional_read::read_value(Reader::PasteDispatch,database.clone(),move|db,_|{
                Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM paste_reviews WHERE browser=? AND dataset=? AND review=? AND generation=? AND expires>?)",params![a.browser,a.dataset,a.review,generation,now()],|r|r.get::<_,bool>(0))?)
            }).await;
            if matches!(current, Ok(false)) {
                return;
            }
        }
    };
    let result = tokio::select! {result=&mut search=>result,_=cancelled=>return Ok(true)};
    let (progress, delay) = job.advance(index, result);
    let work = std::sync::Arc::new(work);
    // Keep the completed proposal through temporary writer contention.
    loop {
        let proposal = work.clone();
        let applied = writer
            .optional_transaction(Instant::now() + Duration::from_millis(250), move |tx| {
                publish(tx, &proposal, progress, delay, now())
            })
            .await;
        match applied {
            Err(e) if e.is::<crate::writer::Unavailable>() => {
                tokio::time::sleep(Duration::from_millis(250)).await
            }
            other => {
                other?;
                return Ok(true);
            }
        }
    }
}
pub(crate) async fn run(path: PathBuf, writer: Writer, mut stop: watch::Receiver<bool>) {
    while !*stop.borrow() {
        tokio::select! {
         _=stop.changed()=>break,
         result=step(path.clone(),&writer)=>{
          if matches!(result,Ok(true)){continue}
         }
        }
        tokio::select! {_=stop.changed()=>break,_=tokio::time::sleep(Duration::from_millis(1000))=>{}}
    }
}

#[cfg(test)]
mod tests;
