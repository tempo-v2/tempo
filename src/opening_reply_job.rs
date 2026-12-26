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
mod tests {
    use super::*;
    use crate::chess;

    fn save(db: &Connection, moves: Vec<String>, repertoire: Option<&str>) -> Result<String> {
        catalog::save_opening(
            db,
            &catalog::OpeningInput {
                name: "Saved opening".into(),
                color: "white".into(),
                route: chess::Route {
                    fen: String::new(),
                    moves,
                },
                start_at: 0,
            },
            repertoire,
        )
    }

    fn update(db: &Connection, line: &str) -> Result<ReplaceReply> {
        let mut input = ReplaceReply {
            preview: None,
            dataset: db::dataset(db)?,
            request: "5630cafe-0d11-4a12-8001-000000000009".into(),
            line_id: line.into(),
            revision: opening_replacement::revision(db, line)?,
            ply: 0,
            movement: "d2d4".into(),
        };
        input.preview = Some(input.preview_basis(&input.prepare(db, &|| Ok(()))?));
        Ok(input)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn branch_deletion_trims_transpositions_and_preserves_shared_replies() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("branch.sqlite3");
        let mut db = Database::init(&path)?;
        let moves = |text: &str| text.split_whitespace().map(ToOwned::to_owned).collect();
        let prefix = "g1f3 g8f6 g2g3 g7g6 f1g2";
        let repertoire = save(&db, moves(&format!("{prefix} f8g7 e1g1 e8g8 d2d3")), None)?;
        save(&db, moves("g1f3 g7g6 g2g3 g8f6 f1g2 f8g7 e1g1 d7d6 c2c3"), Some(&repertoire))?;
        let surviving = save(&db, moves("g1f3 g7g6 g2g3 f8g7 f1g2 g8f6 e1g1 e8g8 d2d3"), Some(&repertoire))?;
        let query = BranchQuery {
            dataset: db::dataset(&db)?,
            revision: opening_replacement::revision(&db, &repertoire)?,
            repertoire: repertoire.clone(),
            color: "white".into(),
            moves: moves(&format!("{prefix} f8g7")),
        };
        let removed: String = db.query_row(
            "SELECT id FROM active_cards WHERE answers=json_array('c2c3')", [], |r| r.get(0),
        )?;
        db.execute("INSERT INTO learning VALUES (?1,3,5,300,400)", [&removed])?;
        let before = db.total_changes();
        let preview = preview_branch(&db, query.clone(), &|| false)?;
        assert_eq!(db.total_changes(), before);
        assert_eq!(preview["lines"], 2);
        assert_eq!(preview["removed"], 1);
        assert_eq!(preview["shared"], 2);
        assert_eq!(preview["archived"], 0);
        let trim = TrimBranch {
            branch: query,
            request: "d087dbcf-3219-4cfa-a729-000000000013".into(),
            preview: preview["basis"].as_str().unwrap().to_owned(),
        };
        let mut wire = serde_json::to_value(&trim)?;
        wire["kind"] = json!("trim_branch");
        assert!(matches!(
            serde_json::from_value::<crate::application::OpeningEditInput>(wire)?,
            crate::application::OpeningEditInput::Current(crate::application::OpeningEdit::TrimBranch(_))
        ));
        let command = trim.command_id()?;
        let input = ReplyCommand::Branch(trim.clone());
        let plan = input.prepare(&db, &|| Ok(()))?;
        assert!(matches!(submit(&mut db, input, true)?, Submission::Pending(_)));
        stage_plan(&mut db, &command, &plan)?;
        assert!(catalog::current_opening_reply(&db, &repertoire,
            &chess::position_id(&chess::position("")?))?.is_some());
        assert!(db.query_row("SELECT EXISTS(SELECT 1 FROM active_cards WHERE id=?1)",
            [&removed], |r| r.get::<_, bool>(0))?);
        drop(db);
        let writer = Writer::start(Database::init(&path)?, None)?;
        assert!(run_worker(path.clone(), writer.clone()).await?);
        let read = Database::read(&path)?;
        let Status::Saved { receipt } = read_status(&read, &command)? else {
            anyhow::bail!("Branch publication did not finish");
        };
        assert_eq!(receipt["kind"], "branch_trimmed");
        assert_eq!(receipt["lines"], 2);
        let position = chess::position_id(&chess::board_at(
            &chess::Route { fen: String::new(), moves: moves(prefix) }, 5)?);
        assert!(crate::opening_edges::support(&read, &repertoire, "white", &position, Some("f8g7"), 1)?.is_empty());
        // Both rewritten prefixes end at the former fork. The retained route
        // bypasses it and remains searchable to its end.
        let retained = chess::Route {
            fen: String::new(), moves: moves("g1f3 g7g6 g2g3 f8g7 f1g2 g8f6 e1g1 e8g8 d2d3"),
        };
        let fork = crate::opening_edges::support(&read, &repertoire, "white", &position, None, 4)?;
        assert_eq!(fork.len(), 2);
        for ply in 0..=retained.moves.len() {
            let key = chess::position_id(&chess::board_at(&retained, ply)?);
            let movement = retained.moves.get(ply).map(String::as_str);
            let support = crate::opening_edges::support(&read, &repertoire, "white", &key, movement, 4)?;
            assert!(support.contains(&(surviving.clone(), ply)), "missing retained edge at {ply}");
        }
        assert!(read.query_row("SELECT EXISTS(SELECT 1 FROM authored_openings WHERE id=?1)",
            [&surviving], |r| r.get::<_, bool>(0))?);
        assert_eq!(read.query_row("SELECT count(*) FROM active_cards WHERE answers=json_array('e1g1')",
            [], |r| r.get::<_, usize>(0))?, 1);
        assert!(!read.query_row("SELECT EXISTS(SELECT 1 FROM active_cards WHERE id=?1)",
            [&removed], |r| r.get::<_, bool>(0))?);
        assert_eq!(read.query_row("SELECT last_at FROM learning WHERE card_id=?1",
            [&removed], |r| r.get::<_, i64>(0))?, 300);
        writer.foreground(move |db| {
            let writes = db.total_changes();
            assert!(matches!(submit(db, ReplyCommand::Branch(trim), false)?,
                Submission::Saved(value) if value == receipt));
            assert_eq!(db.total_changes(), writes);
            Ok(())
        }).await?;
        Ok(())
    }

    #[test]
    fn branch_preview_is_fenced_by_disclosure_and_publication() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut db = Database::init(&temp.path().join("branch-fence.sqlite3"))?;
        let moves = |text: &str| text.split_whitespace().map(ToOwned::to_owned).collect();
        let repertoire = save(&db, moves("e2e4 e7e5 g1f3"), None)?;
        let mut query = BranchQuery {
            dataset: db::dataset(&db)?,
            revision: opening_replacement::revision(&db, &repertoire)?,
            repertoire: repertoire.clone(),
            color: "white".into(),
            moves: moves("e2e4"),
        };
        let preview = preview_branch(&db, query.clone(), &|| false)?;
        assert_eq!(preview["archived"], 1);
        let command = ReplyCommand::Branch(TrimBranch {
            branch: query.clone(),
            request: "d087dbcf-3219-4cfa-a729-000000000014".into(),
            preview: preview["basis"].as_str().unwrap().to_owned(),
        });
        save(&db, moves("e2e4 c7c5 g1f3"), Some(&repertoire))?;
        assert!(matches!(command.prepare(&db, &|| Ok(())),
            Err(error) if matches!(error.downcast_ref::<Rejected>(), Some(Rejected::Stale))));
        query.revision = opening_replacement::revision(&db, &repertoire)?;
        assert_eq!(preview_branch(&db, query.clone(), &|| false)?["archived"], 2);
        crate::opening_disclosure_tests::issue_blind_position(&mut db, &["e2e4", "e7e5"], "g1f3")?;
        let before = db.total_changes();
        assert!(preview_branch(&db, query, &|| false).unwrap_err().is::<OpeningAnswerWithheld>());
        assert_eq!(db.total_changes(), before);
        Ok(())
    }

    #[test]
    fn fresh_replacements_require_preview_and_retained_predecessor_requests_resume() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut db = Database::init(&temp.path().join("preview.sqlite3"))?;
        let line = save(&db, [String::from("e2e4")].to_vec(), None)?;
        let mut predecessor = update(&db, &line)?;
        predecessor.preview = None;
        let command = predecessor.command_id();
        assert!(submit(&mut db, predecessor.clone(), true).is_err());
        assert!(matches!(read_status(&db, &command)?, Status::Missing));
        db.execute(
            "INSERT INTO opening_reply_job(command,payload,expires_at,state) VALUES (?1,?2,?3,'pending')",
            (&command, serde_json::to_string(&predecessor)?, chrono::Utc::now().timestamp_millis() + 60_000),
        )?;
        assert!(matches!(submit(&mut db, predecessor, false)?, Submission::Pending(id) if id == command));
        Ok(())
    }

    fn stage_first(db: &mut Connection, input: &ReplaceReply) -> Result<String> {
        let command = input.command_id();
        assert!(matches!(
            submit(db, input.clone(), true)?,
            Submission::Pending(_)
        ));
        let plan = input.prepare(db, &|| Ok(()))?;
        stage_plan(db, &command, &plan)?;
        Ok(command)
    }

    fn stage_plan(db: &mut Connection, command: &str, plan: &ReplyEditPlan) -> Result<()> {
        let work = staging(plan);
        let tx = db.transaction_with_behavior(Immediate)?;
        let generation = opening_catalog::reserve(&tx, &plan.repertoire, &plan.color)?;
        let mut cursor = 0;
        for step in work.iter().take(STAGE_BATCH) {
            stage(&tx, command, plan, generation, *step)?;
            cursor += 1;
        }
        tx.execute("UPDATE opening_reply_job SET repertoire=?2,color=?3,generation=?4,base_generation=?5,reply_revision=?6,cursor=?7 WHERE command=?1",
            (command, &plan.repertoire, &plan.color, generation, plan.head, plan.reply_revision, cursor))?;
        tx.commit()?;
        Ok(())
    }

    #[test]
    fn replacement_publication_rechecks_newly_protected_affected_route() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut db = Database::init(&temp.path().join("blind-publication.sqlite3"))?;
        let moves = |text: &str| text.split_whitespace().map(ToOwned::to_owned).collect();
        let root = save(&db, moves("e2e4 c7c5 g1f3 b8c6 b1c3 g8f6 f1b5"), None)?;
        save(&db, moves("e2e4 c7c5 g1f3 b8c6 b1c3 e7e6 d2d4"), Some(&root))?;
        let mut input = update(&db, &root)?;
        input.ply = 4;
        input.movement = "c2c3".into();
        input.preview = None;
        let plan = input.prepare(&db, &|| Ok(()))?;
        input.preview = Some(input.preview_basis(&plan));
        let command = stage_first(&mut db, &input)?;
        let staged = pending(&db)?.unwrap();
        let count = staging(&plan).len();
        assert_eq!(staged.cursor, count);

        let lead = ["e2e4", "c7c5", "g1f3", "b8c6", "b1c3", "e7e6"];
        crate::opening_disclosure_tests::issue_blind_position(&mut db, &lead, "d2d4")?;
        let withheld = withheld_opening_positions(&db)?;
        assert_eq!(withheld.len(), 1);
        assert!(!chess::route_crosses_positions(&input.selection(&db)?.route, &withheld, &|| Ok(()))?);
        let before = db.total_changes();
        let (_signal, stop) = watch::channel(false);
        let rejection = publish(&mut db, &plan, &command, staged.generation.unwrap(), count,
            Instant::now() + Duration::from_secs(3), &stop)
            .expect_err("a newly protected affected sibling must prevent publication");
        assert!(rejection.is::<OpeningAnswerWithheld>(), "{rejection:#}");
        assert_eq!(db.total_changes(), before);
        assert_eq!(opening_catalog::head(&db, &plan.repertoire, &plan.color)?, plan.head);
        assert!(matches!(read_status(&db, &command)?, Status::Pending));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removal_publication_rechecks_newly_protected_affected_route() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("blind-removal-publication.sqlite3");
        let mut db = Database::init(&path)?;
        let lead = ["e2e4", "c7c5", "g1f3", "b8c6", "b1c3", "e7e6"];
        let moves = [&lead[..], &["d2d4"]].concat();
        let repertoire = save(&db, moves.iter().map(|movement| (*movement).into()).collect(), None)?;
        let stored = chess::Route {
            fen: String::new(),
            moves: moves.iter().map(|movement| (*movement).to_owned()).collect(),
        };
        let removed_position = chess::position_id(&chess::board_at(&stored, 4)?);
        let card = catalog::current_opening_reply(&db, &repertoire, &removed_position)?
            .context("Expected the saved Sicilian reply")?.id;
        let version = catalog::card_editor_basis(&db, &card)?
            .and_then(|basis| basis.opening)
            .context("Expected the saved reply version")?;
        let dataset = db::dataset(&db)?;
        let preview = crate::study_card_actions::preview_opening_removal(
            &mut db,
            crate::opening_reply_edit::RemoveQuery {
                dataset: dataset.clone(),
                card: card.clone(),
                version: crate::card_revision::opening_version(version.0, &version.1),
            },
            &|| false,
        )?;
        let request = || ReplyCommand::Remove(RemoveReply {
            dataset: dataset.clone(),
            card: card.clone(),
            request: "d087dbcf-3219-4cfa-a729-000000000002".into(),
            preview: preview.basis.clone(),
        });
        let command = request().id()?;
        let plan = request().prepare(&db, &|| Ok(()))?;
        assert!(matches!(submit(&mut db, request(), true)?, Submission::Pending(_)));
        stage_plan(&mut db, &command, &plan)?;
        let staged = pending(&db)?.unwrap();
        let count = staging(&plan).len();
        assert_eq!(staged.cursor, count);

        crate::opening_disclosure_tests::issue_blind_position(&mut db, &lead, "d2d4")?;
        let withheld = withheld_opening_positions(&db)?;
        assert_eq!(withheld.len(), 1);
        assert_ne!(withheld[0], removed_position);
        let before = db.total_changes();
        let (_signal, stop) = watch::channel(false);
        let rejection = publish(&mut db, &plan, &command, staged.generation.unwrap(), count,
            Instant::now() + Duration::from_secs(3), &stop)
            .expect_err("new disclosure must block removal of an affected continuation");
        assert!(rejection.is::<OpeningAnswerWithheld>(), "{rejection:#}");
        assert_eq!(db.total_changes(), before);
        assert_eq!(opening_catalog::head(&db, &plan.repertoire, &plan.color)?, plan.head);
        assert!(matches!(submit(&mut db, request(), false)?, Submission::Pending(found) if found == command));

        let retry = request();
        let writer = Writer::start(db, None)?;
        assert!(run_worker(path.clone(), writer.clone()).await?);
        let read = Database::read(&path)?;
        assert!(matches!(read_status(&read, &command)?,
            Status::Failed { code, .. } if code == "opening_answer_withheld"));
        assert!(matches!(
            writer.foreground(move |db| submit(db, retry, false)).await?,
            Submission::Failed { code, .. } if code == "opening_answer_withheld"
        ));
        assert_eq!(opening_catalog::head(&read, &plan.repertoire, &plan.color)?, plan.head);
        assert_eq!(live_count(&read, &repertoire)?, 1);
        Ok(())
    }

    async fn run_worker(path: PathBuf, writer: Writer) -> Result<bool> {
        tokio::task::spawn_blocking(move || {
            let (_signal, shutdown) = watch::channel(false);
            work(&path, &writer, &shutdown)
        })
        .await?
    }

    fn live_count(db: &Connection, repertoire: &str) -> Result<usize> {
        Ok(db.query_row(
            "SELECT count(*) FROM authored_openings WHERE repertoire_id=?1",
            [repertoire],
            |r| r.get(0),
        )?)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removal_publishes_one_shared_prefix_and_preserves_accepted_history() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("remove-opening.sqlite3");
        let mut db = Database::init(&path)?;
        let moves = |list: &[&str]| list.iter().map(|movement| (*movement).to_owned()).collect();
        let common = ["e2e4", "e7e5", "g1f3"];
        let first = ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4"];
        let second = ["e2e4", "e7e5", "g1f3", "g8f6", "f3e5"];
        let unrelated = ["e2e4", "c7c5", "g1f3"];
        let repertoire = save(&db, moves(&first), None)?;
        save(&db, moves(&second), Some(&repertoire))?;
        let unaffected = save(&db, moves(&unrelated), Some(&repertoire))?;
        let position = chess::position_id(&chess::board_at(
            &chess::Route {
                fen: String::new(),
                moves: moves(&common),
            },
            2,
        )?);
        let card = catalog::current_opening_reply(&db, &repertoire, &position)?
            .unwrap()
            .id;
        let basis = catalog::card_editor_basis(&db, &card)?
            .unwrap()
            .opening
            .unwrap();
        let version = crate::card_revision::opening_version(basis.0, &basis.1);
        let dataset = db::dataset(&db)?;
        let interrupted = std::cell::Cell::new(0);
        let cancelled = crate::opening_reply_edit::preview_removal(
            &mut db,
            crate::opening_reply_edit::RemoveQuery {
                dataset: dataset.clone(),
                card: card.clone(),
                version: version.clone(),
            },
            &|| {
                interrupted.set(interrupted.get() + 1);
                interrupted.get() >= 2
            },
        );
        assert!(
            cancelled
                .err()
                .is_some_and(|error| error.is::<crate::optional_read::Unavailable>())
        );
        assert_eq!(live_count(&db, &repertoire)?, 3);
        let preview = crate::opening_reply_edit::preview_removal(
            &mut db,
            crate::opening_reply_edit::RemoveQuery {
                dataset: dataset.clone(),
                card: card.clone(),
                version: version.clone(),
            },
            &|| false,
        )?;
        assert_eq!(preview.affected.len(), 2);
        assert!(preview.affected.iter().all(|line| line.keep == Some(2)));
        study_marks::mark(&db, &card, &version)?;
        db.execute("INSERT INTO learning VALUES (?1,3,5,300,400)", [&card])?;
        let writer = Writer::start(db, None)?;
        let command = writer
            .foreground(move |db| {
                let request = RemoveReply {
                    dataset,
                    card,
                    preview: preview.basis,
                    request: "d087dbcf-3219-4cfa-a729-000000000001".into(),
                };
                let command = request.command_id();
                assert!(matches!(
                    submit(db, ReplyCommand::Remove(request), true)?,
                    Submission::Pending(_)
                ));
                Ok(command)
            })
            .await?;
        assert!(run_worker(path.clone(), writer.clone()).await?);
        let read = Database::read(&path)?;
        let Status::Saved { receipt } = read_status(&read, &command)? else {
            anyhow::bail!("Expected a saved removal");
        };
        assert_eq!(receipt["kind"], "removed");
        assert_eq!(live_count(&read, &repertoire)?, 2);
        assert!(catalog::current_opening_reply(&read, &repertoire, &position)?.is_none());
        assert!(read.query_row(
            "SELECT EXISTS(SELECT 1 FROM authored_openings WHERE id=?1)",
            [&unaffected],
            |r| r.get::<_, bool>(0)
        )?);
        assert!(read.query_row("SELECT EXISTS(SELECT 1 FROM learning l JOIN cards c ON c.id=l.card_id WHERE c.position_id=?1)", [&position], |r| r.get::<_, bool>(0))?);
        assert_eq!(
            read.query_row("SELECT count(*) FROM study_card_marks", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn publication_resumes_and_replaces_1354_routes_as_one_effect() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("large-edit.sqlite3");
        let mut db = Database::init(&path)?;
        let tx = db.transaction()?;
        let root = save(&tx, vec!["e2e4".into()], None)?;
        let base = chess::Route {
            fen: String::new(),
            moves: vec!["e2e4".into()],
        };
        let mut total = 1;
        'lines: for black in chess::legal(&chess::board_at(&base, 1)?) {
            let mut branch = base.clone();
            branch.moves.push(black);
            let white = chess::legal(&chess::board_at(&branch, 2)?)
                .into_iter()
                .next()
                .context("Test branch has no learner reply")?;
            branch.moves.push(white);
            for black in chess::legal(&chess::board_at(&branch, 3)?) {
                let mut continuation = branch.clone();
                continuation.moves.push(black);
                let moves = chess::legal(&chess::board_at(&continuation, 4)?);
                let Some(white) = moves.into_iter().next() else {
                    continue;
                };
                continuation.moves.push(white);
                for reply in chess::legal(&chess::board_at(&continuation, 5)?) {
                    let mut moves = continuation.moves.clone();
                    moves.push(reply);
                    save(&tx, moves, Some(&root))?;
                    total += 1;
                    if total == 1354 {
                        break 'lines;
                    }
                }
            }
        }
        assert_eq!(total, 1354);
        tx.commit()?;
        let input = update(&db, &root)?;
        let command = stage_first(&mut db, &input)?;
        assert_eq!(live_count(&db, &root)?, 1354);
        let old: String = db.query_row(
            "SELECT id FROM active_cards WHERE answers=json_array('e2e4')",
            [],
            |r| r.get(0),
        )?;
        let new: String = db.query_row("SELECT id FROM cards WHERE answers=json_array('d2d4') AND position_id=(SELECT position_id FROM cards WHERE id=?1)", [&old], |r| r.get(0))?;
        assert!(!queue_store::can_repeat(&db, &new)?);
        drop(db);
        let writer = Writer::start(Database::init(&path)?, None)?;
        assert!(run_worker(path.clone(), writer.clone()).await?);
        let read = Database::read(&path)?;
        assert_eq!(live_count(&read, &root)?, 1);
        assert!(!queue_store::can_repeat(&read, &old)?);
        assert!(queue_store::can_repeat(&read, &new)?);
        let root_route: String = read.query_row(
            "SELECT route FROM authored_openings WHERE repertoire_id=?1",
            [&root],
            |r| r.get(0),
        )?;
        assert_eq!(
            serde_json::from_str::<chess::Route>(&root_route)?.moves,
            ["d2d4"]
        );
        let Status::Saved { receipt } = read_status(&read, &command)? else {
            panic!("Expected receipt")
        };
        let sent = writer
            .foreground(move |db| submit(db, input, false))
            .await?;
        assert!(matches!(sent, Submission::Saved(repeated) if repeated == receipt));
        assert_eq!(live_count(&read, &root)?, 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replaced_then_restored_reply_cannot_revive_the_open_study_prompt() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("reply-incarnation.sqlite3");
        let mut db = Database::init(&path)?;
        let root = save(&db, vec!["e2e4".into()], None)?;
        let independent = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Independent continuation".into(),
                color: "white".into(),
                route: chess::Route {
                    fen: String::new(),
                    moves: ["g1f3", "g8f6", "g2g3"].map(String::from).to_vec(),
                },
                start_at: 2,
            },
            Some(&root),
        )?;
        let now = chrono::Utc::now().timestamp();
        let old: String = db.query_row(
            "SELECT id FROM active_cards WHERE repertoire_id=?1 AND answers=json_array('e2e4')",
            [&root],
            |row| row.get(0),
        )?;
        db.execute(
            "INSERT INTO learning VALUES(?1,4.0,2.0,?2,?3)",
            (&old, now - 172_800, now - 86_400),
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let prompt = serde_json::to_value(
            crate::review::next_at(
                &mut db,
                crate::study::Next {
                    after: None,
                    dataset: None,
                },
                now,
            )?
            .context("Expected Study prompt")?,
        )?;
        assert_eq!(prompt["opening"]["phase"], "prompt");
        let run = prompt["opening"]["run"]
            .as_i64()
            .context("Expected opening run")?;
        let study_revision = prompt["opening"]["revision"]
            .as_i64()
            .context("Expected Study revision")?;
        let dataset = db::dataset(&db)?;
        let writer = Writer::start(db, None)?;
        let read = Database::read(&path)?;
        let request = |line: &str, ply: usize, movement: &str| -> Result<ReplaceReply> {
            let mut input = ReplaceReply {
                preview: None,
                dataset: dataset.clone(),
                request: "5630cafe-0d11-4a12-8001-000000000009".into(),
                line_id: line.into(),
                revision: opening_replacement::revision(&read, &root)?,
                ply,
                movement: movement.into(),
            };
            input.preview = Some(input.preview_basis(&input.prepare(&read, &|| Ok(()))?));
            Ok(input)
        };
        let attempted = request(&root, 0, "d2d4")?;
        let refusal = writer
            .foreground(move |db| submit(db, attempted, true))
            .await
            .err()
            .context("a blind prompt must prevent the authoring operation")?;
        assert!(refusal.is::<OpeningAnswerWithheld>());
        // Inject the old Catalog transition to exercise retained Study after the original
        // reply's incarnation was superseded by a predecessor.
        let publish_predecessor = async |plan: ReplyEditPlan| -> Result<String> {
            writer.foreground(move |db| {
                let tx = db.transaction_with_behavior(Immediate)?;
                let generation = opening_catalog::reserve(&tx, &plan.repertoire, &plan.color)?;
                for step in staging(&plan) {
                    if !matches!(step, Stage::RetiredReply(_)) {
                        stage(&tx, "", &plan, generation, step)?;
                    }
                }
                assert!(opening_catalog::publish(
                    &tx,
                    &plan.repertoire,
                    &plan.color,
                    plan.head,
                    generation,
                    plan.revision,
                    plan.reply_revision,
                )?);
                let line = plan.destination.unwrap().line;
                tx.commit()?;
                Ok(line)
            }).await
        };
        // A predecessor generation change by itself does not expire a retained reply.
        let plan = request(&independent, 2, "c2c4")?.prepare(&read, &|| Ok(()))?;
        publish_predecessor(plan).await?;
        assert_eq!(
            serde_json::to_value(crate::opening_line::current_at(&read, now)?)?["opening"]["phase"],
            "prompt"
        );
        assert_eq!(opening_catalog::reply_epoch(&read, &old)?, Some(0));

        let plan = request(&root, 0, "d2d4")?.prepare(&read, &|| Ok(()))?;
        let changed = publish_predecessor(plan).await?;
        assert_eq!(opening_catalog::reply_epoch(&read, &old)?, None);
        let plan = request(&changed, 0, "e2e4")?.prepare(&read, &|| Ok(()))?;
        let restored = publish_predecessor(plan).await?;
        assert_eq!(restored, root);
        assert!(opening_catalog::reply_epoch(&read, &old)?.is_some_and(|epoch| epoch > 0));
        let passive = serde_json::to_value(crate::opening_line::current_at(&read, now)?)?;
        let submit_play = async || {
            let input = crate::opening_line::Command {
                dataset: dataset.clone(),
                run,
                revision: study_revision,
                action: json!({"kind":"play","movement":"e2e4"}),
            };
            writer
                .foreground(move |db| crate::review::opening_command_at(db, input, now))
                .await
        };
        let reply = submit_play().await?;
        assert_eq!(reply["view"]["opening"]["phase"], "changed");
        assert_eq!(passive["opening"]["phase"], "changed");
        assert_eq!(reply["view"]["opening"]["assessment"], Value::Null);
        assert_eq!(submit_play().await?, reply);
        assert_eq!(
            read.query_row(
                "SELECT count(*) FROM attempts WHERE card_id=?1 AND result IS NOT NULL",
                [&old],
                |row| row.get::<_, usize>(0),
            )?,
            0
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cleanup_reclaims_only_queue_projections_still_withdrawn() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("retire-edit.sqlite3");
        let mut db = Database::init(&path)?;
        let original = ["e2e4", "e7e5", "g1f3"].map(String::from).to_vec();
        let root = save(&db, original.clone(), None)?;
        let opening_card = |db: &Connection, movement: &str| -> Result<String> {
            Ok(db.query_row(
                "SELECT id FROM active_cards WHERE repertoire_id=?1 AND answers=json_array(?2)",
                (&root, movement),
                |row| row.get(0),
            )?)
        };
        let first = opening_card(&db, "e2e4")?;
        let downstream = opening_card(&db, "g1f3")?;
        db.execute("INSERT INTO learning VALUES(?1,4.0,2.0,100,200)", [&first])?;
        let learning = db::learning_snapshot(&db, &first)?;
        let input = update(&db, &root)?;
        let command = input.command_id();
        assert!(matches!(
            submit(&mut db, input, true)?,
            Submission::Pending(_)
        ));

        let writer = Writer::start(db, None)?;
        assert!(run_worker(path.clone(), writer.clone()).await?);
        let read = Database::read(&path)?;
        assert!(matches!(
            read_status(&read, &command)?,
            Status::Saved { .. }
        ));
        assert!(!queue_store::can_repeat(&read, &first)?);
        assert!(!queue_store::can_repeat(&read, &downstream)?);
        let still_queued = |card: &str| -> Result<bool> {
            Ok(read.query_row(
                "SELECT EXISTS(SELECT 1 FROM prepared_queue WHERE card_id=?1 AND active=1)",
                [card],
                |row| row.get(0),
            )?)
        };
        assert!(still_queued(&first)?);
        assert!(still_queued(&downstream)?);

        let board = chess::board_at(
            &chess::Route {
                fen: String::new(),
                moves: original,
            },
            2,
        )?;
        writer
            .foreground(move |db| {
                catalog::save_opening(
                    db,
                    &catalog::OpeningInput {
                        name: "Independently restored continuation".into(),
                        color: "white".into(),
                        route: chess::Route {
                            fen: chess::fen(&board),
                            moves: vec!["g1f3".into()],
                        },
                        start_at: 0,
                    },
                    Some(&root),
                )
            })
            .await?;
        assert!(queue_store::can_repeat(&read, &downstream)?);

        while run_worker(path.clone(), writer.clone()).await? {}
        assert!(!still_queued(&first)?);
        assert!(still_queued(&downstream)?);
        assert!(queue_store::can_repeat(&read, &downstream)?);
        assert_eq!(db::learning_snapshot(&read, &first)?, learning);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn competing_authoring_closes_stale_job_without_partial_visibility() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("stale-edit.sqlite3");
        let mut db = Database::init(&path)?;
        let root = save(
            &db,
            ["e2e4", "e7e5", "g1f3"].map(String::from).to_vec(),
            None,
        )?;
        let input = update(&db, &root)?;
        let command = stage_first(&mut db, &input)?;
        let added = save(
            &db,
            ["e2e4", "c7c5", "g1f3"].map(String::from).to_vec(),
            Some(&root),
        )?;
        drop(db);
        let writer = Writer::start(Database::init(&path)?, None)?;
        assert!(run_worker(path.clone(), writer).await?);
        let read = Database::read(&path)?;
        assert!(
            matches!(read_status(&read, &command)?, Status::Failed { code, .. } if code == "stale_opening_edit")
        );
        assert_eq!(live_count(&read, &root)?, 2);
        assert!(read.query_row(
            "SELECT EXISTS(SELECT 1 FROM authored_openings WHERE id=?1)",
            [&added],
            |r| r.get::<_, bool>(0)
        )?);
        assert!(opening_replacement::receipt(&read, &command)?.is_none());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resumed_stage_rejects_new_published_import_prefix_with_same_line_revision()
    -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("stale-prefix-edit.sqlite3");
        let mut db = Database::init(&path)?;
        let root = save(
            &db,
            ["e2e4", "e7e5", "g1f3"].map(String::from).to_vec(),
            None,
        )?;
        let input = update(&db, &root)?;
        let mut previewed = input.clone();
        previewed.preview = Some(previewed.preview_basis(&previewed.prepare(&db, &|| Ok(()))?));
        assert!(previewed.prepare(&db, &|| Ok(())).is_ok());
        let command = stage_first(&mut db, &input)?;
        let plan = catalog::prepare_opening(&catalog::OpeningInput {
            name: "An import in progress".into(),
            color: "white".into(),
            route: chess::Route {
                fen: String::new(),
                moves: ["e2e4", "c7c5", "g1f3"].map(String::from).to_vec(),
            },
            start_at: 2,
        })?;
        let card = &plan.cards[0];
        let prefix = card.id(&root);
        catalog::insert_reply_payload(&db, &plan.name, &plan.color, &root, &prefix, card, false)?;
        assert_eq!(opening_replacement::revision(&db, &root)?, input.revision);
        assert!(matches!(
            previewed.prepare(&db, &|| Ok(())).err().and_then(|error| error.downcast().ok()),
            Some(Rejected::Stale)
        ));
        drop(db);
        let writer = Writer::start(Database::init(&path)?, None)?;
        assert!(run_worker(path.clone(), writer).await?);
        let read = Database::read(&path)?;
        assert!(
            matches!(read_status(&read, &command)?, Status::Failed { code, .. } if code == "stale_opening_edit")
        );
        assert_eq!(live_count(&read, &root)?, 1);
        assert!(queue_store::can_repeat(&read, &prefix)?);
        assert!(opening_replacement::receipt(&read, &command)?.is_none());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn schema_52_reclaims_only_unpublished_queue_rows_from_saved_reply_jobs() -> Result<()> {
        for version in [50, 51] {
            retained_queue_projection(version).await?;
        }
        Ok(())
    }

    async fn retained_queue_projection(version: i32) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("retained-reply-repair.sqlite3");
        let mut predecessor = Database::predecessor(&path, version)?;
        Database::add_card_action_fixture(&predecessor)?;
        // The current worker seeds the predecessor's real saved receipt. Its
        // independent reader and writer both need these fixture-only capabilities.
        predecessor.execute_batch(
            "ALTER TABLE prepared_queue ADD COLUMN opening_due_at INTEGER;
             DROP VIEW temp.opening_drill_path_input;
             CREATE VIEW opening_drill_path_input AS
             SELECT id,repertoire_id,color,
                    coalesce(octet_length(canonical_route)<=32768,0) AS available,
                    CASE WHEN octet_length(canonical_route)<=32768 THEN drill_root END AS drill_root,
                    CASE WHEN octet_length(canonical_route)<=32768 THEN drill_path END AS drill_path
             FROM openings;",
        )?;
        let original = ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4"]
            .map(String::from)
            .to_vec();
        let root = save(&predecessor, original.clone(), None)?;
        let other = save(&predecessor, vec!["e2e4".into()], None)?;
        let card = |db: &Connection, repertoire: &str, movement: &str| -> Result<String> {
            Ok(db.query_row(
                "SELECT id FROM active_cards WHERE repertoire_id=?1 AND answers=json_array(?2)",
                (repertoire, movement),
                |row| row.get(0),
            )?)
        };
        let withdrawn = card(&predecessor, &root, "e2e4")?;
        let restored = card(&predecessor, &root, "g1f3")?;
        let reserved = card(&predecessor, &root, "f1c4")?;
        let unrelated = card(&predecessor, &other, "e2e4")?;
        predecessor.execute(
            "INSERT INTO learning VALUES(?1,4.0,2.0,100,200)",
            [&withdrawn],
        )?;
        let learning = db::learning_snapshot(&predecessor, &withdrawn)?;
        let dataset = db::dataset(&predecessor)?;
        let input = update(&predecessor, &root)?;
        let command = input.command_id();
        assert!(matches!(
            submit(&mut predecessor, input, true)?,
            Submission::Pending(_)
        ));
        let writer = Writer::start(predecessor, None)?;
        assert!(run_worker(path.clone(), writer.clone()).await?);
        let old = Database::read(&path)?;
        let status = read_status(&old, &command)?;
        let Status::Saved { receipt } = status else {
            anyhow::bail!(
                "Replacement did not publish on schema {version}: {}",
                serde_json::to_string(&status)?
            );
        };
        let replacement = card(&old, &root, "d2d4")?;
        let mut seed = Database::open(&path)?;
        let now = chrono::Utc::now().timestamp();
        let board = chess::board_at(
            &chess::Route {
                fen: String::new(),
                moves: original,
            },
            2,
        )?;
        catalog::save_opening(
            &seed,
            &catalog::OpeningInput {
                name: "Restored from its own position".into(),
                color: "white".into(),
                route: chess::Route {
                    fen: chess::fen(&board),
                    moves: vec!["g1f3".into()],
                },
                start_at: 0,
            },
            Some(&root),
        )?;
        // Capture the settled predecessor turn: the old cleanup cancelled
        // reservations and consumed this retirement marker, but kept the
        // active Queue projection. A separate reservation is still pending.
        seed.execute(
            "DELETE FROM opening_reply_job_retirement WHERE command=?1 AND card=?2",
            (&command, &withdrawn),
        )?;
        seed.execute(
            "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at,obligation)
             SELECT card_id,kind,availability_version,0,0,NULL FROM prepared_queue WHERE card_id=?1",
            [&reserved],
        )?;
        let unrelated_projection = |db: &Connection, id: &str| -> Result<(i64, i64, i64)> {
            Ok(db.query_row(
                "SELECT active,reserved,availability_version FROM prepared_queue WHERE card_id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        };
        let still_current = unrelated_projection(&seed, &restored)?;
        let still_reserved = unrelated_projection(&seed, &reserved)?;
        let other_repertoire = unrelated_projection(&seed, &unrelated)?;
        assert_eq!(unrelated_projection(&seed, &withdrawn)?.0, 1);
        assert!(!queue_store::can_repeat(&seed, &withdrawn)?);
        assert_eq!(db::Database::version(&seed)?, version);
        queue_store::requeue_corrected_opening(&seed, &replacement, false, now)?;
        while !queue_store::seed_batch(&mut seed)? {}
        Database::remove_card_action_fixture(&seed)?;
        seed.execute_batch(
            "ALTER TABLE prepared_queue DROP COLUMN opening_due_at;
             DROP VIEW opening_drill_path_input;",
        )?;
        drop(seed);
        drop(old);
        drop(writer);

        Database::migrate_games(&path)?;
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        assert_eq!(Database::version(&db)?, db::SCHEMA);
        assert_eq!(db::dataset(&db)?, dataset);
        assert_eq!(db::learning_snapshot(&db, &withdrawn)?, Some(learning.unwrap().with_retention(crate::learning_store::retention(&db)?)?));
        assert!(
            matches!(read_status(&db, &command)?, Status::Saved { receipt: stored } if stored == receipt)
        );
        let withdrawn_projection: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM prepared_queue WHERE card_id=?1)",
            [&withdrawn],
            |row| row.get(0),
        )?;
        assert!(!withdrawn_projection);
        assert_eq!(unrelated_projection(&db, &restored)?, still_current);
        assert_eq!(unrelated_projection(&db, &reserved)?, still_reserved);
        assert_eq!(unrelated_projection(&db, &unrelated)?, other_repertoire);
        assert!(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM queue_pending WHERE card_id=?1)",
            [&reserved],
            |row| row.get::<_, bool>(0)
        )?);

        daily_store::prepare_test_day(&mut db, now)?;
        let view = crate::review::next_at(
            &mut db,
            crate::study::Next {
                after: None,
                dataset: Some(dataset),
            },
            now,
        )?
        .context("Expected the addressed replacement in Study")?;
        let selected: String = db.query_row(
            "SELECT r.target FROM opening_session_current c JOIN opening_session_run r ON r.id=c.run",
            [], |row| row.get(0),
        )?;
        assert_eq!(selected, replacement);
        assert_eq!(view.kind, "opening");
        Ok(())
    }
}
