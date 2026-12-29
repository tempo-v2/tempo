//! Addressed opening reads. Keep the admitted deadline, dataset check,
//! protected positions and publication lookup on the same read snapshot.
use crate::{db, opening_reply_job, optional_read};
use anyhow::Result;
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

pub(crate) use crate::study_disclosure::withheld_opening_positions as spar_protected_positions;

pub(crate) fn authorize_spar_report(
    db: &rusqlite::Connection,
    positions: &[String],
) -> Result<()> {
    let withheld = crate::study_disclosure::withheld_opening_positions(db)?;
    crate::study_disclosure::check_opening_positions(positions, &withheld)
}

pub(crate) fn authorize_spar_prefix(
    db: &rusqlite::Connection,
    repertoire: &str,
    color: &str,
    moves: &[String],
    basis: &str,
) -> anyhow::Result<()> {
    let withheld = crate::study_disclosure::withheld_opening_positions(db)?;
    crate::opening_browser::verify_spar_prefix(db, repertoire, color, moves, basis, &withheld)
}

pub(crate) async fn branch(
    database: PathBuf,
    admission: optional_read::Admission,
    input: crate::opening_reply_edit::BranchQuery,
) -> Result<Vec<u8>> {
    admission
        .project(
            database,
            optional_read::VM_BUDGET,
            move |db, stopped| opening_reply_job::preview_branch(db, input, stopped),
            optional_read::encode,
        )
        .await
}

pub(crate) async fn removal(
    database: PathBuf,
    input: crate::opening_reply_edit::RemoveQuery,
) -> Result<Vec<u8>> {
    optional_read::read_until(
        optional_read::Reader::OpeningRemovalPreview,
        database,
        move |db, stopped| crate::study_card_actions::preview_opening_removal(db, input, stopped),
    )
    .await
}

pub(crate) async fn replacement(
    database: PathBuf,
    input: crate::opening_reply_edit::ReplaceReply,
) -> Result<Vec<u8>> {
    optional_read::project_before(
        optional_read::Reader::OpeningRemovalPreview,
        database,
        Instant::now() + Duration::from_secs(2),
        8_000_000,
        move |db, stopped| {
            crate::study_card_actions::preview_opening_replacement(db, input, stopped)
        },
        optional_read::encode,
    )
    .await
}

pub(crate) struct SaveReceipts(PathBuf);
impl SaveReceipts {
    pub(crate) fn new(database: PathBuf) -> Self {
        Self(database)
    }
    pub(crate) async fn lookup(
        &self,
        identity: super::opening_authoring::SaveIdentity,
    ) -> Result<Option<crate::catalog::SavedOpening>> {
        optional_read::read_value(
            optional_read::Reader::OpeningBrowserSaveReceipt,
            self.0.clone(),
            move |db, _| identity.replay(db),
        )
        .await
    }
}

pub(crate) struct Browser(PathBuf);
impl Browser {
    pub(crate) fn new(database: PathBuf) -> Self {
        Self(database)
    }
    pub(crate) async fn book(
        &self,
        admission: optional_read::Admission,
        input: crate::opening_browser::Input,
    ) -> Result<Vec<u8>> {
        admission
            .project(
                self.0.clone(),
                optional_read::VM_BUDGET,
                move |db, stopped| {
                    let tx = db.transaction()?;
                    if !input.matches_dataset(&tx)? {
                        return Ok(crate::opening_browser::View::OtherDataset);
                    }
                    let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
                    crate::opening_browser::read(&tx, input, &withheld, stopped)
                },
                optional_read::encode,
            )
            .await
    }
    pub(crate) async fn anchor(
        &self,
        admission: optional_read::Admission,
        input: crate::opening_browser::AnchorInput,
    ) -> Result<Vec<u8>> {
        admission
            .project(
                self.0.clone(),
                optional_read::VM_BUDGET,
                move |db, stopped| {
                    let tx = db.transaction()?;
                    if !input.matches_dataset(&tx)? {
                        return Ok(crate::opening_browser::Anchor::OtherDataset);
                    }
                    let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
                    crate::opening_browser::anchor(&tx, input, &withheld, stopped)
                },
                optional_read::encode,
            )
            .await
    }
    pub(crate) async fn conflict(
        &self,
        admission: optional_read::Admission,
        input: crate::opening_browser::ConflictInput,
    ) -> Result<Vec<u8>> {
        admission
            .project(
                self.0.clone(),
                optional_read::VM_BUDGET,
                move |db, stopped| {
                    let tx = db.transaction()?;
                    if !input.matches_dataset(&tx)? {
                        return Ok(crate::opening_browser::ConflictView::OtherDataset);
                    }
                    let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
                    crate::opening_browser::conflict(&tx, input, &withheld, stopped)
                },
                optional_read::encode,
            )
            .await
    }
}

pub(crate) async fn game_review(
    database: PathBuf,
    pair: crate::game_feedback::Pair,
    query: crate::game_opening_review::Query,
) -> Result<Vec<u8>> {
    optional_read::read_until(
        optional_read::Reader::GameOpeningReview,
        database,
        move |db, stopped| {
            let tx = db.transaction()?;
            let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
            crate::game_opening_review::read(&tx, &withheld, pair, query, stopped)
        },
    )
    .await
}

pub(crate) async fn similar(
    database: PathBuf,
    admission: optional_read::Admission,
    request: crate::repertoire_similarity::BrowseRequest,
) -> Result<Vec<u8>> {
    use crate::repertoire_similarity::{BrowseReply, BrowseStatus};
    admission.project(
        database,
        optional_read::VM_BUDGET,
        move |db, stopped| {
            let tx = db.transaction()?;
            if !request.matches_dataset(&tx)? {
                return Ok(BrowseReply::Unavailable {
                    status: BrowseStatus::DatasetChanged,
                });
            }
            let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
            request.read(&tx, &withheld, stopped)
        },
        optional_read::encode,
    )
    .await
}

pub(crate) async fn position_reply(
    database: PathBuf,
    admission: optional_read::Admission,
    request: crate::repertoire_similarity::PositionReplyRequest,
) -> Result<Vec<u8>> {
    use crate::repertoire_similarity::PositionReply;
    admission.project(
        database,
        optional_read::VM_BUDGET,
        move |db, _| {
            let tx = db.transaction()?;
            if db::dataset(&tx)? != request.dataset {
                return Ok(PositionReply::DatasetChanged);
            }
            let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
            request.read(&tx, &withheld)
        },
        optional_read::encode,
    )
    .await
}

pub(crate) struct Patterns(PathBuf);
impl Patterns {
    pub(crate) fn new(database: PathBuf) -> Self {
        Self(database)
    }
    pub(crate) async fn verify(&self, scope: crate::opening_patterns::Scope) -> Result<()> {
        optional_read::read(
            optional_read::Reader::OpeningPatterns,
            self.0.clone(),
            move |db| scope.verify_admission(db),
        )
        .await?;
        Ok(())
    }
    pub(crate) async fn read(&self, query: crate::opening_patterns::Query) -> Result<Vec<u8>> {
        optional_read::read(
            optional_read::Reader::OpeningPatterns,
            self.0.clone(),
            move |db| {
                let tx = db.transaction()?;
                let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
                crate::opening_patterns::read(&tx, &withheld, query)
            },
        )
        .await
    }
}
