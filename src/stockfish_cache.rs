//! Disposable Stockfish scores. Only the cache subprocess opens the cache files.
use crate::tactic_worker_protocol::{self as wire, Request};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::{ErrorKind, Write},
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tempo_activity_wire::{Operation, Outcome, StockfishCache, timing};
use tokio::sync::watch;
#[cfg(not(test))]
use tokio::task::JoinHandle;
use tokio::{
    io::AsyncReadExt,
    net::{UnixListener, UnixStream},
    process::{Child, Command},
    time::timeout_at,
};

const MIB: u64 = 1 << 20;
const MIN_FREE: u64 = 8 << 30;
const PARTITIONS: [&str; 2] = ["stockfish-compact.sqlite3", "stockfish-multiline.sqlite3"];
const PAGE_BYTES: u64 = 4096;
const MAIN_PAGES: [u64; 2] = [(3072 - 4) * MIB / PAGE_BYTES, (1024 - 4) * MIB / PAGE_BYTES];
const MAX_FRAME: usize = 32 * 1024;
const RECLAIM_PAGES: u64 = 48;
const RECLAIM_ROWS: u64 = 32;
const DELIVERY: Duration = Duration::from_millis(50);
const STORAGE_GRACE: Duration = Duration::from_millis(250);

#[cfg(not(test))]
pub(crate) fn supervise(
    database: PathBuf,
    owner: u32,
    stop: watch::Receiver<bool>,
) -> JoinHandle<Result<()>> {
    tokio::spawn(async move {
        let executable = std::env::current_exe()?;
        let socket = wire::stockfish_cache_path(&database);
        let directory = socket.parent().context("Missing cache socket directory")?;
        run_supervisor(&executable, directory, owner, stop).await
    })
}

async fn run_supervisor(
    executable: &Path,
    directory: &Path,
    owner: u32,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    loop {
        let mut child = tokio::process::Command::new(&executable)
            .arg("serve-stockfish-cache")
            .arg(directory)
            .arg(owner.to_string())
            .arg(std::process::id().to_string())
            .process_group(0)
            .env("TOKIO_WORKER_THREADS", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let group = child
            .id()
            .context("Missing Stockfish cache process group")?;
        let result = tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => None,
            result = wait_without_reaping(group) => Some(result),
        };
        let status = stop_cache_group(&mut child, group).await?;
        let Some(result) = result else {
            return Ok(());
        };
        result?;
        eprintln!("Stockfish cache process exited: {status}");
        let exited_at = Instant::now();
        tokio::select! {
            _ = stop.wait_for(|stopped| *stopped) => return Ok(()),
            () = tokio::time::sleep(Duration::from_secs(30)) => {}
        }
        let outcome = if status.code() == Some(75) { Outcome::Timeout } else { Outcome::Failed };
        timing(Operation::StockfishCacheRestart, outcome, exited_at.elapsed());
    }
}

async fn wait_without_reaping(pid: u32) -> Result<()> {
    loop {
        {
            // WNOWAIT holds the exited leader's PID until group termination, so
            // the supervisor never signals a recycled process group.
            let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if result != 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() != ErrorKind::Interrupted {
                    return Err(error.into());
                }
            } else if unsafe { info.si_pid() } != 0 {
                return Ok(());
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn stop_cache_group(child: &mut Child, group: u32) -> Result<std::process::ExitStatus> {
    // The supervisor created this group for the cache daemon and its probes.
    unsafe {
        libc::killpg(group as i32, libc::SIGKILL);
    }
    let status = tokio::time::timeout(Duration::from_secs(1), child.wait()).await??;
    let deadline = Instant::now() + Duration::from_secs(1);
    while unsafe { libc::killpg(group as i32, 0) } == 0 {
        ensure!(
            Instant::now() < deadline,
            "Stockfish cache process group did not stop"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(status)
}

fn checked_directory(path: &Path, owner: u32) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir() && meta.uid() == owner && meta.mode() & 0o777 == 0o700,
        "Unsafe Stockfish cache directory"
    );
    Ok(())
}

fn current_parent() -> u32 {
    // POSIX getppid has no memory or pointer inputs.
    unsafe { libc::getppid() as u32 }
}

async fn receive(stream: &mut UnixStream, owner: u32) -> Result<Option<(Request, Instant)>> {
    let server_deadline = Instant::now() + DELIVERY;
    if stream.peer_cred()?.uid() != owner {
        return Ok(None);
    }
    let request = timeout_at(server_deadline.into(), wire::read(stream)).await??;
    let expires = match &request {
        Request::CacheGet { expires, .. } | Request::CachePut { expires, .. } => *expires,
        _ => return Ok(None),
    };
    let now = Instant::now();
    let remaining = Duration::from_nanos(expires.saturating_sub(wire::cache_clock()?));
    if remaining.is_zero() || remaining > wire::CACHE_CLIENT_TIMEOUT {
        return Ok(None);
    }
    Ok(Some((request, server_deadline.min(now + remaining))))
}

fn disk_usage(directory: &Path) -> Result<u64> {
    let mut bytes = 0;
    for file in PARTITIONS {
        for name in [file.to_owned(), format!("{file}-journal")] {
            let path = directory.join(name);
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_file() => bytes += metadata.len(),
                Ok(_) => anyhow::bail!("Unexpected Stockfish cache storage path"),
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(bytes)
}

pub(crate) fn describe_usage(directory: &Path) -> Result<()> {
    std::io::stdout().write_all(&disk_usage(directory)?.to_be_bytes())?;
    Ok(())
}

async fn sample_child(mut child: Child, budget: Duration) -> Result<u64> {
    let mut output = child
        .stdout
        .take()
        .context("Missing Stockfish cache usage pipe")?;
    let mut bytes = [0; 8];
    let failure = match tokio::time::timeout(budget, async {
        output.read_exact(&mut bytes).await?;
        child.wait().await
    })
    .await
    {
        Ok(Ok(status)) if status.success() => return Ok(u64::from_be_bytes(bytes)),
        Ok(Ok(status)) => anyhow::bail!("Stockfish cache usage exited: {status}"),
        Ok(Err(error)) => anyhow::Error::from(error),
        Err(error) => anyhow::Error::from(error),
    };
    child.start_kill().ok();
    drop(output);
    // Keep the observation slot until the helper physically exits.
    child.wait().await?;
    Err(failure)
}

// The observer has one disposable process slot, no SQLite handles or role
// in cache delivery. A stalled filesystem probe is terminated in isolation.
async fn observe_usage(directory: PathBuf, report: Arc<Mutex<StockfishCache>>) {
    let Ok(executable) = std::env::current_exe() else {
        return;
    };
    loop {
        let child = Command::new(&executable)
            .arg("stockfish-cache-usage")
            .arg(&directory)
            .env("TOKIO_WORKER_THREADS", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn();
        if let Ok(child) = child
            && let Ok(bytes) = sample_child(child, Duration::from_millis(100)).await
            && let Ok(mut status) = report.try_lock()
        {
            status.bytes = bytes;
            tempo_activity_wire::publish_stockfish_cache(*status);
        }
        tokio::time::sleep(Duration::from_secs(15)).await;
    }
}

pub(crate) async fn serve(directory: PathBuf, owner: u32, parent: u32) -> Result<()> {
    ensure!(
        parent > 1 && current_parent() == parent,
        "Stockfish cache supervisor unavailable"
    );
    let socket = directory.join("sf-cache");
    checked_directory(&directory, owner)?;
    match fs::symlink_metadata(&socket) {
        Ok(meta) if meta.file_type().is_socket() && meta.uid() == owner => {
            fs::remove_file(&socket)?
        }
        Ok(_) => anyhow::bail!("Stockfish cache socket path is occupied"),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let listener = UnixListener::bind(socket)?;
    let _activity = tempo_activity_wire::forward(
        directory.join("act"),
        tempo_activity_wire::Source::StockfishCache,
    );

    let report = Arc::new(Mutex::new(StockfishCache {
        bytes: 0,
        evictions: 0,
        writes_paused: false,
    }));
    let usage = tokio::spawn(observe_usage(directory.clone(), report.clone()));

    let mut cache = None;
    let mut parent_check = tokio::time::interval(Duration::from_secs(1));
    loop {
        let (mut stream, _) = tokio::select! {
            biased;
            _ = parent_check.tick() => {
                if current_parent() != parent {
                    usage.abort();
                    return Ok(());
                }
                continue;
            }
            result = listener.accept() => result?,
        };
        let Ok(Some((request, deadline))) = receive(&mut stream, owner).await else {
            continue;
        };
        let operation = if matches!(&request, Request::CacheGet { .. }) {
            Operation::StockfishCacheLookup
        } else {
            Operation::StockfishCacheWrite
        };
        let start = Instant::now();
        let directory = directory.clone();
        let mut work = tokio::task::spawn_blocking(move || {
            let result = (|| {
                ensure!(Instant::now() < deadline, "Stockfish cache deadline passed");
                if cache.is_none() {
                    cache = Some(observe_open(|| Cache::open(&directory, MAIN_PAGES, MIN_FREE))?);
                }
                let cache = cache.as_mut().context("Stockfish cache unavailable")?;
                cache.dispatch(request, deadline)
            })();
            (cache, result)
        });
        match timeout_at(deadline.into(), &mut work).await {
            Ok(done) => {
                let (returned, response) = done?;
                cache = returned;
                let outcome = match response {
                    Ok(response) => match timeout_at(deadline.into(), wire::send(&mut stream, &response)).await {
                        Ok(Ok(())) => Outcome::Ok,
                        Ok(Err(_)) => Outcome::Failed,
                        Err(_) => Outcome::Timeout,
                    },
                    Err(_) => Outcome::Failed,
                };
                timing(operation, outcome, start.elapsed());
                if let (Some(cache), Ok(mut status)) = (&cache, report.try_lock()) {
                    status.evictions = cache.evictions;
                    status.writes_paused = cache.writes_paused;
                    tempo_activity_wire::publish_stockfish_cache(*status);
                }
            }
            Err(_) => {
                timing(operation, Outcome::Timeout, start.elapsed());
                drop(stream);
                work.abort();
                // No new request is admitted until physical I/O has stopped. If
                // the filesystem stalls, the supervisor can reap this process.
                cache = match tokio::time::timeout(STORAGE_GRACE, work).await {
                    Ok(Ok((returned, _))) => returned,
                    Ok(Err(error)) if error.is_cancelled() => None,
                    Ok(Err(error)) => return Err(error.into()),
                    Err(_) => std::process::exit(75),
                };
            }
        }
    }
}

fn observe_open<T>(open: impl FnOnce() -> Result<T>) -> Result<T> {
    let start = Instant::now();
    let result = open();
    let outcome = if result.is_ok() { Outcome::Ok } else { Outcome::Failed };
    timing(Operation::StockfishCacheOpen, outcome, start.elapsed());
    result
}

struct Partition {
    path: PathBuf,
    db: Option<Connection>,
    writable: bool,
    page_limit: u64,
}

impl Partition {
    fn new(path: PathBuf, page_limit: u64) -> Self {
        Self {
            path,
            db: None,
            writable: false,
            page_limit,
        }
    }

    fn open_writer(&mut self) -> Result<()> {
        if self.writable {
            return Ok(());
        }
        self.db = None;
        let db = Connection::open_with_flags(
            &self.path,
            OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::ZERO)?;
        db.execute_batch("PRAGMA page_size=4096; PRAGMA journal_mode=DELETE; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-2048;")?;
        let page_size: u64 = db.pragma_query_value(None, "page_size", |row| row.get(0))?;
        ensure!(
            page_size == PAGE_BYTES,
            "Unexpected Stockfish cache page size"
        );
        let cap: u64 =
            db.pragma_update_and_check(None, "max_page_count", self.page_limit, |row| row.get(0))?;
        ensure!(
            cap == self.page_limit,
            "Stockfish cache exceeds its partition budget"
        );
        db.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS frames (
                sequence INTEGER PRIMARY KEY,
                digest BLOB NOT NULL UNIQUE CHECK(length(digest)=32),
                frame TEXT NOT NULL CHECK(octet_length(frame)<=32768 AND json_valid(frame)),
                stored_at INTEGER
            ) STRICT;
        ",
        )?;
        self.db = Some(db);
        self.writable = true;
        Ok(())
    }

    fn get(&mut self, key: &[u8; 32]) -> Result<Option<Value>> {
        if self.db.is_none() {
            let metadata = match fs::symlink_metadata(&self.path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            ensure!(metadata.is_file(), "Unsafe Stockfish cache partition");
            self.db = Some(observe_open(|| {
                let db = Connection::open_with_flags(
                    &self.path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
                )?;
                db.busy_timeout(Duration::ZERO)?;
                Ok(db)
            })?);
        }
        let row = self
            .db
            .as_ref()
            .context("Stockfish cache partition unavailable")?
            .query_row(
                "SELECT frame,stored_at FROM frames WHERE digest=?1",
                [key.as_slice()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?)),
            )
            .optional()?;
        row.map(|(frame, stored_at)| {
            Ok(json!({
                "frame": serde_json::from_str::<Value>(&frame)?,
                "stored_at": stored_at,
            }))
        })
        .transpose()
    }

    fn page_count(&self, pragma: &str) -> Result<u64> {
        Ok(self
            .db
            .as_ref()
            .context("Stockfish cache partition unavailable")?
            .pragma_query_value(None, pragma, |row| row.get(0))?)
    }

    fn put(
        &mut self,
        key: &[u8; 32],
        frame: &str,
        stored_at: Option<i64>,
        deadline: Instant,
    ) -> Result<u64> {
        ensure!(Instant::now() < deadline, "Stockfish cache deadline passed");
        if !self.writable {
            observe_open(|| self.open_writer())?;
        }
        let spare = self
            .page_limit
            .saturating_sub(self.page_count("page_count")?)
            + self.page_count("freelist_count")?;
        let tx = self
            .db
            .as_mut()
            .context("Stockfish cache partition unavailable")?
            .transaction()?;
        let evicted = if spare < RECLAIM_PAGES {
            tx.execute("DELETE FROM frames WHERE sequence IN (SELECT sequence FROM frames ORDER BY sequence LIMIT ?1)", [RECLAIM_ROWS])? as u64
        } else {
            0
        };
        tx.execute(
            "INSERT INTO frames(digest,frame,stored_at) VALUES(?1,?2,?3)
             ON CONFLICT(digest) DO UPDATE SET frame=excluded.frame,stored_at=excluded.stored_at",
            params![key.as_slice(), frame, stored_at],
        )?;
        ensure!(Instant::now() < deadline, "Stockfish cache deadline passed");
        tx.commit()?;
        Ok(evicted)
    }
}

struct Cache {
    directory: PathBuf,
    partitions: [Partition; 2],
    min_free: u64,
    evictions: u64,
    writes_paused: bool,
}

impl Cache {
    fn open(directory: &Path, capacity: [u64; 2], min_free: u64) -> Result<Self> {
        let directory = directory.canonicalize()?;
        Ok(Self {
            directory: directory.clone(),
            partitions: [
                Partition::new(directory.join(PARTITIONS[0]), capacity[0]),
                Partition::new(directory.join(PARTITIONS[1]), capacity[1]),
            ],
            min_free,
            evictions: 0,
            writes_paused: false,
        })
    }

    fn dispatch(&mut self, request: Request, deadline: Instant) -> Result<Value> {
        ensure!(Instant::now() < deadline, "Stockfish cache deadline passed");
        match request {
            Request::CacheGet { key, .. } => {
                let key = digest(&key)?;
                let mut fault = None;
                for partition in &mut self.partitions {
                    match partition.get(&key) {
                        Ok(Some(value)) => return Ok(value),
                        Ok(None) => {}
                        Err(error) => fault = Some(error),
                    }
                }
                match fault {
                    Some(error) => Err(error),
                    None => Ok(Value::Null),
                }
            }
            Request::CachePut { key, frame, .. } => {
                self.put(
                    &digest(&key)?,
                    &frame,
                    Some(chrono::Utc::now().timestamp()),
                    deadline,
                )?;
                Ok(Value::Null)
            }
            _ => anyhow::bail!("Unsupported Stockfish cache request"),
        }
    }

    fn put(
        &mut self,
        key: &[u8; 32],
        frame: &Value,
        stored_at: Option<i64>,
        deadline: Instant,
    ) -> Result<bool> {
        let encoded = serde_json::to_string(frame)?;
        ensure!(
            encoded.len() <= MAX_FRAME,
            "Stockfish frame exceeds cache budget"
        );
        let lines = evaluated_line_count(frame).context("Invalid Stockfish frame")?;
        self.writes_paused = fs2::available_space(&self.directory)? < self.min_free;
        if self.writes_paused {
            return Ok(false);
        }
        let compact = lines == 1 && encoded.len() <= 1024;
        let evicted =
            self.partitions[usize::from(!compact)].put(key, &encoded, stored_at, deadline)?;
        self.evictions = self.evictions.saturating_add(evicted);
        Ok(true)
    }
}

fn evaluated_line_count(frame: &Value) -> Option<usize> {
    let count = frame["lines"].as_array()?.len();
    (frame["status"] == "evaluated" && count > 0).then_some(count)
}

fn digest(key: &str) -> Result<[u8; 32]> {
    ensure!(
        key.len() == 64 && key.as_bytes().iter().all(u8::is_ascii_hexdigit),
        "Invalid Stockfish analysis digest"
    );
    let mut digest = [0; 32];
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&key[index * 2..index * 2 + 2], 16)?;
    }
    Ok(digest)
}

pub(crate) fn seed(database: &Path, backup: &Path) -> Result<()> {
    let path = wire::stockfish_cache_path(database);
    let directory = path.parent().context("Missing Stockfish cache directory")?;
    match DirBuilder::new().mode(0o700).create(directory) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    checked_directory(directory, fs::metadata(database)?.uid())?;
    let seed_marker = directory.join("stockfish-cache-seeded");
    if seed_marker.try_exists()? {
        return Ok(());
    }
    ensure!(
        fs::symlink_metadata(backup)?.is_file(),
        "Stockfish seed source must be a regular file"
    );
    let backup = Connection::open_with_flags(
        backup.canonicalize()?,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    backup.busy_timeout(Duration::ZERO)?;
    let version: u32 = backup.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        version == 101,
        "Stockfish seed requires a stopped schema 101 backup"
    );
    let mut cache = Cache::open(directory, MAIN_PAGES, MIN_FREE)?;
    copy_seed_frames(&backup, &mut cache, Instant::now() + Duration::from_secs(8))?;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(seed_marker)?;
    Ok(())
}

fn copy_seed_frames(backup: &Connection, cache: &mut Cache, deadline: Instant) -> Result<()> {
    let mut statement = backup
        .prepare("SELECT digest,frame FROM stockfish_cache ORDER BY sequence DESC LIMIT 4096")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        ensure!(Instant::now() < deadline, "Stockfish cache seed timed out");
        let key: String = row.get(0)?;
        let frame: String = row.get(1)?;
        if frame.len() <= MAX_FRAME
            && let (Ok(key), Ok(frame)) = (digest(&key), serde_json::from_str::<Value>(&frame))
            && evaluated_line_count(&frame).is_some()
        {
            ensure!(
                cache.put(&key, &frame, None, deadline)?,
                "Stockfish cache seed paused for disk space"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(index: u32) -> [u8; 32] {
        let mut key = [0; 32];
        key[..4].copy_from_slice(&index.to_be_bytes());
        key
    }

    fn frame(lines: usize, payload: usize) -> Value {
        json!({"status": "evaluated", "lines": vec!["x".repeat(payload); lines]})
    }

    #[tokio::test]
    async fn queued_request_keeps_its_client_deadline() -> Result<()> {
        let directory = tempfile::tempdir_in("/tmp")?;
        let address = directory.path().join("cache");
        let listener = UnixListener::bind(&address)?;
        let owner = fs::metadata(directory.path())?.uid();
        let get = |expires| Request::CacheGet {
            key: "ab".repeat(32),
            expires,
        };
        let mut client = UnixStream::connect(&address).await?;
        wire::send(
            &mut client,
            &get(wire::cache_expires(wire::CACHE_CLIENT_TIMEOUT)?),
        )
        .await?;
        tokio::time::sleep(wire::CACHE_CLIENT_TIMEOUT + Duration::from_millis(5)).await;
        let (mut first, _) = listener.accept().await?;
        assert!(receive(&mut first, owner).await?.is_none());

        let mut client = UnixStream::connect(&address).await?;
        wire::send(
            &mut client,
            &get(wire::cache_expires(wire::CACHE_CLIENT_TIMEOUT)?),
        )
        .await?;
        let (mut second, _) = listener.accept().await?;
        let Some((_, deadline)) = receive(&mut second, owner).await? else {
            anyhow::bail!("Fresh cache request was not admitted");
        };
        assert!(deadline <= Instant::now() + wire::CACHE_CLIENT_TIMEOUT);
        Ok(())
    }

    #[test]
    fn seed_ignores_malformed_predecessor_frames() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut cache = Cache::open(directory.path(), [96, 96], 0)?;
        let source = Connection::open_in_memory()?;
        source.execute_batch(include_str!("stockfish_cache.sql"))?;
        let good = "ab".repeat(32);
        let malformed = "cd".repeat(32);
        let evaluated = frame(1, 200);
        source.execute(
            "INSERT INTO stockfish_cache(digest,frame) VALUES (?1,?2),(?3,'{}')",
            params![good, serde_json::to_string(&evaluated)?, malformed],
        )?;
        let deadline = Instant::now() + Duration::from_secs(1);
        copy_seed_frames(&source, &mut cache, deadline)?;
        assert_eq!(
            cache.partitions[0].get(&digest(&good)?)?,
            Some(json!({
                "frame": evaluated, "stored_at": null,
            }))
        );
        assert!(cache.partitions[0].get(&digest(&malformed)?)?.is_none());
        assert_eq!(
            source.query_row("SELECT count(*) FROM stockfish_cache", [], |row| row
                .get::<_, u64>(0))?,
            2
        );
        Ok(())
    }

    #[test]
    fn cold_lookup_and_paused_writes_leave_absent_partition_uncreated() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let limits = [96, 96];
        let mut initial = Cache::open(directory.path(), limits, 0)?;
        let address = "ab".repeat(32);
        let frame = frame(1, 200);
        assert!(initial.put(&digest(&address)?, &frame, Some(17), deadline)?);
        drop(initial);

        let mut cache = Cache::open(directory.path(), limits, u64::MAX)?;
        let untouched = cache.partitions[1].path.clone();
        assert_eq!(
            cache.dispatch(
                Request::CacheGet {
                    key: address,
                    expires: 0
                },
                deadline
            )?,
            json!({"frame": frame, "stored_at":17})
        );
        assert_eq!(
            cache.dispatch(
                Request::CacheGet {
                    key: "ff".repeat(32),
                    expires: 0
                },
                deadline
            )?,
            Value::Null
        );
        assert!(!cache.put(&key(1), &self::frame(2, 2000), None, deadline)?);
        assert!(!untouched.exists());
        assert!(cache.writes_paused);
        Ok(())
    }

    #[tokio::test]
    async fn exited_cache_does_not_leave_its_probe_running() -> Result<()> {
        use std::{ffi::CString, io::Read, os::unix::ffi::OsStrExt};

        let directory = tempfile::tempdir()?;
        let probe = directory.path().join("probe.fifo");
        let fifo = CString::new(probe.as_os_str().as_bytes())?;
        // The fixture's inherited writer disappears when the probe exits.
        if unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut reader = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&probe)?;
        let path = directory.path().join("failing-cache");
        let mut executable = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(&path)?;
        executable.write_all(
            br#"#!/bin/sh
set -eu
exec 3> "$2/probe.fifo"
# Wait for the background probe to acknowledge startup before exiting.
started=$(
    (
        printf x >&3
        printf 'ready\n'
        exec /bin/sleep 4 3>&3 >/dev/null
    ) &
)
[ "$started" = ready ]
exit 75
"#,
        )?;
        drop(executable);
        let owner = fs::metadata(directory.path())?.uid();
        let (stop, stopping) = watch::channel(false);
        let test_directory = directory.path().to_owned();
        let supervisor =
            tokio::spawn(
                async move { run_supervisor(&path, &test_directory, owner, stopping).await },
            );
        let mut started = false;
        let observed = tokio::time::timeout(Duration::from_secs(2), async {
            let mut byte = [0];
            loop {
                match reader.read(&mut byte) {
                    Ok(0) if started => return anyhow::Ok(()),
                    Ok(0) => {}
                    Ok(_) => started = true,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                    Err(error) => return Err(error.into()),
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        stop.send(true).ok();
        let stopped = supervisor.await;
        observed.with_context(|| {
            if started {
                "The abnormal exit left its usage probe alive"
            } else {
                "The fixture's usage probe never acknowledged startup"
            }
        })??;
        stopped??;
        Ok(())
    }

    #[tokio::test]
    async fn stalled_usage_helper_is_killed_and_reaped() -> Result<()> {
        let child = Command::new("/bin/sleep")
            .arg("10")
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let pid = child.id().context("Missing usage helper PID")?;
        let started = Instant::now();
        let sample = sample_child(child, Duration::from_millis(40));
        let cache = async {
            let directory = tempfile::tempdir()?;
            let mut cache = Cache::open(directory.path(), [96, 96], 0)?;
            let frame = frame(1, 200);
            let deadline = Instant::now() + Duration::from_secs(2);
            cache.put(&key(1), &frame, None, deadline)?;
            assert!(cache.partitions[0].get(&key(1))?.is_some());
            anyhow::Ok(())
        };
        let (sample, cache) = tokio::join!(sample, cache);
        cache?;
        assert!(sample.is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
        // Signal zero checks liveness without sending a signal.
        assert_eq!(unsafe { libc::kill(pid as i32, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        Ok(())
    }

    #[test]
    fn usage_after_restart_includes_unread_partition() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let limits = [96, 96];
        let mut cache = Cache::open(directory.path(), limits, 0)?;
        cache.put(&key(1), &frame(1, 200), None, deadline)?;
        cache.put(&key(2), &frame(2, 4000), None, deadline)?;
        drop(cache);
        let mut cache = Cache::open(directory.path(), limits, 0)?;
        assert!(cache.partitions[0].get(&key(1))?.is_some());
        assert!(cache.partitions[1].db.is_none());
        let compact = fs::metadata(directory.path().join(PARTITIONS[0]))?.len();
        let multiline = fs::metadata(directory.path().join(PARTITIONS[1]))?.len();
        assert!(compact > 0 && multiline > 0);
        assert_eq!(disk_usage(directory.path())?, compact + multiline);
        Ok(())
    }

    #[test]
    fn cache_hit_requires_only_addressed_reads() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let directory = tempfile::tempdir()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut cache = Cache::open(directory.path(), [96, 96], 0)?;
        let frame = frame(2, 900);
        let key = "00".repeat(32);
        assert!(cache.put(&digest(&key)?, &frame, Some(17), deadline)?);
        assert!(cache.put(&[1; 32], &self::frame(1, 200), None, deadline)?);
        let rejected = Arc::new(AtomicUsize::new(0));
        for partition in &cache.partitions {
            let db = partition.db.as_ref().context("Test partition missing")?;
            db.flush_prepared_statement_cache();
            let rejected = rejected.clone();
            db.authorizer(Some(move |context: AuthContext<'_>| match context.action {
                AuthAction::Select
                | AuthAction::Read {
                    table_name: "frames",
                    column_name: "digest" | "frame" | "stored_at",
                } => Authorization::Allow,
                _ => {
                    rejected.fetch_add(1, Ordering::Relaxed);
                    Authorization::Deny
                }
            }));
        }

        let result = cache.dispatch(Request::CacheGet { key, expires: 0 }, deadline)?;
        assert_eq!(result, json!({"frame": frame, "stored_at": 17}));
        assert_eq!(rejected.load(Ordering::Relaxed), 0);

        // The former response path sampled page counts before returning a hit.
        assert!(cache.partitions[0].page_count("page_count").is_err());
        assert_eq!(rejected.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[test]
    fn keeps_old_exact_keys_and_resumes_after_low_space() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let deadline = Instant::now() + Duration::from_secs(25);
        let limits = [2048, 96];
        let mut cache = Cache::open(directory.path(), limits, 0)?;
        let result = frame(1, 200);
        for index in 0..4100 {
            assert!(cache.put(&key(index), &result, Some(17), deadline)?);
        }
        drop(cache);

        let mut cache = Cache::open(directory.path(), limits, u64::MAX)?;
        assert_eq!(
            cache.partitions[0].get(&key(0))?,
            Some(json!({"frame": result, "stored_at":17}))
        );
        assert!(!cache.put(&key(4200), &result, Some(17), deadline)?);
        assert!(cache.writes_paused);
        assert!(cache.partitions[0].get(&key(4200))?.is_none());
        cache.min_free = 0;
        assert!(cache.put(&key(4200), &result, Some(17), deadline)?);
        assert!(!cache.writes_paused);
        assert!(cache.partitions[0].get(&key(4200))?.is_some());
        Ok(())
    }

    #[test]
    fn partition_eviction_and_disk_caps_are_independent() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let limits = [96, 96];
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut cache = Cache::open(directory.path(), limits, 0)?;
        let compact = frame(1, 900);
        let multi = frame(4, 1200);
        cache.put(&key(1000), &compact, None, deadline)?;
        for index in 0..350 {
            cache.put(&key(index), &multi, None, deadline)?;
        }
        assert!(cache.evictions > 0);
        assert!(cache.partitions[1].get(&key(0))?.is_none());
        assert!(cache.partitions[1].get(&key(349))?.is_some());
        assert!(cache.partitions[0].get(&key(1000))?.is_some());
        for index in 351..900 {
            cache.put(&key(index), &compact, None, deadline)?;
        }
        assert!(cache.partitions[0].get(&key(1000))?.is_none());
        assert!(cache.partitions[0].get(&key(899))?.is_some());
        assert!(cache.partitions[1].get(&key(349))?.is_some());
        for (partition, max) in cache.partitions.iter().zip(limits) {
            assert!(partition.page_count("page_count")? <= max);
        }
        Ok(())
    }
}
