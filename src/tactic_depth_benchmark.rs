//! Export a fixed benchmark cohort from a disposable database snapshot.
use anyhow::{Result, ensure};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use crate::{
    capture_publication, catalog, chess, db,
    full_line::{Branch, PublishedExercise},
    full_line_store, game_mates,
};

pub(crate) fn cohort(connection: &Connection) -> Result<Value> {
    let deadline = Instant::now() + Duration::from_secs(30);
    connection.progress_handler(500, Some(move || Instant::now() >= deadline));
    let result = connection
        .unchecked_transaction()
        .map_err(Into::into)
        .and_then(|snapshot| export(&snapshot, deadline));
    connection.progress_handler(0, None::<fn() -> bool>);
    result
}

fn export(snapshot: &Connection, deadline: Instant) -> Result<Value> {
    const SAMPLE: usize = 150;
    let ids = catalog::benchmark_game_tactic_ids(snapshot)?;
    let population = ids.len();
    let mut ids = ids
        .into_iter()
        .map(|id| {
            let rank = blake3::hash(format!("game-tactic-depth-v1:{id}").as_bytes());
            (rank, id)
        })
        .collect::<Vec<_>>();
    ids.sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

    let mut cards = Vec::new();
    for (_, id) in ids.into_iter().take(SAMPLE) {
        ensure!(
            Instant::now() < deadline,
            "Benchmark cohort deadline expired"
        );
        let material = catalog::retained_game_material(snapshot, &id)?;
        let line = full_line_store::retained_material_line(snapshot, &id)?;
        let mate = game_mates::is_cataloged_mate(snapshot, &id)?;
        let mut positions = BTreeMap::<String, Vec<String>>::new();
        let route = chess::validate_solver_route(material.route)?;
        let board = chess::position(&route.fen)?;
        let root_fen = chess::fen(&board);
        let proof = if mate {
            chess::mates::prove(&board, deadline)?
        } else {
            None
        };
        let mate_verified = matches_exact_answers(proof.as_ref(), &material.answers);
        let branches = if let Some(line) = &line {
            ensure!(
                chess::validate_solver_route(line.publication.route.clone())? == route,
                "Benchmark publication and Catalog route differ"
            );
            if let Some(encoded) = &line.branches {
                let branches = serde_json::from_str::<Vec<Branch>>(encoded)?;
                PublishedExercise::from_source(
                    "exercise",
                    &id,
                    line.publication.version.clone(),
                    route.clone(),
                )?
                .with_branches(branches.clone())?;
                branches
            } else {
                vec![main_branch(&route)]
            }
        } else {
            vec![main_branch(&route)]
        };
        let root_moves = chess::legal(&board);
        ensure!(
            !material.answers.is_empty()
                && material
                    .answers
                    .iter()
                    .all(|answer| root_moves.contains(answer)),
            "Benchmark card has invalid issued answers"
        );
        if !mate {
            for branch in &branches {
                let route = chess::Route {
                    fen: root_fen.clone(),
                    moves: branch.moves.clone(),
                };
                for ply in (0..route.moves.len()).step_by(2) {
                    ensure!(
                        Instant::now() < deadline,
                        "Benchmark cohort deadline expired"
                    );
                    let position = chess::board_at(&route, ply)?;
                    let moves = positions.entry(chess::fen(&position)).or_default();
                    moves.push(route.moves[ply].clone());
                    if ply == 0 {
                        moves.extend(material.answers.iter().cloned());
                    }
                    if ply + 1 == route.moves.len() {
                        moves.extend(branch.endings.iter().cloned());
                    }
                }
            }
        }
        let positions = positions
            .into_iter()
            .map(|(fen, mut issued)| {
                issued.sort_unstable();
                issued.dedup();
                let board = chess::position(&fen)?;
                let mut unsafe_roots = Vec::new();
                let legal = chess::legal(&board);
                for root in &legal {
                    if capture_publication::allows_short_mate(&board, root, deadline)? {
                        unsafe_roots.push(root);
                    }
                }
                Ok(json!({"root": fen == root_fen,
                "fen": fen, "legal": legal, "issued": issued, "unsafe_roots": unsafe_roots}))
            })
            .collect::<Result<Vec<_>>>()?;
        cards.push(
            json!({"card": id, "version": line.map(|line| line.publication.version),
            "mate": mate, "mate_proof": proof, "mate_verified": mate_verified, "positions": positions,
                "fen": root_fen, "issued": material.answers, "route": route, "branches": branches}),
        );
    }
    Ok(
        json!({"format": 2, "dataset": db::dataset(snapshot)?, "population": population,
        "cards": cards}),
    )
}

fn main_branch(route: &chess::Route) -> Branch {
    Branch {
        moves: route.moves.clone(),
        endings: vec![],
        checkmate_finish: false,
    }
}

fn matches_exact_answers(proof: Option<&chess::mates::Proof>, answers: &[String]) -> bool {
    let Some(proof) = proof else {
        return false;
    };
    !answers.is_empty()
        && proof.routes.len() == answers.len()
        && proof.routes.iter().all(|route| answers.contains(&route[0]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_mate_requires_proof_of_the_issued_answers() -> Result<()> {
        let board = chess::position("6k1/5ppp/8/8/8/8/5PPP/3R2K1 w - - 0 1")?;
        let proof = chess::mates::prove(&board, Instant::now() + Duration::from_secs(1))?;
        assert!(matches_exact_answers(proof.as_ref(), &["d1d8".into()]));
        assert!(!matches_exact_answers(proof.as_ref(), &["d1d7".into()]));
        assert!(!matches_exact_answers(None, &["d1d8".into()]));
        Ok(())
    }
}
