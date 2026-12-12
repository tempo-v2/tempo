//! Disposable Stockfish evidence for the two possible turns of one position.
use crate::{ApiError, ViewResult, chess, opening_engine, tactic_worker_protocol as wire};
use axum::{Json, response::IntoResponse};
use pgn_reader::{
    SanPlus,
    shakmaty::{Chess, Move},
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
        uci: String,
        san: String,
        before: wire::Score,
        after: wire::Score,
        depth: u8,
    },
    InCheck,
    Terminal,
    Busy,
    Unavailable,
}

pub async fn analyze(
    engine: Option<opening_engine::Endpoint>,
    request: Request,
    deadline: Instant,
) -> ViewResult {
    let board = chess::strict_position(&request.fen)
        .map_err(|_| ApiError(anyhow::anyhow!("InvalidRequest")))?;
    let other = match chess::position_after_pass(&board) {
        Ok(other) => other,
        Err(reason) => {
            let reply = match reason {
                chess::PassUnavailable::InCheck => Reply::InCheck,
                chess::PassUnavailable::Terminal => Reply::Terminal,
                chess::PassUnavailable::Invalid => Reply::Unavailable,
            };
            return Ok(Json(reply).into_response());
        }
    };
    let fens = [chess::fen(&board), chess::fen(&other)];
    let reply = match opening_engine::threat_pair(engine.as_ref(), fens, deadline).await {
        wire::ThreatPairReply::Evaluated {
            roots: [before, after],
        } => match (scored_move(&board, &before), scored_move(&other, &after)) {
            (Some(_), Some(movement)) => Reply::Evaluated {
                uci: after.first_move,
                san: SanPlus::from_move(other, movement).to_string(),
                before: before.score,
                after: after.score,
                depth: wire::THREAT_DEPTH,
            },
            _ => Reply::Unavailable,
        },
        wire::ThreatPairReply::Busy => Reply::Busy,
        wire::ThreatPairReply::Unavailable => Reply::Unavailable,
    };
    Ok(Json(reply).into_response())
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
    async fn threat_http_compares_only_the_two_legal_turns() -> Result<()> {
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
                    wire::Score::Centipawns { white: 35 }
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
            assert_eq!(output["uci"], uci);
            assert_eq!(output["san"], san);
            assert_eq!(output["depth"], wire::THREAT_DEPTH);
            assert_eq!(
                output["before"],
                json!({ "kind": "centipawns", "white": -194 })
            );
            if san.ends_with('#') {
                assert_eq!(
                    output["after"],
                    json!({ "kind": "mate", "winner": "black", "moves": 1 })
                );
            }
        }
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
