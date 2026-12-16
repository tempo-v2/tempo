//! Disposable Stockfish scores. Only the cache subprocess opens the cache files.
use crate::tactic_worker_protocol::{self as wire, Request};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tempo_activity_wire::StockfishCache;
use tokio::{net::UnixListener, time::timeout_at};
#[cfg(not(test))]
use tokio::{sync::watch, task::JoinHandle};

const MIB: u64 = 1 << 20;
const MIN_FREE: u64 = 8 << 30;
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
    mut stop: watch::Receiver<bool>,
) -> JoinHandle<Result<()>> {
    tokio::spawn(async move {
        let executable = std::env::current_exe()?;
        let directory = wire::stockfish_cache_path(&database);
        let directory = directory
            .parent()
            .context("Missing cache socket directory")?;
        loop {
            let mut child = tokio::process::Command::new(&executable)
                .arg("serve-stockfish-cache")
                .arg(directory)
                .arg(owner.to_string())
                .arg(std::process::id().to_string())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn()?;
            let result = tokio::select! {
                biased;
                _ = stop.wait_for(|stopped| *stopped) => None,
                result = child.wait() => Some(result),
            };
            let Some(result) = result else {
                child.start_kill().ok();
                tokio::time::timeout(Duration::from_secs(1), child.wait()).await??;
                return Ok(());
            };
            eprintln!("Stockfish cache process exited: {}", result?);
            tokio::select! {
                _ = stop.wait_for(|stopped| *stopped) => return Ok(()),
                () = tokio::time::sleep(Duration::from_secs(30)) => {}
            }
        }
    })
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

    let mut cache = None;
    let mut parent_check = tokio::time::interval(Duration::from_secs(1));
    loop {
        let (mut stream, _) = tokio::select! {
            biased;
            _ = parent_check.tick() => {
                if current_parent() != parent {
                    return Ok(());
                }
                continue;
            }
            result = listener.accept() => result?,
        };
        let deadline = Instant::now() + DELIVERY;
        if stream.peer_cred().map(|peer| peer.uid()).ok() != Some(owner) {
            continue;
        }
        let Ok(Ok(request)) = timeout_at(deadline.into(), wire::read(&mut stream)).await else {
            continue;
        };
        let directory = directory.clone();
        let mut work = tokio::task::spawn_blocking(move || {
            let result = (|| {
                if cache.is_none() {
                    cache = Some(Cache::open(&directory, MAIN_PAGES, MIN_FREE)?);
                }
                let cache = cache.as_mut().context("Stockfish cache unavailable")?;
                let response = cache.dispatch(request, deadline);
                cache.report();
                response
            })();
            (cache, result)
        });
        match timeout_at(deadline.into(), &mut work).await {
            Ok(done) => {
                let (returned, response) = done?;
                cache = returned;
                if let Ok(response) = response {
                    let _ = timeout_at(deadline.into(), wire::send(&mut stream, &response)).await;
                }
            }
            Err(_) => {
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

struct Partition {
    db: Connection,
    page_limit: u64,
}

impl Partition {
    fn open(path: &Path, page_limit: u64) -> Result<Self> {
        let db = Connection::open_with_flags(
            path,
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
            db.pragma_update_and_check(None, "max_page_count", page_limit, |row| row.get(0))?;
        ensure!(
            cap == page_limit,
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
        Ok(Self { db, page_limit })
    }

    fn get(&self, key: &[u8; 32]) -> Result<Option<Value>> {
        let row = self
            .db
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
        Ok(self.db.pragma_query_value(None, pragma, |row| row.get(0))?)
    }

    fn put(
        &mut self,
        key: &[u8; 32],
        frame: &str,
        stored_at: Option<i64>,
        deadline: Instant,
    ) -> Result<u64> {
        let spare = self
            .page_limit
            .saturating_sub(self.page_count("page_count")?)
            + self.page_count("freelist_count")?;
        let tx = self.db.transaction()?;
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
    status: StockfishCache,
    sampled: Option<Instant>,
}

impl Cache {
    fn open(directory: &Path, capacity: [u64; 2], min_free: u64) -> Result<Self> {
        let directory = directory.canonicalize()?;
        Ok(Self {
            directory: directory.clone(),
            partitions: [
                Partition::open(&directory.join("stockfish-compact.sqlite3"), capacity[0])?,
                Partition::open(&directory.join("stockfish-multiline.sqlite3"), capacity[1])?,
            ],
            min_free,
            status: StockfishCache {
                bytes: 0,
                evictions: 0,
                writes_paused: false,
            },
            sampled: None,
        })
    }

    fn report(&mut self) {
        if self
            .sampled
            .is_none_or(|sampled| sampled.elapsed() >= Duration::from_secs(1))
        {
            self.sampled = Some(Instant::now());
            if let Ok(bytes) = self.partitions.iter().try_fold(0u64, |total, partition| {
                partition
                    .page_count("page_count")
                    .map(|pages| total + pages * PAGE_BYTES)
            }) {
                self.status.bytes = bytes;
            }
            if let Ok(available) = fs2::available_space(&self.directory) {
                self.status.writes_paused = available < self.min_free;
            }
        }
        tempo_activity_wire::publish_stockfish_cache(self.status);
    }

    fn dispatch(&mut self, request: Request, deadline: Instant) -> Result<Value> {
        ensure!(Instant::now() < deadline, "Stockfish cache deadline passed");
        match request {
            Request::CacheGet { key } => {
                let key = digest(&key)?;
                for partition in &self.partitions {
                    if let Some(value) = partition.get(&key)? {
                        return Ok(value);
                    }
                }
                Ok(Value::Null)
            }
            Request::CachePut { key, frame } => {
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
        let lines = frame["lines"]
            .as_array()
            .context("Missing Stockfish lines")?;
        ensure!(
            frame["status"] == "evaluated" && !lines.is_empty(),
            "Invalid Stockfish frame"
        );
        self.status.writes_paused = fs2::available_space(&self.directory)? < self.min_free;
        if self.status.writes_paused {
            return Ok(false);
        }
        let compact = lines.len() == 1 && encoded.len() <= 1024;
        let evicted =
            self.partitions[usize::from(!compact)].put(key, &encoded, stored_at, deadline)?;
        self.status.evictions = self.status.evictions.saturating_add(evicted);
        Ok(true)
    }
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
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut statement = backup
        .prepare("SELECT digest,frame FROM stockfish_cache ORDER BY sequence DESC LIMIT 4096")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        ensure!(Instant::now() < deadline, "Stockfish cache seed timed out");
        let key: String = row.get(0)?;
        let frame: String = row.get(1)?;
        if frame.len() <= MAX_FRAME
            && let (Ok(key), Ok(frame)) = (digest(&key), serde_json::from_str::<Value>(&frame))
        {
            ensure!(
                cache.put(&key, &frame, None, deadline)?,
                "Stockfish cache seed paused for disk space"
            );
        }
    }
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(seed_marker)?;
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
        assert!(cache.status.writes_paused);
        assert!(cache.partitions[0].get(&key(4200))?.is_none());
        cache.min_free = 0;
        assert!(cache.put(&key(4200), &result, Some(17), deadline)?);
        assert!(!cache.status.writes_paused);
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
        assert!(cache.status.evictions > 0);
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
