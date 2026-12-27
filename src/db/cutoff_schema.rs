//! Stopped predecessor layout construction and test fixture rewind only.
use crate::games;
use anyhow::Result;
use rusqlite::Connection;
const TABLES: &[(&str, &str)] = &[
    ("simple_game_tactic_work", "id"),
    ("capture_qualification", "ply"),
    ("capture_answer_recheck", "ply"),
    ("fork_findings", "ply"),
    ("fork_payoff_recheck", "ply"),
    ("line_tactic_findings", "id"),
    ("job_games", "job_id"),
];

pub(crate) fn install(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("../game_tactics_cutoff.sql"))?;
    let mut statement = db.prepare("SELECT id FROM games ORDER BY ordinal")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let game: String = row.get(0)?;
        if !crate::capture_publication::eligibility::eligible(games::archived_source_day(
            db, &game,
        )?) {
            db.execute(
                "INSERT INTO game_tactic_cutoff_exclusions(game_id) VALUES (?1)",
                [&game],
            )?;
        }
    }
    for &(table, _) in TABLES {
        let jobs = if table == "job_games" {
            "AND job_id IN (SELECT id FROM jobs WHERE tactic_detector IS NOT NULL)"
        } else {
            ""
        };
        db.execute(
            &format!(
                "UPDATE {table} SET cutoff_excluded=1 WHERE game_id IN
            (SELECT game_id FROM game_tactic_cutoff_exclusions) {jobs}"
            ),
            [],
        )?;
    }
    db.execute(
        "UPDATE game_puzzle_reuse_pending SET cutoff_excluded=1 WHERE work IN
        (SELECT id FROM simple_game_tactic_work WHERE cutoff_excluded=1)",
        [],
    )?;
    db.execute_batch(include_str!("../game_tactics_cutoff_indexes.sql"))?;
    db.execute_batch("UPDATE capture_status SET unresolved=(SELECT count(*) FROM capture_qualification
        WHERE outcome IS NULL AND cutoff_excluded=0), retrying=(SELECT count(*) FROM capture_qualification
        WHERE outcome IS NULL AND cutoff_excluded=0 AND last_error IS NOT NULL);
        UPDATE fork_status SET unresolved=(SELECT count(*) FROM fork_findings WHERE outcome IS NULL AND cutoff_excluded=0);
        UPDATE capture_answer_recheck_status SET unresolved=(SELECT count(*) FROM capture_answer_recheck WHERE outcome IS NULL AND cutoff_excluded=0);")?;
    Ok(())
}

/// Historical migration fixtures deliberately reconstruct a schema predating
/// the cutoff. Restore the actual earlier indexes/triggers as well as columns.
/// This helper never participates in migration or serving.
#[cfg(test)]
pub(crate) fn remove_fixture(db: &Connection) -> Result<()> {
    // Several historical fixture teardown helpers run together. Only rewind
    // this schema once, before any dependent tables are removed.
    let installed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='game_tactic_cutoff_exclusions')",
        [],
        |r| r.get(0),
    )?;
    if !installed {
        return Ok(());
    }
    let indexes = include_str!("../game_tactics_cutoff_indexes.sql");
    let prior: std::collections::BTreeSet<_> = indexes
        .lines()
        .filter_map(|line| {
            line.strip_prefix("DROP INDEX ")
                .map(|name| name.trim_end_matches(';'))
        })
        .collect();
    let mut restore = Vec::new();
    for line in indexes
        .lines()
        .filter(|line| line.starts_with("CREATE INDEX "))
    {
        let name = line.split_whitespace().nth(2).expect("fixture index name");
        db.execute_batch(&format!("DROP INDEX {name};"))?;
        if prior.contains(name) {
            restore.push(
                line.replace(" WHERE cutoff_excluded=0 AND ", " WHERE ")
                    .replace(" WHERE cutoff_excluded=0;", ";"),
            );
        }
    }
    db.execute_batch(
        "DROP INDEX IF EXISTS simple_status_review_ready;
        DROP INDEX IF EXISTS simple_status_review_continuation;
        DROP INDEX IF EXISTS simple_status_study_ready;
        DROP INDEX IF EXISTS simple_status_hidden_scope;
        DROP INDEX IF EXISTS simple_status_cutoff_game_work;
        DROP TABLE IF EXISTS qualification_repair;
        DROP INDEX IF EXISTS line_retire_pending;
        DROP TABLE IF EXISTS retired_material_game;
        DROP TRIGGER capture_qualification_cutoff_status;
        DROP TRIGGER fork_findings_cutoff_status;
        DROP TRIGGER capture_answer_recheck_cutoff_status;
        DROP TRIGGER capture_status_transition;
        DROP TRIGGER fork_status_transition;
        DROP TRIGGER capture_answer_recheck_done;
        DROP TABLE game_tactic_cutoff_retired_seals;
        DROP TABLE game_tactic_cutoff_repair;
        DROP TABLE game_tactic_cutoff_revision;
        DROP TABLE game_tactic_cutoff_exclusions;",
    )?;
    for &(table, _) in TABLES {
        db.execute_batch(&format!("ALTER TABLE {table} DROP COLUMN cutoff_excluded;"))?;
    }
    db.execute_batch("ALTER TABLE game_puzzle_reuse_pending DROP COLUMN cutoff_excluded;")?;
    for sql in restore {
        db.execute_batch(&sql)?;
    }
    let fork = include_str!("../fork_findings.sql");
    for (name, end) in [
        ("capture_status_transition", "CREATE TABLE fork_status"),
        ("fork_status_transition", "DROP INDEX jobs_visible_latest"),
    ] {
        let start = format!("CREATE TRIGGER {name}");
        let body = fork
            .split_once(&start)
            .expect("predecessor trigger")
            .1
            .split_once(end)
            .expect("trigger boundary")
            .0;
        db.execute_batch(&format!("{start}{body}"))?;
    }
    let name = "CREATE TRIGGER capture_answer_recheck_done";
    let body = include_str!("../capture_answer_recheck.sql")
        .split_once(name)
        .expect("predecessor trigger")
        .1;
    db.execute_batch(&format!("{name}{body}"))?;
    Ok(())
}
