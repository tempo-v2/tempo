//! Lichess pack Start and first-card identity. Issued plays use full-line Study.
use crate::{
    chess,
    full_line::InitialCard,
    full_line_store, lichess_catalog,
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, TransactionBehavior};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct Start {
    dataset: String,
    revision: String,
    puzzle: String,
    request: String,
    practice: bool,
}

impl Start {
    pub(crate) fn dataset(&self) -> &str {
        &self.dataset
    }

    pub(crate) fn request(&self) -> &str {
        &self.request
    }
}

#[cfg(test)]
pub(crate) fn start(db: &mut Connection, input: Start) -> Result<crate::study::FullLineView> {
    let play = accept_start(db, input)?;
    full_line_store::resume_tactics(db, play)
}

pub fn accept_start(db: &mut Connection, input: Start) -> Result<i64> {
    ensure!(
        input.request.len() == 36
            && input
                .request
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'-'),
        "Invalid play request"
    );
    ensure!(input.puzzle.len() == 5 && input.puzzle.bytes().all(|byte| byte.is_ascii_alphanumeric()),
        crate::study::Conflict::PackChanged);
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    full_line_store::check_dataset(&tx, &input.dataset)?;
    if let Some(play) = full_line_store::replay_start(
        &tx,
        &input.request,
        &input.puzzle,
        input.practice,
        &input.revision,
    )? {
        return Ok(play);
    }
    let version = lichess_catalog::member_version(&tx, &input.puzzle, &input.revision)?;
    let play = full_line_store::start_published(
        &tx,
        &input.request,
        &input.puzzle,
        &version,
        input.practice,
        &input.revision,
    )?;
    tx.commit()?;
    Ok(play)
}

pub fn first_card(puzzle: &str) -> InitialCard {
    InitialCard {
        id: chess::id(&["lichess-puzzle-v1", puzzle]),
        title: format!("Lichess puzzle {puzzle}"),
    }
}
