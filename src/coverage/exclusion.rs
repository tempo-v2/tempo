//! Coverage-only decisions about exact legal edges. Study and Openings authoring
//! have no dependency on this store.
use std::{collections::HashSet, path::PathBuf};

use anyhow::{Context, Result, ensure};
use pgn_reader::{
    SanPlus,
    shakmaty::{Chess, Color, Move, Position},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::http_result::{ApiError, ApiResult, ViewResult};
use crate::{
    catalog, chess, db, opening_variants, optional_read, writer,
};

pub(super) const MAX_MARKS: usize = 4096;
const MAX_CHOICES: usize = 128;
const PAGE_SIZE: usize = 30;
const MAX_TARGET_BYTES: usize = 128;
const MAX_HANDOFF_BYTES: usize = 2048;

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
        "SELECT target FROM coverage_exclusion INDEXED BY coverage_exclusion_marked
         WHERE (color,position,movement)=(?1,?2,?3) AND excluded=1",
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

fn blocked(route: &chess::Route, board: &Chess, withheld: &[String]) -> Result<bool> {
    Ok(withheld.contains(&chess::position_id(board))
        || chess::route_crosses_positions(route, withheld, &|| Ok(()))?)
}

fn check_edge_size(mark: &Mark) -> Result<()> {
    ensure!(
        mark.route.moves.len() < 20
            && mark.route.fen.len() <= 160
            && mark.route.moves.iter().all(|movement| movement.len() <= 5)
            && mark.movement.len() <= 5
            && mark.target.len() <= MAX_TARGET_BYTES
            && matches!(mark.color.as_str(), "white" | "black"),
        Rejected::InvalidEdge
    );
    Ok(())
}

fn legal_edge(mark: &Mark) -> Result<(Chess, Move)> {
    let root = chess::position(&mark.route.fen).map_err(|_| Rejected::InvalidEdge)?;
    let learner = if mark.color == "white" {
        Color::White
    } else {
        Color::Black
    };
    ensure!(
        chess::fen(&root) == super::STARTING_FEN,
        Rejected::NonstandardRoot
    );
    let board =
        chess::board_at(&mark.route, mark.route.moves.len()).map_err(|_| Rejected::InvalidEdge)?;
    ensure!(
        chess::within_learner_horizon(&board, learner, super::PRIORITY_HORIZON),
        Rejected::AfterHorizon
    );
    let movement = chess::parse_move(&board, &mark.movement).map_err(|_| Rejected::InvalidEdge)?;
    Ok((board, movement))
}

fn check_disclosure(mark: &Mark, board: &Chess, withheld: &[String]) -> Result<()> {
    ensure!(
        !blocked(&mark.route, board, withheld)?,
        crate::study_disclosure::OpeningAnswerWithheld
    );
    Ok(())
}

fn check_target(db: &Connection, mark: &Mark) -> Result<()> {
    if mark.target.is_empty() {
        return Ok(());
    }
    let base = opening_variants::coverage_base(db, &mark.target, &mark.color)?;
    catalog::existing_repertoire(db, base.as_deref().unwrap_or(&mark.target), &mark.color)
        .map_err(|error| {
            if error.is::<catalog::MissingRepertoire>() {
                Rejected::MissingTarget.into()
            } else {
                error
            }
        })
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
    check_edge_size(&input.mark)?;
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
    let (board, movement) = legal_edge(mark)?;
    let movement = chess::uci(movement);
    check_disclosure(mark, &board, &withheld(&tx)?)?;
    if input.excluded {
        check_target(&tx, mark)?;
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
    handoff: Option<String>,
}

fn repertoire_name(db: &Connection, id: &str, color: &str) -> Option<String> {
    catalog::repertoire_label(db, id, color)
        .ok()
        .flatten()
        .filter(|name| name.len() <= catalog::MAX_NAME_BYTES)
}

fn target_name(db: &Connection, id: &str, color: &str) -> Option<String> {
    if id.is_empty() {
        return None;
    }
    if let Some((base, variant)) = opening_variants::coverage_label(db, id, color)
        .ok()
        .flatten()
    {
        let name = repertoire_name(db, &base, color).unwrap_or(base);
        return Some(format!("{name} · {variant}"));
    }
    repertoire_name(db, id, color)
}

#[derive(Serialize)]
struct Target {
    id: String,
    name: String,
    #[serde(skip)]
    variant: bool,
}

fn targets(db: &Connection, color: &str, stopped: &dyn Fn() -> bool) -> Result<Vec<Target>> {
    let mut choices = Vec::new();
    let mut after = String::new();
    while choices.len() < MAX_CHOICES {
        ensure!(!stopped(), optional_read::Unavailable);
        let Some(base) = catalog::next_bounded_repertoire(db, color, &after, MAX_TARGET_BYTES)?
        else {
            break;
        };
        let name = repertoire_name(db, &base, color).unwrap_or_else(|| base.clone());
        choices.push(Target {
            id: base.clone(),
            name: name.clone(),
            variant: false,
        });
        for (id, variant) in opening_variants::coverage_labels(
            db,
            &base,
            color,
            MAX_CHOICES - choices.len(),
            MAX_TARGET_BYTES,
        )? {
            choices.push(Target {
                id,
                name: format!("{name} · {variant}"),
                variant: true,
            });
        }
        after = base;
    }
    Ok(choices)
}

#[derive(Serialize)]
struct Reply {
    target: String,
    san: String,
    outside: bool,
    affected: bool,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Responses {
    Ready { replies: Vec<Reply>, complete: bool },
    Withheld,
    Unavailable,
}

/// Advisory evidence at one learner decision. This read never resolves a whole
/// variant, and uncertain inheritance cannot turn into an absence claim.
fn responses(
    db: &Connection,
    mark: &Mark,
    board: &Chess,
    movement: Move,
    choices: &[Target],
    withheld: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<Responses> {
    let opponent_move = chess::color_name(board.turn()) != mark.color;
    let mut decision = board.clone();
    if opponent_move {
        decision.play_unchecked(movement);
    }
    let position = chess::position_id(&decision);
    if withheld.contains(&position) {
        return Ok(Responses::Withheld);
    }
    let edge = (chess::position_id(board), chess::uci(movement));
    let mut prefix = HashSet::new();
    chess::visit_route(&mark.route, |_, board, movement| {
        prefix.insert((chess::position_id(board), chess::uci(movement)));
        Ok(())
    })?;
    let affects_route = opponent_move || prefix.contains(&edge);
    if opponent_move {
        prefix.insert(edge.clone());
    }
    let mut marked = HashSet::new();
    for (position, movement) in prefix {
        ensure!(!stopped(), optional_read::Unavailable);
        marked.extend(edge_targets(db, &mark.color, &position, &movement)?);
    }

    let mut replies = Vec::new();
    let mut complete = choices.len() < MAX_CHOICES;
    let mut bases = 0;
    // The picker places each base immediately before its linked variants.
    for group in choices.chunk_by(|_, next| next.variant) {
        ensure!(!stopped(), optional_read::Unavailable);
        let (target, variants) = group
            .split_first()
            .expect("a base starts each choice group");
        bases += 1;
        let reply = catalog::coverage_reply_move(db, &target.id, &mark.color, &position)?;
        if complete {
            complete = !opening_variants::has_unlisted_coverage_variant(
                db,
                &target.id,
                &mark.color,
                variants.len(),
            )?;
        }
        if complete {
            for variant in variants {
                ensure!(!stopped(), optional_read::Unavailable);
                if reply.is_some()
                    || opening_variants::has_local_coverage_address(db, &variant.id, &position)?
                {
                    complete = false;
                    break;
                }
            }
        }
        let Some(reply) = reply else {
            continue;
        };
        let legal = chess::parse_move(&decision, &reply)?;
        let outside = marked.contains("")
            || marked.contains(&target.id)
            || covers_edge(db, &mark.color, &position, &target.id, &reply)?;
        replies.push(Reply {
            target: target.id.clone(),
            san: SanPlus::from_move(decision.clone(), legal).to_string(),
            outside,
            affected: affects_route || reply == edge.1,
        });
    }
    if complete {
        ensure!(!stopped(), optional_read::Unavailable);
        complete = !catalog::has_unlisted_coverage_repertoire(db, &mark.color, bases)?;
    }
    Ok(Responses::Ready { replies, complete })
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Handoff {
    Ready {
        san: String,
        label: String,
        target_available: bool,
        targets: Vec<Target>,
        responses: Responses,
    },
    Withheld,
    Unavailable,
}

fn handoff(
    db: &Connection,
    input: &str,
    withheld: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<Handoff> {
    let addressed = (|| -> Result<_> {
        ensure!(input.len() <= MAX_HANDOFF_BYTES, Rejected::InvalidEdge);
        let mark: Mark = serde_json::from_str(input)?;
        check_edge_size(&mark)?;
        let (board, movement) = legal_edge(&mark)?;
        check_disclosure(&mark, &board, withheld)?;
        Ok((mark, board, movement))
    })();
    let (mark, board, movement) = match addressed {
        Ok(edge) => edge,
        Err(error) if error.is::<crate::study_disclosure::OpeningAnswerWithheld>() => {
            return Ok(Handoff::Withheld);
        }
        Err(_) => return Ok(Handoff::Unavailable),
    };
    let target_available = check_target(db, &mark).is_ok();
    let (targets, responses) = match targets(db, &mark.color, stopped) {
        Ok(targets) => {
            let responses = responses(db, &mark, &board, movement, &targets, withheld, stopped)
                .unwrap_or(Responses::Unavailable);
            (targets, responses)
        }
        Err(_) => (Vec::new(), Responses::Unavailable),
    };
    ensure!(!stopped(), optional_read::Unavailable);
    let number = board.fullmoves();
    let separator = if board.turn() == Color::White { "." } else { "…" };
    let san = SanPlus::from_move(board, movement).to_string();
    Ok(Handoff::Ready {
        label: format!("{number}{separator}{san}"),
        san,
        target_available,
        targets,
        responses,
    })
}

fn page(
    db: &mut Connection,
    query: Query,
    withheld: super::WithheldPositions,
    stopped: &dyn Fn() -> bool,
) -> Result<Value> {
    let tx = db.transaction()?;
    db::check_dataset(&tx, &query.dataset)?;
    let withheld = withheld(&tx)?;
    let mut statement = tx.prepare(
        "SELECT color,position,movement,target,route FROM coverage_exclusion
         WHERE excluded=1 ORDER BY color,position,movement,target LIMIT ?1 OFFSET ?2",
    )?;
    let mut cursor = statement.query([PAGE_SIZE + 1, query.offset.min(MAX_MARKS)])?;
    let mut marks = Vec::new();
    let mut more = false;
    while let Some(row) = cursor.next()? {
        ensure!(!stopped(), optional_read::Unavailable);
        if marks.len() == PAGE_SIZE {
            more = true;
            break;
        }
        let route: chess::Route = serde_json::from_str(row.get_ref(4)?.as_str()?)?;
        let board = chess::board_at(&route, route.moves.len())?;
        if blocked(&route, &board, &withheld)? {
            marks.push(Value::Null);
        } else {
            let color = row.get_ref(0)?.as_str()?;
            let target = row.get_ref(3)?.as_str()?;
            // A retired or unreadable display name cannot prevent restoring a mark.
            let name = target_name(&tx, target, color);
            marks.push(json!({
                "color":color,"position":row.get::<_, String>(1)?,"movement":row.get::<_, String>(2)?,
                "target":target,"target_name":name,"route":route
            }));
        }
    }
    let mut result =
        json!({"dataset":query.dataset,"revision":revision(&tx)?,"marks":marks,"more":more});
    if let Some(input) = query.handoff {
        result["handoff"] = json!(handoff(&tx, &input, &withheld, stopped)?);
    }
    Ok(result)
}

pub(crate) async fn list(
    path: PathBuf,
    query: Query,
    withheld: super::WithheldPositions,
) -> ViewResult {
    optional_read::read_until(
        optional_read::Reader::CoverageExclusions,
        path,
        move |db, stopped| page(db, query, withheld, stopped),
    )
    .await
    .map(crate::json_view::json_view)
    .map_err(ApiError)
}

#[cfg(test)]
mod tests;
