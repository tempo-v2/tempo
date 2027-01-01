//! Optional, report-only analysis of immutable Spar decisions.

use crate::{
    chess, db, opening_engine,
    optional_read::{self, Reader},
    tactic_worker_protocol::{self as wire, Root, Score, Side, SparRootsReply},
    writer,
};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::{Color, Position};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

#[derive(Serialize, Deserialize)]
struct Game {
    id: String,
    revision: i64,
    route: chess::Route,
    line: Setup,
    departure: Option<usize>,
    result: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Setup {
    color: String,
    moves: Vec<String>,
}

const PROFILE: &str = "spar-review-history-all-roots-v1";
const MAX_PLIES: usize = 128;
// Evaluation, mate, material and metadata each fit one companion frame.
const OBSERVATION_BYTES: usize = 4 * wire::LIMIT;
const LOSS_CP: i64 = 100;
const MAX_MOMENTS: usize = 6;
const FINALIZE_RESERVE: Duration = Duration::from_secs(3);
const JOB_LIMIT: Duration = Duration::from_secs(180);
static SLOT: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(1)));
static FINISHED_WAIT: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(1)));
#[cfg(test)]
pub(super) static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
#[cfg(test)]
pub(super) async fn hold_slot() -> tokio::sync::OwnedSemaphorePermit {
    SLOT.clone()
        .acquire_owned()
        .await
        .expect("test report lane")
}
static ACTIVE_RUN: Mutex<Option<(String, String, i64)>> = Mutex::new(None);
struct RunningReview;
impl Drop for RunningReview {
    fn drop(&mut self) {
        *ACTIVE_RUN.lock().expect("review identity") = None;
    }
}
static PROCESS: LazyLock<String> = LazyLock::new(|| format!("{:032x}", rand::random::<u128>()));

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Address {
    dataset: String,
    game: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Start {
    pub(super) dataset: String,
    pub(super) game: String,
    pub(super) ply: Option<usize>,
    pub(super) retry_generation: Option<i64>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Observation {
    ply: usize,
    position: String,
    played: String,
    learner: bool,
    evaluation: Evaluation,
    mate: Mate,
    material: Material,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Evaluation {
    Complete {
        engine: String,
        depth: u8,
        best: Root,
        played: Root,
        roots: Vec<Root>,
        continuation: Vec<String>,
        continuation_depth: Option<u8>,
        illustration: Option<Vec<String>>,
        significant: bool,
        loss_cp: Option<i64>,
    },
    Unavailable {
        reason: String,
    },
    Ineligible,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Mate {
    Complete {
        distance: Option<u8>,
        routes: Vec<Vec<String>>,
        missed: bool,
    },
    Unavailable,
    Ineligible,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Material {
    Ineligible,
    NoCandidates,
    MatePrecedence,
    Pending {
        engine: Option<String>,
        roots: Vec<Root>,
        expected: usize,
        reason: Option<String>,
        #[serde(default)]
        last_attempt: i64,
    },
    Complete {
        engine: String,
        roots: Vec<Root>,
        finding: Option<MaterialFinding>,
    },
    Unavailable {
        reason: String,
    },
}
#[derive(Clone, Serialize, Deserialize)]
struct MaterialFinding {
    motif: String,
    moves: Vec<String>,
    answers: Vec<String>,
    best_cp: i64,
    played_cp: Option<i64>,
    qualification_depth: u8,
    detector_revision: String,
    qualification_revision: String,
    forced_plies: usize,
    endings: Vec<String>,
    gain: i16,
    clean: bool,
    arrows: Vec<[String; 2]>,
}
impl Material {
    fn settled(&self) -> bool {
        matches!(
            self,
            Self::Ineligible | Self::NoCandidates | Self::MatePrecedence | Self::Complete { .. }
        )
    }
}
impl Observation {
    fn scan_complete(&self) -> bool {
        !matches!(self.evaluation, Evaluation::Unavailable { .. })
            && !matches!(self.mate, Mate::Unavailable)
            && !matches!(self.material, Material::Unavailable { .. })
    }
    fn complete(&self) -> bool {
        self.scan_complete() && self.material.settled()
    }
}

// Zero-based ply 8 is 5.White. Departure is the index of the first
// unscripted move, whereas an exhausted line ends after its final ply.
const OPENING_EXCLUSION: usize = 8;
fn cutoff(game: &Game) -> usize {
    OPENING_EXCLUSION.max(game.departure.unwrap_or(game.line.moves.len()))
}

fn compare(
    board: &pgn_reader::shakmaty::Chess,
    movement: &str,
    reply: SparRootsReply,
) -> Evaluation {
    let SparRootsReply::Evaluated {
        engine,
        depth,
        lines,
    } = reply
    else {
        let reason = match reply {
            SparRootsReply::Busy {} => "busy",
            SparRootsReply::TimedOut {} => "timed_out",
            SparRootsReply::Incomplete {} => "incomplete",
            SparRootsReply::Malformed {} => "malformed",
            SparRootsReply::Invalid {} => "invalid",
            _ => "unavailable",
        };
        return Evaluation::Unavailable {
            reason: reason.into(),
        };
    };
    let roots = lines
        .iter()
        .map(|line| Root {
            first_move: line.first_move.clone(),
            score: line.score,
        })
        .collect();
    let Ok(roots) = opening_engine::rank_roots(board, roots) else {
        return Evaluation::Unavailable {
            reason: "incomplete".into(),
        };
    };
    if !(wire::QUICK_MIN_DEPTH..=wire::QUICK_MAX_DEPTH).contains(&depth)
        || engine.is_empty()
        || engine.len() > 128
    {
        return Evaluation::Unavailable {
            reason: "incompatible_profile".into(),
        };
    }
    let Some(played) = roots
        .iter()
        .find(|root| root.first_move == movement)
        .cloned()
    else {
        return Evaluation::Unavailable {
            reason: "missing_played_root".into(),
        };
    };
    let best = roots[0].clone();
    let side = if board.turn() == Color::White {
        Side::White
    } else {
        Side::Black
    };
    let best_order = best.score.order(side);
    let played_order = played.score.order(side);
    let loss_cp = match (best.score, played.score) {
        (Score::Centipawns { .. }, Score::Centipawns { .. }) => Some(best_order.1 - played_order.1),
        _ => None,
    };
    // Changes in mate outcome are significant. A different distance to the
    // same forced mate is not a centipawn loss or a separate turning point.
    let significant = loss_cp.map_or(best_order.0 > played_order.0, |loss| loss >= LOSS_CP);
    let Some(continuation) = lines
        .iter()
        .find(|line| line.first_move == best.first_move)
        .map(|line| line.variation.clone())
    else {
        return Evaluation::Unavailable {
            reason: "missing_continuation".into(),
        };
    };
    if continuation.first() != Some(&best.first_move)
        || chess::visit_route(
            &chess::Route {
                fen: chess::fen(board),
                moves: continuation.clone(),
            },
            |_, _, _| Ok(()),
        )
        .is_err()
    {
        return Evaluation::Unavailable {
            reason: "invalid_continuation".into(),
        };
    }
    Evaluation::Complete {
        engine,
        depth,
        best,
        played,
        roots,
        continuation,
        continuation_depth: None,
        illustration: None,
        significant,
        loss_cp,
    }
}

// Repetition history before the last irreversible move cannot affect the
// committed position. Keep the exact reversible suffix for Stockfish.
fn history(game: &Game, ply: usize) -> Result<wire::PositionHistory> {
    let mut start = chess::fen(&chess::position(&game.route.fen)?);
    let mut moves = Vec::new();
    let prefix = chess::Route {
        fen: game.route.fen.clone(),
        moves: game.route.moves[..ply].to_vec(),
    };
    chess::visit_route(&prefix, |_, board, movement| {
        if board.is_irreversible(movement) {
            let mut next = board.clone();
            next.play_unchecked(movement);
            start = chess::fen(&next);
            moves.clear();
        } else {
            moves.push(chess::uci(movement));
        }
        Ok(())
    })?;
    Ok(wire::PositionHistory { start, moves })
}

async fn bounded_proof<T: Send + 'static>(
    deadline: Instant,
    prove: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    ensure!(Instant::now() < deadline, "Proof deadline elapsed");
    let (sender, result) = tokio::sync::oneshot::channel();
    // The single admitted report owns at most one physical proof thread.
    // A saturated shared blocking pool cannot queue or delay this work.
    let worker = std::thread::Builder::new()
        .name("spar-review-proof".into())
        .spawn(move || {
            let outcome = if Instant::now() < deadline {
                Some(prove())
            } else {
                None
            };
            let _ = sender.send(outcome);
        })?;
    let outcome = result.await;
    worker
        .join()
        .map_err(|_| anyhow::anyhow!("Proof thread failed"))?;
    outcome?.ok_or_else(|| anyhow::anyhow!("Proof deadline elapsed"))
}

async fn observe(
    game: &Game,
    ply: usize,
    endpoint: Option<&opening_engine::Endpoint>,
    deadline: tokio::time::Instant,
) -> Result<Observation> {
    let board = chess::board_at(&game.route, ply)?;
    let played = game.route.moves[ply].clone();
    let learner = chess::color_name(board.turn()) == game.line.color;
    let position = chess::position_id(&board);
    let evaluation = if ply >= cutoff(game) {
        let reply = opening_engine::spar_roots(
            endpoint,
            chess::fen(&board),
            history(game, ply)?,
            None,
            deadline.min(tokio::time::Instant::now() + Duration::from_millis(1500)),
        )
        .await;
        compare(&board, &played, reply)
    } else {
        Evaluation::Ineligible
    };
    let (mate, material) = if learner {
        let played = played.clone();
        let proof_deadline = (tokio::time::Instant::now() + Duration::from_millis(300))
            .min(deadline)
            .into_std();
        bounded_proof(proof_deadline, move || {
            let mate = chess::mates::prove(&board, proof_deadline)
                .map(|proof| match proof {
                    Some(proof) => Mate::Complete {
                        distance: Some(proof.distance),
                        missed: !proof.accepts(&played),
                        routes: proof.routes,
                    },
                    None => Mate::Complete {
                        distance: None,
                        routes: vec![],
                        missed: false,
                    },
                })
                .unwrap_or(Mate::Unavailable);
            let material = if matches!(
                mate,
                Mate::Complete {
                    distance: Some(_),
                    ..
                }
            ) {
                Material::MatePrecedence
            } else if matches!(mate, Mate::Unavailable) {
                Material::Unavailable {
                    reason: "short_mate_unavailable".into(),
                }
            } else {
                match chess::material_candidates(&board, proof_deadline) {
                    Ok(candidates)
                        if candidates.captures.is_empty()
                            && candidates.forks.is_empty()
                            && candidates.lines.is_empty() =>
                    {
                        Material::NoCandidates
                    }
                    Ok(_) => Material::Pending {
                        engine: None,
                        roots: vec![],
                        expected: chess::legal(&board).len(),
                        last_attempt: 0,
                        reason: None,
                    },
                    Err(_) => Material::Unavailable {
                        reason: "candidate_scan_unavailable".into(),
                    },
                }
            };
            (mate, material)
        })
        .await
        .unwrap_or_else(|_| {
            (
                Mate::Unavailable,
                Material::Unavailable {
                    reason: "proof_unavailable".into(),
                },
            )
        })
    } else {
        (Mate::Ineligible, Material::Ineligible)
    };
    Ok(Observation {
        ply,
        position,
        played,
        learner,
        evaluation,
        mate,
        material,
    })
}

async fn illustrate(
    game: &Game,
    observation: &mut Observation,
    endpoint: Option<&opening_engine::Endpoint>,
    deadline: tokio::time::Instant,
) -> Result<()> {
    let Evaluation::Complete {
        engine,
        best,
        illustration,
        continuation_depth,
        significant: true,
        ..
    } = &mut observation.evaluation
    else {
        return Ok(());
    };
    if continuation_depth.is_some() || tokio::time::Instant::now() >= deadline {
        return Ok(());
    }
    let board = chess::board_at(&game.route, observation.ply)?;
    let reply = opening_engine::spar_roots(
        endpoint,
        chess::fen(&board),
        history(game, observation.ply)?,
        Some(best.first_move.clone()),
        deadline.min(tokio::time::Instant::now() + Duration::from_secs(5)),
    )
    .await;
    if let SparRootsReply::Evaluated {
        engine: identity,
        depth,
        lines,
    } = reply
    {
        if identity == *engine
            && depth == wire::FORK_COMPARISON_DEPTH
            && lines.len() == 1
            && lines[0].first_move == best.first_move
            && lines[0].variation.first() == Some(&best.first_move)
            && chess::visit_route(
                &chess::Route {
                    fen: chess::fen(&board),
                    moves: lines[0].variation.clone(),
                },
                |_, _, _| Ok(()),
            )
            .is_ok()
        {
            *illustration = Some(lines[0].variation.clone());
            *continuation_depth = Some(depth);
        }
    }
    Ok(())
}

fn material_finding(
    board: &pgn_reader::shakmaty::Chess,
    played: &str,
    engine: String,
    roots: Vec<Root>,
    deadline: Instant,
) -> Result<Material> {
    use crate::tactic_qualification::{
        self,
        material::{self, CandidateView},
    };
    let depth = wire::FORK_COMPARISON_DEPTH;
    let roots = opening_engine::rank_roots(board, roots)?;
    let evidence = tactic_qualification::Evidence::Evaluated {
        engine: engine.clone(),
        depth,
        lines: roots.clone(),
    };
    let validated =
        tactic_qualification::validated_roots(board, &chess::legal(board), depth, &evidence)?;
    let side = if board.turn() == Color::White {
        Side::White
    } else {
        Side::Black
    };
    if validated
        .first()
        .is_some_and(|root| matches!(root.score,Score::Mate{winner,..} if winner==side))
        || chess::mates::prove(board, deadline)?.is_some()
    {
        return Ok(Material::MatePrecedence);
    }
    let candidates = chess::material_candidates(board, deadline)?;
    let qualified = material::best_material(
        board,
        CandidateView {
            captures: &candidates.captures,
            forks: &candidates.forks,
            lines: &candidates.lines,
        },
        validated,
        played,
        false,
        deadline,
    )?;
    let mut finding = None;
    if let Some((choice, best_cp, _)) = qualified {
        let mut answers = vec![choice.payoff.movements[0].clone()];
        if candidates.captures.contains(&answers[0]) {
            if let Some(group) =
                tactic_qualification::same_piece_answers(board, &candidates.captures, validated)?
            {
                let mut safe = true;
                for answer in &group {
                    if material::allows_short_mate(board, answer, deadline)? {
                        safe = false;
                        break;
                    }
                }
                if safe {
                    if group.iter().any(|answer| answer == played) {
                        return Ok(Material::Complete {
                            engine,
                            roots,
                            finding: None,
                        });
                    }
                    answers = group;
                }
            }
        }
        if material::safe_material_route(
            board,
            &choice.payoff.movements,
            &choice.payoff.endings,
            deadline,
        )? {
            let played_cp = validated
                .iter()
                .find(|root| root.first_move == played)
                .and_then(|root| match root.score {
                    Score::Centipawns { .. } => Some(root.score.order(side).1),
                    _ => None,
                });
            finding = Some(MaterialFinding {
                motif: choice.motif.label().into(),
                qualification_revision: "restricted-material-depth14-v1".into(),
                forced_plies: choice.payoff.forced_plies,
                endings: choice.payoff.endings,
                gain: choice.payoff.gain,
                clean: choice.payoff.clean,
                arrows: choice.arrows,
                moves: choice.payoff.movements,
                answers,
                best_cp,
                played_cp,
                qualification_depth: depth,
                detector_revision: "ordinary-material-v1".into(),
            });
        }
    }
    Ok(Material::Complete {
        engine,
        roots,
        finding,
    })
}

async fn qualify_material(
    game: &Game,
    mut observation: Observation,
    endpoint: Option<&opening_engine::Endpoint>,
    writer: &writer::Writer,
    address: &Address,
    generation: i64,
    deadline: tokio::time::Instant,
) -> Result<()> {
    let Material::Pending {
        mut engine,
        mut roots,
        expected,
        ..
    } = observation.material.clone()
    else {
        return Ok(());
    };
    let board = chess::board_at(&game.route, observation.ply)?;
    let mut legal = chess::legal(&board);
    legal.sort();
    ensure!(
        legal.len() == expected
            && roots.len() <= expected
            && roots
                .iter()
                .zip(&legal)
                .all(|(root, movement)| root.first_move == *movement),
        "Incompatible retained restricted roots"
    );
    let history = history(game, observation.ply)?;
    for movement in legal.iter().skip(roots.len()) {
        if tokio::time::Instant::now() >= deadline || *writer.stopping().borrow() {
            return Ok(());
        }
        let reply = opening_engine::spar_roots(
            endpoint,
            chess::fen(&board),
            history.clone(),
            Some(movement.clone()),
            deadline.min(tokio::time::Instant::now() + Duration::from_secs(5)),
        )
        .await;
        let mut reason = None;
        match reply {
            SparRootsReply::Evaluated {
                engine: identity,
                depth,
                lines,
            } if depth == wire::FORK_COMPARISON_DEPTH
                && !identity.is_empty()
                && identity.len() <= 128
                && lines.len() == 1
                && lines[0].first_move == *movement
                && !matches!(lines[0].score, Score::Mate { moves: 0, .. }) =>
            {
                if engine.as_ref().is_some_and(|saved| saved != &identity) {
                    engine = None;
                    roots.clear();
                    reason = Some("engine_changed".into());
                } else {
                    engine = Some(identity);
                    roots.push(Root {
                        first_move: movement.clone(),
                        score: lines[0].score,
                    });
                }
            }
            SparRootsReply::Busy {} => reason = Some("busy".into()),
            SparRootsReply::TimedOut {} => reason = Some("timed_out".into()),
            SparRootsReply::Malformed {} => reason = Some("malformed".into()),
            SparRootsReply::Invalid {} => reason = Some("invalid".into()),
            SparRootsReply::Incomplete {} => reason = Some("incomplete".into()),
            SparRootsReply::Unavailable {} => reason = Some("unavailable".into()),
            _ => reason = Some("incompatible_frame".into()),
        }
        observation.material = Material::Pending {
            engine: engine.clone(),
            roots: roots.clone(),
            expected,
            last_attempt: generation,
            reason: reason.clone(),
        };
        save(
            writer,
            address.clone(),
            game.revision,
            Some(generation),
            observation.clone(),
            false,
            deadline,
        )
        .await?;
        if reason.is_some() {
            return Ok(());
        }
        tokio::time::sleep_until(
            deadline.min(tokio::time::Instant::now() + Duration::from_millis(100)),
        )
        .await;
    }
    let Some(identity) = engine else {
        return Ok(());
    };
    let played = observation.played.clone();
    let proof_deadline = (tokio::time::Instant::now() + Duration::from_millis(500))
        .min(deadline)
        .into_std();
    let proof = bounded_proof(proof_deadline, move || {
        material_finding(&board, &played, identity, roots, proof_deadline)
    })
    .await
    .and_then(|result| result);
    observation.material = match proof {
        Ok(material) => material,
        Err(_) => {
            let Material::Pending { engine, roots, .. } = observation.material else {
                unreachable!()
            };
            Material::Pending {
                engine,
                roots,
                expected,
                last_attempt: generation,
                reason: Some("proof_unavailable".into()),
            }
        }
    };
    save(
        writer,
        address.clone(),
        game.revision,
        Some(generation),
        observation,
        false,
        deadline,
    )
    .await
}

fn address(db: &Connection, input: &Address) -> Result<Game> {
    ensure!(db::dataset(db)? == input.dataset, "Stale dataset");
    ensure!(
        !input.game.is_empty() && input.game.len() <= 128,
        "Invalid game address"
    );
    let payload: Option<String> = db.query_row(
        "SELECT CASE WHEN octet_length(payload)<=?2 THEN json_object('id',id,'revision',revision,'route',payload->'route',
         'line',json_object('color',payload->>'$.line.color','moves',payload->'$.line.moves'),
         'departure',payload->'departure','result',payload->'result') END FROM spar_games WHERE id=?1",
        (&input.game, optional_read::MAX_JSON),
        |row| row.get(0),
    )?;
    Ok(serde_json::from_str(&payload.ok_or(optional_read::Unavailable)?)?)
}

fn observation(db: &Connection, game: &str, ply: usize) -> Result<Option<Observation>> {
    let saved = db.query_row(
        "SELECT CASE WHEN octet_length(payload)<=?4 THEN payload END
         FROM spar_review_observations WHERE game=?1 AND ply=?2 AND profile=?3",
        (game, ply, PROFILE, OBSERVATION_BYTES),
        |row| row.get::<_, Option<String>>(0),
    ).optional()?;
    saved.map(|value| Ok(serde_json::from_str(&value.ok_or(optional_read::Unavailable)?)?)).transpose()
}

fn observations(db: &Connection, game: &Game) -> Result<Vec<Observation>> {
    let mut query = db.prepare(
        "SELECT CASE WHEN octet_length(payload)<=?3 THEN payload END
         FROM spar_review_observations WHERE game=?1 AND profile=?2 ORDER BY ply LIMIT 128",
    )?;
    let rows = query.query_map((&game.id, PROFILE, OBSERVATION_BYTES), |row| row.get::<_, Option<String>>(0))?;
    rows.map(|row| Ok(serde_json::from_str(&row?.ok_or(optional_read::Unavailable)?)?)).collect()
}

fn run_state(db: &Connection, game: &Game) -> Result<Option<(i64, String, String)>> {
    Ok(db
        .query_row(
            "SELECT generation,process,status FROM spar_review_runs WHERE game=?1 AND revision=?2 AND profile=?3",
            (&game.id, game.revision,PROFILE),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?)
}

fn report(
    db: &Connection,
    input: &Address,
    authorize: impl FnOnce(&Game, &[&Observation]) -> Result<()>,
) -> Result<Value> {
    let game = address(db, input)?;
    ensure!(game.result.is_some(), "Game still active");
    let run = run_state(db, &game)?;
    let observed = observations(db, &game)?;
    let total = game.route.moves.len().min(MAX_PLIES);
    let eligible = total.saturating_sub(cutoff(&game));
    let scored = observed
        .iter()
        .filter(|item| matches!(item.evaluation, Evaluation::Complete { .. }))
        .count();
    let mate_total = (0..total)
        .filter(|ply| (*ply % 2 == 0) == (game.line.color == "white"))
        .count();
    let material_checked = observed
        .iter()
        .filter(|item| item.learner && item.material.settled())
        .count();
    let mate_checked = observed
        .iter()
        .filter(|item| matches!(item.mate, Mate::Complete { .. }))
        .count();
    let (generation, status) = match run {
        Some((generation, process, status))
            if status == "pending"
                && (process != *PROCESS
                    || ACTIVE_RUN.lock().expect("review identity").as_ref()
                        != Some(&(input.dataset.clone(), game.id.clone(), generation))) =>
        {
            (generation, "interrupted".into())
        }
        Some((generation, _, status)) if status == "complete" && total < game.route.moves.len() => {
            (generation, "capped".into())
        }
        Some((generation, _, status)) => (generation, status),
        None => (0, "not_started".into()),
    };
    let converted = |item: &Observation| {
        if !item.learner
            || item.ply == 0
            || matches!(
                item.material,
                Material::Complete {
                    finding: Some(_),
                    ..
                }
            )
            || matches!(item.mate, Mate::Complete { missed: true, .. })
        {
            return false;
        }
        let Evaluation::Complete {
            engine,
            depth,
            played,
            significant: false,
            loss_cp,
            ..
        } = &item.evaluation
        else {
            return false;
        };
        let side = if game.line.color == "white" {
            Side::White
        } else {
            Side::Black
        };
        if !loss_cp.is_some_and(|loss| loss <= 30) || played.score.order(side) < (0, 150) {
            return false;
        }
        observed.iter().any(|prior| prior.ply + 1 == item.ply && !prior.learner &&
            matches!(&prior.evaluation, Evaluation::Complete { engine: previous_engine, depth: previous_depth, significant: true, .. }
                if previous_engine == engine && previous_depth == depth))
    };
    let mut failures = std::collections::BTreeMap::<String, usize>::new();
    let mut root_checked = 0;
    let mut root_expected = 0;
    let mut material_failures = std::collections::BTreeMap::<String, usize>::new();
    for item in &observed {
        match &item.material {
            Material::Pending {
                reason,
                roots,
                expected,
                ..
            } => {
                root_checked += roots.len();
                root_expected += expected;
                *material_failures
                    .entry(
                        reason
                            .clone()
                            .unwrap_or_else(|| "qualification_pending".into()),
                    )
                    .or_default() += 1
            }
            Material::Unavailable { reason } => {
                *material_failures.entry(reason.clone()).or_default() += 1
            }
            _ => {}
        }
        if let Evaluation::Unavailable { reason } = &item.evaluation {
            *failures.entry(reason.clone()).or_default() += 1;
        }
    }
    let mut moments = Vec::new();
    // Group nearby evaluation losses by mover and keep the more significant
    // episode. Exact mate misses are attached to their own addressed ply.
    let mut candidates = observed
        .iter()
        .filter(|item| {
            matches!(
                item.evaluation,
                Evaluation::Complete {
                    significant: true,
                    ..
                }
            ) || matches!(item.mate, Mate::Complete { missed: true, .. })
                || matches!(
                    item.material,
                    Material::Complete {
                        finding: Some(_),
                        ..
                    }
                )
                || converted(item)
        })
        .collect::<Vec<_>>();
    let rank = |item: &Observation| match item.evaluation {
        Evaluation::Complete {
            significant: true,
            loss_cp,
            ..
        } => (true, loss_cp.is_none(), loss_cp.unwrap_or(0)),
        _ => (false, false, 0),
    };
    candidates.sort_by_key(|item| {
        std::cmp::Reverse((
            matches!(item.mate, Mate::Complete { missed: true, .. })
                || matches!(
                    item.material,
                    Material::Complete {
                        finding: Some(_),
                        ..
                    }
                ),
            rank(item),
        ))
    });
    let mut chosen: Vec<&Observation> = vec![];
    for item in candidates {
        let exact_tactic = matches!(item.mate, Mate::Complete { missed: true, .. })
            || matches!(
                item.material,
                Material::Complete {
                    finding: Some(_),
                    ..
                }
            );
        if !exact_tactic
            && !converted(item)
            && chosen
                .iter()
                .any(|prior| prior.learner == item.learner && prior.ply.abs_diff(item.ply) <= 2)
        {
            continue;
        }
        chosen.push(item);
        if chosen.len() == MAX_MOMENTS {
            break;
        }
    }
    chosen.sort_by_key(|item| item.ply);
    authorize(&game, &chosen)?;
    for item in chosen {
        let mut moment = json!(item);
        moment["converted"] = json!(converted(item));
        if let Some(evaluation) = moment["evaluation"].as_object_mut() {
            evaluation.remove("roots");
        }
        if let Some(material) = moment["material"].as_object_mut() {
            material.remove("roots");
        }
        moments.push(moment);
    }
    let section = |count, expected| {
        if count == expected && total == game.route.moves.len() {
            "complete"
        } else if status == "pending" {
            "pending"
        } else {
            "partial"
        }
    };
    Ok(
        json!({"game":game.id,"revision":game.revision,"generation":generation,"status":status,
        "profile":PROFILE,"processed":observed.len(),"total":total,"game_plies":game.route.moves.len(),
        "evaluation":{"status":section(scored,eligible),"checked":scored,"eligible":eligible,"cutoff":cutoff(&game),"failures":failures},
        "short_mates":{"status":section(mate_checked,mate_total),"checked":mate_checked,"eligible":mate_total},
        "material_tactics":{"status":section(material_checked,mate_total),"checked":material_checked,"eligible":mate_total,"exchange":"unsupported","failures":material_failures,"pending_roots_checked":root_checked,"pending_roots_expected":root_expected},"moments":moments}),
    )
}

async fn report_write<T: Send + 'static>(
    writer: &writer::Writer,
    deadline: tokio::time::Instant,
    apply: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T> + Send + 'static,
) -> Result<T> {
    writer.optional_transaction(deadline.into_std(), apply).await
}

async fn save(
    writer: &writer::Writer,
    input: Address,
    revision: i64,
    generation: Option<i64>,
    observation: Observation,
    preserve_material: bool,
    deadline: tokio::time::Instant,
) -> Result<()> {
    report_write(writer, deadline, move |tx| {
            let current = address(tx, &input)?;
            ensure!(current.revision >= revision, "Stale game");
            ensure!(current.route.moves.get(observation.ply) == Some(&observation.played), "Stale played move");
            ensure!(chess::position_id(&chess::board_at(&current.route, observation.ply)?) == observation.position, "Stale position");
            if let Some(generation) = generation {
                ensure!(current.revision == revision && run_state(tx, &current)? == Some((generation, PROCESS.clone(), "pending".into())), "Stale generation");
            }
            let mut observation = observation;
            if let Some(prior) = self::observation(tx, &current.id, observation.ply)? {
                if !matches!(prior.evaluation, Evaluation::Unavailable { .. }) {
                    let previous = prior.evaluation;
                    if !matches!(&observation.evaluation,Evaluation::Complete{continuation_depth:Some(_),..}) {
                        observation.evaluation=previous;
                    }
                }
                if !matches!(prior.mate, Mate::Unavailable) { observation.mate = prior.mate; }
                if preserve_material || prior.material.settled() || (matches!(prior.material,Material::Pending{..}) &&
                    matches!(observation.material,Material::Unavailable{..})) { observation.material=prior.material; }
            }
            let payload = serde_json::to_string(&observation)?;
            ensure!(payload.len() <= OBSERVATION_BYTES, optional_read::Unavailable);
            tx.execute("INSERT INTO spar_review_observations VALUES (?1,?2,?3,?4,?5,?6,?7)
                ON CONFLICT(game,ply,profile) DO UPDATE SET payload=excluded.payload,complete=excluded.complete
                WHERE position=excluded.position AND played=excluded.played",
                (&current.id, observation.ply, PROFILE, &observation.position, &observation.played, payload,observation.complete()))?;
            Ok(())
    }).await
}

async fn finish(
    writer: &writer::Writer,
    input: Address,
    revision: i64,
    generation: i64,
    deadline: tokio::time::Instant,
) -> Result<()> {
    report_write(writer, deadline, move |tx| {
        let game = address(tx, &input)?;
        ensure!(game.revision == revision, "Stale game");
        let (observed,complete):(usize,usize)=tx.query_row(
            "SELECT count(*),coalesce(sum(complete),0) FROM spar_review_observations WHERE game=?1 AND profile=?2",
            (&game.id,PROFILE),|row|Ok((row.get(0)?,row.get(1)?)))?;
        let status = if complete == game.route.moves.len().min(MAX_PLIES) { "complete" }
            else if observed==0 { "failed" } else { "partial" };
        tx.execute("UPDATE spar_review_runs SET status=?1 WHERE game=?2 AND revision=?3 AND generation=?4 AND process=?5 AND profile=?6 AND status='pending'",
            (status, &game.id, revision, generation, PROCESS.as_str(),PROFILE))?;
        Ok(())
    }).await
}

pub(crate) struct Offer {
    path: PathBuf,
    writer: writer::Writer,
    endpoint: Option<opening_engine::Endpoint>,
}

impl Offer {
    pub(crate) fn new(
        path: PathBuf,
        writer: writer::Writer,
        endpoint: Option<opening_engine::Endpoint>,
    ) -> Self {
        Self { path, writer, endpoint }
    }

    // Admission is disposable and never delays the accepted game receipt.
    // A finished game may wait for the one running ply in a single bounded slot.
    pub(crate) fn offer(self, input: Start) {
        let Self { path, writer, endpoint } = self;
        let end = tokio::time::Instant::now() + JOB_LIMIT;
        if *writer.stopping().borrow() {
            return;
        }
        if let Ok(slot) = SLOT.clone().try_acquire_owned() {
            tokio::spawn(async move {
                let _ = start_admitted(path, writer, endpoint, input, slot, end, None).await;
            });
        } else if input.ply.is_none() {
            if let Ok(queued) = FINISHED_WAIT.clone().try_acquire_owned() {
                tokio::spawn(async move {
                    let _queued = queued;
                    if let Ok(Ok(slot)) = tokio::time::timeout_at(
                        end.min(tokio::time::Instant::now() + Duration::from_secs(6)),
                        SLOT.clone().acquire_owned(),
                    )
                    .await
                    {
                        let _ = start_admitted(path, writer, endpoint, input, slot, end, None).await;
                    }
                });
            }
        }
    }
}

#[cfg(test)]
pub(super) fn finished_wait_available() -> bool {
    FINISHED_WAIT.available_permits() == 1
}

#[cfg(test)]
pub(super) async fn hold_finished_wait() -> tokio::sync::OwnedSemaphorePermit {
    FINISHED_WAIT.clone().acquire_owned().await.expect("test finished queue")
}

pub(crate) async fn start(
    path: PathBuf,
    writer: writer::Writer,
    endpoint: Option<opening_engine::Endpoint>,
    received: tokio::time::Instant,
    admission: optional_read::Admission,
    input: Start,
) -> crate::http_result::ApiResult {
    let end = received + JOB_LIMIT;
    let Ok(slot) = SLOT.clone().try_acquire_owned() else {
        return Ok(axum::Json(json!({"status":"busy"})));
    };
    start_admitted(path, writer, endpoint, input, slot, end, Some(admission)).await
}

async fn start_admitted(
    path: PathBuf,
    writer: writer::Writer,
    endpoint: Option<opening_engine::Endpoint>,
    input: Start,
    slot: tokio::sync::OwnedSemaphorePermit,
    end: tokio::time::Instant,
    request: Option<optional_read::Admission>,
) -> crate::http_result::ApiResult {
    let deadline = end - FINALIZE_RESERVE;
    let address = Address {
        dataset: input.dataset,
        game: input.game,
    };
    let query = address.clone();
    let ply = input.ply;
    let retry = input.retry_generation;
    // An internal offer has no HTTP body. Its own clock already includes the
    // finished-game wait. An HTTP request must keep its original permit.
    let admission = match request {
        Some(admitted) => admitted,
        None => optional_read::Admission::new(
            Reader::SparReport, deadline.into_std().min(Reader::SparReport.deadline()),
        ).map_err(crate::http_result::ApiError)?,
    };
    let (game, observed, prior) =
        admission.project(path, optional_read::VM_BUDGET, move |db, _| {
            let game = self::address(db, &query)?;
            let (observed,prior)=if let Some(ply)=ply {
                (observation(db, &game.id, ply)?.into_iter().collect(), None)
            } else { (observations(db,&game)?,run_state(db,&game)?) };
            Ok((game,observed,prior))
        }, |v,_,_| Ok(v))
        .await
        .map_err(crate::http_result::ApiError)?;
    if let Some(ply) = ply {
        if ply >= game.route.moves.len() || ply >= MAX_PLIES {
            return Err(crate::http_result::ApiError(anyhow::anyhow!("Invalid committed ply")));
        }
        if game.result.is_some()
            || observed
                .iter()
                .any(|item| item.ply == ply && item.scan_complete())
        {
            return Ok(axum::Json(json!({"status":"settled"})));
        }
    } else {
        if game.result.is_none() {
            return Err(crate::http_result::ApiError(anyhow::anyhow!("Game still active")));
        }
    }
    let revision = game.revision;
    let generation = if ply.is_none() {
        let query = address.clone();
        let admitted = report_write(&writer, deadline, move |tx| {
            let game = self::address(tx, &query)?;
            ensure!(game.revision == revision && game.result.is_some(), "Stale game");
            let current = run_state(tx, &game)?;
            if let Some((generation, _, status)) = &current {
                if current != prior || status == "complete" ||
                    (retry != Some(*generation) && !(retry.is_none() && status == "pending")) {
                    let displayed = if status == "complete" && game.route.moves.len() > MAX_PLIES { "capped" } else { status };
                    return Ok(Err((displayed.to_owned(), *generation)));
                }
            } else if retry.is_some() || prior.is_some() {
                return Ok(Err(("not_started".into(), 0)));
            }
            let next = current.map_or(1, |row| row.0 + 1);
            tx.execute("INSERT INTO spar_review_runs VALUES (?1,?2,?3,?4,?5,'pending')
                ON CONFLICT(game,profile) DO UPDATE SET revision=excluded.revision,generation=excluded.generation,process=excluded.process,status='pending'",
                (&game.id, PROFILE, revision, next, PROCESS.as_str()))?;
            Ok(Ok(next))
        }).await.map_err(crate::http_result::ApiError)?;
        match admitted {
            Ok(generation) => Some(generation),
            Err((status, generation)) => {
                return Ok(axum::Json(json!({"status":status,"generation":generation})));
            }
        }
    } else {
        None
    };
    if let Some(generation) = generation {
        *ACTIVE_RUN.lock().expect("review identity") =
            Some((address.dataset.clone(), address.game.clone(), generation));
    }
    tokio::spawn(async move {
        let _slot = slot;
        let _running = RunningReview;
        let mut stopping = writer.stopping();
        let mut observed = observed;
        let range = ply.map_or(0..game.route.moves.len().min(MAX_PLIES), |ply| ply..ply + 1);
        for ply in range {
            if *stopping.borrow_and_update() || tokio::time::Instant::now() >= deadline {
                break;
            }
            if observed
                .iter()
                .any(|item| item.ply == ply && item.scan_complete())
            {
                continue;
            }
            let result = observe(&game, ply, endpoint.as_ref(), deadline).await;
            let Ok(observation) = result else {
                break;
            };
            let mut observation = observation;
            if let Some(previous) = observed.iter().find(|item| item.ply == ply) {
                if matches!(previous.material, Material::Pending { .. })
                    || previous.material.settled()
                {
                    observation.material = previous.material.clone();
                }
                if !matches!(previous.evaluation, Evaluation::Unavailable { .. }) {
                    observation.evaluation = previous.evaluation.clone();
                }
                if !matches!(previous.mate, Mate::Unavailable) {
                    observation.mate = previous.mate.clone();
                }
            }
            if save(
                &writer,
                address.clone(),
                revision,
                generation,
                observation.clone(),
                false,
                deadline,
            )
            .await
            .is_err()
            {
                break;
            }
            observed.retain(|item| item.ply != ply);
            observed.push(observation);
            tokio::time::sleep_until(
                deadline.min(tokio::time::Instant::now() + Duration::from_millis(100)),
            )
            .await;
        }
        if let Some(generation) = generation {
            // Prefer least recently tried frames, then large observed losses. A
            // generation offers at most three candidate positions and retains
            // every completed restricted root across retries.
            observed.sort_by_key(|item| {
                let last_attempt = match item.material {
                    Material::Pending { last_attempt, .. } => last_attempt,
                    _ => i64::MAX,
                };
                let loss = match &item.evaluation {
                    Evaluation::Complete {
                        significant: true,
                        loss_cp,
                        ..
                    } => loss_cp.unwrap_or(i64::MAX),
                    _ => 0,
                };
                (last_attempt, std::cmp::Reverse(loss), item.ply)
            });
            for item in observed
                .iter()
                .cloned()
                .filter(|item| matches!(item.material, Material::Pending { .. }))
                .take(3)
            {
                if tokio::time::Instant::now() >= deadline || *stopping.borrow_and_update() {
                    break;
                }
                if qualify_material(
                    &game,
                    item,
                    endpoint.as_ref(),
                    &writer,
                    &address,
                    generation,
                    deadline,
                )
                .await
                .is_err()
                {
                    break;
                }
            }
            let mut candidates = observed
                .into_iter()
                .filter(|item| {
                    matches!(
                        item.evaluation,
                        Evaluation::Complete {
                            significant: true,
                            continuation_depth: None,
                            ..
                        }
                    )
                })
                .collect::<Vec<_>>();
            candidates.sort_by_key(|item| {
                std::cmp::Reverse(match item.evaluation {
                    Evaluation::Complete { loss_cp, .. } => {
                        (loss_cp.is_none(), loss_cp.unwrap_or(0))
                    }
                    _ => (false, 0),
                })
            });
            for mut item in candidates.into_iter().take(MAX_MOMENTS) {
                if tokio::time::Instant::now() >= deadline || *stopping.borrow_and_update() {
                    break;
                }
                if illustrate(&game, &mut item, endpoint.as_ref(), deadline)
                    .await
                    .is_err()
                {
                    break;
                }
                if matches!(
                    item.evaluation,
                    Evaluation::Complete {
                        continuation_depth: Some(_),
                        ..
                    }
                ) {
                    // The material phase may have saved a newer checkpoint;
                    // preserve it when adding the independent illustration.
                    if save(
                        &writer,
                        address.clone(),
                        revision,
                        Some(generation),
                        item,
                        true,
                        deadline,
                    )
                    .await
                    .is_err()
                    {
                        break;
                    }
                }
            }
            let _ = finish(&writer, address, revision, generation, end).await;
        }
    });
    Ok(axum::Json(
        json!({"status":"pending","generation":generation}),
    ))
}

// Scope disclosure to the moments actually returned. Every alternative
// starts at its own game ply. Subsequent proof moves can disclose later
// positions even when the root is unrelated to the issued exercise.
fn moment_positions(
    game: &Game,
    chosen: &[&Observation],
    stopped: &dyn Fn() -> bool,
) -> Result<Vec<String>> {
    let mut positions = Vec::new();
    let mut board = chess::position(&game.route.fen)?;
    // Once the named line can extend beyond the fixed opening exclusion,
    // even an empty report can identify its departure via eligible counts.
    if game.line.moves.len() > OPENING_EXCLUSION {
        let end = game.departure.map_or(game.line.moves.len(), |ply| ply.saturating_add(1));
        ensure!(end <= 64, optional_read::Unavailable);
        let mut prefix = board.clone();
        for movement in game.route.moves.iter().take(end) {
            ensure!(!stopped(), optional_read::Unavailable);
            positions.push(chess::position_id(&prefix));
            prefix.play_unchecked(chess::parse_move(&prefix, movement)?);
        }
    }
    let mut cursor = 0;
    for item in chosen {
        ensure!(item.ply < MAX_PLIES && game.route.moves.get(item.ply) == Some(&item.played),
            optional_read::Unavailable);
        while cursor < item.ply {
            ensure!(!stopped(), optional_read::Unavailable);
            board.play_unchecked(chess::parse_move(&board, &game.route.moves[cursor])?);
            cursor += 1;
        }
        ensure!(positions.len() < chess::MAX_PLIES && item.position == chess::position_id(&board), optional_read::Unavailable);
        positions.push(item.position.clone());
        let mut visit = |moves: &[String]| -> Result<()> {
            ensure!(!stopped() && moves.len() <= chess::MAX_PLIES, optional_read::Unavailable);
            let mut branch = board.clone();
            for movement in moves.iter().take(moves.len().saturating_sub(1)) {
                ensure!(!stopped() && positions.len() < chess::MAX_PLIES, optional_read::Unavailable);
                branch.play_unchecked(chess::parse_move(&branch, movement)?);
                positions.push(chess::position_id(&branch));
            }
            Ok(())
        };
        if let Evaluation::Complete { continuation, illustration, .. } = &item.evaluation {
            visit(continuation)?;
            if let Some(line) = illustration { visit(line)?; }
        }
        if let Mate::Complete { routes, .. } = &item.mate {
            for line in routes { visit(line)?; }
        }
        if let Material::Complete { finding: Some(finding), .. } = &item.material {
            visit(&finding.moves)?;
        }
    }
    Ok(positions)
}

pub(crate) async fn status(
    path: PathBuf,
    input: Address,
    authorize: super::ReportAuthorization,
) -> crate::http_result::ViewResult {
    optional_read::read_until(Reader::SparReport, path, move |db, stopped| {
        db::Database::with_read_snapshot(db, |tx| report(tx, &input, |game, chosen| {
            let positions = moment_positions(game, chosen, stopped)?;
            if positions.is_empty() { return Ok(()); }
            authorize(tx, &positions)
        }))
    })
    .await
    .map(crate::json_view::json_view)
    .map_err(crate::http_result::ApiError)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(color: &str, setup: usize, departure: Option<usize>) -> Game {
        Game {
            id: "fixture".into(),
            revision: 0,
            line: Setup {
                color: color.into(),
                moves: vec!["e2e4".into(); setup],
            },
            route: chess::Route {
                fen: String::new(),
                moves: vec![],
            },
            result: Some("ended".into()),
            departure,
        }
    }
    #[test]
    fn proof_completes_with_a_saturated_shared_pool_and_respects_expiry() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()?;
        runtime.block_on(async {
            let (release, held) = std::sync::mpsc::channel();
            let (started, ready) = tokio::sync::oneshot::channel();
            let occupied = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                let _ = held.recv_timeout(Duration::from_secs(2));
            });
            ready.await?;
            let deadline = Instant::now() + Duration::from_millis(500);
            let value = bounded_proof(deadline, || 42).await?;
            assert_eq!(value, 42);
            assert!(Instant::now() < deadline);
            assert!(!occupied.is_finished());
            let expired = bounded_proof(Instant::now(), || panic!("expired proof ran")).await;
            assert!(expired.is_err());
            release.send(())?;
            occupied.await?;
            Ok(())
        })
    }

    #[test]
    fn cutoff_is_zero_based_for_both_sides_and_setup_parities() {
        for color in ["white", "black"] {
            assert_eq!(cutoff(&fixture(color, 3, None)), 8);
            assert_eq!(cutoff(&fixture(color, 9, None)), 9);
            assert_eq!(cutoff(&fixture(color, 10, None)), 10);
            assert_eq!(cutoff(&fixture(color, 20, Some(4))), 8);
            assert_eq!(cutoff(&fixture(color, 20, Some(11))), 11);
        }
    }
    #[test]
    fn material_confirmation_requires_all_restricted_roots_and_a_real_capture() -> Result<()> {
        let board = chess::position("4k3/8/8/n7/8/8/8/R3K3 w - - 0 1")?;
        let frame = |best: i32| {
            chess::legal(&board)
                .into_iter()
                .map(|movement| Root {
                    score: Score::Centipawns {
                        white: if movement == "a1a5" { best } else { 0 },
                    },
                    first_move: movement,
                })
                .collect::<Vec<_>>()
        };
        let result = material_finding(
            &board,
            "e1e2",
            "fixture".into(),
            frame(400),
            Instant::now() + Duration::from_secs(2),
        )?;
        assert!(
            matches!(result,Material::Complete{finding:Some(MaterialFinding{ref motif,ref answers,..}),..}
            if motif=="Hanging piece" && answers==&["a1a5"])
        );
        assert!(matches!(
            material_finding(
                &board,
                "e1e2",
                "fixture".into(),
                frame(20),
                Instant::now() + Duration::from_secs(2)
            )?,
            Material::Complete { finding: None, .. }
        ));
        let mut incomplete = frame(400);
        incomplete.retain(|root| root.first_move != "e1e2");
        assert!(
            material_finding(
                &board,
                "e1e2",
                "fixture".into(),
                incomplete,
                Instant::now() + Duration::from_secs(2)
            )
            .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn oversized_review_observation_is_unavailable() -> Result<()> {
        let _lock = TEST_LOCK.lock().await;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("observation-size.sqlite");
        let db = db::Database::init(&path)?;
        let mut game = fixture("white", 0, None);
        game.route.moves.push("e2e4".into());
        let address = Address { dataset: db::dataset(&db)?, game: game.id.clone() };
        db.execute("INSERT INTO spar_games VALUES (?1,0,?2)", (&game.id, serde_json::to_string(&game)?))?;
        let item = Observation {
            ply: 0, position: String::new(), played: "e2e4".into(), learner: true,
            evaluation: Evaluation::Ineligible, mate: Mate::Ineligible, material: Material::Ineligible,
        };
        let mut payload = serde_json::to_value(item)?;
        payload["padding"] = json!("é".repeat(1024 * 1024));
        db.execute(
            "INSERT INTO spar_review_observations VALUES (?1,0,?2,'','e2e4',?3,1)",
            (&game.id, PROFILE, serde_json::to_string(&payload)?),
        )?;
        let result = status(path, address, crate::db::interactive::opening_reads::authorize_spar_report).await;
        assert!(matches!(result, Err(e) if e.0.is::<optional_read::Unavailable>()));
        Ok(())
    }

    #[tokio::test]
    async fn optional_writer_late_spar_review_preserves_pending_generation() -> Result<()> {
        let _lock = TEST_LOCK.lock().await;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("finish.sqlite");
        let db = db::Database::init(&path)?;
        let game = fixture("white", 0, None);
        let address = Address {
            dataset: db::dataset(&db)?,
            game: game.id.clone(),
        };
        db.execute(
            "INSERT INTO spar_games VALUES (?1,0,?2)",
            (&game.id, serde_json::to_string(&game)?),
        )?;
        db.execute(
            "INSERT INTO spar_review_runs VALUES (?1,?2,0,1,?3,'pending')",
            (&game.id, PROFILE, PROCESS.as_str()),
        )?;
        let (sent, entered) = std::sync::mpsc::channel();
        db.update_hook(Some(move |_, _: &str, table: &str, _| {
            if table == "spar_review_runs" {
                let _ = sent.send(());
                std::thread::sleep(Duration::from_millis(75));
            }
        }));
        let writer = writer::Writer::start(db, None)?;
        let result = finish(
            &writer,
            address,
            0,
            1,
            tokio::time::Instant::now() + Duration::from_secs(2),
        )
        .await;
        entered.try_recv()?;
        let read = db::Database::read(&path)?;
        assert_eq!(
            run_state(&read, &game)?,
            Some((1, PROCESS.clone(), "pending".into()))
        );
        assert!(result.unwrap_err().is::<writer::Unavailable>());
        Ok(())
    }

    #[tokio::test]
    async fn report_write_expires_while_waiting_for_the_real_writer() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = db::Database::init(&dir.path().join("deadline.sqlite"))?;
        let writer = writer::Writer::start(db, None)?;
        let (entered, claimed) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let held = writer.submit(false, move |_| {
            let _ = entered.send(());
            blocked.recv_timeout(Duration::from_secs(1))?;
            Ok(())
        })?;
        claimed.await?;
        let result = tokio::time::timeout(
            Duration::from_millis(300),
            report_write(
                &writer,
                tokio::time::Instant::now() + Duration::from_millis(30),
                |tx| {
                    tx.execute_batch("CREATE TABLE unexpected_late_report(id INTEGER)")?;
                    Ok(())
                },
            ),
        )
        .await;
        release.send(())?;
        held.wait().await?;
        assert!(result?.is_err());
        assert_eq!(
            writer
                .foreground(|db| Ok(db.query_row(
                    "SELECT count(*) FROM sqlite_schema WHERE name='unexpected_late_report'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?))
                .await?,
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn settled_scan_cap_is_terminal_for_a_longer_game() -> Result<()> {
        let _lock = TEST_LOCK.lock().await;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("capped.sqlite");
        let db = db::Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        let mut game = fixture("white", 0, None);
        game.route.moves = ["g1f3", "g8f6", "f3g1", "f6g8"]
            .iter()
            .cycle()
            .take(MAX_PLIES + 1)
            .map(|m| m.to_string())
            .collect();
        db.execute(
            "INSERT INTO spar_games VALUES (?1,0,?2)",
            (&game.id, serde_json::to_string(&game)?),
        )?;
        db.execute(
            "INSERT INTO spar_review_runs VALUES (?1,?2,0,1,?3,'pending')",
            (&game.id, PROFILE, PROCESS.as_str()),
        )?;
        for (ply, played) in game.route.moves.iter().take(MAX_PLIES).enumerate() {
            let item = Observation {
                ply,
                position: String::new(),
                played: played.clone(),
                learner: ply % 2 == 0,
                evaluation: Evaluation::Ineligible,
                mate: Mate::Ineligible,
                material: Material::Ineligible,
            };
            db.execute(
                "INSERT INTO spar_review_observations VALUES (?1,?2,?3,'',?4,?5,1)",
                (
                    &game.id,
                    ply,
                    PROFILE,
                    played,
                    serde_json::to_string(&item)?,
                ),
            )?;
        }
        let writer = writer::Writer::start(db, None)?;
        let addr = Address {
            dataset: dataset.clone(),
            game: game.id.clone(),
        };
        finish(
            &writer,
            addr.clone(),
            0,
            1,
            tokio::time::Instant::now() + Duration::from_secs(2),
        )
        .await?;
        let view = report(&db::Database::read(&path)?, &addr, |_, _| Ok(()))?;
        assert_eq!(view["status"], "capped");
        assert_eq!(view["processed"], MAX_PLIES);
        assert_eq!(view["evaluation"]["status"], "partial");
        let reply = start(
            path,
            writer,
            None, tokio::time::Instant::now(), super::super::tests::report_admission()?,
            Start {
                dataset,
                game: game.id,
                ply: None,
                retry_generation: Some(1),
            },
        )
        .await
        .map_err(|e| e.0)?
        .0;
        assert_eq!(reply, json!({"status":"capped","generation":1}));
        Ok(())
    }

    #[tokio::test]
    async fn retained_game_review_is_resumable_and_preserves_unrelated_effects() -> Result<()> {
        let _lock = TEST_LOCK.lock().await;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("review.sqlite");
        let db = db::Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        let mut game = fixture("white", 2, None);
        game.route.moves = [
            "e2e4", "e7e5", "g1f3", "b8c6", "f1b5", "a7a6", "b5a4", "g8f6", "e1g1",
        ]
        .map(String::from)
        .to_vec();
        game.line.moves = game.route.moves[..2].to_vec();
        game.revision = 10;
        let mut payload = json!(&game);
        payload["line"]["id"] = json!("line");
        payload["line"]["name"] = json!("Line");
        payload["line"]["repertoire"] = json!("book");
        payload["model_moves"] = json!([]);
        payload["timing"] = json!([]);
        payload["draw_claim"] = json!(false);
        payload["free"] = json!(true);
        payload["started_at"] = json!(0);
        assert!(serde_json::from_value::<super::super::Game>(payload.clone()).is_ok());
        payload["model_moves"] = json!("malformed optional evidence");
        assert!(serde_json::from_value::<super::super::Game>(payload.clone()).is_err());
        db.execute(
            "INSERT INTO spar_games VALUES (?1,?2,?3)",
            (&game.id, game.revision, payload.to_string()),
        )?;
        db.execute(
            "INSERT INTO spar_reports VALUES(?1,?2,'legacy')",
            (&game.id, game.revision),
        )?;
        let effects = |db: &Connection| -> Result<String> {
            Ok(db.query_row(
                "SELECT json_array((SELECT count(*) FROM attempts),(SELECT count(*) FROM learning),
                (SELECT count(*) FROM prepared_queue),(SELECT count(*) FROM queue_issued),
                (SELECT count(*) FROM cards),(SELECT payload FROM spar_reports))",
                [],
                |row| row.get(0),
            )?)
        };
        let before = effects(&db)?;
        let mut receipt = payload;
        receipt["dataset"] = json!(dataset);
        receipt["request"] = json!("finish");
        let command = serde_json::from_value(json!({"dataset":dataset,"request":"finish",
            "kind":"finish","game":game.id,"revision":game.revision,"resign":false}))?;
        assert_eq!(
            super::super::committed_review(&command, &receipt)
                .unwrap()
                .game,
            game.id
        );
        db.set_prepared_statement_cache_capacity(0);
        db.authorizer(Some(|ctx: rusqlite::hooks::AuthContext<'_>| {
            use rusqlite::hooks::{AuthAction, Authorization};
            match ctx.action {
                AuthAction::Read { table_name, .. }
                    if !matches!(
                        table_name,
                        "metadata" | "spar_games" | "spar_review_observations" | "spar_review_runs"
                    ) =>
                {
                    Authorization::Deny
                }
                AuthAction::Insert { table_name }
                | AuthAction::Update { table_name, .. }
                | AuthAction::Delete { table_name }
                    if !matches!(table_name, "spar_review_observations" | "spar_review_runs") =>
                {
                    Authorization::Deny
                }
                _ => Authorization::Allow,
            }
        }));
        let input = Address {
            dataset: dataset.clone(),
            game: game.id.clone(),
        };
        assert_eq!(report(&db, &input, |_, _| Ok(()))?["status"], "not_started");
        let writer = writer::Writer::start(db, None)?;
        let started = start(
            path.clone(),
            writer.clone(),
            None, tokio::time::Instant::now(), super::super::tests::report_admission()?,
            Start {
                dataset: dataset.clone(),
                game: game.id.clone(),
                ply: None,
                retry_generation: None,
            },
        )
        .await
        .map_err(|error| error.0)?
        .0;
        assert_eq!(started["status"], "pending");
        let mut view = Value::Null;
        tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                let db = db::Database::read(&path)?;
                view = report(&db, &input, |_, _| Ok(()))?;
                if view["status"] != "pending" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        assert_eq!(view["status"], "partial");
        assert_eq!(view["evaluation"]["eligible"], 1);
        assert_eq!(view["evaluation"]["checked"], 0);
        assert_eq!(view["evaluation"]["failures"]["unavailable"], 1);
        let db = db::Database::read(&path)?;
        assert_eq!(effects(&db)?, before);
        let generation = view["generation"].as_i64().unwrap();
        drop(db);
        let socket = wire::engine_path(&path);
        std::fs::create_dir_all(socket.parent().unwrap())?;
        let listener = tokio::net::UnixListener::bind(socket)?;
        use std::os::unix::fs::MetadataExt;
        let endpoint = opening_engine::Endpoint::new(&path, std::fs::metadata(&path)?.uid());
        let peer = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await?;
                let request: wire::EngineRequest =
                    wire::read_test_engine_request(&mut stream).await?;
                let wire::EngineMode::SparRoots { root, .. } = request.mode else {
                    anyhow::bail!("unexpected mode")
                };
                let board = chess::position(&request.fen)?;
                let depth = if root.is_some() {
                    wire::FORK_COMPARISON_DEPTH
                } else {
                    wire::QUICK_MIN_DEPTH
                };
                let moves = root.map_or_else(|| chess::legal(&board), |movement| vec![movement]);
                let lines = moves
                    .into_iter()
                    .map(|movement| wire::ReplyLine {
                        first_move: movement.clone(),
                        score: Score::Centipawns { white: 0 },
                        variation: vec![movement],
                    })
                    .collect();
                wire::send(
                    &mut stream,
                    &SparRootsReply::Evaluated {
                        engine: "test-peer".into(),
                        depth,
                        lines,
                    },
                )
                .await?;
            }
            #[allow(unreachable_code)]
            Ok::<(), anyhow::Error>(())
        });
        let retry = start(
            path.clone(),
            writer.clone(),
            Some(endpoint), tokio::time::Instant::now(), super::super::tests::report_admission()?,
            Start {
                dataset: dataset.clone(),
                game: game.id.clone(),
                ply: None,
                retry_generation: Some(generation),
            },
        )
        .await
        .map_err(|error| error.0)?
        .0;
        assert_eq!(retry["generation"], generation + 1);
        tokio::time::timeout(Duration::from_secs(12), async {
            while SLOT.available_permits() == 0 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await?;
        peer.abort();
        let db = db::Database::read(&path)?;
        assert_eq!(report(&db, &input, |_, _| Ok(()))?["evaluation"]["checked"], 1);
        let current = generation + 1;
        let request = |expected| Start {
            dataset: dataset.clone(),
            game: game.id.clone(),
            ply: None,
            retry_generation: Some(expected),
        };
        writer.submit(true,{let game=game.id.clone(); move |db| {
            db.execute("UPDATE spar_review_runs SET status='pending',process='prior-process' WHERE game=?1",[game])?;
            Ok(())
        }})?.wait().await?;
        let stale = start(path.clone(), writer.clone(), None, tokio::time::Instant::now(), super::super::tests::report_admission()?, request(generation))
            .await
            .map_err(|e| e.0)?
            .0;
        assert_eq!(stale["generation"], current);
        assert_eq!(report(&db, &input, |_, _| Ok(()))?["status"], "interrupted");
        writer
            .submit(true, {
                let game = game.id.clone();
                move |db| {
                    db.execute(
                        "UPDATE spar_review_runs SET status='complete' WHERE game=?1",
                        [game],
                    )?;
                    Ok(())
                }
            })?
            .wait()
            .await?;
        let complete = start(path.clone(), writer.clone(), None, tokio::time::Instant::now(), super::super::tests::report_admission()?, request(current))
            .await
            .map_err(|e| e.0)?
            .0;
        assert_eq!(complete["status"], "complete");
        assert_eq!(complete["generation"], current);
        assert_eq!(effects(&db::Database::read(&path)?)?, before);
        Ok(())
    }

    #[tokio::test]
    async fn retained_material_checkpoint_resumes_through_worker_and_report() -> Result<()> {
        let _lock = TEST_LOCK.lock().await;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("checkpoint.sqlite");
        let db = db::Database::init(&path)?;
        let dataset = db::dataset(&db)?;
        let mut game = fixture("white", 0, None);
        game.route.fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1".into();
        game.route.moves = vec!["e1e2".into()];
        let input = Address {
            dataset: dataset.clone(),
            game: game.id.clone(),
        };
        db.execute(
            "INSERT INTO spar_games VALUES (?1,?2,?3)",
            (&game.id, game.revision, json!(game).to_string()),
        )?;
        let writer = writer::Writer::start(db, None)?;
        let socket = wire::engine_path(&path);
        std::fs::create_dir_all(socket.parent().unwrap())?;
        let listener = tokio::net::UnixListener::bind(socket)?;
        use std::os::unix::fs::MetadataExt;
        let endpoint = opening_engine::Endpoint::new(&path, path.metadata()?.uid());
        let requested = Arc::new(Mutex::new(Vec::new()));
        let requests = requested.clone();
        let peer = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await?;
                let request: wire::EngineRequest =
                    wire::read_test_engine_request(&mut stream).await?;
                let wire::EngineMode::SparRoots {
                    root: Some(movement),
                    ..
                } = request.mode
                else {
                    anyhow::bail!("expected restricted root");
                };
                let busy = {
                    let mut list = requests.lock().unwrap();
                    list.push(movement.clone());
                    list.len() == 2
                };
                let reply = if busy {
                    SparRootsReply::Busy {}
                } else {
                    SparRootsReply::Evaluated {
                        engine: "test-peer".into(),
                        depth: wire::FORK_COMPARISON_DEPTH,
                        lines: vec![wire::ReplyLine {
                            score: Score::Centipawns {
                                white: if movement == "a1a5" { 400 } else { 0 },
                            },
                            first_move: movement.clone(),
                            variation: vec![movement],
                        }],
                    }
                };
                wire::send(&mut stream, &reply).await?;
            }
            #[allow(unreachable_code)]
            Ok::<(), anyhow::Error>(())
        });
        let request = |retry_generation| Start {
            dataset: dataset.clone(),
            game: game.id.clone(),
            ply: None,
            retry_generation,
        };
        let mut retry = None;
        for expected in ["partial", "complete"] {
            let accepted = start(
                path.clone(),
                writer.clone(),
                Some(endpoint.clone()), tokio::time::Instant::now(), super::super::tests::report_admission()?,
                request(retry),
            )
            .await
            .map_err(|e| e.0)?
            .0;
            assert_eq!(accepted["status"], "pending");
            tokio::time::timeout(Duration::from_secs(10), async {
                while SLOT.available_permits() == 0 {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await?;
            let view = report(&db::Database::read(&path)?, &input, |_, _| Ok(()))?;
            assert_eq!(view["status"], expected, "{view}");
            retry = view["generation"].as_i64();
            if expected == "partial" {
                assert_eq!(view["material_tactics"]["pending_roots_checked"], 1);
                assert_eq!(view["material_tactics"]["failures"]["busy"], 1);
            } else {
                let finding = &view["moments"][0]["material"]["finding"];
                assert_eq!(finding["forced_plies"], 1);
                assert_eq!(finding["clean"], true);
                assert_eq!(
                    finding["qualification_revision"],
                    "restricted-material-depth14-v1"
                );
                assert_eq!(finding["answers"], json!(["a1a5"]));
            }
        }
        peer.abort();
        let requests = requested.lock().unwrap();
        assert_eq!(requests[1], requests[2]);
        assert_eq!(
            requests
                .iter()
                .filter(|movement| *movement == &requests[0])
                .count(),
            1
        );
        Ok(())
    }

    #[test]
    fn comparable_roots_are_required_and_scores_follow_the_mover() -> Result<()> {
        for (fen, side) in [
            ("", Side::White),
            (
                "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1",
                Side::Black,
            ),
        ] {
            let board = chess::position(fen)?;
            let legal = chess::legal(&board);
            let played = &legal[0];
            let best = &legal[1];
            let frame = |margin| SparRootsReply::Evaluated {
                engine: "fixture".into(),
                depth: 8,
                lines: legal
                    .iter()
                    .map(|movement| wire::ReplyLine {
                        first_move: movement.clone(),
                        variation: vec![movement.clone()],
                        score: Score::Centipawns {
                            white: if movement == best {
                                if side == Side::White { margin } else { -margin }
                            } else {
                                0
                            },
                        },
                    })
                    .collect(),
            };
            assert!(matches!(
                compare(&board, played, frame(120)),
                Evaluation::Complete {
                    significant: true,
                    loss_cp: Some(120),
                    ..
                }
            ));
            assert!(matches!(
                compare(&board, played, frame(20)),
                Evaluation::Complete {
                    significant: false,
                    ..
                }
            ));
            let SparRootsReply::Evaluated {
                engine,
                depth,
                mut lines,
            } = frame(120)
            else {
                unreachable!()
            };
            lines.retain(|root| &root.first_move != played);
            assert!(matches!(
                compare(
                    &board,
                    played,
                    SparRootsReply::Evaluated {
                        engine,
                        depth,
                        lines
                    }
                ),
                Evaluation::Unavailable { .. }
            ));
            let SparRootsReply::Evaluated {
                engine,
                depth,
                mut lines,
            } = frame(120)
            else {
                unreachable!()
            };
            lines
                .iter_mut()
                .find(|root| &root.first_move == best)
                .unwrap()
                .score = Score::Mate {
                winner: side,
                moves: 2,
            };
            assert!(matches!(
                compare(
                    &board,
                    played,
                    SparRootsReply::Evaluated {
                        engine,
                        depth,
                        lines
                    }
                ),
                Evaluation::Complete {
                    significant: true,
                    loss_cp: None,
                    ..
                }
            ));
        }
        Ok(())
    }
}
