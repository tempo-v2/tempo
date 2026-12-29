//! Catalog intake and addressed practice for verified game puzzles.
use crate::{
    chess::{self, PuzzleTheme, Route},
    full_line::{Branch, PublishedExercise},
    full_line_store,
    study::{Conflict, FullLineView},
};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Role;
use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior::Immediate, params,
};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

const PAGE_SIZE: usize = 25;
const MAX_MOTIFS: usize = 32;
const MAX_MOTIF_BYTES: usize = 80;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Piece {
    Pawn,
    Knight,
    Bishop,
    Rook,
    Queen,
    King,
}

impl Piece {
    fn of_move(fen: &str, movement: &str) -> Result<Self> {
        let board = chess::position(fen)?;
        Ok(Self::from_role(chess::parse_move(&board, movement)?.role()))
    }

    fn from_role(role: Role) -> Self {
        match role {
            Role::Pawn => Self::Pawn,
            Role::Knight => Self::Knight,
            Role::Bishop => Self::Bishop,
            Role::Rook => Self::Rook,
            Role::Queen => Self::Queen,
            Role::King => Self::King,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Pawn => "pawn",
            Self::Knight => "knight",
            Self::Bishop => "bishop",
            Self::Rook => "rook",
            Self::Queen => "queen",
            Self::King => "king",
        }
    }
}

pub(crate) fn backfill_browse_metadata(tx: &Transaction<'_>) -> Result<()> {
    let mut last = (String::new(), -1_i64);
    // Motif re-proof is optional, stopped work. Always migrate the addressed
    // piece even if this budget is exhausted or the Chess proof is inconclusive.
    let proof_deadline = Instant::now() + Duration::from_secs(20);
    let mut read = tx.prepare(
        "SELECT game,ply,puzzle,version,mate FROM game_puzzle_collection
         WHERE (game,ply)>(?1,?2) ORDER BY game,ply LIMIT 128",
    )?;
    let mut write = tx.prepare(
        "UPDATE game_puzzle_collection SET first_piece=?3,verified_motif=?4 WHERE game=?1 AND ply=?2",
    )?;
    loop {
        let rows = read
            .query_map(params![last.0, last.1], |row| {
                Ok((
                    (row.get(0)?, row.get(1)?),
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, bool>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if rows.is_empty() {
            return Ok(());
        }
        for (key, puzzle, version, mate) in rows {
            let route = full_line_store::published_game_puzzle_route(tx, &puzzle, &version)?;
            let board = chess::position(&route.fen)?;
            let first = route
                .moves
                .first()
                .ok_or_else(|| anyhow::anyhow!("Missing solver move"))?;
            let movement = chess::parse_move(&board, first)?;
            let piece = Piece::from_role(movement.role());
            let theme = if mate {
                match route.moves.len() {
                    1 => PuzzleTheme::MateInOne,
                    3 => PuzzleTheme::MateInTwo,
                    _ => PuzzleTheme::Unclassified,
                }
            } else if Instant::now() < proof_deadline {
                chess::recover_material_theme(
                    &board,
                    movement,
                    &route.moves,
                    proof_deadline.min(Instant::now() + Duration::from_millis(10)),
                )
                .unwrap_or(PuzzleTheme::Unclassified)
            } else {
                PuzzleTheme::Unclassified
            };
            write.execute(params![key.0, key.1, piece.name(), theme.label()])?;
            last = key;
        }
    }
}

/// Whether Catalog has published this exact occurrence.
pub(crate) fn has_occurrence(db: &Connection, game: &str, ply: usize) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_puzzle_collection WHERE game=?1 AND ply=?2)",
        params![game, ply],
        |row| row.get(0),
    )?)
}

#[cfg(test)]
pub(crate) fn has_mate_occurrence(db: &Connection, game: &str, ply: usize) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_puzzle_collection WHERE game=?1 AND ply=?2 AND mate=1)",
        params![game, ply], |row| row.get(0),
    )?)
}

pub(crate) fn material_source(db: &Connection, game: &str, ply: usize) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_puzzle_collection WHERE game=?1 AND ply=?2 AND mate=0)",
        params![game, ply], |row| row.get(0),
    )?)
}

/// The surviving training occurrence can predate the Games finding ledger.
pub(crate) fn mate_source(db: &Connection, game: &str) -> Result<Option<usize>> {
    Ok(db.query_row(
        "SELECT ply FROM game_puzzle_collection WHERE game=?1 AND mate=1 ORDER BY ply LIMIT 1",
        [game], |row| row.get(0),
    ).optional()?)
}

/// Remove one training source. Keep the exact card and version for replay
/// and for a later qualifying miss at the same position.
pub(crate) fn exclude_training(tx: &Transaction<'_>, game: &str, ply: usize) -> Result<Option<String>> {
    let removed: Option<(String, String)> = tx.query_row(
        "DELETE FROM game_puzzle_collection WHERE game=?1 AND ply=?2 RETURNING puzzle,version",
        params![game, ply], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    let Some((puzzle, version)) = removed else { return Ok(None) };
    exclude_unlisted(tx, &puzzle, &version)
}

/// Reconcile an addressed publication, including pre-collection cards.
/// Return only the retired card identity for transaction composition.
pub(crate) fn exclude_unlisted(
    tx: &Transaction<'_>, puzzle: &str, version: &str,
) -> Result<Option<String>> {
    // Capture an exact alias binding before the refresh fences the last source.
    let alias_card: Option<String> = tx.query_row(
        "SELECT s.card FROM game_puzzle_study s JOIN lichess_cards l ON l.card=s.card
         WHERE s.alias_puzzle=?1 AND s.alias_version=?2 AND s.publication_current=1
           AND (l.puzzle,l.version)=(s.bound_puzzle,s.bound_version)",
        (puzzle, version), |row| row.get(0),
    ).optional()?;
    let current = refresh_study_publication(tx, puzzle, version)?;
    drop_unlisted_study_candidate(tx, puzzle)?;
    let surviving = exact_study_publication(tx, puzzle, version)?;
    if let Some(publication) = &surviving {
        tx.execute(
            "UPDATE game_puzzle_study_intake SET played_day=?2 WHERE puzzle=?1",
            (puzzle, &publication.day),
        )?;
    }
    // The current binding has already applied the newest date across
    // canonical and equivalent alias occurrences. Never narrow it to one key.
    if current { return Ok(None) }
    let canonical = full_line_store::game_study_card(tx, puzzle)?
        .filter(|(_, bound)| bound == version).map(|(card, _)| card);
    if let Some(card) = canonical.or(alias_card) {
        if let Some(publication) = surviving {
            crate::catalog::publish_game_puzzle_day(tx, &card, publication.day.parse().ok())?;
        } else if crate::catalog::set_game_training_active(tx, &card, false)? {
            return Ok(Some(card));
        }
    }
    Ok(None)
}

/// Withdraw a material collection entry without affecting a published mate
/// or the version already issued to an active practice attempt.
pub(crate) fn withdraw_material(tx: &Transaction<'_>, game: &str, ply: usize) -> Result<()> {
    let removed: Option<(String, String)> = tx.query_row(
        "DELETE FROM game_puzzle_collection WHERE (game,ply)=(?1,?2) AND mate=0 RETURNING puzzle,version",
        params![game, ply], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    if let Some((puzzle, version)) = removed {
        refresh_study_publication(tx, &puzzle, &version)?;
        drop_unlisted_study_candidate(tx, &puzzle)?;
    }
    Ok(())
}

/// Refresh an enrolled version from its newest exact occurrence. Losing the
/// last occurrence fences its unissued work while keeping issued boards readable.
fn refresh_study_publication(
    tx: &Transaction<'_>, puzzle: &str, version: &str,
) -> Result<bool> {
    let binding = tx.query_row(
        "SELECT puzzle,publication_version,card,bound_puzzle,bound_version,owned,publication_current,alias_puzzle,alias_version
         FROM game_puzzle_study
         WHERE ((puzzle,publication_version)=(?1,?2) OR (alias_puzzle IS NOT NULL AND (alias_puzzle,alias_version)=(?1,?2)))
           AND (publication_current=1 OR needs_rebind=1)
         ORDER BY puzzle=?1 DESC LIMIT 1",
        (puzzle, version), |row| Ok((
            row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
            row.get::<_, String>(3)?, row.get::<_, String>(4)?, row.get::<_, bool>(5)?,
            row.get::<_, bool>(6)?, row.get::<_, Option<String>>(7)?.zip(row.get::<_, Option<String>>(8)?),
        )),
    ).optional()?;
    let Some((puzzle, version, card, bound_puzzle, bound_version, owned, current, alias)) = binding else {
        return Ok(false);
    };
    if let Some(day) = newest_study_day(tx, &puzzle, &version, alias.as_ref())? {
        if current && full_line_store::card_binding_matches(tx, &card, &bound_puzzle, &bound_version)? {
            crate::catalog::publish_game_puzzle_day(tx, &card, day.parse().ok())?;
            return Ok(true);
        }
        return Ok(false);
    }
    // Losing one occurrence must never clear a surviving version's hold.
    tx.execute("DELETE FROM exchange_check WHERE card=?1", [&card])?;
    tx.execute(
        "UPDATE game_puzzle_study SET publication_current=0,needs_rebind=0 WHERE puzzle=?1",
        [&puzzle],
    )?;
    if owned && tx.execute("UPDATE cards SET retired=1 WHERE id=?1 AND retired=0", [&card])? != 0 {
        tx.execute("UPDATE game_puzzle_study SET withdrawn=1 WHERE puzzle=?1", [&puzzle])?;
    }
    Ok(false)
}

/// The current Catalog binding already supplies a scheduled target even when
/// its optional game Study enrollment has not been prepared.
fn refresh_corrected_study_date(tx: &Transaction<'_>, puzzle: &str, version: &str) -> Result<()> {
    if refresh_study_publication(tx, puzzle, version)? {
        return Ok(());
    }
    if let Some((card, bound_version)) = full_line_store::game_study_card(tx, puzzle)?
        && bound_version == version
        && let Some(publication) = exact_study_publication(tx, puzzle, version)?
    {
        return crate::catalog::publish_game_puzzle_day(tx, &card, publication.day.parse().ok());
    }
    Ok(())
}

fn drop_unlisted_study_candidate(tx: &Transaction<'_>, puzzle: &str) -> Result<()> {
    let listed: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_puzzle_study_occurrences WHERE puzzle=?1)",
        [puzzle], |row| row.get(0),
    )?;
    if !listed {
        tx.execute("DELETE FROM game_puzzle_study_intake WHERE puzzle=?1", [puzzle])?;
        // A binding fence may still need to recover a live exact alias.
        let stale_reuse: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM game_puzzle_study
             WHERE puzzle=?1 AND owned=0 AND publication_current=0 AND needs_rebind=0)",
            [puzzle], |row| row.get(0),
        )?;
        if stale_reuse {
            tx.execute("DELETE FROM game_puzzle_study WHERE puzzle=?1", [puzzle])?;
        }
    }
    Ok(())
}

// Once the exact Catalog binding is listed, it becomes the scheduling address
// of the shared card. A retained equivalent alias keeps its play receipts.
fn adopt_canonical_study_address(
    tx: &Transaction<'_>, card: &str, puzzle: &str, version: &str,
) -> Result<()> {
    let alias: Option<(String, bool)> = tx.query_row(
        "SELECT puzzle,publication_current=1 AND (bound_puzzle,bound_version)=(?2,?3)
         FROM game_puzzle_study WHERE card=?1 AND puzzle<>?2",
        (card, puzzle, version), |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    let Some((alias, same_binding)) = alias else { return Ok(()) };
    if same_binding && study_binding(tx, puzzle)?.is_none() {
        tx.execute(
            "UPDATE exchange_check SET alias_puzzle=primary_puzzle,alias_version=primary_version,
                primary_puzzle=?2,primary_version=?3 WHERE card=?1",
            (card,puzzle,version),
        )?;
        tx.execute(
            "UPDATE game_puzzle_study
             SET alias_puzzle=puzzle,alias_version=publication_version,puzzle=?2,publication_version=?3
             WHERE puzzle=?1",
            (&alias, puzzle, version),
        )?;
    } else {
        tx.execute(
            "UPDATE game_puzzle_study SET publication_current=0,needs_rebind=0
             WHERE puzzle=?1 AND (publication_current=1 OR needs_rebind=1)",
            [&alias],
        )?;
        tx.execute("DELETE FROM game_puzzle_study WHERE puzzle=?1", [&alias])?;
    }
    Ok(())
}

pub(crate) fn publish(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    played_day: Option<chrono::NaiveDate>,
    theme: PuzzleTheme,
    played: &str,
    fen: &str,
    branches: Vec<Branch>,
    mate: bool,
) -> Result<()> {
    let Some(first) = branches.first() else {
        return Ok(());
    };
    let version = chess::id(&[fen, &serde_json::to_string(&branches)?]);
    let exercise = PublishedExercise::from_source(
        "game-puzzle",
        &chess::id(&[game, &ply.to_string()]),
        version,
        Route {
            fen: fen.to_owned(),
            moves: first.moves.clone(),
        },
    )?
    .with_branches(branches)?;
    if !missed(&exercise, played) { return Ok(()) }
    full_line_store::publish(tx, &exercise)?;
    link_exercise(tx, game, ply, played_day, theme.label(), Some(theme), played, &exercise, mate)
}

pub(crate) fn missed(exercise: &PublishedExercise, played: &str) -> bool {
    !exercise.branches().iter().any(|branch| branch.moves.first().is_some_and(|root| root == played))
}

pub(crate) fn link_exercise(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    played_day: Option<chrono::NaiveDate>,
    motif: &str,
    theme: Option<PuzzleTheme>,
    played: &str,
    exercise: &PublishedExercise,
    mate: bool,
) -> Result<()> {
    ensure!(missed(exercise, played), "A found tactic cannot enter the training collection");
    let route = exercise.route();
    let piece = Piece::of_move(&route.fen, &route.moves[0])?;
    let verified = if let Some(theme) = theme {
        theme.label().to_owned()
    } else {
        let existing: Option<(String, String, String)> = tx.query_row(
            "SELECT puzzle,version,verified_motif FROM game_puzzle_collection WHERE game=?1 AND ply=?2",
            params![game, ply], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional()?;
        match existing {
            Some((puzzle, version, verified)) if full_line_store::published_game_puzzle_route(tx, &puzzle, &version)? == *route => verified,
            _ => PuzzleTheme::Unclassified.label().to_owned(),
        }
    };
    let date = played_day.map(|day| day.to_string()).unwrap_or_default();
    let previous: Option<(String, String, String)> = tx.query_row(
        "SELECT puzzle,version,played_day FROM game_puzzle_collection
         WHERE (game,ply)=(?1,?2) AND (mate=0 OR ?3)",
        params![game, ply, mate], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?;
    let changed = tx.execute(
        "INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,motif,mate,first_piece,verified_motif)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
         ON CONFLICT(game,ply) DO UPDATE SET puzzle=excluded.puzzle, version=excluded.version,
             played_day=excluded.played_day,motif=excluded.motif,mate=excluded.mate,
             first_piece=excluded.first_piece,verified_motif=excluded.verified_motif
         WHERE (NOT game_puzzle_collection.mate OR excluded.mate)
           AND (game_puzzle_collection.puzzle,game_puzzle_collection.version,game_puzzle_collection.played_day,
                game_puzzle_collection.motif,game_puzzle_collection.mate,
                game_puzzle_collection.first_piece,game_puzzle_collection.verified_motif)
               IS NOT (excluded.puzzle,excluded.version,excluded.played_day,excluded.motif,
                       excluded.mate,excluded.first_piece,excluded.verified_motif)",
        params![game, ply, exercise.key(), exercise.version(), date, motif, mate, piece.name(), verified],
    )?;
    if changed != 0 {
        let address_changed = previous.as_ref().is_none_or(|(puzzle, version, _)| {
            (puzzle.as_str(), version.as_str()) != (exercise.key(), exercise.version())
        });
        if address_changed
            && let Some((card, version)) = full_line_store::game_study_card(tx, exercise.key())?
            && version == exercise.version()
        {
            if crate::catalog::set_game_training_active(tx, &card, true)? {
                crate::catalog::publish_game_puzzle_day(tx, &card, played_day)?;
            }
            adopt_canonical_study_address(tx, &card, exercise.key(), &version)?;
        }
        if let Some((puzzle, version, _)) = &previous
            && (puzzle.as_str(), version.as_str()) != (exercise.key(), exercise.version())
        {
            refresh_study_publication(tx, puzzle, version)?;
            if puzzle.as_str() != exercise.key() {
                drop_unlisted_study_candidate(tx, puzzle)?;
            }
        }
        if previous.as_ref().is_some_and(|(_, _, prior_date)| prior_date != &date) {
            refresh_corrected_study_date(tx, exercise.key(), exercise.version())?;
        } else if address_changed {
            refresh_study_publication(tx, exercise.key(), exercise.version())?;
        }
        tx.execute(
            "INSERT INTO game_puzzle_study_intake
             SELECT puzzle,played_day FROM game_puzzle_study_occurrences WHERE (puzzle,version)=(?1,?2)
             ORDER BY played_day DESC,game,ply LIMIT 1
             ON CONFLICT(puzzle) DO UPDATE SET played_day=excluded.played_day
             WHERE played_day IS NOT excluded.played_day",
            (exercise.key(), exercise.version()),
        )?;
    }
    Ok(())
}

pub(crate) fn publish_mate(
    tx: &Transaction<'_>,
    game: &str,
    day: Option<chrono::NaiveDate>,
    finding: &crate::scanner::MateFinding,
) -> Result<()> {
    if finding.proof.accepts(&finding.played) || finding.covered {
        return Ok(());
    }
    let proof = &finding.proof;
    let theme = if proof.distance == 1 {
        PuzzleTheme::MateInOne
    } else {
        PuzzleTheme::MateInTwo
    };
    let branches = proof
        .routes
        .iter()
        .map(|moves| Branch {
            moves: moves.clone(),
            endings: Vec::new(),
            checkmate_finish: true,
        })
        .collect();
    publish(
        tx,
        game,
        finding.ply,
        day,
        theme,
        &finding.played,
        &finding.fen,
        branches,
        true,
    )
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Browse {
    dataset: String,
    motif: Option<String>,
    piece: Option<Piece>,
    from: Option<String>,
    through: Option<String>,
    after: Option<String>,
}

#[derive(Serialize)]
struct Entry {
    puzzle: String,
    revision: String,
    played_day: String,
    motif: String,
    first_piece: String,
    game: String,
    ply: usize,
}

#[derive(Serialize)]
pub(crate) struct Page {
    dataset: String,
    rows: Vec<Entry>,
    motifs: Vec<String>,
    next: Option<String>,
}

pub(crate) fn browse(db: &mut Connection, input: Browse) -> Result<Page> {
    let tx = db.transaction()?;
    full_line_store::check_dataset(&tx, &input.dataset)?;
    let scope = blake3::hash(&serde_json::to_vec(&(
        "missed-v1", &input.dataset, &input.motif, input.piece.map(|piece| piece.name()), &input.from, &input.through,
    ))?).to_hex().to_string();
    let after = input
        .after
        .map(|value| {
            ensure!(value.len() <= 512, "Invalid puzzle cursor");
            let (key, day, game, ply): (String, String, String, usize) =
                serde_json::from_str(&value).map_err(|_| Conflict::PuzzleCursor)?;
            ensure!(key == scope, Conflict::PuzzleCursor);
            ensure!(
                day.len() <= 10 && game.len() <= 256 && ply <= 1023,
                "Invalid puzzle cursor"
            );
            Ok((day, game, ply))
        })
        .transpose()?;
    ensure!(
        input
            .motif
            .as_ref()
            .is_none_or(|value| !value.is_empty() && value.len() <= MAX_MOTIF_BYTES),
        "Invalid puzzle motif"
    );
    for date in [input.from.as_deref(), input.through.as_deref()]
        .into_iter()
        .flatten()
    {
        ensure!(
            date.len() == 10
                && !date.starts_with('-')
                && date
                    .parse::<chrono::NaiveDate>()
                    .is_ok_and(|parsed| parsed.to_string() == date),
            "Invalid puzzle date"
        );
    }
    let from = input.from.as_deref().unwrap_or(if input.through.is_some() {
        "0000-01-01"
    } else {
        ""
    });
    let through = input.through.as_deref().unwrap_or("9999-12-31");
    ensure!(from <= through, "Invalid puzzle date range");

    // Use exactly one upper bound so SQLite seeks to the first eligible date
    // or to the cursor itself, whichever comes first in descending order.
    let (day, game, ply, upper_bound) = match after.as_ref() {
        Some((day, game, ply)) if day.as_str() <= through => (
            day.as_str(),
            game.as_str(),
            *ply,
            "(played_day,game,ply)<(?1,?2,?3)",
        ),
        _ => (through, "", 0, "played_day<=?1"),
    };

    // A matching equality prefix and date range keeps the seek bounded even
    // when almost all published occurrences fail one of the selected filters.
    let mut suffix = String::new();
    let mut predicates = String::new();
    for (enabled, part, predicate) in [
        (input.motif.is_some(), "_motif", " AND verified_motif=?5"),
        (input.piece.is_some(), "_piece", " AND first_piece=?6"),
    ] {
        if enabled {
            suffix.push_str(part);
            predicates.push_str(predicate);
        }
    }
    if suffix.is_empty() {
        suffix.push_str("_day");
    }
    let mut query = tx.prepare(&format!(
        "SELECT puzzle,version,played_day,verified_motif,game,ply,first_piece
         FROM game_puzzle_collection INDEXED BY game_puzzle_collection{suffix}
         WHERE {upper_bound} AND played_day>=?4{predicates}
         ORDER BY played_day DESC,game DESC,ply DESC LIMIT ?7"
    ))?;
    let mut rows = query
        .query_map(
            params![
                day,
                game,
                ply,
                from,
                input.motif,
                input.piece.map(Piece::name),
                PAGE_SIZE + 1
            ],
            |row| {
                Ok(Entry {
                    puzzle: row.get(0)?,
                    revision: row.get(1)?,
                    played_day: row.get(2)?,
                    motif: row.get(3)?,
                    game: row.get(4)?,
                    ply: row.get(5)?,
                    first_piece: row.get(6)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // One indexed seek per distinct facet value, independent of occurrence count.
    let mut motifs_query = tx.prepare(
        "WITH RECURSIVE choices(motif) AS (
             SELECT min(verified_motif) FROM game_puzzle_collection INDEXED BY game_puzzle_collection_motif
             UNION ALL
             SELECT (SELECT min(verified_motif) FROM game_puzzle_collection INDEXED BY game_puzzle_collection_motif
                     WHERE verified_motif > choices.motif)
             FROM choices WHERE choices.motif IS NOT NULL LIMIT ?1
         )
         SELECT motif FROM choices WHERE motif IS NOT NULL",
    )?;
    let motifs = motifs_query
        .query_map([MAX_MOTIFS], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = rows.len() > PAGE_SIZE;
    rows.truncate(PAGE_SIZE);
    let next = if more {
        let last = &rows[PAGE_SIZE - 1];
        Some(serde_json::to_string(&(
            scope, &last.played_day,
            &last.game,
            last.ply,
        ))?)
    } else {
        None
    };
    Ok(Page {
        dataset: input.dataset,
        rows,
        motifs,
        next,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Start {
    dataset: String,
    puzzle: String,
    revision: String,
    request: String,
    practice: bool,
    #[serde(default)]
    misses_only: bool,
}

impl Start {
    pub(crate) fn request(&self) -> &str {
        &self.request
    }
}


pub(crate) fn start(db: &mut Connection, input: Start) -> Result<FullLineView> {
    ensure!(
        input.practice
            && input.puzzle.len() <= 100
            && input.revision.len() <= 100
            && input.request.len() == 36
            && input
                .request
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-'),
        "Invalid game puzzle play request"
    );
    let tx = db.transaction_with_behavior(Immediate)?;
    full_line_store::check_dataset(&tx, &input.dataset)?;
    let replay: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_puzzle_launches WHERE request=?1)",
        [&input.request],
        |row| row.get(0),
    )?;
    if replay {
        let prior = full_line_store::replay_start(
            &tx,
            &input.request,
            &input.puzzle,
            true,
            &input.revision,
        )?
        .ok_or(Conflict::Attempt)?;
        ensure!(full_line_store::is_game_drill(&tx, prior.play)? == input.misses_only, Conflict::Submission);
        return Ok(prior);
    }
    let current: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_puzzle_collection WHERE puzzle=?1 AND version=?2)
         AND NOT EXISTS(SELECT 1 FROM exchange_check WHERE status<>'verified' AND
           ((primary_puzzle=?1 AND primary_version=?2) OR (alias_puzzle=?1 AND alias_version=?2)))",
        params![input.puzzle, input.revision],
        |row| row.get(0),
    )?;
    ensure!(current, Conflict::PuzzleChanged);
    let view = full_line_store::start_game_practice(
        &tx,
        &input.request,
        &input.puzzle,
        &input.revision,
    )?;
    if input.misses_only {
        tx.execute("INSERT INTO game_puzzle_drills(play) VALUES (?1)", [view.play])?;
    }
    tx.execute(
        "INSERT INTO game_puzzle_launches VALUES (?1)",
        [&input.request],
    )?;
    tx.commit()?;
    Ok(view)
}

struct StudyPublication {
    game: String,
    ply: i64,
    day: String,
    version: String,
}

fn exact_study_publication(db: &Connection, puzzle: &str, version: &str) -> Result<Option<StudyPublication>> {
    Ok(db.query_row(
        "SELECT game,ply,played_day,version FROM game_puzzle_study_occurrences WHERE (puzzle,version)=(?1,?2)
         ORDER BY played_day DESC,game,ply LIMIT 1",
        (puzzle, version),
        |row| Ok(StudyPublication {
            game: row.get(0)?, ply: row.get(1)?, day: row.get(2)?, version: row.get(3)?,
        }),
    ).optional()?)
}

fn newest_study_day(
    db: &Connection, puzzle: &str, version: &str, alias: Option<&(String, String)>,
) -> Result<Option<String>> {
    let primary = exact_study_publication(db, puzzle, version)?.map(|publication| publication.day);
    let alias = match alias {
        Some((puzzle, version)) => exact_study_publication(db, puzzle, version)?.map(|publication| publication.day),
        None => None,
    };
    Ok(primary.max(alias))
}

/// A shared Catalog card is authoritative for the current recipe of its key.
/// An unbound predecessor can register its sole published version.
fn study_publication(
    db: &Connection, puzzle: &str, issued: Option<&str>,
) -> Result<Option<StudyPublication>> {
    if let Some((card, version)) = full_line_store::game_study_card(db, puzzle)? {
        let withdrawn_owned = study_binding(db, puzzle)?
            .is_some_and(|binding| binding.card == card && binding.owned && binding.withdrawn);
        if !withdrawn_owned {
            return if issued.is_none_or(|issued| issued == version) {
                exact_study_publication(db, puzzle, &version)
            } else {
                Ok(None)
            };
        }
    }
    let first: Option<String> = db.query_row(
        "SELECT version FROM game_puzzle_study_occurrences WHERE puzzle=?1 ORDER BY version LIMIT 1",
        [puzzle], |row| row.get(0),
    ).optional()?;
    let Some(version) = first else { return Ok(None) };
    if issued.is_some_and(|issued| issued != version) || db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_puzzle_study_occurrences WHERE puzzle=?1 AND version>?2)",
        (puzzle, &version), |row| row.get::<_, bool>(0),
    )? {
        return Ok(None);
    }
    exact_study_publication(db, puzzle, &version)
}

struct StudyBinding {
    card: String,
    owned: bool,
    withdrawn: bool,
    current: bool,
}

fn study_binding(db: &Connection, puzzle: &str) -> Result<Option<StudyBinding>> {
    Ok(db.query_row(
        "SELECT card,owned,withdrawn,publication_current FROM game_puzzle_study WHERE puzzle=?1",
        [puzzle], |row| Ok(StudyBinding {
            card: row.get(0)?, owned: row.get(1)?, withdrawn: row.get(2)?, current: row.get(3)?,
        }),
    ).optional()?)
}

fn enroll(
    tx: &Transaction<'_>, puzzle: &str, publication: StudyPublication,
) -> Result<Option<String>> {
    let binding = study_binding(tx, puzzle)?;
    if let Some(StudyBinding { card, owned: true, withdrawn, current }) = &binding {
        // Availability was suspended by this Catalog operation, and the
        // caller has obtained an actual current republication.
        if *withdrawn {
            let restored = tx.execute("UPDATE cards SET retired=0 WHERE id=?1 AND quarantined=0", [card])?;
            if restored == 0 {
                return Ok(None);
            }
        } else if !crate::catalog::study_available(tx, card)? {
            return Ok(None);
        }
        if *current && full_line_store::card_binding_matches(tx, card, puzzle, &publication.version)? {
            crate::catalog::publish_game_puzzle_day(tx, card, publication.day.parse().ok())?;
            return Ok(Some(card.clone()));
        }
    }
    if let Some((card, version)) = full_line_store::game_study_card(tx, puzzle)?
        && version == publication.version
    {
        let owned = binding.as_ref().is_some_and(|binding| binding.owned && binding.card == card);
        return enroll_canonical(tx, puzzle, &publication.version, card, owned, None);
    }
    let legacy = match &binding {
        Some(StudyBinding { card, owned: false, .. }) => Some(card.clone()),
        None => crate::catalog::game_study_candidate(tx, &publication.game, publication.ply)?,
        _ => None,
    };
    if let Some(card) = legacy {
        if let Some(binding) = full_line_store::matching_card_binding(tx, &card, puzzle, &publication.version)? {
            if binding.puzzle != puzzle
                && (exact_study_publication(tx, &binding.puzzle, &binding.version)?.is_some()
                    || study_binding(tx, &binding.puzzle)?.is_some_and(|enrolled| enrolled.card == card))
            {
                return enroll_canonical(tx, &binding.puzzle, &binding.version, card, false,
                    Some((puzzle.to_owned(), publication.version)));
            }
            return save_study_enrollment(tx, puzzle, &publication.version, card, false,
                (&binding.puzzle, &binding.version), None);
        }
        if let Some((key, version)) = full_line_store::game_study_binding_for_card(tx, &card)?
            && key != puzzle
            && exact_study_publication(tx, &key, &version)?.is_some()
        {
            return Ok(None);
        }
    }
    let card = full_line_store::register_game_study_card(tx, puzzle, &publication.version)?;
    tx.execute(
        "UPDATE cards SET source_game_id=?2,source_ply=?3
         WHERE id=?1 AND (source_game_id IS NOT ?2 OR source_ply IS NOT ?3)",
        params![card, publication.game, publication.ply],
    )?;
    save_study_enrollment(tx, puzzle, &publication.version, card, true, (puzzle, &publication.version), None)
}

fn enroll_canonical(
    tx: &Transaction<'_>, puzzle: &str, version: &str, card: String, owned: bool,
    alias: Option<(String, String)>,
) -> Result<Option<String>> {
    adopt_canonical_study_address(tx, &card, puzzle, version)?;
    save_study_enrollment(tx, puzzle, version, card, owned, (puzzle, version), alias)
}

fn save_study_enrollment(
    tx: &Transaction<'_>, puzzle: &str, version: &str, card: String, owned: bool,
    bound: (&str, &str), alias: Option<(String, String)>,
) -> Result<Option<String>> {
    if !crate::catalog::study_available(tx, &card)? {
        return Ok(None);
    }
    let alias = match alias {
        Some(alias) => Some(alias),
        None => tx.query_row(
            "SELECT alias_puzzle,alias_version FROM game_puzzle_study
             WHERE puzzle=?1 AND (card,bound_puzzle,bound_version)=(?2,?3,?4) AND alias_puzzle IS NOT NULL",
            (puzzle, &card, bound.0, bound.1), |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?,
    };
    let Some(day) = newest_study_day(tx, puzzle, version, alias.as_ref())? else { return Ok(None) };
    crate::catalog::publish_game_puzzle_day(tx, &card, day.parse().ok())?;
    let (alias_puzzle, alias_version) = alias.as_ref().map_or((None,None), |(puzzle,version)| (Some(puzzle),Some(version)));
    // Reconcile only a replaced publication. Ordinary grade acceptance must
    // never prepare a qualification write through an enrollment trigger.
    let replaced: Option<String> = tx.query_row(
        "SELECT card FROM game_puzzle_study WHERE puzzle=?1 AND
         (card,publication_version,bound_puzzle,bound_version) IS NOT (?2,?3,?4,?5)",
        (puzzle,&card,version,bound.0,bound.1), |r|r.get(0),
    ).optional()?;
    if let Some(old) = replaced {
        tx.execute("DELETE FROM exchange_check WHERE card=?1", [old])?;
    } else if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_puzzle_study WHERE puzzle=?1
          AND (alias_puzzle,alias_version) IS NOT (?2,?3))",
        (puzzle,alias_puzzle,alias_version), |r|r.get::<_,bool>(0),
    )? {
        tx.execute("UPDATE exchange_check SET alias_puzzle=?2,alias_version=?3 WHERE card=?1",
            (&card,alias_puzzle,alias_version))?;
    }
    tx.execute(
        "INSERT INTO game_puzzle_study(puzzle,card,owned,bound_puzzle,bound_version,publication_version,alias_puzzle,alias_version)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
         ON CONFLICT(puzzle) DO UPDATE SET card=excluded.card,owned=excluded.owned,
             bound_puzzle=excluded.bound_puzzle,bound_version=excluded.bound_version,
             publication_version=excluded.publication_version,
             alias_puzzle=excluded.alias_puzzle,alias_version=excluded.alias_version,
             withdrawn=0,publication_current=1,needs_rebind=0",
        params![puzzle,card,owned,bound.0,bound.1,version,alias_puzzle,alias_version],
    )?;
    Ok(Some(card))
}

/// A superseded or withdrawn exercise can settle its original board but
/// cannot schedule a different or withdrawn exercise.
pub(crate) fn enroll_issued(
    tx: &Transaction<'_>, puzzle: &str, version: &str,
) -> Result<Option<String>> {
    match study_publication(tx, puzzle, Some(version))? {
        Some(publication) => enroll(tx, puzzle, publication),
        None => Ok(None),
    }
}

/// Accept at most one scheduled grade per game puzzle and Study day. The
/// originating Tactics play owns the durable assessment and replay receipt.
pub(crate) fn record_tactics_grade(
    tx: &Transaction<'_>, card: &str, day: &str, play: i64,
) -> Result<bool> {
    Ok(tx.execute(
        "INSERT INTO game_puzzle_tactics_grade(card,study_day,play) VALUES (?1,?2,?3)
         ON CONFLICT(card,study_day) DO NOTHING",
        (card, day, play),
    )? == 1)
}

/// At most four predecessor rows and four addressed publications per turn.
pub(crate) fn prepare_study(
    tx: &Transaction<'_>, first_day: &str, day: &str,
) -> Result<bool> {
    let (mut played, mut game, mut ply): (String, String, i64) = tx.query_row(
        "SELECT played_day,game,ply FROM game_puzzle_study_seed WHERE singleton=1",
        [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    )?;
    if played.as_str() < first_day {
        played = first_day.to_owned();
        game.clear();
        ply = -1;
    }
    let predecessors: Vec<(String, String, String, i64)> = tx.prepare(
        "SELECT puzzle,played_day,game,ply
         FROM game_puzzle_study_occurrences INDEXED BY game_puzzle_study_occurrence_day
         WHERE (played_day,game,ply)>(?1,?2,?3) AND played_day<=?4
         ORDER BY played_day,game,ply LIMIT 4",
    )?.query_map((&played,&game,ply,day), |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (puzzle, played, _, _) in &predecessors {
        tx.execute(
            "INSERT OR IGNORE INTO game_puzzle_study_intake VALUES (?1,?2)",
            (puzzle, played),
        )?;
    }
    if let Some((_, played, game, ply)) = predecessors.last() {
        tx.execute(
            "UPDATE game_puzzle_study_seed SET played_day=?1,game=?2,ply=?3 WHERE singleton=1",
            (played, game, ply),
        )?;
    }
    // Repair durable version fences even after the predecessor cursor has
    // passed the occurrence. Keep room for ordinary publication intake.
    let mut pending: Vec<(String, Option<(String, String)>)> = tx.prepare(
        "SELECT puzzle,alias_puzzle,alias_version FROM game_puzzle_study INDEXED BY game_puzzle_study_rebind
         WHERE needs_rebind=1 ORDER BY puzzle LIMIT 2",
    )?.query_map([], |row| Ok((row.get(0)?, row.get::<_, Option<String>>(1)?.zip(row.get(2)?))))?
        .collect::<rusqlite::Result<_>>()?;
    let rebinds = pending.len();
    let new: Vec<String> = tx.prepare(
        "SELECT puzzle FROM game_puzzle_study_intake INDEXED BY game_puzzle_study_intake_recent
         ORDER BY played_day DESC,puzzle LIMIT ?1",
    )?.query_map([4 - rebinds], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
    for puzzle in new {
        if !pending.iter().any(|(key, alias)| key == &puzzle || alias.as_ref().is_some_and(|(key, _)| key == &puzzle)) {
            pending.push((puzzle, None));
        }
    }
    let progressed = !predecessors.is_empty() || !pending.is_empty();
    for (index, (puzzle, alias)) in pending.into_iter().enumerate() {
        // The old card can lose its canonical publication without invalidating
        // the distinct, verified exercise still listed at its previous alias.
        let target = match study_publication(tx, &puzzle, None)? {
            Some(publication) => Some((puzzle.as_str(), publication)),
            None => match &alias {
                Some((key, version)) => study_publication(tx, key, Some(version))?
                    .map(|publication| (key.as_str(), publication)),
                None => None,
            },
        };
        if let Some((key, publication)) = target
            && ((first_day..=day).contains(&publication.day.as_str())
                || study_binding(tx, key)?.is_some())
        {
            enroll(tx, key, publication)?;
            if key != puzzle {
                tx.execute("DELETE FROM game_puzzle_study_intake WHERE puzzle=?1", [key])?;
            }
        }
        tx.execute("DELETE FROM game_puzzle_study_intake WHERE puzzle=?1", [&puzzle])?;
        if index < rebinds {
            tx.execute(
                "UPDATE game_puzzle_study SET needs_rebind=0,alias_puzzle=NULL,alias_version=NULL
                 WHERE puzzle=?1 AND needs_rebind=1",
                [&puzzle],
            )?;
        }
    }
    Ok(progressed)
}

#[cfg(test)]
mod tests;
