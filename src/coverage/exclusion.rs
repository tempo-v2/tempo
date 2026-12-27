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
mod tests {
    use super::*;
    use crate::Database;
    use axum::{body::to_bytes, http::StatusCode, response::IntoResponse};
    use rusqlite::hooks::{AuthAction, Authorization};

    #[tokio::test]
    async fn outside_moves_uses_its_own_reader_and_receipts_without_a_priority_report() -> Result<()>
    {
        use std::{future::IntoFuture, sync::Arc, time::Duration};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("outside.sqlite");
        let db = Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        db.execute_batch(
            "INSERT INTO repertoire_choices(repertoire_id,color,example_line) VALUES
                ('italian','white','Italian'),('other','black','French');
             INSERT INTO opening_variant(id,base,color,name) VALUES('evans','italian','white','Evans');
             DROP TABLE priority_gap_head;",
        )?;
        db.execute(
            "INSERT INTO repertoire_choices(repertoire_id,color,example_line) VALUES(?1,'white','Too long')",
            ["a".repeat(MAX_TARGET_BYTES + 1)],
        )?;
        let writer = writer::Writer::start(Database::open(&path)?, None)?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let app = Arc::new(crate::Runtime::new(path.clone(), writer, None));
        let server =
            tokio::spawn(axum::serve(listener, crate::router(dir.path(), port, app)).into_future());
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(4))
            .build()?;
        let endpoint = format!("http://127.0.0.1:{port}/api/coverage/exclusions");
        let route = chess::Route {
            fen: super::super::STARTING_FEN.into(),
            moves: vec![],
        };
        let edge = json!({"color":"white","movement":"e2e4","target":"evans","route":route});
        let address = edge.to_string();
        let request = |edge: &str| {
            client
                .get(&endpoint)
                .query(&[("dataset", dataset.as_str()), ("handoff", edge)])
        };
        let get = || request(&address);

        let report_reader = optional_read::Reader::CoverageGaps.slot().try_acquire()?;
        let run = async {
            let empty: Value = get().send().await?.error_for_status()?.json().await?;
            assert_eq!(empty["marks"], json!([]));
            assert_eq!(empty["handoff"]["san"], "e4");
            assert_eq!(empty["handoff"]["target_available"], true);
            assert_eq!(empty["handoff"]["targets"], json!([
                {"id":"italian","name":"Italian"},
                {"id":"evans","name":"Italian · Evans"}
            ]));
            let mark = json!({
                "dataset":dataset, "command":"00000000-0000-0000-0000-000000000001",
                "revision":0,"excluded":true,"color":"white","movement":"e2e4","target":"evans","route":route
            });
            let post = |body: &Value| client.post(&endpoint).json(body).send();
            let accepted: Value = post(&mark).await?.error_for_status()?.json().await?;
            assert_eq!(accepted["revision"], 1);
            db.execute("UPDATE repertoire_choices SET example_line='King Pawn' WHERE repertoire_id='italian'", [])?;
            let marked: Value = get().send().await?.error_for_status()?.json().await?;
            assert_eq!(marked["revision"], 1);
            assert_eq!(marked["marks"][0]["target_name"], "King Pawn · Evans");
            assert_eq!(marked["handoff"]["targets"][1]["name"], "King Pawn · Evans");

            db.execute(
                "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<126)
                 INSERT INTO opening_variant(id,base,color,name)
                 SELECT printf('variant-%03d',i),'italian','white',printf('Variant %03d',i) FROM n",
                [],
            )?;
            let choices = |page: &Value| {
                page["handoff"]["targets"].as_array().unwrap().iter()
                    .map(|target| target["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
            };
            let full: Value = get().send().await?.error_for_status()?.json().await?;
            let selected = choices(&full);
            assert_eq!(selected.len(), MAX_CHOICES);
            assert_eq!(selected.last().map(String::as_str), Some("variant-125"));
            let mut beyond_cap = edge.clone();
            beyond_cap["target"] = json!("variant-126");
            let direct: Value = request(&beyond_cap.to_string())
                .send().await?.error_for_status()?.json().await?;
            assert_eq!(direct["handoff"]["target_available"], true);
            assert_eq!(choices(&direct), selected);
            db.execute("UPDATE opening_variant SET name='A first label' WHERE id='variant-126'", [])?;
            db.execute(
                "UPDATE repertoire_choices SET example_line=?1 WHERE repertoire_id='italian'",
                ["\u{1}".repeat(4096)],
            )?;
            let bounded: Value = get().send().await?.error_for_status()?.json().await?;
            assert_eq!(choices(&bounded), selected, "display names do not change the admitted addresses");
            assert_eq!(bounded["marks"][0]["target_name"], "italian · Evans");
            assert_eq!(bounded["handoff"]["targets"][0]["name"], "italian");
            db.execute("DELETE FROM opening_variant WHERE id LIKE 'variant-%'", [])?;
            db.execute("UPDATE repertoire_choices SET example_line='King Pawn' WHERE repertoire_id='italian'", [])?;

            let invalid: Value = request(&"a".repeat(MAX_HANDOFF_BYTES + 1))
                .send().await?.error_for_status()?.json().await?;
            assert_eq!(invalid["handoff"], json!({"status":"unavailable"}));
            assert_eq!(invalid["marks"], marked["marks"]);

            let blind = db.unchecked_transaction()?;
            let position = chess::position_id(&chess::position(&route.fen)?);
            blind.execute(
                "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                 VALUES('blind','tactic','Blind fixture','white',?1,?2,'[\"e2e4\"]')",
                (&route.fen, position),
            )?;
            crate::study_store::issue(&blind, Some(("blind", "tactic")))?;
            blind.commit()?;
            let hidden: Value = get().send().await?.error_for_status()?.json().await?;
            assert_eq!(hidden["marks"], json!([null]));
            assert_eq!(hidden["handoff"], json!({"status":"withheld"}));
            let mut prefix = edge.clone();
            prefix["route"]["moves"] = json!(["e2e4","e7e5"]);
            prefix["movement"] = json!("g1f3");
            let hidden_prefix: Value = request(&prefix.to_string())
                .send().await?.error_for_status()?.json().await?;
            assert_eq!(hidden_prefix["handoff"], json!({"status":"withheld"}));
            let replay_while_blind: Value = post(&mark).await?.error_for_status()?.json().await?;
            assert_eq!(replay_while_blind, accepted);
            crate::study_store::issue(&db, None)?;

            db.execute("DELETE FROM opening_variant WHERE id='evans'", [])?;
            let retained: Value = get().send().await?.error_for_status()?.json().await?;
            assert_eq!(retained["marks"][0]["target"], "evans");
            assert_eq!(retained["marks"][0]["target_name"], Value::Null);
            assert_eq!(retained["handoff"]["target_available"], false);
            assert_eq!(retained["handoff"]["targets"], json!([{"id":"italian","name":"King Pawn"}]));
            db.execute("DROP TABLE opening_variant", [])?;
            let unavailable: Value = get().send().await?.error_for_status()?.json().await?;
            assert_eq!(unavailable["marks"], retained["marks"]);
            assert_eq!(unavailable["handoff"]["targets"], json!([]));
            let restored: Value = post(&json!({
                "dataset":dataset,"command":"00000000-0000-0000-0000-000000000002",
                "revision":1,"excluded":false,"color":"white","movement":"e2e4","target":"evans","route":route
            })).await?.error_for_status()?.json().await?;
            assert_eq!(restored["revision"], 2);
            let replayed: Value = post(&mark).await?.error_for_status()?.json().await?;
            assert_eq!(replayed, accepted);
            let final_page: Value = get().send().await?.error_for_status()?.json().await?;
            assert_eq!(final_page["marks"], json!([]));
            assert_eq!(final_page["revision"], 2);
            let ordinary: Value = client.get(&endpoint).query(&[("dataset", &dataset)])
                .send().await?.error_for_status()?.json().await?;
            assert!(ordinary.get("handoff").is_none());
            assert_eq!(
                db.query_row("SELECT count(*) FROM coverage_exclusion_receipt", [], |row| row.get::<_, i64>(0))?,
                2
            );
            Ok(())
        }.await;
        drop(report_reader);
        server.abort();
        run
    }

    #[test]
    fn handoff_checks_published_replies_at_the_disclosed_learner_decision() -> Result<()> {
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mark-responses.sqlite");
        let mut db = Database::init(&path)?;
        let database = db::dataset(&db)?;
        let book = |name: &str, color: &str, pgn: &str, start_at| {
            catalog::save_opening(&db, &catalog::OpeningInput {
                name: name.into(), color: color.into(), start_at,
                route: chess::parse_gap_pgn(pgn)?.main,
            }, None)
        };
        let slav = book("Slav", "black", "1. d4 d5 2. c4 c6", 1)?;
        let sicilian = book("Sicilian", "black", "1. e4 c5", 1)?;
        // A real saved reply to c4 for the other learner color is irrelevant.
        book("English", "white", "1. c4 e5 2. Nc3", 0)?;
        let route = chess::Route { fen: super::super::STARTING_FEN.into(), moves: Vec::new() };
        let request = |movement: &str, scope: &str| Query {
            dataset: database.clone(), offset: 0,
            handoff: Some(json!({"color":"black","target":scope,"movement":movement,"route":route}).to_string()),
        };
        // The real projection may use only the addressed coverage, catalog and
        // variant capabilities. Preparation on a fresh connection observes every read.
        let denied = Arc::new(AtomicUsize::new(0));
        let observed = denied.clone();
        let mut reader = Database::open(&path)?;
        reader.authorizer(Some(move |context: rusqlite::hooks::AuthContext<'_>| match context.action {
            AuthAction::Read { table_name, .. } if matches!(table_name,
                "metadata" | "coverage_exclusion" | "coverage_exclusion_revision" | "repertoire_choices"
                | "opening_variant" | "opening_variant_position" | "opening_variant_line"
                | "active_opening_position" | "opening_catalog_head" | "opening_catalog_reply" | "cards"
            ) => Authorization::Allow,
            AuthAction::Select | AuthAction::Function { .. } | AuthAction::Transaction { .. } => Authorization::Allow,
            _ => { observed.fetch_add(1, Ordering::Relaxed); Authorization::Deny }
        }));
        let e4 = page(&mut reader, request("e2e4", &slav), |_| Ok(vec![]), &|| false)?;
        assert_eq!(e4["handoff"]["label"], "1.e4");
        let covered = json!({"status":"ready","complete":true,"replies":[
            {"target":sicilian,"san":"c5","outside":false,"affected":true}
        ]});
        assert_eq!(e4["handoff"]["responses"], covered);
        let c4 = page(&mut reader, request("c2c4", &slav), |_| Ok(vec![]), &|| false)?;
        assert_eq!(c4["handoff"]["responses"], json!({"status":"ready","complete":true,"replies":[]}));

        let play = chess::parse_gap_pgn("1. e4")?.main;
        let protected = page(&mut reader, request("e2e4", &slav), |_| {
            let route = chess::parse_gap_pgn("1. e4")?.main;
            Ok(vec![chess::position_id(&chess::board_at(&route, 1)?)])
        }, &|| false)?;
        assert_eq!(protected["handoff"]["responses"], json!({"status":"withheld"}));
        assert_eq!(protected["handoff"]["label"], "1.e4");

        let mut mark = Command {
            dataset: database.clone(), command: "00000000-0000-0000-0000-000000000001".into(),
            revision: 0, excluded: true, mark: Mark {
                color: "black".into(), movement: "e2e4".into(), target: slav.clone(), route: route.clone(),
            },
        };
        change(&mut db, &mark, |_| Ok(vec![]))?;
        let scoped = page(&mut reader, request("e2e4", &slav), |_| Ok(vec![]), &|| false)?;
        assert_eq!(scoped["handoff"]["responses"], covered, "a Slav mark leaves the Sicilian reply available");

        mark.revision = 1;
        mark.command = "00000000-0000-0000-0000-000000000002".into();
        mark.mark.movement = "c7c5".into();
        mark.mark.target = sicilian.clone();
        mark.mark.route = play;
        change(&mut db, &mark, |_| Ok(vec![]))?;
        let excluded = page(&mut reader, request("e2e4", &slav), |_| Ok(vec![]), &|| false)?;
        assert_eq!(excluded["handoff"]["responses"]["replies"][0]["outside"], true);

        db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('linked',?1,'black','Linked')", [&sicilian])?;
        let incomplete = page(&mut reader, request("e2e4", &slav), |_| Ok(vec![]), &|| false)?;
        assert_eq!(incomplete["handoff"]["responses"]["complete"], false);
        let absent = page(&mut reader, request("c2c4", &slav), |_| Ok(vec![]), &|| false)?;
        assert_eq!(absent["handoff"]["responses"]["complete"], true);
        assert_eq!(reader.total_changes(), 0);
        assert_eq!(denied.load(Ordering::Relaxed), 0);
        Ok(())
    }

    fn read_bounded_handoff(path: &std::path::Path, dataset: &str, mark: &Mark) -> Result<Value> {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let mut reader = Database::open(path)?;
        let denied = Arc::new(AtomicUsize::new(0));
        let observed = denied.clone();
        reader.authorizer(Some(
            move |context: rusqlite::hooks::AuthContext<'_>| match context.action {
                AuthAction::Read {
                    table_name: "opening_variant_line",
                    column_name: "variant" | "id" | "archived",
                    ..
                }
                | AuthAction::Select
                | AuthAction::Function { .. }
                | AuthAction::Transaction { .. } => Authorization::Allow,
                AuthAction::Read { table_name, .. }
                    if matches!(
                        table_name,
                        "metadata"
                            | "coverage_exclusion"
                            | "coverage_exclusion_revision"
                            | "repertoire_choices"
                            | "opening_variant"
                            | "opening_variant_position"
                            | "active_opening_position"
                            | "opening_catalog_head"
                            | "opening_catalog_reply"
                            | "cards"
                    ) =>
                {
                    Authorization::Allow
                }
                _ => {
                    observed.fetch_add(1, Ordering::Relaxed);
                    Authorization::Deny
                }
            },
        ));
        const STEPS: usize = 12_000;
        let steps = Arc::new(AtomicUsize::new(0));
        let elapsed = steps.clone();
        reader.progress_handler(
            100,
            Some(move || elapsed.fetch_add(100, Ordering::Relaxed) + 100 >= STEPS),
        );
        let view = page(
            &mut reader,
            Query {
                dataset: dataset.into(),
                offset: 0,
                handoff: Some(serde_json::to_string(mark)?),
            },
            |_| Ok(vec![]),
            &|| false,
        )?;
        assert!(steps.load(Ordering::Relaxed) < STEPS);
        assert_eq!(reader.total_changes(), 0);
        assert_eq!(denied.load(Ordering::Relaxed), 0);
        Ok(view["handoff"].clone())
    }

    #[test]
    fn handoff_respects_earlier_marks_on_the_exact_route() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("earlier-marks.sqlite");
        let mut db = Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        let save = |name: &str, pgn: &str| {
            catalog::save_opening(
                &db,
                &catalog::OpeningInput {
                    name: name.into(),
                    color: "black".into(),
                    start_at: 1,
                    route: chess::parse_gap_pgn(pgn)?.main,
                },
                None,
            )
        };
        let sicilian = save("Sicilian", "1. e4 c5 2. Nf3 d6")?;
        let alternate = save("Alternate Sicilian", "1. Nf3 c5 2. e4 Nc6")?;
        let addressed = |pgn: &str, movement: &str| -> Result<Mark> {
            Ok(Mark {
                color: "black".into(),
                target: alternate.clone(),
                movement: movement.into(),
                route: chess::parse_gap_pgn(pgn)?.main,
            })
        };
        let exact = addressed("1. e4 c5", "g1f3")?;
        let transposed = addressed("1. Nf3 c5", "e2e4")?;
        let exact_reply = addressed("1. e4 c5 2. Nf3", "b8c6")?;
        let mut live = read_bounded_handoff(&path, &dataset, &exact)?["responses"].clone();
        assert_eq!(live["complete"], true);
        assert_eq!(
            read_bounded_handoff(&path, &dataset, &transposed)?["responses"],
            live
        );
        let mut mark = Command {
            dataset: dataset.clone(),
            command: "00000000-0000-0000-0000-000000000001".into(),
            revision: 0,
            excluded: true,
            mark: Mark {
                color: "black".into(),
                movement: "e2e4".into(),
                target: sicilian.clone(),
                route: chess::Route {
                    fen: exact.route.fen.clone(),
                    moves: vec![],
                },
            },
        };
        change(&mut db, &mark, |_| Ok(vec![]))?;
        mark.revision = 1;
        mark.command = "00000000-0000-0000-0000-000000000002".into();
        mark.mark.target.clear();
        mark.mark.movement = "d2d4".into(); // A global mark on a different root move.
        change(&mut db, &mark, |_| Ok(vec![]))?;
        db.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?1)
             INSERT INTO coverage_exclusion
             SELECT 'black', printf('off-route-%d',i),'e2e4','',?2,1,1 FROM n",
            (MAX_MARKS - 2, serde_json::to_string(&mark.mark.route)?),
        )?;

        assert_eq!(
            read_bounded_handoff(&path, &dataset, &transposed)?["responses"],
            live
        );
        let saved = live["replies"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|reply| reply["target"] == sicilian)
            .unwrap();
        assert_eq!(saved["san"], "d6");
        assert_eq!(saved["outside"], false);
        saved["outside"] = json!(true);
        assert_eq!(
            read_bounded_handoff(&path, &dataset, &exact)?["responses"],
            live
        );
        live["replies"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|reply| reply["target"] == sicilian)
            .unwrap()["affected"] = json!(false);
        assert_eq!(
            read_bounded_handoff(&path, &dataset, &exact_reply)?["responses"],
            live
        );
        Ok(())
    }

    #[test]
    fn handoff_predicts_marks_on_repeated_learner_edges() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("repeated-learner-edge.sqlite");
        let mut db = Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        let italian = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Italian".into(),
                color: "white".into(),
                start_at: 0,
                route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bc4")?.main,
            },
            None,
        )?;
        let lead_in = chess::parse_gap_pgn("1. Nf3 Nf6 2. Ng1 Ng8")?.main;
        for (revision, movement, affected) in [(0, "b1c3", false), (1, "g1f3", true)] {
            let command = Command {
                dataset: dataset.clone(),
                command: format!("00000000-0000-0000-0000-{:012}", revision + 1),
                revision,
                excluded: true,
                mark: Mark {
                    color: "white".into(),
                    movement: movement.into(),
                    target: italian.clone(),
                    route: lead_in.clone(),
                },
            };
            let before = read_bounded_handoff(&path, &dataset, &command.mark)?;
            assert_eq!(
                before["responses"],
                json!({"status":"ready","complete":true,"replies":[
                    {"target":italian,"san":"e4","outside":false,"affected":affected}
                ]}),
                "preview for {movement}"
            );
            let receipt = change(&mut db, &command, |_| Ok(vec![]))?;
            assert_eq!(receipt["revision"], revision + 1);
            let after = read_bounded_handoff(&path, &dataset, &command.mark)?;
            assert_eq!(
                after["responses"]["replies"][0]["outside"],
                before["responses"]["replies"][0]["affected"],
                "saved scope matches preview for {movement}"
            );
        }
        Ok(())
    }

    #[test]
    fn handoff_reports_incomplete_for_unpickable_retained_scopes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("retained-scopes.sqlite");
        let db = Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        let slav = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Slav".into(),
                color: "black".into(),
                start_at: 1,
                route: chess::parse_gap_pgn("1. d4 d5 2. c4 c6")?.main,
            },
            None,
        )?;
        let white = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Italian".into(),
                color: "white".into(),
                start_at: 0,
                route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bc4")?.main,
            },
            None,
        )?;
        let limit = "é".repeat(MAX_TARGET_BYTES / 2);
        db.execute("INSERT INTO repertoire_choices(repertoire_id,color,example_line) VALUES(?1,'black','At limit')", [&limit])?;
        db.execute(
            "INSERT INTO opening_variant(id,base,color,name) VALUES(?1,?2,'white','At limit')",
            (&limit, &white),
        )?;
        let c4 = Mark {
            color: "black".into(),
            movement: "c2c4".into(),
            target: slav,
            route: chess::Route {
                fen: super::super::STARTING_FEN.into(),
                moves: vec![],
            },
        };
        let nf6 = Mark {
            color: "white".into(),
            movement: "g8f6".into(),
            target: white.clone(),
            route: chess::parse_gap_pgn("1. e4 e5 2. Bc4")?.main,
        };
        let black_before = read_bounded_handoff(&path, &dataset, &c4)?;
        let white_before = read_bounded_handoff(&path, &dataset, &nf6)?;
        let absent = json!({"status":"ready","complete":true,"replies":[]});
        for view in [&black_before, &white_before] {
            assert!(
                view["targets"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|target| target["id"] == limit)
            );
        }
        assert_eq!(black_before["responses"], absent);
        assert_eq!(white_before["responses"], absent);

        // The address exceeds the mark limit in bytes even though it has fewer characters.
        let long = "é".repeat(MAX_TARGET_BYTES / 2 + 1);
        let reply = chess::parse_gap_pgn("1. c4 e5")?.main;
        catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Retained Black".into(),
                color: "black".into(),
                start_at: 1,
                route: reply.clone(),
            },
            Some(&long),
        )?;
        assert_eq!(
            catalog::coverage_reply_move(
                &db,
                &long,
                "black",
                &chess::position_id(&chess::board_at(&reply, 1)?)
            )?,
            Some("e7e5".into())
        );
        db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES(?1,?2,'white','Retained White')", (&long, &white))?;
        let reply = chess::parse_gap_pgn("1. e4 e5 2. Bc4 Nf6 3. d3")?.main;
        let position = chess::position_id(&chess::board_at(&reply, 4)?);
        let (line, _) = opening_variants::prepare_line(
            &db,
            &white,
            "white",
            &long,
            opening_variants::Line {
                route: reply,
                start_at: 2,
                replaces: true,
            },
            &|| false,
        )?;
        opening_variants::insert_line(&db, &long, &line)?;
        assert!(opening_variants::has_local_coverage_address(
            &db, &long, &position
        )?);
        let black = read_bounded_handoff(&path, &dataset, &c4)?;
        let white = read_bounded_handoff(&path, &dataset, &nf6)?;
        let incomplete = json!({"status":"ready","complete":false,"replies":[]});
        assert_eq!(black["targets"], black_before["targets"]);
        assert_eq!(white["targets"], white_before["targets"]);
        assert_eq!(
            [&black["responses"], &white["responses"]],
            [&incomplete, &incomplete]
        );
        Ok(())
    }

    #[test]
    fn marked_page_uses_addressed_marks_labels_and_disclosure_only() -> Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("outside.sqlite");
        let mut db = Database::init(&path)?;
        db.execute(
            "INSERT INTO repertoire_choices(repertoire_id,color,example_line) VALUES('active','white','Italian')",
            [],
        )?;
        let route = chess::Route {
            fen: super::super::STARTING_FEN.into(),
            moves: vec![],
        };
        let dataset = db::dataset(&db)?;
        change(
            &mut db,
            &Command {
                dataset: dataset.clone(),
                command: "00000000-0000-0000-0000-000000000001".into(),
                revision: 0,
                excluded: true,
                mark: Mark {
                    color: "white".into(),
                    movement: "e2e4".into(),
                    target: "active".into(),
                    route,
                },
            },
            |_| Ok(vec![]),
        )?;
        db.execute(
            "UPDATE repertoire_choices SET example_line=CAST(x'ff' AS TEXT) WHERE repertoire_id='active'",
            [],
        )?;
        drop(db);
        // Fresh statement preparation checks reads and writes at the actual projection.
        let mut db = Database::open(&path)?;
        let denied = Arc::new(AtomicUsize::new(0));
        let attempts = denied.clone();
        db.authorizer(Some(
            move |context: rusqlite::hooks::AuthContext<'_>| match context.action {
                AuthAction::Read { table_name, .. }
                    if matches!(
                        table_name,
                        "metadata"
                            | "coverage_exclusion"
                            | "coverage_exclusion_revision"
                            | "repertoire_choices"
                            | "opening_variant"
                    ) =>
                {
                    Authorization::Allow
                }
                AuthAction::Select
                | AuthAction::Function { .. }
                | AuthAction::Transaction { .. } => Authorization::Allow,
                _ => {
                    attempts.fetch_add(1, Ordering::Relaxed);
                    Authorization::Deny
                }
            },
        ));
        let query = || Query {
            dataset: dataset.clone(),
            offset: 0,
            handoff: None,
        };
        let visible = page(&mut db, query(), |_| Ok(vec![]), &|| false)?;
        assert_eq!(visible["marks"][0]["target"], "active");
        assert_eq!(visible["marks"][0]["target_name"], Value::Null);
        assert!(visible.get("handoff").is_none());
        let withheld = page(
            &mut db,
            query(),
            |_| {
                Ok(vec![chess::position_id(&chess::position(
                    super::super::STARTING_FEN,
                )?)])
            },
            &|| false,
        )?;
        assert_eq!(withheld["marks"], json!([null]));
        assert_eq!(withheld["revision"], visible["revision"]);
        assert_eq!(denied.load(Ordering::Relaxed), 0);
        assert_eq!(db.total_changes(), 0);
        Ok(())
    }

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
        assert_eq!(db::Database::version(&db)?, db::SCHEMA);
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
