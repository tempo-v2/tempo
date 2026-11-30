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
const WAIT: Duration = Duration::from_secs(2);
const ATTEMPT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub struct Deadline;
impl std::fmt::Display for Deadline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Approved edit exceeded its deadline.")
    }
}
impl std::error::Error for Deadline {}

#[derive(Debug)]
pub struct WorkerUnavailable;
impl std::fmt::Display for WorkerUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Background opening edits are unavailable. This edit was not queued.")
    }
}
impl std::error::Error for WorkerUnavailable {}

#[derive(Debug)]
pub struct RequiresPreview;
impl std::fmt::Display for RequiresPreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This edit now fits the regular save. Preview it again.")
    }
}
impl std::error::Error for RequiresPreview {}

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

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    dataset: String,
    command: String,
}

impl Approval {
    fn address(&self) -> Status {
        Status {
            dataset: self.edit.basis.address.dataset.clone(),
            command: self.command.clone(),
        }
    }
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
    let result = prepare_review(&slots, database, move |db, check| {
        let tx = db.transaction()?;
        let issued = matching(&tx, &request.edit.basis)?;
        let replacement = plan_issued(&tx, &request.edit, &issued, check)?;
        ensure!(
            identity(&request.edit, &replacement)? == request.command,
            Stale
        );
        ensure!(
            request.offset < replacement.impact.len() && request.offset.is_multiple_of(PAGE_SIZE),
            "Choose a valid impact page."
        );
        let impact = replacement
            .impact
            .iter()
            .skip(request.offset)
            .take(PAGE_SIZE)
            .collect::<Vec<_>>();
        Ok(json!({"command":request.command,"offset":request.offset,"impact":impact}))
    })
    .await?;
    Ok(Json(result))
}

fn retained_basis(db: &Connection, edit: &Edit) -> Result<study_store::CompletedOpening> {
    let (basis, issued) = opening_basis(db, &edit.basis.address, true)?;
    ensure!(basis == edit.basis, Stale);
    Ok(issued)
}

pub(super) async fn prepare_review<T: Send + 'static>(
    slots: &Arc<Semaphore>,
    database: PathBuf,
    work: impl FnOnce(&mut Connection, &dyn Fn() -> Result<()>) -> Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    let deadline = Instant::now() + ATTEMPT;
    prepare(
        slots,
        || ApiError(Deadline.into()),
        move || {
            let check = || check_deadline(deadline);
            check()?;
            let mut db = Database::read_with_busy_timeout(&database, Duration::ZERO)?;
            db.progress_handler(1000, Some(move || Instant::now() >= deadline));
            let result = work(&mut db, &check);
            check()?;
            result
        },
    )
    .await
}

fn check_deadline(deadline: Instant) -> Result<()> {
    ensure!(Instant::now() < deadline, Deadline);
    Ok(())
}

fn validate(
    db: &Connection,
    input: &Approval,
    retained: bool,
    check: &dyn Fn() -> Result<()>,
) -> Result<Replacement> {
    check()?;
    let issued = if retained {
        retained_basis(db, &input.edit)?
    } else {
        matching(db, &input.edit.basis)?
    };
    let replacement = plan_issued(db, &input.edit, &issued, check)?;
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
    approved_edits_available: bool,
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
    let address = input.address();
    let prepared = prepare_review(&slots, database, move |db, check| {
        let payload = serde_json::to_string(&input)?;
        let tx = db.transaction()?;
        if let Some(reply) = prior(&tx, &address, &payload)? {
            return Ok(Err(reply));
        }
        ensure!(approved_edits_available, WorkerUnavailable);
        let replacement = validate(&tx, &input, false, check)?;
        ensure!(replacement.over_budget, RequiresPreview);
        Ok(Ok((address, payload, input.edit, replacement)))
    })
    .await?;
    let (address, payload, edit, replacement) = match prepared {
        Ok(prepared) => prepared,
        Err(reply) => return Ok(Json(reply)),
    };
    let reply = writer
        .submit(false, move |db| {
            accept_prepared(db, &address, &payload, &edit, &replacement)
        })
        .map_err(ApiError)?;
    Ok(Json(reply.wait().await.map_err(ApiError)?))
}

fn accept_prepared(
    db: &Connection,
    address: &Status,
    payload: &str,
    edit: &Edit,
    replacement: &Replacement,
) -> Result<Value> {
    if let Some(reply) = prior(db, address, payload)? {
        return Ok(reply);
    }
    matching(db, &edit.basis)?;
    // The single writer owns the repeat-obligation facts used by both limits.
    ensure!(
        !replacement.fits(db, catalog::ONLINE_WRITE_LIMIT)?,
        RequiresPreview
    );
    ensure!(
        replacement.fits(db, LIMIT)?,
        opening_replacement::OverBudget
    );
    let inserted = db.execute(
        "INSERT INTO approved_opening_edit(dataset,command,payload,state)
         VALUES(?1,?2,?3,'queued') ON CONFLICT DO NOTHING",
        params![address.dataset, address.command, payload],
    )?;
    ensure!(inserted == 1, writer::Unavailable);
    state(db, address)
}

fn publish(
    db: &mut Connection,
    input: &Approval,
    replacement: &Replacement,
    check: &dyn Fn() -> Result<()>,
) -> Result<()> {
    check()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    retained_basis(&tx, &input.edit)?;
    let before = tx.total_changes();
    opening_replacement::apply_with_limit(
        &tx,
        &input.edit.basis.repertoire,
        replacement,
        LIMIT,
        check,
    )?;
    ensure!(
        finish(&tx, &input.address(), "saved", None)? == 1,
        "Approved edit is no longer queued."
    );
    ensure!(
        tx.total_changes() - before <= LIMIT as u64,
        opening_replacement::OverBudget
    );
    check()?;
    tx.commit()?;
    Ok(())
}

fn finish(db: &Connection, address: &Status, state: &str, error: Option<&str>) -> Result<usize> {
    if crate::db::dataset(db)? != address.dataset {
        return Ok(0);
    }
    Ok(db.execute(
        "UPDATE approved_opening_edit SET state=?3,error=?4
         WHERE dataset=?1 AND command=?2 AND state IN ('queued','applying')",
        params![address.dataset, address.command, state, error],
    )?)
}

fn metered_write<T>(
    db: &mut Connection,
    deadline: Instant,
    work: impl FnOnce(&mut Connection) -> Result<T>,
) -> Result<T> {
    check_deadline(deadline)?;
    db.busy_timeout(Duration::ZERO)?;
    db.progress_handler(1000, Some(move || Instant::now() >= deadline));
    let result = work(db);
    db.progress_handler(0, None::<fn() -> bool>);
    db.busy_timeout(WAIT)?;
    result
}

fn run_one(
    database: &std::path::Path,
    writer: &writer::Writer,
    shutdown: &watch::Receiver<bool>,
) -> Result<Option<Status>> {
    let deadline = Instant::now() + ATTEMPT;
    let mut db = Database::read_with_busy_timeout(database, Duration::ZERO)?;
    let preparation_deadline = deadline - WAIT;
    db.progress_handler(1000, Some(move || Instant::now() >= preparation_deadline));
    let tx = db.transaction()?;
    let dataset = crate::db::dataset(&tx)?;
    let pending: Option<String> = tx.query_row(
        "SELECT payload FROM approved_opening_edit WHERE dataset=?1 AND state IN ('queued','applying')",
        [dataset], |r| r.get(0),
    ).optional()?;
    let Some(payload) = pending else {
        return Ok(None);
    };
    let input: Approval =
        serde_json::from_str(&payload).context("Invalid retained opening approval")?;
    drop(tx);
    let address = input.address();
    let claimed = address.clone();
    match writer_turn(writer, shutdown, deadline, move |db| {
        Ok(finish(db, &claimed, "applying", None)? == 1)
    })? {
        Some(true) => {}
        Some(false) => return Ok(None),
        None => return Ok(Some(address)),
    }

    let prepared = (|| {
        let tx = db.transaction()?;
        validate(&tx, &input, true, &|| check_deadline(preparation_deadline))
    })();
    let replacement = match prepared {
        Ok(replacement) => replacement,
        Err(error) => {
            eprintln!("Approved opening edit preparation failed: {error:#}");
            return Ok(Some(address));
        }
    };
    publication_turn(writer, shutdown, address, deadline, move |db| {
        publish(db, &input, &replacement, &|| check_deadline(deadline))
    })
}

fn publication_turn(
    writer: &writer::Writer,
    shutdown: &watch::Receiver<bool>,
    address: Status,
    deadline: Instant,
    apply: impl FnMut(&mut Connection) -> Result<()> + Send + 'static,
) -> Result<Option<Status>> {
    Ok(writer_turn(writer, shutdown, deadline, apply)?
        .is_none()
        .then_some(address))
}

fn writer_turn<T: Send + 'static>(
    writer: &writer::Writer,
    shutdown: &watch::Receiver<bool>,
    deadline: Instant,
    mut apply: impl FnMut(&mut Connection) -> Result<T> + Send + 'static,
) -> Result<Option<T>> {
    let result =
        writer.recovery_until((Instant::now() + WAIT).min(deadline), shutdown, move |db| {
            metered_write(db, deadline, &mut apply)
        });
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.is::<writer::Unavailable>() && *shutdown.borrow() => Err(error),
        Err(error) => {
            eprintln!("Approved opening edit failed: {error:#}");
            Ok(None)
        }
    }
}

fn settle_failure(
    writer: &writer::Writer,
    shutdown: &watch::Receiver<bool>,
    address: &Status,
) -> Result<()> {
    let deadline = Instant::now() + WAIT;
    let address = address.clone();
    writer.recovery_until(deadline, shutdown, move |db| {
        metered_write(db, deadline, |db| {
            finish(
                db,
                &address,
                "failed",
                Some("The approved edit was not applied. Preview it again."),
            )?;
            Ok(())
        })
    })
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
            let mut failure = None;
            while !*shutdown.borrow() {
                let turn = match &failure {
                    Some(address) => settle_failure(&writer, &shutdown, address).map(|()| None),
                    None => run_one(&database, &writer, &shutdown),
                };
                match turn {
                    Ok(next) => failure = next,
                    Err(error) if error.is::<writer::Unavailable>() => {}
                    Err(error) => eprintln!("Approved opening edit recovery failed: {error:#}"),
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
        assert!(validate(&db, &input, false, &|| Ok(())).is_err());
        input.approved.push(last);
        assert!(validate(&db, &input, false, &|| Ok(())).is_ok());
        let slots = Arc::new(Semaphore::new(1));
        let writer = writer::Writer::start(Database::open(&path)?, None)?;
        assert!(
            submit(
                path.clone(),
                writer.clone(),
                slots.clone(),
                false,
                input.clone()
            )
            .await
            .err()
            .unwrap()
            .0
            .is::<WorkerUnavailable>()
        );
        assert_eq!(state(&db, &status_address)?["state"], "missing");
        assert!(
            validate(&db, &input, true, &|| check_deadline(Instant::now()))
                .err()
                .unwrap()
                .is::<Deadline>()
        );

        assert_eq!(
            submit(
                path.clone(),
                writer.clone(),
                slots.clone(),
                true,
                input.clone()
            )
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
            publish(&mut db, &input, &replacement, &|| Ok(()))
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
        assert!(publish(&mut db, &input, &replacement, &|| Ok(())).is_err());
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
        assert!(
            tokio::task::spawn_blocking(move || run_one(&worker_path, &worker_writer, &shutdown))
                .await??
                .is_none()
        );
        drop(stop);
        let db = Database::read(&path)?;
        assert_eq!(state(&db, &status_address)?["state"], "saved");
        assert!(catalog::current_opening_reply(&db, &repertoire, &root)?.is_none());
        assert_eq!(
            submit(path, writer, slots, true, input)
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

    #[test]
    fn background_limit_applies_to_one_long_rewritten_line() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut db = Database::init(&temp.path().join("study.sqlite3"))?;
        // Both h3 and h4 permit this continuation, with distinct positions.
        let input = opening(
            "Long line",
            concat!(
                "h2h3 c7c6 b1c3 d8b6 a2a3 b6e3 c3a4 c6c5 g2g3 e3f4 g3f4 e8d8 f4f5 b8c6 ",
                "e2e3 d7d5 a4c5 g7g5 f2f4 c8f5 e1e2 b7b6 e2e1 d5d4 a1a2 f7f6 c5a4 a8c8 ",
                "d1h5 f5e6 f1a6 e6d7 h5e2 d7e6 h1h2 d4d3 a4b6 c8c7 a2a1 g5g4 c2c3 f8h6 ",
                "g1f3 c7c8 e2d3 c6d4 a6c4 a7a6 h2f2 e6f5 b2b4 c8b8 e3d4 d8c7 c4a2 f5e6 ",
                "b6d5 c7c6 d3c4 c6d7 a2b1 e6f7 b1d3 d7e8 d3h7 f7d5 f3g1"
            ),
            0,
        );
        let repertoire = catalog::save_opening(&db, &input, None)?;
        let position = position(&input, 0)?;
        let old = catalog::current_opening_reply(&db, &repertoire, &position)?.unwrap();
        let address = issue(&db, &old.id)?;
        answer(&mut db, &address)?;
        let edit = Edit {
            basis: current(&db, &address)?.0,
            action: Action::Replace {
                movement: "h2h4".into(),
            },
        };
        let replacement = plan(&db, &edit)?;
        assert_eq!(replacement.impact.len(), 1);
        assert!(replacement.over_budget && replacement.fits(&db, LIMIT)?);
        let approval = Approval {
            preview: identity(&edit, &replacement)?,
            command: "29e22e39-6995-48ec-9f82-2601cc000192".into(),
            approved: vec![replacement.impact[0].id.clone()],
            edit,
        };
        db.execute(
            "INSERT INTO approved_opening_edit VALUES (?1,?2,?3,'queued',NULL)",
            params![
                address.dataset,
                approval.command,
                serde_json::to_string(&approval)?
            ],
        )?;
        publish(&mut db, &approval, &replacement, &|| Ok(()))?;
        let new = catalog::current_opening_reply(&db, &repertoire, &position)?.unwrap();
        assert_eq!(new.answers, r#"["h2h4"]"#);
        let expected = catalog::prepare_opening(&input)?.cards.len();
        assert!(expected > 26);
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM cards WHERE repertoire_id=?1 AND opening_retired=0",
                [repertoire],
                |row| row.get::<_, usize>(0)
            )?,
            expected
        );
        Ok(())
    }

    #[test]
    fn near_ceiling_opening_removal_reports_publish_time() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut db = Database::init(&temp.path().join("study.sqlite3"))?;
        let root = opening("Root", "e2e4", 0);
        let repertoire = catalog::save_opening(&db, &root, None)?;
        let mut positions = BTreeSet::new();
        'branches: for first in chess::legal(&chess::board_at(&root.route, 1)?) {
            let line = opening("Branch", &format!("e2e4 {first} g1f3"), 0);
            for second in chess::legal(&chess::board_at(&line.route, 3)?) {
                let mut line = opening("Branch", &format!("e2e4 {first} g1f3 {second}"), 0);
                let board = chess::board_at(&line.route, 4)?;
                let Some(reply) = chess::legal(&board).into_iter().next() else {
                    continue;
                };
                if positions.insert(chess::position_id(&board)) {
                    line.route.moves.push(reply);
                    catalog::save_opening(&db, &line, Some(&repertoire))?;
                }
                if positions.len() == 260 {
                    break 'branches;
                }
            }
        }
        assert_eq!(positions.len(), 260);
        let root_position = position(&root, 0)?;
        let old = catalog::current_opening_reply(&db, &repertoire, &root_position)?.unwrap();
        let address = issue(&db, &old.id)?;
        answer(&mut db, &address)?;
        db.execute_batch(
            "INSERT INTO attempts(card_id) SELECT id FROM cards WHERE id NOT IN (SELECT card_id FROM attempts)
                 ORDER BY id LIMIT 160;
             INSERT INTO repeat_obligation SELECT id,card_id,NULL,0,5 FROM attempts WHERE result IS NULL;",
        )?;
        let edit = Edit {
            basis: current(&db, &address)?.0,
            action: Action::Remove,
        };
        let replacement = plan(&db, &edit)?;
        assert!(!replacement.fits(&db, 3700)? && replacement.fits(&db, LIMIT)?);
        let approval = Approval {
            preview: identity(&edit, &replacement)?,
            command: "00000000-0000-0000-0000-000000000001".into(),
            approved: replacement
                .impact
                .iter()
                .map(|line| line.id.clone())
                .collect(),
            edit,
        };
        db.execute(
            "INSERT INTO approved_opening_edit VALUES (?1,?2,?3,'queued',NULL)",
            params![
                address.dataset,
                approval.command,
                serde_json::to_string(&approval)?
            ],
        )?;
        let before = db.total_changes();
        let started = Instant::now();
        let deadline = started + ATTEMPT;
        publish(&mut db, &approval, &replacement, &|| {
            check_deadline(deadline)
        })?;
        eprintln!(
            "Near-ceiling publication: {} actual writes, {:?} holding writer",
            db.total_changes() - before,
            started.elapsed()
        );
        assert!(catalog::current_opening_reply(&db, &repertoire, &root_position)?.is_none());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn repeat_progress_can_move_an_unaccepted_edit_back_to_the_regular_save() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("study.sqlite3");
        let mut db = Database::init(&path)?;
        let input = opening(
            "Line",
            "a2a3 a7a6 b2b3 b7b6 c2c3 c7c6 d2d3 d7d6 e2e3 e7e6 f2f3 f7f6 g2g3 g7g6 h2h3 h7h6 a3a4 a6a5 b3b4 b6b5 c3c4 c6c5 d3d4 d6d5 e3e4",
            0,
        );
        let repertoire = catalog::save_opening(&db, &input, None)?;
        let position = position(&input, 0)?;
        let saved = catalog::current_opening_reply(&db, &repertoire, &position)?.unwrap();
        let address = issue(&db, &saved.id)?;
        answer(&mut db, &address)?;
        db.execute_batch(
            "INSERT INTO attempts(card_id) SELECT id FROM cards WHERE id NOT IN (SELECT card_id FROM attempts)
                ORDER BY id LIMIT 3;
             INSERT INTO repeat_obligation SELECT id,card_id,NULL,0,5 FROM attempts WHERE result IS NULL;",
        )?;
        let edit = Edit {
            basis: current(&db, &address)?.0,
            action: Action::Remove,
        };
        let preview = plan(&db, &edit)?;
        assert!(preview.over_budget);
        let approval = Approval {
            preview: identity(&edit, &preview)?,
            command: "4db48d65-67c2-4190-9972-747ce813fa18".into(),
            approved: preview.impact.iter().map(|line| line.id.clone()).collect(),
            edit,
        };
        let prepared = validate(&db, &approval, false, &|| Ok(()))?;
        db.execute("DELETE FROM repeat_obligation", [])?;
        let regular = plan(&db, &approval.edit)?;
        assert!(!regular.over_budget);
        assert_eq!(identity(&approval.edit, &regular)?, approval.preview);
        let address = Status {
            dataset: address.dataset,
            command: approval.command.clone(),
        };
        let error = accept_prepared(
            &db,
            &address,
            &serde_json::to_string(&approval)?,
            &approval.edit,
            &prepared,
        )
        .unwrap_err();
        assert!(error.is::<RequiresPreview>());
        let writer = writer::Writer::start(Database::open(&path)?, None)?;
        let error = submit(path, writer, Arc::new(Semaphore::new(1)), true, approval)
            .await
            .err()
            .unwrap()
            .0;
        assert!(error.is::<RequiresPreview>());
        assert_eq!(
            db.query_row("SELECT count(*) FROM approved_opening_edit", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn expired_writer_admission_settles_without_running_claim_or_publication() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("study.sqlite3");
        let db = Database::init(&path)?;
        let address = Status {
            dataset: crate::db::dataset(&db)?,
            command: "00000000-0000-0000-0000-000000000002".into(),
        };
        db.execute(
            "INSERT INTO approved_opening_edit VALUES (?1,?2,'{}','applying',NULL)",
            params![address.dataset, address.command],
        )?;
        let writer = writer::Writer::start(Database::open(&path)?, None)?;
        let (stop, shutdown) = watch::channel(false);
        let expired = Instant::now();
        let expected = address.clone();
        let expected_command = expected.command.clone();
        tokio::task::spawn_blocking(move || {
            assert!(
                writer_turn(&writer, &shutdown, expired, |_| -> Result<()> {
                    panic!("Expired claim entered the writer")
                })?
                .is_none()
            );
            let failure = publication_turn(&writer, &shutdown, address, expired, |_| {
                panic!("Expired publication entered the writer")
            })?
            .expect("The expired apply must settle");
            assert_eq!(failure.command, expected_command);
            settle_failure(&writer, &shutdown, &failure)
        })
        .await??;
        drop(stop);
        assert_eq!(state(&db, &expected)?["state"], "failed");
        Ok(())
    }
}
