//! Explicit batch inspection of authored publication. No writer capability.
use crate::{
    catalog, chess, db, full_line_store, opening_engine, puzzle_repair, tactic_capture,
    tactic_import,
};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::time::Duration;

const PAGE: usize = 16;
const FIELD_LIMIT: usize = 1024 * 1024;

struct Saved {
    id: String,
    color: String,
    fen: Option<String>,
    route: Option<String>,
    answers: Option<String>,
    source: Option<String>,
    decision: Option<String>,
    retired: bool,
    publication: Option<full_line_store::CardPublication>,
    publication_invalid: bool,
    expects_capture_publication: bool,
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
                t.retired,CASE WHEN length(c.fen)<=256 THEN c.fen END
         FROM tactics t JOIN cards c ON c.id=t.id
         WHERE t.game_id IS NULL AND t.id>?1 ORDER BY t.id LIMIT ?3",
    )?;
    let mut rows = statement
        .query_map(rusqlite::params![after, FIELD_LIMIT, PAGE + 1], |row| {
            Ok(Saved {
                id: row.get(0)?,
                color: row.get(1)?,
                fen: row.get(7)?,
                route: row.get(2)?,
                answers: row.get(3)?,
                source: row.get(4)?,
                decision: row.get(5)?,
                retired: row.get(6)?,
                publication: None,
                publication_invalid: false,
                expects_capture_publication: false,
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
        match full_line_store::card_publication(&tx, &row.id) {
            Ok(publication) => row.publication = publication,
            Err(error)
                if error.is::<serde_json::Error>()
                    || matches!(
                        error.downcast_ref::<rusqlite::Error>(),
                        Some(rusqlite::Error::InvalidColumnType(..))
                    ) =>
            {
                row.publication_invalid = true;
            }
            Err(error) => return Err(error),
        }
        if let Some(route) = row
            .route
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok())
        {
            row.repaired = puzzle_repair::confirms_destination(&tx, &row.id, &route)?;
        }
        row.expects_capture_publication =
            row.repaired || tactic_capture::requires_publication(&tx, &row.id)?;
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
                let catalog_matches = chess::position(&route.fen).ok().is_some_and(|board| {
                    saved.fen.as_deref() == Some(chess::fen(&board).as_str())
                        && saved.color == chess::color_name(board.turn())
                }) && catalog::prepare_tactic(catalog::TacticInput {
                    name: "Audit",
                    route: &route,
                    answers: &answers,
                    source: None,
                })
                .is_ok_and(|plan| plan.id() == saved.id);
                let publication_matches = !saved.publication_invalid
                    && if saved.expects_capture_publication {
                        saved.publication.as_ref().is_some_and(|entry| {
                            entry.puzzle == format!("capture:{}", saved.id)
                                && entry.version == "1"
                                && entry.route == route
                        })
                    } else {
                        saved
                            .publication
                            .as_ref()
                            .is_none_or(|entry| entry.route == route)
                    };
                if !catalog_matches || !publication_matches {
                    counts["suspicious_unresolved"] =
                        json!(counts["suspicious_unresolved"].as_u64().unwrap_or_default() + 1);
                    puzzles.push(report_row(saved, provenance.is_some(), "suspicious_unresolved", json!({
                        "verdict":"invalid_solution", "current":route,
                        "reason": if !catalog_matches { "The catalog card does not match its legal authored identity." }
                            else { "The immutable published route is missing, unreadable or differs from the catalog binding." },
                    })));
                    continue;
                }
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
        puzzles.push(report_row(saved, provenance.is_some(), status, detail));
    }
    json!({"dataset":page.dataset,"schema":page.schema,"next":page.next,"counts":counts,"puzzles":puzzles})
}

fn report_row(saved: Saved, provenance: bool, status: &str, detail: Value) -> Value {
    json!({
        "card_id":saved.id, "solver":saved.color, "retired":saved.retired, "status":status,
        "published":saved.publication.map(|published| json!({"key":published.puzzle,"version":published.version})),
        "source_url":saved.source, "import_provenance_available":provenance,
        "verification":detail
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Database, tactic_capture};
    use rusqlite::params;

    #[tokio::test]
    async fn one_unreadable_or_inconsistent_publication_does_not_certify_or_block_its_page()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("audit.sqlite3");
        let mut db = Database::init(&path)?;
        let mut imported = Vec::new();
        for (number, pgn) in [(1, "1. e4 *"), (2, "1. d4 *")] {
            let command = tactic_capture::Command::<tactic_import::Input> {
                dataset: db::dataset(&db)?,
                request: format!("00000000-0000-4000-8000-{number:012}"),
                input: serde_json::from_value(json!({"pgn":pgn}))?,
            };
            let key = command.key("capture-pgn-v1")?;
            let prepared = tactic_import::fixture(command.input)?;
            let reply = key.apply(&mut db, &prepared)?;
            imported.push(reply["id"].as_str().unwrap().to_owned());
        }
        for replacement in [r#"["g1f3"]"#, "malformed"] {
            db.execute(
                "UPDATE lichess_versions SET moves=?1 WHERE puzzle=?2",
                params![replacement, format!("capture:{}", imported[0])],
            )?;
            let report = evaluate(load(&mut Database::read(&path)?, "")?, None).await;
            assert_eq!(report["counts"]["verified_solver_first"], 1);
            assert_eq!(report["counts"]["suspicious_unresolved"], 1);
            let rows = report["puzzles"].as_array().unwrap();
            assert_eq!(rows.len(), 2);
            let damaged = rows
                .iter()
                .find(|row| row["card_id"] == imported[0])
                .unwrap();
            assert_eq!(damaged["status"], "suspicious_unresolved");
        }
        db.execute("DELETE FROM lichess_cards WHERE card=?1", [&imported[0]])?;
        let report = evaluate(load(&mut Database::read(&path)?, "")?, None).await;
        assert_eq!(report["counts"]["verified_solver_first"], 1);
        assert_eq!(report["counts"]["suspicious_unresolved"], 1);
        Ok(())
    }
}
