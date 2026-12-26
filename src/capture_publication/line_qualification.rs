use super::{Candidate, FindingKind, Work};
use crate::{
    chess::{self, line_tactics},
    db::{self, TACTIC_DETECTOR_SCHEMA},
    scanner::LineFinding,
    tactic_qualification,
    tactic_worker_protocol::Failure,
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

pub(crate) fn record(
    tx: &Transaction<'_>,
    detector: &str,
    version: i64,
    game: &str,
    finding: &LineFinding,
) -> Result<usize> {
    if crate::capture_publication::eligibility::material_excluded(tx, game)? {
        return Ok(0);
    }
    Ok(tx.execute(
        "INSERT INTO line_tactic_findings
           (game_id,ply,detector,detector_version,position_id,played_move,fen,roots)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
         ON CONFLICT(game_id,ply,detector,detector_version) DO NOTHING",
        params![
            game,
            finding.ply,
            detector,
            version,
            finding.position,
            finding.played,
            finding.fen,
            serde_json::to_string(&finding.roots)?,
        ],
    )?)
}

pub(super) type ReadyFinding = ((i64, String, usize), FindingKind);

pub(super) fn head(db: &Connection, now: i64) -> Result<Option<ReadyFinding>> {
    if db::Database::version(db)? < TACTIC_DETECTOR_SCHEMA {
        return Ok(None);
    }
    let head: Option<((i64,String,usize),FindingKind)> = db
        .query_row(
            &crate::capture_publication::eligibility::query(db, "SELECT retry_at,game_id,ply,id FROM line_tactic_findings
         WHERE cutoff_excluded=0 AND outcome IS NULL AND retry_at<=?1 ORDER BY retry_at,game_id,ply,id LIMIT 1")?,
            [now],
            |row| {
                Ok((
                    (row.get(0)?, row.get(1)?, row.get(2)?),
                    FindingKind::Line(row.get(3)?),
                ))
            },
        )
        .optional()?;
    if let Some(((_,game,_),_)) = &head && crate::capture_publication::eligibility::material_excluded(db, game)? {
        return Ok(None);
    }
    Ok(head)
}

pub(super) fn candidate(db: &Connection, id: i64) -> Result<Option<Candidate>> {
    if db::Database::version(db)? < TACTIC_DETECTOR_SCHEMA {
        return Ok(None);
    }
    let row = db
        .query_row(
            "SELECT game_id,ply,detector,detector_version,position_id,played_move,fen,roots,outcome
         FROM line_tactic_findings WHERE id=?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, usize>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, Option<String>>(8)?,
                ))
            },
        )
        .optional()?;
    let Some((game, ply, detector, revision, position, played, fen, encoded, result)) = row else {
        return Ok(None);
    };
    let line_roots: Vec<line_tactics::Root> = serde_json::from_str(&encoded)?;
    let mut roots: Vec<_> = line_roots
        .iter()
        .map(|root| root.movement.clone())
        .collect();
    roots.sort_unstable();
    roots.dedup();
    let token = chess::id(&[
        &db::dataset(db)?,
        "game-line-qualification-1",
        &id.to_string(),
        &game,
        &ply.to_string(),
        &detector,
        &revision.to_string(),
        &position,
        &played,
        &fen,
        &encoded,
    ]);
    Ok(Some(Candidate {
        work: Work {
            kind: FindingKind::Line(id),
            game,
            ply,
            token,
            fen,
            depth: tactic_qualification::DEPTH,
        },
        position,
        played,
        roots,
        forks: Vec::new(),
        line_roots,
        result,
        retained_root: None,
        recheck: false,
        capture_answer_recheck: false,
        awaiting_mate: false,
    }))
}

pub(super) fn retry(tx: &Transaction<'_>, id: i64, error: Failure, now: i64) -> Result<()> {
    tx.execute(
        "UPDATE line_tactic_findings SET retry_at=?2+min(3600,60*(1<<min(failures,6))),
                failures=failures+1,last_error=?3
         WHERE id=?1 AND outcome IS NULL AND retry_at<=?2",
        params![id, now, serde_json::to_value(error)?.as_str()],
    )?;
    Ok(())
}

pub(super) fn reports_mate_at(
    db: &Connection, game: &str, ply: usize, position: &str, played: &str, fen: &str,
) -> Result<bool> {
    if db::Database::version(db)? < TACTIC_DETECTOR_SCHEMA {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM line_tactic_findings
         WHERE game_id=?1 AND ply=?2 AND position_id=?3 AND played_move=?4 AND fen=?5 AND learner_mate=1)",
        params![game, ply, position, played, fen],
        |row| row.get(0),
    )?)
}

pub(super) fn settle(
    tx: &Transaction<'_>,
    id: i64,
    outcome: &str,
    verified_move: Option<&str>,
    learner_mate: bool,
) -> Result<()> {
    ensure!(
        tx.execute(
            "UPDATE line_tactic_findings
             SET outcome=?2,evidence=NULL,last_error=NULL,verified_move=?3,learner_mate=?4
             WHERE id=?1 AND outcome IS NULL",
            params![id, outcome, verified_move, learner_mate],
        )? == 1,
        "Tactic finding was already settled"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        catalog::{self, GameLineClass},
        full_line::PublishedExercise,
        games, study_store,
    };

    #[test]
    fn line_finding_intake_preserves_distinct_revisions_and_exact_replay() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("line-revisions.sqlite3");
        let mut db = db::Database::init(&path)?;
        let fen = "k7/4b3/8/8/1q6/8/N7/R6K w - - 0 1";
        let pgn = format!(
            "[White \"Learner\"]\n[Black \"Opponent\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. Nc3+ 1/2-1/2"
        );
        let archived =
            games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        let games::Acceptance::Added(game) = games::accept_game(&db, &archived)? else {
            panic!("fixture game should be new");
        };
        let board = chess::position(fen)?;
        let roots = line_tactics::roots(
            &board,
            line_tactics::Family::Discovery,
            super::super::test_support::test_deadline(),
        )?;
        let finding = |movement| LineFinding {
            ply: 0,
            position: chess::position_id(&board),
            played: "a2c3".into(),
            fen: fen.into(),
            roots: vec![
                roots
                    .iter()
                    .find(|root| root.movement == movement)
                    .unwrap()
                    .clone(),
            ],
        };
        let first = finding("a2b4");
        let second = finding("a2c3");
        let tx = db.transaction()?;
        assert_eq!(record(&tx, "discovery", 1, &game, &first)?, 1);
        let first_id = tx.last_insert_rowid();
        let first_work = candidate(&tx, first_id)?.unwrap().work;
        settle(&tx, first_id, "kept", None, false)?;
        assert_eq!(record(&tx, "discovery", 2, &game, &second)?, 1);
        let second_id = tx.last_insert_rowid();
        let second_work = candidate(&tx, second_id)?.unwrap().work;
        assert_ne!(first_work.token, second_work.token);
        tx.commit()?;
        drop(db);

        let mut db = db::Database::open(&path)?;
        let tx = db.transaction()?;
        let before = tx.total_changes();
        assert_eq!(record(&tx, "discovery", 1, &game, &first)?, 0);
        assert_eq!(record(&tx, "discovery", 2, &game, &second)?, 0);
        assert_eq!(tx.total_changes(), before);
        let saved_first = candidate(&tx, first_id)?.unwrap();
        let saved_second = candidate(&tx, second_id)?.unwrap();
        assert_eq!(saved_first.work.token, first_work.token);
        assert_eq!(saved_second.work.token, second_work.token);
        assert_eq!(saved_first.roots, ["a2b4"]);
        assert_eq!(saved_second.roots, ["a2c3"]);
        assert_eq!(saved_first.result.as_deref(), Some("kept"));
        assert!(saved_second.result.is_none());
        tx.commit()?;
        Ok(())
    }

    #[test]
    fn qualification_retains_incidental_alignment_without_publishing_a_pin() -> Result<()> {
        use super::super::{
            next, submit,
            test_support::{fixture_evidence, test_deadline},
        };
        use crate::games;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("pin-attribution.sqlite3");
        let mut db = db::Database::init(&path)?;
        let cases = [
            (
                "1n5k/R2p4/p1pn4/1n6/8/3PPP2/8/7K w - - 0 1",
                "Kh2",
                "h1h2",
                "a7a8",
                "kept",
            ),
            (
                "4k3/8/8/4n3/8/8/8/R6K w - - 0 1",
                "Ra2",
                "a1a2",
                "a1e1",
                "published",
            ),
        ];
        for (fen, san, played, best, expected) in cases {
            let pgn = format!(
                "[White \"Learner\"]\n[Black \"Other\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. {san} 1/2-1/2"
            );
            let archived =
                games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
            let games::Acceptance::Added(game) = games::accept_game(&db, &archived)? else {
                panic!("fixture game should be new");
            };
            let board = chess::position(fen)?;
            let roots = line_tactics::roots(&board, line_tactics::Family::Pin, test_deadline())?;
            assert!(roots.iter().any(|root| root.movement == best));
            let finding = LineFinding {
                ply: 0,
                position: chess::position_id(&board),
                played: played.into(),
                fen: fen.into(),
                roots,
            };
            let tx = db.transaction()?;
            assert_eq!(record(&tx, "pin", 1, &game, &finding)?, 1);
            tx.commit()?;
            let work = next(&db, 0)?.expect("addressed pin finding");
            let evidence = fixture_evidence(&work, best)?;
            let outcome = submit(&mut db, &work, &evidence, test_deadline())?;
            assert_eq!(outcome, expected, "{fen}");
            let changes = db.total_changes();
            assert_eq!(
                submit(&mut db, &work, &evidence, test_deadline())?,
                expected
            );
            assert_eq!(db.total_changes(), changes);
        }
        assert_eq!(
            db.query_row("SELECT count(*) FROM line_tactic_findings", [], |row| row
                .get::<_, usize>(
                0
            ))?,
            2
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM tactics WHERE name='Pin'", [], |row| {
                row.get::<_, usize>(0)
            })?,
            1
        );
        Ok(())
    }

    #[test]
    fn qualification_publishes_discovered_check_that_denies_interposition() -> Result<()> {
        use super::super::{
            next, submit,
            test_support::{fixture_evidence, test_deadline},
        };

        let directory = tempfile::tempdir()?;
        let mut db = db::Database::init(&directory.path().join("check-interposition.sqlite3"))?;
        let fen = "2B5/1np5/k7/8/8/8/B7/R6K w - - 0 1";
        let pgn = format!(
            "[White \"Learner\"]\n[Black \"Other\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. Kh2 1/2-1/2"
        );
        let archived =
            games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        let games::Acceptance::Added(game) = games::accept_game(&db, &archived)? else {
            panic!("fixture game should be new");
        };
        let board = chess::position(fen)?;
        let finding = LineFinding {
            ply: 0,
            position: chess::position_id(&board),
            played: "h1h2".into(),
            fen: fen.into(),
            roots: line_tactics::roots(&board, line_tactics::Family::Discovery, test_deadline())?,
        };
        let tx = db.transaction()?;
        assert_eq!(record(&tx, "discovery", 1, &game, &finding)?, 1);
        tx.commit()?;
        let work = next(&db, 0)?.expect("addressed discovery finding");
        let evidence = fixture_evidence(&work, "a2d5")?;
        assert_eq!(
            submit(&mut db, &work, &evidence, test_deadline())?,
            "published"
        );
        let exercises = catalog::tactics(&db, "")?;
        assert_eq!(exercises.len(), 1);
        assert_eq!(exercises[0].name, "Discovered check");
        assert_eq!(exercises[0].route.moves.last().unwrap(), "d5b7");
        Ok(())
    }

    #[test]
    fn qualified_fork_replaces_only_the_current_motif_in_either_order() -> Result<()> {
        let root = tempfile::tempdir()?;
        let fen = "4q3/8/8/4k3/8/8/8/R6K w - - 0 1";
        let board = chess::position(fen)?;
        let finding = line_tactics::Root {
            movement: "a1e1".into(),
            kind: line_tactics::Kind::Skewer,
        };
        let proved = line_tactics::prove(
            &board,
            &finding,
            super::super::test_support::test_deadline(),
        )?
        .expect("certified material line");
        let route = chess::Route {
            fen: fen.into(),
            moves: proved.payoff.movements,
        };
        let card = chess::id(&["game-puzzle-v1", "game", "0"]);
        let exercise = |version: &str| {
            PublishedExercise::from_source("exercise", &card, version.into(), route.clone())
        };
        let motif = exercise("motif-v1")?;
        let fork = exercise("fork-v1")?;
        for fork_first in [true, false] {
            let mut db = db::Database::init(&root.path().join(format!("{fork_first}.sqlite3")))?;
            games::test_puzzle_game(&db, "game", None)?;
            let entries = if fork_first {
                [
                    (&fork, GameLineClass::Fork),
                    (&motif, GameLineClass::Motif(0)),
                ]
            } else {
                [
                    (&motif, GameLineClass::Motif(0)),
                    (&fork, GameLineClass::Fork),
                ]
            };
            let mut issued = None;
            for (i, (puzzle, class)) in entries.into_iter().enumerate() {
                let tx = db.transaction()?;
                let published = catalog::publish_game_line(
                    &tx,
                    "game",
                    0,
                    "a1a2",
                    puzzle,
                    "Game pattern",
                    class,
                )?;
                assert_eq!(published, i == 0 || !fork_first);
                tx.commit()?;
                if i == 0 {
                    crate::queue_store::seed_batch(&mut db)?;
                    study_store::issue(&db, Some((&card, "tactic")))?;
                    issued = Some(serde_json::to_value(study_store::current(&db)?)?);
                }
            }
            assert_eq!(
                serde_json::to_value(study_store::current(&db)?)?,
                issued.unwrap()
            );
            assert_eq!(
                crate::full_line_store::published_version(&db, &card)?.as_deref(),
                Some("fork-v1")
            );
            assert_eq!(
                db.query_row("SELECT count(*) FROM tactics", [], |row| row
                    .get::<_, usize>(0))?,
                1
            );
        }
        Ok(())
    }
}
