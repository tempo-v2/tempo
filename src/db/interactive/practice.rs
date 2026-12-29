//! A committed move/correction remains accepted even if its presentation
//! cannot be delivered. Starts and historical Study receipts retain their
//! immutable request for replay on a withheld or unavailable response.
use crate::{
    db,
    optional_read::{self, Reader},
    study::FullLineView,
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
    reply: T,
    check: impl FnOnce(&Connection, &T, &dyn Fn() -> bool) -> Result<()> + Send + 'static,
) -> Result<Vec<u8>> {
    optional_read::read_until(Reader::TacticReceipt, database, move |db, stopped| {
        let tx = db.transaction()?;
        db::check_dataset(&tx, &dataset)?;
        check(&tx, &reply, stopped)?;
        Ok(reply)
    })
    .await
}

pub(super) async fn start(database: PathBuf, view: FullLineView) -> Result<Vec<u8>> {
    authorize(
        database,
        view.dataset.clone(),
        view,
        study_disclosure::check_play,
    )
    .await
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
    Move { play: i64, step: i64 },
    Correction { activity: i64, step: usize },
}

pub(super) async fn deliver<T: Serialize + Send + 'static>(
    database: PathBuf,
    dataset: String,
    address: Address,
    reply: T,
    check: impl FnOnce(&Connection, &T, &dyn Fn() -> bool) -> Result<()> + Send + 'static,
) -> Result<Vec<u8>> {
    match authorize(database, dataset.clone(), reply, check).await {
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
