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
const PROVENANCE_LIMIT: usize = 4;

struct Saved {
    catalog: catalog::AuthoredTacticAuditRow,
    publication: Option<full_line_store::CardPublication>,
    publication_error: Option<String>,
    expects_capture_publication: bool,
    decisions: Vec<(Option<String>, Option<String>)>,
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
    let mut catalog_rows = catalog::authored_tactic_audit_page(&tx, after, PAGE + 1)?;
    let next = if catalog_rows.len() > PAGE {
        catalog_rows.pop();
        catalog_rows.last().map(|row| row.id.clone())
    } else {
        None
    };
    let mut decisions = tx.prepare(
        "SELECT CASE WHEN octet_length(decision_id)<=64 THEN decision_id END,
                CASE WHEN octet_length(decision)<=?2 THEN decision END
         FROM tactic_import_provenance WHERE card_id=?1 ORDER BY decision_id LIMIT ?3",
    )?;
    let mut rows = Vec::with_capacity(catalog_rows.len());
    for catalog in catalog_rows {
        let mut row = Saved {
            catalog,
            publication: None,
            publication_error: None,
            expects_capture_publication: false,
            decisions: vec![],
            repair: None,
            repair_verified: false,
            repair_error: None,
        };
        match full_line_store::audit_card_publication(&tx, &row.catalog.id) {
            Ok(publication) => row.publication = publication,
            Err(error)
                if error.is::<serde_json::Error>()
                    || error.is::<full_line_store::InvalidCardPublication>() =>
            {
                row.publication_error = Some(error.to_string());
            }
            Err(error) => return Err(error),
        }
        match repair_receipts::mapping(&tx, &row.catalog.id) {
            Ok(mapping) => row.repair = mapping,
            Err(error) if error.is::<repair_receipts::Invalid>() => {
                row.repair_error = Some(error.to_string());
            }
            Err(error) => return Err(error),
        }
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
        row.expects_capture_publication = row.repair.is_some()
            || row.repair_error.is_some()
            || tactic_capture::requires_publication(&tx, &row.catalog.id)?;
        row.decisions = decisions
            .query_map(
                rusqlite::params![row.catalog.id, tactic_import::MAX_PGN, PROVENANCE_LIMIT + 1],
                |row| {
                    Ok((
                        row.get_ref(0)?.as_str().ok().map(str::to_owned),
                        row.get_ref(1)?.as_str().ok().map(str::to_owned),
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.push(row);
    }
    Ok(Page {
        dataset,
        schema,
        rows,
        next,
    })
}

fn matches_capture_publication(
    card: &str,
    route: &chess::Route,
    publication: &full_line_store::CardPublication,
) -> bool {
    publication.puzzle.strip_prefix("capture:") == Some(card)
        && publication.version == "1"
        && publication.route == *route
}

async fn evaluate_row(
    saved: &Saved,
    route: Option<&chess::Route>,
    answers: Option<&[String]>,
    endpoint: Option<&opening_engine::Endpoint>,
) -> (&'static str, Value) {
    let content = &saved.catalog.content;
    let (Some(route), Some(answers)) = (route, answers) else {
        let reason = if content.route.is_none() || content.answers.is_none() {
            "The authored route or answers are missing, unreadable, or over the field byte limit."
        } else {
            "The authored route or answers could not be decoded."
        };
        return ("structural_invalid", json!({"reason":reason}));
    };
    let catalog_matches = content.catalog_binding
        && chess::position(&route.fen).ok().is_some_and(|board| {
            content.fen.as_deref() == Some(chess::fen(&board).as_str())
                && content.color.as_deref() == Some(chess::color_name(board.turn()))
                && content.position.as_deref() == Some(chess::position_id(&board).as_str())
        })
        && chess::validate_solver_route(route.clone()).is_ok_and(|canonical| canonical == *route)
        && catalog::prepare_tactic(catalog::TacticInput {
            name: "Audit",
            route,
            answers,
            source: None,
        })
        .is_ok_and(|plan| plan.id() == saved.catalog.id);
    let exact_capture = saved
        .publication
        .as_ref()
        .is_some_and(|entry| matches_capture_publication(&saved.catalog.id, route, entry));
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
        return if *original == saved.catalog.id {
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
    if saved.repair_error.is_some() || (saved.repair.is_some() && !saved.repair_verified) {
        return (
            "structural_invalid",
            json!({
                "reason":"The recorded repair disagrees with the current original or destination.",
                "whole_route_legal":true,
            }),
        );
    }
    for (id, decision) in saved.decisions.iter().take(PROVENANCE_LIMIT) {
        let (Some(id), Some(decision)) = (id.as_deref(), decision.as_deref()) else {
            continue;
        };
        let Some(decision) = tactic_import::matches_retained_decision(
            &saved.catalog.id,
            route,
            answers,
            content.color.as_deref().unwrap_or_default(),
            id,
            decision,
        ) else {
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
            .catalog
            .content
            .route
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok());
        let answers: Option<Vec<String>> = saved
            .catalog
            .content
            .answers
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok());
        let (status, detail) =
            evaluate_row(&saved, route.as_ref(), answers.as_deref(), endpoint).await;
        *counts.entry(status).or_insert(0) += 1;
        puzzles.push(json!({
            "card_id":saved.catalog.id, "solver":saved.catalog.content.color,
            "active":saved.catalog.active, "retired":saved.catalog.content.retired,
            "status":status, "route":route, "first_answer":route.as_ref().and_then(|r| r.moves.first()),
            "accepted_answers":answers, "published":saved.publication.map(|p| json!({"key":p.puzzle,"version":p.version})),
            "publication_error":saved.publication_error, "source_url":saved.catalog.source,
            "repair_error":saved.repair_error,
            "provenance":saved.decisions.iter().take(PROVENANCE_LIMIT).map(|(id, text)| {
                let summary = id.as_ref().zip(text.as_deref())
                    .and_then(|(_, text)| serde_json::from_str::<Value>(text).ok());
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
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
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

    fn reported_card<'a>(report: &'a Value, card: &str) -> &'a Value {
        report["puzzles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["card_id"] == card)
            .unwrap()
    }

    #[tokio::test]
    async fn retained_repair_verifies_without_writing_and_rejects_a_mismatched_receipt()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("audit.sqlite3");
        let mut db = Database::init(&path)?;
        let unrelated = capture_pair(&mut db)?;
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
        db.execute(
            "INSERT INTO learning VALUES (?1,0.25,6.0,100,200)",
            [original],
        )?;
        let original_publication = full_line_store::card_publication(&db, original)?.unwrap();
        let publication = full_line_store::card_publication(&db, corrected)?;
        let receipt = json!({
            "entry": {
                "old_card": original,
                "corrected_card": corrected,
                "incident_attempt": 1903,
                "incident_play": 46,
                "old": {
                    "content": catalog::authored_tactic_revision(&db, original)?,
                    "publication": original_publication,
                    "learning": db::learning_snapshot(&db, original)?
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
        db.execute(
            "INSERT INTO learning VALUES (?1,1.0,5.0,200,300)",
            [corrected],
        )?;
        db.execute(
            "UPDATE cards SET capture_order=90000 WHERE id=?1",
            [corrected],
        )?;
        let mut read = Database::read(&path)?;
        read.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Read {
                table_name,
                column_name,
            } => {
                let allowed = match table_name {
                    "metadata" => matches!(column_name, "dataset"),
                    "tactics" => matches!(
                        column_name,
                        "id" | "route" | "source_url" | "game_id" | "game_ply" | "retired"
                    ),
                    "cards" => matches!(
                        column_name,
                        "id" | "color"
                            | "fen"
                            | "answers"
                            | "position_id"
                            | "kind"
                            | "retired"
                            | "source_game_id"
                            | "source_ply"
                            | "quarantined"
                            | "opening_retired"
                            | "capture_order"
                    ),
                    "lichess_cards" => matches!(column_name, "card" | "puzzle" | "version"),
                    "lichess_versions" => {
                        matches!(column_name, "puzzle" | "version" | "fen" | "moves")
                    }
                    "captured_tactic_repairs" => {
                        matches!(column_name, "old_card" | "corrected_card" | "receipt")
                    }
                    "tactic_capture_receipts" => matches!(column_name, "card_id"),
                    "tactic_import_provenance" => {
                        matches!(column_name, "card_id" | "decision_id" | "decision")
                    }
                    "learning" => matches!(
                        column_name,
                        "card_id" | "stability" | "difficulty" | "last_at" | "due_at"
                    ),
                    _ => false,
                };
                if allowed {
                    Authorization::Allow
                } else {
                    Authorization::Deny
                }
            }
            AuthAction::Select
            | AuthAction::Transaction { .. }
            | AuthAction::Function { .. }
            | AuthAction::Pragma {
                pragma_name: "user_version",
                pragma_value: None,
            } => Authorization::Allow,
            _ => Authorization::Deny,
        }));
        let report = evaluate(load(&mut read, "")?, None).await;
        assert_eq!(report["counts"]["retired_confirmed_original"], 1);
        assert_eq!(report["counts"]["verified_retained_repair"], 1);
        assert_eq!(read.total_changes(), 0);
        let baseline = report;
        let mut missing_publication = receipt.clone();
        missing_publication
            .pointer_mut("/entry/old")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("publication");
        store(&missing_publication)?;
        db.execute("DELETE FROM lichess_cards WHERE card=?1", [original])?;
        let report = evaluate(load(&mut read, "")?, None).await;
        for card in [corrected, original] {
            let row = reported_card(&report, card);
            assert_eq!(
                row["status"], "structural_invalid",
                "missing original publication on {card}"
            );
            assert_eq!(row["repair"]["verified"], false);
        }
        for card in &unrelated {
            assert_eq!(reported_card(&report, card), reported_card(&baseline, card));
        }
        assert_eq!(read.total_changes(), 0);
        db.execute(
            "INSERT INTO lichess_cards(puzzle,version,card) VALUES (?1,?2,?3)",
            params![
                original_publication.puzzle,
                original_publication.version,
                original
            ],
        )?;

        let mut matching_damage = receipt.clone();
        *matching_damage
            .pointer_mut("/entry/old/content/color")
            .unwrap() = json!("black");
        store(&matching_damage)?;
        db.execute("UPDATE cards SET color='black' WHERE id=?1", [original])?;
        let report = evaluate(load(&mut read, "")?, None).await;
        assert_eq!(
            reported_card(&report, corrected)["status"],
            "structural_invalid"
        );
        assert_eq!(
            reported_card(&report, original)["repair"]["verified"],
            false
        );
        assert_eq!(read.total_changes(), 0);
        db.execute("UPDATE cards SET color='white' WHERE id=?1", [original])?;

        db.execute(
            "UPDATE captured_tactic_repairs SET receipt=CAST(x'7B2261223A22FF227D' AS TEXT)
             WHERE old_card=?1",
            [original],
        )?;
        let report = evaluate(load(&mut read, "")?, None).await;
        for card in [original, corrected] {
            let row = reported_card(&report, card);
            assert_eq!(row["status"], "structural_invalid");
            assert_eq!(row["repair"]["verified"], false);
            assert!(row["repair_error"].is_string());
        }
        for card in &unrelated {
            assert_eq!(reported_card(&report, card), reported_card(&baseline, card));
        }
        assert_eq!(read.total_changes(), 0);
        db.pragma_update(None, "foreign_keys", false)?;
        db.execute(
            "UPDATE captured_tactic_repairs SET corrected_card=CAST(x'FF' AS TEXT) WHERE old_card=?1",
            [original],
        )?;
        let report = evaluate(load(&mut read, "")?, None).await;
        let row = reported_card(&report, original);
        assert_eq!(row["status"], "structural_invalid");
        assert!(row["repair_error"].is_string());
        for card in &unrelated {
            assert_eq!(reported_card(&report, card), reported_card(&baseline, card));
        }
        assert_eq!(read.total_changes(), 0);
        db.pragma_update(None, "foreign_keys", true)?;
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
        store(&receipt)?;
        db.execute(
            "UPDATE learning SET due_at=201 WHERE card_id=?1",
            [original],
        )?;
        let report = evaluate(load(&mut read, "")?, None).await;
        assert_eq!(report["counts"]["structural_invalid"], 2);
        assert_eq!(report["counts"]["verified_retained_provenance"], 2);
        assert_eq!(read.total_changes(), 0);
        db.execute(
            "UPDATE learning SET due_at=200 WHERE card_id=?1",
            [original],
        )?;
        for (card, table, column, replacement) in [
            (corrected, "tactics", "route", "route||?2"),
            (original, "tactics", "route", "route||?2"),
            (corrected, "cards", "answers", "answers||?2"),
            (original, "cards", "answers", "answers||?2"),
            (corrected, "cards", "fen", "CAST(?2 AS TEXT)"),
        ] {
            let saved: String = db.query_row(
                &format!("SELECT {column} FROM {table} WHERE id=?1"),
                [card],
                |row| row.get(0),
            )?;
            let bytes = if column == "fen" {
                vec![255]
            } else {
                vec![b' '; 16 * 1024]
            };
            db.execute(
                &format!("UPDATE {table} SET {column}={replacement} WHERE id=?1"),
                params![card, bytes],
            )?;
            let report = evaluate(load(&mut read, "")?, None).await;
            let rows = report["puzzles"].as_array().unwrap();
            for id in [original, corrected] {
                let row = rows.iter().find(|row| row["card_id"] == *id).unwrap();
                assert_eq!(
                    row["repair"]["verified"], false,
                    "unreadable or oversized {column} on {card}"
                );
                assert_eq!(row["status"], "structural_invalid");
            }
            for id in &unrelated {
                let row = rows.iter().find(|row| row["card_id"] == *id).unwrap();
                assert_eq!(row["status"], "verified_retained_provenance");
            }
            assert_eq!(read.total_changes(), 0);
            db.execute(
                &format!("UPDATE {table} SET {column}=?2 WHERE id=?1"),
                params![card, saved],
            )?;
        }
        let report = evaluate(load(&mut read, "")?, None).await;
        assert_eq!(report["counts"]["retired_confirmed_original"], 1);
        assert_eq!(report["counts"]["verified_retained_repair"], 1);
        assert_eq!(read.total_changes(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn malformed_text_in_audit_fields_does_not_abort_the_page() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("audit.sqlite3");
        let mut db = Database::init(&path)?;
        let imported = capture_pair(&mut db)?;
        let card = &imported[0];
        let puzzle = format!("capture:{card}");
        let mut read = Database::read(&path)?;
        let baseline = evaluate(load(&mut read, "")?, None).await;
        let unaffected = reported_card(&baseline, &imported[1]);
        assert_eq!(unaffected["status"], "verified_retained_provenance");
        for (table, address, key, field, malformed, expected) in [
            (
                "tactics",
                "id",
                card.as_str(),
                "route",
                "FF",
                Some("structural_invalid"),
            ),
            (
                "tactics",
                "id",
                card,
                "source_url",
                "FF",
                Some("verified_retained_provenance"),
            ),
            (
                "lichess_versions",
                "puzzle",
                &puzzle,
                "moves",
                "FF",
                Some("structural_invalid"),
            ),
            (
                "tactic_import_provenance",
                "card_id",
                card,
                "decision",
                "7B2261223A22FF227D",
                None,
            ),
            (
                "tactic_import_provenance",
                "card_id",
                card,
                "decision_id",
                "FF",
                None,
            ),
        ] {
            let stored: String = db.query_row(
                &format!("SELECT {field} FROM {table} WHERE {address}=?1"),
                [key],
                |row| row.get(0),
            )?;
            db.execute(
                &format!(
                    "UPDATE {table} SET {field}=CAST(x'{malformed}' AS TEXT) WHERE {address}=?1"
                ),
                [key],
            )?;
            let report = evaluate(load(&mut read, "")?, None).await;
            let damaged = reported_card(&report, card);
            if let Some(status) = expected {
                assert_eq!(damaged["status"], status, "{table}.{field}");
            } else {
                assert_ne!(damaged["status"], "verified_retained_provenance");
                assert_eq!(damaged["provenance"][0]["readable"], false, "{field}");
            }
            assert_eq!(reported_card(&report, &imported[1]), unaffected);
            assert_eq!(read.total_changes(), 0);
            db.execute(
                &format!("UPDATE {table} SET {field}=?2 WHERE {address}=?1"),
                params![key, stored],
            )?;
        }
        let restored = evaluate(load(&mut read, "")?, None).await;
        assert_eq!(restored, baseline);
        Ok(())
    }

    #[tokio::test]
    async fn one_unreadable_or_inconsistent_publication_does_not_certify_or_block_its_page()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("audit.sqlite3");
        let mut db = Database::init(&path)?;
        let imported = capture_pair(&mut db)?;
        let puzzle = format!("capture:{}", imported[0]);
        let oversized = "é".repeat(513);
        for (new_key, new_version) in [(&oversized[..], "1"), (&puzzle, &oversized)] {
            db.execute(
                "INSERT INTO lichess_versions(puzzle,version,fen,moves)
                 SELECT ?2,?3,fen,moves FROM lichess_versions WHERE puzzle=?1 AND version='1'",
                params![puzzle, new_key, new_version],
            )?;
            db.execute(
                "UPDATE lichess_cards SET puzzle=?2,version=?3 WHERE card=?1",
                params![imported[0], new_key, new_version],
            )?;
            let report = evaluate(load(&mut Database::read(&path)?, "")?, None).await;
            assert_eq!(report["counts"]["verified_retained_provenance"], 1);
            let damaged = report["puzzles"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["card_id"] == imported[0])
                .unwrap();
            assert_eq!(damaged["status"], "structural_invalid");
            assert!(damaged["publication_error"].is_string());
            assert!(damaged["published"].is_null());
        }
        db.execute(
            "UPDATE lichess_cards SET puzzle=?2,version='1' WHERE card=?1",
            params![imported[0], puzzle],
        )?;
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
