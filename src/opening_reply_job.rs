//! Durable Openings publication. The service computes one addressed plan off
//! the writer and offers each sealed batch through the shared writer mailbox.
use crate::{
    catalog, chess, daily_store,
    db::{self, Database},
    opening_catalog,
    opening_replacement::{self, EditRejected as Rejected},
    opening_reply_edit::{BranchQuery, TrimBranch, RemovalSelection, RemoveReply, ReplaceReply, ReplyEditPlan, ReplySelection},
    queue_store,
    study_disclosure::{OpeningAnswerWithheld, withheld_opening_positions},
    study_marks,
    writer::Writer,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior::Immediate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::sync::watch;

const LIFETIME: Duration = Duration::from_secs(120);
const IDLE_WAIT: Duration = Duration::from_secs(1);
// A rewritten route stages one payload, membership, incarnation and label.
// Twenty-four steps plus the job cursor fit the 128-write transaction limit.
const STAGE_BATCH: usize = 24;
const EDGES_PER_STEP: usize = 4;

#[derive(Clone)]
pub(crate) struct Wake {
    thread: thread::Thread,
    available: Arc<AtomicBool>,
}

impl Wake {
    pub fn ready(&self) -> bool {
        self.available.load(Ordering::Acquire)
    }

    pub fn notify(&self) {
        self.thread.unpark();
    }
}

struct Online(Arc<AtomicBool>);

impl Drop for Online {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub(crate) fn start(
    database: PathBuf,
    writer: Writer,
    shutdown: watch::Receiver<bool>,
) -> Result<(Wake, JoinHandle<()>)> {
    let available = Arc::new(AtomicBool::new(true));
    let online = Online(available.clone());
    let runtime = tokio::runtime::Handle::current();
    let worker = thread::Builder::new()
        .name("tempo-opening-reply-edit".into())
        .spawn(move || {
            let _online = online;
            let _runtime = runtime.enter();
            while !*shutdown.borrow() {
                let started = Instant::now();
                let result = work(&database, &writer, &shutdown);
                if !matches!(result, Ok(false)) {
                    use tempo_activity_wire::{timing, Operation, Outcome};
                    timing(Operation::OpeningReplyEdit, if result.is_ok() { Outcome::Ok } else { Outcome::Failed }, started.elapsed());
                }
                match result {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(error) => eprintln!("Opening edit worker: {error:#}"),
                }
                thread::park_timeout(IDLE_WAIT);
            }
        })?;
    Ok((
        Wake {
            thread: worker.thread().clone(),
            available,
        },
        worker,
    ))
}

#[derive(Deserialize)]
pub(crate) struct Lookup {
    dataset: String,
    command: String,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Status {
    Pending,
    Saved { receipt: Value },
    Failed { code: String, error: String },
    Missing,
}

pub(crate) fn status(db: &mut Connection, input: Lookup) -> Result<Status> {
    ensure!(
        input.dataset.len() <= 64
            && input.command.len() == 64
            && input.command.bytes().all(|b| b.is_ascii_hexdigit()),
        Rejected::Invalid("Invalid replacement command.".into())
    );
    let tx = db.transaction()?;
    ensure!(db::dataset(&tx)? == input.dataset, Rejected::OtherDataset);
    read_status(&tx, &input.command)
}

fn read_status(db: &Connection, command: &str) -> Result<Status> {
    let row = db
        .query_row(
            "SELECT state,code,error FROM opening_reply_job WHERE command=?1",
            [command],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?;
    Ok(match row {
        Some((state, _, _)) if state == "pending" => Status::Pending,
        Some((state, _, _)) if state == "saved" => Status::Saved {
            receipt: opening_replacement::receipt(db, command)?
                .context("Missing opening edit receipt")?,
        },
        Some((_, Some(code), Some(error))) => Status::Failed { code, error },
        None => Status::Missing,
        _ => anyhow::bail!("Invalid opening edit state"),
    })
}

pub(crate) enum Submission {
    Pending(String),
    Saved(Value),
    Failed { code: String, error: String },
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum ReplyCommand {
    Replace(ReplaceReply),
    Remove(RemoveReply),
    Branch(TrimBranch),
}

impl From<ReplaceReply> for ReplyCommand {
    fn from(input: ReplaceReply) -> Self {
        Self::Replace(input)
    }
}

impl ReplyCommand {
    fn dataset(&self) -> &str {
        match self {
            Self::Replace(input) => &input.dataset,
            Self::Remove(input) => &input.dataset,
            Self::Branch(input) => &input.branch.dataset,
        }
    }

    fn id(&self) -> Result<String> {
        Ok(match self {
            Self::Replace(input) => {
                input.validate()?;
                input.command_id()
            }
            Self::Branch(input) => input.command_id()?,
            Self::Remove(input) => {
                input.validate()?;
                input.command_id()
            }
        })
    }

    fn prepare(&self, db: &Connection, check: &dyn Fn() -> Result<()>) -> Result<ReplyEditPlan> {
        let snapshot = db.unchecked_transaction()?;
        let withheld = withheld_opening_positions(&snapshot)?;
        let plan = match self {
            Self::Replace(input) => {
                let selection = disclosed_selection(&snapshot, input, &withheld, check)?;
                input.prepare_selected(&snapshot, selection, check)?
            }
            Self::Branch(input) => {
                let plan = input.branch.prepare(&snapshot, &withheld, check)?;
                ensure!(input.branch.basis(&plan)? == input.preview, Rejected::Stale);
                plan
            }
            Self::Remove(input) => {
                let selection = disclosed_removal(&snapshot, input, &withheld)?;
                input.prepare_selected(&snapshot, selection, check)?
            }
        };
        check_publication_disclosure(&plan, &withheld)?;
        Ok(plan)
    }
}

pub(crate) fn preview_branch(
    db: &Connection, input: BranchQuery, stopped: &dyn Fn() -> bool,
) -> Result<Value> {
    let snapshot = db.unchecked_transaction()?;
    let withheld = withheld_opening_positions(&snapshot)?;
    let plan = input.prepare(&snapshot, &withheld, &|| {
        ensure!(!stopped(), crate::writer::Unavailable);
        Ok(())
    })?;
    check_publication_disclosure(&plan, &withheld)?;
    let mut preview = plan.branch_counts("branch_preview", plan.revision);
    preview["basis"] = json!(input.basis(&plan)?);
    Ok(preview)
}

fn disclosed_selection(
    db: &Connection,
    input: &ReplaceReply,
    withheld: &[String],
    check: &dyn Fn() -> Result<()>,
) -> Result<ReplySelection> {
    let selection = input.selection(db)?;
    ensure!(
        !chess::route_crosses_positions(&selection.route, withheld, check)?,
        OpeningAnswerWithheld
    );
    Ok(selection)
}

fn disclosed_removal(
    db: &Connection,
    input: &RemoveReply,
    withheld: &[String],
) -> Result<RemovalSelection> {
    let selection = input.selection(db)?;
    ensure!(
        !withheld.iter().any(|position| position == selection.position()),
        OpeningAnswerWithheld
    );
    Ok(selection)
}

fn check_publication_disclosure(plan: &ReplyEditPlan, withheld: &[String]) -> Result<()> {
    ensure!(
        !withheld.iter().any(|position| plan.affected_positions.contains(position)),
        OpeningAnswerWithheld
    );
    Ok(())
}

pub(crate) fn submit(
    db: &mut Connection,
    input: impl Into<ReplyCommand>,
    available: bool,
) -> Result<Submission> {
    let input = input.into();
    let command = input.id()?;
    let tx = db.transaction_with_behavior(Immediate)?;
    ensure!(db::dataset(&tx)? == input.dataset(), Rejected::OtherDataset);
    let result = match read_status(&tx, &command)? {
        Status::Pending => Submission::Pending(command),
        Status::Saved { receipt } => Submission::Saved(receipt),
        Status::Failed { code, error } => Submission::Failed { code, error },
        Status::Missing => {
            if let ReplyCommand::Replace(replacement) = &input {
                ensure!(replacement.preview.is_some(),
                    Rejected::Invalid("Preview the affected saved lines before replacing this reply.".into()));
            }
            let withheld = withheld_opening_positions(&tx)?;
            if !withheld.is_empty() {
                match &input {
                    ReplyCommand::Replace(replacement) => {
                        disclosed_selection(&tx, replacement, &withheld, &|| Ok(()))?;
                    }
                    // No move data leaves admission. The worker checks the whole
                    // displayed route and affected suffixes before staging and publishing.
                    ReplyCommand::Branch(_) => {}
                    ReplyCommand::Remove(removal) => {
                        disclosed_removal(&tx, removal, &withheld)?;
                    }
                }
            }
            ensure!(available, crate::writer::Unavailable);
            ensure!(!tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM opening_reply_job WHERE state='pending') OR
                 EXISTS(SELECT 1 FROM opening_reply_job WHERE prune_generation IS NOT NULL LIMIT 1 OFFSET 1)",
                [], |r| r.get::<_, bool>(0),
            )?, crate::writer::Unavailable);
            let expires_at = chrono::Utc::now().timestamp_millis() + LIFETIME.as_millis() as i64;
            tx.execute(
                "INSERT INTO opening_reply_job(command,payload,expires_at,state) VALUES (?1,?2,?3,'pending')",
                (&command, serde_json::to_string(&input)?, expires_at),
            )?;
            Submission::Pending(command)
        }
    };
    tx.commit()?;
    Ok(result)
}

struct Job {
    command: String,
    input: ReplyCommand,
    expires_at: i64,
    generation: Option<i64>,
    base_generation: Option<i64>,
    reply_revision: Option<i64>,
    cursor: usize,
}

fn pending(db: &Connection) -> Result<Option<Job>> {
    let row = db
        .query_row(
            "SELECT command,payload,expires_at,generation,base_generation,reply_revision,cursor
         FROM opening_reply_job WHERE state='pending'",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, String>(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .optional()?;
    row.map(
        |(command, payload, expires_at, generation, base_generation, reply_revision, cursor)| {
            Ok(Job {
                command,
                input: serde_json::from_str(&payload)?,
                expires_at,
                generation,
                base_generation,
                reply_revision,
                cursor,
            })
        },
    )
    .transpose()
}

#[derive(Debug)]
struct Expired;
impl std::fmt::Display for Expired {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("This repertoire save expired. Save the move again to retry.")
    }
}
impl std::error::Error for Expired {}

fn work(database: &Path, writer: &Writer, shutdown: &watch::Receiver<bool>) -> Result<bool> {
    let read = Database::read_with_busy_timeout(database, Duration::ZERO)?;
    if let Some(job) = pending(&read)? {
        let remaining = job
            .expires_at
            .saturating_sub(chrono::Utc::now().timestamp_millis());
        let deadline =
            Instant::now() + Duration::from_millis(remaining.max(0) as u64).min(LIFETIME);
        let outcome = execute(&read, writer, shutdown, &job, deadline);
        if let Err(error) = outcome {
            if *shutdown.borrow() {
                return Ok(false);
            }
            let error = if Instant::now() >= deadline {
                Expired.into()
            } else {
                error
            };
            if error.is::<crate::writer::Unavailable>()
                || matches!(error.downcast_ref::<rusqlite::Error>(),
                    Some(rusqlite::Error::SqliteFailure(code, _))
                        if matches!(code.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked))
            {
                return Err(error);
            }
            let (code, message) = match error.downcast_ref::<Rejected>() {
                Some(Rejected::Stale) => ("stale_opening_edit", error.to_string()),
                Some(Rejected::Invalid(_)) => ("invalid_opening_edit", error.to_string()),
                Some(Rejected::OverBudget) => ("opening_edit_over_budget", error.to_string()),
                Some(Rejected::OtherDataset) => ("other_opening_dataset", error.to_string()),
                _ if error.is::<OpeningAnswerWithheld>() => ("opening_answer_withheld", error.to_string()),
                _ if error.is::<Expired>() => ("opening_edit_expired", error.to_string()),
                _ if error.is::<catalog::OverBudget>() => {
                    ("opening_edit_over_budget", Rejected::OverBudget.to_string())
                }
                _ => {
                    eprintln!("Opening edit {} failed: {error:#}", job.command);
                    (
                        "opening_edit_failed",
                        "Could not save the repertoire move. Try again.".to_owned(),
                    )
                }
            };
            writer.recovery_until(Instant::now() + Duration::from_secs(2), shutdown, move |db| {
                db.execute(
                    "UPDATE opening_reply_job SET state='failed',code=?2,error=?3,prune_generation=generation
                     WHERE command=?1 AND state='pending'",
                    (&job.command, code, &message),
                )?;
                Ok(())
            })?;
        }
        return Ok(true);
    }
    cleanup(&read, writer, shutdown)
}

#[derive(Clone, Copy)]
enum Stage {
    NewReply,
    RetainedLine(usize),
    RewrittenLine(usize),
    LineReply(usize, usize),
    PositionEdge(usize, usize),
    RetainedEdges(usize, usize),
    ActiveReply(usize),
    RetiredReply(usize),
}

fn staging(plan: &ReplyEditPlan) -> Vec<Stage> {
    let mut work = Vec::new();
    if plan.destination.is_some() {
        work.push(Stage::NewReply);
    }
    work.extend((0..plan.live_lines.len()).map(Stage::RetainedLine));
    for (line, (_, replacement)) in plan.rewritten.iter().enumerate() {
        work.push(Stage::RewrittenLine(line));
        work.extend((0..replacement.cards.len()).map(|card| Stage::LineReply(line, card)));
    }
    work.extend((0..plan.live_cards.len()).map(Stage::ActiveReply));
    work.extend((0..plan.retired_cards.len()).map(Stage::RetiredReply));
    // Append only: predecessor cursors count all earlier steps.
    for (line, (_, route)) in plan.rewritten.iter().enumerate() {
        work.extend((0..route.edges.len()).step_by(EDGES_PER_STEP).map(|ply| Stage::PositionEdge(line, ply)));
    }
    // Keep the old plan prefix unchanged so migration can resume a partially
    // staged publication at its original cursor.
    for (line, (_, count)) in plan.live_lines.iter().enumerate() {
        work.extend((0..*count).step_by(EDGES_PER_STEP).map(|ply| Stage::RetainedEdges(line, ply)));
    }
    work
}

fn basis(db: &Connection, plan: &ReplyEditPlan) -> Result<()> {
    ensure!(
        opening_catalog::head(db, &plan.repertoire, &plan.color)? == plan.head
            && opening_replacement::revision(db, &plan.repertoire)? == plan.revision
            && opening_catalog::reply_revision(db, &plan.repertoire)? == plan.reply_revision,
        Rejected::Stale
    );
    Ok(())
}

fn check(deadline: Instant, shutdown: &watch::Receiver<bool>) -> Result<()> {
    ensure!(!*shutdown.borrow(), crate::writer::Unavailable);
    ensure!(Instant::now() < deadline, Expired);
    Ok(())
}

fn execute(
    read: &Connection,
    writer: &Writer,
    shutdown: &watch::Receiver<bool>,
    job: &Job,
    deadline: Instant,
) -> Result<()> {
    check(deadline, shutdown)?;
    let stop = shutdown.clone();
    read.progress_handler(
        1_000,
        Some(move || Instant::now() >= deadline || *stop.borrow()),
    );
    let planned = job.input.prepare(read, &|| check(deadline, shutdown));
    read.progress_handler(0, None::<fn() -> bool>);
    let plan = Arc::new(planned?);
    let work = staging(&plan);
    let generation = match job.generation {
        Some(generation) => {
            ensure!(
                job.base_generation == Some(plan.head)
                    && job.reply_revision == Some(plan.reply_revision),
                Rejected::Stale
            );
            generation
        }
        None => {
            let plan = plan.clone();
            let command = job.command.clone();
            writer.recovery_until(deadline, shutdown, move |db| {
                let tx = db.transaction_with_behavior(Immediate)?;
                basis(&tx, &plan)?;
                check_publication_disclosure(&plan, &withheld_opening_positions(&tx)?)?;
                let generation = opening_catalog::reserve(&tx, &plan.repertoire, &plan.color)?;
                ensure!(
                    tx.execute(
                    "UPDATE opening_reply_job SET repertoire=?2,color=?3,generation=?4,base_generation=?5,reply_revision=?6
                     WHERE command=?1 AND state='pending' AND generation IS NULL",
                    (&command, &plan.repertoire, &plan.color, generation, plan.head, plan.reply_revision),
                    )? == 1,
                    Rejected::Stale
                );
                tx.commit()?;
                Ok(generation)
            })?
        }
    };
    ensure!(job.cursor <= work.len(), "Invalid opening edit checkpoint");
    let mut cursor = job.cursor;
    for steps in work[cursor..].chunks(STAGE_BATCH) {
        check(deadline, shutdown)?;
        let command = job.command.clone();
        let plan = plan.clone();
        let steps = steps.to_vec();
        let end = cursor + steps.len();
        let stop = shutdown.clone();
        writer.recovery_until(deadline, shutdown, move |db| {
            let tx = db.transaction_with_behavior(Immediate)?;
            basis(&tx, &plan)?;
            let before = tx.total_changes();
            for step in &steps {
                check(deadline, &stop)?;
                stage(&tx, &command, &plan, generation, *step)?;
            }
            ensure!(tx.execute(
                "UPDATE opening_reply_job SET cursor=?3 WHERE command=?1 AND state='pending' AND cursor=?2",
                (&command, cursor, end),
            )? == 1, Rejected::Stale);
            catalog::check_opening_write_budget(&tx, before)?;
            check(deadline, &stop)?;
            tx.commit()?;
            Ok(())
        })?;
        cursor = end;
    }
    let stop = shutdown.clone();
    let command = job.command.clone();
    let count = work.len();
    writer.recovery_until(deadline, shutdown, move |db| {
        publish(db, &plan, &command, generation, count, deadline, &stop)
    })
}

fn publish(
    db: &mut Connection,
    plan: &ReplyEditPlan,
    command: &str,
    generation: i64,
    count: usize,
    deadline: Instant,
    shutdown: &watch::Receiver<bool>,
) -> Result<()> {
    check(deadline, shutdown)?;
    let tx = db.transaction_with_behavior(Immediate)?;
    let before = tx.total_changes();
    basis(&tx, plan)?;
    ensure!(
        tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM opening_reply_job
          WHERE command=?1 AND state='pending' AND generation=?2 AND cursor=?3)",
            (command, generation, count),
            |r| r.get::<_, bool>(0),
        )?,
        Rejected::Stale
    );
    check_publication_disclosure(plan, &withheld_opening_positions(&tx)?)?;
    let (missed, targeted) = if let Some((card, _)) = &plan.old_reply {
        let missed = plan.destination.is_some() && db::has_opening_miss(&tx, card)?;
        let targeted = plan.destination.is_some()
            && (missed || queue_store::has_opening_work(&tx, card)?);
        queue_store::cancel(&tx, card)?;
        db::withdraw_opening_miss(&tx, card)?;
        (missed, targeted)
    } else {
        // Entire branch retirements use the bounded retirement journal.
        (false, false)
    };
    ensure!(
        opening_catalog::publish(
            &tx,
            &plan.repertoire,
            &plan.color,
            plan.head,
            generation,
            plan.revision,
            plan.reply_revision,
        )?,
        Rejected::Stale
    );
    daily_store::opening_catalog_changed(&tx)?;
    let revision = opening_replacement::revision(&tx, &plan.repertoire)?;
    let repertoire = json!({"id":plan.repertoire,"color":plan.color});
    let old = plan.old_reply.as_ref().map(|(card, version)| (card.as_str(), version.as_str()));
    let receipt = if let Some(destination) = &plan.destination {
        let old = old.context("Replacement requires a current reply")?;
        queue_store::cancel(&tx, &destination.card)?;
        db::withdraw_opening_miss(&tx, &destination.card)?;
        queue_store::activate_opening(&tx, &destination.card)?;
        if missed {
            db::reset_review(&tx, old.0)?;
            db::reset_review(&tx, &destination.card)?;
        }
        if targeted {
            queue_store::requeue_corrected_opening(
                &tx,
                &destination.card,
                missed,
                chrono::Utc::now().timestamp(),
            )?;
        }
        let (epoch, answer): (i64, String) = tx.query_row(
            "SELECT r.epoch,c.answer_version FROM current_opening_catalog_reply r
             JOIN cards c ON c.id=r.card WHERE r.card=?1",
            [&destination.card],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let version = crate::card_revision::opening_version(epoch, &answer);
        study_marks::replace(&tx, old, Some((&destination.card, &version)))?;
        json!({"id":destination.line, "revision":revision, "requeued":usize::from(missed),
            "repertoire":repertoire})
    } else if let Some(old) = old {
        study_marks::replace(&tx, old, None)?;
        json!({"kind":"removed", "revision":revision, "repertoire":repertoire})
    } else {
        let mut receipt = plan.branch_counts("branch_trimmed", revision);
        receipt["repertoire"] = repertoire;
        receipt
    };
    opening_replacement::record_receipt(&tx, command, &receipt)?;
    tx.execute(
        "UPDATE opening_reply_job SET state='saved',prune_generation=?2 WHERE command=?1",
        (command, plan.head),
    )?;
    catalog::check_opening_write_budget(&tx, before)?;
    check(deadline, shutdown)?;
    tx.commit()?;
    Ok(())
}

fn stage(
    db: &Connection,
    command: &str,
    plan: &ReplyEditPlan,
    generation: i64,
    step: Stage,
) -> Result<()> {
    let rep = &plan.repertoire;
    let color = &plan.color;
    match step {
        Stage::NewReply => {
            let destination = plan.destination.as_ref().expect("replacement stage");
            ensure!(
                opening_catalog::stage_reply_payload(
                    db,
                    rep,
                    &destination.name,
                    color,
                    &destination.payload
                )? == destination.card,
                "Opening reply identity changed"
            );
        }
        Stage::RetainedLine(index) => {
            opening_catalog::stage_line(db, rep, color, generation, &plan.live_lines[index].0)?
        }
        Stage::RewrittenLine(index) => {
            let (id, route) = &plan.rewritten[index];
            ensure!(
                opening_catalog::stage_route(db, rep, color, generation, route)? == *id,
                "Opening route identity changed"
            );
        }
        Stage::PositionEdge(line, ply) => {
            let (id, route) = &plan.rewritten[line];
            let end = route.edges.len().min(ply + EDGES_PER_STEP);
            crate::opening_edges::write_generation(db, rep, color, generation, id, &route.edges[ply..end], ply)?;
        }
        Stage::RetainedEdges(line, ply) => {
            let (id, count) = &plan.live_lines[line];
            crate::opening_edges::copy(db, id, plan.head, generation, ply, EDGES_PER_STEP.min(*count - ply))?;
        }
        Stage::LineReply(line, card) => {
            let (id, route) = &plan.rewritten[line];
            opening_catalog::stage_line_card(db, id, &route.cards[card].id(rep))?;
        }
        Stage::ActiveReply(index) => {
            let id = &plan.live_cards[index];
            let context = plan.context_overrides.get(id).map(String::as_str);
            if let Some(destination) = &plan.destination
                && id == &destination.card
            {
                opening_catalog::stage_replacement_reply(
                    db,
                    rep,
                    color,
                    generation,
                    id,
                    &destination.name,
                    context,
                )?;
            } else {
                opening_catalog::stage_reply(db, rep, color, generation, id, context)?;
            }
        }
        Stage::RetiredReply(index) => {
            db.execute(
                "INSERT INTO opening_reply_job_retirement(command,card) VALUES (?1,?2)",
                (command, &plan.retired_cards[index]),
            )?;
        }
    }
    Ok(())
}

fn cleanup(read: &Connection, writer: &Writer, shutdown: &watch::Receiver<bool>) -> Result<bool> {
    if let Some(generation) = db::interactive::opening_authoring::next_addition(read)? {
        return writer.recovery_until(Instant::now()+Duration::from_secs(2),shutdown,move |db| {
            db::interactive::opening_authoring::reclaim_addition(db,generation)
        });
    }
    let job = read
        .query_row(
            "SELECT command,repertoire,color,prune_generation,state='saved' FROM opening_reply_job
         WHERE prune_generation IS NOT NULL ORDER BY command LIMIT 1",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, bool>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((command, rep, color, generation, saved)) = job else {
        if !crate::opening_edges::expired(read)? {return Ok(false);}
        writer.recovery_until(Instant::now()+Duration::from_secs(2),shutdown,move |db| {
            let tx=db.transaction_with_behavior(Immediate)?;
            crate::opening_edges::reclaim(&tx)?;
            tx.commit()?;
            Ok(())
        })?;
        return Ok(true);
    };
    writer.recovery_until(
        Instant::now() + Duration::from_secs(2),
        shutdown,
        move |db| {
            let tx = db.transaction_with_behavior(Immediate)?;
            let before = tx.total_changes();
            let retired = tx.query_row(
            "SELECT card FROM opening_reply_job_retirement WHERE command=?1 ORDER BY card LIMIT 1",
            [&command], |r| r.get::<_, String>(0),
        ).optional()?;
            if let Some(card) = retired {
                if saved && !opening_catalog::has_published_reply(&tx, &card)? {
                    queue_store::reclaim_opening_projection(&tx, &card)?;
                    db::withdraw_opening_miss(&tx, &card)?;
                }
                tx.execute(
                    "DELETE FROM opening_reply_job_retirement WHERE command=?1 AND card=?2",
                    (&command, card),
                )?;
            } else if opening_catalog::prune(&tx, &rep, &color, generation)? {
                tx.execute(
                    "UPDATE opening_reply_job SET prune_generation=NULL WHERE command=?1",
                    [&command],
                )?;
            }
            catalog::check_opening_write_budget(&tx, before)?;
            tx.commit()?;
            Ok(true)
        },
    )
}

#[cfg(test)]
mod tests;
