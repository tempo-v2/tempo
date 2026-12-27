//! Disposable Stockfish evidence for consecutive hypothetical opposing turns.
use crate::http_result::{ApiError, ViewResult};
use crate::{chess, opening_engine, tactic_worker_protocol as wire};
use axum::{Json, response::IntoResponse};
use pgn_reader::{
    SanPlus,
    shakmaty::{Chess, Move, Position},
};
use tokio::time::Instant;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    fen: String,
}

#[derive(serde::Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Reply {
    Evaluated {
        steps: Vec<ThreatStep>,
        stop: Stop,
        depth: u8,
    },
    InCheck,
    Terminal,
    Busy,
    Unavailable,
}

// One visible request, one overall deadline, at most five pair searches.
const MAX_STEPS: usize = 5;
const DECISIVE_CP: i32 = 300;

#[derive(serde::Serialize)]
pub struct ThreatStep {
    uci: String,
    san: String,
    before: wire::Score,
    after: wire::Score,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stop {
    Decisive,
    InCheck,
    Terminal,
    Limit,
    Busy,
    Unavailable,
}

#[cfg(test)]
thread_local! {
    pub(super) static DISPATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub async fn analyze(
    engine: Option<opening_engine::Endpoint>,
    request: Request,
    deadline: Instant,
) -> ViewResult {
    #[cfg(test)]
    DISPATCHES.set(DISPATCHES.get() + 1);
    let board = chess::strict_position(&request.fen);
    if Instant::now() >= deadline {
        return Ok(Json(Reply::Unavailable).into_response());
    }
    let board = board.map_err(|_| ApiError(anyhow::anyhow!("InvalidRequest")))?;
    let reply = match chess::position_after_pass(&board) {
        Err(chess::PassUnavailable::InCheck) => Reply::InCheck,
        Err(chess::PassUnavailable::Terminal) => Reply::Terminal,
        Err(chess::PassUnavailable::Invalid) => Reply::Unavailable,
        Ok(_) => match opening_engine::reserve_explicit(engine.as_ref(), deadline).await {
            Ok(turn) => sequence(board, deadline, |fens| opening_engine::threat_pair(&turn, fens, deadline)).await,
            Err(wire::QuickRootsReply::Busy {}) => Reply::Busy,
            Err(_) => Reply::Unavailable,
        },
    };
    let response = Json(&reply).into_response();
    if Instant::now() < deadline { return Ok(response); }
    // Only comparisons completed within the original budget may survive.
    Ok(Json(match reply {
        Reply::Evaluated { steps, depth, .. } => Reply::Evaluated { steps, depth, stop: Stop::Unavailable },
        _ => Reply::Unavailable,
    }).into_response())
}

async fn sequence<F, Fut>(mut board: Chess, deadline: Instant, mut compare: F) -> Reply
where
    F: FnMut([String; 2]) -> Fut,
    Fut: std::future::Future<Output = wire::ThreatPairReply>,
{
    let opponent = if board.turn().is_white() {
        wire::Side::Black
    } else {
        wire::Side::White
    };
    let mut steps = Vec::with_capacity(MAX_STEPS);
    let stop = loop {
        if Instant::now() >= deadline { break Stop::Unavailable; }
        let other = match chess::position_after_pass(&board) {
            Ok(other) => other,
            Err(reason) => {
                break match reason {
                    chess::PassUnavailable::InCheck => Stop::InCheck,
                    chess::PassUnavailable::Terminal => Stop::Terminal,
                    chess::PassUnavailable::Invalid => Stop::Unavailable,
                };
            }
        };
        let [before, after] = match compare([chess::fen(&board), chess::fen(&other)]).await {
            _ if Instant::now() >= deadline => break Stop::Unavailable,
            wire::ThreatPairReply::Evaluated { roots } => roots,
            wire::ThreatPairReply::Busy => break Stop::Busy,
            wire::ThreatPairReply::Unavailable => break Stop::Unavailable,
        };
        let (Some(_), Some(movement)) = (scored_move(&board, &before), scored_move(&other, &after))
        else {
            break Stop::Unavailable;
        };
        let san = SanPlus::from_move(other.clone(), movement).to_string();
        board = match other.play(movement) {
            Ok(next) => next,
            Err(_) => break Stop::Unavailable,
        };
        if Instant::now() >= deadline { break Stop::Unavailable; }
        steps.push(ThreatStep {
            uci: after.first_move,
            san,
            before: before.score,
            after: after.score,
        });
        if decisive(after.score, opponent) {
            break Stop::Decisive;
        }
        if board.is_game_over() {
            break Stop::Terminal;
        }
        if board.is_check() {
            break Stop::InCheck;
        }
        if steps.len() == MAX_STEPS {
            break Stop::Limit;
        }
    };
    if steps.is_empty() {
        match stop {
            Stop::InCheck => Reply::InCheck,
            Stop::Terminal => Reply::Terminal,
            Stop::Busy => Reply::Busy,
            _ => Reply::Unavailable,
        }
    } else {
        Reply::Evaluated {
            steps,
            stop,
            depth: wire::THREAT_DEPTH,
        }
    }
}

fn decisive(score: wire::Score, opponent: wire::Side) -> bool {
    match score {
        wire::Score::Centipawns { white } => match opponent {
            wire::Side::White => white >= DECISIVE_CP,
            wire::Side::Black => white <= -DECISIVE_CP,
        },
        wire::Score::Mate { winner, .. } => winner == opponent,
    }
}

fn scored_move(board: &Chess, root: &wire::Root) -> Option<Move> {
    let movement = chess::parse_move(board, &root.first_move).ok()?;
    (chess::uci(movement) == root.first_move
        && !matches!(root.score, wire::Score::Mate { moves: 0, .. }))
    .then_some(movement)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Database, Runtime, router, writer};
    use anyhow::{Result, ensure};
    use axum::{extract, http::StatusCode, response::Response};
    use serde_json::{Value, json};
    use std::{os::unix::fs::MetadataExt, path::Path, sync::Arc, time::Duration};
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, BufReader},
        net::UnixListener,
    };

    fn pair(baseline: &str, best: &str, cp: i32) -> wire::ThreatPairReply {
        wire::ThreatPairReply::Evaluated {
            roots: [
                wire::Root {
                    first_move: baseline.into(),
                    score: wire::Score::Centipawns { white: 0 },
                },
                wire::Root {
                    first_move: best.into(),
                    score: wire::Score::Centipawns { white: cp },
                },
            ],
        }
    }

    #[tokio::test]
    async fn consecutive_threats_use_played_positions_and_stop_at_decisive_advantage() {
        let initial = Chess::default();
        let mut expected = initial.clone();
        let mut moves = ["g8f6", "e7e5", "f8c5"].into_iter().zip([-100, -299, -300]);
        let mut calls = 0;
        let reply = sequence(initial, Instant::now() + Duration::from_secs(5), |fens| {
            calls += 1;
            let (movement, cp) = moves.next().expect("must stop at the threshold");
            let passed = chess::position_after_pass(&expected)
                .ok()
                .expect("legal pass");
            assert_eq!(fens, [chess::fen(&expected), chess::fen(&passed)]);
            expected = passed
                .clone()
                .play(chess::parse_move(&passed, movement).unwrap())
                .unwrap();
            std::future::ready(pair("e2e4", movement, cp))
        })
        .await;
        assert_eq!(calls, 3);
        let Reply::Evaluated {
            steps,
            stop: Stop::Decisive,
            ..
        } = reply
        else {
            panic!("expected decisive sequence")
        };
        assert_eq!(
            steps
                .iter()
                .map(|step| step.san.as_str())
                .collect::<Vec<_>>(),
            ["Nf6", "e5", "Bc5"]
        );
        assert!(decisive(
            wire::Score::Centipawns { white: 300 },
            wire::Side::White
        ));
        assert!(!decisive(
            wire::Score::Centipawns { white: -500 },
            wire::Side::White
        ));
    }

    #[tokio::test]
    async fn threat_sequence_stops_at_check_cap_or_optional_failure() {
        let deadline = Instant::now() + Duration::from_millis(250);
        let mut calls = 0;
        let partial = sequence(Chess::default(), deadline, |_| {
            calls += 1;
            let first = calls == 1;
            async move {
                if first {
                    pair("e2e4", "g8f6", -100)
                } else {
                    tokio::time::sleep_until(deadline).await;
                    pair("e2e4", "e7e5", -300)
                }
            }
        }).await;
        assert_eq!(calls, 2);
        assert!(matches!(partial, Reply::Evaluated { stop: Stop::Unavailable, steps, .. } if steps.len() == 1));

        let board = chess::strict_position("r6k/8/8/8/8/8/8/4K3 w - - 0 1").unwrap();
        let reply = sequence(board, Instant::now() + Duration::from_secs(5), |_| std::future::ready(pair("e1d1", "a8e8", -100))).await;
        assert!(
            matches!(reply, Reply::Evaluated { stop: Stop::InCheck, steps, .. } if steps.len() == 1)
        );

        let mut moves = ["a7a6", "b7b6", "c7c6", "d7d6", "e7e6"].into_iter();
        let reply = sequence(Chess::default(), Instant::now() + Duration::from_secs(5), |_| {
            std::future::ready(pair("e2e4", moves.next().expect("hard cap"), -100))
        })
        .await;
        assert!(
            matches!(reply, Reply::Evaluated { stop: Stop::Limit, steps, .. } if steps.len() == 5)
        );

        let mut calls = 0;
        let reply = sequence(Chess::default(), Instant::now() + Duration::from_secs(5), |_| {
            calls += 1;
            std::future::ready(if calls == 1 {
                pair("e2e4", "g8f6", -100)
            } else {
                wire::ThreatPairReply::Busy
            })
        })
        .await;
        assert_eq!(calls, 2);
        assert!(
            matches!(reply, Reply::Evaluated { stop: Stop::Busy, steps, .. } if steps.len() == 1)
        );
    }

    async fn post<S>(mut app: S, input: Value) -> Result<(StatusCode, Value)>
    where
        S: axum::ServiceExt<
                extract::Request,
                Response = Response,
                Error = std::convert::Infallible,
            >,
    {
        let request = extract::Request::post("/api/analysis/threat")
            .header("host", "127.0.0.1:0")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(serde_json::to_vec(&input)?))?;
        let response = app.call(request).await?;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 2048).await?;
        Ok((
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        ))
    }

    #[tokio::test]
    async fn explicit_threat_preempts_progressive_analysis_and_then_resumes() -> Result<()> {
        let _engine_http = crate::http_analysis::ENGINE_HTTP_TEST.lock().await;
        use http_body_util::BodyExt;
        use tokio::io::AsyncWriteExt;

        async fn route<S>(mut app: S, request: extract::Request) -> Result<Response>
        where
            S: axum::ServiceExt<extract::Request, Response = Response, Error = std::convert::Infallible>,
        {
            Ok(app.call(request).await?)
        }

        tokio::time::timeout(Duration::from_secs(3), async {
            let temp = tempfile::Builder::new().prefix("th").tempdir_in("/tmp")?;
            let profile = temp.path().join("writer.sqlite3");
            let db = Database::init(&profile)?;
            let socket = wire::engine_path(&profile);
            std::fs::create_dir(socket.parent().unwrap())?;
            let listener = UnixListener::bind(socket)?;
            let owner = std::fs::metadata(temp.path())?.uid();
            let runtime = Arc::new(Runtime::new(profile, writer::Writer::start(db, None)?, None)
                .with_test_engine(owner));
            let app = router(Path::new("."), 0, runtime);
            let board = Chess::default();
            let fen = chess::fen(&board);
            let moves = |body: Value| -> Result<_> {
                Ok(extract::Request::post("/api/openings/engine-moves")
                    .header("host", "127.0.0.1:0")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(serde_json::to_vec(&body)?))?)
            };
            let frame = |depth| -> Result<Vec<u8>> {
                let mut bytes = wire::encode_frame(&wire::EngineReply::Evaluated {
                    engine: "fixture".into(), depth,
                    lines: chess::legal(&board).into_iter().map(|first_move| wire::Root {
                        first_move, score: wire::Score::Centipawns { white: 0 },
                    }).collect(),
                })?;
                bytes.push(b'\n');
                Ok(bytes)
            };

            let response = route(app.clone(), moves(json!({"fen":fen,"move_analysis":true}))?).await?;
            let mut body = response.into_body();
            let (mut active, _) = listener.accept().await?;
            let mut message = String::new();
            BufReader::new(&mut active).read_line(&mut message).await?;
            let request: wire::EngineRequest = serde_json::from_str(&message)?;
            assert!(matches!(request.mode, wire::EngineMode::MoveAnalysisRoots));
            active.write_all(&frame(8)?).await?;
            let bytes = body.frame().await.unwrap()?.into_data().unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&bytes)?["depth"], 8);

            let threat = tokio::spawn(post(app.clone(), json!({"fen":fen})));
            assert_eq!(active.read(&mut [0]).await?, 0, "explicit threat must cancel the automatic search");
            assert!(tokio::time::timeout(Duration::from_millis(30), listener.accept()).await.is_err(),
                "explicit dispatch must wait for companion cleanup");
            let scored = route(app.clone(), moves(json!({"fen":fen,"scored":true}))?).await?;
            let bytes = axum::body::to_bytes(scored.into_body(), 1024).await?;
            assert_eq!(serde_json::from_slice::<Value>(&bytes)?["status"], "busy");
            drop(active);

            for (best, cp) in [("g8f6", -100), ("e7e5", -300)] {
                let (mut explicit, _) = listener.accept().await?;
                message.clear();
                BufReader::new(&mut explicit).read_line(&mut message).await?;
                let request: wire::EngineRequest = serde_json::from_str(&message)?;
                assert!(matches!(request.mode, wire::EngineMode::ThreatPair { .. }));
                wire::send(&mut explicit, &pair("e2e4", best, cp)).await?;
            }
            let (status, threat) = threat.await??;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(threat["steps"].as_array().unwrap().len(), 2);

            let (mut restarted, _) = listener.accept().await?;
            message.clear();
            BufReader::new(&mut restarted).read_line(&mut message).await?;
            let request: wire::EngineRequest = serde_json::from_str(&message)?;
            assert_eq!(request.fen, fen);
            assert!(matches!(request.mode, wire::EngineMode::MoveAnalysisRoots));
            for depth in [8, 10, 20] {
                restarted.write_all(&frame(depth)?).await?;
            }
            drop(restarted);
            for depth in [10, 20] {
                let bytes = body.frame().await.unwrap()?.into_data().unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&bytes)?["depth"], depth);
            }
            assert!(body.frame().await.is_none());
            Ok(())
        }).await?
    }

    #[tokio::test]
    async fn threat_http_compares_only_the_two_legal_turns() -> Result<()> {
        let _engine_http = crate::http_analysis::ENGINE_HTTP_TEST.lock().await;
        let temp = tempfile::Builder::new().prefix("th").tempdir_in("/tmp")?;
        let storage = temp.path().join("writer.sqlite3");
        let db = Database::init(&storage)?;
        let read = Database::read(&storage)?;
        let version = || read.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0));
        let before_requests = version()?;
        // The position operation has a companion and no readable profile file.
        let profile = temp.path().join("absent.sqlite3");
        let socket = wire::engine_path(&profile);
        std::fs::create_dir(socket.parent().unwrap())?;
        let listener = UnixListener::bind(socket)?;
        let owner = std::fs::metadata(temp.path())?.uid();
        let app = Arc::new(
            Runtime::new(profile.clone(), writer::Writer::start(db, None)?, None)
                .with_test_engine(owner),
        );
        let app = router(Path::new("."), 0, app);
        let cases = [
            (
                "rnbqkbnr/pppp1ppp/8/4p3/6P1/5P2/PPPPP2P/RNBQKBNR w KQkq - 0 3",
                "rnbqkbnr/pppp1ppp/8/4p3/6P1/5P2/PPPPP2P/RNBQKBNR b KQkq - 0 3",
                "g1h3",
                "d8h4",
                "Qh4#",
            ),
            (
                "r3k2r/8/8/3pP3/8/8/8/R3K2R w KQkq d6 0 24",
                "r3k2r/8/8/3pP3/8/8/8/R3K2R b KQkq - 0 24",
                "e1g1",
                "e8g8",
                "O-O",
            ),
            (
                "7k/P7/8/8/8/8/8/4K3 b - - 0 15",
                "7k/P7/8/8/8/8/8/4K3 w - - 0 15",
                "h8g7",
                "a7a8q",
                "a8=Q+",
            ),
        ];
        let worker = tokio::spawn(async move {
            for (first, second, baseline, best, san) in cases {
                let (mut stream, _) = listener.accept().await?;
                let mut input = String::new();
                BufReader::new(&mut stream).read_line(&mut input).await?;
                let request: wire::EngineRequest = serde_json::from_str(&input)?;
                assert_eq!(request.fen, first);
                let wire::EngineMode::ThreatPair {
                    second_fen,
                    remaining_ms,
                } = request.mode
                else {
                    anyhow::bail!("unexpected engine operation");
                };
                assert_eq!(second_fen, second);
                assert!((1..=wire::THREAT_MAX_MILLIS).contains(&remaining_ms));
                let after = if san.ends_with('#') {
                    wire::Score::Mate {
                        winner: wire::Side::Black,
                        moves: 1,
                    }
                } else {
                    wire::Score::Centipawns {
                        white: if san == "O-O" { -350 } else { 350 },
                    }
                };
                wire::send(
                    &mut stream,
                    &wire::ThreatPairReply::Evaluated {
                        roots: [
                            wire::Root {
                                first_move: baseline.into(),
                                score: wire::Score::Centipawns { white: -194 },
                            },
                            wire::Root {
                                first_move: best.into(),
                                score: after,
                            },
                        ],
                    },
                )
                .await?;
            }

            let mut expected = Chess::default();
            let mut previous_budget = None;
            for (best, cp) in [("g8f6", -100), ("e7e5", -299), ("f8c5", -300)] {
                let (mut stream, _) = listener.accept().await?;
                let mut input = String::new();
                BufReader::new(&mut stream).read_line(&mut input).await?;
                let request: wire::EngineRequest = serde_json::from_str(&input)?;
                let wire::EngineMode::ThreatPair {
                    second_fen,
                    remaining_ms,
                } = request.mode
                else {
                    anyhow::bail!("unexpected engine operation");
                };
                let passed = chess::position_after_pass(&expected)
                    .ok()
                    .expect("legal pass");
                assert_eq!(request.fen, chess::fen(&expected));
                assert_eq!(second_fen, chess::fen(&passed));
                assert!((1..=wire::THREAT_MAX_MILLIS).contains(&remaining_ms));
                if let Some(previous) = previous_budget {
                    assert!(
                        remaining_ms < previous,
                        "every pair shares the original deadline"
                    );
                }
                previous_budget = Some(remaining_ms);
                tokio::time::sleep(Duration::from_millis(15)).await;
                let movement = chess::parse_move(&passed, best)?;
                expected = passed.play(movement)?;
                wire::send(&mut stream, &pair("e2e4", best, cp)).await?;
            }

            let (mut malformed, _) = listener.accept().await?;
            let mut input = String::new();
            BufReader::new(&mut malformed).read_line(&mut input).await?;
            wire::send(
                &mut malformed,
                &wire::ThreatPairReply::Evaluated {
                    roots: ["g1h3", "e2e4"].map(|movement| wire::Root {
                        first_move: movement.into(),
                        score: wire::Score::Centipawns { white: 0 },
                    }),
                },
            )
            .await?;

            let (mut held, _) = listener.accept().await?;
            input.clear();
            BufReader::new(&mut held).read_line(&mut input).await?;
            let mut byte = [0];
            ensure!(
                held.read(&mut byte).await? == 0,
                "threat timed out without closing IPC"
            );
            Ok::<_, anyhow::Error>(())
        });

        for (fen, status) in [
            ("4k3/8/8/8/8/8/4r3/4K3 w - - 0 1", "in_check"),
            ("7k/6Q1/5K2/8/8/8/8/8 b - - 0 1", "terminal"),
            ("7k/5K2/6Q1/8/8/8/8/8 w - - 0 1", "terminal"),
        ] {
            let (code, output) = post(app.clone(), json!({ "fen": fen })).await?;
            assert_eq!(
                (code, output),
                (StatusCode::OK, json!({ "status": status }))
            );
        }
        assert_eq!(
            post(app.clone(), json!({ "fen": "bad" })).await?.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            post(app.clone(), json!({ "fen": "x".repeat(2048) }))
                .await?
                .0,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        for (fen, _, _, uci, san) in cases {
            let (code, output) = post(app.clone(), json!({ "fen": fen })).await?;
            assert_eq!(code, StatusCode::OK);
            assert_eq!(output["status"], "evaluated");
            assert_eq!(output["steps"][0]["uci"], uci);
            assert_eq!(output["steps"][0]["san"], san);
            assert_eq!(output["depth"], wire::THREAT_DEPTH);
            assert_eq!(output["steps"].as_array().unwrap().len(), 1);
            assert_eq!(output["stop"], "decisive");
            assert_eq!(
                output["steps"][0]["before"],
                json!({ "kind": "centipawns", "white": -194 })
            );
            if san.ends_with('#') {
                assert_eq!(
                    output["steps"][0]["after"],
                    json!({ "kind": "mate", "winner": "black", "moves": 1 })
                );
            }
        }
        let (code, output) =
            post(app.clone(), json!({"fen": chess::fen(&Chess::default())})).await?;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(output["status"], "evaluated");
        assert_eq!(output["stop"], "decisive");
        assert_eq!(
            output["steps"]
                .as_array()
                .unwrap()
                .iter()
                .map(|step| step["san"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["Nf6", "e5", "Bc5"],
        );
        assert_eq!(
            output["steps"][2]["after"],
            json!({"kind":"centipawns", "white":-300})
        );
        let input = json!({ "fen": cases[0].0 });
        assert_eq!(
            post(app.clone(), input.clone()).await?.1,
            json!({ "status":"unavailable" })
        );
        let exhausted = tokio::time::timeout(Duration::from_secs(6), post(app, input)).await??;
        assert_eq!(exhausted.1, json!({ "status":"unavailable" }));
        worker.await??;
        assert!(!profile.exists());
        assert_eq!(version()?, before_requests);
        Ok(())
    }
}
