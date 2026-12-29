mod encounters;
pub(crate) mod trends;
pub(crate) use encounters::{DatedMainlines, MainlineBudget};
pub(crate) mod better_captures;
pub(crate) mod fork_review;
pub(crate) mod missed_tactics;
pub(crate) mod miss_counts;
pub(crate) mod report_positions;
use crate::{
    chess::{self, Pgn, Route},
    game_ir::Mainline,
};
use anyhow::{Context, Result, ensure};
use chrono::{NaiveDate, NaiveTime};
use pgn_reader::{
    Outcome,
    shakmaty::{Color, KnownOutcome},
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

/// Publish one accepted archive review fact under the qualification transaction.
pub(crate) fn publish_fork_review(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    piece: chess::forks::ForkPiece,
    movement: &str,
) -> Result<()> {
    use chess::forks::ForkPiece;
    let piece = match piece {
        ForkPiece::Knight => "knight",
        ForkPiece::Rook => "rook",
        ForkPiece::Pawn => "pawn",
        ForkPiece::Bishop => "bishop",
        ForkPiece::Queen => "queen",
        ForkPiece::King => "king",
    };
    tx.execute(
        "INSERT INTO game_fork_review(game_id,ply,piece,movement) VALUES (?1,?2,?3,?4)",
        params![game, ply, piece, movement],
    )?;
    Ok(())
}

/// Publish an accepted replay hint under the caller's qualification transaction.
pub(crate) fn publish_better_capture(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    movement: &str,
) -> Result<()> {
    tx.execute(
        "INSERT INTO game_better_captures(game_id,ply,movement) VALUES (?1,?2,?3)",
        params![game, ply, movement],
    )?;
    Ok(())
}

pub(crate) fn reconcile_material_review(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    fork: Option<(chess::forks::ForkPiece, &str)>,
    capture: Option<&str>,
) -> Result<()> {
    tx.execute("DELETE FROM game_fork_review WHERE game_id=?1 AND ply=?2", params![game, ply])?;
    tx.execute("DELETE FROM game_better_captures WHERE game_id=?1 AND ply=?2", params![game, ply])?;
    if let Some((piece, movement)) = fork {
        publish_fork_review(tx, game, ply, piece, movement)?;
    }
    if let Some(movement) = capture {
        publish_better_capture(tx, game, ply, movement)?;
    }
    Ok(())
}

pub(crate) fn record_capture(
    db: &Connection,
    game: &str,
    detector_version: i64,
    capture: &crate::scanner::CaptureFinding,
) -> Result<usize> {
    Ok(db.execute(
        "INSERT OR IGNORE INTO missed_captures
           (game_id,ply,position_id,played_move,captures,fen,detector_version)
         VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![
            game,
            capture.ply,
            capture.position,
            capture.played,
            serde_json::to_string(&capture.captures)?,
            capture.fen,
            detector_version
        ],
    )?)
}

/// An addressed archived game. The chess payload is identical for every importer.
pub struct Game {
    pub id: String,
    pub mainline: Mainline,
    pub learner: Color,
    players: [String; 2],
    occurrence: Occurrence,
    pub outcome: Outcome,
}

/// Source links and display facts are retained alongside the authoritative game.
pub struct Candidate {
    learner_rating: Option<u16>,
    time_control: Option<(u32, u32)>,
    pub game: Game,
    source_url: Option<String>,
    played_on: Option<String>,
}

#[derive(Serialize)]
pub struct Replay {
    dataset: String,
    id: String,
    white: String,
    black: String,
    learner_color: &'static str,
    route: Route,
    source_url: Option<String>,
    played_on: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Occurrence([Option<String>; 4]);

impl Occurrence {
    const SHAPES: u8 = 16;

    fn from_pgn(pgn: &Pgn) -> Self {
        let date = |tag: &str| {
            NaiveDate::parse_from_str(pgn.tags.get(tag)?.trim(), "%Y.%m.%d")
                .ok()
                .map(|day| day.to_string())
        };
        let utc = date("UTCDate");
        let utc_time = utc.as_ref().and_then(|_| {
            NaiveTime::parse_from_str(pgn.tags.get("UTCTime")?.trim(), "%H:%M:%S")
                .ok()
                .map(|time| time.format("%H:%M:%S").to_string())
        });
        let round = pgn.tags.get("Round").and_then(|value| {
            let name = value.split_whitespace().collect::<Vec<_>>().join(" ");
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "" | "?" | "-" | "*" | "n/a" | "unknown"
            ) {
                return None;
            }
            if name
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()))
            {
                return Some(
                    name.split('.')
                        .map(|part| {
                            let number = part.trim_start_matches('0');
                            if number.is_empty() { "0" } else { number }
                        })
                        .collect::<Vec<_>>()
                        .join("."),
                );
            }
            Some(name.to_ascii_lowercase())
        });
        Self([utc, utc_time, date("Date"), round])
    }

    fn shape(&self) -> u8 {
        self.0.iter().enumerate().fold(0, |shape, (i, fact)| {
            shape | (u8::from(fact.is_some()) << i)
        })
    }

    fn key(&self, projection: u8) -> Result<String> {
        Ok(serde_json::to_string(&std::array::from_fn::<_, 4, _>(
            |index| {
                if projection & (1 << index) == 0 {
                    None
                } else {
                    self.0[index].as_deref()
                }
            },
        ))?)
    }

    fn merge(&self, extra: &Self) -> Self {
        Self(std::array::from_fn(|i| {
            self.0[i].as_ref().or(extra.0[i].as_ref()).cloned()
        }))
    }
}

impl Game {
    fn fingerprint(&self, payload: &[u8]) -> String {
        // The mainline encoding is versioned, but archive equivalence uses the
        // V1 canonical bytes, independent of which provider supplied the game.
        let white = self.players[0].trim().to_ascii_lowercase();
        let black = self.players[1].trim().to_ascii_lowercase();
        let moves = blake3::hash(payload).to_hex();
        chess::id(&[
            "game-fingerprint-v1",
            &white,
            &black,
            chess::color_name(self.learner),
            moves.as_str(),
        ])
    }
}

pub const ARCHIVE_RESUME_PAGE: u8 = 64;

pub struct ArchiveGame {
    pub ordinal: i64,
    pub id: String,
}

pub fn archive_end(db: &Connection) -> Result<i64> {
    Ok(
        db.query_row("SELECT coalesce(max(ordinal),0) FROM games", [], |row| {
            row.get(0)
        })?,
    )
}

pub fn archive_page(
    db: &Connection,
    after: i64,
    through: i64,
    limit: u8,
) -> Result<Vec<ArchiveGame>> {
    ensure!(
        (1..=ARCHIVE_RESUME_PAGE).contains(&limit),
        "invalid archive page size"
    );
    let mut query = db.prepare_cached(
        "SELECT ordinal,id FROM games
             WHERE ordinal>?1 AND ordinal<=?2 ORDER BY ordinal LIMIT ?3",
    )?;
    let rows = query.query_map(params![after, through, limit], |row| {
        Ok(ArchiveGame {
            ordinal: row.get(0)?,
            id: row.get(1)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn archive_ordinal(db: &Connection, id: &str) -> Result<i64> {
    Ok(db.query_row("SELECT ordinal FROM games WHERE id=?1", [id], |row| row.get(0))?)
}

pub fn archive_game(pgn: Pgn, username: &str) -> Result<Candidate> {
    ensure!(pgn.finished, "the game is unfinished");
    let white = pgn.tags.get("White").cloned().unwrap_or_default();
    let black = pgn.tags.get("Black").cloned().unwrap_or_default();
    let plays_white = white.trim().eq_ignore_ascii_case(username);
    let plays_black = black.trim().eq_ignore_ascii_case(username);
    ensure!(
        plays_white != plays_black,
        "the learner must match exactly one player"
    );
    let header = pgn
        .tags
        .get("Result")
        .and_then(|value| value.parse::<KnownOutcome>().ok());
    let terminal = pgn.terminal_outcome.and_then(Outcome::known);
    ensure!(
        terminal.zip(header).is_none_or(|(a, b)| a == b),
        "conflicting game results"
    );
    let outcome = terminal.or(header).context("the game is unfinished")?;
    let source_url = pgn
        .tags
        .get("Link")
        .or_else(|| pgn.tags.get("Site"))
        .filter(|url| {
            url.starts_with("https://lichess.org/")
                || url.starts_with("https://www.chess.com/")
                || url.starts_with("https://chess.com/")
        })
        .cloned();
    let played_on = pgn
        .tags
        .get("UTCDate")
        .or_else(|| pgn.tags.get("Date"))
        .cloned();
    let learner_rating = pgn
        .tags
        .get(if plays_white { "WhiteElo" } else { "BlackElo" })
        .and_then(|value| value.parse().ok())
        .filter(|rating| (1..4000).contains(rating));
    let time_control = pgn.tags.get("TimeControl").and_then(|value| {
        let (base, increment) = value.split_once('+').unwrap_or((value.as_str(), "0"));
        let base: u32 = base.parse().ok()?;
        let increment = increment.parse().ok()?;
        (base <= 86400 && increment <= 3600 && (base > 0 || increment > 0))
            .then_some((base, increment))
    });
    Ok(Candidate {
        learner_rating,
        time_control,
        game: Game {
            id: format!("{:032x}", rand::random::<u128>()),
            mainline: Mainline::validate(&pgn.main)?,
            learner: if plays_white {
                Color::White
            } else {
                Color::Black
            },
            players: [white, black],
            occurrence: Occurrence::from_pgn(&pgn),
            outcome: Outcome::Known(outcome),
        },
        source_url,
        played_on,
    })
}

fn color(value: &str) -> Result<Color> {
    match value {
        "white" => Ok(Color::White),
        "black" => Ok(Color::Black),
        _ => anyhow::bail!("invalid archived learner side"),
    }
}

type StoredGame = (String, String, String, String, Vec<u8>, String, String);
const FIELDS: &str = "id,white,black,learner_color,game_ir,occurrence,outcome";

fn stored(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredGame> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
    ))
}

fn decode(row: StoredGame) -> Result<Game> {
    let (id, white, black, learner, ir, occurrence, outcome) = row;
    Ok(Game {
        id,
        mainline: Mainline::decode(&ir)?,
        learner: color(&learner)?,
        players: [white, black],
        occurrence: serde_json::from_str(&occurrence)?,
        outcome: outcome.parse()?,
    })
}

const DISPLAY_FIELDS: &str = "CASE WHEN length(CAST(source_url AS BLOB))<=2048 THEN source_url END,
    substr(played_on,1,64)";
const BROWSE_FIELDS: &str = "id,substr(white,1,256),substr(black,1,256),learner_color,game_ir";
type StoredReplay = (
    String,
    String,
    String,
    String,
    Vec<u8>,
    Option<String>,
    Option<String>,
);

fn stored_replay(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredReplay> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
    ))
}

fn decode_replay(row: StoredReplay, dataset: String) -> Result<Replay> {
    let (id, white, black, learner, ir, source_url, played_on) = row;
    Ok(Replay {
        dataset,
        id,
        white,
        black,
        learner_color: chess::color_name(color(&learner)?),
        route: Mainline::decode(&ir)?.route(),
        source_url,
        played_on,
    })
}

#[derive(Deserialize)]
pub(crate) struct ArchiveQuery {
    #[serde(default)]
    after: String,
    known_basis: Option<String>,
}

pub(crate) struct ArchivePage {
    pub basis: String,
    pub rows: Option<Vec<Replay>>,
}

pub(crate) fn archive(db: &Connection, input: ArchiveQuery) -> Result<ArchivePage> {
    let snapshot = db.unchecked_transaction()?;
    let basis = snapshot.query_row(
        "SELECT lower(hex(basis)) FROM game_archive_basis WHERE singleton=1",
        [],
        |row| row.get::<_, String>(0),
    )?;
    if input.after.is_empty() && input.known_basis.as_ref() == Some(&basis) {
        return Ok(ArchivePage { basis, rows: None });
    }
    let dataset = crate::db::dataset(&snapshot)?;
    let mut query = snapshot.prepare(&format!(
        "SELECT {BROWSE_FIELDS},{DISPLAY_FIELDS} FROM games WHERE id>?1 ORDER BY id LIMIT ?2",
    ))?;
    let mut rows = query.query(params![input.after, 50])?;
    let mut replays = Vec::new();
    while let Some(row) = rows.next()? {
        replays.push(decode_replay(stored_replay(row)?, dataset.clone())?);
    }
    Ok(ArchivePage {
        basis,
        rows: Some(replays),
    })
}

pub fn read(db: &Connection, id: &str) -> Result<Game> {
    let row = db
        .query_row(
            &format!("SELECT {FIELDS} FROM games WHERE id=?1"),
            [id],
            stored,
        )
        .optional()?
        .context("game not found")?;
    decode(row)
}

/// Chess facts required for an addressed whole-book comparison.
pub fn book_game(db: &Connection, id: &str) -> Result<(Mainline, Color)> {
    let (ir, learner): (Vec<u8>, String) = db.query_row(
        "SELECT game_ir, learner_color FROM games WHERE id=?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok((Mainline::decode(&ir)?, color(&learner)?))
}

/// A first departure also confirms every earlier matched reply. The bound is
/// the number of game plies examined, including the departure. Older followed
/// games lack a stopping point, so check their entire canonical mainline.
pub(crate) fn archived_prefix_visible(
    db: &rusqlite::Connection,
    game_id: &str,
    plies: Option<usize>,
    withheld: &[String],
    check: &dyn Fn() -> Result<()>,
) -> anyhow::Result<bool> {
    use crate::chess;
    use pgn_reader::shakmaty::Position;

    if withheld.is_empty() {
        return Ok(true);
    }
    check()?;
    let Some(game) = archived_mainline(db, game_id)? else { return Ok(false) };
    if plies.is_some_and(|n| n == 0 || !game.has_move(n - 1)) {
        return Ok(false);
    }
    let mut board = chess::position(game.start())?;
    for played in game.moves().take(plies.unwrap_or(chess::MAX_PLIES)) {
        check()?;
        if withheld.contains(&chess::position_id(&board)) {
            return Ok(false);
        }
        let Ok(movement) = chess::parse_move(&board, &played) else { return Ok(false) };
        board.play_unchecked(movement);
    }
    Ok(true)
}

/// Reconstruct the missing positions of retained capture findings during the stopped migration.
pub(crate) fn recover_capture_positions(tx: &Transaction<'_>) -> Result<()> {
    let mut query = tx.prepare(
        "SELECT game_id,ply,position_id,played_move FROM missed_captures
         WHERE fen IS NULL GROUP BY game_id,ply,position_id,played_move ORDER BY game_id,ply",
    )?;
    let mut rows = query.query([])?;
    let mut last_game = None;
    let mut route = None;
    while let Some(row) = rows.next()? {
        let game: String = row.get(0)?;
        let ply: usize = row.get(1)?;
        let position: String = row.get(2)?;
        let played: String = row.get(3)?;
        if last_game.as_ref() != Some(&game) {
            route = Some(book_game(tx, &game)?.0.route());
            last_game = Some(game.clone());
        }
        let route = route.as_ref().expect("loaded archive mainline");
        let board = chess::board_at(route, ply)?;
        ensure!(
            chess::position_id(&board) == position && route.moves.get(ply) == Some(&played),
            "archived capture identity changed for game {game} at ply {ply}"
        );
        tx.execute(
            "INSERT INTO archived_capture_positions(game_id,ply,detector_version,fen)
             SELECT game_id,ply,detector_version,?5 FROM missed_captures WHERE game_id=?1 AND ply=?2
              AND position_id=?3 AND played_move=?4 AND fen IS NULL",
            params![game, ply, position, played, chess::fen(&board)],
        )?;
    }
    Ok(())
}

const ARCHIVED_MAINLINE_SQL: &str =
    "SELECT game_ir FROM games WHERE id=?1 AND octet_length(game_ir)<=?2";

/// Determine whether the addressed canonical game contains the recorded move.
pub(crate) fn has_archived_move(db: &Connection, id: &str, ply: usize) -> Result<bool> {
    let payload: Option<Vec<u8>> = db
        .query_row(
            ARCHIVED_MAINLINE_SQL,
            params![id, Mainline::MAX_ENCODED_BYTES],
            |row| row.get(0),
        )
        .optional()?;
    match payload {
        Some(payload) => Ok(Mainline::decode(&payload)?.has_move(ply)),
        None => Ok(false),
    }
}

// No learner or provider metadata participates in a historical prefix.
// Invalid retained bytes cannot authorize the row. SQL failures propagate.
fn archived_mainline(db: &Connection, id: &str) -> Result<Option<Mainline>> {
    Ok(db.query_row(
        ARCHIVED_MAINLINE_SQL,
        params![id, Mainline::MAX_ENCODED_BYTES],
        |row| Ok(row.get_ref(0)?.as_blob().ok().and_then(|raw| Mainline::decode(raw).ok())),
    ).optional()?.flatten())
}

pub fn archived_learner_color(db: &Connection, id: &str) -> Result<Option<String>> {
    Ok(db
        .query_row("SELECT learner_color FROM games WHERE id=?1", [id], |row| {
            row.get(0)
        })
        .optional()?)
}

#[derive(Serialize)]
pub struct MissOrigin {
    pub source_url: Option<String>,
    #[serde(flatten)]
    pub chronology: MissChronology,
}

#[derive(Serialize)]
pub struct MissChronology {
    pub source_date: Option<String>,
    pub source_time: Option<String>,
    pub precision: Option<&'static str>,
    pub origin: &'static str,
}

const ARCHIVED_CHRONOLOGY_FIELDS: &str = "substr(played_on,1,64),json_extract(occurrence,'$[0]'),
    json_extract(occurrence,'$[1]'),json_extract(occurrence,'$[2]')";

fn read_chronology(row: &rusqlite::Row<'_>) -> rusqlite::Result<MissChronology> {
    Ok(miss_chronology(
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
    ))
}

/// Read only archived chronology and provenance. The date may be only a PGN date.
pub fn miss_origin(db: &Connection, id: &str) -> Result<MissOrigin> {
    Ok(db.query_row(
        &format!(
            "SELECT {ARCHIVED_CHRONOLOGY_FIELDS},
                 CASE WHEN length(CAST(source_url AS BLOB))<=2048 THEN source_url END
             FROM games WHERE id=?1"
        ),
        [id],
        |row| {
            Ok(MissOrigin {
                source_url: row.get(4)?,
                chronology: read_chronology(row)?,
            })
        },
    )?)
}

/// Read the archived source date for cue refresh.
pub fn archived_source_day(db: &Connection, id: &str) -> Result<Option<NaiveDate>> {
    let chronology = db.query_row(
        "SELECT substr(played_on,1,64), CASE WHEN json_valid(occurrence) THEN json_extract(occurrence,'$[0]') END,
                CASE WHEN json_valid(occurrence) THEN json_extract(occurrence,'$[2]') END
         FROM games WHERE id=?1",
        [id],
        |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?,
                  row.get::<_, Option<String>>(2)?)),
    ).optional()?;
    Ok(
        chronology.and_then(|(played_on, utc, date)| match utc.or(date) {
            Some(day) => day.parse().ok(),
            None => archived_display_date(played_on.as_deref()),
        }),
    )
}

#[cfg(test)]
pub(crate) fn test_puzzle_game(db: &Connection, id: &str, day: Option<&str>) -> Result<()> {
    db.execute(
        "INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome,played_on)
         VALUES (?1,'w','b','white',zeroblob(8),'[null,null,null]','*',?2)",
        (id, day),
    )?;
    Ok(())
}

fn archived_display_date(played_on: Option<&str>) -> Option<NaiveDate> {
    let played_on = played_on?;
    NaiveDate::parse_from_str(played_on, "%Y.%m.%d")
        .or_else(|_| NaiveDate::parse_from_str(played_on, "%Y-%m-%d"))
        .ok()
}

fn miss_chronology(
    played_on: Option<String>,
    utc: Option<String>,
    time: Option<String>,
    date: Option<String>,
) -> MissChronology {
    let (source_date, source_time, origin) = if let Some(utc) = utc {
        (Some(utc), time, "pgn_utc_date")
    } else if let Some(date) = date {
        (Some(date), None, "pgn_date")
    } else {
        let day = archived_display_date(played_on.as_deref()).map(|date| date.to_string());
        (day, None, "archive_display")
    };
    let precision = if source_time.is_some() {
        Some("second")
    } else {
        source_date.as_ref().map(|_| "date")
    };
    MissChronology {
        source_date,
        source_time,
        precision,
        origin,
    }
}

pub fn learner_color(db: &Connection, id: &str) -> Result<String> {
    archived_learner_color(db, id)?.context("This game is no longer available.")
}

#[derive(Debug)]
pub(crate) struct DatasetChanged;

impl std::fmt::Display for DatasetChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The game archive changed. Reloading archive context.")
    }
}

impl std::error::Error for DatasetChanged {}

#[derive(Deserialize)]
pub(crate) struct ReplayQuery {
    pub(crate) dataset: Option<String>,
}

pub fn replay(db: &Connection, id: &str, query: ReplayQuery) -> Result<Replay> {
    let snapshot = db.unchecked_transaction()?;
    let dataset = crate::db::dataset(&snapshot)?;
    if let Some(expected) = query.dataset {
        ensure!(dataset == expected, DatasetChanged);
    }
    let row = snapshot
        .query_row(
            &format!("SELECT {BROWSE_FIELDS},{DISPLAY_FIELDS} FROM games WHERE id=?1"),
            [id],
            stored_replay,
        )
        .optional()?
        .context("game not found")?;
    snapshot.commit()?;
    decode_replay(row, dataset)
}

#[derive(Clone, Copy)]
pub enum ImportSource {
    Pgn,
    ChessCom,
    Lichess,
}

pub fn record_import(
    db: &Connection,
    id: &str,
    candidate: &Candidate,
    source: ImportSource,
) -> Result<()> {
    let source = match source {
        ImportSource::Pgn => "pgn",
        ImportSource::ChessCom => "chesscom",
        ImportSource::Lichess => "lichess",
    };
    let time_class = candidate
        .time_control
        .map(|(base, increment)| match base + 40 * increment {
            0..=179 => "bullet",
            180..=479 => "blitz",
            480..=1499 => "rapid",
            _ => "classical",
        });
    let clock = candidate
        .time_control
        .map(|(base, increment)| format!("{base}+{increment}"));
    db.execute(
        "INSERT INTO game_import_details(game_id,source,learner_rating,time_class,time_control)
         VALUES (?1,?2,?3,?4,?5)
         ON CONFLICT(game_id) DO UPDATE SET
           source=coalesce(source,excluded.source),
           learner_rating=coalesce(learner_rating,excluded.learner_rating),
           time_class=coalesce(time_class,excluded.time_class),
           time_control=coalesce(time_control,excluded.time_control)
         WHERE source IS NULL OR (learner_rating IS NULL AND excluded.learner_rating IS NOT NULL)
           OR (time_control IS NULL AND excluded.time_control IS NOT NULL)",
        params![id, source, candidate.learner_rating, time_class, clock],
    )?;
    Ok(())
}

pub enum Acceptance {
    Added(String),
    Existing(String),
    ConflictingOutcome,
}

fn compatible(
    db: &Connection,
    fingerprint: &str,
    occurrence: &Occurrence,
) -> Result<Option<(i64, String)>> {
    let incoming = occurrence.shape();
    let mut query = db.prepare_cached(
        "SELECT ordinal,game_id FROM game_occurrence
         WHERE fingerprint=?1 AND known=?2 AND projection=?3 AND facts=?4
         ORDER BY ordinal LIMIT 1",
    )?;
    let mut best: Option<(u32, i64, String)> = None;
    for known in 0..Occurrence::SHAPES {
        let shared = incoming & known;
        let score = shared.count_ones();
        if best.as_ref().is_some_and(|(prior, _, _)| *prior > score) {
            continue;
        }
        if let Some((ordinal, id)) = query
            .query_row(
                params![fingerprint, known, shared, occurrence.key(shared)?],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
            && best
                .as_ref()
                .is_none_or(|(prior, previous_id, _)| score > *prior || ordinal < *previous_id)
        {
            best = Some((score, ordinal, id));
        }
    }
    Ok(best.map(|(_, ordinal, id)| (ordinal, id)))
}

fn index_game(
    db: &Connection,
    id: &str,
    ordinal: i64,
    fingerprint: &str,
    occurrence: &Occurrence,
) -> Result<()> {
    let shape = occurrence.shape();
    let mut insert = db.prepare_cached("INSERT INTO game_occurrence VALUES (?1,?2,?3,?4,?5,?6)")?;
    let mut projection = shape;
    loop {
        insert.execute(params![
            fingerprint,
            shape,
            projection,
            occurrence.key(projection)?,
            ordinal,
            id
        ])?;
        if projection == 0 {
            break;
        }
        projection = (projection - 1) & shape;
    }
    Ok(())
}

pub fn accept_game(db: &Connection, candidate: &Candidate) -> Result<Acceptance> {
    let game = &candidate.game;
    let payload = game.mainline.encode();
    let fingerprint = game.fingerprint(&payload);
    if let Some((ordinal, id)) = compatible(db, &fingerprint, &game.occurrence)? {
        let (facts, result): (String, String) = db.query_row(
            "SELECT occurrence,outcome FROM games WHERE id=?1",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let outcome: Outcome = result.parse()?;
        if outcome.is_known() && game.outcome.is_known() && outcome != game.outcome {
            return Ok(Acceptance::ConflictingOutcome);
        }
        let facts: Occurrence = serde_json::from_str(&facts)?;
        let merged = facts.merge(&game.occurrence);
        if merged != facts {
            db.execute("DELETE FROM game_occurrence WHERE game_id=?1", [&id])?;
            index_game(db, &id, ordinal, &fingerprint, &merged)?;
        }
        db.execute(
            "UPDATE games SET occurrence=?2,outcome=?3,source_url=coalesce(source_url,?4),
              played_on=coalesce(played_on,?5) WHERE id=?1 AND
              (occurrence<>?2 OR outcome<>?3 OR (source_url IS NULL AND ?4 IS NOT NULL)
              OR (played_on IS NULL AND ?5 IS NOT NULL))",
            params![
                id,
                serde_json::to_string(&merged)?,
                outcome
                    .known()
                    .or(game.outcome.known())
                    .map_or("*", KnownOutcome::as_str),
                candidate.source_url,
                candidate.played_on
            ],
        )?;
        return Ok(Acceptance::Existing(id));
    }
    db.execute(
        "INSERT INTO games(id,white,black,learner_color,game_ir,source_url,played_on,occurrence,outcome)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![game.id, game.players[0], game.players[1], chess::color_name(game.learner), payload,
            candidate.source_url, candidate.played_on, serde_json::to_string(&game.occurrence)?, game.outcome.to_string()],
    )?;
    index_game(
        db,
        &game.id,
        db.last_insert_rowid(),
        &fingerprint,
        &game.occurrence,
    )?;
    Ok(Acceptance::Added(game.id.clone()))
}

pub(crate) fn upgrade(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("game_ir.sql"))?;
    {
        let mut before = db.prepare(
            "SELECT rowid,id,white,black,learner_color,route,source_url,played_on FROM games ORDER BY rowid",
        )?;
        let mut rows = before.query([])?;
        let mut insert =
            db.prepare("INSERT INTO games_v7 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'*')")?;
        while let Some(row) = rows.next()? {
            let route: Route = serde_json::from_str(row.get_ref(5)?.as_str()?)?;
            let mainline = Mainline::validate(&route)?;
            let payload = mainline.encode();
            let decoded = Mainline::decode(&payload)?.route();
            ensure!(
                decoded.fen == route.fen && decoded.moves == route.moves,
                "retained archive changed during conversion"
            );
            insert.execute(params![
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                payload,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                serde_json::to_string(&Occurrence::default())?
            ])?;
        }
    }
    db.execute_batch("DROP TABLE games; ALTER TABLE games_v7 RENAME TO games;")?;
    db.execute_batch(
        "CREATE TABLE game_occurrence (
            fingerprint TEXT NOT NULL, known INTEGER NOT NULL, projection INTEGER NOT NULL,
            facts TEXT NOT NULL, ordinal INTEGER NOT NULL, game_id TEXT NOT NULL REFERENCES games(id),
            PRIMARY KEY(fingerprint,known,projection,facts,ordinal)
         ) WITHOUT ROWID, STRICT;
         CREATE INDEX game_occurrence_id ON game_occurrence(game_id);",
    )?;
    let mut scan = db.prepare(&format!("SELECT {FIELDS},rowid FROM games ORDER BY rowid"))?;
    let mut rows = scan.query([])?;
    while let Some(row) = rows.next()? {
        let ordinal: i64 = row.get(7)?;
        let game = decode(stored(row)?)?;
        let fingerprint = game.fingerprint(&game.mainline.encode());
        index_game(db, &game.id, ordinal, &fingerprint, &game.occurrence)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn archive_store() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(include_str!("schema.sql"))?;
        upgrade(&db)?;
        Ok(db)
    }

    fn intake(extra: &str, result: &str) -> Result<Candidate> {
        let pgn = format!("[White \"Learner\"]\n[Black \"Opponent\"]\n{extra}\n1. e4 e5 {result}");
        archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")
    }

    fn id(result: Acceptance) -> String {
        match result {
            Acceptance::Added(id) | Acceptance::Existing(id) => id,
            Acceptance::ConflictingOutcome => panic!("unexpected outcome conflict"),
        }
    }

    #[derive(Clone, Copy)]
    enum ReplayRead {
        Basis,
        Pages,
        Addressed,
    }

    fn allow_replay_read(db: &Connection, read: ReplayRead) {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        db.authorizer(Some(move |ctx: AuthContext<'_>| match (read, ctx.action) {
            (
                ReplayRead::Basis | ReplayRead::Pages,
                AuthAction::Read {
                    table_name: "game_archive_basis",
                    column_name: "basis" | "singleton",
                }
                | AuthAction::Function {
                    function_name: "hex" | "lower",
                },
            )
            | (
                ReplayRead::Pages | ReplayRead::Addressed,
                AuthAction::Read {
                    table_name: "games",
                    column_name:
                        "id" | "white" | "black" | "learner_color" | "game_ir" | "source_url"
                        | "played_on",
                }
                | AuthAction::Read {
                    table_name: "metadata",
                    column_name: "dataset",
                }
                | AuthAction::Function {
                    function_name: "length" | "substr",
                },
            )
            | (_, AuthAction::Select | AuthAction::Transaction { .. }) => Authorization::Allow,
            _ => Authorization::Deny,
        }));
    }

    fn persisted_replay_fixture() -> Result<(tempfile::TempDir, String)> {
        let files = tempfile::tempdir()?;
        let mut writer = crate::Database::init(&files.path().join("tempo.sqlite3"))?;
        let tx = writer.transaction()?;
        let game = id(accept_game(&tx, &intake("", "1-0")?)?);
        tx.commit()?;
        Ok((files, game))
    }

    #[test]
    fn archive_page_work_is_independent_of_games_past_the_cutoff() -> Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };

        let db = Connection::open_in_memory()?;
        db.execute_batch(include_str!("game_ir.sql"))?;
        db.execute_batch(
            "ALTER TABLE games_v7 RENAME TO games;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<65)
             INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome)
             SELECT printf('z%06d',i),'w','b','white',zeroblob(8),'[]','*' FROM n",
        )?;
        let operations = [(0, 65, 1), (65, 65, 1), (0, 65, ARCHIVE_RESUME_PAGE)];
        let mut baseline = Vec::new();
        for with_new_games in [false, true] {
            if with_new_games {
                db.execute_batch(
                    "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<100000)
                     INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome)
                     SELECT printf('a%06d',i),'w','b','white',zeroblob(8),'[]','*' FROM n",
                )?;
            }
            let steps = Arc::new(AtomicUsize::new(0));
            let count = steps.clone();
            db.progress_handler(
                1,
                Some(move || {
                    count.fetch_add(1, Relaxed);
                    false
                }),
            );
            for (index, (after, through, limit)) in operations.into_iter().enumerate() {
                let page = archive_page(&db, after, through, limit)?;
                let work = steps.swap(0, Relaxed);
                let actual: Vec<_> = page
                    .into_iter()
                    .map(|game| (game.ordinal, game.id))
                    .collect();
                let expected: Vec<_> = ((after + 1)..=through)
                    .take(usize::from(limit))
                    .map(|ordinal| (ordinal, format!("z{ordinal:06}")))
                    .collect();
                assert_eq!(actual, expected);
                assert!(work <= if limit == 1 { 128 } else { 1_000 }, "{work} steps");
                if with_new_games {
                    assert!(
                        work <= baseline[index] + 8,
                        "VM work grew from {} to {work}",
                        baseline[index]
                    );
                } else {
                    baseline.push(work);
                }
                eprintln!(
                    "archive page after {after}, limit {limit}, new games {with_new_games}: {work} steps"
                );
            }
            db.progress_handler(0, None::<fn() -> bool>);
        }
        let page = archive_page(&db, 65, 66, 1)?;
        assert_eq!(page.len(), 1);
        let game = &page[0];
        assert_eq!((game.ordinal, game.id.as_str()), (66, "a000001"));
        Ok(())
    }

    #[test]
    fn archive_page_reads_only_projected_facts() -> Result<()> {
        let (files, game) = persisted_replay_fixture()?;
        let reader = crate::Database::read(&files.path().join("tempo.sqlite3"))?;
        allow_replay_read(&reader, ReplayRead::Pages);
        let page = archive(
            &reader,
            ArchiveQuery {
                after: String::new(),
                known_basis: None,
            },
        )?;
        assert!(matches!(page.rows.as_deref(), Some([row]) if row.id == game));
        Ok(())
    }

    #[test]
    fn addressed_replay_reads_only_projected_facts() -> Result<()> {
        let (files, game) = persisted_replay_fixture()?;
        let reader = crate::Database::read(&files.path().join("tempo.sqlite3"))?;
        allow_replay_read(&reader, ReplayRead::Addressed);
        let archived = replay(&reader, &game, ReplayQuery { dataset: None })?;
        assert_eq!(archived.id, game);
        assert_eq!(archived.route.moves, ["e2e4", "e7e5"]);
        Ok(())
    }

    #[tokio::test]
    async fn archive_freshness_is_independent_of_job_status_and_private_acceptance_facts()
    -> Result<()> {
        use crate::{Database, Runtime, db, optional_read::Reader, router, writer};
        use axum::http::StatusCode;
        use serde_json::Value;
        use std::{future::IntoFuture, time::Duration};

        let files = tempfile::tempdir()?;
        let path = files.path().join("tempo.sqlite3");
        let mut predecessor = Database::predecessor(&path, 54)?;
        let source = intake("", "1-0")?;
        let tx = predecessor.transaction()?;
        let archived = id(accept_game(&tx, &source)?);
        tx.commit()?;
        let dataset = db::dataset(&predecessor)?;
        drop(predecessor);
        Database::migrate_games(&path)?;
        let mut migrated = Database::init(&path)?;
        assert_eq!(db::dataset(&migrated)?, dataset);

        let app = Arc::new(Runtime::new(
            path.clone(),
            writer::Writer::start(Database::init(&path)?, None)?,
            None,
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server =
            tokio::spawn(axum::serve(listener, router(files.path(), port, app)).into_future());
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()?;
        let archive_url = format!("http://127.0.0.1:{port}/api/games");
        let response = client.get(&archive_url).send().await?.error_for_status()?;
        assert_eq!(response.headers()["cache-control"], "no-store");
        let original_basis = response.headers()["x-tempo-archive-basis"]
            .to_str()?
            .to_owned();
        let original: Vec<Value> = response.json().await?;
        assert_eq!(original.len(), 1);
        assert_eq!(original[0]["id"], archived);
        assert_eq!(original[0]["dataset"], dataset);

        // Runner state is different and its HTTP capability is physically unavailable.
        migrated.execute(
            "INSERT INTO jobs(provider,username,operation,status,added) VALUES ('pgn','Learner','import','running',12)",
            [],
        )?;
        let _jobs_slot = Reader::GamesStatus.slot().acquire().await?;
        assert_eq!(
            client
                .get(format!("{archive_url}/jobs"))
                .send()
                .await?
                .status(),
            StatusCode::SERVICE_UNAVAILABLE,
        );
        let read_since = |basis: &str| {
            client
                .get(&archive_url)
                .query(&[("known_basis", basis)])
                .send()
        };
        let unchanged = read_since(&original_basis).await?;
        assert_eq!(unchanged.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            unchanged.headers()["x-tempo-archive-basis"].to_str()?,
            original_basis
        );
        assert!(unchanged.bytes().await?.is_empty());

        let enriched = intake(
            "[Date \"2026.05.15\"]\n[Link \"https://www.chess.com/game\"]\n",
            "1-0",
        )?;
        let tx = migrated.transaction()?;
        assert!(matches!(accept_game(&tx, &enriched)?, Acceptance::Existing(id) if id == archived));
        tx.rollback()?;
        assert_eq!(
            read_since(&original_basis).await?.status(),
            StatusCode::NO_CONTENT
        );
        let tx = migrated.transaction()?;
        assert!(matches!(accept_game(&tx, &enriched)?, Acceptance::Existing(id) if id == archived));
        tx.commit()?;

        let changed = read_since(&original_basis).await?.error_for_status()?;
        assert_eq!(changed.status(), StatusCode::OK);
        let updated_basis = changed.headers()["x-tempo-archive-basis"]
            .to_str()?
            .to_owned();
        assert_ne!(updated_basis, original_basis);
        let updated: Vec<Value> = changed.json().await?;
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0]["played_on"], "2026.05.15");

        let tx = migrated.transaction()?;
        assert!(matches!(accept_game(&tx, &enriched)?, Acceptance::Existing(id) if id == archived));
        tx.commit()?;
        migrated.execute(
            "UPDATE games SET occurrence='poisoned' WHERE id=?1",
            [&archived],
        )?;
        assert_eq!(
            read_since(&updated_basis).await?.status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            client
                .get(&archive_url)
                .send()
                .await?
                .error_for_status()?
                .json::<Vec<Value>>()
                .await?,
            updated
        );
        assert_eq!(
            client
                .get(format!("{archive_url}/archive/{archived}"))
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?,
            updated[0],
        );

        let unchanged_reader = Database::read(&path)?;
        allow_replay_read(&unchanged_reader, ReplayRead::Basis);
        let basis_only = archive(
            &unchanged_reader,
            ArchiveQuery {
                after: String::new(),
                known_basis: Some(updated_basis.clone()),
            },
        )?;
        assert_eq!(basis_only.basis, updated_basis);
        assert!(basis_only.rows.is_none());

        let after = client
            .get(&archive_url)
            .query(&[("after", &archived), ("known_basis", &updated_basis)])
            .send()
            .await?
            .error_for_status()?;
        assert_eq!(after.status(), StatusCode::OK);
        assert!(after.json::<Vec<Value>>().await?.is_empty());
        server.abort();
        Ok(())
    }

    // Independent read-only use of the addressed representation.
    fn summarize(games: impl IntoIterator<Item = Game>) -> (usize, usize) {
        games.into_iter().fold((0, 0), |(plies, wins), game| {
            (
                plies + game.mainline.moves().count(),
                wins + usize::from(game.outcome.winner() == Some(game.learner)),
            )
        })
    }

    #[test]
    fn source_metadata_and_result_have_separate_roles() -> Result<()> {
        let mut db = archive_store()?;
        let game = intake("[Date \"2026.05.15\"]\n", "1-0")?;
        let other_basis = intake(
            "[UTCDate \"2026.05.16\"]\n[UTCTime \"00:00:15\"]\n[Site \"https://lichess.org/game\"]\n",
            "1-0",
        )?;
        let distinct = intake(
            "[UTCDate \"2026.05.16\"]\n[UTCTime \"00:02:30\"]\n",
            "1/2-1/2",
        )?;
        let disagreement = intake(
            "[UTCDate \"2026.05.16\"]\n[UTCTime \"00:00:15\"]\n",
            "1/2-1/2",
        )?;
        let tx = db.transaction()?;
        let first = id(accept_game(&tx, &game)?);
        assert!(matches!(accept_game(&tx, &other_basis)?, Acceptance::Existing(id) if id == first));
        let second = id(accept_game(&tx, &distinct)?);
        assert_ne!(first, second);
        assert!(matches!(
            accept_game(&tx, &disagreement)?,
            Acceptance::ConflictingOutcome
        ));
        let sparse = intake("[Link \"https://www.chess.com/game\"]\n", "1-0")?;
        assert!(matches!(accept_game(&tx, &sparse)?, Acceptance::Existing(id) if id == first));
        tx.commit()?;
        assert_eq!(summarize([read(&db, &first)?, read(&db, &second)?]), (4, 1));
        assert!(intake("", "*").is_err());
        assert!(intake("[Result \"1-0\"]\n", "0-1").is_err());
        Ok(())
    }

    #[test]
    fn named_rounds_distinguish_otherwise_identical_games() -> Result<()> {
        let db = archive_store()?;
        let semifinal = intake("[Round \" Semifinal \"]\n", "1-0")?;
        let spelling = intake("[Round \"SEMIFINAL\"]\n", "1-0")?;
        let final_round = intake("[Round \"Final\"]\n", "1-0")?;
        let unknown = intake("[Round \"?\"]\n", "1-0")?;
        let first = id(accept_game(&db, &semifinal)?);
        assert_eq!(id(accept_game(&db, &spelling)?), first);
        assert_ne!(id(accept_game(&db, &final_round)?), first);
        assert_eq!(id(accept_game(&db, &unknown)?), first);
        Ok(())
    }

    #[test]
    fn occurrence_lookup_work_is_bounded_with_alias_collisions() -> Result<()> {
        let db = archive_store()?;
        let candidate = intake("[Round \"2\"]\n", "1-0")?;
        let game = &candidate.game;
        let fingerprint = game.fingerprint(&game.mainline.encode());

        fn steps(db: &Connection, fingerprint: &str, occurrence: &Occurrence) -> Result<usize> {
            let counter = Arc::new(AtomicUsize::new(0));
            let count = counter.clone();
            db.progress_handler(
                1,
                Some(move || {
                    count.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            );
            let selection = compatible(db, fingerprint, occurrence);
            db.progress_handler(0, None::<fn() -> bool>);
            assert!(selection?.is_none());
            Ok(counter.load(Ordering::Relaxed))
        }

        let before = steps(&db, &fingerprint, &game.occurrence)?;
        let contradictory = Occurrence([None, None, None, Some("1".into())]);
        db.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<100000)
             INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome)
             SELECT prefix||i,'Learner','Opponent','white',?1,?2,'1-0'
             FROM n CROSS JOIN (SELECT 'unmatched-' AS prefix UNION ALL SELECT 'unrelated-')",
            params![
                game.mainline.encode(),
                serde_json::to_string(&contradictory)?
            ],
        )?;
        db.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<100000)
             INSERT INTO game_occurrence
             SELECT ?1,8,8,?2,i,printf('unmatched-%d',i) FROM n",
            params![fingerprint, contradictory.key(8)?],
        )?;
        db.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<100000)
             INSERT INTO game_occurrence
             SELECT printf('unrelated-%d',i),8,8,?1,i,printf('unrelated-%d',i) FROM n",
            [game.occurrence.key(8)?],
        )?;
        let after = steps(&db, &fingerprint, &game.occurrence)?;
        assert!(
            after <= before + 25,
            "lookup grew from {before} to {after} steps"
        );
        Ok(())
    }
}

/// Freshness of the archived facts used by Opening Patterns.
pub(crate) fn pattern_revision(db: &Connection) -> Result<String> {
    Ok(db.query_row(
        "SELECT CAST(revision AS TEXT) FROM game_source_basis WHERE singleton=1",
        [],
        |r| r.get(0),
    )?)
}

pub(crate) fn pattern_high_water(db: &Connection) -> Result<i64> {
    Ok(
        db.query_row("SELECT coalesce(max(ordinal),0) FROM games", [], |r| {
            r.get(0)
        })?,
    )
}

pub(crate) fn coverage_archive_revision(db: &Connection) -> Result<i64> {
    Ok(db.query_row("SELECT revision FROM coverage_game_revision WHERE singleton=1", [], |row| row.get(0))?)
}

pub(crate) struct CoverageGameAddress {
    pub(crate) id: String,
    pub(crate) color: String,
    source_day: String,
    ordinal: i64,
}

pub(crate) struct CoverageWindow {
    ceiling: String,
    after: String,
    ordinal: i64,
    latest: i64,
}

impl CoverageWindow {
    pub(crate) fn recent(day: chrono::NaiveDate, latest: i64) -> Self {
        // UTC-tagged games can belong to the adjacent local calendar day.
        let floor = (day - chrono::Days::new(30)).to_string();
        Self { after: floor, ceiling: (day + chrono::Days::new(1)).to_string(), ordinal: 0, latest }
    }

    pub(crate) fn advance(&mut self, game: &CoverageGameAddress) {
        self.after.clone_from(&game.source_day);
        self.ordinal = game.ordinal;
    }
}

const COVERAGE_SOURCE_DAY: &str = "CASE WHEN json_valid(occurrence) THEN
    coalesce(json_extract(occurrence,'$[0]'),json_extract(occurrence,'$[2]'),
             replace(substr(played_on,1,64),'.','-')) END";

pub(crate) fn coverage_archive_page(db: &Connection, window: &CoverageWindow) -> Result<Vec<CoverageGameAddress>> {
    const PAGE: usize = 16;
    let read = |row: &rusqlite::Row<'_>| Ok(CoverageGameAddress {
        ordinal: row.get(0)?, id: row.get(1)?, color: row.get(2)?, source_day: row.get(3)?,
    });
    // SQLite seeks the ordinal suffix only when the indexed source day is
    // constrained by equality. A row-value inequality restarts a date scan.
    let mut same_day = db.prepare_cached(&format!(
        "SELECT ordinal,id,learner_color,{COVERAGE_SOURCE_DAY}
         FROM games INDEXED BY games_coverage_day
         WHERE {COVERAGE_SOURCE_DAY}=?1 AND ordinal>?2 AND ordinal<=?3 ORDER BY ordinal LIMIT ?4",
    ))?;
    let mut page = same_day.query_map((&window.after, window.ordinal, window.latest, PAGE), read)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if page.len() < PAGE {
        let mut later = db.prepare_cached(&format!(
            "SELECT ordinal,id,learner_color,{COVERAGE_SOURCE_DAY}
             FROM games INDEXED BY games_coverage_day
             WHERE {COVERAGE_SOURCE_DAY}>?1 AND {COVERAGE_SOURCE_DAY}<=?2 AND ordinal<=?3
             ORDER BY {COVERAGE_SOURCE_DAY},ordinal LIMIT ?4",
        ))?;
        page.extend(later.query_map((&window.after, &window.ceiling, window.latest, PAGE - page.len()), read)?
            .collect::<rusqlite::Result<Vec<_>>>()?);
    }
    Ok(page)
}

#[cfg(test)]
#[test]
fn coverage_archive_deep_pages_seek_same_day_ordinals() -> Result<()> {
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
    let db = Connection::open_in_memory()?;
    db.execute_batch(
        r#"CREATE TABLE games (ordinal INTEGER PRIMARY KEY, id TEXT, learner_color TEXT, occurrence TEXT, played_on TEXT);
         WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<20000)
         INSERT INTO games SELECT i,'game-'||i,'black','[null,null,"2026-12-10"]',NULL FROM seq;"#,
    )?;
    db.execute_batch(include_str!("coverage_archive_index.sql"))?;
    let steps = Arc::new(AtomicUsize::new(0));
    let counted = steps.clone();
    db.progress_handler(10, Some(move || { counted.fetch_add(10, Ordering::Relaxed); false }));
    let mut window = CoverageWindow::recent("2026-12-10".parse()?, 20_000);
    window.after = "2026-12-10".into();
    window.ordinal = 19_000;
    let page = coverage_archive_page(&db, &window)?;
    assert_eq!(page.len(), 16);
    assert_eq!(page[0].ordinal, 19_001);
    assert!(steps.load(Ordering::Relaxed) < 1000, "Deep archive page scanned the day's prefix");
    Ok(())
}

pub(crate) struct PatternGame {
    pub(crate) ordinal: i64,
    pub(crate) id: String,
    pub(crate) color: String,
    pub(crate) provider: String,
    pub(crate) opponent: String,
}

pub(crate) fn pattern_page(
    db: &Connection,
    after: i64,
    through: i64,
    limit: u8,
) -> Result<Vec<PatternGame>> {
    let mut statement = db.prepare_cached(
        "SELECT g.ordinal,g.id,g.learner_color,coalesce(d.source,''),
                substr(CASE g.learner_color WHEN 'white' THEN g.black ELSE g.white END,1,80)
         FROM games g
         LEFT JOIN game_import_details d ON d.game_id=g.id
         WHERE g.ordinal>?1 AND g.ordinal<=?2 ORDER BY g.ordinal LIMIT ?3",
    )?;
    Ok(statement
        .query_map(params![after, through, limit], |r| {
            Ok(PatternGame {
                ordinal: r.get(0)?,
                id: r.get(1)?,
                color: r.get(2)?,
                provider: r.get(3)?,
                opponent: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn pattern_day(db: &Connection, id: &str) -> Result<Option<String>> {
    use chrono::{Local, NaiveDateTime, TimeZone};
    let chronology = db.query_row(
        &format!("SELECT {ARCHIVED_CHRONOLOGY_FIELDS} FROM games WHERE id=?1"),
        [id],
        read_chronology,
    )?;
    let Some(day) = chronology.source_date else {
        return Ok(None);
    };
    if let Some(time) = chronology.source_time
        && let Ok(utc) =
            NaiveDateTime::parse_from_str(&format!("{day} {time}"), "%Y-%m-%d %H:%M:%S")
    {
        return Ok(Some(Local.from_utc_datetime(&utc).date_naive().to_string()));
    }
    Ok(day.parse::<NaiveDate>().ok().map(|date| date.to_string()))
}
