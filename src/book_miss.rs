//! Application workflow for applying authored-book misses from accepted games.
use crate::{
    db,
    games::{self, MissChronology},
    opening_book::{Cache, Decision},
    opening_miss::{self, AcceptanceBudget, Apply, BookEffect},
    writer::Writer,
};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Days, Local, NaiveDate, NaiveTime, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior::Immediate, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    thread::JoinHandle,
    time::{Duration, Instant},
};
use tokio::sync::watch;

const PAGE: u8 = 24;
const BACKFILL: &str = "backfill";
const FUTURE: &str = "future";
const TURN_LIMIT: Duration = Duration::from_secs(15);
const IDLE_WAIT: Duration = Duration::from_secs(1);
const RETRY_WAIT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub struct Conflict(pub &'static str);
impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.0 {
            "stale_dataset" => "This command addresses another Tempo dataset.",
            "run_changed" => "The backfill changed. Read its current status.",
            "not_prepared" => "Prepare the backfill before applying it.",
            "not_started" => "Start the backfill before turning on automatic recovery.",
            "invalid_run" => "Use a UUID to identify the backfill.",
            _ => "The opening book changed. Prepare a new preview.",
        })
    }
}
impl std::error::Error for Conflict {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunCommand {
    pub dataset: String,
    pub run: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusQuery {
    pub dataset: String,
    #[serde(default)]
    pub after: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsCommand {
    pub dataset: String,
    pub enabled: bool,
}

struct Run {
    id: String,
    phase: String,
    as_of: i64,
    first_day: String,
    last_day: String,
    authoring: i64,
    cutoff: i64,
    scan_after: i64,
    future_after: i64,
    scanned: i64,
    unknown_date: i64,
    outside_window: i64,
}

fn run(db: &Connection) -> Result<Option<Run>> {
    Ok(db
        .query_row(
            "SELECT run,phase,as_of,first_day,last_day,authoring,cutoff,scan_after,future_after,
                scanned,unknown_date,outside_window FROM book_miss_run WHERE singleton=1",
            [],
            |r| {
                Ok(Run {
                    id: r.get(0)?,
                    phase: r.get(1)?,
                    as_of: r.get(2)?,
                    first_day: r.get(3)?,
                    last_day: r.get(4)?,
                    authoring: r.get(5)?,
                    cutoff: r.get(6)?,
                    scan_after: r.get(7)?,
                    future_after: r.get(8)?,
                    scanned: r.get(9)?,
                    unknown_date: r.get(10)?,
                    outside_window: r.get(11)?,
                })
            },
        )
        .optional()?)
}

use crate::opening_book::game_revision as authoring;

fn check_dataset(db: &Connection, expected: &str) -> Result<()> {
    ensure!(db::dataset(db)? == expected, Conflict("stale_dataset"));
    Ok(())
}

pub fn enabled(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT enabled FROM book_miss_settings WHERE singleton=1",
        [],
        |r| r.get(0),
    )?)
}

pub fn settings(db: &Connection) -> Result<Value> {
    let can_enable: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM book_miss_run WHERE phase IN ('applying','done'))",
        [],
        |r| r.get(0),
    )?;
    Ok(json!({"dataset":db::dataset(db)?,"enabled":enabled(db)?,"can_enable":can_enable}))
}

pub fn save_settings(db: &mut Connection, input: SettingsCommand) -> Result<Value> {
    let tx = db.transaction_with_behavior(Immediate)?;
    check_dataset(&tx, &input.dataset)?;
    if input.enabled {
        ensure!(
            run(&tx)?.is_some_and(|r| matches!(r.phase.as_str(), "applying" | "done")),
            Conflict("not_started")
        );
    }
    tx.execute(
        "UPDATE book_miss_settings SET enabled=?1 WHERE singleton=1 AND enabled<>?1",
        [input.enabled],
    )?;
    let response = settings(&tx)?;
    tx.commit()?;
    Ok(response)
}

pub fn prepare(db: &mut Connection, input: RunCommand) -> Result<Value> {
    ensure!(uuid(&input.run), Conflict("invalid_run"));
    let tx = db.transaction_with_behavior(Immediate)?;
    check_dataset(&tx, &input.dataset)?;
    let existing = run(&tx)?;
    let revision = authoring(&tx)?;
    let new_preview = existing.as_ref().is_none_or(|r| {
        r.id != input.run
            && (r.phase == "stale"
                || (matches!(r.phase.as_str(), "ready" | "preparing") && r.authoring != revision))
    });
    if new_preview {
        ensure!(
            tx.execute(
                "INSERT OR IGNORE INTO book_miss_preparations VALUES (?1)",
                [&input.run]
            )? == 1,
            Conflict("run_changed")
        );
        let now = Utc::now();
        let last_day = now.with_timezone(&Local).date_naive();
        let first_day = last_day
            .checked_sub_days(Days::new(29))
            .context("Invalid backfill date")?;
        tx.execute(
            "INSERT OR REPLACE INTO book_miss_run
             (singleton,run,phase,as_of,first_day,last_day,authoring,cutoff,future_after)
             VALUES(1,?1,'preparing',?2,?3,?4,?5,?6,?6)",
            params![
                input.run,
                now.timestamp(),
                first_day.to_string(),
                last_day.to_string(),
                revision,
                games::archive_end(&tx)?
            ],
        )?;
    }
    let reply = header(&tx)?;
    tx.commit()?;
    Ok(reply)
}

pub fn apply(db: &mut Connection, input: RunCommand) -> Result<Value> {
    let tx = db.transaction_with_behavior(Immediate)?;
    check_dataset(&tx, &input.dataset)?;
    let saved = run(&tx)?.ok_or(Conflict("not_prepared"))?;
    ensure!(saved.id == input.run, Conflict("run_changed"));
    match saved.phase.as_str() {
        "ready" => {
            if saved.authoring != authoring(&tx)? {
                tx.execute(
                    "UPDATE book_miss_run SET phase='stale' WHERE singleton=1",
                    [],
                )?;
                tx.commit()?;
                return Err(Conflict("book_changed").into());
            }
            tx.execute(
                "UPDATE book_miss_run SET phase='applying' WHERE singleton=1",
                [],
            )?;
        }
        "done" | "applying" => {}
        "stale" => return Err(Conflict("book_changed").into()),
        _ => return Err(Conflict("not_prepared").into()),
    }
    let reply = header(&tx)?;
    tx.commit()?;
    Ok(reply)
}

fn uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

fn header(db: &Connection) -> Result<Value> {
    let Some(run) = run(db)? else {
        return Ok(json!({"state":"not_prepared","automatic_enabled":false}));
    };
    let phase =
        if matches!(run.phase.as_str(), "ready" | "preparing") && run.authoring != authoring(db)? {
            "stale"
        } else {
            &run.phase
        };
    Ok(json!({"run":run.id,"state":phase,"as_of":run.as_of,
        "first_day":run.first_day,"last_day":run.last_day,
        "archive_cutoff":run.cutoff,"scanned":run.scanned,"unknown_date":run.unknown_date,
        "outside_window":run.outside_window,"automatic_enabled":enabled(db)?}))
}

fn verdict_free(result: &str) -> bool {
    matches!(result, "outside_window" | "unknown_date" | "indeterminate_activation_day" | "no_book")
}

// The saved chronology predates match depths. All five keys, including
// nullable values, were already emitted by the first backfill writer.
fn valid_origin(origin: &Value, unknown_date: bool) -> bool {
    let Some(fields) = origin.as_object() else { return false };
    if fields.len() != 5 || !["origin","source_url","source_date","source_time","precision"]
        .iter().all(|key| fields.contains_key(*key)) {
        return false;
    }
    let date = &origin["source_date"];
    let time = &origin["source_time"];
    let url = &origin["source_url"];
    let precision = &origin["precision"];
    let utc = origin["origin"] == "pgn_utc_date";
    (url.is_null() || url.as_str().is_some_and(|s| s.len() <= 2048))
        && (utc || matches!(origin["origin"].as_str(), Some("archive_display" | "pgn_date")))
        && if unknown_date {
            origin["origin"] == "archive_display" && date.is_null() && time.is_null() && precision.is_null()
        } else {
            date.as_str().is_some_and(|s| s.parse::<NaiveDate>().is_ok())
                && if time.is_null() {
                    precision == "date"
                } else {
                    utc && precision == "second" && time.as_str().is_some_and(|s| s.parse::<NaiveTime>().is_ok())
                }
        }
}

fn valid_priority(value: &Value) -> bool {
    value.as_object().is_some_and(|priority| {
        value["goal_id"].as_i64().is_some_and(|id| id > 0)
            && matches!(value["intent"].as_str(), Some("recorded" | "joined_existing"))
            && priority.iter().all(|(key, field)| match key.as_str() {
                "goal_id" | "intent" => true,
                "mode" => field == "game_study",
                _ => false,
            })
    })
}

// Require exactly the fields written at preparation, plus the terminal
// evidence for this outcome. An existing receipt found at preparation
// has no priority attachment. One encountered during apply does.
fn valid_miss_fields(result: &str, detail: &Value, count: usize) -> bool {
    let Some(played) = detail["played_uci"].as_str() else { return false };
    if !crate::chess::is_standard_uci(played) || detail["target"]["expected_uci"] == played {
        return false;
    }
    let Some(effect @ ("again" | "introduction_priority")) = detail["planned_effect"].as_str() else {
        return false;
    };
    let receipt = detail["receipt_request"].as_str().is_some_and(uuid);
    match result {
        "selected_again" => count == 5 && effect == "again",
        "selected_introduction" => count == 5 && effect == "introduction_priority",
        "needs_review" => count == 6 && detail["conflict"].as_str().is_some_and(opening_miss::Rejected::is_code),
        "already_processed" => receipt && (count == 6 || count == 7 && valid_priority(&detail["priority"])),
        "again" | "introduction_priority" => count == 7 && receipt && valid_priority(&detail["priority"]),
        _ => false,
    }
}

fn item_visible(
    tx: &rusqlite::Transaction<'_>,
    game: &str,
    result: &str,
    detail: &Value,
    withheld: &[String],
    check: &dyn Fn() -> Result<()>,
) -> Result<bool> {
    // Check the retained shape before either disclosing it or using it as
    // authority. A settled exercise does not repair an invalid report.
    let Some(fields) = detail.as_object() else {
        return Ok(false);
    };
    if !valid_origin(&detail["origin"], result == "unknown_date") {
        return Ok(false);
    }
    let plies = match result {
        "followed_book" => {
            if !fields.contains_key("ply") || !detail["ply"].is_null() || fields.keys().any(|k| !matches!(k.as_str(), "origin" | "ply" | "matched_plies")) {
                return Ok(false);
            }
            match fields.get("matched_plies") {
                None => None, // Legacy reports have no exact stopping point.
                Some(value) => {
                    let Some(n) = value.as_u64().filter(|n| (1..=crate::chess::MAX_PLIES as u64).contains(n)) else {
                        return Ok(false);
                    };
                    Some(n as usize)
                }
            }
        }
        reason if verdict_free(reason) => {
            return Ok(if reason == "no_book" {
                fields.len() == 2 && fields.contains_key("ply") && detail["ply"].is_null()
            } else {
                fields.len() == 1
            });
        }
        _ => {
            let Some(ply) = detail["ply"].as_u64().filter(|p| *p < crate::chess::MAX_PLIES as u64) else {
                return Ok(false);
            };
            match result {
                "opponent_departure" | "ambiguous_departure" | "unavailable_reply" => {
                    if fields.keys().any(|key| !matches!(key.as_str(), "origin" | "ply")) {
                        return Ok(false);
                    }
                }
                "again" | "already_processed" | "introduction_priority" | "selected_again"
                | "selected_introduction" | "needs_review" => {
                    let Ok(target) = crate::catalog::MissTarget::deserialize(&detail["target"]) else {
                        return Ok(false);
                    };
                    if !valid_miss_fields(result, detail, fields.len())
                        || !target.valid_retained_values()
                        || withheld.contains(&target.position_id)
                    {
                        return Ok(false);
                    }
                }
                _ => return Ok(false),
            }
            Some(ply as usize + 1)
        }
    };
    games::archived_prefix_visible(tx, game, plies, withheld, check)
}

pub fn status(tx: &rusqlite::Transaction<'_>, input: StatusQuery, withheld: &[String], check: &dyn Fn() -> Result<()>) -> Result<Value> {
    check_dataset(tx, &input.dataset)?;
    let mut reply = header(tx)?;
    let Some(id) = reply["run"].as_str() else {
        return Ok(reply);
    };
    let mut stmt = tx.prepare(
        "SELECT ordinal,game_id,cohort,day,played_at,result,
                CASE WHEN octet_length(detail)<=32768 THEN detail END
         FROM book_miss_item
         WHERE run=?1 AND ordinal>?2 ORDER BY ordinal LIMIT 33",
    )?;
    let mut rows = stmt.query(params![id, input.after.max(0)])?;
    let mut items = Vec::<Value>::new();
    let mut next = Value::Null;
    let mut incomplete = [false; 2];
    while let Some(row) = rows.next()? {
        check()?;
        if items.len() == 32 {
            next = items[31]["ordinal"].clone();
            break;
        }
        let ordinal: i64 = row.get(0)?;
        let game: String = row.get(1)?;
        let result: String = row.get(5)?;
        let cohort: String = row.get(2)?;
        let detail = row.get_ref(6)?.as_str().ok()
            .and_then(|text| serde_json::from_str::<Value>(text).ok());
        let visible = detail.as_ref().map(|d| item_visible(tx, &game, &result, d, withheld, check))
            .transpose()?.unwrap_or(false);
        if !visible {
            incomplete[usize::from(cohort == FUTURE)] = true;
            items.push(json!({"ordinal":ordinal, "withheld":true}));
            continue;
        };
        items.push(json!({"ordinal":ordinal,"game_id":game,
            "cohort":cohort,"day":row.get::<_,String>(3)?,
            "played_at":row.get::<_,Option<i64>>(4)?,"result":result,"detail":detail}));
    }

    // A singleton aggregate can identify a hidden verdict, even on a different page.
    // Publish verdict counts only for a cohort fully authorized on this page.
    let mut counts = json!({"backfill":{},"future":{}});
    let mut sizes = [0_i64; 2];
    let mut stmt =
        tx.prepare("SELECT cohort,result,count FROM book_miss_counts WHERE run=?1 AND count>0")?;
    let mut rows = stmt.query([id])?;
    while let Some(row) = rows.next()? {
        let cohort: String = row.get(0)?;
        let result: String = row.get(1)?;
        let count: i64 = row.get(2)?;
        sizes[usize::from(cohort == FUTURE)] += count;
        counts[&cohort][&result] = json!(count);
    }
    for (index, cohort) in [BACKFILL, FUTURE].into_iter().enumerate() {
        let totals = counts[cohort].as_object_mut().unwrap();
        let visible = items.iter().filter(|item| item["cohort"] == cohort).count();
        if incomplete[index] || (!withheld.is_empty() && sizes[index] != visible as i64) {
            let before = totals.len();
            totals.retain(|result, _| verdict_free(result));
            if incomplete[index] || totals.len() != before {
                reply["counts_withheld"] = json!(true);
            }
        }
    }
    reply["counts"] = counts;
    reply["next_after"] = next;
    reply["items"] = Value::Array(items);
    Ok(reply)
}

struct Chronology {
    source_day: NaiveDate,
    day: String,
    timestamp: Option<i64>,
}

fn chronology(origin: &MissChronology) -> Option<Chronology> {
    let day = origin.source_date.as_deref()?.parse::<NaiveDate>().ok()?;
    let utc = origin
        .source_time
        .as_deref()
        .and_then(|time| time.parse::<NaiveTime>().ok())
        .map(|time| day.and_time(time).and_utc());
    Some(Chronology {
        source_day: day,
        day: utc
            .map_or(day, |time| time.with_timezone(&Local).date_naive())
            .to_string(),
        timestamp: utc.map(|time| time.timestamp()),
    })
}

impl Chronology {
    fn exclusion(&self, run: &Run, cohort: &str, now: i64) -> Option<&'static str> {
        if cohort == BACKFILL {
            return (self.day < run.first_day
                || self.day > run.last_day
                || self.timestamp.is_some_and(|time| time > run.as_of))
            .then_some("outside_window");
        }
        let today = DateTime::from_timestamp(now, 0)
            .expect("current date")
            .with_timezone(&Local)
            .date_naive()
            .to_string();
        if self.day < run.last_day
            || self.day > today
            || self
                .timestamp
                .is_some_and(|time| time <= run.as_of || time > now)
        {
            return Some("outside_window");
        }
        if self.day == run.last_day && self.timestamp.is_none() {
            return Some("indeterminate_activation_day");
        }
        None
    }
}

struct VerifiedDeparture {
    source_day: String,
    book: i64,
    target: Box<crate::catalog::MissTarget>,
    ply: usize,
    played: String,
}

struct Item {
    evaluated: bool,
    departure: Option<VerifiedDeparture>,
    ordinal: i64,
    game_id: String,
    day: String,
    played_at: Option<i64>,
    result: &'static str,
    preview: Option<String>,
    detail: Value,
}

impl Item {
    fn from_archive(
        tx: &Connection,
        run: &Run,
        cohort: &str,
        revision: i64,
        book: &mut Cache,
        game: games::ArchiveGame,
        stopping: &dyn Fn() -> bool,
    ) -> Result<Self> {
        ensure!(!stopping(), "Opening miss preparation stopped");
        let origin = games::miss_origin(tx, &game.id)?;
        let date = chronology(&origin.chronology);
        let mut item = Self {
            evaluated: false,
            departure: None,
            ordinal: game.ordinal,
            game_id: game.id,
            day: date.as_ref().map_or("", |d| &d.day).into(),
            played_at: date.as_ref().and_then(|d| d.timestamp),
            result: "unknown_date",
            preview: None,
            detail: json!({"origin":origin}),
        };
        let Some(date) = date else { return Ok(item) };
        if let Some(reason) = date.exclusion(run, cohort, Utc::now().timestamp()) {
            item.result = reason;
            return Ok(item);
        }
        let (mainline, learner) = games::book_game(tx, &item.game_id)?;
        let current = book.current(tx, revision, stopping)?;
        let decision = current.evaluate(&mainline, learner, stopping)?;
        item.evaluated = true;
        match decision {
            Decision::NoMiss { reason, ply, matched_plies } => {
                if reason == "followed_book" {
                    item.detail["matched_plies"] = json!(matched_plies);
                }
                item.result = reason;
                item.detail["ply"] = json!(ply);
            }
            Decision::Miss {
                ply,
                played,
                target,
                route,
            } => {
                let (mut apply, existing) = opening_miss::prepare_book(
                    tx,
                    item.game_id.clone(),
                    *target.clone(),
                    ply,
                    json!({"ply":ply,"played_uci":played,"origin":origin}),
                )?;
                if cohort == FUTURE {
                    apply.bind_forward(revision, &target, ply, route)?;
                }
                let (_, _, introduced) = apply.book_expectation();
                item.result = if existing.is_some() {
                    "already_processed"
                } else if introduced {
                    "selected_again"
                } else {
                    "selected_introduction"
                };
                item.detail["ply"] = json!(ply);
                item.detail["played_uci"] = json!(played);
                item.detail["target"] = json!(target);
                item.departure = Some(VerifiedDeparture {
                    source_day: date.source_day.to_string(),
                    book: revision,
                    target,
                    ply,
                    played,
                });
                item.detail["planned_effect"] = json!(if introduced {
                    "again"
                } else {
                    "introduction_priority"
                });
                if let Some(receipt) = existing {
                    item.detail["receipt_request"] = receipt["request_id"].clone();
                } else {
                    item.preview = Some(serde_json::to_string(&apply)?);
                }
            }
        }
        Ok(item)
    }

    fn persist(&self, db: &Connection, run: &str, cohort: &str) -> Result<()> {
        let departure = self.departure.as_ref();
        db.execute(
            "INSERT INTO book_miss_item(run,cohort,ordinal,game_id,day,played_at,result,preview,detail,
                verified_book,verified_card,verified_position,verified_version,verified_ply,verified_move,verified_source_day,evaluated)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
            params![run,cohort,self.ordinal,self.game_id,self.day,self.played_at,self.result,self.preview,
                serde_json::to_string(&self.detail)?,departure.map(|d| d.book),departure.map(|d| &d.target.card_id),
                departure.map(|d| &d.target.position_id),departure.map(|d| &d.target.answer_version),
                departure.map(|d| d.ply),departure.map(|d| &d.played), departure.map(|d| &d.source_day), self.evaluated],
        )?;
        Ok(())
    }
}

#[cfg(test)]
pub type ReaderSetup = Box<dyn FnOnce(&Connection) + Send>;

pub fn start(
    path: PathBuf,
    writer: Writer,
    shutdown: watch::Receiver<bool>,
    #[cfg(test)] configure_reader: Option<ReaderSetup>,
) -> std::io::Result<JoinHandle<()>> {
    start_worker(
        path,
        writer,
        shutdown,
        "tempo-book-recovery",
        recover,
        #[cfg(test)]
        configure_reader,
    )
}

pub fn start_refresh(
    path: PathBuf,
    writer: Writer,
    shutdown: watch::Receiver<bool>,
) -> std::io::Result<JoinHandle<()>> {
    start_worker(
        path,
        writer,
        shutdown,
        "tempo-book-cues",
        refresh_departures,
        #[cfg(test)]
        None,
    )
}

type Work = fn(&Connection, &mut Cache, &Turn<'_>) -> Result<bool>;

fn start_worker(
    path: PathBuf,
    writer: Writer,
    shutdown: watch::Receiver<bool>,
    name: &'static str,
    work: Work,
    #[cfg(test)] configure_reader: Option<ReaderSetup>,
) -> std::io::Result<JoinHandle<()>> {
    let runtime = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _runtime = runtime.enter();
            worker(
                path,
                writer,
                shutdown,
                name,
                work,
                #[cfg(test)]
                configure_reader,
            );
        })
}

fn worker(
    path: PathBuf,
    writer: Writer,
    mut shutdown: watch::Receiver<bool>,
    name: &str,
    work: Work,
    #[cfg(test)] mut configure_reader: Option<ReaderSetup>,
) {
    let runtime = tokio::runtime::Handle::current();
    let mut read = None;
    let mut book = Cache::default();
    while !*shutdown.borrow() {
        let turn = Turn {
            writer: &writer,
            deadline: Instant::now() + TURN_LIMIT,
            shutdown: &shutdown,
        };
        let started = Instant::now();
        let result = (|| {
            if read.is_none() {
                let connection = db::Database::read_with_busy_timeout(&path, Duration::ZERO)?;
                #[cfg(test)]
                if let Some(configure) = configure_reader.take() {
                    configure(&connection);
                }
                read = Some(connection);
            }
            turn.read(read.as_ref().expect("opened book reader"), &mut book, work)
        })();
        use tempo_activity_wire::{timing, Operation, Outcome};
        let operation = if name == "tempo-book-cues" { Operation::BookCueRefresh } else { Operation::BookRecovery };
        if !matches!(result, Ok(false)) {
            timing(operation, if result.is_ok() { Outcome::Ok } else { Outcome::Failed }, started.elapsed());
        }
        let delay = match result {
            Ok(true) => continue,
            Ok(false) => IDLE_WAIT,
            Err(_) if *shutdown.borrow() => break,
            Err(error) => {
                eprintln!("{name}: {error:#}");
                RETRY_WAIT
            }
        };
        let _ = runtime.block_on(async {
            tokio::time::timeout(delay, shutdown.wait_for(|stopping| *stopping)).await
        });
    }
}

struct Turn<'a> {
    writer: &'a Writer,
    deadline: Instant,
    shutdown: &'a watch::Receiver<bool>,
}

impl Turn<'_> {
    fn stopping(&self) -> bool {
        Instant::now() >= self.deadline || *self.shutdown.borrow()
    }

    fn read(&self, db: &Connection, book: &mut Cache, work: Work) -> Result<bool> {
        let (deadline, shutdown) = (self.deadline, self.shutdown.clone());
        db.progress_handler(
            1_000,
            Some(move || Instant::now() >= deadline || *shutdown.borrow()),
        );
        let result = work(db, book, self);
        db.progress_handler(0, None::<fn() -> bool>);
        result
    }

    fn write(
        &self,
        apply: impl FnMut(&mut Connection) -> Result<bool> + Send + 'static,
    ) -> Result<bool> {
        self.writer
            .recovery_until(self.deadline, self.shutdown, apply)
    }
}

fn recover(db: &Connection, book: &mut Cache, turn: &Turn<'_>) -> Result<bool> {
    let tx = db.unchecked_transaction()?;
    let Some(saved) = run(&tx)? else {
        return Ok(false);
    };
    let automatic = enabled(&tx)?;
    if matches!(saved.phase.as_str(), "preparing" | "ready") && authoring(&tx)? != saved.authoring {
        tx.commit()?;
        return turn.write(move |db| {
            Ok(db.execute(
                "UPDATE book_miss_run SET phase='stale'
                 WHERE run=?1 AND phase IN ('preparing','ready')",
                [&saved.id],
            )? != 0)
        });
    }
    match saved.phase.as_str() {
        "preparing" => prepare_page(tx, book, saved, BACKFILL, turn),
        "applying" => apply_one(tx, saved, BACKFILL, book, turn),
        "done" if automatic => {
            if apply_one(tx, saved, FUTURE, book, turn)? {
                return Ok(true);
            }
            let tx = db.unchecked_transaction()?;
            let Some(saved) = run(&tx)? else {
                return Ok(false);
            };
            prepare_page(tx, book, saved, FUTURE, turn)
        }
        _ => Ok(false),
    }
}

fn refresh_cursor(db: &Connection) -> Result<(i64, i64)> {
    Ok(db.query_row(
        "SELECT book,after_row FROM game_departure_refresh WHERE singleton=1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

fn refresh_departures(db: &Connection, book: &mut Cache, turn: &Turn<'_>) -> Result<bool> {
    let tx = db.unchecked_transaction()?;
    let revision = authoring(&tx)?;
    let cursor = refresh_cursor(&tx)?;
    let after = if cursor.0 == revision { cursor.1 } else { 0 };
    // Keep the seek bounded even if many retained rows were excluded from verification.
    let mut page = tx.prepare(
        "SELECT rowid,game_id,
        evaluated=1 AND verified_book IS NOT ?2
        FROM book_miss_item WHERE rowid>?1 ORDER BY rowid LIMIT 12",
    )?;
    let rows = page
        .query_map((after, revision), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(page);
    let Some(last) = rows.last().map(|entry| entry.0) else {
        return Ok(false);
    };
    let mut updates = Vec::new();
    for (row, id, needs_check) in rows {
        if !needs_check {
            continue;
        }
        ensure!(!turn.stopping(), "Opening departure refresh stopped");
        let departure = if let Some(source_day) = games::archived_source_day(&tx, &id)? {
            let (mainline, learner) = games::book_game(&tx, &id)?;
            match book.current(&tx, revision, &|| turn.stopping())?.evaluate(
                &mainline,
                learner,
                &|| turn.stopping(),
            )? {
                Decision::Miss {
                    ply,
                    played,
                    target,
                    ..
                } => Some(VerifiedDeparture {
                    book: revision,
                    target,
                    ply,
                    played,
                    source_day: source_day.to_string(),
                }),
                Decision::NoMiss { .. } => None,
            }
        } else {
            None
        };
        updates.push((row, departure));
    }
    tx.commit()?;
    turn.writer.publish_optional(turn.deadline, turn.shutdown, move |tx| {
        publish_refresh(tx, revision, cursor, last, &updates)
    })
}

fn publish_refresh(
    tx: &rusqlite::Transaction<'_>,
    revision: i64,
    cursor: (i64, i64),
    last: i64,
    updates: &[(i64, Option<VerifiedDeparture>)],
) -> Result<bool> {
    if revision != authoring(tx)? || cursor != refresh_cursor(tx)? {
        return Ok(false);
    }
    for (row, departure) in updates {
        let result = departure.as_ref();
        tx.execute("UPDATE book_miss_item SET verified_book=?2,verified_card=?3,verified_position=?4,
            verified_version=?5,verified_ply=?6,verified_move=?7,verified_source_day=?8 WHERE rowid=?1",
            params![row,result.map(|d| d.book),result.map(|d| &d.target.card_id),result.map(|d| &d.target.position_id),
                result.map(|d| &d.target.answer_version),result.map(|d| d.ply),result.map(|d| &d.played),
                result.map(|d| &d.source_day)])?;
    }
    tx.execute(
        "UPDATE game_departure_refresh SET book=?1,after_row=?2 WHERE singleton=1",
        (revision, last),
    )?;
    Ok(true)
}

fn prepare_page(
    tx: rusqlite::Transaction<'_>,
    book: &mut Cache,
    saved: Run,
    cohort: &'static str,
    turn: &Turn<'_>,
) -> Result<bool> {
    let revision = authoring(&tx)?;
    let after = if cohort == BACKFILL {
        saved.scan_after
    } else {
        saved.future_after
    };
    let through = if cohort == BACKFILL {
        saved.cutoff
    } else {
        i64::MAX
    };
    let page = games::archive_page(
        &tx,
        after,
        through,
        if cohort == BACKFILL { PAGE } else { 1 },
    )?;
    if page.is_empty() && cohort == FUTURE {
        return Ok(false);
    }
    let count = page.len();
    let mut entries = Vec::with_capacity(count);
    for game in page {
        entries.push(Item::from_archive(
            &tx,
            &saved,
            cohort,
            revision,
            book,
            game,
            &|| turn.stopping(),
        )?);
    }
    tx.commit()?;
    turn.write(move |db| {
        let tx = db.transaction_with_behavior(Immediate)?;
        let Some(current) = run(&tx)? else {
            return Ok(false);
        };
        if current.id != saved.id
            || current.phase != saved.phase
            || revision != authoring(&tx)?
            || (cohort == BACKFILL && current.scan_after != after)
            || (cohort == FUTURE && (!enabled(&tx)? || current.future_after != after))
        {
            return Ok(false);
        }
        let writes_before = tx.total_changes();
        let mut skipped = [0, 0];
        for item in &entries {
            if cohort == BACKFILL && matches!(item.result, "unknown_date" | "outside_window") {
                skipped[usize::from(item.result == "outside_window")] += 1;
            } else {
                item.persist(&tx, &current.id, cohort)?;
            }
        }
        let last = entries.last().map_or(after, |item| item.ordinal);
        if cohort == BACKFILL {
            tx.execute(
                "UPDATE book_miss_run SET scan_after=?1,scanned=scanned+?2,
                 unknown_date=unknown_date+?3,outside_window=outside_window+?4,
                 phase=CASE WHEN ?5 THEN 'ready' ELSE phase END WHERE singleton=1",
                params![last, count, skipped[0], skipped[1], count < PAGE.into()],
            )?;
        } else {
            tx.execute(
                "UPDATE book_miss_run SET future_after=?1 WHERE singleton=1",
                [last],
            )?;
        }
        ensure!(
            tx.total_changes() - writes_before <= opening_miss::WRITE_LIMIT,
            "Opening miss preparation exceeds its write bound"
        );
        tx.commit()?;
        Ok(true)
    })
}

struct Pending {
    ordinal: i64,
    game: String,
    preview: String,
    finalized: Option<String>,
    detail: String,
}

fn apply_one(
    tx: rusqlite::Transaction<'_>,
    saved: Run,
    cohort: &'static str,
    book: &mut Cache,
    turn: &Turn<'_>,
) -> Result<bool> {
    let pending = tx.query_row(
        "SELECT ordinal,preview,finalized,detail,game_id FROM book_miss_item
         WHERE run=?1 AND cohort=?2 AND result IN ('selected_again','selected_introduction') ORDER BY day,played_at,ordinal LIMIT 1",
        (&saved.id,cohort), |r| Ok(Pending {
            ordinal:r.get(0)?,preview:r.get(1)?,finalized:r.get(2)?,detail:r.get(3)?,game:r.get(4)?,
        }),
    ).optional()?;
    let forward = if cohort == FUTURE {
        let Some(item) = &pending else { return Ok(false) };
        let revision = authoring(&tx)?;
        let mut apply: Apply = serde_json::from_str(&item.preview)?;
        let checked = if apply.forward_book() == Some(revision) {
            Ok(apply)
        } else {
            // A schema-84 preview or an intervening book change requires a
            // fresh verification of the same addressed game and selected miss.
            let (game, learner) = games::book_game(&tx, &item.game)?;
            match book.current(&tx, revision, &|| turn.stopping())?
                .evaluate(&game, learner, &|| turn.stopping())? {
                Decision::Miss { target, ply, route, .. } => apply
                    .bind_forward(revision, &target, ply, route).map(|()| apply),
                Decision::NoMiss { .. } => Err(opening_miss::Rejected::TargetChanged.into()),
            }
        };
        Some((revision, checked.map_err(|error| {
            error.downcast_ref::<opening_miss::Rejected>()
                .map_or("target_changed", opening_miss::Rejected::code)
        })))
    } else {
        None
    };
    tx.commit()?;
    turn.write(move |db| {
        let Some(current) = run(db)? else {
            return Ok(false);
        };
        if current.id != saved.id
            || current.phase != saved.phase
            || (cohort == FUTURE && !enabled(db)?)
        {
            return Ok(false);
        }
        let Some(item) = &pending else {
            db.execute(
                "UPDATE book_miss_run SET phase='done' WHERE singleton=1",
                [],
            )?;
            return Ok(true);
        };
        if let Some((revision, _)) = &forward
            && authoring(db)? != *revision
        {
            return Ok(true);
        }
        match &forward {
            Some((_, Err(reason))) => {
                let mut detail: Value = serde_json::from_str(&item.detail)?;
                detail["conflict"] = json!(reason);
                record_item(db, &saved.id, cohort, item.ordinal, "needs_review", &detail)?;
                Ok(true)
            }
            _ => {
                let forward = forward.as_ref().and_then(|(_, prepared)| prepared.as_ref().ok());
                accept_item(db, &saved.id, cohort, item, forward)
            }
        }
    })
}

fn accept_item(
    db: &mut Connection, run: &str, cohort: &str, item: &Pending, forward: Option<&Apply>,
) -> Result<bool> {
    let turn_start = db.total_changes();
    let original: Apply = serde_json::from_str(&item.preview)?;
    let (card, initial, _) = original.book_expectation();
    let mut apply: Apply = if let Some(forward) = forward {
        forward.clone()
    } else if let Some(exact) = &item.finalized {
        serde_json::from_str(exact)?
    } else {
        let mut apply: Apply = serde_json::from_str(&item.preview)?;
        if cohort == BACKFILL && let Some(version) = db.query_row(
            "SELECT accepted_version FROM book_miss_chain WHERE run=?1 AND card=?2 AND original_version=?3",
            params![run,card,initial], |r| r.get(0),
        ).optional()? {
            apply.set_book_schedule(version)?;
        }
        db.execute(
            "UPDATE book_miss_item SET finalized=?1 WHERE run=?2 AND cohort=?3 AND ordinal=?4",
            params![serde_json::to_string(&apply)?, run, cohort, item.ordinal],
        )?;
        apply
    };
    let mut detail: Value = serde_json::from_str(&item.detail)?;
    let accepted = (|| {
        let tx = db.transaction_with_behavior(Immediate)?;
        {
            let _budget = AcceptanceBudget::start(&tx);
            if forward.is_some() {
                apply.finalize_forward(&tx)?;
                tx.execute(
                    "UPDATE book_miss_item SET finalized=?1 WHERE run=?2 AND cohort=?3 AND ordinal=?4",
                    params![serde_json::to_string(&apply)?, run, cohort, item.ordinal],
                )?;
            }
            let receipt = apply.accept_in_transaction(&tx, turn_start)?;
            detail["receipt_request"] = json!(receipt.request);
            detail["priority"] = receipt.priority;
            let outcome = match receipt.effect {
                BookEffect::AlreadyProcessed => "already_processed",
                BookEffect::Again { schedule_version } => {
                    if cohort == BACKFILL {
                        let accepted = schedule_version.context("Again receipt has no schedule version")?;
                        tx.execute("INSERT INTO book_miss_chain VALUES(?1,?2,?3,?4)
                            ON CONFLICT(run,card,original_version) DO UPDATE SET accepted_version=excluded.accepted_version",
                            params![run,card,initial,accepted])?;
                    }
                    "again"
                }
                BookEffect::IntroductionPriority => "introduction_priority",
            };
            record_item(&tx, run, cohort, item.ordinal, outcome, &detail)?;
            ensure!(
                tx.total_changes() - turn_start <= opening_miss::WRITE_LIMIT,
                "opening miss exceeds its write bound"
            );
        }
        tx.commit()?;
        Ok::<_, anyhow::Error>(())
    })();
    if let Err(error) = accepted {
        let Some(reason) = error.downcast_ref::<opening_miss::Rejected>() else {
            return Err(error);
        };
        detail["conflict"] = json!(reason.code());
        record_item(db, run, cohort, item.ordinal, "needs_review", &detail)?;
    }
    Ok(true)
}

fn record_item(
    db: &Connection,
    run: &str,
    cohort: &str,
    ordinal: i64,
    result: &str,
    detail: &Value,
) -> Result<()> {
    let changed = db.execute("UPDATE book_miss_item SET result=?1,detail=?2
        WHERE run=?3 AND cohort=?4 AND ordinal=?5 AND result IN ('selected_again','selected_introduction')",
        params![result,serde_json::to_string(detail)?,run,cohort,ordinal])?;
    ensure!(changed == 1, "opening book item changed before acceptance");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn study_fixture(db: &mut Connection, now: i64, allowance: i64) -> Result<Vec<String>> {
        use crate::{catalog, chess};
        catalog::save_opening(
            db,
            &catalog::OpeningInput {
                name: "Italian Game".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bc4 *")?.main,
                start_at: 0,
            },
            None,
        )?;
        db.execute(
            "UPDATE new_opening_settings SET opening_limit=?1,ordering='standard'",
            [allowance],
        )?;
        let first = crate::learning::day_at(now - 4 * 86400)?;
        db.execute("INSERT INTO book_miss_preparations VALUES('forward-test')", [])?;
        db.execute(
            "INSERT INTO book_miss_run(singleton,run,phase,as_of,first_day,last_day,authoring,cutoff,future_after)
             VALUES(1,'forward-test','done',?1,?2,?2,?3,0,0)",
            (now - 4 * 86400, first, crate::opening_book::revision(db)?),
        )?;
        db.execute("UPDATE book_miss_settings SET enabled=1", [])?;
        while !crate::queue_store::seed_batch(db)? {}
        let cards = ["e2e4", "g1f3", "f1c4"].into_iter().map(|movement| {
            Ok(db.query_row("SELECT id FROM cards WHERE answers=json_array(?1)", [movement], |r| r.get(0))?)
        }).collect::<Result<_>>()?;
        Ok(cards)
    }

    fn imported_game(db: &Connection, now: i64, movement: &str) -> Result<games::Acceptance> {
        archive_pgn(db, now, &format!("1. e4 e5 2. Nf3 Nc6 3. {movement}"))
    }

    pub(super) fn archive_pgn(db: &Connection, now: i64, moves: &str) -> Result<games::Acceptance> {
        let date = crate::learning::day_at(now - 86400)?.replace('-', ".");
        let pgn = format!(
            "[White \"Learner\"]\n[Black \"Peer\"]\n[Date \"{date}\"]\n[Result \"1-0\"]\n\n{moves} 1-0\n",
        );
        let record = crate::providers::upload_record(std::io::Cursor::new(pgn), 0, "Learner")?
            .context("uploaded game")?.0.context("parsed game")?;
        games::accept_game(db, &record)
    }

    fn recover_forward(path: &std::path::Path) -> Result<()> {
        tokio::task::block_in_place(|| recover_forward_blocking(path))
    }

    fn recover_forward_blocking(path: &std::path::Path) -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let reader = db::Database::read_with_busy_timeout(path, Duration::ZERO)?;
        reader.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Read { table_name: "jobs" | "repertoire_feedback" | "mismatches", .. }
                => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let (stop, shutdown) = watch::channel(false);
        let (writer, thread) = Writer::start_joinable(db::Database::open(path)?, None, shutdown.clone())?;
        let result = (|| {
            let mut book = Cache::default();
            let turn = Turn { writer: &writer, deadline: Instant::now() + TURN_LIMIT, shutdown: &shutdown };
            for _ in 0..8 {
                if !recover(&reader, &mut book, &turn)? {
                    return Ok(());
                }
            }
            anyhow::bail!("fixture Book Miss recovery did not settle");
        })();
        stop.send(true)?;
        writer.close();
        thread.join().expect("Book Miss fixture writer")?;
        result
    }

    fn next_opening(db: &mut Connection, now: i64) -> Result<Value> {
        let next = crate::review::next_at(db, crate::study::Next { dataset: None, after: None }, now)?;
        Ok(serde_json::to_value(next.context("prepared Study exercise")?)?)
    }

    fn study_command(db: &mut Connection, now: i64, view: &Value, action: Value) -> Result<Value> {
        let command = serde_json::from_value(json!({
            "dataset": view["dataset"],
            "run": view["opening"]["run"],
            "revision": view["opening"]["revision"],
            "action": action,
        }))?;
        Ok(crate::review::opening_command_at(db, command, now)?["view"].clone())
    }

    fn play_parent(db: &mut Connection, now: i64, view: &Value, movement: &str, role: &str) -> Result<Value> {
        assert_eq!(view["opening"]["role"], role, "{view}");
        let action = if role == "replay" {
            json!({"kind":"replay"})
        } else {
            json!({"kind":"play","movement":movement})
        };
        let accepted = study_command(db, now, view, action)?;
        assert_eq!(accepted["opening"]["feedback"]["moves"][0], movement);
        study_command(db, now, &accepted, json!({"kind":"advance"}))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn linked_reentry_queues_the_witnessed_base_correction_once() -> Result<()> {
        check_linked_correction(false, None)?;
        check_linked_correction(true, None)?;
        check_linked_correction(false, Some("g1f3"))?;
        check_linked_correction(false, Some("f1g2"))
    }

    fn check_linked_correction(twice: bool, held: Option<&str>) -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("reentry.sqlite3");
        let mut db = db::Database::init(&path)?;
        let now = Utc::now().timestamp();
        study_fixture(&mut db, now, 0)?;
        let save = |pgn: &str, target: Option<&str>| {
            crate::catalog::save_opening(&db, &crate::catalog::OpeningInput {
                name: "Reti".into(), color: "white".into(), start_at: 0,
                route: crate::chess::parse_gap_pgn(pgn)?.main,
            }, target)
        };
        let base = save("1. Nf3 d5 2. g3", None)?;
        let shared = "1. Nf3 Nf6 2. d4 d5 3. g3 e6 4. Bg2";
        save(shared, Some(&base))?;
        db.execute("INSERT INTO opening_variant(id,base,color,name)
            VALUES('reti',?1,'white','Transpose')", [&base])?;
        crate::opening_variants::insert_line(&db, "reti", &crate::opening_variants::Line {
            route: crate::chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6 3. g3")?.main,
            start_at: 2, replaces: true,
        })?;
        let (shared, played) = if twice {
            let final_line = "1. Nf3 Nf6 2. d4 e6 3. h3 d5 4. g3 Be7 5. Bg2 O-O 6. O-O";
            save(final_line, Some(&base))?;
            crate::opening_variants::insert_line(&db, "reti", &crate::opening_variants::Line {
                route: crate::chess::parse_gap_pgn("1. Nf3 Nf6 2. d4 d5 3. g3 e6 4. h3 Be7 5. Bg2")?.main,
                start_at: 6, replaces: true,
            })?;
            (final_line, "1. Nf3 d5 2. d4 Nf6 3. g3 e6 4. h3 Be7 5. Bg2 O-O 6. h4")
        } else if held == Some("f1g2") {
            let extended = "1. Nf3 Nf6 2. d4 d5 3. g3 e6 4. Bg2 Be7 5. O-O";
            save(extended, Some(&base))?;
            (extended, "1. Nf3 d5 2. d4 Nf6 3. g3 e6 4. Bg2 Be7 5. h3")
        } else {
            (shared, "1. Nf3 d5 2. d4 Nf6 3. g3 e6 4. Bh3")
        };
        if let Some(movement) = held {
            // The active route still witnesses the played prefix. Only the
            // later, unheld target can own the automatic correction.
            assert_eq!(db.execute(
                "UPDATE opening_catalog_reply SET quarantined=1 WHERE card IN
                 (SELECT id FROM current_opening_cards WHERE repertoire_id=?1 AND answers=json_array(?2))",
                (&base, movement),
            )?, 1);
        }
        while !crate::queue_store::seed_batch(&mut db)? {}
        archive_pgn(&db, now, played)?;
        recover_forward(&path)?;
        archive_pgn(&db, now, played)?;
        recover_forward(&path)?;
        assert_eq!(db.query_row("SELECT count(*) FROM opening_miss_receipts", [], |r| r.get::<_, i64>(0))?, 1);
        let expected = crate::chess::parse_gap_pgn(shared)?.main;
        let prefix: String = db.query_row(
            "SELECT p.game_prefix FROM opening_priority p JOIN active_opening_routes o ON o.id=p.game_line
             JOIN cards c ON c.id=p.target WHERE c.answers=json_array(?1)", [expected.moves.last().unwrap()], |r| r.get(0))?;
        let saved: crate::opening_catalog::MissRoute = serde_json::from_str(&prefix)?;
        assert_eq!(saved.moves, expected.moves);
        if held.is_some() {
            // Scheduling and issuance independently validate required parents.
            return Ok(());
        }
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let view = next_opening(&mut db, now)?;
        assert_eq!(view["opening"]["guide"], "g1f3");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn linked_reply_invalidates_pending_game_miss_before_acceptance() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("variant.sqlite3");
        let mut db = db::Database::init(&path)?;
        let now = Utc::now().timestamp();
        study_fixture(&mut db, now, 0)?;
        assert!(matches!(imported_game(&db, now, "Bb5")?, games::Acceptance::Added(_)));
        let revision = authoring(&db)?;
        let archived = games::archive_page(&db, 0, games::archive_end(&db)?, 1)?.pop().unwrap();
        let item = Item::from_archive(
            &db, &run(&db)?.unwrap(), FUTURE, revision, &mut Cache::default(), archived, &|| false,
        )?;
        assert_eq!(item.result, "selected_introduction");
        item.persist(&db, "forward-test", FUTURE)?;
        db.execute("UPDATE book_miss_run SET future_after=?1", [item.ordinal])?;
        db.execute("INSERT INTO opening_variant(id,base,color,name)
            SELECT 'ruy',repertoire_id,'white','Spanish' FROM active_opening_routes LIMIT 1", [])?;
        let before_reply = authoring(&db)?;
        crate::opening_variants::insert_line(&db, "ruy", &crate::opening_variants::Line {
            route: crate::chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bb5")?.main,
            start_at: 4, replaces: true,
        })?;
        assert_ne!(authoring(&db)?, revision);
        assert_ne!(authoring(&db)?, before_reply);
        recover_forward(&path)?;
        assert_eq!(db.query_row("SELECT result FROM book_miss_item", [], |r| r.get::<_, String>(0))?, "needs_review");
        assert_eq!(db.query_row("SELECT count(*) FROM opening_miss_receipts", [], |r| r.get::<_, i64>(0))?, 0);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn game_correction_count_is_owned_by_the_goal_through_migration_and_receipt_replay() -> Result<()> {
        use crate::daily_store::{self, game_openings::correction_count::{self, Availability}};
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("correction-count.sqlite3");
        let mut db = db::Database::predecessor(&path, crate::db::TACTIC_DETECTOR_SCHEMA)?;
        let now = Utc::now().timestamp();
        let day = daily_store::day_at(now)?;
        let cards = study_fixture(&mut db, now, 0)?;
        imported_game(&db, now, "Bb5")?;
        recover_forward(&path)?;
        let receipts = db.query_row("SELECT receipt FROM opening_miss_receipts", [], |r| r.get::<_, String>(0))?;
        daily_store::prepare_test_day(&mut db, now)?;
        // Seed via current Study, then restore the exact predecessor schema before migration.
        db.execute_batch("ALTER TABLE study ADD COLUMN comparison INTEGER")?;
        let retained = next_opening(&mut db, now)?;
        db.execute_batch("ALTER TABLE study DROP COLUMN comparison")?;
        assert_eq!(retained["opening"]["guide"], "e2e4");
        drop(db);
        db::Database::migrate_games(&path)?;
        let mut db = db::Database::init(&path)?;
        assert_eq!(db.query_row("SELECT receipt FROM opening_miss_receipts", [], |r| r.get::<_, String>(0))?, receipts);

        let read = || -> Result<Availability> {
            let mut db = db::Database::read(&path)?;
            db.authorizer(Some(|event: AuthContext<'_>| {
                let allowed = match event.action {
                    AuthAction::Read { table_name, column_name, .. } => match table_name {
                        "daily_clock" => matches!(column_name, "authoring" | "singleton"),
                        "metadata" => column_name == "dataset",
                        "new_opening_settings" => column_name == "paused",
                        "opening_priority" => matches!(column_name, "id" | "state" | "target" | "game_line" | "game_generation"),
                        "opening_correction_route" => matches!(column_name, "goal" | "authoring" | "replies"),
                        "opening_game_lease" => matches!(column_name, "singleton" | "goal" | "generation" | "work"),
                        "queue_issued" => column_name == "work" ||
                            column_name.is_empty() && event.database_name.is_none(),
                        "prepared_queue" => matches!(column_name, "card_id" | "kind" | "active" | "due_at"),
                        "study_card_holds" => matches!(column_name, "card" | "until_day"),
                        _ => false,
                    },
                    AuthAction::Select | AuthAction::Transaction { .. } |
                    AuthAction::Function { function_name: "octet_length" } => true,
                    _ => false,
                };
                if allowed {
                    Authorization::Allow
                } else {
                    eprintln!("Unexpected opening correction count capability: {event:?}");
                    Authorization::Deny
                }
            }));
            let tx = db.transaction()?;
            Ok(crate::queue_store::opening_correction_count(&tx, now)?.availability)
        };

        assert_eq!(db.query_row("SELECT count(*) FROM opening_correction_route", [], |r| r.get::<_, usize>(0))?, 0);
        assert_eq!(read()?, Availability::Exact { count: 1 }, "the migrated lease supplies its own evidence");
        correction_count::prepare_test(&mut db)?;
        db.execute("UPDATE opening_catalog_reply SET quarantined=1 WHERE card=?1", [&cards[2]])?;
        assert_eq!(read()?, Availability::Exact { count: 1 }, "stale authoring evidence cannot hide issued work");
        correction_count::prepare_test(&mut db)?;
        assert_eq!(read()?, Availability::Exact { count: 1 }, "an invalid current route cannot hide issued work");
        study_command(&mut db, now, &retained, json!({"kind":"leave"}))?;
        assert_eq!(read()?, Availability::Exact { count: 0 }, "unissued work needs a valid current route");
        db.execute("UPDATE opening_catalog_reply SET quarantined=0 WHERE card=?1", [&cards[2]])?;
        assert_eq!(read()?, Availability::Updating);
        correction_count::prepare_test(&mut db)?;
        assert_eq!(read()?, Availability::Exact { count: 1 });
        db.execute(
            "WITH RECURSIVE shadow(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM shadow WHERE n<10000)
             INSERT INTO study_order_entry(generation,ordinal,card,kind,availability,schedule,opening_prepared)
             SELECT -999,n,?1,'opening',1,1,'{}' FROM shadow",
            [&cards[2]],
        )?;
        assert_eq!(read()?, Availability::Exact { count: 1 }, "unrelated order growth and poisoned payloads are invisible");
        db.execute("DELETE FROM study_order_entry WHERE generation=-999", [])?;
        db.execute("UPDATE new_opening_settings SET paused=1", [])?;
        assert_eq!(read()?, Availability::Exact { count: 0 });
        db.execute("UPDATE new_opening_settings SET paused=0", [])?;
        db.execute("INSERT INTO study_card_holds VALUES(?1,?2)", (&cards[0], "9999-12-31"))?;
        assert_eq!(read()?, Availability::Exact { count: 0 }, "a held required parent blocks the goal");
        db.execute("DELETE FROM study_card_holds WHERE card=?1", [&cards[0]])?;
        assert_eq!(read()?, Availability::Exact { count: 1 });

        db.execute("UPDATE opening_catalog_reply SET quarantined=1 WHERE card=?1", [&cards[2]])?;
        assert_eq!(read()?, Availability::Updating);
        correction_count::prepare_test(&mut db)?;
        assert_eq!(read()?, Availability::Exact { count: 0 });
        db.execute("UPDATE opening_catalog_reply SET quarantined=0 WHERE card=?1", [&cards[2]])?;
        assert_eq!(read()?, Availability::Updating);
        correction_count::prepare_test(&mut db)?;
        assert_eq!(read()?, Availability::Exact { count: 1 });

        daily_store::prepare_test_day(&mut db, now)?;
        let first = next_opening(&mut db, now)?;
        assert_eq!(first["opening"]["guide"], "e2e4");
        study_command(&mut db, now, &first, json!({"kind":"leave"}))?;
        assert_eq!(read()?, Availability::Exact { count: 1 }, "yielded work still counts");
        daily_store::prepare_test_day(&mut db, now)?;
        let mut view = next_opening(&mut db, now)?;
        for (index, movement) in ["e2e4", "g1f3", "f1c4"].into_iter().enumerate() {
            assert_eq!(view["opening"]["guide"], movement);
            assert_eq!(read()?, Availability::Exact { count: 1 });
            let action = json!({"kind":"play","movement":movement});
            let accepted = study_command(&mut db, now, &view, action.clone())?;
            let expected = Availability::Exact { count: usize::from(index < 2) };
            assert_eq!(read()?, expected);
            let writes = db.total_changes();
            assert_eq!(study_command(&mut db, now, &view, action)?, accepted);
            assert_eq!(db.total_changes(), writes);
            assert_eq!(read()?, expected);
            if index < 2 {
                view = study_command(&mut db, now, &accepted, json!({"kind":"advance"}))?;
            } else {
                study_command(&mut db, now, &accepted, json!({"kind":"leave"}))?;
            }
        }
        daily_store::prepare_test_day(&mut db, now)?;
        assert_eq!(daily_store::counts(&db, now)?.unwrap()["new"], 0);
        assert_eq!(db.query_row(
            "SELECT opening_charged FROM daily_day WHERE day=?1", [&day], |r| r.get::<_, i64>(0),
        )?, 0);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn imported_game_teaches_all_unseen_parents_outside_the_regular_allowance() -> Result<()> {
        for (allowance, spent) in [(0, 0), (20, 20), (20, 0)] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("quota.sqlite3");
            let mut db = db::Database::init(&path)?;
            let now = Utc::now().timestamp();
            let cards = study_fixture(&mut db, now, allowance)?;
            let day = crate::daily_store::day_at(now)?;
            crate::daily_store::prepare_test_day(&mut db, now)?;
            db.execute("UPDATE daily_day SET opening_charged=?1 WHERE day=?2", (spent, &day))?;
            assert!(matches!(imported_game(&db, now, "Bb5")?, games::Acceptance::Added(_)));
            recover_forward(&path)?;
            imported_game(&db, now, "Bb5")?;
            recover_forward(&path)?;
            assert_eq!(db.query_row("SELECT count(*) FROM opening_miss_receipts", [], |r| r.get::<_, i64>(0))?, 1);
            crate::daily_store::prepare_test_day(&mut db, now)?;
            let counts = crate::daily_store::counts(&db, now)?.context("published counts")?;
            assert_eq!(counts["new"], if allowance == spent { 0 } else { 3 }, "{counts}");
            assert_eq!(counts["order_has_work"], true);
            let mut view = next_opening(&mut db, now)?;
            let run = view["opening"]["run"].clone();
            for (index, movement) in ["e2e4", "g1f3", "f1c4"].into_iter().enumerate() {
                assert_eq!(view["opening"]["run"], run);
                assert_eq!(view["opening"]["role"], "teach");
                assert_eq!(view["opening"]["guide"], movement);
                let accepted = study_command(&mut db, now, &view, json!({"kind":"play","movement":movement}))?;
                assert_eq!(accepted["opening"]["phase"], if index == 2 { "complete" } else { "accepted" });
                assert_eq!(db.query_row("SELECT count(*) FROM learning", [], |r| r.get::<_, usize>(0))?, index + 1);
                assert_eq!(
                    db.query_row("SELECT opening_charged FROM daily_day WHERE day=?1", [&day], |r| r.get::<_, i64>(0))?,
                    spent,
                );
                if index < 2 {
                    view = study_command(&mut db, now, &accepted, json!({"kind":"advance"}))?;
                } else {
                    study_command(&mut db, now, &accepted, json!({"kind":"leave"}))?;
                }
            }
            assert_eq!(
                db.query_row("SELECT state FROM opening_priority WHERE target=?1", [&cards[2]], |r| r.get::<_, String>(0))?,
                "fulfilled",
            );
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn game_introduction_preserves_the_count_of_a_charged_pending_opening() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("overlapping-opening.sqlite3");
        let mut db = db::Database::init(&path)?;
        let now = Utc::now().timestamp();
        let cards = study_fixture(&mut db, now, 1)?;
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let ordinary = next_opening(&mut db, now)?;
        assert_eq!(ordinary["opening"]["guide"], "e2e4");
        study_command(&mut db, now, &ordinary, json!({"kind":"leave"}))?;

        let committed = |db: &Connection| db.query_row(
            "SELECT available_after,accepted_at FROM queue_pending WHERE card_id=?1",
            [&cards[0]], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        );
        let pending = committed(&db)?;
        let new = |db: &mut Connection| -> Result<Value> {
            Ok(crate::review::counts(db)?.context("Study counts")?["new"].clone())
        };
        assert_eq!(new(&mut db)?, 1);
        imported_game(&db, now, "Bb5")?;
        recover_forward(&path)?;
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let game = next_opening(&mut db, now)?;
        assert_eq!(game["opening"]["guide"], "e2e4");
        assert!(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM opening_game_lease g JOIN queue_issued q USING(work)
             WHERE g.introduction=1 AND q.card_id=?1)", [&cards[0]], |row| row.get::<_, bool>(0),
        )?);
        assert_eq!(committed(&db)?, pending);
        assert_eq!(new(&mut db)?, 1);
        study_command(&mut db, now, &game, json!({"kind":"leave"}))?;
        assert_eq!(committed(&db)?, pending);
        assert_eq!(new(&mut db)?, 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn game_review_uses_normal_recall_and_keeps_a_newer_miss_across_restart() -> Result<()> {
        use crate::daily_store::game_openings::correction_count::{self, Availability};
        use crate::learning::{self, Rating};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("again.sqlite3");
        let mut db = db::Database::init(&path)?;
        let now = Utc::now().timestamp();
        let cards = study_fixture(&mut db, now, 20)?;
        crate::catalog::save_opening(
            &db,
            &crate::catalog::OpeningInput {
                name: "Queen's pawn".into(),
                color: "white".into(),
                route: crate::chess::parse_gap_pgn("1. d4 *")?.main,
                start_at: 0,
            },
            None,
        )?;
        for card in &cards {
            crate::review::record_rating(&db, card, 1, None, Rating::Good, now - 60)?;
        }
        db.execute("UPDATE learning SET due_at=?1", [now + 864000])?;
        let before = serde_json::to_value(crate::opening_learning_store::memory(&db, &cards[0])?)?;
        crate::daily_store::prepare_test_day(&mut db, now)?;
        assert_eq!(crate::daily_store::counts(&db, now)?.unwrap()["new"], 1);
        imported_game(&db, now, "Bb5")?;
        recover_forward(&path)?;
        // The already introduced lead-in is context. Its stored board is
        // irrelevant because the issued line reconstructs it from the route.
        db.execute("UPDATE cards SET fen='unreadable context FEN' WHERE id=?1", [&cards[0]])?;
        correction_count::prepare_test(&mut db)?;
        assert_eq!(correction_count::read(&db, now)?.availability, Availability::Exact { count: 1 });
        let after_game = serde_json::to_value(crate::opening_learning_store::memory(&db, &cards[2])?)?;
        assert!(after_game["due_at"].as_i64().unwrap() < now + 864000);
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let mut view = next_opening(&mut db, now)?;
        imported_game(&db, now, "d4")?;
        recover_forward(&path)?;
        assert_eq!(next_opening(&mut db, now)?["opening"]["run"], view["opening"]["run"]);
        view = play_parent(&mut db, now, &view, "e2e4", "recall")?;
        view = play_parent(&mut db, now, &view, "g1f3", "recall")?;
        assert_eq!(view["opening"]["role"], "scheduled");
        let accepted = study_command(&mut db, now, &view, json!({"kind":"play","movement":"f1c4"}))?;
        assert_eq!(accepted["opening"]["feedback"]["rating"], "Good");
        assert_eq!(correction_count::read(&db, now)?.availability, Availability::Exact { count: 1 });
        assert_eq!(
            db.query_row("SELECT state,game_generation FROM opening_priority WHERE target=?1", [&cards[2]],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?,
            ("preparing".into(), 2),
        );
        assert_eq!(serde_json::to_value(crate::opening_learning_store::memory(&db, &cards[0])?)?, before);
        study_command(&mut db, now, &accepted, json!({"kind":"leave"}))?;
        drop(db);
        let mut db = db::Database::open(&path)?;
        let tomorrow = now + 86400;
        assert_ne!(learning::day_at(now)?, learning::day_at(tomorrow)?);
        crate::daily_store::prepare_test_day(&mut db, tomorrow)?;
        let next = next_opening(&mut db, tomorrow)?;
        assert_eq!(next["opening"]["role"], "recall");
        assert_eq!(db.query_row("SELECT card_id FROM queue_issued", [], |r| r.get::<_, String>(0))?, cards[2]);
        assert_eq!(db.query_row("SELECT count(*) FROM opening_miss_receipts", [], |r| r.get::<_, i64>(0))?, 2);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn focused_game_review_keeps_existing_retry_and_scopes_a_new_one() -> Result<()> {
        use crate::{daily_store::{self, focus}, learning::Rating, queue_store};
        for prior in [false, true] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("focus.sqlite3");
            let mut db = db::Database::init(&path)?;
            let now = Utc::now().timestamp();
            let cards = study_fixture(&mut db, now, 0)?;
            for card in &cards {
                crate::review::record_rating(&db, card, 1, None, Rating::Good, now - 60)?;
            }
            db.execute("UPDATE learning SET due_at=?1", [now + 864000])?;
            if prior {
                queue_store::admit_repeat(&db, &cards[2], 42, now)?;
            }
            let pending = |db: &Connection| -> Result<Option<(i64, i64, Option<String>)>> {
                Ok(db.query_row(
                    "SELECT available_after,obligation,opening_focus FROM queue_pending WHERE card_id=?1",
                    [&cards[2]], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                ).optional()?)
            };
            let old_retry = pending(&db)?;
            let request = "f1000000000000000000000000000006".to_owned();
            let (line, repertoire): (String, String) = db.query_row("SELECT id,repertoire_id FROM active_opening_routes", [],
                |r| Ok((r.get(0)?, r.get(1)?)))?;
            let dataset = db::dataset(&db)?;
            focus::apply(&mut db, focus::Command::Start {
                dataset, request: request.clone(), day: daily_store::day_at(now)?, expected: 0,
                scope: focus::Scope { repertoire, line: Some(line.clone()), color: "white".into() },
            }, now)?;
            imported_game(&db, now, "Bb5")?;
            recover_forward(&path)?;
            daily_store::prepare_test_day(&mut db, now)?;
            let mut view = next_opening(&mut db, now)?;
            assert_eq!(pending(&db)?, old_retry, "issuance must preserve the ordinary repeat");
            view = play_parent(&mut db, now, &view, "e2e4", "recall")?;
            view = play_parent(&mut db, now, &view, "g1f3", "recall")?;
            let again = study_command(&mut db, now, &view, json!({"kind":"play","movement":"f1b5"}))?;
            assert_eq!(again["opening"]["feedback"]["rating"], "Again");
            assert_eq!(pending(&db)?, old_retry, "the route miss preserves an independent repeat");
            assert_eq!(
                db.query_row("SELECT line,card FROM opening_route_miss", [],
                    |row| Ok((row.get::<_,String>(0)?, row.get::<_,String>(1)?)))?,
                (line, cards[2].clone()),
            );
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn leaving_game_work_yields_to_another_actual_selection() -> Result<()> {
        use crate::{catalog, chess, daily_store, review, study, study_store};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("yield.sqlite3");
        let mut db = db::Database::init(&path)?;
        let now = Utc::now().timestamp();
        study_fixture(&mut db, now, 0)?;
        let route = chess::parse_gap_pgn("1. d4 *")?.main;
        let tactic = catalog::apply_tactic(&db, &catalog::prepare_tactic(catalog::TacticInput {
            name: "Other Study work", route: &route, answers: &route.moves, source: None,
        })?)?;
        imported_game(&db, now, "Bb5")?;
        recover_forward(&path)?;
        daily_store::prepare_test_day(&mut db, now)?;
        let first = next_opening(&mut db, now)?;
        assert_eq!(first["opening"]["guide"], "e2e4");
        study_command(&mut db, now, &first, json!({"kind":"leave"}))?;
        daily_store::prepare_test_day(&mut db, now)?;
        let next = review::next_at(&mut db, study::Next { after: None, dataset: None }, now)?.unwrap();
        assert_eq!(study_store::test_attempt_card(&db, next.attempt)?, tactic);
        let dataset = db::dataset(&db)?;
        review::answer(&mut db, study::AnswerIntentV1 {
            dataset: dataset.clone(), attempt: next.attempt, action: study::AnswerAction::Play("d2d4".into()),
        })?;
        daily_store::game_openings::prepare_test(&mut db, now)?;
        let resumed = review::next_at(&mut db, study::Next { after: Some(next.attempt), dataset: Some(dataset) }, now)?;
        assert_eq!(serde_json::to_value(resumed)?["opening"]["guide"], "e2e4");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn game_introduction_refreshes_order_when_a_retry_enters_the_window() -> Result<()> {
        use crate::{catalog, chess, daily_store::{self, order}, review, study, study_store};
        for retry_offset in [1, 4] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("game-retry-spacing.sqlite3");
            let mut db = db::Database::init(&path)?;
            let now = Utc::now().timestamp();
            let day = daily_store::day_at(now)?;
            let cards = study_fixture(&mut db, now, 0)?;
            db.execute("UPDATE new_opening_settings SET tactic_limit=2", [])?;
            for pgn in ["1. d4 *", "1. c4 *"] {
                let route = chess::parse_gap_pgn(pgn)?.main;
                catalog::apply_tactic(&db, &catalog::prepare_tactic(catalog::TacticInput {
                    name: pgn, route: &route, answers: &route.moves, source: None,
                })?)?;
            }
            let next = || study::Next { after: None, dataset: None };
            daily_store::prepare_test_day(&mut db, now)?;
            let first = review::next_at(&mut db, next(), now)?.context("first tactic")?;
            let retry = study_store::test_attempt_card(&db, first.attempt)?;
            let answer = review::answer(&mut db, study::AnswerIntentV1 {
                dataset: first.dataset.clone(), attempt: first.attempt, action: study::AnswerAction::Reveal,
            })?;
            assert_eq!(serde_json::to_value(&answer)?["rating"], "Again");
            let correction = answer.correction.context("required correction")?;
            crate::review::correct_tactic(&mut db, crate::tactic_correction::Command {
                dataset: first.dataset.clone(), activity: first.attempt, step: correction.step,
                played: correction.guide.context("correction move")?,
            }, "answer", true)?;
            let selected = |db: &Connection| -> Result<i64> {
                Ok(db.query_row("SELECT selected FROM queue_state", [], |row| row.get(0))?)
            };
            let before_game = selected(&db)?;
            // Put the accepted retry just inside or outside the retained window.
            assert_eq!(db.execute(
                "UPDATE queue_pending SET available_after=?2 WHERE card_id=?1 AND obligation=?3",
                (&retry, before_game + retry_offset, first.attempt),
            )?, 1);
            daily_store::prepare_test_day(&mut db, now)?;
            let ordinary = order::head(&db, &day)?.context("prepared fresh tactic")?;
            assert_ne!(ordinary.card, retry);

            imported_game(&db, now, "Bb5")?;
            recover_forward(&path)?;
            assert_eq!(db.query_row("SELECT count(*) FROM opening_miss_receipts", [], |row| row.get::<_, i64>(0))?, 1);
            let before_offer = order::head(&db, &day)?.context("ordinary offer after Book acceptance")?;
            assert_eq!((before_offer.generation, &before_offer.card), (ordinary.generation, &ordinary.card));
            daily_store::game_openings::prepare_test(&mut db, now)?;
            let game_offer = order::head(&db, &day)?.context("published Game offer")?;
            assert_eq!((game_offer.generation, game_offer.ordinal), (ordinary.generation, order::GAME_ORDINAL));

            let game = review::next_at(&mut db, study::Next {
                after: Some(first.attempt), dataset: Some(first.dataset),
            }, now)?.context("Game introduction")?;
            let game = serde_json::to_value(game)?;
            assert_eq!(game["opening"]["guide"], "e2e4");
            assert_eq!(db.query_row(
                "SELECT card_id FROM queue_issued JOIN opening_game_lease USING(work)",
                [], |row| row.get::<_, String>(0),
            )?, cards[0]);
            assert_eq!(selected(&db)?, before_game + 1);
            study_command(&mut db, now, &game, json!({"kind":"leave"}))?;
            assert_eq!(selected(&db)?, before_game + 1);

            let next_study = review::next_at(&mut db, next(), now);
            let preparing = matches!(&next_study, Err(error) if error.is::<crate::queue::Preparing>());
            let next_study = if preparing && retry_offset == 1 {
                order::prepare_test(&mut db, now)?;
                review::next_at(&mut db, next(), now)?
            } else {
                next_study?
            }.context("ordinary work after leaving Game Study")?;
            let issued = study_store::test_attempt_card(&db, next_study.attempt)?;
            if retry_offset == 1 {
                assert_eq!(issued, retry, "the now-eligible retry must precede the fresh tactic");
                assert!(preparing, "the stale order must await Queue preparation");
                assert_eq!(db.query_row("SELECT obligation FROM queue_issued", [], |row| row.get::<_, i64>(0))?, first.attempt);
            } else {
                assert_eq!(issued, ordinary.card);
                assert_eq!(db.query_row("SELECT head FROM study_order_state", [], |row| row.get::<_, i64>(0))?, ordinary.generation);
            }
        }
        Ok(())
    }

    fn start_grouped_opening(db: &mut Connection, now: i64, cards: &[String]) -> Result<Value> {
        use crate::{daily_store, learning::Rating};
        for card in &cards[..2] {
            crate::review::record_rating(db, card, 1, None, Rating::Good, now - 86400)?;
        }
        db.execute("UPDATE learning SET due_at=?2 WHERE card_id=?1", (&cards[0], now - 60))?;
        db.execute("UPDATE learning SET due_at=?2 WHERE card_id=?1", (&cards[1], now + 86400))?;
        daily_store::prepare_test_day(db, now)?;
        db.execute("UPDATE daily_day SET mix_balance=-1000000", [])?;
        db.execute("UPDATE study_order_state SET basis=NULL", [])?;
        daily_store::order::prepare_test(db, now)?;
        let parent = next_opening(db, now)?;
        assert_eq!(parent["opening"]["role"], "scheduled");
        assert_eq!(
            db.query_row("SELECT json_extract(plan,'$.members[1].card') FROM queue_opening_pass", [], |r| r.get::<_, String>(0))?,
            cards[2],
        );
        Ok(parent)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn published_game_priority_can_replace_an_unissued_ordinary_group_member() -> Result<()> {
        use crate::daily_store;
        for publish_before_advance in [false, true] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("group.sqlite3");
            let mut db = db::Database::init(&path)?;
            let now = Utc::now().timestamp();
            let cards = study_fixture(&mut db, now, 20)?;
            let parent = start_grouped_opening(&mut db, now, &cards)?;
            // A retained pass from before ordered continuations has no marker.
            db.execute("UPDATE queue_opening_pass SET plan=json_remove(plan,'$.ordered')", [])?;
            let accepted = study_command(&mut db, now, &parent, json!({"kind":"play","movement":"e2e4"}))?;
            imported_game(&db, now, "Bb5")?;
            recover_forward(&path)?;
            if publish_before_advance {
                daily_store::prepare_test_day(&mut db, now)?;
            }
            let context = study_command(&mut db, now, &accepted, json!({"kind":"advance"}))?;
            let displaced = play_parent(&mut db, now, &context, "g1f3", "recall")?;
            if !publish_before_advance {
                assert_eq!(displaced["opening"]["role"], "teach");
                assert_eq!(displaced["opening"]["guide"], "f1c4");
                assert_eq!(db.query_row("SELECT count(*) FROM opening_game_lease", [], |r| r.get::<_, i64>(0))?, 0);
                continue;
            }
            assert_eq!(displaced["opening"]["phase"], "changed");
            study_command(&mut db, now, &displaced, json!({"kind":"leave"}))?;
            daily_store::prepare_test_day(&mut db, now)?;
            let next = next_opening(&mut db, now)?;
            assert_eq!(next["opening"]["role"], "replay");
            assert_eq!(db.query_row("SELECT card_id FROM queue_issued", [], |r| r.get::<_, String>(0))?, cards[2]);
            assert_eq!(db.query_row("SELECT count(*) FROM opening_game_lease", [], |r| r.get::<_, i64>(0))?, 1);
            assert_eq!(db.query_row("SELECT opening_charged FROM daily_day", [], |r| r.get::<_, i64>(0))?, 0);
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stale_game_offer_for_same_card_keeps_ordinary_opening_continuation() -> Result<()> {
        ordinary_continuation_after_stale_game_offer(true)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stale_game_offer_for_different_card_keeps_ordinary_opening_continuation() -> Result<()> {
        ordinary_continuation_after_stale_game_offer(false)
    }

    fn ordinary_continuation_after_stale_game_offer(same_card: bool) -> Result<()> {
        use crate::{catalog, chess, daily_store, learning::Rating};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("stale-game-offer.sqlite3");
        let mut db = db::Database::init(&path)?;
        let now = Utc::now().timestamp();
        let cards = study_fixture(&mut db, now, 20)?;
        let (game_card, first_game, later_game) = if same_card {
            (cards[2].clone(), "1. e4 e5 2. Nf3 Nc6 3. Bb5", "1. e4 e5 2. Nf3 Nc6 3. d4")
        } else {
            catalog::save_opening(&db, &catalog::OpeningInput {
                name: "Queen's Gambit".into(), color: "white".into(),
                route: chess::parse_gap_pgn("1. d4 d5 2. c4 *")?.main, start_at: 0,
            }, None)?;
            let parent: String = db.query_row("SELECT id FROM cards WHERE answers=json_array('d2d4')", [], |r| r.get(0))?;
            crate::review::record_rating(&db, &parent, 1, None, Rating::Good, now - 86400)?;
            db.execute("UPDATE learning SET due_at=?2 WHERE card_id=?1", (&parent, now + 86400))?;
            let target = db.query_row("SELECT id FROM cards WHERE answers=json_array('c2c4')", [], |r| r.get(0))?;
            (target, "1. d4 d5 2. Nf3", "1. d4 d5 2. Nc3")
        };
        let parent = start_grouped_opening(&mut db, now, &cards)?;
        let parent_attempt = parent["attempt"].as_i64().context("scheduled opening attempt")?;
        let good = study_command(&mut db, now, &parent, json!({"kind":"play","movement":"e2e4"}))?;
        assert_eq!(good["opening"]["feedback"]["rating"], "Good");
        let accepted_rating = |db: &Connection| db.query_row(
            "SELECT result FROM attempts WHERE id=?1", [parent_attempt], |r| r.get::<_, String>(0),
        );
        let receipt = accepted_rating(&db)?;

        archive_pgn(&db, now, first_game)?;
        recover_forward(&path)?;
        daily_store::prepare_test_day(&mut db, now)?;
        let context = study_command(&mut db, now, &good, json!({"kind":"advance"}))?;
        assert_eq!(context["opening"]["role"], "recall");
        let recalled = study_command(&mut db, now, &context, json!({"kind":"play","movement":"g1f3"}))?;
        archive_pgn(&db, now, later_game)?;
        recover_forward(&path)?;
        let goal = |db: &Connection| db.query_row(
            "SELECT state,game_generation FROM opening_priority WHERE target=?1", [&game_card],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        );
        assert_eq!(goal(&db)?, ("preparing".into(), 2));
        let published: (String, i64, String) = db.query_row(
            "SELECT g.card,json_extract(g.opening_pass,'$.members[0].game.generation'),o.card
             FROM study_order_state s
             JOIN study_order_entry g ON (g.generation,g.ordinal)=(s.head,-1)
             JOIN study_order_entry o ON (o.generation,o.ordinal)=(s.head,s.cursor)
             WHERE s.basis=s.revision",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(published, (game_card.clone(), 1, cards[2].clone()));

        let continued = study_command(&mut db, now, &recalled, json!({"kind":"advance"}))?;
        assert_eq!(continued["opening"]["role"], "teach", "{continued}");
        assert_eq!(continued["opening"]["guide"], "f1c4");
        assert_eq!(continued["opening"]["run"], parent["opening"]["run"]);
        let work: (i64, String) = db.query_row("SELECT work,card_id FROM queue_issued", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        assert_eq!(work.1, cards[2]);
        let next = next_opening(&mut db, now)?;
        assert_eq!(next["attempt"], continued["attempt"]);
        let before_replay = db.total_changes();
        assert_eq!(study_command(&mut db, now, &recalled, json!({"kind":"advance"}))?, continued);
        assert_eq!(db.total_changes(), before_replay);
        assert_eq!(db.query_row("SELECT work FROM queue_issued", [], |r| r.get::<_, i64>(0))?, work.0);
        assert_eq!(db.query_row("SELECT count(*) FROM opening_game_lease", [], |r| r.get::<_, i64>(0))?, 0);
        assert_eq!(db.query_row("SELECT count(*) FROM study_order_entry WHERE ordinal=-1", [], |r| r.get::<_, i64>(0))?, 0);
        assert_eq!(db.query_row("SELECT opening_charged FROM daily_day", [], |r| r.get::<_, i64>(0))?, 1);
        assert_eq!(db.query_row("SELECT count(*) FROM opening_miss_receipts", [], |r| r.get::<_, i64>(0))?, 2);
        assert_eq!(goal(&db)?, ("preparing".into(), 2));
        assert_eq!(accepted_rating(&db)?, receipt);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn malformed_game_route_leaves_a_later_goal_issuable() -> Result<()> {
        use crate::{catalog, chess, daily_store};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("malformed.sqlite3");
        let mut db = db::Database::init(&path)?;
        let now = Utc::now().timestamp();
        study_fixture(&mut db, now, 0)?;
        catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Queen's gambit".into(), color: "white".into(),
            route: chess::parse_gap_pgn("1. d4 d5 2. c4 *")?.main, start_at: 0,
        }, None)?;
        imported_game(&db, now, "Bb5")?;
        recover_forward(&path)?;
        archive_pgn(&db, now, "1. d4 d5 2. Nf3")?;
        recover_forward(&path)?;
        daily_store::prepare_test_day(&mut db, now)?;
        db.execute(
            "UPDATE openings SET canonical_route='{}' WHERE id=(
             SELECT game_line FROM opening_priority ORDER BY id LIMIT 1)",
            [],
        )?;
        db.execute("UPDATE study_order_state SET basis=NULL", [])?;
        daily_store::order::prepare_test(&mut db, now)?;
        daily_store::game_openings::prepare_test(&mut db, now)?;
        let next = next_opening(&mut db, now)?;
        assert_eq!(next["opening"]["guide"], "d2d4");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn paginated_game_priority_leaves_regular_opening_available() -> Result<()> {
        use crate::{catalog, chess, daily_store, opening_catalog};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("priority-pages.sqlite3");
        let mut db = db::Database::init(&path)?;
        let now = Utc::now().timestamp();
        let cards = study_fixture(&mut db, now, 20)?;
        let root = chess::position_id(&chess::position("")?);
        let epoch = opening_catalog::reply_epoch(&db, &cards[0])?.context("opening reply epoch")?;
        for index in 0..12 {
            daily_store::game_openings::accept(&db, &cards[0], epoch, &opening_catalog::MissRoute {
                line: format!("retired-fixture-{index}"), root: root.clone(), moves: vec!["e2e4".into()],
            })?;
        }
        catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Independent regular introduction".into(), color: "white".into(),
            route: chess::parse_gap_pgn("1. d4 *")?.main, start_at: 0,
        }, None)?;
        imported_game(&db, now, "Bb5")?;
        recover_forward(&path)?;
        daily_store::prepare_test_day(&mut db, now)?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|event: rusqlite::hooks::AuthContext<'_>| {
            use rusqlite::hooks::{AuthAction, Authorization};
            match event.action {
                AuthAction::Read { table_name: "opening_game_goals" | "study_order_game_scan", .. } => Authorization::Deny,
                _ => Authorization::Allow,
            }
        }));
        db.execute("UPDATE study_order_state SET basis=NULL", [])?;
        daily_store::order::prepare_test(&mut db, now)?;
        let next = next_opening(&mut db, now)?;
        assert_eq!(next["opening"]["guide"], "d2d4");
        assert_eq!(db.query_row("SELECT opening_charged FROM daily_day", [], |r| r.get::<_, i64>(0))?, 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ready_game_timeout_allows_later_goal_and_revisits_deferred_goal() -> Result<()> {
        use crate::{catalog, chess, daily_store};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("ready-timeout.sqlite3");
        let mut db = db::Database::init(&path)?;
        let now = Utc::now().timestamp();
        study_fixture(&mut db, now, 0)?;
        catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Later Game route".into(),
            color: "white".into(),
            route: chess::parse_gap_pgn("1. d4 d5 2. c4 *")?.main,
            start_at: 0,
        }, None)?;
        imported_game(&db, now, "Bb5")?;
        recover_forward(&path)?;
        let early = db.query_row("SELECT id FROM opening_priority", [], |r| r.get(0))?;
        archive_pgn(&db, now, "1. d4 d5 2. Nf3")?;
        recover_forward(&path)?;
        daily_store::prepare_required_test_day(&mut db, now)?;

        let previous = daily_store::game_openings::EXPIRE_GOAL.with(|goal| goal.replace(early));
        let later: Result<Value> = (|| {
            for _ in 0..3 {
                daily_store::game_openings::prepare_test(&mut db, now)?;
            }
            next_opening(&mut db, now)
        })();
        daily_store::game_openings::EXPIRE_GOAL.with(|goal| goal.set(previous));
        let later = later.context("a repeatedly expiring earlier goal cannot starve the later Game offer")?;
        assert_eq!(later["opening"]["guide"], "d2d4");
        study_command(&mut db, now, &later, json!({"kind":"leave"}))?;

        daily_store::prepare_test_day(&mut db, now)?;
        let retried = next_opening(&mut db, now)?;
        assert_eq!(retried["opening"]["guide"], "e2e4", "the earlier goal remains eligible after its deadline clears");
        assert_eq!(db.query_row("SELECT opening_charged FROM daily_day", [], |r| r.get::<_, i64>(0))?, 0);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn yielded_game_timeout_keeps_a_ready_game_offer() -> Result<()> {
        use crate::{catalog, chess, daily_store};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("yield-timeout.sqlite3");
        let mut db = db::Database::init(&path)?;
        let now = Utc::now().timestamp();
        study_fixture(&mut db, now, 0)?;
        catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Independent Game route".into(), color: "white".into(),
            route: chess::parse_gap_pgn("1. d4 d5 2. c4 *")?.main, start_at: 0,
        }, None)?;
        imported_game(&db, now, "Bb5")?;
        recover_forward(&path)?;
        daily_store::prepare_test_day(&mut db, now)?;
        let view = next_opening(&mut db, now)?;
        assert_eq!(view["opening"]["guide"], "e2e4");
        study_command(&mut db, now, &view, json!({"kind":"leave"}))?;
        let waiting = db.query_row("SELECT id FROM opening_priority WHERE game_after>0", [], |r| r.get(0))?;
        archive_pgn(&db, now, "1. d4 d5 2. Nf3")?;
        recover_forward(&path)?;

        let previous = daily_store::game_openings::EXPIRE_GOAL.with(|goal| goal.replace(waiting));
        let next = (|| {
            daily_store::prepare_test_day(&mut db, now)?;
            next_opening(&mut db, now)
        })();
        daily_store::game_openings::EXPIRE_GOAL.with(|goal| goal.set(previous));
        let next = next?;
        assert_eq!(next["opening"]["guide"], "d2d4");
        assert_eq!(db.query_row("SELECT opening_charged FROM daily_day", [], |r| r.get::<_, i64>(0))?, 0);
        Ok(())
    }

    #[test]
    fn ordinary_teach_keeps_bounded_work_with_historical_priority_receipts() -> Result<()> {
        use std::sync::{Arc, atomic::{AtomicU64, Ordering}};
        let mut work = Vec::new();
        for rows in [0, 12_000] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("priority-history.sqlite3");
            let mut db = db::Database::init(&path)?;
            let now = Utc::now().timestamp();
            let cards = study_fixture(&mut db, now, 20)?;
            let epoch = crate::opening_catalog::reply_epoch(&db, &cards[0])?.context("reply epoch")?;
            if rows > 0 {
                db.execute(
                    "WITH RECURSIVE history(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM history WHERE id<?1)
                     INSERT INTO opening_priority(target,reply_epoch,state) SELECT ?2,?3,'fulfilled' FROM history",
                    (rows, &cards[0], epoch),
                )?;
            }
            crate::opening_priority::join(&db, &cards[0], epoch)?;
            crate::daily_store::prepare_test_day(&mut db, now)?;
            let view = next_opening(&mut db, now)?;
            assert_eq!(view["opening"]["guide"], "e2e4");
            let steps = Arc::new(AtomicU64::new(0));
            let meter = steps.clone();
            db.progress_handler(100, Some(move || {
                meter.fetch_add(100, Ordering::Relaxed);
                false
            }));
            let accepted = study_command(&mut db, now, &view, json!({"kind":"play","movement":"e2e4"}))?;
            db.progress_handler(0, None::<fn() -> bool>);
            assert_eq!(accepted["opening"]["phase"], "accepted");
            assert_eq!(accepted["opening"]["feedback"]["rating"], "Good");
            assert_eq!(accepted["opening"]["run"], view["opening"]["run"]);
            assert_eq!(db.query_row("SELECT opening_charged FROM daily_day", [], |r| r.get::<_, i64>(0))?, 1);
            assert_eq!(db.query_row("SELECT count(*) FROM attempts WHERE result IS NOT NULL", [], |r| r.get::<_, i64>(0))?, 1);
            assert_eq!(db.query_row("SELECT json_array_length(plan,'$.members') FROM queue_opening_pass",
                [], |r| r.get::<_, i64>(0))?, 3);
            assert_eq!(db.query_row("SELECT count(*) FROM opening_priority_introduction", [], |r| r.get::<_, i64>(0))?, 1);
            work.push(steps.load(Ordering::Relaxed));
        }
        assert!(work[1] <= work[0] + 200, "unrelated priority history increased Teach VM work: {work:?}");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ordinary_active_lease_wakes_waiting_game_priority_on_release() -> Result<()> {
        use crate::{daily_store, learning::Rating, review};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("active-ordinary.sqlite3");
        let mut db = db::Database::init(&path)?;
        let now = Utc::now().timestamp();
        let cards = study_fixture(&mut db, now, 0)?;
        review::record_rating(&db, &cards[0], 1, None, Rating::Good, now - 86400)?;
        db.execute("UPDATE learning SET due_at=?2 WHERE card_id=?1", (&cards[0], now - 120))?;
        daily_store::prepare_test_day(&mut db, now)?;
        let current = next_opening(&mut db, now)?;
        let work: i64 = db.query_row("SELECT work FROM queue_issued", [], |r| r.get(0))?;
        assert_eq!(current["opening"]["role"], "scheduled");
        archive_pgn(&db, now, "1. d4")?;
        recover_forward(&path)?;
        let root = crate::chess::position_id(&crate::chess::position("")?);
        let epoch = crate::opening_catalog::reply_epoch(&db, &cards[0])?.context("reply epoch")?;
        for index in 0..12 {
            daily_store::game_openings::accept(&db, &cards[0], epoch, &crate::opening_catalog::MissRoute {
                line: format!("retired-after-wait-{index}"), root: root.clone(), moves: vec!["e2e4".into()],
            })?;
        }
        daily_store::game_openings::prepare_test(&mut db, now)?;
        assert!(db.query_row("SELECT after_goal>0 FROM study_order_game_scan", [], |r| r.get::<_, bool>(0))?);
        daily_store::game_openings::prepare_test(&mut db, now)?;
        assert_eq!(
            db.query_row("SELECT waiting_work FROM study_order_game_scan", [], |r| r.get::<_, i64>(0))?,
            work,
        );
        assert_eq!(next_opening(&mut db, now)?["opening"]["run"], current["opening"]["run"]);
        let accepted = study_command(&mut db, now, &current, json!({"kind":"play","movement":"e2e4"}))?;
        study_command(&mut db, now, &accepted, json!({"kind":"leave"}))?;
        daily_store::order::prepare_test(&mut db, now)?;
        daily_store::game_openings::prepare_test(&mut db, now)?;
        let next = next_opening(&mut db, now)?;
        assert_ne!(next["opening"]["run"], current["opening"]["run"]);
        assert_eq!(next["opening"]["role"], "scheduled");
        assert_eq!(db.query_row("SELECT count(*) FROM opening_game_lease", [], |r| r.get::<_, i64>(0))?, 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn retained_forward_preview_is_verified_on_upgrade_and_stale_route_leaves_study_available() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("retained.sqlite3");
        let mut db = db::Database::predecessor(&path, 84)?;
        let now = Utc::now().timestamp();
        study_fixture(&mut db, now, 0)?;
        imported_game(&db, now, "Bb5")?;
        let archived = games::archive_page(&db, 0, games::archive_end(&db)?, 1)?.pop()
            .context("archived fixture")?;
        // Schema 84 stored only the base publication revision.
        let revision = crate::opening_book::revision(&db)?;
        let item = Item::from_archive(
            &db, &run(&db)?.unwrap(), FUTURE, revision, &mut Cache::default(), archived, &|| false,
        )?;
        item.persist(&db, "forward-test", FUTURE)?;
        db.execute(
            "UPDATE book_miss_item SET preview=json_remove(preview,'$.forward'),
             finalized=json_remove(preview,'$.forward')",
            [],
        )?;
        db.execute("UPDATE book_miss_run SET future_after=?1", [item.ordinal])?;
        drop(db);

        db::Database::migrate_games(&path)?;
        recover_forward(&path)?;
        let mut db = db::Database::open(&path)?;
        let recorded: String = db.query_row(
            "SELECT receipt FROM opening_miss_receipts", [], |r| r.get(0),
        )?;
        assert_eq!(serde_json::from_str::<Value>(&recorded)?["priority"]["mode"], "game_study");
        let line: String = db.query_row("SELECT id FROM active_opening_routes", [], |r| r.get(0))?;
        crate::opening_catalog::archive_line(&db, &line)?;
        let tactic_route = crate::chess::parse_gap_pgn("1. d4 *")?.main;
        let tactic = crate::catalog::prepare_tactic(crate::catalog::TacticInput {
            name: "Independent tactic",
            route: &tactic_route,
            answers: &tactic_route.moves,
            source: None,
        })?;
        let tactic = crate::catalog::apply_tactic(&db, &tactic)?;
        let settings = crate::queue_store::new_opening_settings(&db)?;
        assert_eq!(settings.opening_limit, 0);
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let next = crate::review::next_at(&mut db, crate::study::Next { dataset: None, after: None }, now)?
            .context("unrelated Study work")?;
        assert_eq!(crate::study_store::test_attempt_card(&db, next.attempt)?, tactic);
        assert_eq!(db.query_row("SELECT receipt FROM opening_miss_receipts", [], |r| r.get::<_, String>(0))?, recorded);
        Ok(())
    }

    #[test]
    fn only_completed_evaluations_are_eligible_after_migration() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("predecessor.sqlite3");
        let db = db::Database::predecessor(&path, 42)?;
        let pgn =
            "[White \"Learner\"]\n[Black \"Peer\"]\n[Result \"1-0\"]\n\n1. d4 d5 2. Nf3 Nc6 1-0\n";
        let record = crate::providers::upload_record(std::io::Cursor::new(pgn), 0, "Learner")?
            .unwrap()
            .0
            .unwrap();
        let games::Acceptance::Added(game) = games::accept_game(&db, &record)? else {
            panic!("expected new archived game");
        };
        db.execute("INSERT INTO book_miss_preparations VALUES ('retained')", [])?;
        for (index, result) in [
            "followed_book",
            "needs_review",
            "again",
            "ambiguous_departure",
            "unknown_date",
            "outside_window",
            "indeterminate_activation_day",
            "unrecognized",
        ]
        .into_iter()
        .enumerate()
        {
            db.execute(
                "INSERT INTO book_miss_item(run,cohort,ordinal,game_id,day,result,detail)
                VALUES ('retained','backfill',?1,?2,'2026-11-20',?3,'{}')",
                (index + 1, &game, result),
            )?;
        }
        drop(db);
        db::Database::migrate_games(&path)?;
        db::Database::migrate_games(&path)?;
        let db = db::Database::open(&path)?;
        let ready = db
            .prepare("SELECT evaluated FROM book_miss_item ORDER BY ordinal")?
            .query_map([], |row| row.get::<_, bool>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(ready, [true, true, true, true, false, false, false, false]);
        Ok(())
    }

    #[tokio::test]
    async fn optional_writer_late_cue_preserves_cursor() -> Result<()> {
        tokio::task::spawn_blocking(|| -> Result<()> {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("cue.sqlite");
            let mut db = db::Database::init(&path)?;
            let now = Utc::now().timestamp();
            study_fixture(&mut db, now, 1)?;
            let games::Acceptance::Added(game) = imported_game(&db, now, "Bc4")? else {
                panic!("expected new game");
            };
            db.execute(
                "INSERT INTO book_miss_item(run,cohort,ordinal,game_id,day,result,detail)
                 VALUES ('forward-test','future',1,?1,'2026-11-20','unknown_date','{}')",
                [game],
            )?;
            let prior = refresh_cursor(&db)?;
            let (sent, reached) = std::sync::mpsc::channel();
            db.update_hook(Some(move |_, _: &str, table: &str, _| {
                if table == "game_departure_refresh" {
                    let _ = sent.send(());
                    std::thread::sleep(Duration::from_millis(75));
                }
            }));
            let writer = Writer::start(db, None)?;
            let read = db::Database::read(&path)?;
            let (_stop, shutdown) = watch::channel(false);
            let turn = Turn {
                writer: &writer,
                shutdown: &shutdown,
                deadline: Instant::now() + Duration::from_secs(2),
            };
            let result = refresh_departures(&read, &mut Cache::default(), &turn);
            reached.try_recv()?;
            assert_eq!(refresh_cursor(&read)?, prior);
            assert!(result.unwrap_err().is::<crate::writer::Unavailable>());
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn optional_publication_fails_fast_under_lock_and_rolls_back_on_expiry() -> Result<()> {
        tokio::task::spawn_blocking(|| -> Result<()> {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("publication.sqlite3");
            let db = db::Database::init(&path)?;
            let revision = authoring(&db)?;
            let cursor = refresh_cursor(&db)?;
            let mut competing = db::Database::open(&path)?;
            let writer = Writer::start(db, None)?;
            let (_stop, shutdown) = watch::channel(false);
            let attempt = |book, delay| {
                writer.publish_optional(
                    Instant::now() + Duration::from_secs(2),
                    &shutdown,
                    move |tx| {
                        let result = publish_refresh(tx, book, cursor, 1, &[])?;
                        if delay {
                            std::thread::sleep(Duration::from_millis(75));
                        }
                        Ok(result)
                    },
                )
            };
            let lock = competing.transaction_with_behavior(Immediate)?;
            let now = Instant::now();
            assert!(
                attempt(revision, false)
                    .unwrap_err()
                    .is::<crate::writer::Unavailable>()
            );
            assert!(now.elapsed() < Duration::from_secs(1));
            drop(lock);
            assert!(
                attempt(revision, true)
                    .unwrap_err()
                    .is::<crate::writer::Unavailable>()
            );
            assert_eq!(refresh_cursor(&competing)?, cursor);
            assert!(!attempt(revision - 1, false)?);
            assert_eq!(refresh_cursor(&competing)?, cursor);
            assert!(attempt(revision, false)?);
            assert_eq!(refresh_cursor(&competing)?, (revision, 1));
            writer.background_until(Instant::now() + Duration::from_secs(2), |db| {
                assert_eq!(
                    db.pragma_query_value(None, "busy_timeout", |row| row.get::<_, u64>(0))?,
                    2_000
                );
                Ok(())
            })
        })
        .await?
    }

    #[test]
    fn only_provably_later_games_on_activation_day_are_automatic() {
        let now = Utc::now().timestamp();
        let day = Local::now().date_naive().to_string();
        let run = Run {
            id: "test".into(),
            phase: "done".into(),
            as_of: now - 30,
            first_day: day.clone(),
            last_day: day.clone(),
            authoring: 1,
            cutoff: 0,
            scan_after: 0,
            future_after: 0,
            scanned: 0,
            unknown_date: 0,
            outside_window: 0,
        };
        for (timestamp, expected) in [
            (Some(now - 31), Some("outside_window")),
            (Some(now - 29), None),
            (None, Some("indeterminate_activation_day")),
        ] {
            let game = Chronology {
                source_day: day.parse().unwrap(),
                day: day.clone(),
                timestamp,
            };
            assert_eq!(game.exclusion(&run, FUTURE, now), expected);
        }
    }
}

#[cfg(test)]
mod disclosure;
