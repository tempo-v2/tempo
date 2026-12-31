//! Keep the committed command address when disclosure or delivery fails.
//! Only writer-confirmed commands may enter delivery.
use crate::{
    db,
    optional_read::{self, Reader},
    review::Acceptance,
    study_disclosure,
};
use anyhow::Result;
use rusqlite::Connection;
use serde::Serialize;
use std::path::PathBuf;

// One addressed read-only snapshot, with no reader admission until the
// writer has returned. The same deadline bounds SQL, each disclosed ply and JSON encoding.
pub(super) async fn authorize<T: Serialize + Send + 'static>(
    database: PathBuf,
    dataset: String,
    project: impl FnOnce(&Connection, &dyn Fn() -> bool) -> Result<T> + Send + 'static,
) -> Result<Vec<u8>> {
    optional_read::read_until(Reader::TacticReceipt, database, move |db, stopped| {
        let tx = db.transaction()?;
        db::check_dataset(&tx, &dataset)?;
        project(&tx, stopped)
    })
    .await
}

pub(super) async fn start(
    database: PathBuf, dataset: String, request: String, play: i64,
) -> Result<Vec<u8>> {
    deliver(database, dataset, Address::Start { request, play }, move |tx, stopped| {
        let view = crate::full_line_store::resume_tactics(tx, play)?;
        study_disclosure::check_play(tx, &view, stopped)?;
        Ok(view)
    }).await
}

pub(super) async fn movement(
    database: PathBuf, dataset: String, play: i64, step: i64,
    accepted: Acceptance<crate::full_line::MoveReply>,
) -> Result<Vec<u8>> {
    deliver(database, dataset, Address::Move { play, step }, move |tx, stopped| {
        let reply = match accepted {
            Acceptance::Fresh(reply) => reply,
            Acceptance::Replay(()) => crate::full_line_store::retained_move(tx, play, step)?,
        };
        study_disclosure::check_play(tx, &reply.view, stopped)?;
        Ok(reply)
    }).await
}

pub(super) async fn correction(
    database: PathBuf, dataset: String, kind: &'static str, activity: i64, step: usize,
    accepted: Acceptance<crate::study::CorrectionView>,
) -> Result<Vec<u8>> {
    deliver(database, dataset, Address::Correction { activity, step }, move |tx, stopped| {
        let reply = match accepted {
            Acceptance::Fresh(reply) => reply,
            Acceptance::Replay(()) => crate::tactic_correction::retained(tx, kind, activity, step)?,
        };
        study_disclosure::check_correction(tx, &reply, stopped)?;
        Ok(reply)
    }).await
}

#[derive(Serialize)]
struct Held {
    dataset: String,
    #[serde(flatten)]
    address: Address,
    accepted: bool,
    code: &'static str,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum Address {
    Start { request: String, play: i64 },
    Answer { attempt: i64 },
    Move { play: i64, step: i64 },
    Correction { activity: i64, step: usize },
}

pub(super) async fn deliver<T: Serialize + Send + 'static>(
    database: PathBuf,
    dataset: String,
    address: Address,
    project: impl FnOnce(&Connection, &dyn Fn() -> bool) -> Result<T> + Send + 'static,
) -> Result<Vec<u8>> {
    match authorize(database, dataset.clone(), project).await {
        Ok(reply) => Ok(reply),
        Err(error) => Ok(serde_json::to_vec(&Held {
            dataset,
            address,
            accepted: true,
            code: if error.is::<study_disclosure::OpeningAnswerWithheld>() {
                "opening_answer_withheld"
            } else {
                "view_unavailable"
            },
        })?),
    }
}
