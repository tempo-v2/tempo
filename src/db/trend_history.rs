//! Finite, stopped Games history conversion. The schema transaction owns all
//! writes. No release-time reader, worker or dashboard opens the archive.
mod retained;

use crate::{
    capture_publication::{eligibility, simplest},
    chess, full_line_store, game_mates, game_puzzles, games,
    scanner::{self, Detector, Observation, SHARED_MATERIAL_VERSION, SimpleFinding},
};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::{Chess, Position};
use rusqlite::{OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, io::Read, os::unix::fs::OpenOptionsExt, time::Instant};

fn check(deadline: Instant) -> Result<()> {
    ensure!(
        Instant::now() < deadline,
        "Tactical history conversion timed out"
    );
    Ok(())
}

// Schema 113 kept candidates, legal roots and scores together. Only the
// scores are reusable, never the predecessor's training/publication decisions.
struct Frame {
    finding: SimpleFinding,
    engine: String,
    scores: String,
    variations: Option<String>,
}

type Frames = BTreeMap<(String, usize), Frame>;

fn staged(tx: &Transaction<'_>, deadline: Instant) -> Result<Frames> {
    let Some(path) = tx.path().filter(|p| !p.is_empty()) else {
        return Ok(Frames::new());
    };
    let file = match std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(format!("{path}.trend-history"))
    {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Frames::new()),
        file => file?,
    };
    let mut bytes = Vec::new();
    const MAX_BYTES: u64 = (128 << 20) + 512;
    ensure!(
        file.metadata()?.is_file(),
        "Expected regular staged history file"
    );
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_BYTES as usize, "Oversize staged history");
    let at = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let (data, receipt) = bytes.split_at(at);
    let (dataset, count, digest): (String, usize, String) = serde_json::from_slice(receipt)?;
    ensure!(
        count <= 100_000
            && dataset == super::dataset(tx)?
            && digest == format!("{:x}", Sha256::digest(data)),
        "Staged tactical history mismatch"
    );
    let mut frames = Frames::new();
    for line in data.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        check(deadline)?;
        let (game, finding, engine, scores, variations): (
            String,
            SimpleFinding,
            String,
            String,
            Option<String>,
        ) = serde_json::from_slice(line)?;
        ensure!(
            frames.len() < count
                && frames
                    .insert(
                        (game, finding.ply),
                        Frame {
                            finding,
                            engine,
                            scores,
                            variations
                        }
                    )
                    .is_none(),
            "Invalid staged history address"
        );
    }
    ensure!(frames.len() == count, "Incomplete staged tactical history");
    Ok(frames)
}

/// Validate game, color, ply and legal played move against the archived
/// mainline. Corrupt or absent historical references are not evidence.
fn source(tx: &Transaction<'_>, game: &str, ply: usize) -> Result<Option<(Chess, String)>> {
    let (line, learner) = match games::book_game(tx, game) {
        Ok(game) => game,
        Err(e)
            if e.downcast_ref::<rusqlite::Error>().is_none()
                || matches!(
                    e.downcast_ref::<rusqlite::Error>(),
                    Some(rusqlite::Error::QueryReturnedNoRows)
                ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let mut board = chess::position(line.start())?;
    for (index, played) in line.moves().enumerate() {
        let Ok(movement) = chess::parse_move(&board, &played) else {
            return Ok(None);
        };
        if index == ply {
            return Ok((board.turn() == learner).then_some((board, played)));
        }
        board.play_unchecked(movement);
    }
    Ok(None)
}

/// A scoreless teaching link or a superseded outcome is not evidence. The
/// ordinary worker or the staged recheck may replace it; only a gap with
/// no eligible work marks the game permanently incomplete.
fn defer_material(tx: &Transaction<'_>, game: &str, ply: usize) -> Result<()> {
    if tx.prepare("SELECT 1 FROM simple_game_tactic_work
        WHERE game_id=?1 AND ply=?2 AND revision=?3 AND cutoff_excluded=0 AND outcome IS NOT 'retired'")?
        .exists(params![game,ply,SHARED_MATERIAL_VERSION])?
        && !eligibility::material_excluded(tx,game)?
        && eligibility::eligible(games::archived_source_day(tx,game)?) {
        tx.execute("INSERT OR IGNORE INTO trend_wait(game,ply) VALUES(?1,?2)",params![game,ply])?;
    } else {
        games::trends::incomplete(tx,game)?;
    }
    Ok(())
}

// Some revision-one reviews saved a display title in place of a motif.
// The verified result can classify an already proven miss only at the exact
// Games occurrence and version. Its title and practice status are irrelevant.
fn retained_family(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    board: &Chess,
    played: &str,
    solution: &str,
) -> Result<&'static str> {
    let proof: Option<(String, String, String)> = tx
        .query_row(
            "SELECT e.puzzle,e.version,p.verified_motif
         FROM game_review_exercise e JOIN game_puzzle_collection p USING(game,ply,puzzle,version)
         WHERE e.game=?1 AND e.ply=?2 AND p.mate=0",
            params![game, ply],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((puzzle, version, verified)) = proof
        && !matches!(games::trends::family(&verified), "Unclassified" | "Mate")
        && let Some(exercise) = full_line_store::game_exercise(tx, &puzzle, &version)?
        && chess::position_key(&exercise.route().fen) == chess::position_key(&chess::fen(board))
        && exercise.route().moves.first().map(String::as_str) == Some(solution)
        && game_puzzles::missed(&exercise, played)
    {
        return Ok(games::trends::family(&verified));
    }
    Ok("Unclassified")
}

fn saved(tx: &Transaction<'_>, deadline: Instant) -> Result<()> {
    // Reprove exact mates, including the later "covered" chances which have
    // no lesson. A training demotion says nothing about the played move.
    let mut mates =
        tx.prepare("SELECT game_id,ply,position_id,distance FROM game_mate_findings")?;
    let mut rows = mates.query([])?;
    while let Some(row) = rows.next()? {
        check(deadline)?;
        let game: String = row.get(0)?;
        let ply = row.get(1)?;
        let Some((board, played)) = source(tx, &game, ply)? else {
            games::trends::incomplete(tx, &game)?;
            continue;
        };
        if chess::position_id(&board) != row.get::<_, String>(2)? {
            games::trends::incomplete(tx, &game)?;
            continue;
        }
        let Some(proof) = chess::mates::prove(&board, deadline)? else {
            games::trends::incomplete(tx, &game)?;
            continue;
        };
        if proof.distance != row.get::<_, u8>(3)? {
            games::trends::incomplete(tx, &game)?;
            continue;
        }
        let motif = if proof.distance == 1 {
            "Mate in 1"
        } else {
            "Mate in 2"
        };
        let verdict = if proof.accepts(&played) {
            (motif, "found", played.as_str())
        } else {
            (motif, "missed", proof.routes[0][0].as_str())
        };
        games::trends::record(tx, &game, ply, 100, &played, Some(verdict))?;
    }
    // A verified material review always saves both the best and chosen
    // scores. A mate-scored played move has no CP value. Scoreless exercise
    // links lack the comparison pair and cannot establish a miss.
    let mut misses = tx.prepare(
        "SELECT game_id,ply,revision,played,movement,motif,
         (best_cp IS NOT NULL AND CASE WHEN played_cp IS NULL
             THEN chosen_cp IS NOT NULL ELSE best_cp-played_cp>?1 END)
        FROM missed_game_tactics WHERE mate=0",
    )?;
    let mut rows = misses.query([crate::tactic_qualification::EQUIVALENT_CP])?;
    while let Some(row) = rows.next()? {
        check(deadline)?;
        let game: String = row.get(0)?;
        let ply = row.get(1)?;
        let revision: i64 = row.get(2)?;
        let Some((board, played)) = source(tx, &game, ply)? else {
            games::trends::incomplete(tx, &game)?;
            continue;
        };
        let solution: String = row.get(4)?;
        if game_mates::has_accepted_mate(tx, &game, ply)?
            || game_mates::has_material_mate(tx, &game, ply, &chess::fen(&board), &played)?
        {
            continue;
        }
        if games::missed_tactics::material_verdict_revision(tx, &game, ply)? > revision
            || row.get::<_, String>(3)? != played
            || solution == played
            || chess::parse_move(&board, &solution).is_err()
            || !row.get::<_, bool>(6)?
        {
            defer_material(tx, &game, ply)?;
            continue;
        }
        let mut motif = games::trends::family(&row.get::<_, String>(5)?);
        if revision == 1 && motif == "Unclassified" {
            motif = retained_family(tx, &game, ply, &board, &played, &solution)?;
        }
        games::trends::record(
            tx,
            &game,
            ply,
            revision,
            &played,
            Some((motif, "missed", &solution)),
        )?;
    }
    // One-time use of the pre-missed-only archive. Require the exact saved
    // exercise version, canonical start and an accepted branch for a success.
    let mut archived = tx.prepare(
        "SELECT game,ply,puzzle,version,verified_motif
        FROM archived_game_puzzle_membership WHERE found=1 AND mate=0",
    )?;
    let mut rows = archived.query([])?;
    while let Some(row) = rows.next()? {
        check(deadline)?;
        let game: String = row.get(0)?;
        let ply = row.get(1)?;
        let Some((board, played)) = source(tx, &game, ply)? else {
            games::trends::incomplete(tx, &game)?;
            continue;
        };
        if game_mates::has_accepted_mate(tx, &game, ply)?
            || game_mates::has_material_mate(tx, &game, ply, &chess::fen(&board), &played)?
            || tx
                .prepare("SELECT 1 FROM trend_fact WHERE game=?1 AND ply=?2")?
                .exists(params![game, ply])?
        {
            continue;
        }
        // This archive binds an accepted branch to the original occurrence,
        // but has no detector revision. A newer Games verdict, even an empty
        // one, supersedes its authority. Current work contributes a trend_wait
        // row until qualified, and missing work cannot establish coverage.
        let revision = games::missed_tactics::material_verdict_revision(tx, &game, ply)?;
        if revision > 1 {
            defer_material(tx, &game, ply)?;
            continue;
        }
        let Some(exercise) = full_line_store::game_exercise(
            tx,
            &row.get::<_, String>(2)?,
            &row.get::<_, String>(3)?,
        )?
        else {
            games::trends::incomplete(tx, &game)?;
            continue;
        };
        if chess::position_key(&exercise.route().fen) != chess::position_key(&chess::fen(&board))
            || game_puzzles::missed(&exercise, &played)
        {
            games::trends::incomplete(tx, &game)?;
            continue;
        }
        games::trends::record(
            tx,
            &game,
            ply,
            1,
            &played,
            Some((&row.get::<_, String>(4)?, "found", &played)),
        )?;
    }
    Ok(())
}

/// Resolve only completed current-detector addresses. Fresh and unfinished
/// reviews produce their own verdict, and earlier detectors cannot confer
/// completeness on this one. Ordinary receipts are never edited.
fn recheck(tx: &Transaction<'_>, mut frames: Frames, deadline: Instant) -> Result<()> {
    let version = SHARED_MATERIAL_VERSION;
    let mut statement = tx.prepare(
        "SELECT DISTINCT game_id FROM simple_game_tactic_work
       WHERE revision=?1 AND cutoff_excluded=0 AND (review_saved OR outcome IS NOT NULL)
       AND outcome IS NOT 'retired'",
    )?;
    let games = statement
        .query_map([version], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let scan = scanner::tactic_program(Detector::Simple, version)?;
    let (mut admitted, mut reused, mut searches) = (0, 0, 0);
    for game in games {
        check(deadline)?;
        if eligibility::material_excluded(tx, &game)?
            || !eligibility::eligible(games::archived_source_day(tx, &game)?)
        {
            continue;
        }
        let mut work = tx.prepare(
            "SELECT ply,position_id,played,fen,engine,scores,exchange_variations
            FROM simple_game_tactic_work w WHERE game_id=?1 AND revision=?2 AND cutoff_excluded=0
            AND (review_saved OR outcome IS NOT NULL) AND outcome IS NOT 'retired'
            AND NOT EXISTS (SELECT 1 FROM trend_fact f WHERE f.game=?1 AND f.ply=w.ply AND f.revision>=?2)")?;
        let mut rows = work.query(params![game, version])?;
        let mut needs = BTreeMap::new();
        while let Some(row) = rows.next()? {
            let ply: usize = row.get(0)?;
            let position: String = row.get(1)?;
            let played: String = row.get(2)?;
            let fen: String = row.get(3)?;
            if game_mates::has_material_mate(tx, &game, ply, &fen, &played)? {
                games::trends::record(tx, &game, ply, version, &played, None)?;
                continue;
            }
            let live = row
                .get::<_, Option<String>>(4)?
                .map(|engine| {
                    Ok::<_, rusqlite::Error>((
                        engine,
                        row.get::<_, String>(5)?,
                        row.get::<_, Option<String>>(6)?,
                    ))
                })
                .transpose()?;
            needs.insert(ply, (position, played, fen, live));
        }
        if needs.is_empty() {
            continue;
        }
        let (line, color) = games::book_game(tx, &game)?;
        let mut decisions = scanner::decisions(&line, color)?;
        decisions.retain(|d| needs.contains_key(&d.ply));
        scan(&decisions, deadline, &mut |observation| {
            check(deadline)?;
            let Observation::Simple(finding) = observation else {
                anyhow::bail!("Unexpected detector observation")
            };
            let (position, played, fen, live) = needs
                .remove(&finding.ply)
                .context("Unexpected recovery address")?;
            ensure!(
                position == finding.position && played == finding.played && fen == finding.fen,
                "Tactical recovery address mismatch"
            );
            let prior = frames.remove(&(game.clone(), finding.ply)).filter(|f| {
                f.finding.position == position
                    && f.finding.played == played
                    && f.finding.fen == fen
                    && f.finding.legal == finding.legal
            });
            let (added, roots) = simplest::stage_recheck(
                tx,
                &game,
                &finding,
                live.as_ref().map(|(engine, scores, variations)| {
                    (engine.as_str(), scores.as_str(), variations.as_deref())
                }),
                prior.as_ref().map(|f| {
                    (
                        f.engine.as_str(),
                        f.scores.as_str(),
                        f.variations.as_deref(),
                    )
                }),
            )?;
            admitted += added;
            reused += if roots == 0 { added } else { 0 };
            searches += roots;
            Ok(())
        })?;
        ensure!(needs.is_empty(), "Missing tactical recovery decision");
    }
    eprintln!(
        "Tactical history: {admitted} positions staged, {reused} score frames reused, {searches} root searches required"
    );
    Ok(())
}

pub(super) fn import(tx: &Transaction<'_>, deadline: Instant) -> Result<()> {
    check(deadline)?;
    let frames = staged(tx, deadline)?;
    saved(tx, deadline)?;
    retained::import(tx, deadline)?;
    recheck(tx, frames, deadline)?;
    check(deadline)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use std::time::Duration;

    fn archive(tx: &Transaction<'_>, fen: &str, moves: &str) -> Result<String> {
        let text = format!(
            "[White \"Learner\"]\n[Black \"Opponent\"]\n[Date \"2026.09.01\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n{moves} 1/2-1/2"
        );
        let game = games::archive_game(chess::parse_pgn(&text, false, 1)?.remove(0)?, "Learner")?;
        let games::Acceptance::Added(id) = games::accept_game(tx, &game)? else {
            anyhow::bail!("expected a new game")
        };
        Ok(id)
    }

    #[test]
    fn retained_observations_validate_learner_and_replay_without_training() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("before.sqlite3");
        let mut db = Database::init(&path)?;
        let tx = db.transaction()?;
        tx.pragma_update(None, "user_version", 118)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let game = archive(&tx, "4k3/8/3K4/2Q5/8/8/8/8 w - - 0 1", "1. Kc6 Kd8 2. Qf5")?;
        for (ply, outcome) in [(0, "published"), (2, "covered")] {
            let (board, _) = source(&tx, &game, ply)?.unwrap();
            let proof = chess::mates::prove(&board, deadline)?.unwrap();
            tx.execute(
                "INSERT INTO game_mate_findings VALUES(?1,?2,?3,?4,?5,NULL)",
                params![
                    game,
                    ply,
                    chess::position_id(&board),
                    proof.distance,
                    outcome
                ],
            )?;
        }
        let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
        let broken = archive(&tx, fen, "1. Kd2")?;
        games::trends::date(&tx, &broken, games::archived_source_day(&tx, &broken)?)?;
        tx.execute(
            "UPDATE trend_game SET mates=1,material=1,complete=1 WHERE game=?1",
            [&broken],
        )?;
        tx.execute(
            "INSERT INTO game_mate_findings VALUES(?1,0,'stale-position',1,'played',NULL)",
            [&broken],
        )?;
        let found = archive(&tx, fen, "1. Rxa5")?;
        let miss = archive(&tx, fen, "1. Ke2")?;
        let mate_scored = archive(&tx, fen, "1. Kf2")?;
        games::missed_tactics::publish(
            &tx,
            games::missed_tactics::Finding {
                game: &mate_scored,
                ply: 0,
                played: "e1f2",
                motif: "Hanging piece",
                continuation: &["a1a5".into()],
            },
            games::missed_tactics::Verdict::Material {
                revision: 1,
                scores: Some(games::missed_tactics::MaterialScores {
                    played: None,
                    chosen: 95,
                    best: 100,
                }),
            },
        )?;
        let superseded = archive(&tx, fen, "1. Rxa5 Kf7")?;
        games::trends::date(
            &tx,
            &superseded,
            games::archived_source_day(&tx, &superseded)?,
        )?;
        games::missed_tactics::accept_material_verdict(&tx, &found, 0, 1)?;
        games::missed_tactics::accept_material_verdict(&tx, &superseded, 0, 2)?;
        tx.execute("INSERT INTO lichess_versions(puzzle,version,fen,moves,branches)
            VALUES('game-puzzle:history','1',?1,'[\"a1a5\"]','[{\"moves\":[\"a1a5\"],\"endings\":[]}]')",[fen])?;
        for id in [&found, &miss, &superseded] {
            tx.execute("INSERT INTO archived_game_puzzle_membership(game,ply,puzzle,version,found,mate,motif,verified_motif)
                VALUES(?1,0,'game-puzzle:history','1',1,0,'irrelevant','Hanging piece')",[id])?;
        }
        tx.execute("INSERT INTO missed_game_tactics(game_id,ply,revision,mate,played,movement,motif,continuation,played_cp,best_cp)
            VALUES(?1,0,2,0,'e1e2','a1a5','Hanging piece','[\"a1a5\"]',69,100)",[&miss])?;
        let renamed = archive(&tx, fen, "1. Kd1")?;
        let stale = archive(&tx, fen, "1. Kf1")?;
        for (id, played, title, version) in [
            (&renamed, "e1d1", "An arbitrary title", "1"),
            (&stale, "e1f1", "Missed capture · move 1", "2"),
        ] {
            tx.execute("INSERT INTO missed_game_tactics(game_id,ply,revision,mate,played,movement,motif,continuation,played_cp,best_cp)
                VALUES(?1,0,1,0,?2,'a1a5',?3,'[\"a1a5\"]',69,100)",params![id,played,title])?;
            games::missed_tactics::attach_exercise(
                &tx,
                id,
                0,
                "game-puzzle:history",
                version,
                None,
            )?;
        }
        games::missed_tactics::attach_exercise(&tx, &miss, 0, "game-puzzle:history", "1", None)?;
        for (id, verified) in [
            (&renamed, "Hanging piece"),
            (&stale, "Hanging piece"),
            (&miss, "Pin"),
        ] {
            tx.execute("INSERT INTO game_puzzle_collection(game,ply,puzzle,version,played_day,motif,mate,verified_motif)
                VALUES(?1,0,'game-puzzle:history','1','2026-09-01','Different title',0,?2)",params![id,verified])?;
        }
        // Explicitly deny reads/writes to training during the conversion.
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let guard = |ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read {
                table_name: "game_review_exercise" | "game_puzzle_collection",
                column_name: "game" | "ply" | "puzzle" | "version",
            }
            | AuthAction::Read {
                table_name: "game_puzzle_collection",
                column_name: "verified_motif" | "mate",
            } => Authorization::Allow,
            AuthAction::Read {
                table_name: "fork_findings" | "line_tactic_findings",
                column_name:
                    "game_id" | "ply" | "detector" | "detector_version" | "position_id" | "played_move"
                    | "fen" | "roots" | "outcome" | "verified_move" | "learner_mate",
            }
            | AuthAction::Read {
                table_name: "fork_findings",
                column_name: "evidence",
            }
            | AuthAction::Read {
                table_name: "fork_payoff_recheck",
                column_name: "game_id" | "ply" | "learner_mate",
            }
            | AuthAction::Read {
                table_name: "capture_answer_recheck",
                column_name: "game_id" | "ply" | "outcome",
            }
            | AuthAction::Read {
                table_name: "capture_qualification",
                column_name:
                    "game_id" | "ply" | "detector_version" | "policy_version" | "outcome" | "evidence"
                    | "accepted_answers",
            }
            | AuthAction::Read {
                table_name: "archived_capture_positions" | "missed_captures",
                column_name: "game_id" | "ply" | "detector_version" | "fen",
            }
            | AuthAction::Read {
                table_name: "missed_captures",
                column_name: "position_id" | "played_move" | "captures",
            }
            | AuthAction::Read {
                table_name: "archived_review_only_game_tactics",
                column_name:
                    "game_id" | "ply" | "revision" | "mate" | "played" | "movement" | "motif"
                    | "continuation" | "played_cp" | "chosen_cp" | "best_cp",
            } => Authorization::Allow,
            AuthAction::Read { table_name, .. }
                if !matches!(
                    table_name,
                    "metadata"
                        | "games"
                        | "game_mate_findings"
                        | "game_material_mate_facts"
                        | "game_material_review_verdicts"
                        | "missed_game_tactics"
                        | "archived_game_puzzle_membership"
                        | "lichess_versions"
                        | "simple_game_tactic_work"
                        | "sqlite_master"
                        | "sqlite_schema"
                        | "trend_game"
                        | "trend_fact"
                        | "trend_head"
                        | "trend_daily"
                        | "trend_coverage"
                        | "trend_redate"
                        | "trend_wait"
                ) =>
            {
                Authorization::Deny
            }
            AuthAction::Insert { table_name }
            | AuthAction::Update { table_name, .. }
            | AuthAction::Delete { table_name }
                if !table_name.starts_with("trend_") =>
            {
                Authorization::Deny
            }
            _ => Authorization::Allow,
        };
        tx.execute_batch("CREATE TEMP VIEW game_mate_findings AS SELECT id AS game_id,0 AS ply,id AS position_id,1 AS distance FROM cards")?;
        tx.flush_prepared_statement_cache();
        tx.authorizer(Some(guard));
        assert!(
            tx.prepare("SELECT motif FROM game_puzzle_collection")
                .is_err()
        );
        assert!(
            tx.prepare("SELECT material_gain FROM game_review_exercise")
                .is_err()
        );
        assert!(tx.prepare("SELECT card FROM fork_payoff_recheck").is_err());
        assert!(
            tx.prepare("SELECT last_error FROM line_tactic_findings")
                .is_err()
        );
        let error = import(&tx, deadline).expect_err("No training reads allowed");
        assert!(error.to_string().contains("cards"), "{error:#}");
        tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        tx.execute_batch("DROP VIEW temp.game_mate_findings")?;
        tx.flush_prepared_statement_cache();
        tx.authorizer(Some(guard));
        import(&tx, deadline)?;
        assert!(
            tx.prepare("SELECT 1 FROM trend_game WHERE game=?1 AND failed=1 AND complete=0")?
                .exists([&broken])?
        );
        assert!(
            !tx.prepare("SELECT 1 FROM trend_fact WHERE game=?1")?
                .exists([&superseded])?
        );
        assert!(
            tx.prepare("SELECT 1 FROM trend_game WHERE game=?1 AND failed=1 AND complete=0")?
                .exists([&superseded])?
        );
        let writes = tx.total_changes();
        import(&tx, deadline)?;
        assert_eq!(writes, tx.total_changes());
        assert_eq!(
            tx.query_row(
                "SELECT count(*),sum(first),sum(outcome='found') FROM trend_fact",
                [],
                |r| Ok((
                    r.get::<_, usize>(0)?,
                    r.get::<_, usize>(1)?,
                    r.get::<_, usize>(2)?
                ))
            )?,
            (7, 6, 1)
        );
        for (id, motif) in [
            (&renamed, "Hanging piece"),
            (&stale, "Unclassified"),
            (&miss, "Hanging piece"),
        ] {
            assert!(
                tx.prepare(
                    "SELECT 1 FROM trend_fact WHERE game=?1 AND outcome='missed' AND motif=?2"
                )?
                .exists(params![id, motif])?
            );
        }
        assert!(
            tx.prepare(
                "SELECT 1 FROM trend_fact WHERE game=?1 AND outcome='missed'
            AND revision=1 AND motif='Hanging piece' AND solution='a1a5'"
            )?
            .exists([&mate_scored])?
        );
        assert!(tx.prepare(
            "SELECT 1 FROM trend_fact WHERE game=?1 AND outcome='found' AND motif='Hanging piece'")?.exists([&found])?);
        assert!(
            tx.prepare(
                "SELECT 1 FROM trend_fact WHERE game=?1 AND outcome='missed' AND revision=2"
            )?
            .exists([&miss])?
        );
        let sidecar = dir.path().join("before.sqlite3.trend-history");
        std::fs::write(&sidecar, br#"["wrong-dataset",0,"bad-digest"]"#)?;
        assert!(import(&tx, deadline).is_err());
        assert_eq!(writes, tx.total_changes());
        Ok(())
    }

    #[test]
    fn retained_verdicts_require_proven_payoff_and_current_authority() -> Result<()> {
        use crate::tactic_qualification::{DEPTH, Evidence, Root, Score};
        fn scores(board: &Chess, best: &str) -> Result<String> {
            let mut moves = chess::legal(board);
            moves.sort_by_key(|m| m != best);
            Ok(serde_json::to_string(&Evidence::Evaluated {
                engine: "fixture".into(),
                depth: DEPTH,
                lines: moves
                    .into_iter()
                    .map(|first_move| Root {
                        score: Score::Centipawns {
                            white: if first_move == best { 31 } else { 0 },
                        },
                        first_move,
                    })
                    .collect(),
            })?)
        }
        let dir = tempfile::tempdir()?;
        let mut db = Database::init(&dir.path().join("retained.db"))?;
        let tx = db.transaction()?;
        tx.pragma_update(None, "user_version", 118)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let fork = "8/p7/8/1Nn2r2/8/5k2/8/6K1 w - - 0 1";
        let id = archive(&tx, fork, "1. Nd4+")?;
        let board = chess::position(fork)?;
        tx.execute("INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots,outcome,evidence,verified_move)
            VALUES(?1,0,1,?2,'b5d4',?3,?4,'played_best',?5,'b5d4')",
            params![id,chess::position_id(&board),fork,serde_json::to_string(&chess::forks::roots(&board,deadline)?)?,scores(&board,"b5d4")?])?;
        games::publish_fork_review(&tx, &id, 0, chess::forks::ForkPiece::Knight, "b5d4")?;
        tx.execute(
            "INSERT INTO retired_material_game(game_id) VALUES(?1)",
            [&id],
        )?;

        let skewer = "4q3/8/8/4k3/8/8/8/R6K w - - 0 1";
        let line = archive(&tx, skewer, "1. Re1+")?;
        let newer = archive(&tx, skewer, "1. Re1+ Kd6")?;
        let veto = archive(&tx, skewer, "1. Re1+ Kf6")?;
        let geometry = "k7/8/8/3r4/8/8/N5B1/R6K w - - 0 1";
        let no_payoff = archive(&tx, geometry, "1. Nb4+")?;
        for (game, fen, best, detector, family) in [
            (
                &line,
                skewer,
                "a1e1",
                "skewer",
                chess::line_tactics::Family::Skewer,
            ),
            (
                &newer,
                skewer,
                "a1e1",
                "skewer",
                chess::line_tactics::Family::Skewer,
            ),
            (
                &veto,
                skewer,
                "a1e1",
                "skewer",
                chess::line_tactics::Family::Skewer,
            ),
            (
                &no_payoff,
                geometry,
                "a2b4",
                "discovery",
                chess::line_tactics::Family::Discovery,
            ),
        ] {
            let board = chess::position(fen)?;
            let roots = chess::line_tactics::roots(&board, family, deadline)?;
            assert!(roots.iter().any(|r| r.movement == best));
            tx.execute("INSERT INTO line_tactic_findings(game_id,ply,detector,detector_version,position_id,played_move,fen,roots,outcome,verified_move)
                VALUES(?1,0,?2,1,?3,?4,?5,?6,'played_best',?4)",
                params![game,detector,chess::position_id(&board),best,fen,serde_json::to_string(&roots)?])?;
        }
        games::missed_tactics::accept_material_verdict(&tx, &newer, 0, 1)?;
        game_mates::accept_material_mate(&tx, &veto, 0, skewer, "a1e1")?;
        let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
        let capture = archive(&tx, fen, "1. Ke2")?;
        let board = chess::position(fen)?;
        tx.execute("INSERT INTO missed_captures(game_id,ply,position_id,played_move,captures,fen,detector_version)
            VALUES(?1,0,?2,'e1e2','[\"a1a5\"]',?3,1)",params![capture,chess::position_id(&board),fen])?;
        tx.execute(
            "UPDATE capture_qualification SET outcome='kept', evidence=?2 WHERE game_id=?1",
            params![capture, scores(&board, "a1a5")?],
        )?;
        let archived = archive(&tx, fen, "1. Kd2")?;
        games::missed_tactics::accept_material_verdict(&tx, &archived, 0, 1)?;
        tx.execute("INSERT INTO archived_review_only_game_tactics(game_id,ply,revision,mate,played,movement,motif,continuation,played_cp,chosen_cp,best_cp)
            VALUES(?1,0,1,0,'e1d2','a1a5','Hanging piece','[\"a1a5\"]',69,95,100)",[&archived])?;
        import(&tx, deadline)?;
        let before = tx.total_changes();
        import(&tx, deadline)?;
        assert_eq!(before, tx.total_changes());
        for (game, motif, outcome, revision) in [
            (&id, "Fork", "found", 0),
            (&line, "Skewer", "found", 0),
            (&capture, "Hanging piece", "missed", 0),
            (&archived, "Hanging piece", "missed", 1),
        ] {
            assert!(tx.prepare("SELECT 1 FROM trend_fact WHERE game=?1 AND motif=?2 AND outcome=?3 AND revision=?4")?
                .exists(params![game,motif,outcome,revision])?, "{motif} {outcome} {revision}");
        }
        for game in [&newer, &veto, &no_payoff] {
            assert!(
                !tx.prepare("SELECT 1 FROM trend_fact WHERE game=?1 AND first=1")?
                    .exists([game])?
            );
        }
        assert!(
            !tx.prepare("SELECT 1 FROM trend_recheck_stage")?
                .exists([])?
        );
        assert!(
            !tx.prepare("SELECT 1 FROM game_puzzle_collection")?
                .exists([])?
        );
        Ok(())
    }

    #[test]
    fn incomplete_live_frame_uses_matching_archive_without_reopening_work() -> Result<()> {
        use crate::tactic_qualification::{Root, Score};
        let dir = tempfile::tempdir()?;
        let mut db = Database::init(&dir.path().join("replay.sqlite3"))?;
        let tx = db.transaction()?;
        tx.pragma_update(None, "user_version", 118)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
        let id = archive(&tx, fen, "1. Ke2")?;
        games::trends::date(&tx, &id, games::archived_source_day(&tx, &id)?)?;
        // A historical non-member exercise was projected as a scoreless
        // review even when the played move was within the equivalent margin.
        let margin = archive(&tx, fen, "1. Kd2")?;
        games::trends::date(&tx, &margin, games::archived_source_day(&tx, &margin)?)?;
        let incomplete = archive(&tx, fen, "1. Kd1")?;
        games::trends::date(
            &tx,
            &incomplete,
            games::archived_source_day(&tx, &incomplete)?,
        )?;
        tx.execute("INSERT INTO missed_game_tactics(game_id,ply,revision,mate,played,movement,motif,continuation,played_cp,best_cp,chosen_cp)
            VALUES(?1,0,1,0,'e1e2','a1a5','Hanging piece','[\"a1a5\"]',NULL,NULL,NULL),
                  (?2,0,1,0,'e1d2','a1a5','Hanging piece','[\"a1a5\"]',70,100,95),
                  (?3,0,1,0,'e1d1','a1a5','Hanging piece','[\"a1a5\"]',NULL,100,NULL)",params![id,margin,incomplete])?;
        let (line, color) = games::book_game(&tx, &id)?;
        let mut sidecar = vec![];
        scanner::tactic_program(Detector::Simple, 2)?(
            &scanner::decisions(&line, color)?,
            deadline,
            &mut |item| {
                let Observation::Simple(finding) = item else {
                    anyhow::bail!("missing material candidate")
                };
                simplest::record(&tx, 2, &id, &finding, true)?;
                let scores = serde_json::to_string(
                    &finding
                        .legal
                        .iter()
                        .map(|m| Root {
                            first_move: m.clone(),
                            score: Score::Centipawns { white: 1 },
                        })
                        .collect::<Vec<_>>(),
                )?;
                serde_json::to_writer(
                    &mut sidecar,
                    &(&id, &finding, "archive", scores, None::<String>),
                )?;
                sidecar.push(b'\n');
                Ok(())
            },
        )?;
        let hash = format!("{:x}", Sha256::digest(&sidecar));
        serde_json::to_writer(&mut sidecar, &(crate::db::dataset(&tx)?, 1, hash))?;
        std::fs::write(dir.path().join("replay.sqlite3.trend-history"), sidecar)?;
        tx.execute(
            "UPDATE simple_game_tactic_work SET engine='incomplete',review_saved=1,outcome='kept'
           WHERE game_id=?1",
            [&id],
        )?;
        import(&tx, deadline)?;
        import(&tx, deadline)?;
        assert!(!tx.prepare("SELECT 1 FROM trend_fact")?.exists([])?);
        assert!(
            tx.prepare(
                "SELECT 1 FROM trend_game JOIN trend_wait USING(game)
            WHERE game=?1 AND failed=0 AND complete=0 AND ply=0"
            )?
            .exists([&id])?
        );
        for game in [&margin, &incomplete] {
            assert!(
                tx.prepare("SELECT 1 FROM trend_game WHERE game=?1 AND failed=1 AND complete=0")?
                    .exists([game])?
            );
        }
        assert!(
            tx.prepare(
                "SELECT 1 FROM trend_recheck_stage WHERE game=?1 AND ply=0 AND engine='archive'
            AND cursor=json_array_length(legal) AND cursor>0"
            )?
            .exists([&id])?
        );
        assert_eq!(
            tx.query_row("SELECT count(*) FROM simple_game_tactic_work", [], |row| {
                row.get::<_, usize>(0)
            })?,
            1
        );
        assert!(
            tx.prepare(
                "SELECT 1 FROM simple_game_tactic_work WHERE game_id=?1 AND engine='incomplete'
            AND revision=2 AND outcome='kept' AND scores='[]'"
            )?
            .exists([&id])?
        );
        Ok(())
    }
}
