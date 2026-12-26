//! Read-only disclosure facts for the issued Study exercise.
use crate::{opening_line, study::ActivityAddress, study_store};
use anyhow::{Result, ensure};
use rusqlite::Connection;

pub(crate) fn blind_positions(
    db: &Connection,
    now: i64,
) -> Result<Option<(ActivityAddress, Vec<String>)>> {
    // Next resumes an existing opening before it can issue another activity.
    // Even an opening with no hidden replies owns this disclosure decision.
    if opening_line::has_current(db)? {
        return opening_line::blind_positions(db, now);
    }
    if let Some((id, positions)) = crate::contrast::blind_positions(db)? {
        return Ok(Some((ActivityAddress::Contrast { id }, positions)));
    }
    Ok(study_store::blind_position(db)?.map(|(activity, position)| (activity, vec![position])))
}

pub(crate) fn withheld_opening_positions(db: &Connection) -> Result<Vec<String>> {
    Ok(blind_positions(db, chrono::Utc::now().timestamp())?
        .map_or_else(Vec::new, |(_, positions)| positions))
}

#[derive(Debug)]
pub(crate) struct OpeningAnswerWithheld;

impl std::fmt::Display for OpeningAnswerWithheld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "Finish the active Study exercise before viewing or saving these opening moves.",
        )
    }
}

impl std::error::Error for OpeningAnswerWithheld {}

pub(crate) fn check_opening_positions(positions: &[String], withheld: &[String]) -> Result<()> {
    ensure!(
        !withheld.iter().any(|position| positions.contains(position)),
        OpeningAnswerWithheld
    );
    Ok(())
}
