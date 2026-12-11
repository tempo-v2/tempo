//! Keyset pages of authored Catalog content, immutable publication and retained
//! evidence. A page holds its read snapshot only while loading addressed facts.
mod repair_receipts;

use crate::{catalog, chess, db, full_line_store, opening_engine, tactic_capture, tactic_import};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};

const PAGE: usize = 16;
const ROUTE_LIMIT: usize = 16 * 1024;
const PROVENANCE_LIMIT: usize = 4;

struct Saved {
    id: String,
    color: Option<String>,
    fen: Option<String>,
    route: Option<String>,
    answers: Option<String>,
    position: Option<String>,
    source: Option<String>,
    catalog_binding: bool,
    active: bool,
    retired: bool,
    publication: Option<full_line_store::CardPublication>,
    publication_error: Option<String>,
    expects_capture_publication: bool,
    decisions: Vec<(String, Option<String>)>,
    repair: Option<(String, String)>,
    repair_verified: bool,
    repair_error: Option<String>,
}

pub struct Page {
    dataset: String,
    schema: i32,
    rows: Vec<Saved>,
    next: Option<String>,
}

pub fn load(db: &mut Connection, after: &str) -> Result<Page> {
    ensure!(after.len() <= 1024, "Invalid authored puzzle audit cursor.");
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
        "SELECT t.id, CASE WHEN length(c.color)<=8 THEN c.color END,
                CASE WHEN length(CAST(c.fen AS BLOB))<=256 THEN c.fen END,
                CASE WHEN length(CAST(t.route AS BLOB))<=?2 THEN t.route END,
                CASE WHEN length(CAST(c.answers AS BLOB))<=?2 THEN c.answers END,
                CASE WHEN length(c.position_id)<=64 THEN c.position_id END,
                CASE WHEN length(CAST(t.source_url AS BLOB))<=4096 THEN t.source_url END,
                COALESCE(c.kind='tactic' AND c.retired=t.retired AND t.game_ply IS NULL
                         AND c.source_game_id IS NULL AND c.source_ply IS NULL,0),
                COALESCE(c.quarantined=0 AND c.retired=0 AND c.opening_retired=0,0),
                t.retired
         FROM tactics t LEFT JOIN cards c ON c.id=t.id
         WHERE t.game_id IS NULL AND t.id>?1 ORDER BY t.id LIMIT ?3",
    )?;
    let mut rows = statement
        .query_map(rusqlite::params![after, ROUTE_LIMIT, PAGE + 1], |row| {
            Ok(Saved {
                id: row.get(0)?,
                color: row.get(1)?,
                fen: row.get(2)?,
                route: row.get(3)?,
                answers: row.get(4)?,
                position: row.get(5)?,
                source: row.get(6)?,
                catalog_binding: row.get(7)?,
                active: row.get(8)?,
                retired: row.get(9)?,
                publication: None,
                publication_error: None,
                expects_capture_publication: false,
                decisions: vec![],
                repair: None,
                repair_verified: false,
                repair_error: None,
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
    let mut decisions = tx.prepare(
        "SELECT decision_id, CASE WHEN length(CAST(decision AS BLOB))<=?2 THEN decision END
         FROM tactic_import_provenance WHERE card_id=?1 ORDER BY decision_id LIMIT ?3",
    )?;
    for row in &mut rows {
        match full_line_store::card_publication(&tx, &row.id) {
            Ok(publication) => row.publication = publication,
            Err(error)
                if error.is::<serde_json::Error>()
                    || error.is::<full_line_store::InvalidCardPublication>() =>
            {
                row.publication_error = Some(error.to_string());
            }
            Err(error) => return Err(error),
        }
        row.repair = repair_receipts::mapping(&tx, &row.id)?;
        if let Some((old, corrected)) = &row.repair {
            match repair_receipts::verifies(&tx, old, corrected) {
                Ok(verified) => row.repair_verified = verified,
                Err(error)
                    if error.is::<serde_json::Error>()
                        || error.is::<repair_receipts::Invalid>() =>
                {
                    row.repair_error = Some(error.to_string());
                }
                Err(error) => return Err(error),
            }
        }
        row.expects_capture_publication =
            row.repair.is_some() || tactic_capture::requires_publication(&tx, &row.id)?;
        row.decisions = decisions
            .query_map(
                rusqlite::params![row.id, tactic_import::MAX_PGN, PROVENANCE_LIMIT + 1],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
    }
    Ok(Page {
        dataset,
        schema,
        rows,
        next,
    })
}

async fn evaluate_row(
    saved: &Saved,
    route: Option<&chess::Route>,
    answers: Option<&[String]>,
    endpoint: Option<&opening_engine::Endpoint>,
) -> (&'static str, Value) {
    let (Some(route), Some(answers)) = (route, answers) else {
        let reason = if saved.route.is_none() || saved.answers.is_none() {
            "The authored route or answers are missing or exceed the field byte limit."
        } else {
            "The authored route or answers could not be decoded."
        };
        return ("structural_invalid", json!({"reason":reason}));
    };
    let catalog_matches = saved.catalog_binding
        && chess::position(&route.fen).ok().is_some_and(|board| {
            saved.fen.as_deref() == Some(chess::fen(&board).as_str())
                && saved.color.as_deref() == Some(chess::color_name(board.turn()))
                && saved.position.as_deref() == Some(chess::position_id(&board).as_str())
        })
        && chess::validate_solver_route(route.clone()).is_ok_and(|canonical| canonical == *route)
        && catalog::prepare_tactic(catalog::TacticInput {
            name: "Audit",
            route,
            answers,
            source: None,
        })
        .is_ok_and(|plan| plan.id() == saved.id);
    let exact_capture = saved.publication.as_ref().is_some_and(|entry| {
        entry.puzzle == format!("capture:{}", saved.id)
            && entry.version == "1"
            && entry.route == *route
    });
    let publication_matches = saved.publication_error.is_none()
        && if saved.expects_capture_publication {
            exact_capture
        } else {
            saved
                .publication
                .as_ref()
                .is_none_or(|entry| entry.route == *route)
        };
    if !catalog_matches || !publication_matches {
        return (
            "structural_invalid",
            json!({
                "reason": if !catalog_matches { "The catalog card does not match its legal authored identity." }
                    else { "The immutable published route is missing, unreadable or differs from the catalog binding." },
            }),
        );
    }
    if let Some((original, _)) = &saved.repair
        && saved.repair_verified
        && exact_capture
    {
        return if *original == saved.id {
            (
                "retired_confirmed_original",
                json!({"policy":"exact-incident-repair-v1","whole_route_legal":true}),
            )
        } else {
            (
                "verified_retained_repair",
                json!({
                    "policy":"exact-incident-repair-v1",
                    "whole_route_legal":true,
                    "whole_solution_engine_checked":false,
                }),
            )
        };
    }
    if saved.repair.is_some() && !saved.repair_verified {
        return (
            "structural_invalid",
            json!({
                "reason":"The recorded repair disagrees with the current original or destination.",
                "whole_route_legal":true,
            }),
        );
    }
    for (id, decision) in saved.decisions.iter().take(PROVENANCE_LIMIT) {
        let Some(decision) = decision.as_deref().and_then(|decision| {
            tactic_import::matches_retained_decision(
                &saved.id,
                route,
                answers,
                saved.color.as_deref().unwrap_or_default(),
                id,
                decision,
            )
        }) else {
            continue;
        };
        return (
            "verified_retained_provenance",
            json!({
                "policy":decision["policy"],"decision_id":id,"evidence":decision["evidence"],
                "start":decision["start"],"whole_route_legal":true,"whole_solution_engine_checked":false,
            }),
        );
    }
    let detail = match tactic_import::audit_route(route, answers, endpoint).await {
        Ok(detail) => detail,
        Err(error) => return ("structural_invalid", json!({"reason":error.to_string()})),
    };
    let status = match detail["verdict"].as_str() {
        Some("verified") => "verified_fresh_engine",
        Some("setup_mismatch") => "strong_setup_mismatch",
        Some("invalid_solution") => "structural_invalid",
        _ if detail["current_solver_checkmated"] == true => "strong_setup_mismatch",
        _ if !detail["engine_outcome"].is_null() => "engine_inconclusive",
        _ => "ambiguous",
    };
    (status, detail)
}

pub async fn evaluate(page: Page, endpoint: Option<&opening_engine::Endpoint>) -> Value {
    let mut counts = BTreeMap::new();
    let mut puzzles = Vec::with_capacity(page.rows.len());
    for saved in page.rows {
        let route: Option<chess::Route> = saved
            .route
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok());
        let answers: Option<Vec<String>> = saved
            .answers
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok());
        let (status, detail) =
            evaluate_row(&saved, route.as_ref(), answers.as_deref(), endpoint).await;
        *counts.entry(status).or_insert(0) += 1;
        puzzles.push(json!({
            "card_id":saved.id, "solver":saved.color, "active":saved.active, "retired":saved.retired,
            "status":status, "route":route, "first_answer":route.as_ref().and_then(|r| r.moves.first()),
            "accepted_answers":answers, "published":saved.publication.map(|p| json!({"key":p.puzzle,"version":p.version})),
            "publication_error":saved.publication_error, "source_url":saved.source,
            "repair_error":saved.repair_error,
            "provenance":saved.decisions.iter().take(PROVENANCE_LIMIT).map(|(id, text)| {
                let summary = text.as_deref().and_then(|text| serde_json::from_str::<Value>(text).ok());
                json!({"decision_id":id,"policy":summary.as_ref().and_then(|s| s["policy"].as_str()),
                    "readable":summary.is_some()})
            }).collect::<Vec<_>>(),
            "provenance_limit_reached":saved.decisions.len() > PROVENANCE_LIMIT,
            "repair": saved.repair.map(|(old, corrected)| json!({
                "original":old, "corrected":corrected, "verified":saved.repair_verified,
            })),
            "verification":detail,
        }));
    }
    json!({"dataset":page.dataset,"schema":page.schema,"next":page.next,"counts":counts,"puzzles":puzzles})
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Database, tactic_capture};
    use rusqlite::params;

    fn capture_pair(db: &mut Connection) -> Result<Vec<String>> {
        let mut imported = Vec::new();
        for (number, pgn) in [(1, "1. e4 e5 *"), (2, "1. d4 d5 *")] {
            let command = tactic_capture::Command::<tactic_import::Input> {
                dataset: db::dataset(db)?,
                request: format!("00000000-0000-4000-8000-{number:012}"),
                input: serde_json::from_value(json!({"pgn":pgn}))?,
            };
            let key = command.key("capture-pgn-v1")?;
            let source = chess::parse_tactic_pgn(pgn)?.main;
            let route = chess::Route {
                fen: chess::fen(&chess::board_at(&source, 1)?),
                moves: source.moves[1..].to_vec(),
            };
            let prepared = tactic_import::prepare_lichess_provider(
                "Fixture",
                &route,
                &source,
                "https://lichess.org/training/Ab123".into(),
                &command.request,
            )?;
            let reply = key.apply(db, &prepared)?;
            imported.push(reply["id"].as_str().unwrap().to_owned());
        }
        Ok(imported)
    }

    #[tokio::test]
    async fn retained_repair_verifies_without_writing_and_rejects_a_mismatched_receipt()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("audit.sqlite3");
        let mut db = Database::init(&path)?;
        let source = chess::Route {
            fen: "7Q/pp2b1pp/1kp2q2/3p1B2/n7/5N2/PPP3PP/1K2R2R w - - 0 1".into(),
            moves: vec!["f3h4".into(), "f6b2".into()],
        };
        let solver = chess::board_at(&source, 1)?;
        let solution = chess::Route {
            fen: chess::fen(&solver),
            moves: source.moves[1..].to_vec(),
        };
        let mut publish = |route: &chess::Route| -> Result<String> {
            let tx = db.transaction()?;
            let plan = catalog::prepare_tactic(catalog::TacticInput {
                name: "Capture repair fixture",
                route,
                answers: &route.moves[..1],
                source: None,
            })?;
            let card = catalog::apply_authored_tactic(&tx, &plan, None)?;
            tactic_capture::bind_solution(&tx, &card)?;
            tx.commit()?;
            Ok(card.id)
        };
        let original = &publish(&source)?;
        let corrected = &publish(&solution)?;
        let publication = full_line_store::card_publication(&db, corrected)?;
        let receipt = json!({
            "entry": {
                "old_card": original,
                "corrected_card": corrected,
                "incident_attempt": 1903,
                "incident_play": 46,
                "old": {
                    "content": catalog::authored_tactic_revision(&db, original)?,
                    "publication": full_line_store::card_publication(&db, original)?,
                    "learning": null
                },
                "corrected": publication,
                "corrected_solver": chess::color_name(solver.turn()),
                "corrected_answers": solution.moves[..1],
                "destination": null,
                "active": null,
                "queue": {"pending": null, "issued": null}
            },
            "destination_after": {
                "content": catalog::authored_tactic_revision(&db, corrected)?,
                "publication": publication,
                "learning": null
            }
        });
        catalog::retire_authored_tactic(&db, original)?;
        let store = |receipt: &Value| {
            db.execute(
                "INSERT OR REPLACE INTO captured_tactic_repairs VALUES (?1,?2,?3)",
                params![original, corrected, receipt.to_string()],
            )
        };
        store(&receipt)?;
        let mut read = Database::read(&path)?;
        let report = evaluate(load(&mut read, "")?, None).await;
        assert_eq!(report["counts"]["retired_confirmed_original"], 1);
        assert_eq!(report["counts"]["verified_retained_repair"], 1);
        assert_eq!(read.total_changes(), 0);
        for (path, value) in [
            ("/entry/corrected_card", json!("different-card")),
            ("/entry/incident_play", json!("invalid")),
            ("/entry/incident_play", json!(47)),
            ("/entry/queue", json!(false)),
            ("/entry/corrected_solver", json!("white")),
            ("/entry/corrected_answers", json!(["f6f1"])),
            ("/destination_after/publication", Value::Null),
        ] {
            let mut damaged = receipt.clone();
            *damaged.pointer_mut(path).unwrap() = value;
            store(&damaged)?;
            let report = evaluate(load(&mut read, "")?, None).await;
            assert_eq!(report["counts"]["structural_invalid"], 2);
            assert_eq!(read.total_changes(), 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn one_unreadable_or_inconsistent_publication_does_not_certify_or_block_its_page()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("audit.sqlite3");
        let mut db = Database::init(&path)?;
        let imported = capture_pair(&mut db)?;
        for replacement in [r#"["g1f3"]"#, "malformed"] {
            db.execute(
                "UPDATE lichess_versions SET moves=?1 WHERE puzzle=?2",
                params![replacement, format!("capture:{}", imported[0])],
            )?;
            let report = evaluate(load(&mut Database::read(&path)?, "")?, None).await;
            assert_eq!(report["counts"]["verified_retained_provenance"], 1);
            assert_eq!(report["counts"]["structural_invalid"], 1);
            let rows = report["puzzles"].as_array().unwrap();
            assert_eq!(rows.len(), 2);
            let damaged = rows
                .iter()
                .find(|row| row["card_id"] == imported[0])
                .unwrap();
            assert_eq!(damaged["status"], "structural_invalid");
        }
        db.execute(
            "UPDATE lichess_versions SET moves=?1 WHERE puzzle=?2",
            params![
                format!("[\"{}\"]", "x".repeat(20_000)),
                format!("capture:{}", imported[0])
            ],
        )?;
        let report = evaluate(load(&mut Database::read(&path)?, "")?, None).await;
        assert_eq!(report["counts"]["verified_retained_provenance"], 1);
        assert_eq!(report["counts"]["structural_invalid"], 1);

        db.execute("DELETE FROM lichess_cards WHERE card=?1", [&imported[0]])?;
        let report = evaluate(load(&mut Database::read(&path)?, "")?, None).await;
        assert_eq!(report["counts"]["verified_retained_provenance"], 1);
        assert_eq!(report["counts"]["structural_invalid"], 1);
        Ok(())
    }
    #[tokio::test]
    async fn catalog_and_retained_evidence_cover_later_plies() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("audit.sqlite3");
        let mut db = Database::init(&path)?;
        let prepared =
            tactic_import::fixture(serde_json::from_value(json!({"pgn":"1. e4 e5 2. Nf3 *"}))?)?;
        let import = tactic_import::apply_authored(&mut db, &prepared)?;
        // Keep the first answer legal and corrupt a later ply.
        let route = serde_json::to_string(&chess::Route {
            fen: import.route.fen,
            moves: vec!["e2e4".into(), "e7e5".into(), "g1g8".into()],
        })?;
        db.execute(
            "UPDATE tactics SET route=?1 WHERE id=?2",
            params![route, import.id],
        )?;
        let report = evaluate(load(&mut Database::read(&path)?, "")?, None).await;
        assert_eq!(report["puzzles"][0]["first_answer"], "e2e4");
        assert_eq!(report["puzzles"][0]["status"], "structural_invalid");

        // The authored population is keyed by tactics, including unbound rows.
        db.execute("PRAGMA foreign_keys=OFF", [])?;
        db.execute("DELETE FROM cards WHERE id=?1", [&import.id])?;
        let report = evaluate(load(&mut Database::read(&path)?, "")?, None).await;
        assert_eq!(report["puzzles"][0]["card_id"], import.id);
        assert_eq!(report["puzzles"][0]["status"], "structural_invalid");
        Ok(())
    }
}
