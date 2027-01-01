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

/// Check only the pre-move positions exposed by this delivery. In particular
/// the board *reached* at the end of a prefix can still be a blind exercise.
pub(crate) fn check_tactic_route(
    db: &Connection,
    route: &crate::chess::Route,
    stopped: &dyn Fn() -> bool,
) -> Result<()> {
    check_route(route, &withheld_opening_positions(db)?, stopped)
}

fn check_route(
    route: &crate::chess::Route,
    withheld: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<()> {
    ensure!(
        !crate::chess::route_crosses_positions(route, withheld, &|| {
            ensure!(!stopped(), crate::optional_read::Unavailable);
            Ok(())
        })?,
        OpeningAnswerWithheld
    );
    Ok(())
}

pub(crate) fn check_tactic_root(db: &Connection, fen: &str) -> Result<()> {
    check_root(fen, &withheld_opening_positions(db)?)
}

fn check_root(fen: &str, withheld: &[String]) -> Result<()> {
    if !withheld.is_empty() {
        let id = crate::chess::position_id(&crate::chess::position(fen)?);
        ensure!(!withheld.contains(&id), OpeningAnswerWithheld);
    }
    Ok(())
}

pub(crate) fn check_play(
    db: &Connection,
    view: &crate::study::FullLineView,
    stopped: &dyn Fn() -> bool,
) -> Result<()> {
    if let Some(solution) = &view.solution {
        return check_tactic_route(db, solution, stopped);
    }
    if view.step != 0 {
        let mut route = crate::full_line_store::load(db, view.play)?.route;
        let end = usize::try_from(view.step)?;
        ensure!(end <= route.moves.len(), crate::study::Conflict::Attempt);
        route.moves.truncate(end);
        check_tactic_route(db, &route, stopped)?;
    }
    Ok(())
}

/// A standalone correction receipt exposes one or two playback plies and
/// optionally a guide from the resulting board. The finished play separately
/// exposes its entire solution and remains subject to check_play.
pub(crate) fn check_correction(
    db: &Connection,
    view: &crate::study::CorrectionView,
    stopped: &dyn Fn() -> bool,
) -> Result<()> {
    let playback = view.playback.as_ref().ok_or(crate::study::Conflict::Attempt)?;
    ensure!(
        (1..=2).contains(&playback.moves.len()) && playback.moves.last() == view.last_move.as_ref(),
        crate::study::Conflict::Attempt
    );
    let withheld = withheld_opening_positions(db)?;
    check_route(
        &crate::chess::Route {
            fen: playback.before.clone(),
            moves: playback.moves.clone(),
        },
        &withheld,
        stopped,
    )?;
    if view.guide.is_some() {
        ensure!(!stopped(), crate::optional_read::Unavailable);
        check_root(&view.fen, &withheld)?;
    }
    Ok(())
}
