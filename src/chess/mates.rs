//! Exact short forced mates under the catalog's standard puzzle position rules.
use super::{limit::Limit, uci};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::{Chess, Move, Position};
use serde::{Deserialize, Serialize};
use std::time::Instant;

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Proof {
    pub distance: u8,
    // One display route per shortest root. Every legal defense is checked before
    // the lexicographically first defense is selected for the published route.
    pub routes: Vec<Vec<String>>,
}

impl Proof {
    pub fn accepts(&self, played: &str) -> bool {
        self.routes
            .iter()
            .any(|route| route.first().is_some_and(|root| root == played))
    }
}

fn mates_in_one(board: &Chess) -> impl Iterator<Item = Move> + '_ {
    board.legal_moves().into_iter().filter(|&movement| {
        let mut after = board.clone();
        after.play_unchecked(movement);
        after.is_checkmate()
    })
}

pub(super) enum Replies {
    Forced(String, String),
    Refuted(Move),
    NoReply,
}

pub(super) fn finish(board: &Chess, limit: impl Limit, canonical: bool) -> Result<Option<String>> {
    let mut best = None;
    for movement in board.legal_moves() {
        ensure!(limit.visit(), "Mate proof interrupted");
        let mut after = board.clone();
        after.play_unchecked(movement);
        if after.is_checkmate() {
            let mate = uci(movement);
            if !canonical {
                return Ok(Some(mate));
            }
            if best.as_ref().is_none_or(|old| &mate < old) {
                best = Some(mate);
            }
        }
    }
    Ok(best)
}

/// Check every defense. Keep the first concrete refutation, or the same
/// canonical display variation used for publication.
pub(super) fn replies(board: &Chess, limit: impl Limit) -> Result<Replies> {
    let mut display = None;
    for defense in board.legal_moves() {
        ensure!(limit.visit(), "Mate proof interrupted");
        let mut after = board.clone();
        after.play_unchecked(defense);
        let key = uci(defense);
        let preferred = display.as_ref().is_none_or(|(first, _)| &key < first);
        let Some(mate) = finish(&after, limit, preferred)? else {
            return Ok(Replies::Refuted(defense));
        };
        if preferred {
            display = Some((key, mate));
        }
    }
    Ok(match display {
        Some((reply, mate)) => Replies::Forced(reply, mate),
        None => Replies::NoReply,
    })
}

pub(crate) fn has_short_mate(board: &Chess, deadline: Instant) -> Result<bool> {
    ensure!(Instant::now() < deadline, "Mate proof timed out");
    if mates_in_one(board).next().is_some() {
        return Ok(true);
    }
    for root in board.legal_moves() {
        ensure!(Instant::now() < deadline, "Mate proof timed out");
        let mut after = board.clone();
        after.play_unchecked(root);
        if matches!(replies(&after, deadline)?, Replies::Forced(..)) {
            return Ok(true);
        }
    }
    ensure!(Instant::now() < deadline, "Mate proof timed out");
    Ok(false)
}

pub(crate) fn prove(board: &Chess, deadline: Instant) -> Result<Option<Proof>> {
    ensure!(Instant::now() < deadline, "Mate proof timed out");
    let mut routes: Vec<_> = mates_in_one(board)
        .map(|movement| vec![uci(movement)])
        .collect();
    let distance = if routes.is_empty() {
        for root in board.legal_moves() {
            ensure!(Instant::now() < deadline, "Mate proof timed out");
            let mut after = board.clone();
            after.play_unchecked(root);
            if let Replies::Forced(defense, mate) = replies(&after, deadline)? {
                routes.push(vec![uci(root), defense, mate]);
            }
        }
        2
    } else {
        1
    };
    ensure!(Instant::now() < deadline, "Mate proof timed out");
    routes.sort_unstable();
    Ok((!routes.is_empty()).then_some(Proof { distance, routes }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chess::position;
    use std::time::Duration;

    #[test]
    fn shortest_distance_and_all_roots_are_proved() -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(2);
        for (fen, roots) in [
            ("6k1/5ppp/8/8/8/8/8/R3R1K1 w - - 0 1", ["a1a8", "e1e8"]),
            ("r3r1k1/8/8/8/8/8/5PPP/6K1 b - - 0 1", ["a8a1", "e8e1"]),
        ] {
            let proof = prove(&position(fen)?, deadline)?.unwrap();
            assert_eq!(proof.distance, 1);
            assert_eq!(proof.routes.len(), 2);
            assert!(roots.iter().all(|root| proof.accepts(root)));
        }
        let proof = prove(&position("4k3/8/3K4/2Q5/8/8/8/8 w - - 0 1")?, deadline)?.unwrap();
        assert_eq!(proof.distance, 2);
        assert_eq!(
            proof.routes,
            [["c5f2", "e8d8", "f2f8"], ["c5f5", "e8d8", "f5d7"]]
        );
        // Kc6 allows a mating continuation after ...Kd8 but fails against
        // another legal defense, so it must never qualify as a shortest root.
        assert!(!proof.accepts("d6c6"));
        assert!(prove(&position("7k/5K2/6Q1/8/8/8/8/8 b - - 0 1")?, deadline)?.is_none());
        assert!(prove(&Chess::default(), Instant::now()).is_err());
        Ok(())
    }
}

pub(crate) fn one_move_roots(board: &Chess) -> Vec<String> {
    mates_in_one(board).map(uci).collect()
}
