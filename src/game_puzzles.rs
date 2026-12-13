//! Catalog intake and addressed practice for verified game puzzles.
use crate::{
    chess::{self, Route},
    full_line::{Branch, PublishedExercise},
    full_line_store,
    study::{Conflict, FullLineView},
};
use anyhow::{Result, ensure};
use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior::Immediate, params,
};
use serde::{Deserialize, Serialize};

const PAGE_SIZE: usize = 25;

/// Whether Catalog has published this exact occurrence.
pub(crate) fn has_occurrence(db: &Connection, game: &str, ply: usize) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_puzzle_collection WHERE game=?1 AND ply=?2)",
        params![game, ply],
        |row| row.get(0),
    )?)
}

/// A withdrawn or changed publication fences unissued Study work. The
/// Catalog member retains its identity and already issued boards keep their version.
fn suspend_publication_study(tx: &Transaction<'_>, game: &str, ply: usize) -> Result<()> {
    let binding: Option<(String, bool)> = tx.query_row(
        "SELECT s.card,s.owned FROM game_puzzle_collection p JOIN game_puzzle_study s USING(puzzle)
         WHERE (p.game,p.ply)=(?1,?2)",
        params![game, ply],
        |row| Ok((row.get(0)?,row.get(1)?)),
    ).optional()?;
    let Some((card, owned)) = binding else { return Ok(()) };
    tx.execute(
        "UPDATE game_puzzle_study SET publication_current=0,needs_rebind=0
         WHERE card=?1 AND (publication_current=1 OR needs_rebind=1)",
        [&card],
    )?;
    if owned {
        tx.execute(
            "UPDATE game_puzzle_study SET withdrawn=1
             WHERE card=?1 AND EXISTS(SELECT 1 FROM cards WHERE id=?1 AND retired=0)",
            [&card],
        )?;
        tx.execute("UPDATE cards SET retired=1 WHERE id=?1 AND retired=0", [&card])?;
    }
    Ok(())
}

/// Withdraw a material collection entry without affecting a published mate
/// or the version already issued to an active practice attempt.
pub(crate) fn withdraw_material(tx: &Transaction<'_>, game: &str, ply: usize) -> Result<()> {
    let material: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_puzzle_collection WHERE (game,ply)=(?1,?2) AND mate=0)",
        params![game, ply],
        |row| row.get(0),
    )?;
    if material {
        suspend_publication_study(tx, game, ply)?;
        tx.execute(
            "DELETE FROM game_puzzle_collection WHERE game=?1 AND ply=?2 AND mate=0",
            params![game, ply],
        )?;
    }
    Ok(())
}

/// Refresh only the date of an enrolled, still-current exact binding.
fn refresh_study_played_day(
    tx: &Transaction<'_>, puzzle: &str, played_day: Option<chrono::NaiveDate>,
) -> Result<()> {
    let binding: Option<(String, String, String)> = tx.query_row(
        "SELECT card,bound_puzzle,bound_version FROM game_puzzle_study
         WHERE puzzle=?1 AND publication_current=1 AND withdrawn=0",
        [puzzle], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?;
    if let Some((card, bound_puzzle, bound_version)) = binding
        && full_line_store::card_binding_matches(tx, &card, &bound_puzzle, &bound_version)?
    {
        crate::catalog::publish_game_puzzle_day(tx, &card, played_day)?;
    }
    Ok(())
}

pub(crate) fn publish(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    played_day: Option<chrono::NaiveDate>,
    motif: &str,
    played: &str,
    fen: &str,
    branches: Vec<Branch>,
    mate: bool,
) -> Result<()> {
    let Some(first) = branches.first() else {
        return Ok(());
    };
    let found = branches
        .iter()
        .any(|branch| branch.moves.first().is_some_and(|root| root == played));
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
    full_line_store::publish(tx, &exercise)?;
    let date = played_day.map(|day| day.to_string()).unwrap_or_default();
    let previous: Option<(String, String)> = tx.query_row(
        "SELECT version,played_day FROM game_puzzle_collection
         WHERE (game,ply)=(?1,?2) AND (mate=0 OR ?3)",
        params![game, ply, mate],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    let refresh_date = match previous {
        Some((version, previous_day)) if version == exercise.version() => previous_day != date,
        Some(_) => {
            suspend_publication_study(tx, game, ply)?;
            false
        }
        None => false,
    };
    let changed = tx.execute(
        "INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,found,motif,mate)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
         ON CONFLICT(game,ply) DO UPDATE SET version=excluded.version, played_day=excluded.played_day,
             found=excluded.found,motif=excluded.motif,mate=excluded.mate
         WHERE (NOT game_puzzle_collection.mate OR excluded.mate)
           AND (game_puzzle_collection.version,game_puzzle_collection.played_day,
                game_puzzle_collection.found,game_puzzle_collection.motif,game_puzzle_collection.mate)
               IS NOT (excluded.version,excluded.played_day,excluded.found,excluded.motif,excluded.mate)",
        params![game, ply, exercise.key(), exercise.version(), date, found, motif, mate],
    )?;
    if changed != 0 {
        if refresh_date {
            refresh_study_played_day(tx, exercise.key(), played_day)?;
        }
        tx.execute(
            "INSERT INTO game_puzzle_study_intake
             SELECT puzzle,played_day FROM game_puzzle_collection WHERE puzzle=?1
             ON CONFLICT(puzzle) DO UPDATE SET played_day=excluded.played_day",
            [exercise.key()],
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
    if finding.covered && !finding.proof.accepts(&finding.played) {
        return Ok(());
    }
    let proof = &finding.proof;
    let motif = if proof.distance == 1 {
        "Mate in 1"
    } else {
        "Mate in 2"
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
        motif,
        &finding.played,
        &finding.fen,
        branches,
        true,
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Filter {
    Found,
    Missed,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Browse {
    dataset: String,
    filter: Option<Filter>,
    after: Option<String>,
}

#[derive(Serialize)]
struct Entry {
    puzzle: String,
    revision: String,
    played_day: String,
    found: bool,
    motif: String,
    game: String,
    ply: usize,
}

#[derive(Serialize)]
pub(crate) struct Page {
    dataset: String,
    rows: Vec<Entry>,
    next: Option<String>,
}

pub(crate) fn browse(db: &mut Connection, input: Browse) -> Result<Page> {
    let tx = db.transaction()?;
    full_line_store::check_dataset(&tx, &input.dataset)?;
    let after = input
        .after
        .map(|value| {
            ensure!(value.len() <= 512, "Invalid puzzle cursor");
            let (day, game, ply): (String, String, usize) = serde_json::from_str(&value)?;
            ensure!(
                day.len() <= 10 && game.len() <= 256 && ply <= 1023,
                "Invalid puzzle cursor"
            );
            Ok((day, game, ply))
        })
        .transpose()?;
    let (day, game, ply) = after.unwrap_or_else(|| ("9999-99-99".into(), String::new(), 0));
    let (index, predicate, found) = match input.filter {
        None => ("game_puzzle_collection_day", "AND ?5 IS NULL", None),
        Some(filter) => (
            "game_puzzle_collection_found",
            "AND found=?5",
            Some(matches!(filter, Filter::Found)),
        ),
    };
    let mut query = tx.prepare(&format!(
        "SELECT puzzle,version,played_day,found,motif,game,ply FROM game_puzzle_collection INDEXED BY {index}
         WHERE (played_day,game,ply)<(?1,?2,?3) {predicate}
         ORDER BY played_day DESC,game DESC,ply DESC LIMIT ?4"
    ))?;
    let mut rows = query
        .query_map(params![day, game, ply, PAGE_SIZE + 1, found], |row| {
            Ok(Entry {
                puzzle: row.get(0)?,
                revision: row.get(1)?,
                played_day: row.get(2)?,
                found: row.get(3)?,
                motif: row.get(4)?,
                game: row.get(5)?,
                ply: row.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = rows.len() > PAGE_SIZE;
    rows.truncate(PAGE_SIZE);
    let next = if more {
        let last = &rows[PAGE_SIZE - 1];
        Some(serde_json::to_string(&(
            &last.played_day,
            &last.game,
            last.ply,
        ))?)
    } else {
        None
    };
    Ok(Page {
        dataset: input.dataset,
        rows,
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
    let current = tx
        .query_row(
            "SELECT version FROM game_puzzle_collection WHERE puzzle=?1",
            [&input.puzzle],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    ensure!(
        current.as_deref() == Some(input.revision.as_str()),
        Conflict::PuzzleChanged
    );
    let view = full_line_store::start_game_practice(
        &tx, &input.request, &input.puzzle, &input.revision,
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

fn study_publication(db: &Connection, puzzle: &str) -> Result<Option<StudyPublication>> {
    Ok(db.query_row(
        "SELECT game,ply,played_day,version FROM game_puzzle_collection WHERE puzzle=?1",
        [puzzle],
        |row| Ok(StudyPublication {
            game: row.get(0)?, ply: row.get(1)?, day: row.get(2)?, version: row.get(3)?,
        }),
    ).optional()?)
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
    let legacy = match &binding {
        Some(StudyBinding { card, owned: false, .. }) => Some(card.clone()),
        None => crate::catalog::game_study_candidate(tx, &publication.game, publication.ply)?,
        _ => None,
    };
    let matched = match legacy {
        Some(card) => full_line_store::matching_card_binding(tx, &card, puzzle, &publication.version)?
            .map(|binding| (card, binding)),
        None => None,
    };
    let (card, owned, bound_puzzle, bound_version) = match matched {
        Some((card, binding)) => {
            if !crate::catalog::study_available(tx, &card)? {
                return Ok(None);
            }
            (card, false, binding.puzzle, binding.version)
        }
        _ => {
            let card = full_line_store::register_game_study_card(tx, puzzle, &publication.version)?;
            tx.execute(
                "UPDATE cards SET source_game_id=?2,source_ply=?3
                 WHERE id=?1 AND (source_game_id IS NOT ?2 OR source_ply IS NOT ?3)",
                params![card, publication.game, publication.ply],
            )?;
            (card, true, puzzle.to_owned(), publication.version)
        }
    };
    crate::catalog::publish_game_puzzle_day(tx, &card, publication.day.parse().ok())?;
    tx.execute(
        "INSERT INTO game_puzzle_study(puzzle,card,owned,bound_puzzle,bound_version) VALUES (?1,?2,?3,?4,?5)
         ON CONFLICT(puzzle) DO UPDATE SET card=excluded.card,owned=excluded.owned,
             bound_puzzle=excluded.bound_puzzle,bound_version=excluded.bound_version,
             withdrawn=0,publication_current=1,needs_rebind=0",
        params![puzzle,card,owned,bound_puzzle,bound_version],
    )?;
    Ok(Some(card))
}

/// A superseded or withdrawn exercise can settle its original board but
/// cannot schedule a different or withdrawn exercise.
pub(crate) fn enroll_issued(
    tx: &Transaction<'_>, puzzle: &str, version: &str,
) -> Result<Option<String>> {
    match study_publication(tx, puzzle)? {
        Some(publication) if publication.version == version => enroll(tx, puzzle, publication),
        _ => Ok(None),
    }
}

/// Accept at most one scheduled grade per game puzzle and Study day. The
/// originating Tactics play owns the durable assessment and replay receipt.
pub(crate) fn record_tactics_grade(
    tx: &Transaction<'_>, puzzle: &str, day: &str, play: i64,
) -> Result<bool> {
    Ok(tx.execute(
        "INSERT INTO game_puzzle_tactics_grade(puzzle,study_day,play) VALUES (?1,?2,?3)
         ON CONFLICT(puzzle,study_day) DO NOTHING",
        (puzzle, day, play),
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
         FROM game_puzzle_collection INDEXED BY game_puzzle_collection_day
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
    let mut pending: Vec<String> = tx.prepare(
        "SELECT puzzle FROM game_puzzle_study INDEXED BY game_puzzle_study_rebind
         WHERE needs_rebind=1 ORDER BY puzzle LIMIT 2",
    )?.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
    let rebinds = pending.len();
    let new: Vec<String> = tx.prepare(
        "SELECT puzzle FROM game_puzzle_study_intake INDEXED BY game_puzzle_study_intake_recent
         ORDER BY played_day DESC,puzzle LIMIT ?1",
    )?.query_map([4 - rebinds], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
    for puzzle in new {
        if !pending.contains(&puzzle) {
            pending.push(puzzle);
        }
    }
    let progressed = !predecessors.is_empty() || !pending.is_empty();
    for (index, puzzle) in pending.into_iter().enumerate() {
        if let Some(publication) = study_publication(tx, &puzzle)?
            && ((first_day..=day).contains(&publication.day.as_str())
                || study_binding(tx, &puzzle)?.is_some())
        {
            enroll(tx, &puzzle, publication)?;
        }
        tx.execute("DELETE FROM game_puzzle_study_intake WHERE puzzle=?1", [&puzzle])?;
        if index < rebinds {
            tx.execute("UPDATE game_puzzle_study SET needs_rebind=0 WHERE puzzle=?1 AND needs_rebind=1", [&puzzle])?;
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
    async fn mounted_game_puzzle_grades_once_and_prepares_an_immediate_review()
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
                played: accepted.clone(),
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
        let phase = settling.clone();
        let deny = move |ctx: AuthContext<'_>| {
            let terminal = phase.load(std::sync::atomic::Ordering::Relaxed);
            match ctx.action {
                AuthAction::Read { table_name: "attempts", column_name: "id" } => Authorization::Allow,
                AuthAction::Read { table_name: "games" | "jobs" | "game_puzzle_archive", .. } =>
                    Authorization::Deny,
                AuthAction::Read {
                    table_name: "cards" | "learning" | "attempts" | "prepared_queue"
                        | "lichess_cards" | "game_puzzle_study" | "game_puzzle_tactics_grade",
                    ..
                } if !terminal => Authorization::Deny,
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
                filter: Some(Filter::Found),
                after: None,
            },
        )?)?;
        assert_eq!(page["rows"][0]["game"], "older-game");
        assert!(page["rows"][0].get("route").is_none());
        assert!(page["rows"][0].get("solution").is_none());
        assert!(
            guarded
                .query_row("SELECT count(*) FROM games", [], |row| row.get::<_, i64>(0))
                .is_err()
        );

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
                format!("/api/tactics/game-puzzles?dataset={dataset}&filter=found"),
                None
            )
            .await?,
            page
        );
        let row = &page["rows"][0];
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
        assert_eq!(count(&db, "queue_pending")?, 0);
        let two_page = send(format!("/api/tactics/game-puzzles?dataset={dataset}&filter=missed"), None).await?;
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
        assert_eq!(count(&db, "queue_pending")?, 0);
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
        assert_eq!(count(&db, "queue_pending")?, 1);
        let pending = |db: &Connection| -> Result<i64> {
            Ok(db.query_row("SELECT obligation FROM queue_pending", [], |row| row.get(0))?)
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
        assert_eq!(count(&db, "queue_pending")?, 0);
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
        let solved_in_study = send("/api/study/puzzle-move".into(), Some(json!({
            "dataset":dataset,"play":play,"step":0,"played":accepted
        }))).await?;
        assert_eq!(solved_in_study["result"]["rating"], "Good");
        let note = send(format!("/api/study/notes/{attempt}?dataset={dataset}"), None).await?;
        assert_eq!(note["text"], "Private game note");
        assert_eq!(pending(&db)?, current_miss, "Finishing earlier work preserves the newer miss");
        assert_eq!(count(&db, "game_puzzle_tactics_grade")?, 1);
        assert_eq!(opening_revision(&db)?, before_openings);
        assert_eq!(count(&db, "opening_learning_revision")?, 0);
        assert_eq!(count(&db, "opening_introduction_order")?, 0);
        writer.close();
        Ok(())
    }
    fn publish_test_mate(tx: &Transaction<'_>, game: &str, day: &str) -> Result<()> {
        let board = chess::position(MATE_FEN)?;
        let proof = chess::mates::prove(&board, Instant::now() + Duration::from_secs(2))?.unwrap();
        publish_mate(tx, game, Some(day.parse()?), &crate::scanner::MateFinding {
            ply: 7, position: chess::position_id(&board), fen: MATE_FEN.into(),
            played: proof.routes[0][0].clone(), covered: false, proof,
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

    #[test]
    fn corrected_game_date_fences_prepared_daily_next_before_intake() -> Result<()> {
        corrected_date_fences_game_offer(None)
    }

    #[test]
    fn corrected_game_date_fences_explicit_games_backlog_before_intake() -> Result<()> {
        corrected_date_fences_game_offer(Some(crate::queue_store::TacticSource::Games))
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
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("retained.sqlite3");
        let mut db = crate::Database::predecessor(&path, crate::db::GAME_PUZZLE_COLLECTION_SCHEMA)?;
        let tx = db.transaction()?;
        let exercise = PublishedExercise::from_source(
            "game-puzzle", "retained-test", "v1".into(),
            Route { fen: MATE_FEN.into(), moves: vec!["f7e8".into()] },
        )?;
        full_line_store::publish(&tx, &exercise)?;
        tx.execute(
            "INSERT INTO game_puzzle_collection VALUES('retained',7,?1,'v1','2025-01-01',0,'Mate',1)",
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
                &tx, "legacy", 7, Some(played_day), "Mate", "f7e8", MATE_FEN,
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
            publish(&tx, "legacy", 7, Some(played_day), "Mate", first, MATE_FEN, vec![branch(0)], false)?;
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
             INSERT INTO game_puzzle_collection
             SELECT puzzle,0,puzzle,version,'2026-12-13',0,'fixture',0 FROM lichess_versions;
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
        publish(&tx, "versioned", 7, Some(day.parse()?), "Mate", &first.moves[0], MATE_FEN,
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
        publish(&tx, "versioned", 7, Some(day.parse()?), "Mate", &first.moves[0], MATE_FEN,
            vec![first.clone(),alternate], false)?;
        assert!(!crate::catalog::study_available(&tx, &card)?);
        assert!(enroll_issued(&tx, &puzzle, &version)?.is_none());
        assert_eq!(tx.query_row("SELECT count(*) FROM queue_pending", [], |row| row.get::<_,i64>(0))?, 0);
        let published = study_publication(&tx, &puzzle)?.unwrap().version;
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
