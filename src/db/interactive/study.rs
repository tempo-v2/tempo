//! Store capabilities for the interactive Study surface.
//! Bind each route to one addressed operation before passing it to the handler.
pub(crate) use super::{Command, Query};
use crate::study::{AcceptedView, Activity, AnswerIntentV1, Next, Review};
use crate::study_store;
use crate::{daily_store, full_line, opening_line, optional_read, review, writer::Writer};
use rusqlite::Connection;
use serde_json::Value;
use std::{path::PathBuf, time::Duration};

fn present_opening_name(db: &Connection, review: &mut Option<Review>) {
    let Some(Review {
        color,
        activity: Activity::OpeningLine { opening, .. },
        ..
    }) = review
    else {
        return;
    };
    opening.repertoire_label = crate::catalog::repertoire_label(db, &opening.repertoire, color)
        .ok()
        .flatten();
}

pub(crate) fn next(writer: Writer) -> Command<Next, Option<Review>> {
    Command {
        writer,
        apply: |db, input| {
            // Next has already settled its transaction. Display reads must not
            // wait for a lock or change the accepted outcome.
            let mut result = review::next(db, input)?;
            if matches!(
                &result,
                Some(Review {
                    activity: Activity::OpeningLine { .. },
                    ..
                })
            ) && let Ok(wait) = db.pragma_query_value(None, "busy_timeout", |row| row.get(0))
                && db.busy_timeout(Duration::ZERO).is_ok()
            {
                present_opening_name(db, &mut result);
                let _ = db.busy_timeout(Duration::from_millis(wait));
            }
            Ok(result)
        },
    }
}

pub(crate) fn answer(writer: Writer) -> Command<AnswerIntentV1, AcceptedView> {
    Command {
        writer,
        apply: review::answer,
    }
}

pub(crate) fn opening_line(writer: Writer) -> Command<opening_line::Command, Value> {
    Command {
        writer,
        apply: review::opening_command,
    }
}

pub(crate) fn puzzle_move(writer: Writer) -> Command<full_line::Move, full_line::MoveReply> {
    Command {
        writer,
        apply: |db, input| review::move_full_line(db, input, review::FullLineSurface::Study),
    }
}

pub(crate) fn add_new(
    writer: Writer,
) -> Command<daily_store::add_new::Command, daily_store::add_new::Reply> {
    Command {
        writer,
        apply: |db, input| daily_store::add_new::submit(db, input, chrono::Utc::now().timestamp()),
    }
}

pub(crate) fn current(database: PathBuf) -> Query<(), Option<Review>> {
    Query {
        database,
        slot: optional_read::Reader::CurrentStudy,
        read: |db, ()| {
            let tx = db.transaction()?;
            let mut result = study_store::current(&tx)?;
            present_opening_name(&tx, &mut result);
            Ok(result)
        },
    }
}

pub(crate) fn opening_label(database: PathBuf) -> Query<opening_line::RunQuery, Option<String>> {
    Query {
        database,
        slot: optional_read::Reader::OpeningLabel,
        read: |db, query| {
            let tx = db.transaction()?;
            let Some((repertoire, color)) = opening_line::label_address(&tx, query)? else {
                return Ok(None);
            };
            crate::catalog::repertoire_label(&tx, &repertoire, &color)
        },
    }
}

pub(crate) fn opening_handoff(database: PathBuf) -> Query<opening_line::StepQuery, bool> {
    Query {
        database,
        slot: optional_read::Reader::OpeningHandoff,
        read: |db, step| {
            let tx = db.transaction()?;
            opening_line::require_accepted_leave(&tx, step)?;
            Ok(opening_line::has_current(&tx)? || study_store::state(&tx)?.is_some())
        },
    }
}

pub(crate) fn game_departure(
    database: PathBuf,
) -> Query<crate::opening_line::StepQuery, Option<crate::game_departure::Cue>> {
    Query {
        database,
        slot: optional_read::Reader::GameDeparture,
        read: |db, step| {
            let tx = db.transaction()?;
            let Some((card, position, version)) = opening_line::disclosed_step(&tx, step)? else {
                return Ok(None);
            };
            crate::game_departure::latest(&tx, &card, &position, &version)
        },
    }
}

pub(crate) fn counts(database: PathBuf) -> Query<(), Option<Value>> {
    Query {
        database,
        slot: optional_read::Reader::Counts,
        read: |db, ()| review::counts(db),
    }
}

pub(crate) fn addition_status(database: PathBuf) -> Query<String, daily_store::add_new::Reply> {
    Query {
        database,
        slot: optional_read::Reader::StudyAddition,
        read: |db, request| daily_store::add_new::status(db, &request),
    }
}
