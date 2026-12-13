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
    full_line_store::publish(tx, &exercise)?;
    link_exercise(tx, game, ply, played_day, theme.label(), Some(theme), played, &exercise, mate)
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
    let found = exercise.branches()
        .iter()
        .any(|branch| branch.moves.first().is_some_and(|root| root == played));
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
    tx.execute(
        "INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,found,motif,mate,first_piece,verified_motif)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
         ON CONFLICT(game,ply) DO UPDATE SET puzzle=excluded.puzzle, version=excluded.version,
             played_day=excluded.played_day,found=excluded.found,motif=excluded.motif,mate=excluded.mate,
             first_piece=excluded.first_piece,verified_motif=excluded.verified_motif
         WHERE (NOT game_puzzle_collection.mate OR excluded.mate)
           AND (game_puzzle_collection.puzzle,game_puzzle_collection.version,game_puzzle_collection.played_day,
                game_puzzle_collection.found,game_puzzle_collection.motif,game_puzzle_collection.mate,
                game_puzzle_collection.first_piece,game_puzzle_collection.verified_motif)
               IS NOT (excluded.puzzle,excluded.version,excluded.played_day,excluded.found,excluded.motif,
                       excluded.mate,excluded.first_piece,excluded.verified_motif)",
        params![game, ply, exercise.key(), exercise.version(),
            played_day.map(|day| day.to_string()).unwrap_or_default(), found, motif, mate, piece.name(), verified],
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

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Filter {
    Found,
    Missed,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Browse {
    dataset: String,
    filter: Option<Filter>,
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
    found: bool,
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
        (input.filter.is_some(), "_found", " AND found=?7"),
    ] {
        if enabled {
            suffix.push_str(part);
            predicates.push_str(predicate);
        }
    }
    if suffix.is_empty() {
        suffix.push_str("_day");
    }
    let found = input.filter.map(|filter| matches!(filter, Filter::Found));
    let mut query = tx.prepare(&format!(
        "SELECT puzzle,version,played_day,found,verified_motif,game,ply,first_piece
         FROM game_puzzle_collection INDEXED BY game_puzzle_collection{suffix}
         WHERE {upper_bound} AND played_day>=?4{predicates}
         ORDER BY played_day DESC,game DESC,ply DESC LIMIT ?8"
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
                found,
                PAGE_SIZE + 1
            ],
            |row| {
                Ok(Entry {
                    puzzle: row.get(0)?,
                    revision: row.get(1)?,
                    played_day: row.get(2)?,
                    found: row.get(3)?,
                    motif: row.get(4)?,
                    game: row.get(5)?,
                    ply: row.get(6)?,
                    first_piece: row.get(7)?,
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
        noise.execute("INSERT INTO game_puzzle_collection SELECT * FROM archived_game_puzzle_membership", [])?;
        noise.execute(
            "WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<12000)
             INSERT INTO lichess_versions(puzzle,version,fen,moves)
             SELECT printf('date-noise-%05d',i),'1','irrelevant fen','bad moves' FROM seq
             UNION ALL
             SELECT printf('piece-noise-%05d',i),'1','irrelevant fen','bad moves' FROM seq",
            [],
        )?;
        noise.execute(
            "INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,found,motif,mate,first_piece,verified_motif)
             SELECT puzzle,0,puzzle,version,'2024-01-01',1,'old',0,'queen','Mate in 1'
             FROM lichess_versions WHERE puzzle GLOB 'date-noise-*'
             UNION ALL
             SELECT puzzle,0,puzzle,version,'2022-01-01',1,'old',0,'king','Mate in 1'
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
            filter: Some(Filter::Found),
            through: Some("2022-01-01".into()),
            after,
            ..Browse::default()
        };
        let page = browse(&mut guarded, filtered(None)).context("Read the first bounded page")?;
        assert_eq!(page.motifs, ["Hanging piece", "Mate in 1"]);
        assert_eq!(page.rows.len(), 25);
        assert_eq!(page.rows[0].game, "game-029");
        assert!(
            page.rows
                .iter()
                .all(|row| row.first_piece == "queen" && row.found)
        );
        let after = page.next.clone().expect("a second matching page");
        steps.store(0, Ordering::Relaxed);
        let newer_cursor = serde_json::to_string(&("2025-01-01", "other-game", 0))?;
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
            .append_pair("filter", "found")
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
                ..Browse::default()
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
