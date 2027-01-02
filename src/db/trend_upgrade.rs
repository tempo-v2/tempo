//! Stopped schema-118 conversion. Only finite migration reads legacy receipts.
use super::*;
use crate::games;

pub(super) fn install_repair_receipts(db: &Connection) -> Result<()> {
    // NULL identifies an older loss whose scan inputs were never retained.
    db.execute_batch("ALTER TABLE trend_repair ADD COLUMN scan TEXT
        CHECK(scan IS NULL OR octet_length(scan)<=5120)")?;
    Ok(())
}

pub(super) fn check(db: &Connection) -> Result<()> {
    db.prepare("SELECT game,scan FROM main.trend_repair")?;
    // The required name alone does not prove the coverage or revision effect.
    let mut trigger = db.prepare("SELECT sql FROM main.sqlite_schema WHERE type='trigger' AND name=?1")?;
    let mut checked = 0;
    for definition in games::trends::INSTALL.split("CREATE TRIGGER IF NOT EXISTS ").skip(1) {
        let name = definition.split_whitespace().next().unwrap();
        let (body, _) = definition.split_once("END;").expect("owned trigger terminator");
        let sql: String = trigger.query_row([name], |r| r.get(0))?;
        ensure!(layout_tokens(&sql) == layout_tokens(&format!("CREATE TRIGGER {body}END")),
            "Unexpected tactical projection trigger {name}");
        checked += 1;
    }
    ensure!(checked == 8, "Incomplete tactical trigger definitions");
    db.prepare(
        "SELECT game,ply,revision,played,motif,outcome,solution,first,day FROM main.trend_fact",
    )?;
    db.prepare("SELECT game,ply,position_id,played,fen,candidates,legal,engine,scores,exchange_variations,cursor,exchange_progress FROM main.trend_recheck_stage")?;
    db.prepare("SELECT game,ply,revision,played,motif,outcome,solution FROM main.trend_pending")?;
    db.prepare("SELECT day,motif,found,missed,equivalent FROM main.trend_daily")?;
    db.prepare("SELECT game,day,complete,failed FROM main.trend_game")?;
    ensure!(
        db.query_row(
            "SELECT count(*)=8 AND NOT EXISTS(
                SELECT 1 FROM main.sqlite_schema WHERE type='trigger' AND name IN
                ('trend_repair_dirty','trend_pending_dirty'))
            FROM main.sqlite_schema WHERE type='trigger' AND name IN
            ('trend_add','trend_remove','trend_game_added','trend_game_changed',
             'trend_date_dirty','trend_date_ready','trend_repair_ready','trend_pending_ready')",
            [],
            |r| r.get::<_, bool>(0)
        )?,
        "Incomplete tactical projections"
    );
    Ok(())
}

pub(super) fn upgrade(db: &mut Connection) -> Result<()> {
    let until = Instant::now() + Duration::from_secs(120);
    db.progress_handler(32768, Some(move || Instant::now() >= until));
    let result = install(db, until);
    db.progress_handler(0, None::<fn() -> bool>);
    result
}
fn install(db: &mut Connection, until: Instant) -> Result<()> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    ensure!(Database::version(&tx)? == DAILY_ENCOUNTER_SCHEMA);
    check_daily_encounter(&tx)?;
    tx.execute_batch(games::trends::INSTALL)?;
    tx.execute_batch(crate::capture_publication::simplest::RECHECK_INSTALL)?;
    {
        let mut games = tx.prepare("SELECT id FROM games")?;
        let mut rows = games.query([])?;
        while let Some(row) = rows.next()? {
            ensure!(
                Instant::now() < until,
                "Tactical history migration timed out"
            );
            let id: String = row.get(0)?;
            games::trends::date(&tx, &id, games::archived_source_day(&tx, &id)?)?;
        }
    }
    super::trend_history::import(&tx, until)?;
    // Only successful current scans establish coverage. A completed scan may
    // still have unfinished decisions, including compacted score receipts.
    {
        let mut scans = tx.prepare(
            "SELECT j.operation,j.detector_version,g.game_id
            FROM jobs j JOIN job_games g ON j.id=g.job_id
            WHERE j.detector_version IS NOT NULL AND g.scanned AND NOT g.cutoff_excluded",
        )?;
        let mut rows = scans.query([])?;
        let mut mark = tx.prepare(
            "UPDATE trend_game SET mates=mates OR ?2,material=material OR NOT ?2 WHERE game=?1",
        )?;
        while let Some(row) = rows.next()? {
            let operation: String = row.get(0)?;
            if let Some((detector, _)) = crate::job_store::scan_detector(&operation)
                && let Some(mates) = crate::game_pipeline::trend_lane(detector, row.get(1)?)
            {
                mark.execute((row.get::<_, String>(2)?, mates))?;
            }
        }
    }
    tx.execute_batch(
        "
      INSERT OR IGNORE INTO trend_wait SELECT w.game_id,w.ply FROM simple_game_tactic_work w
        WHERE w.revision=2 AND w.cutoff_excluded=0 AND NOT EXISTS
          (SELECT 1 FROM trend_fact f WHERE f.game=w.game_id AND f.ply=w.ply AND f.revision>=2);
      UPDATE trend_game SET complete=1 WHERE material AND mates AND NOT failed
        AND game NOT IN (SELECT game_id FROM retired_material_game)
        AND NOT EXISTS(SELECT 1 FROM trend_wait w WHERE w.game=trend_game.game);",
    )?;
    super::install_schema_127(&tx)?;
    super::pgn_schema::install(&tx)?;
    check(&tx)?;
    super::install_review_layout(&tx)?;
    super::install_defaults_layout(&tx)?;
    super::install_impact_layout(&tx)?;
    super::install_exchange_layout(&tx)?;
    tx.execute_batch(super::DRILL_LAYOUT)?;
    super::install_practice_layout(&tx)?;
    crate::db::random_index::install(&tx)?;
    tx.pragma_update(None, "user_version", SCHEMA)?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retained_and_fresh_scans_share_coverage_authority() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("previous.sqlite3");
        let mut db = Database::create(&file, DAILY_ENCOUNTER_SCHEMA)?;
        for (game, version, mate, material) in [
            ("current", 2, "mate_new", "simple_tactics_new"),
            (
                "retained",
                2,
                "collection_mate_all",
                "collection_material_all",
            ),
            (
                "recent",
                2,
                "collection_mate_live",
                "collection_material_live",
            ),
            ("older", 1, "collection_mate_all", "collection_material_all"),
        ] {
            games::test_puzzle_game(&db, game, Some("2026.09.11"))?;
            for operation in [mate, material] {
                db.execute("INSERT INTO jobs(provider,username,operation,status,detector_version) VALUES('archive','',?1,'done',?2)",(operation,version))?;
                db.execute(
                    "INSERT INTO job_games(job_id,game_id,scanned) VALUES(?1,?2,1)",
                    (db.last_insert_rowid(), game),
                )?;
            }
        }
        upgrade(&mut db)?;
        let (games, complete): (usize, usize) = db.query_row(
            "SELECT games,complete FROM trend_coverage WHERE day='2026-09-11'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!((games, complete), (4, 3));
        assert_eq!(
            db.query_row("SELECT game FROM trend_game WHERE complete=0", [], |r| {
                r.get::<_, String>(0)
            })?,
            "older"
        );
        Ok(())
    }
}
