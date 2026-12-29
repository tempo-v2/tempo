use crate::{chess, games};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Datelike};
use reqwest::{Client, RequestBuilder};
use serde::Deserialize;
use std::time::{Duration, Instant};
use tokio::sync::watch;
pub const MAX_WINDOWS: usize = 1024;
const MAX_METADATA: usize = 256 * 1024;
const MAX_DOWNLOAD: usize = 32 * 1024 * 1024;
#[derive(Debug)]
pub struct Stopping;

impl std::fmt::Display for Stopping {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Games provider request cancelled for shutdown")
    }
}
impl std::error::Error for Stopping {}

#[cfg(test)]
thread_local! {
    // Isolate a failed client constructor to the calling worker thread.
    pub(crate) static CLIENT_FAILURES: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

pub struct Feed {
    client: tokio::sync::OnceCell<Client>,
    stop: watch::Receiver<bool>,
}

impl Feed {
    pub fn new(stop: watch::Receiver<bool>) -> Self {
        Self { client: tokio::sync::OnceCell::new(), stop }
    }

    async fn build_client() -> Result<Client> {
        #[cfg(test)]
        if let Some(count) = CLIENT_FAILURES.get() {
            CLIENT_FAILURES.set(Some(count + 1));
            anyhow::bail!("injected provider client failure");
        }
        let client = Client::builder()
            // Keep DNS on the Games runtime too. Blocking system DNS could
            // outlive a cancelled request and hold that runtime open.
            .hickory_dns(true)
            .user_agent("Tempo/0.2 chess game archive importer")
            .connect_timeout(Duration::from_secs(12))
            .build()?;
        Ok(client)
    }

    fn text(&self, request: impl FnOnce(&Client) -> RequestBuilder, deadline: Instant, limit: usize) -> Result<String> {
        ensure!(Instant::now() < deadline, "Provider turn timed out.");
        let mut stop = self.stop.clone();
        // Both headers and the complete body are disposable until Games stages
        // a window. Drop the request on shutdown and leave its cursor unchanged.
        tokio::runtime::Handle::current().block_on(async {
            tokio::select! {
                biased;
                _ = stop.wait_for(|stopping| *stopping) => Err(Stopping.into()),
                result = async {
                    // A failed build belongs to this remote turn. Cache only a usable client.
                    let client = self.client.get_or_try_init(Self::build_client).await?;
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    ensure!(!remaining.is_zero(), "Provider turn timed out.");
                    let mut response = request(client).timeout(remaining).send().await?.error_for_status()?;
                    let mut body = Vec::new();
                    while let Some(chunk) = response.chunk().await? {
                        ensure!(chunk.len() <= limit - body.len(),
                            "the provider response exceeded {limit} bytes");
                        body.extend_from_slice(&chunk);
                    }
                    Ok(String::from_utf8(body)?)
                } => result,
            }
        })
    }
}

/// The runner persists the original string representation without interpreting it.
#[derive(serde::Serialize, Deserialize)]
#[serde(transparent)]
pub struct Window(String);

impl Window {
    pub fn basis(&self) -> String {
        blake3::hash(self.0.as_bytes()).to_hex().to_string()
    }

    pub fn retrieve(&self, feed: &Feed, deadline: Instant) -> Result<Vec<u8>> {
        let pgn = feed.text(
            |client| client
                .get(self.0.as_str())
                .header("Accept", "application/x-chess-pgn"),
            deadline, MAX_DOWNLOAD,
        )?;
        // Retain original bytes for checkpointed record offsets.
        Ok(if pgn.trim().is_empty() { Vec::new() } else { pgn.into_bytes() })
    }
}

#[derive(Deserialize)]
struct ChessComArchives {
    archives: Vec<String>,
}

#[derive(Deserialize)]
struct LichessProfile {
    #[serde(rename = "createdAt")]
    created_at: i64,
}

fn month_start(t: i64) -> Result<chrono::NaiveDate> {
    let date = DateTime::from_timestamp_millis(t)
        .context("invalid provider date")?
        .date_naive();
    date.with_day(1).context("invalid calendar month")
}

fn epoch(date: chrono::NaiveDate) -> i64 {
    date.and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp_millis()
}

#[derive(Clone, Copy)]
enum Backend {
    ChessCom,
    Lichess,
}

#[derive(Clone, Copy)]
pub struct Provider(Backend);

/// Whether an ordinal from before inventory persistence still names the same
/// window when the adapter discovers the inventory again.
pub enum InventoryOrder {
    Stable,
    Mutable,
}

impl Provider {
    const SUPPORTED: [(&'static str, Backend); 2] = [
        ("chesscom", Backend::ChessCom),
        ("lichess", Backend::Lichess),
    ];

    pub fn names() -> impl Iterator<Item = &'static str> {
        let mut names = Self::SUPPORTED.map(|(name, _)| name);
        names.sort_unstable();
        names.into_iter()
    }

    pub fn named(name: &str) -> Option<Self> {
        Self::SUPPORTED.into_iter().find_map(|(key, backend)| (key == name).then_some(Self(backend)))
    }

    pub fn source(self) -> games::ImportSource {
        match self.0 {
            Backend::ChessCom => games::ImportSource::ChessCom,
            Backend::Lichess => games::ImportSource::Lichess,
        }
    }

    pub fn inventory_order(self) -> InventoryOrder {
        match self.0 {
            // The account archive can acquire an earlier month. Lichess
            // windows are calendar intervals over the saved time bounds.
            Backend::ChessCom => InventoryOrder::Mutable,
            Backend::Lichess => InventoryOrder::Stable,
        }
    }

    pub fn first_date(self, feed: &Feed, user: &str, deadline: Instant) -> Result<i64> {
        match self.0 {
            Backend::ChessCom => Ok(0),
            Backend::Lichess => {
                let text = feed.text(
                    |client| client
                        .get(format!("https://lichess.org/api/user/{user}")),
                    deadline, MAX_METADATA,
                )?;
                Ok(serde_json::from_str::<LichessProfile>(&text)?.created_at)
            }
        }
    }

    pub fn windows(
        self,
        feed: &Feed,
        user: &str,
        from: i64,
        through: i64,
        deadline: Instant,
    ) -> Result<Vec<Window>> {
        let urls = if matches!(self.0, Backend::ChessCom) {
            let root = format!("https://api.chess.com/pub/player/{user}/games/");
            let list = feed.text(|client| client.get(format!("{root}archives")), deadline, MAX_METADATA)?;
            archive_windows(&root, &list, from, through, deadline)?
        } else {
            let mut month = month_start(from)?;
            let mut urls = vec![];
            while epoch(month) <= through {
                ensure!(Instant::now() < deadline, "Provider turn timed out.");
                let next = month
                    .checked_add_months(chrono::Months::new(1))
                    .context("invalid next month")?;
                let from = epoch(month).max(from);
                let window_end = (epoch(next) - 1).min(through);
                ensure!(urls.len() < MAX_WINDOWS, "Provider inventory exceeds {MAX_WINDOWS} windows");
                urls.push(Window(format!("https://lichess.org/api/games/user/{user}?since={from}&until={window_end}&variant=standard&clocks=false&evals=false&opening=false")));
                month = next;
            }
            urls
        };
        ensure!(Instant::now() < deadline, "Provider turn timed out.");
        Ok(urls)
    }
}

fn archive_windows(root: &str, list: &str, from: i64, through: i64, deadline: Instant) -> Result<Vec<Window>> {
    ensure!(Instant::now() < deadline, "Provider turn timed out.");
    let mut months = serde_json::from_str::<ChessComArchives>(list)?.archives;
    ensure!(months.len() <= MAX_WINDOWS, "Provider inventory exceeds {MAX_WINDOWS} windows");
    months.sort();
    let mut windows = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for url in months {
        ensure!(Instant::now() < deadline, "Provider turn timed out.");
        let mut suffix = url.rsplit('/');
        let (Some(month), Some(year)) = (suffix.next(), suffix.next()) else { continue };
        let (Ok(y), Ok(m)) = (year.parse(), month.parse()) else { continue };
        let Some(date) = chrono::NaiveDate::from_ymd_opt(y, m, 1) else { continue };
        let Some(next) = date.checked_add_months(chrono::Months::new(1)) else { continue };
        if epoch(next) > from && epoch(date) <= through && seen.insert(date) {
            windows.push(Window(format!("{root}{year}/{month}/pgn")));
        }
    }
    Ok(windows)
}

pub fn upload_record<R: std::io::Read + std::io::Seek>(
    input: R,
    offset: u64,
    user: &str,
) -> Result<Option<(Option<games::Candidate>, u64)>> {
    Ok(chess::pgn_record(input, offset)?.map(|(parsed, next)| {
        (
            parsed.and_then(|game| games::archive_game(game, user)).ok(),
            next,
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_inventory_limits_archive_expansion() -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let list = |n| serde_json::json!({"archives": vec!["2026/01"; n]}).to_string();
        assert_eq!(archive_windows("root/", &list(1024), 0, i64::MAX, deadline)?.len(), 1);
        assert!(archive_windows("root/", &list(1025), 0, i64::MAX, deadline).is_err());
        assert!(archive_windows("root/", &list(1), 0, i64::MAX, Instant::now()).is_err());
        Ok(())
    }

    #[test]
    fn provider_body_reads_share_the_turn_deadline() -> Result<()> {
        use std::{
            io::{Read, Write},
            net::TcpListener,
        };
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let endpoint = format!("http://{}/games.pgn", listener.local_addr()?);
        let server = std::thread::spawn(move || -> Result<()> {
            let (mut stream, _) = listener.accept()?;
            let mut request = [0; 4096];
            ensure!(stream.read(&mut request)? > 0, "provider request was empty");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\na")?;
            // The request has begun but its body outlives the turn.
            std::thread::sleep(Duration::from_millis(350));
            let _ = stream.write_all(b"bc");
            Ok(())
        });
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let (_shutdown, stop) = watch::channel(false);
        let feed = Feed::new(stop);
        let result = Window(endpoint).retrieve(&feed, Instant::now() + Duration::from_millis(100));
        server.join().expect("fixture server panicked")?;
        assert!(result.is_err());
        Ok(())
    }

    #[test]
    fn a_rejected_variant_skips_the_whole_physical_game() -> Result<()> {
        let pgn = concat!(
            "[Variant \"Atomic\"]\n[White \"Learner\"]\n[Black \"Other\"]\n[Result \"1-0\"]\n\n1. e4 e5 1-0\n\n",
            "[White \"Learner\"]\n[Black \"Other\"]\n[Result \"1-0\"]\n\n1. d4 d5 1-0\n",
        );
        let (rejected, next) = upload_record(std::io::Cursor::new(pgn), 0, "Learner")?
            .context("unsupported variant")?;
        assert!(rejected.is_none());
        let (accepted, end) = upload_record(std::io::Cursor::new(pgn), next, "Learner")?
            .context("next physical game")?;
        assert!(accepted.is_some());
        assert!(upload_record(std::io::Cursor::new(pgn), end, "Learner")?.is_none());
        Ok(())
    }

    #[test]
    fn upload_checkpoint_restarts_after_the_committed_game() -> Result<()> {
        let pgn = concat!(
            "[White \"Learner\"]\n[Black \"Other\"]\n[Result \"1-0\"]\n\n1. e4 e5 1-0\n\n",
            "[White \"Learner\"]\n[Black \"Other\"]\n[Result \"1-0\"]\n\n1. d4 d5 1-0\n",
        );
        let (first, cursor) =
            upload_record(std::io::Cursor::new(pgn), 0, "Learner")?.context("first record")?;
        let (second, end) = upload_record(std::io::Cursor::new(pgn), cursor, "Learner")?
            .context("second record")?;
        assert_ne!(first.unwrap().game.mainline, second.unwrap().game.mainline);
        assert!(upload_record(std::io::Cursor::new(pgn), end, "Learner")?.is_none());
        Ok(())
    }
}
