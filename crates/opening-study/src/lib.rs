//! Opening exercise progression. This module receives values only.
//!
//! An exercise ends at its final target. Intermediate decisions can be targets
//! or contextual moves. Selection and persistence are
//! intentionally absent from this module.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Scheduled,
    Teach,
    Recall,
    Replay,
    Show,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Prompt,
    Accepted,
    Correction,
    Complete,
    Changed,
    Closed,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Play {
        movement: String,
        #[serde(default)]
        repertoire_retry: bool,
    },
    Reveal,
    Advance,
    Replay,
    Leave,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Step {
    pub fen: String,
    pub movement: String,
    pub opponent: Option<String>,
    pub answers: Vec<String>,
    pub introduced: bool,
    pub target: bool,
}

impl Step {
    pub fn role(&self, covered: bool) -> Role {
        if self.target {
            if self.introduced {
                Role::Scheduled
            } else {
                Role::Teach
            }
        } else if self.introduced && self.answers.contains(&self.movement) {
            if covered { Role::Replay } else { Role::Recall }
        } else {
            Role::Show
        }
    }

    fn route_moves(&self) -> Vec<String> {
        std::iter::once(self.movement.clone())
            .chain(self.opponent.clone())
            .collect()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Feedback {
    pub before: String,
    pub moves: Vec<String>,
    pub correct: bool,
    pub shown: Option<String>,
    /// Some(true) means Good; Some(false) means Again. None is ungraded.
    pub assessment: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct State {
    pub index: usize,
    pub revision: i64,
    pub phase: Phase,
    pub role: Option<Role>,
    pub feedback: Option<Feedback>,
    #[serde(default)]
    pub repertoire_nudge: bool,
}

#[derive(Debug, Default)]
pub struct Effects {
    /// Only the selected target or an incorrect introduced contextual decision.
    pub assessment: Option<bool>,
    /// Exact moves actually recalled, explicitly revealed, or corrected.
    pub covered: Vec<String>,
    pub target_answered: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Invalid {
    Action,
    Correction,
}

impl State {
    pub fn new(first: &Step, covered: bool) -> Self {
        Self {
            index: 0,
            revision: 0,
            phase: Phase::Prompt,
            role: Some(first.role(covered)),
            feedback: None,
            repertoire_nudge: false,
        }
    }

    pub fn changed(&mut self) {
        self.revision += 1;
        self.phase = Phase::Changed;
        self.role = None;
        self.feedback = None;
        self.repertoire_nudge = false;
    }

    /// Keep the same blind prompt open after a published repertoire mix-up.
    pub fn nudge(&mut self) -> bool {
        if self.phase != Phase::Prompt
            || !matches!(self.role, Some(Role::Scheduled | Role::Recall))
            || self.repertoire_nudge
        {
            return false;
        }
        self.revision += 1;
        self.repertoire_nudge = true;
        true
    }

    /// The adapter validates legal moves before calling this function. The only
    /// additional fact needed by Advance is coverage for the next decision.
    pub fn apply(
        &mut self,
        steps: &[Step],
        action: &Action,
        next_covered: bool,
    ) -> Result<Effects, Invalid> {
        let step = steps.get(self.index).ok_or(Invalid::Action)?;
        let terminal = self.index + 1 == steps.len();
        let mut effects = Effects::default();
        match action {
            Action::Leave if self.phase != Phase::Closed => {
                self.phase = Phase::Closed;
                self.role = None;
                self.feedback = None;
            }
            // A retained client may already have played a guided correction
            // and still have an Advance pending for that accepted miss.
            Action::Advance
                if self.phase == Phase::Accepted
                    && self
                        .feedback
                        .as_ref()
                        .is_some_and(|feedback| !feedback.correct) =>
            {
                self.phase = Phase::Complete;
            }
            Action::Advance if self.phase == Phase::Accepted => {
                let next = steps.get(self.index + 1).ok_or(Invalid::Action)?;
                self.index += 1;
                self.phase = Phase::Prompt;
                self.role = Some(next.role(next_covered));
                self.feedback = None;
            }
            Action::Replay
                if self.phase == Phase::Prompt
                    && matches!(self.role, Some(Role::Replay | Role::Show)) =>
            {
                // Showing unknown context never creates recall coverage or a
                // Learning assessment, and it never turns into a new target.
                self.feedback = Some(Feedback {
                    before: step.fen.clone(),
                    moves: step.route_moves(),
                    correct: true,
                    shown: None,
                    assessment: None,
                });
                self.phase = Phase::Accepted;
                self.role = None;
            }
            Action::Replay if self.phase == Phase::Correction => {
                let feedback = self.feedback.as_mut().ok_or(Invalid::Action)?;
                if feedback.correct {
                    return Err(Invalid::Action);
                }
                feedback.moves = step.route_moves();
                self.phase = Phase::Complete;
            }
            Action::Play { movement, .. } if self.phase == Phase::Correction => {
                if movement != &step.movement {
                    return Err(Invalid::Correction);
                }
                let feedback = self.feedback.as_mut().ok_or(Invalid::Action)?;
                feedback.moves = step.route_moves();
                self.phase = if terminal || !feedback.correct {
                    Phase::Complete
                } else {
                    Phase::Accepted
                };
                // Restoring the line after an accepted alternative retains
                // its existing coverage behavior. Showing a miss adds none.
                if feedback.correct {
                    effects.covered.push(movement.clone());
                }
            }
            Action::Play { .. } | Action::Reveal
                if self.phase == Phase::Prompt
                    && matches!(
                        self.role,
                        Some(Role::Scheduled | Role::Teach | Role::Recall)
                    ) =>
            {
                let played = match action {
                    Action::Play { movement, .. } => Some(movement),
                    _ => None,
                };
                let correct = played.is_some_and(|movement| step.answers.contains(movement));
                let assessment = (step.target || !correct).then_some(correct);
                let alternate = correct && played != Some(&step.movement);
                let restore = alternate && !terminal;
                let moves = if correct && !restore {
                    if alternate {
                        vec![played.expect("correct answer").clone()]
                    } else {
                        step.route_moves()
                    }
                } else {
                    Vec::new()
                };
                self.feedback = Some(Feedback {
                    before: step.fen.clone(),
                    moves,
                    correct,
                    shown: (!correct || restore).then(|| step.movement.clone()),
                    assessment,
                });
                self.phase = if !correct || restore {
                    Phase::Correction
                } else if terminal {
                    Phase::Complete
                } else {
                    Phase::Accepted
                };
                self.role = None;
                effects.assessment = assessment;
                effects.target_answered = step.target;
                // A correct alternate covers that answer only. The authored
                // route answer is covered after its guided correction.
                effects.covered.push(if correct {
                    played.expect("correct answer").clone()
                } else {
                    step.movement.clone()
                });
            }
            _ => return Err(Invalid::Action),
        }
        self.repertoire_nudge = false;
        self.revision += 1;
        Ok(effects)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_intermediate_target_is_assessed_and_advances_after_correction() {
        let steps = [
            Step {
                fen: String::new(),
                movement: "c2c3".into(),
                opponent: Some("g8f6".into()),
                answers: vec!["c2c3".into()],
                introduced: true,
                target: true,
            },
            Step {
                fen: String::new(),
                movement: "b2b4".into(),
                opponent: None,
                answers: vec!["b2b4".into()],
                introduced: false,
                target: true,
            },
        ];
        let mut state = State::new(&steps[0], true);
        assert_eq!(state.role, Some(Role::Scheduled));
        let missed = state.apply(&steps, &Action::Reveal, false).unwrap();
        assert_eq!(missed.assessment, Some(false));
        assert!(missed.target_answered);
        assert_eq!(state.phase, Phase::Correction);
        let mut handoff = state.clone();
        let shown = handoff.apply(&steps, &Action::Replay, false).unwrap();
        assert_eq!(handoff.phase, Phase::Complete);
        assert_eq!(handoff.feedback.unwrap().moves, ["c2c3", "g8f6"]);
        assert_eq!(shown.assessment, None);
        assert!(shown.covered.is_empty());
        let corrected = state
            .apply(
                &steps,
                &Action::Play {
                    movement: "c2c3".into(),
                    repertoire_retry: false,
                },
                false,
            )
            .unwrap();
        assert_eq!(corrected.assessment, None);
        assert!(corrected.covered.is_empty());
        assert_eq!(state.phase, Phase::Complete);

        // The same outgoing position may be retained from the old behavior.
        state.phase = Phase::Accepted;
        let advanced = state.apply(&steps, &Action::Advance, false).unwrap();
        assert_eq!(state.phase, Phase::Complete);
        assert_eq!(state.index, 0);
        assert_eq!(advanced.assessment, None);

        let mut state = State::new(&steps[0], true);
        let answered = state
            .apply(
                &steps,
                &Action::Play {
                    movement: "c2c3".into(),
                    repertoire_retry: false,
                },
                false,
            )
            .unwrap();
        assert_eq!(answered.assessment, Some(true));
        state.apply(&steps, &Action::Advance, false).unwrap();
        assert_eq!(state.role, Some(Role::Teach));
        let taught = state
            .apply(
                &steps,
                &Action::Play {
                    movement: "b2b4".into(),
                    repertoire_retry: false,
                },
                false,
            )
            .unwrap();
        assert_eq!(taught.assessment, Some(true));
        assert_eq!(state.phase, Phase::Complete);
    }
}
