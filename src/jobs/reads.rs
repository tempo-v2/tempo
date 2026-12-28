//! Read capabilities composed for one addressed Games runner turn.
use crate::{
    db::Database,
    game_feedback::{self, Claim, Pair},
    game_pipeline,
    games::{self, ArchiveGame},
    job_store::{self, FeedbackCursor},
    scanner::Detector,
};
use anyhow::Result;
use rusqlite::Connection;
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

    pub fn recover_mate_review(&self, job: i64, deadline: Instant) -> Result<game_pipeline::MateReviewRecovery> {
        game_pipeline::prepare_mate_review_recovery(&self.0, job, deadline)
    }

    pub fn provider_cursor(&self, id: i64) -> Result<job_store::ProviderProgress> {
        job_store::provider_cursor(&self.0, id)
    }

    pub fn cursor(&self, id: i64) -> Result<Option<String>> {
        job_store::cursor(&self.0, id)
    }

    pub fn upload(&self, id: i64) -> Result<Option<String>> {
        job_store::upload(&self.0, id)
    }

    pub fn payload<'a>(&'a self, id: &'a str, deadline: Instant) -> Result<crate::game_payload_store::Input<'a>> {
        crate::game_payload_store::open(&self.0, id, deadline)
    }

    pub fn checkpoint(&self, provider: &str, user: &str) -> Result<Option<i64>> {
        job_store::provider_checkpoint(&self.0, provider, user)
    }

    pub fn archive_end(&self) -> Result<i64> {
        games::archive_end(&self.0)
    }

    pub fn archive_page(&self, after: i64, through: i64, limit: u8) -> Result<Vec<ArchiveGame>> {
        games::archive_page(&self.0, after, through, limit)
    }

    pub fn trend_rechecks_pending(&self)->Result<bool> {
        crate::capture_publication::simplest::rechecks_pending(&self.0)
    }
    pub fn trend_redate_pending(&self)->Result<bool> {
        games::trends::date_refresh_due(&self.0)
    }
    pub fn cutoff_repair_pending(&self)->Result<bool> {crate::game_tactics_cutoff::pending(&self.0)}
    pub fn qualification_pending(&self)->Result<bool> {crate::capture_publication::eligibility::pending(&self.0)}
    pub fn cutoff_reuse_pending(&self)->Result<bool> {crate::capture_publication::eligibility::reuse_pending(&self.0)}

    pub fn cutoff_revision(&self) -> Result<i64> {
        crate::capture_publication::eligibility::revision(&self.0)
    }

    pub fn cutoff_excluded(&self, game: &str, detector: Detector) -> Result<bool> {
        crate::game_tactics_cutoff::detector_excluded(&self.0, game, detector)
    }

    pub fn archive_ordinal(&self, id: &str) -> Result<i64> {
        games::archive_ordinal(&self.0, id)
    }

    pub(super) fn tactic_plan(
        &self,
        game: &str,
        detector: Detector,
        version: i64,
        deadline: Instant,
    ) -> Result<Vec<u8>> {
        game_pipeline::prepare_tactics(&self.0, game, detector, version, deadline)
    }

    pub(super) fn collection_tactic_plan(
        &self, game: &str, detector: Detector, version: i64, deadline: Instant,
    ) -> Result<Vec<u8>> {
        game_pipeline::prepare_collection_tactics(&self.0, game, detector, version, deadline)
    }

    pub fn prepare_material_audits(
        &self,
        batch: &game_pipeline::DetectorBatch,
        deadline: Instant,
    ) -> Result<game_pipeline::MaterialAudits> {
        if batch.detector != Detector::Mate || batch.findings.is_empty() {
            return Ok(game_pipeline::MaterialAudits::new());
        }
        crate::db::Database::with_read_snapshot(&self.0, |snapshot| {
            game_pipeline::prepare_material_audits(snapshot, batch, deadline)
        })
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
        version: i64,
        file: String,
        before: usize,
        bytes: Vec<u8>,
    ) -> Result<game_feedback::Batch> {
        game_feedback::Batch::decode(&self.0, job, claim, version, file, before, bytes)
    }
    pub fn mismatch_prefixes(
        &self,
        game: &str,
        version: i64,
        findings: &[crate::scanner::Observation],
    ) -> Result<crate::games::miss_counts::Prefixes> {
        crate::games::miss_counts::prefixes(
            &self.0,
            game,
            version,
            findings.iter().filter_map(|item| match item {
                crate::scanner::Observation::Repertoire { ply, .. } => Some(*ply),
                _ => None,
            }),
        )
    }

    pub fn feedback_plan(&self, pair: Pair, version: i64, deadline: Instant) -> Result<Vec<u8>> {
        game_feedback::prepare(&self.0, pair, version, deadline)
    }

    pub fn verify_provider_payload(&self, job: i64, file: &str, basis: &str, offset: u64) -> Result<()> {
        crate::game_payload_store::verify_provider_payload(&self.0, job, file, basis, offset)
    }

    pub fn output_basis(&self, job: i64) -> Result<Option<String>> {
        crate::game_payload_store::output_basis(&self.0, job)
    }

    pub fn detector_checkpoint(&self, job: i64) -> Result<(i64, Option<(String, String)>)> {
        job_store::detector_checkpoint(&self.0, job)
    }

    pub fn pending_tactic_game(&self, job:i64) -> Result<Option<String>> {
        job_store::pending_tactic_game(&self.0,job)
    }

    pub fn pending_game(&self, job: i64) -> Result<Option<String>> {
        job_store::pending_game(&self.0, job)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn worker_read_adapter_only_uses_owner_sql_capabilities() {
        let source = include_str!("reads.rs")
            .split_once("#[cfg(test)]\nmod tests")
            .unwrap()
            .0;
        let mut direct = Vec::new();
        for function in source.split("fn ").skip(1) {
            let operation = function.split(['<', '(']).next().unwrap().trim();
            let compact: String = function.chars().filter(|ch| !ch.is_whitespace()).collect();
            for (offset, receiver) in compact.match_indices("self.0.") {
                let access = &compact[offset + receiver.len()..];
                let method = access.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_').next().unwrap();
                direct.push((operation.to_owned(), method.to_owned()));
            }
        }
        let direct: Vec<_> = direct
            .iter()
            .map(|(operation, method)| (operation.as_str(), method.as_str()))
            .collect();
        // The worker owns its connection's deadline. The local test fixture
        // can interrupt it. All SQL statements belong to the called owners.
        assert_eq!(
            direct,
            [
                ("within_turn", "busy_timeout"),
                ("within_turn", "progress_handler"),
                ("within_turn", "progress_handler"),
                ("interrupt_prefix_query", "authorizer"),
                ("interrupt_prefix_query", "progress_handler"),
            ]
        );
    }
}

#[cfg(test)]
mod trend_tests {
    use super::*;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    #[test]
    fn runner_uses_only_games_refresh_signal() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("runner.sqlite");
        let mut db = Database::init(&path)?;
        let reader = Database::read(&path)?;
        reader.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read { table_name: "trend_head", column_name: "redating" | "singleton", .. }
            | AuthAction::Read { table_name: "trend_pending" | "trend_repair", column_name: "", .. } => Authorization::Allow,
            AuthAction::Read { .. } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let reader = JobReads::from_connection_for_test(reader);
        assert!(!reader.trend_redate_pending()?);
        let tx = db.transaction()?;
        games::test_puzzle_game(&tx,"a",None)?;
        games::trends::intake_date(&tx,"a",None)?;
        games::trends::intake_date(&tx,"a",Some("2026-12-15".parse()?))?;
        tx.commit()?;
        assert!(reader.trend_redate_pending()?);
        // The former scheduling query cannot run with the signal-only capability.
        let forbidden = reader.0.query_row("SELECT EXISTS(SELECT 1 FROM trend_redate)", [], |r|r.get::<_,bool>(0));
        assert!(forbidden.is_err());
        assert!(reader.0.prepare("SELECT game FROM trend_repair").is_err());
        assert!(reader.0.prepare("SELECT outcome FROM trend_pending").is_err());
        let tx = db.transaction()?;
        games::trends::redate(&tx)?;
        tx.commit()?;
        assert!(!reader.trend_redate_pending()?);
        Ok(())
    }
}
