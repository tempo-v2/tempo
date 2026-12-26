//! Atomic composition of Catalog enrollment and the Games review projection.
use crate::{catalog, chess, games::missed_tactics::{self, Verdict}};
use anyhow::{Result, ensure};

/// Drop an automatic training address and its optional practice link. Preserve
/// the actual move, missed continuation, scores and Games review evidence.
pub(crate) fn exclude_training(tx: &rusqlite::Transaction<'_>, game: &str, ply: usize) -> Result<()> {
    crate::game_puzzles::exclude_training(tx, game, ply)?;
    missed_tactics::detach_exercise(tx, game, ply)
}

/// A corrected material verdict can retire its own training membership. This operation
/// never withdraws a Games review or a mate at the same address.
pub(crate) fn exclude_material(tx: &rusqlite::Transaction<'_>, game: &str, ply: usize) -> Result<()> {
    if catalog::active_game_material(tx, game, ply)? {
        if crate::game_puzzles::has_occurrence(tx, game, ply)? {
            exclude_training(tx, game, ply)?;
        } else {
            // A pre-collection card has no occurrence for exclude_training to retire.
            catalog::withdraw_game_material_at(tx, game, ply)?;
        }
    }
    Ok(())
}

/// The published exercise is the answer authority on every game tactic surface.
pub(crate) struct QualifiedGameTactic<'a> {
    pub game: &'a str,
    pub ply: usize,
    pub played: &'a str,
    pub label: &'a str,
    pub theme: chess::PuzzleTheme,
    pub day: Option<chrono::NaiveDate>,
    pub exercise: &'a crate::full_line::PublishedExercise,
    pub demonstration: &'a [String],
    pub material_gain: Option<i16>,
    pub verdict: Verdict,
    /// Exact mates can reuse a Study card already bound to this exercise.
    pub existing_study_card: Option<&'a str>,
}

pub(crate) fn publish_qualified_game_tactic(
    tx: &rusqlite::Transaction<'_>,
    tactic: QualifiedGameTactic<'_>,
) -> Result<bool> {
    let QualifiedGameTactic {
        game,
        ply,
        played,
        label,
        theme,
        day,
        exercise,
        demonstration,
        material_gain,
        verdict,
        existing_study_card,
    } = tactic;
    let mate = matches!(verdict, Verdict::Mate);
    let answers: Vec<_> = exercise
        .branches()
        .iter()
        .map(|branch| branch.moves[0].clone())
        .collect();
    ensure!(!answers.is_empty(), "A game tactic requires accepted moves");
    if !crate::game_puzzles::missed(exercise, played) {
        exclude_material(tx, game, ply)?;
        return Ok(false);
    }
    if mate && !crate::games::missed_tactics::eligible_mate(tx, game, ply)? {
        missed_tactics::publish(tx, missed_tactics::Finding {
            game, ply, played, motif: label, continuation: demonstration,
        }, Verdict::Mate)?;
        exclude_material(tx, game, ply)?;
        return Ok(false);
    }
    let card = existing_study_card
        .map(str::to_owned)
        .unwrap_or_else(|| chess::id(&["game-puzzle-v1", game, &ply.to_string()]));
    if existing_study_card.is_none() {
        catalog::publish_game_discovery(tx, game, ply, played, exercise, &answers, label)?;
    }
    catalog::extend_game_puzzle_recency(tx, &card, day)?;
    crate::game_puzzles::link_exercise(tx, game, ply, day, label, Some(theme), played, exercise, mate)?;
    if mate {
        missed_tactics::publish(tx, missed_tactics::Finding {
            game, ply, played, motif: label, continuation: demonstration,
        }, Verdict::Mate)?;
        missed_tactics::attach_exercise(tx, game, ply, exercise.key(), exercise.version(), None)?;
    } else if let Verdict::Material { revision, .. } = verdict {
        missed_tactics::link_material_exercise(
            tx, game, ply, revision, &answers, exercise,
            material_gain.map(|gain| (demonstration, gain)),
        )?;
    }
    Ok(true)
}

pub(crate) fn publish_saved_material(
    tx: &rusqlite::Transaction<'_>,
    game: &str,
    ply: usize,
    played: &str,
    motif: &str,
    theme: Option<chess::PuzzleTheme>,
    exercise: &crate::full_line::PublishedExercise,
) -> Result<bool> {
    if !crate::game_puzzles::missed(exercise, played) {
        exclude_material(tx, game, ply)?;
        missed_tactics::project_retained_material(tx, game, ply, played, motif, exercise)?;
        return Ok(false);
    }
    let answers: Vec<_> = exercise
        .branches()
        .iter()
        .map(|branch| branch.moves[0].clone())
        .collect();
    catalog::publish_game_discovery(tx, game, ply, played, exercise, &answers, motif)?;
    let card = chess::id(&["game-puzzle-v1", game, &ply.to_string()]);
    let day = crate::games::archived_source_day(tx, game)?;
    catalog::extend_game_puzzle_recency(tx, &card, day)?;
    crate::game_puzzles::link_exercise(tx, game, ply, day, motif, theme, played, exercise, false)?;
    missed_tactics::project_retained_material(
        tx, game, ply, played, motif, exercise,
    )?;
    Ok(true)
}

/// Retiring a shared material lesson changes both practice surfaces and review.
pub(crate) fn withdraw_material(
    tx: &rusqlite::Transaction<'_>,
    game: &str,
    ply: usize,
) -> Result<bool> {
    let removed = catalog::withdraw_game_material_at(tx, game, ply)?;
    crate::game_puzzles::withdraw_material(tx, game, ply)?;
    missed_tactics::withdraw_material_review(tx, game, ply)?;
    Ok(removed)
}
