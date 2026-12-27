use crate::{
    chess,
    db::{self, Database},
    opening_edges::{INSTALL, prepare, write_generation},
};
use anyhow::{Result, ensure};
use rusqlite::Transaction;
use std::time::{Duration, Instant};

// The stopped upgrade is atomic. Stream at most one bounded route at a
// time, including staged generations which can be published after restart.
pub(super) fn upgrade(tx: &Transaction<'_>) -> Result<()> {
    ensure!(
        Database::version(tx)? == db::TACTIC_STORAGE_SCHEMA,
        "Expected schema 114"
    );
    tx.execute_batch(INSTALL)?;
    let deadline = Instant::now() + Duration::from_secs(900);
    {
        let mut scan=tx.prepare("SELECT repertoire,color,line,drill_path,generation FROM opening_catalog_line WHERE drill_root=?1 AND drill_path IS NOT NULL")?;
        let fen = chess::fen(&chess::position("")?);
        let mut rows = scan.query([&fen])?;
        while let Some(row) = rows.next()? {
            let path = row.get_ref(3)?.as_str()?;
            ensure!(
                path.len() <= crate::catalog::MAX_PUBLISHED_ROUTE_BYTES,
                "Invalid indexed path"
            );
            let edges = prepare(
                &chess::Route {
                    fen: fen.clone(),
                    moves: serde_json::from_str(path)?,
                },
                &|| Instant::now() >= deadline,
            )?;
            write_generation(
                tx,
                row.get_ref(0)?.as_str()?,
                row.get_ref(1)?.as_str()?,
                row.get(4)?,
                row.get_ref(2)?.as_str()?,
                &edges,
                0,
            )?;
        }
    }
    tx.pragma_update(None, "user_version", db::OPENING_EDGE_SCHEMA)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        catalog,
        opening_edges::{count, support},
    };
    #[test]
    fn upgrade_indexes_existing_publications() -> Result<()> {
        verify_publication(db::TACTIC_STORAGE_SCHEMA)
    }

    #[test]
    fn contrast_install_preserves_released_and_fresh_edges() -> Result<()> {
        verify_publication(db::OPENING_EDGE_SCHEMA)?;
        verify_publication(db::SCHEMA)
    }

    fn verify_publication(version: i32) -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("old");
        let conn = if version == db::SCHEMA {
            Database::init(&path)?
        } else {
            Database::predecessor(&path, version)?
        };
        assert_eq!(Database::version(&conn)?, version);
        let line = catalog::save_opening(
            &conn,
            &catalog::OpeningInput {
                name: "Historical".into(),
                color: "white".into(),
                route: chess::Route {
                    fen: String::new(),
                    moves: vec!["e2e4".into()],
                },
                start_at: 0,
            },
            None,
        )?;
        if version >= db::OPENING_EDGE_SCHEMA {
            assert_eq!(count(&conn, &line, "white", &line)?, 2);
        }
        drop(conn);
        if version == db::OPENING_EDGE_SCHEMA {
            Database::migrate_tactic_storage(&path, &root.path().join("unused"))?;
        }
        Database::migrate_empty_or_current(&path)?;
        Database::migrate_empty_or_current(&path)?;
        let conn = Database::init(&path)?;
        assert_eq!(Database::version(&conn)?, crate::db::SCHEMA);
        assert!(crate::contrast::current(&conn)?.is_none());
        let start = chess::position_id(&chess::position("")?);
        assert_eq!(
            support(&conn, &line, "white", &start, Some("e2e4"), 1)?,
            vec![(line.clone(), 0)]
        );
        assert_eq!(count(&conn, &line, "white", &line)?, 2);
        Ok(())
    }
}
