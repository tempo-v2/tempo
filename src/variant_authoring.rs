//! Application workflow for previewing and saving variant and shared gap edits.
mod publication;
use crate::http_result::ApiError;
use crate::{
    catalog, chess,
    db::interactive::opening_authoring,
    opening_variants::{
        self, Basis, DatasetChanged, Line, Scope, UnownedScope, basis,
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
    let game = chess::parse_gap_pgn(&draft.pgn)?;
    let mut routes = vec![game.main];
    routes.extend(game.variations);
    let route = &routes[0];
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
        ensure!(route.moves.len() > start_at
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

async fn prepare_preview(
    database: std::path::PathBuf,
    admission: optional_read::Admission,
    draft: Draft,
    expected_dataset: String,
) -> Result<Edit> {
    admission.project(database, optional_read::VM_BUDGET, move |db, stopped| {
        let tx = db.transaction()?;
        let dataset = crate::db::dataset(&tx)?;
        ensure!(dataset == expected_dataset, DatasetChanged);
        draft.address.check_dataset(&dataset)?;
        prepare_edit(&tx, &draft, dataset, stopped)
    }, |value, _, _| Ok(value))
    .await
}

pub async fn preview(
    database: std::path::PathBuf,
    admission: optional_read::Admission,
    input: Preview,
) -> crate::http_result::ApiResult {
    let Preview { draft, dataset } = input;
    let draft_id = draft_identity(&draft).map_err(ApiError)?;
    let address = draft.address.clone();
    let edit = prepare_preview(database, admission, draft, dataset).await.map_err(ApiError)?;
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

// Wire output can extend past the proposed override. Authorize every
// pre-move board that will actually be delivered, not the final position.
fn comparison_positions(
    fen: &str,
    moves: &[String; 2],
    result: &crate::tactic_worker_protocol::ReplyComparison,
    addressed: &mut BTreeSet<String>,
) -> Result<()> {
    use crate::tactic_worker_protocol as wire;
    let wire::ReplyComparison::Evaluated { lines, best, depth, .. } = result else {
        return Ok(());
    };
    ensure!(*depth == wire::REPLY_COMPARISON_DEPTH && lines.len() == moves.len(), Unavailable);
    let board = chess::position(fen)?;
    chess::parse_move(&board, &best.first_move)?;
    for movement in moves {
        let line = lines.iter().find(|line| &line.first_move == movement).ok_or(Unavailable)?;
        ensure!(line.variation.first() == Some(movement)
            && line.variation.len() <= wire::REPLY_COMPARISON_PLIES, Unavailable);
        let route = chess::Route { fen: fen.into(), moves: line.variation.clone() };
        chess::visit_route(&route, |_, board, _| {
            addressed.insert(chess::position_id(board));
            Ok(())
        })?;
    }
    Ok(())
}

pub async fn compare(
    database: std::path::PathBuf,
    opening_engine: Option<crate::opening_engine::Endpoint>,
    admission: optional_read::Admission,
    received: std::time::Instant,
    input: Compare,
) -> crate::http_result::ApiResult {
    let deadline = tokio::time::Instant::from_std(received) + std::time::Duration::from_millis(5500);
    let edit = admission.project(database.clone(), optional_read::VM_BUDGET, move |db, stopped| {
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
    }, |value, _, _| Ok(value))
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
        fen.clone(),
        moves.clone(),
        deadline.min(tokio::time::Instant::now() + std::time::Duration::from_secs(5)),
    )
    .await;
    let Edit {
        dataset, base, color, variant, basis: observed, command, mut addressed_positions, ..
    } = edit;
    comparison_positions(&fen, &moves, &result, &mut addressed_positions)
        .map_err(|_| ApiError(Unavailable.into()))?;
    let returned_dataset = dataset.clone();
    // The second snapshot gets at most one read budget and can never
    // extend the original comparison lifetime, including HTTP intake.
    optional_read::project_before(
        Reader::VariantCompare,
        database,
        deadline.into_std().min(Reader::VariantCompare.deadline()),
        optional_read::VM_BUDGET,
        move |db, _| {
            let tx = db.transaction()?;
            ensure!(crate::db::dataset(&tx)? == dataset, DatasetChanged);
            check_disclosure(&tx, &addressed_positions)?;
            ensure!(basis(&tx, &base, &color, &variant)? == observed, catalog::Stale);
            Ok(())
        },
        |value, _, _| Ok(value),
    )
    .await
    .map_err(ApiError)?;
    Ok(axum::Json(serde_json::json!({
        "evaluation":result,"notation":notation,"command":command,"dataset":returned_dataset
    })))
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
    enum Delivery { Ready(PreparedSave), Local(publication::Batch) }
    let prepared =
        crate::optional_read::read_value(Reader::VariantSave, database, move |db, stopped| {
            match prepare_save(db,&input,&preparing_draft,stopped)? {
                PreparedSave::Pending(edit) if matches!(edit.mutation,Mutation::WriteVariant(_)|Mutation::ArchiveVariant(_)) =>
                    Ok(Delivery::Local(publication::Batch::new(edit,preparing_draft,input.draft.address,stopped)?)),
                other => Ok(Delivery::Ready(other)),
            }
        })
        .await
        .map_err(ApiError)?;
    let mut edit = match prepared {
        Delivery::Ready(PreparedSave::Settled(reply)) => return Ok(axum::Json(reply)),
        Delivery::Ready(PreparedSave::Pending(edit)) => edit,
        Delivery::Local(batch) => return publication::publish(writer,batch).await.map(axum::Json).map_err(ApiError),
    };
    if let Mutation::WriteBase(plans)=&mut edit.mutation {
        let deadline=std::time::Instant::now()+std::time::Duration::from_secs(10);
        let pending=opening_authoring::Publisher(writer.clone()).stage_shared(
            edit.dataset.clone(),edit.base.clone(),std::mem::take(plans),
            edit.addressed_positions.iter().cloned().collect(),None,deadline,
        ).await.map_err(ApiError)?;
        return writer.foreground_until(deadline,move|db|{
            let tx=db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            if let Some(prior)=check_save(&tx,&edit,&draft_id)?{return Ok(prior);}
            let before=tx.total_changes();
            pending.publish(&tx)?;
            let reply=record_save(&tx,&edit,&draft_id,&address)?;
            catalog::check_opening_write_budget(&tx,before)?;
            tx.commit()?;
            Ok(reply)
        }).await.map(axum::Json).map_err(ApiError);
    }
    unreachable!("local publications were prepared in the read worker")
}

fn check_save(tx:&Connection,edit:&Edit,draft_id:&str)->Result<Option<serde_json::Value>> {
    ensure!(crate::db::dataset(tx)? == edit.dataset, DatasetChanged);
    if let Some(prior) = settled_save(tx, &edit.dataset, &edit.command, draft_id)? {
        return Ok(Some(prior));
    }
    if let Some((basis, incomplete_proof)) = &edit.priority {
        basis.recheck(tx)?;
        crate::coverage::priority::check_destination(tx, &edit.base, &edit.color)?;
        ensure!(!incomplete_proof || withheld_opening_positions(tx)?.is_empty(), OpeningAnswerWithheld);
    }
    check_disclosure(tx, &edit.addressed_positions)?;
    ensure!(
        basis(tx, &edit.base, &edit.color, &edit.variant)? == edit.basis,
        catalog::Stale
    );
    Ok(None)
}

fn record_save(tx:&Connection,edit:&Edit,draft_id:&str,address:&Address)->Result<serde_json::Value>{
    let reply = serde_json::json!({
        "command":edit.command, "destination":edit.destination, "draft":draft_id,
        "dataset":edit.dataset, "address":address,
    });
    crate::opening_replacement::record_receipt(tx, &edit.command, &reply)?;
    Ok(reply)
}

// Controlled negative for the former inline transaction and stale-authority probes.
#[cfg(test)]
fn commit_save(
    db: &mut Connection,
    edit: Edit,
    draft_id: &str,
    address: Address,
) -> Result<serde_json::Value> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if let Some(prior)=check_save(&tx,&edit,draft_id)?{return Ok(prior);}
    let before = tx.total_changes();
    // Reserve the command receipt and share one budget across every branch.
    let remaining = || catalog::ONLINE_WRITE_LIMIT.saturating_sub(1 + (tx.total_changes() - before) as usize);
    match &edit.mutation {
        Mutation::WriteBase(plans) => {
            for plan in plans {
                opening_authoring::apply_line(&tx, &plan, Some(&edit.base), Some(remaining()))?;
            }
        }
        Mutation::WriteVariant(lines) => {
            for line in lines { opening_variants::insert_line_bounded(&tx, &edit.variant, &line, remaining())?; }
        }
        Mutation::ArchiveVariant(lines) => {
            ensure!(lines.len() + 3 <= remaining(), catalog::OverBudget);
            opening_variants::archive_lines(&tx, &edit.variant, &lines)?
        }
    }
    let reply=record_save(&tx,&edit,draft_id,&address)?;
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
mod tests;
