//! Named interactive queries use the existing read-only slots and budgets.
use crate::{optional_read, writer::Writer};
use anyhow::Result;
use rusqlite::Connection;
use serde::Serialize;
use std::path::PathBuf;

pub(crate) mod commands;
pub(crate) mod move_glyphs;
pub(crate) mod opening_authoring;
pub(crate) mod position_notes;
pub(crate) mod queries;
pub(crate) mod study;
pub(crate) mod tactic_feedback;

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

pub(crate) struct Command<Input, Output> {
    writer: Writer,
    apply: fn(&mut Connection, Input) -> Result<Output>,
}

impl<Input: Send + 'static, Output: Send + 'static> Command<Input, Output> {
    pub(crate) async fn execute_before(
        &self,
        input: Input,
        deadline: std::time::Instant,
    ) -> Result<Output> {
        let apply = self.apply;
        let deliver = self
            .writer
            .submit_before(false, deadline, None, move |db| apply(db, input))?;
        tokio::time::timeout_at(deadline.into(), deliver.wait())
            .await
            .map_err(|_| crate::writer::Unavailable)?
    }

    pub(crate) async fn execute(&self, input: Input) -> Result<Output> {
        let apply = self.apply;
        self.writer.foreground(move |db| apply(db, input)).await
    }
}
