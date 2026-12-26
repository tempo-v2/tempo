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

// A protected address is withheld. Unrelated protected siblings are removed
// before LIMIT, hydration, eligibility checks and ranking. Page boundaries
// therefore depend only on public lines and their bounded payload sizes.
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
            && after.as_ref().is_none_or(|cursor| cursor.len() <= 1024)
            && exclude.iter().all(|id| !id.is_empty() && id.len() <= 128),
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
    let disclosure = crate::opening_disclosure::basis(withheld);
    let basis = chess::id(&[
        "position-study-page-v1",
        dataset,
        repertoire,
        color,
        &revision.to_string(),
        &serde_json::to_string(moves)?,
        &disclosure,
    ]);
    let start = if let Some(cursor) = after {
        let Ok((saved_basis, line)) = serde_json::from_str::<(String, String)>(cursor) else {
            return Ok(Err(Reply::Changed));
        };
        if saved_basis != basis || line.is_empty() || line.len() > 128 {
            return Ok(Err(Reply::Changed));
        }
        line
    } else {
        String::new()
    };
    let rows = opening_edges::visible_support_after(
        db,
        repertoire,
        color,
        &position,
        &start,
        PAGE + 1,
        withheld,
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
        // An index/payload disagreement must never leak an answer or cursor.
        ensure!(
            !chess::route_crosses_positions(&route, withheld, &check)?,
            Unavailable
        );
        cursor = Some(serde_json::to_string(&(&basis, &line))?);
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
    fn exact_review_plays_terminal_opponent_moves_for_both_colors() -> Result<()> {
        use crate::drill::{Action, Read, Scope, Session, Start};
        let temp = tempfile::tempdir()?;
        let db = Database::init(&temp.path().join("leaf.sqlite3"))?;
        let read = Read {
            draw: || 0.,
            db: &db,
        };
        for (color, tokens, learner, terminal) in [
            ("white", vec!["e2e4", "e7e5"], "e2e4", "e7e5"),
            ("black", vec!["e2e4", "e7e5", "g1f3"], "e7e5", "g1f3"),
        ] {
            let route = chess::Route {
                fen: String::new(),
                moves: tokens.into_iter().map(String::from).collect(),
            };
            let book = catalog::save_opening(
                &db,
                &catalog::OpeningInput {
                    name: "Leaf".into(),
                    color: color.into(),
                    start_at: 0,
                    route: route.clone(),
                },
                None,
            )?;
            db.execute(
                "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE repertoire_id=?1",
                [&book],
            )?;
            let request = Request {
                dataset: crate::db::dataset(&db)?,
                repertoire: book.clone(),
                color: color.into(),
                revision: catalog::game_review_revision(&db, &book, color)?,
                moves: route.moves.clone(),
                mode: Mode::Review,
                after: None,
                exclude: vec![],
            };
            let Ok(page) = capture(&db, &request, &[], &|| false)? else {
                anyhow::bail!("Expected leaf page")
            };
            let Reply::Page {
                best: Some(choice),
                after: None,
            } = rank(page, color, |_, _| None, &|| false)?
            else {
                anyhow::bail!("No eligible learned {color} route at the terminal opponent move");
            };
            assert_eq!(choice.line, book);
            for exact in [true, false] {
                let source = Start {
                    session_id: "test".into(),
                    color: color.into(),
                    scope: Scope::new(vec![book.clone()])?,
                    dataset: Some(request.dataset.clone()),
                    line: exact.then(|| choice.line.clone()),
                };
                let mut session = Session::new(&read, source, "test".into())?;
                assert_eq!(session.view.status, "playing");
                let action = Action::Move(learner.into());
                session.execute(&read, 0, action.clone())?;
                assert_eq!(session.view.status, "complete");
                assert!(session.view.legal_moves.is_empty());
                assert!(session.exact_reply.is_none());
                let expected = if exact {
                    vec![learner, terminal]
                } else {
                    vec![learner]
                };
                assert_eq!(session.view.playback.as_ref().unwrap().moves, expected);
                let end = route.moves.len() - usize::from(!exact);
                assert_eq!(session.view.fen, chess::fen(&chess::board_at(&route, end)?));
                session.execute(&read, 0, action)?;
                assert_eq!(session.view.revision, 1);
                assert_eq!(session.view.playback.as_ref().unwrap().moves, expected);
            }
        }
        Ok(())
    }

    #[test]
    fn protected_candidates_do_not_gate_other_position_choices() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = Database::init(&temp.path().join("filtered.sqlite3"))?;
        let prefix = chess::Route {
            fen: String::new(),
            moves: vec!["e2e4".into()],
        };
        let board = chess::board_at(&prefix, 1)?;
        let mut lines = vec![];
        for reply in chess::legal(&board) {
            let mut route = prefix.clone();
            route.moves.push(reply);
            let position = chess::position_id(&chess::board_at(&route, 2)?);
            route.moves.push("g1f3".into());
            let line = catalog::save_opening(
                &db,
                &catalog::OpeningInput {
                    name: "White".into(),
                    color: "white".into(),
                    start_at: 0,
                    route,
                },
                Some("white"),
            )?;
            lines.push((line, position));
        }
        lines.sort();
        assert_eq!(lines.len(), 20);
        let mut input = Request {
            dataset: crate::db::dataset(&db)?,
            repertoire: "white".into(),
            color: "white".into(),
            revision: catalog::game_review_revision(&db, "white", "white")?,
            moves: prefix.moves.clone(),
            mode: Mode::Learn,
            after: None,
            exclude: vec![],
        };
        let hidden = [0, PAGE - 1, PAGE, 19];
        let mut withheld: Vec<_> = hidden.iter().map(|&i| lines[i].1.clone()).collect();
        for mode in [Mode::Learn, Mode::Review] {
            if matches!(mode, Mode::Review) {
                db.execute(
                    "INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE kind='opening'",
                    [],
                )?;
            }
            input.mode = mode;
            input.after = None;
            // Exactly 16 public lines yield no continuation key even though
            // protected siblings sort before, across and after the boundary.
            let Ok(page) = capture(&db, &input, &withheld, &|| false)? else {
                anyhow::bail!("public alternatives withheld")
            };
            assert_eq!(page.candidates.len(), PAGE);
            assert!(page.after.is_none());
            for &i in &hidden {
                assert!(!page.candidates.iter().any(|c| c.line == lines[i].0));
            }
            // Restore one route. Only public support may affect page shape.
            let protected = &withheld[..3];
            let Ok(first) = capture(&db, &input, protected, &|| false)? else {
                anyhow::bail!("missing page")
            };
            let Reply::Page {
                best: Some(_),
                after: Some(cursor),
            } = rank(first, "white", |_, _| None, &|| false)?
            else {
                anyhow::bail!("missing cursor")
            };
            assert!(hidden[..3].iter().all(|&i| !cursor.contains(&lines[i].0)));
            input.after = Some(cursor);
            assert!(matches!(
                capture(&db, &input, &withheld, &|| false)?,
                Err(Reply::Changed)
            ));
            let Ok(last) = capture(&db, &input, protected, &|| false)? else {
                anyhow::bail!("missing final page")
            };
            assert_eq!(last.candidates.len(), 1);
            assert_eq!(last.candidates[0].line, lines[19].0);
            assert!(last.after.is_none());
        }
        input.after = None;
        withheld.push(chess::position_id(&board));
        assert!(matches!(
            capture(&db, &input, &withheld, &|| false)?,
            Err(Reply::Withheld)
        ));
        Ok(())
    }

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
