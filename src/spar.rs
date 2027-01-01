//! Spar's addressed game state. No Study, Queue, or Games archive intake.
pub(crate) mod review;
use crate::{
    chess::{self, Route},
    db, opening_maia, writer,
};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{Duration, Instant},
};

#[derive(Clone, Serialize, Deserialize, Debug)]
pub(crate) struct Line {
    id: String,
    name: String,
    repertoire: String,
    color: String,
    moves: Vec<String>,
    #[serde(default)]
    revision: i64,
    #[serde(default)]
    repertoire_basis: Option<i64>,
}
#[derive(Clone, Serialize, Deserialize, Debug)]
pub(crate) struct Game {
    id: String,
    revision: i64,
    line: Line,
    route: Route,
    departure: Option<usize>,
    free: bool,
    result: Option<String>,
    started_at: i64,
    finished_at: Option<i64>,
    timing: Vec<Value>,
    model_moves: Vec<ModelMove>,
    draw_claim: bool,
    repertoire_basis: Option<i64>,
}
#[derive(Clone, Serialize, Deserialize, Debug)]
struct ModelMove {
    ply: usize,
    evidence: ModelEvidence,
}
#[derive(Clone, Serialize, Deserialize, Debug)]
struct ModelEvidence {
    profile: String,
    distribution: String,
    draw: String,
    probability: String,
}
struct ModelChoice {
    movement: String,
    evidence: ModelEvidence,
}
impl Game {
    fn board(&self) -> Result<pgn_reader::shakmaty::Chess> {
        chess::board_at(&self.route, self.route.moves.len())
    }
    fn learner_turn(&self) -> Result<bool> {
        Ok(chess::color_name(self.board()?.turn()) == self.line.color)
    }
    fn append(
        &mut self,
        movement: String,
        timing: Value,
        model: Option<ModelEvidence>,
    ) -> Result<()> {
        ensure!(self.result.is_none(), "Game ended");
        ensure!(
            self.route.moves.len() < chess::MAX_PLIES,
            "Game move limit reached; end for review"
        );
        let board = self.board()?;
        let legal = chess::parse_move(&board, &movement)?;
        let movement = chess::uci(legal);
        let ply = self.route.moves.len();
        if !self.free && self.line.moves.get(ply) != Some(&movement) {
            self.departure = Some(ply);
            self.free = true;
        }
        self.route.moves.push(movement);
        self.timing.push(timing);
        if let Some(evidence) = model {
            self.model_moves.push(ModelMove { ply, evidence });
        }
        self.free |= self.route.moves.len() >= self.line.moves.len();
        self.revision += 1;
        (self.result, self.draw_claim) = chess::spar_outcome(&self.route)?;
        if self.result.is_some() {
            self.finished_at = Some(chrono::Utc::now().timestamp());
        }
        Ok(())
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Command {
    dataset: String,
    request: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    route_basis: Option<String>,
    #[serde(flatten)]
    action: Action,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Action {
    SaveLine {
        line: Line,
    },
    Start {
        line: String,
        color: String,
        line_revision: i64,
    },
    Move {
        game: String,
        revision: i64,
        movement: String,
        #[serde(default)]
        timing: Value,
    },
    Opponent {
        game: String,
        revision: i64,
    },
    Finish {
        game: String,
        revision: i64,
        resign: bool,
    },
    ClaimDraw {
        game: String,
        revision: i64,
    },
    DeleteLine {
        line: String,
        revision: i64,
    },
}
/// Derive an optional review address from an authoritative accepted game
/// receipt. Line commands and rejected/pending deliveries have no review work.
pub(crate) fn committed_review(command:&Command, receipt:&Value)->Option<review::Start> {
    #[derive(Deserialize)]
    struct Accepted<'a> {
        request: &'a str,
        dataset: &'a str,
        id: &'a str,
        result: Option<&'a str>,
    }
    if matches!(&command.action, Action::SaveLine { .. } | Action::DeleteLine { .. }) {
        return None;
    }
    let accepted = Accepted::deserialize(receipt).ok()?;
    if accepted.request != command.request || accepted.dataset != command.dataset {
        return None;
    }
    let ply = if accepted.result.is_some() {
        None
    } else {
        Some(receipt.pointer("/route/moves")?.as_array()?.len().checked_sub(1)?)
    };
    Some(review::Start {
        dataset: command.dataset.clone(),
        game: accepted.id.to_owned(),
        ply,
        retry_generation: None,
    })
}

fn timing(value: Value) -> Value {
    if value.get("status").and_then(Value::as_str) == Some("active") {
        if let Some(ms) = value
            .get("ms")
            .and_then(Value::as_u64)
            .filter(|ms| *ms <= 3_600_000)
        {
            return json!({"status":"active","ms":ms});
        }
    }
    json!({"status": if value.get("status").and_then(Value::as_str)==Some("interrupted") {"interrupted"} else {"unknown"}})
}
fn game(db: &Connection, id: &str) -> Result<Game> {
    let payload: String =
        db.query_row("SELECT payload FROM spar_games WHERE id=?1", [id], |r| {
            r.get(0)
        })?;
    Ok(serde_json::from_str(&payload)?)
}
fn line(db: &Connection, id: &str) -> Result<Line> {
    let payload: String =
        db.query_row("SELECT payload FROM spar_lines WHERE id=?1", [id], |r| {
            r.get(0)
        })?;
    Ok(serde_json::from_str(&payload)?)
}
fn addressed(db: &Connection, id: &str, revision: i64) -> Result<Game> {
    let game = game(db, id)?;
    ensure!(
        game.revision == revision && game.result.is_none(),
        "Stale or ended game"
    );
    Ok(game)
}
fn persist(db: &Connection, game: &Game) -> Result<()> {
    db.execute("INSERT INTO spar_games VALUES (?1,?2,?3) ON CONFLICT(id) DO UPDATE SET revision=excluded.revision,payload=excluded.payload", (&game.id, game.revision, serde_json::to_string(game)?))?;
    Ok(())
}
// The issued line remains on the server. Replaying a prior command grants
// no new permission to see its unplayed replies or post-game assessment.
fn game_delivery(mut value: Value) -> Value {
    if let Some(line) = value.get_mut("line").and_then(Value::as_object_mut) {
        line.retain(|key, _| matches!(key.as_str(), "id" | "name" | "color" | "revision"));
        line.insert("moves".into(), json!([]));
        // Never distinguish a scripted opponent from a model choice, or
        // identify whether the last move agreed with the issued line.
        if let Some(game) = value.as_object_mut() {
            game.retain(|key, _| matches!(key.as_str(),
                "request" | "dataset" | "id" | "revision" | "line" | "route" |
                "result" | "draw_claim" | "timing" | "started_at" | "finished_at"));
            game.insert("departure".into(), Value::Null);
        }
    }
    value
}

fn receipt(db: &Connection, command: &Command) -> Result<Option<Value>> {
    let row: Option<(String, String)> = db
        .query_row(
            "SELECT command,response FROM spar_receipts WHERE request=?1",
            [&command.request],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    row.map(|(saved, response)| {
        ensure!(
            saved == serde_json::to_string(command)?,
            "Conflicting request"
        );
        Ok(game_delivery(serde_json::from_str(&response)?))
    })
    .transpose()
}
fn validate(db: &Connection, command: &Command) -> Result<()> {
    ensure!(db::dataset(db)? == command.dataset, "Stale dataset");
    ensure!(
        !command.request.is_empty() && command.request.len() <= 128,
        "Invalid request"
    );
    Ok(())
}
fn sample(probabilities: &BTreeMap<String, f64>, legal: &[String], draw: f64) -> Result<String> {
    ensure!(
        draw >= 0.
            && draw < 1.
            && probabilities.len() == legal.len()
            && legal.iter().all(|m| probabilities
                .get(m)
                .is_some_and(|p| (0.0..=1.0).contains(p)))
            && (probabilities.values().sum::<f64>() - 1.).abs() < 1e-8,
        "Invalid distribution"
    );
    let mut threshold = draw * probabilities.values().sum::<f64>();
    for (movement, p) in probabilities {
        if threshold < *p {
            return Ok(movement.clone());
        }
        threshold -= p;
    }
    anyhow::bail!("Invalid distribution")
}
type PrefixAuthorization = fn(&Connection, &str, &str, &[String], &str) -> Result<()>;

fn apply_authorized(db: &mut Connection, command: Command, selected: Option<ModelChoice>,
    authorize_prefix: PrefixAuthorization) -> Result<(Value, Option<review::Start>)> {
    let (reply, first_commit) = writer::bounded_transaction(db, Instant::now() + Duration::from_millis(250), |tx| {
        validate(tx, &command)?;
        if let Some(saved) = receipt(tx, &command)? {
            return Ok((saved, false));
        }
        let mut response = match &command.action {
            Action::SaveLine { line } => {
                ensure!(
                    matches!(line.color.as_str(), "white" | "black")
                        && !line.name.trim().is_empty()
                        && line.name.len() <= 128
                        && !line.id.is_empty()
                        && line.id.len() <= 128
                        && line.repertoire.len() <= 128
                        && (1..=64).contains(&line.moves.len()),
                    "Invalid named line"
                );
                if let Some(basis) = &command.route_basis {
                    authorize_prefix(tx, &line.repertoire, &line.color, &line.moves, basis)?;
                }
                crate::catalog::existing_repertoire(tx, &line.repertoire, &line.color)?;
                let prior: Option<String> = tx
                    .query_row(
                        "SELECT payload FROM spar_lines WHERE id=?1",
                        [&line.id],
                        |r| r.get(0),
                    )
                    .optional()?;
                let expected = prior
                    .map(|payload| serde_json::from_str::<Line>(&payload))
                    .transpose()?
                    .map_or(0, |prior| prior.revision);
                ensure!(expected == line.revision, "Stale named line");
                let mut line = line.clone();
                let route = Route {
                    fen: chess::fen(&chess::position("")?),
                    moves: line.moves.clone(),
                };
                line.moves.clear();
                chess::visit_route(&route, |_, board, movement| {
                    ensure!(!board.is_game_over(), "Named line extends a finished game");
                    line.moves.push(chess::uci(movement));
                    Ok(())
                })?;
                line.revision += 1;
                line.repertoire_basis = crate::opening_book::revision(tx).ok();
                tx.execute("INSERT INTO spar_lines VALUES (?1,?2,?3) ON CONFLICT(id) DO UPDATE SET color=excluded.color,payload=excluded.payload", (&line.id,&line.color,serde_json::to_string(&line)?))?;
                json!(line)
            }
            Action::Start {
                line: id,
                color,
                line_revision,
            } => {
                let line = line(tx, id)?;
                ensure!(
                    line.color == *color && line.revision == *line_revision,
                    "Named line changed; choose it again"
                );
                let repertoire_basis = line.repertoire_basis;
                let mut game = Game {
                    id: command.request.clone(),
                    revision: 0,
                    line,
                    route: Route {
                        fen: chess::fen(&chess::position("")?),
                        moves: vec![],
                    },
                    departure: None,
                    free: false,
                    result: None,
                    started_at: chrono::Utc::now().timestamp(),
                    finished_at: None,
                    timing: vec![],
                    model_moves: vec![],
                    draw_claim: false,
                    repertoire_basis,
                };
                if !game.learner_turn()? {
                    game.append(game.line.moves[0].clone(), Value::Null, None)?;
                }
                persist(tx, &game)?;
                json!(game)
            }
            Action::Move {
                game: id,
                revision,
                movement,
                timing: observation,
            } => {
                let mut game = addressed(tx, id, *revision)?;
                ensure!(game.learner_turn()?, "Opponent turn");
                game.append(movement.clone(), timing(observation.clone()), None)?;
                persist(tx, &game)?;
                json!(game)
            }
            Action::Opponent { game: id, revision } => {
                let mut game = addressed(tx, id, *revision)?;
                ensure!(!game.learner_turn()?, "Learner turn");
                let (movement, evidence) = if game.free {
                    let choice =
                        selected.ok_or_else(|| anyhow::anyhow!("Maia unavailable; retry"))?;
                    (choice.movement, Some(choice.evidence))
                } else {
                    (game.line.moves[game.route.moves.len()].clone(), None)
                };
                game.append(movement, Value::Null, evidence)?;
                persist(tx, &game)?;
                json!(game)
            }
            Action::DeleteLine { line: id, revision } => {
                ensure!(line(tx, id)?.revision == *revision, "Stale named line");
                tx.execute("DELETE FROM spar_lines WHERE id=?1", [id])?;
                json!({"deleted":id})
            }
            Action::ClaimDraw { game: id, revision } => {
                let mut game = addressed(tx, id, *revision)?;
                ensure!(
                    game.learner_turn()? && game.draw_claim,
                    "No draw claim available"
                );
                game.result = Some("Draw claimed".into());
                game.finished_at = Some(chrono::Utc::now().timestamp());
                game.revision += 1;
                persist(tx, &game)?;
                json!(game)
            }
            Action::Finish {
                game: id,
                revision,
                resign,
            } => {
                let mut game = addressed(tx, id, *revision)?;
                game.result = Some(
                    if *resign {
                        "Resigned"
                    } else {
                        "Ended early (unfinished)"
                    }
                    .into(),
                );
                game.finished_at = Some(chrono::Utc::now().timestamp());
                game.revision += 1;
                persist(tx, &game)?;
                json!(game)
            }
        };
        response = game_delivery(response);
        response["request"] = json!(command.request);
        response["dataset"] = json!(command.dataset);
        tx.execute(
            "INSERT INTO spar_receipts VALUES (?1,?2,?3)",
            (
                &command.request,
                serde_json::to_string(&command)?,
                serde_json::to_string(&response)?,
            ),
        )?;
        Ok((response, true))
    })?;
    // Only a new commit can offer automatic review. Explicit review recovery
    // addresses the saved generation independently of command replay.
    let offer = if first_commit { committed_review(&command, &reply) } else { None };
    Ok((reply, offer))
}
#[derive(Deserialize)]
pub(crate) struct Browse {
    dataset: String,
    color: String,
    #[serde(default)]
    game: Option<String>,
    #[serde(default)]
    departure: bool,
    #[serde(default)]
    line_after: String,
    #[serde(default)]
    game_after: String,
}
type ProtectedPositions = fn(&Connection) -> Result<Vec<String>>;

fn browse(db: &Connection, query: Browse, protected: ProtectedPositions, stopped: &dyn Fn() -> bool) -> Result<Value> {
    ensure!(db::dataset(db)? == query.dataset, "Stale dataset");
    ensure!(
        matches!(query.color.as_str(), "white" | "black")
            && query.line_after.len() <= 128
            && query.game_after.len() <= 128
            && query.game.as_ref().is_none_or(|id| id.len() <= 128),
        "Invalid Spar address"
    );
    if let Some(id) = query.game {
        let saved = report_game(db, &id)?;
        if !query.departure {
            return Ok(game_delivery(json!(saved)));
        }
        ensure!(saved.result.is_some(), "Game still active");
        let length = saved.departure.map_or(saved.route.moves.len(), |ply| ply.saturating_add(1));
        let prefix = Route {
            fen: saved.route.fen.clone(),
            moves: saved.line.moves.iter().take(length).cloned().collect(),
        };
        let hidden = protected(db)?;
        ensure!(!chess::route_crosses_positions(&prefix, &hidden, &|| {
            ensure!(!stopped(), crate::optional_read::Unavailable);
            Ok(())
        })?, crate::opening_disclosure::OpeningAnswerWithheld);
        let expected = saved.departure.map(|ply| {
            ensure!(ply < saved.route.moves.len(), crate::optional_read::Unavailable);
            saved.line.moves.get(ply).ok_or_else(|| anyhow::anyhow!(crate::optional_read::Unavailable))
        }).transpose()?;
        return Ok(json!({"game":saved.id,"revision":saved.revision,
            "departure":saved.departure,"expected":expected}));
    }
    let hidden = protected(db).ok();
    let mut lines =
        db.prepare("SELECT payload FROM spar_lines WHERE color=?1 AND id>?2 ORDER BY id LIMIT 51")?;
    let lines = lines
        .query_map((&query.color, &query.line_after), |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let lines = lines
        .iter()
        .map(|s| -> Result<Value> {
            ensure!(!stopped(), crate::optional_read::Unavailable);
            let line: Line = serde_json::from_str(s)?;
            let mut value = json!(line);
            let route = Route { fen: String::new(), moves: line.moves };
            if let Some(positions) = &hidden
                && !chess::route_crosses_positions(&route, positions, &|| {
                    ensure!(!stopped(), crate::optional_read::Unavailable);
                    Ok(())
                })? {
                return Ok(value);
            }
            value["moves"] = json!([]);
            value["withheld"] = json!(true);
            Ok(value)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut games = db.prepare("SELECT id,json_extract(payload,'$.line.name'),json_extract(payload,'$.result') FROM spar_games WHERE id>?1 ORDER BY id LIMIT 51")?;
    let games = games.query_map([&query.game_after],|r|Ok(json!({"id":r.get::<_,String>(0)?,"name":r.get::<_,String>(1)?,"result":r.get::<_,Option<String>>(2)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({"lines":lines,"games":games}))
}

pub(crate) async fn read(path: PathBuf, query: Browse, protected: ProtectedPositions) -> crate::http_result::ViewResult {
    crate::optional_read::read_until(crate::optional_read::Reader::Spar, path, move |db, stopped| {
        db::Database::with_read_snapshot(db, |tx| browse(tx, query, protected, stopped))
    })
    .await
    .map(crate::json_view::json_view)
    .map_err(crate::http_result::ApiError)
}
/// Only this owner can open a Spar command snapshot or submit its transaction.
pub(crate) struct CommandStore {
    path: PathBuf,
    writer: writer::Writer,
    authorize_prefix: PrefixAuthorization,
}

impl CommandStore {
    pub(crate) fn new(
        path: PathBuf,
        writer: writer::Writer,
        authorize_prefix: PrefixAuthorization,
    ) -> Self {
        Self { path, writer, authorize_prefix }
    }

    pub(crate) async fn execute(
        self,
        command: Command,
    ) -> Result<(Value, Option<review::Start>), crate::http_result::ApiError> {
        let Self { path, writer, authorize_prefix } = self;
        let mut selected = None;
        if let Action::Opponent { game: id, revision } = &command.action {
            let query = command.clone();
            let id = id.clone();
            let revision = *revision;
            let prepared = crate::optional_read::read_value(
                crate::optional_read::Reader::Spar,
                path,
                move |db, _| {
                    validate(db, &query)?;
                    if let Some(saved) = receipt(db, &query)? {
                        return Ok((Some(saved), None));
                    }
                    let game = game(db, &id)?;
                    if game.revision != revision || game.result.is_some() || game.learner_turn()? {
                        return Ok((
                            Some(json!({"kind":"rejected","error":"Stale opponent turn"})),
                            None,
                        ));
                    }
                    Ok((None, game.free.then_some(game.route)))
                },
            )
            .await
            .map_err(crate::http_result::ApiError)?;
            if let (Some(saved), _) = prepared {
                return Ok((saved, None));
            }
            if let (_, Some(route)) = prepared {
                let legal =
                    chess::legal(&chess::board_at(&route, route.moves.len()).map_err(crate::http_result::ApiError)?);
                if let Ok(opening_maia::View::Ready { probabilities }) = opening_maia::read(route).await
                {
                    let draw = rand::random::<f64>();
                    let movement = sample(&probabilities, &legal, draw).map_err(crate::http_result::ApiError)?;
                    let evidence = ModelEvidence {
                        profile: opening_maia::profile_identity(),
                        distribution: blake3::hash(
                            &serde_json::to_vec(&probabilities)
                                .map_err(|e| crate::http_result::ApiError(e.into()))?,
                        )
                        .to_hex()
                        .to_string(),
                        draw: draw.to_string(),
                        probability: probabilities[&movement].to_string(),
                    };
                    selected = Some(ModelChoice { movement, evidence });
                } else {
                    return Ok((json!({"kind":"opponent_unavailable"}), None));
                }
            }
        }
        writer
            .foreground(move |db| apply_authorized(db, command, selected, authorize_prefix))
            .await
            .or_else(|error| {
                if error.is::<writer::BeforeCommitRollback>() {
                    Ok((json!({"kind":"rejected","error":error.root_cause().to_string()}), None))
                } else {
                    Err(error)
                }
            })
            .map_err(crate::http_result::ApiError)
    }
}

#[derive(Clone, Deserialize)]
pub(crate) struct ReportRequest {
    dataset: String,
    game: String,
}
const REPORT_PLIES: usize = 128;
type ReportAuthorization = fn(&Connection, &[String]) -> Result<()>;

enum Report {
    Saved(Value),
    Fresh(Value, Vec<String>),
}

fn report_game(db: &Connection, id: &str) -> Result<Game> {
    let payload: Option<String> = db.query_row(
        "SELECT CASE WHEN octet_length(payload)<=?2 THEN payload END FROM spar_games WHERE id=?1",
        (id, crate::optional_read::MAX_JSON),
        |row| row.get(0),
    )?;
    Ok(serde_json::from_str(&payload.ok_or(crate::optional_read::Unavailable)?)?)
}

fn report(
    db: &Connection,
    input: &ReportRequest,
    stopped: &dyn Fn() -> bool,
    authorize: ReportAuthorization,
) -> Result<Report> {
    ensure!(db::dataset(db)? == input.dataset, "Stale dataset");
    let mut game = report_game(db, &input.game)?;
    ensure!(game.result.is_some(), "Game still active");
    let truncated = game.route.moves.len() > REPORT_PLIES;
    game.route.moves.truncate(REPORT_PLIES);
    if let Some(saved) = db
        .query_row(
            "SELECT CASE WHEN octet_length(payload)<=?3 THEN payload END
             FROM spar_reports WHERE game=?1 AND revision=?2",
            (&game.id, game.revision, crate::optional_read::MAX_JSON),
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
    {
        let value = serde_json::from_str(&saved.ok_or(crate::optional_read::Unavailable)?)?;
        authorize(db, &comparison_positions(&game, &value, stopped)?)?;
        return Ok(Report::Saved(value));
    }
    let value = compare_game(db, &game, truncated, stopped)?;
    let positions = comparison_positions(&game, &value, stopped)?;
    authorize(db, &positions)?;
    Ok(Report::Fresh(value, positions))
}

// Decode the stored comparison outcomes, including predecessor reports.
// A successful opponent-prefix lookup also confirms the preceding route.
fn comparison_positions(game: &Game, value: &Value, stopped: &dyn Fn() -> bool) -> Result<Vec<String>> {
    #[derive(Deserialize)]
    #[serde(tag = "status", rename_all = "snake_case")]
    enum Finding {
        Unknown,
        NoDeparture,
        Departure { ply: usize },
        NoSavedContinuation { ply: usize },
    }
    let learner: Finding = serde_json::from_value(value["learner"].clone())?;
    let opponent: Finding = serde_json::from_value(value["opponent"].clone())?;
    let mut positions = Vec::new();
    let mut prefix = 0;
    let mut route = Vec::new();
    chess::visit_route(&game.route, |ply, board, _| {
        ensure!(!stopped(), crate::optional_read::Unavailable);
        let own = chess::color_name(board.turn()) == game.line.color;
        let compared = match if own { &learner } else { &opponent } {
            Finding::Unknown => false,
            Finding::NoDeparture => true,
            Finding::Departure { ply: end } | Finding::NoSavedContinuation { ply: end } => ply <= *end,
        };
        route.push(chess::position_id(board));
        if compared && !own {
            prefix = ply + 1;
        }
        if compared && own {
            positions.push(ply);
        }
        Ok(())
    })?;
    // Exact mate evidence is independent of repertoire coverage. Bind each
    // stored result to its actual pre-move position, including cache hits.
    if let Some(tactics) = value.get("tactics") {
        let missed = tactics["missed"].as_array().ok_or(crate::optional_read::Unavailable)?;
        ensure!(missed.len() <= route.len(), crate::optional_read::Unavailable);
        for entry in missed {
            ensure!(!stopped(), crate::optional_read::Unavailable);
            let evidence = crate::spar_analysis::Evidence::deserialize(entry)?;
            ensure!(route.get(evidence.ply) == Some(&evidence.position)
                && game.route.moves.get(evidence.ply) == Some(&evidence.played)
                && chess::position_id(&chess::position(&evidence.fen)?) == evidence.position,
                crate::optional_read::Unavailable);
            positions.push(evidence.ply);
        }
        positions.sort_unstable();
    }
    Ok(route.into_iter().enumerate().filter_map(|(ply, position)| {
        (ply < prefix || positions.binary_search(&ply).is_ok()).then_some(position)
    }).collect())
}

fn compare_game(
    db: &Connection,
    game: &Game,
    truncated: bool,
    stopped: &dyn Fn() -> bool,
) -> Result<Value> {
    let same_basis = game.repertoire_basis.is_some()
        && game.repertoire_basis == crate::opening_book::revision(db).ok();
    let mut learner = json!({"status":"unknown"});
    let mut opponent = json!({"status":"unknown"});
    let mut missed = Vec::new();
    let mut learner_observed = false;
    let mut opponent_observed = false;
    let mut learner_complete = same_basis;
    let mut opponent_complete = same_basis;
    let mut tactic_complete = true;
    chess::visit_route(&game.route, |ply, board, movement| {
        if stopped() {
            learner_complete = false;
            opponent_complete = false;
            tactic_complete = false;
            return Ok(());
        }
        let played = chess::uci(movement);
        let own = chess::color_name(board.turn()) == game.line.color;
        let position = chess::position_id(board);
        if same_basis && own && learner.get("ply").is_none() {
            learner_observed = true;
            match crate::catalog::spar_comparison_reply_at(
                db,
                &position,
                &game.line.repertoire,
                &game.line.color,
            ) {
                Ok(crate::scanner::AuthoredReply::Expected { uci, version })
                    if chess::parse_move(board, &uci).is_ok() =>
                {
                    if uci != played {
                        learner = json!({"status":"departure","ply":ply,"played":played,"version":version,"earlier_unknown":!learner_complete});
                    }
                }
                _ => learner_complete = false,
            }
        }
        if same_basis && !own && opponent.get("ply").is_none() && opponent_complete {
            opponent_observed = true;
            match crate::opening_browser::spar_prefix_membership(
                db,
                &game.line.repertoire,
                &game.line.color,
                &game.route,
                ply,
            ) {
                Ok(Some(false)) => {
                    opponent = json!({"status":"no_saved_continuation","ply":ply,"played":played});
                }
                Ok(Some(true)) => {}
                _ => opponent_complete = false,
            }
        }
        if own {
            let evidence = crate::spar_analysis::check(db, &game.id, ply, board, &played)?;
            if evidence.missed() {
                missed.push(json!(evidence));
            }
        }
        Ok(())
    })?;
    if truncated {
        learner_complete = false;
        opponent_complete = false;
        tactic_complete = false;
    }
    if learner_observed && learner_complete && learner.get("ply").is_none() {
        learner = json!({"status":"no_departure"});
    }
    if opponent_observed && opponent_complete && opponent.get("ply").is_none() {
        opponent = json!({"status":"no_departure"});
    }
    Ok(
        json!({"game":game.id,"revision":game.revision,"repertoire_basis":game.repertoire_basis,
        "learner":learner,"opponent":opponent,"tactics":{"status":if tactic_complete {"complete"} else {"partial"}, "algorithm":crate::spar_analysis::algorithm(),"missed":missed},
        "other_tactics":"skipped"}),
    )
}
pub(crate) async fn prepare_report(
    path: PathBuf,
    writer: writer::Writer,
    admission: crate::optional_read::Admission,
    input: ReportRequest,
    authorize: ReportAuthorization,
) -> Result<Vec<u8>, crate::http_result::ApiError> {
    let reader = crate::optional_read::Reader::SparReport;
    let deadline = admission.expires_at();
    let dataset = input.dataset.clone();
    let load = |admitted: crate::optional_read::Admission| {
        let input = input.clone();
        admitted.project(
            path.clone(),
            crate::optional_read::VM_BUDGET,
            move |db, stopped| {
                db::Database::with_read_snapshot(db, |tx| report(tx, &input, stopped, authorize))
            },
            |report, end, cancelled| {
                let (value, publication) = match report {
                    Report::Saved(value) => (value, None),
                    Report::Fresh(value, positions) => {
                        let revision = value["revision"].as_i64().ok_or(crate::optional_read::Unavailable)?;
                        (value, Some((revision, positions)))
                    }
                };
                Ok((crate::optional_read::encode(value, end, cancelled)?, publication))
            },
        )
    };
    let (bytes, publication) = load(admission).await.map_err(crate::http_result::ApiError)?;
    let Some((revision, positions)) = publication else {
        return Ok(bytes);
    };
    let payload = String::from_utf8(bytes).map_err(|error| crate::http_result::ApiError(error.into()))?;
    let (_owner, caller) = tokio::sync::watch::channel(());
    let game_id = input.game.clone();
    let accepted = writer
        .optional_transaction_for_caller(deadline, Some(caller), move |tx| {
            ensure!(db::dataset(tx)? == dataset, "Stale dataset");
            let current = report_game(tx, &game_id)?;
            ensure!(
                current.result.is_some() && current.revision == revision,
                "Stale report"
            );
            let inserted = tx.execute(
                "INSERT INTO spar_reports VALUES (?1,?2,?3) ON CONFLICT(game) DO NOTHING",
                (&game_id, current.revision, &payload),
            )? == 1;
            if inserted {
                authorize(tx, &positions)?;
            }
            Ok(inserted.then(|| payload.into_bytes()))
        })
        .await
        .map_err(crate::http_result::ApiError)?;
    if let Some(bytes) = accepted {
        return Ok(bytes);
    }
    // A competing snapshot may have compared a different prefix. Only
    // authorize the actual winner, once, within the original deadline.
    let retry = crate::optional_read::Admission::new(reader, deadline).map_err(crate::http_result::ApiError)?;
    match load(retry).await.map_err(crate::http_result::ApiError)? {
        (bytes, None) => Ok(bytes),
        (_, Some(_)) => Err(crate::http_result::ApiError(crate::optional_read::Unavailable.into())),
    }
}

#[derive(Deserialize)]
pub(crate) struct EvidenceRequest {
    dataset: String,
    game: String,
    ply: usize,
}

pub(crate) async fn prepare_evidence(
    path: PathBuf,
    writer: writer::Writer,
    admission: crate::optional_read::Admission,
    input: EvidenceRequest,
) -> crate::http_result::ApiResult {
    let deadline = admission.expires_at();
    let dataset = input.dataset.clone();
    let id = input.game.clone();
    let evidence = admission.project(
        path,
        crate::optional_read::VM_BUDGET,
        move |db, _| {
            ensure!(db::dataset(db)? == input.dataset, "Stale dataset");
            let game = report_game(db, &input.game)?;
            let played = game
                .route
                .moves
                .get(input.ply)
                .ok_or_else(|| anyhow::anyhow!("No committed move"))?;
            let board = chess::board_at(&game.route, input.ply)?;
            ensure!(
                chess::color_name(board.turn()) == game.line.color,
                "No learner move"
            );
            crate::spar_analysis::check(db, &game.id, input.ply, &board, played)
        },
        |value, _, _| Ok(value),
    )
    .await
    .map_err(crate::http_result::ApiError)?;
    let (_owner, caller) = tokio::sync::watch::channel(());
    writer
        .optional_transaction_for_caller(deadline, Some(caller), move |tx| {
            ensure!(db::dataset(tx)? == dataset, "Stale dataset");
            let committed = report_game(tx, &id)?;
            ensure!(
                committed.route.moves.get(evidence.ply) == Some(&evidence.played),
                "Stale evidence"
            );
            let board = chess::board_at(&committed.route, evidence.ply)?;
            ensure!(
                chess::position_id(&board) == evidence.position,
                "Stale position"
            );
            crate::spar_analysis::publish(tx, &id, &evidence)
        })
        .await
        .map_err(crate::http_result::ApiError)?;
    Ok(axum::Json(json!({"kind":"complete"})))
}

#[cfg(test)]
mod tests {
    pub(super) fn report_admission() -> anyhow::Result<crate::optional_read::Admission> {
        let reader = crate::optional_read::Reader::SparReport;
        crate::optional_read::Admission::new(reader, reader.deadline())
    }

    use super::*;
    fn apply(db: &mut Connection, command: Command, selected: Option<ModelChoice>) -> Result<Value> {
        apply_authorized(db, command, selected, crate::db::interactive::opening_reads::authorize_spar_prefix).map(|(reply, _)| reply)
    }
    fn command(dataset: &str, request: &str, action: Action) -> Command {
        Command {
            dataset: dataset.into(),
            request: request.into(),
            route_basis: None,
            action,
        }
    }
    fn test_choice(movement: &str) -> ModelChoice {
        ModelChoice {
            movement: movement.into(),
            evidence: ModelEvidence {
                profile: "fixture".into(),
                distribution: "fixture".into(),
                draw: "0".into(),
                probability: "1".into(),
            },
        }
    }
    #[test]
    fn repertoire_prefix_save_rechecks_current_disclosure_and_membership() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("spar-prefix.sqlite");
        let mut db = db::Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        for color in ["white", "black"] {
            let moves = ["e2e4", "e7e5", "g1f3"].map(String::from).to_vec();
            let book = crate::catalog::save_opening(&db, &crate::catalog::OpeningInput {
                name: format!("{color} book"), color: color.into(),
                route: Route { fen: String::new(), moves: moves.clone() }, start_at: 0,
            }, None)?;
            let prefix = moves[..2].to_vec();
            let input = serde_json::from_value(json!({
                "dataset":dataset, "book":{"id":book,"color":color}, "moves":prefix
            }))?;
            let page = serde_json::to_value(crate::opening_browser::read(&db, input, &[], &|| false)?)?;
            assert_eq!(page["books"][0]["matched"], 2);
            let basis = page["books"][0]["spar_basis"].as_str().unwrap().to_string();
            let mut save = command(&dataset, &format!("save-{color}"), Action::SaveLine {
                line: Line {
                    id: format!("line-{color}"), name: "Prefix".into(), repertoire: book.clone(),
                    color: color.into(), moves: prefix.clone(), revision: 0, repertoire_basis: None,
                },
            });
            save.route_basis = Some(basis);
            let accepted = apply(&mut db, save.clone(), None)?;
            assert_eq!(accepted["moves"], json!(prefix));
            assert_eq!(apply(&mut db, save.clone(), None)?, accepted);
            let started = apply(&mut db, command(&dataset, &format!("game-{color}"),
                Action::Start { line: format!("line-{color}"), color: color.into(), line_revision: 1 }), None)?;
            assert_eq!(started["line"]["moves"], json!([]));
            assert!(started["line"].get("move_count").is_none());
            assert_eq!(game(&db, &format!("game-{color}"))?.line.moves, prefix);
            assert_eq!(started["route"]["moves"], if color == "black" { json!(["e2e4"]) } else { json!([]) });
            let mut wrong = save.clone();
            wrong.request = format!("wrong-{color}");
            if let Action::SaveLine { line } = &mut wrong.action {
                line.id = format!("wrong-{color}");
                line.moves = vec!["d2d4".into()];
            }
            assert!(apply(&mut db, wrong, None).is_err());
            if color == "black" {
                // An issued blind tactic protects the second move of the route.
                let board = chess::board_at(&Route { fen: String::new(), moves: prefix.clone() }, 1)?;
                let protected_route = Route { fen: chess::fen(&board), moves: vec!["e7e5".into()] };
                let tx = db.transaction()?;
                let puzzle = crate::catalog::apply_authored_tactic(&tx, &crate::catalog::prepare_tactic(crate::catalog::TacticInput {
                    name: "Protected fixture", route: &protected_route,
                    answers: &protected_route.moves, source: None,
                })?, None)?;
                crate::tactic_capture::bind_solution(&tx, &puzzle)?;
                crate::study_store::issue(&tx, Some((&puzzle.id, "tactic")))?;
                tx.commit()?;
                let display_name = "Renamed repertoire";
                db.execute("UPDATE repertoire_choices SET example_line=?1 WHERE repertoire_id=?2 AND color=?3",
                    (display_name, &book, color))?;
                let withheld = crate::study_disclosure::withheld_opening_positions(&db)?;
                assert!(!withheld.is_empty());
                let query = json!({"dataset":dataset,"book":{"id":book,"color":color},"moves":["e2e4"]});
                let page = |positions: &[String]| -> Result<Value> {
                    Ok(serde_json::to_value(crate::opening_browser::read(&db,
                        serde_json::from_value(query.clone())?, positions, &|| false)?)?)
                };
                assert_eq!(page(&[])?["books"][0]["repertoire"]["example_line"], display_name);
                let protected = page(&withheld)?;
                assert_eq!(protected["books"][0]["repertoire"]["example_line"], display_name);
                assert!(protected["books"][0].get("lines").is_none());
                assert!(protected["books"][0]["more_lines"].is_null());
                assert_eq!(protected["books"][0]["matched"], 1);
                assert_eq!(protected["books"][0]["next"], json!([]));
                assert_eq!(protected["replies_withheld"], true);
                // The metadata-only choice read works during a blind attempt even
                // when every table except the declared repertoire capability is denied.
                let metadata = db::Database::read(&path)?;
                metadata.authorizer(Some(|ctx: rusqlite::hooks::AuthContext<'_>| {
                    use rusqlite::hooks::{AuthAction, Authorization};
                    match ctx.action {
                        AuthAction::Read { table_name: "repertoire_choices", .. }
                        | AuthAction::Select => Authorization::Allow,
                        _ => Authorization::Deny,
                    }
                }));
                let choices = crate::catalog::repertoire_page(&metadata,
                    crate::catalog::RepertoireSelection::LearnerColor {
                        after: String::new(), color: pgn_reader::shakmaty::Color::Black,
                    })?;
                assert_eq!(choices.len(), 1);
                assert_eq!(choices[0].id, book);
                assert_eq!(choices[0].example_line, display_name);
                drop(metadata);
                // User-entered legal moves remain available during the same blind attempt.
                let mut manual = save.clone();
                manual.request = "manual-during-study".into();
                manual.route_basis = None;
                if let Action::SaveLine { line } = &mut manual.action {
                    line.id = "manual-during-study".into();
                }
                assert_eq!(apply(&mut db, manual.clone(), None)?["moves"], json!(prefix));
                assert_eq!(crate::study_disclosure::withheld_opening_positions(&db)?, withheld);
                assert_eq!(apply(&mut db, manual, None)?["moves"], json!(prefix));
                let picker = serde_json::from_value(json!({
                    "dataset": dataset, "projection": "prefix",
                    "book": {"id": book, "color": color}, "moves": ["e2e4"],
                }))?;
                let current = serde_json::to_value(crate::opening_browser::read(
                    &db, picker, &withheld, &|| false,
                )?)?;
                let mut extension = save.clone();
                extension.route_basis = Some(current["spar_basis"].as_str().unwrap().into());
                extension.request = "current-protected-extension".into();
                if let Action::SaveLine { line } = &mut extension.action {
                    line.id = "protected-extension".into();
                }
                let mut endpoint = extension.clone();
                endpoint.request = "current-public-endpoint".into();
                if let Action::SaveLine { line } = &mut endpoint.action {
                    line.id = "public-endpoint".into();
                    line.moves.truncate(1);
                }
                assert_eq!(apply(&mut db, endpoint, None)?["moves"], json!(["e2e4"]));
                assert!(apply(&mut db, extension.clone(), None).is_err(), "withheld extension accepted");
                assert!(receipt(&db, &extension)?.is_none());
                assert!(line(&db, "protected-extension").is_err());
                let mut stale = save.clone();
                stale.request = "stale-protected".into();
                if let Action::SaveLine { line } = &mut stale.action { line.id = "protected".into(); }
                assert!(apply(&mut db, stale, None).is_err());
                assert_eq!(apply(&mut db, save, None)?, accepted);
                assert!(line(&db, "protected").is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn persisted_game_retries_and_ignores_unrelated_repertoire() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("spar.sqlite");
        let mut db = db::Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        db.execute("INSERT INTO repertoire_choices(repertoire_id,color,example_line) VALUES('book','black','Book')",[])?;
        let line = Line {
            id: "line".into(),
            name: "King pawn".into(),
            repertoire: "book".into(),
            color: "black".into(),
            moves: vec!["e2e4".into(), "e7e5".into(), "g1f3".into()],
            revision: 0,
            repertoire_basis: None,
        };
        let mut illegal = line.clone();
        illegal.moves[0] = "e2e5".into();
        assert!(
            apply(
                &mut db,
                command(&dataset, "bad", Action::SaveLine { line: illegal }),
                None
            )
            .is_err()
        );
        apply(
            &mut db,
            command(&dataset, "save", Action::SaveLine { line: line.clone() }),
            None,
        )?;
        let start = command(
            &dataset,
            "game",
            Action::Start {
                line: line.id.clone(),
                color: "black".into(),
                line_revision: 1,
            },
        );
        db.authorizer(Some(|ctx: rusqlite::hooks::AuthContext<'_>| {
            use rusqlite::hooks::{AuthAction, Authorization};
            match ctx.action {
                AuthAction::Read { table_name, .. }
                    if !matches!(
                        table_name,
                        "metadata" | "spar_lines" | "spar_games" | "spar_receipts"
                    ) =>
                {
                    Authorization::Deny
                }
                _ => Authorization::Allow,
            }
        }));
        let started = apply(&mut db, start.clone(), None)?;
        db.authorizer(
            None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>,
        );
        assert_eq!(started["route"]["moves"], json!(["e2e4"]));
        let illegal = command(
            &dataset,
            "illegal-move",
            Action::Move {
                game: "game".into(),
                revision: 1,
                movement: "c7c4".into(),
                timing: Value::Null,
            },
        );
        assert!(apply(&mut db, illegal, None).is_err());
        let stale = command(
            &dataset,
            "stale-move",
            Action::Move {
                game: "game".into(),
                revision: 0,
                movement: "c7c5".into(),
                timing: Value::Null,
            },
        );
        assert!(apply(&mut db, stale, None).is_err());
        assert_eq!(game(&db, "game")?.revision, 1);
        let mut edited = line.clone();
        edited.revision = 1;
        edited.name = "Changed".into();
        apply(
            &mut db,
            command(&dataset, "edit", Action::SaveLine { line: edited }),
            None,
        )?;
        let move_command = command(
            &dataset,
            "move",
            Action::Move {
                game: "game".into(),
                revision: 1,
                movement: "c7c5".into(),
                timing: json!({"ms":"bad"}),
            },
        );
        let accepted = apply(&mut db, move_command.clone(), None)?;
        assert!(accepted["departure"].is_null());
        assert_eq!(game(&db, "game")?.departure, Some(1));
        assert!(game(&db, "game")?.free);
        assert!(accepted.get("free").is_none());
        assert_eq!(accepted["timing"][1]["status"], "unknown");
        assert_eq!(accepted["line"]["name"], "King pawn");
        let invalid = command(
            &dataset,
            "invalid",
            Action::Move {
                game: "game".into(),
                revision: 2,
                movement: "e2e5".into(),
                timing: Value::Null,
            },
        );
        assert!(apply(&mut db, invalid, None).is_err());
        assert_eq!(game(&db, "game")?.revision, 2);
        drop(db);
        let mut db = db::Database::open(&path)?;
        assert_eq!(apply(&mut db, move_command, None)?, accepted);
        assert_eq!(apply(&mut db, start, None)?, started);
        let opponent = command(
            &dataset,
            "opponent",
            Action::Opponent {
                game: "game".into(),
                revision: 2,
            },
        );
        assert!(apply(&mut db, opponent.clone(), None).is_err());
        assert_eq!(game(&db, "game")?.revision, 2);
        let legal = chess::legal(&game(&db, "game")?.board()?);
        let distribution: BTreeMap<_, _> = legal
            .iter()
            .map(|m| (m.clone(), if m == "g1f3" { 1. } else { 0. }))
            .collect();
        let first = sample(&distribution, &legal, 0.5)?;
        db.execute(
            "UPDATE repertoire_choices SET example_line='Renamed book' WHERE repertoire_id='book'",
            [],
        )?;
        assert_eq!(sample(&distribution, &legal, 0.5)?, first);
        // The actual free-play apply must not read Openings, Study, Learning or Queue.
        db.authorizer(Some(|context: rusqlite::hooks::AuthContext<'_>| {
            use rusqlite::hooks::{AuthAction, Authorization};
            match context.action {
                AuthAction::Read { table_name, .. }
                    if !matches!(table_name, "spar_games" | "spar_receipts" | "metadata") =>
                {
                    Authorization::Deny
                }
                AuthAction::Insert { table_name }
                | AuthAction::Update { table_name, .. }
                | AuthAction::Delete { table_name }
                    if !matches!(table_name, "spar_games" | "spar_receipts") =>
                {
                    Authorization::Deny
                }
                _ => Authorization::Allow,
            }
        }));
        let response = apply(&mut db, opponent.clone(), Some(test_choice(&first)))?;
        assert_eq!(response["route"]["moves"], json!(["e2e4", "c7c5", "g1f3"]));
        assert_eq!(
            apply(&mut db, opponent, Some(test_choice("b1c3")))?,
            response
        );
        db.authorizer(
            None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>,
        );
        let finished = apply(
            &mut db,
            command(
                &dataset,
                "finish",
                Action::Finish {
                    game: "game".into(),
                    revision: 3,
                    resign: false,
                },
            ),
            None,
        )?;
        assert_eq!(finished["result"], "Ended early (unfinished)");
        let late = command(
            &dataset,
            "late-model",
            Action::Opponent {
                game: "game".into(),
                revision: 2,
            },
        );
        assert!(apply(&mut db, late, Some(test_choice("b1c3"))).is_err());
        assert_eq!(game(&db, "game")?.revision, 4);
        Ok(())
    }
    async fn mounted_study(origin: &str) -> Result<Value> {
        let mut child = tokio::process::Command::new("node");
        child
            .arg("ui/spar-study-qualification.mjs")
            .env("TEMPO_SPAR_TEST_ORIGIN", origin)
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(12), child.output()).await??;
        ensure!(
            output.status.success(),
            "Mounted Study failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    }
    fn study_effects(path: &std::path::Path) -> Result<Value> {
        let db = db::Database::read(path)?;
        let effects: String = db.query_row(
            "SELECT json_object('attempts',(SELECT json_group_array(json_array(card_id,submission,result)) FROM attempts),
            'learning',(SELECT json_group_array(json_array(card_id,stability,difficulty,due_at-last_at)) FROM learning),
            'issued',(SELECT count(*) FROM queue_issued),'prepared',(SELECT count(*) FROM prepared_queue))",
            [],|r|r.get(0))?;
        Ok(serde_json::from_str(&effects)?)
    }
    #[tokio::test]
    async fn routed_spar_game_and_study_are_independent() -> Result<()> {
        let _review_test = review::TEST_LOCK.lock().await;
        let _study = crate::db::interactive::study::CURRENT_STUDY_TEST
            .lock()
            .await;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("profile.sqlite");
        let mut db = db::Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        let opening = crate::catalog::save_opening(
            &db,
            &crate::catalog::OpeningInput {
                name: "Fool's mate".into(),
                color: "white".into(),
                route: Route {
                    fen: String::new(),
                    moves: ["f2f3", "e7e5", "g2g4", "d8h4"].map(String::from).to_vec(),
                },
                start_at: 0,
            },
            None,
        )?;
        let repertoire = crate::catalog::repertoires_for_color(&db, "white", "")?
            .pop()
            .unwrap();
        let fen = chess::fen(&chess::position("")?);
        db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers) VALUES('tactic','tactic','Tactic','white',?1,'tactic','[\"e2e4\"]')",[fen])?;
        db.execute("UPDATE new_opening_settings SET opening_limit=0", [])?;
        while !crate::queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_test_day(&mut db, chrono::Utc::now().timestamp())?;
        let _ = opening;
        let baseline_path = dir.path().join("baseline.sqlite");
        {
            let mut copy = Connection::open(&baseline_path)?;
            rusqlite::backup::Backup::new(&db, &mut copy)?.run_to_completion(
                128,
                Duration::from_millis(1),
                None,
            )?;
        }
        let baseline_writer = writer::Writer::start(db::Database::open(&baseline_path)?, None)?;
        let baseline_app = std::sync::Arc::new(crate::application::Runtime::new(
            baseline_path.clone(),
            baseline_writer,
            None,
        ));
        let baseline_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let baseline_addr = baseline_listener.local_addr()?;
        let baseline_server = tokio::spawn(std::future::IntoFuture::into_future(axum::serve(
            baseline_listener,
            crate::router(dir.path(), baseline_addr.port(), baseline_app),
        )));
        let baseline_command = mounted_study(&format!("http://{baseline_addr}")).await;
        baseline_server.abort();
        let baseline_command = baseline_command?;
        let baseline_effects = study_effects(&baseline_path)?;
        let writer = writer::Writer::start(db, None)?;
        let app = std::sync::Arc::new(crate::application::Runtime::new(
            path.clone(),
            writer.clone(),
            None,
        ));
        // Check the precise capabilities of the production route extracted from
        // this mounted runtime. A raw path, writer or prefix callback cannot fit.
        use axum::extract::FromRef;
        let crate::application::SparCommand { commands, review: offer } =
            crate::application::SparCommand::from_ref(&app);
        let _: (CommandStore, review::Offer) = (commands, offer);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(std::future::IntoFuture::into_future(axum::serve(
            listener,
            crate::router(dir.path(), addr.port(), app),
        )));
        let result: Result<()> = async {
            let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).build()?;
            let endpoint = format!("http://{addr}/api");
            let counts = || -> Result<(i64,i64,i64,i64)> {
                let db = db::Database::read(&path)?;
                Ok(db.query_row("SELECT (SELECT count(*) FROM attempts),(SELECT count(*) FROM learning),(SELECT count(*) FROM prepared_queue),(SELECT count(*) FROM queue_issued)",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?)
            };
            let baseline = counts()?;
            let mut body = json!({"dataset":dataset,"request":"line-save","kind":"save_line","line":{
                "id":"line","name":"Fool's mate","color":"white","repertoire":repertoire.id,"moves":["f2f3","e7e5","g2g4","d8h4"]}});
            let post = |body: Value| client.post(format!("{endpoint}/spar")).json(&body).send();
            let line: Value = post(body.clone()).await?.error_for_status()?.json().await?;
            assert_eq!(line["revision"],1);
            let white: Value=client.get(format!("{endpoint}/spar")).query(&[("dataset",dataset.as_str()),("color","white")]).send().await?.error_for_status()?.json().await?;
            let black: Value=client.get(format!("{endpoint}/spar")).query(&[("dataset",dataset.as_str()),("color","black")]).send().await?.error_for_status()?.json().await?;
            assert_eq!(white["lines"].as_array().unwrap().len(),1);
            assert!(black["lines"].as_array().unwrap().is_empty());
            let wrong: Value=post(json!({"dataset":dataset,"request":"wrong-side","kind":"start","line":"line","color":"black","line_revision":1})).await?.error_for_status()?.json().await?;
            assert_eq!(wrong["kind"],"rejected");
            body = json!({"dataset":dataset,"request":"game-start","kind":"start","line":"line","color":"white","line_revision":1});
            let start: Value = post(body).await?.error_for_status()?.json().await?;
            assert_eq!(start["route"]["moves"],json!([]));
            let move_body = |request:&str,kind:&str,revision:i64,movement:Option<&str>| json!({"dataset":dataset,"request":request,"kind":kind,"game":"game-start","revision":revision,"movement":movement});
            // Neither a live ply nor a finished-game offer can be admitted.
            let unavailable = (review::hold_slot().await, review::hold_finished_wait().await);
            for (index, movement) in ["f2f3","e7e5","g2g4","d8h4"].iter().enumerate() {
                let body = move_body(&format!("move-{index}"), if index%2==0 {"move"} else {"opponent"},index as i64,Some(movement));
                let accepted: Value = post(body.clone()).await?.error_for_status()?.json().await?;
                assert_eq!(accepted["revision"],index+1);
                assert_eq!(post(body).await?.error_for_status()?.json::<Value>().await?,accepted);
                let db = db::Database::read(&path)?;
                let saved: String = db.query_row(
                    "SELECT response FROM spar_receipts WHERE request=?1",
                    [format!("move-{index}")], |row| row.get(0),
                )?;
                assert_eq!(serde_json::from_str::<Value>(&saved)?, accepted);
                assert_eq!(game(&db, "game-start")?.revision, index as i64 + 1);
                if index==3 { assert_eq!(accepted["result"],"black wins by checkmate"); }
            }
            // A busy report reader refuses disposable work without changing the game.
            let evidence_request = || client.post(format!("{endpoint}/spar/evidence"))
                .json(&json!({"dataset":dataset,"game":"game-start","ply":0})).send();
            let reader = crate::optional_read::Reader::SparReport.slot().acquire().await?;
            let refused = evidence_request().await?;
            assert_eq!(refused.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(refused.json::<Value>().await?["code"], "view_unavailable");
            assert_eq!(game(&db::Database::read(&path)?, "game-start")?.revision, 4);
            drop((reader, unavailable));
            // Restoring optional admission cannot change the receipt either.
            let running_review = review::hold_slot().await;
            let replay = move_body("move-3", "opponent", 3, Some("d8h4"));
            let restored: Value = post(replay.clone()).await?.error_for_status()?.json().await?;
            let saved: String = db::Database::read(&path)?.query_row(
                "SELECT response FROM spar_receipts WHERE request='move-3'", [], |row| row.get(0),
            )?;
            assert_eq!(restored, serde_json::from_str::<Value>(&saved)?);
            assert!(review::finished_wait_available(), "receipt replay queued a duplicate finished review");
            drop(running_review);
            // Repeat with an idle report lane as well. The very next evidence
            // request must still have its ordinary admission available.
            assert_eq!(post(replay).await?.error_for_status()?.json::<Value>().await?, restored);
            let analysis_busy = review::hold_slot().await;
            let evidence: Value = evidence_request().await?.error_for_status()?.json().await?;
            assert_eq!(evidence["kind"],"complete");
            let report: Value = client.post(format!("{endpoint}/spar/report")).json(&json!({"dataset":dataset,"game":"game-start"})).send().await?.error_for_status()?.json().await?;
            assert_eq!(report["tactics"]["status"],"complete");
            let busy = crate::opening_maia::test_hold().await;
            let busy_review: Value = client.post(format!("{endpoint}/spar/review")).json(&json!({"dataset":dataset,"game":"game-start"})).send().await?.error_for_status()?.json().await?;
            assert_eq!(busy_review["status"],"busy");
            let other = post(json!({"dataset":dataset,"request":"free-game","kind":"start","line":"line","color":"white","line_revision":1})).await?.error_for_status()?.json::<Value>().await?;
            assert_eq!(other["revision"],0);
            let moved = post(json!({"dataset":dataset,"request":"deviate","kind":"move","game":"free-game","revision":0,"movement":"e2e4"})).await?.error_for_status()?.json::<Value>().await?;
            assert_eq!(game(&db::Database::read(&path)?, "free-game")?.free,true);
            assert!(moved.get("free").is_none(), "live receipt disclosed whether the learner matched");
            let retry = json!({"dataset":dataset,"request":"maia-wait","kind":"opponent","game":"free-game","revision":1});
            assert_eq!(post(retry).await?.error_for_status()?.json::<Value>().await?["kind"],"opponent_unavailable");
            let resumed: Value = client.get(format!("{endpoint}/spar")).query(&[("dataset",dataset.as_str()),("color","white"),("game","free-game")]).send().await?.error_for_status()?.json().await?;
            assert_eq!(resumed["revision"],1);
            let ended = post(json!({"dataset":dataset,"request":"finish-free","kind":"finish","game":"free-game","revision":1,"resign":false})).await?.error_for_status()?.json::<Value>().await?;
            assert_eq!(ended["result"],"Ended early (unfinished)");
            let review: Value = client.post(format!("{endpoint}/spar/report")).json(&json!({"dataset":dataset,"game":"free-game"})).send().await?.error_for_status()?.json().await?;
            assert_eq!(review["learner"]["status"],"departure","{review}");
            assert_eq!(review["opponent"]["status"],"unknown");
            post(json!({"dataset":dataset,"request":"race-game","kind":"start","line":"line","color":"white","line_revision":1})).await?.error_for_status()?;
            let one=post(json!({"dataset":dataset,"request":"race-one","kind":"move","game":"race-game","revision":0,"movement":"e2e4"}));
            let two=post(json!({"dataset":dataset,"request":"race-two","kind":"move","game":"race-game","revision":0,"movement":"d2d4"}));
            let (one,two)=tokio::join!(one,two);
            let one=one?.error_for_status()?.json::<Value>().await?;
            let two=two?.error_for_status()?.json::<Value>().await?;
            assert_eq!([&one,&two].iter().filter(|v|v["revision"]==1).count(),1);
            assert_eq!([&one,&two].iter().filter(|v|v["kind"]=="rejected").count(),1);
            assert_eq!(counts()?,baseline,"Spar changed Study state");
            let spar_slot = crate::optional_read::Reader::Spar.slot().acquire().await?;
            let report_slot = crate::optional_read::Reader::SparReport.slot().acquire().await?;
            writer.foreground(|db| {
                db.flush_prepared_statement_cache();
                db.authorizer(Some(|ctx:rusqlite::hooks::AuthContext<'_>|{
                    use rusqlite::hooks::{AuthAction,Authorization};
                    match ctx.action {
                        AuthAction::Read{table_name,..}|AuthAction::Insert{table_name}|AuthAction::Update{table_name,..}|AuthAction::Delete{table_name}
                            if table_name.starts_with("spar_") => Authorization::Deny,
                        _ => Authorization::Allow,
                    }
                }));
                Ok(())
            }).await?;
            let observed = mounted_study(&format!("http://{addr}")).await?;
            assert_eq!(observed,baseline_command);
            assert_eq!(study_effects(&path)?,baseline_effects);
            drop((spar_slot,report_slot,busy,analysis_busy));
            Ok(())
        }.await;
        server.abort();
        result
    }
    fn finished_report_game(db: &mut Connection, dataset: &str) -> Result<()> {
        let authored = crate::catalog::OpeningInput {
            name: "King pawn".into(),
            color: "white".into(),
            route: Route {
                fen: String::new(),
                moves: vec!["e2e4".into()],
            },
            start_at: 0,
        };
        crate::catalog::save_opening(db, &authored, None)?;
        let rep = crate::catalog::repertoires_for_color(db, "white", "")?
            .pop()
            .unwrap();
        let line = Line {
            id: "line".into(),
            color: "white".into(),
            name: "King pawn".into(),
            repertoire: rep.id.clone(),
            moves: vec!["e2e4".into()],
            revision: 0,
            repertoire_basis: None,
        };
        apply(
            db,
            command(dataset, "line-save", Action::SaveLine { line }),
            None,
        )?;
        apply(
            db,
            command(
                dataset,
                "game",
                Action::Start {
                    line: "line".into(),
                    color: "white".into(),
                    line_revision: 1,
                },
            ),
            None,
        )?;
        apply(
            db,
            command(
                dataset,
                "move",
                Action::Move {
                    game: "game".into(),
                    revision: 0,
                    movement: "d2d4".into(),
                    timing: Value::Null,
                },
            ),
            None,
        )?;
        apply(
            db,
            command(
                dataset,
                "finish",
                Action::Finish {
                    game: "game".into(),
                    revision: 1,
                    resign: false,
                },
            ),
            None,
        )?;
        Ok(())
    }

    #[tokio::test]
    async fn blind_tactic_protects_spar_mates_and_engine_moments() -> Result<()> {
        let _lock = review::TEST_LOCK.lock().await;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mate-report.sqlite");
        let mut db = db::Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        finished_report_game(&mut db, &dataset)?;
        let mut saved = game(&db, "game")?;
        saved.route = chess::parse_gap_pgn("1. e4 e5 2. Qh5 Nc6 3. Bc4 Nf6 4. d3 *")?.main;
        saved.repertoire_basis = None;
        saved.line.moves = saved.route.moves[..6].to_vec();
        saved.line.moves.push("h5f7".into());
        saved.departure = Some(6);
        db.execute("UPDATE spar_lines SET payload=?1 WHERE id='line'", [serde_json::to_string(&saved.line)?])?;
        let legacy = command(&dataset, "prior-finish", Action::Finish {
            game: "cached".into(), revision: 1, resign: false,
        });
        saved.id = "cached".into();
        let mut response = json!(saved);
        response["request"] = json!("prior-finish");
        response["dataset"] = json!(dataset);
        db.execute("INSERT INTO spar_receipts VALUES ('prior-finish',?1,?2)",
            (serde_json::to_string(&legacy)?,response.to_string()))?;
        for id in ["cached","cold"] {
            saved.id = id.into();
            persist(&db, &saved)?;
        }
        let board = chess::board_at(&saved.route, 6)?;
        let solution = Route { fen: chess::fen(&board), moves: vec!["h5f7".into()] };
        let tx = db.transaction()?;
        let puzzle = crate::catalog::apply_authored_tactic(&tx, &crate::catalog::prepare_tactic(
            crate::catalog::TacticInput { name:"Blind mate", route:&solution,
                answers:&solution.moves, source:None })?, None)?;
        crate::tactic_capture::bind_solution(&tx, &puzzle)?;
        let position = chess::position_id(&board);
        let observation = json!({"ply":6,"position":position,"played":"d2d3","learner":true,
            "mate":{"status":"complete","missed":true,"distance":1,"routes":[["h5f7"]]},
            "evaluation":{"status":"ineligible"},"material":{"status":"mate_precedence"}});
        tx.execute("INSERT INTO spar_review_observations VALUES ('cached',6,?1,?2,'d2d3',?3,1)",
            ("spar-review-history-all-roots-v1", &position, observation.to_string()))?;
        let earlier = chess::position_id(&chess::board_at(&saved.route, 4)?);
        let proof = json!({"ply":4,"position":earlier,"played":"f1c4","learner":true,
            "mate":{"status":"complete","missed":true,"distance":2,"routes":[["f1c4","g8f6","h5f7"]]},
            "evaluation":{"status":"ineligible"},"material":{"status":"mate_precedence"}});
        tx.execute("INSERT INTO spar_review_observations VALUES ('cold',4,?1,?2,'f1c4',?3,1)",
            ("spar-review-history-all-roots-v1", &earlier, proof.to_string()))?;
        tx.commit()?;
        let writer = writer::Writer::start(db, None)?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let app = std::sync::Arc::new(crate::Runtime::new(path.clone(), writer.clone(), None));
        let server = tokio::spawn(axum::serve(listener, crate::router(dir.path(), port, app)).into_future());
        let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(4)).build()?;
        let base = format!("http://127.0.0.1:{port}/api/spar");
        let read = async |which: &str| -> Result<(u16, Value)> {
            let r = match which {
                "prior" => client.post(&base).json(&legacy),
                "catalog" => client.get(format!("{base}?dataset={dataset}&color=white")),
                "note" => client.get(format!("{base}?dataset={dataset}&color=white&game=cached&departure=true")),
                "proof" => client.get(format!("{base}/review?dataset={dataset}&game=cold")),
                "review" => client.get(format!("{base}/review?dataset={dataset}&game=cached")),
                "replay" => client.get(format!("{base}?dataset={dataset}&color=white&game=cached")),
                id => client.post(format!("{base}/report")).json(&json!({"dataset":dataset,"game":id})),
            }.send().await?;
            Ok((r.status().as_u16(), r.json().await?))
        };
        let prior = read("cached").await?;
        let moments = read("review").await?;
        assert_eq!(prior.1["learner"]["status"], "unknown");
        assert_eq!(prior.1["tactics"]["missed"][0]["solutions"][0], "h5f7");
        assert_eq!(moments.1["moments"][0]["mate"]["routes"][0][0], "h5f7");
        writer.foreground(move |db| crate::study_store::issue(db, Some((&puzzle.id,"tactic")))).await?;
        assert_eq!(crate::study_disclosure::withheld_opening_positions(&db::Database::read(&path)?)?, [position]);
        let hidden = [read("cached").await?,read("cold").await?,read("review").await?,read("proof").await?];
        let replay = read("replay").await?;
        assert_eq!(replay.1["route"]["moves"], json!(saved.route.moves));
        let old = read("prior").await?;
        for (_, payload) in [&replay, &old] {
            assert!(payload.get("model_moves").is_none(), "replay discloses scripted moves");
            assert!(payload.get("free").is_none() && payload["line"].get("move_count").is_none());
        }
        let deliveries = [replay,old,read("catalog").await?,read("note").await?];
        assert_eq!(deliveries.map(|(status, body)| (status,body.to_string().contains("h5f7"))),
            [(200,false),(200,false),(200,false),(409,false)]);
        assert_eq!(read("game").await?.0, 200);
        writer.foreground(|db| crate::study_store::issue(db, None)).await?;
        assert_eq!(read("note").await?.1["expected"], "h5f7");
        assert_eq!(read("catalog").await?.1["lines"][0]["moves"][6], "h5f7");
        assert_eq!(read("cached").await?, prior);
        assert_eq!(read("review").await?, moments);
        assert_eq!(read("proof").await?.1["moments"][0]["mate"]["routes"][0][2], "h5f7");
        assert_eq!(read("cold").await?.1["tactics"], prior.1["tactics"]);
        server.abort();
        writer.close();
        assert_eq!(hidden.map(|(status, body)| (status, body["code"].clone(), body.to_string().contains("h5f7"))),
            std::array::from_fn(|_| (409, json!("opening_answer_withheld"), false)));
        Ok(())
    }

    #[tokio::test]
    async fn blind_repertoire_hides_saved_and_fresh_spar_reports_until_settlement() -> Result<()> {
        let _lock = review::TEST_LOCK.lock().await;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("spar-disclosure.sqlite");
        let mut db = db::Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        finished_report_game(&mut db, &dataset)?;
        let mut saved = game(&db, "game")?;
        saved.id = "matching".into();
        saved.route.moves = vec!["e2e4".into()];
        persist(&db, &saved)?;
        saved.id = "coverage".into();
        saved.route = chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 4. d3 d6 5. Nc3 Nf6 6. h3 *")?.main;
        saved.line.moves = saved.route.moves[..10].to_vec();
        saved.line.moves.extend(["a2a3".into(),"a7a6".into()]);
        saved.departure = Some(10);
        persist(&db, &saved)?;
        saved.id = "empty".into();
        saved.route.moves.clear();
        persist(&db, &saved)?;
        let now = chrono::Utc::now().timestamp();
        db.execute(
            "INSERT INTO learning SELECT id,5,3,?1,?1 FROM cards WHERE answers=json_array('e2e4')",
            [now - 86400],
        )?;
        db.execute("UPDATE new_opening_settings SET opening_limit=0", [])?;
        while !crate::queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_required_test_day(&mut db, now)?;
        let writer = writer::Writer::start(db, None)?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let app = std::sync::Arc::new(crate::Runtime::new(path.clone(), writer.clone(), None));
        let server =
            tokio::spawn(axum::serve(listener, crate::router(dir.path(), port, app)).into_future());
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(4))
            .no_proxy()
            .build()?;
        let base = format!("http://127.0.0.1:{port}/api");
        let read = async |id: &str| -> Result<(u16, Value)> {
            let r = client
                .post(format!("{base}/spar/report"))
                .json(&json!({"dataset":dataset,"game":id}))
                .send()
                .await?;
            Ok((r.status().as_u16(), r.json().await?))
        };
        let coverage = async || -> Result<(u16,Value)> {
            let r = client.get(format!("{base}/spar/review?dataset={dataset}&game=coverage")).send().await?;
            Ok((r.status().as_u16(), r.json().await?))
        };
        let prior_coverage = coverage().await?;
        assert_eq!(prior_coverage.1["evaluation"]["eligible"], 1);
        assert_eq!(prior_coverage.1["moments"], json!([]));
        let prior = read("matching").await?;
        assert_eq!(prior.1["learner"]["status"], "no_departure");
        let v: Value = client
            .post(format!("{base}/study/next"))
            .json(&json!({"dataset":dataset,"after":null}))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(v["opening"]["role"], "scheduled");
        assert!(v["opening"]["guide"].is_null());
        let blocked = [read("matching").await?, read("game").await?];
        let protected_coverage = coverage().await?;
        let cold_rows = db::Database::read(&path)?.query_row(
            "SELECT count(*) FROM spar_reports WHERE game='game'",
            [],
            |r| r.get::<_, i64>(0),
        )?;
        assert_eq!(read("empty").await?.0, 200);
        let replay: Value = client
            .get(format!(
                "{base}/spar?dataset={dataset}&color=white&game=matching"
            ))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(replay["route"]["moves"], json!(["e2e4"]));
        let played: Value = client
            .post(format!("{base}/study/opening-line"))
            .json(&json!({
                "dataset":dataset, "run":v["opening"]["run"], "revision":v["opening"]["revision"],
                "action":{"kind":"play","movement":"e2e4"}
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(played["view"]["opening"]["feedback"]["rating"], "Good");
        assert_eq!(read("matching").await?, prior);
        assert_eq!(coverage().await?, prior_coverage);
        assert_eq!(protected_coverage.0, 409, "empty moments reveal matched moves via cutoff and eligible counts");
        assert!(protected_coverage.1.get("evaluation").is_none());
        assert_eq!(read("game").await?.1["learner"]["status"], "departure");
        server.abort();
        writer.close();
        assert_eq!(
            blocked.map(|(status, value)| (
                status,
                value["code"].clone(),
                value.get("learner").is_none()
            )),
            std::array::from_fn(|_| (409, json!("opening_answer_withheld"), true))
        );
        assert_eq!(cold_rows, 0);
        Ok(())
    }

    #[tokio::test]
    async fn spar_report_ignores_positions_after_comparison_ends() -> Result<()> {
        let _lock = review::TEST_LOCK.lock().await;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("spar-suffix.sqlite");
        let mut db = db::Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        finished_report_game(&mut db, &dataset)?;
        let mut game = game(&db, "game")?;
        game.route.moves.extend(["d7d5".into(), "c2c4".into()]);
        persist(&db, &game)?;
        let writer = writer::Writer::start(db, None)?;
        for _ in 0..2 {
            let result = prepare_report(
                path.clone(),
                writer.clone(), report_admission()?,
                ReportRequest { dataset: dataset.clone(), game: "game".into() },
                |_, positions| {
                    let route = Route { fen: String::new(), moves: vec!["d2d4".into(), "d7d5".into()] };
                    let suffix = chess::position_id(&chess::board_at(&route, 2)?);
                    ensure!(!positions.contains(&suffix), "Unassessed suffix was withheld");
                    ensure!(positions.contains(&chess::position_id(&chess::position("")?)));
                    Ok(())
                },
            ).await.map_err(|error| error.0)?;
            let result: Value = serde_json::from_slice(&result)?;
            assert_eq!(result["learner"]["status"], "departure");
            assert_eq!(result["learner"]["ply"], 0);
            assert_eq!(result["opponent"]["status"], "unknown");
        }
        Ok(())
    }

    #[tokio::test]
    async fn oversized_retained_report_leaves_replay_and_study_available() -> Result<()> {
        let _lock = review::TEST_LOCK.lock().await;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("spar-oversized.sqlite");
        let mut db = db::Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        finished_report_game(&mut db, &dataset)?;
        let input = ReportRequest { dataset: dataset.clone(), game: "game".into() };
        let Report::Fresh(mut saved, _) = report(&db, &input, &|| false, |_, _| Ok(()))? else {
            anyhow::bail!("expected fresh comparison");
        };
        saved["padding"] = json!("é".repeat(1024 * 1024));
        let payload = serde_json::to_string(&saved)?;
        assert!(payload.len() > 2 * 1024 * 1024);
        assert!(payload.chars().count() < 2 * 1024 * 1024);
        db.execute("INSERT INTO spar_reports VALUES('game',2,?1)", [&payload])?;
        let rejected = matches!(report(&db, &input, &|| false, |_, _| Ok(())), Err(e) if e.is::<crate::optional_read::Unavailable>());
        let now = chrono::Utc::now().timestamp();
        db.execute(
            "INSERT INTO learning SELECT id,5,3,?1,?1 FROM cards WHERE answers=json_array('e2e4')",
            [now - 86400],
        )?;
        db.execute("UPDATE new_opening_settings SET opening_limit=0", [])?;
        while !crate::queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_required_test_day(&mut db, now)?;
        let writer = writer::Writer::start(db, None)?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let app = std::sync::Arc::new(crate::Runtime::new(path.clone(), writer.clone(), None));
        let server = tokio::spawn(axum::serve(listener, crate::router(dir.path(), port, app)).into_future());
        let client = reqwest::Client::builder().timeout(Duration::from_secs(4)).no_proxy().build()?;
        let base = format!("http://127.0.0.1:{port}/api");
        let reply = client.post(format!("{base}/spar/report"))
            .json(&json!({"dataset":dataset,"game":"game"})).send().await?;
        let status = reply.status().as_u16();
        let bytes = reply.bytes().await?;
        let replay: Value = client.get(format!("{base}/spar?dataset={dataset}&color=white&game=game"))
            .send().await?.error_for_status()?.json().await?;
        assert_eq!(replay["route"]["moves"], json!(["d2d4"]));
        let next: Value = client.post(format!("{base}/study/next"))
            .json(&json!({"dataset":dataset,"after":null})).send().await?.error_for_status()?.json().await?;
        assert_eq!(next["opening"]["role"], "scheduled");
        let retained: String = db::Database::read(&path)?.query_row(
            "SELECT payload FROM spar_reports WHERE game='game'", [], |r| r.get(0))?;
        assert!(retained == payload);
        server.abort();
        writer.close();
        assert_eq!((rejected, status, bytes.len() < 1024), (true, 503, true));
        assert_eq!(serde_json::from_slice::<Value>(&bytes)?["code"], "view_unavailable");
        Ok(())
    }

    #[tokio::test]
    async fn oversized_spar_evidence_rejects_before_republication() -> Result<()> {
        let _lock = review::TEST_LOCK.lock().await;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("spar-evidence-size.sqlite");
        let mut db = db::Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        finished_report_game(&mut db, &dataset)?;
        let board = chess::position("")?;
        let item = crate::spar_analysis::check(&db, "game", 0, &board, "d2d4")?;
        crate::spar_analysis::publish(&db, "game", &item)?;
        db.execute(
            "UPDATE spar_ply_evidence SET payload=json_set(payload,'$.padding',?1)",
            ["é".repeat(1024 * 1024)],
        )?;
        let writer = writer::Writer::start(db, None)?;
        let result = prepare_evidence(path.clone(), writer, report_admission()?, EvidenceRequest {
            dataset, game: "game".into(), ply: 0,
        }).await;
        assert!(matches!(result, Err(e) if e.0.is::<crate::optional_read::Unavailable>()));
        assert_eq!(game(&db::Database::read(&path)?, "game")?.revision, 2);
        Ok(())
    }

    #[tokio::test]
    async fn spar_publication_authorizes_the_retained_winner() -> Result<()> {
        let _lock = review::TEST_LOCK.lock().await;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("spar-winner.sqlite");
        let mut db = db::Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        finished_report_game(&mut db, &dataset)?;
        let input = || ReportRequest { dataset: dataset.clone(), game: "game".into() };
        let Report::Fresh(winner, _) = report(&db, &input(), &|| false, |_, _| Ok(()))? else {
            anyhow::bail!("missing first proposal");
        };
        assert_eq!(winner["learner"]["status"], "departure");
        crate::catalog::save_opening(&db, &crate::catalog::OpeningInput {
            name: "Changed book".into(),
            color: "white".into(),
            route: Route { fen: String::new(), moves: vec!["d2d4".into()] },
            start_at: 0,
        }, None)?;
        let Report::Fresh(later, positions) = report(&db, &input(), &|| false, |_, _| Ok(()))? else {
            anyhow::bail!("missing second proposal");
        };
        assert_eq!(later["learner"]["status"], "unknown");
        assert!(positions.is_empty());

        // Hold the preceding writer turn until the newer, empty-coverage
        // proposal has taken its snapshot and joined the optional lane.
        let payload = serde_json::to_string(&winner)?;
        let writer = writer::Writer::start(db, None)?;
        let monitor = writer.clone();
        let first = writer.submit(false, move |db| {
            let until = Instant::now() + Duration::from_secs(2);
            while !monitor.queued_optional() {
                ensure!(Instant::now() < until, "second proposal was not queued");
                std::thread::sleep(Duration::from_millis(1));
            }
            db.execute("INSERT INTO spar_reports VALUES('game',2,?1)", [payload])?;
            Ok(())
        })?;
        let blocked = prepare_report(path.clone(), writer.clone(), report_admission()?, input(), |_, positions| {
            ensure!(!positions.contains(&chess::position_id(&chess::position("")?)), "protected root");
            Ok(())
        }).await;
        first.wait().await?;
        let restored = prepare_report(path, writer, report_admission()?, input(), |_, _| Ok(())).await.map_err(|e| e.0)?;
        assert_eq!(serde_json::from_slice::<Value>(&restored)?, winner);
        assert_eq!(blocked.unwrap_err().0.to_string(), "protected root");
        Ok(())
    }

    #[tokio::test]
    async fn optional_writer_late_spar_reports_preserve_game() -> Result<()> {
        let _lock = review::TEST_LOCK.lock().await;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("spar-late.sqlite");
        let mut db = db::Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        finished_report_game(&mut db, &dataset)?;
        let (sent, entered) = std::sync::mpsc::channel();
        db.update_hook(Some(move |_, _: &str, table: &str, _| {
            if matches!(table, "spar_reports" | "spar_ply_evidence") {
                let _ = sent.send(table.to_owned());
                std::thread::sleep(Duration::from_millis(75));
            }
        }));
        let writer = writer::Writer::start(db, None)?;
        let evidence = prepare_evidence(
            path.clone(),
            writer.clone(), report_admission()?,
            EvidenceRequest {
                dataset: dataset.clone(),
                game: "game".into(),
                ply: 0,
            },
        )
        .await;
        let report = prepare_report(
            path.clone(),
            writer, report_admission()?,
            ReportRequest {
                dataset,
                game: "game".into(),
            },
            |_, _| Ok(()),
        )
        .await;
        assert_eq!(entered.try_recv()?, "spar_ply_evidence");
        assert_eq!(entered.try_recv()?, "spar_reports");
        let read = db::Database::read(&path)?;
        assert_eq!(game(&read, "game")?.revision, 2);
        assert_eq!(
            read.query_row(
                "SELECT (SELECT count(*) FROM spar_ply_evidence), (SELECT count(*) FROM spar_reports)",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )?,
            (0, 0)
        );
        for result in [evidence.map(|_| ()), report.map(|_| ())] {
            assert!(result.unwrap_err().0.is::<writer::Unavailable>());
        }
        Ok(())
    }

    #[test]
    fn report_marks_changed_repertoire_basis_unknown() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("spar-basis.sqlite"))?;
        let dataset = db::dataset(&db)?;
        finished_report_game(&mut db, &dataset)?;
        let request = ReportRequest {
            dataset: dataset.clone(),
            game: "game".into(),
        };
        let inspect = || -> Result<Value> {
            let Report::Fresh(value, _) = report(&db, &request, &|| false, |_, _| Ok(()))? else {
                anyhow::bail!("unexpected saved report");
            };
            Ok(value)
        };
        assert_eq!(inspect()?["learner"]["status"], "departure");
        let changed = crate::catalog::OpeningInput {
            name: "Queen pawn".into(),
            color: "white".into(),
            route: Route {
                fen: String::new(),
                moves: vec!["d2d4".into()],
            },
            start_at: 0,
        };
        crate::catalog::save_opening(&db, &changed, None)?;
        assert_eq!(inspect()?["learner"]["status"], "unknown");
        Ok(())
    }
    #[test]
    fn weighted_choice_and_draw_rules() -> Result<()> {
        let legal = vec!["a".into(), "b".into()];
        let p = BTreeMap::from([("a".into(), 0.9), ("b".into(), 0.1)]);
        assert_eq!(
            sample(
                &BTreeMap::from([("a".into(), 0.1), ("b".into(), 0.9)]),
                &legal,
                0.8
            )?,
            "b"
        );
        assert_eq!(sample(&p, &legal, 0.8)?, "a");
        assert_eq!(sample(&p, &legal, 0.95)?, "b");
        assert!(sample(&BTreeMap::from([("a".into(), 1.)]), &legal, 0.5).is_err());
        let mut route = Route {
            fen: chess::fen(&chess::position("")?),
            moves: vec![],
        };
        for _ in 0..2 {
            route
                .moves
                .extend(["g1f3", "g8f6", "f3g1", "f6g8"].map(String::from));
        }
        assert_eq!(chess::spar_outcome(&route)?, (None, true));
        Ok(())
    }
    #[tokio::test]
    #[ignore = "Requires the installed verified native Maia model"]
    async fn native_maia_commits_and_replays_one_legal_opponent_move() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("native-spar.sqlite");
        let mut db = db::Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        db.execute("INSERT INTO repertoire_choices(repertoire_id,color,example_line) VALUES('book','white','Book')",[])?;
        let line = Line {
            id: "line".into(),
            name: "King pawn".into(),
            color: "white".into(),
            repertoire: "book".into(),
            moves: vec!["e2e4".into()],
            revision: 0,
            repertoire_basis: None,
        };
        apply(
            &mut db,
            command(&dataset, "save", Action::SaveLine { line }),
            None,
        )?;
        apply(
            &mut db,
            command(
                &dataset,
                "game",
                Action::Start {
                    line: "line".into(),
                    color: "white".into(),
                    line_revision: 1,
                },
            ),
            None,
        )?;
        apply(
            &mut db,
            command(
                &dataset,
                "move",
                Action::Move {
                    game: "game".into(),
                    revision: 0,
                    movement: "e2e4".into(),
                    timing: Value::Null,
                },
            ),
            None,
        )?;
        let writer = writer::Writer::start(db, None)?;
        let intent = command(
            &dataset,
            "opponent",
            Action::Opponent {
                game: "game".into(),
                revision: 1,
            },
        );
        let started = Instant::now();
        let accepted = CommandStore::new(path.clone(), writer.clone(), crate::db::interactive::opening_reads::authorize_spar_prefix).execute(intent.clone())
            .await
            .map_err(|e| e.0)?
            .0;
        println!(
            "Native Spar opponent command: {:.3} seconds, result={}",
            started.elapsed().as_secs_f64(),
            accepted["kind"]
        );
        assert_eq!(accepted["revision"], 2, "{accepted}");
        let current = game(&db::Database::read(&path)?, "game")?;
        assert_eq!(current.route.moves.len(), 2);
        assert_eq!(current.model_moves.len(), 1);
        assert_eq!(current.model_moves[0].ply, 1);
        assert_eq!(
            CommandStore::new(path, writer, crate::db::interactive::opening_reads::authorize_spar_prefix).execute(intent)
                .await
                .map_err(|e| e.0)?
                .0,
            accepted
        );
        Ok(())
    }
}
