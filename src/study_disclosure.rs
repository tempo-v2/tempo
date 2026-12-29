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

pub(crate) use crate::opening_disclosure::OpeningAnswerWithheld;

pub(crate) fn check_opening_positions(positions: &[String], withheld: &[String]) -> Result<()> {
    ensure!(
        !withheld.iter().any(|position| positions.contains(position)),
        OpeningAnswerWithheld
    );
    Ok(())
}

#[cfg(test)]
mod tactical_reports;
