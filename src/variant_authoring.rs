//! Application workflow for previewing and saving variant and shared gap edits.
use crate::http_result::ApiError;
use crate::{
    catalog, chess,
    db::interactive::opening_authoring,
    opening_variants::{
        self, Basis, DatasetChanged, Line, PLY_LIMIT, Scope, UnownedScope, basis, insert_line_bounded,
        prepare_lines, resolve,
    },
    optional_read::{self, Reader, Unavailable},
    study_disclosure::{OpeningAnswerWithheld, withheld_opening_positions},
};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Deserialize, Serialize)]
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
    Priority {
        report: String,
        gap: usize,
        variant: String,
    },
    Remove {
        base: String,
        color: String,
        variant: String,
        position: String,
        dataset: String,
        alternate: String,
    },
}

impl Address {
    fn check_dataset(&self, actual: &str) -> Result<()> {
        if let Self::Remove { dataset, .. } = self {
            ensure!(dataset == actual, DatasetChanged);
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
pub struct Draft {
    address: Address,
    pgn: String,
}

#[derive(Deserialize)]
pub struct Preview {
    #[serde(flatten)]
    pub(crate) draft: Draft,
    pub(crate) dataset: String,
}

#[derive(Deserialize)]
pub struct Compare {
    draft: Draft,
    command: String,
    dataset: String,
}

#[derive(Deserialize)]
pub struct Save {
    draft: Draft,
    command: String,
    dataset: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum SaveDelivery {
    Discard { discard: Save },
    Save(Save),
}

struct Edit {
    dataset: String,
    base: String,
    color: String,
    variant: String,
    basis: Basis,
    mutation: Mutation,
    command: String,
    destination: String,
    comparison: Option<(String, [String; 2])>,
    variant_name: String,
    shared_reentry: bool,
    addressed_positions: BTreeSet<String>,
    priority: Option<(crate::coverage::priority::AuthoringBasis, bool)>,
}

enum Mutation {
    WriteVariant(Vec<Line>),
    WriteBase(Vec<catalog::OpeningPlan>),
    ArchiveVariant(Vec<String>),
}

fn draft_identity(draft: &Draft) -> Result<String> {
    Ok(chess::id(&[
        "variant-edit-draft-v1",
        &serde_json::to_string(draft)?,
    ]))
}

fn command(dataset: &str, draft: &Draft, basis: &Basis) -> Result<String> {
    Ok(chess::id(&[
        "variant-edit-v1",
        dataset,
        &serde_json::to_string(draft)?,
        &serde_json::to_string(basis)?,
    ]))
}

struct Disclosure {
    withheld: Vec<String>,
    addressed: BTreeSet<String>,
}

impl Disclosure {
    fn current(db: &Connection) -> Result<Self> {
        Ok(Self {
            withheld: withheld_opening_positions(db)?,
            addressed: BTreeSet::new(),
        })
    }

    fn position(&mut self, position: String) -> Result<()> {
        ensure!(!self.withheld.contains(&position), OpeningAnswerWithheld);
        self.addressed.insert(position);
        Ok(())
    }

    fn route(&mut self, route: &chess::Route, stopped: &dyn Fn() -> bool) -> Result<()> {
        chess::visit_route(route, |_, board, _| {
            ensure!(!stopped(), Unavailable);
            self.position(chess::position_id(board))
        })
    }
}

fn check_disclosure(db: &Connection, addressed: &BTreeSet<String>) -> Result<()> {
    let withheld = withheld_opening_positions(db)?;
    ensure!(
        !withheld.iter().any(|position| addressed.contains(position)),
        OpeningAnswerWithheld
    );
    Ok(())
}

pub async fn list_replacements(
    database: std::path::PathBuf,
    variant: String,
    query: opening_variants::ListQuery,
) -> crate::http_result::ViewResult {
    optional_read::read_until(Reader::VariantReplacements, database, move |db, stopped| {
        let tx = db.transaction()?;
        let dataset = query.check_dataset(&tx)?;
        let withheld = withheld_opening_positions(&tx)?;
        let (rows, hidden) = opening_variants::replacement_page(&tx, &variant, &withheld, stopped)?;
        Ok(serde_json::json!({"dataset":dataset,"replacements":rows,"withheld":hidden}))
    })
    .await
    .map(crate::json_view::json_view)
    .map_err(ApiError)
}

fn prepare_edit(
    db: &Connection,
    draft: &Draft,
    dataset: String,
    stopped: &dyn Fn() -> bool,
) -> Result<Edit> {
    let mut disclosure = Disclosure::current(db)?;
    if let Address::Remove {
        base,
        color,
        variant,
        position,
        alternate,
        ..
    } = &draft.address
    {
        disclosure.position(position.clone())?;
        let basis = basis(db, base, color, variant)?;
        let selected = opening_variants::removal(db, variant, position, alternate, stopped, |route| {
            disclosure.route(route, stopped)
        })?;
        return Ok(Edit {
            command: command(&dataset, draft, &basis)?,
            dataset,
            base: base.clone(),
            color: color.clone(),
            variant: variant.clone(),
            basis,
            mutation: Mutation::ArchiveVariant(selected),
            destination: "variant".into(),
            comparison: None,
            variant_name: opening_variants::name(db, variant)?,
            shared_reentry: false,
            addressed_positions: disclosure.addressed,
            priority: None,
        });
    }
    ensure!(
        draft.pgn.len() <= 16_384,
        "Enter one continuation up to 16 KiB."
    );
    let game = chess::parse_gap_pgn(&draft.pgn)?;
    let mut routes = vec![game.main];
    routes.extend(game.variations);
    let route = &routes[0];
    ensure!(
        route.moves.len() <= PLY_LIMIT,
        "Enter a legal continuation after the selected position."
    );
    disclosure.route(route, stopped)?;
    let mut priority = None;
    let mut scoped_gap = None;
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
            scoped_gap = Some((report, scan.clone(), revision, gap.clone()));
            let variant = scan.variant.clone().context("Choose a variant report.")?;
            let lead = crate::coverage::recorded_lead_in(&scan, &gap);
            disclosure.route(&lead, stopped)?;
            let start_at = lead.moves.len();
            disclosure.position(chess::position_id(&chess::board_at(&lead, start_at)?))?;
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
                Some((lead, Some(gap.variant_owned))),
            )
        }
        Address::Priority { report, gap, variant } => {
            let proof = crate::coverage::priority::authoring_proof(db, report, *gap, &disclosure.withheld)?;
            let incomplete = proof.is_none();
            disclosure.addressed.extend(proof.into_iter().flatten());
            let (scan, _, _) = crate::coverage::priority::selected(db, report, *gap, variant, stopped)?;
            ensure!(scan.variant.as_ref() == Some(variant), catalog::Stale);
            let lead = scan.route;
            disclosure.route(&lead, stopped)?;
            let start_at = lead.moves.len();
            ensure!(route.moves.len() > start_at
                && chess::fen(&chess::position(&route.fen)?) == chess::fen(&chess::position(&lead.fen)?)
                && route.moves.get(..start_at) == Some(lead.moves.as_slice()),
                "Continue the recorded gap lead-in.");
            let board = chess::board_at(&lead, start_at)?;
            let position = chess::position_id(&board);
            let reply = chess::uci(chess::parse_move(&board, &route.moves[start_at])?);
            disclosure.position(position.clone())?;
            crate::coverage::priority::check_reply(db, &scan.color, &position, variant, &reply)?;
            priority = Some((crate::coverage::priority::AuthoringBasis::capture(db)?, incomplete));
            (scan.repertoire, scan.color, variant.clone(), start_at, false, Some((lead, None)))
        }
        Address::Remove { .. } => unreachable!("validated as a removal"),
    };
    let basis = basis(db, &base, &color, &variant)?;
    ensure!(
        start_at < route.moves.len(),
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
    let prefix = chess::Route { fen: route.fen.clone(), moves: route.moves[..start_at].to_vec() };
    let mut local = Vec::new();
    let mut shared = Vec::new();
    let mut proposed = BTreeMap::new();
    let book = base_lead.as_ref().map(|_| resolve(db, &base, &color, &variant, stopped)).transpose()?;
    if let Some((report, scan, revision, gap)) = &scoped_gap {
        crate::coverage::revalidate_scoped_gap(db, report, scan, *revision, gap, book.as_ref(), stopped)?;
    }
    for mut route in routes {
        ensure!(!stopped(), "Variant preparation expired.");
        ensure!(route.moves.len() > start_at && route.moves.len() <= PLY_LIMIT
            && route.fen == prefix.fen && route.moves.get(..start_at) == Some(prefix.moves.as_slice()),
            "Every imported branch must continue the recorded lead-in.");
        disclosure.route(&route, stopped)?;
        if priority.is_some() {
            chess::visit_route(&route, |_, board, movement| {
                ensure!(!stopped(), "Variant preparation expired.");
                crate::coverage::priority::check_reply(db, &color, &chess::position_id(board), &variant, &chess::uci(movement))
            })?;
        }
        let mut entry = start_at;
        let mut owned = true;
        if let Some((lead, expected_owner)) = &base_lead {
            let book = book.as_ref().expect("resolved book");
            if expected_owner.is_none() {
                let target = chess::position_id(&chess::board_at(lead, lead.moves.len())?);
                ensure!(!book.replies.contains_key(&target) && !book.quarantined.contains(&target), catalog::Stale);
            }
            let (mut witness, variant_owned) = match book.scope(lead, &color)? {
                Scope::Shared(witness) if *expected_owner != Some(true) => (witness, false),
                Scope::Variant(witness) if *expected_owner != Some(false) => (witness, true),
                Scope::Unowned => return Err(UnownedScope.into()),
                _ => return Err(catalog::Stale.into()),
            };
            entry = witness.moves.len();
            witness.moves.extend_from_slice(&route.moves[start_at..]);
            disclosure.route(&witness, stopped)?;
            route = witness;
            owned = variant_owned;
        }
        if owned {
            local.push(Line { route, start_at: entry, replaces });
        } else {
            let plan = catalog::prepare_opening(&catalog::OpeningInput {
                name: "Gap continuation".into(), color: color.clone(), route: route.clone(), start_at: entry,
            })?;
            for card in &plan.cards {
                let existing = catalog::current_opening_reply(db, &base, &card.position)?;
                ensure!(existing.is_none_or(|item| !item.quarantined && item.answers == card.answers),
                    "This continuation changes a shared reply. Review that change in the base repertoire.");
                if let Some(prior) = proposed.insert(card.position.clone(), card.answers.clone()) {
                    ensure!(prior == card.answers, "Imported branches propose conflicting learner replies. Resolve the PGN before saving.");
                }
            }
            book.as_ref().expect("shared book").require_shared_replies(&route, &color, entry)?;
            shared.push(plan);
        }
    }
    let (mutation, shared_reentry, destination) = if local.is_empty() {
        ensure!(proposed.len() <= 16, "Save up to 16 learner replies at a time.");
        (Mutation::WriteBase(shared), false, "base".to_owned())
    } else {
        ensure!(shared.is_empty(), "Review the shared and variant continuations separately.");
        let require_inherited_tail = !replaces || local.len() > 1;
        let (lines, shared_reentry) = prepare_lines(db, &base, &color, &variant, local, require_inherited_tail, stopped)?;
        (Mutation::WriteVariant(lines), shared_reentry, "variant".to_owned())
    };
    let variant_name = opening_variants::name(db, &variant)?;
    let command = command(&dataset, draft, &basis)?;
    Ok(Edit {
        dataset,
        base,
        color,
        variant,
        basis,
        mutation,
        command,
        destination,
        comparison,
        variant_name,
        shared_reentry,
        addressed_positions: disclosure.addressed,
        priority,
    })
}

async fn prepare_preview(database: std::path::PathBuf, draft: Draft, expected_dataset: String) -> Result<Edit> {
    crate::optional_read::read_value(Reader::VariantPreview, database, move |db, stopped| {
        let tx = db.transaction()?;
        let dataset = crate::db::dataset(&tx)?;
        ensure!(dataset == expected_dataset, DatasetChanged);
        draft.address.check_dataset(&dataset)?;
        prepare_edit(&tx, &draft, dataset, stopped)
    })
    .await
}

pub async fn preview(database: std::path::PathBuf, input: Preview) -> crate::http_result::ApiResult {
    let Preview { draft, dataset } = input;
    let draft_id = draft_identity(&draft).map_err(ApiError)?;
    let address = draft.address.clone();
    let edit = prepare_preview(database, draft, dataset).await.map_err(ApiError)?;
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
        "dataset":edit.dataset, "address":address, "draft":draft_id,
        "shared_reentry":edit.shared_reentry,
    })))
}

pub async fn compare(
    database: std::path::PathBuf,
    opening_engine: Option<crate::opening_engine::Endpoint>,
    input: Compare,
) -> crate::http_result::ApiResult {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(5500);
    let edit = read_comparison(database.clone(), deadline, move |db, stopped| {
        let tx = db.transaction()?;
        let dataset = crate::db::dataset(&tx)?;
        ensure!(dataset == input.dataset, DatasetChanged);
        let Address::Override {
            base,
            color,
            variant,
            ..
        } = &input.draft.address
        else {
            anyhow::bail!("Select an override to compare.");
        };
        let current = basis(&tx, base, color, variant)?;
        ensure!(
            command(&dataset, &input.draft, &current)? == input.command,
            catalog::Stale
        );
        prepare_edit(&tx, &input.draft, dataset, stopped)
    })
    .await
    .map_err(ApiError)?;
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
        deadline.min(tokio::time::Instant::now() + std::time::Duration::from_secs(5)),
    )
    .await;
    let Edit {
        dataset, base, color, variant, basis: observed, command, addressed_positions, ..
    } = edit;
    let returned_dataset = dataset.clone();
    read_comparison(database, deadline, move |db, _| {
        let tx = db.transaction()?;
        ensure!(crate::db::dataset(&tx)? == dataset, DatasetChanged);
        check_disclosure(&tx, &addressed_positions)?;
        ensure!(basis(&tx, &base, &color, &variant)? == observed, catalog::Stale);
        Ok(())
    })
    .await
    .map_err(ApiError)?;
    Ok(axum::Json(serde_json::json!({
        "evaluation":result,"notation":notation,"command":command,"dataset":returned_dataset
    })))
}

async fn read_comparison<T: Send + 'static>(
    database: std::path::PathBuf,
    deadline: tokio::time::Instant,
    work: impl FnOnce(&mut Connection, &dyn Fn() -> bool) -> Result<T> + Send + 'static,
) -> Result<T> {
    optional_read::project_before(
        Reader::VariantCompare,
        database,
        deadline.into_std().min(std::time::Instant::now() + optional_read::DEADLINE),
        optional_read::VM_BUDGET,
        work,
        |value, _, _| Ok(value),
    )
    .await
}

enum PreparedSave {
    Settled(serde_json::Value),
    Pending(Edit),
}

fn prepare_save(
    db: &mut Connection,
    input: &Save,
    draft_id: &str,
    stopped: &dyn Fn() -> bool,
) -> Result<PreparedSave> {
    // A missing receipt and the state used to prepare must describe the same
    // snapshot. Any acceptance after this snapshot is recovered by the writer.
    let tx = db.transaction()?;
    let dataset = crate::db::dataset(&tx)?;
    ensure!(dataset == input.dataset, DatasetChanged);
    input.draft.address.check_dataset(&dataset)?;
    if let Some(prior) = settled_save(&tx, &dataset, &input.command, draft_id)? {
        return Ok(PreparedSave::Settled(prior));
    }
    let edit = prepare_edit(&tx, &input.draft, dataset, stopped)?;
    ensure!(edit.command == input.command, catalog::Stale);
    Ok(PreparedSave::Pending(edit))
}

// This key deliberately differs from the accepted-save receipt key. Older
// receipt readers cannot treat a discarded edit as published authoring.
fn discard_key(dataset: &str, command: &str, draft: &str) -> String {
    chess::id(&["variant-edit-discard-v1", dataset, command, draft])
}

fn settled_save(
    db: &Connection,
    dataset: &str,
    command: &str,
    draft: &str,
) -> Result<Option<serde_json::Value>> {
    if let Some(prior) = crate::opening_replacement::receipt(db, command)? {
        return Ok(Some(recover(prior, dataset, command, draft)?));
    }
    crate::opening_replacement::receipt(db, &discard_key(dataset, command, draft))?
        .map(|prior| recover(prior, dataset, command, draft))
        .transpose()
}

fn discard_save(
    db: &mut Connection,
    input: Save,
    draft_id: &str,
) -> Result<serde_json::Value> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    ensure!(crate::db::dataset(&tx)? == input.dataset, DatasetChanged);
    input.draft.address.check_dataset(&input.dataset)?;
    if let Some(prior) = settled_save(&tx, &input.dataset, &input.command, draft_id)? {
        return Ok(prior);
    }
    let reply = serde_json::json!({
        "command":input.command, "discarded":true, "draft":draft_id,
        "dataset":input.dataset, "address":input.draft.address,
    });
    let key = discard_key(&input.dataset, &input.command, draft_id);
    crate::opening_replacement::record_receipt(&tx, &key, &reply)?;
    tx.commit()?;
    Ok(reply)
}

fn discard_identity(input: &Save) -> Result<String> {
    ensure!(
        input.command.len() == 64 && input.command.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid variant save identity."
    );
    ensure!(input.draft.pgn.len() <= 16_384, "Enter one continuation up to 16 KiB.");
    ensure!(
        serde_json::to_vec(&input.draft.address)?.len() <= 4096,
        "Invalid variant save address."
    );
    draft_identity(&input.draft)
}

pub async fn save(
    database: std::path::PathBuf,
    writer: crate::writer::Writer,
    input: SaveDelivery,
) -> crate::http_result::ApiResult {
    let input = match input {
        SaveDelivery::Discard { discard } => {
            let draft_id = discard_identity(&discard).map_err(ApiError)?;
            return writer
                .foreground(move |db| discard_save(db, discard, &draft_id))
                .await
                .map(axum::Json)
                .map_err(ApiError);
        }
        SaveDelivery::Save(input) => input,
    };
    let draft_id = draft_identity(&input.draft).map_err(ApiError)?;
    let preparing_draft = draft_id.clone();
    let address = input.draft.address.clone();
    let prepared =
        crate::optional_read::read_value(Reader::VariantSave, database, move |db, stopped| {
            prepare_save(db, &input, &preparing_draft, stopped)
        })
        .await
        .map_err(ApiError)?;
    let edit = match prepared {
        PreparedSave::Settled(reply) => return Ok(axum::Json(reply)),
        PreparedSave::Pending(edit) => edit,
    };
    writer
        .foreground(move |db| commit_save(db, edit, &draft_id, address))
        .await
        .map(axum::Json)
        .map_err(ApiError)
}

fn commit_save(
    db: &mut Connection,
    edit: Edit,
    draft_id: &str,
    address: Address,
) -> Result<serde_json::Value> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    ensure!(crate::db::dataset(&tx)? == edit.dataset, DatasetChanged);
    if let Some(prior) = settled_save(&tx, &edit.dataset, &edit.command, draft_id)? {
        return Ok(prior);
    }
    if let Some((basis, incomplete_proof)) = &edit.priority {
        basis.recheck(&tx)?;
        crate::coverage::priority::check_destination(&tx, &edit.base, &edit.color)?;
        ensure!(!incomplete_proof || withheld_opening_positions(&tx)?.is_empty(), OpeningAnswerWithheld);
    }
    check_disclosure(&tx, &edit.addressed_positions)?;
    ensure!(
        basis(&tx, &edit.base, &edit.color, &edit.variant)? == edit.basis,
        catalog::Stale
    );
    let before = tx.total_changes();
    // Reserve the command receipt and share one budget across every branch.
    let remaining = || catalog::ONLINE_WRITE_LIMIT.saturating_sub(1 + (tx.total_changes() - before) as usize);
    match edit.mutation {
        Mutation::WriteBase(plans) => {
            for plan in plans {
                opening_authoring::apply_line(&tx, &plan, Some(&edit.base), Some(remaining()))?;
            }
        }
        Mutation::WriteVariant(lines) => {
            for line in lines { insert_line_bounded(&tx, &edit.variant, &line, remaining())?; }
        }
        Mutation::ArchiveVariant(lines) => {
            ensure!(lines.len() + 3 <= remaining(), catalog::OverBudget);
            opening_variants::archive_lines(&tx, &edit.variant, &lines)?
        }
    }
    let reply = serde_json::json!({
        "command":edit.command, "destination":edit.destination, "draft":draft_id,
        "dataset":edit.dataset, "address":address,
    });
    crate::opening_replacement::record_receipt(&tx, &edit.command, &reply)?;
    catalog::check_opening_write_budget(&tx, before)?;
    tx.commit()?;
    Ok(reply)
}

fn recover(reply: serde_json::Value, dataset: &str, command: &str, draft: &str) -> Result<serde_json::Value> {
    ensure!(
        reply["dataset"].as_str() == Some(dataset)
            && reply["command"].as_str() == Some(command)
            && reply["draft"].as_str() == Some(draft),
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
    use std::{
        future::IntoFuture,
        os::unix::fs::{MetadataExt, PermissionsExt},
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
    };

    #[derive(Default)]
    struct ComparisonGate {
        hold: AtomicBool,
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    async fn comparison_engine(
        database: &std::path::Path,
        gate: Option<Arc<ComparisonGate>>,
    ) -> Result<(u32, Arc<AtomicUsize>, tokio::task::JoinHandle<()>)> {
        use crate::tactic_worker_protocol as wire;
        use tokio::io::{AsyncBufReadExt, BufReader};

        let socket = wire::engine_path(database);
        let parent = socket.parent().context("Missing engine socket directory")?;
        std::fs::create_dir(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        let owner = std::fs::metadata(database)?.uid();
        let listener = tokio::net::UnixListener::bind(socket)?;
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut input = String::new();
                if BufReader::new(&mut stream)
                    .read_line(&mut input)
                    .await
                    .is_err()
                {
                    continue;
                }
                let request: wire::EngineRequest = serde_json::from_str(&input).unwrap();
                assert!(matches!(
                    request.mode,
                    wire::EngineMode::CompareReplies { .. }
                ));
                count.fetch_add(1, Ordering::SeqCst);
                if let Some(gate) = &gate {
                    if gate.hold.swap(false, Ordering::SeqCst) {
                        gate.started.notify_one();
                        gate.release.notified().await;
                    }
                }
                let _ = wire::send(&mut stream, &wire::ReplyComparison::Busy).await;
            }
        });
        Ok((owner, calls, server))
    }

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

    #[test]
    fn multi_branch_override_rejects_a_conflicting_shared_tail() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = Database::init(&root.path().join("variant-tail.sqlite"))?;
        let base = catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Base".into(), color: "white".into(), start_at: 0,
            route: chess::parse_gap_pgn("1. Nf3 d5 2. g3 c5 3. Bg2")?.main,
        }, None)?;
        catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Base second branch".into(), color: "white".into(), start_at: 0,
            route: chess::parse_gap_pgn("1. Nf3 c5 2. c4 Nc6 3. Nc3")?.main,
        }, Some(&base))?;
        db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('variant',?1,'white','Fixture')", [&base])?;
        let dataset = crate::db::dataset(&db)?;
        let draft = |pgn: &str| Draft { pgn: pgn.into(), address: Address::Override {
            base: base.clone(), color: "white".into(), variant: "variant".into(), ply: 2,
        } };
        let single = prepare_edit(&db, &draft("1. Nf3 c5 2. g3 d5 3. d4"), dataset.clone(), &|| false)?;
        assert!(single.shared_reentry, "legacy single-override preview retains its shared-reentry behavior");
        let result = prepare_edit(&db, &draft("1. Nf3 c5 2. g3 d5 3. Bg2 (3. d4)"), dataset, &|| false);
        assert!(result.is_err_and(|error| error.to_string().contains("Review the shared tail in the base repertoire")));
        assert_eq!(db.query_row("SELECT count(*) FROM opening_variant_line", [], |r| r.get::<_, usize>(0))?, 0);
        Ok(())
    }

    #[test]
    fn multi_branch_variant_write_rejects_before_exceeding_the_transaction_budget() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("variant-budget.sqlite"))?;
        let route = chess::parse_gap_pgn("1. e4 e5 2. Nf3")?.main;
        let base = catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Fixture".into(), color: "white".into(), start_at: 0, route: route.clone(),
        }, None)?;
        let variant = "budget-fixture";
        db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES(?1,?2,'white','Fixture')", (variant, &base))?;
        let override_route = chess::parse_gap_pgn("1. d4")?.main;
        let position = chess::board_at(&override_route, 1)?;
        let mut lines = Vec::new();
        for opponent in position.legal_moves() {
            let mut next = position.clone();
            let opponent_uci = chess::uci(opponent);
            next.play_unchecked(opponent);
            let reply = chess::parse_move(&next, "g1f3")?;
            next.play_unchecked(reply);
            for continuation in next.legal_moves().into_iter().take(2) {
                let mut final_board = next.clone();
                let continuation_uci = chess::uci(continuation);
                final_board.play_unchecked(continuation);
                let final_reply = final_board.legal_moves().into_iter().next().context("Fixture reply")?;
                lines.push(Line { route: chess::Route { fen: route.fen.clone(),
                    moves: vec!["d2d4".into(), opponent_uci.clone(), "g1f3".into(), continuation_uci, chess::uci(final_reply)] },
                    start_at: 0, replaces: true });
            }
        }
        let (lines, _) = prepare_lines(&db, &base, "white", variant, lines, true, &|| false)?;
        assert!(lines.len() * 5 > catalog::ONLINE_WRITE_LIMIT);
        let dataset = crate::db::dataset(&db)?;
        let initial_basis = basis(&db, &base, "white", variant)?;
        let before = db.total_changes();
        let result = commit_save(&mut db, Edit {
            dataset, base: base.clone(), color: "white".into(), variant: variant.into(),
            basis: initial_basis.clone(), mutation: Mutation::WriteVariant(lines),
            command: "over-budget".into(), destination: "variant".into(), comparison: None,
            variant_name: "Fixture".into(), shared_reentry: false, addressed_positions: BTreeSet::new(), priority: None,
        }, "fixture-draft", Address::Gap { report: "fixture".into(), gap: 0 });
        assert!(result.is_err_and(|error| error.is::<catalog::OverBudget>()));
        assert!(db.total_changes() - before < catalog::ONLINE_WRITE_LIMIT as u64,
            "rolled-back writes count against the physical transaction budget");
        assert_eq!(basis(&db, &base, "white", variant)?, initial_basis);
        assert_eq!(db.query_row("SELECT count(*) FROM opening_variant_line WHERE variant=?1", [variant], |row| row.get::<_, usize>(0))?, 0);
        assert!(crate::opening_replacement::receipt(&db, "over-budget")?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn variant_removal_protects_the_saved_lead_in_at_preview_and_write_claim() -> Result<()> {
        let root = tempfile::tempdir()?;
        let database = root.path().join("variant-removal.sqlite");
        let db = Database::init(&database)?;
        let dataset = crate::db::dataset(&db)?;
        let route = |pgn| -> Result<chess::Route> { Ok(chess::parse_gap_pgn(pgn)?.main) };
        let base = catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Queen's Gambit".into(), color: "white".into(), start_at: 0,
            route: route("1. d4 d5 2. c4 e6 3. Nc3")?,
        }, None)?;
        catalog::save_opening(&db, &catalog::OpeningInput {
            name: "King's Indian".into(), color: "white".into(), start_at: 0,
            route: route("1. d4 Nf6 2. c4 g6 3. Nc3")?,
        }, Some(&base))?;
        let variant = "removal-fixture";
        db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES(?1,?2,'white','Fixture')",
            (variant, &base))?;
        let hidden = route("1. d4 d5 2. c4 e6 3. Nf3")?;
        let public = route("1. d4 Nf6 2. c4 g6 3. Nf3")?;
        for candidate in [&hidden, &public] {
            let (line, _) = opening_variants::prepare_line(&db, &base, "white", variant, Line {
                start_at: 4, route: candidate.clone(), replaces: true,
            }, &|| false)?;
            opening_variants::insert_line(&db, variant, &line)?;
        }
        let preferred = |candidate: &chess::Route| -> Result<Value> {
            let target = chess::position_id(&chess::board_at(candidate, 4)?);
            Ok(json!({"address":{"kind":"remove","base":base,"color":"white","variant":variant,
                "position":target,"dataset":dataset,"alternate":candidate.moves[4]},"pgn":""}))
        };
        let hidden_draft = preferred(&hidden)?;
        let public_draft = preferred(&public)?;
        let mut wrong_draft = hidden_draft.clone();
        wrong_draft["address"]["alternate"] = json!("b1c3");
        let prior = basis(&db, &base, "white", variant)?;
        let writer = crate::writer::Writer::start(db, None)?;
        let app = Arc::new(Runtime::new(database.clone(), writer.clone(), None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server = tokio::spawn(axum::serve(listener, router(root.path(), port, app)).into_future());
        let result = async {
            let http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(5)).build()?;
            let post = async |action: &str, input: &Value| -> Result<(StatusCode, Value)> {
                let mut body = input.clone();
                if action == "preview" && body.get("dataset").is_none() {
                    body["dataset"] = json!(dataset);
                }
                let response = http.post(format!("http://127.0.0.1:{port}/api/coverage/variants/{action}"))
                    .json(&body).send().await?;
                Ok((response.status(), response.json().await?))
            };
            let old_profile = Database::init(&root.path().join("previous-profile.sqlite"))?;
            let old_dataset = crate::db::dataset(&old_profile)?;
            assert_eq!(catalog::save_opening(&old_profile, &catalog::OpeningInput {
                name: "Queen's Gambit".into(), color: "white".into(), start_at: 0,
                route: route("1. d4 d5 2. c4 e6 3. Nc3")?,
            }, None)?, base);
            old_profile.execute("INSERT INTO opening_variant(id,base,color,name) VALUES(?1,?2,'white','Earlier profile')",
                (variant, &base))?;
            let list_url = format!("http://127.0.0.1:{port}/api/coverage/variants/{variant}");
            let missing = http.get(&list_url).send().await?;
            assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
            let crossed = http.get(&list_url).query(&[("dataset", &old_dataset)]).send().await?;
            assert_eq!(crossed.status(), StatusCode::CONFLICT, "a request from the old profile cannot read the active profile's replacement routes");
            let crossed = crossed.json::<Value>().await?;
            assert_eq!(crossed["code"], "variant_dataset_changed");
            assert!(crossed.get("replacements").is_none());
            let catalog_url = format!("http://127.0.0.1:{port}/api/coverage/variants/{base}/white");
            assert_eq!(http.get(&catalog_url).send().await?.status(), StatusCode::BAD_REQUEST);
            let crossed_catalog = http.get(&catalog_url).query(&[("dataset", &old_dataset)]).send().await?;
            assert_eq!(crossed_catalog.status(), StatusCode::CONFLICT, "a request from the old profile cannot read the active profile's variant names");
            let crossed_catalog = crossed_catalog.json::<Value>().await?;
            assert_eq!(crossed_catalog["code"], "variant_dataset_changed");
            assert!(crossed_catalog.get("variants").is_none());
            let visible_catalog = http.get(&catalog_url).query(&[("dataset", &dataset)]).send().await?
                .error_for_status()?.json::<Value>().await?;
            assert_eq!(visible_catalog["dataset"], dataset);
            assert_eq!(visible_catalog["variants"][0]["name"], "Fixture");
            let visible = http.get(&list_url).query(&[("dataset", &dataset)]).send().await?
                .error_for_status()?.json::<Value>().await?;
            assert_eq!(visible["dataset"], dataset);
            assert_eq!(visible["replacements"].as_array().unwrap().len(), 2);
            assert!(visible["replacements"].as_array().unwrap().iter().any(|row| row["alternate"] == "g1f3"));

            let mut foreign = json!({"address":{"kind":"override","base":base,"color":"white","variant":variant,"ply":4},
                "pgn":"1. d4 d5 2. c4 e6 3. Nf3"});
            let missing = http.post(format!("http://127.0.0.1:{port}/api/coverage/variants/preview"))
                .json(&foreign).send().await?;
            assert_eq!(missing.status(), StatusCode::UNPROCESSABLE_ENTITY);
            foreign["dataset"] = json!("different-dataset");
            let (status, rejection) = post("preview", &foreign).await?;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(rejection["code"], "variant_dataset_changed");
            assert!(rejection.get("variant_name").is_none());
            let (status, preview) = post("preview", &hidden_draft).await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(preview["removes"], 1);
            let save = json!({"draft":hidden_draft,"command":preview["command"],"dataset":dataset});
            let staged = serde_json::from_value::<Save>(save.clone())?;
            let draft_id = draft_identity(&staged.draft)?;
            let PreparedSave::Pending(edit) = prepare_save(&mut Database::read(&database)?, &staged, &draft_id, &|| false)? else {
                anyhow::bail!("Expected an unsettled removal");
            };
            let protected_fen = chess::fen(&chess::board_at(&hidden, 2)?);
            writer.foreground(move |db| {
                let tx = db.transaction()?;
                let route = chess::Route { fen: protected_fen, moves: vec!["c2c4".into()] };
                let puzzle = catalog::apply_authored_tactic(&tx, &catalog::prepare_tactic(catalog::TacticInput {
                    name: "Protected removal lead-in", route: &route, answers: &route.moves, source: None,
                })?, None)?;
                crate::tactic_capture::bind_solution(&tx, &puzzle)?;
                crate::study_store::issue(&tx, Some((&puzzle.id, "tactic")))?;
                tx.commit()?;
                Ok(())
            }).await?;
            let address = staged.draft.address;
            let blocked = writer.foreground(move |db| commit_save(db, edit, &draft_id, address)).await;
            assert!(matches!(blocked, Err(error) if error.is::<OpeningAnswerWithheld>()),
                "a prepared removal must check the saved lead-in at write claim");

            let denied = post("preview", &hidden_draft).await?;
            assert_eq!(denied.0, StatusCode::CONFLICT);
            assert_eq!(denied.1["code"], "opening_answer_withheld");
            assert_eq!(post("preview", &wrong_draft).await?, denied, "wrong alternate must disclose the same outcome");
            assert_eq!(post("save", &save).await?, denied);
            let db = Database::read(&database)?;
            assert_eq!(basis(&db, &base, "white", variant)?, prior);
            assert!(crate::opening_replacement::receipt(&db, save["command"].as_str().unwrap())?.is_none());

            let (status, preview) = post("preview", &public_draft).await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(preview["removes"], 1);
            let public_save = json!({"draft":public_draft,"command":preview["command"],"dataset":dataset});
            let accepted = post("save", &public_save).await?;
            assert_eq!(accepted.0, StatusCode::OK);
            assert_eq!(post("save", &public_save).await?, accepted);
            Ok(())
        }.await;
        server.abort();
        result
    }

    #[tokio::test]
    async fn http_variant_saves_are_fenced_and_replay_without_publishing_cards() -> Result<()> {
        let root = tempfile::Builder::new().prefix("tv").tempdir_in("/tmp")?;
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
        let gate = Arc::new(ComparisonGate::default());
        let (owner, engine_calls, engine) = comparison_engine(&database, Some(gate.clone())).await?;
        let app =
            Arc::new(Runtime::new(database.clone(), writer.clone(), None).with_test_engine(owner));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server =
            tokio::spawn(axum::serve(listener, router(root.path(), port, app)).into_future());
        let result = async {
            let http = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(5))
                .build()?;
            let dataset = crate::db::dataset(&Database::read(&database)?)?;
            let post = |suffix: &str, mut input: Value| {
                if suffix == "/preview" { input["dataset"] = json!(dataset); }
                http.post(format!(
                    "http://127.0.0.1:{port}/api/coverage/variants{suffix}"
                ))
                .json(&input)
                .send()
            };
            use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
            writer.foreground(|db| {
                db.flush_prepared_statement_cache();
                db.authorizer(Some(|context: AuthContext<'_>| match context.action {
                    AuthAction::Read { table_name: "coverage_revision" | "opening_line_revision", .. } =>
                        Authorization::Deny,
                    _ => Authorization::Allow,
                }));
                Ok(())
            }).await?;
            let create = json!({"dataset":dataset,"name":"Ruy Lopez","base":base,"color":"white"});
            let created = post("", create.clone()).await?;
            assert_eq!(created.status(), StatusCode::OK, "Create required a base revision read");
            let variant = created.json::<Value>().await?;
            assert_eq!(variant["dataset"], dataset);
            assert_eq!(variant["revision"], 0);
            assert_eq!(post("", create.clone()).await?.error_for_status()?.json::<Value>().await?, variant);
            writer.foreground(|db| {
                db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
                Ok(())
            }).await?;
            let draft = json!({"address":{"kind":"override","base":base,"color":"white",
                "variant":variant["id"],"ply":4},"pgn":"1. e4 e5 2. Nf3 Nc6 3. Bb5"});
            let compare_draft = draft.clone();
            let variant_id = variant["id"].as_str().unwrap();
            let comparison = Reader::VariantCompare.slot().try_acquire()?;
            assert_eq!(
                post("/compare", json!({"draft":draft,"command":"not-admitted","dataset":dataset}))
                    .await?.status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
            let browse = |address: String| {
                http.get(format!("http://127.0.0.1:{port}/api/coverage/variants/{address}"))
                    .query(&[("dataset", &dataset)]).send()
            };
            let (preview, variants, replacements) = tokio::try_join!(
                post("/preview", draft.clone()),
                browse(format!("{base}/white")),
                browse(variant_id.to_owned())
            )?;
            let preview = preview.error_for_status()?.json::<Value>().await?;
            let variants = variants.error_for_status()?.json::<Value>().await?;
            let replacements = replacements.error_for_status()?.json::<Value>().await?;
            assert_eq!(variants["dataset"], dataset, "variant list must identify its dataset");
            assert_eq!(variants["variants"][0]["id"], variant["id"]);
            assert_eq!(replacements["replacements"], json!([]));
            drop(comparison);
            assert_eq!(preview["moves"], json!(["Bc4", "Bb5"]));
            let command = json!({"command":preview["command"],"draft":draft,"dataset":preview["dataset"]});
            let compared = post("/compare", command.clone())
                .await?.error_for_status()?.json::<Value>().await?;
            assert_eq!(compared["evaluation"]["status"], "busy");
            assert_eq!(compared["command"], command["command"]);
            assert_eq!(compared["dataset"], command["dataset"]);
            assert_eq!(engine_calls.load(Ordering::SeqCst), 1);
            let intent = serde_json::from_value::<Save>(command.clone())?;
            let draft_id = draft_identity(&intent.draft)?;
            let PreparedSave::Pending(edit) = prepare_save(
                &mut Database::read(&database)?,
                &intent,
                &draft_id,
                &|| false,
            )? else {
                anyhow::bail!("Expected an unaccepted edit for the original dataset");
            };
            let mut abandoned_draft = compare_draft.clone();
            abandoned_draft["pgn"] = json!("1. e4 e5 2. Nf3 Nc6 3. d3");
            let abandoned_preview = post("/preview", abandoned_draft.clone())
                .await?.error_for_status()?.json::<Value>().await?;
            let abandoned = json!({
                "draft": abandoned_draft, "command": abandoned_preview["command"], "dataset": dataset,
            });
            let uncommitted = serde_json::from_value::<Save>(abandoned.clone())?;
            let abandoned_id = draft_identity(&uncommitted.draft)?;
            let PreparedSave::Pending(in_flight) = prepare_save(
                &mut Database::read(&database)?, &uncommitted, &abandoned_id, &|| false,
            )? else {
                anyhow::bail!("Expected a competing staged save for the same current basis");
            };
            let abandon = json!({"discard": abandoned.clone()});
            assert!(serde_json::from_value::<Save>(abandon.clone()).is_err(),
                    "the predecessor Save envelope must reject a discard");
            let discarded = post("/save", abandon.clone())
                .await?.error_for_status()?.json::<Value>().await?;
            assert_eq!(discarded["discarded"], true);
            for field in ["dataset", "address", "draft", "command"] {
                assert_eq!(discarded[field], abandoned_preview[field]);
            }
            let later_save = writer.foreground(move |db| {
                commit_save(db, in_flight, &abandoned_id, uncommitted.draft.address)
            }).await?;
            assert_eq!(later_save, discarded, "a preprepared save cannot commit after discard");
            assert!(crate::opening_replacement::receipt(
                &Database::read(&database)?, discarded["command"].as_str().unwrap()
            )?.is_none(), "legacy successful-receipt lookup must not return a discard");
            assert_eq!(post("/save", abandon).await?.error_for_status()?.json::<Value>().await?, discarded);
            assert_eq!(post("/save", abandoned).await?.error_for_status()?.json::<Value>().await?, discarded);
            let optional_reads = crate::optional_read::hold_optional_projections(&database).await?;
            let accepted = post("/save", command.clone())
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            assert_eq!(accepted["destination"], "variant");
            assert_eq!(post("/save", command.clone()).await?.error_for_status()?.json::<Value>().await?, accepted);
            drop(optional_reads);
            let after_acceptance = json!({"discard": command.clone()});
            assert_eq!(post("/save", after_acceptance).await?.error_for_status()?.json::<Value>().await?,
                       accepted, "discard must recover acceptance if the save won");
            let other_path = root.path().join("other-dataset.sqlite");
            let other_db = Database::init(&other_path)?;
            let other_dataset = crate::db::dataset(&other_db)?;
            assert_ne!(other_dataset, accepted["dataset"]);
            let other_opening = catalog::OpeningInput {
                name: "Italian".into(), color: "white".into(), start_at: 0,
                route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bc4")?.main
            };
            assert_eq!(catalog::save_opening(&other_db, &other_opening, None)?, base);
            // Another dataset can hold a copied receipt. The dataset fence
            // must precede receipt recovery as well as edit validation.
            let accepted_id = accepted["command"].as_str().unwrap();
            crate::opening_replacement::record_receipt(&other_db, accepted_id, &accepted)?;
            let other_writer = crate::writer::Writer::start(other_db, None)?;
            let (other_owner, other_engine_calls, other_engine) = comparison_engine(&other_path, None).await?;
            let other_app = Arc::new(Runtime::new(other_path.clone(), other_writer.clone(), None)
                .with_test_engine(other_owner));
            let other_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let other_port = other_listener.local_addr()?.port();
            let other_server = tokio::spawn(
                axum::serve(other_listener, router(root.path(), other_port, other_app)).into_future()
            );
            let mismatch = async {
                let reply = http.post(format!("http://127.0.0.1:{other_port}/api/coverage/variants/save"))
                    .json(&command).send().await?;
                Ok::<_, reqwest::Error>((reply.status(), reply.json::<Value>().await?))
            }.await;
            let wrong_create = async {
                let reply = http.post(format!("http://127.0.0.1:{other_port}/api/coverage/variants"))
                    .json(&create).send().await?;
                Ok::<_, reqwest::Error>((reply.status(), reply.json::<Value>().await?))
            }.await;
            let wrong_compare = http.post(format!("http://127.0.0.1:{other_port}/api/coverage/variants/compare"))
                .json(&command).send().await;
            let other_variants = http.get(format!("http://127.0.0.1:{other_port}/api/coverage/variants/{base}/white"))
                .query(&[("dataset", &other_dataset)]).send().await;
            other_server.abort();
            other_engine.abort();
            let other_variants = other_variants?.error_for_status()?.json::<Value>().await?;
            assert_eq!(other_variants["dataset"], other_dataset);
            assert_ne!(other_variants["dataset"], variants["dataset"]);
            assert_eq!(other_variants["variants"], json!([]));
            let wrong_compare = wrong_compare?;
            assert_eq!(wrong_compare.status(), StatusCode::CONFLICT);
            assert_eq!(wrong_compare.json::<Value>().await?["code"], "variant_dataset_changed");
            assert_eq!(other_engine_calls.load(Ordering::SeqCst), 0);
            let (create_status, create_mismatch) = wrong_create?;
            assert_eq!(create_status, StatusCode::CONFLICT, "variant creation crossed datasets");
            assert_eq!(create_mismatch["code"], "variant_dataset_changed");
            assert_eq!(Database::read(&other_path)?.query_row(
                "SELECT COUNT(*) FROM opening_variant", [], |row| row.get::<_, usize>(0)
            )?, 0);
            let (status, mismatch) = mismatch?;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(mismatch["code"], "variant_dataset_changed");
            let wrong_writer = other_writer
                .foreground(move |db| commit_save(db, edit, &draft_id, intent.draft.address))
                .await
                .unwrap_err();
            assert!(wrong_writer.is::<DatasetChanged>());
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
                post("/save", json!({"draft":fill,"command":preview["command"],"dataset":preview["dataset"]}))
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
                json!({"draft":shared,"command":preview["command"],"dataset":preview["dataset"]}),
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
            let envelope = json!({"draft":fill,"command":preview["command"],"dataset":preview["dataset"]});
            let duplicate = serde_json::from_value::<Save>(envelope.clone())?;
            let draft_id = draft_identity(&duplicate.draft)?;
            let preparing_draft = draft_id.clone();
            let address = duplicate.draft.address.clone();
            let duplicate_database = database.clone();
            let (paused_tx, paused_rx) = tokio::sync::oneshot::channel();
            let (resume_tx, resume_rx) = std::sync::mpsc::channel();
            let racing = tokio::task::spawn_blocking(move || -> Result<PreparedSave> {
                let mut reader = Database::read(&duplicate_database)?;
                let mut paused_tx = Some(paused_tx);
                reader.authorizer(Some(move |context: AuthContext<'_>| {
                    if matches!(context.action, AuthAction::Read { table_name: "coverage_report", .. }) {
                        if let Some(paused_tx) = paused_tx.take() {
                            if paused_tx.send(()).is_err()
                                || resume_rx.recv_timeout(std::time::Duration::from_secs(5)).is_err()
                            {
                                return Authorization::Deny;
                            }
                        }
                    }
                    Authorization::Allow
                }));
                prepare_save(&mut reader, &duplicate, &preparing_draft, &|| false)
            });
            // The duplicate has missed the receipt and is about to read its
            // report. Commit the same command through the mounted HTTP router.
            tokio::time::timeout(std::time::Duration::from_secs(5), paused_rx).await??;
            let optional_slot = crate::optional_read::Reader::Coverage.slot().try_acquire()?;
            let first = post("/save", envelope.clone()).await;
            resume_tx.send(())?;
            let fill = first?.error_for_status()?.json::<Value>().await?;
            let PreparedSave::Pending(edit) = racing.await?? else {
                anyhow::bail!("Expected the duplicate's pinned preparation snapshot");
            };
            let recovered = writer.foreground(move |db| commit_save(db, edit, &draft_id, address)).await?;
            assert_eq!(recovered, fill);
            assert_eq!(
                post("/save", envelope).await?.error_for_status()?.json::<Value>().await?,
                fill
            );
            drop(optional_slot);
            for field in ["dataset", "address", "draft", "command", "destination"] {
                assert_eq!(fill[field], preview[field], "accepted {field} must match preview");
                assert!(!fill[field].is_null());
            }
            assert_eq!(fill["destination"], "variant");
            assert_eq!(basis(&db, &base, "white", id)?.variant, 2);
            assert_eq!(count(&db)?, cards_after_shared);
            let italian = catalog::authored_reply_position(
                &db, &base, "white",
                &chess::position_id(&chess::board_at(&chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6")?.main, 4)?),
            )?.unwrap();
            assert_eq!(italian.movement, "f1c4");
            let replacements = browse(id.to_owned()).await?.error_for_status()?.json::<Value>().await?;
            let row = &replacements["replacements"][0];
            assert_eq!(row["movement"], "Bb5");
            assert_eq!(row["alternate"], "f1b5");
            assert_eq!(replacements["dataset"], dataset);
            let removed_draft = json!({"address":{"kind":"remove","base":base,"color":"white","variant":id,
                "position":row["position"],"dataset":replacements["dataset"],"alternate":row["alternate"]},"pgn":""});
            let mut wrong_dataset = removed_draft.clone();
            wrong_dataset["address"]["dataset"] = json!(other_dataset);
            let wrong_preview = post("/preview", wrong_dataset.clone()).await?;
            assert_eq!(wrong_preview.status(), StatusCode::CONFLICT, "removal preview used another dataset's row");
            assert_eq!(wrong_preview.json::<Value>().await?["code"], "variant_dataset_changed");
            let wrong_command = super::command(
                &dataset, &serde_json::from_value(wrong_dataset.clone())?, &basis(&db, &base, "white", id)?
            )?;
            let wrong_save = post("/save", json!({"draft":wrong_dataset,"command":wrong_command,"dataset":dataset})).await?;
            assert_eq!(wrong_save.status(), StatusCode::CONFLICT);
            assert_eq!(wrong_save.json::<Value>().await?["code"], "variant_dataset_changed");
            let preview = post("/preview", removed_draft.clone()).await?.error_for_status()?.json::<Value>().await?;
            assert_eq!(preview["address"], removed_draft["address"]);
            assert_eq!(preview["removes"], 2);
            post("/save", json!({"draft":removed_draft,"command":preview["command"],"dataset":preview["dataset"]})).await?.error_for_status()?;
            assert_eq!(basis(&db, &base, "white", id)?.variant, 3);
            assert_eq!(count(&db)?, cards_after_shared);
            let opening = |pgn| -> Result<catalog::OpeningInput> {
                Ok(catalog::OpeningInput {
                    name: "Shared ownership regression".into(), color: "white".into(), start_at: 0,
                    route: chess::parse_gap_pgn(pgn)?.main,
                })
            };
            let shared_base = catalog::save_opening(&db, &opening("1. Nf3 d5")?, None)?;
            catalog::save_opening(&db, &opening("1. Nf3 c5 2. c4")?, Some(&shared_base))?;
            catalog::save_opening(&db, &opening("1. Nf3 Nf6 2. g3 d5 3. Bg2 c5")?, Some(&shared_base))?;
            let variant = post("", json!({
                "dataset":dataset,"name":"Local endpoint","base":shared_base,"color":"white"
            })).await?.error_for_status()?.json::<Value>().await?;
            let variant_id = variant["id"].as_str().unwrap();
            opening_variants::insert_line(&db, variant_id, &Line {
                route: chess::parse_gap_pgn("1. Nf3 c5 2. g3 d5")?.main, start_at: 2, replaces: true,
            })?;
            db.execute("DELETE FROM coverage_gap_page", [])?;
            db.execute("DELETE FROM coverage_view", [])?;
            seed_gap(&db, "shared-crossing", &shared_base, variant_id, "1. Nf3 d5", false)?;

            let crossing_pgn = "1. Nf3 d5 2. g3 c5 3. Bg2 Nf6";
            let crossing = chess::parse_gap_pgn(crossing_pgn)?.main;
            // The last position has rejoined shared coverage. Its ownership
            // must not mask the local learner reply earlier in the paste.
            let book = resolve(&db, &shared_base, "white", variant_id, &|| false)?;
            assert!(matches!(book.scope(&crossing, "white")?, Scope::Shared(_)));
            let crossed_position = chess::position_id(&chess::board_at(&crossing, 4)?);
            assert!(!book.replies.contains_key(&crossed_position));
            let prior_basis = basis(&db, &shared_base, "white", variant_id)?;
            let draft = json!({"address":{"kind":"gap","report":"shared-crossing","gap":0},"pgn":crossing_pgn});
            let exact = super::command(&dataset, &serde_json::from_value(draft.clone())?, &prior_basis)?;
            let rejected_preview = post("/preview", draft.clone()).await?;
            assert!(
                !rejected_preview.status().is_success(),
                "shared preview accepted the variant-local reply before later shared re-entry"
            );
            assert_eq!(
                rejected_preview.json::<Value>().await?["error"],
                "This continuation enters the variant. Save the shared segment first."
            );
            let rejected_save = post("/save", json!({"dataset":dataset,"command":exact,"draft":draft})).await?;
            assert!(!rejected_save.status().is_success());
            assert_eq!(
                rejected_save.json::<Value>().await?["error"],
                "This continuation enters the variant. Save the shared segment first."
            );
            assert_eq!(basis(&db, &shared_base, "white", variant_id)?, prior_basis);
            assert!(
                catalog::current_opening_reply(&db, &shared_base, &crossed_position)?.is_none()
            );
            let trimmed = json!({"address":{"kind":"gap","report":"shared-crossing","gap":0},"pgn":"1. Nf3 d5 2. g3"});
            let preview = post("/preview", trimmed.clone()).await?.error_for_status()?.json::<Value>().await?;
            assert_eq!(preview["destination"], "base");
            let saved = post("/save", json!({
                "dataset":dataset,"draft":trimmed,"command":preview["command"]
            })).await?.error_for_status()?.json::<Value>().await?;
            assert_eq!(saved["destination"], "base");

            let preview = post("/preview", compare_draft.clone()).await?.error_for_status()?.json::<Value>().await?;
            assert_eq!(preview["moves"], json!(["Bc4", "Bb5"]));
            let expected = json!({"draft":compare_draft,"command":preview["command"],"dataset":preview["dataset"]});
            let changed = catalog::prepare_opening(&opening("1. e4 e5 2. Nf3 Nc6 3. Be2")?)?;
            let reply_position = changed.cards.last().context("Missing replacement reply")?.position.clone();
            let edit_base = base.clone();
            writer.foreground(move |db| {
                let tx = db.transaction()?;
                let choices = [(reply_position, "f1e2".into())].into();
                let plan = crate::opening_replacement::plan(&tx, &edit_base, "white", &choices, &[changed])?;
                crate::db::interactive::opening_authoring::apply_replacement(&tx, &edit_base, &plan)?;
                tx.commit()?;
                Ok(())
            }).await?;

            let stale = post("/compare", expected).await?;
            assert_eq!(stale.status(), StatusCode::CONFLICT, "comparison dispatched after the base reply changed");
            assert_eq!(stale.json::<Value>().await?["code"], "stale_gap");
            assert_eq!(engine_calls.load(Ordering::SeqCst), 1);
            let current = post("/preview", compare_draft.clone()).await?.error_for_status()?.json::<Value>().await?;
            assert_eq!(current["moves"], json!(["Be2", "Bb5"]));
            let fresh = post("/compare", json!({
                "draft":compare_draft,"command":current["command"],"dataset":current["dataset"]
            })).await?.error_for_status()?.json::<Value>().await?;
            assert_eq!(fresh["evaluation"]["status"], "busy");
            assert_eq!(fresh["command"], current["command"]);
            assert_eq!(engine_calls.load(Ordering::SeqCst), 2);

            let mut replacement = compare_draft.clone();
            replacement["pgn"] = json!("1. e4 e5 2. Nf3 Nc6 3. d4");
            let next = post("/preview", replacement.clone()).await?.error_for_status()?.json::<Value>().await?;
            post("/save", json!({"draft":replacement,"command":next["command"],"dataset":next["dataset"]}))
                .await?.error_for_status()?;
            let stale = post("/preview", removed_draft.clone()).await?;
            assert_eq!(stale.status(), StatusCode::CONFLICT, "removal preview substituted the current alternate");
            assert_eq!(stale.json::<Value>().await?["code"], "stale_gap");
            let new_basis = basis(&db, &base, "white", id)?;
            let stale_command = super::command(&dataset, &serde_json::from_value(removed_draft.clone())?, &new_basis)?;
            let stale_save = post("/save", json!({"draft":removed_draft,"command":stale_command,"dataset":dataset})).await?;
            assert_eq!(stale_save.status(), StatusCode::CONFLICT);
            assert_eq!(stale_save.json::<Value>().await?["code"], "stale_gap");
            assert_eq!(basis(&db, &base, "white", id)?, new_basis);
            let replacement = browse(id.into()).await?.error_for_status()?.json::<Value>().await?;
            assert_eq!(replacement["replacements"][0]["alternate"], "d2d4");

            let mut public = compare_draft.clone();
            public["pgn"] = json!("1. e4 e5 2. Nf3 d6 3. c3 c5 4. d4");
            let public_preview = post("/preview", public.clone()).await?.error_for_status()?.json::<Value>().await?;
            post("/save", json!({"draft":public,"command":public_preview["command"],"dataset":dataset}))
                .await?.error_for_status()?;
            let mut alternate = compare_draft;
            alternate["pgn"] = json!("1. e4 e5 2. Nf3 Nc6 3. d4");
            let addressed = serde_json::from_value::<Draft>(alternate.clone())?;
            let observed = basis(&db, &base, "white", id)?;
            let envelope = json!({"draft":alternate,"command":super::command(&dataset,&addressed,&observed)?,
                "dataset":dataset});
            let staged = serde_json::from_value::<Save>(envelope.clone())?;
            let draft_id = draft_identity(&staged.draft)?;
            let PreparedSave::Pending(staged_edit) = prepare_save(
                &mut Database::read(&database)?, &staged, &draft_id, &|| false,
            )? else {
                anyhow::bail!("Expected a fresh variant save preparation");
            };
            let position = chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6")?.main;
            let board = chess::board_at(&position, position.moves.len())?;
            let protected_route = chess::Route { fen: chess::fen(&board), moves: vec!["f1e2".into()] };
            for (report, lead) in [
                ("protected-variant", "1. e4 e5 2. Nf3 Nc6 3. d4 a6"),
                ("protected-decision", "1. e4 e5 2. Nf3 Nc6"),
            ] {
                db.execute("DELETE FROM coverage_gap_page", [])?;
                db.execute("DELETE FROM coverage_view", [])?;
                seed_gap(&db, report, &base, id, lead, true)?;
            }
            let occupied = async {
                tokio::time::timeout(std::time::Duration::from_secs(2), gate.started.notified()).await?;
                let result = writer.foreground(move |db| {
                    let tx = db.transaction()?;
                    let puzzle = catalog::apply_authored_tactic(&tx, &catalog::prepare_tactic(catalog::TacticInput {
                        name: "Variant disclosure fixture", route: &protected_route,
                        answers: &protected_route.moves, source: None,
                    })?, None)?;
                    crate::tactic_capture::bind_solution(&tx, &puzzle)?;
                    crate::study_store::issue(&tx, Some((&puzzle.id, "tactic")))?;
                    tx.commit()?;
                    Ok(())
                }).await;
                gate.release.notify_one();
                result
            };
            gate.hold.store(true, Ordering::SeqCst);
            let (late, activated) = tokio::join!(post("/compare", envelope.clone()), occupied);
            activated?;
            let late = late?;
            assert_eq!(late.status(), StatusCode::CONFLICT);
            let withheld = late.json::<Value>().await?;
            assert_eq!(withheld["code"], "opening_answer_withheld");
            assert_eq!(engine_calls.load(Ordering::SeqCst), 3);

            let protected = browse(id.into()).await?.error_for_status()?.json::<Value>().await?;
            assert_eq!(protected["withheld"], true);
            let remaining = protected["replacements"].as_array().unwrap();
            assert_eq!(remaining.len(), 1);
            assert_eq!(remaining[0]["alternate"], "c2c3", "an unrelated override stays available");
            assert_eq!(remaining[0]["route"]["moves"], json!(["e2e4", "e7e5", "g1f3", "d7d6", "c2c3"]));
            let still_public = post("/preview", public).await?.error_for_status()?.json::<Value>().await?;
            assert_eq!(still_public["moves"], json!(["d4", "c3"]));
            let mut matching = alternate.clone();
            matching["pgn"] = json!("1. e4 e5 2. Nf3 Nc6 3. Be2");
            for draft in [
                matching,
                alternate,
                json!({"address":{"kind":"gap","report":"protected-variant","gap":0},
                    "pgn":"1. e4 e5 2. Nf3 Nc6 3. d4 a6 4. Nc3"}),
                json!({"address":{"kind":"gap","report":"protected-decision","gap":0},
                    "pgn":"1. e4 e5 2. Nf3 d6 3. c3"}),
            ] {
                let preview = post("/preview", draft.clone()).await?;
                assert_eq!(preview.status(), StatusCode::CONFLICT);
                assert_eq!(preview.json::<Value>().await?, withheld);
                if draft["address"]["kind"] == "override" {
                    let current = serde_json::from_value::<Draft>(draft.clone())?;
                    let command = super::command(&dataset, &current, &observed)?;
                    for operation in ["/compare", "/save"] {
                        let reply = post(operation, json!({"draft":draft,"command":command,"dataset":dataset})).await?;
                        assert_eq!(reply.status(), StatusCode::CONFLICT);
                        assert_eq!(reply.json::<Value>().await?, withheld);
                    }
                }
            }
            assert_eq!(engine_calls.load(Ordering::SeqCst), 3, "an active blind exercise starts no follow-up engine work");
            let staged_address = staged.draft.address;
            let blocked = writer.foreground(move |db| commit_save(db, staged_edit, &draft_id, staged_address))
                .await.unwrap_err();
            assert!(blocked.is::<OpeningAnswerWithheld>());
            assert_eq!(basis(&db, &base, "white", id)?, observed, "no withheld candidate wrote content");
            let accepted_replay = json!({"draft":{"address":accepted["address"],"pgn":"1. e4 e5 2. Nf3 Nc6 3. Bb5"},
                "command":accepted["command"],"dataset":dataset});
            assert_eq!(post("/save", accepted_replay).await?.error_for_status()?.json::<Value>().await?, accepted);
            Ok(())
        }
        .await;
        server.abort();
        engine.abort();
        result
    }
}
