//! Prepared, read-only comparison of Games and Study observations.
use crate::{
    catalog, chess, db,
    game_opening_review::{BookOutcome, PatternBook},
    games, opening_line, writer,
};
use anyhow::{Result, ensure};
use chrono::{Days, Local, NaiveDate};
use pgn_reader::shakmaty::san::SanPlus;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use tokio::sync::watch;

const BATCH: u8 = 16;
const TURN: Duration = Duration::from_secs(2);
const ADMISSION: Duration = Duration::from_secs(60);
const SCOPES: usize = 4;
const PAGE: usize = 20;
const MAX_OFFSET: u16 = 1000;

#[derive(Clone, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Scope {
    dataset: String,
    repertoire: String,
    color: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    #[serde(flatten)]
    scope: Scope,
    days: u8,
    provider: Option<String>,
    #[serde(default)]
    offset: u16,
    pattern: Option<String>,
}

impl Scope {
    fn validate(&self) -> Result<()> {
        ensure!(
            key(&self.dataset, 32)
                && key(&self.repertoire, 64)
                && matches!(self.color.as_str(), "white" | "black"),
            "Invalid opening patterns scope"
        );
        Ok(())
    }

    pub(crate) fn verify(&self, db: &Connection) -> Result<()> {
        self.validate()?;
        db::check_dataset(db, &self.dataset)
    }

    pub(crate) fn verify_admission(&self, db: &Connection) -> Result<()> {
        self.verify(db)?;
        catalog::existing_repertoire(db, &self.repertoire, &self.color)
    }
}

fn key(value: &str, length: usize) -> bool {
    value.len() == length && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Clone, Copy, PartialEq)]
enum Source {
    Games,
    Study,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Self::Games => "games",
            Self::Study => "study",
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
struct Basis {
    line_revision: Option<i64>,
    revision: String,
    through: i64,
}

fn basis(db: &Connection, scope: &Scope, source: Source) -> Result<Basis> {
    if source == Source::Study {
        return Ok(Basis {
            line_revision: None,
            revision: "issued-opening-play-v1".into(),
            through: opening_line::pattern_high_water(db, &scope.repertoire, &scope.color)?,
        });
    }
    let (revision, line_revision) = game_revision(db, scope)?;
    Ok(Basis {
        revision,
        line_revision: Some(line_revision),
        through: games::pattern_high_water(db)?,
    })
}

fn game_revision(db: &Connection, scope: &Scope) -> Result<(String, i64)> {
    let revision = catalog::game_review_revision(db, &scope.repertoire, &scope.color)?;
    let replies = catalog::authored_reply_revision(db, &scope.repertoire)?;
    let archive = games::pattern_revision(db)?;
    // Older evidence cannot prove which replies a first departure confirms.
    Ok((format!("prefix-v2/{revision}/{replies}/{archive}"), revision))
}

struct Progress {
    basis: String,
    cursor: i64,
    through: i64,
    state: String,
}

fn progress(db: &Connection, scope: &Scope, source: Source) -> Result<Option<Progress>> {
    Ok(db
        .query_row(
            "SELECT basis,cursor,through_id,state FROM opening_pattern_progress
        WHERE (repertoire,color,source)=(?1,?2,?3)",
            (&scope.repertoire, &scope.color, source.name()),
            |r| {
                Ok(Progress {
                    basis: r.get(0)?,
                    cursor: r.get(1)?,
                    through: r.get(2)?,
                    state: r.get(3)?,
                })
            },
        )
        .optional()?)
}

fn status<'a>(saved: Option<&'a Progress>, revision: &str, through: Option<i64>) -> &'a str {
    match saved {
        Some(saved) if saved.basis == revision && through.is_none_or(|id| saved.through == id) => {
            &saved.state
        }
        _ => "preparing",
    }
}

#[derive(Default)]
struct Evidence {
    matched_positions: Vec<String>,
    occurrence: i64,
    day: String,
    provider: String,
    kind: &'static str,
    pattern: String,
    position: String,
    fen: String,
    expected: String,
    played: String,
    reference: String,
    label: String,
    ply: Option<usize>,
}

fn move_label(fen: &str, movement: &str) -> Result<String> {
    let board = chess::position(fen)?;
    let played = chess::parse_move(&board, movement)?;
    Ok(SanPlus::from_move(board, played).to_string())
}

fn date_floor(today: NaiveDate, days: u8) -> String {
    (today - Days::new(u64::from(days) - 1)).to_string()
}

struct BookCache(Option<(Scope, i64, PatternBook)>);

impl BookCache {
    fn get(
        &mut self,
        db: &Connection,
        scope: &Scope,
        opening_revision: i64,
        stop: &dyn Fn() -> bool,
    ) -> Result<&PatternBook> {
        if self
            .0
            .as_ref()
            .is_none_or(|(saved, rev, _)| saved != scope || *rev != opening_revision)
        {
            let book =
                PatternBook::capture_for_patterns(db, &scope.repertoire, &scope.color, stop)?;
            self.0 = Some((scope.clone(), opening_revision, book));
        }
        Ok(&self.0.as_ref().expect("book captured").2)
    }
}

fn game_page(
    db: &Connection,
    scope: &Scope,
    book: &PatternBook,
    cursor: i64,
    through: i64,
    floor: &str,
    stop: &dyn Fn() -> bool,
) -> Result<(i64, Vec<Evidence>)> {
    let page = games::pattern_page(db, cursor, through, BATCH)?;
    let next = page.last().map_or(through, |game| game.ordinal);
    let mut evidence = Vec::new();
    for game in page {
        ensure!(!stop(), crate::optional_read::Unavailable);
        if game.color != scope.color {
            continue;
        }
        let Some(day) = games::pattern_day(db, &game.id)?.filter(|day| day.as_str() >= floor)
        else {
            continue;
        };
        let mut row = Evidence {
            occurrence: game.ordinal,
            day,
            provider: game.provider,
            reference: game.id,
            label: game.opponent,
            kind: "none",
            ..Evidence::default()
        };
        let (mainline, learner) = games::book_game(db, &row.reference)?;
        // Even a game without a ranked mistake contributes to the evaluated total.
        let finding = match book.observe(&mainline, learner, &[], stop)? {
            BookOutcome::Unmatched => None,
            BookOutcome::Followed(positions) => {
                row.matched_positions = positions;
                None
            }
            BookOutcome::Observed(mut found) => {
                row.matched_positions = std::mem::take(&mut found.matched_positions);
                row.position.clone_from(&found.position);
                found.actionable.then_some(found)
            }
        };
        if let Some(found) = finding {
            let authored = catalog::authored_reply_position(
                db,
                &scope.repertoire,
                &scope.color,
                &found.anchor,
            )?;
            let version = match (found.kind, found.expected.as_slice(), &authored) {
                ("miss", [answer], Some(reply)) if *answer == reply.movement => {
                    Some(reply.version.as_str())
                }
                ("miss", _, _) => None,
                (_, _, None) => Some(""),
                _ => None,
            };
            if let Some(version) = version {
                row.kind = found.kind;
                row.pattern = chess::id(&[found.kind, &found.position, version]);
                row.fen = found.fen;
                row.expected = if found.kind == "miss" {
                    found.expected_san.join(", ")
                } else {
                    String::new()
                };
                row.played = found.played_san;
                row.ply = Some(found.ply);
            }
        }
        evidence.push(row);
    }
    Ok((next, evidence))
}

fn study_page(
    db: &Connection,
    scope: &Scope,
    cursor: i64,
    through: i64,
    floor: &str,
) -> Result<(i64, Vec<Evidence>)> {
    let (next, page) =
        opening_line::pattern_page(db, cursor, through, floor, &scope.repertoire, &scope.color)?;
    let mut evidence = Vec::new();
    for (id, play) in page {
        let expected = play
            .answers
            .iter()
            .map(|answer| move_label(&play.fen, answer))
            .collect::<Result<Vec<_>>>()?
            .join(", ");
        evidence.push(Evidence {
            occurrence: id,
            day: play.day,
            kind: if play.wrong { "miss" } else { "none" },
            pattern: chess::id(&["miss", &play.position, &play.version]),
            position: play.position,
            played: move_label(&play.fen, &play.played)?,
            fen: play.fen,
            expected,
            reference: id.to_string(),
            ..Evidence::default()
        });
    }
    Ok((next, evidence))
}

fn publish(
    db: &Connection,
    scope: &Scope,
    source: Source,
    planned: &Basis,
    cursor: i64,
    state: &str,
    rows: &[Evidence],
) -> Result<bool> {
    if basis(db, scope, source)? != *planned {
        return Ok(false);
    }
    {
        let mut insert = db.prepare_cached(
            "INSERT OR REPLACE INTO opening_pattern_evidence VALUES
             (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
        )?;
        for row in rows {
            insert.execute(params![
                scope.repertoire,
                scope.color,
                source.name(),
                row.occurrence,
                planned.revision,
                row.day,
                row.provider,
                row.kind,
                row.pattern,
                row.position,
                row.fen,
                row.expected,
                row.played,
                row.reference,
                row.label,
                row.ply,
                serde_json::to_string(&row.matched_positions)?
            ])?;
        }
    }
    db.execute(
        "INSERT OR REPLACE INTO opening_pattern_progress VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![
            scope.repertoire,
            scope.color,
            source.name(),
            planned.revision,
            cursor,
            planned.through,
            state
        ],
    )?;
    reclaim(db, scope, source, planned)?;
    Ok(true)
}

/// Only scope-indexed ranges are examined, including when the archive or
/// repertoire shrinks and the final staged page has few replacements.
fn reclaim(db: &Connection, scope: &Scope, source: Source, planned: &Basis) -> Result<bool> {
    let mut removed = 0;
    for comparison in ["<", ">"] {
        removed += db.execute(
            &format!(
                "DELETE FROM opening_pattern_evidence WHERE rowid IN (
             SELECT rowid FROM opening_pattern_evidence WHERE (repertoire,color,source)=(?1,?2,?3)
             AND basis{comparison}?4 ORDER BY basis LIMIT 16)"
            ),
            params![
                scope.repertoire,
                scope.color,
                source.name(),
                planned.revision
            ],
        )?;
    }
    let floor = date_floor(Local::now().date_naive(), 90);
    removed += db.execute(
        "DELETE FROM opening_pattern_evidence WHERE rowid IN (
        SELECT rowid FROM opening_pattern_evidence
        WHERE (repertoire,color,source,basis)=(?1,?2,?3,?4) AND day<?5
        ORDER BY day LIMIT 16)",
        params![
            scope.repertoire,
            scope.color,
            source.name(),
            planned.revision,
            floor
        ],
    )?;
    Ok(removed > 0)
}

fn has_expired(db: &Connection, scope: &Scope, source: Source, planned: &Basis) -> Result<bool> {
    let floor = date_floor(Local::now().date_naive(), 90);
    Ok(db.query_row(
        "SELECT
        EXISTS(SELECT 1 FROM opening_pattern_evidence
            WHERE (repertoire,color,source)=(?1,?2,?3) AND basis<?4)
        OR EXISTS(SELECT 1 FROM opening_pattern_evidence
            WHERE (repertoire,color,source)=(?1,?2,?3) AND basis>?4)
        OR EXISTS(SELECT 1 FROM opening_pattern_evidence
            WHERE (repertoire,color,source,basis)=(?1,?2,?3,?4) AND day<?5)",
        params![
            scope.repertoire,
            scope.color,
            source.name(),
            planned.revision,
            floor
        ],
        |row| row.get(0),
    )?)
}

fn turn(
    db: &Connection,
    writer: &writer::Writer,
    scope: &Scope,
    source: Source,
    cache: &mut BookCache,
    shutdown: &watch::Receiver<bool>,
    deadline: Instant,
) -> Result<bool> {
    let stop = || *shutdown.borrow() || Instant::now() >= deadline;
    let tx = db.unchecked_transaction()?;
    scope.verify(&tx)?;
    let current = basis(&tx, scope, source)?;
    let saved = progress(&tx, scope, source)?;
    if status(saved.as_ref(), &current.revision, Some(current.through)) == "ready" {
        if !has_expired(&tx, scope, source, &current)? {
            return Ok(false);
        }
        drop(tx);
        let scope = scope.clone();
        return writer.publish_optional(deadline, shutdown, move |tx| {
            scope.verify(tx)?;
            if basis(tx, &scope, source)? != current {
                return Ok(false);
            }
            reclaim(tx, &scope, source, &current)
        });
    }
    let cursor = saved
        .filter(|saved| saved.basis == current.revision && saved.cursor <= current.through)
        .map_or(0, |saved| saved.cursor);
    let floor = date_floor(Local::now().date_naive(), 90);
    let result = (|| match source {
        Source::Games => {
            let revision = current.line_revision.ok_or_else(|| anyhow::anyhow!("Missing line revision"))?;
            let book = cache.get(&tx, scope, revision, &stop)?;
            game_page(&tx, scope, book, cursor, current.through, &floor, &stop)
        }
        Source::Study => study_page(&tx, scope, cursor, current.through, &floor),
    })();
    drop(tx);
    let (next, rows, state) = match result {
        Ok((next, rows)) => (
            next,
            rows,
            if next == current.through {
                "ready"
            } else {
                "preparing"
            },
        ),
        Err(error) => {
            eprintln!("Opening patterns {} unavailable: {error:#}", source.name());
            (cursor, Vec::new(), "unavailable")
        }
    };
    let scope = scope.clone();
    let published = writer.publish_optional(deadline, shutdown, move |tx| {
        scope.verify(tx)?;
        publish(tx, &scope, source, &current, next, state, &rows)
    })?;
    Ok(published && state != "unavailable")
}

#[derive(Clone)]
pub(crate) struct Wake {
    pending: Arc<Mutex<VecDeque<Request>>>,
    signal: watch::Sender<()>,
}

#[derive(Clone)]
struct Request {
    scope: Scope,
    deadline: Instant,
}

impl Wake {
    pub(crate) fn admit(&self, scope: Scope) -> Result<()> {
        use crate::optional_read::Unavailable;
        scope.validate()?;
        ensure!(self.signal.receiver_count() > 0, Unavailable);
        let mut requests = self.pending.try_lock().map_err(|_| Unavailable)?;
        if requests.iter().any(|request| request.scope == scope) {
            return Ok(());
        }
        ensure!(requests.len() < SCOPES, Unavailable);
        requests.push_back(Request {
            scope,
            deadline: Instant::now() + ADMISSION,
        });
        self.signal.send_replace(());
        Ok(())
    }
}

pub(crate) fn start(
    path: PathBuf,
    writer: writer::Writer,
    mut shutdown: watch::Receiver<bool>,
) -> std::io::Result<(Wake, thread::JoinHandle<()>)> {
    let (signal, mut wake) = watch::channel(());
    let pending = Arc::new(Mutex::new(VecDeque::<Request>::new()));
    let requests = pending.clone();
    let runtime = tokio::runtime::Handle::current();
    let handle = thread::Builder::new()
        .name("tempo-opening-patterns".into())
        .spawn(move || {
            let _runtime = runtime.enter();
            let Ok(db) = db::Database::read_with_busy_timeout(&path, Duration::ZERO) else {
                return;
            };
            let mut book = BookCache(None);
            while !*shutdown.borrow() {
                let request = {
                    requests
                        .lock()
                        .expect("opening pattern queue")
                        .front()
                        .cloned()
                };
                let Some(request) = request else {
                    runtime.block_on(async {
                        tokio::select! {
                            _ = shutdown.changed() => {},
                            _ = wake.changed() => {},
                        }
                    });
                    continue;
                };
                let mut pending = false;
                for source in [Source::Study, Source::Games] {
                    if *shutdown.borrow() {
                        return;
                    }
                    if Instant::now() >= request.deadline {
                        break;
                    }
                    let deadline = request.deadline.min(Instant::now() + TURN);
                    let budget = shutdown.clone();
                    db.progress_handler(
                        1000,
                        Some(move || *budget.borrow() || Instant::now() >= deadline),
                    );
                    let started = Instant::now();
                    let result = turn(
                        &db,
                        &writer,
                        &request.scope,
                        source,
                        &mut book,
                        &shutdown,
                        deadline,
                    );
                    db.progress_handler(0, None::<fn() -> bool>);
                    use tempo_activity_wire::{timing, Operation, Outcome};
                    timing(Operation::OpeningPatterns, if result.is_ok() { Outcome::Ok } else { Outcome::Failed }, started.elapsed());
                    match result {
                        Ok(more) => pending |= more,
                        Err(error) if !*shutdown.borrow() => {
                            eprintln!("Opening patterns turn: {error:#}")
                        }
                        Err(_) => return,
                    }
                }
                {
                    let mut queue = requests.lock().expect("opening pattern queue");
                    queue.pop_front();
                    if pending && Instant::now() < request.deadline {
                        queue.push_back(request);
                    }
                }
                runtime.block_on(async {
                    tokio::select! {
                        _ = shutdown.changed() => {},
                        _ = tokio::time::sleep(Duration::from_millis(8)) => {},
                    }
                });
            }
        })?;
    Ok((Wake { pending, signal }, handle))
}

#[derive(Serialize)]
struct Pattern {
    id: String,
    kind: String,
    expected: String,
    example_move: String,
    move_count: i64,
    games: i64,
    study: i64,
    last_seen: String,
}

pub(crate) fn read(tx: &rusqlite::Transaction<'_>, withheld: &[String], query: Query) -> Result<Value> {
    let Query {
        scope,
        days,
        provider,
        offset,
        pattern,
    } = query;
    ensure!(
        matches!(days, 7 | 30 | 90)
            && offset <= MAX_OFFSET
            && provider
                .as_deref()
                .is_none_or(|p| matches!(p, "chesscom" | "lichess" | "pgn"))
            && pattern.as_deref().is_none_or(|id| key(id, 64)),
        "Invalid opening patterns filters"
    );
    scope.verify(tx)?;
    let game_snapshot = (|| -> Result<_> {
        Ok((
            game_revision(tx, &scope)?.0,
            progress(tx, &scope, Source::Games)?,
        ))
    })()
    .ok();
    let study_snapshot = (|| -> Result<_> {
        Ok((
            basis(tx, &scope, Source::Study)?,
            progress(tx, &scope, Source::Study)?,
        ))
    })()
    .ok();
    let games = game_snapshot
        .as_ref()
        .map_or("unavailable", |(revision, saved)| {
            status(saved.as_ref(), revision, None)
        });
    let study = study_snapshot
        .as_ref()
        .map_or("unavailable", |(current, saved)| {
            status(saved.as_ref(), &current.revision, Some(current.through))
        });
    let game_basis = game_snapshot
        .as_ref()
        .filter(|_| games == "ready")
        .map(|(revision, _)| revision);
    let study_basis = study_snapshot
        .as_ref()
        .filter(|_| study == "ready")
        .map(|(current, _)| &current.revision);
    let basis_token = chess::id(&[
        games,
        study,
        game_basis.map_or("", String::as_str),
        &study_snapshot
            .as_ref()
            .map_or(0, |(current, _)| current.through)
            .to_string(),
        &Local::now().date_naive().to_string(),
    ]);
    let today = Local::now().date_naive();
    let bounds = params![
        scope.repertoire,
        scope.color,
        date_floor(today, days),
        today.to_string(),
        game_basis,
        study_basis,
        provider,
        offset,
        pattern
    ];
    // Separate source ranges keep the date bound in both index seeks.
    let provider_clause = if provider.is_some() {
        "provider=?7"
    } else {
        "?7 IS NULL"
    };
    let (game_index, study_index, match_clause) = match (provider.is_some(), pattern.is_some()) {
        (true, true) => (
            "opening_pattern_provider_examples",
            "opening_pattern_examples",
            "AND pattern=?9",
        ),
        (false, true) => (
            "opening_pattern_examples",
            "opening_pattern_examples",
            "AND pattern=?9",
        ),
        (true, false) => (
            "opening_pattern_provider_rank_window",
            "opening_pattern_rank_window",
            "",
        ),
        (false, false) => (
            "opening_pattern_rank_window",
            "opening_pattern_rank_window",
            "",
        ),
    };
    let (game_columns, study_columns) = if pattern.is_some() {
        let examples = "day,source,played,reference,label,ply,fen,occurrence";
        (examples, examples)
    } else {
        (
            "pattern,kind,expected,played,1 AS game,day",
            "pattern,kind,expected,played,0 AS game,day",
        )
    };
    let population = |totals: bool| {
        // The partial ranking indexes omit correct Study plays and followed games.
        // A detail has no evaluated total and covers only its contributing mistakes.
        let (games, study, filter) = if totals {
            (if provider.is_some() { "opening_pattern_provider_window" } else { "opening_pattern_window" },
             "opening_pattern_window", "")
        } else {
            (game_index, study_index, "AND kind!='none'")
        };
        format!("WITH selected AS NOT MATERIALIZED (
            SELECT position,matched_positions,{game_columns} FROM opening_pattern_evidence INDEXED BY {games} WHERE repertoire=?1 AND color=?2
              AND source='games' AND basis=?5 AND day BETWEEN ?3 AND ?4
              {filter} AND {provider_clause} {match_clause}
            UNION ALL
            SELECT position,matched_positions,{study_columns} FROM opening_pattern_evidence INDEXED BY {study} WHERE repertoire=?1 AND color=?2
              AND source='study' AND basis=?6 AND day BETWEEN ?3 AND ?4 {filter} {match_clause}
            )")
    };
    if !withheld.is_empty() {
        let selected = population(pattern.is_none());
        let protected = serde_json::to_string(withheld)?;
        let mut inputs = bounds.to_vec();
        inputs.push(&protected);
        let affected: bool = tx.query_row(
            &format!("{selected} SELECT EXISTS(
                SELECT 1 FROM selected WHERE position IN (SELECT value FROM json_each(?10))
                    OR EXISTS(SELECT 1 FROM json_each(selected.matched_positions)
                              WHERE value IN (SELECT value FROM json_each(?10))))"),
            inputs.as_slice(),
            |row| row.get(0),
        )?;
        ensure!(!affected, crate::opening_disclosure::OpeningAnswerWithheld);
    }
    let selected = population(false);
    if pattern.is_some() {
        let mut statement = tx.prepare(&format!(
            "{selected}
             SELECT day,source,played,reference,label,ply,fen FROM selected
             ORDER BY day DESC,source,occurrence DESC LIMIT {} OFFSET ?8",
            PAGE + 1
        ))?;
        let examples = statement
            .query_map(bounds, |row| {
                Ok(json!({
                    "day": row.get::<_,String>(0)?, "source": row.get::<_,String>(1)?,
                    "played": row.get::<_,String>(2)?, "reference": row.get::<_,String>(3)?,
                    "label": row.get::<_,String>(4)?, "ply": row.get::<_,Option<i64>>(5)?, "fen": row.get::<_,String>(6)?,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let more = examples.len() > PAGE && offset < MAX_OFFSET;
        let examples: Vec<_> = examples.into_iter().take(PAGE).collect();
        let mut statement = tx.prepare(&format!(
            "{selected}
             SELECT played, SUM(source='games'), SUM(source='study') FROM selected
             GROUP BY played ORDER BY count(*) DESC,played LIMIT 32"
        ))?;
        let moves = statement
            .query_map(
                params![
                    scope.repertoire,
                    scope.color,
                    date_floor(today, days),
                    today.to_string(),
                    game_basis,
                    study_basis,
                    provider,
                    offset,
                    pattern
                ],
                |row| {
                    Ok(json!({
                        "played": row.get::<_,String>(0)?, "games": row.get::<_,i64>(1)?,
                        "study": row.get::<_,i64>(2)?,
                    }))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        return Ok(
            json!({"dataset":scope.dataset,"examples":examples,"moves":moves,"more":more,
            "games_state":games,"study_state":study}),
        );
    }
    let (game_count, study_count): (i64, i64) = tx.query_row(
        &format!(
            "SELECT
            (SELECT count(*) FROM opening_pattern_evidence
             WHERE repertoire=?1 AND color=?2 AND source='games' AND basis=?5
               AND day BETWEEN ?3 AND ?4 AND {provider_clause}),
            (SELECT count(*) FROM opening_pattern_evidence
             WHERE repertoire=?1 AND color=?2 AND source='study' AND basis=?6
               AND day BETWEEN ?3 AND ?4)"
        ),
        params![
            scope.repertoire,
            scope.color,
            date_floor(today, days),
            today.to_string(),
            game_basis,
            study_basis,
            provider
        ],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut statement = tx.prepare(&format!(
        "{selected}
         SELECT pattern,kind,min(expected),min(played),count(DISTINCT played),sum(game),count(*)-sum(game),max(day)
         FROM selected
         GROUP BY pattern,kind ORDER BY max(sum(game),count(*)-sum(game)) DESC,
          min(sum(game),count(*)-sum(game))>0 DESC,max(day) DESC,pattern
         LIMIT {} OFFSET ?8", PAGE + 1))?;
    let rows = statement
        .query_map(
            params![
                scope.repertoire,
                scope.color,
                date_floor(today, days),
                today.to_string(),
                game_basis,
                study_basis,
                provider,
                offset
            ],
            |r| {
                Ok(Pattern {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    expected: r.get(2)?,
                    example_move: r.get(3)?,
                    move_count: r.get(4)?,
                    games: r.get(5)?,
                    study: r.get(6)?,
                    last_seen: r.get(7)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = rows.len() > PAGE && offset < MAX_OFFSET;
    let rows: Vec<_> = rows.into_iter().take(PAGE).collect();
    Ok(json!({"dataset":scope.dataset,
        "basis":basis_token,
        "games":{"state":games,"evaluated":game_count},
        "study":{"state":study,"evaluated":study_count},"rows":rows,"more":more}))
}

#[cfg(test)]
mod tests;
