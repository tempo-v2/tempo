//! Export a fixed benchmark cohort from a disposable database snapshot.
use anyhow::{Result, ensure};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use crate::{
    capture_publication, catalog, chess, db, full_line::Branch, full_line_store, game_mates,
};

pub(crate) fn cohort(connection: &Connection) -> Result<Value> {
    const SAMPLE: usize = 150;
    let deadline = Instant::now() + Duration::from_secs(30);
    connection.progress_handler(500, Some(move || Instant::now() >= deadline));
    let snapshot = connection.unchecked_transaction()?;
    let ids = catalog::benchmark_game_tactic_ids(&snapshot)?;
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
        let material = catalog::retained_game_material(&snapshot, &id)?;
        let line = full_line_store::retained_material_line(&snapshot, &id)?;
        let mate = game_mates::is_cataloged_mate(&snapshot, &id)?;
        let mut positions = BTreeMap::<String, Vec<String>>::new();
        let board = chess::position(&material.route.fen)?;
        let root_fen = chess::fen(&board);
        let proof = if mate {
            chess::mates::prove(&board, deadline)?
        } else {
            let mut branches = vec![Branch {
                moves: material.route.moves.clone(),
                endings: vec![],
                checkmate_finish: false,
            }];
            if let Some(encoded) = line.as_ref().and_then(|line| line.branches.as_ref()) {
                branches.extend(serde_json::from_str::<Vec<Branch>>(encoded)?);
            }
            for branch in branches {
                let route = chess::Route {
                    fen: material.route.fen.clone(),
                    moves: branch.moves,
                };
                for ply in (0..route.moves.len()).step_by(2) {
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
            None
        };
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
            "mate": mate, "mate_proof": proof, "positions": positions}),
        );
    }
    Ok(
        json!({"format": 1, "dataset": db::dataset(&snapshot)?, "population": population,
        "cards": cards}),
    )
}
