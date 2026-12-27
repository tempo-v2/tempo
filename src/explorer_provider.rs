//! Lichess Explorer owns its credential, admission and response validation.
use anyhow::{Context, Result, ensure};
use reqwest::{Client, StatusCode, header};
use rustix::{
    fs::{self as at, AtFlags, Mode, OFlags, RenameFlags},
    io::Errno,
    process::geteuid,
};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    fs::File,
    io::{Read, Write},
    os::{fd::OwnedFd, unix::fs::MetadataExt},
    path::{Component, Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

static SLOT: Semaphore = Semaphore::const_new(1);
static CREDENTIAL_SLOT: Semaphore = Semaphore::const_new(1);
static BACKOFF: Mutex<Option<Instant>> = Mutex::new(None);
pub(crate) async fn drain_credentials() {
    let _credential = CREDENTIAL_SLOT.acquire().await;
}

// These tests deliberately contend for the production process-wide credential
// permit. Give each test exclusive use of that fixture and permit.
#[cfg(test)]
pub(crate) static CREDENTIAL_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
type CredentialFixture = (PathBuf, Box<dyn FnOnce() + Send>);
#[cfg(test)]
static CREDENTIAL_FIXTURE: Mutex<Option<CredentialFixture>> = Mutex::new(None);

#[cfg(test)]
pub(crate) fn hold_credential_write(path: PathBuf, hold: impl FnOnce() + Send + 'static) {
    *CREDENTIAL_FIXTURE.lock().unwrap() = Some((path, Box::new(hold)));
}

const MAX_TOKEN: usize = 256;
const MAX_REPLY: usize = 64 * 1024;
const CREDENTIAL_DIRECTORY: &str = ".tempo-lichess-explorer";
const CREDENTIAL_HEADER: &str = "tempo-lichess-explorer-v1\n";
const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

struct Credential<'a> {
    directory: File,
    name: &'a str,
}

struct DatabaseAddress {
    parent: OwnedFd,
    metadata: at::Stat,
}

#[cfg(test)]
thread_local! {
    static ADDRESS_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl DatabaseAddress {
    fn open(database: &Path) -> Result<Self> {
        #[cfg(test)]
        ADDRESS_OPENS.set(ADDRESS_OPENS.get() + 1);
        let name = database.file_name().context("Missing database filename")?;
        let parent_path = database.parent().context("Missing database directory")?;
        ensure!(parent_path.is_absolute(), crate::optional_read::Unavailable);
        // Startup already canonicalized the database address. Reject any
        // redirection introduced after it chose that address.
        let mut parent = at::open("/", DIRECTORY_FLAGS, Mode::empty())?;
        for component in parent_path.components().skip(1) {
            let Component::Normal(name) = component else {
                return Err(crate::optional_read::Unavailable.into());
            };
            ensure!(
                !name.eq_ignore_ascii_case(CREDENTIAL_DIRECTORY),
                crate::optional_read::Unavailable
            );
            parent = at::openat(&parent, name, DIRECTORY_FLAGS, Mode::empty())
                .context(crate::optional_read::Unavailable)?;
        }
        let metadata = at::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        ensure!(
            at::FileType::from_raw_mode(metadata.st_mode) == at::FileType::RegularFile
                && metadata.st_nlink == 1,
            crate::optional_read::Unavailable
        );
        Ok(Self { parent, metadata })
    }

    fn file_identity(&self) -> (u64, u64) {
        (self.metadata.st_dev as u64, self.metadata.st_ino as u64)
    }

    fn profile(&self, generation: u128) -> String {
        blake3::Hasher::new()
            .update(&generation.to_le_bytes())
            .update(&self.metadata.st_dev.to_le_bytes())
            .update(&self.metadata.st_ino.to_le_bytes())
            .finalize()
            .to_hex()
            .to_string()
    }

    fn credential<'a>(&self, name: &'a str, create: bool) -> Result<Option<Credential<'a>>> {
        if create {
            match at::mkdirat(&self.parent, CREDENTIAL_DIRECTORY, Mode::RWXU) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let directory = match at::openat(
            &self.parent,
            CREDENTIAL_DIRECTORY,
            DIRECTORY_FLAGS,
            Mode::empty(),
        ) {
            Ok(directory) => File::from(directory),
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP | Errno::NOTDIR) => {
                return Err(crate::optional_read::Unavailable.into());
            }
            Err(error) => return Err(error.into()),
        };
        let metadata = directory.metadata()?;
        ensure!(
            metadata.uid() == geteuid().as_raw() && metadata.mode() & 0o077 == 0,
            crate::optional_read::Unavailable
        );
        Ok(Some(Credential { directory, name }))
    }

    fn token(&self, name: &str) -> Result<Option<String>> {
        match self.credential(name, false)? {
            Some(credential) => credential.token(),
            None => Ok(None),
        }
    }
}

impl Credential<'_> {
    fn token(&self) -> Result<Option<String>> {
        let file = match at::openat(
            &self.directory,
            self.name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(file) => File::from(file),
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => return Err(crate::optional_read::Unavailable.into()),
            Err(error) => return Err(error.into()),
        };
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.nlink() == 1
                && metadata.uid() == geteuid().as_raw()
                && metadata.mode() & 0o777 == 0o600
                && metadata.len() <= (CREDENTIAL_HEADER.len() + MAX_TOKEN) as u64,
            crate::optional_read::Unavailable
        );
        let mut bytes = String::new();
        file.take((CREDENTIAL_HEADER.len() + MAX_TOKEN + 1) as u64)
            .read_to_string(&mut bytes)?;
        let token = bytes
            .strip_prefix(CREDENTIAL_HEADER)
            .filter(|token| valid(token))
            .context(crate::optional_read::Unavailable)?;
        Ok(Some(token.to_owned()))
    }

    fn save(&self, token: &str, configured: bool) -> Result<()> {
        let directory = &self.directory;
        let pending = format!(".pending-{:032x}", rand::random::<u128>());
        let mut file = File::from(at::openat(
            directory,
            pending.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        let saved = (|| -> Result<()> {
            at::fchmod(&file, Mode::RUSR | Mode::WUSR)?;
            file.write_all(CREDENTIAL_HEADER.as_bytes())?;
            file.write_all(token.as_bytes())?;
            file.sync_all()?;
            if configured {
                at::renameat(directory, pending.as_str(), directory, self.name)?;
            } else {
                // A first save must never replace a concurrently created file.
                at::renameat_with(
                    directory,
                    pending.as_str(),
                    directory,
                    self.name,
                    RenameFlags::NOREPLACE,
                )?;
            }
            Ok(())
        })();
        let _ = at::unlinkat(directory, pending.as_str(), AtFlags::empty());
        saved
    }
}

fn valid(token: &str) -> bool {
    (1..=MAX_TOKEN).contains(&token.len())
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn write_token(database: &DatabaseAddress, name: &str, change: Change) -> Result<bool> {
    match change {
        Change::Save { token } => {
            let token = token.trim();
            ensure!(valid(token), "Enter a valid Lichess API token");
            let credential = database
                .credential(name, true)?
                .context(crate::optional_read::Unavailable)?;
            let configured = credential.token()?.is_some();
            credential.save(token, configured)?;
            Ok(true)
        }
        Change::Remove => {
            if let Some(credential) = database.credential(name, false)?
                && credential.token()?.is_some()
            {
                at::unlinkat(credential.directory, credential.name, AtFlags::empty())?;
            }
            Ok(false)
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Change {
    Save { token: String },
    Remove,
}

#[derive(Serialize)]
pub(crate) struct ConnectionStatus {
    profile: String,
    configured: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConnectionCommand {
    profile: String,
    change: Change,
}

#[derive(Debug)]
pub(crate) struct ProfileChanged;

impl fmt::Display for ProfileChanged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "The Tempo profile changed. Reload the connection status before changing its token.",
        )
    }
}

impl std::error::Error for ProfileChanged {}

#[derive(Clone)]
pub(crate) struct Endpoint {
    database: PathBuf,
    dataset: String,
    file: (u64, u64),
    credential_name: String,
    generation: u128,
}

impl Endpoint {
    pub(crate) fn new(database: PathBuf, dataset: &str) -> Result<Self> {
        ensure!(!dataset.is_empty(), crate::optional_read::Unavailable);
        let file = DatabaseAddress::open(&database)?.file_identity();
        Self::registered(database, dataset, file)
    }

    pub(crate) fn registered(database: PathBuf, dataset: &str, file: (u64, u64)) -> Result<Self> {
        ensure!(!dataset.is_empty(), crate::optional_read::Unavailable);
        let credential_name =
            blake3::Hasher::new_derive_key("Tempo Lean Lichess Explorer credential")
                .update(&(dataset.len() as u64).to_le_bytes())
                .update(dataset.as_bytes())
                .update(database.as_os_str().as_encoded_bytes())
                .finalize()
                .to_hex()
                .to_string();
        Ok(Self {
            database,
            dataset: dataset.into(),
            file,
            credential_name,
            generation: rand::random(),
        })
    }

    fn active_address(&self) -> Result<DatabaseAddress> {
        let database = DatabaseAddress::open(&self.database)?;
        ensure!(database.file_identity() == self.file, ProfileChanged);
        Ok(database)
    }

    #[cfg(test)]
    fn token(&self) -> Result<Option<String>> {
        self.active_address()?.token(&self.credential_name)
    }

    fn connection_status(&self, command: Option<ConnectionCommand>) -> Result<ConnectionStatus> {
        let database = self.active_address()?;
        let profile = database.profile(self.generation);
        let configured = if let Some(command) = command {
            ensure!(command.profile == profile, ProfileChanged);
            #[cfg(test)]
            {
                let hold = {
                    let mut fixture = CREDENTIAL_FIXTURE.lock().unwrap();
                    if fixture.as_ref().is_some_and(|(path, _)| path == &self.database) {
                        fixture.take().map(|(_, hold)| hold)
                    } else {
                        None
                    }
                };
                if let Some(hold) = hold {
                    hold();
                }
            }
            write_token(&database, &self.credential_name, command.change)?
        } else {
            database.token(&self.credential_name)?.is_some()
        };
        Ok(ConnectionStatus {
            profile,
            configured,
        })
    }

    pub(crate) async fn connection(
        self,
        command: Option<ConnectionCommand>,
    ) -> Result<ConnectionStatus> {
        let slot = CREDENTIAL_SLOT
            .try_acquire()
            .map_err(|_| crate::optional_read::Unavailable)?;
        if command.is_none() {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
            let (profile, token) = isolated_read(self, slot, deadline).await?;
            ensure!(tokio::time::Instant::now() < deadline, crate::optional_read::Unavailable);
            return Ok(ConnectionStatus { profile, configured: token.is_some() });
        }
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            self.connection_status(command)
        }).await?
    }

    pub(crate) async fn moves(self, input: Query, start: tokio::time::Instant) -> Result<View> {
        let deadline = start + Duration::from_secs(5);
        if tokio::time::Instant::now() >= deadline { return Ok(View::Unavailable); }
        // A mismatch retires this source in the browser. It must be as
        // timely as any provider result, without consulting credentials.
        let view = if input.dataset != self.dataset {
            Ok(View::DatasetChanged)
        } else {
            read(self, input, deadline).await
        };
        if tokio::time::Instant::now() >= deadline { return Ok(View::Unavailable); }
        view
    }
}

// Transfer registration facts over an inherited private socket. No path,
// credential or result is passed in argv, the environment, stdout or logs.
const MAX_REGISTRATION: usize = 8192;
const MAX_CREDENTIAL_REPLY: usize = MAX_TOKEN + 128;

pub(crate) fn credential_reader() -> Result<()> {
    use std::os::{fd::AsFd, unix::net::UnixStream};
    let mut stream = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    stream.peer_addr()?;
    let mut bytes = Vec::new();
    (&mut stream).take((MAX_REGISTRATION + 1) as u64).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_REGISTRATION, "Invalid registration");
    let (path, dataset, file, generation): (PathBuf, String, (u64,u64), u128) =
        serde_json::from_slice(&bytes)?;
    let endpoint = Endpoint::new(path, &dataset)?;
    ensure!(endpoint.file == file, ProfileChanged);
    let database = endpoint.active_address()?;
    let reply = (database.profile(generation), database.token(&endpoint.credential_name)?);
    stream.write_all(&serde_json::to_vec(&reply)?)?;
    Ok(())
}

async fn isolated_read(
    endpoint: Endpoint,
    permit: tokio::sync::SemaphorePermit<'static>,
    deadline: tokio::time::Instant,
) -> Result<(String, Option<String>)> {
    use std::{os::unix::net::UnixStream, process::Stdio};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let bytes = serde_json::to_vec(&(
        &endpoint.database, &endpoint.dataset, endpoint.file, endpoint.generation,
    ))?;
    ensure!(bytes.len() <= MAX_REGISTRATION, crate::optional_read::Unavailable);
    let task = tokio::spawn(async move {
        let _permit = permit;
        let (local, remote) = UnixStream::pair()?;
        local.set_nonblocking(true)?;
        let mut pipe = tokio::net::UnixStream::from_std(local)?;
        let mut command = tokio::process::Command::new(std::env::current_exe()?);
        #[cfg(not(test))]
        command.arg("explorer-credential-reader");
        // The unit-test executable enters through libtest instead of main.
        #[cfg(test)]
        command.args(["--exact", "explorer_provider::tests::credential_reader_entry", "--nocapture"]);
        ensure!(tokio::time::Instant::now() < deadline, crate::optional_read::Unavailable);
        let mut child = command.stdin(Stdio::from(OwnedFd::from(remote)))
            .stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true).spawn()?;
        drop(command);
        #[cfg(test)]
        if let Some(notify) = STOP_READER.lock().unwrap().take() {
            let pid = child.id().unwrap() as i32;
            unsafe { libc::kill(pid, libc::SIGSTOP); }
            let _ = notify.send(pid);
        }
        let exchange = async {
            pipe.write_all(&bytes).await?;
            pipe.shutdown().await?;
            let mut data = Vec::new();
            pipe.take((MAX_CREDENTIAL_REPLY + 1) as u64).read_to_end(&mut data).await?;
            ensure!(data.len() <= MAX_CREDENTIAL_REPLY, crate::optional_read::Unavailable);
            ensure!(child.wait().await?.success(), crate::optional_read::Unavailable);
            Ok::<(String, Option<String>), anyhow::Error>(serde_json::from_slice(&data)?)
        };
        match tokio::time::timeout_at(deadline, exchange).await {
            Ok(Ok(reply)) => Ok(reply),
            _ => {
                let _ = child.start_kill();
                child.wait().await?;
                Err(crate::optional_read::Unavailable.into())
            }
        }
    });
    deliver_credential(task, deadline).await
}

async fn deliver_credential(
    task: tokio::task::JoinHandle<Result<(String, Option<String>)>>,
    deadline: tokio::time::Instant,
) -> Result<(String, Option<String>)> {
    // Tokio polls a ready task before checking its timeout. A task that
    // finished on time can therefore reach a stalled caller after expiry.
    match tokio::time::timeout_at(deadline, task).await {
        Ok(Ok(Ok(reply))) if tokio::time::Instant::now() < deadline => Ok(reply),
        _ => Err(crate::optional_read::Unavailable.into()),
    }
}

#[cfg(test)]
static STOP_READER: Mutex<Option<tokio::sync::oneshot::Sender<i32>>> = Mutex::new(None);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    dataset: String,
    fen: String,
    #[serde(default)]
    all_moves: bool,
}

#[derive(Deserialize, Serialize)]
struct Counts {
    uci: String,
    white: u64,
    draws: u64,
    black: u64,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Moves {
    moves: Vec<Counts>,
    #[serde(default)]
    white: Option<u64>,
    #[serde(default)]
    draws: Option<u64>,
    #[serde(default)]
    black: Option<u64>,
    #[serde(skip_deserializing)]
    complete: bool,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum View {
    Ready(Moves),
    DatasetChanged,
    NeedsToken,
    CredentialRejected,
    RateLimited,
    Busy,
    Unavailable,
}

fn client() -> Result<&'static Client> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(4))
        .build()?;
    Ok(CLIENT.get_or_init(|| client))
}

async fn read(endpoint: Endpoint, input: Query, deadline: tokio::time::Instant) -> Result<View> {
    let board = crate::chess::strict_position(&input.fen)?;
    let Ok(_slot) = SLOT.try_acquire() else {
        return Ok(View::Busy);
    };
    if BACKOFF
        .lock()
        .expect("backoff")
        .is_some_and(|until| until > Instant::now())
    {
        return Ok(View::RateLimited);
    }
    if tokio::time::Instant::now() >= deadline { return Ok(View::Unavailable); }
    let Ok(slot) = CREDENTIAL_SLOT.try_acquire() else {
        return Ok(View::Busy);
    };
    let Ok((_, credential)) = isolated_read(endpoint, slot, deadline).await else {
        return Ok(View::Unavailable);
    };
    let Some(credential) = credential else {
        return Ok(View::NeedsToken);
    };
    let legal_count = crate::chess::legal(&board).len();
    let limit = if input.all_moves { legal_count } else { 20 };
    let request = client()?
        .get("https://explorer.lichess.org/lichess")
        .query(&[
            ("fen", crate::chess::fen(&board)),
            ("moves", limit.to_string()),
            ("topGames", "0".into()),
            ("variant", "standard".into()),
            ("recentGames", "0".into()),
            ("history", "false".into()),
        ])
        .bearer_auth(credential);
    request_moves(board, legal_count, limit, deadline, || request.send()).await
}

async fn request_moves<F: Future<Output = reqwest::Result<reqwest::Response>>>(
    board: pgn_reader::shakmaty::Chess,
    legal_count: usize,
    limit: usize,
    deadline: tokio::time::Instant,
    send: impl FnOnce() -> F,
) -> Result<View> {
    let work = async {
        if tokio::time::Instant::now() >= deadline { return Ok(View::Unavailable); }
        let mut response = send().await?;
        match response.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                return Ok(View::CredentialRejected);
            }
            StatusCode::TOO_MANY_REQUESTS => {
                let seconds = response
                    .headers()
                    .get(header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or(60)
                    .clamp(60, 3600);
                let mut backoff = BACKOFF.lock().expect("backoff");
                if tokio::time::Instant::now() >= deadline { return Ok(View::Unavailable); }
                *backoff = Some(Instant::now() + Duration::from_secs(seconds));
                return Ok(View::RateLimited);
            }
            status if status.is_success() => {}
            _ => return Ok(View::Unavailable),
        }
        let mut bytes = Vec::new();
        loop {
            if tokio::time::Instant::now() >= deadline { return Ok(View::Unavailable); }
            let chunk = response.chunk().await?;
            if tokio::time::Instant::now() >= deadline { return Ok(View::Unavailable); }
            let Some(chunk) = chunk else { break };
            ensure!(
                bytes.len() + chunk.len() <= MAX_REPLY,
                "Explorer response exceeded its limit"
            );
            bytes.extend_from_slice(&chunk);
        }
        let mut data: Moves = serde_json::from_slice(&bytes)?;
        ensure!(data.moves.len() <= limit, "Explorer returned too many moves");
        let mut unique = std::collections::BTreeSet::new();
        for row in &mut data.moves {
            if tokio::time::Instant::now() >= deadline { return Ok(View::Unavailable); }
            let movement = crate::chess::parse_move(&board, &row.uci)?;
            row.uci = crate::chess::uci(movement);
            ensure!(
                unique.insert(row.uci.clone())
                    && [row.white, row.draws, row.black]
                        .into_iter()
                        .try_fold(0u64, u64::checked_add)
                        .is_some_and(|total| total < (1 << 53)),
                "Invalid game statistics"
            );
        }
        let totals = data.moves.iter().try_fold([0u64; 3], |[white, draws, black], row| {
            Some([white.checked_add(row.white)?, draws.checked_add(row.draws)?, black.checked_add(row.black)?])
        });
        data.complete = data.moves.len() == legal_count || matches!(
            (totals, data.white, data.draws, data.black),
            (Some(sum), Some(white), Some(draws), Some(black)) if sum == [white, draws, black]
        );
        Ok::<View, anyhow::Error>(View::Ready(data))
    };
    Ok(match tokio::time::timeout_at(deadline, work).await {
        Ok(Ok(view)) if tokio::time::Instant::now() < deadline => view,
        _ => View::Unavailable,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    #[test]
    fn credential_reader_entry() -> Result<()> {
        if std::env::args().any(|arg| arg == "--nocapture")
            && std::env::args().any(|arg| arg == "explorer_provider::tests::credential_reader_entry") {
            credential_reader()?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn expired_explorer_mismatch_cannot_retire_the_source() -> Result<()> {
        let _exclusive = CREDENTIAL_TEST.lock().await;
        let file = tempfile::NamedTempFile::new()?;
        let endpoint = Endpoint::new(file.path().canonicalize()?, "current")?;
        let fen = crate::chess::fen(&crate::chess::position("")?);
        let query = |dataset: &str| Query {
            dataset: dataset.into(),
            fen: fen.clone(),
            all_moves: false,
        };
        // Exhaust credential admission. A timely mismatch must still fence
        // the old source, while an expired reply cannot invalidate it.
        let _held = CREDENTIAL_SLOT.acquire().await?;
        let now = tokio::time::Instant::now();
        let expired = now - Duration::from_secs(5);
        assert!(matches!(endpoint.clone().moves(query("current"), now).await?, View::Busy));
        assert!(matches!(endpoint.clone().moves(query("prior"), now).await?, View::DatasetChanged));
        assert!(matches!(endpoint.clone().moves(query("current"), expired).await?, View::Unavailable));
        assert!(matches!(endpoint.moves(query("prior"), expired).await?, View::Unavailable));
        Ok(())
    }

    #[tokio::test]
    async fn expired_explorer_credential_is_not_delivered() -> Result<()> {
        // A successful reader has exited, but its consumer resumes too late.
        let task = tokio::spawn(async { Ok(("profile".to_owned(), Some("saved".to_owned()))) });
        while !task.is_finished() { tokio::task::yield_now().await; }
        let late = deliver_credential(task, tokio::time::Instant::now()).await;
        assert!(late.is_err_and(|e| e.is::<crate::optional_read::Unavailable>()));
        Ok(())
    }

    #[tokio::test]
    async fn expired_explorer_dispatch_does_no_work() -> Result<()> {
        let sent = std::cell::Cell::new(false);
        let board = crate::chess::position("")?;
        let result = request_moves(board, 20, 20, tokio::time::Instant::now(), || {
            sent.set(true);
            std::future::ready(Ok(axum::http::Response::new("").into()))
        }).await?;
        assert!(!sent.get(), "expired request dispatched");
        assert!(matches!(result, View::Unavailable));
        Ok(())
    }

    #[tokio::test]
    async fn expired_explorer_response_cannot_apply_backoff() -> Result<()> {
        let _exclusive = CREDENTIAL_TEST.lock().await;
        let board = crate::chess::position("")?;
        let response = || axum::http::Response::builder().status(429)
            .header(header::RETRY_AFTER, "120").body("").unwrap().into();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let send = || async { Ok(rx.await.unwrap()) };
        let mut request = std::pin::pin!(request_moves(board.clone(), 20, 20, deadline, send));
        // Poll the consumer once to dispatch, then resume only after expiry
        // with a ready HTTP response. Tokio polls the inner future first.
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(request.as_mut().poll(&mut context).is_pending());
        tx.send(response()).unwrap();
        tokio::time::sleep_until(deadline).await;
        let late = request.await?;
        let applied = BACKOFF.lock().unwrap().take();
        assert!(applied.is_none(), "expired 429 affected subsequent requests");
        assert!(matches!(late, View::Unavailable));
        let fresh = request_moves(board, 20, 20, tokio::time::Instant::now() + Duration::from_secs(1),
            || std::future::ready(Ok(response()))).await?;
        let applied = BACKOFF.lock().unwrap().take();
        assert!(matches!(fresh, View::RateLimited));
        assert!(applied.is_some_and(|until| until > Instant::now() + Duration::from_secs(60)));
        Ok(())
    }

    #[tokio::test]
    async fn stalled_reader_is_reaped_even_after_disconnect() -> Result<()> {
        let _exclusive = CREDENTIAL_TEST.lock().await;
        let root = tempfile::tempdir()?;
        let path = root.path().canonicalize()?.join("profile.db");
        fs::write(&path, b"fixture")?;
        let endpoint = Endpoint::new(path, "dataset")?;
        let (notify, pid) = tokio::sync::oneshot::channel();
        *STOP_READER.lock().unwrap() = Some(notify);
        let request = tokio::spawn(endpoint.clone().connection(None));
        let pid = tokio::time::timeout(Duration::from_secs(2), pid).await??;
        request.abort();
        assert_eq!(CREDENTIAL_SLOT.available_permits(), 0);
        tokio::time::timeout(Duration::from_secs(2), drain_credentials()).await?;
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
        assert!(!endpoint.connection(None).await?.configured);
        Ok(())
    }

    #[tokio::test]
    async fn stalled_explorer_setup_leaves_health_and_context_available() -> Result<()> {
        let _exclusive = CREDENTIAL_TEST.lock().await;
        let root = tempfile::tempdir()?;
        let path = root.path().canonicalize()?.join("registered.sqlite");
        let dataset = crate::db::dataset(&crate::Database::init(&path)?)?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let (stop, stopping) = tokio::sync::oneshot::channel();
        let (notify, pid) = tokio::sync::oneshot::channel();
        *STOP_READER.lock().unwrap() = Some(notify);
        // This current-thread runtime also polls serve_on. No synchronous
        // Explorer directory walk may occur on the startup thread.
        let before = ADDRESS_OPENS.get();
        let server = tokio::spawn(crate::serve_on(
            path, listener, None, true, async { let _ = stopping.await; },
            crate::start_study_preparation,
        ));
        let client = reqwest::Client::builder().timeout(Duration::from_secs(6)).build()?;
        let read = tokio::spawn(client.post(format!("{origin}/api/openings/explorer"))
            .json(&serde_json::json!({"dataset":dataset,"fen":crate::chess::fen(&crate::chess::position("")?)})).send());
        let pid = tokio::time::timeout(Duration::from_secs(5), pid).await??;
        for (route, field, value) in [("health","status","ready"),("context","dataset",dataset.as_str())] {
            let reply = client.get(format!("{origin}/api/{route}")).send().await?
                .error_for_status()?.json::<serde_json::Value>().await?;
            assert_eq!(reply[field], value);
            assert_eq!(CREDENTIAL_SLOT.available_permits(), 0);
        }
        assert_eq!(ADDRESS_OPENS.get(), before);
        let result = read.await??.json::<serde_json::Value>().await?;
        assert_eq!(result["kind"], "unavailable");
        let _ = stop.send(());
        tokio::time::timeout(Duration::from_secs(5), server).await???;
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        Ok(())
    }

    fn save(token: &str) -> Change {
        Change::Save {
            token: token.into(),
        }
    }

    fn command(profile: &str, change: Change) -> Option<ConnectionCommand> {
        Some(ConnectionCommand {
            profile: profile.into(),
            change,
        })
    }

    #[test]
    fn credential_is_private_and_exposes_only_connection_status() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let database = root.join("profile.db");
        fs::write(&database, "database bytes")?;
        let endpoint = Endpoint::new(database.clone(), "dataset")?;
        let status = endpoint.connection_status(None)?;
        assert!(!status.configured);
        let profile = status.profile;
        let saved = endpoint.connection_status(command(&profile, save("  test_token_123  ")))?;
        assert_eq!(
            serde_json::to_value(saved)?,
            serde_json::json!({"configured": true, "profile": profile})
        );
        assert_eq!(endpoint.token()?.as_deref(), Some("test_token_123"));
        let path = root
            .join(CREDENTIAL_DIRECTORY)
            .join(&endpoint.credential_name);
        assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        assert!(
            endpoint
                .connection_status(command(&profile, save("bad token")))
                .is_err()
        );
        assert_eq!(endpoint.token()?.as_deref(), Some("test_token_123"));
        endpoint.connection_status(command(&profile, save("new_token")))?;
        assert_eq!(endpoint.token()?.as_deref(), Some("new_token"));
        assert!(
            !endpoint
                .connection_status(command(&profile, Change::Remove))?
                .configured
        );
        assert_eq!(endpoint.token()?, None);
        assert_eq!(fs::read(&database)?, b"database bytes");
        Ok(())
    }

    #[test]
    fn credential_profiles_and_reserved_paths_cannot_alias() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let first = root.join("profile.db");
        let second = root.join("profile.lichess-explorer-token");
        let reserved = root.join(CREDENTIAL_DIRECTORY);
        for database in [&first, &second] {
            let db = rusqlite::Connection::open(database)?;
            db.execute_batch("CREATE TABLE keep(value)")?;
        }
        let first_data = fs::read(&first)?;
        let second_data = fs::read(&second)?;
        let first_endpoint = Endpoint::new(first.clone(), "same-dataset")?;
        let second_endpoint = Endpoint::new(second.clone(), "same-dataset")?;
        let a = first_endpoint.connection_status(None)?.profile;
        let b = second_endpoint.connection_status(None)?.profile;
        let save_first = || first_endpoint.connection_status(command(&a, save("first")));
        let remove_first = || first_endpoint.connection_status(command(&a, Change::Remove));

        assert!(save_first()?.configured);
        assert!(!second_endpoint.connection_status(None)?.configured);
        assert!(
            second_endpoint
                .connection_status(command(&b, save("second")))?
                .configured
        );
        assert_eq!(first_endpoint.token()?.as_deref(), Some("first"));
        assert_eq!(second_endpoint.token()?.as_deref(), Some("second"));
        assert!(!remove_first()?.configured);
        assert_eq!(second_endpoint.token()?.as_deref(), Some("second"));
        assert_eq!(fs::read(&first)?, first_data);
        assert_eq!(fs::read(&second)?, second_data);

        let occupied = reserved.join(&first_endpoint.credential_name);
        let db = rusqlite::Connection::open(&occupied)?;
        db.execute_batch("CREATE TABLE keep(value)")?;
        drop(db);
        fs::set_permissions(&occupied, fs::Permissions::from_mode(0o600))?;
        let occupied_data = fs::read(&occupied)?;
        assert!(save_first().is_err());
        assert!(remove_first().is_err());
        assert!(Endpoint::new(occupied.clone(), "same-dataset").is_err());
        assert_eq!(fs::read(&occupied)?, occupied_data);

        fs::remove_file(&occupied)?;
        symlink(&second, &occupied)?;
        assert!(save_first().is_err());
        assert!(remove_first().is_err());
        assert!(fs::symlink_metadata(&occupied)?.is_symlink());
        assert_eq!(fs::read(&second)?, second_data);
        fs::remove_file(&occupied)?;
        fs::hard_link(&second, &occupied)?;
        assert!(save_first().is_err());
        assert!(remove_first().is_err());
        assert_eq!(fs::metadata(&second)?.nlink(), 2);
        fs::remove_file(&occupied)?;

        let relocated = root.join("relocated");
        fs::rename(&reserved, &relocated)?;
        symlink(&relocated, &reserved)?;
        assert!(save_first().is_err());
        assert!(
            second_endpoint
                .connection_status(command(&b, Change::Remove))
                .is_err()
        );
        assert!(relocated.join(&second_endpoint.credential_name).is_file());
        assert!(!relocated.join(&first_endpoint.credential_name).exists());

        let alternate = root.join("alternate");
        fs::create_dir(&alternate)?;
        fs::copy(&first, alternate.join("profile.db"))?;
        let redirect = root.join("redirect");
        symlink(&alternate, &redirect)?;
        assert!(Endpoint::new(redirect.join("profile.db"), "same-dataset").is_err());
        assert!(!alternate.join(CREDENTIAL_DIRECTORY).exists());
        Ok(())
    }

    #[tokio::test]
    async fn credentials_require_observed_profile_and_active_dataset() -> Result<()> {
        let _credential_test = CREDENTIAL_TEST.lock().await;
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let first = root.join("first.sqlite3");
        let second = root.join("second.sqlite3");
        let first_db = crate::db::Database::init(&first)?;
        // A copied dataset still needs an independent credential fence.
        let second_db = crate::db::Database::init(&second)?;
        second_db.execute(
            "UPDATE metadata SET dataset = ?1",
            [crate::db::dataset(&first_db)?],
        )?;
        drop(second_db);
        let a = Endpoint::new(first, &crate::db::dataset(&first_db)?)?;
        let b = Endpoint::new(second.clone(), &crate::db::dataset(&first_db)?)?;
        let seen_a = a.connection(None).await?.profile;
        let seen_b = b.clone().connection(None).await?.profile;
        assert_ne!(seen_a, seen_b);
        b.clone()
            .connection(command(&seen_b, save("profile_b_token")))
            .await?;
        let reserved = root.join(CREDENTIAL_DIRECTORY);
        let token_b = reserved.join(&b.credential_name);
        let original_b = fs::read(&token_b)?;
        for change in [Change::Remove, save("profile_a_token")] {
            let error = b
                .clone()
                .connection(command(&seen_a, change))
                .await
                .err()
                .expect("stale write");
            assert!(error.is::<ProfileChanged>());
            assert_eq!(fs::read(&token_b)?, original_b);
        }

        // Poison the credential namespace to prove the stale command short-circuits before it.
        let relocated = root.join("relocated");
        fs::rename(&reserved, &relocated)?;
        symlink(&relocated, &reserved)?;
        let error = b
            .clone()
            .connection(command(&seen_a, Change::Remove))
            .await
            .err()
            .expect("stale write");
        assert!(error.is::<ProfileChanged>());
        fs::remove_file(&reserved)?;
        fs::rename(&relocated, &reserved)?;

        // The same dataset retains its token across restart and atomic replacement.
        let restarted = Endpoint::new(second.clone(), &crate::db::dataset(&first_db)?)?;
        let seen_restart = restarted.clone().connection(None).await?;
        assert_ne!(seen_b, seen_restart.profile);
        assert!(seen_restart.configured);
        let replacement = root.join("replacement.sqlite3");
        fs::copy(&second, &replacement)?;
        fs::rename(&replacement, &second)?;
        let error = restarted
            .connection(command(&seen_restart.profile, Change::Remove))
            .await
            .err()
            .expect("stale write");
        assert!(error.is::<ProfileChanged>());
        assert_eq!(fs::read(&token_b)?, original_b);
        let restored = crate::db::Database::open(&second)?;
        let restored_endpoint = Endpoint::new(second.clone(), &crate::db::dataset(&restored)?)?;
        assert!(restored_endpoint.clone().connection(None).await?.configured);
        assert_eq!(
            restored_endpoint.token()?.as_deref(),
            Some("profile_b_token")
        );
        drop(restored);

        // Replacing that pathname with another real dataset leaves the prior token private.
        let next_db = crate::db::Database::init(&replacement)?;
        let next_dataset = crate::db::dataset(&next_db)?;
        assert_ne!(next_dataset, crate::db::dataset(&first_db)?);
        drop(next_db);
        fs::rename(&replacement, &second)?;
        let prior_dataset = crate::db::dataset(&first_db)?;
        let fen = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
        let query = |dataset: &str| Query {
            dataset: dataset.into(),
            fen: fen.into(),
            all_moves: false,
        };
        assert!(matches!(
            restored_endpoint.moves(query(&prior_dataset), tokio::time::Instant::now()).await?,
            View::Unavailable
        ));
        let next_db = crate::db::Database::open(&second)?;
        let next = Endpoint::new(second.clone(), &crate::db::dataset(&next_db)?)?;
        let next_status = next.clone().connection(None).await?;
        assert!(
            !next_status.configured,
            "the replacement dataset cannot see the prior token"
        );
        assert!(matches!(
            next.clone().moves(query(&next_dataset), tokio::time::Instant::now()).await?,
            View::NeedsToken
        ));
        assert!(
            !next
                .clone()
                .connection(command(&next_status.profile, Change::Remove))
                .await?
                .configured
        );
        assert_eq!(fs::read(&token_b)?, original_b);
        assert!(
            next.clone()
                .connection(command(&next_status.profile, save("new_dataset_token")))
                .await?
                .configured
        );
        assert_eq!(next.token()?.as_deref(), Some("new_dataset_token"));
        assert_eq!(fs::read(&token_b)?, original_b);

        use axum::{
            body::{Body, to_bytes},
            handler::Handler,
            http::{Request, StatusCode},
        };
        use serde_json::{Value, json};
        let app = std::sync::Arc::new(
            crate::Runtime::new(second, crate::writer::Writer::start(next_db, None)?, None)
                .with_explorer(Some(next)),
        );
        let post = |body: Value| {
            let request = Request::post("/api/openings/explorer")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            Handler::call(crate::http_analysis::explorer_moves, request, app.clone())
        };
        assert_eq!(
            post(json!({"fen":fen})).await.status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        // Make credential access observably fail and keep the test offline
        // even if the dataset fence is bypassed.
        fs::rename(&reserved, &relocated)?;
        symlink(&relocated, &reserved)?;
        let stale = post(json!({"dataset":prior_dataset,"fen":fen})).await;
        assert_eq!(stale.status(), StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&to_bytes(stale.into_body(), 1024).await?)?,
            json!({"kind":"dataset_changed"}),
            "rated Explorer must reject a stale dataset before credential access"
        );
        let matching = post(json!({"dataset":next_dataset,"fen":fen})).await;
        assert_eq!(matching.status(), StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&to_bytes(matching.into_body(), 1024).await?)?,
            json!({"kind":"unavailable"})
        );
        Ok(())
    }
}
