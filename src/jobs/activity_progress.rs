//! Optional observation of addressed detector jobs. This reader never claims work.
use super::ArchiveCheckpoint;
use crate::{db::Database, games, scanner::Detector};
use rusqlite::{Connection, OptionalExtension};
use std::{
    collections::VecDeque,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tempo_activity_wire::{Event, Operation, Progress, ProgressState};

static SEQUENCE: AtomicU64 = AtomicU64::new(1);
const MAX_OBSERVED: usize = 16;
const PAGE: u8 = games::ARCHIVE_RESUME_PAGE;

#[derive(Clone, Copy)]
pub(super) struct Address {
    pub id: i64,
    pub detector: Detector,
    pub whole_archive: bool,
    pub collection: bool,
}

pub(super) struct Observer {
    inbox: Option<SyncSender<Address>>,
    thread: Option<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
}

impl Observer {
    pub fn start(path: &Path) -> Self {
        let (inbox, receiver) = sync_channel::<Address>(32);
        let path = path.to_owned();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = thread::Builder::new()
            .name("tempo-games-progress".into())
            .spawn(move || {
                let Ok(db) = Database::read_with_busy_timeout(&path, Duration::ZERO) else {
                    return;
                };
                let mut work: VecDeque<Scan> = VecDeque::new();
                let mut next_engine_observation = Instant::now();
                let mut search_census = crate::capture_publication::SearchCensus::default();
                let mut census_page_size = 64;
                while !stopping.load(Ordering::Relaxed) {
                    match receiver.recv_timeout(Duration::from_millis(250)) {
                        Ok(address) => {
                            if !work.iter().any(|scan| scan.address.id == address.id) {
                                if work.len() < MAX_OBSERVED {
                                    work.push_back(Scan::new(address));
                                } else {
                                    tempo_activity_wire::note_drop();
                                }
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    }
                    // Admit at most one short read every 250 ms, even while the queue is busy.
                    let began = Instant::now();
                    if let Some(mut scan) = work.pop_front() {
                        let deadline = began + Duration::from_millis(100);
                        db.progress_handler(100, Some(move || Instant::now() >= deadline));
                        let finished = (|| -> anyhow::Result<bool> {
                            let snapshot=db.unchecked_transaction()?;
                            let result=scan.observe(&snapshot)?;
                            snapshot.commit()?;
                            Ok(result)
                        })().unwrap_or(false);
                        db.progress_handler(0, None::<fn() -> bool>);
                        if !finished {
                            work.push_back(scan);
                        }
                    }
                    let deadline = Instant::now() + Duration::from_millis(10);
                    db.progress_handler(100, Some(move || Instant::now() >= deadline));
                    census_page_size = if search_census.advance(&db, census_page_size, deadline).is_ok() {
                        (census_page_size + 32).min(2048)
                    } else {
                        (census_page_size / 2).max(1)
                    };
                    db.progress_handler(0, None::<fn() -> bool>);
                    if began >= next_engine_observation {
                        let deadline = Instant::now() + Duration::from_millis(25);
                        db.progress_handler(100, Some(move || Instant::now() >= deadline));
                        let _ = crate::capture_publication::observe_search_backlog(
                            &db,
                            chrono::Utc::now().timestamp(),
                            crate::game_pipeline::collection_admission(&db),
                            &search_census,
                            deadline,
                        );
                        db.progress_handler(0, None::<fn() -> bool>);
                        next_engine_observation = began + Duration::from_secs(2);
                    }
                    thread::sleep(Duration::from_millis(250).saturating_sub(began.elapsed()));
                }
            })
            .ok();
        Self {
            inbox: thread.as_ref().map(|_| inbox),
            thread,
            stop,
        }
    }

    pub fn offered(&self, address: Address) {
        if let Some(inbox) = &self.inbox {
            if inbox.try_send(address).is_err() {
                tempo_activity_wire::note_drop();
            }
        }
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.inbox.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(super) fn operation(detector: Detector) -> Operation {
    match detector {
        Detector::Mate => Operation::MateScan,
        Detector::Simple => Operation::MaterialScan,
        Detector::Fork => Operation::ForkScan,
        Detector::Capture => Operation::CaptureScan,
        Detector::Line(crate::chess::line_tactics::Family::Pin) => Operation::PinScan,
        Detector::Line(crate::chess::line_tactics::Family::Skewer) => Operation::SkewerScan,
        Detector::Line(crate::chess::line_tactics::Family::Discovery) => Operation::DiscoveryScan,
        Detector::Repertoire => Operation::OpeningScan,
    }
}

#[derive(Default)]
struct Count {
    through: i64,
    games: u64,
}

impl Count {
    fn advance(
        &mut self,
        db: &Connection,
        target: i64,
        legacy_after: Option<&str>,
        detector: Detector,
        receipt_job: Option<i64>,
    ) -> anyhow::Result<()> {
        if self.through >= target {
            return Ok(());
        }
        let page = games::archive_page(db, self.through, target, PAGE)?;
        let mut games = 0;
        for game in &page {
            if legacy_after.is_none_or(|after| game.id.as_str() > after)
                && !crate::game_tactics_cutoff::detector_excluded(db, &game.id, detector)? {
                if let Some(job) = receipt_job && !crate::job_store::has_scan_receipt(db, job,&game.id)? { continue; }
                games += 1;
            }
        }
        self.games += games;
        self.through = if page.len() < usize::from(PAGE) {
            target
        } else {
            page.last().unwrap().ordinal
        };
        Ok(())
    }
}

struct Scan {
    address: Address,
    sequence: u64,
    total: Count,
    completed: Count,
    last_terminal: Option<u64>,
    scope: Option<(i64, Option<String>, i64)>,
    last_report: Option<(u64, Option<u64>, ProgressState)>,
    ordinary: OrdinaryCount,
    archive_baseline: bool,
}

impl Scan {
    fn new(address: Address) -> Self {
        Self {
            address,
            sequence: 0,
            total: Count::default(),
            completed: Count::default(),
            last_report: None,
            last_terminal: None,
            ordinary: OrdinaryCount::default(),
            scope: None,
            archive_baseline: false,
        }
    }

    fn observe(&mut self, db: &Connection) -> anyhow::Result<bool> {
        let Some((version, status, cursor, parent_done)) = db
            .query_row(
                "SELECT j.detector_version,j.status,j.cursor,p.status
                 FROM jobs j LEFT JOIN jobs p ON p.id=j.parent_id WHERE j.id=?1",
                [self.address.id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?
                            .is_none_or(|status| status == "done"),
                    ))
                },
            )
            .optional()?
        else {
            return Ok(true);
        };
        let state = match status.as_str() {
            "done" => ProgressState::Done,
            "failed" => ProgressState::Failed,
            _ if self.address.collection && crate::job_store::puzzle_archive_paused(db)? => {
                ProgressState::Paused
            }
            _ => ProgressState::Running,
        };
        if !self.address.whole_archive {
            let tactics = self.address.detector != Detector::Repertoire;
            if tactics && self.ordinary.scope_revision != crate::capture_publication::eligibility::revision(db)? {
                self.last_terminal=None;
                self.last_report=None;
            }
            if let Some(report) = self.last_report
                && self.last_terminal.is_some()
                && report.2 == state
            {
                return Ok(self.publish(version, 0, report));
            }
            let report = self
                .ordinary
                .advance(db, self.address.id, parent_done, state, self.address.detector)?;
            return Ok(report.is_some_and(|report| self.publish(version, 0, report)));
        }
        let ArchiveCheckpoint::Ordinal { v2 } = ArchiveCheckpoint::decode(cursor.as_deref())?
        else {
            return Ok(self.publish(version, 0, (0, None, state)));
        };
        // Report the remaining legacy scope if a retained ID cursor was converted.
        let legacy = v2.legacy_after_id.as_deref();
        let tactics = self.address.detector != Detector::Repertoire;
        let revision = if tactics { crate::capture_publication::eligibility::revision(db)? } else { 0 };
        if !self
            .scope
            .as_ref()
            .is_some_and(|(through, after, seen)| *through == v2.through && after.as_deref() == legacy && *seen == revision)
        {
            self.scope = Some((v2.through, v2.legacy_after_id.clone(), revision));
            self.total = Count::default();
            self.completed = Count::default();
            self.last_report = None;
            self.archive_baseline = false;
        }
        if self.total.through < v2.through {
            self.total.advance(db, v2.through, legacy, self.address.detector, None)?;
        } else {
            self.completed.advance(db, v2.after_ordinal, legacy, self.address.detector, tactics.then_some(self.address.id))?;
        }
        let caught_up =
            self.total.through >= v2.through && self.completed.through >= v2.after_ordinal;
        self.archive_baseline |= caught_up;
        let total = self.archive_baseline.then_some(self.total.games);
        let completed = if !tactics && state == ProgressState::Done && caught_up {
            total.unwrap_or(self.completed.games)
        } else {
            self.completed.games
        };
        let settled = caught_up;
        let visible_state =
            if matches!(state, ProgressState::Done | ProgressState::Failed) && !settled {
                ProgressState::Running
            } else {
                state
            };
        Ok(self.publish(version, v2.through, (completed, total, visible_state)))
    }

    fn publish(
        &mut self,
        version: i64,
        scope: i64,
        report: (u64, Option<u64>, ProgressState),
    ) -> bool {
        let (completed, total, visible_state) = report;
        // Resend absolute observations after a dropped frame.
        if self.last_report != Some(report) || self.sequence.is_multiple_of(8) {
            tempo_activity_wire::emit(Event::Progress(Progress {
                operation: operation(self.address.detector),
                cohort: self.address.id,
                version,
                scope,
                sequence: SEQUENCE.fetch_add(1, Ordering::Relaxed),
                completed,
                total,
                state: visible_state,
            }));
            self.last_report = Some(report);
        }
        self.sequence = self.sequence.saturating_add(1);
        if matches!(
            visible_state,
            ProgressState::Running | ProgressState::Paused
        ) {
            self.last_terminal = None;
        } else if let Some(terminal) = self.last_terminal {
            return self.sequence - terminal >= 10;
        } else {
            self.last_terminal = Some(self.sequence);
        }
        false
    }
}

#[derive(Default)]
struct OrdinaryCount {
    after: String,
    scanned: u64,
    total: u64,
    frozen: bool,
    seen_completed: u64,
    exact_total: Option<u64>,
    scope_revision: i64,
}

impl OrdinaryCount {
    fn advance(
        &mut self,
        db: &Connection,
        id: i64,
        frozen: bool,
        state: ProgressState,
        detector: Detector,
    ) -> anyhow::Result<Option<(u64, Option<u64>, ProgressState)>> {
        if detector != Detector::Repertoire {
            let revision = crate::capture_publication::eligibility::revision(db)?;
            if self.scope_revision != revision {
                *self = Self { scope_revision: revision, ..Self::default() };
            }
        }
        if frozen != self.frozen {
            self.after.clear();
            self.scanned = 0;
            self.total = 0;
            self.frozen = frozen;
            self.exact_total = None;
        }
        let mut query = db.prepare_cached("SELECT game_id,scanned FROM job_games WHERE job_id=?1 AND game_id>?2 ORDER BY game_id LIMIT ?3")?;
        let mut rows = query.query((id, &self.after, PAGE))?;
        let mut count = 0;
        let mut eligible = 0;
        let mut scanned = 0;
        let mut last = None;
        while let Some(row) = rows.next()? {
            let game: String = row.get(0)?;
            if !crate::game_tactics_cutoff::detector_excluded(db, &game, detector)? {
                scanned += u64::from(row.get::<_,bool>(1)?);
                eligible += 1;
            }
            last=Some(game);
            count += 1;
        }
        // A preparation/step failure discards the entire page, including its cursor.
        if let Some(last) = last {
            self.after = last;
        }
        self.scanned += scanned;
        self.total += eligible;
        self.seen_completed = self.seen_completed.max(self.scanned);
        if count == PAGE {
            return Ok(Some((
                self.seen_completed,
                self.exact_total,
                if state == ProgressState::Paused {
                    state
                } else {
                    ProgressState::Running
                },
            )));
        }
        let total = frozen.then_some(self.total);
        self.exact_total = total;
        let completed = if detector == Detector::Repertoire && frozen && state == ProgressState::Done {
            self.total
        } else {
            self.seen_completed
        };
        self.after.clear();
        self.scanned = 0;
        self.total = 0;
        Ok(Some((
            completed,
            total,
            if !frozen && state == ProgressState::Done {
                ProgressState::Running
            } else {
                state
            },
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_tactic_progress_keeps_its_terminal_state_during_other_repairs() -> anyhow::Result<()> {
        let dir=tempfile::tempdir()?;
        let db=Database::init(&dir.path().join("ordinary-scope"))?;
        games::test_puzzle_game(&db,"eligible",Some("2026.09.01"))?;
        games::test_puzzle_game(&db,"older",Some("2026.08.31"))?;
        games::test_puzzle_game(&db,"unrelated",Some("2026.09.01"))?;
        db.execute("INSERT INTO game_tactic_cutoff_exclusions VALUES('older')",[])?;
        db.execute("INSERT INTO game_tactic_cutoff_repair(game_id) VALUES('unrelated')",[])?;
        db.execute_batch("INSERT INTO jobs(id,provider,username,operation,status) VALUES(1,'archive','','mate_new','done'),(2,'archive','','mate_new','failed');
            INSERT INTO job_games(job_id,game_id,scanned,cutoff_excluded) VALUES(1,'eligible',1,1),(1,'older',0,0),(2,'eligible',0,1),(2,'older',0,0);")?;
        for (job,state,completed) in [(1,ProgressState::Done,1),(2,ProgressState::Failed,0)] {
            let mut scan=Scan::new(Address{id:job,detector:Detector::Mate,whole_archive:false,collection:false});
            scan.observe(&db)?;
            assert_eq!(scan.last_report,Some((completed,Some(1),state)));
        }
        Ok(())
    }

    #[test]
    fn tactic_archive_progress_never_treats_newly_eligible_skipped_game_as_scanned() -> anyhow::Result<()> {
        let dir=tempfile::tempdir()?;
        let mut db=Database::init(&dir.path().join("scope-progress"))?;
        games::test_puzzle_game(&db,"scanned",Some("2026.09.01"))?;
        games::test_puzzle_game(&db,"skipped",Some("2026.08.31"))?;
        db.execute("INSERT INTO game_tactic_cutoff_exclusions VALUES('skipped')",[])?;
        db.execute("INSERT INTO jobs(id,provider,username,operation,status,detector_version,cursor) VALUES(1,'archive','','mate_all','done',2,'{\"v2\":{\"through\":2,\"after_ordinal\":2,\"legacy_after_id\":null}}')",[])?;
        db.execute("INSERT INTO job_games(job_id,game_id,scanned) VALUES(1,'scanned',1)",[])?;
        let mut scan=Scan::new(Address{id:1,detector:Detector::Mate,whole_archive:true,collection:false});
        scan.observe(&db)?;scan.observe(&db)?;
        assert_eq!(scan.last_report,Some((1,Some(1),ProgressState::Done)));
        let tx=db.transaction()?;
        tx.execute("UPDATE games SET played_on='2026.09.01' WHERE id='skipped'",[])?;
        assert!(crate::game_pipeline::refresh_eligibility(&tx,"skipped",false)?.1);
        tx.commit()?;
        scan.observe(&db)?;scan.observe(&db)?;
        assert_eq!(scan.last_report,Some((1,Some(2),ProgressState::Done)));
        assert!(!crate::job_store::has_scan_receipt(&db,1,"skipped")?);
        Ok(())
    }

    #[test]
    fn retired_material_is_skipped_by_archive_replay_and_progress() -> anyhow::Result<()> {
        use crate::jobs::{ArchiveCursor, ArchiveStep, JobReads};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("retired-scope");
        let db = Database::init(&path)?;
        games::test_puzzle_game(&db, "older", Some("2026.09.10"))?;
        games::test_puzzle_game(&db, "next", Some("2026.09.11"))?;
        db.execute("INSERT INTO retired_material_game VALUES('older')", [])?;
        db.execute_batch(r#"INSERT INTO jobs(id,provider,username,operation,status,detector_version,cursor)
            VALUES(1,'archive','','simple_tactics_all','done',2,'{"v2":{"through":2,"after_ordinal":2,"legacy_after_id":null}}');
            INSERT INTO job_games(job_id,game_id,scanned) VALUES(1,'older',0),(1,'next',1);"#)?;
        let read = JobReads::open(&path)?;
        let replay = ArchiveCursor { through: 2, after_ordinal: 0, legacy_after_id: None };
        assert!(matches!(replay.next(&read, Detector::Simple)?, ArchiveStep::Game(g) if g.id == "next"));
        assert!(matches!(replay.next(&read, Detector::Mate)?, ArchiveStep::Game(g) if g.id == "older"));
        for whole_archive in [true, false] {
            let mut scan = Scan::new(Address { id: 1, detector: Detector::Simple, whole_archive, collection: false });
            scan.observe(&db)?;
            scan.observe(&db)?;
            assert_eq!(scan.last_report, Some((1, Some(1), ProgressState::Done)));
        }
        // Negative control exercises the same worker with the retired address
        // missing. Date-only selection would offer the excluded game again.
        db.execute("DELETE FROM retired_material_game WHERE game_id='older'", [])?;
        assert!(matches!(replay.next(&read, Detector::Simple)?, ArchiveStep::Game(g) if g.id == "older"));
        db.execute("INSERT INTO retired_material_game VALUES('older')", [])?;
        assert!(matches!(replay.next(&read, Detector::Simple)?, ArchiveStep::Game(g) if g.id == "next"));
        Ok(())
    }

    #[test]
    fn opening_scan_completion_ignores_dirty_tactic_scope() -> anyhow::Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let folder=tempfile::tempdir()?;
        let mut db=Database::init(&folder.path().join("comparison"))?;
        games::test_puzzle_game(&db,"older",Some("2026.08.31"))?;
        db.execute("INSERT INTO game_tactic_cutoff_exclusions(game_id) VALUES ('older')",[])?;
        db.execute("INSERT INTO game_tactic_cutoff_repair(game_id) VALUES ('older')",[])?;
        db.execute("INSERT INTO jobs(id,provider,username,operation,status) VALUES (1,'archive','','compare_new','running')",[])?;
        db.execute("INSERT INTO job_games(job_id,game_id) VALUES (1,'older')",[])?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context:AuthContext<'_>| match context.action {
            AuthAction::Read{table_name,..} if table_name.starts_with("game_tactic_cutoff_") => Authorization::Deny,
            _=>Authorization::Allow,
        }));
        assert!(crate::capture_publication::eligibility::revision(&db).is_err());
        let tx=db.transaction()?;
        crate::job_store::complete_scan_game(&tx,1,"older",false)?;
        crate::job_store::complete_in(&tx,1,"archive","",None)?;
        tx.commit()?;
        let mut scan=Scan::new(Address{id:1,detector:Detector::Repertoire,whole_archive:false,collection:false});
        for _ in 0..16 { if scan.observe(&db)? { break; } }
        assert_eq!(scan.last_report,Some((1,Some(1),ProgressState::Done)));
        Ok(())
    }

    #[test]
    fn archive_progress_counts_committed_games_across_ordinal_gaps() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("progress.sqlite3");
        let mut writer = Database::init(&path)?;
        writer.execute_batch(
            "INSERT INTO games(ordinal,id,white,black,learner_color,game_ir,occurrence,outcome)
               VALUES (1,'a','w','b','white',zeroblob(8),'[]','*'),
                      (3,'b','w','b','white',zeroblob(8),'[]','*'),
                      (9,'c','w','b','white',zeroblob(8),'[]','*'),
                      (11,'unrelated','w','b','white',zeroblob(8),'[]','*');
             INSERT INTO jobs(id,provider,username,operation,status,detector_version,cursor)
               VALUES (1,'archive','','fork_all','running',1,
                '{\"v2\":{\"through\":9,\"after_ordinal\":1,\"legacy_after_id\":null}}');
             INSERT INTO job_games(job_id,game_id,scanned) VALUES(1,'a',1);",
        )?;
        let reader = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        reader.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Select
            | AuthAction::Read {
                table_name: "jobs", ..
            }
            | AuthAction::Read { table_name:"job_games",column_name:"job_id"|"game_id"|"scanned",.. }
            | AuthAction::Read { table_name:"game_tactic_cutoff_exclusions", column_name:"game_id",.. }
            | AuthAction::Read { table_name:"game_tactic_cutoff_revision", column_name:"singleton"|"revision",.. }
            | AuthAction::Pragma { pragma_name:"user_version",.. }
            | AuthAction::Read {
                table_name: "games",
                column_name: "id" | "ordinal",
                ..
            } => Authorization::Allow,
            _ => Authorization::Deny,
        }));
        let mut scan = Scan::new(Address {
            id: 1,
            detector: Detector::Fork,
            whole_archive: true,
            collection: false,
        });
        scan.observe(&reader)?;
        assert_eq!(scan.last_report, Some((0, None, ProgressState::Running)));
        scan.observe(&reader)?;
        assert_eq!(scan.last_report, Some((1, Some(3), ProgressState::Running)));
        {
            let rejected = writer.transaction()?;
            crate::job_store::yield_turn(
                &rejected,
                1,
                Some("{\"v2\":{\"through\":9,\"after_ordinal\":3,\"legacy_after_id\":null}}"),
                0,
            )?;
            scan.observe(&reader)?;
            assert_eq!(scan.last_report, Some((1, Some(3), ProgressState::Running)));
            rejected.rollback()?;
        }
        let advance = writer.transaction()?;
        crate::job_store::mark_scanned(&advance,1,"b")?;
        crate::job_store::yield_turn(
            &advance,
            1,
            Some("{\"v2\":{\"through\":9,\"after_ordinal\":3,\"legacy_after_id\":null}}"),
            0,
        )?;
        advance.commit()?;
        scan.observe(&reader)?;
        scan.observe(&reader)?;
        assert_eq!(scan.last_report, Some((2, Some(3), ProgressState::Running)));
        Ok(())
    }
    #[test]
    fn interrupted_intake_page_retries_the_same_scope() -> anyhow::Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE job_games(job_id INTEGER, game_id TEXT, scanned INTEGER, PRIMARY KEY(job_id, game_id));
             WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<130)
             INSERT INTO job_games SELECT 1, printf('%03d',x), x%2 FROM n;",
        )?;
        let mut paused_count = OrdinaryCount::default();
        for _ in 0..4 {
            assert!(matches!(
                paused_count.advance(&db, 1, true, ProgressState::Paused, Detector::Fork)?,
                Some((_, _, ProgressState::Paused))
            ));
        }
        let mut count = OrdinaryCount::default();
        count.advance(&db, 1, true, ProgressState::Running, Detector::Fork)?;
        assert_eq!(
            (count.after.as_str(), count.total, count.scanned),
            ("064", 64, 32)
        );

        let mut steps = 0;
        db.progress_handler(
            1,
            Some(move || {
                steps += 1;
                steps > 40
            }),
        );
        let interrupted = count.advance(&db, 1, true, ProgressState::Running, Detector::Fork);
        db.progress_handler(0, None::<fn() -> bool>);
        assert!(interrupted.is_err());
        assert_eq!(
            (count.after.as_str(), count.total, count.scanned),
            ("064", 64, 32)
        );
        count.advance(&db, 1, true, ProgressState::Running, Detector::Fork)?;
        assert_eq!(
            count.advance(&db, 1, true, ProgressState::Running, Detector::Fork)?,
            Some((65, Some(130), ProgressState::Running))
        );
        Ok(())
    }
    #[test]
    fn completed_multi_page_intake_releases_its_observer_slot() -> anyhow::Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE jobs(id INTEGER PRIMARY KEY, detector_version INTEGER, status TEXT, cursor TEXT, parent_id INTEGER);
             INSERT INTO jobs VALUES (1,1,'done',NULL,NULL);
             CREATE TABLE job_games(job_id INTEGER, game_id TEXT, scanned INTEGER, PRIMARY KEY(job_id, game_id));
             WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<65)
             INSERT INTO job_games SELECT 1, printf('%03d',x), 1 FROM n;",
        )?;
        let mut scan = Scan::new(Address {
            id: 1,
            detector: Detector::Fork,
            whole_archive: false,
            collection: false,
        });
        let mut finished = false;
        for _ in 0..30 {
            if scan.observe(&db)? {
                finished = true;
                break;
            }
        }
        assert!(
            finished,
            "a completed multi-page job must free observer capacity"
        );
        assert_eq!(scan.last_report, Some((65, Some(65), ProgressState::Done)));
        Ok(())
    }
    #[test]
    fn failed_retained_archive_without_an_ordinal_releases_its_observer_slot() -> anyhow::Result<()>
    {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE jobs(id INTEGER PRIMARY KEY, detector_version INTEGER, status TEXT, cursor TEXT, parent_id INTEGER);
             INSERT INTO jobs VALUES (1,1,'failed','retained-checkpoint',NULL);",
        )?;
        let mut scan = Scan::new(Address {
            id: 1,
            detector: Detector::Fork,
            whole_archive: true,
            collection: false,
        });
        let mut retired = false;
        for _ in 0..16 {
            if scan.observe(&db)? {
                retired = true;
                break;
            }
        }
        assert!(retired);
        assert_eq!(scan.last_report, Some((0, None, ProgressState::Failed)));
        Ok(())
    }
}
