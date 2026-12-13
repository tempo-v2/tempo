//! Atomic composition of Catalog enrollment and the Games review projection.
use crate::{catalog, chess, games::missed_tactics::{self, Verdict}};
use anyhow::{Result, ensure};

/// The published exercise is the answer authority on every game tactic surface.
pub(crate) struct QualifiedGameTactic<'a> {
    pub game: &'a str,
    pub ply: usize,
    pub played: &'a str,
    pub label: &'a str,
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
    if !mate {
        ensure!(
            !crate::game_puzzles::has_mate_occurrence(tx, game, ply)?,
            "An accepted mate owns this occurrence"
        );
    }
    if existing_study_card.is_none() {
        catalog::publish_game_discovery(tx, game, ply, played, exercise, &answers, label)?;
    }
    catalog::extend_game_puzzle_recency(tx, &card, day)?;
    crate::game_puzzles::link_exercise(tx, game, ply, day, label, played, exercise, mate)?;
    if answers.iter().any(|answer| answer == played) {
        missed_tactics::withdraw(
            tx,
            game,
            ply,
            match verdict {
                Verdict::Mate => i64::MAX,
                Verdict::Material { revision, .. } => revision,
            },
        )?;
    } else {
        missed_tactics::publish(
            tx,
            missed_tactics::Finding {
                game,
                ply,
                played,
                motif: label,
                continuation: demonstration,
            },
            verdict,
        )?;
        missed_tactics::attach_exercise(
            tx,
            game,
            ply,
            exercise.key(),
            exercise.version(),
            material_gain,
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
    exercise: &crate::full_line::PublishedExercise,
) -> Result<()> {
    let answers: Vec<_> = exercise
        .branches()
        .iter()
        .map(|branch| branch.moves[0].clone())
        .collect();
    catalog::publish_game_discovery(tx, game, ply, played, exercise, &answers, motif)?;
    let card = chess::id(&["game-puzzle-v1", game, &ply.to_string()]);
    let day = crate::games::archived_source_day(tx, game)?;
    catalog::extend_game_puzzle_recency(tx, &card, day)?;
    crate::game_puzzles::link_exercise(tx, game, ply, day, motif, played, exercise, false)?;
    missed_tactics::project_saved_exercise(
        tx, game, ply, played, motif, exercise, false,
    )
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
