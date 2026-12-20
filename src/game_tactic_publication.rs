//! Atomic composition of Catalog enrollment and the Games review projection.
use crate::{catalog, chess, games::missed_tactics::{self, Verdict}};
use anyhow::{Result, ensure};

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
) -> Result<()> {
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
    let card = existing_study_card
        .map(str::to_owned)
        .unwrap_or_else(|| chess::id(&["game-puzzle-v1", game, &ply.to_string()]));
    if existing_study_card.is_none() {
        crate::publication_composition::publish_game_line(tx, game, ply, played, exercise, &answers, label)?;
    }
    catalog::extend_game_puzzle_recency(tx, &card, day)?;
    crate::game_puzzles::link_exercise(tx, game, ply, day, label, Some(theme), played, exercise, mate)?;
    let found = answers.iter().any(|answer| answer == played);
    if mate {
        if found {
            missed_tactics::withdraw(tx, game, ply, i64::MAX)?;
        } else {
            missed_tactics::publish(tx, missed_tactics::Finding {
                game, ply, played, motif: label, continuation: demonstration,
            }, Verdict::Mate)?;
        }
        if !found {
            missed_tactics::attach_exercise(tx, game, ply, exercise.key(), exercise.version(), None)?;
        }
    } else if let Verdict::Material { revision, .. } = verdict && !found {
        missed_tactics::link_material_exercise(
            tx, game, ply, revision, &answers, exercise,
            material_gain.map(|gain| (demonstration, gain)),
        )?;
    }
    Ok(())
}

pub(crate) fn publish_saved_material(
    tx: &rusqlite::Transaction<'_>,
    game: &str,
    ply: usize,
    played: &str,
    motif: &str,
    theme: Option<chess::PuzzleTheme>,
    exercise: &crate::full_line::PublishedExercise,
) -> Result<()> {
    let answers: Vec<_> = exercise
        .branches()
        .iter()
        .map(|branch| branch.moves[0].clone())
        .collect();
    let card = chess::id(&["game-puzzle-v1", game, &ply.to_string()]);
    crate::publication_composition::publish_game_line(tx, game, ply, played, exercise, &answers, motif)?;
    let day = crate::games::archived_source_day(tx, game)?;
    catalog::extend_game_puzzle_recency(tx, &card, day)?;
    crate::game_puzzles::link_exercise(tx, game, ply, day, motif, theme, played, exercise, false)?;
    missed_tactics::project_retained_material(
        tx, game, ply, played, motif, exercise,
    )
}

/// Retiring a shared material lesson changes both practice surfaces and review.
pub(crate) fn withdraw_material(
    tx: &rusqlite::Transaction<'_>,
    game: &str,
    ply: usize,
) -> Result<bool> {
    let removed = crate::publication_composition::withdraw_game(tx, game, ply)?;
    crate::game_puzzles::withdraw_material(tx, game, ply)?;
    missed_tactics::withdraw_material_review(tx, game, ply)?;
    Ok(removed)
}
