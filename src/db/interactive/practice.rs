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
// writer has returned. The same deadline bounds SQL and each disclosed ply.
pub(super) async fn authorize<T: Send + 'static>(
    database: PathBuf,
    dataset: String,
    reply: T,
    check: impl FnOnce(&Connection, &T, &dyn Fn() -> bool) -> Result<()> + Send + 'static,
) -> Result<T> {
    optional_read::read_value(Reader::TacticReceipt, database, move |db, stopped| {
        let tx = db.transaction()?;
        db::check_dataset(&tx, &dataset)?;
        check(&tx, &reply, stopped)?;
        Ok(reply)
    })
    .await
}

pub(super) async fn start(database: PathBuf, view: FullLineView) -> Result<FullLineView> {
    authorize(
        database,
        view.dataset.clone(),
        view,
        study_disclosure::check_play,
    )
    .await
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum Delivery<T> {
    Shown(T),
    Held {
        dataset: String,
        #[serde(flatten)]
        address: Address,
        accepted: bool,
        code: &'static str,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum Address {
    Move { play: i64, step: i64 },
    Correction { activity: i64, step: usize },
}

pub(super) async fn deliver<T: Send + 'static>(
    database: PathBuf,
    dataset: String,
    address: Address,
    reply: T,
    check: impl FnOnce(&Connection, &T, &dyn Fn() -> bool) -> Result<()> + Send + 'static,
) -> Delivery<T> {
    match authorize(database, dataset.clone(), reply, check).await {
        Ok(reply) => Delivery::Shown(reply),
        Err(error) => Delivery::Held {
            dataset,
            address,
            accepted: true,
            code: if error.is::<study_disclosure::OpeningAnswerWithheld>() {
                "opening_answer_withheld"
            } else {
                "view_unavailable"
            },
        },
    }
}
