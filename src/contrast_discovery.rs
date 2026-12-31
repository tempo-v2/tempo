//! Optional preparation of same-colour comparisons. No Study command runs
//! the builder. An exercise depends on published replies, never on its rank.
use crate::{
    catalog, chess, db, games,
    opening_book::{Book, Decision, LinkedReplies},
    opening_catalog, opening_learning_store, opening_line,
    repertoire_similarity::{self, Fingerprint, MAX_DISTANCE},
    writer,
};
use anyhow::{Result, ensure};
use chrono::{Days, Local};
use pgn_reader::shakmaty::{Chess, Position};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use crate::contrast_content::{Board, Pair};

impl Board {
    fn identity(&self) -> String {
        chess::id(&[
            &self.repertoire,
            &self.position,
            &self.answer,
            &self.version,
            &self.epoch.to_string(),
            &self.reset.to_string(),
        ])
    }
}
impl Pair {
    fn new(color: &str, mut boards: [Board; 2]) -> Self {
        boards.sort_by(|a, b| a.position.cmp(&b.position));
        Self {
            evidence: String::new(),
            id: chess::id(&[
                "contrast-v1",
                color,
                &boards[0].identity(),
                &boards[1].identity(),
            ]),
            color: color.into(),
            boards,
        }
    }
}

// Include every authored answer in the ambiguity check, even where only
// one repertoire has been introduced. No arbitrary first-page fallback.
fn repertoires(db: &Connection, color: &str) -> Result<Vec<String>> {
    let result = catalog::repertoire_ids_for_color(db, color)?;
    ensure!(
        result.len() <= catalog::REPERTOIRE_PAGE,
        "Too many comparison repertoires"
    );
    Ok(result)
}

#[derive(Default)]
struct Choice {
    answers: BTreeSet<String>,
    introduced: BTreeMap<String, Board>,
}

impl Choice {
    fn offer(
        &mut self,
        db: &Connection,
        rep: &str,
        position: &str,
        fen: String,
        answer: String,
        version: String,
    ) -> Result<()> {
        self.answers.insert(answer.clone());
        if self.answers.len() != 1 {
            return Ok(());
        }
        let card = catalog::opening_card_id(rep, position, &version);
        if opening_learning_store::is_introduced(db, &card)? && catalog::study_available(db, &card)?
        {
            if let Some(epoch) = opening_catalog::reply_epoch(db, &card)? {
                self.introduced.insert(
                    rep.to_owned(),
                    Board {
                        position: position.into(),
                        fen,
                        answer,
                        version,
                        repertoire: rep.into(),
                        confused: false,
                        epoch,
                        reset: opening_learning_store::reset_revision(db, rep)?,
                    },
                );
            }
        }
        Ok(())
    }
    fn finish(mut self, db: &Connection, position: &str) -> Result<Option<Candidate>> {
        if self.answers.len() != 1 || self.introduced.is_empty() {
            return Ok(None);
        }
        let members = self.introduced.keys().cloned().collect();
        // Issued representatives survive loss of every disposable generation.
        // Resolve the preference against current eligibility and current versions.
        if self.introduced.len() > 1 {
            let answer = self.answers.first().expect("one authored answer");
            let binding = db
                .prepare_cached(
                    "SELECT repertoire FROM contrast_binding WHERE position=?1 AND answer=?2",
                )?
                .query_row((position, answer), |row| row.get::<_, String>(0))
                .optional()?;
            if let Some(rep) = binding
                && let Some(board) = self.introduced.remove(&rep)
            {
                return Ok(Some(Candidate::new(board, members)?));
            }
        }
        // For unissued positions prefer the prior publication when available.
        let previous: Option<String> = if self.introduced.len() > 1 {
            db.prepare_cached(
                "SELECT coalesce(
                   (SELECT json_extract(content,'$.boards[0].repertoire') FROM contrast_pair
                    WHERE generation=h.generation AND a=?1 LIMIT 1),
                   (SELECT json_extract(content,'$.boards[1].repertoire') FROM contrast_pair
                    WHERE generation=h.generation AND b=?1 LIMIT 1))
                 FROM contrast_head h WHERE singleton=1",
            )?
            .query_row([position], |row| row.get(0))?
        } else {
            None
        };
        let board = previous
            .and_then(|rep| self.introduced.remove(&rep))
            .or_else(|| self.introduced.into_values().next())
            .expect("introduced board");
        Ok(Some(Candidate::new(board, members)?))
    }
}

#[cfg(test)]
pub(crate) fn manual(db: &Connection, color: &str, a: &str, b: &str) -> Result<Option<Pair>> {
    let positions = capture(db, &basis(db)?, &History::default(), REPLY_LIMIT, &|| false)?;
    Ok(rank(&positions, &|| false)?
        .into_iter()
        .map(|r| r.pair)
        .find(|p| {
            let [left, right] = &p.boards;
            p.color == color
                && ((left.position == a && right.position == b)
                    || (left.position == b && right.position == a))
        }))
}

/// Pin only the representative of each issued board. This records neither
/// practice nor eligibility, and runs in the Daily issue savepoint.
pub(crate) fn bind(db: &Connection, pair: &Pair) -> Result<()> {
    let mut save = db.prepare_cached(
        "INSERT INTO contrast_binding(position,answer,repertoire) VALUES(?1,?2,?3)
         ON CONFLICT(position,answer) DO UPDATE SET repertoire=excluded.repertoire
         WHERE repertoire<>excluded.repertoire",
    )?;
    for board in &pair.boards {
        save.execute((&board.position, &board.answer, &board.repertoire))?;
    }
    Ok(())
}

pub(crate) fn load(db: &Connection, id: &str) -> Result<Option<Pair>> {
    let Some(content) = db
        .query_row(
            "SELECT p.content FROM contrast_head h CROSS JOIN contrast_pair p
         ON p.generation=h.generation AND p.id=?1 WHERE h.singleton=1 AND h.authored=?2 AND h.introduced=?3",
            (id, crate::opening_book::game_revision(db)?,opening_learning_store::introduction_frontier(db)?),
            |row| row.get::<_, String>(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let pair: Pair = serde_json::from_str(&content)?;
    if pair.id != id || Pair::new(&pair.color, pair.boards.clone()).id != id {
        return Ok(None);
    }
    for board in &pair.boards {
        let card = catalog::opening_card_id(&board.repertoire, &board.position, &board.version);
        if opening_catalog::reply_epoch(db, &card)? != Some(board.epoch)
            || !catalog::study_available(db, &card)?
            || !opening_learning_store::is_introduced(db, &card)?
            || opening_learning_store::reset_revision(db, &board.repertoire)? != board.reset
        {
            return Ok(None);
        }
    }
    Ok(Some(pair))
}

/// A global pair may be represented by another repertoire. Check the two
/// addressed positions in the selected book against its own Learning facts.
pub(crate) fn selected_membership(
    db: &Connection,
    pair: &Pair,
    selected: &str,
) -> Result<[bool; 2]> {
    let mut membership = [false; 2];
    for (i, board) in pair.boards.iter().enumerate() {
        if let Some(target) =
            catalog::opening_comparison_target(db, (selected, &pair.color), &board.position, None)?
        {
            membership[i] = catalog::study_available(db, &target.card)?
                && opening_learning_store::is_introduced(db, &target.card)?;
        }
    }
    Ok(membership)
}

/// Only a book covering exactly one introduced board is a cross-book
/// selection. The caller has validated the pair against the current head.
pub(crate) fn cross_available(
    db: &Connection,
    pair: &Pair,
    selected: &str,
    other: &str,
) -> Result<bool> {
    let membership = selected_membership(db, pair, selected)?;
    Ok(match membership {
        [true, false] => other == pair.boards[1].repertoire,
        [false, true] => other == pair.boards[0].repertoire,
        _ => false,
    })
}

#[derive(Clone)]
enum Observation {
    Game(i64),
    Study(i64),
}

#[derive(Clone)]
struct Event {
    day: String,
    observation: Observation,
}

#[derive(Default)]
struct Substitutions {
    count: u32,
    last: String,
    game: Option<i64>,
    study: Option<i64>,
}

#[derive(Default)]
struct Stats {
    study_guesses: u32,
    study_misses: u32,
    misses: u32,
    last: String,
    wrong: BTreeMap<String, Substitutions>,
}

impl Stats {
    fn observe(&mut self, expected: &str, played: &str, event: Event) {
        // Games contributes verified departures only. Only Study observes
        // both hits and misses, so both parts of the rate use Study.
        if matches!(event.observation, Observation::Study(_)) {
            self.study_guesses += 1;
            self.study_misses += u32::from(expected != played);
        }
        if expected == played {
            return;
        }
        self.misses += 1;
        if self.last < event.day {
            self.last = event.day.clone();
        }
        let seen = self.wrong.entry(played.to_owned()).or_default();
        seen.count += 1;
        if seen.last < event.day {
            seen.last = event.day;
        }
        match event.observation {
            Observation::Game(ordinal) => seen.game = seen.game.max(Some(ordinal)),
            Observation::Study(receipt) => seen.study = seen.study.max(Some(receipt)),
        }
    }
}

struct Candidate {
    members: BTreeSet<String>,
    board: Board,
    chess: Chess,
    features: Fingerprint,
    stats: Stats,
}

impl Candidate {
    fn new(board: Board, members: BTreeSet<String>) -> Result<Self> {
        let chess = chess::strict_position(&board.fen)?;
        ensure!(
            chess::position_id(&chess) == board.position
                && chess::uci(chess::parse_move(&chess, &board.answer)?) == board.answer
        );
        Ok(Self {
            members,
            features: Fingerprint::of(&chess),
            board,
            chess,
            stats: Stats::default(),
        })
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    tier: u8,
    instances: Reverse<u32>,
    last: Reverse<String>,
    miss_rate: Reverse<u64>,
    distance: u32,
}
struct Ranked {
    rank: Rank,
    pair: Pair,
    evidence: String,
}

fn compare(a: &Candidate, b: &Candidate) -> Option<Ranked> {
    if a.board.answer == b.board.answer
        || a.board.position == b.board.position
        || a.chess.turn() != b.chess.turn()
    {
        return None;
    }
    let distance = a.features.distance(&b.features);
    if distance > MAX_DISTANCE {
        return None;
    }
    let ab = a.stats.wrong.get(&b.board.answer);
    let ba = b.stats.wrong.get(&a.board.answer);
    let tier = match (ab, ba) {
        (Some(_), Some(_)) => 1,
        (Some(_), _) | (_, Some(_)) => 2,
        _ if a.stats.misses.max(b.stats.misses) >= 2
            && chess::parse_move(&a.chess, &b.board.answer).is_ok()
            && chess::parse_move(&b.chess, &a.board.answer).is_ok() =>
        {
            3
        }
        _ => 4,
    };
    let mut boards = [a.board.clone(), b.board.clone()];
    boards[0].confused = ab.is_some();
    boards[1].confused = ba.is_some();
    let mut pair = Pair::new(chess::color_name(a.chess.turn()), boards);
    let events = [ab, ba].into_iter().flatten();
    let instances = events.clone().map(|e| e.count).sum();
    // Each source orders only its own events. The calendar day ranks
    // observations but cannot suppress a new substitution in either source.
    let game = events.clone().filter_map(|e| e.game).max();
    let study = events.clone().filter_map(|e| e.study).max();
    let evidence = if instances == 0 {
        String::new()
    } else {
        serde_json::json!([game, study]).to_string()
    };
    pair.evidence = evidence.clone();
    let last = events
        .map(|e| &e.last)
        .max()
        .unwrap_or_else(|| std::cmp::max(&a.stats.last, &b.stats.last))
        .clone();
    let miss_rate = u64::from(a.stats.study_misses + b.stats.study_misses) * 1_000_000
        / u64::from((a.stats.study_guesses + b.stats.study_guesses).max(1));
    Some(Ranked {
        rank: Rank {
            tier,
            instances: Reverse(instances),
            last: Reverse(last),
            miss_rate: Reverse(miss_rate),
            distance,
        },
        pair,
        evidence,
    })
}

#[derive(Clone, Serialize, PartialEq)]
struct Scope {
    rep: String,
    color: String,
    lines: i64,
    replies: i64,
    reset: i64,
}

#[derive(Clone, Serialize, PartialEq)]
struct Basis {
    authored: i64,
    introduced: i64,
    dataset: String,
    day: String,
    archive: String,
    games: i64,
    study: i64,
    scopes: Vec<Scope>,
}

fn basis(db: &Connection) -> Result<Basis> {
    let mut scopes = Vec::new();
    for color in ["white", "black"] {
        for rep in repertoires(db, color)? {
            scopes.push(Scope {
                lines: catalog::game_review_revision(db, &rep, color)?,
                replies: catalog::authored_reply_revision(db, &rep)?,
                reset: opening_learning_store::reset_revision(db, &rep)?,
                rep,
                color: color.into(),
            });
        }
    }
    Ok(Basis {
        authored: crate::opening_book::game_revision(db)?,
        introduced: opening_learning_store::introduction_frontier(db)?,
        dataset: db::dataset(db)?,
        day: Local::now().date_naive().to_string(),
        archive: games::coverage_archive_revision(db)?.to_string(),
        games: games::archive_end(db)?,
        study: opening_line::guess_high_water(db)?,
        scopes,
    })
}

impl Basis {
    fn key(&self) -> Result<String> {
        Ok(chess::id(&[&serde_json::to_string(self)?]))
    }
}

// Resumable, process-local observation pages. A restart reconstructs these
// from the immutable plays. Never replace the published generation mid-scan.
#[derive(Default)]
struct History {
    dataset: String,
    through: i64,
    study: Vec<opening_line::FirstGuess>,
    game_basis: String,
    linked: LinkedReplies,
    ordinal: i64,
    games: Vec<(String, String, String, Event)>,
}

impl History {
    fn capture(&mut self, db: &Connection, input: &Basis, stop: &dyn Fn() -> bool) -> Result<()> {
        let floor = (input.day.parse::<chrono::NaiveDate>()? - Days::new(89)).to_string();
        if self.dataset != input.dataset || self.through > input.study {
            *self = Self {
                dataset: input.dataset.clone(),
                ..Self::default()
            };
        }
        self.study
            .retain(|guess| guess.day >= floor && guess.day <= input.day);
        while self.through < input.study {
            ensure!(!stop(), crate::optional_read::Unavailable);
            let (next, guesses) =
                opening_line::first_guesses(db, self.through, input.study, &floor)?;
            ensure!(next > self.through && self.study.len() + guesses.len() <= 65_536);
            self.study
                .extend(guesses.into_iter().filter(|g| g.day <= input.day));
            self.through = next;
        }
        let key = chess::id(&[
            &input.authored.to_string(),
            &input.archive,
            &input.day,
            &serde_json::to_string(&input.scopes)?,
        ]);
        if self.game_basis == key && self.ordinal == input.games {
            return Ok(());
        }
        let (book, linked) = Book::capture_for_comparisons(db, stop)?;
        self.linked = linked;
        if self.game_basis != key || self.ordinal > input.games {
            self.games.clear();
            self.ordinal = 0;
            self.game_basis = key;
        }
        while self.ordinal < input.games {
            let page = games::archive_page(db, self.ordinal, input.games, 32)?;
            ensure!(!page.is_empty());
            for game in page {
                ensure!(!stop(), crate::optional_read::Unavailable);
                if let Some(day) =
                    games::pattern_day(db, &game.id)?.filter(|d| d >= &floor && d <= &input.day)
                {
                    let (mainline, learner) = games::book_game(db, &game.id)?;
                    if let Decision::Miss { target, played, .. } =
                        book.evaluate(&mainline, learner, stop)?
                    {
                        ensure!(self.games.len() < 65_536);
                        self.games.push((
                            target.position_id,
                            target.expected_uci,
                            played,
                            Event {
                                day,
                                observation: Observation::Game(game.ordinal),
                            },
                        ));
                    }
                }
                self.ordinal = game.ordinal;
            }
        }
        Ok(())
    }
}

const REPLY_LIMIT: usize = 16_384;

fn capture(
    db: &Connection,
    input: &Basis,
    history: &History,
    reply_limit: usize,
    stop: &dyn Fn() -> bool,
) -> Result<Vec<Candidate>> {
    let mut choices = BTreeMap::<String, Choice>::new();
    let mut issued = BTreeSet::new();
    let mut remaining = reply_limit;
    for scope in &input.scopes {
        ensure!(!stop(), crate::optional_read::Unavailable);
        let snapshot =
            repertoire_similarity::snapshot_with_limit(db, &scope.rep, &scope.color, remaining)?;
        for (fen, answer, version) in snapshot.authored_moves() {
            // Every decoded row counts, even if unintroduced, ambiguous
            // or absent from the issued-version set.
            remaining -= 1;
            ensure!(!stop(), crate::optional_read::Unavailable);
            let board = chess::strict_position(&fen)?;
            ensure!(chess::color_name(board.turn()) == scope.color);
            let position = chess::position_id(&board);
            let id = catalog::opening_card_id(&scope.rep, &position, &version);
            if let Some(epoch) = opening_catalog::reply_epoch(db, &id)? {
                issued.insert((id, epoch));
            }
            choices
                .entry(position.clone())
                .or_default()
                .offer(db, &scope.rep, &position, fen, answer, version)?;
        }
    }
    let mut positions = BTreeMap::new();
    for (key, choice) in choices {
        if let Some(candidate) = choice.finish(db, &key)?
            && history.linked.agrees(&key, &candidate.board.answer)
        {
            positions.insert(key, candidate);
        }
    }
    for g in &history.study {
        if let Some(c) = positions.get_mut(&g.position)
            && c.board.answer == g.expected
            && issued.contains(&(
                catalog::opening_card_id(&g.repertoire, &g.position, &g.version),
                g.epoch,
            ))
        {
            c.stats.observe(
                &g.expected,
                &g.played,
                Event {
                    day: g.day.clone(),
                    observation: Observation::Study(g.occurrence),
                },
            );
        }
    }
    for (position, expected, played, event) in &history.games {
        if let Some(c) = positions.get_mut(position)
            && &c.board.answer == expected
        {
            c.stats.observe(expected, played, event.clone());
        }
    }
    Ok(positions.into_values().collect())
}

fn rank(positions: &[Candidate], stop: &dyn Fn() -> bool) -> Result<Vec<Ranked>> {
    let mut ranked = Vec::new();
    for (i, a) in positions.iter().enumerate() {
        ensure!(!stop(), crate::optional_read::Unavailable);
        for b in &positions[..i] {
            if let Some(pair) = compare(a, b) {
                ensure!(
                    ranked.len() < 16_384,
                    "Contrast publication capacity exceeded"
                );
                ranked.push(pair);
            }
        }
    }
    ranked.sort_by(|a, b| a.rank.cmp(&b.rank).then_with(|| a.pair.id.cmp(&b.pair.id)));
    Ok(ranked)
}

fn write<T: Send + 'static>(
    writer: &writer::Writer,
    shutdown: &tokio::sync::watch::Receiver<bool>,
    deadline: Instant,
    work: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
) -> Result<T> {
    let deadline = deadline.min(Instant::now() + Duration::from_millis(500));
    writer.publish_optional(deadline, shutdown, |tx| work(tx))
}

fn turn(
    reply_limit: usize,
    db: &Connection,
    writer: &writer::Writer,
    history: &mut History,
    shutdown: &tokio::sync::watch::Receiver<bool>,
    deadline: Instant,
) -> Result<()> {
    let stop = || *shutdown.borrow() || Instant::now() >= deadline;
    let tx = db.unchecked_transaction()?;
    let input = basis(&tx)?;
    let key = input.key()?;
    let (current, prior): (i64, String) = tx.query_row(
        "SELECT generation,basis FROM contrast_head WHERE singleton=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if prior == key {
        return Ok(());
    }
    history.capture(&tx, &input, &stop)?;
    let positions = capture(&tx, &input, history, reply_limit, &stop)?;
    drop(tx);
    let pairs = rank(&positions, &stop)?;
    let expected = pairs.len();
    let members: BTreeMap<_, _> = positions
        .iter()
        .map(|p| (&p.board.position, &p.members))
        .collect();
    let mut counts = BTreeMap::<&str, usize>::new();
    let mut cross = Vec::new();
    for (index, row) in pairs.iter().enumerate() {
        ensure!(!stop(), crate::optional_read::Unavailable);
        let [a, b] = &row.pair.boards;
        for (from, to) in [(a, b), (b, a)] {
            for rep in members[&from.position].difference(members[&to.position]) {
                let count = counts.entry(rep).or_default();
                if *count < 24 {
                    *count += 1;
                    cross.push((
                        rep.clone(),
                        index + 1,
                        row.pair.id.clone(),
                        to.repertoire.clone(),
                    ));
                }
            }
        }
    }
    let generation = current + 1;
    let mut ordinal = 0i64;
    let mut pairs = pairs.into_iter().peekable();
    while pairs.peek().is_some() {
        ensure!(!stop(), crate::optional_read::Unavailable);
        let mut page = Vec::new();
        for row in pairs.by_ref().take(32) {
            ordinal += 1;
            let content = serde_json::to_string(&row.pair)?;
            page.push((ordinal, row, content));
        }
        write(writer, shutdown, deadline, move |db| {
            let mut insert = db.prepare_cached(
                "INSERT INTO contrast_pair(generation,id,rank,tier,color,a,b,content,evidence)
              VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            )?;
            for (rank, row, content) in page {
                let pair = row.pair;
                insert.execute(params![
                    generation,
                    pair.id,
                    rank,
                    row.rank.tier,
                    pair.color,
                    pair.boards[0].position,
                    pair.boards[1].position,
                    content,
                    row.evidence
                ])?;
            }
            Ok(())
        })?;
    }
    for page in cross.chunks(32) {
        ensure!(!stop(), crate::optional_read::Unavailable);
        let rows = page.to_vec();
        write(writer, shutdown, deadline, move |db| {
            let mut insert = db.prepare_cached(
                "INSERT INTO contrast_cross(generation,repertoire,rank,id,other)
                VALUES(?1,?2,?3,?4,?5)",
            )?;
            for (rep, rank, id, other) in rows {
                insert.execute((generation, rep, rank, id, other))?;
            }
            Ok(())
        })?;
    }
    write(writer, shutdown, deadline, move |db| {
        ensure!(basis(db)? == input, "Comparison basis changed");
        ensure!(db.execute("UPDATE contrast_head SET generation=?1,basis=?2,authored=?5,introduced=?6,day=?7 WHERE singleton=1 AND generation=?3
            AND (SELECT coalesce(max(rank),0) FROM contrast_pair WHERE generation=?1)=?4",
            params![generation,key,current,expected,input.authored,input.introduced,input.day])?==1);
        Ok(())
    })
}

fn reclaim(
    db: &Connection,
    writer: &writer::Writer,
    shutdown: &tokio::sync::watch::Receiver<bool>,
    deadline: Instant,
) -> Result<()> {
    for op in ["<", ">"] {
        // Reclaim the fan-out first to keep cascades bounded.
        let cross = format!(
            "SELECT generation,repertoire,rank FROM contrast_cross WHERE generation {op}
             (SELECT generation FROM contrast_head WHERE singleton=1) LIMIT 32"
        );
        while db.query_row(&format!("SELECT EXISTS({cross})"), [], |r| {
            r.get::<_, bool>(0)
        })? {
            ensure!(!*shutdown.borrow(), crate::optional_read::Unavailable);
            let delete = format!(
                "DELETE FROM contrast_cross WHERE (generation,repertoire,rank) IN ({cross})"
            );
            write(writer, shutdown, deadline, move |tx| Ok(tx.execute(&delete, [])?))?;
        }
        let sql = format!(
            "SELECT generation,id FROM contrast_pair WHERE generation {op}
                    (SELECT generation FROM contrast_head WHERE singleton=1) LIMIT 32"
        );
        while db.query_row(&format!("SELECT EXISTS({sql})"), [], |r| {
            r.get::<_, bool>(0)
        })? {
            ensure!(!*shutdown.borrow(), crate::optional_read::Unavailable);
            let delete = format!("DELETE FROM contrast_pair WHERE (generation,id) IN ({sql})");
            write(writer, shutdown, deadline, move |tx| Ok(tx.execute(&delete, [])?))?;
        }
    }
    Ok(())
}

fn recover_missing_head(
    db: &Connection,
    writer: &writer::Writer,
    shutdown: &tokio::sync::watch::Receiver<bool>,
    deadline: Instant,
) -> Result<()> {
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM contrast_head WHERE singleton=1)",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        // Published generations start at one. Generation zero fences all
        // old offers until bounded reclamation has cascaded to their rows.
        write(writer, shutdown, deadline, |tx| {
            tx.execute(
                "INSERT OR IGNORE INTO contrast_head(singleton,generation) VALUES(1,0)",
                [],
            )?;
            Ok(())
        })?;
    }
    Ok(())
}

fn worker_turn(
    path: &std::path::Path,
    writer: &writer::Writer,
    history: &mut History,
    project: fn(&Connection) -> Result<bool>,
    prepare: fn(&Connection, i64) -> Result<()>,
    shutdown: &tokio::sync::watch::Receiver<bool>,
    deadline: Instant,
) -> Result<()> {
    let cancelled = shutdown.clone();
    let work = db::Database::read_with_busy_timeout(path, Duration::ZERO).and_then(|db| {
        db.progress_handler(
            1000,
            Some(move || *cancelled.borrow() || Instant::now() >= deadline),
        );
        let work = recover_missing_head(&db, writer, shutdown, deadline)
            .and_then(|_| reclaim(&db, writer, shutdown, deadline))
            .and_then(|_| turn(REPLY_LIMIT, &db, writer, history, shutdown, deadline))
            .and_then(|_| reclaim(&db, writer, shutdown, deadline));
        db.progress_handler(0, None::<fn() -> bool>);
        work
    });
    // Queue projects the published head in its own writer turns. Neither
    // publication nor the separate priority update budget depends on its success.
    let projection_deadline = Instant::now() + Duration::from_secs(5);
    while !*shutdown.borrow() && Instant::now() < projection_deadline {
        match write(writer, shutdown, projection_deadline, project) {
            Ok(true) => break,
            Ok(false) => continue,
            Err(error) => {
                eprintln!("Contrast projection unavailable: {error:#}");
                break;
            }
        }
    }
    if !*shutdown.borrow() {
        let queue_deadline = Instant::now() + Duration::from_millis(500);
        if let Err(error) = write(writer, shutdown, queue_deadline, move |db| {
            prepare(db, chrono::Utc::now().timestamp())
        }) {
            eprintln!("Contrast priority unavailable: {error:#}");
        }
    }

    work
}

pub(crate) fn start(
    path: PathBuf,
    writer: writer::Writer,
    project: fn(&Connection) -> Result<bool>,
    prepare: fn(&Connection, i64) -> Result<()>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<thread::JoinHandle<()>> {
    let runtime = tokio::runtime::Handle::current();
    thread::Builder::new()
        .name("tempo-contrast".into())
        .spawn(move || {
            let _runtime = runtime.enter();
            let mut history = History::default();
            while !*shutdown.borrow() {
                let deadline = Instant::now() + Duration::from_secs(15);
                let work = worker_turn(
                    &path,
                    &writer,
                    &mut history,
                    project,
                    prepare,
                    &shutdown,
                    deadline,
                );
                if let Err(error) = work
                    && !*shutdown.borrow()
                {
                    eprintln!("Contrast preparation: {error:#}");
                }
                if runtime.block_on(async {
                    tokio::select! {
                        result=shutdown.changed()=>result.is_err(),
                        _=tokio::time::sleep(Duration::from_secs(30))=>false,
                    }
                }) {
                    break;
                }
            }
        })
}

#[cfg(test)]
pub(crate) async fn publish_without_labels(path: &std::path::Path) -> Result<()> {
    tests::publish_without_labels(path, History::default()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn optional_writer_shutdown_preserves_head() -> Result<()> {
        tokio::task::spawn_blocking(|| -> Result<()> {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("shutdown.sqlite");
            let db = db::Database::init(&path)?;
            let prior = db.query_row("SELECT generation FROM contrast_head", [], |r| {
                r.get::<_, i64>(0)
            })?;
            let shutdown = crate::writer::report_tests::cancel_on_write(&db, "contrast_head");
            let writer = crate::writer::Writer::start(db, None)?;
            let read = db::Database::read(&path)?;
            let deadline = Instant::now() + Duration::from_secs(2);
            let result = turn(
                REPLY_LIMIT,
                &read,
                &writer,
                &mut History::default(),
                &shutdown,
                deadline,
            );
            assert!(*shutdown.borrow());
            assert_eq!(
                read.query_row("SELECT generation FROM contrast_head", [], |r| r
                    .get::<_, i64>(0))?,
                prior
            );
            assert!(result.unwrap_err().is::<crate::writer::Unavailable>());
            Ok(())
        })
        .await?
    }

    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    fn save(db: &Connection, reply: &str, answer: &str) -> Result<()> {
        catalog::save_opening(
            db,
            &catalog::OpeningInput {
                name: reply.into(),
                color: "white".into(),
                start_at: 0,
                route: chess::Route {
                    fen: String::new(),
                    moves: ["e2e4", reply, answer].map(str::to_owned).to_vec(),
                },
            },
            None,
        )?;
        Ok(())
    }

    fn game(db: &Connection, moves: &str) -> Result<()> {
        game_on(db, moves, Local::now().date_naive())
    }

    fn game_on(db: &Connection, moves: &str, date: chrono::NaiveDate) -> Result<()> {
        let day = date.format("%Y.%m.%d");
        let text = format!(
            "[White \"Learner\"]\n[Black \"Opponent\"]\n[Date \"{day}\"]\n[Result \"1-0\"]\n\n{moves} 1-0"
        );
        let game = games::archive_game(chess::parse_pgn(&text, false, 1)?.remove(0)?, "Learner")?;
        let games::Acceptance::Added(id) = games::accept_game(db, &game)? else {
            anyhow::bail!("duplicate game");
        };
        games::record_import(db, &id, &game, games::ImportSource::Lichess)?;
        Ok(())
    }

    #[tokio::test]
    async fn contrast_aggregate_reply_budget_stops_before_overflow_decode() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("budget.sqlite");
        let db = db::Database::init(&path)?;
        save(&db, "e7e5", "g1f3")?;
        save(&db, "e7e6", "b1c3")?;
        db.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
            [],
        )?;
        let writer = writer::Writer::start(db::Database::open(&path)?, None)?;
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut history = History::default();
            let mut publish = |limit| {
                turn(
                    limit, &db, &writer, &mut history,
                    &writer.stopping(), Instant::now()+Duration::from_secs(5),
                )
            };
            // The fourth authored answer is outside the shared three-row
            // budget. Its malformed payload must never reach the decoder.
            db.execute_batch(
                "CREATE TEMP VIEW active_opening_position AS
                 SELECT repertoire_id,color,position_id,id,answer_version,
                 CASE WHEN row_number() OVER(ORDER BY repertoire_id,position_id)=4 THEN 'poison' ELSE answers END answers
                 FROM main.active_opening_position;"
            )?;
            let overflow = publish(3).unwrap_err();
            assert!(matches!(
                overflow.downcast_ref::<repertoire_similarity::Error>(),
                Some(repertoire_similarity::Error::WorkLimit)
            ), "{overflow:#}");
            let invalid = publish(4).unwrap_err();
            assert!(matches!(
                invalid.downcast_ref::<repertoire_similarity::Error>(),
                Some(repertoire_similarity::Error::InvalidSnapshot)
            ));
            let head = || db.query_row("SELECT generation FROM contrast_head",[],|r|r.get::<_,i64>(0));
            assert_eq!(head()?,0);
            assert_eq!(db.query_row("SELECT count(*) FROM contrast_pair",[],|r|r.get::<_,i64>(0))?,0);
            db.execute_batch("DROP VIEW temp.active_opening_position")?;
            publish(4)?;
            assert_eq!(head()?,1);
            writer.close();
            Ok(())
        }).await?
    }

    #[tokio::test]
    async fn redundant_membership_preserves_graduated_comparison() -> Result<()> {
        use crate::contrast_learning as learning;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("members.sqlite");
        let db = db::Database::init(&path)?;
        let duplicate = |name: &str| {
            catalog::save_opening(
                &db,
                &catalog::OpeningInput {
                    name: name.into(),
                    color: "white".into(),
                    start_at: 0,
                    route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 *")?.main,
                },
                None,
            )
        };
        let mut books = [duplicate("First")?, duplicate("Duplicate")?];
        books.sort();
        let [earlier, original] = books;
        assert_ne!(earlier, original);
        save(&db, "e7e6", "b1c3")?;
        // The duplicate e5 response has no unique correction owner. Only
        // the reverse substitution on e6 should contribute evidence.
        game(&db, "1. e4 e5 2. Nc3")?;
        game(&db, "1. e4 e6 2. Nf3")?;
        db.execute("INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening' AND repertoire_id<>?1",[&earlier])?;
        super::publish_without_labels(&path).await?;
        let current = || {
            db.query_row(
                "SELECT id FROM contrast_pair JOIN contrast_head USING(generation) WHERE tier=2",
                [],
                |r| r.get::<_, String>(0),
            )
        };
        let id = current()?;
        let pair = load(&db, &id)?.unwrap();
        exercise_daily(&path, &pair)?;
        assert_eq!(
            db.query_row("SELECT count(*) FROM contrast_binding", [], |r| r
                .get::<_, i64>(0))?,
            2
        );
        for clock in 1..5 {
            learning::assess(&db, &id, &pair.evidence, true, &basis(&db)?.day, clock)?;
        }
        db.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE repertoire_id=?1",
            [&earlier],
        )?;
        super::publish_without_labels(&path).await?;
        assert_eq!(current()?, id);
        let counts = || {
            db.query_row(
                "SELECT count(*),count(DISTINCT id) FROM contrast_cross JOIN contrast_head USING(generation)",
                [], |r| Ok((r.get::<_, usize>(0)?, r.get::<_, usize>(1)?)),
            )
        };
        assert_eq!(counts()?, (3, 1));
        db.execute("DELETE FROM contrast_head", [])?;
        // Controlled negative: without the durable preference the old
        // selector picks the earlier book and loses the graduated identity.
        db.execute_batch(
            "SAVEPOINT old_selector;
             DELETE FROM contrast_binding;
             INSERT INTO contrast_head(singleton,generation) VALUES(1,0);",
        )?;
        let [a, b] = &pair.boards;
        let wrong = manual(&db, "white", &a.position, &b.position)?.unwrap();
        assert_ne!(wrong.id, id);
        assert!(learning::read(&db, &wrong.id)?.is_none());
        db.execute_batch("ROLLBACK TO old_selector; RELEASE old_selector;")?;
        let writer = writer::Writer::start(db::Database::open(&path)?, None)?;
        let rebuild = path.clone();
        tokio::task::spawn_blocking(move || {
            let result = worker_turn(
                &rebuild,
                &writer,
                &mut History::default(),
                crate::contrast_queue::project,
                crate::contrast_queue::prepare,
                &writer.stopping(),
                Instant::now() + Duration::from_secs(5),
            );
            writer.close();
            result
        })
        .await??;
        assert_eq!(current()?, id);
        assert_eq!(counts()?, (3, 1));
        let recovered = load(&db, &id)?.unwrap();
        assert!(
            learning::active(&db, &id, &recovered.evidence)?
                .unwrap()
                .graduated()
        );
        assert_eq!(
            db.query_row(
                "SELECT kind FROM contrast_slot JOIN contrast_head USING(generation) WHERE id=?1",
                [&id],
                |r| r.get::<_, i64>(0)
            )?,
            3
        );
        db.execute(
            "DELETE FROM learning WHERE card_id IN (SELECT id FROM cards WHERE repertoire_id=?1)",
            [&earlier],
        )?;
        super::publish_without_labels(&path).await?;
        assert_eq!(current()?, id);
        assert_eq!(counts()?, (2, 1));
        assert!(
            learning::active(&db, &id, &pair.evidence)?
                .unwrap()
                .graduated()
        );
        db.execute(
            "DELETE FROM learning WHERE card_id IN (SELECT id FROM cards WHERE repertoire_id=?1)",
            [&original],
        )?;
        db.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE repertoire_id=?1",
            [&earlier],
        )?;
        super::publish_without_labels(&path).await?;
        assert_ne!(current()?, id);
        assert!(load(&db, &id)?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn same_day_membership_rebuilds_without_new_plays() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("membership.sqlite");
        let db = db::Database::init(&path)?;
        save(&db, "e7e5", "g1f3")?;
        save(&db, "e7e6", "b1c3")?;
        let writer = writer::Writer::start(db::Database::open(&path)?, None)?;
        let read = db::Database::read(&path)?;
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut history = History::default();
            let mut publish = || {
                turn(
                    REPLY_LIMIT,
                    &read,
                    &writer,
                    &mut history,
                    &writer.stopping(),
                    Instant::now() + Duration::from_secs(5),
                )
            };
            let generation = || {
                db.query_row("SELECT generation FROM contrast_head", [], |r| {
                    r.get::<_, i64>(0)
                })
            };
            publish()?;
            let first = generation()?;
            db.execute(
                "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
                [],
            )?;
            publish()?;
            assert_eq!(generation()?, first + 1);
            let id: String = db.query_row("SELECT id FROM contrast_pair", [], |r| r.get(0))?;
            let pair = load(&db, &id)?.unwrap();
            let a = &pair.boards[0];
            let card = catalog::opening_card_id(&a.repertoire, &a.position, &a.version);
            db.execute("UPDATE learning SET stability=2 WHERE card_id=?1", [&card])?;
            publish()?;
            assert_eq!(generation()?, first + 1);
            db.execute("UPDATE cards SET quarantined=1 WHERE id=?1", [&card])?;
            assert!(load(&db, &id)?.is_none());
            publish()?;
            assert_eq!(generation()?, first + 2);
            assert!(load(&db, &id)?.is_none());
            db.execute("UPDATE cards SET quarantined=0 WHERE id=?1", [&card])?;
            publish()?;
            assert_eq!(generation()?, first + 3);
            assert!(load(&db, &id)?.is_some());
            db.execute("DELETE FROM learning WHERE card_id=?1", [&card])?;
            assert!(load(&db, &id)?.is_none());
            publish()?;
            assert_eq!(generation()?, first + 4);
            writer.close();
            Ok(())
        })
        .await?
    }

    pub(super) async fn publish_without_labels(
        path: &std::path::Path,
        mut history: History,
    ) -> Result<()> {
        // The read snapshot and publication transaction must independently
        // succeed without permission to inspect repertoire presentation.
        let publication = db::Database::open(path)?;
        let read = db::Database::read(path)?;
        for connection in [&read, &publication] {
            connection.flush_prepared_statement_cache();
            connection.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
                AuthAction::Read {
                    table_name: "repertoire_choices",
                    column_name: "example_line" | "name_revision",
                    ..
                }
                | AuthAction::Read {
                    table_name:
                        "game_import_details" | "game_source_basis" | "opening_learning_revision",
                    ..
                }
                | AuthAction::Read {
                    table_name: "games",
                    column_name: "white" | "black" | "source_url" | "outcome",
                    ..
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
            assert!(catalog::repertoires_for_color(connection, "white", "").is_err());
            assert!(games::pattern_page(connection, 0, 1, 1).is_err());
        }
        let writer = writer::Writer::start(publication, None)?;
        tokio::task::spawn_blocking(move || {
            let result = turn(
                REPLY_LIMIT,
                &read,
                &writer,
                &mut history,
                &writer.stopping(),
                Instant::now() + Duration::from_secs(5),
            );
            writer.close();
            result
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn unreadable_opening_history_preserves_ranked_later_guess() -> Result<()> {
        use crate::{daily_store, queue_store, review, study::Next};
        use serde_json::json;
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("history.sqlite");
        let mut db = db::Database::init(&path)?;
        for (name, pgn) in [
            ("Tested", "1. e4 e5 2. Nf3 Nc6 3. Bc4"),
            ("Other", "1. e4 e5 2. Nf3 Nf6 3. d4"),
        ] {
            catalog::save_opening(
                &db,
                &catalog::OpeningInput {
                    name: name.into(),
                    color: "white".into(),
                    route: chess::parse_gap_pgn(pgn)?.main,
                    start_at: 0,
                },
                None,
            )?;
        }
        let now = chrono::Utc::now().timestamp();
        db.execute(
            "INSERT INTO learning SELECT id,5,3,?1,
             CASE WHEN json_extract(answers,'$[0]')='f1c4' THEN ?2 ELSE ?3 END
             FROM active_cards",
            (now - 86400, now - 1, now + 86400),
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        let next = Next {
            after: None,
            dataset: None,
        };
        let mut view = serde_json::to_value(review::next_at(&mut db, next, now)?.unwrap())?;
        let run = view["opening"]["run"].as_i64().unwrap();
        for action in [
            json!({"kind":"play","movement":"e2e4"}),
            json!({"kind":"advance"}),
            json!({"kind":"play","movement":"g1f3"}),
            json!({"kind":"advance"}),
            json!({"kind":"play","movement":"d2d4"}),
        ] {
            let input = serde_json::from_value(json!({
                "dataset":view["dataset"], "run":run,
                "revision":view["opening"]["revision"], "action":action,
            }))?;
            view = review::opening_command_at(&mut db, input, now)?["view"].clone();
        }
        assert_eq!(view["opening"]["feedback"]["rating"], "Again");
        let through = opening_line::guess_high_water(&db)?;
        let read = |after| -> Result<Vec<String>> {
            let (end, guesses) = opening_line::first_guesses(&db, after, through, "2000-01-01")?;
            assert_eq!(end, through);
            Ok(guesses.into_iter().map(|g| g.played).collect())
        };
        assert_eq!(read(0)?, ["e2e4", "g1f3", "d2d4"]);
        // The invalid Advance is both a page member and a prior receipt of
        // the middle decision. Reading after it still needs the prior check.
        db.execute(
            "UPDATE opening_session_receipt SET reply='{' WHERE run=?1 AND revision=1",
            [run],
        )?;
        assert_eq!(read(0)?, ["e2e4", "d2d4"]);
        assert_eq!(read(through - 3)?, ["d2d4"]);
        db.execute(
            "UPDATE opening_session_receipt SET reply=json_set(reply,'$.view.opening.index',-1)
                    WHERE run=?1 AND revision=2",
            [run],
        )?;
        assert_eq!(read(0)?, ["e2e4", "d2d4"]);
        // The persisted exercise column enforces json_valid. Model an
        // unreadable source without weakening its constraint.
        db.execute_batch(
            "CREATE TEMP VIEW opening_session_run AS
            SELECT id,day,'{' AS exercise FROM main.opening_session_run",
        )?;
        assert!(read(0)?.is_empty());
        db.execute_batch("DROP VIEW temp.opening_session_run")?;
        publish_without_labels(&path, History::default()).await?;
        let (id, tier) = db.query_row(
            "SELECT id,tier FROM contrast_pair ORDER BY rank LIMIT 1",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )?;
        assert_eq!(tier, 2);
        let pair = load(&db, &id)?.unwrap();
        assert!(pair.boards.iter().any(|b| b.answer == "f1c4" && b.confused));
        assert!(pair.boards.iter().any(|b| b.answer == "d2d4"));
        Ok(())
    }

    #[tokio::test]
    async fn linked_reply_invalidates_published_comparison_miss() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("linked.sqlite");
        let db = db::Database::init(&path)?;
        let save_line = |name: &str, moves: &str| {
            catalog::save_opening(
                &db,
                &catalog::OpeningInput {
                    name: name.into(),
                    color: "white".into(),
                    start_at: 0,
                    route: chess::parse_gap_pgn(moves)?.main,
                },
                None,
            )
        };
        let base = save_line("Italian", "1. e4 e5 2. Nf3 Nc6 3. Bc4 *")?;
        save_line("Petroff", "1. e4 e5 2. Nf3 Nf6 3. Bb5 *")?;
        db.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
            [],
        )?;
        game(&db, "1. e4 e5 2. Nf3 Nc6 3. Bb5")?;
        let mut history = History::default();
        history.capture(&db, &basis(&db)?, &|| false)?;
        assert_eq!(history.games.len(), 1);
        assert_eq!(history.games[0].2, "f1b5");
        super::publish_without_labels(&path).await?;
        let id: String = db.query_row("SELECT id FROM contrast_pair WHERE tier=2", [], |r| {
            r.get(0)
        })?;
        let published = load(&db, &id)?.unwrap();
        let italian = published
            .boards
            .iter()
            .find(|board| board.answer == "f1c4")
            .unwrap();
        assert!(italian.confused);
        db.execute(
            "INSERT INTO opening_variant(id,base,color,name) VALUES('ruy',?1,'white','Spanish')",
            [&base],
        )?;
        crate::opening_variants::insert_line(
            &db,
            "ruy",
            &crate::opening_variants::Line {
                route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bb5")?.main,
                start_at: 4,
                replaces: true,
            },
        )?;
        assert!(load(&db, &id)?.is_none());
        history.capture(&db, &basis(&db)?, &|| false)?;
        assert!(history.games.is_empty());
        assert!(!history.linked.agrees(&italian.position, &italian.answer));
        assert!(history.linked.agrees(&italian.position, "f1b5"));
        publish_without_labels(&path, history).await?;
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM contrast_pair JOIN contrast_head USING(generation)
             WHERE a=?1 OR b=?1 OR tier<4",
                [&italian.position],
                |r| r.get::<_, i64>(0),
            )?,
            0
        );
        assert!(load(&db, &id)?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn game_labels_do_not_invalidate_comparisons() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("labels.sqlite");
        let db = db::Database::init(&path)?;
        save(&db, "e7e5", "g1f3")?;
        save(&db, "e7e6", "b1c3")?;
        db.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
            [],
        )?;
        game(&db, "1. e4 e5 2. Nc3")?;
        super::publish_without_labels(&path).await?;
        let publication = || {
            db.query_row(
                "SELECT generation,tier FROM contrast_pair JOIN contrast_head USING(generation)",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
        };
        assert_eq!(publication()?, (1, 2));
        db.execute("UPDATE games SET black='Other opponent'", [])?;
        db.execute("DELETE FROM game_import_details", [])?;
        super::publish_without_labels(&path).await?;
        assert_eq!(publication()?, (1, 2));
        game(&db, "1. e4 e6 2. Nf3")?;
        super::publish_without_labels(&path).await?;
        assert_eq!(publication()?, (2, 1));
        Ok(())
    }

    #[tokio::test]
    async fn contrast_discovery_ranks_cross_repertoire_games_and_fences_ambiguity() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.sqlite");
        let db = db::Database::init(&path)?;
        save(&db, "e7e5", "g1f3")?;
        save(&db, "e7e6", "b1c3")?;
        game(&db, "1. e4 e5 2. Nc3")?;
        let mut history = History::default();
        let input = basis(&db)?;
        history.capture(&db, &input, &|| false)?;
        assert!(capture(&db, &input, &history, REPLY_LIMIT, &|| false)?.is_empty());
        db.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
            [],
        )?;
        let positions = capture(&db, &input, &history, REPLY_LIMIT, &|| false)?;
        let ranked = rank(&positions, &|| false)?;
        assert_eq!(ranked[0].rank.tier, 2);
        assert!(!ranked[0].evidence.is_empty());
        let pair = &ranked[0].pair;
        let [a, b] = &pair.boards;
        assert_ne!(a.repertoire, b.repertoire);
        // Game observations supply substitutions and recency but have no
        // exposure denominator. Pool first guesses across both boards.
        assert_eq!(ranked[0].rank.instances, Reverse(1));
        assert_eq!(ranked[0].rank.last.0, input.day);
        assert_eq!(ranked[0].rank.miss_rate, Reverse(0));
        for (occurrence, board, movement) in [(1, a, &a.answer), (2, b, &a.answer)] {
            history.study.push(opening_line::FirstGuess {
                occurrence,
                day: input.day.clone(),
                repertoire: board.repertoire.clone(),
                position: board.position.clone(),
                version: board.version.clone(),
                epoch: board.epoch,
                expected: board.answer.clone(),
                played: movement.clone(),
            });
        }
        let mixed = rank(
            &capture(&db, &input, &history, REPLY_LIMIT, &|| false)?,
            &|| false,
        )?;
        assert_eq!(mixed[0].rank.instances, Reverse(2));
        assert_eq!(mixed[0].rank.miss_rate, Reverse(500_000));
        history.study.clear();
        assert_eq!(
            manual(&db, "white", &b.position, &a.position)?.unwrap().id,
            pair.id
        );
        assert!(manual(&db, "white", &a.position, &a.position)?.is_none());
        game(&db, "1. e4 e6 2. Nf3")?;
        publish_without_labels(&path, history).await?;
        assert_eq!(
            db.query_row(
                "SELECT tier FROM contrast_pair WHERE id=?1",
                [&pair.id],
                |r| r.get::<_, i64>(0)
            )?,
            1
        );
        let fresh = db::Database::read(&path)?;
        fresh.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read {
                table_name:
                    "contrast_head"
                    | "contrast_pair"
                    | "daily_clock"
                    | "coverage_variant_revision"
                    | "opening_introduction_order"
                    | "cards"
                    | "opening_catalog_head"
                    | "opening_catalog_reply"
                    | "learning"
                    | "opening_introduction_resets",
                ..
            } => Authorization::Allow,
            AuthAction::Read { .. }
            | AuthAction::Insert { .. }
            | AuthAction::Update { .. }
            | AuthAction::Delete { .. } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        assert!(
            load(&fresh, &pair.id)?
                .unwrap()
                .boards
                .iter()
                .all(|board| board.confused)
        );
        // Negative probe: the same consumer's read capability rejects an
        // attempt to consult archive history in the interactive operation.
        assert!(games::archive_end(&fresh).is_err());
        assert!(load(&fresh, &pair.id)?.is_some());
        exercise_daily(&path, &load(&fresh, &pair.id)?.unwrap())?;
        let generation = || {
            db.query_row(
                "SELECT generation FROM contrast_head WHERE singleton=1",
                [],
                |r| r.get::<_, i64>(0),
            )
        };
        let prior = generation()?;
        save(&db, "e7e5", "d2d4")?;
        assert!(load(&fresh, &pair.id)?.is_none());
        publish_without_labels(&path, History::default()).await?;
        assert_eq!(generation()?, prior + 1);
        assert!(!db.query_row(
            "SELECT EXISTS(SELECT 1 FROM contrast_pair WHERE generation=?1 AND id=?2)",
            (generation()?, &pair.id),
            |r| r.get::<_, bool>(0)
        )?);
        assert!(manual(&db, "white", &a.position, &b.position)?.is_none());
        Ok(())
    }

    fn exercise_daily(path: &std::path::Path, pair: &Pair) -> Result<()> {
        use crate::{daily_store, opening_retry, queue_store, review, study::Next};
        use serde_json::json;
        let now = chrono::Utc::now().timestamp();
        let mut db = db::Database::open(path)?;
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        while !crate::contrast_queue::project(&db)? {}
        for i in 0..9 {
            opening_retry::completed(&db, &format!("other-{i}"))?;
        }
        crate::contrast_queue::prepare(&db, now)?;
        assert!(crate::contrast_queue::prepared(&db, now)?.is_none());
        opening_retry::completed(&db, "other-9")?;
        crate::contrast_queue::prepare(&db, now)?;
        // A real opening selection leaves its pass snapshot behind after
        // Queue releases the work. Only the live lease has priority.
        let opening = queue_store::select(&db, now)?.expect("prepared opening");
        assert_eq!(opening.kind, "opening");
        assert!(crate::contrast_queue::prepared(&db, now)?.is_none());
        queue_store::finish(&db, opening.work, true, now)?;
        assert_eq!(
            db.query_row("SELECT work FROM queue_opening_pass", [], |r| r
                .get::<_, i64>(0))?,
            opening.work
        );
        drop(db);
        let mut db = db::Database::open(path)?;
        db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read {
                table_name:
                    "queue_opening_pass"
                    | "games"
                    | "opening_session_receipt"
                    | "opening_pattern_evidence"
                    | "openings"
                    | "opening_catalog_line"
                    | "opening_learning_revision",
                ..
            }
            | AuthAction::Update {
                table_name: "learning" | "attempts" | "queue_issued",
                ..
            }
            | AuthAction::Insert {
                table_name: "learning" | "attempts" | "queue_issued",
            }
            | AuthAction::Delete {
                table_name: "learning" | "attempts" | "queue_issued",
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let next = || Next {
            after: None,
            dataset: None,
        };
        let first = serde_json::to_value(review::next_at(&mut db, next(), now)?)?;
        assert_eq!(first["activity_mode"], "contrast", "{first}");
        let protected = |db: &Connection| -> Result<()> {
            let positions = crate::study_disclosure::withheld_opening_positions(db)?;
            assert_eq!(positions.len(), 2);
            assert!(
                pair.boards
                    .iter()
                    .all(|board| positions.contains(&board.position))
            );
            Ok(())
        };
        protected(&db)?;
        let command = |side: usize| {
            let board = &first["contrast"]["boards"][side];
            assert!(board.get("answer").is_none());
            let answer = &pair
                .boards
                .iter()
                .find(|target| board["fen"] == target.fen)
                .unwrap()
                .answer;
            json!({"dataset":first["dataset"],"id":first["contrast"]["id"],"practice":false,"revision":side,"side":side,"movement":answer})
        };
        let locked = review::contrast_command(&mut db, (command(0), false))?;
        assert!(locked["contrast"].get("passed").is_none());
        assert!(crate::contrast_learning::read(&db, &pair.id)?.is_none());
        let resumed = serde_json::to_value(review::next_at(&mut db, next(), now)?)?;
        assert_eq!(resumed["contrast"], locked["contrast"]);
        protected(&db)?;
        // An accepted first guess survives loss of every disposable Queue row.
        db.execute_batch("DELETE FROM contrast_slot; DELETE FROM contrast_pace;")?;
        db.execute_batch(
            "CREATE TEMP TRIGGER require_old_lease BEFORE UPDATE ON contrast_attempt
            WHEN NOT EXISTS(SELECT 1 FROM contrast_pace)
            BEGIN SELECT RAISE(ABORT,'missing comparison lease'); END;",
        )?;
        let rejected = review::contrast_command(&mut db, (command(1), false)).unwrap_err();
        assert!(format!("{rejected:#}").contains("missing comparison lease"));
        assert!(crate::contrast_learning::read(&db, &pair.id)?.is_none());
        db.execute_batch("DROP TRIGGER require_old_lease;")?;
        let grade = review::contrast_command(&mut db, (command(1), false))?;
        assert!(crate::study_disclosure::withheld_opening_positions(&db)?.is_empty());
        assert_eq!(
            db.query_row(
                "SELECT evidence FROM contrast_learning WHERE id=?1",
                [&pair.id],
                |r| r.get::<_, String>(0)
            )?,
            pair.evidence
        );
        assert_eq!(grade["contrast"]["passed"], true);
        assert!(crate::contrast_learning::read(&db, &pair.id)?.is_some());
        let writes = db.total_changes();
        assert_eq!(
            review::contrast_command(&mut db, (command(1), false))?,
            grade
        );
        assert_eq!(db.total_changes(), writes);
        let finish = json!({"dataset":first["dataset"],"id":first["contrast"]["id"],"practice":false,"revision":2,"finish":true});
        review::contrast_command(&mut db, (finish, false))?;
        assert!(crate::contrast::current(&db)?.is_none());
        assert_eq!(opening_retry::completion_basis(&db)?, 10);
        Ok(())
    }

    #[tokio::test]
    async fn practice_again_reaches_daily_once_after_spacing() -> Result<()> {
        use crate::{contrast_queue, daily_store, opening_retry, queue_store, review, study::Next};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("practice.sqlite");
        let mut db = db::Database::init(&path)?;
        save(&db, "e7e5", "g1f3")?;
        save(&db, "e7e6", "b1c3")?;
        db.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
            [],
        )?;
        use serde_json::json;
        super::publish_without_labels(&path).await?;
        let now = chrono::Utc::now().timestamp();
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        while !contrast_queue::project(&db)? {}
        let (id, repertoire): (String, String) = db.query_row(
            "SELECT id,repertoire FROM contrast_cross JOIN contrast_head USING(generation) LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let pair = load(&db, &id)?.unwrap();
        let dataset = db::dataset(&db)?;
        let start = |db: &mut Connection, n: usize| -> Result<_> {
            Ok(review::contrast_command(db,(json!({
                "dataset":dataset, "request":format!("00000000-0000-4000-8000-{n:012}"),
                "address":{"contrast_id":id,"selection":{"dataset":dataset,"repertoire":repertoire,"color":"white"}}
            }),true))?["contrast"].clone())
        };
        let play = |view: &serde_json::Value, side: usize, wrong: bool| {
            let index = usize::from(view["boards"][side]["fen"] != pair.boards[0].fen);
            json!({"dataset":dataset,"id":view["id"],"practice":view["practice"],"revision":side,"side":side,
                "movement":pair.boards[if wrong {1-index} else {index}].answer})
        };
        let ready = |db: &Connection| -> Result<bool> {
            contrast_queue::prepare(db, now)?;
            Ok(contrast_queue::prepared(db, now)?.is_some())
        };
        let space = |db: &Connection| -> Result<()> {
            let (clock, spacing): (i64, i64) = db.query_row(
                "SELECT after_completion,spacing FROM contrast_learning WHERE id=?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(clock, opening_retry::completion_basis(db)?);
            assert!((3..=15).contains(&spacing));
            for i in 0..spacing {
                assert!(!ready(db)?);
                opening_retry::completed(db, &format!("other-{clock}-{i}"))?;
            }
            assert!(ready(db)?);
            Ok(())
        };
        for i in 0..10 {
            opening_retry::completed(&db, &format!("initial-{i}"))?;
        }
        assert!(!ready(&db)?);
        let manual = start(&mut db, 1)?;
        let first = review::contrast_command(&mut db, (play(&manual, 0, true), false))?;
        assert!(first["contrast"].get("passed").is_none());
        assert!(crate::contrast_learning::read(&db, &id)?.is_none());
        let miss = play(&manual, 1, false);
        db.execute_batch("CREATE TEMP TRIGGER reject_again BEFORE INSERT ON contrast_dirty BEGIN SELECT RAISE(ABORT,'reject Again'); END;")?;
        assert!(review::contrast_command(&mut db, (miss.clone(), false)).is_err());
        assert!(crate::contrast_learning::read(&db, &id)?.is_none());
        db.execute_batch("DROP TRIGGER reject_again")?;
        let failed = review::contrast_command(&mut db, (miss.clone(), false))?;
        assert_eq!(failed["contrast"]["phase"], "correction");
        space(&db)?;
        let successful = start(&mut db, 2)?;
        let writes = db.total_changes();
        for side in 0..2 {
            review::contrast_command(&mut db, (play(&successful, side, false), false))?;
        }
        assert_eq!(db.total_changes() - writes, 4); // Two progress updates and two receipts.
        assert!(contrast_queue::prepared(&db, now)?.is_some());
        let give_up = |view: &serde_json::Value| json!({"dataset":dataset,"id":view["id"],"practice":true,"revision":0,"surrender":true});
        let again = give_up(&start(&mut db, 3)?);
        review::contrast_command(&mut db, (again, false))?;
        space(&db)?; // The old prepared offer must not bypass the new gap.
        let pending = give_up(&start(&mut db, 4)?);
        let daily = serde_json::to_value(review::next_at(
            &mut db,
            Next {
                after: None,
                dataset: None,
            },
            now,
        )?)?;
        assert_eq!(daily["activity_mode"], "contrast");
        assert!(
            review::contrast_command(&mut db, (pending.clone(), false))
                .unwrap_err()
                .is::<crate::contrast::Withheld>()
        );
        for side in 0..2 {
            review::contrast_command(&mut db, (play(&daily["contrast"], side, false), false))?;
        }
        review::contrast_command(&mut db, (pending, false))?;
        let finish = json!({"dataset":dataset,"id":daily["contrast"]["id"],"practice":false,"revision":2,"finish":true});
        review::contrast_command(&mut db, (finish, false))?;
        let writes = db.total_changes();
        assert_eq!(review::contrast_command(&mut db, (miss, false))?, failed);
        assert_eq!(db.total_changes(), writes);
        assert!(crate::contrast_learning::read(&db, &id)?.unwrap().retry());
        Ok(())
    }

    #[tokio::test]
    async fn missing_pace_retires_prepared_comparison() -> Result<()> {
        use crate::{contrast_queue, daily_store, opening_retry, queue_store, review, study::Next};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("pace.sqlite");
        let mut db = db::Database::init(&path)?;
        save(&db, "e7e5", "g1f3")?;
        save(&db, "e7e6", "b1c3")?;
        db.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
            [],
        )?;
        game(&db, "1. e4 e5 2. Nc3")?;
        super::publish_without_labels(&path).await?;
        let now = chrono::Utc::now().timestamp();
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        while !contrast_queue::project(&db)? {}
        for i in 0..10 {
            opening_retry::completed(&db, &format!("other-{i}"))?;
        }
        contrast_queue::prepare(&db, now)?;
        assert!(contrast_queue::prepared(&db, now)?.is_some());
        db.execute_batch(
            "CREATE TEMP TABLE saved AS SELECT * FROM contrast_offer;
             DELETE FROM contrast_pace;",
        )?;
        let tx = db.transaction()?;
        contrast_queue::prepare(&tx, now)?;
        tx.commit()?;
        assert!(contrast_queue::prepared(&db, now)?.is_none());
        // Reintroduce the stale offer to test each lease fence independently.
        db.execute_batch("INSERT INTO contrast_offer SELECT * FROM saved;")?;
        let tx = db.transaction()?;
        tx.execute("UPDATE contrast_pace SET introduced=0", [])?;
        let offer = contrast_queue::prepared(&tx, now)?.unwrap();
        assert!(contrast_queue::lease(&tx, offer).is_err());
        tx.rollback()?;
        for i in 10..20 {
            opening_retry::completed(&db, &format!("other-{i}"))?;
        }
        let next = Next {
            after: None,
            dataset: None,
        };
        let view = serde_json::to_value(review::next_at(&mut db, next, now)?)?;
        assert_ne!(view["activity_mode"], "contrast");
        assert!(crate::contrast::current(&db)?.is_none());
        assert_eq!(
            db.query_row("SELECT introduced FROM contrast_pace", [], |r| r
                .get::<_, i64>(0))?,
            5
        );
        Ok(())
    }

    #[tokio::test]
    async fn worker_recovers_missing_head_without_learning_changes() -> Result<()> {
        use crate::{contrast_learning, contrast_queue};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("recover.sqlite");
        let db = db::Database::init(&path)?;
        save(&db, "e7e5", "g1f3")?;
        save(&db, "e7e6", "b1c3")?;
        db.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
            [],
        )?;
        game(&db, "1. e4 e5 2. Nc3")?;
        super::publish_without_labels(&path).await?;
        while !crate::contrast_queue::project(&db)? {}
        let id: String = db.query_row("SELECT id FROM contrast_pair WHERE tier=2", [], |r| {
            r.get(0)
        })?;
        let now = chrono::Utc::now().timestamp();
        for i in 0..10 {
            crate::opening_retry::completed(&db, &format!("other-{i}"))?;
        }
        contrast_queue::prepare(&db, now)?;
        let offers = || {
            db.query_row("SELECT count(*) FROM contrast_offer", [], |r| {
                r.get::<_, usize>(0)
            })
        };
        assert_eq!(offers()?, 1);
        let pair = load(&db, &id)?.unwrap();
        contrast_learning::assess(
            &db,
            &id,
            &pair.evidence,
            true,
            &crate::learning::day_at(now)?,
            10,
        )?;
        let due = contrast_learning::read(&db, &id)?.unwrap().due;
        let writer_db = db::Database::open(&path)?;
        writer_db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Update {
                table_name: "learning" | "contrast_learning",
                ..
            }
            | AuthAction::Insert {
                table_name: "learning" | "contrast_learning",
            }
            | AuthAction::Delete {
                table_name: "learning" | "contrast_learning",
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let writer = writer::Writer::start(writer_db, None)?;
        db.execute("DELETE FROM contrast_head", [])?;
        assert!(load(&db, &id)?.is_none());
        tokio::task::spawn_blocking(move || {
            let result = worker_turn(
                &path,
                &writer,
                &mut History::default(),
                contrast_queue::project,
                contrast_queue::prepare,
                &writer.stopping(),
                Instant::now() + Duration::from_secs(5),
            );
            writer.close();
            result
        })
        .await??;
        assert!(load(&db, &id)?.is_some());
        assert_eq!(offers()?, 0);
        assert_eq!(contrast_learning::read(&db, &id)?.unwrap().due, due);
        Ok(())
    }

    #[tokio::test]
    async fn expired_substitution_blocks_only_new_comparisons() -> Result<()> {
        use crate::{contrast_learning, contrast_queue, learning};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("expired.sqlite");
        let db = db::Database::init(&path)?;
        save(&db, "e7e5", "g1f3")?;
        save(&db, "e7e6", "b1c3")?;
        db.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
            [],
        )?;
        let now = chrono::Utc::now().timestamp();
        let today = learning::day_at(now)?;
        let (tomorrow, day) = learning::next_study_day(now)?;
        game_on(
            &db,
            "1. e4 e5 2. Nc3",
            today.parse::<chrono::NaiveDate>()? - Days::new(89),
        )?;
        super::publish_without_labels(&path).await?;
        while !crate::contrast_queue::project(&db)? {}
        let id: String = db.query_row("SELECT id FROM contrast_pair WHERE tier=2", [], |r| {
            r.get(0)
        })?;
        let pair = load(&db, &id)?.unwrap();
        for i in 0..10 {
            crate::opening_retry::completed(&db, &format!("other-{i}"))?;
        }
        contrast_queue::prepare(&db, now)?;
        let offer = || {
            db.query_row(
                "SELECT day,is_new FROM contrast_offer WHERE id=?1",
                [&id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
            )
            .optional()
        };
        assert_eq!(offer()?, Some((today.clone(), true)));
        // The substitution drops outside the 90-day window at midnight.
        // A timed-out refresh must not roll yesterday's new offer forward.
        game(&db, "1. e4 e5 2. d4")?;
        let writer = writer::Writer::start(db::Database::open(&path)?, None)?;
        tokio::task::spawn_blocking(move || -> Result<()> {
            let result = worker_turn(
                &path,
                &writer,
                &mut History::default(),
                contrast_queue::project,
                |db, now| contrast_queue::prepare(db, learning::next_study_day(now)?.0),
                &writer.stopping(),
                Instant::now(),
            );
            writer.close();
            assert!(result.is_err());
            Ok(())
        })
        .await??;
        assert_ne!(offer()?, Some((day.clone(), true)));
        assert!(contrast_queue::prepared(&db, tomorrow)?.is_none());
        assert!(load(&db, &id)?.is_some());
        contrast_learning::assess(&db, &id, &pair.evidence, true, &today, 10)?;
        contrast_queue::invalidate(&db, &id)?;
        contrast_queue::prepare(&db, tomorrow)?;
        assert_eq!(offer()?, Some((day, false)));
        assert_eq!(
            db.query_row("SELECT count(*) FROM contrast_dirty", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn manual_publication_survives_rejected_queue_projection() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("priority.sqlite");
        let mut db = db::Database::init(&path)?;
        save(&db, "e7e5", "g1f3")?;
        save(&db, "e7e6", "b1c3")?;
        db.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
            [],
        )?;
        game(&db, "1. e4 e5 2. Nc3")?;
        for i in 0..10 {
            crate::opening_retry::completed(&db, &format!("other-{i}"))?;
        }
        db.execute_batch("CREATE TRIGGER reject_slot BEFORE INSERT ON contrast_slot BEGIN SELECT RAISE(ABORT,'rejected comparison slot'); END;")?;
        let writer = writer::Writer::start(db::Database::open(&path)?, None)?;
        tokio::task::spawn_blocking(move || -> Result<()> {
            let shutdown = writer.stopping();
            let mut history = History::default();
            let mut cycle = |deadline| {
                worker_turn(
                    &path,
                    &writer,
                    &mut history,
                    crate::contrast_queue::project,
                    crate::contrast_queue::prepare,
                    &shutdown,
                    deadline,
                )
            };
            cycle(Instant::now() + Duration::from_secs(5))?;
            let (generation, id, repertoire): (i64, String, String) = db.query_row(
                "SELECT generation,id,repertoire FROM contrast_cross
                 JOIN contrast_head USING(generation) LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            assert_eq!(
                db.query_row("SELECT count(*) FROM contrast_offer", [], |r| r
                    .get::<_, i64>(0))?,
                0
            );
            let dataset = db::dataset(&db)?;
            let input = serde_json::json!({
                "dataset": dataset,
                "request": "00000000-0000-4000-8000-000000000001",
                "address": {
                    "contrast_id": id,
                    "selection": {"dataset": dataset, "repertoire": repertoire, "color": "white"}
                }
            });
            db.flush_prepared_statement_cache();
            db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
                AuthAction::Read {
                    table_name: "opening_learning_revision",
                    ..
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
            let answer = crate::review::contrast_command(&mut db, (input, true))?;
            assert!(answer["contrast"]["id"].as_i64().unwrap() > 0);
            assert_eq!(answer["contrast"]["practice"], true);
            db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
            db.execute_batch("DROP TRIGGER reject_slot")?;
            // Even a failed discovery can resume Queue work on this same publication.
            game(&db, "1. e4 e6 2. Nf3")?;
            assert!(cycle(Instant::now()).is_err());
            writer.close();
            let recovered: (i64, String) =
                db.query_row("SELECT generation,id FROM contrast_offer", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?;
            assert_eq!(recovered, (generation, id));
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn contrast_regression_timeout_still_prepares_existing_pair() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("priority.sqlite");
        let db = db::Database::init(&path)?;
        save(&db, "e7e5", "g1f3")?;
        save(&db, "e7e6", "b1c3")?;
        db.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
            [],
        )?;
        game(&db, "1. e4 e5 2. Nc3")?;
        let writer = writer::Writer::start(db::Database::open(&path)?, None)?;
        tokio::task::spawn_blocking(move || -> Result<()> {
            let shutdown = writer.stopping();
            let mut history = History::default();
            let mut cycle = |deadline| {
                worker_turn(
                    &path,
                    &writer,
                    &mut history,
                    crate::contrast_queue::project,
                    crate::contrast_queue::prepare,
                    &shutdown,
                    deadline,
                )
            };
            cycle(Instant::now() + Duration::from_secs(5))?;
            let id: String =
                db.query_row("SELECT id FROM contrast_pair WHERE tier=2", [], |r| {
                    r.get(0)
                })?;
            for i in 0..10 {
                crate::opening_retry::completed(&db, &format!("other-{i}"))?;
            }
            db.execute("INSERT INTO contrast_dirty VALUES(?1)", [&id])?;
            game(&db, "1. e4 e6 2. Nf3")?;
            assert!(cycle(Instant::now()).is_err());
            writer.close();
            assert_eq!(
                db.query_row("SELECT count(*) FROM contrast_dirty", [], |r| r
                    .get::<_, usize>(0))?,
                0
            );
            assert_eq!(
                db.query_row("SELECT id FROM contrast_offer", [], |r| r
                    .get::<_, String>(0))?,
                id
            );
            Ok(())
        })
        .await?
    }

    #[test]
    fn contrast_regression_graduated_pair_reopens_for_same_day_game() -> Result<()> {
        use crate::contrast_learning as learning;
        let dir = tempfile::tempdir()?;
        let db = db::Database::init(&dir.path().join("graduate.sqlite"))?;
        save(&db, "e7e5", "g1f3")?;
        save(&db, "e7e6", "b1c3")?;
        db.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
            [],
        )?;
        let mut history = History::default();
        let current = || basis(&db);
        let published = |history: &History| -> Result<Pair> {
            Ok(rank(
                &capture(&db, &current()?, history, REPLY_LIMIT, &|| false)?,
                &|| false,
            )?
            .remove(0)
            .pair)
        };
        let initial = published(&history)?;
        let a = initial.boards.iter().find(|b| b.answer == "g1f3").unwrap();
        let day = current()?.day;
        history.study.push(opening_line::FirstGuess {
            occurrence: 100,
            day: day.clone(),
            repertoire: a.repertoire.clone(),
            position: a.position.clone(),
            version: a.version.clone(),
            epoch: a.epoch,
            expected: a.answer.clone(),
            played: "b1c3".into(),
        });
        let first = published(&history)?;
        for clock in 0..5 {
            learning::assess(&db, &first.id, &first.evidence, true, &day, clock)?;
        }
        assert!(
            learning::active(&db, &first.id, &first.evidence)?
                .unwrap()
                .graduated()
        );
        game(&db, "1. e4 e5 2. Nc3")?;
        let mut archive = History::default();
        archive.capture(&db, &current()?, &|| false)?;
        history.games = archive.games;
        let both = published(&history)?;
        assert_eq!(first.id, both.id);
        assert!(learning::active(&db, &both.id, &both.evidence)?.is_none());
        for clock in 5..10 {
            learning::assess(&db, &both.id, &both.evidence, true, &day, clock)?;
        }
        history.study.clear();
        let expired = published(&history)?;
        assert!(
            learning::active(&db, &expired.id, &expired.evidence)?
                .unwrap()
                .graduated()
        );
        Ok(())
    }

    #[test]
    fn frequent_misses_require_mutual_legality_and_exact_versions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = db::Database::init(&dir.path().join("test.sqlite"))?;
        save(&db, "e7e5", "g1f3")?;
        save(&db, "e7e6", "b1c3")?;
        db.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
            [],
        )?;
        let input = basis(&db)?;
        let mut history = History::default();
        let initial = capture(&db, &input, &history, REPLY_LIMIT, &|| false)?;
        let pair = rank(&initial, &|| false)?.remove(0);
        assert_eq!(pair.rank.tier, 4);
        let a = &pair.pair.boards[0];
        for occurrence in 1..=2 {
            history.study.push(opening_line::FirstGuess {
                occurrence,
                day: input.day.clone(),
                repertoire: a.repertoire.clone(),
                position: a.position.clone(),
                version: "old".into(),
                epoch: a.epoch,
                expected: a.answer.clone(),
                played: "d2d4".into(),
            });
        }
        assert_eq!(
            rank(
                &capture(&db, &input, &history, REPLY_LIMIT, &|| false)?,
                &|| false
            )?[0]
                .rank
                .tier,
            4
        );
        for g in &mut history.study {
            g.version = a.version.clone();
        }
        let mut positions = capture(&db, &input, &history, REPLY_LIMIT, &|| false)?;
        assert_eq!(rank(&positions, &|| false)?[0].rank.tier, 3);
        let b = positions
            .iter_mut()
            .find(|p| p.board.position != a.position && p.board.answer != "e2e4")
            .unwrap();
        b.board.answer = "e4e6".into();
        assert_eq!(rank(&positions, &|| false)?[0].rank.tier, 4);
        Ok(())
    }
}
