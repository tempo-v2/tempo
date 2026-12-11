//! Coverage-only decisions about exact legal edges. Study and Openings authoring
//! have no dependency on this store.
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{ApiError, ApiResult, ViewResult, catalog, chess, db, optional_read, writer};

pub(super) const MAX_MARKS: usize = 4096;

#[derive(Debug)]
pub(crate) enum Rejected {
    InvalidEdge,
    NonstandardRoot,
    AfterHorizon,
    MissingTarget,
    AtCapacity,
}

impl std::fmt::Display for Rejected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::InvalidEdge => "Invalid coverage edge.",
            Self::NonstandardRoot => "Use the standard opening board.",
            Self::AfterHorizon => "The move is after the coverage horizon.",
            Self::MissingTarget => "The selected repertoire is no longer available.",
            Self::AtCapacity => "Restore an existing mark before adding another.",
        })
    }
}

impl std::error::Error for Rejected {}

pub(super) fn revision(db: &Connection) -> Result<i64> {
    Ok(db.query_row(
        "SELECT revision FROM coverage_exclusion_revision WHERE singleton=1",
        [],
        |row| row.get(0),
    )?)
}

pub(super) fn covers_edge(
    db: &Connection,
    color: &str,
    position: &str,
    target: &str,
    movement: &str,
) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM coverage_exclusion
          WHERE color=?1 AND position=?2 AND movement=?3 AND target IN('',?4) AND excluded=1)",
        (color, position, movement, target),
        |row| row.get(0),
    )?)
}

pub(super) fn edge_targets(
    db: &Connection,
    color: &str,
    position: &str,
    movement: &str,
) -> Result<Vec<String>> {
    let mut query = db.prepare_cached(
        "SELECT target FROM coverage_exclusion WHERE (color,position,movement)=(?1,?2,?3) AND excluded=1",
    )?;
    Ok(query
        .query_map((color, position, movement), |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

#[derive(Serialize, Deserialize)]
pub(super) struct Mark {
    pub color: String,
    pub movement: String,
    pub target: String,
    pub route: chess::Route,
}

pub(super) fn capture(db: &Connection, stopped: &dyn Fn() -> bool) -> Result<Vec<Mark>> {
    let mut statement = db.prepare(
        "SELECT color,movement,target,route FROM coverage_exclusion WHERE excluded=1 LIMIT ?1",
    )?;
    let mut rows = statement.query([MAX_MARKS + 1])?;
    let mut marks = Vec::new();
    while let Some(row) = rows.next()? {
        ensure!(
            marks.len() < MAX_MARKS && !stopped(),
            optional_read::Unavailable
        );
        marks.push(Mark {
            color: row.get(0)?,
            movement: row.get(1)?,
            target: row.get(2)?,
            route: serde_json::from_str(row.get_ref(3)?.as_str()?)?,
        });
    }
    Ok(marks)
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Command {
    dataset: String,
    command: String,
    revision: i64,
    excluded: bool,
    #[serde(flatten)]
    mark: Mark,
}

fn blocked(
    route: &chess::Route,
    board: &pgn_reader::shakmaty::Chess,
    withheld: &[String],
) -> Result<bool> {
    Ok(withheld.contains(&chess::position_id(board))
        || chess::route_crosses_positions(route, withheld, &|| Ok(()))?)
}

fn change(
    db: &mut Connection,
    input: &Command,
    withheld: super::WithheldPositions,
) -> Result<Value> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    db::check_dataset(&tx, &input.dataset)?;
    ensure!(
        input.command.len() == 36
            && input
                .command
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'-'),
        "Invalid coverage command identity."
    );
    let prior: Option<String> = tx
        .query_row(
            "SELECT receipt FROM coverage_exclusion_receipt WHERE command=?1",
            [&input.command],
            |row| row.get(0),
        )
        .optional()?;
    ensure!(
        input.mark.route.moves.len() < 20
            && input.mark.route.fen.len() <= 160
            && input
                .mark
                .route
                .moves
                .iter()
                .all(|movement| movement.len() <= 5)
            && input.mark.movement.len() <= 5
            && input.mark.target.len() <= 128
            && matches!(input.mark.color.as_str(), "white" | "black"),
        Rejected::InvalidEdge
    );
    let digest = chess::id(&["coverage-exclusion-v1", &serde_json::to_string(input)?]);
    if let Some(prior) = prior {
        let prior: Value = serde_json::from_str(&prior)?;
        let recorded = prior["digest"]
            .as_str()
            .filter(|recorded| {
                recorded.len() == digest.len() && recorded.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
            .context("Invalid retained coverage receipt digest.")?;
        ensure!(recorded == digest, catalog::Stale);
        return Ok(prior);
    }
    ensure!(revision(&tx)? == input.revision, catalog::Stale);
    let mark = &input.mark;
    let root = chess::position(&mark.route.fen).map_err(|_| Rejected::InvalidEdge)?;
    let learner = if mark.color == "white" {
        pgn_reader::shakmaty::Color::White
    } else {
        pgn_reader::shakmaty::Color::Black
    };
    ensure!(
        chess::fen(&root) == super::STARTING_FEN,
        Rejected::NonstandardRoot
    );
    let board = chess::board_at(&mark.route, mark.route.moves.len())
        .map_err(|_| Rejected::InvalidEdge)?;
    ensure!(
        chess::within_learner_horizon(&board, learner, super::PRIORITY_HORIZON),
        Rejected::AfterHorizon
    );
    let movement = chess::parse_move(&board, &mark.movement).map_err(|_| Rejected::InvalidEdge)?;
    let movement = chess::uci(movement);
    ensure!(
        !blocked(&mark.route, &board, &withheld(&tx)?)?,
        crate::study_disclosure::OpeningAnswerWithheld
    );
    if input.excluded && !mark.target.is_empty() {
        let base = crate::opening_variants::coverage_base(&tx, &mark.target, &mark.color)?;
        catalog::existing_repertoire(&tx, base.as_deref().unwrap_or(&mark.target), &mark.color)
            .map_err(|error| {
                if error.is::<catalog::MissingRepertoire>() {
                    Rejected::MissingTarget.into()
                } else {
                    error
                }
            })?;
    }
    let position = chess::position_id(&board);
    let key = (&mark.color, &position, &movement, &mark.target);
    let existing: Option<bool> = tx.query_row(
        "SELECT excluded FROM coverage_exclusion WHERE (color,position,movement,target)=(?1,?2,?3,?4)",
        key, |row| row.get(0),
    ).optional()?;
    let mut next = input.revision;
    if existing.unwrap_or(false) != input.excluded {
        if input.excluded {
            let at_limit: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM coverage_exclusion INDEXED BY coverage_exclusion_marked
                  WHERE excluded=1 LIMIT 1 OFFSET ?1)", [MAX_MARKS - 1], |row| row.get(0),
            )?;
            ensure!(!at_limit, Rejected::AtCapacity);
        }
        next += 1;
        tx.execute(
            "UPDATE coverage_exclusion_revision SET revision=?1 WHERE singleton=1",
            [next],
        )?;
        if input.excluded {
            tx.execute(
                "INSERT INTO coverage_exclusion VALUES(?1,?2,?3,?4,?5,?6,1)
                 ON CONFLICT(color,position,movement,target) DO UPDATE SET route=excluded.route,version=excluded.version,excluded=1",
                (&mark.color,&position,&movement,&mark.target,serde_json::to_string(&mark.route)?,next),
            )?;
        } else {
            tx.execute("DELETE FROM coverage_exclusion WHERE (color,position,movement,target)=(?1,?2,?3,?4)", key)?;
        }
    }
    let receipt = json!({"command":input.command,"dataset":input.dataset,"digest":digest,
        "revision":next,"excluded":input.excluded,"position":position,"movement":movement,"target":mark.target});
    tx.execute(
        "INSERT INTO coverage_exclusion_receipt VALUES(?1,?2)",
        (&input.command, serde_json::to_string(&receipt)?),
    )?;
    tx.commit()?;
    Ok(receipt)
}

pub(crate) async fn apply(
    writer: writer::Writer,
    input: Command,
    withheld: super::WithheldPositions,
) -> ApiResult {
    writer
        .foreground(move |db| change(db, &input, withheld))
        .await
        .map(axum::Json)
        .map_err(ApiError)
}

#[derive(Deserialize)]
pub(crate) struct Query {
    dataset: String,
    #[serde(default)]
    offset: usize,
}

pub(crate) async fn list(
    path: PathBuf,
    query: Query,
    withheld: super::WithheldPositions,
) -> ViewResult {
    optional_read::read_until(optional_read::Reader::CoverageGaps, path, move |db, stopped| {
        let tx = db.transaction()?;
        db::check_dataset(&tx, &query.dataset)?;
        let withheld = withheld(&tx)?;
        let mut statement = tx.prepare(
            "SELECT color,position,movement,target,route FROM coverage_exclusion
             WHERE excluded=1 ORDER BY color,position,movement,target LIMIT 31 OFFSET ?1",
        )?;
        let mut cursor = statement.query([query.offset.min(MAX_MARKS)])?;
        let mut rows = Vec::new();
        while let Some(row) = cursor.next()? {
            ensure!(!stopped(), optional_read::Unavailable);
            if rows.len() == 30 {
                return Ok(json!({"dataset":query.dataset,"revision":revision(&tx)?,"marks":rows,"more":true}));
            }
            let position: String = row.get(1)?;
            let route: chess::Route = serde_json::from_str(row.get_ref(4)?.as_str()?)?;
            let board = chess::board_at(&route, route.moves.len())?;
            if blocked(&route, &board, &withheld)? {
                rows.push(Value::Null);
            } else {
                rows.push(json!({"color":row.get::<_, String>(0)?,"position":position,
                    "movement":row.get::<_, String>(2)?,"target":row.get::<_, String>(3)?,"route":route}));
            }
        }
        Ok(json!({"dataset":query.dataset,"revision":revision(&tx)?,"marks":rows,"more":false}))
    }).await.map(crate::json_view::json_view).map_err(ApiError)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::to_bytes, http::StatusCode, response::IntoResponse};
    use rusqlite::hooks::{AuthAction, Authorization};

    async fn assert_terminal(error: anyhow::Error, message: &str) -> Result<()> {
        let response = ApiError(error).into_response();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(body, json!({"code":"coverage_exclusion_rejected","error":message}));
        Ok(())
    }

    #[tokio::test]
    async fn terminal_mark_rejections_release_capacity_without_losing_receipts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = crate::Database::init(&dir.path().join("coverage.sqlite"))?;
        let safe = |_: &Connection| Ok(vec![]);
        let unavailable = |_: &Connection| anyhow::bail!("Disclosure must not run during replay");
        let route = chess::Route { fen: super::super::STARTING_FEN.into(), moves: vec![] };
        let position = chess::position_id(&chess::position(&route.fen)?);
        db.execute(
            "WITH RECURSIVE marks(i) AS (
                SELECT 1 UNION ALL SELECT i+1 FROM marks WHERE i<?1
             ) INSERT INTO coverage_exclusion
             SELECT 'white',?2,'e2e4','retained-'||i,?3,1,1 FROM marks",
            (MAX_MARKS - 1, &position, serde_json::to_string(&route)?),
        )?;
        db.execute("UPDATE coverage_exclusion_revision SET revision=1", [])?;
        let mut command = Command {
            dataset: db::dataset(&db)?,
            command: "00000000-0000-0000-0000-000000000001".into(),
            revision: 1,
            excluded: true,
            mark: Mark { color: "white".into(), movement: "e2e4".into(), target: String::new(), route },
        };
        let accepted = change(&mut db, &command, safe)?;
        assert_eq!(accepted["revision"], 2);
        let saturated = db.total_changes();
        assert_eq!(change(&mut db, &command, unavailable)?, accepted);
        command.command = "00000000-0000-0000-0000-000000000002".into();
        command.revision = 2;
        command.mark.movement = "d2d4".into();
        assert_terminal(change(&mut db, &command, safe).unwrap_err(),
            "Restore an existing mark before adding another.").await?;

        command.mark.target = "retained-1".into();
        db.authorizer(Some(|context: rusqlite::hooks::AuthContext<'_>| match context.action {
            AuthAction::Read { table_name: "repertoire_choices", .. } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let failed_read = change(&mut db, &command, safe).unwrap_err();
        assert!(failed_read.is::<rusqlite::Error>());
        assert_eq!(ApiError(failed_read).into_response().status(), StatusCode::INTERNAL_SERVER_ERROR);
        db.authorizer(None::<fn(rusqlite::hooks::AuthContext<'_>) -> Authorization>);
        assert_terminal(change(&mut db, &command, safe).unwrap_err(),
            "The selected repertoire is no longer available.").await?;
        command.mark.movement = "e2e5".into();
        assert_terminal(change(&mut db, &command, safe).unwrap_err(), "Invalid coverage edge.").await?;
        let late = chess::parse_gap_pgn("1. Nf3 Nf6 2. Ng1 Ng8 3. Nf3 Nf6 4. Ng1 Ng8 5. Nf3 Nf6 6. Ng1 Ng8 7. Nf3 Nf6 8. Ng1 Ng8 9. Nf3 Nf6 10. Ng1")?.main;
        let root = std::mem::replace(&mut command.mark.route, late);
        command.mark.movement = "f6g8".into();
        assert_terminal(change(&mut db, &command, safe).unwrap_err(), "The move is after the coverage horizon.").await?;
        command.mark.route = root;
        assert_eq!(revision(&db)?, 2);
        assert_eq!(db.total_changes(), saturated);

        command.command = "00000000-0000-0000-0000-000000000003".into();
        command.excluded = false;
        command.mark.movement = "e2e4".into();
        assert_eq!(change(&mut db, &command, safe)?["revision"], 3);
        assert_eq!(capture(&db, &|| false)?.len(), MAX_MARKS - 1);
        command.command = "00000000-0000-0000-0000-000000000004".into();
        command.revision = 3;
        command.excluded = true;
        command.mark.target.clear();
        command.mark.movement = "d2d4".into();
        assert_eq!(change(&mut db, &command, safe)?["revision"], 4);
        assert_eq!(capture(&db, &|| false)?.len(), MAX_MARKS);

        command.command = "00000000-0000-0000-0000-000000000005".into();
        command.revision = 4;
        db.execute("INSERT INTO coverage_exclusion_receipt VALUES(?1,'{}')", [&command.command])?;
        let corrupt = ApiError(change(&mut db, &command, safe).unwrap_err()).into_response();
        assert_eq!(corrupt.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(&to_bytes(corrupt.into_body(), 4096).await?)?;
        assert!(body.get("code").is_none());
        Ok(())
    }

    #[test]
    fn schema_87_and_coverage_receipts_preserve_opening_and_study_ownership() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("predecessor.sqlite");
        let predecessor = crate::Database::predecessor(&path, 87)?;
        let dataset = db::dataset(&predecessor)?;
        let repertoires = crate::catalog::save_opening(
            &predecessor,
            &catalog::OpeningInput {
                name: "Sicilian".into(),
                color: "black".into(),
                route: chess::parse_gap_pgn("1. e4 c5")?.main,
                start_at: 1,
            },
            None,
        )?;
        let variant_route = chess::parse_gap_pgn("1. e4 e5")?.main;
        let variant_position = chess::position_id(&chess::board_at(&variant_route, 1)?);
        predecessor.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('retained',?1,'black','Retained')", [&repertoires])?;
        predecessor.execute(
            "INSERT INTO opening_variant_line(variant,id,route,start_at,replaces) VALUES('retained','line',?1,1,1)",
            [serde_json::to_string(&variant_route)?],
        )?;
        drop(predecessor);
        crate::Database::migrate_games(&path)?;
        let mut db = crate::Database::init(&path)?;
        assert!(crate::opening_variants::has_local_coverage_address(
            &db,
            "retained",
            &variant_position
        )?);
        let current_book = crate::opening_book::revision(&db)?;
        assert_eq!(db::dataset(&db)?, dataset);
        assert_eq!(db::Database::version(&db)?, 88);
        db.authorizer(Some(
            move |context: rusqlite::hooks::AuthContext<'_>| match context.action {
                AuthAction::Read { table_name, .. }
                    if matches!(
                        table_name,
                        "learning"
                            | "opening_variant_line"
                            | "cards"
                            | "study_work"
                            | "daily_clock"
                            | "games"
                    ) =>
                {
                    Authorization::Deny
                }
                AuthAction::Insert { table_name }
                | AuthAction::Delete { table_name }
                | AuthAction::Update { table_name, .. }
                    if !matches!(
                        table_name,
                        "coverage_exclusion"
                            | "coverage_exclusion_receipt"
                            | "coverage_exclusion_revision"
                    ) =>
                {
                    Authorization::Deny
                }
                _ => Authorization::Allow,
            },
        ));
        let mark = Mark {
            color: "black".into(),
            movement: "c7c5".into(),
            target: repertoires,
            route: chess::parse_gap_pgn("1. e4")?.main,
        };
        let mut command = Command {
            dataset,
            command: "00000000-0000-0000-0000-000000000001".into(),
            revision: 0,
            excluded: true,
            mark,
        };
        let safe = |_: &Connection| Ok(vec![]);
        let first = change(&mut db, &command, safe)?;
        let before = db.total_changes();
        assert_eq!(change(&mut db, &command, safe)?, first);
        assert_eq!(
            db.total_changes(),
            before,
            "replay must have zero durable effects"
        );
        command.command = "00000000-0000-0000-0000-000000000002".into();
        command.excluded = false;
        assert!(
            change(&mut db, &command, safe)
                .unwrap_err()
                .is::<catalog::Stale>()
        );
        command.revision = 1;
        assert_eq!(change(&mut db, &command, safe)?["excluded"], false);
        assert_eq!(capture(&db, &|| false)?.len(), 0);
        db.authorizer(None::<fn(rusqlite::hooks::AuthContext<'_>) -> Authorization>);
        assert_eq!(crate::opening_book::revision(&db)?, current_book);
        assert!(
            catalog::current_opening_reply(
                &db,
                &command.mark.target,
                first["position"].as_str().unwrap()
            )?
            .is_some()
        );
        Ok(())
    }
}
