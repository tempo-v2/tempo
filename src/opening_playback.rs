use anyhow::{Result, ensure};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Speed {
    Normal,
    Slow,
    VerySlow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    speed: Speed,
}

pub(super) fn read(db: &Connection) -> Result<Settings> {
    let saved: String = db.query_row(
        "SELECT speed FROM opening_playback WHERE singleton=1",
        [],
        |row| row.get(0),
    )?;
    let speed = match saved.as_str() {
        "normal" => Speed::Normal,
        "slow" => Speed::Slow,
        "very_slow" => Speed::VerySlow,
        _ => anyhow::bail!("invalid saved opening playback speed"),
    };
    Ok(Settings { speed })
}

pub(super) fn save(db: &Connection, settings: Settings) -> Result<Settings> {
    let speed = match settings.speed {
        Speed::Normal => "normal",
        Speed::Slow => "slow",
        Speed::VerySlow => "very_slow",
    };
    let changed = db.execute(
        "UPDATE opening_playback SET speed=?1 WHERE singleton=1",
        [speed],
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
        let predecessor = Database::init(&path)?;
        let dataset = db::dataset(&predecessor)?;
        db::schema_34_fixture(&predecessor)?;
        predecessor.execute_batch(
            "DROP TABLE approved_opening_edit;
             DROP TABLE opening_playback;
             DROP TABLE opening_route_completion;
             ALTER TABLE opening_root_route DROP COLUMN root_position;
             ALTER TABLE opening_root_route DROP COLUMN moves;
             ALTER TABLE opening_root_route DROP COLUMN prompts;
             ALTER TABLE opening_root_run DROP COLUMN start_arrival;
             ALTER TABLE opening_root_run DROP COLUMN full_route;
             PRAGMA user_version=33;
             INSERT INTO settings VALUES ('lichess','saved-player');
             INSERT INTO opening_root_route VALUES ('2026-11-01',1,1,'repertoire','line','white',2,NULL);",
        )?;
        drop(predecessor);

        Database::migrate_games(&path)?;
        let migrated = Database::init(&path)?;
        assert_eq!(read(&migrated)?.speed, Speed::Normal);
        assert_eq!(db::dataset(&migrated)?, dataset);
        assert_eq!(
            migrated.query_row("SELECT username FROM settings", [], |row| row
                .get::<_, String>(0))?,
            "saved-player"
        );
        assert_eq!(
            migrated.query_row("SELECT revision FROM opening_root_route", [], |row| row
                .get::<_, u64>(0))?,
            2
        );
        save(
            &migrated,
            Settings {
                speed: Speed::VerySlow,
            },
        )?;
        drop(migrated);
        Database::migrate_games(&path)?;
        assert_eq!(read(&Database::init(&path)?)?.speed, Speed::VerySlow);
        Ok(())
    }

    #[tokio::test]
    async fn opening_playback_settings_have_one_desktop_writer_and_shared_reads() -> Result<()> {
        const HOST: &str = "lean.example.ts.net:10000";
        const ORIGIN: &str = "https://lean.example.ts.net:10000";
        const LOGIN: &str = "owner@example.com";
        let files = tempfile::tempdir()?;
        let database = files.path().join("tempo.sqlite3");
        let app = Arc::new(Runtime::new(
            database.clone(),
            writer::Writer::start(Database::init(&database)?, None)?,
            uploads::Staging::start(&database)?,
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
                json!({"speed":"normal"})
            );
            assert_eq!(
                client
                    .post(&desktop_url)
                    .json(&json!({"speed":"slow"}))
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await?,
                json!({"speed":"slow"})
            );
            for invalid in [
                json!({"speed":"fast"}),
                json!({"speed":"normal","extra":true}),
            ] {
                assert_eq!(
                    client
                        .post(&desktop_url)
                        .json(&invalid)
                        .send()
                        .await?
                        .status(),
                    StatusCode::UNPROCESSABLE_ENTITY
                );
            }
            assert_eq!(
                private_request(reqwest::Method::POST)
                    .json(&json!({"speed":"normal"}))
                    .send()
                    .await?
                    .status(),
                StatusCode::METHOD_NOT_ALLOWED
            );
            assert_eq!(
                private_request(reqwest::Method::GET)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<Value>()
                    .await?,
                json!({"speed":"slow"})
            );
            assert_eq!(read(&Database::read(&database)?)?.speed, Speed::Slow);
            Ok(())
        }
        .await;
        desktop_server.abort();
        private_server.abort();
        result
    }
}
