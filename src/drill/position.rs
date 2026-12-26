//! Resolve one browser position to an existing exact Recall or Learn target.
//! The read owns neither a session nor any durable effects. A result is a
//! suggestion: exact Recall and daily Focus recheck publication at start.
use super::{Command, Service};
use crate::{
    ApiError, catalog, chess,
    daily_store::focus,
    drill_routes, maia_model, opening_edges,
    optional_read::{self, Unavailable},
};
use anyhow::{Result, ensure};
use axum::{extract::State, response::Response};
use pgn_reader::shakmaty::{Chess, Position};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, time::Duration};

const PAGE: usize = 16;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Review,
    Learn,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    dataset: String,
    repertoire: String,
    color: String,
    moves: Vec<String>,
    revision: i64,
    mode: Mode,
    after: Option<String>,
    #[serde(default)]
    exclude: Vec<String>,
}

#[derive(Serialize)]
struct Choice {
    line: String,
    exact: bool,
    score: String,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Reply {
    Changed,
    Withheld,
    Page {
        best: Option<Choice>,
        after: Option<String>,
    },
}

struct Candidate {
    line: String,
    exact: bool,
    path: Vec<String>,
    anchor: usize,
}

struct Page {
    candidates: Vec<Candidate>,
    after: Option<String>,
}

// Stop on a protected route before returning even an opaque pagination key.
// This also prevents testing a guessed opponent move via the mode or exclusions.
fn capture(
    db: &Connection,
    request: &Request,
    withheld: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<Result<Page, Reply>> {
    let Request {
        dataset,
        repertoire,
        color,
        moves,
        revision,
        after,
        exclude,
        ..
    } = request;
    ensure!(
        !dataset.is_empty()
            && dataset.len() <= 64
            && !repertoire.is_empty()
            && repertoire.len() <= 128
            && matches!(color.as_str(), "white" | "black")
            && moves.len() <= chess::MAX_PLIES
            && exclude.len() <= 128
            && after
                .iter()
                .chain(exclude)
                .all(|id| !id.is_empty() && id.len() <= 128),
        "Invalid position study request"
    );
    if crate::db::dataset(db)? != *dataset
        || catalog::game_review_revision(db, repertoire, color)? != *revision
    {
        return Ok(Err(Reply::Changed));
    }
    let check = || {
        ensure!(!stopped(), Unavailable);
        Ok(())
    };
    let prefix = chess::Route {
        fen: String::new(),
        moves: moves.clone(),
    };
    if chess::route_crosses_positions(&prefix, withheld, &check)? {
        return Ok(Err(Reply::Withheld));
    }
    let board = chess::board_at(&prefix, moves.len())?;
    let position = chess::position_id(&board);
    if withheld.contains(&position) {
        return Ok(Err(Reply::Withheld));
    }
    let rows = opening_edges::support_after(
        db,
        repertoire,
        color,
        &position,
        after.as_deref().unwrap_or(""),
        PAGE + 1,
    )?;
    let mut candidates = Vec::new();
    let mut cursor = None;
    let mut remaining = chess::MAX_PLIES;
    for (index, (line, ply)) in rows.into_iter().enumerate() {
        check()?;
        if index == PAGE {
            return Ok(Ok(Page {
                candidates,
                after: cursor,
            }));
        }
        let (fen, path) =
            drill_routes::exact_path(db, repertoire, color, &line)?.ok_or(Unavailable)?;
        if path.len() > remaining {
            return Ok(Ok(Page {
                candidates,
                after: cursor,
            }));
        }
        remaining -= path.len();
        let route = chess::Route { fen, moves: path };
        if chess::route_crosses_positions(&route, withheld, &check)? {
            return Ok(Err(Reply::Withheld));
        }
        cursor = Some(line.clone());
        if exclude.contains(&line) {
            continue;
        }
        let path = route.moves;
        let exact = path.starts_with(moves);
        let anchor = if exact { moves.len() } else { ply };
        ensure!(anchor <= path.len(), Unavailable);
        let eligible = match request.mode {
            Mode::Review => {
                drill_routes::review_reaches(db, repertoire, color, &path, anchor, stopped)?
            }
            Mode::Learn => focus::line_has_unseen(db, repertoire, color, &line)?,
        };
        if eligible {
            candidates.push(Candidate {
                line,
                exact,
                path,
                anchor,
            });
        }
    }
    Ok(Ok(Page {
        candidates,
        after: None,
    }))
}

// Compare opponent moves after the anchor in sequence. Fixed-width ASCII
// keeps comparison identical across Rust and JS, at most 2560 bytes.
// Each probability is rounded to one basis point. Missing predictions are
// neutral ties; the indexed line order resolves equal scores deterministically.
fn rank(
    page: Page,
    color: &str,
    mut predict: impl FnMut(
        &mut maia_model::History,
        &Chess,
    ) -> Option<std::collections::BTreeMap<String, f64>>,
    stopped: &dyn Fn() -> bool,
) -> Result<Reply> {
    let mut best: Option<Choice> = None;
    let mut cache = HashMap::new();
    for Candidate {
        line,
        exact,
        path,
        anchor,
    } in page.candidates
    {
        let mut board = Chess::default();
        let mut history = maia_model::History::default();
        let mut prefix = chess::opening_prefix_root(&board);
        let mut score = String::new();
        for (i, token) in path.iter().enumerate() {
            ensure!(!stopped(), Unavailable);
            history.push(&board);
            if i >= anchor && chess::color_name(board.turn()) != color {
                let distribution = cache
                    .entry(prefix.clone())
                    .or_insert_with(|| predict(&mut history, &board));
                let p = distribution
                    .as_ref()
                    .and_then(|m| m.get(token))
                    .copied()
                    .unwrap_or_default();
                let points = (p * 10000.).round() as u32;
                score.push_str(&format!("{points:05}"));
            }
            prefix = chess::extend_opening_prefix(&prefix, token);
            let movement = chess::parse_move(&board, token)?;
            board.play_unchecked(movement);
        }
        score.truncate(score.trim_end_matches('0').len());
        if best
            .as_ref()
            .is_none_or(|old| (exact, &score) > (old.exact, &old.score))
        {
            best = Some(Choice { line, exact, score });
        }
    }
    Ok(Reply::Page {
        best,
        after: page.after,
    })
}

// Position ranking never acquires an active Drill command permit. The
// optional route owns its ingress and worker until physical completion.
pub(super) struct Ranking(Command<Request>);

impl<S: Send + Sync> axum::extract::FromRequest<S> for Ranking {
    type Rejection = Response;
    async fn from_request(request: axum::extract::Request, state: &S) -> Result<Self, Response> {
        Command::receive(request, state, optional_read::Reader::DrillPosition)
            .await
            .map(Self)
    }
}

pub(super) async fn resolve(
    State(service): State<Service>,
    Ranking(Command {
        input,
        admission,
        deadline,
    }): Ranking,
) -> Result<Response, ApiError> {
    admission
        .project(
            service.database,
            optional_read::VM_BUDGET,
            move |db, stopped| {
                let page = {
                    let tx = db.transaction()?;
                    let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
                    match capture(&tx, &input, &withheld, stopped)? {
                        Ok(page) => page,
                        Err(reply) => return Ok(reply),
                    }
                };
                // No model execution or Games reads. Leave the main snapshot
                // before consulting Maia's published cache, and reserve delivery time.
                rank(
                    page,
                    &input.color,
                    |history, board| {
                        (deadline.saturating_duration_since(std::time::Instant::now())
                            > Duration::from_millis(35))
                        .then(|| history.distribution(board))
                        .flatten()
                    },
                    stopped,
                )
            },
            optional_read::encode,
        )
        .await
        .map(crate::json_view::json_view)
        .map_err(ApiError)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    #[test]
    fn published_position_selects_only_eligible_routes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("routes.sqlite3");
        let writer = Database::init(&path)?;
        let save = |moves: [&str; 7]| {
            catalog::save_opening(
                &writer,
                &catalog::OpeningInput {
                    name: "Repeated title".into(),
                    color: "white".into(),
                    start_at: 0,
                    route: chess::Route {
                        fen: String::new(),
                        moves: moves.map(String::from).to_vec(),
                    },
                },
                Some("routes"),
            )
        };
        let a = save(["e2e4", "d7d5", "b1c3", "g8f6", "f1c4", "c7c5", "d2d3"])?;
        let b = save(["e2e4", "g8f6", "b1c3", "d7d5", "f1c4", "e7e5", "d2d3"])?;
        let mut request = Request {
            dataset: crate::db::dataset(&writer)?,
            revision: catalog::game_review_revision(&writer, "routes", "white")?,
            repertoire: "routes".into(),
            color: "white".into(),
            mode: Mode::Learn,
            moves: vec!["e2e4".into()],
            after: None,
            exclude: vec![],
        };
        let db = Database::read(&path)?;
        // Prepare JSON's virtual table before sealing the disposable read connection.
        db.query_row("SELECT count(*) FROM json_each('[]')", [], |_| Ok(()))?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read {
                table_name:
                    "metadata"
                    | "opening_catalog_head"
                    | "opening_catalog_line"
                    | "opening_line_edge"
                    | "repertoire_choices"
                    | "opening_line_revision"
                    | "active_opening_routes"
                    | "active_opening_position"
                    | "opening_catalog_reply"
                    | "opening_introduction_order"
                    | "learning"
                    | "json_each",
                ..
            }
            | AuthAction::Read {
                table_name: "openings",
                column_name: "id" | "route" | "canonical_route" | "start_at",
            }
            | AuthAction::Read {
                table_name: "cards",
                column_name: "id" | "answers" | "answer_version",
            }
            | AuthAction::Select
            | AuthAction::Function { .. } => Authorization::Allow,
            _ => Authorization::Deny,
        }));
        let select = |input: &Request, strong: &str| -> Result<Option<String>> {
            let Ok(page) = capture(&db, input, &[], &|| false)? else {
                anyhow::bail!("Expected page")
            };
            let reply = rank(
                page,
                "white",
                |_, _| {
                    if strong.is_empty() {
                        None
                    } else {
                        Some([(strong.to_owned(), 0.8)].into())
                    }
                },
                &|| false,
            )?;
            let Reply::Page { best, after: None } = reply else {
                anyhow::bail!("Unexpected page")
            };
            Ok(best.map(|choice| choice.line))
        };
        assert_eq!(select(&request, "d7d5")?, Some(a.clone()));
        assert_eq!(select(&request, "g8f6")?, Some(b.clone()));
        assert_eq!(select(&request, "")?, Some(a.clone().min(b.clone())));
        request.mode = Mode::Review;
        assert_eq!(select(&request, "")?, None);
        writer.execute(
            "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
            [],
        )?;
        request.moves = ["e2e4", "d7d5", "b1c3", "g8f6", "f1c4"]
            .map(String::from)
            .to_vec();
        assert_eq!(select(&request, "e7e5")?, Some(a.clone()));
        request.exclude.push(a);
        assert_eq!(select(&request, "e7e5")?, Some(b));
        request.mode = Mode::Learn;
        assert_eq!(select(&request, "")?, None);
        assert!(matches!(
            capture(
                &db,
                &request,
                &[chess::position_id(&Chess::default())],
                &|| false
            )?,
            Err(Reply::Withheld)
        ));
        request.revision += 1;
        assert!(matches!(
            capture(&db, &request, &[], &|| false)?,
            Err(Reply::Changed)
        ));
        assert_eq!(db.total_changes(), 0);
        Ok(())
    }
}
