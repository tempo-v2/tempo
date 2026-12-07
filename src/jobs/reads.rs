//! Read capabilities composed for one addressed Games runner turn.
use crate::{
    db::Database,
    game_feedback::{self, Claim, Pair},
    game_pipeline,
    job_store::{self, ArchiveGame, FeedbackCursor},
    scanner::TacticProgram,
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    path::Path,
    time::{Duration, Instant},
};

pub(super) struct JobReads(Connection);
impl JobReads {
    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self(Database::read_with_busy_timeout(
            path,
            Duration::ZERO,
        )?))
    }

    #[cfg(test)]
    pub(super) fn from_connection_for_test(db: Connection) -> Self {
        Self(db)
    }

    pub fn within_turn<T>(&self, deadline: Instant, work: impl FnOnce() -> Result<T>) -> Result<T> {
        self.0.busy_timeout(Duration::ZERO)?;
        self.0
            .progress_handler(1_000, Some(move || Instant::now() >= deadline));
        let result = work();
        self.0.progress_handler(0, None::<fn() -> bool>);
        result
    }

    #[cfg(test)]
    pub(super) fn interrupt_prefix_query(&self) {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::{Arc, atomic::{AtomicBool, Ordering::Relaxed}};

        let interrupted = Arc::new(AtomicBool::new(false));
        let prefix_read = interrupted.clone();
        self.0.authorizer(Some(move |event: AuthContext<'_>| {
            if matches!(event.action, AuthAction::Read { table_name: "games", column_name: "game_ir" }) {
                prefix_read.store(true, Relaxed);
            }
            Authorization::Allow
        }));
        self.0.progress_handler(1, Some(move || interrupted.load(Relaxed)));
    }

    pub fn cursor(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .0
            .query_row("SELECT cursor FROM jobs WHERE id=?1", [id], |row| {
                row.get(0)
            })?)
    }

    pub fn upload(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .0
            .query_row("SELECT game_payload_id FROM jobs WHERE id=?1", [id], |row| {
                row.get(0)
            })?)
    }

    pub fn payload<'a>(&'a self, id: &'a str, deadline: Instant) -> Result<crate::game_payload_store::Input<'a>> {
        crate::game_payload_store::open(&self.0, id, deadline)
    }

    pub fn checkpoint(&self, provider: &str, user: &str) -> Result<Option<i64>> {
        Ok(self
            .0
            .query_row(
                "SELECT through_at FROM provider_checkpoint WHERE provider=?1 AND username=?2",
                params![provider, user],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn archive_end(&self) -> Result<i64> {
        job_store::archive_end(&self.0)
    }

    pub fn archive_page(&self, after: i64, through: i64, limit: u8) -> Result<Vec<ArchiveGame>> {
        job_store::archive_page(&self.0, after, through, limit)
    }

    pub fn archive_ordinal(&self, id: &str) -> Result<i64> {
        Ok(self
            .0
            .query_row("SELECT ordinal FROM games WHERE id=?1", [id], |row| {
                row.get(0)
            })?)
    }

    pub fn capture_plan(
        &self,
        game: &str,
        capture: TacticProgram,
        deadline: Instant,
    ) -> Result<Vec<u8>> {
        game_pipeline::prepare_capture(&self.0, game, capture, deadline)
    }

    pub(crate) fn mate_plan(&self, game: &str, deadline: Instant) -> Result<Vec<u8>> {
        game_pipeline::prepare_mates(&self.0, game, deadline)
    }

    pub fn feedback_cursor(&self, job: i64) -> Result<Option<FeedbackCursor>> {
        job_store::feedback_cursor(&self.0, job)
    }

    pub fn feedback_claim(&self, job: i64) -> Result<Claim> {
        game_feedback::claim(&self.0, job)
    }

    pub fn decode_feedback(
        &self,
        job: i64,
        claim: Claim,
        file: String,
        before: usize,
        bytes: Vec<u8>,
    ) -> Result<game_feedback::Batch> {
        game_feedback::Batch::decode(&self.0, job, claim, file, before, bytes)
    }
    pub fn mismatch_prefixes(
        &self,
        game: &str,
        version: i64,
        findings: &[crate::scanner::Observation],
    ) -> Result<crate::games::miss_counts::Prefixes> {
        if version != crate::scanner::REPERTOIRE_VERSION {
            return Ok(Default::default());
        }
        crate::games::miss_counts::prefixes(
            &self.0,
            game,
            findings.iter().filter_map(|item| match item {
                crate::scanner::Observation::Repertoire { ply, .. } => Some(*ply),
                _ => None,
            }),
        )
    }

    pub fn feedback_plan(&self, pair: Pair, deadline: Instant) -> Result<Vec<u8>> {
        game_feedback::prepare(&self.0, pair, deadline)
    }

    pub fn output_basis(&self, job: i64) -> Result<Option<String>> {
        crate::game_payload_store::output_basis(&self.0, job)
    }

    pub fn detector_checkpoint(&self, job: i64) -> Result<(i64, Option<(String, String)>)> {
        let (version, game, file): (i64, Option<String>, Option<String>) = self.0.query_row(
            "SELECT detector_version,detector_game,game_payload_id FROM jobs WHERE id=?1",
            [job],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        ensure!(
            game.is_some() == file.is_some(),
            "incomplete sealed detector checkpoint"
        );
        Ok((version, game.zip(file)))
    }

    pub fn pending_game(&self, job: i64) -> Result<Option<String>> {
        job_store::pending_game(&self.0, job)
    }
}
