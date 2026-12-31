//! Addressed, display-only evidence for a committed Spar learner decision.
use crate::chess;
use anyhow::Result;
use pgn_reader::shakmaty::Chess;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

// One exact mate-in-one record per compared ply, including all legal roots.
const EVIDENCE_BYTES: usize = 16 * 1024;
const VERSION: &str = "exact-mate-in-one-v1";

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Evidence {
    pub(crate) ply: usize,
    pub(crate) position: String,
    pub(crate) fen: String,
    pub(crate) played: String,
    pub(crate) solutions: Vec<String>,
}
impl Evidence {
    pub(crate) fn missed(&self) -> bool {
        !self.solutions.is_empty() && !self.solutions.contains(&self.played)
    }
}

pub(crate) fn check(
    db: &Connection,
    game: &str,
    ply: usize,
    board: &Chess,
    played: &str,
) -> Result<Evidence> {
    let position = chess::position_id(board);
    if let Some(payload) = db.query_row(
        "SELECT CASE WHEN octet_length(payload)<=?6 THEN payload END FROM spar_ply_evidence
         WHERE game=?1 AND ply=?2 AND position=?3 AND played=?4 AND algorithm=?5",
        (game, ply, &position, played, VERSION, EVIDENCE_BYTES), |r| r.get::<_,Option<String>>(0),
    ).optional()? {
        return Ok(serde_json::from_str(&payload.ok_or(crate::optional_read::Unavailable)?)?);
    }
    Ok(Evidence {
        ply,
        position,
        fen: chess::fen(board),
        played: played.into(),
        solutions: chess::mates::one_move_roots(board),
    })
}
pub(crate) fn publish(db: &Connection, game: &str, evidence: &Evidence) -> Result<()> {
    let payload = serde_json::to_string(evidence)?;
    anyhow::ensure!(payload.len() <= EVIDENCE_BYTES, crate::optional_read::Unavailable);
    db.execute(
        "INSERT OR IGNORE INTO spar_ply_evidence VALUES (?1,?2,?3,?4,?5,?6)",
        (
            game,
            evidence.ply,
            &evidence.position,
            &evidence.played,
            VERSION,
            payload,
        ),
    )?;
    Ok(())
}
pub(crate) fn algorithm() -> &'static str {
    VERSION
}
