//! Optional, report-only analysis of immutable Spar decisions.
use super::{Game, game};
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

const PROFILE: &str = "spar-review-history-all-roots-v1";
const MAX_PLIES: usize = 128;
const LOSS_CP: i64 = 100;
const MAX_MOMENTS: usize = 6;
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
fn cutoff(game: &Game) -> usize {
    8.max(game.departure.unwrap_or(game.line.moves.len()))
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
        tokio::task::spawn_blocking(move || {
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
                        reason: None,
                    },
                    Err(_) => Material::Unavailable {
                        reason: "candidate_scan_unavailable".into(),
                    },
                }
            };
            (mate, material)
        })
        .await?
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
        continuation,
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
            *continuation = lines[0].variation.clone();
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
            _ => reason = Some("incomplete_or_unavailable".into()),
        }
        observation.material = Material::Pending {
            engine: engine.clone(),
            roots: roots.clone(),
            expected,
            reason: reason.clone(),
        };
        save(
            writer,
            address.clone(),
            game.revision,
            Some(generation),
            observation.clone(),
            false,
        )
        .await?;
        if reason.is_some() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let Some(identity) = engine else {
        return Ok(());
    };
    let played = observation.played.clone();
    let proof_deadline = (tokio::time::Instant::now() + Duration::from_millis(500))
        .min(deadline)
        .into_std();
    let proof = tokio::task::spawn_blocking(move || {
        material_finding(&board, &played, identity, roots, proof_deadline)
    })
    .await?;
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
    )
    .await
}

fn address(db: &Connection, input: &Address) -> Result<Game> {
    ensure!(db::dataset(db)? == input.dataset, "Stale dataset");
    ensure!(
        !input.game.is_empty() && input.game.len() <= 128,
        "Invalid game address"
    );
    game(db, &input.game)
}

fn observations(db: &Connection, game: &Game) -> Result<Vec<Observation>> {
    let mut query = db.prepare("SELECT payload FROM spar_review_observations WHERE game=?1 AND profile=?2 ORDER BY ply LIMIT 128")?;
    let rows = query.query_map((&game.id, PROFILE), |row| row.get::<_, String>(0))?;
    rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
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

fn report(db: &Connection, input: &Address) -> Result<Value> {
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

async fn save(
    writer: &writer::Writer,
    input: Address,
    revision: i64,
    generation: Option<i64>,
    observation: Observation,
    preserve_material: bool,
) -> Result<()> {
    writer.submit(true, move |db| {
        writer::bounded_transaction(db, Instant::now() + Duration::from_millis(250), |tx| {
            let current = address(tx, &input)?;
            ensure!(current.revision >= revision, "Stale game");
            ensure!(current.route.moves.get(observation.ply) == Some(&observation.played), "Stale played move");
            ensure!(chess::position_id(&chess::board_at(&current.route, observation.ply)?) == observation.position, "Stale position");
            if let Some(generation) = generation {
                ensure!(current.revision == revision && run_state(tx, &current)? == Some((generation, PROCESS.clone(), "pending".into())), "Stale generation");
            }
            let mut observation = observation;
            if let Some(prior) = tx.query_row("SELECT payload FROM spar_review_observations WHERE game=?1 AND ply=?2 AND profile=?3",
                (&current.id, observation.ply, PROFILE), |row| row.get::<_,String>(0)).optional()? {
                let prior: Observation = serde_json::from_str(&prior)?;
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
            tx.execute("INSERT INTO spar_review_observations VALUES (?1,?2,?3,?4,?5,?6,?7)
                ON CONFLICT(game,ply,profile) DO UPDATE SET payload=excluded.payload,complete=excluded.complete
                WHERE position=excluded.position AND played=excluded.played",
                (&current.id, observation.ply, PROFILE, &observation.position, &observation.played, serde_json::to_string(&observation)?,observation.complete()))?;
            Ok(())
        })
    })?.wait().await
}

async fn finish(
    writer: &writer::Writer,
    input: Address,
    revision: i64,
    generation: i64,
) -> Result<()> {
    writer.submit(true, move |db| writer::bounded_transaction(db, Instant::now() + Duration::from_millis(250), |tx| {
        let game = address(tx, &input)?;
        ensure!(game.revision == revision, "Stale game");
        let (observed,complete):(usize,usize)=tx.query_row(
            "SELECT count(*),coalesce(sum(complete),0) FROM spar_review_observations WHERE game=?1 AND profile=?2",
            (&game.id,PROFILE),|row|Ok((row.get(0)?,row.get(1)?)))?;
        let status = if complete == game.route.moves.len() { "complete" }
            else if observed==0 { "failed" } else { "partial" };
        tx.execute("UPDATE spar_review_runs SET status=?1 WHERE game=?2 AND revision=?3 AND generation=?4 AND process=?5 AND profile=?6 AND status='pending'",
            (status, &game.id, revision, generation, PROCESS.as_str(),PROFILE))?;
        Ok(())
    }))?.wait().await
}

// Admission is disposable and never delays the accepted game receipt.
// A finished game may wait for the one running ply in a single bounded slot.
pub(crate) fn offer(
    path: PathBuf,
    writer: writer::Writer,
    endpoint: Option<opening_engine::Endpoint>,
    input: Start,
) {
    if *writer.stopping().borrow() {
        return;
    }
    if let Ok(slot) = SLOT.clone().try_acquire_owned() {
        tokio::spawn(async move {
            let _ = start_admitted(path, writer, endpoint, input, slot).await;
        });
    } else if input.ply.is_none() {
        if let Ok(queued) = FINISHED_WAIT.clone().try_acquire_owned() {
            tokio::spawn(async move {
                let _queued = queued;
                if let Ok(Ok(slot)) =
                    tokio::time::timeout(Duration::from_secs(6), SLOT.clone().acquire_owned()).await
                {
                    let _ = start_admitted(path, writer, endpoint, input, slot).await;
                }
            });
        }
    }
}

pub(crate) async fn start(
    path: PathBuf,
    writer: writer::Writer,
    endpoint: Option<opening_engine::Endpoint>,
    input: Start,
) -> crate::ApiResult {
    let Ok(slot) = SLOT.clone().try_acquire_owned() else {
        return Ok(axum::Json(json!({"status":"busy"})));
    };
    start_admitted(path, writer, endpoint, input, slot).await
}

async fn start_admitted(
    path: PathBuf,
    writer: writer::Writer,
    endpoint: Option<opening_engine::Endpoint>,
    input: Start,
    slot: tokio::sync::OwnedSemaphorePermit,
) -> crate::ApiResult {
    let address = Address {
        dataset: input.dataset,
        game: input.game,
    };
    let query = address.clone();
    let ply = input.ply;
    let retry = input.retry_generation;
    let (game, observed, prior) =
        optional_read::read_value(Reader::SparReport, path, move |db, _| {
            let game = self::address(db, &query)?;
            let (observed,prior)=if let Some(ply)=ply {
                let saved:Option<String>=db.query_row("SELECT payload FROM spar_review_observations WHERE game=?1 AND ply=?2 AND profile=?3",
                    (&game.id,ply,PROFILE),|row|row.get(0)).optional()?;
                (saved.map(|payload|serde_json::from_str(&payload)).transpose()?.into_iter().collect(),None)
            } else { (observations(db,&game)?,run_state(db,&game)?) };
            Ok((game,observed,prior))
        })
        .await
        .map_err(crate::ApiError)?;
    if let Some(ply) = ply {
        if ply >= game.route.moves.len() || ply >= MAX_PLIES {
            return Err(crate::ApiError(anyhow::anyhow!("Invalid committed ply")));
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
            return Err(crate::ApiError(anyhow::anyhow!("Game still active")));
        }
        if let Some((_, _, status)) = &prior {
            if status != "pending" && retry != prior.as_ref().map(|row| row.0) {
                return Ok(axum::Json(json!({"status":status})));
            }
        }
    }
    let revision = game.revision;
    let generation = if ply.is_none() {
        let query = address.clone();
        Some(writer.submit(true, move |db| writer::bounded_transaction(db, Instant::now() + Duration::from_millis(250), |tx| {
            let game = self::address(tx, &query)?;
            ensure!(game.revision == revision && game.result.is_some(), "Stale game");
            let next = run_state(tx, &game)?.map_or(1, |row| row.0 + 1);
            tx.execute("INSERT INTO spar_review_runs VALUES (?1,?2,?3,?4,?5,'pending')
                ON CONFLICT(game,profile) DO UPDATE SET revision=excluded.revision,generation=excluded.generation,process=excluded.process,status='pending'",
                (&game.id, PROFILE, revision, next, PROCESS.as_str()))?;
            Ok(next)
        })).map_err(crate::ApiError)?.wait().await.map_err(crate::ApiError)?)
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
        let deadline = tokio::time::Instant::now() + JOB_LIMIT;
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
            )
            .await
            .is_err()
            {
                break;
            }
            observed.retain(|item| item.ply != ply);
            observed.push(observation);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if let Some(generation) = generation {
            // Prefer already started frames, then large observed losses. A
            // generation offers at most three candidate positions and retains
            // every completed restricted root across retries.
            observed.sort_by_key(|item| {
                std::cmp::Reverse((
                    matches!(&item.material,Material::Pending{roots,..} if !roots.is_empty()),
                    matches!(
                        item.evaluation,
                        Evaluation::Complete {
                            significant: true,
                            ..
                        }
                    ),
                    std::cmp::Reverse(item.ply),
                ))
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
                    )
                    .await
                    .is_err()
                    {
                        break;
                    }
                }
            }
            let _ = finish(&writer, address, revision, generation).await;
        }
    });
    Ok(axum::Json(
        json!({"status":"pending","generation":generation}),
    ))
}

pub(crate) async fn status(path: PathBuf, input: Address) -> crate::ViewResult {
    optional_read::read_value(Reader::SparReport, path, move |db, _| {
        db::Database::with_read_snapshot(db, |tx| report(tx, &input))
    })
    .await
    .map(|value| axum::response::IntoResponse::into_response(axum::Json(value)))
    .map_err(crate::ApiError)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spar::Line;
    fn fixture(color: &str, setup: usize, departure: Option<usize>) -> Game {
        Game {
            id: "fixture".into(),
            revision: 0,
            line: Line {
                id: "line".into(),
                name: "Line".into(),
                repertoire: "book".into(),
                color: color.into(),
                moves: vec!["e2e4".into(); setup],
                revision: 1,
                repertoire_basis: None,
            },
            route: chess::Route {
                fen: String::new(),
                moves: vec![],
            },
            result: Some("ended".into()),
            departure,
            free: true,
            started_at: 0,
            finished_at: Some(1),
            timing: vec![],
            model_moves: vec![],
            draw_claim: false,
            repertoire_basis: None,
        }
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
        super::super::persist(&db, &game)?;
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
        let input = Address {
            dataset: dataset.clone(),
            game: game.id.clone(),
        };
        assert_eq!(report(&db, &input)?["status"], "not_started");
        let writer = writer::Writer::start(db, None)?;
        let started = start(
            path.clone(),
            writer.clone(),
            None,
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
                view = report(&db, &input)?;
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
        let retry = start(
            path.clone(),
            writer.clone(),
            None,
            Start {
                dataset,
                game: game.id,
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
        assert_eq!(effects(&db::Database::read(&path)?)?, before);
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
