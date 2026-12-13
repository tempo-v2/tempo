//! Catalog intake and addressed practice for verified game puzzles.
use crate::{
    chess::{self, Route},
    full_line::{Branch, PublishedExercise},
    full_line_store,
    study::{Conflict, FullLineView},
};
use anyhow::{Result, ensure};
use rusqlite::{
    Connection, Transaction, TransactionBehavior::Immediate, params,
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

pub(crate) fn has_mate_occurrence(db: &Connection, game: &str, ply: usize) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_puzzle_collection WHERE game=?1 AND ply=?2 AND mate=1)",
        params![game, ply], |row| row.get(0),
    )?)
}

/// Withdraw a material collection entry without affecting a published mate
/// or the version already issued to an active practice attempt.
pub(crate) fn withdraw_material(tx: &Transaction<'_>, game: &str, ply: usize) -> Result<()> {
    tx.execute(
        "DELETE FROM game_puzzle_collection WHERE game=?1 AND ply=?2 AND mate=0",
        params![game, ply],
    )?;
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
    link_exercise(tx, game, ply, played_day, motif, played, &exercise, mate)
}

pub(crate) fn link_exercise(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    played_day: Option<chrono::NaiveDate>,
    motif: &str,
    played: &str,
    exercise: &PublishedExercise,
    mate: bool,
) -> Result<()> {
    let found = exercise.branches()
        .iter()
        .any(|branch| branch.moves.first().is_some_and(|root| root == played));
    tx.execute(
        "INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,found,motif,mate)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
         ON CONFLICT(game,ply) DO UPDATE SET puzzle=excluded.puzzle, version=excluded.version, played_day=excluded.played_day,
             found=excluded.found,motif=excluded.motif,mate=excluded.mate
         WHERE (NOT game_puzzle_collection.mate OR excluded.mate)
           AND (game_puzzle_collection.puzzle,game_puzzle_collection.version,game_puzzle_collection.played_day,
                game_puzzle_collection.found,game_puzzle_collection.motif,game_puzzle_collection.mate)
               IS NOT (excluded.puzzle,excluded.version,excluded.played_day,excluded.found,excluded.motif,excluded.mate)",
        params![game, ply, exercise.key(), exercise.version(),
            played_day.map(|day| day.to_string()).unwrap_or_default(), found, motif, mate],
    )?;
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
    let current: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_puzzle_collection WHERE puzzle=?1 AND version=?2)",
        params![input.puzzle, input.revision],
        |row| row.get(0),
    )?;
    ensure!(current, Conflict::PuzzleChanged);
    let view = full_line_store::start_practice(
        &tx,
        &input.request,
        &input.puzzle,
        &input.revision,
        &input.revision,
    )?;
    tx.execute(
        "INSERT INTO game_puzzle_launches VALUES (?1)",
        [&input.request],
    )?;
    tx.commit()?;
    Ok(view)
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
        tx.commit()?;

        // SQLite authorizes the nullable review FK at prepare time. Prove the
        // actual practice insert jumps over that read with a NULL review.
        let attempt_root: i64 = db.query_row(
            "SELECT rootpage FROM sqlite_schema WHERE name='attempts'",
            [],
            |row| row.get(0),
        )?;
        let mut explain =
            db.prepare(&format!("EXPLAIN {}", full_line_store::START_PRACTICE_SQL))?;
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

        let deny = |ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read {
                table_name: "attempts",
                column_name: "id",
            } => Authorization::Allow,
            AuthAction::Read {
                table_name:
                    "games" | "cards" | "learning" | "attempts" | "prepared_queue" | "jobs"
                    | "lichess_cards",
                ..
            } => Authorization::Deny,
            AuthAction::Insert { table_name }
            | AuthAction::Update { table_name, .. }
            | AuthAction::Delete { table_name }
                if !matches!(
                    table_name,
                    "lichess_plays" | "lichess_moves" | "lichess_starts" | "game_puzzle_launches"
                ) =>
            {
                Authorization::Deny
            }
            _ => Authorization::Allow,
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
        let send = |url: String, body: Option<Value>| {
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
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "{}",
                    String::from_utf8_lossy(&bytes)
                );
                Ok::<Value, anyhow::Error>(serde_json::from_slice(&bytes)?)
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
        let command = json!({"dataset":dataset,"play":first["play"],"step":0,"played":accepted});
        let solved = send("/api/tactics/plays/move".into(), Some(command.clone())).await?;
        assert_eq!(solved["result"]["rating"], "Good");
        assert!(solved["result"]["due_day"].is_null());
        assert_eq!(
            send("/api/tactics/plays/move".into(), Some(command)).await?,
            solved
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM lichess_plays", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM learning", [], |r| r.get::<_, i64>(0))?,
            0
        );
        writer.close();
        Ok(())
    }
}
