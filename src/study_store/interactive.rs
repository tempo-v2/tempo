//! Store capabilities for the interactive Study surface.
//! Bind each route to one addressed operation before passing it to the handler.
use super::*;
use crate::{daily_store, full_line, opening_line, optional_read, review, writer::Writer};
use serde::Serialize;
use serde_json::Value;
use std::path::PathBuf;

pub(crate) struct Command<Input, Output> {
    writer: Writer,
    apply: fn(&mut Connection, Input) -> Result<Output>,
}

impl<Input: Send + 'static, Output: Send + 'static> Command<Input, Output> {
    pub(crate) async fn execute(&self, input: Input) -> Result<Output> {
        let apply = self.apply;
        self.writer
            .submit(false, move |db| apply(db, input))?
            .wait()
            .await
    }
}

pub(crate) fn next(writer: Writer) -> Command<Next, Option<Review>> {
    Command {
        writer,
        apply: review::next,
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
        apply: |db, input| opening_line::accept(db, input, chrono::Utc::now().timestamp()),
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

pub(crate) struct Query<Input, Output> {
    database: PathBuf,
    slot: optional_read::Reader,
    read: fn(&mut Connection, Input) -> Result<Output>,
}

impl<Input: Send + 'static, Output: Serialize + 'static> Query<Input, Output> {
    pub(crate) async fn execute(&self, input: Input) -> Result<Vec<u8>> {
        let read = self.read;
        optional_read::read(self.slot, self.database.clone(), move |db| read(db, input)).await
    }
}

pub(crate) fn current(database: PathBuf) -> Query<(), Option<Review>> {
    Query {
        database,
        slot: optional_read::Reader::CurrentStudy,
        read: |db, ()| {
            let tx = db.transaction()?;
            super::current(&tx)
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
