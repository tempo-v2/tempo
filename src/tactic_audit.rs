//! Explicit batch inspection of authored publication. No writer capability.
use crate::{chess, db, full_line_store, opening_engine, puzzle_repair, tactic_import};
use anyhow::{Result, ensure};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::time::Duration;

const PAGE: usize = 16;
const FIELD_LIMIT: usize = 1024 * 1024;

struct Saved {
    id: String,
    color: String,
    route: Option<String>,
    answers: Option<String>,
    source: Option<String>,
    decision: Option<String>,
    retired: bool,
    publication: Option<full_line_store::CardPublication>,
    repaired: bool,
}

pub struct Page {
    dataset: String,
    schema: i32,
    rows: Vec<Saved>,
    next: Option<String>,
}

pub fn load(db: &mut Connection, after: &str) -> Result<Page> {
    ensure!(
        after.is_empty() || (after.len() == 64 && after.bytes().all(|b| b.is_ascii_hexdigit())),
        "Invalid authored puzzle audit cursor."
    );
    let deadline = std::time::Instant::now() + Duration::from_millis(250);
    db.busy_timeout(Duration::from_millis(100))?;
    db.progress_handler(1000, Some(move || std::time::Instant::now() >= deadline));
    let tx = db.transaction()?;
    let dataset = db::dataset(&tx)?;
    let schema: i32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        schema == db::SCHEMA,
        "Authored puzzle audit requires the current schema."
    );
    let mut statement = tx.prepare(
        "SELECT t.id,c.color,CASE WHEN length(t.route)<=?2 THEN t.route END,
                CASE WHEN length(c.answers)<=?2 THEN c.answers END,t.source_url,
                (SELECT CASE WHEN length(p.decision)<=?2 THEN p.decision END
                 FROM tactic_import_provenance p WHERE p.card_id=t.id ORDER BY p.decision_id LIMIT 1),
                t.retired
         FROM tactics t JOIN cards c ON c.id=t.id
         WHERE t.game_id IS NULL AND t.id>?1 ORDER BY t.id LIMIT ?3",
    )?;
    let mut rows = statement
        .query_map(rusqlite::params![after, FIELD_LIMIT, PAGE + 1], |row| {
            Ok(Saved {
                id: row.get(0)?,
                color: row.get(1)?,
                route: row.get(2)?,
                answers: row.get(3)?,
                source: row.get(4)?,
                decision: row.get(5)?,
                retired: row.get(6)?,
                publication: None,
                repaired: false,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next = if rows.len() > PAGE {
        rows.pop();
        rows.last().map(|row| row.id.clone())
    } else {
        None
    };
    drop(statement);
    for row in &mut rows {
        row.publication = full_line_store::card_publication(&tx, &row.id)?;
        if let Some(published) = &row.publication {
            row.repaired = puzzle_repair::confirms_destination(&tx, &row.id, &published.route)?;
        }
    }
    Ok(Page {
        dataset,
        schema,
        rows,
        next,
    })
}

pub async fn evaluate(page: Page, endpoint: Option<&opening_engine::Endpoint>) -> Value {
    let mut counts = json!({
        "verified_solver_first":0, "confirmed_malformed":0, "suspicious_unresolved":0,
        "unavailable_inconclusive":0
    });
    let mut puzzles = Vec::with_capacity(page.rows.len());
    for saved in page.rows {
        let provenance = saved
            .decision
            .as_deref()
            .and_then(|text| serde_json::from_str::<Value>(text).ok());
        let decoded = saved
            .route
            .as_deref()
            .zip(saved.answers.as_deref())
            .and_then(|(route, answers)| {
                Some((
                    serde_json::from_str::<chess::Route>(route).ok()?,
                    serde_json::from_str::<Vec<String>>(answers).ok()?,
                ))
            });
        let (status, detail) = match decoded {
            Some((route, answers)) => {
                let confirmed = saved.publication.as_ref().is_some_and(|published| {
                    published.puzzle == format!("capture:{}", saved.id)
                        && published.version == "1"
                        && published.route == route
                }) && puzzle_repair::confirms(&saved.id, &route);
                let saved_evidence = provenance.as_ref().filter(|decision| {
                    decision["normalized_id"] == saved.id
                        && decision["solver_start_verified"] == true
                        && decision["start"]["fen"] == route.fen
                        && decision["start"]["solver"] == saved.color
                        && route
                            .moves
                            .first()
                            .is_some_and(|first| decision["start"]["move_uci"] == *first)
                });
                let detail = if saved.repaired
                    && saved
                        .publication
                        .as_ref()
                        .is_some_and(|publication| publication.route == route)
                {
                    json!({"verdict":"verified", "policy":"exact-incident-repair-v1",
                        "current":{"fen":route.fen,"solver":saved.color,"move_uci":route.moves.first()},
                        "whole_route_legal":true, "whole_solution_engine_checked":false, "evidence":[]})
                } else if let Some(evidence) = saved_evidence {
                    json!({"verdict":"verified", "current":evidence["start"],
                        "evidence":evidence["evidence"], "policy":evidence["policy"]})
                } else {
                    tactic_import::audit_route(&route, &answers, endpoint).await.unwrap_or_else(|error| {
                        json!({"verdict":"invalid_solution", "reason":error.to_string()})
                    })
                };
                let status = if confirmed {
                    "confirmed_malformed"
                } else if detail["current_solver_checkmated"] == true
                    || matches!(
                        detail["verdict"].as_str(),
                        Some("setup_mismatch" | "invalid_solution")
                    )
                {
                    "suspicious_unresolved"
                } else if detail["verdict"] == "verified" {
                    "verified_solver_first"
                } else {
                    "unavailable_inconclusive"
                };
                (status, detail)
            }
            None => (
                "unavailable_inconclusive",
                json!({"reason":"Saved route or answers exceed the audit limit or could not be decoded."}),
            ),
        };
        counts[status] = json!(counts[status].as_u64().unwrap_or_default() + 1);
        puzzles.push(json!({
            "card_id":saved.id, "solver":saved.color, "retired":saved.retired, "status":status,
            "published":saved.publication.map(|published| json!({"key":published.puzzle,"version":published.version})),
            "source_url":saved.source, "import_provenance_available":provenance.is_some(),
            "verification":detail
        }));
    }
    json!({"dataset":page.dataset,"schema":page.schema,"next":page.next,"counts":counts,"puzzles":puzzles})
}
