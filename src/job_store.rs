use tempo_activity_wire::QueueAdmissions;
mod puzzle_archive;
pub(crate) use puzzle_archive::*;
use crate::{game_payload_store, providers::Provider, scanner::{Detector, TACTIC_DETECTORS}};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartJob {
    pub provider: String,
    pub operation: String,
}

pub enum NewJob {
    Command(StartJob),
}

#[derive(Debug)]
pub(crate) struct UploadIdentityRequired;

impl std::fmt::Display for UploadIdentityRequired {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Reload Tempo before uploading games.")
    }
}

impl std::error::Error for UploadIdentityRequired {}

#[derive(Debug)]
pub(crate) struct UploadConflict;

impl std::fmt::Display for UploadConflict {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("This upload request already belongs to a different PGN or player.")
    }
}

impl std::error::Error for UploadConflict {}

#[derive(Debug)]
pub(crate) struct UploadDatasetChanged;

impl std::fmt::Display for UploadDatasetChanged {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("The game archive changed. Reloading archive context.")
    }
}

impl std::error::Error for UploadDatasetChanged {}

#[derive(Debug)]
struct InvalidManualPgn;

impl std::fmt::Display for InvalidManualPgn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("enter PGN up to 64 MiB")
    }
}

impl std::error::Error for InvalidManualPgn {}

pub(crate) fn validate_manual_pgn(pgn: &str, stopped: &dyn Fn() -> bool) -> Result<()> {
    const VALIDATION_INTERVAL: usize = 16 * 1024;
    ensure!(pgn.len() <= game_payload_store::MAX_PGN, InvalidManualPgn);
    let mut next_check = 0;
    for (offset, character) in pgn.char_indices() {
        if offset >= next_check {
            ensure!(!stopped(), game_payload_store::Unavailable);
            next_check = offset + VALIDATION_INTERVAL;
        }
        if !character.is_whitespace() {
            return Ok(());
        }
    }
    Err(InvalidManualPgn.into())
}

#[derive(Debug)]
pub(crate) struct InvalidUploadPayload {
    dataset: String,
    request: String,
    message: &'static str,
}

impl std::fmt::Display for InvalidUploadPayload {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message)
    }
}

impl std::error::Error for InvalidUploadPayload {}

impl InvalidUploadPayload {
    pub(crate) fn confirm(self, db: &Connection) -> Result<ConfirmedUploadRejection> {
        ensure!(crate::db::dataset(db)? == self.dataset, UploadDatasetChanged);
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM game_upload_receipt WHERE request=?1)",
            [&self.request],
            |row| row.get(0),
        )?;
        // Without a valid payload fingerprint, an existing receipt cannot
        // confirm this command or prove that it is safe to replace locally.
        ensure!(!exists, "A saved upload receipt may exist. Retry the original PGN request.");
        Ok(ConfirmedUploadRejection(self))
    }
}

#[derive(Debug)]
pub(crate) struct ConfirmedUploadRejection(InvalidUploadPayload);

impl std::fmt::Display for ConfirmedUploadRejection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::error::Error for ConfirmedUploadRejection {}

impl ConfirmedUploadRejection {
    pub(crate) fn dataset(&self) -> &str { &self.0.dataset }
    pub(crate) fn request(&self) -> &str { &self.0.request }
}

pub(crate) struct UploadIdentity {
    dataset: String,
    request: String,
    username: String,
    fingerprint: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct UploadReceipt<'a> {
    pub id: i64,
    pub request: &'a str,
    pub dataset: &'a str,
}

impl UploadIdentity {
    pub(crate) fn new(
        dataset: String,
        request: String,
        username: &str,
        pgn: &str,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Self> {
        ensure!(!dataset.is_empty() && dataset.len() <= 64, UploadIdentityRequired);
        ensure!(request.len() == 36 && request.bytes().enumerate().all(|(i, byte)| {
            if matches!(i, 8 | 13 | 18 | 23) { byte == b'-' } else { byte.is_ascii_hexdigit() }
        }), UploadIdentityRequired);
        let request = request.to_ascii_lowercase();
        let username = match valid_user(username) {
            Ok(username) => username.to_owned(),
            Err(_) => return Err(InvalidUploadPayload {
                dataset, request, message: "Enter a valid PGN player name.",
            }.into()),
        };
        if let Err(error) = validate_manual_pgn(pgn, stopped) {
            if error.is::<InvalidManualPgn>() {
                return Err(InvalidUploadPayload {
                    dataset, request, message: "Enter games PGN up to 64 MiB.",
                }.into());
            }
            return Err(error);
        }
        let mut fingerprint = blake3::Hasher::new();
        fingerprint.update(b"games-upload-v1\0");
        fingerprint.update(username.as_bytes());
        fingerprint.update(b"\0");
        for chunk in pgn.as_bytes().chunks(256 * 1024) {
            ensure!(!stopped(), game_payload_store::Unavailable);
            fingerprint.update(chunk);
        }
        Ok(Self {
            dataset,
            request,
            username,
            fingerprint: fingerprint.finalize().to_hex().to_string(),
        })
    }

    pub(crate) fn provisional_key(&self) -> String {
        let mut key = blake3::Hasher::new();
        key.update(b"games-upload-provisional-v1\0");
        key.update(self.dataset.as_bytes());
        key.update(b"\0");
        key.update(self.request.as_bytes());
        key.update(b"\0");
        key.update(self.fingerprint.as_bytes());
        key.finalize().to_hex().to_string()
    }

    pub(crate) fn receipt<'a>(&'a self, db: &Connection) -> Result<Option<UploadReceipt<'a>>> {
        ensure!(crate::db::dataset(db)? == self.dataset, UploadDatasetChanged);
        let prior: Option<(String, i64)> = db.query_row(
            "SELECT fingerprint,job FROM game_upload_receipt WHERE request=?1",
            [&self.request], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        let Some((fingerprint, id)) = prior else { return Ok(None) };
        ensure!(fingerprint == self.fingerprint, UploadConflict);
        Ok(Some(self.response(id)))
    }

    fn response(&self, id: i64) -> UploadReceipt<'_> {
        UploadReceipt { id, request: &self.request, dataset: &self.dataset }
    }
}

pub(crate) fn accept_upload<'a>(
    db: &mut Connection,
    identity: &'a UploadIdentity,
    file: &str,
    admission: &Admission,
) -> Result<UploadReceipt<'a>> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if let Some(prior) = identity.receipt(&tx)? {
        return Ok(prior);
    }
    admission.check()?;
    check_user_job_capacity(&tx)?;
    let id = enqueue_import(&tx, "pgn", &identity.username, "upload", Some(file))?;
    tx.execute(
        "INSERT INTO game_upload_receipt(request,fingerprint,job) VALUES (?1,?2,?3)",
        params![identity.request, identity.fingerprint, id],
    )?;
    tx.commit()?;
    Ok(identity.response(id))
}

#[derive(Serialize)]
pub struct JobView {
    pub id: i64,
    pub provider: String,
    pub operation: String,
    pub status: String,
    pub added: i64,
    pub existing: i64,
    pub rejected: i64,
    pub found: i64,
    pub error: Option<String>,
}

pub struct Job {
    pub id: i64,
    pub provider: String,
    pub username: String,
    pub operation: String,
    pub window_offset: u64,
    pub window_rejected: usize,
    pub replay_upload: bool,
    pub archive_maintenance: bool,
}

pub fn valid_user(user: &str) -> Result<&str> {
    let user = user.trim();
    ensure!(
        !user.is_empty()
            && user.len() <= 80
            && user
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c)),
        "enter a valid player name"
    );
    Ok(user)
}

#[derive(Clone)]
pub(crate) enum Admission {
    Unavailable,
    Enabled,
    Worker(tokio::sync::watch::Receiver<bool>),
}

impl Admission {
    pub(crate) fn check(&self) -> std::result::Result<(), WorkerUnavailable> {
        let available = match self {
            Self::Unavailable => false,
            Self::Enabled => true,
            Self::Worker(ready) => ready.has_changed().is_ok() && *ready.borrow(),
        };
        available.then_some(()).ok_or(WorkerUnavailable)
    }
}

#[derive(Debug)]
pub struct WorkerUnavailable;

impl std::fmt::Display for WorkerUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Games processing is unavailable. Retry when the service is ready.")
    }
}

impl std::error::Error for WorkerUnavailable {}

// A new capture can write a finding, a qualification row and a counter update.
// Keep the remaining eight writes available for the scan checkpoint.
pub(crate) fn scan_operation(detector: Detector, archive: bool) -> &'static str {
    match (detector, archive) {
        (Detector::Repertoire, true) => "compare_all",
        (Detector::Repertoire, false) => "compare_new",
        (detector, archive) => detector.tactic().expect("registered tactic detector").operation(archive),
    }
}

pub(crate) fn scan_detector(operation: &str) -> Option<(Detector, bool)> {
    match operation {
        "compare_all" => Some((Detector::Repertoire, true)),
        "compare_new" => Some((Detector::Repertoire, false)),
        "mate_backfill" => Some((Detector::Mate, true)),
        "mate_audit" => Some((Detector::Mate, false)),
        _ => puzzle_archive::collection_detector(operation).or_else(|| TACTIC_DETECTORS.iter().find_map(|item| {
            if operation == item.operation(false) {
                Some((item.detector, false))
            } else if operation == item.operation(true) {
                Some((item.detector, true))
            } else {
                None
            }
        })),
    }
}

pub const MAX_FINDINGS_PER_APPLY: usize = 40;
pub const MAX_APPLY_ROWS: u64 = 128;
const MAX_ARCHIVE_SCAN_LANES: usize = 16;

pub fn pending_game(db: &Connection, job: i64) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT game_id FROM job_games WHERE job_id=?1 AND scanned=0 ORDER BY game_id LIMIT 1",
            [job],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn has_scan_receipt(db:&Connection,job:i64,game:&str)->Result<bool> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM job_games WHERE job_id=?1 AND game_id=?2 AND scanned=1)",params![job,game],|r|r.get(0))?)
}

pub(crate) fn pending_tactic_game(db: &Connection, job: i64) -> Result<Option<String>> {
    let sql = "SELECT game_id FROM job_games WHERE job_id=?1 AND cutoff_excluded=0 AND scanned=0 ORDER BY game_id LIMIT 1";
    #[cfg(test)]
    let sql = if crate::db::Database::version(db)? < crate::db::GAME_TACTICS_CUTOFF_SCHEMA {
        "SELECT game_id FROM job_games WHERE job_id=?1 AND scanned=0 ORDER BY game_id LIMIT 1"
    } else { sql };
    Ok(db.query_row(sql, [job], |row| row.get(0)).optional()?)
}

#[derive(Serialize, Deserialize)]
pub struct FeedbackCursor {
    pub game: String,
    pub(crate) after: String,
    pub(crate) waiting: Option<FeedbackWait>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct FeedbackWait {
    pub(crate) repertoire: String,
    pub(crate) generation: i64,
}

pub fn feedback_cursor(db: &Connection, job: i64) -> Result<Option<FeedbackCursor>> {
    let cursor: Option<String> = db.query_row(
        "SELECT feedback_cursor FROM jobs WHERE id=?1",
        [job],
        |row| row.get(0),
    )?;
    Ok(cursor.as_deref().map(serde_json::from_str).transpose()?)
}

pub(crate) fn save_feedback_cursor(
    db: &Connection,
    job: i64,
    cursor: Option<&FeedbackCursor>,
) -> Result<()> {
    db.execute(
        "UPDATE jobs SET feedback_cursor=?2 WHERE id=?1",
        params![job, cursor.map(serde_json::to_string).transpose()?],
    )?;
    Ok(())
}

pub fn retry_feedback_feeder(db: &Connection, job: i64) -> Result<()> {
    if let Some(mut cursor) = feedback_cursor(db, job)? {
        cursor.waiting = None;
        save_feedback_cursor(db, job, Some(&cursor))?;
    }
    Ok(())
}

pub fn settings(db: &Connection) -> Result<std::collections::BTreeMap<String, String>> {
    let mut q = db.prepare("SELECT provider,username FROM settings")?;
    let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn save_settings(
    db: &mut Connection,
    names: std::collections::BTreeMap<String, String>,
) -> Result<()> {
    let tx = db.transaction()?;
    for (provider, name) in names {
        ensure!(Provider::named(&provider).is_some(), "unknown provider");
        if name.trim().is_empty() {
            tx.execute("DELETE FROM settings WHERE provider=?1", [&provider])?;
        } else {
            tx.execute("INSERT INTO settings VALUES (?1,?2) ON CONFLICT(provider) DO UPDATE SET username=excluded.username",
                params![provider,valid_user(&name)?])?;
        }
    }
    tx.commit()?;
    Ok(())
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct GameSyncSettings {
    pub enabled: bool,
}

pub fn game_sync_settings(db: &Connection) -> Result<GameSyncSettings> {
    Ok(db.query_row(
        "SELECT enabled FROM game_sync_settings WHERE singleton=1",
        [],
        |row| {
            Ok(GameSyncSettings {
                enabled: row.get(0)?,
            })
        },
    )?)
}

pub fn save_game_sync_settings(
    db: &Connection,
    settings: GameSyncSettings,
) -> Result<GameSyncSettings> {
    db.execute(
        "UPDATE game_sync_settings SET enabled=?1 WHERE singleton=1",
        [settings.enabled],
    )?;
    Ok(settings)
}

pub fn views(db: &Connection) -> Result<Vec<JobView>> {
    let mut q = db.prepare(
        "WITH visible(id) AS (
            SELECT id FROM (
                SELECT id FROM jobs INDEXED BY jobs_visible_latest
                WHERE intake_visible=1 AND archive_scan_child=0 AND operation<>'compare_game'
                ORDER BY id DESC LIMIT 12
            ) UNION SELECT id FROM (
                SELECT id FROM jobs INDEXED BY jobs_visible_failed
                WHERE intake_visible=1 AND status='failed' AND archive_scan_child=0 AND operation<>'compare_game'
                ORDER BY id DESC LIMIT 12
            ) UNION SELECT id FROM (
                SELECT id FROM jobs INDEXED BY jobs_active_user
                WHERE parent_id IS NULL AND operation NOT IN ('publish','compare_game')
                   AND operation NOT IN ('mate_audit','mate_backfill') AND operation<>'mate_review_recovery'
                   AND archive_scan_child=0 AND status IN ('queued','running')
                LIMIT 4
            )
         )
         SELECT j.id,j.provider,j.operation,
           CASE WHEN j.deferred_intake IS NOT NULL AND j.tactic_detector IS NULL
             THEN 'done' ELSE j.status END,
           j.added,j.existing,j.rejected,j.found,j.error
         FROM visible v JOIN jobs j ON j.id=v.id ORDER BY j.id DESC",
    )?;
    let rows = q.query_map([], |r| {
        Ok(JobView {
            id: r.get(0)?,
            provider: r.get(1)?,
            operation: r.get(2)?,
            status: r.get(3)?,
            added: r.get(4)?,
            existing: r.get(5)?,
            rejected: r.get(6)?,
            found: r.get(7)?,
            error: r.get(8)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn user_job_capacity_available(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM jobs INDEXED BY jobs_active_user
         WHERE parent_id IS NULL AND operation NOT IN ('publish','compare_game')
                   AND operation NOT IN ('mate_audit','mate_backfill') AND operation<>'mate_review_recovery'
                   AND archive_scan_child=0 AND status IN ('queued','running')
         LIMIT 1 OFFSET 3)",
        [],
        |r| r.get::<_, bool>(0).map(|full| !full),
    )?)
}

fn check_user_job_capacity(db: &Connection) -> Result<()> {
    ensure!(user_job_capacity_available(db)?, "the import queue is full");
    Ok(())
}

fn active_user_job(
    db: &Connection,
    provider: &str,
    operation: &str,
    username: &str,
) -> Result<Option<i64>> {
    Ok(db
        .query_row(
            "SELECT id FROM jobs INDEXED BY jobs_active_user
             WHERE parent_id IS NULL AND operation NOT IN ('publish','compare_game')
                   AND operation NOT IN ('mate_audit','mate_backfill') AND operation<>'mate_review_recovery'
                   AND archive_scan_child=0 AND status IN ('queued','running')
               AND provider=?1 AND operation=?2 AND username=?3
             ORDER BY status,id LIMIT 1",
            params![provider, operation, username],
            |r| r.get(0),
        )
        .optional()?)
}

pub fn start(db: &mut Connection, input: NewJob, admission: &Admission) -> Result<i64> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let ready = admission.check();
    if ready.is_ok() {
        check_user_job_capacity(&tx)?;
    }
    let (provider, operation, username) = match input {
        NewJob::Command(input) => {
            let username = match (input.provider.as_str(), input.operation.as_str()) {
                ("archive", "scan") => String::new(),
                (name, "all" | "new") if Provider::named(name).is_some() => tx
                    .query_row(
                        "SELECT username FROM settings WHERE provider=?1",
                        [&input.provider],
                        |r| r.get(0),
                    )
                    .optional()?
                    .context("save the username in Settings first")?,
                _ => bail!("unknown import operation"),
            };
            if let Some(job) = active_user_job(&tx, &input.provider, &input.operation, &username)? {
                return Ok(job);
            }
            (input.provider, input.operation, username)
        }
    };
    ready?;
    admission.check()?;
    let id = enqueue_import(&tx, &provider, &username, &operation, None)?;
    if provider == "archive" && operation == "scan" {
        let lanes = scan_detectors(&tx)?
            .map(|detector| (scan_operation(detector, true), detector.current_version()))
            .collect::<Vec<_>>();
        ensure!(lanes.len() <= MAX_ARCHIVE_SCAN_LANES, "Too many archive scan detectors");
        tx.execute(
            "UPDATE jobs SET archive_scan_plan=?2 WHERE id=?1",
            params![id, serde_json::to_string(&lanes)?],
        )?;
    }
    if Provider::named(&provider).is_some() {
        ensure!(game_payload_store::admit_output(&tx, id, "provider")?, game_payload_store::Unavailable);
    }
    tx.commit()?;
    if provider == "archive" && operation == "scan" {
        QueueAdmissions { scan_jobs: 1, ..Default::default() }.emit();
    }
    Ok(id)
}

fn enqueue_import(
    db: &Transaction<'_>,
    provider: &str,
    username: &str,
    operation: &str,
    upload: Option<&str>,
) -> Result<i64> {
    db.execute(
        "INSERT INTO jobs(provider,username,operation,game_payload_id,status) VALUES (?1,?2,?3,?4,'queued')",
        params![provider, username, operation, upload],
    )?;
    Ok(db.last_insert_rowid())
}

/// Record one accepted incremental job per saved account and target Study day.
pub fn admit_daily_sync(db: &mut Connection, day: chrono::NaiveDate) -> Result<()> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if !game_sync_settings(&tx)?.enabled {
        return Ok(());
    }
    let day = day.to_string();
    let mut query = tx.prepare_cached(
        "SELECT s.provider,s.username,d.job_id FROM settings s LEFT JOIN daily_game_sync d
          ON d.provider=s.provider AND d.username=s.username
         WHERE s.provider=?2 AND (d.study_day IS NULL OR d.study_day<?1)",
    )?;
    let mut accounts = Vec::new();
    for name in Provider::names() {
        if let Some(account) = query.query_row(params![day, name], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        }).optional()? {
            accounts.push(account);
        }
    }
    drop(query);
    for (provider, username, previous_job) in accounts {
        let job = if let Some(job) = active_user_job(&tx, &provider, "new", &username)? {
            let unstarted: bool = tx.query_row(
                "SELECT status='queued' AND cursor IS NULL FROM jobs WHERE id=?1",
                [job],
                |row| row.get(0),
            )?;
            if !unstarted || previous_job == Some(job) {
                continue;
            }
            job
        } else {
            if active_user_job(&tx, &provider, "all", &username)?.is_some()
                || !user_job_capacity_available(&tx)?
            {
                continue;
            }
            if !game_payload_store::output_available(&tx, "provider")? {
                continue;
            }
            let job = enqueue_import(&tx, &provider, &username, "new", None)?;
            ensure!(game_payload_store::admit_output(&tx, job, "provider")?);
            job
        };
        tx.execute(
            "INSERT INTO daily_game_sync VALUES (?1,?2,?3,?4)
             ON CONFLICT(provider,username) DO UPDATE SET study_day=excluded.study_day,job_id=excluded.job_id",
            params![provider, username, day, job],
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub fn retry(db: &mut Connection, id: i64) -> Result<()> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let user_batch = tx
        .query_row(
            "SELECT parent_id IS NULL AND operation NOT IN ('publish','compare_game','mate_audit','mate_backfill','mate_review_recovery')
             FROM jobs WHERE id=?1 AND deferred_intake IS NULL",
            [id],
            |r| r.get::<_, bool>(0),
        )
        .optional()?
        .unwrap_or(false);
    if user_batch {
        check_user_job_capacity(&tx)?;
    }
    let provider_retry: Option<String> = tx.query_row(
        "SELECT provider FROM jobs WHERE id=?1 AND status='failed' AND operation IN ('all','new')",
        [id], |row| row.get(0),
    ).optional()?;
    if provider_retry.as_deref().and_then(Provider::named).is_some() {
        ensure!(game_payload_store::admit_output(&tx, id, "provider")?, game_payload_store::Unavailable);
    }
    let comparison_lane: Option<i64> = tx
        .query_row(
            "SELECT lane.id FROM jobs lane
         WHERE lane.parent_id=?1 AND lane.operation='compare_all' AND lane.status='failed'
           AND EXISTS(SELECT 1 FROM jobs parent WHERE parent.id=?1 AND parent.status='failed')",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(lane) = comparison_lane {
        retry_feedback_feeder(&tx, lane)?;
    }
    let mut lanes = tx.prepare(
        "UPDATE jobs SET status='queued',error=NULL
         WHERE parent_id=?1 AND archive_scan_child=1 AND status='failed'
           AND EXISTS(SELECT 1 FROM jobs p WHERE p.id=?1 AND p.status='failed')
         RETURNING id,tactic_detector",
    )?;
    let resumed = lanes
        .query_map([id], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(lanes);
    let scan_jobs = if !resumed.is_empty() {
        let scan_jobs = resumed.len() as u64;
        for (lane, detector) in resumed {
            readmit_released_detector(&tx, lane, detector.as_deref())?;
        }
        tx.execute(
            "UPDATE jobs SET status='running',error=NULL WHERE id=?1",
            [id],
        )?;
        scan_jobs
    } else {
        let Some((detector, archive, operation)) = tx.query_row(
                "UPDATE jobs SET status='queued',error=NULL WHERE id=?1 AND status='failed' AND deferred_intake IS NULL
                 AND archive_scan_child=0 AND operation<>'compare_game'
                 RETURNING tactic_detector,provider='archive',operation",
                [id],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, bool>(1)?, row.get::<_, String>(2)?)),
            ).optional()? else {
                bail!("the job is not waiting for retry");
            };
        readmit_released_detector(&tx, id, detector.as_deref())?;
        retry_feedback_feeder(&tx, id)?;
        u64::from(archive && (operation == "scan" || scan_detector(&operation).is_some()))
    };
    tx.commit()?;
    QueueAdmissions { scan_jobs, ..Default::default() }.emit();
    Ok(())
}

fn readmit_released_detector(tx: &Transaction<'_>, id: i64, detector: Option<&str>) -> Result<()> {
    if detector.is_some() && !game_payload_store::output_held(tx, id)? {
        tx.execute("UPDATE jobs SET deferred_intake='detector' WHERE id=?1", [id])?;
    }
    Ok(())
}

/// The public archive scan remains running while its child lanes rotate.
fn refresh_scan_parent(db: &Connection, child: i64) -> Result<()> {
    db.execute(
        "UPDATE jobs SET
         status=CASE
           WHEN EXISTS(SELECT 1 FROM jobs lane WHERE lane.parent_id=jobs.id
                        AND lane.archive_scan_child=1 AND lane.status='failed') THEN 'failed'
           WHEN NOT EXISTS(SELECT 1 FROM jobs lane WHERE lane.parent_id=jobs.id
                            AND lane.archive_scan_child=1 AND lane.status!='done') THEN 'done'
           ELSE 'running' END,
         error=(SELECT lane.error FROM jobs lane WHERE lane.parent_id=jobs.id
                AND lane.archive_scan_child=1 AND lane.status='failed'
                ORDER BY lane.id LIMIT 1)
         WHERE id=(SELECT parent_id FROM jobs WHERE id=?1 AND archive_scan_child=1)",
        [child],
    )?;
    Ok(())
}

#[derive(Clone)]
pub struct FailedTurn {
    pub job_id: i64,
    pub message: String,
}

fn settle_failed_detector_output(tx: &Transaction<'_>, job: i64) -> Result<()> {
    let failed: Option<(String, Option<String>)> = tx.query_row(
        "SELECT operation,tactic_detector FROM jobs WHERE id=?1 AND status='failed'",
        [job], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    if let Some((operation, detector)) = failed {
        if collection_op(&operation) {
            // Preserve the last completed game and previously committed facts.
            // Repeatable collection proofs can regenerate the unfinished game.
            tx.execute(
                "UPDATE jobs SET game_payload_id=NULL,detector_game=NULL,window_offset=0 WHERE id=?1",
                [job],
            )?;
            game_payload_store::retire_detector_proposal(tx, job)?;
        } else if let Some(detector) = detector {
            game_payload_store::park_complete_detector_output(tx, job, &detector)?;
        }
    }
    finish_reclaimed_output(tx, job)
}

fn next_deferred_detector(
    db: &Connection,
    allow_mate_maintenance: bool,
    allow_archive_scan: bool,
    collection_paused: bool,
) -> Result<Option<(i64, i64)>> {
    if !game_payload_store::output_available(db, "detector")? {
        return Ok(None);
    }
    let mut ready = None;
    for detector in TACTIC_DETECTORS {
        if !game_payload_store::detector_recovery_available(db, detector.key)? {
            continue;
        }
        let lane = db.query_row(
            "SELECT ready_order,id FROM jobs INDEXED BY jobs_deferred_detector_order
             WHERE tactic_detector=?1 AND status='queued' AND deferred_intake='detector'
               AND (?2 OR operation NOT IN ('mate_audit','mate_backfill'))
               AND (NOT ?4 OR operation NOT IN ('collection_mate_all','collection_material_all'))
               AND (?3 OR NOT (provider='archive' AND (archive_scan_child=1 OR operation IN ('mate_audit','mate_backfill'))))
             ORDER BY ready_order,id LIMIT 1",
            params![detector.key, allow_mate_maintenance, allow_archive_scan, collection_paused],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        ).optional()?;
        if let Some(lane) = lane
            && ready.is_none_or(|prior| lane < prior)
            && !game_payload_store::output_held(db, lane.1)?
        {
            ready = Some(lane);
        }
    }
    Ok(ready)
}

pub(crate) fn fail_turn(tx: &Transaction<'_>, failed: &FailedTurn) -> Result<()> {
    if tx.execute(
        "UPDATE jobs SET status='failed',error=?2 WHERE id=?1 AND status='running'",
        params![failed.job_id, failed.message],
    )? == 1
    {
        settle_failed_detector_output(tx, failed.job_id)?;
        refresh_scan_parent(tx, failed.job_id)?;
    }
    Ok(())
}

/// Record a failed turn with the next claim. A refused admission leaves both untouched.
#[cfg(test)]
pub fn next(
    db: &mut Connection,
    failed: Option<&FailedTurn>,
    allow_mate_maintenance: bool,
) -> Result<Option<Job>> {
    claim(db, failed, allow_mate_maintenance, true)
}

pub(crate) fn claim(
    db: &mut Connection,
    failed: Option<&FailedTurn>,
    allow_mate_maintenance: bool,
    allow_archive_scan: bool,
) -> Result<Option<Job>> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if let Some(failed) = failed {
        fail_turn(&tx, failed)?;
    }
    // Losing control closes new archive turns. The admitted holder still drains.
    let collection_paused = puzzle_archive_paused(&tx).unwrap_or(true);
    let draining = if collection_paused && allow_archive_scan {
        draining_collection_job(&tx)?
    } else {
        None
    };
    let ready = tx.query_row(
        "SELECT ready_order,id FROM jobs INDEXED BY jobs_ready_order
         WHERE status='queued' AND deferred_intake IS NULL
           AND (NOT ?3 OR operation NOT IN ('collection_mate_all','collection_material_all') OR id IS ?4)
           AND (?1 OR operation NOT IN ('mate_audit','mate_backfill'))
           AND (?2 OR NOT (provider='archive' AND (archive_scan_child=1 OR operation IN ('scan','mate_audit','mate_backfill','compare_game','mate_review_recovery'))))
         ORDER BY ready_order,id LIMIT 1",
        params![allow_mate_maintenance, allow_archive_scan, collection_paused, draining],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
    ).optional()?;
    let mut candidate = ready.map(|key| (key, None));
    if let Some(key) = next_deferred_detector(&tx, allow_mate_maintenance, allow_archive_scan, collection_paused)?
        && candidate.is_none_or(|(head, _)| key < head)
    {
        candidate = Some((key, Some("detector")));
    }
    if game_payload_store::output_available(&tx, "feeder")? {
        let feeder = tx.query_row(
            "SELECT ready_order,id FROM jobs INDEXED BY jobs_deferred_order
             WHERE status='queued' AND deferred_intake='feeder' AND deferred_intake IS NOT NULL
               AND (?1 OR archive_scan_child=0)
             ORDER BY ready_order,id LIMIT 1",
            [allow_archive_scan],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        ).optional()?;
        if let Some(key) = feeder
            && candidate.is_none_or(|(head, _)| key < head)
            && !game_payload_store::output_held(&tx, key.1)?
        {
            candidate = Some((key, Some("feeder")));
        }
    }
    let job = if let Some(((_, id), kind)) = candidate {
        if let Some(kind) = kind {
            ensure!(game_payload_store::admit_output(&tx, id, kind)?);
            tx.execute("UPDATE jobs SET deferred_intake=NULL,intake_visible=1 WHERE id=?1", [id])?;
        }
        Some(tx.query_row(
            "SELECT id,provider,username,operation,window_offset,window_rejected,replay_upload,
                    provider='archive' AND (archive_scan_child=1 OR operation IN ('scan','mate_audit','mate_backfill','compare_game','mate_review_recovery'))
             FROM jobs WHERE id=?1",
            [id],
            |r| Ok(Job {
                id: r.get(0)?,
                provider: r.get(1)?,
                username: r.get(2)?,
                operation: r.get(3)?,
                window_offset: r.get(4)?,
                window_rejected: r.get(5)?,
                replay_upload: r.get(6)?,
                archive_maintenance: r.get(7)?,
            }),
        )?)
    } else {
        None
    };
    if let Some(job) = &job {
        tx.execute("UPDATE jobs SET status='running' WHERE id=?1", [job.id])?;
    }
    tx.commit()?;
    Ok(job)
}

pub fn recover_running(db: &mut Connection) -> Result<usize> {
    let tx = db.transaction()?;
    if let Some(job) = game_payload_store::fresh_detector_owner(&tx)? {
        settle_failed_detector_output(&tx, job)?;
    }
    let recovered = tx.execute(
        "UPDATE jobs SET status='queued' WHERE id IN
        (SELECT id FROM jobs WHERE status='running' AND NOT (
            provider='archive' AND operation='scan' AND EXISTS(
                SELECT 1 FROM jobs lane WHERE lane.parent_id=jobs.id AND lane.archive_scan_child=1
            )) ORDER BY id LIMIT 128)",
        [],
    )?;
    tx.commit()?;
    Ok(recovered)
}

pub fn complete(
    db: &mut Connection,
    id: i64,
    provider: &str,
    username: &str,
    checkpoint: Option<(i64, usize)>,
) -> Result<()> {
    let tx = db.transaction()?;
    complete_in(&tx, id, provider, username, checkpoint)?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn complete_in(
    tx: &Transaction<'_>,
    id: i64,
    provider: &str,
    username: &str,
    checkpoint: Option<(i64, usize)>,
) -> Result<()> {
    if let Some((through, _)) = checkpoint {
        tx.execute("INSERT INTO provider_checkpoint VALUES (?1,?2,?3)
            ON CONFLICT(provider,username) DO UPDATE SET through_at=max(through_at,excluded.through_at)",
            params![provider,username,through])?;
    }
    tx.execute(
        "UPDATE jobs SET status='done',game_payload_id=NULL,error=NULL,
          rejected=CASE WHEN replay_upload=1 THEN window_rejected ELSE max(rejected,?2) END,
          replay_upload=0,window_offset=0,window_rejected=0 WHERE id=?1",
        params![id, checkpoint.map_or(0, |(_, rejected)| rejected)],
    )?;
    refresh_scan_parent(tx, id)?;
    Ok(())
}

/// Commit the completed turn and return its job to the tail in the same transaction.
pub fn yield_turn(
    tx: &Transaction<'_>,
    id: i64,
    cursor: Option<&str>,
    rejected: usize,
) -> Result<()> {
    let moved = tx.execute(
        "UPDATE jobs SET status='queued',cursor=coalesce(?2,cursor),rejected=rejected+?3,
           ready_order=(SELECT last_order+1 FROM job_ready_clock WHERE singleton=1)
         WHERE id=?1 AND status='running'",
        params![id, cursor, rejected],
    )?;
    if moved != 0 {
        tx.execute(
            "UPDATE job_ready_clock SET last_order=last_order+1 WHERE singleton=1",
            [],
        )?;
    }
    Ok(())
}

pub(crate) const MAX_PROVIDER_CURSOR: usize = 256 * 1024;

#[derive(PartialEq)]
pub(crate) struct ProviderProgress {
    job: i64,
    pub cursor: Option<String>,
    pub upload: Option<String>,
    pub rejected: usize,
    pub window_offset: u64,
    pub window_rejected: usize,
}

pub(crate) fn provider_cursor(db: &Connection, id: i64) -> Result<ProviderProgress> {
    let (oversized, progress): (bool, ProviderProgress) = db.query_row(
        "SELECT coalesce(octet_length(cursor)>?2,0),
                CASE WHEN octet_length(cursor)<=?2 THEN cursor END,
                game_payload_id,rejected,window_offset,window_rejected FROM jobs WHERE id=?1 AND status='running'",
        params![id, MAX_PROVIDER_CURSOR], |r| Ok((r.get(0)?, ProviderProgress {
            job: id,
            cursor: r.get(1)?,
            upload: r.get(2)?,
            rejected: r.get(3)?,
            window_offset: r.get(4)?,
            window_rejected: r.get(5)?,
        })),
    )?;
    ensure!(!oversized, "Provider inventory exceeds checkpoint byte limit");
    Ok(progress)
}

impl ProviderProgress {
    fn require_current(&self, tx: &Transaction<'_>) -> Result<()> {
        ensure!(provider_cursor(tx, self.job)? == *self, "provider checkpoint changed");
        Ok(())
    }

    /// Jobs supplies its effective ordinary or recount total. Games supplies
    /// the acceptance decision inside the same transaction as the byte delta.
    pub(crate) fn record(
        &self,
        tx: &Transaction<'_>,
        next: u64,
        total: usize,
        rejected: bool,
    ) -> Result<()> {
        self.require_current(tx)?;
        ensure!(!rejected || total < i64::MAX as usize, "provider rejection count exceeds storage limit");
        staged_record(tx, self.job, next, rejected)
    }

    pub(crate) fn finish(
        &self,
        db: &mut Connection,
        provider: &str,
        username: &str,
        checkpoint: (i64, usize),
    ) -> Result<()> {
        let tx = db.transaction()?;
        self.require_current(&tx)?;
        complete_in(&tx, self.job, provider, username, Some(checkpoint))?;
        tx.commit()?;
        Ok(())
    }
}

/// Rotate after acquiring or finishing a provider window. The file and cursor change together.
pub(crate) fn checkpoint_provider_window(
    db: &mut Connection,
    expected: &ProviderProgress,
    cursor: &str,
    upload: Option<&str>,
    rejected: usize,
) -> Result<()> {
    ensure!(cursor.len() <= MAX_PROVIDER_CURSOR, "Provider inventory exceeds checkpoint byte limit");
    let tx = db.transaction()?;
    expected.require_current(&tx)?;
    let id = expected.job;
    ensure!(
        tx.execute(
            "UPDATE jobs SET game_payload_id=?2,window_offset=0,window_rejected=0
             WHERE id=?1 AND status='running'",
            params![id, upload],
        )? == 1,
        "provider window is no longer active"
    );
    yield_turn(&tx, id, Some(cursor), rejected)?;
    tx.commit()?;
    Ok(())
}

pub fn staged_record(tx: &Transaction<'_>, id: i64, next: u64, rejected: bool) -> Result<()> {
    ensure!(
        tx.execute(
            "UPDATE jobs SET window_offset=?2,window_rejected=window_rejected+?3
             WHERE id=?1 AND status='running' AND window_offset<?2",
            params![id, next, rejected],
        )? == 1,
        "staged byte checkpoint did not advance"
    );
    yield_turn(tx, id, None, 0)
}

pub fn reject_staged_record(db: &mut Connection, id: i64, next: u64) -> Result<()> {
    let tx = db.transaction()?;
    staged_record(&tx, id, next, true)?;
    tx.commit()?;
    Ok(())
}

pub(crate) enum ComparisonState {
    Queued,
    Running,
    Failed,
    Complete,
}

pub(crate) fn comparison_state(
    db: &Connection,
    job: i64,
) -> Result<(ComparisonState, Option<String>)> {
    let (status, error): (String, Option<String>) = db.query_row(
        "SELECT status,substr(error,1,512) FROM jobs WHERE id=?1 AND operation='compare_game'",
        [job],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let status = match status.as_str() {
        "queued" => ComparisonState::Queued,
        "running" => ComparisonState::Running,
        "failed" => ComparisonState::Failed,
        "done" => ComparisonState::Complete,
        _ => bail!("unknown comparison job status"),
    };
    Ok((status, error))
}

pub(crate) fn comparison_capacity(tx: &Transaction<'_>) -> Result<bool> {
    let full: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM jobs INDEXED BY jobs_active_feedback
         WHERE operation='compare_game' AND status IN ('queued','running') LIMIT 1 OFFSET 3)",
        [],
        |row| row.get(0),
    )?;
    Ok(!full)
}

pub(crate) fn retry_comparison(
    tx: &Transaction<'_>,
    job: i64,
    new_version: Option<i64>,
) -> Result<bool> {
    if !game_payload_store::admit_output(tx, job, "comparison")? {
        return Ok(false);
    }
    ensure!(
        tx.execute(
            "UPDATE jobs SET status='queued',error=NULL,detector_version=coalesce(?2,detector_version)
             WHERE id=?1 AND operation='compare_game' AND status IN ('done','failed')
               AND (?2 IS NULL OR (game_payload_id IS NULL AND detector_game IS NULL AND window_offset=0))",
            params![job, new_version],
        )? == 1,
        "comparison job changed"
    );
    Ok(true)
}

pub(crate) fn enqueue_comparison(tx: &Transaction<'_>, version: i64) -> Result<Option<i64>> {
    if !game_payload_store::output_available(tx, "comparison")? {
        return Ok(None);
    }
    tx.execute(
        "INSERT INTO jobs(provider,username,operation,status,detector_version)
         VALUES ('archive','','compare_game','queued',?1)",
        [version],
    )?;
    let job = tx.last_insert_rowid();
    ensure!(game_payload_store::admit_output(tx, job, "comparison")?);
    Ok(Some(job))
}

pub(crate) struct ComparisonCheckpoint<'a> {
    pub job: i64,
    pub game: &'a str,
    pub file: &'a str,
    pub before: usize,
    pub next: Option<usize>,
    pub version: i64,
}

pub(crate) fn advance_comparison(
    tx: &Transaction<'_>,
    checkpoint: ComparisonCheckpoint<'_>,
) -> Result<()> {
    ensure!(
        tx.execute(
            "UPDATE jobs SET window_offset=coalesce(?5,0),
                game_payload_id=CASE WHEN ?5 IS NULL THEN NULL ELSE game_payload_id END,
                detector_game=CASE WHEN ?5 IS NULL THEN NULL ELSE detector_game END,
                status=CASE WHEN ?5 IS NULL THEN 'done' ELSE status END
             WHERE id=?1 AND detector_game=?2 AND game_payload_id=?3 AND window_offset=?4
               AND operation='compare_game' AND status='running' AND detector_version=?6",
            params![checkpoint.job, checkpoint.game, checkpoint.file, checkpoint.before,
                    checkpoint.next, checkpoint.version],
        )? == 1,
        "comparison checkpoint changed"
    );
    Ok(())
}

pub(crate) fn fail_damaged_comparison(tx: &Transaction<'_>, job: i64, file: &str) -> Result<()> {
    ensure!(
        tx.execute(
            "UPDATE jobs SET game_payload_id=NULL,detector_game=NULL,window_offset=0,
                status='failed',error='Could not read the saved comparison. Retry to recompute it.'
             WHERE id=?1 AND game_payload_id=?2 AND status='running' AND operation='compare_game'",
            (job, file),
        )? == 1,
        "comparison checkpoint changed"
    );
    Ok(())
}

pub(crate) fn cursor(db: &Connection, id: i64) -> Result<Option<String>> {
    Ok(db.query_row("SELECT cursor FROM jobs WHERE id=?1", [id], |row| row.get(0))?)
}

pub(crate) fn upload(db: &Connection, id: i64) -> Result<Option<String>> {
    Ok(db.query_row("SELECT game_payload_id FROM jobs WHERE id=?1", [id], |row| row.get(0))?)
}

pub(crate) fn provider_checkpoint(db: &Connection, provider: &str, user: &str) -> Result<Option<i64>> {
    Ok(db.query_row(
        "SELECT through_at FROM provider_checkpoint WHERE provider=?1 AND username=?2",
        params![provider, user],
        |row| row.get(0),
    ).optional()?)
}

pub(crate) fn detector_checkpoint(
    db: &Connection,
    job: i64,
) -> Result<(i64, Option<(String, String)>)> {
    let (version, game, file): (i64, Option<String>, Option<String>) = db.query_row(
        "SELECT detector_version,detector_game,game_payload_id FROM jobs WHERE id=?1",
        [job],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    ensure!(game.is_some() == file.is_some(), "incomplete sealed detector checkpoint");
    Ok((version, game.zip(file)))
}

pub(crate) fn finish_reclaimed_output(tx: &Transaction<'_>, job: i64) -> Result<()> {
    let release = tx
        .query_row(
            "SELECT CASE WHEN status='done' OR deferred_intake IS NOT NULL THEN 0
                         WHEN status='failed' THEN 1 END
             FROM jobs WHERE id=?1",
            [job],
            |row| row.get::<_, Option<bool>>(0),
        )
        .optional()?
        .flatten();
    if let Some(failed) = release {
        game_payload_store::release_empty_output(tx, job, failed)?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn stage(db: &Connection, parent: i64, operation: &str) -> Result<i64> {
    let (detector, _) = scan_detector(operation).context("Unsupported archive scan operation")?;
    Ok(stage_at_revision(db, parent, operation, detector, detector.current_version(), None)?.0)
}

fn stage_at_revision(
    db: &Connection,
    parent: i64,
    operation: &str,
    detector: Detector,
    revision: i64,
    cursor: Option<&str>,
) -> Result<(i64, u64)> {
    let archive = operation == scan_operation(detector, true);
    let inserted = db.execute(
        "INSERT INTO jobs(provider,username,operation,status,parent_id,detector_version,deferred_intake,intake_visible,archive_scan_child,tactic_detector,cursor)
         VALUES ('archive','',?1,'queued',?2,?3,?4,0,?5,?6,?7) ON CONFLICT(parent_id,operation) DO NOTHING",
        params![operation, parent, revision,
                if detector == Detector::Repertoire { "feeder" } else { "detector" }, archive,
                detector.tactic().map(|registered| registered.key), cursor],
    )?;
    let id = db.query_row(
        "SELECT id FROM jobs WHERE parent_id=?1 AND operation=?2",
        params![parent, operation],
        |r| r.get(0),
    )?;
    Ok((id, inserted as u64))
}

fn enqueue(db: &Connection, parent: i64, detector: Detector, game: &str, admissions: &mut QueueAdmissions) -> Result<()> {
    let operation = scan_operation(detector, false);
    let (job, inserted) = stage_at_revision(db, parent, operation, detector, detector.current_version(), None)?;
    admissions.scan_jobs += inserted;
    let new_assignment = db.execute(
        "INSERT OR IGNORE INTO job_games(job_id,game_id) VALUES (?1,?2)",
        params![job, game],
    )? == 1;
    // The import may enrich an assignment previously excluded as undated.
    // Reopen an exact unfinished child even if the parent already knew it.
    let reactivated = if !new_assignment && detector != Detector::Repertoire
        && crate::db::Database::version(db)? >= crate::db::GAME_TACTICS_CUTOFF_SCHEMA {
        db.execute("UPDATE job_games SET cutoff_excluded=0 WHERE job_id=?1 AND game_id=?2 AND scanned=0
            AND (cutoff_excluded=1 OR EXISTS(SELECT 1 FROM jobs WHERE id=?1 AND status='done'))",params![job,game])?==1
    } else { false };
    if new_assignment || reactivated {
        admissions.scan_games += 1;
        // An unfinished parent can resume after its earlier child batch completed.
        let reopened = db.execute(
            "UPDATE jobs SET status='queued',deferred_intake=?2 WHERE id=?1 AND status='done'",
            params![job, scan_detector(operation).map(|(detector, _)| {
                if detector == Detector::Repertoire { "feeder" } else { "detector" }
            })],
        )?;
        admissions.scan_jobs += reopened as u64;
    }
    Ok(())
}

pub(crate) fn record_archive_result(
    tx: &Transaction<'_>,
    job: i64,
    game_id: &str,
    added: bool,
    (was_excluded, tactic_eligible): (bool, bool),
) -> Result<QueueAdmissions> {
    let mut admissions = QueueAdmissions::default();
    let first_import = tx.execute(
        "INSERT OR IGNORE INTO job_games(job_id,game_id,scanned) VALUES (?1,?2,1)",
        params![job, game_id],
    )? == 1;
    if first_import {
        tx.execute(
            "UPDATE jobs SET added=added+?1,existing=existing+?2 WHERE id=?3",
            params![added, !added, job],
        )?;
    }
    if (first_import && added) || (was_excluded && tactic_eligible) {
        for detector in scan_detectors(tx)? {
            if (detector == Detector::Repertoire && added)
                || (detector != Detector::Repertoire && tactic_eligible
                    && !crate::game_tactics_cutoff::detector_excluded(tx, game_id, detector)?) {
                enqueue(tx, job, detector, game_id, &mut admissions)?;
            }
        }
    }
    Ok(admissions)
}

pub(crate) fn start_archive_scan(tx: &Transaction<'_>, job: i64, cursor: &str) -> Result<QueueAdmissions> {
    let saved: Option<String> = tx.query_row(
        "SELECT archive_scan_plan FROM jobs WHERE id=?1 AND status='running'
         AND provider='archive' AND operation='scan' AND parent_id IS NULL",
        [job],
        |row| row.get(0),
    )?;
    let saved = saved.context("Archive scan has no admitted detector plan")?;
    let lanes: Vec<(String, i64)> = serde_json::from_str(&saved)?;
    ensure!((1..=MAX_ARCHIVE_SCAN_LANES).contains(&lanes.len()), "Invalid archive scan plan");
    let mut operations = std::collections::BTreeSet::new();
    let before = tx.total_changes();
    let mut admissions = QueueAdmissions::default();
    for (operation, revision) in &lanes {
        let detector = scan_detector(operation)
            .filter(|(detector, _)| operation == scan_operation(*detector, true))
            .map(|(detector, _)| detector)
            .context("Unsupported admitted archive detector")?;
        ensure!(*revision > 0 && operations.insert(operation), "Invalid archive scan lane");
        let (_, inserted) = stage_at_revision(tx, job, operation, detector, *revision, Some(cursor))?;
        admissions.scan_jobs += inserted;
    }
    tx.execute("UPDATE jobs SET archive_scan_plan=NULL WHERE id=?1", [job])?;
    ensure!(tx.total_changes() - before <= MAX_APPLY_ROWS, "Archive scan expansion exceeds its row budget");
    Ok(admissions)
}

fn scan_detectors(db: &Connection) -> Result<impl Iterator<Item = Detector>> {
    let simple = crate::db::Database::version(db)? >= crate::db::SIMPLE_GAME_TACTICS_SCHEMA;
    Ok(std::iter::once(Detector::Repertoire).chain(crate::scanner::admitted_tactics(simple)))
}

pub(crate) fn seal_detector(tx: &Transaction<'_>, job: i64, game: &str, file: &str) -> Result<()> {
    ensure!(
        tx.execute(
            "UPDATE jobs SET detector_game=?2,game_payload_id=?3,window_offset=0
             WHERE id=?1 AND status='running' AND game_payload_id IS NULL",
            params![job, game, file],
        )? == 1,
        "detector claim changed"
    );
    yield_turn(tx, job, None, 0)?;
    Ok(())
}

pub(crate) struct DetectorCheckpoint<'a> {
    pub job: i64,
    pub detector: Detector,
    pub version: i64,
    pub game: &'a str,
    pub file: Option<&'a str>,
    pub before: u64,
    pub after: u64,
    pub finished: bool,
    pub archive: bool,
}

/// The runner owns whether this checkpoint accepts ordinary findings or
/// collection-only publication.
pub(crate) fn collection_scan_scope(db: &Connection, job: i64) -> Result<Option<bool>> {
    Ok(db.query_row("SELECT operation FROM jobs WHERE id=?1", [job], |row| {
        let operation = row.get_ref(0)?.as_str()?;
        Ok(collection_op(operation).then(|| collection_archive_op(operation)))
    })?)
}

pub(crate) fn advance_detector_window(
    tx: &Transaction<'_>,
    batch: &DetectorCheckpoint<'_>,
) -> Result<()> {
    let sealed_game = batch.file.map(|_| batch.game);
    ensure!(
        tx.execute(
            "UPDATE jobs SET window_offset=?6,
                game_payload_id=CASE WHEN ?7 THEN NULL ELSE game_payload_id END,
                detector_game=CASE WHEN ?7 THEN NULL ELSE detector_game END,
                deferred_intake=CASE WHEN ?7 AND tactic_detector IS NOT NULL
                                     THEN 'detector' ELSE deferred_intake END
             WHERE id=?1 AND detector_game IS ?2 AND game_payload_id IS ?3
               AND window_offset=?4 AND detector_version=?5 AND status='running'
               AND (operation=?8 OR (?8='mate_all' AND operation='mate_backfill')
                                 OR (?8='mate_new' AND operation='mate_audit')
                                 OR (?8='mate_all' AND operation IN ('collection_mate_all','collection_mate_live'))
                                 OR (?8='simple_tactics_all' AND operation IN ('collection_material_all','collection_material_live')))",
            params![
                batch.job,
                sealed_game,
                batch.file,
                batch.before,
                batch.version,
                batch.after,
                batch.finished,
                scan_operation(batch.detector, batch.archive),
            ],
        )? == 1,
        "detector checkpoint changed"
    );
    Ok(())
}

/// Retain an excluded detector window at its original receipt address. The
/// window and evidence commit together in the caller's Runner transaction.
pub(crate) fn archive_cutoff_seal(
    tx: &Transaction<'_>,
    batch: &DetectorCheckpoint<'_>,
    observations: &str,
) -> Result<()> {
    if let Some(payload) = batch.file {
        tx.execute(
            "INSERT INTO game_tactic_cutoff_retired_seals
             (job,payload,game_id,detector_version,before_offset,after_offset,observations)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![batch.job,payload,batch.game,batch.version,batch.before,batch.after,observations],
        )?;
    }
    Ok(())
}

pub(crate) fn settle_detector_window(
    tx: &Transaction<'_>,
    batch: &DetectorCheckpoint<'_>,
    found: usize,
    cursor: Option<&str>,
    cutoff_excluded: bool,
) -> Result<()> {
    if found != 0 {
        tx.execute(
            "UPDATE jobs SET found=found+?1 WHERE id=?2",
            params![found, batch.job],
        )?;
        if batch.archive {
            tx.execute(
                "UPDATE jobs SET found=found+?1 WHERE id=(SELECT parent_id FROM jobs WHERE id=?2)",
                params![found, batch.job],
            )?;
        }
    }
    if batch.finished {
        if cutoff_excluded {
            tx.execute("INSERT INTO job_games(job_id,game_id,cutoff_excluded) VALUES (?1,?2,1)
                ON CONFLICT(job_id,game_id) DO UPDATE SET cutoff_excluded=1", params![batch.job,batch.game])?;
        } else {
            complete_scan_game(tx, batch.job, batch.game, batch.archive)?;
        }
        if batch.detector.tactic().is_some() {
            // If staging reclaimed an empty proposal before this checkpoint,
            // there will be no later physical-delete callback to release it.
            game_payload_store::release_empty_output(tx, batch.job, false)?;
        }
        if batch.detector == Detector::Mate && !cutoff_excluded {
            tx.execute(
                "UPDATE jobs SET added=added+1 WHERE id=?1 AND parent_id IS NULL",
                [batch.job],
            )?;
        }
    }
    let cursor = cursor.filter(|_| batch.finished);
    yield_turn(tx, batch.job, cursor, 0)?;
    Ok(())
}

/// Advance the runner past an excluded game without recording a completed scan.
pub(crate) fn skip_cutoff_game(tx: &Transaction<'_>, job: i64, game: &str, cursor: Option<&str>, detector: Detector) -> Result<()> {
    ensure!(crate::game_tactics_cutoff::detector_excluded(tx, game, detector)?, crate::writer::Unavailable);
    tx.execute("INSERT INTO job_games(job_id,game_id,cutoff_excluded) VALUES (?1,?2,1)
        ON CONFLICT(job_id,game_id) DO UPDATE SET cutoff_excluded=1", params![job,game])?;
    game_payload_store::release_empty_output(tx, job, false)?;
    tx.execute("UPDATE jobs SET deferred_intake='detector' WHERE id=?1 AND tactic_detector IS NOT NULL", [job])?;
    yield_turn(tx, job, cursor, 0)
}

pub(crate) fn skip_cutoff_page(tx: &Transaction<'_>, job: i64, cursor: &str, revision: i64) -> Result<()> {
    ensure!(crate::capture_publication::eligibility::revision(tx)? == revision, crate::writer::Unavailable);
    game_payload_store::release_empty_output(tx, job, false)?;
    tx.execute("UPDATE jobs SET deferred_intake='detector' WHERE id=?1 AND tactic_detector IS NOT NULL", [job])?;
    yield_turn(tx, job, Some(cursor), 0)
}

pub(crate) fn settle_cutoff_proposal(tx: &Transaction<'_>, job: i64, game: &str, detector: Detector) -> Result<()> {
    use game_payload_store::{Kind, OutputProposal};
    ensure!(crate::game_tactics_cutoff::detector_excluded(tx, game, detector)?, crate::writer::Unavailable);
    match game_payload_store::recover_output(tx, job, Kind::Detector)? {
        Some(OutputProposal::Complete { id, basis }) if basis==game => seal_detector(tx, job, game, &id),
        Some(OutputProposal::Partial { id, basis, .. }) if basis==game => {
            game_payload_store::retire_output(tx, job, &id)?;
            tx.execute("UPDATE jobs SET deferred_intake='detector' WHERE id=?1 AND tactic_detector IS NOT NULL", [job])?;
            yield_turn(tx, job, None, 0)
        }
        _ => Err(game_payload_store::Unavailable.into()),
    }
}

pub(crate) fn mark_scanned(db: &Connection, job: i64, game: &str) -> Result<()> {
    db.execute(
        "INSERT INTO job_games(job_id,game_id,scanned) VALUES (?1,?2,1)
         ON CONFLICT(job_id,game_id) DO UPDATE SET scanned=1",
        params![job, game],
    )?;
    Ok(())
}

pub(crate) fn complete_scan_game(db: &Transaction<'_>, job: i64, game: &str, archive: bool) -> Result<()> {
    mark_scanned(db, job, game)?;
    if archive {
        // Count genuinely completed scans across all admitted lanes. Passing
        // over a retired, unscanned game never inflates this count.
        db.execute(
            "UPDATE jobs SET added=added+1 WHERE id=(SELECT parent_id FROM jobs WHERE id=?1)
             AND NOT EXISTS (
                SELECT 1 FROM jobs sibling
                WHERE sibling.parent_id=jobs.id AND sibling.id<>?1
                  AND sibling.archive_scan_child=1
                  AND NOT EXISTS (
                    SELECT 1 FROM job_games done WHERE done.job_id=sibling.id
                      AND done.game_id=?2 AND done.scanned=1
                  )
             )",
            params![job, game],
        )?;
    }
    Ok(())
}

/// Bounded page of a game's accepted assignments. The game/job index bounds
/// the read before looking up the exact owning jobs.
pub(crate) fn repair_cutoff_page(
    tx: &Transaction<'_>,
    repair: &crate::game_tactics_cutoff::RunnerRepair,
) -> Result<Option<i64>> {
    let game = &repair.game;
    let mut page = tx.prepare("SELECT jg.job_id,j.tactic_detector IS NOT NULL,jg.cutoff_excluded,j.operation
        FROM job_games jg INDEXED BY job_games_cutoff_repair CROSS JOIN jobs j ON j.id=jg.job_id
        WHERE jg.game_id=?1 AND jg.job_id>?2 ORDER BY jg.job_id LIMIT 24")?;
    let assignments = page.query_map(params![game, repair.after_job], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?, r.get::<_, bool>(2)?, r.get::<_, String>(3)?))
    })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for &(job, tactics, excluded, ref operation) in &assignments {
        if !tactics { continue; }
        let (detector, _) = scan_detector(operation).context("Unknown tactic assignment")?;
        let target = repair.excluded(detector);
        if excluded != target {
            tx.execute("UPDATE job_games SET cutoff_excluded=?3 WHERE job_id=?1 AND game_id=?2", params![job,game,target])?;
        }
    }
    Ok(assignments.last().map(|(job,_,_,_)|*job))
}

#[cfg(test)]
mod tests {
    #[test]
    fn manual_upload_cancels_during_whitespace_validation() -> anyhow::Result<()> {
        let checks = std::cell::Cell::new(0);
        let stopped = || {
            checks.set(checks.get() + 1);
            checks.get() == 3
        };
        let pgn = format!("{}1. e4 *", "\u{2003}".repeat(32 * 1024));
        let upload = || ("dataset".to_owned(), "01234567-89ab-cdef-0123-456789abcdef".to_owned());
        let (dataset, request) = upload();
        let cancelled = UploadIdentity::new(dataset, request, "Learner", &pgn, &stopped);
        assert!(
            matches!(cancelled, Err(error) if error.is::<game_payload_store::Unavailable>()),
            "Upload validation did not stop inside the whitespace prefix"
        );
        let (dataset, request) = upload();
        let identity = UploadIdentity::new(dataset, request, "Learner", &pgn, &|| false)?;
        let (dataset, request) = upload();
        let trimmed = UploadIdentity::new(dataset, request, "Learner", pgn.trim(), &|| false)?;
        assert_ne!(identity.fingerprint, trimmed.fingerprint);
        Ok(())
    }

    fn start(db: &mut Connection, input: NewJob) -> Result<i64> {
        super::start(db, input, &crate::jobs::Admission::Enabled)
    }

    use super::*;
    use crate::db::Database;
    use std::{path::Path, time::Duration};

    fn original_games_db(path: &Path) -> Result<Connection> {
        let db = Connection::open(path)?;
        db.execute_batch("PRAGMA journal_mode=WAL;")?;
        // The original Tactics table acquired source_url in a later schema.
        db.execute_batch(
            &include_str!("schema.sql").replace("game_ply INTEGER, source_url TEXT", "game_ply INTEGER"),
        )?;
        db.execute_batch(include_str!("opening_order.sql"))?;
        db.pragma_update(None, "application_id", 0x544d5032)?;
        db.execute("INSERT INTO metadata VALUES ('retained-games')", [])?;
        Ok(db)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn legacy_unscanned_games_migrate_and_resume_through_the_current_worker() -> Result<()> {
        use crate::{chess, uploads::Staging, writer::Writer};

        for version in [0, 1] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("legacy-games.sqlite3");
            let old = original_games_db(&path)?;
            if version == 1 {
                old.execute_batch(include_str!("opening_policy.sql"))?;
            }
            assert_eq!(Database::version(&old)?, version);

            let fen = "4k3/8/8/n2n4/8/8/8/R2RK3 w - - 0 1";
            let pending = chess::Route { fen: fen.into(), moves: vec!["e1e2".into()] };
            let scanned = chess::Route { fen: fen.into(), moves: vec!["e1d2".into()] };
            for (id, route) in [("pending", &pending), ("scanned", &scanned)] {
                old.execute(
                    "INSERT INTO games(id,white,black,learner_color,route,played_on)
                     VALUES (?1,'Learner','Opponent','white',?2,'2026.12.01')",
                    params![id, serde_json::to_string(route)?],
                )?;
            }
            old.execute_batch(
                "INSERT INTO jobs(id,provider,username,operation,cursor,status,added,found)
                 VALUES (41,'pgn','Learner','upload','123','done',2,1),
                        (42,'archive','','scan',NULL,'done',0,0);
                 INSERT INTO job_games(job_id,game_id,scanned)
                 VALUES(41,'pending',0),(41,'scanned',1),(42,'pending',0);",
            )?;
            drop(old);

            Database::migrate_games(&path)?;
            let db = Database::init(&path)?;
            assert_eq!(crate::db::dataset(&db)?, "retained-games");
            let original: (String, String, String, usize, usize) = db.query_row(
                "SELECT operation,cursor,status,added,found FROM jobs WHERE id=41",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )?;
            assert_eq!(original, ("upload".into(), "123".into(), "done".into(), 2, 1));
            let old_links = db.prepare(
                "SELECT job_id,game_id,scanned FROM job_games WHERE job_id IN (41,42)
                 ORDER BY job_id,game_id",
            )?.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, bool>(2)?))
            })?.collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(old_links, [(41, "pending".into(), false), (41, "scanned".into(), true),
                (42, "pending".into(), false)]);
            let children = db.prepare(
                "SELECT j.operation,j.parent_id,g.game_id,g.scanned FROM jobs j
                 JOIN job_games g ON g.job_id=j.id WHERE j.parent_id IN (41,42)
                 ORDER BY j.operation",
            )?.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?,
                    row.get::<_, bool>(3)?))
            })?.collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(children, [("capture_new".into(), 41, "pending".into(), false),
                ("compare_new".into(), 41, "pending".into(), false)]);
            assert_eq!(crate::games::book_game(&db, "pending")?.0.route(), pending);

            let writer = Writer::start(db, None)?;
            let (stop, _) = tokio::sync::watch::channel(false);
            let (staging, reclaimer) = Staging::start_joinable(&path, writer.clone(), stop.subscribe())?;
            let worker = crate::start_games(&path, &writer, &staging, stop.subscribe())
                .context("could not start the Games worker")?;
            let progress = tokio::time::timeout(Duration::from_secs(8), async {
                let db = Database::read(&path)?;
                loop {
                    let (done, failed) = db.query_row(
                        "SELECT count(*) FILTER(WHERE j.status='done' AND g.scanned=1),
                            count(*) FILTER(WHERE j.status='failed')
                         FROM jobs j JOIN job_games g ON g.job_id=j.id WHERE j.parent_id=41",
                        [],
                        |row| Ok((row.get::<_, usize>(0)?, row.get::<_, usize>(1)?)),
                    )?;
                    ensure!(failed == 0, "retained detector child failed");
                    if done == 2 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                let findings = db.prepare("SELECT game_id,ply FROM missed_captures ORDER BY game_id,ply")?
                    .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, usize>(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                ensure!(findings == [("pending".into(), 0)], "unexpected preserved work {findings:?}");
                Ok::<_, anyhow::Error>(())
            }).await;
            stop.send_replace(true);
            let worker_result = worker.thread.join().expect("Games worker panicked");
            let reclaimer_result = reclaimer.join().expect("Games reclaimer panicked");
            writer.close();
            worker_result?;
            reclaimer_result?;
            progress.context("retained detector children did not complete")??;
        }
        Ok(())
    }

    #[test]
    fn upload_receipt_migration_preserves_predecessor_jobs_and_inline_payloads() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("retained.sqlite3");
        let db = crate::Database::predecessor(&path, 79)?;
        let dataset = crate::db::dataset(&db)?;
        db.execute_batch("
            INSERT INTO jobs(id,provider,username,operation,status,payload,cursor)
            VALUES (41,'pgn','Learner','upload','running','1. e4 *','19');
            INSERT INTO jobs(id,provider,username,operation,status,upload_file,window_offset)
            VALUES (42,'pgn','Learner','upload','queued','aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',43);
        ")?;
        drop(db);
        let uploads = path.with_extension("uploads");
        std::fs::create_dir(&uploads)?;
        let sidecar = uploads.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let source_bytes = b"[White \"Learner\"]\n[Black \"Other\"]\n\n1. e4 *";
        std::fs::write(&sidecar, source_bytes)?;
        crate::Database::migrate_games(&path)?;
        assert_eq!(std::fs::read(&sidecar)?, source_bytes);

        let mut db = crate::Database::init(&path)?;
        let retained: (String, String, String) = db.query_row(
            "SELECT status,game_payload_id,cursor FROM jobs WHERE id=41", [],
            |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
        )?;
        assert_eq!(retained, ("running".into(),"legacy-41".into(),"19".into()));
        let staged: (String, i64) = db.query_row(
            "SELECT game_payload_id,window_offset FROM jobs WHERE id=42", [],
            |row| Ok((row.get(0)?,row.get(1)?)),
        )?;
        assert_eq!(staged, ("legacy-42".into(),43));
        assert_eq!(crate::game_payload_store::read_chunk(&db, "legacy-41", 0)?, b"1. e4 *");
        assert_eq!(crate::game_payload_store::read_chunk(&db, "legacy-42", 0)?, source_bytes);
        let identity = UploadIdentity::new(
            dataset, "aaaaaaaa-0000-4000-8000-000000000006".into(),
            "Learner", "1. c4 *", &|| false,
        )?;
        assert!(identity.receipt(&db)?.is_none());
        crate::game_payload_store::stage_fixture(
            &mut db, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", crate::game_payload_store::Kind::Pgn, b"1. c4 *",
        )?;
        let receipt = accept_upload(&mut db, &identity, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", &Admission::Enabled)?;
        assert!(receipt.id > 42);
        assert_eq!(
            accept_upload(&mut db, &identity, "cccccccccccccccccccccccccccccccc", &Admission::Unavailable)?.id,
            receipt.id,
        );
        let count: i64 = db.query_row("SELECT count(*) FROM jobs", [], |row| row.get(0))?;
        assert_eq!(count, 3);
        Ok(())
    }

    #[test]
    fn archive_cooldown_preserves_checkpoints_and_other_ready_jobs() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("paced.sqlite3"))?;
        db.execute_batch(
            "INSERT INTO jobs(id,provider,username,operation,status,archive_scan_child,tactic_detector,cursor)
             VALUES(1,'archive','','scan','queued',0,NULL,NULL),
                   (2,'archive','','capture_all','queued',1,'capture','saved-detector-checkpoint'),
                   (3,'archive','','compare_all','queued',1,NULL,'saved-compare-checkpoint'),
                   (4,'lichess','player','new','queued',0,NULL,NULL);
             UPDATE jobs SET deferred_intake='detector' WHERE id=2;
             UPDATE jobs SET deferred_intake='feeder' WHERE id=3;",
        )?;
        assert_eq!(claim(&mut db, None, true, false)?.unwrap().id, 4);
        assert!(claim(&mut db, None, true, false)?.is_none());
        assert!(claim(&mut db, None, true, true)?.unwrap().archive_maintenance);
        let job = claim(&mut db, None, true, true)?.unwrap();
        assert_eq!(job.id, 2);
        assert_eq!(
            db.query_row("SELECT cursor FROM jobs WHERE id=?1", [job.id], |row| row.get::<_, String>(0))?,
            "saved-detector-checkpoint"
        );
        let job = claim(&mut db, None, true, true)?.unwrap();
        assert_eq!(job.id, 3);
        assert_eq!(
            db.query_row("SELECT cursor FROM jobs WHERE id=?1", [job.id], |row| row.get::<_, String>(0))?,
            "saved-compare-checkpoint"
        );
        Ok(())
    }

    #[test]
    fn queued_turns_migrate_and_rotate_in_durable_order() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("legacy-ready-order.sqlite3");
        let old = original_games_db(&path)?;
        old.execute_batch(include_str!("opening_policy.sql"))?;
        old.execute_batch(include_str!("game_pipeline.sql"))?;
        old.execute_batch(include_str!("prepared_queue.sql"))?;
        assert_eq!(Database::version(&old)?, 3);
        old.execute_batch(
            "INSERT INTO jobs(provider,username,operation,status) VALUES
             ('archive','','scan','running'), ('archive','','scan','queued'),
             ('archive','','scan','queued')",
        )?;
        drop(old);
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        assert_eq!(recover_running(&mut db)?, 1);

        assert_eq!(next(&mut db, None, true)?.unwrap().id, 1);
        let tx = db.transaction()?;
        yield_turn(&tx, 1, Some("checkpoint"), 1)?;
        tx.commit()?;
        assert_eq!(next(&mut db, None, true)?.unwrap().id, 2);
        let failed = FailedTurn {
            job_id: 2,
            message: "fixture".into(),
        };
        assert_eq!(next(&mut db, Some(&failed), true)?.unwrap().id, 3);
        retry(&mut db, 2)?;
        complete(&mut db, 3, "archive", "", None)?;

        let resumed = next(&mut db, None, true)?.unwrap();
        assert_eq!(resumed.id, 1);
        assert_eq!(
            db.query_row("SELECT cursor FROM jobs WHERE id=?1", [resumed.id], |row| {
                row.get::<_, String>(0)
            })?,
            "checkpoint"
        );
        assert_eq!(
            views(&db)?.iter().find(|job| job.id == 1).unwrap().rejected,
            1
        );
        assert_eq!(next(&mut db, None, true)?.unwrap().id, 2);
        Ok(())
    }

    #[test]
    fn mate_maintenance_retry_does_not_compete_for_foreground_admission() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("runner.sqlite3"))?;
        db.execute_batch(
            "INSERT INTO jobs(provider,username,operation,status) VALUES
               ('pgn','one','upload','queued'), ('pgn','two','upload','queued'),
               ('pgn','three','upload','queued'), ('pgn','four','upload','queued'),
               ('archive','','mate_audit','failed'), ('archive','','mate_backfill','failed'),
               ('pgn','five','upload','failed');",
        )?;
        assert!(!user_job_capacity_available(&db)?);
        retry(&mut db, 5)?;
        retry(&mut db, 6)?;
        assert!(retry(&mut db, 7).is_err());
        let status = |id| -> Result<String> {
            Ok(
                db.query_row("SELECT status FROM jobs WHERE id=?1", [id], |row| {
                    row.get(0)
                })?,
            )
        };
        assert_eq!(status(5)?, "queued");
        assert_eq!(status(6)?, "queued");
        assert_eq!(status(7)?, "failed");
        Ok(())
    }

    #[test]
    fn admission_work_excludes_children_and_finished_jobs() -> Result<()> {
        use crate::jobs::StartJob;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };

        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("admission.sqlite3"))?;
        let scan = || {
            NewJob::Command(StartJob {
                provider: "archive".into(),
                operation: "scan".into(),
            })
        };
        let first = start(&mut db, scan())?;
        let measure = |db: &Connection| -> Result<[usize; 3]> {
            let steps = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&steps);
            db.progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, Relaxed);
                    false
                }),
            );
            check_user_job_capacity(db)?;
            let capacity = steps.swap(0, Relaxed);
            assert_eq!(active_user_job(db, "archive", "scan", "")?, Some(first));
            let hit = steps.swap(0, Relaxed);
            assert_eq!(active_user_job(db, "lichess", "new", "Fixture")?, None);
            let miss = steps.load(Relaxed);
            db.progress_handler(0, None::<fn() -> bool>);
            Ok([capacity, hit, miss])
        };
        let small = measure(&db)?;
        db.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(2) UNION ALL SELECT i+1 FROM n WHERE i<100001)
             INSERT INTO jobs(id,parent_id,provider,username,operation,status)
             SELECT i,CASE WHEN i%2=0 THEN i END,'archive','','scan',
                    CASE WHEN i%2=0 THEN 'queued' ELSE 'done' END FROM n;",
        )?;
        let large = measure(&db)?;
        eprintln!("Games admission SQL steps [capacity, hit, miss]: {small:?} -> {large:?}");
        assert!(small.into_iter().chain(large).all(|steps| steps <= 100));
        assert_eq!(start(&mut db, scan())?, first);

        db.execute_batch(
            "INSERT INTO jobs(provider,username,operation,status) VALUES
            ('pgn','Fixture','upload','queued'), ('pgn','Fixture','upload','queued'),
            ('pgn','Fixture','upload','queued'), ('pgn','Fixture','upload','failed');",
        )?;
        let failed = db.last_insert_rowid();
        assert_eq!(
            start(&mut db, scan()).unwrap_err().to_string(),
            "the import queue is full"
        );
        assert_eq!(
            retry(&mut db, failed).unwrap_err().to_string(),
            "the import queue is full"
        );
        complete(&mut db, first, "archive", "", None)?;
        retry(&mut db, failed)?;
        Ok(())
    }

    #[test]
    fn recent_job_remains_visible_alongside_prior_failures() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let db = Database::init(&directory.path().join("views.sqlite3"))?;
        for _ in 0..12 {
            db.execute("INSERT INTO jobs(provider,username,operation,status) VALUES ('pgn','Learner','upload','failed')", [])?;
        }
        db.execute("INSERT INTO jobs(provider,username,operation,status) VALUES ('archive','','scan','queued')", [])?;
        let jobs = views(&db)?;
        assert_eq!(jobs[0].status, "queued");
        assert_eq!(jobs.iter().filter(|job| job.status == "failed").count(), 12);
        Ok(())
    }

    #[test]
    fn registered_accounts_share_sync_and_retry_admission() -> Result<()> {
        for name in ["chesscom", "lichess"] {
            let root = tempfile::tempdir()?;
            let mut db = Database::init(&root.path().join("sync.sqlite3"))?;
            save_settings(&mut db, [(name.to_owned(), "player".to_owned())].into())?;
            save_game_sync_settings(&db, GameSyncSettings { enabled: true })?;
            admit_daily_sync(&mut db, chrono::NaiveDate::from_ymd_opt(2026, 11, 29).unwrap())?;
            let jobs = views(&db)?;
            assert_eq!(jobs.len(), 1);
            assert_eq!(jobs[0].provider, name);
            let id = jobs[0].id;
            assert!(game_payload_store::output_held(&db, id)?);
            db.execute("UPDATE jobs SET status='failed' WHERE id=?1", [id])?;
            assert!(!game_payload_store::output_held(&db, id)?);
            retry(&mut db, id)?;
            assert!(game_payload_store::output_held(&db, id)?);
            assert_eq!(views(&db)?[0].status, "queued");
        }
        Ok(())
    }

    #[test]
    fn daily_sync_uses_the_existing_import_slot_and_survives_restart() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("sync.sqlite3");
        let mut db = Database::init(&path)?;
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 29).unwrap();
        let tomorrow = day.succ_opt().unwrap();
        save_settings(
            &mut db,
            [("lichess".to_owned(), "player".to_owned())].into(),
        )?;
        admit_daily_sync(&mut db, day)?;
        assert!(views(&db)?.is_empty());
        let manual = start(
            &mut db,
            NewJob::Command(crate::jobs::StartJob {
                provider: "lichess".to_owned(),
                operation: "new".to_owned(),
            }),
        )?;
        save_game_sync_settings(&db, GameSyncSettings { enabled: true })?;
        admit_daily_sync(&mut db, day)?;
        drop(db);

        let mut db = Database::open(&path)?;
        admit_daily_sync(&mut db, day)?;
        admit_daily_sync(&mut db, tomorrow)?;
        assert_eq!(
            views(&db)?.iter().map(|job| job.id).collect::<Vec<_>>(),
            [manual]
        );

        db.execute("UPDATE jobs SET status='failed' WHERE id=?1", [manual])?;
        admit_daily_sync(&mut db, day)?;
        assert_eq!(views(&db)?.len(), 1);
        admit_daily_sync(&mut db, tomorrow)?;
        let jobs = views(&db)?;
        assert_eq!(jobs.len(), 2);
        assert_eq!(
            (&*jobs[0].provider, &*jobs[0].operation),
            ("lichess", "new")
        );
        assert_eq!((&*jobs[1].status, jobs[1].id), ("failed", manual));
        Ok(())
    }

    #[test]
    fn daily_sync_waits_for_an_incremental_import_with_a_frozen_window() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("sync.sqlite3"))?;
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 29).unwrap();
        save_settings(
            &mut db,
            [("lichess".to_owned(), "player".to_owned())].into(),
        )?;
        save_game_sync_settings(&db, GameSyncSettings { enabled: true })?;
        let manual = start(
            &mut db,
            NewJob::Command(crate::jobs::StartJob {
                provider: "lichess".to_owned(),
                operation: "new".to_owned(),
            }),
        )?;
        db.execute("UPDATE jobs SET status='running' WHERE id=?1", [manual])?;
        admit_daily_sync(&mut db, day)?;
        assert_eq!(
            db.query_row("SELECT count(*) FROM daily_game_sync", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        db.execute(
            "UPDATE jobs SET status='queued',cursor='{}' WHERE id=?1",
            [manual],
        )?;
        admit_daily_sync(&mut db, day)?;
        assert_eq!(views(&db)?.len(), 1);

        db.execute("UPDATE jobs SET status='done' WHERE id=?1", [manual])?;
        admit_daily_sync(&mut db, day)?;
        let jobs = views(&db)?;
        assert_eq!(jobs.len(), 2);
        assert_eq!((&*jobs[0].operation, &*jobs[0].status), ("new", "queued"));
        Ok(())
    }
}

pub(crate) fn seed_mate_review_recovery(tx: &Transaction<'_>) -> Result<()> {
    let seeded = tx.execute(
        "INSERT INTO jobs(provider, username, operation, status, payload)
         SELECT 'archive', '', 'mate_review_recovery', 'queued', json_array(game_id, ply)
         FROM mate_review_recovery_pending WHERE singleton=1",
        [],
    )?;
    if seeded == 1 {
        tx.execute("DELETE FROM mate_review_recovery_pending WHERE singleton=1", [])?;
    }
    Ok(())
}

pub(crate) fn mate_recovery_window(db: &Connection, job: i64) -> Result<(Option<String>, String)> {
    Ok(db.query_row(
        "SELECT cursor,payload FROM jobs WHERE id=?1 AND operation='mate_review_recovery' AND status='running'",
        [job], |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

pub(crate) fn check_mate_recovery(tx: &Transaction<'_>, job: i64, cursor: Option<&str>) -> Result<()> {
    let active: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM jobs WHERE id=?1 AND status='running'
         AND operation='mate_review_recovery' AND cursor IS ?2)",
        (job, cursor), |row| row.get(0),
    )?;
    ensure!(active, "Mate review recovery checkpoint changed");
    Ok(())
}

pub(crate) fn advance_mate_recovery(tx: &Transaction<'_>, job: i64, cursor: &str, restored: usize) -> Result<()> {
    tx.execute("UPDATE jobs SET found=found+?2 WHERE id=?1", (job, restored))?;
    yield_turn(tx, job, Some(cursor), 0)
}

#[derive(Serialize)]
pub(crate) struct TacticScanProgress {
    pub recovery: Option<String>,
    pub scan: &'static str,
}

pub(crate) fn tactic_scan_progress(db: &Connection) -> Result<TacticScanProgress> {
    let recovery = db.query_row(
        "SELECT coalesce(
             (SELECT status FROM jobs WHERE operation='mate_review_recovery'),
             (SELECT 'queued' FROM mate_review_recovery_pending WHERE singleton=1)
         )",
        [], |row| row.get(0),
    )?;
    let latest: Option<(i64, String, Option<String>)> = db.query_row(
        "SELECT id,status,archive_scan_plan FROM jobs
         WHERE provider='archive' AND operation='scan' AND parent_id IS NULL
         ORDER BY id DESC LIMIT 1",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?;
    let Some((job, parent, saved)) = latest else {
        return Ok(TacticScanProgress { recovery, scan: "missing" });
    };
    let current = [Detector::Mate, Detector::Simple].map(|detector|
        (scan_operation(detector, true), detector.current_version()));
    let scan = if let Some(saved) = saved {
        let lanes: Vec<(String, i64)> = serde_json::from_str(&saved)?;
        if !current.iter().all(|(operation, revision)|
            lanes.iter().any(|lane| lane.0 == *operation && lane.1 == *revision)) {
            "previous"
        } else if parent == "failed" {
            "failed"
        } else {
            "scanning"
        }
    } else {
        let mut states = Vec::with_capacity(current.len());
        for (operation, revision) in current {
            let status: Option<String> = db.query_row(
                "SELECT status FROM jobs
                 WHERE parent_id=?1 AND operation=?2 AND detector_version=?3 AND archive_scan_child=1",
                (job, operation, revision), |row| row.get(0),
            ).optional()?;
            states.push(status);
        }
        match states.as_slice() {
            [Some(mate), Some(material)] if mate == "failed" || material == "failed" => "failed",
            [Some(mate), Some(material)] if mate == "done" && material == "done" => "scanned",
            [Some(_), Some(_)] => "scanning",
            _ => "previous",
        }
    };
    Ok(TacticScanProgress { recovery, scan })
}
