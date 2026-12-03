use anyhow::{Result, ensure};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u16", into = "u16")]
struct DelayMs(u16);

impl TryFrom<u16> for DelayMs {
    type Error = &'static str;

    fn try_from(value: u16) -> std::result::Result<Self, Self::Error> {
        if (100..=750).contains(&value) && value.is_multiple_of(25) {
            Ok(Self(value))
        } else {
            Err("opening move pause must be 100 to 750 ms in 25 ms steps")
        }
    }
}

impl From<DelayMs> for u16 {
    fn from(value: DelayMs) -> Self {
        value.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    delay_ms: DelayMs,
}

pub(super) fn read(db: &Connection) -> Result<Settings> {
    let saved: u16 = db.query_row(
        "SELECT delay_ms FROM opening_playback WHERE singleton=1",
        [],
        |row| row.get(0),
    )?;
    Ok(Settings {
        delay_ms: DelayMs::try_from(saved).map_err(anyhow::Error::msg)?,
    })
}

pub(super) fn save(db: &Connection, settings: Settings) -> Result<Settings> {
    let changed = db.execute(
        "UPDATE opening_playback SET delay_ms=?1 WHERE singleton=1",
        [settings.delay_ms.0],
    )?;
    ensure!(changed == 1, "missing opening playback setting");
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Database, Runtime, db, private_router, private_web, router, uploads, writer};
    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use std::{future::IntoFuture, sync::Arc, time::Duration};
    use tokio::net::TcpListener;

    #[test]
    fn opening_playback_migrates_schema_33_once() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("predecessor.sqlite3");
        let predecessor = Database::predecessor(&path, 34)?;
        let dataset = db::dataset(&predecessor)?;
        predecessor.execute_batch(
            "DROP TABLE opening_playback;
             PRAGMA user_version=33;
             INSERT INTO settings VALUES ('lichess','saved-player');
             INSERT INTO opening_root_route VALUES ('2026-11-01',1,1,'repertoire','line','white',2,NULL);",
        )?;
        drop(predecessor);

        Database::migrate_games(&path)?;
        let migrated = Database::init(&path)?;
        assert_eq!(read(&migrated)?.delay_ms, DelayMs(100));
        assert_eq!(db::dataset(&migrated)?, dataset);
        assert_eq!(
            migrated.query_row("SELECT username FROM settings", [], |row| row
                .get::<_, String>(0))?,
            "saved-player"
        );
        assert!(!migrated.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='opening_root_route')",
            [],
            |r| r.get::<_, bool>(0)
        )?);
        save(
            &migrated,
            Settings {
                delay_ms: DelayMs(725),
            },
        )?;
        drop(migrated);
        Database::migrate_games(&path)?;
        assert_eq!(read(&Database::init(&path)?)?.delay_ms, DelayMs(725));
        Ok(())
    }

    #[test]
    fn opening_playback_preserves_each_schema_38_preset() -> Result<()> {
        let files = tempfile::tempdir()?;
        for (preset, delay) in [("normal", 100), ("slow", 500), ("very_slow", 750)] {
            let path = files.path().join(preset);
            let db = Database::predecessor(&path, 38)?;
            db.execute("UPDATE opening_playback SET speed=?1", [preset])?;
            let dataset = db::dataset(&db)?;
            drop(db);

            Database::migrate_games(&path)?;
            Database::migrate_games(&path)?;
            let migrated = Database::init(&path)?;
            assert_eq!(read(&migrated)?.delay_ms, DelayMs(delay));
            assert_eq!(db::dataset(&migrated)?, dataset);
            assert!(
                migrated
                    .execute("UPDATE opening_playback SET delay_ms=301", [])
                    .is_err()
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn opening_playback_settings_share_one_value_and_write_contract() -> Result<()> {
        const HOST: &str = "lean.example.ts.net:10000";
        const ORIGIN: &str = "https://lean.example.ts.net:10000";
        const LOGIN: &str = "owner@example.com";
        let files = tempfile::tempdir()?;
        let database = files.path().join("tempo.sqlite3");
        let app = Arc::new(Runtime::new(
            database.clone(),
            writer::Writer::start(Database::init(&database)?, None)?,
            Some(uploads::Staging::start(&database)?),
        ));
        let desktop = TcpListener::bind("127.0.0.1:0").await?;
        let phone = TcpListener::bind("127.0.0.1:0").await?;
        let port = desktop.local_addr()?.port();
        let path = "/api/settings/opening-playback";
        let desktop_url = format!("http://127.0.0.1:{port}{path}");
        let private_url = format!("http://{}{path}", phone.local_addr()?);
        let desktop_server = tokio::spawn(
            axum::serve(desktop, router(files.path(), port, app.clone())).into_future(),
        );
        let private_server = tokio::spawn(
            axum::serve(
                phone,
                private_router(files.path(), private_web::Access::new(ORIGIN, LOGIN)?, app),
            )
            .into_future(),
        );
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()?;
        let private_request = |method| {
            client
                .request(method, &private_url)
                .header("host", HOST)
                .header("x-forwarded-host", HOST)
                .header("x-forwarded-proto", "https")
                .header("tailscale-user-login", LOGIN)
                .header("origin", ORIGIN)
        };
        let result: Result<()> = async {
            assert_eq!(
                client
                    .get(&desktop_url)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await?,
                json!({"delay_ms":100})
            );
            assert_eq!(
                client
                    .post(&desktop_url)
                    .json(&json!({"delay_ms":300}))
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await?,
                json!({"delay_ms":300})
            );
            for invalid in [
                json!({"delay_ms":75}),
                json!({"delay_ms":775}),
                json!({"delay_ms":301}),
                json!({"delay_ms":300.5}),
                json!({"delay_ms":"300"}),
                json!({"delay_ms":300,"extra":true}),
            ] {
                for request in [
                    client.post(&desktop_url),
                    private_request(reqwest::Method::POST),
                ] {
                    assert_eq!(
                        request.json(&invalid).send().await?.status(),
                        StatusCode::UNPROCESSABLE_ENTITY
                    );
                }
            }
            assert_eq!(
                private_request(reqwest::Method::GET)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await?,
                json!({"delay_ms":300})
            );
            assert_eq!(
                private_request(reqwest::Method::POST)
                    .json(&json!({"delay_ms":725}))
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await?,
                json!({"delay_ms":725})
            );
            assert_eq!(
                client
                    .get(&desktop_url)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await?,
                json!({"delay_ms":725})
            );
            assert_eq!(read(&Database::read(&database)?)?.delay_ms, DelayMs(725));

            // Substitute a projection failure on the same optional read path.
            // Its internal cause cannot change the Settings response.
            let (entered, projected) = tokio::sync::oneshot::channel();
            let failure = crate::optional_read::read(
                crate::optional_read::Reader::OpeningPlaybackSettings,
                database.clone(),
                move |db| -> Result<Settings> {
                    entered.send(read(db)?.delay_ms).unwrap();
                    Err(crate::study::Conflict::ExternalAssessment.into())
                },
            )
            .await
            .unwrap_err();
            assert_eq!(projected.await?, DelayMs(725));
            assert!(
                failure.is::<crate::optional_read::Unavailable>(),
                "{failure}"
            );

            Database::open(&database)?.execute("DELETE FROM opening_playback", [])?;
            for request in [
                client.get(&desktop_url),
                private_request(reqwest::Method::GET),
            ] {
                let unavailable = request.send().await?;
                assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
                assert_eq!(
                    unavailable.json::<Value>().await?["code"],
                    "view_unavailable"
                );
            }
            Ok(())
        }
        .await;
        desktop_server.abort();
        private_server.abort();
        result
    }
}
