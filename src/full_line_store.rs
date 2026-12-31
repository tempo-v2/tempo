//! Addressed Store operations over the retained schema-18 full-line tables.
use crate::{
    chess::{self, Route},
    db,
    full_line::{Branch, InitialCard, Move, MoveReply, PublishedExercise, Step, Surface},
    study::{Conflict, FullLineOutcome, FullLineView},
};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

pub struct Play {
    pub puzzle: String,
    pub(crate) version: String,
    pub mode: String,
    pub review: Option<i64>,
    pub ply: usize,
    pub result: Option<FullLineOutcome>,
    pub route: Route,
    final_move: Option<String>,
    pub branches: Vec<Branch>,
    pub branch: Option<String>,
}

pub fn load(db: &Connection, id: i64) -> Result<Play> {
    let row = db
        .query_row(
            "SELECT p.puzzle,p.version,p.mode,p.review,p.ply,p.result,v.fen,v.moves,p.final_move,v.branches,p.branch
        FROM lichess_plays p JOIN lichess_versions v USING(puzzle,version) WHERE p.id=?1",
            [id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get(6)?,
                    r.get::<_, String>(7)?,
                    r.get(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, Option<String>>(10)?,
                ))
            },
        )
        .optional()?
        .ok_or(Conflict::Attempt)?;
    let branches: Vec<Branch> = row
        .9
        .map(|value| serde_json::from_str(&value))
        .transpose()?
        .unwrap_or_default();
    let moves = if let Some(branch) = row.10.as_deref() {
        branches
            .iter()
            .find(|line| line.moves.first().is_some_and(|root| root == branch))
            .ok_or(Conflict::Attempt)?
            .moves
            .clone()
    } else {
        serde_json::from_str(&row.7)?
    };
    Ok(Play {
        puzzle: row.0,
        version: row.1,
        mode: row.2,
        review: row.3,
        ply: row.4,
        result: row
            .5
            .map(|value| serde_json::from_str(&value))
            .transpose()?,
        route: Route { fen: row.6, moves },
        final_move: row.8,
        branches,
        branch: row.10,
    })
}
fn view(db: &Connection, id: i64) -> Result<FullLineView> {
    let Play {
        puzzle,
        mode,
        ply,
        result,
        mut route,
        final_move,
        branches,
        ..
    } = load(db, id)?;
    if let Some(last) = final_move {
        route.moves[ply - 1] = last;
    }
    let board = chess::board_at(&route, ply)?;
    let color = chess::color_name(chess::position(&route.fen)?.turn()).to_owned();
    let finished = result.is_some();
    Ok(FullLineView {
        correction: if result.as_ref().is_some_and(|value| matches!(value.rating, crate::learning::Rating::Again)) {
            crate::tactic_correction::view(db,"puzzle",id,false)?
        } else { None },
        dataset: db::dataset(db)?,
        play: id,
        puzzle,
        step: ply as i64,
        mode,
        fen: chess::fen(&board),
        color,
        legal: if finished {
            vec![]
        } else {
            chess::legal(&board)
        },
        last_move: ply.checked_sub(1).map(|last| route.moves[last].clone()),
        result,
        solution: finished.then_some(route),
        payoff: (finished && !branches.is_empty()).then_some(true),
    })
}

#[derive(Serialize)]
pub struct Pending {
    play: i64,
    puzzle: String,
}
pub fn pending(db: &Connection, after: i64) -> Result<Vec<Pending>> {
    let mut statement = db.prepare("SELECT id,puzzle FROM lichess_plays WHERE mode='first' AND result IS NULL AND id>?1 ORDER BY id LIMIT 50")?;
    let mut pending = statement.query_map([after], |r| Ok(Pending { play: r.get(0)?, puzzle: r.get(1)? }))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for play in crate::tactic_correction::pending_first(db, after)? {
        let puzzle = db.query_row("SELECT puzzle FROM lichess_plays WHERE id=?1 AND mode='first'", [play], |row| row.get(0))?;
        pending.push(Pending { play, puzzle });
    }
    pending.sort_unstable_by_key(|entry| entry.play);
    pending.truncate(50);
    Ok(pending)
}

pub(crate) fn first_play_pending(db: &Connection, puzzle: &str) -> Result<bool> {
    let play: Option<(i64, bool)> = db.query_row("SELECT id,result IS NULL FROM lichess_plays WHERE puzzle=?1 AND mode='first'",
        [puzzle], |row| Ok((row.get(0)?,row.get(1)?))).optional()?;
    match play {
        Some((id, unfinished)) => Ok(unfinished || crate::tactic_correction::pending(db, "puzzle", id)?),
        None => Ok(false),
    }
}

pub(crate) fn migrate_active_correction(db: &Connection, play: i64) -> Result<()> {
    let issued = load(db, play)?;
    if issued.result.as_ref().is_some_and(|value| matches!(value.rating, crate::learning::Rating::Again)) {
        let fen = chess::fen(&chess::board_at(&issued.route, issued.ply)?);
        crate::tactic_correction::start(db, "puzzle", play, &fen, &issued.route.moves[issued.ply..], false)?;
    }
    Ok(())
}

pub fn resume(db: &Connection, id: i64) -> Result<FullLineView> {
    view(db, id)
}
pub fn resume_tactics(db: &Connection, id: i64) -> Result<FullLineView> {
    check_surface(db, id, Surface::Tactics)?;
    view(db, id)
}
pub fn check_surface(db: &Connection, id: i64, surface: Surface) -> Result<()> {
    let mode: String = db
        .query_row("SELECT mode FROM lichess_plays WHERE id=?1", [id], |r| {
            r.get(0)
        })
        .optional()?
        .ok_or(Conflict::Attempt)?;
    ensure!(
        (mode == "study") == matches!(surface, Surface::Study),
        Conflict::Attempt
    );
    Ok(())
}

/// Accept at most one scheduled grade per practiced card and Study day. The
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

/// A pre-125 Start flag is retained only for immutable request comparison.

pub(crate) fn legacy_drill_request(db: &Connection, play: i64) -> Result<bool> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM game_puzzle_drills WHERE play=?1)",
        [play], |row| row.get(0))?)
}

pub(crate) fn is_game_practice(db: &Connection, play: i64) -> Result<bool> {
    Ok(db.query_row(
        "SELECT game_study FROM lichess_plays WHERE id=?1 AND mode='practice'",
        [play], |row| row.get(0),
    )?)
}

pub fn check_dataset(db: &Connection, dataset: &str) -> Result<()> {
    ensure!(db::dataset(db)? == dataset, Conflict::Dataset);
    Ok(())
}

pub(crate) fn review_for_play(db: &Connection, play: i64) -> Result<Option<i64>> {
    Ok(db.query_row("SELECT review FROM lichess_plays WHERE id=?1", [play], |row| row.get(0))?)
}

pub fn for_review(db: &Connection, review: i64) -> Result<Option<i64>> {
    Ok(db
        .query_row(
            "SELECT id FROM lichess_plays WHERE review=?1",
            [review],
            |r| r.get(0),
        )
        .optional()?)
}
pub(crate) struct ReviewProgress {
    pub play: i64,
    pub step: i64,
    pub version: String,
    pub finished: bool,
}

pub(crate) fn review_progress(db: &Connection, review: i64) -> Result<Option<ReviewProgress>> {
    Ok(db
        .query_row(
            "SELECT id,ply,version,result IS NOT NULL FROM lichess_plays WHERE review=?1",
            [review],
            |row| {
                Ok(ReviewProgress {
                    play: row.get(0)?,
                    step: row.get(1)?,
                    version: row.get(2)?,
                    finished: row.get(3)?,
                })
            },
        )
        .optional()?)
}

pub(crate) enum ReviewDisclosure {
    Ordinary,
    Finished,
    Blind { play: i64, step: i64, fen: String },
}

/// The issued board at the current unfinished Study step. This read does not
/// hydrate the exercise or interpret its answers.
pub(crate) fn blind_review_position(db: &Connection, review: i64) -> Result<ReviewDisclosure> {
    let progress = db
        .query_row(
            "SELECT id,ply,result IS NOT NULL,mode FROM lichess_plays WHERE review=?1",
            [review],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((play, step, finished, mode)) = progress else {
        return Ok(ReviewDisclosure::Ordinary);
    };
    ensure!(mode == "study", Conflict::Attempt);
    if finished {
        return Ok(ReviewDisclosure::Finished);
    }
    ensure!(
        (0..chess::MAX_PLIES as i64).contains(&step) && step % 2 == 0,
        Conflict::Attempt
    );
    let fen = if step == 0 {
        db.query_row(
            "SELECT CASE WHEN octet_length(v.fen)<=512 THEN v.fen END
             FROM lichess_plays p JOIN lichess_versions v USING(puzzle,version) WHERE p.id=?1",
            [play],
            |row| row.get::<_, Option<String>>(0),
        )
    } else {
        // Every unfinished accepted move advances two plies, and commit_move
        // stores the resulting board under that move's original step.
        db.query_row(
            "SELECT CASE WHEN octet_length(reply)<=16384 THEN
               CASE WHEN json_valid(reply) THEN
                 CASE WHEN json_extract(reply,'$.play')=?1 AND json_extract(reply,'$.step')=?2
                    AND json_extract(reply,'$.result') IS NULL AND json_type(reply,'$.fen')='text'
                    AND octet_length(json_extract(reply,'$.fen'))<=512
                   THEN json_extract(reply,'$.fen') END
               END
             END FROM lichess_moves WHERE play=?1 AND step=?2-2",
            (play, step),
            |row| row.get::<_, Option<String>>(0),
        )
    }
    .optional()?
    .flatten()
    .ok_or(Conflict::Attempt)?;
    Ok(ReviewDisclosure::Blind { play, step, fen })
}

pub(crate) fn published_version(db: &Connection, card: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT version FROM lichess_cards WHERE card=?1",
            [card],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn card_binding_matches(db: &Connection, card: &str, puzzle: &str, version: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM lichess_cards WHERE card=?1 AND (puzzle,version)=(?2,?3))",
        (card, puzzle, version),
        |row| row.get(0),
    )?)
}

pub(crate) fn practice_card(db: &Connection, puzzle: &str, version: &str) -> Result<Option<String>> {
    Ok(db.query_row(
        "SELECT card FROM lichess_cards WHERE puzzle=?1 AND version=?2",
        (puzzle, version), |r| r.get(0),
    ).optional()?)
}

pub(crate) fn game_study_card(db: &Connection, puzzle: &str) -> Result<Option<(String, String)>> {
    Ok(db.query_row(
        "SELECT card,version FROM lichess_cards WHERE puzzle=?1",
        [puzzle], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?)
}

pub(crate) fn published_binding_for_card(db: &Connection, card: &str) -> Result<Option<(String, String)>> {
    Ok(db.query_row(
        "SELECT puzzle,version FROM lichess_cards WHERE card=?1",
        [card], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?)
}

pub fn issue_review(db: &Connection, card: &str, review: i64) -> Result<()> {
    // Preparing a play insert authorizes its child foreign keys even when
    // an INSERT ... SELECT would produce zero rows. Only mapped cards need it.
    if let Some((puzzle, version)) = published_binding_for_card(db, card)? {
        db.execute(
            "INSERT INTO lichess_plays(puzzle,version,mode,review) VALUES(?1,?2,'study',?3)",
            params![puzzle, version, review],
        )?;
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CardPublication {
    pub puzzle: String,
    pub version: String,
    pub route: Route,
}

#[derive(Debug)]
pub(crate) struct InvalidCardPublication;

impl std::fmt::Display for InvalidCardPublication {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Published route is missing or exceeds the read limit")
    }
}

impl std::error::Error for InvalidCardPublication {}

pub(crate) fn card_publication(db: &Connection, card: &str) -> Result<Option<CardPublication>> {
    read_card_publication(db, card, i64::MAX, |row, column| row.get(column))
}

/// Bound both opaque publication identifiers before reading audit evidence.
pub(crate) fn audit_card_publication(
    db: &Connection,
    card: &str,
) -> Result<Option<CardPublication>> {
    read_card_publication(db, card, 1024, |row, column| {
        Ok(row.get_ref(column)?.as_str().ok().map(str::to_owned))
    })
}

fn read_card_publication(
    db: &Connection,
    card: &str,
    identifier_bytes: i64,
    text: impl Fn(&rusqlite::Row<'_>, usize) -> rusqlite::Result<Option<String>>,
) -> Result<Option<CardPublication>> {
    let row: Option<(
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = db
        .query_row(
            "WITH binding AS MATERIALIZED (
                 SELECT CASE WHEN octet_length(puzzle)<=?3 THEN puzzle END AS puzzle,
                        CASE WHEN octet_length(version)<=?3 THEN version END AS version
                 FROM lichess_cards WHERE card=?1
             )
             SELECT b.puzzle,b.version,
                    CASE WHEN octet_length(v.fen)<=256 THEN v.fen END,
                    CASE WHEN octet_length(v.moves)<=?2 THEN v.moves END
             FROM binding b LEFT JOIN lichess_versions v USING(puzzle,version)",
            params![card, chess::MAX_PLIES * 10 + 2, identifier_bytes],
            |row| Ok((text(row, 0)?, text(row, 1)?, text(row, 2)?, text(row, 3)?)),
        )
        .optional()?;
    row.map(|(puzzle, version, fen, moves)| {
        let (Some(puzzle), Some(version), Some(fen), Some(moves)) = (puzzle, version, fen, moves)
        else {
            return Err(InvalidCardPublication.into());
        };
        Ok(CardPublication {
            puzzle,
            version,
            route: Route {
                fen,
                moves: serde_json::from_str(&moves)?,
            },
        })
    })
    .transpose()
}

#[derive(PartialEq, Eq)]
pub(crate) struct RetainedMaterialLine {
    pub publication: CardPublication,
    pub branches: Option<String>,
}

/// Exact version and bounded raw branches for an addressed material audit.
pub(crate) fn retained_material_line(
    db: &Connection,
    card: &str,
) -> Result<Option<RetainedMaterialLine>> {
    let Some(publication) = audit_card_publication(db, card)? else {
        return Ok(None);
    };
    let branches = db.query_row(
        "SELECT branches FROM lichess_versions WHERE puzzle=?1 AND version=?2",
        params![publication.puzzle, publication.version],
        |row| row.get(0),
    )?;
    Ok(Some(RetainedMaterialLine { publication, branches }))
}

pub fn replay_start(
    db: &Transaction<'_>,
    request: &str,
    puzzle_key: &str,
    practice_requested: bool,
    catalog_revision: &str,
) -> Result<Option<i64>> {
    let prior: Option<(String, bool, i64, Option<String>)> = db
        .query_row(
            "SELECT puzzle,practice,play,revision FROM lichess_starts WHERE request=?1",
            [request],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    if let Some((puzzle, practice, id, revision)) = prior {
        ensure!(
            puzzle == puzzle_key
                && practice == practice_requested
                && revision.is_none_or(|revision| revision == catalog_revision),
            Conflict::Submission
        );
        return Ok(Some(id));
    }
    Ok(None)
}

pub fn start_published(
    db: &Transaction<'_>,
    request: &str,
    puzzle: &str,
    version: &str,
    practice: bool,
    revision: &str,
) -> Result<i64> {
    let existing = if practice {
        None
    } else {
        db.query_row(
            "SELECT id FROM lichess_plays WHERE puzzle=?1 AND mode='first'",
            [puzzle],
            |r| r.get(0),
        )
        .optional()?
    };
    if let Some(id) = existing {
        return save_start(db, request, puzzle, practice, revision, id);
    }
    let learned: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM lichess_cards WHERE puzzle=?1)",
        [puzzle], |r| r.get(0),
    )?;
    ensure!(learned == practice, Conflict::Attempt);
    if practice {
        start_practice(db, request, puzzle, version, revision)
    } else {
        db.execute(
            "INSERT INTO lichess_plays(puzzle,version,mode) VALUES (?1,?2,'first')",
            params![puzzle, version],
        )?;
        save_start(db, request, puzzle, false, revision, db.last_insert_rowid())
    }
}

pub(crate) const START_PRACTICE_SQL: &str =
    "INSERT INTO lichess_plays(puzzle,version,mode) VALUES (?1,?2,'practice')";

/// Issue an addressed, already-published exercise without enrollment.
pub(crate) fn start_practice(
    db: &Transaction<'_>, request: &str, puzzle: &str, version: &str, revision: &str,
) -> Result<i64> {
    db.execute(
        START_PRACTICE_SQL,
        params![puzzle, version],
    )?;
    save_start(db, request, puzzle, true, revision, db.last_insert_rowid())
}

pub(crate) const START_GAME_PRACTICE_SQL: &str =
    "INSERT INTO lichess_plays(puzzle,version,mode,game_study) VALUES (?1,?2,'practice',1)";

/// Issue an already validated game publication with durable grading intent.
pub(crate) fn start_game_practice(
    db: &Transaction<'_>, request: &str, puzzle: &str, version: &str,
) -> Result<i64> {
    db.execute(START_GAME_PRACTICE_SQL, params![puzzle, version])?;
    save_start(db, request, puzzle, true, version, db.last_insert_rowid())
}

fn save_start(
    db: &Transaction<'_>, request: &str, puzzle: &str, practice: bool, revision: &str, id: i64,
) -> Result<i64> {
    db.execute(
        "INSERT INTO lichess_starts(request,puzzle,practice,play,revision) VALUES (?1,?2,?3,?4,?5)",
        params![request, puzzle, practice, id, revision],
    )?;
    Ok(id)
}

/// Read only the addressed canonical route of one game puzzle for stopped backfill.
pub(crate) fn published_game_puzzle_route(
    tx: &Transaction<'_>, puzzle: &str, version: &str,
) -> Result<Route> {
    let (fen, moves): (String, String) = tx.query_row(
        "SELECT fen,moves FROM lichess_versions WHERE puzzle=?1 AND version=?2",
        params![puzzle, version],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(Route { fen, moves: serde_json::from_str(&moves)? })
}

/// Publish once inside the catalog import transaction. Issued rows retain this version.
pub fn publish(db: &Transaction<'_>, exercise: &PublishedExercise) -> Result<()> {
    let moves = serde_json::to_string(&exercise.route().moves)?;
    let branches = (!exercise.branches().is_empty())
        .then(|| serde_json::to_string(exercise.branches()))
        .transpose()?;
    let inserted = db.execute(
        "INSERT INTO lichess_versions(puzzle,version,fen,moves,branches) VALUES (?1,?2,?3,?4,?5)
         ON CONFLICT(puzzle,version) DO NOTHING",
        params![
            exercise.key(),
            exercise.version(),
            exercise.route().fen,
            moves,
            branches
        ],
    )?;
    if inserted == 0 {
        let same: bool = db.query_row(
            "SELECT fen=?3 AND moves=?4 AND branches IS ?5 FROM lichess_versions WHERE puzzle=?1 AND version=?2",
            params![
                exercise.key(),
                exercise.version(),
                exercise.route().fen,
                moves, branches
            ],
            |r| r.get(0),
        )?;
        ensure!(same, "Conflicting published full-line version");
    }
    Ok(())
}

/// Bind a published solution to a catalog card without replacing its Study identity.
pub fn bind_existing_card(
    db: &Transaction<'_>,
    exercise: &PublishedExercise,
    card: &str,
) -> Result<()> {
    ensure!(
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM cards WHERE id=?1 AND kind='tactic' AND fen=?2)",
            params![card, exercise.route().fen],
            |row| row.get::<_, bool>(0),
        )?,
        "Full-line solution does not match the tactic card"
    );
    publish(db, exercise)?;
    db.execute(
        "INSERT INTO lichess_cards(puzzle,version,card) VALUES (?1,?2,?3)
         ON CONFLICT(puzzle) DO NOTHING",
        params![exercise.key(), exercise.version(), card],
    )?;
    let matches = db.query_row(
        "SELECT version=?2 AND card=?3 FROM lichess_cards WHERE puzzle=?1",
        params![exercise.key(), exercise.version(), card],
        |row| row.get::<_, bool>(0),
    )?;
    ensure!(matches, "Conflicting full-line card registration");
    Ok(())
}

/// Register a new tactic for a previously published exercise in the caller's transaction.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "source-neutral registration exercised through Study by a second publisher fixture"
    )
)]
pub fn register_card(
    db: &Transaction<'_>,
    exercise: &PublishedExercise,
    title: &str,
) -> Result<String> {
    let initial = InitialCard {
        id: exercise.study_card_id()?,
        title: title.to_owned(),
    };
    let (fen, moves): (String, String) = db.query_row(
        "SELECT fen,moves FROM lichess_versions WHERE puzzle=?1 AND version=?2",
        params![exercise.key(), exercise.version()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    ensure!(
        fen == exercise.route().fen && moves == serde_json::to_string(&exercise.route().moves)?,
        "Conflicting published full-line version"
    );
    register_version(
        db,
        exercise.key(),
        exercise.version(),
        exercise.route(),
        &initial,
    )?;
    Ok(initial.id)
}

/// Re-delivery of the same exercise/version/card triple leaves the original card and title intact.
fn register_version(
    db: &Transaction<'_>,
    puzzle: &str,
    version: &str,
    route: &Route,
    initial: &InitialCard,
) -> Result<()> {
    let prior: Option<(String, String)> = db
        .query_row(
            "SELECT version,card FROM lichess_cards WHERE puzzle=?1",
            [puzzle],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((saved_version, saved_card)) = prior {
        ensure!(
            saved_version == version && saved_card == initial.id,
            "Conflicting full-line card registration"
        );
        return Ok(());
    }

    let board = chess::position(&route.fen)?;
    let first = route
        .moves
        .first()
        .ok_or_else(|| anyhow::anyhow!("Missing full-line solver move"))?;
    // The card primary key rejects an occupied identity before changing any existing card.
    db.execute(
        "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
        VALUES (?1,'tactic',?2,?3,?4,?5,?6)",
        params![
            initial.id,
            initial.title,
            chess::color_name(board.turn()),
            route.fen,
            chess::position_id(&board),
            serde_json::to_string(&[first])?
        ],
    )?;
    db.execute(
        "INSERT INTO lichess_cards VALUES (?1,?2,?3)",
        params![puzzle, version, initial.id],
    )?;
    Ok(())
}

pub(crate) struct MatchingCardBinding {
    pub(crate) puzzle: String,
    pub(crate) version: String,
}

pub(crate) fn matching_card_binding(
    db: &Connection, card: &str, puzzle: &str, version: &str,
) -> Result<Option<MatchingCardBinding>> {
    Ok(db.query_row(
        "SELECT link.puzzle,link.version FROM lichess_cards link
         JOIN lichess_versions old ON (old.puzzle,old.version)=(link.puzzle,link.version)
         JOIN lichess_versions current ON (current.puzzle,current.version)=(?2,?3)
         WHERE link.card=?1 AND old.fen=current.fen AND old.moves=current.moves
           AND old.branches IS current.branches",
        params![card, puzzle, version],
        |row| Ok(MatchingCardBinding { puzzle: row.get(0)?, version: row.get(1)? }),
    ).optional()?)
}

pub(crate) fn register_game_study_card(
    db: &Transaction<'_>, puzzle: &str, version: &str,
) -> Result<String> {
    let (fen, moves): (String, String) = db.query_row(
        "SELECT fen,moves FROM lichess_versions WHERE puzzle=?1 AND version=?2",
        params![puzzle, version],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let route = Route { fen, moves: serde_json::from_str(&moves)? };
    let initial = InitialCard {
        id: format!("full-line:{}", chess::id(&[puzzle])),
        title: "Game puzzle".to_owned(),
    };
    if published_version(db, &initial.id)?.is_none() {
        register_version(db, puzzle, version, &route, &initial)?;
    } else {
        let first = route.moves.first().ok_or_else(|| anyhow::anyhow!("Missing solver move"))?;
        ensure!(db.query_row(
            "SELECT fen=?2 FROM cards WHERE id=?1",
            (&initial.id, &route.fen), |row| row.get::<_, bool>(0),
        )?, "A game Study revision must keep the issued position");
        db.execute(
            "UPDATE cards SET answers=?2 WHERE id=?1 AND answers IS NOT ?2",
            (&initial.id, serde_json::to_string(&[first])?),
        )?;
        ensure!(db.execute(
            "UPDATE lichess_cards SET version=?3 WHERE puzzle=?1 AND card=?2",
            params![puzzle, initial.id, version],
        )? == 1, "Conflicting game Study binding");
    }
    Ok(initial.id)
}

pub fn admit(
    db: &Transaction<'_>,
    play: i64,
    issued: &Play,
    initial: InitialCard,
) -> Result<(String, i64)> {
    register_version(db, &issued.puzzle, &issued.version, &issued.route, &initial)?;
    let card = initial.id;
    db.execute("INSERT INTO attempts(card_id) VALUES (?1)", [&card])?;
    let review = db.last_insert_rowid();
    db.execute(
        "UPDATE lichess_plays SET review=?2 WHERE id=?1",
        params![play, review],
    )?;
    Ok((card, review))
}

pub fn replay_move(db: &Connection, play: i64, step: i64, action: &str) -> Result<bool> {
    let prior: Option<String> = db.query_row(
        "SELECT action FROM lichess_moves WHERE play=?1 AND step=?2",
        params![play, step], |r| r.get(0),
    ).optional()?;
    if let Some(prior) = prior {
        ensure!(prior == action, Conflict::Submission);
        return Ok(true);
    }
    Ok(false)
}

pub(crate) fn retained_move(db: &Connection, play: i64, step: i64) -> Result<MoveReply> {
    let reply: String = db.query_row(
        "SELECT reply FROM lichess_moves WHERE play=?1 AND step=?2 AND length(CAST(reply AS BLOB))<=2097152",
        params![play, step], |r| r.get(0),
    )?;
    let view: FullLineView = serde_json::from_str(&reply)?;
    ensure!(view.play == play && view.dataset == db::dataset(db)?, Conflict::Attempt);
    let route = load(db, play)?.route;
    let before = chess::board_at(&route, step.try_into()?)?;
    Ok(MoveReply { view, before_fen: chess::fen(&before) })
}

/// The published primary move addresses the saved game comparison even when
/// the settled play selected a different valid branch.
pub(crate) fn settled_tactic_root(
    db: &Connection,
    play: i64,
    card: String,
) -> Result<Option<crate::study::SettledTacticRoot>> {
    let row = db
        .query_row(
            "SELECT p.version,v.fen,json_extract(v.moves,'$[0]'),p.result,m.action
             FROM lichess_plays p JOIN lichess_versions v USING(puzzle,version)
             LEFT JOIN lichess_moves m ON m.play=p.id AND m.step=0 AND p.ply=0
             WHERE p.id=?1 AND p.mode='study' AND p.result IS NOT NULL",
            [play],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((version, fen, Some(best), result, action)) = row else {
        return Ok(None);
    };
    let tried = match (serde_json::from_str::<FullLineOutcome>(&result)?.rating, action) {
        (crate::learning::Rating::Again, Some(action)) => match serde_json::from_str(&action)? {
            crate::study::AnswerAction::Play(tried) if tried != best => Some(tried),
            _ => None,
        },
        _ => None,
    };
    Ok(Some(crate::study::SettledTacticRoot {
        card,
        fen,
        best,
        version,
        tried,
    }))
}

pub fn reviewed_card(db: &Connection, attempt: i64) -> Result<String> {
    Ok(
        db.query_row("SELECT card_id FROM attempts WHERE id=?1", [attempt], |r| {
            r.get(0)
        })?,
    )
}

pub fn commit_move(
    db: &Transaction<'_>,
    input: &Move,
    action: &str,
    step: Step,
    result: Option<FullLineOutcome>,
) -> Result<FullLineView> {
    if result.as_ref().is_some_and(|value| matches!(value.rating, crate::learning::Rating::Again)) {
        let issued = load(db, input.play)?;
        let fen = chess::fen(&chess::board_at(&issued.route, issued.ply)?);
        crate::tactic_correction::start(db,"puzzle",input.play,&fen,&issued.route.moves[issued.ply..],issued.mode=="first")?;
    }
    let result = result
        .map(|value| serde_json::to_string(&value))
        .transpose()?;
    // A terminal move may settle only the attempt already bound to this play.
    let reviewed: Option<i64> = db.query_row(
        "UPDATE lichess_plays SET ply=?2,result=?3,final_move=?4,branch=?5 WHERE id=?1
         RETURNING CASE WHEN result IS NOT NULL THEN review END",
        params![input.play, step.ply, result, step.final_move, step.branch],
        |row| row.get(0),
    )?;
    let reply = view(db, input.play)?;
    let saved = serde_json::to_string(&reply)?;
    if let Some(attempt) = reviewed {
        db.execute(
            "UPDATE attempts SET result=?2 WHERE id=?1",
            params![attempt, saved],
        )?;
    }
    db.execute(
        "INSERT INTO lichess_moves VALUES (?1,?2,?3,?4)",
        params![input.play, input.step, action, saved],
    )?;
    Ok(reply)
}

/// Look up a ply only on a settled play, using its issued version and branch.
pub(crate) fn glyph_move(
    db: &Connection,
    play: i64,
    ply: usize,
) -> Result<Option<crate::chess::MoveContext>> {
    if ply >= chess::MAX_PLIES
        || !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM lichess_plays WHERE id=?1 AND result IS NOT NULL)",
            [play],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Ok(None);
    }
    let issued = load(db, play)?;
    let Some(movement) = issued.route.moves.get(ply) else {
        return Ok(None);
    };
    let movement = if ply + 1 == issued.ply {
        issued.final_move.unwrap_or_else(|| movement.clone())
    } else {
        movement.clone()
    };
    let action = db
        .query_row(
            "SELECT action FROM lichess_moves WHERE play=?1 AND step=?2",
            params![play, ply],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let played = action
        .map(|action| serde_json::from_str::<crate::study::AnswerAction>(&action))
        .transpose()?
        .and_then(|action| action.played().map(str::to_owned));
    Ok(Some(crate::chess::MoveContext {
        fen: chess::fen(&chess::board_at(&issued.route, ply)?),
        movement,
        played,
    }))
}

/// Analyze immutable versions, including former publications retained for play recovery.
pub(crate) fn published_analysis_move(
    db: &Connection,
    row: i64,
    index: usize,
) -> Result<Option<chess::PublishedMove>> {
    let record = db
        .query_row(
            "SELECT rowid,CASE WHEN octet_length(fen)<=256 THEN fen END,
         CASE WHEN octet_length(moves)<=16384 THEN moves END,
         CASE WHEN octet_length(branches)<=65536 THEN branches END
         FROM lichess_versions WHERE rowid>=?1 AND rowid>0 ORDER BY rowid LIMIT 1",
            [row],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()?;
    Ok(record.map(|(key, fen, moves, branches)| {
        let index = if key == row { index } else { 0 };
        let position = fen
            .zip(moves)
            .and_then(|(fen, moves)| route_ply(&fen, &moves, branches.as_deref(), index));
        chess::PublishedMove {
            row: key,
            index,
            position,
        }
    }))
}

fn route_ply(
    fen: &str,
    moves: &str,
    branches: Option<&str>,
    mut ply: usize,
) -> Option<(String, String)> {
    let moves = serde_json::from_str::<Vec<String>>(moves).ok()?;
    let branches = branches
        .map(serde_json::from_str::<Vec<Branch>>)
        .transpose()
        .ok()?
        .unwrap_or_default();
    let routes = if branches.is_empty() {
        vec![Branch {
            moves,
            endings: vec![],
            checkmate_finish: false,
        }]
    } else {
        branches
    };
    for branch in routes {
        let count = branch.moves.len() + branch.endings.len();
        if ply < count {
            let route = chess::Route {
                fen: fen.to_owned(),
                moves: branch.moves,
            };
            let ordinary = route.moves.get(ply);
            let (before, movement) = if let Some(movement) = ordinary {
                (ply, movement)
            } else {
                let end = route.moves.len().checked_sub(1)?;
                (end, branch.endings.get(ply - route.moves.len())?)
            };
            return Some((
                chess::fen(&chess::board_at(&route, before).ok()?),
                movement.clone(),
            ));
        }
        ply -= count;
    }
    None
}

pub(crate) fn current_game_exercise_key(db: &Connection, card: &str) -> Result<String> {
    Ok(db.query_row("SELECT puzzle FROM lichess_cards WHERE card=?1", [card], |row| row.get(0))
        .optional()?.unwrap_or_else(|| format!("exercise:{card}")))
}

pub(crate) fn game_exercise_for_card(
    db: &Connection,
    card: &str,
) -> Result<Option<PublishedExercise>> {
    let address: Option<(String, String)> = db.query_row(
        "SELECT puzzle,version FROM lichess_cards WHERE card=?1", [card],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    match address {
        Some((puzzle, version)) => game_exercise(db, &puzzle, &version),
        None => Ok(None),
    }
}

pub(crate) fn game_exercise(
    db: &Connection, puzzle: &str, version: &str,
) -> Result<Option<PublishedExercise>> {
    let saved: Option<(String, String, Option<String>)> = db.query_row(
        "SELECT fen,moves,branches FROM lichess_versions WHERE puzzle=?1 AND version=?2",
        params![puzzle, version], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?;
    saved.map(|(fen, moves, branches)| {
        let (namespace, local) = puzzle.split_once(':').context("Invalid game exercise key")?;
        let exercise = PublishedExercise::from_source(namespace, local, version.to_owned(), Route {
            fen, moves: serde_json::from_str(&moves)?,
        })?;
        match branches {
            Some(branches) => exercise.with_branches(serde_json::from_str(&branches)?),
            None => Ok(exercise),
        }
    }).transpose()
}


pub(crate) fn settled_feedback_address(
    db: &Connection, play: i64,
) -> Result<Option<(String, String, String, String)>> {
    Ok(db.query_row(
        "SELECT p.puzzle,p.version,coalesce(p.branch,json_extract(v.moves,'$[0]')),v.fen
         FROM lichess_plays p JOIN lichess_versions v USING(puzzle,version)
         WHERE p.id=?1 AND p.result IS NOT NULL AND p.mode IN ('study','practice')",
        [play], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).optional()?)
}

/// Action at the failed learner decision, including misses after a valid
/// alternative root. The correction holds the immutable branch suffix.
pub(crate) fn disclosed_play_miss(
    db: &Connection, play: i64, ply: usize, surface: Surface,
) -> Result<Option<crate::study::AnswerAction>> {
    let row: Option<(String, String, String)> = db.query_row(
        "SELECT p.mode,p.result,m.action FROM lichess_plays p
         JOIN lichess_moves m ON m.play=p.id AND m.step=p.ply
         WHERE p.id=?1 AND p.ply=?2 AND octet_length(p.result) BETWEEN 1 AND 1024
         AND octet_length(m.action) BETWEEN 1 AND 64",
        (play, ply), |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?;
    let Some((mode, result, action)) = row else { return Ok(None); };
    if !matches!((surface, mode.as_str()), (Surface::Study, "study") | (Surface::Tactics, "first" | "practice"))
        || !matches!(serde_json::from_str::<FullLineOutcome>(&result)?.rating, crate::learning::Rating::Again) {
        return Ok(None);
    }
    Ok(Some(serde_json::from_str(&action)?))
}
