//! One addressed read snapshot, then a disposable pure projection outside the transaction.
use crate::{
    chess::{self, limit::ProofBudget},
    db,
    full_line::Surface,
    full_line_store,
    optional_read::{self, Reader, Unavailable},
    study, study_store, tactic_correction, tactic_lesson,
};
use anyhow::{Result, ensure};
use rusqlite::Transaction;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Kind {
    StudyAnswer,
    StudyPlay,
    TacticsPlay,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Address {
    pub dataset: String,
    pub miss_ply: usize,
}

struct Miss {
    route: chess::Route,
    attempted: Option<String>,
}

#[derive(Serialize)]
struct View {
    version: u8,
    dataset: String,
    kind: Kind,
    activity: i64,
    miss_ply: usize,
    lesson: tactic_lesson::Lesson,
}

fn capture(tx: &Transaction<'_>, kind: Kind, id: i64, address: &Address) -> Result<Option<Miss>> {
    study::check_dataset(Some(&address.dataset), &db::dataset(tx)?)?;
    let ply = address.miss_ply;
    match kind {
        Kind::StudyAnswer => {
            if ply != 0 || full_line_store::for_review(tx, id)?.is_some() {
                return Ok(None);
            }
            let Some((answer, attempted)) = study_store::disclosed_answer_miss(tx, id)? else {
                return Ok(None);
            };
            let Some(route) = tactic_correction::original(tx, "answer", id)? else {
                return Ok(None);
            };
            if route.moves != [answer] {
                return Ok(None);
            }
            Ok(Some(Miss { route, attempted }))
        }
        Kind::StudyPlay | Kind::TacticsPlay => {
            let surface = if matches!(kind, Kind::StudyPlay) {
                Surface::Study
            } else {
                Surface::Tactics
            };
            let Some(action) = full_line_store::disclosed_play_miss(tx, id, ply, surface)? else {
                return Ok(None);
            };
            if matches!(kind, Kind::StudyPlay) {
                let Some(attempt) = full_line_store::review_for_play(tx, id)? else {
                    return Ok(None);
                };
                if study_store::state(tx)? != Some(attempt) {
                    return Ok(None);
                }
            }
            let Some(route) = tactic_correction::original(tx, "puzzle", id)? else {
                return Ok(None);
            };
            Ok(Some(Miss {
                route,
                attempted: action.played().map(str::to_owned),
            }))
        }
    }
}

pub(crate) struct Read(PathBuf);
pub(crate) fn query(path: PathBuf) -> Read {
    Read(path)
}

impl Read {
    pub(crate) async fn execute(
        self,
        kind: Kind,
        activity: i64,
        address: Address,
    ) -> Result<Vec<u8>> {
        let reader = Reader::TacticExplanation;
        optional_read::project_before(
            reader,
            self.0,
            reader.deadline(),
            optional_read::VM_BUDGET,
            move |db, _| {
                let tx = db.transaction().map_err(|_| Unavailable)?;
                let miss = capture(&tx, kind, activity, &address).map_err(|e| {
                    if e.is::<study::Conflict>() {
                        e
                    } else {
                        Unavailable.into()
                    }
                })?;
                // Unlike the active Study correction, a retained Practice
                // decision may overlap a subsequent blind Study exercise.
                let withheld = if matches!(kind, Kind::TacticsPlay) && miss.is_some() {
                    crate::study_disclosure::withheld_opening_positions(&tx)
                        .map_err(|_| Unavailable)?
                } else {
                    Vec::new()
                };
                Ok((address, miss, withheld))
            },
            move |(address, miss, withheld), deadline, cancelled| {
                let limit = ProofBudget::new(deadline, &cancelled);
                let evidence = match miss {
                    Some(input) => {
                        let lines =
                            chess::strict_position(&input.route.fen)
                                .ok()
                                .and_then(|mut board| {
                                    let m = chess::parse_move(&board, input.route.moves.first()?)
                                        .ok()?;
                                    pgn_reader::shakmaty::Position::play_unchecked(&mut board, m);
                                    crate::lesson_analysis::lookup(&chess::fen(&board))
                                });
                        match lines {
                            Some(lines) => chess::evidence::explain(
                                &input.route,
                                input.attempted.as_deref(),
                                &limit,
                                &lines,
                            ),
                            None => chess::evidence::verify(
                                &input.route,
                                input.attempted.as_deref(),
                                &limit,
                            ),
                        }
                        .map_err(|_| Unavailable)?
                    }
                    None => None,
                };
                if let Some(facts) = &evidence {
                    ensure!(
                        !facts
                            .shows_move_from(&withheld, &limit)
                            .map_err(|_| Unavailable)?,
                        crate::study_disclosure::OpeningAnswerWithheld
                    );
                }
                let view = evidence.map(|facts| View {
                    version: 1,
                    dataset: address.dataset,
                    kind,
                    activity,
                    miss_ply: address.miss_ply,
                    lesson: tactic_lesson::compose(facts),
                });
                let bytes = optional_read::encode(view, deadline, cancelled)?;
                ensure!(bytes.len() <= 16 * 1024, Unavailable);
                Ok(bytes)
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests;
