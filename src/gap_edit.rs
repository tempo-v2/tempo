use crate::catalog::Stale;
use crate::db::interactive::opening_authoring;
use crate::opening_replacement::receipt;
use crate::http_result::{ApiError, ApiResult};
use crate::{
    db::Database, catalog, chess, coverage, gap_pgn, opening_replacement, writer,
};
use anyhow::{Context, Result, ensure};
use axum::Json;
#[cfg(test)]
use axum::extract::State;
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

// Charge the confirmed replacement, all incoming variations and the receipt
// to the same transaction budget.
const GAP_REPLACEMENT_WRITE_LIMIT: usize = 256;

struct Disclosure {
    withheld: Vec<String>,
    exposed: HashSet<String>,
    incomplete_priority_proof: bool,
}

impl Disclosure {
    fn new(withheld: Vec<String>) -> Self {
        Self { withheld, exposed: HashSet::new(), incomplete_priority_proof: false }
    }

    fn position(&mut self, position: String) -> Result<()> {
        ensure!(
            !self.withheld.contains(&position),
            crate::study_disclosure::OpeningAnswerWithheld,
        );
        self.exposed.insert(position);
        Ok(())
    }

    fn route(&mut self, route: &chess::Route, stopped: &dyn Fn() -> bool) -> Result<()> {
        chess::visit_route(route, |_, board, _| {
            ensure!(!stopped(), writer::Unavailable);
            self.position(chess::position_id(board))
        })
    }

    fn replacement(
        &mut self,
        replacement: &opening_replacement::Replacement,
        stopped: &dyn Fn() -> bool,
    ) -> Result<()> {
        for line in &replacement.impact {
            self.route(&line.before_route, stopped)?;
            if let Some(route) = &line.after_route {
                self.route(route, stopped)?;
            }
        }
        Ok(())
    }

    fn recheck(&self, current: &[String]) -> Result<()> {
        ensure!(
            (current.is_empty() || !self.incomplete_priority_proof)
                && !current.iter().any(|position| self.exposed.contains(position)),
            crate::study_disclosure::OpeningAnswerWithheld,
        );
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Draft {
    report: String,
    gap: usize,
    pgn: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    anchor: Option<DraftAnchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    priority_repertoire: Option<String>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DraftAnchor {
    RecordedLeadIn,
}

struct Edit {
    dataset: String,
    repertoire: String,
    revision: i64,
    revalidated_scope: bool,
    priority_line_revision: Option<i64>,
    priority_basis: Option<coverage::priority::AuthoringBasis>,
    command: String,
    plans: Vec<catalog::OpeningPlan>,
    batched: bool,
    has_conflicts: bool,
    preview: Value,
    anchor: String,
    recorded_moves: Option<Vec<String>>,
    conflicts: BTreeMap<String, Conflict>,
}

struct GapPgnInput<'a> {
    bytes: &'a [u8],
    stopped: &'a dyn Fn() -> bool,
}

impl std::io::Read for GapPgnInput<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if (self.stopped)() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        std::io::Read::read(&mut self.bytes, buffer)
    }
}

fn build(c: &Connection, draft: Draft) -> Result<Edit> {
    build_until(c, draft, &|| false)
}

fn build_until(c: &Connection, draft: Draft, stopped: &dyn Fn() -> bool) -> Result<Edit> {
    build_save(c, draft, stopped, None)
}

fn save_id(draft: &Draft) -> Result<String> {
    Ok(chess::id(&["gap-save-v1", &serde_json::to_string(draft)?]))
}

fn build_save(
    c: &Connection,
    draft: Draft,
    stopped: &dyn Fn() -> bool,
    disclosure: Option<&mut Disclosure>,
) -> Result<Edit> {
    let command = save_id(&draft)?;
    let priority = draft.priority_repertoire.is_some();
    let (mut edit, new_cards) = build_with_disclosure(c, draft, command, stopped, disclosure)?;
    let mut reply_writes: usize = 0;
    for card in new_cards {
        ensure!(!stopped(), writer::Unavailable);
        reply_writes += opening_authoring::publication_writes(
            c,
            &card,
            catalog::ONLINE_WRITE_LIMIT.saturating_sub(reply_writes),
        )?;
    }
    let batched = 1
        + catalog::OPENING_LINE_WRITES * edit.plans.len()
        + edit.plans.iter().map(|plan| plan.cards.len() + plan.edges.len()).sum::<usize>()
        + reply_writes
        > catalog::ONLINE_WRITE_LIMIT
        || has_checkpoint(c, &edit.command)?;
    // A retained scoped forecast can authorize a current atomic save, but a
    // new reviewed batch must be prepared against a current forecast. The
    // existing stale response is terminal for an unadmitted exact command.
    ensure!(!edit.revalidated_scope || !batched, Stale);
    ensure!(!priority || !batched, catalog::OverBudget);
    if priority {
        edit.priority_line_revision = Some(opening_replacement::revision(c, &edit.repertoire)?);
        edit.priority_basis = Some(coverage::priority::AuthoringBasis::capture(c)?);
    }
    edit.batched = batched;
    edit.preview["batched"] = json!(batched);
    Ok(edit)
}

fn build_with_disclosure(
    c: &Connection,
    draft: Draft,
    command: String,
    stopped: &dyn Fn() -> bool,
    mut disclosure: Option<&mut Disclosure>,
) -> Result<(Edit, Vec<String>)> {
    ensure!(!stopped(), writer::Unavailable);
    let (scan, mut revision, gap) = if let Some(repertoire) = &draft.priority_repertoire {
        if let Some(disclosure) = disclosure.as_deref_mut() {
            match coverage::priority::authoring_proof(c, &draft.report, draft.gap, &disclosure.withheld)? {
                Some(proof) => disclosure.exposed.extend(proof),
                None => disclosure.incomplete_priority_proof = true,
            }
        }
        coverage::priority::selected(c, &draft.report, draft.gap, repertoire, stopped)?
    } else {
        coverage::selected(c, &draft.report, draft.gap)?
    };
    ensure!(
        scan.variant.is_none(),
        "Use the destination shown by the variant editor."
    );
    let mut revalidated_scope = false;
    if draft.priority_repertoire.is_none() && disclosure.is_some() {
        let current = coverage::revalidate_scoped_gap(c, &draft.report, &scan, revision, &gap, None, stopped)?;
        revalidated_scope = current != revision;
        revision = current;
    }
    let target = chess::position_id(&chess::position(&gap.fen)?);
    let anchor = draft.anchor.or(draft.priority_repertoire.as_ref().map(|_| DraftAnchor::RecordedLeadIn));
    let lead = (anchor.is_some() || disclosure.is_some())
        .then(|| coverage::recorded_lead_in(&scan, &gap));
    if let Some(scope) = disclosure.as_deref_mut() {
        scope.position(target.clone())?;
        scope.route(lead.as_ref().expect("requested lead"), stopped)?;
    }
    let prefix = anchor.and(lead);
    if let Some(prefix) = &prefix {
        let board = chess::board_at(prefix, prefix.moves.len())?;
        ensure!(
            chess::position_id(&board) == target,
            "The recorded lead-in does not reach this gap."
        );
    }
    let game = chess::read_gap_pgn(GapPgnInput {
        bytes: draft.pgn.as_bytes(),
        stopped,
    })?;
    let mut plans = vec![];
    let mut included = HashSet::new();
    for route in std::iter::once(game.main).chain(game.variations) {
        ensure!(!stopped(), writer::Unavailable);
        let anchor = match &prefix {
            Some(prefix) => {
                let ply = prefix.moves.len();
                if route.moves.len() <= ply
                    || !same_route(
                        prefix,
                        &chess::Route {
                            fen: route.fen.clone(),
                            moves: route.moves[..ply].to_vec(),
                        },
                    )?
                {
                    // A previously accepted batch must reconstruct its original plans.
                    // Fresh authoring rejects branches that would otherwise disappear.
                    if disclosure.is_none() && has_checkpoint(c, &command)? { continue; }
                    return Err(anyhow::anyhow!("Every imported branch must continue the recorded gap lead-in."));
                }
                Some(ply)
            }
            None => first_anchor(&route, &target)?,
        };
        let Some(start_at) = anchor else {
            if disclosure.is_none() && has_checkpoint(c, &command)? { continue; }
            anyhow::bail!("Every imported branch must reach this gap and supply a reply.");
        };
        if !included.insert((route.fen.clone(), route.moves.clone())) {
            continue;
        }
        if let Some(scope) = disclosure.as_deref_mut() {
            scope.route(&route, stopped)?;
        }
        if draft.priority_repertoire.is_some() {
            chess::visit_route(&route, |_, board, movement| {
                ensure!(!stopped(), writer::Unavailable);
                coverage::priority::check_reply(c, &scan.color, &chess::position_id(board), &scan.repertoire, &chess::uci(movement))
            })?;
        }
        let plan = catalog::prepare_opening_until(
            &catalog::OpeningInput {
                name: "Gap continuation".into(),
                color: scan.color.clone(),
                route,
                start_at,
            },
            stopped,
        )?;
        plans.push(plan);
    }
    ensure!(
        !plans.is_empty(),
        if prefix.is_some() {
            "Continue the recorded lead-in before adding the reply."
        } else {
            "The PGN must reach this gap and supply a reply."
        }
    );
    let mut responses = BTreeMap::<String, Vec<&catalog::OpeningCard>>::new();
    for card in plans.iter().flat_map(|plan| &plan.cards) {
        ensure!(!stopped(), writer::Unavailable);
        responses
            .entry(card.position.clone())
            .or_default()
            .push(card);
    }
    let mut rows = vec![];
    let mut pending_conflicts = Vec::new();
    let mut wanted_contexts = BTreeMap::new();
    let mut new_cards = vec![];
    for (position, cards) in responses {
        ensure!(!stopped(), writer::Unavailable);
        let prior = catalog::current_opening_reply(c, &scan.repertoire, &position)?;
        let unanimous = cards.iter().all(|card| card.version == cards[0].version);
        let status = match &prior {
            None if unanimous => {
                new_cards.push(cards[0].id(&scan.repertoire));
                "new"
            }
            Some(prior) if !prior.quarantined && unanimous && prior.version == cards[0].version => {
                "existing"
            }
            _ => {
                if let Some(saved) = &prior
                    && !saved.quarantined
                {
                    wanted_contexts.insert(position.clone(), saved.version.clone());
                }
                pending_conflicts.push((position.clone(), prior, cards.clone()));
                "conflict"
            }
        };
        rows.push(
            json!({"move":first_reply(&cards[0].answers)?,"status":status,"position":position}),
        );
    }
    let check = || {
        ensure!(!stopped(), writer::Unavailable);
        Ok(())
    };
    let mut contexts =
        catalog::reply_contexts_until(c, &scan.repertoire, &scan.color, wanted_contexts, &check)?;
    let conflicts = pending_conflicts
        .into_iter()
        .map(|(position, saved, cards)| {
            ensure!(!stopped(), writer::Unavailable);
            let current_route = contexts.routes.remove(&position);
            let missing_current = current_route.is_none();
            let saved_route = match (&saved, current_route) {
                (Some(reply), None) if !reply.quarantined => {
                    let movement = first_reply(&reply.answers)?;
                    catalog::recorded_opening_context(c, &reply.id)?
                        .filter(|route| gap_pgn::line_text(route, &position, &movement).is_ok())
                }
                (_, current) => current,
            };
            if let (Some(scope), Some(route)) = (disclosure.as_deref_mut(), saved_route.as_ref()) {
                scope.route(route, stopped)?;
            }
            let recorded = missing_current && saved_route.is_some();
            let mut conflict = describe_conflict(&position, &cards, saved.as_ref(), saved_route)?;
            conflict.saved_route_limited =
                missing_current && contexts.limited && conflict.saved.is_some();
            conflict.saved_route_recorded = recorded;
            Ok((position, conflict))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let preview = json!({
        "command":command, "responses":rows, "batched":false,
        "new_replies":new_cards.len(), "conflicts":conflicts.values().collect::<Vec<_>>(),
    });
    let edit = Edit {
        dataset: crate::db::dataset(c)?,
        repertoire: scan.repertoire,
        revision,
        revalidated_scope,
        priority_line_revision: None,
        priority_basis: None,
        command,
        plans,
        batched: false,
        has_conflicts: !conflicts.is_empty(),
        preview,
        anchor: target,
        recorded_moves: prefix.map(|route| route.moves),
        conflicts,
    };
    Ok((edit, new_cards))
}

fn first_anchor(route: &chess::Route, target: &str) -> Result<Option<usize>> {
    let mut board = chess::position(&route.fen)?;
    for (ply, movement) in route.moves.iter().enumerate() {
        if chess::position_id(&board) == target {
            return Ok(Some(ply));
        }
        let legal = chess::parse_move(&board, movement)?;
        board.play_unchecked(legal);
    }
    Ok(None)
}

fn first_reply(answers: &str) -> Result<String> {
    use anyhow::Context;
    serde_json::from_str::<Vec<String>>(answers)?
        .into_iter()
        .next()
        .context("Missing opening reply")
}

#[derive(Serialize)]
struct Reply {
    movement: String,
    reply: String,
    line: Option<String>,
    alternate_line: Option<String>,
}

#[derive(Serialize)]
struct Conflict {
    position: String,
    turn: &'static str,
    number: u32,
    saved: Option<Reply>,
    proposed: Vec<Reply>,
    transposition: bool,
    unresolved: bool,
    saved_route_limited: bool,
    saved_route_recorded: bool,
}

fn same_route(a: &chess::Route, b: &chess::Route) -> Result<bool> {
    let mut board = chess::position(&a.fen)?;
    if a.moves.len() != b.moves.len()
        || chess::position_id(&board) != chess::position_id(&chess::position(&b.fen)?)
    {
        return Ok(false);
    }
    for (left, right) in a.moves.iter().zip(&b.moves) {
        let movement = chess::parse_move(&board, left)?;
        if chess::parse_move(&board, right).ok() != Some(movement) {
            return Ok(false);
        }
        board.play_unchecked(movement);
    }
    Ok(true)
}

fn describe_conflict(
    position: &str,
    cards: &[&catalog::OpeningCard],
    saved: Option<&catalog::CurrentOpeningReply>,
    saved_route: Option<chess::Route>,
) -> Result<Conflict> {
    let board = chess::position(&cards[0].fen)?;
    let mut transposition = false;
    let mut proposals = BTreeMap::<&str, (Reply, bool)>::new();
    for card in cards {
        let route: chess::Route = serde_json::from_str(&card.context_json()?)?;
        let different = saved_route
            .as_ref()
            .map(|saved| same_route(saved, &route))
            .transpose()?
            .is_some_and(|same| !same);
        transposition |= different;
        if let Some((reply, first_is_different)) = proposals.get_mut(card.version.as_str()) {
            if different && !*first_is_different && reply.alternate_line.is_none() {
                reply.alternate_line = Some(gap_pgn::line_text(&route, position, &reply.movement)?);
            }
            continue;
        }
        let movement = first_reply(&card.answers)?;
        let reply = Reply {
            line: Some(gap_pgn::line_text(&route, position, &movement)?),
            reply: gap_pgn::reply_text(&chess::position(&card.fen)?, &movement)?,
            movement,
            alternate_line: None,
        };
        proposals.insert(&card.version, (reply, different));
    }
    let unresolved = saved.is_some_and(|saved| saved.quarantined);
    let saved = saved
        .filter(|saved| !saved.quarantined)
        .map(|saved| -> Result<Reply> {
            let movement = first_reply(&saved.answers)?;
            let position_board = saved_route
                .as_ref()
                .map(|route| chess::board_at(route, route.moves.len()))
                .transpose()?;
            Ok(Reply {
                reply: gap_pgn::reply_text(position_board.as_ref().unwrap_or(&board), &movement)?,
                line: saved_route
                    .as_ref()
                    .map(|route| gap_pgn::line_text(route, position, &movement))
                    .transpose()?,
                movement,
                alternate_line: None,
            })
        })
        .transpose()?;
    Ok(Conflict {
        position: position.into(),
        turn: chess::color_name(board.turn()),
        number: board.fullmoves().get(),
        saved,
        proposed: proposals.into_values().map(|(reply, _)| reply).collect(),
        transposition,
        unresolved,
        saved_route_limited: false,
        saved_route_recorded: false,
    })
}

#[cfg(test)]
type PreparationFixture = (std::path::PathBuf, Box<dyn FnOnce() + Send>);
#[cfg(test)]
static PREPARATION_FIXTURE: std::sync::Mutex<Option<PreparationFixture>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) fn hold_shutdown_preparation(path: std::path::PathBuf, hold: impl FnOnce() + Send + 'static) {
    *PREPARATION_FIXTURE.lock().unwrap() = Some((path, Box::new(hold)));
}

async fn prepare_gap<T: Send + 'static>(
    database: std::path::PathBuf,
    slots: &std::sync::Arc<tokio::sync::Semaphore>,
    deadline: std::time::Instant,
    shutdown: Option<tokio::sync::watch::Receiver<bool>>,
    work: impl FnOnce(&Connection, &dyn Fn() -> bool) -> Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    crate::command_delivery::prepare_before(
        slots,
        || ApiError(writer::Unavailable.into()),
        deadline,
        shutdown,
        move |stopped| gap_snapshot(&database, stopped, work),
    )
    .await
}

fn gap_snapshot<T>(
    database: &std::path::Path,
    stopped: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
    work: impl FnOnce(&Connection, &dyn Fn() -> bool) -> Result<T>,
) -> Result<T> {
    let mut connection =
        Database::read_with_busy_timeout(database, std::time::Duration::ZERO)?;
    let interrupt = stopped.clone();
    connection.progress_handler(1000, Some(move || interrupt()));
    let snapshot = connection.transaction()?;
    #[cfg(test)]
    {
        let hold = {
            let mut fixture = PREPARATION_FIXTURE.lock().unwrap();
            if fixture.as_ref().is_some_and(|(path, _)| path == database) {
                fixture.take().map(|(_, hold)| hold)
            } else {
                None
            }
        };
        if let Some(hold) = hold {
            crate::db::dataset(&snapshot)?;
            hold();
        }
    }
    work(&snapshot, &*stopped)
}

const PREPARATION_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

fn preparation_deadline() -> std::time::Instant {
    std::time::Instant::now() + PREPARATION_BUDGET
}

#[derive(Deserialize)]
pub struct Preview {
    #[serde(flatten)]
    draft: Draft,
    #[serde(default)]
    replacements: opening_replacement::Choices,
}

// These are the physical workers, not extra admission in front of a
// command pool. Each permit follows its read through the final snapshot.
type Slot = std::sync::LazyLock<std::sync::Arc<tokio::sync::Semaphore>>;
static PREVIEW: Slot = Slot::new(|| std::sync::Arc::new(tokio::sync::Semaphore::new(1)));
static CORRECTION: Slot = Slot::new(|| std::sync::Arc::new(tokio::sync::Semaphore::new(1)));

pub(crate) struct ReadAdmission {
    permit: tokio::sync::OwnedSemaphorePermit,
    received: std::time::Instant,
}

impl ReadAdmission {
    pub(crate) fn preview() -> Result<Self> {
        Self::reserve(&PREVIEW)
    }

    pub(crate) fn correction() -> Result<Self> {
        Self::reserve(&CORRECTION)
    }

    fn reserve(slot: &Slot) -> Result<Self> {
        let received = std::time::Instant::now();
        let permit = std::sync::Arc::clone(slot).try_acquire_owned().map_err(|_| crate::optional_read::Unavailable)?;
        Ok(Self { permit, received })
    }

    async fn read<T: Send + 'static>(
        self,
        database: std::path::PathBuf,
        shutdown: tokio::sync::watch::Receiver<bool>,
        work: impl FnOnce(&Connection, &dyn Fn() -> bool) -> Result<T> + Send + 'static,
    ) -> Result<(Self, T), ApiError> {
        let Self { permit, received } = self;
        let (permit, value) = crate::command_delivery::prepare_reserved_before(
            permit,
            || ApiError(crate::optional_read::Unavailable.into()),
            received + PREPARATION_BUDGET,
            Some(shutdown),
            move |stopped, _| gap_snapshot(&database, stopped, work),
        ).await?;
        Ok((Self { permit, received }, value))
    }

    pub(crate) fn receive_by(&self) -> std::time::Instant {
        self.received + std::time::Duration::from_secs(2)
    }
}

pub(crate) async fn preview(
    database: std::path::PathBuf,
    shutdown: tokio::sync::watch::Sender<bool>,
    admission: ReadAdmission,
    input: Preview,
    withheld: coverage::WithheldPositions,
) -> ApiResult {
    let (admission, (release, view)) = admission.read(
        database.clone(),
        shutdown.subscribe(),
        move |tx, stopped| {
            let mut disclosure = Disclosure::new(withheld(tx)?);
            let mut edit = if input.replacements.is_empty() {
                build_save(tx, input.draft.clone(), stopped, Some(&mut disclosure))?
            } else {
                build_with_disclosure(
                    tx,
                    input.draft.clone(),
                    save_id(&input.draft)?,
                    stopped,
                    Some(&mut disclosure),
                )?.0
            };
            let line_revision = if input.replacements.is_empty() {
                None
            } else {
                let line_revision = opening_replacement::revision(tx, &edit.repertoire)?;
                let staged = stage(&mut edit, &input.replacements);
                edit.preview["conflicts"] = json!(edit.conflicts.values().collect::<Vec<_>>());
                edit.preview["staged"] = json!(staged);
                if !edit.has_conflicts && staged.iter().all(|choice| choice.valid) {
                    let replacement = plan_replacement(tx, &input, &edit, stopped)?;
                    disclosure.replacement(&replacement, stopped)?;
                    let identity = replacement_id(
                        &input.draft,
                        &input.replacements,
                        edit.revision,
                        line_revision,
                    )?;
                    edit.preview["replacement"] = json!({
                        "command":identity,
                        "revision":edit.revision,
                        "line_revision":line_revision,
                        "impact":replacement.impact,
                        "over_budget":false,
                    });
                }
                Some(line_revision)
            };
            Ok((Release { dataset: edit.dataset, repertoire: edit.repertoire, revision: edit.revision,
                line_revision, disclosure }, edit.preview))
        },
    )
    .await?;
    check_fresh(database, admission, release, withheld, shutdown.subscribe()).await?;
    Ok(Json(view))
}

#[derive(Serialize)]
struct Staged {
    position: String,
    old: Option<String>,
    new: String,
    valid: bool,
}

fn stage(edit: &mut Edit, choices: &opening_replacement::Choices) -> Vec<Staged> {
    let mut staged = Vec::new();
    for (position, movement) in choices {
        let mut item = Staged {
            position: position.clone(),
            old: None,
            new: movement.clone(),
            valid: false,
        };
        if let Some(conflict) = edit.conflicts.get(position)
            && let Some(saved) = &conflict.saved
            && let [reply] = conflict.proposed.as_slice()
            && reply.movement == *movement
            && saved.movement != *movement
        {
            item.old = Some(saved.reply.clone());
            item.new = reply.reply.clone();
            item.valid = true;
            edit.conflicts.remove(position);
        }
        staged.push(item);
    }
    edit.has_conflicts = !edit.conflicts.is_empty();
    staged
}

fn plan_replacement(
    c: &Connection,
    input: &Preview,
    edit: &Edit,
    stopped: &dyn Fn() -> bool,
) -> Result<opening_replacement::Replacement> {
    ensure!(input.draft.priority_repertoire.is_none(), "A priority gap cannot replace saved replies.");
    let (scan, _, _) = coverage::selected(c, &input.draft.report, input.draft.gap)?;
    let mut replacement = opening_replacement::plan_until(
        c,
        &edit.repertoire,
        &scan.color,
        &input.replacements,
        &edit.plans,
        &|| {
            ensure!(!stopped(), writer::Unavailable);
            Ok(())
        },
    )?;
    // Position references for this operation have their own bounded turns.
    // The atomic phase retains all authored, receipt and Learning costs.
    replacement.reserve_edge_staging(&edit.plans)?;
    Ok(replacement)
}

struct EdgeBatch {
    line: String,
    color: String,
    offset: usize,
    edges: crate::opening_edges::Edges,
}

fn replacement_edges(
    db: &Connection,
    edit: &mut Edit,
    replacement: &mut opening_replacement::Replacement,
    stopped: &dyn Fn() -> bool,
) -> Result<Vec<EdgeBatch>> {
    ensure!(
        opening_authoring::replacement_fits(db, replacement, GAP_REPLACEMENT_WRITE_LIMIT)?,
        opening_replacement::OverBudget
    );
    let mut batches = Vec::new();
    for plan in replacement.rewritten.iter_mut().chain(&mut edit.plans) {
        ensure!(!stopped(), writer::Unavailable);
        let (line, _) = catalog::opening_destination(db, plan, Some(&edit.repertoire))?;
        let mut offset = crate::opening_edges::count(db, &edit.repertoire, &plan.color, &line)?;
        let edges = &plan.edges;
        ensure!(offset <= edges.len(), "Invalid position index checkpoint");
        for chunk in edges[offset..].chunks(catalog::ONLINE_WRITE_LIMIT - 1) {
            batches.push(EdgeBatch {
                line: line.clone(), color: plan.color.clone(), offset, edges: chunk.to_vec(),
            });
            offset += chunk.len();
        }
    }
    Ok(batches)
}

fn replacement_id(
    draft: &Draft,
    choices: &opening_replacement::Choices,
    revision: i64,
    line_revision: i64,
) -> Result<String> {
    Ok(chess::id(&[
        "gap-replace-v1",
        &serde_json::to_string(draft)?,
        &serde_json::to_string(choices)?,
        &revision.to_string(),
        &line_revision.to_string(),
    ]))
}

#[derive(Deserialize)]
pub struct Replace {
    draft: Draft,
    dataset: Option<String>,
    replacements: opening_replacement::Choices,
    command: String,
    revision: i64,
    line_revision: i64,
}

pub async fn replace(
    database: std::path::PathBuf,
    writer: crate::writer::Writer,
    content_preparation: std::sync::Arc<tokio::sync::Semaphore>,
    input: Replace,
    withheld: coverage::WithheldPositions,
) -> ApiResult {
    let identity = replacement_id(
        &input.draft,
        &input.replacements,
        input.revision,
        input.line_revision,
    )
    .map_err(ApiError)?;
    if input.command != identity || input.replacements.is_empty() {
        return Err(ApiError(anyhow::anyhow!(
            "Preview and confirm the replacement before saving."
        )));
    }
    let deadline = preparation_deadline();
    let prepared = prepare_gap(
        database,
        &content_preparation,
        deadline,
        Some(writer.stopping()),
        move |tx, stopped| {
            coverage::check_command_dataset(tx, input.dataset.as_deref(), &input.draft.report)?;
            if let Some(prior) = receipt(tx, &identity)? {
                return Ok(Err(prior));
            }
            let preview = Preview {
                draft: input.draft,
                replacements: input.replacements,
            };
            let mut disclosure = Disclosure::new(withheld(tx)?);
            let (mut edit, _) = build_with_disclosure(
                tx,
                preview.draft.clone(),
                identity,
                stopped,
                Some(&mut disclosure),
            )?;
            ensure!(
                edit.revision == input.revision
                    && opening_replacement::revision(tx, &edit.repertoire)? == input.line_revision,
                Stale
            );
            let staged = stage(&mut edit, &preview.replacements);
            ensure!(
                !edit.has_conflicts && staged.iter().all(|choice| choice.valid),
                Conflicts
            );
            let mut replacement = plan_replacement(tx, &preview, &edit, stopped)?;
            disclosure.replacement(&replacement, stopped)?;
            let batches = if opening_authoring::replacement_fits(tx,&replacement,GAP_REPLACEMENT_WRITE_LIMIT)? {
                Some(replacement_edges(tx, &mut edit, &mut replacement, stopped)?)
            } else { None };
            let lines=edit.plans.iter().map(|plan|catalog::opening_destination(tx,plan,Some(&edit.repertoire)).map(|(id,_)|id)).collect::<Result<Vec<_>>>()?;
            Ok(Ok((edit, replacement, disclosure, batches,lines)))
        },
    )
    .await?;
    match prepared {
        Ok((mut edit, replacement, disclosure, None,lines)) => {
            let revision=replacement.line_revision;
            let pending=opening_authoring::Publisher(writer.clone()).stage_shared(
                edit.dataset.clone(),edit.repertoire.clone(),std::mem::take(&mut edit.plans),
                disclosure.exposed.iter().cloned().collect(),Some(replacement),deadline
            ).await.map_err(ApiError)?;
            writer.foreground_until(deadline,move|db|{
                let tx=db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                crate::db::check_dataset(&tx,&edit.dataset)?;
                if let Some(prior)=receipt(&tx,&edit.command)?{return Ok(prior);}
                disclosure.recheck(&withheld(&tx)?)?;
                ensure!(coverage::revision(&tx,&edit.repertoire)?==edit.revision &&
                    opening_replacement::revision(&tx,&edit.repertoire)?==revision,Stale);
                let before=tx.total_changes();
                pending.publish(&tx)?;
                let reply=json!({"command":edit.command,"lines":lines});
                opening_replacement::record_receipt(&tx,&edit.command,&reply)?;
                catalog::check_opening_write_budget(&tx,before)?;
                tx.commit()?;
                Ok(reply)
            }).await.map(Json).map_err(ApiError)
        }
        Ok((edit, replacement, disclosure, Some(batches),_)) => {
            // No route is visible until the atomic head/membership change.
            // An interrupted save can reuse only identical immutable references.
            let disclosure = std::sync::Arc::new(disclosure);
            for batch in batches {
                let dataset = edit.dataset.clone();
                let command = edit.command.clone();
                let repertoire = edit.repertoire.clone();
                let revision = edit.revision;
                let line_revision = replacement.line_revision;
                let disclosure = disclosure.clone();
                let prior = writer.foreground_until(deadline, move |db| {
                    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                    crate::db::check_dataset(&tx, &dataset)?;
                    if let Some(prior) = receipt(&tx, &command)? {
                        return Ok(Some(prior));
                    }
                    disclosure.recheck(&withheld(&tx)?)?;
                    ensure!(coverage::revision(&tx, &repertoire)? == revision
                        && opening_replacement::revision(&tx, &repertoire)? == line_revision, Stale);
                    let before = tx.total_changes();
                    ensure!(crate::opening_edges::count(&tx,&repertoire,&batch.color,&batch.line)? >= batch.offset,Stale);
                    ensure!(crate::opening_edges::reserve(&tx,&repertoire,&batch.color,&batch.line)?, writer::Unavailable);
                    crate::opening_edges::write(&tx, &repertoire, &batch.color, &batch.line, &batch.edges, batch.offset)?;
                    catalog::check_opening_write_budget(&tx, before)?;
                    tx.commit()?;
                    Ok(None)
                }).await.map_err(ApiError)?;
                if let Some(prior) = prior { return Ok(Json(prior)); }
            }
            writer.foreground_until(deadline, move |c| {
                commit_replacement(c, edit, replacement, |tx| disclosure.recheck(&withheld(tx)?))
            }).await.map(Json).map_err(ApiError)
        }
        Err(prior) => Ok(Json(prior)),
    }
}

fn commit_replacement(
    c: &mut Connection,
    mut edit: Edit,
    mut replacement: opening_replacement::Replacement,
    authorize: impl FnOnce(&Connection) -> Result<()>,
) -> Result<Value> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    crate::db::check_dataset(&tx, &edit.dataset)?;
    if let Some(prior) = receipt(&tx, &edit.command)? {
        return Ok(prior);
    }
    authorize(&tx)?;
    ensure!(
        coverage::revision(&tx, &edit.repertoire)? == edit.revision,
        Stale
    );
    ensure!(
        opening_replacement::revision(&tx, &edit.repertoire)? == replacement.line_revision,
        Stale
    );
    let before = tx.total_changes();
    let color = &edit.plans.first().ok_or(Stale)?.color;
    for id in &replacement.archived {
        ensure!(crate::opening_edges::reserve(&tx,&edit.repertoire,color,id)?, writer::Unavailable);
    }
    // An expired staging reservation can be reclaimed between turns. Never
    // publish a missing suffix or rebuild it inside the atomic commit.
    for plan in replacement.rewritten.iter_mut().chain(&mut edit.plans) {
        let (line,_)=catalog::opening_destination(&tx,plan,Some(&edit.repertoire))?;
        ensure!(crate::opening_edges::count(&tx,&edit.repertoire,&plan.color,&line)?==plan.edges.len(),Stale);
        plan.edges.clear();
    }
    opening_authoring::apply_replacement_with_limit(
        &tx,
        &edit.repertoire,
        &replacement,
        GAP_REPLACEMENT_WRITE_LIMIT,
    )?;
    // The replacement plan already counts these incoming lines in its aggregate estimate.
    let lines = edit
        .plans
        .iter()
        .map(|plan| opening_authoring::apply_opening(&tx, plan, Some(&edit.repertoire), false))
        .collect::<Result<Vec<_>>>()?;
    let reply = json!({"command":edit.command,"lines":lines});
    opening_replacement::record_receipt(&tx, &edit.command, &reply)?;
    ensure!(
        tx.total_changes() - before <= GAP_REPLACEMENT_WRITE_LIMIT as u64,
        opening_replacement::OverBudget
    );
    tx.commit()?;
    Ok(reply)
}

struct Release {
    dataset: String,
    repertoire: String,
    revision: i64,
    line_revision: Option<i64>,
    disclosure: Disclosure,
}

async fn check_fresh(
    database: std::path::PathBuf,
    admission: ReadAdmission,
    release: Release,
    withheld: coverage::WithheldPositions,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), ApiError> {
    admission.read(database, shutdown, move |snapshot, _| {
        crate::db::check_dataset(snapshot, &release.dataset)?;
        release.disclosure.recheck(&withheld(snapshot)?)?;
        ensure!(
            coverage::revision(snapshot, &release.repertoire)? == release.revision,
            Stale
        );
        if let Some(line_revision) = release.line_revision {
            ensure!(
                opening_replacement::revision(snapshot, &release.repertoire)? == line_revision,
                Stale
            );
        }
        Ok(())
    })
    .await?;
    Ok(())
}

#[derive(Deserialize)]
pub struct Correct {
    draft: Draft,
    position: String,
    movement: Option<String>,
}

pub(crate) async fn correct(
    database: std::path::PathBuf,
    shutdown: tokio::sync::watch::Sender<bool>,
    admission: ReadAdmission,
    input: Correct,
    withheld: coverage::WithheldPositions,
) -> ApiResult {
    use anyhow::Context;
    let (admission, (release, result)) = admission.read(
        database.clone(),
        shutdown.subscribe(),
        move |tx, stopped| -> Result<_> {
            let mut disclosure = Disclosure::new(withheld(tx)?);
            let (edit, _) = build_with_disclosure(
                tx,
                input.draft.clone(),
                save_id(&input.draft)?,
                stopped,
                Some(&mut disclosure),
            )?;
            let conflict = edit
                .conflicts
                .get(&input.position)
                .context("Preview this conflict again.")?;
            let saved = conflict
                .saved
                .as_ref()
                .context("This position has no single saved reply.")?;
            let reply = if let Some(movement) = input.movement {
                conflict
                    .proposed
                    .iter()
                    .find(|reply| reply.movement == movement)
                    .context("That reply is no longer in this draft.")?
            } else {
                saved
            };
            let correction = if conflict.proposed.len() == 1
                && conflict.proposed[0].movement == reply.movement
            {
                gap_pgn::Correction {
                    pgn: input.draft.pgn,
                    trims: vec![],
                }
            } else {
                gap_pgn::correct_until(
                    &input.draft.pgn,
                    &edit.anchor,
                    edit.recorded_moves.as_deref(),
                    &input.position,
                    &reply.movement,
                    stopped,
                    &mut |position| disclosure.position(position),
                )?
            };
            Ok((Release { dataset: edit.dataset, repertoire: edit.repertoire, revision: edit.revision,
                line_revision: None, disclosure }, json!(correction)))
        },
    )
    .await?;
    check_fresh(
        database,
        admission,
        release,
        withheld,
        shutdown.subscribe(),
    )
    .await?;
    Ok(Json(result))
}

#[derive(Deserialize)]
pub struct Save {
    draft: Draft,
    dataset: Option<String>,
    command: String,
    #[serde(default)]
    atomic: bool,
}

static BATCH_SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

pub(crate) async fn drain() {
    let _physical_batch = BATCH_SLOT.acquire().await;
    let _preview = PREVIEW.acquire().await;
    let _correction = CORRECTION.acquire().await;
}

pub async fn save(
    database: std::path::PathBuf,
    writer: crate::writer::Writer,
    content_preparation: std::sync::Arc<tokio::sync::Semaphore>,
    input: Save,
    withheld: coverage::WithheldPositions,
) -> ApiResult {
    let deadline = preparation_deadline();
    let identity = save_id(&input.draft).map_err(ApiError)?;
    if input.command != identity {
        return Err(ApiError(anyhow::anyhow!("Preview this PGN before saving.")));
    }
    let prepared = prepare_gap(
        database.clone(),
        &content_preparation,
        deadline,
        Some(writer.stopping()),
        move |snapshot, stopped| {
            coverage::check_command_dataset(
                snapshot,
                input.dataset.as_deref(),
                &input.draft.report,
            )?;
            if let Some(prior) = receipt(snapshot, &identity)? {
                return Ok(Err(prior));
            }
            if has_checkpoint(snapshot, &identity)? {
                // An admitted batch must remain recoverable even while Study is blind.
                let edit = build_until(snapshot, input.draft, stopped)?;
                return Ok(Ok((edit, None)));
            }
            let mut disclosure = Disclosure::new(withheld(snapshot)?);
            let edit = build_save(snapshot, input.draft, stopped, Some(&mut disclosure))?;
            ensure!(!input.atomic || !edit.batched, catalog::OverBudget);
            Ok(Ok((edit, Some(disclosure))))
        },
    )
    .await?;
    let (edit, disclosure) = match prepared {
        Ok(prepared) => prepared,
        Err(prior) => return Ok(Json(prior)),
    };
    let authorize = move |tx: &Connection| {
        disclosure.as_ref().ok_or(writer::Unavailable)?.recheck(&withheld(tx)?)
    };
    if !edit.batched {
        return writer
            .foreground_until(deadline, move |c| commit(c, edit, true, authorize))
            .await
            .map(Json)
            .map_err(ApiError);
    }
    let permit = BATCH_SLOT
        .try_acquire()
        .map_err(|_| ApiError(writer::Unavailable.into()))?;
    let reply = crate::command_delivery::dispatch_before(deadline, move || {
        let _permit = permit;
        apply_batches(&writer, &database, edit, deadline, authorize)
    })
    .await?;
    Ok(Json(reply))
}

pub fn import(c: &mut Connection, input: Save) -> Result<Value> {
    let identity = save_id(&input.draft)?;
    ensure!(
        input.command == identity,
        "Preview this PGN before importing."
    );
    if let Some(prior) = receipt(c, &identity)? {
        return Ok(prior);
    }
    ensure!(
        !has_checkpoint(c, &identity)?,
        "Resume this continuation from Tempo's Gaps tab."
    );
    let edit = build(c, input.draft)?;
    commit(c, edit, false, |_| Ok(()))
}

fn commit(
    c: &mut Connection,
    edit: Edit,
    online: bool,
    authorize: impl FnOnce(&Connection) -> Result<()>,
) -> Result<Value> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    crate::db::check_dataset(&tx, &edit.dataset)?;
    if let Some(prior) = receipt(&tx, &edit.command)? {
        return Ok(prior);
    }
    authorize(&tx)?;
    ensure!(
        coverage::revision(&tx, &edit.repertoire)? == edit.revision,
        Stale
    );
    if let Some(expected) = edit.priority_line_revision {
        ensure!(opening_replacement::revision(&tx, &edit.repertoire)? == expected, Stale);
    }

    if let Some(basis) = &edit.priority_basis {
        basis.recheck(&tx)?;
        // The choice row can disappear without a reply publication.
        let plan = edit.plans.first().context("Missing prepared priority reply")?;
        coverage::priority::check_destination(&tx, &edit.repertoire, &plan.color)?;
    }
    ensure!(!edit.has_conflicts, Conflicts);
    let before = tx.total_changes();
    let mut lines = vec![];
    for plan in &edit.plans {
        lines.push(opening_authoring::apply_opening(
            &tx,
            plan,
            Some(&edit.repertoire),
            online,
        )?);
    }
    let reply = json!({"command":edit.command,"lines":lines});
    opening_replacement::record_receipt(&tx, &edit.command, &reply)?;
    if online {
        catalog::check_opening_write_budget(&tx, before)?;
    }
    tx.commit()?;
    Ok(reply)
}

#[derive(Debug)]
pub struct Interrupted(pub usize, pub i64);
impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "The repertoire changed during Save. {} lines finished and {} replies were added. Rescan before continuing.",
            self.0, self.1
        )
    }
}
impl std::error::Error for Interrupted {}

#[derive(Debug)]
pub struct Conflicts;
impl std::fmt::Display for Conflicts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Resolve conflicting replies before saving this continuation.")
    }
}
impl std::error::Error for Conflicts {}

fn has_checkpoint(c: &Connection, command: &str) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM gap_batch WHERE command=?1)",
        [command],
        |r| r.get(0),
    )?)
}

struct Batch {
    revision: i64,
    line: usize,
    card: usize,
    resolved_lines: Vec<String>,
    indexed: usize,
}

// Read the predecessor's completed line IDs once, before writer admission.
// These addressed records survive archive and aliasing.
fn predecessor_prefix(db: &Connection, edit: &Edit) -> Result<Vec<String>> {
    let line: Option<usize> = db
        .query_row(
            "SELECT line FROM gap_batch WHERE command=?1 AND resolved_lines IS NULL",
            [&edit.command],
            |row| row.get(0),
        )
        .optional()?;
    let Some(line) = line else {
        return Ok(Vec::new());
    };
    ensure!(
        line < edit.plans.len(),
        "Invalid predecessor Gaps line checkpoint"
    );
    edit.plans[..line]
        .iter()
        .map(|plan| catalog::retained_gap_line_id(db, plan, &edit.repertoire))
        .collect()
}

fn checkpoint(c: &Connection, edit: &Edit, predecessor_prefix: &[String]) -> Result<Option<Batch>> {
    let saved = c
        .query_row(
            "SELECT revision,line,card,total,resolved_lines,indexed FROM gap_batch WHERE command=?1",
            [&edit.command],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, usize>(1)?,
                    row.get::<_, usize>(2)?,
                    row.get::<_, usize>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_,usize>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((revision, line, card, total, resolved, indexed)) = saved else {
        return Ok(None);
    };
    ensure!(
        total == edit.plans.len() && line < total,
        "Invalid Gaps line checkpoint"
    );
    let resolved_lines = match resolved {
        Some(encoded) => serde_json::from_str(&encoded)?,
        None => predecessor_prefix.to_vec(),
    };
    ensure!(
        resolved_lines.len() == line,
        "Invalid Gaps resolved line checkpoint"
    );
    Ok(Some(Batch {
        revision,
        line,
        card,
        resolved_lines,
        indexed,
    }))
}

fn apply_batches(
    writer: &writer::Writer,
    path: &std::path::Path,
    edit: Edit,
    deadline: std::time::Instant,
    authorize: impl Fn(&Connection) -> Result<()> + Send + Sync + 'static,
) -> Result<Value> {
    let shutdown = writer.stopping();
    let stopped = move || std::time::Instant::now() >= deadline || *shutdown.borrow();
    ensure!(!stopped(), writer::Unavailable);
    let prefix = {
        let reader = Database::read_with_busy_timeout(path, std::time::Duration::ZERO)?;
        let interrupt = stopped.clone();
        reader.progress_handler(1000, Some(interrupt));
        let result = predecessor_prefix(&reader, &edit);
        ensure!(!stopped(), writer::Unavailable);
        std::sync::Arc::new(result?)
    };
    let edit = std::sync::Arc::new(edit);
    let authorize = std::sync::Arc::new(authorize);
    loop {
        let edit = edit.clone();
        let prefix = prefix.clone();
        let authorize = authorize.clone();
        if let Some(reply) = writer.background_until(deadline, move |c| {
            batch_turn(c, &edit, &prefix, |tx| authorize(tx))
        })? {
            return Ok(reply);
        }
    }
}

fn batch_turn(
    c: &mut Connection,
    edit: &Edit,
    predecessor_prefix: &[String],
    authorize: impl FnOnce(&Connection) -> Result<()>,
) -> Result<Option<Value>> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    crate::db::check_dataset(&tx, &edit.dataset)?;
    if let Some(prior) = receipt(&tx, &edit.command)? {
        return Ok(Some(prior));
    }
    let saved = checkpoint(&tx, edit, predecessor_prefix)?;
    if saved.is_none() {
        authorize(&tx)?;
    }
    let mut batch = saved.unwrap_or(Batch {
        revision: edit.revision,
        line: 0,
        card: 0,
        resolved_lines: Vec::new(),
        indexed: 0,
    });
    if coverage::revision(&tx, &edit.repertoire)? != batch.revision {
        if batch.line != 0 || batch.card != 0 {
            anyhow::bail!(Interrupted(batch.line, batch.revision - edit.revision));
        }
        anyhow::bail!(Stale);
    }
    ensure!(!edit.has_conflicts, Conflicts);
    let before = tx.total_changes();
    let plan = &edit.plans[batch.line];
    // The predecessor checkpoint counts reply references. Preserve that
    // meaning, and spend residual capacity on immutable position references.
    let indexing_prefix = batch.indexed < batch.card;
    if indexing_prefix {
        let end = catalog::index_predecessor_prefix(
            &tx,
            plan,
            &edit.repertoire,
            batch.indexed,
            batch.card,
        )?;
        tx.execute(
            "UPDATE gap_batch SET indexed=?2 WHERE command=?1",
            (&edit.command, end),
        )?;
    }
    let (line, _) = catalog::opening_destination(&tx, plan, Some(&edit.repertoire))?;
    let indexed = crate::opening_edges::count(&tx, &edit.repertoire, &plan.color, &line)?;
    if indexed < plan.edges.len() {
        // Reserve one write for gap_batch on the first admission, even if
        // all this turn can do is prepare invisible position references.
        let used = (tx.total_changes() - before) as usize;
        let capacity = catalog::ONLINE_WRITE_LIMIT.saturating_sub(used + usize::from(!indexing_prefix));
        let end = plan.edges.len().min(indexed + capacity.saturating_sub(1));
        if end > indexed {
            ensure!(crate::opening_edges::reserve(&tx, &edit.repertoire, &plan.color, &line)?, writer::Unavailable);
        }
        crate::opening_edges::write(&tx, &edit.repertoire, &plan.color, &line, &plan.edges[indexed..end], indexed)?;
    }
    let used = (tx.total_changes() - before) as usize;
    if !indexing_prefix && used+catalog::OPENING_LINE_WRITES+catalog::OPENING_REPLY_WRITES+5 <= catalog::ONLINE_WRITE_LIMIT
        && crate::opening_edges::count(&tx,&edit.repertoire,&plan.color,&line)?==plan.edges.len() {
        match opening_authoring::apply_opening_batch(&tx, plan, &edit.repertoire, batch.card,used)? {
            opening_authoring::OpeningBatch::More(next) => batch.card = next,
            opening_authoring::OpeningBatch::Finished(id) => {
                batch.resolved_lines.push(id);
                batch.line += 1;
                batch.card = 0;
            }
        }
    }
    if indexing_prefix {
        catalog::check_opening_write_budget(&tx, before)?;
        tx.commit()?;
        return Ok(None);
    }
    let result = if batch.line == edit.plans.len() {
        let reply = json!({"command": edit.command, "lines": batch.resolved_lines});
        tx.execute(
            "INSERT INTO gap_save_receipt VALUES(?1,?2)",
            (&edit.command, reply.to_string()),
        )?;
        tx.execute("DELETE FROM gap_batch WHERE command=?1", [&edit.command])?;
        Some(reply)
    } else {
        let revision = coverage::revision(&tx, &edit.repertoire)?;
        tx.execute(
            "INSERT INTO gap_batch(command,revision,line,card,total,resolved_lines,indexed) VALUES(?1,?2,?3,?4,?5,?6,?4)
             ON CONFLICT(command) DO UPDATE SET revision=excluded.revision,line=excluded.line,
                card=excluded.card,resolved_lines=excluded.resolved_lines,indexed=excluded.indexed",
            (&edit.command,revision,batch.line,batch.card,edit.plans.len(),serde_json::to_string(&batch.resolved_lines)?),
        )?;
        None
    };
    catalog::check_opening_write_budget(&tx, before)?;
    tx.commit()?;
    Ok(result)
}

pub async fn progress(database: std::path::PathBuf, command: String) -> crate::http_result::ViewResult {
    crate::optional_read::read(crate::optional_read::Reader::Coverage, database, move |c| {
        Ok(c.query_row(
            "SELECT line,total FROM gap_batch WHERE command=?1",
            [&command],
            |row| Ok(json!({"finished":row.get::<_,usize>(0)?,"total":row.get::<_,usize>(1)?})),
        )
        .optional()?)
    })
    .await
    .map(crate::json_view::json_view)
    .map_err(crate::http_result::ApiError)
}

#[cfg(test)]
mod tests;
