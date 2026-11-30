//! Explicit per-line approval and durable, bounded background publication.
use super::*;
use anyhow::Context;
use rusqlite::{OptionalExtension, params};
use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Semaphore, watch};

const LIMIT: usize = 4096;
const PAGE_SIZE: usize = 25;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    edit: Edit,
    command: String,
    offset: usize,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    edit: Edit,
    command: String,
    preview: String,
    approved: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    dataset: String,
    command: String,
}

fn identity(edit: &Edit, replacement: &Replacement) -> Result<String> {
    let facts = replacement
        .impact
        .iter()
        .map(opening_replacement::ChangedLine::approval_facts)
        .collect::<Vec<_>>();
    Ok(chess::id(&[
        "approved-study-edit-v1",
        &edit.command()?,
        &serde_json::to_string(&facts)?,
    ]))
}

pub(super) fn first_page(db: &Connection, edit: &Edit, replacement: &Replacement) -> Result<Value> {
    Ok(json!({
        "large_command": identity(edit, replacement)?,
        "large_available": replacement.fits(db, LIMIT)?,
        "impact": replacement.impact.iter().take(PAGE_SIZE).collect::<Vec<_>>(),
    }))
}

pub async fn page(database: PathBuf, slots: Arc<Semaphore>, request: Page) -> ApiResult {
    let result = prepare(
        &slots,
        || ApiError(writer::Unavailable.into()),
        move || {
            let mut db = Database::read(&database)?;
            let tx = db.transaction()?;
            let replacement = plan(&tx, &request.edit)?;
            ensure!(
                identity(&request.edit, &replacement)? == request.command,
                Stale
            );
            ensure!(
                request.offset < replacement.impact.len()
                    && request.offset.is_multiple_of(PAGE_SIZE),
                "Choose a valid impact page."
            );
            let impact = replacement
                .impact
                .iter()
                .skip(request.offset)
                .take(PAGE_SIZE)
                .collect::<Vec<_>>();
            Ok(json!({"command":request.command,"offset":request.offset,"impact":impact}))
        },
    )
    .await?;
    Ok(Json(result))
}

fn retained_basis(db: &Connection, edit: &Edit) -> Result<study_store::CompletedOpening> {
    let (basis, issued) = opening_basis(db, &edit.basis.address, true)?;
    ensure!(basis == edit.basis, Stale);
    Ok(issued)
}

fn validate(db: &Connection, input: &Approval, retained: bool) -> Result<Replacement> {
    let replacement = if retained {
        plan_issued(db, &input.edit, &retained_basis(db, &input.edit)?)?
    } else {
        plan(db, &input.edit)?
    };
    ensure!(identity(&input.edit, &replacement)? == input.preview, Stale);
    let expected: BTreeSet<_> = replacement.impact.iter().map(|line| &line.id).collect();
    let approved: BTreeSet<_> = input.approved.iter().collect();
    ensure!(
        expected == approved && approved.len() == input.approved.len(),
        "Approve every affected continuation exactly once."
    );
    ensure!(
        replacement.fits(db, LIMIT)?,
        opening_replacement::OverBudget
    );
    Ok(replacement)
}

fn state(db: &Connection, address: &Status) -> Result<Value> {
    ensure!(crate::db::dataset(db)? == address.dataset, Stale);
    let found: Option<(String, Option<String>)> = db
        .query_row(
            "SELECT state,error FROM approved_opening_edit WHERE dataset=?1 AND command=?2",
            params![address.dataset, address.command],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (state, error) = found.unwrap_or_else(|| ("missing".into(), None));
    Ok(json!({"command":address.command,"state":state,"error":error}))
}

pub async fn status(database: PathBuf, address: Status) -> ApiResult {
    let result = optional_read::read_value(Reader::StudyMovePreview, database, move |db, _| {
        state(db, &address)
    })
    .await
    .map_err(ApiError)?;
    Ok(Json(result))
}

fn prior(db: &Connection, address: &Status, payload: &str) -> Result<Option<Value>> {
    ensure!(crate::db::dataset(db)? == address.dataset, Stale);
    let original: Option<String> = db
        .query_row(
            "SELECT payload FROM approved_opening_edit WHERE dataset=?1 AND command=?2",
            params![address.dataset, address.command],
            |row| row.get(0),
        )
        .optional()?;
    original
        .map(|original| {
            ensure!(original == payload, "Retry with the original approvals.");
            state(db, address)
        })
        .transpose()
}

pub async fn submit(
    database: PathBuf,
    writer: writer::Writer,
    slots: Arc<Semaphore>,
    mut input: Approval,
) -> ApiResult {
    if input.command.len() != 36
        || !input
            .command
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b'-')
    {
        return Err(ApiError(anyhow::anyhow!(
            "Invalid approval submission identity."
        )));
    }
    input.approved.sort_unstable();
    let address = Status {
        dataset: input.edit.basis.address.dataset.clone(),
        command: input.command.clone(),
    };
    let prepared = prepare(
        &slots,
        || ApiError(writer::Unavailable.into()),
        move || {
            let payload = serde_json::to_string(&input)?;
            let mut db = Database::read(&database)?;
            let tx = db.transaction()?;
            if let Some(reply) = prior(&tx, &address, &payload)? {
                return Ok(Err(reply));
            }
            let replacement = validate(&tx, &input, false)?;
            ensure!(
                replacement.over_budget,
                "Use the ordinary save for this edit."
            );
            Ok(Ok((address, payload, input.edit)))
        },
    )
    .await?;
    let (address, payload, edit) = match prepared {
        Ok(prepared) => prepared,
        Err(reply) => return Ok(Json(reply)),
    };
    crate::application::accept(&writer, move |db| {
        if let Some(reply) = prior(db, &address, &payload)? {
            return Ok(reply);
        }
        matching(db, &edit.basis)?;
        let inserted = db.execute(
            "INSERT INTO approved_opening_edit(dataset,command,payload,state)
             VALUES(?1,?2,?3,'queued') ON CONFLICT DO NOTHING",
            params![address.dataset, address.command, payload],
        )?;
        ensure!(inserted == 1, writer::Unavailable);
        state(db, &address)
    })
    .await
}

fn publish(db: &mut Connection, input: &Approval, replacement: &Replacement) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    retained_basis(&tx, &input.edit)?;
    let before = tx.total_changes();
    opening_replacement::apply_with_limit(&tx, &input.edit.basis.repertoire, replacement, LIMIT)?;
    ensure!(
        finish(&tx, input, "saved", None)? == 1,
        "Approved edit is no longer queued."
    );
    ensure!(
        tx.total_changes() - before <= LIMIT as u64,
        opening_replacement::OverBudget
    );
    tx.commit()?;
    Ok(())
}

fn finish(db: &Connection, input: &Approval, state: &str, error: Option<&str>) -> Result<usize> {
    if crate::db::dataset(db)? != input.edit.basis.address.dataset {
        return Ok(0);
    }
    Ok(db.execute(
        "UPDATE approved_opening_edit SET state=?3,error=?4
         WHERE dataset=?1 AND command=?2 AND state IN ('queued','applying')",
        params![
            input.edit.basis.address.dataset,
            input.command,
            state,
            error
        ],
    )?)
}

fn run_one(
    database: &std::path::Path,
    writer: &writer::Writer,
    shutdown: &watch::Receiver<bool>,
) -> Result<()> {
    let mut db = Database::read(database)?;
    let tx = db.transaction()?;
    let dataset = crate::db::dataset(&tx)?;
    let pending: Option<String> = tx.query_row(
        "SELECT payload FROM approved_opening_edit WHERE dataset=?1 AND state IN ('queued','applying')",
        [dataset], |r| r.get(0),
    ).optional()?;
    let Some(payload) = pending else {
        return Ok(());
    };
    let input: Approval =
        serde_json::from_str(&payload).context("Invalid retained opening approval")?;
    drop(tx);
    let deadline = Instant::now() + Duration::from_secs(10);
    let claimed = input.clone();
    let started = writer.recovery_until(
        Instant::now() + Duration::from_secs(2),
        shutdown,
        move |db| Ok(finish(db, &claimed, "applying", None)? == 1),
    )?;
    if !started {
        return Ok(());
    }
    let tx = db.transaction()?;
    let prepared = validate(&tx, &input, true);
    drop(tx);
    writer.recovery_until(
        Instant::now() + Duration::from_secs(2),
        shutdown,
        move |db| {
            db.progress_handler(1000, Some(move || Instant::now() >= deadline));
            let result = match &prepared {
                _ if Instant::now() >= deadline => {
                    Err(anyhow::anyhow!("Approved edit exceeded its deadline."))
                }
                Ok(replacement) => publish(db, &input, replacement),
                Err(error) => Err(anyhow::anyhow!("{error:#}")),
            };
            db.progress_handler(0, None::<fn() -> bool>);
            if let Err(error) = result {
                eprintln!("Approved opening edit failed: {error:#}");
                finish(
                    db,
                    &input,
                    "failed",
                    Some("The approved edit was not applied. Preview it again."),
                )?;
            }
            Ok(())
        },
    )
}

pub fn start(
    database: PathBuf,
    writer: writer::Writer,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let runtime = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .name("tempo-approved-opening-edit".into())
        .spawn(move || {
            let _runtime = runtime.enter();
            while !*shutdown.borrow() {
                if let Err(error) = run_one(&database, &writer, &shutdown)
                    && !error.is::<writer::Unavailable>()
                {
                    eprintln!("Approved opening edit recovery failed: {error:#}");
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::study_move_review::tests::{answer, issue, opening, position};

    #[tokio::test(flavor = "multi_thread")]
    async fn approval_is_complete_and_atomic_after_restart() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("study.sqlite3");
        let mut db = Database::init(&path)?;
        let main = opening("Main", "e2e4", 0);
        let repertoire = catalog::save_opening(&db, &main, None)?;
        for reply in chess::legal(&chess::board_at(&main.route, 1)?) {
            catalog::save_opening(
                &db,
                &opening("Duplicate name", &format!("e2e4 {reply} g1f3"), 0),
                Some(&repertoire),
            )?;
        }
        let root = position(&main, 0)?;
        let old = catalog::current_opening_reply(&db, &repertoire, &root)?.unwrap();
        let address = issue(&db, &old.id)?;
        answer(&mut db, &address)?;
        let edit = Edit {
            basis: current(&db, &address)?.0,
            action: Action::Remove,
        };
        let replacement = plan(&db, &edit)?;
        assert!(replacement.over_budget);
        assert!(replacement.fits(&db, LIMIT)?);
        let mut input = Approval {
            preview: identity(&edit, &replacement)?,
            command: "1ba3b031-b73e-4f16-a72c-ec182a025489".into(),
            approved: replacement
                .impact
                .iter()
                .map(|line| line.id.clone())
                .collect(),
            edit,
        };
        let status_address = Status {
            dataset: address.dataset.clone(),
            command: input.command.clone(),
        };
        let last = input.approved.pop().unwrap();
        assert!(validate(&db, &input, false).is_err());
        input.approved.push(last);
        assert!(validate(&db, &input, false).is_ok());
        let slots = Arc::new(Semaphore::new(1));
        let writer = writer::Writer::start(Database::open(&path)?, None)?;
        assert_eq!(
            submit(path.clone(), writer.clone(), slots.clone(), input.clone())
                .await
                .map_err(|error| error.0)?
                .0["state"],
            "queued"
        );
        assert_eq!(state(&db, &status_address)?["state"], "queued");
        assert_eq!(
            catalog::current_opening_reply(&db, &repertoire, &root)?
                .unwrap()
                .id,
            old.id
        );

        // Simulate extra projection writes that were absent from the planner estimate.
        db.execute_batch(
            "CREATE TEMP TABLE extra_projection(n INTEGER);
             CREATE TEMP TRIGGER excess_projection AFTER UPDATE ON approved_opening_edit
             WHEN NEW.state='saved' BEGIN
               INSERT INTO extra_projection
               SELECT n FROM (WITH RECURSIVE work(n) AS (
                 VALUES(1) UNION ALL SELECT n+1 FROM work WHERE n<4096
               ) SELECT n FROM work);
             END;",
        )?;
        assert!(
            publish(&mut db, &input, &replacement)
                .unwrap_err()
                .is::<opening_replacement::OverBudget>()
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM extra_projection", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        assert_eq!(
            catalog::current_opening_reply(&db, &repertoire, &root)?
                .unwrap()
                .id,
            old.id
        );
        db.execute_batch("DROP TRIGGER excess_projection; DROP TABLE extra_projection;")?;

        // Force a failure late in publication and verify that all content writes roll back.
        db.execute_batch(
            "CREATE TEMP TRIGGER fail_approval BEFORE UPDATE ON approved_opening_edit
            WHEN NEW.state='saved' BEGIN SELECT RAISE(ABORT,'forced failure'); END;",
        )?;
        assert!(publish(&mut db, &input, &replacement).is_err());
        assert_eq!(
            catalog::current_opening_reply(&db, &repertoire, &root)?
                .unwrap()
                .id,
            old.id
        );
        assert_eq!(state(&db, &status_address)?["state"], "queued");
        issue(&db, &old.id)?;
        assert!(matching(&db, &input.edit.basis).is_err());
        drop(db);

        // A fresh worker discovers the durable accepted job and applies it without the browser.
        let (stop, shutdown) = watch::channel(false);
        let worker_path = path.clone();
        let worker_writer = writer.clone();
        tokio::task::spawn_blocking(move || run_one(&worker_path, &worker_writer, &shutdown))
            .await??;
        drop(stop);
        let db = Database::read(&path)?;
        assert_eq!(state(&db, &status_address)?["state"], "saved");
        assert!(catalog::current_opening_reply(&db, &repertoire, &root)?.is_none());
        assert_eq!(
            submit(path, writer, slots, input)
                .await
                .map_err(|error| error.0)?
                .0["state"],
            "saved"
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM attempts WHERE result IS NOT NULL",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            1
        );
        Ok(())
    }
}
