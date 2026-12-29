//! Command acceptance belongs to the writer. Check the optional reply in a
//! fresh snapshot after commit on the same writer turn, including retries.
use crate::{study::FullLineView, study_disclosure};
use anyhow::Result;
use rusqlite::Connection;
use serde::Serialize;

pub(super) fn start(db: &mut Connection, view: FullLineView) -> Result<FullLineView> {
    let tx = db.transaction()?;
    study_disclosure::check_play(&tx, &view)?;
    Ok(view)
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

pub(super) fn deliver<T>(
    db: &mut Connection,
    dataset: String,
    address: Address,
    reply: T,
    authorize: impl FnOnce(&Connection, &T) -> Result<()>,
) -> Delivery<T> {
    match db
        .transaction()
        .map_err(anyhow::Error::from)
        .and_then(|tx| authorize(&tx, &reply))
    {
        Ok(()) => Delivery::Shown(reply),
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
