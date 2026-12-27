//! Stopped schema-118 conversion. Only finite migration reads legacy receipts.
use super::*;
use crate::games;

pub(super) fn check(db: &Connection) -> Result<()> {
    db.prepare(
        "SELECT game,ply,revision,played,motif,outcome,solution,first,day FROM main.trend_fact",
    )?;
    db.prepare("SELECT game,ply,position_id,played,fen,candidates,legal,engine,scores,exchange_variations,cursor FROM main.trend_recheck_stage")?;
    db.prepare("SELECT day,motif,found,missed,equivalent FROM main.trend_daily")?;
    db.prepare("SELECT game,day,complete,failed FROM main.trend_game")?;
    ensure!(
        db.query_row(
            "SELECT count(*) FROM main.sqlite_schema WHERE type='trigger' AND name IN
        ('trend_add','trend_remove','trend_game_added','trend_game_changed','trend_date_dirty','trend_date_ready','trend_repair_dirty','trend_repair_ready')",
            [],
            |r| r.get::<_, usize>(0)
        )? == 8,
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
    tx.execute_batch("
      UPDATE trend_game SET mates=1 WHERE game IN (
        SELECT g.game_id FROM job_games g JOIN jobs j ON j.id=g.job_id
        WHERE g.scanned AND NOT g.cutoff_excluded AND j.detector_version=2 AND j.operation IN ('mate_all','mate_new'));
      UPDATE trend_game SET material=1 WHERE game IN (
        SELECT g.game_id FROM job_games g JOIN jobs j ON j.id=g.job_id
        WHERE g.scanned AND NOT g.cutoff_excluded AND j.detector_version=2 AND j.operation IN ('simple_tactics_all','simple_tactics_new'));
      INSERT OR IGNORE INTO trend_wait SELECT w.game_id,w.ply FROM simple_game_tactic_work w
        WHERE w.revision=2 AND w.cutoff_excluded=0 AND NOT EXISTS
          (SELECT 1 FROM trend_fact f WHERE f.game=w.game_id AND f.ply=w.ply AND f.revision>=2);
      UPDATE trend_game SET complete=1 WHERE material AND mates AND NOT failed
        AND game NOT IN (SELECT game_id FROM retired_material_game)
        AND NOT EXISTS(SELECT 1 FROM trend_wait w WHERE w.game=trend_game.game);")?;
    check(&tx)?;
    tx.pragma_update(None, "user_version", SCHEMA)?;
    tx.commit()?;
    Ok(())
}
