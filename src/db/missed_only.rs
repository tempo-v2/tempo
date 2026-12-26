//! Stopped schema 112 -> 113 conversion. An interrupted conversion cannot be
//! served by either release. The primary key cursor and each withdrawal commit
//! together. No collection scan or ledger lookup runs on ordinary startup.
use super::{Database, MISSED_ONLY_SCHEMA};
use anyhow::{Result, ensure};
use rusqlite::{Connection, TransactionBehavior::Immediate, params};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

pub(super) const INCOMPLETE: i32 = 113_000;
const PAGE: usize = 250;
pub(super) const LAYOUT: &str = "
    DROP INDEX game_puzzle_collection_found;
    DROP INDEX game_puzzle_collection_motif_found;
    DROP INDEX game_puzzle_collection_piece_found;
    DROP INDEX game_puzzle_collection_motif_piece_found;
    ALTER TABLE game_puzzle_collection DROP COLUMN found;
    CREATE UNIQUE INDEX game_puzzle_single_mate ON game_puzzle_collection(game) WHERE mate=1;
    CREATE INDEX game_mate_first_miss ON game_mate_findings(game_id,ply) WHERE outcome!='played';";

pub(super) fn require_layout(db: &Connection) -> Result<()> {
    let valid: bool = db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM pragma_table_info('game_puzzle_collection') WHERE name='found')
            AND EXISTS(SELECT 1 FROM pragma_index_list('game_puzzle_collection')
                        WHERE name='game_puzzle_single_mate' AND [unique]=1 AND partial=1)
            AND EXISTS(SELECT 1 FROM pragma_index_list('game_mate_findings')
                        WHERE name='game_mate_first_miss' AND partial=1)
            AND NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='puzzle_cleanup_progress')",
        [], |r| r.get(0))?;
    ensure!(valid, "Incomplete missed game puzzle migration");
    Ok(())
}

// Finite conversion of the two verified bulk command ledgers.
// Source ledgers (SHA-256):
//   60eb0c0a12eea1e545c999ecf240bfc9b2017e47c0fda9fbcf61cdf2c0eb5916
//   b28c56db08e2e03b7e266ee36a486e8b09c0533c072f44f3bc9c9b97ce08e10e
// The pinned digest covers the accepted serialized commands (including
// dataset, request, target and version) in request order with LF terminators.
const COHORT: &str = "f0a8a470f767159021e9e3b8ee143aeea7b246aee7dda175e39672c49869e4f5";

fn cleanup_holds(db: &Connection, deadline: Instant) -> Result<Vec<(String, String)>> {
    let dataset = super::dataset(db)?;
    verified_holds(db, &dataset, 5842, COHORT, deadline)
}

fn cleanup_request(dataset: &str, card: &str, version: &str) -> String {
    let name = format!("{dataset}{card}{version}cleanup-dec26");
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, name.as_bytes()).to_string()
}

fn verified_holds(
    db: &Connection,
    dataset: &str,
    expected: usize,
    digest: &str,
    deadline: Instant,
) -> Result<Vec<(String, String)>> {
    let mut hash = Sha256::new();
    let mut candidates = Vec::new();
    let mut counts = BTreeMap::new();
    let mut query = db.prepare(
        "SELECT request,command,octet_length(command) FROM study_card_action_receipts
         WHERE json_extract(receipt,'$.kind')='removed' ORDER BY request",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        check(deadline)?;
        ensure!(
            row.get::<_, usize>(2)? <= 65536,
            "Oversized removal command"
        );
        let request = row.get::<_, String>(0)?;
        let raw = row.get::<_, String>(1)?;
        let command: crate::study_card_actions::Command = serde_json::from_str(&raw)?;
        ensure!(
            command.dataset == dataset && command.request == request,
            "Removal receipt identity mismatch"
        );
        let crate::study_card_actions::Action::RemoveTactic { target } = command.action else {
            anyhow::bail!("Removal receipt action mismatch");
        };
        *counts.entry(target.card.clone()).or_insert(0usize) += 1;
        // Reproduce exactly the idempotency key used by the bulk operation.
        // This only selects candidates. The complete ledger commitment below
        // binds their dataset, precise command bytes and addressed versions.
        if let Some(version) = target.version.strip_prefix("puzzle:")
            && request == cleanup_request(dataset, &target.card, version)
        {
            hash.update(raw.as_bytes());
            hash.update(b"\n");
            ensure!(
                candidates.len() < expected,
                "Too many bulk removal receipts"
            );
            candidates.push((target.card, target.version));
        }
    }
    check(deadline)?;
    if candidates.is_empty() {
        return Ok(candidates);
    }
    ensure!(
        candidates.len() == expected && format!("{:x}", hash.finalize()) == digest,
        "Bulk removal receipts differ from verified ledger. All holds preserved."
    );
    candidates.retain(|(card, _)| counts[card] == 1);
    Ok(candidates)
}

fn batch(db: &mut Connection, deadline: Instant) -> Result<bool> {
    let tx = db.transaction_with_behavior(Immediate)?;
    let (game, ply): (String, i64) = tx.query_row(
        "SELECT game,ply FROM puzzle_cleanup_progress WHERE singleton=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let rows = tx
        .prepare(
            "SELECT c.game,c.ply,c.found OR (c.mate AND EXISTS(
             SELECT 1 FROM game_puzzle_collection e WHERE e.game=c.game AND e.ply<c.ply
               AND e.mate=1 AND e.found=0))
         FROM game_puzzle_collection c WHERE (c.game,c.ply)>(?1,?2) ORDER BY c.game,c.ply LIMIT ?3",
        )?
        .query_map(params![game, ply, PAGE], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, usize>(1)?,
                r.get::<_, bool>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (game, ply, exclude) in &rows {
        check(deadline)?;
        if *exclude {
            tx.execute(
                "INSERT INTO archived_game_puzzle_membership
                 SELECT game,ply,puzzle,version,played_day,found,motif,mate,first_piece,verified_motif
                 FROM game_puzzle_collection WHERE (game,ply)=(?1,?2)",
                (game, ply),
            )?;
            crate::game_tactic_publication::exclude_training(&tx, game, *ply)?;
        }
    }
    if let Some((game, ply, _)) = rows.last() {
        tx.execute(
            "UPDATE puzzle_cleanup_progress SET game=?1,ply=?2 WHERE singleton=1",
            (game, ply),
        )?;
    }
    check(deadline)?;
    tx.commit()?;
    Ok(rows.len() == PAGE)
}

fn release_holds(db: &mut Connection, holds: &[(String, String)], deadline: Instant) -> Result<()> {
    let tx = db.transaction_with_behavior(Immediate)?;
    let mut changed = 0;
    for (card, version) in holds {
        check(deadline)?;
        // Never clear an unrelated capture, a changed answer, a temporary
        // burial or an unbacked active card. A newly qualifying occurrence
        // authorizes its own training publication, independent of this hold.
        changed += tx.execute(
            "DELETE FROM study_card_holds WHERE card=?1 AND until_day IS NULL
             AND EXISTS(SELECT 1 FROM cards c JOIN lichess_cards l ON l.card=c.id
                 WHERE c.id=?1 AND c.kind='tactic' AND c.personal_editable=0 AND c.tactic_captured=0
                   AND c.source_game_id IS NOT NULL AND 'puzzle:'||l.version=?2
                   AND (c.retired=1 OR EXISTS(SELECT 1 FROM game_puzzle_collection p
                       WHERE (p.puzzle,p.version)=(l.puzzle,l.version))))",
            (card, version),
        )?;
    }
    if changed != 0 {
        tx.execute(
            "UPDATE daily_clock SET coverage=coverage+1,personal_tactics=personal_tactics+1
                    WHERE singleton=1",
            [],
        )?;
        crate::queue_store::invalidate_saved_order(&tx)?;
    }
    check(deadline)?;
    tx.commit()?;
    Ok(())
}

pub(super) fn migrate(db: &mut Connection) -> Result<()> {
    guarded(db, Instant::now() + Duration::from_secs(120), migrate_until)
}

fn check(deadline: Instant) -> Result<()> {
    ensure!(
        Instant::now() < deadline,
        "Resume game puzzle migration with migrate-games"
    );
    Ok(())
}

// The managed migrator owns exclusive access. Never wait for a competing
// writer. SQLite also checks the same deadline inside long queries and DDL.
fn guarded(
    db: &mut Connection,
    deadline: Instant,
    work: impl FnOnce(&mut Connection, Instant) -> Result<()>,
) -> Result<()> {
    ensure!(db.is_autocommit(), "Migration requires an idle connection");
    let previous: u64 = db.pragma_query_value(None, "busy_timeout", |r| r.get(0))?;
    db.busy_timeout(Duration::ZERO)?;
    db.progress_handler(1000, Some(move || Instant::now() >= deadline));
    let result = work(db, deadline);
    db.progress_handler(0, None::<fn() -> bool>);
    let rollback = if !db.is_autocommit() {
        db.execute_batch("ROLLBACK")
    } else {
        Ok(())
    };
    db.busy_timeout(Duration::from_millis(previous))?;
    rollback?;
    result
}

fn migrate_until(db: &mut Connection, deadline: Instant) -> Result<()> {
    check(deadline)?;
    // Historical schemas can lack Games findings. When both sources exist,
    // refuse to promote a later mate over an earlier Games-proven miss.
    // A pending legacy sweep will publish earlier findings beyond its cursor
    // before this database can open for Study.
    let contradictory: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM game_puzzle_collection c WHERE c.mate=1 AND c.found=0
             AND NOT EXISTS(SELECT 1 FROM game_puzzle_collection p
                WHERE p.game=c.game AND p.ply<c.ply AND p.mate=1 AND p.found=0)
             AND EXISTS(SELECT 1 FROM game_mate_findings m
                WHERE m.game_id=c.game AND m.ply<c.ply AND m.outcome!='played'
                  AND NOT EXISTS(SELECT 1 FROM game_tactic_reconciliation r
                    WHERE (r.game,r.ply)<(m.game_id,m.ply))))",
        [],
        |r| r.get(0),
    )?;
    ensure!(
        !contradictory,
        "An earlier missed mate is missing from the retained game collection"
    );
    check(deadline)?;
    let holds = cleanup_holds(db, deadline)?;
    check(deadline)?;
    if Database::version(db)? != INCOMPLETE {
        let tx = db.transaction_with_behavior(Immediate)?;
        tx.execute_batch(
            "CREATE TABLE puzzle_cleanup_progress(
                singleton INTEGER PRIMARY KEY CHECK(singleton=1),game TEXT NOT NULL,ply INTEGER NOT NULL
             ) STRICT;
             INSERT INTO puzzle_cleanup_progress VALUES(1,'',-1);")?;
        tx.pragma_update(None, "user_version", INCOMPLETE)?;
        check(deadline)?;
        tx.commit()?;
    }
    while batch(db, deadline)? {
        check(deadline)?;
    }
    // A completed hold deletion is its own durable checkpoint. On retry
    // repeat the signed ledger check and skip already-absent holds, without
    // advancing daily clocks a second time.
    for page in holds.chunks(PAGE) {
        check(deadline)?;
        release_holds(db, page, deadline)?;
    }
    check(deadline)?;
    let tx = db.transaction_with_behavior(Immediate)?;
    ensure!(
        !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM game_puzzle_collection WHERE found=1)",
            [],
            |r| r.get::<_, bool>(0)
        )?,
        "A found game puzzle survived migration"
    );
    check(deadline)?;
    tx.execute_batch(LAYOUT)?;
    check(deadline)?;
    tx.execute_batch("DROP TABLE puzzle_cleanup_progress")?;
    require_layout(&tx)?;
    tx.pragma_update(None, "user_version", MISSED_ONLY_SCHEMA)?;
    check(deadline)?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::CAPTURE_EXPIRY_SCHEMA;

    fn budget() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    #[test]
    fn preflight_deadline_restores_connection_and_allows_resume() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("preflight.sqlite");
        let mut db = Database::create(&path, CAPTURE_EXPIRY_SCHEMA)?;
        db.busy_timeout(Duration::from_millis(750))?;
        assert!(guarded(&mut db, Instant::now(), migrate_until).is_err());
        assert_eq!(Database::version(&db)?, CAPTURE_EXPIRY_SCHEMA);
        assert_eq!(
            db.pragma_query_value(None, "busy_timeout", |r| r.get::<_, usize>(0))?,
            750
        );
        let interrupted = guarded(&mut db, Instant::now(), |db, _| {
            db.query_row("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<10000) SELECT sum(i) FROM n", [],|r|r.get::<_,i64>(0))?;
            Ok(())
        });
        assert!(interrupted.unwrap_err().to_string().contains("interrupt"));
        let blocker = Database::open_for_migration(&path, Duration::ZERO)?;
        blocker.execute_batch("BEGIN IMMEDIATE")?;
        assert!(migrate(&mut db).is_err());
        assert_eq!(Database::version(&db)?, CAPTURE_EXPIRY_SCHEMA);
        blocker.execute_batch("ROLLBACK")?;
        migrate(&mut db)?;
        assert_eq!(Database::version(&db)?, MISSED_ONLY_SCHEMA);
        require_layout(&db)
    }

    #[test]
    fn interrupted_upgrade_archives_once_and_keeps_earliest_miss_across_pages() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("missed.sqlite");
        let db = Database::create(&path, CAPTURE_EXPIRY_SCHEMA)?;
        db.execute_batch(
            "INSERT INTO lichess_versions(puzzle,version,fen,moves) VALUES
             ('shared','1','archived','[]'),('alternate','1','archived','[]');
             WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<252)
             INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,found,motif,mate)
             SELECT 'a',i,CASE WHEN i=249 THEN 'shared' ELSE 'alternate' END,'1','2026-12-20',
                    i<249,'mate or material',i!=252 FROM n;
             INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,found,motif,mate)
             VALUES ('b',8,'alternate','1','2026-12-21',0,'mate',1);
             CREATE TRIGGER interrupt_second_batch BEFORE DELETE ON game_puzzle_collection
             WHEN old.game='a' AND old.ply=251 BEGIN SELECT RAISE(ABORT,'interrupted'); END;",
        )?;
        db.execute_batch(
            "INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome)
              VALUES ('b','Learner','Opponent','white',zeroblob(8),'[]','*');
             INSERT INTO game_mate_findings VALUES ('b',2,'prior',2,'covered',NULL);",
        )?;
        assert!(
            Database::migrate_games(&path)
                .unwrap_err()
                .to_string()
                .contains("earlier missed mate")
        );
        assert_eq!(Database::version(&db)?, CAPTURE_EXPIRY_SCHEMA);
        db.execute(
            "UPDATE game_mate_findings SET outcome='played' WHERE game_id='b' AND ply=2",
            [],
        )?;
        // A predecessor without the signed-off commands has no holds to convert.
        assert!(cleanup_holds(&db, budget())?.is_empty());
        drop(db);
        assert!(
            Database::migrate_games(&path)
                .unwrap_err()
                .to_string()
                .contains("interrupted")
        );
        assert!(Database::init(&path).is_err());
        let db = Database::open_for_migration(&path, Duration::from_secs(1))?;
        assert_eq!(Database::version(&db)?, INCOMPLETE);
        assert_eq!(
            db.query_row("SELECT ply FROM puzzle_cleanup_progress", [], |r| r
                .get::<_, i64>(0))?,
            249
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM archived_game_puzzle_membership",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            249
        );
        db.execute_batch("DROP TRIGGER interrupt_second_batch")?;
        drop(db);
        Database::migrate_empty_or_current(&path)?;
        Database::migrate_games(&path)?;
        let db = Database::init(&path)?;
        for table in ["game_puzzle_collection", "game_puzzle_study_occurrences"] {
            let rows = db
                .prepare(&format!("SELECT game,ply FROM {table} ORDER BY game,ply"))?
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(
                rows,
                vec![("a".into(), 249), ("a".into(), 252), ("b".into(), 8)]
            );
        }
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM archived_game_puzzle_membership",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            251
        );
        assert!(
            db.prepare("SELECT found FROM game_puzzle_collection")
                .is_err()
        );
        assert!(
            db.execute(
                "INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,motif,mate)
             VALUES('a',500,'shared','1','2026-12-20','other distance',1)",
                []
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn bulk_conversion_requires_complete_receipts_and_preserves_individual_removals() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let mut db = Database::create(&dir.path().join("holds.sqlite"), CAPTURE_EXPIRY_SCHEMA)?;
        let dataset = crate::db::dataset(&db)?;
        let mut cohort = BTreeMap::new();
        for card in ["bulk", "individual", "corrected", "captured", "temporary"] {
            db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers,source_game_id,source_ply,retired,tactic_captured)
                VALUES(?1,'tactic','T','white','archived',?1,'[]','g',0,1,?1='captured')",[card])?;
            db.execute("INSERT INTO lichess_versions(puzzle,version,fen,moves) VALUES (?1,'1','archived','[]')",[card])?;
            db.execute(
                "INSERT INTO lichess_cards(puzzle,version,card) VALUES (?1,'1',?1)",
                [card],
            )?;
            db.execute("INSERT INTO study_card_holds VALUES (?1,CASE WHEN ?1='temporary' THEN '2026-12-26' END)",[card])?;
            let version = if card == "corrected" { "0" } else { "1" };
            let request = cleanup_request(&dataset, card, version);
            let command=serde_json::json!({"dataset":dataset,"request":request,
                "action":{"kind":"remove_tactic","target":{"card":card,"version":format!("puzzle:{version}")}}}).to_string();
            db.execute("INSERT INTO study_card_action_receipts VALUES(?1,?2,json_object('kind','removed'))",(&request,&command))?;
            if card == "individual" {
                let other = "cccccccc-cccc-5ccc-8ccc-cccccccccccc";
                db.execute("INSERT INTO study_card_action_receipts VALUES(?1,?2,json_object('kind','removed'))",
                    (other,command.replace(&request,other)))?;
            }
            cohort.insert(request, command);
        }
        let bytes = cohort
            .values()
            .map(|command| format!("{command}\n"))
            .collect::<String>();
        let digest = format!("{:x}", Sha256::digest(bytes.as_bytes()));
        assert!(verified_holds(&db, &dataset, cohort.len(), "invalid", budget()).is_err());
        assert!(verified_holds(&db, &dataset, cohort.len() + 1, &digest, budget()).is_err());
        let holds = verified_holds(&db, &dataset, cohort.len(), &digest, budget())?;
        assert!(verified_holds(&db, &dataset, cohort.len(), &digest, Instant::now()).is_err());
        assert!(release_holds(&mut db, &holds, Instant::now()).is_err());
        assert_eq!(
            db.query_row("SELECT count(*) FROM study_card_holds", [], |r| r
                .get::<_, usize>(0))?,
            5
        );
        release_holds(&mut db, &holds, budget())?;
        let coverage = db.query_row("SELECT coverage FROM daily_clock", [], |r| {
            r.get::<_, i64>(0)
        })?;
        release_holds(&mut db, &holds, budget())?;
        assert_eq!(
            db.query_row("SELECT coverage FROM daily_clock", [], |r| r
                .get::<_, i64>(0))?,
            coverage
        );
        assert_eq!(db.query_row("SELECT group_concat(card,',') FROM (SELECT card FROM study_card_holds ORDER BY card)",[],|r|r.get::<_,String>(0))?,
            "captured,corrected,individual,temporary");
        assert_eq!(
            db.query_row("SELECT count(*) FROM study_card_action_receipts", [], |r| r
                .get::<_, usize>(0))?,
            6
        );
        Ok(())
    }
}
