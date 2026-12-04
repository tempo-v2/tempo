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
    ffi::OsStr,
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

static SLOT: Semaphore = Semaphore::const_new(1);
static CREDENTIAL_SLOT: Semaphore = Semaphore::const_new(1);
static BACKOFF: Mutex<Option<Instant>> = Mutex::new(None);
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
    name: &'a OsStr,
}

impl<'a> Credential<'a> {
    fn open(database: &'a Path, create: bool) -> Result<Option<Self>> {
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
        let database = at::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        ensure!(
            at::FileType::from_raw_mode(database.st_mode) == at::FileType::RegularFile
                && database.st_nlink == 1,
            crate::optional_read::Unavailable
        );
        if create {
            match at::mkdirat(&parent, CREDENTIAL_DIRECTORY, Mode::RWXU) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let directory = match at::openat(
            &parent,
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
        Ok(Some(Self { directory, name }))
    }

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

fn token(database: &Path) -> Result<Option<String>> {
    match Credential::open(database, false)? {
        Some(credential) => credential.token(),
        None => Ok(None),
    }
}

fn valid(token: &str) -> bool {
    (1..=MAX_TOKEN).contains(&token.len())
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn write_token(database: &Path, change: Change) -> Result<ConnectionStatus> {
    match change {
        Change::Save { token } => {
            let token = token.trim();
            ensure!(valid(token), "Enter a valid Lichess API token");
            let credential =
                Credential::open(database, true)?.context(crate::optional_read::Unavailable)?;
            let configured = credential.token()?.is_some();
            credential.save(token, configured)?;
            Ok(ConnectionStatus { configured: true })
        }
        Change::Remove => {
            if let Some(credential) = Credential::open(database, false)?
                && credential.token()?.is_some()
            {
                at::unlinkat(credential.directory, credential.name, AtFlags::empty())?;
            }
            Ok(ConnectionStatus { configured: false })
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Change {
    Save { token: String },
    Remove,
}

#[derive(Serialize)]
pub(crate) struct ConnectionStatus {
    configured: bool,
}

pub(crate) async fn connection(
    database: PathBuf,
    change: Option<Change>,
) -> Result<ConnectionStatus> {
    let slot = CREDENTIAL_SLOT
        .try_acquire()
        .map_err(|_| crate::optional_read::Unavailable)?;
    let reading = change.is_none();
    let work = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        if let Some(change) = change {
            write_token(&database, change)
        } else {
            Ok(ConnectionStatus {
                configured: token(&database)?.is_some(),
            })
        }
    });
    if reading {
        tokio::time::timeout(Duration::from_millis(250), work)
            .await
            .map_err(|_| crate::optional_read::Unavailable)??
    } else {
        work.await?
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    fen: String,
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
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum View {
    Ready(Moves),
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

pub(crate) async fn read(database: PathBuf, input: Query) -> Result<View> {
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
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let Ok(slot) = CREDENTIAL_SLOT.try_acquire() else {
        return Ok(View::Busy);
    };
    let read = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        token(&database)
    });
    let Ok(Ok(Ok(credential))) = tokio::time::timeout_at(deadline, read).await else {
        return Ok(View::Unavailable);
    };
    let Some(credential) = credential else {
        return Ok(View::NeedsToken);
    };
    let request = client()?
        .get("https://explorer.lichess.org/lichess")
        .query(&[
            ("fen", crate::chess::fen(&board)),
            ("moves", "20".into()),
            ("topGames", "0".into()),
            ("variant", "standard".into()),
            ("recentGames", "0".into()),
            ("history", "false".into()),
        ])
        .bearer_auth(credential);
    let work = async {
        let mut response = request.send().await?;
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
                *BACKOFF.lock().expect("backoff") =
                    Some(Instant::now() + Duration::from_secs(seconds));
                return Ok(View::RateLimited);
            }
            status if status.is_success() => {}
            _ => return Ok(View::Unavailable),
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(
                bytes.len() + chunk.len() <= MAX_REPLY,
                "Explorer response exceeded its limit"
            );
            bytes.extend_from_slice(&chunk);
        }
        let mut data: Moves = serde_json::from_slice(&bytes)?;
        ensure!(data.moves.len() <= 20, "Explorer returned too many moves");
        let mut unique = std::collections::BTreeSet::new();
        for row in &mut data.moves {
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
        Ok::<View, anyhow::Error>(View::Ready(data))
    };
    Ok(match tokio::time::timeout_at(deadline, work).await {
        Ok(Ok(view)) => view,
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

    fn save(token: &str) -> Change {
        Change::Save {
            token: token.into(),
        }
    }

    #[test]
    fn credential_is_private_and_exposes_only_connection_status() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let database = root.join("profile.db");
        fs::write(&database, "database bytes")?;
        assert_eq!(token(&database)?, None);
        let saved = write_token(&database, save("  test_token_123  "))?;
        assert_eq!(
            serde_json::to_value(saved)?,
            serde_json::json!({"configured": true})
        );
        assert_eq!(token(&database)?.as_deref(), Some("test_token_123"));
        let path = root.join(CREDENTIAL_DIRECTORY).join("profile.db");
        assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        assert!(write_token(&database, save("bad token")).is_err());
        assert_eq!(token(&database)?.as_deref(), Some("test_token_123"));
        write_token(&database, save("new_token"))?;
        assert_eq!(token(&database)?.as_deref(), Some("new_token"));
        assert!(!write_token(&database, Change::Remove)?.configured);
        assert_eq!(token(&database)?, None);
        assert_eq!(fs::read(&database)?, b"database bytes");
        Ok(())
    }

    #[tokio::test]
    async fn credential_profiles_and_reserved_paths_cannot_alias() -> Result<()> {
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

        assert!(
            connection(first.clone(), Some(save("first")))
                .await?
                .configured
        );
        assert!(!connection(second.clone(), None).await?.configured);
        assert!(
            connection(second.clone(), Some(save("second")))
                .await?
                .configured
        );
        assert_eq!(token(&first)?.as_deref(), Some("first"));
        assert_eq!(token(&second)?.as_deref(), Some("second"));
        assert!(
            !connection(first.clone(), Some(Change::Remove))
                .await?
                .configured
        );
        assert_eq!(token(&second)?.as_deref(), Some("second"));
        assert_eq!(fs::read(&first)?, first_data);
        assert_eq!(fs::read(&second)?, second_data);

        let occupied = reserved.join("profile.db");
        let db = rusqlite::Connection::open(&occupied)?;
        db.execute_batch("CREATE TABLE keep(value)")?;
        drop(db);
        fs::set_permissions(&occupied, fs::Permissions::from_mode(0o600))?;
        let occupied_data = fs::read(&occupied)?;
        assert!(
            connection(first.clone(), Some(save("replace")))
                .await
                .is_err()
        );
        assert!(
            connection(first.clone(), Some(Change::Remove))
                .await
                .is_err()
        );
        assert!(
            connection(occupied.clone(), Some(save("replace")))
                .await
                .is_err()
        );
        assert_eq!(fs::read(&occupied)?, occupied_data);

        fs::remove_file(&occupied)?;
        symlink(&second, &occupied)?;
        assert!(
            connection(first.clone(), Some(save("replace")))
                .await
                .is_err()
        );
        assert!(
            connection(first.clone(), Some(Change::Remove))
                .await
                .is_err()
        );
        assert!(fs::symlink_metadata(&occupied)?.is_symlink());
        assert_eq!(fs::read(&second)?, second_data);
        fs::remove_file(&occupied)?;
        fs::hard_link(&second, &occupied)?;
        assert!(
            connection(first.clone(), Some(save("replace")))
                .await
                .is_err()
        );
        assert!(
            connection(first.clone(), Some(Change::Remove))
                .await
                .is_err()
        );
        assert_eq!(fs::metadata(&second)?.nlink(), 2);
        fs::remove_file(&occupied)?;

        let relocated = root.join("relocated");
        fs::rename(&reserved, &relocated)?;
        symlink(&relocated, &reserved)?;
        assert!(
            connection(first.clone(), Some(save("replace")))
                .await
                .is_err()
        );
        assert!(
            connection(second.clone(), Some(Change::Remove))
                .await
                .is_err()
        );
        assert!(relocated.join("profile.lichess-explorer-token").is_file());
        assert!(!relocated.join("profile.db").exists());

        let alternate = root.join("alternate");
        fs::create_dir(&alternate)?;
        fs::copy(&first, alternate.join("profile.db"))?;
        let redirect = root.join("redirect");
        symlink(&alternate, &redirect)?;
        assert!(
            connection(redirect.join("profile.db"), Some(save("replace")))
                .await
                .is_err()
        );
        assert!(!alternate.join(CREDENTIAL_DIRECTORY).exists());
        Ok(())
    }
}
