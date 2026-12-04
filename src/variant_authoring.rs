//! Application workflow for previewing and saving variant and shared gap edits.
use crate::{
    ApiError, catalog, chess,
    db::interactive::opening_authoring,
    opening_variants::{self, Basis, Line, PLY_LIMIT, basis, insert_line, resolve, validate_line},
};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Address {
    Override {
        base: String,
        color: String,
        variant: String,
        ply: usize,
    },
    Gap {
        report: String,
        gap: usize,
    },
    Remove {
        base: String,
        color: String,
        variant: String,
        position: String,
    },
}

#[derive(Deserialize, Serialize)]
pub struct Draft {
    address: Address,
    pgn: String,
}

#[derive(Deserialize)]
pub struct Save {
    draft: Draft,
    command: String,
}

struct Edit {
    base: String,
    color: String,
    variant: String,
    basis: Basis,
    mutation: Mutation,
    command: String,
    destination: String,
    comparison: Option<(String, [String; 2])>,
    variant_name: String,
}

enum Mutation {
    WriteVariant(Line),
    WriteBase(catalog::OpeningPlan),
    ArchiveVariant(Vec<String>),
}

fn command(dataset: &str, draft: &Draft, basis: &Basis) -> Result<String> {
    Ok(chess::id(&[
        "variant-edit-v1",
        dataset,
        &serde_json::to_string(draft)?,
        &serde_json::to_string(basis)?,
    ]))
}

fn prepare_edit(db: &Connection, draft: &Draft, stopped: &dyn Fn() -> bool) -> Result<Edit> {
    if let Address::Remove {
        base,
        color,
        variant,
        position,
    } = &draft.address
    {
        let basis = basis(db, base, color, variant)?;
        let selected = opening_variants::removal(db, variant, position)?;
        return Ok(Edit {
            base: base.clone(),
            color: color.clone(),
            variant: variant.clone(),
            command: command(&crate::db::dataset(db)?, draft, &basis)?,
            basis,
            mutation: Mutation::ArchiveVariant(selected),
            destination: "variant".into(),
            comparison: None,
            variant_name: opening_variants::name(db, variant)?,
        });
    }
    ensure!(
        draft.pgn.len() <= 16_384,
        "Enter one continuation up to 16 KiB."
    );
    let game = chess::parse_gap_pgn(&draft.pgn)?;
    ensure!(
        game.variations.is_empty(),
        "Save one continuation at a time."
    );
    let mut route = game.main;
    let (base, color, variant, start_at, replaces, base_lead) = match &draft.address {
        Address::Override {
            base,
            color,
            variant,
            ply,
        } => (
            base.clone(),
            color.clone(),
            variant.clone(),
            *ply,
            true,
            None,
        ),
        Address::Gap { report, gap } => {
            let (scan, revision, gap) = crate::coverage::selected(db, report, *gap)?;
            ensure!(
                crate::coverage::fresh(db, report, &scan, revision)?,
                catalog::Stale
            );
            let variant = scan.variant.clone().context("Choose a variant report.")?;
            let lead = crate::coverage::recorded_lead_in(&scan, &gap);
            let start_at = lead.moves.len();
            ensure!(
                chess::fen(&chess::position(&route.fen)?)
                    == chess::fen(&chess::position(&lead.fen)?)
                    && route.moves.get(..start_at) == Some(lead.moves.as_slice()),
                "Continue the report's recorded lead-in."
            );
            (
                scan.repertoire,
                scan.color,
                variant,
                start_at,
                false,
                Some((lead, gap.variant_owned)),
            )
        }
        Address::Remove { .. } => unreachable!("validated as a removal"),
    };
    let basis = basis(db, &base, &color, &variant)?;
    ensure!(
        start_at < route.moves.len() && route.moves.len() <= PLY_LIMIT,
        "Enter a legal continuation after the selected position."
    );
    let board = chess::board_at(&route, start_at)?;
    ensure!(
        chess::color_name(board.turn()) == color,
        "Select a decision for your repertoire side."
    );
    let alternate = chess::uci(chess::parse_move(&board, &route.moves[start_at])?);
    let comparison = if replaces {
        let saved =
            catalog::authored_reply_position(db, &base, &color, &chess::position_id(&board))?
                .context("The base repertoire has no saved reply at that position.")?;
        ensure!(
            saved.movement != alternate,
            "Choose a move different from the base reply."
        );
        Some((chess::fen(&board), [saved.movement, alternate]))
    } else {
        None
    };
    let mut start_at = start_at;
    let mut base_plan = None;
    let destination;
    if let Some((lead, variant_owned)) = base_lead {
        let book = resolve(db, &base, &color, &variant, stopped)?;
        let witness = book.base_witness(&lead, &color)?;
        ensure!(variant_owned == witness.is_none(), catalog::Stale);
        if let Some(mut witness) = witness {
            witness.moves.extend_from_slice(&route.moves[start_at..]);
            start_at = witness.moves.len() - (route.moves.len() - start_at);
            route = witness;
            let plan = catalog::prepare_opening(&catalog::OpeningInput {
                name: "Gap continuation".into(),
                color: color.clone(),
                route: route.clone(),
                start_at,
            })?;
            for card in &plan.cards {
                let existing = catalog::current_opening_reply(db, &base, &card.position)?;
                ensure!(
                    existing.is_none_or(|item| !item.quarantined && item.answers == card.answers),
                    "This continuation changes a shared reply. Review that change in the base repertoire."
                );
                ensure!(
                    book.replies
                        .get(&card.position)
                        .is_none_or(|reply| !reply.variant),
                    "This continuation crosses a variant override. Save the shared segment first."
                );
            }
            ensure!(
                plan.cards.len() <= 16,
                "Save up to 16 learner replies at a time."
            );
            base_plan = Some(plan);
        }
        destination = if variant_owned { "variant" } else { "base" }.to_owned();
    } else {
        destination = "variant".into();
    }
    let line = Line {
        route,
        start_at,
        replaces,
    };
    let mutation = if let Some(plan) = base_plan {
        Mutation::WriteBase(plan)
    } else {
        validate_line(db, &base, &color, &variant, &line, stopped)?;
        Mutation::WriteVariant(line)
    };
    let variant_name = opening_variants::name(db, &variant)?;
    let command = command(&crate::db::dataset(db)?, draft, &basis)?;
    Ok(Edit {
        base,
        color,
        variant,
        basis,
        mutation,
        command,
        destination,
        comparison,
        variant_name,
    })
}

async fn prepare(database: std::path::PathBuf, draft: Draft) -> Result<Edit> {
    crate::optional_read::read_value(
        crate::optional_read::Reader::Coverage,
        database,
        move |db, stopped| {
            let tx = db.transaction()?;
            prepare_edit(&tx, &draft, stopped)
        },
    )
    .await
}

pub async fn preview(database: std::path::PathBuf, draft: Draft) -> crate::ApiResult {
    let edit = prepare(database, draft).await.map_err(ApiError)?;
    let moves = edit
        .comparison
        .as_ref()
        .map(|(fen, moves)| -> Result<[String; 2]> {
            let board = chess::position(fen)?;
            let algebraic = |movement: &str| -> Result<String> {
                Ok(pgn_reader::SanPlus::from_move(
                    board.clone(),
                    chess::parse_move(&board, movement)?,
                )
                .to_string())
            };
            Ok([algebraic(&moves[0])?, algebraic(&moves[1])?])
        })
        .transpose()
        .map_err(ApiError)?;
    let removes = match &edit.mutation {
        Mutation::ArchiveVariant(lines) => Some(lines.len()),
        _ => None,
    };
    Ok(axum::Json(serde_json::json!({
        "removes":removes, "command":edit.command, "destination":edit.destination, "comparison":edit.comparison.is_some(),
        "variant_name":edit.variant_name, "moves":moves,
    })))
}

pub async fn compare(
    database: std::path::PathBuf,
    opening_engine: Option<crate::opening_engine::Endpoint>,
    draft: Draft,
) -> crate::ApiResult {
    let edit = prepare(database, draft).await.map_err(ApiError)?;
    let (fen, moves) = edit
        .comparison
        .context("Select an override to compare.")
        .map_err(ApiError)?;
    let board = chess::position(&fen).map_err(ApiError)?;
    let notation = moves
        .iter()
        .map(|movement| -> Result<_> {
            let parsed = chess::parse_move(&board, movement)?;
            Ok((
                movement.clone(),
                pgn_reader::SanPlus::from_move(board.clone(), parsed).to_string(),
            ))
        })
        .collect::<Result<BTreeMap<_, _>>>()
        .map_err(ApiError)?;
    let result = crate::opening_engine::compare_replies(
        opening_engine.as_ref(),
        fen,
        moves,
        tokio::time::Instant::now() + std::time::Duration::from_secs(5),
    )
    .await;
    Ok(axum::Json(
        serde_json::json!({"evaluation":result,"notation":notation}),
    ))
}

pub async fn save(
    database: std::path::PathBuf,
    writer: crate::writer::Writer,
    input: Save,
) -> crate::ApiResult {
    let key = input.command.clone();
    let draft_json = serde_json::to_string(&input.draft).map_err(|error| ApiError(error.into()))?;
    let draft_id = chess::id(&["variant-edit-draft-v1", &draft_json]);
    let prior = crate::optional_read::read_value(
        crate::optional_read::Reader::Coverage,
        database.clone(),
        move |db, _| crate::opening_replacement::receipt(db, &key),
    )
    .await
    .map_err(ApiError)?;
    if let Some(prior) = prior {
        return recover(prior, &draft_id).map(axum::Json).map_err(ApiError);
    }
    let edit = prepare(database, input.draft).await.map_err(ApiError)?;
    if edit.command != input.command {
        return Err(ApiError(catalog::Stale.into()));
    }
    writer.foreground(move |db| {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(prior) = crate::opening_replacement::receipt(&tx, &edit.command)? {
            return recover(prior, &draft_id);
        }
        ensure!(basis(&tx, &edit.base, &edit.color, &edit.variant)? == edit.basis, catalog::Stale);
        let before = tx.total_changes();
        match edit.mutation {
            Mutation::WriteBase(plan) => { opening_authoring::apply_opening(&tx, &plan, Some(&edit.base), true)?; }
            Mutation::WriteVariant(line) => insert_line(&tx, &edit.variant, &line)?,
            Mutation::ArchiveVariant(lines) => opening_variants::archive_lines(&tx, &edit.variant, &lines)?,
        }
        let reply = serde_json::json!({"command":edit.command,"destination":edit.destination,"draft":draft_id});
        crate::opening_replacement::record_receipt(&tx, &edit.command, &reply)?;
        catalog::check_opening_write_budget(&tx, before)?;
        tx.commit()?;
        Ok(reply)
    }).await.map(axum::Json).map_err(crate::ApiError)
}

fn recover(reply: serde_json::Value, draft: &str) -> Result<serde_json::Value> {
    ensure!(
        reply["draft"].as_str() == Some(draft),
        "This receipt belongs to a different edit."
    );
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Database, Runtime, router};
    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use std::{future::IntoFuture, sync::Arc};

    fn seed_gap(
        db: &Connection,
        id: &str,
        base: &str,
        variant: &str,
        pgn: &str,
        variant_owned: bool,
    ) -> Result<()> {
        let scan_basis = basis(db, base, "white", variant)?;
        let route = chess::parse_gap_pgn(pgn)?.main;
        let fen = chess::fen(&chess::board_at(&route, route.moves.len())?);
        let gap =
            json!({"fen":fen,"moves":route.moves,"probability":1.,"variant_owned":variant_owned});
        let scan = json!({"repertoire":base,"color":"white","variant":variant,
            "through":4,"route":{"fen":chess::fen(&chess::position("")?),"moves":[]}});
        let report = json!({"model":"maia3-5m-1500-history-v1","gaps":[gap],"reach":{},"paths":[],
            "ended":0.,"conflict":0.,"unresolved":0.});
        db.execute(
            "INSERT INTO coverage_report VALUES(?1,?2,?3,?4,?5)",
            (
                id,
                base,
                scan_basis.replies,
                scan.to_string(),
                report.to_string(),
            ),
        )?;
        db.execute(
            "INSERT INTO coverage_variant_report VALUES(?1,?2,?3,?4)",
            (id, variant, scan_basis.lines, scan_basis.variant),
        )?;
        crate::coverage::backfill_views(db)
    }

    #[tokio::test]
    async fn http_variant_saves_are_fenced_and_replay_without_publishing_cards() -> Result<()> {
        let root = tempfile::tempdir()?;
        let database = root.path().join("variant-http.sqlite");
        let db = Database::init(&database)?;
        let route = chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bc4")?.main;
        let base = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Italian".into(),
                color: "white".into(),
                route,
                start_at: 0,
            },
            None,
        )?;
        let count = |db: &Connection| {
            db.query_row("SELECT count(*) FROM cards", [], |row| row.get::<_, i64>(0))
        };
        let original_cards = count(&db)?;
        let writer = crate::writer::Writer::start(db, None)?;
        let app = Arc::new(Runtime::new(database.clone(), writer, None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server =
            tokio::spawn(axum::serve(listener, router(root.path(), port, app)).into_future());
        let result = async {
            let http = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(5))
                .build()?;
            let post = |suffix: &str, input: Value| {
                http.post(format!(
                    "http://127.0.0.1:{port}/api/coverage/variants{suffix}"
                ))
                .json(&input)
                .send()
            };
            let variant = post("", json!({"name":"Ruy Lopez","base":base,"color":"white"}))
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            let draft = json!({"address":{"kind":"override","base":base,"color":"white",
                "variant":variant["id"],"ply":4},"pgn":"1. e4 e5 2. Nf3 Nc6 3. Bb5"});
            let preview = post("/preview", draft.clone())
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            assert_eq!(preview["moves"], json!(["Bc4", "Bb5"]));
            assert_eq!(
                post("/compare", draft.clone())
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await?["evaluation"]["status"],
                "unavailable"
            );
            let command = json!({"command":preview["command"],"draft":draft});
            let accepted = post("/save", command.clone())
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            assert_eq!(accepted["destination"], "variant");
            assert_eq!(
                post("/save", command.clone())
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await?,
                accepted
            );
            let mut wrong = command;
            wrong["draft"]["pgn"] = json!("1. e4 e5 2. Nf3 Nc6 3. d4");
            assert!(!post("/save", wrong).await?.status().is_success());
            let db = Database::read(&database)?;
            assert_eq!(count(&db)?, original_cards);
            let id = variant["id"].as_str().unwrap();
            assert_eq!(basis(&db, &base, "white", id)?.variant, 1);
            let db = Database::open(&database)?;
            seed_gap(
                &db,
                "report",
                &base,
                id,
                "1. e4 e5 2. Nf3 Nc6 3. Bb5 a6",
                true,
            )?;
            let fill = json!({"address":{"kind":"gap","report":"report","gap":0},
                "pgn":"1. e4 e5 2. Nf3 Nc6 3. Bb5 a6 4. Ba4"});
            let preview = post("/preview", fill.clone())
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            assert_eq!(preview["destination"], "variant");
            let unrelated = chess::parse_gap_pgn("1. e4 e5 2. Nf3 d6 3. d4")?.main;
            catalog::save_opening(
                &db,
                &catalog::OpeningInput {
                    name: "Philidor".into(),
                    color: "white".into(),
                    route: unrelated,
                    start_at: 0,
                },
                Some(&base),
            )?;
            assert_eq!(
                post("/save", json!({"draft":fill,"command":preview["command"]}))
                    .await?
                    .status(),
                StatusCode::CONFLICT
            );
            db.execute("DELETE FROM coverage_gap_page", [])?;
            db.execute("DELETE FROM coverage_view", [])?;
            seed_gap(
                &db,
                "shared",
                &base,
                id,
                "1. e4 e5 2. Nf3 d6 3. d4 exd4",
                false,
            )?;
            let shared = json!({"address":{"kind":"gap","report":"shared","gap":0},
                "pgn":"1. e4 e5 2. Nf3 d6 3. d4 exd4 4. Nxd4"});
            let preview = post("/preview", shared.clone())
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            assert_eq!(preview["destination"], "base");
            let shared = post(
                "/save",
                json!({"draft":shared,"command":preview["command"]}),
            )
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
            assert_eq!(shared["destination"], "base");
            assert_eq!(basis(&db, &base, "white", id)?.variant, 1);
            let cards_after_shared = count(&db)?;
            db.execute("DELETE FROM coverage_gap_page", [])?;
            db.execute("DELETE FROM coverage_view", [])?;
            seed_gap(&db, "ruy", &base, id, "1. e4 e5 2. Nf3 Nc6 3. Bb5 a6", true)?;
            let fill = json!({"address":{"kind":"gap","report":"ruy","gap":0},
                "pgn":"1. e4 e5 2. Nf3 Nc6 3. Bb5 a6 4. Ba4"});
            let preview = post("/preview", fill.clone())
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            let fill = post("/save", json!({"draft":fill,"command":preview["command"]}))
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            assert_eq!(fill["destination"], "variant");
            assert_eq!(basis(&db, &base, "white", id)?.variant, 2);
            assert_eq!(count(&db)?, cards_after_shared);
            let italian = catalog::authored_reply_position(
                &db, &base, "white",
                &chess::position_id(&chess::board_at(&chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6")?.main, 4)?),
            )?.unwrap();
            assert_eq!(italian.movement, "f1c4");
            let replacements = http.get(format!("http://127.0.0.1:{port}/api/coverage/variants/{id}"))
                .send().await?.error_for_status()?.json::<Value>().await?;
            let position = replacements["replacements"][0]["position"].clone();
            let draft = json!({"address":{"kind":"remove","base":base,"color":"white","variant":id,"position":position},"pgn":""});
            let preview = post("/preview", draft.clone()).await?.error_for_status()?.json::<Value>().await?;
            assert_eq!(preview["removes"], 2);
            post("/save", json!({"draft":draft,"command":preview["command"]})).await?.error_for_status()?;
            assert_eq!(basis(&db, &base, "white", id)?.variant, 3);
            assert_eq!(count(&db)?, cards_after_shared);
            Ok(())
        }
        .await;
        server.abort();
        result
    }
}
