//! Lichess Explorer owns its credential, admission and response validation.
use anyhow::{Context, Result, ensure};
use reqwest::{Client, StatusCode, header};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

static SLOT: Semaphore = Semaphore::const_new(1);
static CREDENTIAL_SLOT: Semaphore = Semaphore::const_new(1);
static BACKOFF: Mutex<Option<Instant>> = Mutex::new(None);
const MAX_TOKEN: usize = 256;
const MAX_REPLY: usize = 64 * 1024;

pub(crate) fn credential_path(database: &Path) -> PathBuf {
    database.with_extension("lichess-explorer-token")
}

fn token(path: &Path) -> Result<Option<String>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.permissions().mode() & 0o077 == 0,
        "The Lichess credential file is unavailable"
    );
    let mut token = String::new();
    file.take(MAX_TOKEN as u64 + 1).read_to_string(&mut token)?;
    ensure!(valid(&token), "The Lichess credential is unavailable");
    Ok(Some(token))
}

fn valid(token: &str) -> bool {
    (1..=MAX_TOKEN).contains(&token.len())
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn write_token(path: &Path, change: Change) -> Result<ConnectionStatus> {
    match change {
        Change::Save { token } => {
            let token = token.trim();
            ensure!(valid(token), "Enter a valid Lichess API token");
            let parent = path.parent().context("Missing credential directory")?;
            let mut temp = tempfile::NamedTempFile::new_in(parent)?;
            temp.as_file()
                .set_permissions(fs::Permissions::from_mode(0o600))?;
            temp.write_all(token.as_bytes())?;
            temp.as_file().sync_all()?;
            temp.persist(path)?;
            Ok(ConnectionStatus { configured: true })
        }
        Change::Remove => {
            match fs::remove_file(path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error.into());
                }
                _ => {}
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

pub(crate) async fn connection(path: PathBuf, change: Option<Change>) -> Result<ConnectionStatus> {
    let slot = CREDENTIAL_SLOT
        .try_acquire()
        .map_err(|_| crate::optional_read::Unavailable)?;
    let reading = change.is_none();
    let work = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        if let Some(change) = change {
            write_token(&path, change)
        } else {
            Ok(ConnectionStatus {
                configured: token(&path)?.is_some(),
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

pub(crate) async fn read(path: PathBuf, input: Query) -> Result<View> {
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
        token(&path)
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

    #[test]
    fn credential_is_private_and_exposes_only_connection_status() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("token");
        assert_eq!(token(&path)?, None);
        let saved = write_token(
            &path,
            Change::Save {
                token: "  test_token_123  ".into(),
            },
        )?;
        assert_eq!(
            serde_json::to_value(saved)?,
            serde_json::json!({"configured": true})
        );
        assert_eq!(token(&path)?.as_deref(), Some("test_token_123"));
        assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        assert!(
            write_token(
                &path,
                Change::Save {
                    token: "bad token".into()
                }
            )
            .is_err()
        );
        assert_eq!(token(&path)?.as_deref(), Some("test_token_123"));
        assert!(!write_token(&path, Change::Remove)?.configured);
        assert_eq!(token(&path)?, None);
        Ok(())
    }
}
