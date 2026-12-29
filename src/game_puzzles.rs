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
        return full_line_store::replay_start(
            &tx,
            &input.request,
            &input.puzzle,
            true,
            &input.revision,
        )?
        .ok_or_else(|| Conflict::Attempt.into());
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
mod tests {
    use super::*;
    use axum::{
        ServiceExt,
        body::Body,
        http::{Request, StatusCode},
    };
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use serde_json::{Value, json};
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    async fn response<S>(mut routes: S, request: Request<Body>) -> Result<axum::response::Response>
    where
        S: ServiceExt<
                Request<Body>,
                Response = axum::response::Response,
                Error = std::convert::Infallible,
            >,
    {
        Ok(routes.call(request).await?)
    }

    const MATE_FEN: &str = "7k/5Q2/6K1/8/8/8/8/8 w - - 0 1";

    #[tokio::test]
    async fn browse_filters_seek_across_retained_pages_without_other_state() -> Result<()> {
        use anyhow::Context;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let root = tempfile::tempdir()?;
        let path = root.path().join("filters.sqlite3");
        let mut db = crate::Database::predecessor(&path, 96)?;
        let dataset = crate::db::dataset(&db)?;
        let tx = db.transaction()?;
        // The predecessor had no first-piece projection. Its exact version
        // supplies the canonical solver move, even when the motif is misleading.
        let chessboard = chess::position(MATE_FEN)?;
        let proof =
            chess::mates::prove(&chessboard, Instant::now() + Duration::from_secs(2))?.unwrap();
        let exercise = PublishedExercise::from_source(
            "game-puzzle",
            "retained",
            "1".into(),
            Route {
                fen: MATE_FEN.into(),
                moves: proof.routes[0].clone(),
            },
        )?;
        full_line_store::publish(&tx, &exercise)?;
        tx.execute(
            "WITH RECURSIVE seq(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM seq WHERE i<62)
             INSERT INTO lichess_versions(puzzle,version,fen,moves)
             SELECT printf('game-puzzle:retained-%03d',i),version,fen,moves FROM seq
                    CROSS JOIN lichess_versions WHERE puzzle=?1",
            [exercise.key()],
        )?;
        tx.execute(
            "WITH RECURSIVE seq(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM seq WHERE i<62)
             INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,found,motif,mate)
             SELECT printf('game-%03d',i),0,printf('game-puzzle:retained-%03d',i),'1',
                    CASE WHEN i=0 THEN '' WHEN i<30 THEN '2022-01-01' ELSE '2023-01-01' END,
                    i<31, 'Archived presentation label',1 FROM seq",
            [],
        )?;
        let capture = PublishedExercise::from_source(
            "game-puzzle",
            "retained-capture",
            "1".into(),
            Route {
                fen: "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1".into(),
                moves: vec!["a1a5".into()],
            },
        )?;
        full_line_store::publish(&tx, &capture)?;
        tx.execute(
            "INSERT INTO game_puzzle_collection
             VALUES ('capture',0,?1,'1','2022-01-01',1,'Mate in 17',0)",
            [capture.key()],
        )?;
        tx.commit()?;
        drop(db);
        crate::Database::migrate_games(&path)?;
        crate::Database::migrate_games(&path)?;

        let noise = crate::Database::open(&path)?;
        assert_eq!(
            noise.query_row(
                "SELECT motif FROM archived_game_puzzle_membership WHERE game='game-029'",
                [],
                |row| row.get::<_, String>(0),
            )?,
            "Archived presentation label",
        );
        assert_eq!(
            noise.query_row(
                "SELECT verified_motif FROM archived_game_puzzle_membership WHERE game='capture'",
                [],
                |row| row.get::<_, String>(0),
            )?,
            "Hanging piece",
        );
        // These synthetic addresses have no archived game. Load their migrated
        // filter values into the browse fixture after verifying the audit copy.
        noise.execute("INSERT INTO game_puzzle_collection SELECT game,ply,puzzle,version,played_day,motif,mate,first_piece,verified_motif FROM archived_game_puzzle_membership", [])?;
        noise.execute(
            "WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<12000)
             INSERT INTO lichess_versions(puzzle,version,fen,moves)
             SELECT printf('date-noise-%05d',i),'1','irrelevant fen','bad moves' FROM seq
             UNION ALL
             SELECT printf('piece-noise-%05d',i),'1','irrelevant fen','bad moves' FROM seq",
            [],
        )?;
        noise.execute(
            "INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,motif,mate,first_piece,verified_motif)
             SELECT puzzle,0,puzzle,version,'2024-01-01','old',0,'queen','Mate in 1'
             FROM lichess_versions WHERE puzzle GLOB 'date-noise-*'
             UNION ALL
             SELECT puzzle,0,puzzle,version,'2022-01-01','old',0,'king','Mate in 1'
             FROM lichess_versions WHERE puzzle GLOB 'piece-noise-*'",
            [],
        )?;
        let mut guarded = crate::Database::read(&path)?;
        // Keep one-time SQLite schema loading outside of the statement budget.
        // dataset() prepares and drops its own statement.
        assert_eq!(crate::db::dataset(&guarded)?, dataset);
        guarded.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read {
                table_name: "game_puzzle_collection",
                ..
            }
            | AuthAction::Read {
                table_name: "metadata",
                column_name: "dataset",
            }
            | AuthAction::Select
            | AuthAction::Recursive
            | AuthAction::Transaction { .. }
            | AuthAction::Function {
                function_name: "min",
            } => Authorization::Allow,
            _ => Authorization::Deny,
        }));
        let steps = Arc::new(AtomicUsize::new(0));
        let progress = steps.clone();
        guarded.progress_handler(
            100,
            Some(move || progress.fetch_add(100, Ordering::Relaxed) > 4_000),
        );
        let filtered = |after| Browse {
            dataset: dataset.clone(),
            motif: Some("Mate in 1".into()),
            piece: Some(Piece::Queen),
            through: Some("2022-01-01".into()),
            after,
            ..Browse::default()
        };
        let obsolete = serde_json::to_string(&("2025-01-01", "other-game", 0))?;
        assert!(matches!(browse(&mut guarded, filtered(Some(obsolete))).err()
            .and_then(|err| err.downcast::<Conflict>().ok()), Some(Conflict::PuzzleCursor)));
        let page = browse(&mut guarded, filtered(None)).context("Read the first bounded page")?;
        assert_eq!(page.motifs, ["Hanging piece", "Mate in 1"]);
        assert_eq!(page.rows.len(), 25);
        assert_eq!(page.rows[0].game, "game-029");
        assert!(
            page.rows
                .iter()
                .all(|row| row.first_piece == "queen")
        );
        let after = page.next.clone().expect("a second matching page");
        steps.store(0, Ordering::Relaxed);
        let mut cursor: serde_json::Value = serde_json::from_str(&after)?;
        cursor[1] = "2025-01-01".into();
        let newer_cursor = serde_json::to_string(&cursor)?;
        assert_eq!(
            serde_json::to_value(
                browse(&mut guarded, filtered(Some(newer_cursor)))
                    .context("Read with a newer cursor")?,
            )?,
            serde_json::to_value(page)?,
        );
        steps.store(0, Ordering::Relaxed);
        let second = browse(&mut guarded, filtered(Some(after.clone())))
            .context("Continue the same bounded date")?;
        assert_eq!(
            second
                .rows
                .iter()
                .map(|row| row.game.as_str())
                .collect::<Vec<_>>(),
            ["game-004", "game-003", "game-002", "game-001"]
        );
        assert!(second.next.is_none());
        steps.store(0, Ordering::Relaxed);
        assert!(
            browse(
                &mut guarded,
                Browse {
                    piece: Some(Piece::Rook),
                    ..filtered(None)
                }
            )
            .context("Read with an excluded first piece")?
            .rows
            .is_empty()
        );

        let writer = crate::writer::Writer::start(crate::Database::open(&path)?, None)?;
        let routes = crate::router(
            root.path(),
            0,
            Arc::new(crate::application::Runtime::new(path, writer.clone(), None)),
        );
        let mut url = reqwest::Url::parse("http://127.0.0.1/api/tactics/game-puzzles")?;
        url.query_pairs_mut()
            .append_pair("dataset", &dataset)
            .append_pair("motif", "Mate in 1")
            .append_pair("piece", "queen")
            .append_pair("through", "2022-01-01")
            .append_pair("after", &after);
        let request = Request::builder()
            .uri(format!("{}?{}", url.path(), url.query().unwrap()))
            .header("host", "127.0.0.1:0")
            .body(Body::empty())?;
        let reply = response(routes, request).await?;
        assert_eq!(reply.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(reply.into_body(), 16_384).await?;
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes)?,
            serde_json::to_value(second)?
        );
        writer.close();
        Ok(())
    }

    #[tokio::test]
    async fn mounted_practice_is_blind_replayable_and_independent_of_archive_and_study()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("collection.sqlite3");
        let mut db = crate::Database::init(&path)?;
        let dataset = crate::db::dataset(&db)?;
        let board = chess::position(MATE_FEN)?;
        let proof = chess::mates::prove(&board, Instant::now() + Duration::from_secs(2))?.unwrap();
        let accepted = proof.routes.last().unwrap()[0].clone();
        assert!(proof.routes.len() > 1);
        let tx = db.transaction()?;
        let legacy = PublishedExercise::from_source(
            "legacy-game", "older-game", "v1".into(),
            Route { fen: MATE_FEN.into(), moves: proof.routes[0].clone() },
        )?.with_branches(proof.routes.iter().map(|moves| Branch {
            moves: moves.clone(), endings: Vec::new(), checkmate_finish: true,
        }).collect())?;
        let legacy_card = crate::catalog::apply_tactic(&tx, &crate::catalog::prepare_tactic(crate::catalog::TacticInput {
            name: "Saved game tactic", route: legacy.route(), answers: &legacy.route().moves,
            source: Some(("older-game", 7, &accepted)),
        })?)?;
        full_line_store::bind_existing_card(&tx, &legacy, &legacy_card)?;
        crate::games::test_puzzle_game(&tx, "older-game", Some("2022-01-01"))?;
        tx.execute("INSERT INTO position_notes VALUES ('older-game',7,1,'Private game note')", [])?;
        publish_mate(
            &tx,
            "older-game",
            Some("2022-01-01".parse()?),
            &crate::scanner::MateFinding {
                ply: 7,
                position: chess::position_id(&board),
                fen: MATE_FEN.into(),
                played: "g6h6".into(),
                covered: false,
                proof,
            },
        )?;
        let two_fen = "4k3/8/3K4/2Q5/8/8/8/8 w - - 0 1";
        let two_board = chess::position(two_fen)?;
        let two_proof = chess::mates::prove(&two_board, Instant::now() + Duration::from_secs(2))?.unwrap();
        assert_eq!(two_proof.distance, 2);
        publish_mate(&tx, "two-move-game", Some("2022-01-02".parse()?), &crate::scanner::MateFinding {
            ply: 7, position: chess::position_id(&two_board), fen: two_fen.into(),
            played: "d6c6".into(), covered: false, proof: two_proof,
        })?;
        tx.commit()?;
        // Keep one real, unrelated waiting capture reservation throughout the
        // mounted game practice and ordinary Study operations.
        db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
            VALUES('unrelated-capture','tactic','Captured puzzle','white',?1,'capture-control',?2,1)",
            (MATE_FEN, json!([accepted]).to_string()))?;
        crate::capture_recall::restart(&db, "unrelated-capture", 0)?;
        crate::queue_store::enqueue_capture_recall(&db, "unrelated-capture", 0)?;
        // The Store trigger bodies are prepared even for game card addresses.
        // Their actual addressed projection writes must be zero throughout
        // this mounted practice, settlement, replay and Study continuation.
        db.execute_batch("CREATE TRIGGER forbid_capture_candidate_insert BEFORE INSERT ON capture_recall_candidates
            BEGIN SELECT RAISE(ABORT,'Game practice changed a captured confirmation'); END;
            CREATE TRIGGER forbid_capture_candidate_update BEFORE UPDATE ON capture_recall_candidates
            BEGIN SELECT RAISE(ABORT,'Game practice changed a captured confirmation'); END;
            CREATE TRIGGER forbid_capture_candidate_delete BEFORE DELETE ON capture_recall_candidates
            BEGIN SELECT RAISE(ABORT,'Game practice changed a captured confirmation'); END;")?;

        // SQLite authorizes the nullable review FK at prepare time. Prove the
        // actual practice insert jumps over that read with a NULL review.
        let attempt_root: i64 = db.query_row(
            "SELECT rootpage FROM sqlite_schema WHERE name='attempts'",
            [],
            |row| row.get(0),
        )?;
        let mut explain =
            db.prepare(&format!("EXPLAIN {}", full_line_store::START_GAME_PRACTICE_SQL))?;
        let instructions = explain
            .query_map(("example", "version"), |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let read = instructions
            .iter()
            .find(|(_, opcode, _, page)| opcode == "OpenRead" && *page == attempt_root)
            .unwrap();
        let guard = instructions
            .iter()
            .rev()
            .find(|(pc, opcode, _, jump)| *pc < read.0 && opcode == "IsNull" && *jump > read.0)
            .unwrap();
        assert!(
            instructions
                .iter()
                .any(|(_, opcode, _, target)| opcode == "Null" && *target == guard.2)
        );
        drop(explain);

        let settling = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let study_accepting = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let phase = settling.clone();
        let study_phase = study_accepting.clone();
        let deny = move |ctx: AuthContext<'_>| {
            let terminal = phase.load(std::sync::atomic::Ordering::Relaxed);
            // Only the later real Study acceptance may advance the bounded
            // completion facts used by the unrelated waiting confirmation.
            if study_phase.load(std::sync::atomic::Ordering::Relaxed) && matches!(ctx.action,
                AuthAction::Update { table_name: "study_completion_clock", column_name: "value" }
                | AuthAction::Insert { table_name: "study_recent_completion" }
                | AuthAction::Update { table_name: "study_recent_completion", column_name: "completed" }) {
                return Authorization::Allow;
            }
            if let Some(allowed) = crate::capture_recall::candidate_projection_access(ctx) {
                return if terminal && allowed { Authorization::Allow } else { Authorization::Deny };
            }
            match ctx.action {
                AuthAction::Read { table_name: "capture_recall_candidates" | "capture_recall_candidate_input", .. } =>
                    Authorization::Deny,
                AuthAction::Read { table_name: "attempts", column_name: "id" } => Authorization::Allow,
                AuthAction::Read { table_name: "games" | "jobs" | "game_puzzle_archive", .. } =>
                    Authorization::Deny,
                AuthAction::Read {
                    table_name: "cards" | "learning" | "attempts" | "prepared_queue"
                        | "lichess_cards" | "game_puzzle_study" | "game_puzzle_tactics_grade",
                    ..
                } if !terminal => Authorization::Deny,
                // An accepted miss may persist the addressed ungraded correction.
                AuthAction::Insert { table_name: "tactic_correction" } if terminal => Authorization::Allow,
                // SQLite prepares triggered statements before testing WHEN.
                // Only these opening-only trigger bodies get that permission.
                AuthAction::Insert { .. } | AuthAction::Update { .. } | AuthAction::Delete { .. }
                    if terminal && matches!(ctx.accessor,
                        Some("opening_catalog_card_insert" | "coverage_card_insert"
                            | "opening_study_branches_new_replies" | "opening_study_branches_changed_replies"
                            | "opening_learning_revision_insert" | "opening_learning_revision_update"
                            | "record_opening_introduction" | "opening_next_study_day_version")
                    ) => Authorization::Allow,
                AuthAction::Insert { table_name }
                | AuthAction::Update { table_name, .. }
                | AuthAction::Delete { table_name }
                    if !matches!(table_name,
                        "lichess_plays" | "lichess_moves" | "lichess_starts" | "game_puzzle_launches"
                    ) && !(terminal && matches!(table_name,
                        "cards" | "lichess_cards" | "learning" | "attempts" | "prepared_queue"
                        | "game_puzzle_study" | "game_puzzle_tactics_grade" | "game_puzzle_day"
                        | "daily_clock" | "daily_due" | "daily_day" | "daily_new"
                        | "daily_new_size" | "daily_due_size"
                        | "study_order_state" | "study_order_entry" | "queue_pending"
                        | "queue_issued" | "queue_state" | "study" | "study_work" | "queue_opening_pass"
                        | "opening_game_lease"
                    )) => {
                        eprintln!("Unexpected write to {table_name} via {:?}", ctx.accessor);
                        Authorization::Deny
                    }
                _ => Authorization::Allow,
            }
        };
        // A fresh handle prevents statement-cache hits from bypassing the authorizer.
        let mut guarded = crate::Database::open(&path)?;
        guarded.authorizer(Some(deny));
        let page = serde_json::to_value(browse(
            &mut guarded,
            Browse {
                dataset: dataset.clone(),
                ..Browse::default()
            },
        )?)?;
        assert_eq!(page["rows"][0]["game"], "two-move-game");
        assert!(page["rows"][0].get("route").is_none());
        assert!(page["rows"][0].get("solution").is_none());
        assert!(
            guarded
                .query_row("SELECT count(*) FROM games", [], |row| row.get::<_, i64>(0))
                .is_err()
        );

        // Even the terminal capability cannot access the private projection
        // directly; only exact Store trigger expansion is permitted.
        settling.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(guarded.prepare("SELECT card_id FROM capture_recall_candidates").is_err());
        assert!(guarded.prepare("DELETE FROM capture_recall_candidates").is_err());
        settling.store(false, std::sync::atomic::Ordering::Relaxed);
        let writer = crate::writer::Writer::start(guarded, None)?;
        let app = Arc::new(crate::application::Runtime::new(
            path.clone(),
            writer.clone(),
            None,
        ));
        let routes = crate::router(root.path(), 0, app);
        let request = |url: String, body: Option<Value>| {
            let routes = routes.clone();
            async move {
                let request = Request::builder().uri(url).header("host", "127.0.0.1:0");
                let request = match body {
                    Some(body) => request
                        .method("POST")
                        .header("content-type", "application/json")
                        .body(Body::from(body.to_string()))?,
                    None => request.body(Body::empty())?,
                };
                let reply = response(routes, request).await?;
                let status = reply.status();
                let bytes = axum::body::to_bytes(reply.into_body(), 16_384).await?;
                Ok::<_, anyhow::Error>((status, serde_json::from_slice::<Value>(&bytes)?))
            }
        };
        let send = |url, body| {
            let reply = request(url, body);
            async move {
                let (status, value) = reply.await?;
                assert_eq!(status, StatusCode::OK, "{value}");
                Ok::<_, anyhow::Error>(value)
            }
        };
        assert_eq!(
            send(
                format!("/api/tactics/game-puzzles?dataset={dataset}"),
                None
            )
            .await?,
            page
        );
        let row = &page["rows"][1];
        let start = json!({"dataset":dataset,"puzzle":row["puzzle"],"revision":row["revision"],
            "practice":true,"request":"01234567-0123-4567-89ab-0123456789ab"});
        let first = send(
            "/api/tactics/game-puzzles/start".into(),
            Some(start.clone()),
        )
        .await?;
        assert!(first["solution"].is_null());
        assert_eq!(first["mode"], "practice");
        assert_eq!(
            send("/api/tactics/game-puzzles/start".into(), Some(start)).await?,
            first
        );
        let count = |db: &Connection, name: &str| -> Result<i64> {
            Ok(db.query_row(&format!("SELECT count(*) FROM {name}"), [], |row| row.get(0))?)
        };
        assert_eq!(count(&db, "learning")?, 0, "Start is blind and ungraded");
        assert_eq!(count(&db, "queue_pending")?, 1, "Only the unrelated capture is pending");
        let two_page = send(format!("/api/tactics/game-puzzles?dataset={dataset}"), None).await?;
        let two = &two_page["rows"][0];
        let two_start = send("/api/tactics/game-puzzles/start".into(), Some(json!({
            "dataset":dataset,"puzzle":two["puzzle"],"revision":two["revision"],
            "practice":true,"request":"01234567-0123-4567-89ab-0123456789ae"
        }))).await?;
        let partial = send("/api/tactics/plays/move".into(), Some(json!({
            "dataset":dataset,"play":two_start["play"],"step":0,"played":"c5f2"
        }))).await?;
        assert!(partial["result"].is_null() && partial["solution"].is_null());
        assert_eq!(count(&db, "learning")?, 0);
        assert_eq!(count(&db, "attempts")?, 0);
        let opening_revision = |db: &Connection| -> Result<i64> {
            Ok(db.query_row("SELECT source FROM opening_study_branch_basis", [], |row| row.get(0))?)
        };
        let before_openings = opening_revision(&db)?;
        settling.store(true, std::sync::atomic::Ordering::Relaxed);
        let command = json!({"dataset":dataset,"play":first["play"],"step":0,"played":accepted});
        let solved = send("/api/tactics/plays/move".into(), Some(command.clone())).await?;
        assert_eq!(solved["result"]["rating"], "Good");
        assert_eq!(solved["result"]["game_study"], "scheduled");
        assert!(solved["result"]["due_day"].is_string());
        assert_eq!(
            send("/api/tactics/plays/move".into(), Some(command)).await?,
            solved
        );
        let first_play = first["play"].as_i64().unwrap();
        let feedback = request(format!("/api/study/tactic-feedback/{first_play}?dataset={dataset}"), None).await?;
        let glyphs = request(format!("/api/move-glyphs/study/{first_play}?dataset={dataset}&step=0"), None).await?;
        let answer = request("/api/study/answer".into(), Some(json!({
            "dataset":dataset, "attempt":first_play, "played":null,
        }))).await?;
        let note = request(format!("/api/study/notes/{first_play}?dataset={dataset}"), None).await?;
        assert_eq!(
            (feedback, glyphs, (answer.0, &answer.1["code"]), (note.0, &note.1["code"])),
            ((StatusCode::OK, Value::Null), (StatusCode::OK, Value::Null),
             (StatusCode::CONFLICT, &json!("stale_attempt")), (StatusCode::NOT_FOUND, &json!("note_missing"))),
            "A Tactics play cannot authorize Study receipt or note access",
        );
        assert_eq!(count(&db, "learning")?, 1);
        assert_eq!(count(&db, "attempts")?, 0);
        assert_eq!(count(&db, "game_puzzle_tactics_grade")?, 1);
        assert_eq!(db.query_row("SELECT play FROM game_puzzle_tactics_grade", [], |row| row.get::<_, i64>(0))?, first_play);
        assert_eq!(db.query_row("SELECT card FROM game_puzzle_study", [], |row| row.get::<_, String>(0))?, legacy_card);
        assert_eq!(count(&db, "queue_pending")?, 1, "Only the unrelated capture is pending");
        let prior: (f32, f32, i64) = db.query_row(
            "SELECT stability,difficulty,due_at FROM learning", [],
            |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
        )?;

        let play_again = send("/api/tactics/game-puzzles/start".into(), Some(json!({
            "dataset":dataset,"puzzle":row["puzzle"],"revision":row["revision"],
            "practice":true,"request":"01234567-0123-4567-89ab-0123456789ac"
        }))).await?;
        let reveal = json!({"dataset":dataset,"play":play_again["play"],"step":0,"played":null});
        let missed = send("/api/tactics/plays/move".into(), Some(reveal.clone())).await?;
        assert_eq!(missed["result"]["rating"], "Again");
        assert_eq!(missed["result"]["game_study"], "review_queued");
        assert_eq!(send("/api/tactics/plays/move".into(), Some(reveal)).await?, missed);
        assert_eq!(count(&db, "attempts")?, 0);
        assert_eq!(count(&db, "game_puzzle_tactics_grade")?, 1);
        assert_eq!(count(&db, "queue_pending")?, 2, "Game miss plus the unrelated capture");
        let pending = |db: &Connection| -> Result<i64> {
            Ok(db.query_row("SELECT obligation FROM queue_pending WHERE card_id=?1", [&legacy_card], |row| row.get(0))?)
        };
        assert_eq!(pending(&db)?, -play_again["play"].as_i64().unwrap());
        assert_eq!(db.query_row(
            "SELECT stability,difficulty,due_at FROM learning", [],
            |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
        )?, prior);
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES('ordinary','tactic','Game puzzle','white',?1,?2,?3)",
            (MATE_FEN, chess::position_id(&board), r#"["f7e8"]"#),
        )?;
        let now = chrono::Utc::now().timestamp();
        while !crate::queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let selected = send("/api/study/next".into(), Some(json!({"dataset":dataset,"after":null}))).await?;
        assert_eq!(selected["activity_mode"], "full_line");
        let attempt = selected["attempt"].as_i64().unwrap();
        assert!(attempt > 0);
        assert_eq!(count(&db, "attempts")?, 1);
        let play = crate::full_line_store::for_review(&db, attempt)?.unwrap();
        let study = crate::full_line_store::resume(&db, play)?;
        assert_eq!(study.puzzle, legacy.key());
        assert_eq!(crate::study_store::test_attempt_card(&db, attempt)?, legacy_card);
        assert!(study.solution.is_none());
        assert_eq!(count(&db, "queue_pending")?, 1, "Only the unrelated capture is pending");
        let another = send("/api/tactics/game-puzzles/start".into(), Some(json!({
            "dataset":dataset,"puzzle":row["puzzle"],"revision":row["revision"],
            "practice":true,"request":"01234567-0123-4567-89ab-0123456789ad"
        }))).await?;
        let wrong = send("/api/tactics/plays/move".into(), Some(json!({
            "dataset":dataset,"play":another["play"],"step":0,"played":"f7f6"
        }))).await?;
        assert_eq!(wrong["result"]["game_study"], "review_queued");
        let current_miss = pending(&db)?;
        assert_eq!(current_miss, -another["play"].as_i64().unwrap());
        let completion_clock = |db: &Connection| -> Result<i64> {
            Ok(db.query_row("SELECT value FROM study_completion_clock", [], |row| row.get(0))?)
        };
        assert_eq!(completion_clock(&db)?, 0, "Game practice is not a completed Study card");
        study_accepting.store(true, std::sync::atomic::Ordering::Relaxed);
        let solved_in_study = send("/api/study/puzzle-move".into(), Some(json!({
            "dataset":dataset,"play":play,"step":0,"played":accepted
        }))).await?;
        study_accepting.store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(solved_in_study["result"]["rating"], "Good");
        assert_eq!(completion_clock(&db)?, 1, "Accepted Study advances exactly one completion");
        let note = send(format!("/api/study/notes/{attempt}?dataset={dataset}"), None).await?;
        assert_eq!(note["text"], "Private game note");
        assert_eq!(pending(&db)?, current_miss, "Finishing earlier work preserves the newer miss");
        assert_eq!(count(&db, "game_puzzle_tactics_grade")?, 1);
        assert_eq!(opening_revision(&db)?, before_openings);
        assert_eq!(count(&db, "opening_learning_revision")?, 0);
        assert_eq!(count(&db, "opening_introduction_order")?, 0);
        assert_eq!(count(&db, "capture_recall_candidates")?, 1);
        assert_eq!(db.query_row("SELECT card_id,started_at_completion FROM capture_recall_candidates", [],
            |row| Ok((row.get::<_,String>(0)?,row.get::<_,Option<i64>>(1)?)))?, ("unrelated-capture".into(),Some(0)));
        assert!(crate::capture_recall::waiting(&db, "unrelated-capture")?);
        writer.close();
        Ok(())
    }
    fn publish_test_mate(tx: &Transaction<'_>, game: &str, day: &str) -> Result<()> {
        let board = chess::position(MATE_FEN)?;
        let proof = chess::mates::prove(&board, Instant::now() + Duration::from_secs(2))?.unwrap();
        publish_mate(tx, game, Some(day.parse()?), &crate::scanner::MateFinding {
            ply: 7, position: chess::position_id(&board), fen: MATE_FEN.into(),
            played: "g6h6".into(), covered: false, proof,
        })
    }

    fn corrected_date_fences_game_offer(source: Option<crate::queue_store::TacticSource>) -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("game-date.sqlite3");
        let mut db = crate::Database::init(&path)?;
        let dataset = crate::db::dataset(&db)?;
        let now = chrono::Utc::now().timestamp();
        let day = crate::learning::day_at(now)?;
        let first_day = crate::daily_store::game_puzzle_start(&day)?;
        let recent = day.parse::<chrono::NaiveDate>()?.pred_opt().unwrap().to_string();
        let expired = first_day.parse::<chrono::NaiveDate>()?.pred_opt().unwrap().to_string();
        let tx = db.transaction()?;
        publish_test_mate(&tx, "corrected", &recent)?;
        assert!(prepare_study(&tx, &first_day, &day)?);
        let (puzzle, version, card): (String, String, String) = tx.query_row(
            "SELECT p.puzzle,p.version,s.card FROM game_puzzle_collection p JOIN game_puzzle_study s USING(puzzle)",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        tx.commit()?;

        let launch = || Start {
            dataset: dataset.clone(), puzzle: puzzle.clone(), revision: version.clone(),
            request: "12345678-9012-3456-7890-123456789012".into(), practice: true,
        };
        let issued = serde_json::to_value(start(&mut db, launch())?)?;
        while !crate::queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_test_day(&mut db, now)?;
        assert_eq!(crate::daily_store::order::head(&db, &day)?.unwrap().card, card);

        let mut publisher = crate::Database::open(&path)?;
        publisher.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name, .. } | AuthAction::Insert { table_name }
            | AuthAction::Update { table_name, .. } | AuthAction::Delete { table_name }
                if matches!(table_name, "learning" | "attempts" | "games" | "jobs"
                    | "game_puzzle_study_seed" | "queue_pending" | "queue_issued" | "queue_state") =>
            {
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        let correct = |db: &mut Connection, date: &str| -> Result<()> {
            let tx = db.transaction()?;
            publish_test_mate(&tx, "corrected", date)?;
            tx.commit()?;
            Ok(())
        };
        correct(&mut publisher, &expired)?;
        let changes = publisher.total_changes();
        correct(&mut publisher, &expired)?;
        assert_eq!(publisher.total_changes(), changes, "Publication replay writes nothing");
        let changes = db.total_changes();
        assert_eq!(serde_json::to_value(start(&mut db, launch())?)?, issued);
        assert_eq!(db.total_changes(), changes, "Start keeps its issued receipt across a date correction");

        let next = || crate::study::Next { dataset: Some(dataset.clone()), after: None };
        if source.is_none() {
            match crate::review::next_at(&mut db, next(), now) {
                Ok(None) => (),
                Err(error) if error.is::<crate::review::Preparing>() => (),
                Ok(Some(_)) => panic!("The published Daily order offered a game with a corrected expired date"),
                Err(error) => return Err(error),
            }
            crate::daily_store::prepare_test_day(&mut db, now)?;
        }
        let offer = if source.is_none() {
            crate::review::next_at(&mut db, next(), now)?
        } else {
            crate::review::next_requested(&mut db, (next(), source))?
        };
        assert!(offer.is_none(), "Queue offered a game with a corrected expired date");
        assert_eq!(
            db.query_row(
                "SELECT p.version,q.game_played_day,i.played_day FROM game_puzzle_collection p
                 JOIN game_puzzle_study_intake i USING(puzzle) JOIN prepared_queue q ON q.card_id=?2
                 WHERE p.puzzle=?1",
                (&puzzle, &card), |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)),
            )?,
            (version, expired.clone(), expired),
        );
        assert_eq!(db.query_row("SELECT count(*) FROM attempts", [], |row| row.get::<_, i64>(0))?, 0);

        correct(&mut publisher, &recent)?;
        let offer = if source.is_none() {
            crate::daily_store::prepare_test_day(&mut db, now)?;
            crate::review::next_at(&mut db, next(), now)?
        } else {
            crate::review::next_requested(&mut db, (next(), source))?
        }.unwrap();
        assert_eq!(crate::study_store::test_attempt_card(&db, offer.attempt)?, card);
        Ok(())
    }

    fn corrected_retained_date_fences_game_offer(
        source: Option<crate::queue_store::TacticSource>, replace_recipe: bool,
    ) -> Result<()> {
        use crate::game_tactic_publication::{QualifiedGameTactic, publish_qualified_game_tactic};
        use crate::games::missed_tactics::Verdict;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("retained-date.sqlite3");
        let now = chrono::Utc::now().timestamp();
        let day = crate::learning::day_at(now)?;
        let recent = day.parse::<chrono::NaiveDate>()?.pred_opt().unwrap();
        let expired = crate::daily_store::game_puzzle_start(&day)?
            .parse::<chrono::NaiveDate>()?.pred_opt().unwrap();
        let game = "retained-correction";
        let label = PuzzleTheme::MateInOne.label();
        let proof = chess::mates::prove(&chess::position(MATE_FEN)?, Instant::now() + Duration::from_secs(2))?.unwrap();
        assert!(proof.routes.len() > 1);
        let movement = "g6h6";
        let exercise = |version: &str, count| PublishedExercise::from_source(
            "exercise", "retained-date", version.to_owned(), Route { fen: MATE_FEN.into(), moves: proof.routes[0].clone() },
        )?.with_branches(proof.routes.iter().take(count).map(|moves| Branch {
            moves: moves.clone(), endings: vec![], checkmate_finish: true,
        }).collect());
        let old = exercise("1", 1)?;
        let revised = exercise("2", 2)?;
        let current = if replace_recipe { &revised } else { &old };

        let mut predecessor = crate::Database::predecessor(&path, crate::db::GAME_MATERIAL_VERDICT_SCHEMA)?;
        let tx = predecessor.transaction()?;
        crate::games::test_puzzle_game(&tx, game, Some(&recent.to_string()))?;
        let card = crate::catalog::apply_tactic(&tx, &crate::catalog::prepare_tactic(crate::catalog::TacticInput {
            name: label, route: old.route(), answers: &old.route().moves,
            source: Some((game, 7, movement)),
        })?)?;
        full_line_store::bind_existing_card(&tx, &old, &card)?;
        crate::catalog::extend_game_puzzle_recency(&tx, &card, Some(recent))?;
        tx.execute(
            "INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,found,motif,mate,first_piece,verified_motif)
             VALUES(?1,7,?2,?3,?4,0,?5,1,'queen',?5)",
            (game, old.key(), old.version(), recent.to_string(), label),
        )?;
        tx.execute("INSERT INTO learning VALUES(?1,2.0,3.0,?2,?3)", (&card, now - 172800, now - 86400))?;
        tx.commit()?;
        drop(predecessor);
        crate::Database::migrate_games(&path)?;

        let mut db = crate::Database::init(&path)?;
        let dataset = crate::db::dataset(&db)?;
        let schedule = crate::db::learning_snapshot(&db, &card)?;
        assert!(schedule.is_some());
        assert!(study_binding(&db, old.key())?.is_none());
        let launch = || Start {
            dataset: dataset.clone(), puzzle: old.key().to_owned(), revision: old.version().to_owned(),
            request: "12345678-9012-3456-7890-123456789012".into(), practice: true,
        };
        let issued = serde_json::to_value(start(&mut db, launch())?)?;
        while !crate::queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_test_day(&mut db, now)?;
        assert_eq!(crate::daily_store::order::head(&db, &day)?.unwrap().card, card);

        let mut publisher = crate::Database::open(&path)?;
        publisher.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Update {
                table_name: "game_puzzle_study", column_name: "publication_current" | "needs_rebind",
            } if context.accessor == Some("fence_revised_full_line_game_study") => Authorization::Allow,
            AuthAction::Read { table_name, .. } | AuthAction::Insert { table_name }
            | AuthAction::Update { table_name, .. } | AuthAction::Delete { table_name }
                if matches!(table_name, "attempts" | "game_puzzle_study_seed" | "game_puzzle_tactics_grade" | "jobs") => {
                    eprintln!("Retained publication crossed {table_name} via {:?}", context.accessor);
                    Authorization::Deny
                }
            AuthAction::Insert { table_name } | AuthAction::Update { table_name, .. }
            | AuthAction::Delete { table_name } if matches!(table_name, "learning" | "game_puzzle_study") => {
                eprintln!("Retained publication wrote {table_name} via {:?}", context.accessor);
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        let correct = |db: &mut Connection, date: chrono::NaiveDate, replace: bool| -> Result<()> {
            let tx = db.transaction()?;
            publish_qualified_game_tactic(&tx, QualifiedGameTactic {
                game, ply: 7, played: movement, label, theme: PuzzleTheme::MateInOne, day: Some(date),
                exercise: current, demonstration: &current.route().moves, material_gain: None,
                verdict: Verdict::Mate, existing_study_card: (!replace).then_some(card.as_str()),
            })?;
            tx.commit()?;
            Ok(())
        };
        correct(&mut publisher, expired, replace_recipe)?;
        let writes = publisher.total_changes();
        correct(&mut publisher, expired, false)?;
        assert_eq!(publisher.total_changes(), writes, "Re-linking the accepted correction writes nothing");
        assert_eq!(serde_json::to_value(start(&mut db, launch())?)?, issued);
        assert_eq!(db.query_row(
            "SELECT (SELECT count(*) FROM game_puzzle_study), (SELECT count(*) FROM game_puzzle_tactics_grade),
                    (SELECT count(*) FROM attempts), (SELECT count(*) FROM queue_pending), (SELECT count(*) FROM queue_issued)",
            [], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?, row.get::<_, i64>(4)?)),
        )?, (0, 0, 0, 0, 0));
        let next = || crate::study::Next { dataset: Some(dataset.clone()), after: None };
        let offer = |db: &mut Connection, when| if source.is_none() {
            crate::review::next_at(db, next(), when)
        } else {
            crate::review::next_requested(db, (next(), source))
        };
        match offer(&mut db, now) {
            Ok(None) => (),
            Err(error) if source.is_none() && error.is::<crate::review::Preparing>() => (),
            Ok(Some(_)) => panic!("An already scheduled game remained eligible after its accepted date correction"),
            Err(error) => return Err(error),
        }
        let check_at = if source.is_none() && replace_recipe {
            assert!(db.query_row(
                "SELECT p.availability_version>d.high_water FROM prepared_queue p CROSS JOIN daily_day d
                 WHERE p.card_id=?1 AND d.day=?2", (&card, &day), |row| row.get::<_, bool>(0),
            )?, "The revised exercise stays beyond the current day's prepared intake fence");
            crate::learning::next_study_day(now)?.0
        } else {
            now
        };
        crate::daily_store::prepare_test_day(&mut db, check_at)?;
        assert!(offer(&mut db, check_at)?.is_none(),
            "An already scheduled game remained eligible after its accepted date correction");
        assert_eq!(db.query_row(
            "SELECT game_played_day FROM prepared_queue WHERE card_id=?1", [&card], |row| row.get::<_, String>(0),
        )?, expired.to_string());
        assert_eq!(crate::db::learning_snapshot(&db, &card)?, schedule);

        correct(&mut publisher, recent, false)?;
        crate::daily_store::prepare_test_day(&mut db, check_at)?;
        let restored = offer(&mut db, check_at)?.unwrap();
        assert_eq!(crate::study_store::test_attempt_card(&db, restored.attempt)?, card);
        let crate::study::Activity::FullLine { puzzle, .. } = restored.activity else {
            panic!("The recovered card must retain its verified full line");
        };
        let issued_version = full_line_store::load(&db, puzzle.play)?.version;
        assert_eq!(issued_version, current.version());
        Ok(())
    }

    #[test]
    fn corrected_game_date_fences_prepared_daily_next_before_intake() -> Result<()> {
        corrected_date_fences_game_offer(None)?;
        for replace_recipe in [false, true] {
            corrected_retained_date_fences_game_offer(None, replace_recipe)?;
        }
        Ok(())
    }

    #[test]
    fn corrected_game_date_fences_explicit_games_backlog_before_intake() -> Result<()> {
        let games = Some(crate::queue_store::TacticSource::Games);
        corrected_date_fences_game_offer(games)?;
        for replace_recipe in [false, true] {
            corrected_retained_date_fences_game_offer(games, replace_recipe)?;
        }
        Ok(())
    }

    #[test]
    fn capture_confirmation_preserves_newer_game_miss() -> Result<()> {
        confirm_with_newer_miss(true)?;
        confirm_with_newer_miss(false)
    }

    fn confirm_with_newer_miss(correct: bool) -> Result<()> {
        use crate::study::{GamePuzzleStudyEffect, Next};
        let directory = tempfile::tempdir()?;
        let mut db = crate::Database::init(&directory.path().join("shared-game.sqlite3"))?;
        let dataset = crate::db::dataset(&db)?;
        let now = chrono::Utc::now().timestamp();
        let today = crate::learning::day_at(now)?;
        let newest = today.parse::<chrono::NaiveDate>()?;
        let oldest = newest.pred_opt().unwrap();
        let movement = "f7e8";
        let route = Route { fen: MATE_FEN.into(), moves: vec![movement.into()] };
        let exercise = PublishedExercise::from_source("exercise", "shared", "1".into(), route)?
            .with_branches(vec![Branch { moves: vec![movement.into()], endings: vec![], checkmate_finish: true }])?;
        let tx = db.transaction()?;
        let card = crate::catalog::apply_tactic(&tx, &crate::catalog::prepare_tactic(crate::catalog::TacticInput {
            name: "Shared game lesson", route: exercise.route(), answers: &exercise.route().moves,
            source: Some(("earlier", 7, movement)),
        })?)?;
        full_line_store::bind_existing_card(&tx, &exercise, &card)?;
        for (game, day) in [("earlier", oldest), ("later", newest)] {
            link_exercise(&tx, game, 7, Some(day), "Shared game lesson", Some(PuzzleTheme::MateInOne), "g6h6", &exercise, false)?;
        }
        assert!(prepare_study(&tx, &crate::daily_store::game_puzzle_start(&today)?, &today)?);
        assert_eq!(study_binding(&tx, exercise.key())?.unwrap().card, card);

        tx.execute("UPDATE cards SET tactic_captured=1 WHERE id=?1", [&card])?;
        tx.commit()?;
        while !crate::queue_store::seed_batch(&mut db)? {}
        let finish = |db: &mut Connection, id, played| -> Result<_> {
            let play = start(db, Start {
                dataset: dataset.clone(), puzzle: exercise.key().into(), revision: exercise.version().into(),
                request: format!("00000000-0000-0000-0000-{id:012}"), practice: true,
            })?;
            Ok(crate::review::move_full_line_at(db, crate::full_line::Move {
                dataset: dataset.clone(), play: play.play, step: 0, played,
            }, crate::review::FullLineSurface::Tactics { first_card: crate::lichess_play::first_card }, now)?
                .view.result.unwrap().game_study.unwrap())
        };

        assert!(matches!(finish(&mut db, 1, Some(movement.into()))?, GamePuzzleStudyEffect::ReviewQueued));
        for other in ["a", "b", "c"] {
            crate::opening_retry::completed(&db, other)?;
        }
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let active = crate::review::next_at(&mut db, Next { dataset: Some(dataset.clone()), after: None }, now)?.unwrap();
        assert!(crate::capture_recall::granted(&db, &card, active.attempt)?);
        let play = full_line_store::for_review(&db, active.attempt)?.unwrap();
        assert!(matches!(finish(&mut db, 2, None)?, GamePuzzleStudyEffect::ReviewQueued));
        let pending = |db: &Connection| -> Result<Option<(i64,bool,i64,i64)>> {
            Ok(db.query_row(
                "SELECT obligation,immediate,available_after,accepted_at FROM queue_pending WHERE card_id=?1",
                [&card], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            ).optional()?)
        };
        let newer = pending(&db)?;
        assert!(matches!(newer, Some((id, true, _, _)) if id < 0));
        for replay in [false, true] {
            let changes = db.total_changes();
            let result = crate::review::move_full_line_at(&mut db, crate::full_line::Move {
                dataset: dataset.clone(), play, step: 0, played: correct.then(|| movement.into()),
            }, crate::review::FullLineSurface::Study, now + 60)?;
            assert!(result.view.result.is_some());
            assert_eq!(crate::capture_recall::needs_confirmation(&db, &card)?, !correct);
            assert_eq!(pending(&db)?, newer, "confirmation changed a newer miss");
            if replay { assert_eq!(db.total_changes(), changes); }
        }
        Ok(())
    }

    #[test]
    fn shared_occurrences_keep_one_card_and_the_newest_exact_date_until_the_last_withdrawal() -> Result<()> {
        use crate::study::{GamePuzzleStudyEffect, Next};
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

        let directory = tempfile::tempdir()?;
        let mut db = crate::Database::init(&directory.path().join("shared-game.sqlite3"))?;
        let dataset = crate::db::dataset(&db)?;
        let now = chrono::Utc::now().timestamp();
        let today = crate::learning::day_at(now)?;
        let newest = today.parse::<chrono::NaiveDate>()?;
        let oldest = newest.pred_opt().unwrap();
        let movement = "f7e8";
        let route = Route { fen: MATE_FEN.into(), moves: vec![movement.into()] };
        let exercise = PublishedExercise::from_source("exercise", "shared", "1".into(), route)?
            .with_branches(vec![Branch { moves: vec![movement.into()], endings: vec![], checkmate_finish: true }])?;
        let tx = db.transaction()?;
        let card = crate::catalog::apply_tactic(&tx, &crate::catalog::prepare_tactic(crate::catalog::TacticInput {
            name: "Shared game lesson", route: exercise.route(), answers: &exercise.route().moves,
            source: Some(("earlier", 7, movement)),
        })?)?;
        full_line_store::bind_existing_card(&tx, &exercise, &card)?;
        for (game, day) in [("earlier", oldest), ("later", newest)] {
            link_exercise(&tx, game, 7, Some(day), "Shared game lesson", Some(PuzzleTheme::MateInOne), "g6h6", &exercise, false)?;
        }
        assert!(prepare_study(&tx, &crate::daily_store::game_puzzle_start(&today)?, &today)?);
        assert_eq!(study_binding(&tx, exercise.key())?.unwrap().card, card);
        publish(&tx, "unbound", 7, None, PuzzleTheme::Unclassified, "g6h6", MATE_FEN,
            exercise.branches().to_vec(), false)?;
        tx.commit()?;

        let withdraw = |db: &mut Connection, game: &str, enrolled: bool| -> Result<()> {
            let tx = db.transaction()?;
            tx.flush_prepared_statement_cache();
            let deleting = AtomicBool::new(false);
            tx.authorizer(Some(move |context: AuthContext<'_>| match context.action {
                AuthAction::Select => {
                    deleting.store(false, Relaxed);
                    Authorization::Allow
                }
                AuthAction::Delete { table_name: "game_puzzle_collection" } => {
                    deleting.store(true, Relaxed);
                    Authorization::Allow
                }
                AuthAction::Read { table_name: "game_puzzle_collection", .. } if !deleting.load(Relaxed) =>
                    Authorization::Deny,
                AuthAction::Read { table_name, .. } | AuthAction::Insert { table_name }
                | AuthAction::Update { table_name, .. } | AuthAction::Delete { table_name }
                    if !enrolled && matches!(table_name, "attempts" | "learning" | "cards" | "lichess_cards"
                        | "prepared_queue" | "queue_pending" | "queue_issued" | "daily_clock" | "daily_day") =>
                    Authorization::Deny,
                _ => Authorization::Allow,
            }));
            assert!(has_occurrence(&tx, game, 7).is_err());
            withdraw_material(&tx, game, 7)?;
            let writes = tx.total_changes();
            withdraw_material(&tx, game, 7)?;
            assert_eq!(tx.total_changes(), writes, "A repeated withdrawal has no effects");
            tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
            tx.commit()?;
            Ok(())
        };
        withdraw(&mut db, "unbound", false)?;
        assert!(!has_occurrence(&db, "unbound", 7)?);

        let finish = |db: &mut Connection, id, played| -> Result<_> {
            let play = start(db, Start {
                dataset: dataset.clone(), puzzle: exercise.key().into(), revision: exercise.version().into(),
                request: format!("00000000-0000-0000-0000-{id:012}"), practice: true,
            })?;
            Ok(crate::review::move_full_line_at(db, crate::full_line::Move {
                dataset: dataset.clone(), play: play.play, step: 0, played,
            }, crate::review::FullLineSurface::Tactics { first_card: crate::lichess_play::first_card }, now)?
                .view.result.unwrap().game_study.unwrap())
        };
        assert!(matches!(finish(&mut db, 1, Some(movement.into()))?, GamePuzzleStudyEffect::Scheduled));
        assert!(matches!(finish(&mut db, 2, None)?, GamePuzzleStudyEffect::ReviewQueued));
        let projection = |db: &Connection| -> Result<(String, bool, i64)> {
            Ok(db.query_row(
                "SELECT p.game_played_day,p.game_recency_exempt,
                    (SELECT count(*) FROM queue_pending WHERE card_id=p.card_id AND immediate=1)
                 FROM prepared_queue p WHERE p.card_id=?1",
                [&card], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        };
        assert_eq!(projection(&db)?, (today.clone(), true, 1));
        withdraw(&mut db, "earlier", true)?;
        assert_eq!(projection(&db)?, (today.clone(), true, 1));
        assert!(matches!(finish(&mut db, 3, Some(movement.into()))?, GamePuzzleStudyEffect::AlreadyCounted));

        while !crate::queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let active = crate::review::next_at(&mut db, Next { dataset: Some(dataset.clone()), after: None }, now)?.unwrap();
        assert_eq!(crate::study_store::test_attempt_card(&db, active.attempt)?, card);
        let play = full_line_store::for_review(&db, active.attempt)?.unwrap();
        assert_eq!(db.query_row(
            "SELECT count(*) FROM queue_issued WHERE card_id=?1 AND immediate=1", [&card], |row| row.get::<_, i64>(0),
        )?, 1);
        withdraw(&mut db, "later", true)?;
        assert_eq!(projection(&db)?, (today, false, 0));
        assert_eq!(db.query_row(
            "SELECT count(*) FROM queue_issued WHERE card_id=?1 AND immediate=1", [&card], |row| row.get::<_, i64>(0),
        )?, 0);
        let snapshot = crate::db::learning_snapshot(&db, &card)?;
        let settled = crate::review::move_full_line_at(&mut db, crate::full_line::Move {
            dataset, play, step: 0, played: Some(movement.into()),
        }, crate::review::FullLineSurface::Study, now + 60)?;
        assert!(settled.view.result.is_some());
        // The reused card remains independently available after collection withdrawal.
        assert_ne!(crate::db::learning_snapshot(&db, &card)?, snapshot);
        assert_eq!(db.query_row("SELECT count(*) FROM game_puzzle_tactics_grade", [], |row| row.get::<_, i64>(0))?, 1);
        Ok(())
    }

    #[test]
    fn retained_versions_of_one_shared_exercise_settle_without_grading_the_current_card() -> Result<()> {
        use crate::study::{GamePuzzleStudyEffect, FullLineOutcome};

        let directory = tempfile::tempdir()?;
        let mut db = crate::Database::init(&directory.path().join("shared-versions.sqlite3"))?;
        let dataset = crate::db::dataset(&db)?;
        let now = chrono::Utc::now().timestamp();
        let day = crate::learning::day_at(now)?.parse()?;
        let proof = chess::mates::prove(&chess::position(MATE_FEN)?, Instant::now() + Duration::from_secs(2))?.unwrap();
        let branches = |count| proof.routes.iter().take(count).map(|moves| Branch {
            moves: moves.clone(), endings: vec![], checkmate_finish: true,
        }).collect();
        assert!(proof.routes.len() > 1);
        let movement = &proof.routes[0][0];
        let exercise = |version, count| PublishedExercise::from_source("exercise", "versioned", version,
            Route { fen: MATE_FEN.into(), moves: proof.routes[0].clone() },
        )?.with_branches(branches(count));
        let old = exercise("1".into(), 1)?;
        let current = exercise("2".into(), 2)?;
        let tx = db.transaction()?;
        let card = crate::catalog::apply_tactic(&tx, &crate::catalog::prepare_tactic(crate::catalog::TacticInput {
            name: "Shared game lesson", route: old.route(), answers: &old.route().moves,
            source: Some(("earlier", 7, movement)),
        })?)?;
        full_line_store::bind_existing_card(&tx, &old, &card)?;
        link_exercise(&tx, "earlier", 7, Some(day), "Shared game lesson", Some(PuzzleTheme::MateInOne), "g6h6", &old, false)?;
        assert_eq!(enroll_issued(&tx, old.key(), old.version())?.as_deref(), Some(card.as_str()));
        crate::catalog::revise_game_fork(&tx, &card, &current, "Shared game lesson")?;
        link_exercise(&tx, "later", 7, Some(day), "Shared game lesson", Some(PuzzleTheme::MateInOne), "g6h6", &current, false)?;
        tx.commit()?;

        let settle = |db: &mut Connection, id, version: &str| -> Result<FullLineOutcome> {
            let play = start(db, Start {
                dataset: dataset.clone(), puzzle: current.key().into(), revision: version.into(),
                request: format!("00000000-0000-0000-0000-{id:012}"), practice: true,
            })?;
            let command = || crate::full_line::Move {
                dataset: dataset.clone(), play: play.play, step: 0, played: Some(movement.clone()),
            };
            let response = |db: &mut Connection| crate::review::move_full_line_at(db, command(),
                crate::review::FullLineSurface::Tactics { first_card: crate::lichess_play::first_card }, now);
            let settled = response(db)?;
            let writes = db.total_changes();
            assert_eq!(serde_json::to_value(response(db)?.view)?, serde_json::to_value(&settled.view)?);
            assert_eq!(db.total_changes(), writes);
            Ok(settled.view.result.unwrap())
        };
        let obsolete = settle(&mut db, 1, old.version())?;
        assert!(matches!(obsolete.rating, crate::learning::Rating::Good));
        assert!(matches!(obsolete.game_study, Some(GamePuzzleStudyEffect::Unavailable)));
        assert!(crate::db::learning_snapshot(&db, &card)?.is_none());
        let new = settle(&mut db, 2, current.version())?;
        assert!(matches!(new.game_study, Some(GamePuzzleStudyEffect::Scheduled)));
        assert!(crate::db::learning_snapshot(&db, &card)?.is_some());
        assert_eq!(db.query_row(
            "SELECT count(*) FROM game_puzzle_tactics_grade WHERE card=?1", [&card], |row| row.get::<_, i64>(0),
        )?, 1);
        assert_eq!(db.query_row(
            "SELECT publication_version FROM game_puzzle_study WHERE puzzle=?1 AND card=?2",
            (current.key(), &card), |row| row.get::<_, String>(0),
        )?, current.version());
        Ok(())
    }

    #[test]
    fn listing_the_canonical_exercise_transfers_the_alias_enrollment_and_keeps_the_daily_grade() -> Result<()> {
        use crate::study::GamePuzzleStudyEffect;

        let directory = tempfile::tempdir()?;
        let mut db = crate::Database::init(&directory.path().join("canonical-address.sqlite3"))?;
        let dataset = crate::db::dataset(&db)?;
        let now = chrono::Utc::now().timestamp();
        let today = crate::learning::day_at(now)?;
        let newer = today.parse::<chrono::NaiveDate>()?;
        let older = crate::daily_store::game_puzzle_start(&today)?
            .parse::<chrono::NaiveDate>()?.pred_opt().unwrap();
        let oldest = older.pred_opt().unwrap();
        let movement = "f7e8";
        let exercise = |key| PublishedExercise::from_source("exercise", key, "1".into(), Route {
            fen: MATE_FEN.into(), moves: vec![movement.into()],
        })?.with_branches(vec![Branch { moves: vec![movement.into()], endings: vec![], checkmate_finish: true }]);
        let canonical = exercise("canonical")?;
        let alias = exercise("alias")?;
        let tx = db.transaction()?;
        let card = crate::catalog::apply_tactic(&tx, &crate::catalog::prepare_tactic(crate::catalog::TacticInput {
            name: "Shared game lesson", route: canonical.route(), answers: &canonical.route().moves,
            source: Some(("earlier", 7, movement)),
        })?)?;
        full_line_store::bind_existing_card(&tx, &canonical, &card)?;
        full_line_store::publish(&tx, &alias)?;
        link_exercise(&tx, "earlier", 7, Some(newer), "Shared game lesson", Some(PuzzleTheme::MateInOne), "g6h6", &alias, false)?;
        tx.commit()?;
        let finish = |db: &mut Connection, id, exercise: &PublishedExercise, played| -> Result<_> {
            let play = start(db, Start {
                dataset: dataset.clone(), puzzle: exercise.key().into(), revision: exercise.version().into(),
                request: format!("00000000-0000-0000-0000-{id:012}"), practice: true,
            })?;
            Ok(crate::review::move_full_line_at(db, crate::full_line::Move {
                dataset: dataset.clone(), play: play.play, step: 0, played,
            }, crate::review::FullLineSurface::Tactics { first_card: crate::lichess_play::first_card }, now)?
                .view.result.unwrap().game_study.unwrap())
        };
        assert!(matches!(finish(&mut db, 1, &alias, Some(movement.into()))?, GamePuzzleStudyEffect::Scheduled));
        assert!(matches!(finish(&mut db, 2, &alias, None)?, GamePuzzleStudyEffect::ReviewQueued));
        let pending = |db: &Connection| -> Result<i64> {
            Ok(db.query_row("SELECT obligation FROM queue_pending WHERE card_id=?1 AND immediate=1", [&card], |r| r.get(0))?)
        };
        let played_day = |db: &Connection| -> Result<String> {
            Ok(db.query_row("SELECT game_played_day FROM prepared_queue WHERE card_id=?1", [&card], |r| r.get(0))?)
        };
        let obligation = pending(&db)?;
        let learned = crate::db::learning_snapshot(&db, &card)?;
        let tx = db.transaction()?;
        link_exercise(&tx, "later", 7, Some(older), "Shared game lesson", Some(PuzzleTheme::MateInOne), "g6h6", &canonical, false)?;
        assert_eq!(played_day(&tx)?, today, "An older canonical occurrence cannot replace the live newer alias date");
        assert!(prepare_study(&tx, &crate::daily_store::game_puzzle_start(&today)?, &today)?);
        tx.commit()?;
        assert_eq!(pending(&db)?, obligation);
        assert!(study_binding(&db, alias.key())?.is_none());
        assert_eq!(study_binding(&db, canonical.key())?.unwrap().card, card);
        assert_eq!(played_day(&db)?, today, "An older canonical occurrence cannot replace the live newer alias date");
        assert!(matches!(finish(&mut db, 3, &canonical, Some(movement.into()))?, GamePuzzleStudyEffect::AlreadyCounted));
        assert!(matches!(finish(&mut db, 4, &alias, Some(movement.into()))?, GamePuzzleStudyEffect::AlreadyCounted));
        assert_eq!(pending(&db)?, obligation);
        assert!(matches!(finish(&mut db, 5, &alias, None)?, GamePuzzleStudyEffect::ReviewQueued));
        assert_ne!(pending(&db)?, obligation);
        assert!(study_binding(&db, alias.key())?.is_none());
        let obligation = pending(&db)?;
        let tx = db.transaction()?;
        link_exercise(&tx, "earlier", 7, Some(oldest), "Shared game lesson", Some(PuzzleTheme::MateInOne), "g6h6", &alias, false)?;
        tx.commit()?;
        assert_eq!(played_day(&db)?, older.to_string());
        assert_eq!(pending(&db)?, obligation);

        let tx = db.transaction()?;
        // The canonical card was sourced from earlier. This occurrence
        // therefore has no active tactic at the local game/ply.
        assert!(!crate::catalog::active_game_material(&tx, "later", 7)?);
        crate::game_tactic_publication::exclude_material(&tx, "later", 7)?;
        assert!(!has_occurrence(&tx, "later", 7)?);
        assert!(crate::catalog::study_available(&tx, &card)?);
        tx.commit()?;
        assert_eq!(played_day(&db)?, oldest.to_string());
        assert_eq!(pending(&db)?, obligation);
        assert!(matches!(finish(&mut db, 6, &alias, Some(movement.into()))?, GamePuzzleStudyEffect::AlreadyCounted));
        assert!(matches!(finish(&mut db, 7, &alias, None)?, GamePuzzleStudyEffect::ReviewQueued));
        let tx = db.transaction()?;
        // The Catalog operation reports withdrawal to composition. It
        // cannot itself dispatch Queue commands. Existing projection triggers
        // still fence obsolete immediate work in the same transaction.
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        tx.flush_prepared_statement_cache();
        tx.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Delete { table_name: "queue_pending" | "queue_issued" }
                if ctx.accessor.is_none() => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        assert_eq!(exclude_training(&tx, "earlier", 7)?.as_deref(), Some(card.as_str()));
        tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        tx.rollback()?;
        assert!(crate::catalog::study_available(&db, &card)?);
        let tx = db.transaction()?;
        crate::game_tactic_publication::exclude_material(&tx, "earlier", 7)?;
        assert!(!crate::catalog::study_available(&tx, &card)?);
        tx.commit()?;
        assert!(!study_binding(&db, canonical.key())?.unwrap().current);
        assert_eq!(db.query_row("SELECT count(*) FROM queue_pending WHERE card_id=?1", [&card], |r| r.get::<_, i64>(0))?, 0);
        assert_eq!(crate::db::learning_snapshot(&db, &card)?, learned);
        assert_eq!(db.query_row("SELECT count(*) FROM game_puzzle_tactics_grade", [], |r| r.get::<_, i64>(0))?, 1);
        Ok(())
    }

    #[test]
    fn exhausted_intake_recovers_a_live_alias_when_the_new_canonical_version_is_unlisted() -> Result<()> {
        use crate::study::{GamePuzzleStudyEffect, Next};
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("alias-rebind.sqlite3");
        let mut db = crate::Database::init(&path)?;
        let dataset = crate::db::dataset(&db)?;
        let now = chrono::Utc::now().timestamp();
        let day = crate::learning::day_at(now)?;
        let first = crate::daily_store::game_puzzle_start(&day)?;
        let recent = day.parse::<chrono::NaiveDate>()?.pred_opt().unwrap();
        let proof = chess::mates::prove(&chess::position(MATE_FEN)?, Instant::now() + Duration::from_secs(2))?.unwrap();
        assert!(proof.routes.len() > 1);
        let movement = &proof.routes[0][0];
        let exercise = |key, version: &str, count| PublishedExercise::from_source(
            "exercise", key, version.to_owned(), Route { fen: MATE_FEN.into(), moves: proof.routes[0].clone() },
        )?.with_branches(proof.routes.iter().take(count).map(|moves| Branch {
            moves: moves.clone(), endings: vec![], checkmate_finish: true,
        }).collect());
        let alias = exercise("alias", "a1", 1)?;
        let canonical = exercise("canonical", "v1", 1)?;
        let revised = exercise("canonical", "v2", 2)?;
        let tx = db.transaction()?;
        let original_card = crate::catalog::apply_tactic(&tx, &crate::catalog::prepare_tactic(crate::catalog::TacticInput {
            name: "Shared game lesson", route: canonical.route(), answers: &canonical.route().moves,
            source: Some(("earlier", 7, movement)),
        })?)?;
        full_line_store::bind_existing_card(&tx, &canonical, &original_card)?;
        full_line_store::publish(&tx, &alias)?;
        link_exercise(&tx, "earlier", 7, Some(recent), "Shared game lesson", Some(PuzzleTheme::MateInOne), "g6h6", &alias, false)?;
        assert!(prepare_study(&tx, &first, &day)?);
        link_exercise(&tx, "later", 7, Some(recent), "Shared game lesson", Some(PuzzleTheme::MateInOne), "g6h6", &canonical, false)?;
        assert!(prepare_study(&tx, &first, &day)?);
        assert!(!prepare_study(&tx, &first, &day)?);
        tx.commit()?;

        let finish = |db: &mut Connection, id, played| -> Result<_> {
            let play = start(db, Start {
                dataset: dataset.clone(), puzzle: canonical.key().to_owned(), revision: canonical.version().to_owned(),
                request: format!("00000000-0000-0000-0000-{id:012}"), practice: true,
            })?;
            let result = crate::review::move_full_line_at(db, crate::full_line::Move {
                dataset: dataset.clone(), play: play.play, step: 0, played,
            }, crate::review::FullLineSurface::Tactics { first_card: crate::lichess_play::first_card }, now)?;
            Ok(result.view.result.unwrap().game_study.unwrap())
        };
        assert!(matches!(finish(&mut db, 1, Some(movement.clone()))?, GamePuzzleStudyEffect::Scheduled));
        assert!(matches!(finish(&mut db, 2, None)?, GamePuzzleStudyEffect::ReviewQueued));
        let schedule = crate::db::learning_snapshot(&db, &original_card)?;
        let pending = |db: &Connection| -> Result<i64> {
            Ok(db.query_row("SELECT count(*) FROM queue_pending WHERE card_id=?1 AND immediate=1", [&original_card], |r| r.get(0))?)
        };
        assert_eq!(pending(&db)?, 1);

        let mut worker = crate::Database::open(&path)?;
        let deleting = AtomicBool::new(false);
        worker.authorizer(Some(move |context: AuthContext<'_>| match context.action {
            AuthAction::Select => {
                deleting.store(false, Relaxed);
                Authorization::Allow
            }
            AuthAction::Delete { table_name: "game_puzzle_collection" } => {
                deleting.store(true, Relaxed);
                Authorization::Allow
            }
            AuthAction::Read { table_name: "game_puzzle_collection", .. } if !deleting.load(Relaxed) =>
                Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let tx = worker.transaction()?;
        crate::catalog::revise_game_fork(&tx, &original_card, &revised, "Independent revision")?;
        tx.commit()?;
        assert_eq!(pending(&db)?, 0);
        assert!(exact_study_publication(&db, canonical.key(), canonical.version())?.is_some());
        assert!(exact_study_publication(&db, revised.key(), revised.version())?.is_none());

        let tx = worker.transaction()?;
        assert!(has_occurrence(&tx, "later", 7).is_err());
        withdraw_material(&tx, "later", 7)?;
        let writes = tx.total_changes();
        withdraw_material(&tx, "later", 7)?;
        assert_eq!(tx.total_changes(), writes, "A repeated withdrawal has no effects");
        tx.commit()?;
        assert!(exact_study_publication(&db, canonical.key(), canonical.version())?.is_none());
        assert!(exact_study_publication(&db, alias.key(), alias.version())?.is_some());
        assert_eq!(pending(&db)?, 0);

        let tx = worker.transaction()?;
        assert!(prepare_study(&tx, &first, &day)?, "The canonical withdrawal must preserve the pending exact alias rebind");
        assert!(!prepare_study(&tx, &first, &day)?, "The exact rebind is consumed once");
        tx.commit()?;
        let recovered = study_binding(&db, alias.key())?.expect("The live alias must reenter Study automatically");
        assert!(recovered.owned && recovered.current);
        assert_ne!(recovered.card, original_card);
        assert_eq!(crate::db::learning_snapshot(&db, &original_card)?, schedule);
        assert_eq!(pending(&db)?, 0);
        assert!(crate::db::learning_snapshot(&db, &recovered.card)?.is_none());

        while !crate::queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let next = crate::review::next_at(&mut db, Next { dataset: Some(dataset), after: None }, now)?.unwrap();
        assert_eq!(crate::study_store::test_attempt_card(&db, next.attempt)?, recovered.card);
        let crate::study::Activity::FullLine { puzzle, .. } = next.activity else {
            panic!("Study must issue the still-published alias's full verified exercise");
        };
        assert_eq!(puzzle.puzzle, alias.key());
        assert_eq!(full_line_store::load(&db, puzzle.play)?.version, alias.version());
        Ok(())
    }

    #[test]
    fn game_intake_offers_recent_puzzles_after_regular_work_and_captures() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = crate::Database::init(&directory.path().join("intake.sqlite3"))?;
        let now = chrono::Utc::now().timestamp();
        let day = crate::learning::day_at(now)?;
        let first = crate::daily_store::game_puzzle_start(&day)?;
        let previous = first.parse::<chrono::NaiveDate>()?.pred_opt().unwrap().to_string();
        let tx = db.transaction()?;
        publish_test_mate(&tx, "outside", &previous)?;
        publish_test_mate(&tx, "inside", &first)?;
        for (id, captured) in [("ordinary",false),("captured",true)] {
            tx.execute(
                "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
                 VALUES(?1,'tactic',?1,'white',?2,?3,?4,?5)",
                params![id,MATE_FEN,chess::position_id(&chess::position(MATE_FEN)?),r#"["f7e8"]"#,captured],
            )?;
        }
        prepare_study(&tx, &first, &day)?;
        tx.commit()?;
        assert_eq!(db.query_row(
            "SELECT c.source_game_id FROM game_puzzle_study s JOIN cards c ON c.id=s.card",
            [], |row| row.get::<_, String>(0),
        )?, "inside");
        let dataset = crate::db::dataset(&db)?;
        let mut after = None;
        while !crate::queue_store::seed_batch(&mut db)? {}
        for expected in ["ordinary","captured","inside"] {
            crate::daily_store::prepare_test_day(&mut db, now)?;
            let review = crate::review::next_at(&mut db, crate::study::Next {
                dataset: Some(dataset.clone()), after,
            }, now)?.unwrap();
            let card = crate::study_store::test_attempt_card(&db, review.attempt)?;
            if expected == "inside" {
                assert_eq!(db.query_row(
                    "SELECT source_game_id FROM cards WHERE id=?1", [&card],
                    |row| row.get::<_, String>(0),
                )?, expected);
                assert!(matches!(review.activity, crate::study::Activity::FullLine { .. }));
                break;
            }
            assert_eq!(card, expected);
            crate::review::answer(&mut db, crate::study::AnswerIntentV1 {
                dataset: dataset.clone(), attempt: review.attempt,
                action: crate::study::AnswerAction::Play("f7e8".into()),
            })?;
            after = Some(review.attempt);
        }
        Ok(())
    }

    #[test]
    fn game_study_migration_enables_unfinished_launches_and_preserves_completed_receipts() -> Result<()> {
        for version in [
            crate::db::GAME_PUZZLE_COLLECTION_SCHEMA,
            crate::db::GAME_MATERIAL_VERDICT_SCHEMA,
        ] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("retained.sqlite3");
            let mut db = crate::Database::predecessor(&path, version)?;
            let tx = db.transaction()?;
            let exercise = PublishedExercise::from_source(
                "game-puzzle", "retained-test", "v1".into(),
                Route { fen: MATE_FEN.into(), moves: vec!["f7e8".into()] },
            )?;
            full_line_store::publish(&tx, &exercise)?;
            tx.execute(
                "INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,found,motif,mate)
                 VALUES('retained',7,?1,'v1','2025-01-01',0,'Mate',1)",
                [exercise.key()],
            )?;
            for (id, result) in [
                (1, Some(r#"{"rating":"Good","repeat":"None","due_day":null}"#)),
                (2, None),
                (3, None),
            ] {
                tx.execute(
                    "INSERT INTO lichess_plays(id,puzzle,version,mode,ply,result)
                     VALUES(?1,?2,'v1','practice',?3,?4)",
                    params![id,exercise.key(),i64::from(result.is_some()),result],
                )?;
                let request = id.to_string();
                tx.execute("INSERT INTO lichess_starts VALUES(?1,?2,1,?3,'v1')",
                    params![request,exercise.key(),id])?;
                if id != 3 {
                    tx.execute("INSERT INTO game_puzzle_launches VALUES(?1)", [request])?;
                }
            }
            tx.commit()?;
            drop(db);
            crate::Database::migrate_games(&path)?;
            let db = crate::Database::init(&path)?;
            assert_eq!(db.query_row("SELECT id FROM lichess_plays WHERE game_study=1", [],
                |row| row.get::<_,i64>(0))?, 2);
            assert!(full_line_store::load(&db, 1)?.result.is_some());
            assert_eq!(db.query_row("SELECT count(*) FROM learning", [],
                |row| row.get::<_,i64>(0))?, 0);
            assert_eq!(db.query_row("SELECT count(*) FROM game_puzzle_tactics_grade", [],
                |row| row.get::<_,i64>(0))?, 0);
        }
        Ok(())
    }

    #[test]
    fn older_game_reenters_normal_scheduling_and_next_day_can_grade_again() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = crate::Database::init(&directory.path().join("old-game.sqlite3"))?;
        let now = chrono::Utc::now().timestamp();
        let tomorrow = crate::learning::next_study_day(now)?.0;
        let tx = db.transaction()?;
        publish_test_mate(&tx, "older", "2022-01-01")?;
        tx.commit()?;
        let dataset = crate::db::dataset(&db)?;
        let (puzzle, revision): (String, String) = db.query_row(
            "SELECT puzzle,version FROM game_puzzle_collection", [],
            |row| Ok((row.get(0)?,row.get(1)?)),
        )?;
        let finish = |db: &mut Connection, when, id| -> Result<serde_json::Value> {
            let started = start(db, Start {
                dataset: dataset.clone(), puzzle: puzzle.clone(), revision: revision.clone(),
                request: format!("00000000-0000-0000-0000-{id:012}"), practice: true,
            })?;
            let reply = crate::review::move_full_line_at(db, crate::full_line::Move {
                dataset: dataset.clone(), play: started.play, step: 0, played: Some("f7e8".into()),
            }, crate::review::FullLineSurface::Tactics {
                first_card: crate::lichess_play::first_card,
            }, when)?;
            Ok(serde_json::to_value(reply.view.result)?)
        };
        assert_eq!(finish(&mut db, now, 1)?["game_study"], "scheduled");
        assert_eq!(finish(&mut db, now, 2)?["game_study"], "already_counted");
        assert_eq!(finish(&mut db, tomorrow, 3)?["game_study"], "scheduled");
        let (day_count, due): (i64, i64) = db.query_row(
            "SELECT (SELECT count(*) FROM game_puzzle_tactics_grade),due_at FROM learning", [],
            |row| Ok((row.get(0)?,row.get(1)?)),
        )?;
        assert_eq!(day_count, 2);

        let review_day = crate::learning::next_study_day(due)?.0;
        while !crate::queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_test_day(&mut db, review_day)?;
        let review = crate::review::next_at(&mut db, crate::study::Next {
            dataset: Some(dataset), after: None,
        }, review_day)?.unwrap();
        let crate::study::Activity::FullLine { puzzle: issued, .. } = review.activity else {
            panic!("The scheduled game should retain its full line");
        };
        assert_eq!(issued.puzzle, puzzle);
        Ok(())
    }

    #[test]
    fn legacy_card_due_exemption_tracks_current_collection_publication() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = crate::Database::init(&directory.path().join("legacy-game.sqlite3"))?;
        let now = chrono::Utc::now().timestamp();
        let day = crate::learning::day_at(now)?;
        let oldest = crate::daily_store::game_puzzle_start(&day)?;
        let played_day = oldest.parse::<chrono::NaiveDate>()?.pred_opt().unwrap();
        let route = Route { fen: MATE_FEN.into(), moves: vec!["f7e8".into()] };
        let branch = Branch {
            moves: route.moves.clone(),
            endings: Vec::new(),
            checkmate_finish: true,
        };
        let legacy = PublishedExercise::from_source("legacy-game", "legacy", "v1".into(), route)?
            .with_branches(vec![branch.clone()])?;
        let tx = db.transaction()?;
        let plan = crate::catalog::prepare_tactic(crate::catalog::TacticInput {
            name: "Legacy game puzzle",
            route: legacy.route(),
            answers: &legacy.route().moves,
            source: Some(("legacy", 7, "f7e8")),
        })?;
        let card = crate::catalog::apply_tactic(&tx, &plan)?;
        full_line_store::bind_existing_card(&tx, &legacy, &card)?;
        crate::catalog::publish_game_puzzle_day(&tx, &card, Some(played_day))?;
        tx.execute(
            "INSERT INTO learning VALUES(?1,2.0,3.0,?2,?3)",
            (&card, now - 300, now - 60),
        )?;
        tx.commit()?;

        let prepare_due = |db: &mut Connection, when| -> Result<bool> {
            while !crate::queue_store::seed_batch(db)? {}
            crate::daily_store::prepare_test_day(db, when)?;
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM daily_due q
                    JOIN daily_day d ON (d.day,d.due_head)=(q.day,q.generation)
                    WHERE d.day=?1 AND q.card_id=?2)",
                (&crate::learning::day_at(when)?, &card),
                |row| row.get(0),
            )?)
        };
        let publish_collection = |db: &mut Connection| -> Result<()> {
            let tx = db.transaction()?;
            publish(
                &tx, "legacy", 7, Some(played_day), PuzzleTheme::MateInOne, "g6h6", MATE_FEN,
                vec![branch.clone()], false,
            )?;
            let (puzzle, version): (String, String) = tx.query_row(
                "SELECT puzzle,version FROM game_puzzle_collection WHERE (game,ply)=('legacy',7)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(enroll_issued(&tx, &puzzle, &version)?.as_deref(), Some(card.as_str()));
            assert!(!study_binding(&tx, &puzzle)?.unwrap().owned);
            tx.commit()?;
            Ok(())
        };
        let original_due = prepare_due(&mut db, now)?;
        publish_collection(&mut db)?;
        let enrolled_due = prepare_due(&mut db, now)?;

        let tx = db.transaction()?;
        withdraw_material(&tx, "legacy", 7)?;
        tx.commit()?;
        assert!(crate::catalog::study_available(&db, &card)?);
        let withdrawn_due = prepare_due(&mut db, now)?;

        db.execute("DELETE FROM prepared_queue WHERE card_id=?1", [&card])?;
        db.execute("UPDATE prepared_queue_state SET ready=0,cursor=''", [])?;
        // Today's sequence fence can exclude a newly seeded projection for
        // unrelated reasons. Read Due after rollover as well.
        let tomorrow = crate::learning::next_study_day(now)?.0;
        let reseeded_due = prepare_due(&mut db, tomorrow)?;
        assert_eq!(
            [original_due, enrolled_due, withdrawn_due, reseeded_due],
            [false, true, false, false],
            "An aged legacy card requires current collection authority before and after reseeding",
        );
        let dataset = crate::db::dataset(&db)?;
        assert!(crate::review::next_at(&mut db, crate::study::Next {
            dataset: Some(dataset.clone()), after: None,
        }, tomorrow)?.is_none());

        publish_collection(&mut db)?;
        assert!(prepare_due(&mut db, tomorrow)?);
        assert_eq!(
            db.query_row(
                "SELECT stability,difficulty,last_at,due_at FROM learning WHERE card_id=?1",
                [&card],
                |row| Ok((row.get::<_, f64>(0)?, row.get::<_, f64>(1)?, row.get(2)?, row.get(3)?)),
            )?,
            (2.0, 3.0, now - 300, now - 60),
        );
        let review = crate::review::next_at(&mut db, crate::study::Next {
            dataset: Some(dataset), after: None,
        }, tomorrow)?.unwrap();
        assert_eq!(crate::study_store::test_attempt_card(&db, review.attempt)?, card);
        assert!(matches!(review.activity, crate::study::Activity::FullLine { .. }));
        Ok(())
    }

    #[test]
    fn independent_legacy_revisions_fence_game_study_and_recover_current_publication() -> Result<()> {
        use crate::catalog;
        use crate::study::GamePuzzleStudyEffect;

        for replace in [false, true] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("legacy-revision.sqlite3");
            let mut db = crate::Database::init(&path)?;
            let dataset = crate::db::dataset(&db)?;
            let now = chrono::Utc::now().timestamp();
            let day = crate::learning::day_at(now)?;
            let first_day = crate::daily_store::game_puzzle_start(&day)?;
            let played_day = day.parse::<chrono::NaiveDate>()?.pred_opt().unwrap();
            let board = chess::position(MATE_FEN)?;
            let proof = chess::mates::prove(&board, Instant::now() + Duration::from_secs(2))?.unwrap();
            let branch = |index: usize| Branch {
                moves: proof.routes[index].clone(),
                endings: Vec::new(),
                checkmate_finish: true,
            };
            let first = &proof.routes[0][0];
            let route = Route { fen: MATE_FEN.into(), moves: proof.routes[0].clone() };
            let legacy = PublishedExercise::from_source("legacy-game", "legacy", "v1".into(), route.clone())?
                .with_branches(vec![branch(0)])?;
            let revised = PublishedExercise::from_source("legacy-game", "legacy", "v2".into(), route)?
                .with_branches(vec![branch(0), branch(1)])?;

            let tx = db.transaction()?;
            let card = catalog::apply_tactic(&tx, &catalog::prepare_tactic(catalog::TacticInput {
                name: "Legacy game puzzle",
                route: legacy.route(),
                answers: &legacy.route().moves,
                source: Some(("legacy", 7, first)),
            })?)?;
            full_line_store::bind_existing_card(&tx, &legacy, &card)?;
            publish(&tx, "legacy", 7, Some(played_day), PuzzleTheme::MateInOne, "g6h6", MATE_FEN, vec![branch(0)], false)?;
            let (puzzle, version): (String, String) = tx.query_row(
                "SELECT puzzle,version FROM game_puzzle_collection WHERE (game,ply)=('legacy',7)",
                [], |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert!(prepare_study(&tx, &first_day, &day)?);
            assert!(!prepare_study(&tx, &first_day, &day)?);
            assert_eq!(study_binding(&tx, &puzzle)?.unwrap().card, card);
            tx.commit()?;

            let projection = |db: &Connection| -> Result<(bool, bool)> {
                Ok(db.query_row(
                    "SELECT game_recency_exempt,EXISTS(SELECT 1 FROM queue_pending WHERE card_id=?1 AND immediate=1)
                     FROM prepared_queue WHERE card_id=?1",
                    [&card], |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            };
            let reseed = |db: &mut Connection| -> Result<()> {
                db.execute("DELETE FROM prepared_queue WHERE card_id=?1", [&card])?;
                db.execute("UPDATE prepared_queue_state SET ready=0,cursor=''", [])?;
                while !crate::queue_store::seed_batch(db)? {}
                Ok(())
            };
            reseed(&mut db)?;
            assert_eq!(projection(&db)?, (true, false));
            crate::daily_store::prepare_test_day(&mut db, now)?;
            let active = crate::review::next_at(&mut db, crate::study::Next {
                dataset: Some(dataset.clone()), after: None,
            }, now)?.unwrap();
            assert_eq!(crate::study_store::test_attempt_card(&db, active.attempt)?, card);
            let active_play = full_line_store::for_review(&db, active.attempt)?.unwrap();

            let finish = |db: &mut Connection, request, played| -> Result<_> {
                let started = start(db, Start {
                    dataset: dataset.clone(), puzzle: puzzle.clone(), revision: version.clone(),
                    request: format!("00000000-0000-0000-0000-{request:012}"), practice: true,
                })?;
                Ok(crate::review::move_full_line_at(db, crate::full_line::Move {
                    dataset: dataset.clone(), play: started.play, step: 0, played,
                }, crate::review::FullLineSurface::Tactics {
                    first_card: crate::lichess_play::first_card,
                }, now)?.view.result.unwrap().game_study.unwrap())
            };
            assert!(matches!(finish(&mut db, 1, Some(first.clone()))?, GamePuzzleStudyEffect::Scheduled));
            assert!(matches!(finish(&mut db, 2, None)?, GamePuzzleStudyEffect::ReviewQueued));
            assert_eq!(projection(&db)?, (true, true));
            let learning = crate::db::learning_snapshot(&db, &card)?;

            let mut restricted = crate::Database::open(&path)?;
            restricted.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
                AuthAction::Read { table_name: "game_puzzle_collection" | "game_puzzle_study_intake", .. }
                | AuthAction::Insert { table_name: "game_puzzle_study_intake" }
                | AuthAction::Update { table_name: "game_puzzle_study_intake", .. }
                | AuthAction::Delete { table_name: "game_puzzle_study_intake" } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
            let tx = restricted.transaction()?;
            if replace {
                catalog::replace_game_fork_with_capture(&tx, &card, 7, MATE_FEN.into(), &legacy.route().moves)?;
            } else {
                // The leading move remains valid, but the issued full solution changes.
                catalog::revise_game_fork(&tx, &card, &revised, "Revised full line")?;
            }
            tx.commit()?;
            assert_eq!(full_line_store::published_version(&db, &card)?.as_deref(), (!replace).then_some("v2"));
            assert_eq!(projection(&db)?, (false, false), "The old game's Study effects must stop at the exact binding");
            assert_eq!(crate::db::learning_snapshot(&db, &card)?, learning);

            let settled = crate::review::move_full_line_at(&mut db, crate::full_line::Move {
                dataset: dataset.clone(), play: active_play, step: 0, played: None,
            }, crate::review::FullLineSurface::Study, now)?;
            assert!(matches!(settled.view.result.unwrap().rating, crate::learning::Rating::Again));
            assert_eq!(crate::db::learning_snapshot(&db, &card)?, learning);
            crate::review::complete_test_correction(&mut db, &dataset, active.attempt)?;
            assert_eq!(crate::db::learning_snapshot(&db, &card)?, learning);

            reseed(&mut db)?;
            assert_eq!(projection(&db)?, (false, false));
            crate::daily_store::prepare_test_day(&mut db, now)?;
            assert!(crate::review::next_at(&mut db, crate::study::Next {
                dataset: Some(dataset.clone()), after: Some(active.attempt),
            }, now)?.is_none());

            let tx = db.transaction()?;
            assert!(prepare_study(&tx, &first_day, &day)?, "The cursor has already passed the occurrence");
            let recovered = study_binding(&tx, &puzzle)?.unwrap();
            assert!(recovered.owned && recovered.current);
            assert_ne!(recovered.card, card);
            assert!(!prepare_study(&tx, &first_day, &day)?);
            tx.commit()?;
            assert_eq!(projection(&db)?, (false, false));
            assert_eq!(crate::db::learning_snapshot(&db, &card)?, learning);
            assert!(crate::db::learning_snapshot(&db, &recovered.card)?.is_none());

            crate::daily_store::prepare_test_day(&mut db, now)?;
            let next = crate::review::next_at(&mut db, crate::study::Next {
                dataset: Some(dataset), after: None,
            }, now)?.unwrap();
            assert_eq!(crate::study_store::test_attempt_card(&db, next.attempt)?, recovered.card);
            let crate::study::Activity::FullLine { puzzle: issued, .. } = next.activity else {
                panic!("Study must introduce the recovered collection solution");
            };
            assert_eq!(issued.puzzle, puzzle);
        }
        Ok(())
    }

    #[test]
    fn game_study_exhausted_cursor_does_not_scan_the_recent_archive() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let directory = tempfile::tempdir()?;
        let mut db = crate::Database::init(&directory.path().join("intake-bound.sqlite3"))?;
        db.execute_batch(
            "WITH RECURSIVE sample(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM sample WHERE n<10000)
             INSERT INTO lichess_versions(puzzle,version,fen,moves) SELECT printf('g%05d',n),'v','x','[]' FROM sample;
             INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,motif,mate)
             SELECT puzzle,0,puzzle,version,'2026-12-13','fixture',0 FROM lichess_versions;
             UPDATE game_puzzle_study_seed SET played_day='2026-12-13',game='g10000',ply=0;",
        )?;
        let steps = Arc::new(AtomicUsize::new(0));
        let counter = steps.clone();
        db.progress_handler(1, Some(move || {
            counter.fetch_add(1, Ordering::Relaxed);
            false
        }));
        let tx = db.transaction()?;
        assert!(!prepare_study(&tx, "2026-09-15", "2026-12-13")?);
        tx.commit()?;
        assert!(steps.load(Ordering::Relaxed) < 300, "Idle seed must seek past its cursor");
        Ok(())
    }

    #[test]
    fn retired_or_superseded_game_publications_do_not_accept_stale_study_work() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = crate::Database::init(&root.path().join("version.sqlite3"))?;
        let day = "2026-12-13";
        let board = chess::position(MATE_FEN)?;
        let proof = chess::mates::prove(&board, Instant::now()+Duration::from_secs(2))?.unwrap();
        let first = Branch { moves: proof.routes[0].clone(), endings: Vec::new(), checkmate_finish: true };
        let alternate = Branch { moves: proof.routes[1].clone(), endings: Vec::new(), checkmate_finish: true };
        let tx = db.transaction()?;
        publish(&tx, "versioned", 7, Some(day.parse()?), PuzzleTheme::MateInOne, "g6h6", MATE_FEN,
            vec![first.clone()], false)?;
        let (puzzle, version): (String, String) = tx.query_row(
            "SELECT puzzle,version FROM game_puzzle_collection", [], |row| Ok((row.get(0)?,row.get(1)?)),
        )?;
        let card = enroll_issued(&tx, &puzzle, &version)?.unwrap();
        tx.execute("UPDATE cards SET retired=1 WHERE id=?1", [&card])?;
        assert!(enroll_issued(&tx, &puzzle, &version)?.is_none());
        assert!(!crate::catalog::study_available(&tx, &card)?);
        tx.execute("UPDATE cards SET retired=0 WHERE id=?1", [&card])?;
        assert!(crate::queue_store::admit_game_puzzle_miss(&tx, &card, crate::queue_store::GamePuzzleMiss::for_play(123)?, 1)?);
        tx.commit()?;
        let now = chrono::Utc::now().timestamp();
        let dataset = crate::db::dataset(&db)?;
        while !crate::queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let study = crate::review::next_at(&mut db, crate::study::Next {
            dataset: Some(dataset.clone()), after: None,
        }, now)?.unwrap();
        let old_play = full_line_store::for_review(&db, study.attempt)?.unwrap();
        let tx = db.transaction()?;
        assert!(crate::queue_store::admit_game_puzzle_miss(&tx, &card, crate::queue_store::GamePuzzleMiss::for_play(124)?, 2)?);
        publish(&tx, "versioned", 7, Some(day.parse()?), PuzzleTheme::MateInOne, "g6h6", MATE_FEN,
            vec![first.clone(),alternate], false)?;
        assert!(!crate::catalog::study_available(&tx, &card)?);
        assert!(enroll_issued(&tx, &puzzle, &version)?.is_none());
        assert_eq!(tx.query_row("SELECT count(*) FROM queue_pending", [], |row| row.get::<_,i64>(0))?, 0);
        let published = study_publication(&tx, &puzzle, None)?.unwrap().version;
        assert_ne!(published, version);
        tx.commit()?;

        // Grade the current republication before the optional worker sees it.
        let started = start(&mut db, Start {
            dataset: dataset.clone(), puzzle, revision: published.clone(),
            request: "00000000-0000-0000-0000-000000000099".to_owned(), practice: true,
        })?;
        let reply = crate::review::move_full_line_at(&mut db, crate::full_line::Move {
            dataset: dataset.clone(), play: started.play, step: 0, played: Some(first.moves[0].clone()),
        }, crate::review::FullLineSurface::Tactics { first_card: crate::lichess_play::first_card },
        chrono::Utc::now().timestamp())?;
        assert!(matches!(reply.view.result.unwrap().game_study, Some(crate::study::GamePuzzleStudyEffect::Scheduled)));
        assert!(crate::catalog::study_available(&db, &card)?);
        assert_eq!(full_line_store::published_version(&db, &card)?.as_deref(), Some(published.as_str()));
        let schedule = |db: &Connection| -> Result<(i64, f32)> {
            Ok(db.query_row("SELECT due_at,stability FROM learning WHERE card_id=?1", [&card],
                |row| Ok((row.get(0)?,row.get(1)?)))?)
        };
        let before = schedule(&db)?;
        let reveal = crate::full_line::Move { dataset, play: old_play, step: 0, played: None };
        let old = crate::review::move_full_line_at(
            &mut db, reveal, crate::review::FullLineSurface::Study, now,
        )?;
        assert!(matches!(old.view.result.unwrap().rating, crate::learning::Rating::Again));
        assert_eq!(schedule(&db)?, before, "An older Study board cannot grade the replacement");
        assert_eq!(db.query_row("SELECT count(*) FROM queue_pending", [], |row| row.get::<_,i64>(0))?, 0);
        Ok(())
    }

}
