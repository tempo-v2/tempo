//! Dataset Settings. A preference never authorizes an opening edit.
use crate::{catalog, chess, db, opening_variants};
use anyhow::{Result, ensure};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Rule {
    color: String,
    moves: Vec<String>,
    target: String,
    variant: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct Settings {
    dataset: String,
    revision: i64,
    rules: Vec<Rule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Change {
    dataset: String,
    revision: i64,
    index: Option<usize>,
    #[serde(deserialize_with = "Option::deserialize")]
    rule: Option<Rule>,
}

pub(crate) fn read(db: &Connection) -> Result<Settings> {
    let (revision, rules): (i64, String) = db.query_row(
        "SELECT revision,rules FROM coverage_defaults WHERE singleton=1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(Settings {
        dataset: db::dataset(db)?,
        revision,
        rules: serde_json::from_str(&rules)?,
    })
}

pub(crate) fn save(db: &mut Connection, change: Change) -> Result<Settings> {
    let tx = db.transaction()?;
    db::check_dataset(&tx, &change.dataset)?;
    let mut settings = read(&tx)?;
    ensure!(
        settings.revision == change.revision,
        "Coverage defaults changed. Reload before editing."
    );
    if let Some(index) = change.index {
        ensure!(index < settings.rules.len(), "Unknown coverage default");
        settings.rules.remove(index);
    }
    if let Some(rule) = change.rule {
        ensure!(
            settings.rules.len() < 32,
            "Keep at most 32 coverage defaults."
        );
        ensure!(
            matches!(rule.color.as_str(), "white" | "black")
                && (1..=256).contains(&rule.target.len()),
            "Invalid destination"
        );
        ensure!(
            (1..=32).contains(&rule.moves.len()),
            "Enter 1 to 32 half-moves."
        );
        let route = chess::Route {
            fen: chess::fen(&Default::default()),
            moves: rule.moves.clone(),
        };
        chess::visit_route(&route, |ply, _, movement| {
            ensure!(
                chess::uci(movement) == route.moves[ply],
                "Invalid opening move"
            );
            Ok(())
        })?;
        catalog::existing_repertoire(&tx, &rule.target, &rule.color)?;
        if let Some(id) = &rule.variant {
            ensure!(
                (1..=128).contains(&id.len())
                    && opening_variants::coverage_base(&tx, id, &rule.color)?.as_ref()
                        == Some(&rule.target),
                "Variant unavailable"
            );
        }
        ensure!(
            !settings
                .rules
                .iter()
                .any(|r| r.color == rule.color && r.moves == rule.moves),
            "Edit the existing default for this line."
        );
        settings
            .rules
            .insert(change.index.unwrap_or(settings.rules.len()), rule);
    } else {
        ensure!(change.index.is_some(), "Choose a default to remove.");
    }
    settings.revision += 1;
    ensure!(
        tx.execute(
            "UPDATE coverage_defaults SET revision=?,rules=? WHERE singleton=1 AND revision=?",
            (
                settings.revision,
                serde_json::to_string(&settings.rules)?,
                change.revision
            )
        )? == 1
    );
    tx.commit()?;
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Runtime, db::Database, private_router, private_web, router, uploads, writer};
    use serde_json::{Value, json};
    use std::{future::IntoFuture, sync::Arc, time::Duration};
    use tokio::net::TcpListener;

    #[test]
    fn migrate_and_edit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("defaults.sqlite");
        let old = Database::predecessor(&file, 120)?;
        let dataset = db::dataset(&old)?;
        drop(old);
        Database::migrate_empty_or_current(&file)?;
        let mut db = Database::init(&file)?;
        assert_eq!(read(&db)?.dataset, dataset);
        db.execute("INSERT INTO repertoire_choices(repertoire_id,color,example_line) VALUES('a','white','Aggressive')",[])?;
        let rule = json!({"target":"a","color":"white","moves":["e2e4"]});
        let change = json!({"dataset":dataset,"revision":0,"rule":rule});
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name:
                    "metadata" | "coverage_defaults" | "repertoire_choices" | "opening_variant",
                ..
            }
            | AuthAction::Update {
                table_name: "coverage_defaults",
                ..
            }
            | AuthAction::Transaction { .. }
            | AuthAction::Select
            | AuthAction::Function { .. } => Authorization::Allow,
            _ => Authorization::Deny,
        }));
        let before = db.total_changes();
        assert_eq!(read(&db)?.revision, 0);
        assert_eq!(
            save(&mut db, serde_json::from_value(change.clone())?)?.revision,
            1
        );
        assert!(save(&mut db, serde_json::from_value(change.clone())?).is_err());
        for (key, value) in [
            ("moves", json!(["e2e5"])),
            ("color", json!("black")),
            ("target", json!("missing")),
            ("variant", json!("missing")),
            ("moves", json!(["e2e4"])),
        ] {
            let mut invalid = change.clone();
            invalid["revision"] = json!(1);
            invalid["rule"][key] = value;
            assert!(save(&mut db, serde_json::from_value(invalid)?).is_err());
        }
        assert_eq!(db.total_changes(), before + 1);
        drop(db);
        Database::migrate_empty_or_current(&file)?;
        let mut db = Database::init(&file)?;
        assert_eq!(read(&db)?.rules[0].moves, ["e2e4"]);
        let mut edit = json!({"dataset":"stale","revision":1,"index":0,"rule":rule});
        edit["rule"]["moves"] = json!(["d2d4"]);
        assert!(save(&mut db, serde_json::from_value(edit.clone())?).is_err());
        edit["dataset"] = json!(dataset);
        assert_eq!(
            save(&mut db, serde_json::from_value(edit)?)?.rules[0].moves,
            ["d2d4"]
        );
        let remove = json!({"dataset":dataset,"revision":2,"index":0,"rule":null});
        assert!(
            save(&mut db, serde_json::from_value(remove)?)?
                .rules
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn desktop_and_phone_share_defaults() -> Result<()> {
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
        let path = "/api/settings/coverage-defaults";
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
            let initial = client.get(&desktop_url).send().await?.error_for_status()?.json::<Value>().await?;
            assert_eq!(initial["rules"], json!([]));
            Database::open(&database)?.execute("INSERT INTO repertoire_choices(repertoire_id,color,example_line) VALUES('a','white','Aggressive')",[])?;
            let change = json!({"dataset":initial["dataset"],"revision":0,"rule":{"target":"a","color":"white","moves":["e2e4"]}});
            let saved = private_request(reqwest::Method::POST).json(&change).send().await?.error_for_status()?.json::<Value>().await?;
            assert_eq!(saved["revision"],1);
            assert_eq!(client.get(&desktop_url).send().await?.json::<Value>().await?,saved);
            let remove = json!({"dataset":initial["dataset"],"revision":1,"index":0,"rule":null});
            client.post(&desktop_url).json(&remove).send().await?.error_for_status()?;
            assert_eq!(private_request(reqwest::Method::GET).send().await?.json::<Value>().await?["rules"],json!([]));
            Ok(())
        }.await;
        desktop_server.abort();
        private_server.abort();
        result
    }
}
