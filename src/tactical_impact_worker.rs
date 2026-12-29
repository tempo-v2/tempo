//! Disposable comparisons for verified misses. Each paced turn reads one bounded
//! page, releases the snapshot before IPC, then offers one fenced projection.
use crate::{
    capture_publication::eligibility,
    chess,
    games::trends::impact::{self, Cursor, Evaluation, Work},
    opening_engine,
    optional_read::{self, Reader},
    tactic_worker_protocol as wire,
    writer::Writer,
};
use anyhow::Result;
use chrono::Utc;
use pgn_reader::shakmaty::{Color, Position};
use rusqlite::Connection;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

fn eligible(db: &Connection, work: &Work) -> Result<bool> {
    let excluded = if work.mate {
        eligibility::excluded(db, &work.game)
    } else {
        eligibility::material_excluded(db, &work.game)
    };
    Ok(!excluded?)
}

async fn evaluate(
    database: &Path,
    owner: u32,
    route: &chess::Route,
    learner: Color,
    ply: usize,
    played: &str,
    solution: &str,
    deadline: Instant,
) -> Option<Evaluation> {
    if Instant::now() >= deadline || route.moves.get(ply)? != played || played == solution {
        return None;
    }
    let board = chess::board_at(route, ply).ok()?;
    let legal = chess::legal(&board);
    if board.turn() != learner
        || ![played, solution]
            .iter()
            .all(|m| legal.iter().any(|l| l == *m))
    {
        return None;
    }
    let history = wire::PositionHistory {
        start: route.fen.clone(),
        moves: route.moves[..ply].to_vec(),
    };
    let wire::SparRootsReply::Evaluated {
        engine,
        depth: 12,
        lines,
    } = opening_engine::impact_roots(database, owner, chess::fen(&board), history, deadline).await
    else {
        return None;
    };
    if engine.trim().is_empty() || engine.len() > 128 {
        return None;
    }
    let roots = opening_engine::rank_roots(
        &board,
        lines
            .into_iter()
            .map(|line| wire::Root {
                first_move: line.first_move,
                score: line.score,
            })
            .collect(),
    )
    .ok()?;
    let score = |movement: &str| {
        roots
            .iter()
            .find(|r| r.first_move == movement)
            .map(|r| r.score)
    };
    let evaluation = Evaluation {
        learner,
        played: score(played)?,
        solution: score(solution)?,
        engine,
    };
    (Instant::now() < deadline).then_some(evaluation)
}

struct Offer {
    work: Work,
    position: Option<(chess::Route, Color)>,
}

fn dispatch(db: &Connection, previous: Option<Cursor>) -> Result<(Option<Offer>, Option<Cursor>)> {
    let (work, next) = impact::pick(db, Utc::now().timestamp(), previous)?;
    let offer = match work {
        Some(work) if eligible(db, &work)? => Some(Offer {
            // An unreadable archive entry needs its own retry. Preserve the
            // seek cursor so it cannot hide every earlier opportunity.
            position: impact::hydrate(db, &work).ok(),
            work,
        }),
        _ => None,
    };
    Ok((offer, next))
}

async fn step(path: &Path, writer: &Writer, cursor: &mut Option<Cursor>) -> Result<()> {
    let deadline = Instant::now() + Duration::from_millis(wire::PREVIEW_MILLIS.into());
    let previous = cursor.clone();
    let database = path.to_owned();
    let (offer, next) =
        optional_read::read_value(Reader::ImpactDispatch, path.to_owned(), move |db, _| {
            let tx = db.transaction()?;
            let (offer, next) = dispatch(&tx, previous)?;
            drop(tx);
            let owner = offer
                .as_ref()
                .filter(|offer| offer.position.is_some())
                .and_then(|_| wire::private_directory_owner(&database).ok());
            Ok((offer.map(|offer| (offer, owner)), next))
        })
        .await?;
    *cursor = next;
    let Some((Offer { work, position }, owner)) = offer else {
        return Ok(());
    };
    let result = match (position, owner) {
        (Some((route, learner)), Some(owner)) => {
            evaluate(
                path,
                owner,
                &route,
                learner,
                work.ply,
                &work.played,
                &work.solution,
                deadline,
            )
            .await
        }
        _ => None,
    };
    // Timeouts and incomplete evidence leave the game result and reports intact.
    // Games fences the exact occurrence and checkpoints retry or success.
    let apply_deadline = Instant::now().min(deadline) + Duration::from_millis(250);
    writer
        .optional_transaction(apply_deadline.into_std(), move |tx| {
            if !eligible(tx, &work)? {
                return Ok(());
            }
            impact::apply(tx, &work, result, Utc::now().timestamp())
        })
        .await
}

pub(crate) async fn run(path: PathBuf, writer: Writer, mut stop: watch::Receiver<bool>) {
    let mut cursor = None;
    let mut turn = 0;
    while !*stop.borrow() {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            _ = tokio::time::sleep(Duration::from_secs(15)) => {}
        }
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            _ = async {
                turn = (turn + 1) % 4;
                if turn == 0 || !crate::exchange_verification::step(&path, &writer).await.unwrap_or(false) {
                    step(&path, &writer, &mut cursor).await?;
                }
                Ok::<_, anyhow::Error>(())
            } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use wire::{Score, Side};

    async fn serve_comparison(
        listener: &tokio::net::UnixListener,
        retire: Option<&Writer>,
    ) -> Result<()> {
        let (mut peer, _) = listener.accept().await?;
        let req = wire::read_test_engine_request(&mut peer).await?;
        if let Some(writer) = retire {
            writer
                .optional_transaction(std::time::Instant::now() + Duration::from_secs(1), |tx| {
                    tx.execute(
                        "INSERT INTO retired_material_game(game_id) VALUES ('retiring')",
                        [],
                    )?;
                    Ok(())
                })
                .await?;
        }
        let lines = chess::legal(&chess::strict_position(&req.fen)?)
            .into_iter()
            .map(|first_move| wire::ReplyLine {
                score: Score::Centipawns {
                    white: if first_move == "d2d4" { 500 } else { 0 },
                },
                first_move,
                variation: vec![],
            })
            .collect();
        wire::send(
            &mut peer,
            &wire::SparRootsReply::Evaluated {
                engine: "fixture".into(),
                depth: 12,
                lines,
            },
        )
        .await?;
        Ok::<_, anyhow::Error>(())
    }

    #[tokio::test]
    async fn retired_and_malformed_games_do_not_hide_older_misses() -> Result<()> {
        use crate::{
            db::Database,
            game_ir::Mainline,
            games::{self, trends},
        };
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("db");
        let mut db = Database::init(&path)?;
        let route = chess::parse_gap_pgn("1. e4 e5 2. Nf3")?.main;
        let tx = db.transaction()?;
        for (game, day) in [
            ("retired", "2026.10.03"),
            ("broken", "2026.10.02"),
            ("valid", "2026.10.01"),
        ] {
            // The helper uses an invalid mainline. Only the oldest game is playable.
            games::test_puzzle_game(&tx, game, Some(day))?;
            trends::record(&tx, game, 0, 2, "e2e4", Some(("Fork", "missed", "d2d4")))?;
        }
        tx.execute(
            "INSERT INTO retired_material_game(game_id) VALUES ('retired')",
            [],
        )?;
        tx.execute(
            "UPDATE games SET game_ir=? WHERE id='valid'",
            [Mainline::validate(&route)?.encode()],
        )?;
        tx.commit()?;
        // Forbid even a failed mainline read for a retired occurrence. A
        // direct hydration is the negative control on this fresh connection.
        let reads = Arc::new(AtomicUsize::new(0));
        let seen = reads.clone();
        let mut probe = Database::read(&path)?;
        probe.authorizer(Some(move |ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read {
                table_name: "games",
                column_name: "game_ir",
                ..
            } => {
                seen.fetch_add(1, Ordering::Relaxed);
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        let snapshot = probe.transaction()?;
        let (offer, next) = dispatch(&snapshot, None)?;
        assert!(offer.is_none() && next.is_some());
        assert_eq!(reads.load(Ordering::Relaxed), 0);
        let retired = impact::pick(&snapshot, 1, None)?.0.unwrap();
        assert_eq!(retired.game, "retired");
        assert!(impact::hydrate(&snapshot, &retired).is_err());
        assert!(reads.load(Ordering::Relaxed) > 0);
        drop(snapshot);
        drop(probe);
        let writer = Writer::start(db, None)?;
        let mut cursor = None;
        step(&path, &writer, &mut cursor).await?;
        step(&path, &writer, &mut cursor).await?;
        let observer = Database::read(&path)?;
        assert_eq!(
            observer.query_row("SELECT count(*) FROM trend_impact", [], |r| r
                .get::<_, usize>(0))?,
            1
        );
        let retry: i64 = observer.query_row(
            "SELECT retry_at FROM trend_impact WHERE game='broken' AND failures=1 AND swing IS NULL", [], |r|r.get(0))?;
        assert!(retry > Utc::now().timestamp());
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(path.with_extension("tq"))?;
        let listener = tokio::net::UnixListener::bind(wire::impact_path(&path))?;
        let serve = serve_comparison(&listener, None);
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::try_join!(step(&path, &writer, &mut cursor), serve)
        })
        .await??;
        assert!(
            observer.query_row(
                "SELECT swing FROM trend_impact WHERE game='valid'",
                [],
                |r| r.get::<_, f64>(0)
            )? > 20.
        );
        assert_eq!(
            observer.query_row(
                "SELECT count(*) FROM trend_impact WHERE game='retired'",
                [],
                |r| r.get::<_, usize>(0)
            )?,
            0
        );
        writer.close();
        Ok(())
    }

    #[tokio::test]
    async fn retirement_during_search_discards_result() -> Result<()> {
        use crate::{db::Database, game_ir::Mainline, games::trends};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("db");
        let mut db = Database::init(&path)?;
        let route = chess::parse_gap_pgn("1. e4 e5 2. Nf3")?.main;
        let game_ir = Mainline::validate(&route)?.encode();
        let tx = db.transaction()?;
        for game in ["current", "retiring"] {
            tx.execute(
                "INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome,played_on)
                 VALUES (?1,'w','b','white',?2,'[null,null,null]','*','2026.10.01')",
                (game, &game_ir),
            )?;
            trends::record(&tx, game, 0, 2, "e2e4", Some(("Fork", "missed", "d2d4")))?;
        }
        tx.commit()?;
        let writer = Writer::start(db, None)?;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(path.with_extension("tq"))?;
        let listener = tokio::net::UnixListener::bind(wire::impact_path(&path))?;
        for retire in [true, false] {
            let mut cursor = None;
            let serve = serve_comparison(&listener, retire.then_some(&writer));
            let runner = async {
                step(&path, &writer, &mut cursor).await?;
                if !retire {
                    step(&path, &writer, &mut cursor).await?;
                }
                Ok::<_, anyhow::Error>(())
            };
            tokio::time::timeout(Duration::from_secs(3), async {
                tokio::try_join!(runner, serve)
            })
            .await??;
            let observer = Database::read(&path)?;
            let count = |game| {
                observer.query_row(
                    "SELECT count(*) FROM trend_impact WHERE game=?1",
                    [game],
                    |row| row.get::<_, i64>(0),
                )
            };
            assert_eq!(count("retiring")?, 0);
            assert_eq!(count("current")?, i64::from(!retire));
        }
        writer.close();
        Ok(())
    }

    #[tokio::test]
    async fn impact_requires_current_turn_and_complete_evidence() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("db");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(path.with_extension("tq"))?;
        let owner = dir.path().metadata()?.uid();
        let listener = tokio::net::UnixListener::bind(wire::impact_path(&path))?;
        let route = chess::Route {
            fen: chess::fen(&pgn_reader::shakmaty::Chess::default()),
            moves: vec!["e2e4".to_string(), "d7d5".to_string(), "e4d5".to_string()],
        };
        let board = chess::board_at(&route, 1)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        let compare = |color, played, solution, until| {
            evaluate(&path, owner, &route, color, 1, played, solution, until)
        };
        for (color, played, solution, until) in [
            (Color::White, "d7d5", "e7e5", deadline),
            (Color::Black, "d7d6", "e7e5", deadline),
            (Color::Black, "d7d5", "e2e4", deadline),
            (Color::Black, "d7d5", "e7e5", Instant::now()),
        ] {
            assert!(compare(color, played, solution, until).await.is_none());
        }
        for (depth, complete) in [(12, false), (20, true), (12, true)] {
            let serve = async {
                let (mut peer, _) = listener.accept().await?;
                let req = wire::read_test_engine_request(&mut peer).await?;
                assert_eq!(req.fen, chess::fen(&board));
                let wire::EngineMode::HistoryRoots {
                    depth: 12,
                    history,
                    remaining_ms,
                } = req.mode
                else {
                    anyhow::bail!("wrong impact search")
                };
                assert!(remaining_ms <= 3000);
                assert_eq!(history.moves, ["e2e4"]);
                let mut lines = chess::legal(&board)
                    .into_iter()
                    .map(|first_move| {
                        let score = match first_move.as_str() {
                            "d7d5" => Score::Centipawns { white: 190 },
                            "e7e5" => Score::Mate {
                                winner: Side::Black,
                                moves: 2,
                            },
                            _ => Score::Centipawns { white: -100 },
                        };
                        wire::ReplyLine {
                            first_move,
                            score,
                            variation: vec![],
                        }
                    })
                    .collect::<Vec<_>>();
                if !complete {
                    lines.retain(|line| line.first_move != "a7a5");
                }
                wire::send(
                    &mut peer,
                    &wire::SparRootsReply::Evaluated {
                        engine: "fixture".into(),
                        depth,
                        lines,
                    },
                )
                .await?;
                Ok::<_, anyhow::Error>(())
            };
            let (evidence, sent) = tokio::join!(
                compare(Color::Black, "d7d5", "e7e5", deadline),
                tokio::time::timeout_at(deadline, serve)
            );
            sent??;
            if complete && depth == 12 {
                let e = evidence.expect("complete frame");
                assert!(matches!(e.played, Score::Centipawns { white: 190 }));
                assert!(matches!(
                    e.solution,
                    Score::Mate {
                        winner: Side::Black,
                        moves: 2
                    }
                ));
            } else {
                assert!(evidence.is_none());
            }
        }
        Ok(())
    }
}
