    use super::test_support::{fixture_evidence, test_deadline};
    use super::*;
    use crate::{
        db::Database,
        review,
        study::{AnswerAction, AnswerIntentV1, Next},
        study_store,
        tactic_qualification::Score,
    };

    #[test]
    fn qualification_ignores_runner_progress_and_fences_late_work() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let folder = tempfile::tempdir()?;
        let mut db = Database::init(&folder.path().join("independent"))?;
        games::test_puzzle_game(&db, "eligible", Some("2026.09.01"))?;
        db.execute("INSERT INTO game_tactic_cutoff_repair(game_id,target_excluded,after_job)
                    VALUES ('eligible',1,153)", [])?;
        let deny_runner = |db: &Connection| {
            db.flush_prepared_statement_cache();
            db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
                AuthAction::Read {table_name, ..} | AuthAction::Update {table_name, ..}
                | AuthAction::Delete {table_name} | AuthAction::Insert {table_name}
                    if matches!(table_name,"job_games"|"jobs"|"game_tactic_cutoff_repair") =>
                        Authorization::Deny,
                _ => Authorization::Allow,
            }));
        };
        deny_runner(&db);
        let finding = crate::scanner::SimpleFinding {
            exchange: None, ply: 0, position: chess::position_id(&chess::position(FEN)?),
            fen: FEN.into(), played: "e1e2".into(), legal: vec![A.into(), B.into()],
            captures: vec![A.into()], forks: vec![], lines: vec![],
        };
        let tx = db.transaction()?;
        simplest::record(&tx, 1, "eligible", &finding, false)?;
        tx.commit()?;
        let admission = CollectionAdmission::RecentAndArchive;
        let offer = |db: &Connection| worker_shared_offer(db, 0, admission);
        // Negative control: route the real eligibility read through Runner's marker.
        db.execute_batch("CREATE TEMP VIEW retired_material_game AS
                          SELECT game_id FROM main.game_tactic_cutoff_repair")?;
        assert!(offer(&db).unwrap_err().to_string().contains("game_tactic_cutoff_repair"));
        db.execute_batch("DROP VIEW temp.retired_material_game")?;
        deny_runner(&db);
        let turn = offer(&db)?;
        let work: Work = serde_json::from_value(turn["work"].clone())?;
        assert_eq!(work.game, "eligible");
        status(&db)?;
        assert_eq!(simplest::search_backlog(&db, 0, admission, test_deadline())?.searches, 2);
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        db.execute("DELETE FROM game_tactic_cutoff_repair", [])?;
        assert_eq!(turn, offer(&db)?);
        let tx = db.transaction()?;
        tx.execute("UPDATE games SET played_on='2026.08.31' WHERE id='eligible'", [])?;
        crate::game_pipeline::refresh_eligibility(&tx, "eligible", false)?;
        tx.commit()?;
        deny_runner(&db);
        // No projection has advanced. Membership alone must fence outstanding work.
        assert!(offer(&db)?["work"].is_null());
        assert!(simplest::prepare(&db, &work, &Evidence::Terminal, &[], test_deadline())
            .err().context("Expected late turn to be stale")?.is::<StaleWork>());
        let tx = db.transaction()?;
        assert!(simplest::retry(&tx, &work, Failure::Busy, 0).unwrap_err().is::<StaleWork>());
        eligibility::repair_qualification(&tx)?;
        tx.commit()?;
        Ok(())
    }

    #[test]
    fn cutoff_migration_and_import_preserve_evidence_and_offer_only_eligible_work() -> Result<()> {
        use crate::capture_publication::eligibility as cutoff;
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("cutoff.sqlite3");
        let mut db = Database::predecessor(&path, 109)?;
        let upload = |db: &mut Connection, name: &str, date: &str| -> Result<(String, i64)> {
            db.execute("INSERT INTO jobs(provider,username,operation,status) VALUES ('pgn','Learner','upload','running')", [])?;
            let job = db.last_insert_rowid();
            let pgn = format!("[White \"Learner\"]\n[Black \"{name}\"]\n[Date \"{date}\"]\n[SetUp \"1\"]\n[FEN \"{FEN}\"]\n\n1. Ke2 1/2-1/2");
            let game = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
            crate::game_pipeline::archive_upload(db, &game, job, 50)?;
            let id: String = db.query_row("SELECT game_id FROM job_games WHERE job_id=?1", [job], |r| r.get(0))?;
            Ok((id, job))
        };
        let (old, _) = upload(&mut db, "Old", "2026.08.31")?;
        let (inclusive, _) = upload(&mut db, "Inclusive", "2026.09.01")?;
        let (later, _) = upload(&mut db, "Later", "2026.09.02")?;
        let board = chess::position(FEN)?;
        let finding = crate::scanner::SimpleFinding {
            exchange: None, ply: 0, position: chess::position_id(&board),
            fen: FEN.into(), played: "e1e2".into(), legal: vec![A.into(), B.into()],
            captures: vec![A.into()], forks: vec![], lines: vec![],
        };
        let tx = db.transaction()?;
        for game in [&old, &inclusive, &later] {
            simplest::record(&tx, 1, game, &finding, false)?;
        }
        tx.commit()?;
        let offer = |db: &Connection| worker_shared_offer(db, 0, CollectionAdmission::RecentAndArchive);
        let old_work: Work = serde_json::from_value(offer(&db)?["work"].clone())?;
        assert_eq!(old_work.game, old);
        let saved_scores = "[{\"saved\":true}]";
        db.execute("UPDATE simple_game_tactic_work SET cursor=1,scores=?2 WHERE game_id=?1", params![old, saved_scores])?;
        let unfinished: Work = serde_json::from_value(offer(&db)?["work"].clone())?;
        assert_eq!(unfinished.game, old);
        drop(db);
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        assert!(cutoff::excluded(&db, &old)?);
        assert!(!cutoff::excluded(&db, &inclusive)?);
        assert!(!cutoff::excluded(&db, &later)?);
        assert!(db.query_row("SELECT outcome='retired' AND scores='[]' AND cursor=1
            FROM simple_game_tactic_work WHERE game_id=?1", [&old], |r| r.get::<_, bool>(0))?);
        let deadline = test_deadline();
        assert!(matches!(simplest::prepare(&db, &old_work, &Evidence::Terminal, &[], deadline)?,
            simplest::Prepared::Replay(outcome) if outcome == "kept"));
        assert!(simplest::prepare(&db, &unfinished, &Evidence::Terminal, &[], deadline)
            .err().context("Retired offer must be stale")?.is::<StaleWork>());
        assert_eq!(simplest::search_backlog(&db, 0, CollectionAdmission::RecentAndArchive, deadline)?.searches, 4);
        assert_eq!(offer(&db)?["work"]["game"], inclusive);
        let (_, older_job) = upload(&mut db, "Imported old", "2026.08.31")?;
        let (_, new_job) = upload(&mut db, "Imported new", "2026.09.01")?;
        let (unknown, unknown_job) = upload(&mut db, "Unknown date", "????.??.??")?;
        let tactics = |job| db.query_row("SELECT count(*) FROM jobs WHERE parent_id=?1 AND tactic_detector IS NOT NULL",[job], |r| r.get::<_,u64>(0));
        assert_eq!((tactics(older_job)?,tactics(new_job)?,tactics(unknown_job)?),(0,2,0));
        assert!(cutoff::excluded(&db, &unknown)?);
        // The canonical archive can enrich a previously unknown date through
        // a duplicate import. Only mate scanning may resume.
        let (enriched, enriched_job) = upload(&mut db, "Unknown date", "2026.09.02")?;
        assert_eq!(enriched, unknown);
        assert!(!cutoff::excluded(&db, &enriched)?);
        assert!(cutoff::pending(&db)?);
        assert!(status(&db).err().context("Dirty aggregate must be unavailable")?.is::<Unavailable>());
        assert_eq!(offer(&db)?["work"]["game"],inclusive);
        while cutoff::pending(&db)? { let tx = db.transaction()?; crate::game_pipeline::advance_tactic_scope(&tx)?; tx.commit()?; }
        assert_eq!(db.query_row("SELECT count(*) FROM jobs WHERE parent_id=?1 AND tactic_detector IS NOT NULL",[enriched_job], |r| r.get::<_,u64>(0))?,1);
        assert!(cutoff::material_excluded(&db, &enriched)?);
        assert!(status(&db).is_ok());
        Ok(())
    }

    #[test]
    fn stockfish_census_walks_retained_pages_without_gating_qualification() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let mut writer = Database::init(&path)?;
        writer.execute(
            "INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome)
             VALUES('fixture','White','Black','white',zeroblob(8),'fixture','*')",
            [],
        )?;
        let reader = Database::read(&path)?;
        reader.authorizer(Some(|context: rusqlite::hooks::AuthContext<'_>| match context.action {
            rusqlite::hooks::AuthAction::Read { table_name: "simple_game_tactic_work", .. } => {
                rusqlite::hooks::Authorization::Deny
            }
            _ => rusqlite::hooks::Authorization::Allow,
        }));
        let budget = || Instant::now() + Duration::from_secs(5);
        let mut census = SearchCensus::default();
        assert!(census.advance(&reader, 1, budget()).is_err());

        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        writer.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Insert { table_name } | AuthAction::Update { table_name, .. }
            | AuthAction::Delete { table_name }
                if table_name != "simple_game_tactic_work" => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let board = chess::position(FEN)?;
        let tx = writer.transaction()?;
        for ply in 0..3 {
            assert_eq!(simplest::record(
                &tx,
                1,
                "fixture",
                &crate::scanner::SimpleFinding {
                    exchange: None,
                    ply,
                    position: chess::position_id(&board),
                    fen: FEN.into(),
                    played: "e1e2".into(),
                    legal: vec![A.into(), B.into()],
                    captures: vec![A.into()],
                    forks: vec![],
                    lines: vec![],
                },
                false,
            )?, 1);
        }
        tx.commit()?;

        let reader = Database::read(&path)?;
        let version = || reader.pragma_query_value(None, "data_version", |row| row.get(0));
        for _ in 0..2 {
            census.advance(&reader, 1, budget())?;
            assert!(census.last.is_none());
        }
        census.advance(&reader, 1, budget())?;
        let sample = tempo_activity_wire::EngineBacklog { searches: 2, more: true, ..Default::default() };
        let exact = census.finish_observation(version()?, sample);
        assert_eq!(exact.searches, 6);
        assert!(!exact.estimated);
        writer.execute("UPDATE simple_game_tactic_work SET cursor=1 WHERE ply=0", [])?;
        assert!(census.finish_observation(version()?, sample).estimated);

        writer.execute("UPDATE simple_game_tactic_work SET legal='[broken' WHERE ply=0", [])?;
        writer.execute("UPDATE simple_game_tactic_work SET exchange_progress='{broken' WHERE ply=1", [])?;
        let pending = simplest::search_backlog(&reader, 0, CollectionAdmission::RecentAndArchive, budget())?;
        assert_eq!((pending.searches, pending.unknown_findings, pending.more), (4, 2, false));

        let mut census = SearchCensus::default();
        for _ in 0..3 {
            census.advance(&reader, 1, budget())?;
        }
        let restored = census.finish_observation(version()?, sample);
        assert_eq!((restored.searches, restored.unknown_findings, restored.more), (4, 2, false));
        assert!(!restored.estimated);

        writer.execute(
            "UPDATE simple_game_tactic_work SET legal=?1,exchange_progress=?2 WHERE ply=0",
            (
                json!([42, A]).to_string(),
                json!({"checked": [], "pending": {"fen": FEN, "roots": [A], "defense": false}}).to_string(),
            ),
        )?;
        writer.execute(
            "UPDATE simple_game_tactic_work SET exchange_progress=?1 WHERE ply=1",
            [json!({"checked": [], "pending": {}}).to_string()],
        )?;
        let pending = simplest::search_backlog(&reader, 0, CollectionAdmission::RecentAndArchive, budget())?;
        assert_eq!((pending.searches, pending.unknown_findings, pending.more), (5, 2, false));

        let expired = simplest::search_backlog(
            &reader, 0, CollectionAdmission::RecentAndArchive, Instant::now(),
        )?;
        assert_eq!(expired.searches, 0);
        assert!(expired.more && expired.status_partial);
        let mut census = SearchCensus::default();
        assert!(census.advance(&reader, 1, Instant::now()).is_err());
        assert_eq!(census.through, 0);
        for _ in 0..3 {
            census.advance(&reader, 1, budget())?;
        }
        let complete = census.finish_observation(version()?, sample);
        assert_eq!((complete.searches, complete.unknown_findings, complete.more), (5, 2, false));
        assert!(!complete.estimated);
        Ok(())
    }

    #[test]
    fn replay_hints_are_written_only_by_the_games_owner() {
        let qualification = include_str!("../capture_publication.rs");
        assert!(qualification.contains("games::missed_tactics::project_retained_fork_review("));
        assert!(
            !qualification.contains("game_better_captures") && !qualification.contains("game_fork_review"),
            "qualification must use the Games replay intake"
        );
    }

    const FEN: &str = "4k3/8/8/n2n4/8/8/8/R2RK3 w - - 0 1";
    const A: &str = "a1a5";
    const B: &str = "d1d5";

    fn existing(db: &Connection, fen: Option<&str>) -> Result<String> {
        db.execute(
            "INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome) VALUES ('game','w','b','white',zeroblob(8),'fixture','*')",
            [],
        )?;
        let position = chess::position_id(&chess::position(FEN)?);
        db.execute(
            "INSERT INTO missed_captures VALUES ('game',0,?1,'e1e2',?2,?3,1)",
            params![position, serde_json::to_string(&[A, B])?, fen],
        )?;
        let plan = catalog::prepare_tactic(catalog::TacticInput {
            name: "Original name",
            route: &chess::Route {
                fen: FEN.into(),
                moves: vec![A.into()],
            },
            answers: &[A.into(), B.into()],
            source: Some(("game", 0, "e1e2")),
        })?;
        catalog::apply_tactic(db, &plan)
    }

    async fn after_queue_offer<F>(mut submit: impl FnMut() -> F) -> Result<Value>
    where
        F: Future<Output = Result<Value>>,
    {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let reply = submit().await?;
                if reply["status"] != "queue_deferred" {
                    return Ok(reply);
                }
                tokio::time::sleep(crate::maintenance_pacing::MAINTENANCE_PROBE).await;
            }
        })
        .await?
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tactic_socket_reviews_shared_games_while_predecessor_remains_deferred() -> Result<()>
    {
        use crate::{tactic_worker_protocol as wire, tactic_worker_socket, writer::Writer};
        use tokio::net::UnixStream;

        let directory = tempfile::tempdir_in("/tmp")?;
        let path = directory.path().join("db");
        let mut db = Database::init(&path)?;
        existing(&db, Some(FEN))?;

        let fen = "4k3/2q5/1B2n3/7r/6N1/8/8/4R1K1 w - - 0 1";
        let pgn = format!(
            "[White \"Learner\"]\n[Black \"Opponent\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. Kf1 1/2-1/2"
        );
        let archived = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        let games::Acceptance::Added(game) = games::accept_game(&db, &archived)? else {
            panic!("fixture game is new");
        };
        let board = chess::position(fen)?;
        let chosen = "b6c7";
        let tx = db.transaction()?;
        simplest::record(
            &tx,
            1,
            &game,
            &crate::scanner::SimpleFinding {
                exchange: None,
                ply: 0,
                position: chess::position_id(&board),
                fen: fen.into(),
                played: "g1f1".into(),
                legal: chess::legal(&board),
                captures: vec![chosen.into()],
                forks: vec![],
                lines: vec![],
            },
            false,
        )?;
        tx.commit()?;

        let now = chrono::Utc::now().timestamp();
        let writer = Writer::start(db, None)?;
        let (_shutdown, stop) = tokio::sync::watch::channel(false);
        let _handoff = tactic_worker_socket::start(&path, writer.clone(), stop)?;
        let mut reader = Database::open(&path)?;
        let request = |message| {
            let path = wire::socket_path(&path);
            async move {
                let mut stream = UnixStream::connect(path).await?;
                wire::send(&mut stream, &message).await?;
                Ok::<Value, anyhow::Error>(wire::read(&mut stream).await?)
            }
        };
        let legacy: Work =
            serde_json::from_value(request(wire::Request::NextRetained).await?["work"].clone())?;
        assert_eq!(legacy.game, "game");
        let evidence = serde_json::to_value(fixture_evidence(&legacy, B)?)?;
        let submit = || {
            request(wire::Request::Submit {
                work: legacy.clone(),
                evidence: evidence.clone(),
                followups: vec![],
            })
        };
        let deferred = json!({"status":"queue_deferred"});
        assert!(matches!(
            queue_store::maintenance_order(&reader, now)?,
            queue_store::MaintenanceOrder::Preparing
        ));
        assert_eq!(submit().await?, deferred);

        let score_count = chess::legal(&board).len();
        for cursor in 0..=score_count {
            let offer = request(wire::Request::NextShared).await?;
            let work: Work = serde_json::from_value(offer["work"].clone())?;
            assert!(matches!(work.kind, FindingKind::Simple { cursor: at, .. } if at == cursor));
            assert_eq!(work.game, game);
            let evidence = if let Some(root) = offer["root"].as_str() {
                json!({
                    "status":"evaluated", "engine":"fixture", "depth":work.depth,
                    "lines":[{"first_move":root, "score":{"kind":"centipawns",
                        "white":if root == chosen { 400 } else { 0 }}}],
                })
            } else {
                offer["evidence"].clone()
            };
            let shared_submit = || request(wire::Request::Submit {
                work: work.clone(), evidence: evidence.clone(), followups: vec![],
            });
            let reply = shared_submit().await?;
            assert_eq!(reply["status"], "ok", "{reply}");
            if cursor == score_count {
                let version = || reader.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0));
                let before = version()?;
                assert_eq!(shared_submit().await?, reply);
                assert_eq!(version()?, before);
            }
        }
        assert_eq!(submit().await?, deferred);
        let dataset = db::dataset(&reader)?;
        let page = games::missed_tactics::browse(
            &mut reader,
            serde_json::from_value(json!({"dataset":dataset}))?,
        )?;
        let page = serde_json::to_value(page)?;
        assert_eq!(page["rows"].as_array().unwrap().len(), 1);
        assert_eq!(page["rows"][0]["movement"], chosen);

        writer
            .foreground(move |db| {
                while !queue_store::seed_batch(db)? {}
                crate::daily_store::prepare_test_day(db, now)
            })
            .await?;
        let accepted = after_queue_offer(submit).await?;
        assert_eq!(accepted["status"], "ok", "{accepted}");
        let before = reader.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))?;
        assert_eq!(submit().await?, accepted);
        // Shared Study work is still available after the Games verdict, but it
        // cannot leak through the retained discovery request.
        assert!(request(wire::Request::NextRetained).await?["work"].is_null());
        assert!(request(wire::Request::NextShared).await?["work"].is_object());
        assert_eq!(
            reader.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))?,
            before
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tactic_socket_offers_required_study_before_fork_publication_and_replays() -> Result<()>
    {
        use crate::{daily_store, maintenance_pacing::STUDY_OFFER, tactic_worker_protocol as wire};
        use tokio::net::UnixStream;

        for has_review in [true, false] {
            let dir = tempfile::tempdir_in("/tmp")?;
            let path = dir.path().join("db");
            let mut db = Database::init(&path)?;
            let now = chrono::Utc::now().timestamp();
            let fen = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";
            let pgn = format!(
                "[White \"Opponent\"]\n[Black \"Learner\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n15... Qxd4 1/2-1/2"
            );
            let game = crate::games::archive_game(
                chess::parse_pgn(&pgn, false, 1)?.remove(0)?,
                "Learner",
            )?;
            crate::games::accept_game(&db, &game)?;
            let board = chess::position(fen)?;
            let roots = chess::forks::roots(&board, test_deadline())?;
            db.execute(
                "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
                 VALUES(?1,0,1,?2,'d8d4',?3,?4)",
                params![
                    game.game.id,
                    chess::position_id(&board),
                    fen,
                    serde_json::to_string(&roots)?
                ],
            )?;
            let work = next(&db, now)?.unwrap();
            let evidence = fixture_evidence(&work, "d8h4")?;
            let Some(PreparedMaterial::NeedForkComparison(compared)) =
                prepare_submission(&db, &work, &evidence, &[], test_deadline())?
            else {
                panic!("Expected the direct capture comparison");
            };
            let mut comparison_evidence = fixture_evidence(
                &Work {
                    depth: FORK_COMPARISON_DEPTH,
                    ..work.clone()
                },
                "d8h4",
            )?;
            if let Evidence::Evaluated { lines, .. } = &mut comparison_evidence {
                lines.retain(|line| compared.contains(&line.first_move));
            }
            let comparison = ScoredPosition {
                fen: work.fen.clone(),
                evidence: serde_json::to_value(comparison_evidence)?,
            };
            let Some(PreparedMaterial::NeedPosition(fen)) = prepare_submission(
                &db,
                &work,
                &evidence,
                std::slice::from_ref(&comparison),
                test_deadline(),
            )?
            else {
                panic!("Expected the fork defense position");
            };
            let followup = fixture_evidence(
                &Work {
                    fen: fen.clone(),
                    ..work.clone()
                },
                "h4d4",
            )?;
            let followups = vec![
                comparison,
                ScoredPosition {
                    fen,
                    evidence: serde_json::to_value(&followup)?,
                },
            ];
            assert!(matches!(
                prepare_submission(&db, &work, &evidence, &followups, test_deadline())?,
                Some(PreparedMaterial::Lesson { .. })
            ));
            let evidence = serde_json::to_value(&evidence)?;
            db.execute(
                "UPDATE new_opening_settings SET opening_limit=0,tactic_limit=1",
                [],
            )?;
            if has_review {
                for (id, due) in [("unrelated-a", now - 120), ("unrelated-b", now - 60)] {
                    db.execute(
                        "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                         VALUES (?1,'tactic','Review','white',?2,?1,'[\"e2e4\"]')",
                        params![id, chess::fen(&chess::position("")?)],
                    )?;
                    db.execute(
                        "INSERT INTO learning VALUES(?1,1,1,?2,?2)",
                        params![id, due],
                    )?;
                }
            }
            while !queue_store::seed_batch(&mut db)? {}
            daily_store::prepare_test_day(&mut db, now)?;
            let order = queue_store::maintenance_order(&db, now)?;
            assert!(matches!(
                (has_review, order),
                (true, queue_store::MaintenanceOrder::Offer(_))
                    | (false, queue_store::MaintenanceOrder::NoTacticOffer)
            ));
            let writer = crate::writer::Writer::start(db, None)?;
            let (_shutdown, stop) = tokio::sync::watch::channel(false);
            let _handoff = crate::tactic_worker_socket::start(&path, writer.clone(), stop)?;
            let mut reader = Database::open(&path)?;
            let mut stream = UnixStream::connect(wire::socket_path(&path)).await?;
            wire::send(
                &mut stream,
                &wire::Request::Submit {
                    work: work.clone(),
                    evidence: evidence.clone(),
                    followups: vec![],
                },
            )
            .await?;
            let request: wire::SubmitReply = wire::read(&mut stream).await?;
            assert!(matches!(request,
                wire::SubmitReply::NeedForkComparison { roots } if roots == compared));

            let submit = || async {
                let mut stream = UnixStream::connect(wire::socket_path(&path)).await?;
                wire::send(
                    &mut stream,
                    &wire::Request::Submit {
                        work: work.clone(),
                        evidence: evidence.clone(),
                        followups: followups.clone(),
                    },
                )
                .await?;
                Ok::<Value, anyhow::Error>(wire::read(&mut stream).await?)
            };
            let deferred = json!({"status":"queue_deferred"});
            let version = |db: &Connection| -> rusqlite::Result<i64> {
                db.pragma_query_value(None, "data_version", |row| row.get(0))
            };
            if has_review {
                let before = version(&reader)?;
                assert_eq!(submit().await?, deferred);
                assert_eq!(version(&reader)?, before);
                assert_eq!(status(&reader)?["forks"]["unresolved"], 1);
                assert_eq!(
                    daily_store::counts(&reader, now)?.unwrap()["preparing"],
                    false
                );
            }
            let dataset = db::dataset(&reader)?;
            let offered = writer
                .foreground(move |db| {
                    review::next_at(
                        db,
                        Next {
                            after: None,
                            dataset: Some(dataset),
                        },
                        now,
                    )
                })
                .await?;
            let accepted = if has_review {
                assert!(
                    study_store::test_attempt_card(&reader, offered.unwrap().attempt)?
                        .starts_with("unrelated-")
                );
                writer
                    .foreground(|db| {
                        db.execute(
                            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                         VALUES ('later','tactic','Later','white',?1,'later','[\"e2e4\"]')",
                            [chess::fen(&chess::position("")?)],
                        )?;
                        Ok(())
                    })
                    .await?;
                assert!(matches!(
                    queue_store::maintenance_order(&reader, now)?,
                    queue_store::MaintenanceOrder::Preparing
                ));
                tokio::time::sleep(STUDY_OFFER).await;
                let before = version(&reader)?;
                assert_eq!(submit().await?, deferred);
                assert_eq!(version(&reader)?, before);
                writer
                    .foreground(move |db| daily_store::prepare_test_day(db, now))
                    .await?;
                assert!(matches!(
                    queue_store::maintenance_order(&reader, now)?,
                    queue_store::MaintenanceOrder::Offer(_)
                ));
                assert_eq!(submit().await?, deferred);
                after_queue_offer(submit).await?
            } else {
                assert!(offered.is_none());
                // Discard delivery after sending the exact original command.
                // Observe its durable acceptance separately before replaying it.
                let mut stream = UnixStream::connect(wire::socket_path(&path)).await?;
                wire::send(
                    &mut stream,
                    &wire::Request::Submit {
                        work: work.clone(),
                        evidence: evidence.clone(),
                        followups: followups.clone(),
                    },
                )
                .await?;
                drop(stream);
                tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        if status(&reader)?["forks"]["published"] == 1 {
                            break Ok::<_, anyhow::Error>(());
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await??;
                submit().await?
            };
            assert_eq!(accepted, json!({"status":"ok","outcome":"published"}));
            assert_eq!(status(&reader)?["forks"]["published"], 1);
            assert!(matches!(
                queue_store::maintenance_order(&reader, now)?,
                queue_store::MaintenanceOrder::Preparing
            ));
            let before = version(&reader)?;
            let lock = reader.transaction_with_behavior(Immediate)?;
            assert_eq!(submit().await?, accepted);
            lock.rollback()?;
            assert_eq!(version(&reader)?, before);
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tactic_socket_settles_mate_evidence_while_study_is_preparing() -> Result<()> {
        use crate::tactic_worker_protocol as wire;
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering::Relaxed}};
        use tokio::net::UnixStream;

        for held in [true, false] {
            let dir = tempfile::tempdir_in("/tmp")?;
            let path = dir.path().join("db");
            let db = Database::init(&path)?;
            let position = chess::position_id(&chess::position(FEN)?);
            if held {
                existing(&db, Some(FEN))?;
                db.execute(
                    "INSERT INTO game_mate_findings(game_id,ply,position_id,distance,outcome)
                     VALUES ('game',0,?1,1,'covered')",
                    [&position],
                )?;
            } else {
                db.execute(
                    "INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome)
                     VALUES ('game','w','b','white',zeroblob(8),'fixture','*')",
                    [],
                )?;
                db.execute(
                    "INSERT INTO missed_captures VALUES ('game',0,?1,'e1e2',?2,?3,1)",
                    params![position, serde_json::to_string(&[A, B])?, FEN],
                )?;
            }
            let now = chrono::Utc::now().timestamp();
            let work = next(&db, now)?.unwrap();
            let mut evidence = fixture_evidence(&work, B)?;
            if !held {
                let Evidence::Evaluated { lines, .. } = &mut evidence else {
                    unreachable!();
                };
                lines[0].score = Score::Mate {
                    winner: wire::Side::White,
                    moves: 3,
                };
            }
            assert!(matches!(
                queue_store::maintenance_order(&db, now)?,
                queue_store::MaintenanceOrder::Preparing
            ));
            let pacing_reads = Arc::new(AtomicUsize::new(0));
            let denied = pacing_reads.clone();
            db.authorizer(Some(move |event: AuthContext<'_>| {
                if matches!(event.action, AuthAction::Read {
                    table_name: "prepared_queue_state",
                    column_name: "ready",
                }) && event.accessor.is_none() {
                    denied.fetch_add(1, Relaxed);
                    return Authorization::Deny;
                }
                Authorization::Allow
            }));
            let writer = crate::writer::Writer::start(db, None)?;
            let (_shutdown, stop) = tokio::sync::watch::channel(false);
            let _handoff = crate::tactic_worker_socket::start(&path, writer, stop)?;
            let mut stream = UnixStream::connect(wire::socket_path(&path)).await?;
            wire::send(
                &mut stream,
                &wire::Request::Submit {
                    work,
                    evidence: serde_json::to_value(&evidence)?,
                    followups: vec![],
                },
            )
            .await?;
            let expected = if held {
                "kept"
            } else {
                "best_outside_candidates"
            };
            assert_eq!(
                wire::read::<Value>(&mut stream).await?,
                json!({"status":"ok","outcome":expected})
            );
            let reader = Database::open(&path)?;
            assert!(matches!(
                queue_store::maintenance_order(&reader, now)?,
                queue_store::MaintenanceOrder::Preparing
            ));
            assert_eq!(status(&reader)?["unresolved"], 0);
            assert_eq!(pacing_reads.load(Relaxed), 0);
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tactic_socket_lock_leaves_writes_unaccepted_and_preserves_verdict_replay() -> Result<()>
    {
        use crate::{tactic_worker_protocol as wire, tactic_worker_socket, writer::Writer};
        use tokio::{net::UnixStream, time::timeout};

        let dir = tempfile::tempdir_in("/tmp")?;
        let path = dir.path().join("db");
        let mut database = Database::init(&path)?;
        let card = existing(&database, Some(FEN))?;
        assert!(queue_store::seed_batch(&mut database)?);
        study_store::issue(&database, Some((&card, "tactic")))?;
        let view = study_store::current(&database)?.unwrap();
        crate::daily_store::prepare_test_day(&mut database, chrono::Utc::now().timestamp())?;
        let work = next(&database, 0)?.unwrap();
        let evidence = serde_json::to_value(fixture_evidence(&work, B)?)?;
        let writer = Writer::start(database, None)?;
        let (_shutdown, stop) = tokio::sync::watch::channel(false);
        let _handoff = tactic_worker_socket::start(&path, writer.clone(), stop)?;

        let request = |message| {
            let socket = wire::socket_path(&path);
            async move {
                let mut stream = UnixStream::connect(socket).await?;
                wire::send(&mut stream, &message).await?;
                Ok::<Value, anyhow::Error>(wire::read(&mut stream).await?)
            }
        };
        let submit = || wire::Request::Submit {
            followups: vec![],
            work: work.clone(),
            evidence: evidence.clone(),
        };
        let mut locker = Database::open(&path)?;
        let lock = locker.transaction_with_behavior(Immediate)?;
        for message in [
            wire::Request::Retry {
                work: work.clone(),
                error: Failure::Timeout,
            },
            submit(),
        ] {
            let reply = timeout(Duration::from_secs(1), request(message)).await??;
            assert_eq!(reply["status"], "unavailable");
        }
        assert_eq!(status(&lock)?["unresolved"], 1);
        assert_eq!(status(&lock)?["retrying"], 0);
        assert_eq!(status(&lock)?["narrowed"], 0);
        assert_eq!(next(&lock, 0)?.unwrap().token, work.token);
        lock.rollback()?;

        // The socket reply can be lost after publication. Read the durable transition
        // and then send the original work and evidence again.
        if matches!(
            queue_store::maintenance_order(&locker, chrono::Utc::now().timestamp())?,
            queue_store::MaintenanceOrder::Offer(_)
        ) {
            assert_eq!(request(submit()).await?, json!({"status":"queue_deferred"}));
            tokio::time::sleep(crate::maintenance_pacing::STUDY_OFFER).await;
        }
        let mut stream = UnixStream::connect(wire::socket_path(&path)).await?;
        wire::send(&mut stream, &submit()).await?;
        drop(stream);
        timeout(Duration::from_secs(2), async {
            while status(&locker)?["narrowed"] != 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        let before = locker.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))?;
        let lock = locker.transaction_with_behavior(Immediate)?;
        assert_eq!(
            timeout(Duration::from_secs(1), request(submit())).await??,
            json!({"status":"ok","outcome":"narrowed"})
        );
        lock.rollback()?;
        assert_eq!(
            locker.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))?,
            before
        );

        let accepted = writer
            .foreground(move |db| {
                let wait: u64 = db.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
                assert_eq!(wait, 2000);
                review::answer(
                    db,
                    AnswerIntentV1 {
                        attempt: view.attempt,
                        dataset: view.dataset,
                        action: AnswerAction::Play(A.into()),
                    },
                )
            })
            .await?;
        assert_eq!(serde_json::to_value(accepted)?["rating"], "Good");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tactic_socket_replays_only_committed_schema_63_fork_tokens_after_cutover() -> Result<()>
    {
        use crate::{tactic_worker_protocol as wire, tactic_worker_socket, writer::Writer};
        use tokio::{net::UnixStream, time::timeout};

        let dir = tempfile::tempdir_in("/tmp")?;
        let path = dir.path().join("db");
        let predecessor = Database::predecessor(&path, 63)?;
        let game = insert_unproved_fork(&predecessor)?;
        predecessor.execute_batch(
            "UPDATE fork_findings SET outcome='best_outside_candidates' WHERE ply=0;
             INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
             SELECT game_id,1,detector_version,position_id,played_move,fen,roots
             FROM fork_findings WHERE ply=0;",
        )?;
        let dataset = db::dataset(&predecessor)?;
        let position = chess::position_id(&chess::position(UNPROVED_FEN)?);
        let roots: String = predecessor.query_row(
            "SELECT roots FROM fork_findings WHERE game_id=?1 AND ply=0",
            [&game],
            |row| row.get(0),
        )?;
        let predecessor_token = |ply: usize| Work {
            kind: FindingKind::Fork,
            game: game.clone(),
            ply,
            token: chess::id(&[
                &dataset,
                &game,
                &ply.to_string(),
                "1",
                "1",
                UNPROVED_FEN,
                &position,
                "b2b3",
                &roots,
                "fork",
            ]),
            fen: UNPROVED_FEN.into(),
            depth: 10,
        };
        let committed = predecessor_token(0);
        let unaccepted = predecessor_token(1);
        let evidence = serde_json::to_value(unproved_evidence(&committed)?)?;
        drop(predecessor);

        Database::migrate_games(&path)?;
        let writer = Writer::start(Database::init(&path)?, None)?;
        let (_shutdown, stop) = tokio::sync::watch::channel(false);
        let _handoff = tactic_worker_socket::start(&path, writer, stop)?;
        let request = |message| {
            let socket = wire::socket_path(&path);
            async move {
                let mut stream = UnixStream::connect(socket).await?;
                wire::send(&mut stream, &message).await?;
                Ok::<Value, anyhow::Error>(wire::read(&mut stream).await?)
            }
        };
        let submit = |work| wire::Request::Submit {
            work,
            evidence: evidence.clone(),
            followups: vec![],
        };
        let mut reader = Database::open(&path)?;
        let version = |db: &Connection| -> rusqlite::Result<i64> {
            db.pragma_query_value(None, "data_version", |row| row.get(0))
        };
        let before = version(&reader)?;
        let lock = reader.transaction_with_behavior(Immediate)?;
        assert_eq!(
            timeout(Duration::from_secs(1), request(submit(committed.clone()))).await??,
            json!({"status":"ok","outcome":"best_outside_candidates"})
        );
        for invalid in [
            unaccepted.clone(),
            Work {
                fen: format!("{UNPROVED_FEN} "),
                ..committed.clone()
            },
            Work {
                depth: 9,
                ..committed.clone()
            },
            Work {
                token: "unrelated".into(),
                ..committed
            },
        ] {
            assert_eq!(
                request(submit(invalid)).await?,
                json!({"status":"stale_work"})
            );
        }
        lock.rollback()?;
        assert_eq!(version(&reader)?, before);

        let current: Work =
            serde_json::from_value(request(wire::Request::NextRetained).await?["work"].clone())?;
        assert_eq!(current.ply, unaccepted.ply);
        assert_ne!(current.token, unaccepted.token);
        let published = request(submit(current.clone())).await?;
        assert_eq!(published, json!({"status":"ok","outcome":"kept"}));

        let before = version(&reader)?;
        let lock = reader.transaction_with_behavior(Immediate)?;
        assert_eq!(request(submit(current)).await?, published);
        assert_eq!(
            request(submit(unaccepted)).await?,
            json!({"status":"stale_work"})
        );
        lock.rollback()?;
        assert_eq!(version(&reader)?, before);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tactic_socket_definite_rejection_backs_off_and_next_can_publish() -> Result<()> {
        use crate::{tactic_worker_protocol as wire, tactic_worker_socket, writer::Writer};
        use tokio::net::UnixStream;

        for reject_before_writer in [true, false] {
            let dir = tempfile::tempdir_in("/tmp")?;
            let path = dir.path().join("db");
            let mut database = Database::init(&path)?;
            existing(&database, Some(FEN))?;
            database.execute_batch(
                "INSERT INTO missed_captures
                 SELECT game_id,1,position_id,played_move,captures,fen,detector_version
                 FROM missed_captures WHERE ply=0;",
            )?;
            let rejected_root = if reject_before_writer {
                let game = insert_unproved_fork(&database)?;
                database.execute(
                    "UPDATE fork_findings SET roots=?1 WHERE game_id=?2",
                    params![
                        r#"[{"movement":"e1e8","piece":"queen","targets":["a1","b1"]}]"#,
                        game
                    ],
                )?;
                database.execute(
                    "UPDATE capture_qualification SET outcome='equivalent' WHERE ply=0",
                    [],
                )?;
                UNPROVED_FIRST_MOVE
            } else {
                database.execute_batch(
                    "CREATE TRIGGER reject_first_qualification
                     BEFORE UPDATE OF outcome ON capture_qualification WHEN OLD.ply=0
                     BEGIN SELECT raise(abort,'fixture rejection at verdict write'); END;",
                )?;
                B
            };

            while !queue_store::seed_batch(&mut database)? {}
            crate::daily_store::prepare_test_day(&mut database, chrono::Utc::now().timestamp())?;
            let writer = Writer::start(database, None)?;
            let (_shutdown, stop) = tokio::sync::watch::channel(false);
            let _handoff = tactic_worker_socket::start(&path, writer, stop)?;
            let reader = Database::open(&path)?;
            let request = |message| {
                let path = wire::socket_path(&path);
                async move {
                    let mut stream = UnixStream::connect(path).await?;
                    wire::send(&mut stream, &message).await?;
                    Ok::<Value, anyhow::Error>(wire::read(&mut stream).await?)
                }
            };
            let work: Work =
                serde_json::from_value(request(wire::Request::NextRetained).await?["work"].clone())?;
            assert_eq!(work.ply, 0);
            let submit = |work: Work, best: &str| -> Result<wire::Request> {
                Ok(wire::Request::Submit {
                    evidence: serde_json::to_value(fixture_evidence(&work, best)?)?,
                    work,
                    followups: vec![],
                })
            };
            let before =
                reader.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))?;
            let rejected =
                after_queue_offer(|| request(submit(work.clone(), rejected_root).unwrap())).await?;
            assert_eq!(rejected, json!({"status":"retry","error":"protocol"}));
            assert_eq!(
                reader.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))?,
                before
            );
            assert_eq!(
                status(&reader)?["unresolved"].as_u64().unwrap()
                    + status(&reader)?["forks"]["unresolved"].as_u64().unwrap(),
                2
            );

            assert_eq!(
                request(wire::Request::Retry {
                    work,
                    error: Failure::Protocol
                })
                .await?,
                json!({"status":"ok"})
            );
            let successor: Work =
                serde_json::from_value(request(wire::Request::NextRetained).await?["work"].clone())?;
            assert_eq!(successor.ply, 1);
            let publish = || submit(successor.clone(), B);
            let committed = after_queue_offer(|| request(publish().unwrap())).await?;
            assert_eq!(committed, json!({"status":"ok","outcome":"published"}));
            assert_eq!(request(publish()?).await?, committed);
            assert!(request(wire::Request::NextRetained).await?["work"].is_null());
            assert_eq!(status(&reader)?["published"], 1);
        }
        Ok(())
    }

    #[test]
    fn tactic_socket_closes_on_deadline_when_dispatch_cannot_start() -> Result<()> {
        use crate::{tactic_worker_protocol as wire, tactic_worker_socket, writer::Writer};
        use tokio::{io::AsyncReadExt, net::UnixStream, time::timeout};

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let dir = tempfile::tempdir_in("/tmp")?;
            let path = dir.path().join("db");
            let database = Database::init(&path)?;
            existing(&database, Some(FEN))?;
            let work = next(&database, 0)?.unwrap();
            let (_shutdown, stop) = tokio::sync::watch::channel(false);
            let _handoff =
                tactic_worker_socket::start(&path, Writer::start(database, None)?, stop)?;
            let (started, active) = tokio::sync::oneshot::channel();
            let (release, blocked) = std::sync::mpsc::channel::<()>();
            let occupied = tokio::task::spawn_blocking(move || {
                let _ = started.send(());
                let _ = blocked.recv();
            });
            active.await?;
            let mut stream = UnixStream::connect(wire::socket_path(&path)).await?;
            wire::send(
                &mut stream,
                &wire::Request::Retry {
                    work,
                    error: Failure::Timeout,
                },
            )
            .await?;
            let mut bytes = Vec::new();
            let reply = timeout(Duration::from_secs(3), stream.read_to_end(&mut bytes)).await;
            drop(release);
            occupied.await?;
            assert_eq!(reply??, 0, "An expired socket must close without a reply");
            let database = Database::open(&path)?;
            assert_eq!(status(&database)?["retrying"], 0);
            Ok(())
        })
    }

    #[test]
    fn claimed_qualification_rolls_back_if_its_deadline_expires_before_commit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut database = Database::init(&dir.path().join("db"))?;
        existing(&database, Some(FEN))?;
        let work = next(&database, 0)?.unwrap();
        let evidence = fixture_evidence(&work, B)?;
        let deadline = Instant::now() + Duration::from_millis(250);
        let prepared = prepare_submission(&database, &work, &evidence, &[], deadline)?;
        let result = bounded_transaction(&mut database, deadline, |tx| {
            assert_eq!(
                publish(tx, &work, &evidence, prepared.as_ref(), None, PublicationPermit::Granted)?.0,
                "narrowed"
            );
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            Ok(())
        });
        assert!(result.unwrap_err().is::<Unavailable>());
        assert_eq!(status(&database)?["narrowed"], 0);
        assert_eq!(next(&database, 0)?.unwrap().token, work.token);
        Ok(())
    }

    #[test]
    fn exact_status_is_constant_work_and_tracks_retry_and_verdict() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("db"))?;
        existing(&db, Some(FEN))?;
        let work = next(&db, 0)?.unwrap();
        retry(&mut db, &work, Failure::Timeout, 0, test_deadline())?;
        assert_eq!(status(&db)?["retrying"], 1);
        let evidence = fixture_evidence(&work, A)?;
        assert_eq!(
            submit(&mut db, &work, &evidence, test_deadline())?,
            "narrowed"
        );
        assert_eq!(
            submit(&mut db, &work, &evidence, test_deadline())?,
            "narrowed"
        );
        assert_eq!(status(&db)?["retrying"], 0);
        assert_eq!(status(&db)?["narrowed"], 1);
        fn measure(db: &Connection) -> Result<(Value, usize)> {
            use std::sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            };
            let steps = Arc::new(AtomicUsize::new(0));
            let hook = steps.clone();
            db.progress_handler(
                1,
                Some(move || {
                    hook.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            );
            let counts = status(db)?;
            db.progress_handler(0, None::<fn() -> bool>);
            Ok((counts, steps.load(Ordering::Relaxed)))
        }
        let (_, before) = measure(&db)?;
        db.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<100000)
            INSERT INTO missed_captures
            SELECT 'game',i,'fixture','e1e2','[]',NULL,1 FROM n;
            UPDATE capture_qualification SET outcome='equivalent' WHERE ply>0;",
        )?;
        let (counts, after) = measure(&db)?;
        assert_eq!(counts["rejected_unpublished"], 100000);
        assert_eq!(counts["narrowed"], 1);
        assert_eq!(counts["unresolved"], 0);
        assert!(before.abs_diff(after) <= 2, "{before} versus {after}");
        Ok(())
    }

    #[test]
    fn capture_publication_rejects_a_favorable_engine_score_for_a_back_rank_blunder() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("db"))?;
        games::test_puzzle_game(&db, "game", None)?;
        let fen = "5rk1/2B3pp/8/6N1/p5r1/1P6/P4qPP/R2Q3K w - - 0 1";
        let board = chess::position(fen)?;
        games::record_capture(
            &db,
            "game",
            crate::scanner::CAPTURE_V1,
            &crate::scanner::CaptureFinding {
                ply: 0,
                position: chess::position_id(&board),
                fen: fen.into(),
                played: "d1g1".into(),
                captures: vec!["d1g4".into()],
            },
        )?;
        let work = next(&db, 0)?.unwrap();
        let mut scores = fixture_evidence(&work, "d1g4")?;
        let Evidence::Evaluated { lines, .. } = &mut scores else {
            unreachable!()
        };
        lines[0].score = crate::tactic_qualification::Score::Centipawns { white: 650 };

        let outcome = submit(&mut db, &work, &scores, test_deadline())?;
        assert!(catalog::tactics(&db, "")?.is_empty());
        let committed_changes = db.total_changes();
        assert_eq!(submit(&mut db, &work, &scores, test_deadline())?, outcome);
        assert_eq!(db.total_changes(), committed_changes);
        Ok(())
    }

    #[test]
    fn expired_stopped_material_audit_cannot_complete_even_without_candidates() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let db = Database::init(&directory.path().join("db"))?;
        let error = audit_game_material_before(&db, Instant::now(), |_| {
            panic!("No retained game material")
        }).unwrap_err();
        assert!(error.is::<Unavailable>() || error.downcast_ref::<rusqlite::Error>().is_some_and(|sqlite| {
            sqlite.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted)
        }));
        assert_eq!(Database::version(&db)?, crate::db::SCHEMA);
        Ok(())
    }

    #[test]
    fn schema_95_withdraws_the_unsafe_capture_and_preserves_accepted_work() -> Result<()> {
        for accepted_before in [false, true] {
            migrate_with_unsafe_capture(accepted_before)?;
        }
        Ok(())
    }

    fn migrate_with_unsafe_capture(accepted_before: bool) -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let mut db = Database::predecessor(&path, 94)?;
        let insert = |game, fen, movement: &str, played| -> Result<String> {
            games::test_puzzle_game(&db, game, None)?;
            let route = chess::Route { fen, moves: vec![movement.to_owned()] };
            let plan = catalog::prepare_tactic(catalog::TacticInput {
                name: "Missed capture",
                route: &route,
                answers: &route.moves,
                source: Some((game, 0, played)),
            })?;
            catalog::apply_tactic(&db, &plan)
        };
        let unsafe_card = insert(
            "back-rank",
            "5rk1/2B3pp/8/6N1/p5r1/1P6/P4qPP/R2Q3K w - - 0 1".into(),
            "d1g4",
            "d1g1",
        )?;
        let safe_card = insert("safe", "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1".into(), "a1a5", "e1e2")?;
        assert!(queue_store::seed_batch(&mut db)?);
        // Borrow the current Study column only while seeding schema 94.
        db.execute_batch("ALTER TABLE study ADD COLUMN comparison INTEGER")?;
        study_store::issue(&db, Some((&unsafe_card, "tactic")))?;
        let issued = study_store::current(&db)?.unwrap();
        let answer = || AnswerIntentV1 {
            attempt: issued.attempt,
            dataset: issued.dataset.clone(),
            action: AnswerAction::Play("d1g4".into()),
        };
        let prior_receipt = accepted_before
            .then(|| review::answer(&mut db, answer()))
            .transpose()?;
        db.execute_batch("ALTER TABLE study DROP COLUMN comparison")?;
        drop(db);

        Database::migrate_games(&path)?;
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        assert_eq!(Database::version(&db)?, crate::db::SCHEMA);
        assert!(catalog::retired_game_tactic(&db, &unsafe_card)?);
        assert!(!catalog::retired_game_tactic(&db, &safe_card)?);
        assert_eq!(db.query_row("SELECT card FROM game_material_mate_withdrawals", [], |row| {
            row.get::<_, String>(0)
        })?, unsafe_card);
        let receipt = serde_json::to_value(review::answer(&mut db, answer())?)?;
        assert_eq!(receipt["rating"], "Good");
        if let Some(prior) = prior_receipt {
            assert_eq!(serde_json::to_value(prior)?, receipt);
        }
        let writes = db.total_changes();
        assert_eq!(serde_json::to_value(review::answer(&mut db, answer())?)?, receipt);
        assert_eq!(db.total_changes(), writes);
        Ok(())
    }

    #[test]
    fn immediate_mate_blocks_material_without_waiting_for_the_mate_job() -> Result<()> {
        for mate_first in [false, true] {
            let directory = tempfile::tempdir()?;
            let mut db = Database::init(&directory.path().join("db"))?;
            let fen = "6k1/5ppp/8/8/n7/8/8/R3R1K1 w - - 0 1";
            let pgn = format!(
                "[White \"Learner\"]\n[Black \"Opponent\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. Kf2 1/2-1/2"
            );
            let game = crate::games::archive_game(
                chess::parse_pgn(&pgn, false, 1)?.remove(0)?,
                "Learner",
            )?;
            crate::games::accept_game(&db, &game)?;
            let position = chess::position_id(&chess::position(fen)?);
            db.execute(
                "INSERT INTO missed_captures VALUES (?1,0,?2,'g1f2','[\"a1a4\"]',?3,1)",
                params![game.game.id, position, fen],
            )?;
            let work = next(&db, 0)?.unwrap();
            let scores = fixture_evidence(&work, "a1a4")?;
            let plan = catalog::prepare_tactic(catalog::TacticInput {
                name: "Deferred predecessor capture",
                route: &chess::Route {
                    fen: fen.into(),
                    moves: vec!["a1a4".into()],
                },
                answers: &["a1a4".into()],
                source: Some((&work.game, work.ply, "g1f2")),
            })?;
            let card = catalog::apply_tactic(&db, &plan)?;
            catalog::retire_unverified_game_tactic(&db, &card)?;
            catalog::defer_game_capture(&db, &card)?;
            db.execute("INSERT INTO jobs(provider,username,operation,status) VALUES ('archive','','mate_audit','queued')", [])?;
            let scan = db.last_insert_rowid();
            if mate_first {
                crate::game_pipeline::tests::run_mate_scan(&mut db, &game.game.id, scan)?;
            }
            let outcome = if mate_first {
                "kept"
            } else {
                "best_outside_candidates"
            };
            assert_eq!(submit(&mut db, &work, &scores, test_deadline())?, outcome);
            let deferred = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM game_tactic_feedback_pending WHERE card=?1)",
                [&card],
                |row| row.get::<_, bool>(0),
            )?;
            assert!(!deferred);
            if !mate_first {
                assert!(catalog::tactics(&db, "")?.is_empty());
                crate::game_pipeline::tests::run_mate_scan(&mut db, &game.game.id, scan)?;
            }
            let published = catalog::tactics(&db, "")?;
            assert_eq!(published.len(), 1);
            assert_eq!(published[0].route.moves, ["e1e8"]);
            let before = db.total_changes();
            assert_eq!(submit(&mut db, &work, &scores, test_deadline())?, outcome);
            assert_eq!(db.total_changes(), before);
        }
        Ok(())
    }

    #[test]
    fn saved_longer_mate_outweighs_material_in_both_submission_orders() -> Result<()> {
        for mate_first in [false, true] {
            let directory = tempfile::tempdir()?;
            let mut db = Database::init(&directory.path().join("db"))?;
            let seed = existing(&db, Some(FEN))?;
            db.execute("DELETE FROM tactics WHERE id=?1", [&seed])?;
            db.execute("DELETE FROM prepared_queue WHERE card_id=?1", [&seed])?;
            db.execute("DELETE FROM cards WHERE id=?1", [&seed])?;
            db.execute(
                "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
                 VALUES('game',0,1,?1,'e1e2',?2,?3)",
                params![chess::position_id(&chess::position(FEN)?), FEN,
                    r#"[{"movement":"a1a5","piece":"rook","targets":["a5","d5"]}]"#],
            )?;
            let capture = candidate(&db, FindingKind::Capture, "game", 0)?
                .unwrap()
                .work;
            let fork = candidate(&db, FindingKind::Fork, "game", 0)?.unwrap().work;
            let material = fixture_evidence(&capture, B)?;
            let mut mate = fixture_evidence(&fork, A)?;
            let Evidence::Evaluated { lines, .. } = &mut mate else {
                unreachable!()
            };
            lines[0].score = Score::Mate {
                winner: crate::tactic_worker_protocol::Side::White,
                moves: 3,
            };
            let statuses = if mate_first {
                submit(&mut db, &fork, &mate, test_deadline())?;
                submit(&mut db, &capture, &material, test_deadline())?
            } else {
                assert_eq!(
                    submit(&mut db, &capture, &material, test_deadline())?,
                    "published"
                );
                assert_eq!(catalog::tactics(&db, "")?.len(), 1);
                submit(&mut db, &fork, &mate, test_deadline())?
            };
            assert_eq!(statuses, "best_outside_candidates");
            assert!(catalog::tactics(&db, "")?.is_empty());
            let before = db.total_changes();
            submit(&mut db, &capture, &material, test_deadline())?;
            submit(&mut db, &fork, &mate, test_deadline())?;
            assert_eq!(db.total_changes(), before);
        }
        Ok(())
    }

    #[test]
    fn late_capture_mate_supersedes_a_retained_fork_in_either_order() -> Result<()> {
        let fen = "r1b1k2r/1p2p1b1/p2pqp1n/3N3P/2P1PPp1/1P1QB2P/P6K/3RR1N1 w kq - 0 25";
        let played = "h3g4";
        let fork = "d5c7";
        let better = "c7e6";
        let learner_mate = Score::Mate {
            winner: crate::tactic_worker_protocol::Side::White,
            moves: 3,
        };
        for (capture_first, capture_reports_mate, fork_reports_mate) in [
            (true, true, false),
            (false, true, false),
            (true, false, false),
            (false, false, false),
            (false, false, true),
        ] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("retained.db");
            let mut db = Database::predecessor(&path, 63)?;
            let unrelated = existing(&db, Some(FEN))?;
            // This sibling must remain eligible after the predecessor migration.
            db.execute("UPDATE games SET played_on='2026.12.01' WHERE id='game'", [])?;
            let pgn = format!(
                r#"[White "Learner"]
[Date "2026.12.01"]
[Black "Opponent"]
[SetUp "1"]
[FEN "{fen}"]

25. hxg4 1/2-1/2"#
            );
            let game =
                games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
            games::accept_game(&db, &game)?;
            let game = &game.game;
            let board = chess::position(fen)?;
            let position = chess::position_id(&board);
            let roots = chess::forks::roots(&board, test_deadline())?;
            let card = chess::id(&["game-puzzle-v1", &game.id, "0"]);
            let (old_exercise, label, _) =
                fork_lesson(&card, &board, &roots, fork, test_deadline())?;
            let tx = db.transaction()?;
            assert!(catalog::publish_game_line(
                &tx,
                &game.id,
                0,
                played,
                &old_exercise,
                label,
                catalog::GameLineClass::Fork,
            )?);
            tx.execute(
                "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots,outcome,verified_move)
                 VALUES (?1,0,1,?2,?3,?4,?5,'published',?6)",
                params![game.id, position, played, fen, serde_json::to_string(&roots)?, fork],
            )?;
            let historical_work = candidate_at(&tx, FindingKind::Fork, &game.id, 0, false)?
                .unwrap()
                .work;
            let historical = serde_json::to_string(&fixture_evidence(&historical_work, fork)?)?;
            tx.execute(
                "UPDATE fork_findings SET evidence=?2 WHERE game_id=?1 AND ply=0",
                params![game.id, historical],
            )?;
            tx.execute(
                "INSERT INTO game_mate_audit(card,outcome) VALUES (?1,'kept')",
                [&card],
            )?;
            tx.commit()?;
            let dataset = db::dataset(&db)?;
            study_store::issue(&db, Some((&card, "tactic")))?;
            let old_play =
                crate::full_line_store::for_review(&db, study_store::state(&db)?.unwrap())?
                    .unwrap();
            let answer = |db: &mut Connection, step, movement: &str| {
                review::move_full_line(
                    db,
                    crate::full_line::Move {
                        dataset: dataset.clone(),
                        play: old_play,
                        step,
                        played: Some(movement.to_owned()),
                    },
                    review::FullLineSurface::Study,
                )
            };
            assert_eq!(answer(&mut db, 0, fork)?.view.step, 2);
            let old_receipt = serde_json::to_value(answer(&mut db, 2, better)?)?;
            drop(db);

            Database::migrate_games(&path)?;
            let mut db = Database::init(&path)?;
            db.execute(
                "UPDATE games SET played_on='2026.12.01' WHERE id=?1",
                [&game.id],
            )?;
            assert!(!queue_store::can_repeat(&db, &card)?);
            let fork_work = candidate(&db, FindingKind::Fork, &game.id, 0)?
                .unwrap()
                .work;
            let mut fork_evidence = fixture_evidence(&fork_work, fork)?;
            if fork_reports_mate {
                let Evidence::Evaluated { lines, .. } = &mut fork_evidence else {
                    unreachable!()
                };
                lines[0].score = learner_mate;
            }
            let initial =
                prepare_submission(&db, &fork_work, &fork_evidence, &[], test_deadline())?;
            let prepared = if fork_reports_mate {
                assert!(matches!(
                    initial,
                    Some(PreparedMaterial::MateTakesPrecedence)
                ));
                initial
            } else {
                let Some(PreparedMaterial::NeedPosition(followup_fen)) = initial else {
                    panic!("Expected the retained fork's follow-up position");
                };
                let mut position_work = fork_work.clone();
                position_work.fen = followup_fen.clone();
                let followup = ScoredPosition {
                    fen: followup_fen,
                    evidence: serde_json::to_value(fixture_evidence(&position_work, better)?)?,
                };
                let prepared = prepare_submission(
                    &db,
                    &fork_work,
                    &fork_evidence,
                    &[followup],
                    test_deadline(),
                )?;
                assert!(matches!(prepared, Some(PreparedMaterial::Lesson { .. })));
                prepared
            };

            let capture_best = "d5f6";
            db.execute(
                "INSERT INTO missed_captures VALUES (?1,0,?2,?3,json_array(?4),?5,1)",
                params![game.id, position, played, capture_best, fen],
            )?;
            let capture_work = candidate(&db, FindingKind::Capture, &game.id, 0)?
                .unwrap()
                .work;
            let mut capture_evidence = fixture_evidence(&capture_work, capture_best)?;
            if capture_reports_mate {
                let Evidence::Evaluated { lines, .. } = &mut capture_evidence else {
                    unreachable!()
                };
                lines[0].score = learner_mate;
            }

            let publish_capture =
                |db: &mut Connection| submit(db, &capture_work, &capture_evidence, test_deadline());
            let mate_wins = capture_reports_mate || fork_reports_mate;
            let expected_capture = if mate_wins {
                "best_outside_candidates"
            } else {
                "narrowed"
            };
            if capture_first {
                // Accept the sibling verdict between preparation and the fork's writer transaction.
                assert_eq!(publish_capture(&mut db)?, expected_capture);
                if !mate_wins {
                    assert_eq!(
                        next(&db, 0)?.unwrap().game,
                        "game",
                        "the obsolete fork must not remain ready"
                    );
                }
            }
            let result = submit_prepared(
                &mut db,
                &fork_work,
                &fork_evidence,
                prepared,
                test_deadline(),
            );
            let was_superseded = capture_first && !mate_wins;
            let expected_fork = if fork_reports_mate || capture_first {
                "kept"
            } else {
                "published"
            };
            if was_superseded {
                assert!(result.unwrap_err().is::<StaleWork>());
            } else {
                assert_eq!(result?, expected_fork);
            }
            if expected_fork == "published" {
                let day: Option<String> = db.query_row(
                    "SELECT game_played_day FROM prepared_queue WHERE card_id=?1",
                    [&card],
                    |row| row.get(0),
                )?;
                assert_eq!(day.as_deref(), Some("2026-12-01"));
            }
            let active_after_recheck = if capture_first {
                !mate_wins
            } else {
                !fork_reports_mate
            };
            assert_eq!(queue_store::can_repeat(&db, &card)?, active_after_recheck);
            if !capture_first {
                assert_eq!(publish_capture(&mut db)?, expected_capture);
            }
            assert_eq!(queue_store::can_repeat(&db, &card)?, !mate_wins);
            assert!(queue_store::can_repeat(&db, &unrelated)?);
            let active = catalog::tactics(&db, "")?;
            assert_eq!(active.len(), if mate_wins { 1 } else { 2 });
            if !mate_wins {
                let current = active.iter().find(|tactic| tactic.id == card).unwrap();
                assert_eq!(current.route.moves, [capture_best]);
            }
            assert_eq!(
                serde_json::to_value(answer(&mut db, 2, better)?)?,
                old_receipt
            );
            let (saved_mate, original): (bool, String) = db.query_row(
                "SELECT r.learner_mate,f.evidence FROM fork_payoff_recheck r
                 JOIN fork_findings f USING(game_id,ply) WHERE r.card=?1",
                [&card],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(saved_mate, fork_reports_mate);
            assert_eq!(original, historical);

            let before = db.total_changes();
            assert_eq!(publish_capture(&mut db)?, expected_capture);
            let replay =
                submit_prepared(&mut db, &fork_work, &fork_evidence, None, test_deadline());
            if was_superseded {
                assert!(replay.unwrap_err().is::<StaleWork>());
            } else {
                assert_eq!(replay?, expected_fork);
            }
            assert_eq!(db.total_changes(), before);
        }
        Ok(())
    }

    #[test]
    fn next_work_reads_the_finding_without_catalog_access() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let db = Database::init(&path)?;
        existing(&db, Some(FEN))?;
        db.execute(
            "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
             VALUES('game',1,1,?1,'e1e2',?2,?3)",
            params![chess::position_id(&chess::position(FEN)?), FEN,
                r#"[{"movement":"a1a5","piece":"rook","targets":["a5","d5"]}]"#],
        )?;
        let read_work = || -> Result<Work> {
            let reader = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
            reader.authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read {
                    table_name:
                        "metadata"
                        | "capture_qualification"
                        | "missed_captures"
                        | "fork_findings"
                        | "fork_payoff_recheck"
                        | "archived_capture_positions",
                    ..
                } => Authorization::Allow,
                AuthAction::Read {
                    table_name: "capture_answer_recheck",
                    column_name: "game_id" | "ply" | "outcome" | "retry_at" | "cutoff_excluded",
                    ..
                }
                | AuthAction::Read {
                    table_name: "line_tactic_findings",
                    column_name: "retry_at" | "game_id" | "ply" | "id" | "outcome" | "cutoff_excluded",
                    ..
                }
                | AuthAction::Read {
                    table_name: "game_tactic_cutoff_exclusions",
                    column_name: "game_id",
                    ..
                } => Authorization::Allow,
                AuthAction::Read { .. }
                | AuthAction::Insert { .. }
                | AuthAction::Update { .. }
                | AuthAction::Delete { .. } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
            let offer = worker_retained_offer(&reader, 0)?;
            Ok(serde_json::from_value(offer["work"].clone())?)
        };
        let capture = read_work()?;
        assert_eq!(capture.kind, FindingKind::Capture);
        assert_eq!(capture.fen, FEN);
        db.execute(
            "UPDATE capture_qualification SET outcome='kept' WHERE game_id='game' AND ply=0",
            [],
        )?;
        db.execute(
            "INSERT INTO capture_answer_recheck(game_id,ply) VALUES ('game',0)",
            [],
        )?;
        let retained = read_work()?;
        assert_eq!(retained.kind, FindingKind::Capture);
        assert_ne!(retained.token, capture.token);
        db.execute("UPDATE capture_answer_recheck SET retry_at=60", [])?;
        let fork = read_work()?;
        assert_eq!(fork.kind, FindingKind::Fork);
        assert_eq!(fork.fen, FEN);
        Ok(())
    }

    #[test]
    fn better_capture_classifies_en_passant_and_capture_promotions() -> Result<()> {
        for (fen, capture, quiet, played) in [
            ("4k3/8/8/3pP3/8/8/8/4K3 w - d6 0 2", "e5d6", "e5e6", "e1d1"),
            ("1r2k3/P7/8/8/8/8/8/4K3 w - - 0 1", "a7b8q", "a7a8q", "e1d1"),
        ] {
            let board = chess::position(fen)?;
            assert_eq!(
                better_capture(&board, played, Decision::BestOutsideCandidates(capture))?,
                Some(capture),
            );
            assert_eq!(
                better_capture(&board, played, Decision::BestOutsideCandidates(quiet))?,
                None
            );
            assert_eq!(
                better_capture(&board, capture, Decision::BestOutsideCandidates(capture))?,
                None
            );
            assert_eq!(
                better_capture(&board, played, Decision::Unique(capture))?,
                None
            );
        }
        Ok(())
    }

    #[test]
    fn game_fork_gate_prefers_the_safe_capture_played_in_the_game() -> Result<()> {
        const FEN: &str = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";
        let folder = tempfile::tempdir()?;
        let mut db = Database::init(&folder.path().join("db"))?;
        let pgn = format!(
            "[White \"Opponent\"]\n[Black \"Learner\"]\n[SetUp \"1\"]\n[FEN \"{FEN}\"]\n\n15... Qxd4 1/2-1/2"
        );
        let game = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        games::accept_game(&db, &game)?;
        let board = chess::position(FEN)?;
        db.execute(
            "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
             VALUES(?1,0,1,?2,'d8d4',?3,?4)",
            params![game.game.id, chess::position_id(&board), FEN,
                serde_json::to_string(&chess::forks::roots(&board, test_deadline())?)?],
        )?;
        let work = next(&db, 0)?.expect("Saved fork finding");
        let evidence = fixture_evidence(&work, "d8h4")?;
        let before = db.total_changes();
        let Some(PreparedMaterial::NeedForkComparison(roots)) =
            prepare_submission(&db, &work, &evidence, &[], test_deadline())?
        else {
            panic!("A depth-10 lead must not publish the pictured fork");
        };
        assert_eq!(roots, ["d8h4", "d8d4"]);
        let deep = |lines: &[(&str, i32)]| -> Result<ScoredPosition> {
            Ok(ScoredPosition {
                fen: FEN.into(),
                evidence: serde_json::to_value(Evidence::Evaluated {
                    depth: FORK_COMPARISON_DEPTH,
                    engine: "fixture".into(),
                    lines: lines
                        .iter()
                        .map(|&(movement, white)| tactic_qualification::Root {
                            first_move: movement.into(),
                            score: Score::Centipawns { white },
                        })
                        .collect(),
                })?,
            })
        };
        for scores in [
            [("d8h4", 510), ("d8d4", 540)],
            [("d8d4", 556), ("d8h4", 581)],
        ] {
            assert!(matches!(
                prepare_submission(&db, &work, &evidence, &[deep(&scores)?], test_deadline())?,
                Some(PreparedMaterial::Unproved(_))
            ));
        }
        assert!(matches!(
            prepare_submission(
                &db,
                &work,
                &evidence,
                &[deep(&[("d8h4", 510), ("d8d4", 541)])?],
                test_deadline(),
            )?,
            Some(PreparedMaterial::NeedPosition(_))
        ));
        assert!(
            prepare_submission(
                &db,
                &work,
                &evidence,
                &[deep(&[("d8h4", 510)])?],
                test_deadline(),
            )
            .err()
            .expect("Incomplete roots must be rejected")
            .is::<InvalidEvidence>()
        );
        assert_eq!(db.total_changes(), before);
        let frame = deep(&[("d8d4", 556), ("d8h4", 581)])?;
        let prepared = prepare_submission(&db, &work, &evidence, &[frame], test_deadline())?;
        assert_eq!(
            submit_prepared(&mut db, &work, &evidence, prepared, test_deadline())?,
            "kept"
        );
        assert!(catalog::tactics(&db, "")?.is_empty());
        assert!(next(&db, 0)?.is_none());
        let before = db.total_changes();
        assert_eq!(
            submit_prepared(&mut db, &work, &evidence, None, test_deadline())?,
            "kept"
        );
        assert_eq!(db.total_changes(), before);
        Ok(())
    }

    #[test]
    fn fork_compares_attacked_pieces_outside_the_two_display_targets() -> Result<()> {
        let fen = "r2qr1kr/ppp2p2/6p1/8/2PN4/PQ6/1P2P1PN/R1B1KB2 b Q - 0 15";
        let folder = tempfile::tempdir()?;
        let db = Database::init(&folder.path().join("db"))?;
        let pgn = format!(
            "[White \"Opponent\"]\n[Black \"Learner\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n15... Rxh2 1/2-1/2"
        );
        let game = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        games::accept_game(&db, &game)?;
        let board = chess::position(fen)?;
        let roots = chess::forks::roots(&board, test_deadline())?;
        let root = roots.iter().find(|root| root.movement == "d8h4").unwrap();
        assert_eq!(root.targets, ["e1", "d4"]);
        db.execute(
            "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
             VALUES(?1,0,1,?2,'h8h2',?3,?4)",
            params![game.game.id, chess::position_id(&board), fen, serde_json::to_string(&roots)?],
        )?;
        let work = next(&db, 0)?.unwrap();
        let shallow = fixture_evidence(&work, "d8h4")?;
        let request = prepare_submission(&db, &work, &shallow, &[], test_deadline())?;
        assert!(matches!(
            request, Some(PreparedMaterial::NeedForkComparison(roots))
            if roots.len() == 3 && roots.contains(&"h8h2".to_owned()) && roots.contains(&"d8d4".to_owned())
        ));
        let deep = ScoredPosition {
            fen: fen.to_owned(),
            evidence: json!({
                "status":"evaluated", "engine":"fixture", "depth":FORK_COMPARISON_DEPTH,
                "lines":[
                    {"first_move":"d8h4", "score":{"kind":"centipawns","white":510}},
                    {"first_move":"h8h2", "score":{"kind":"centipawns","white":525}},
                    {"first_move":"d8d4", "score":{"kind":"centipawns","white":580}}
                ]
            }),
        };
        assert!(matches!(
            prepare_submission(&db, &work, &shallow, &[deep], test_deadline())?,
            Some(PreparedMaterial::Unproved(_))
        ));
        Ok(())
    }

    #[test]
    fn deep_fork_mate_blocks_material_in_either_commit_order() -> Result<()> {
        const FEN: &str = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";
        for capture_first in [false, true] {
            let folder = tempfile::tempdir()?;
            let mut db = Database::init(&folder.path().join("db"))?;
            let pgn = format!(
                "[White \"Opponent\"]\n[Black \"Learner\"]\n[SetUp \"1\"]\n[FEN \"{FEN}\"]\n\n15... Re6 1/2-1/2"
            );
            let game =
                games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
            games::accept_game(&db, &game)?;
            let board = chess::position(FEN)?;
            let game = game.game.id;
            let position = chess::position_id(&board);
            db.execute(
                "INSERT INTO missed_captures VALUES (?1,0,?2,'e8e6',json_array('d8d4'),?3,1)",
                params![game, position, FEN],
            )?;
            db.execute(
                "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
                 VALUES(?1,0,1,?2,'e8e6',?3,?4)",
                params![game, position, FEN,
                    serde_json::to_string(&chess::forks::roots(&board, test_deadline())?)?],
            )?;
            let capture = candidate(&db, FindingKind::Capture, &game, 0)?
                .unwrap()
                .work;
            let fork = candidate(&db, FindingKind::Fork, &game, 0)?.unwrap().work;
            let material = fixture_evidence(&capture, "d8d4")?;
            let shallow = fixture_evidence(&fork, "d8h4")?;
            let deep = ScoredPosition {
                fen: FEN.into(),
                evidence: json!({
                    "status":"evaluated", "engine":"fixture", "depth":FORK_COMPARISON_DEPTH,
                    "lines":[
                        {"first_move":"d8h4", "score":{"kind":"mate", "winner":"black","moves":4}},
                        {"first_move":"d8d4", "score":{"kind":"centipawns","white":500}}
                    ]
                }),
            };
            let prepared = prepare_submission(&db, &fork, &shallow, &[deep], test_deadline())?;
            assert!(matches!(
                prepared,
                Some(PreparedMaterial::MateTakesPrecedence)
            ));
            if capture_first {
                assert_eq!(
                    submit(&mut db, &capture, &material, test_deadline())?,
                    "published"
                );
            }
            assert_eq!(
                submit_prepared(&mut db, &fork, &shallow, prepared, test_deadline())?,
                "best_outside_candidates"
            );
            if !capture_first {
                assert_eq!(
                    submit(&mut db, &capture, &material, test_deadline())?,
                    "best_outside_candidates"
                );
            }
            assert!(catalog::tactics(&db, "")?.is_empty());
            assert!(fork_reports_mate(&db, &game, 0)?);
        }
        Ok(())
    }

    #[test]
    fn pictured_forks_publish_only_the_best_root_with_its_payoff() -> Result<()> {
        for (fen, best, terminal) in [
            (
                "r4rk1/pp3ppp/4pn2/2Pp2P1/N2n4/1P3P2/1P1K3P/R4B1R b - - 0 17",
                "d4f3",
                "f3g5",
            ),
            (
                "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15",
                "d8h4",
                "h4d4",
            ),
        ] {
            let board = chess::position(fen)?;
            let deadline = test_deadline();
            let forks = chess::forks::roots(&board, deadline)?;
            let (lesson, _, targets) = fork_lesson("card", &board, &forks, best, deadline)?;
            assert_eq!(lesson.route().moves.first().unwrap(), best);
            assert_eq!(lesson.route().moves.last().unwrap(), terminal);
            assert_eq!(lesson.branches().len(), 1);
            assert_ne!(targets[0], targets[1]);
        }
        Ok(())
    }

    const UNPROVED_FEN: &str = "r1b3k1/pp3pp1/1q5p/8/8/7P/PPP2PP1/3RQ1K1 w - - 2 19";
    const UNPROVED_FIRST_MOVE: &str = "e1e8";

    fn insert_unproved_fork(db: &Connection) -> Result<String> {
        let pgn = format!(
            "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Opponent\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{UNPROVED_FEN}\"]\n\n19. b3 1/2-1/2"
        );
        let game =
            crate::games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        crate::games::accept_game(db, &game)?;
        let board = chess::position(UNPROVED_FEN)?;
        db.execute(
            "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
             VALUES (?1,0,1,?2,'b2b3',?3,?4)",
            params![
                game.game.id,
                chess::position_id(&board),
                UNPROVED_FEN,
                serde_json::to_string(&chess::forks::roots(&board, test_deadline())?)?,
            ],
        )?;
        Ok(game.game.id)
    }

    fn unproved_evidence(work: &Work) -> Result<Evidence> {
        let mut evidence = fixture_evidence(&work, UNPROVED_FIRST_MOVE)?;
        if let Evidence::Evaluated { lines, .. } = &mut evidence {
            lines[0].score = Score::Centipawns { white: 300 };
        }
        Ok(evidence)
    }

    #[test]
    fn unproved_fork_commits_a_verified_game_finding_without_publication() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("db"))?;
        insert_unproved_fork(&db)?;
        let work = next(&db, 0)?.unwrap();
        let evidence = unproved_evidence(&work)?;
        assert!(matches!(
            prepare_submission(&db, &work, &evidence, &[], test_deadline())?,
            Some(PreparedMaterial::Unproved(_))
        ));
        assert!(
            submit(&mut db, &work, &evidence, Instant::now())
                .unwrap_err()
                .is::<Unavailable>()
        );
        assert!(
            submit(&mut db, &work, &Evidence::Terminal, test_deadline())
                .unwrap_err()
                .is::<InvalidEvidence>()
        );
        assert_eq!(next(&db, 0)?.unwrap().token, work.token);

        assert_eq!(submit(&mut db, &work, &evidence, test_deadline())?, "kept");
        assert!(next(&db, 0)?.is_none());
        assert!(catalog::tactics(&db, "")?.is_empty());
        assert_eq!(status(&db)?["forks"]["published"], 0);
        let filter = serde_json::from_value(json!({"dataset": db::dataset(&db)?}))?;
        let page = serde_json::to_value(crate::games::fork_review::browse(&mut db, filter)?)?;
        assert_eq!(page["moves"], 1);
        assert_eq!(page["rows"][0]["movement"], UNPROVED_FIRST_MOVE);
        let before = db.total_changes();
        assert_eq!(submit(&mut db, &work, &evidence, test_deadline())?, "kept");
        assert_eq!(db.total_changes(), before);
        Ok(())
    }

    #[test]
    fn retained_unproved_fork_withdraws_only_future_study_work() -> Result<()> {
        for already_accepted in [false, true] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("db");
            let mut db = Database::predecessor(&path, 56)?;
            Database::add_card_action_fixture(&db)?;
            let game = insert_unproved_fork(&db)?;
            let evidence = unproved_evidence(&Work {
                kind: FindingKind::Fork,
                game: game.clone(),
                ply: 0,
                fen: UNPROVED_FEN.into(),
                depth: tactic_qualification::DEPTH,
                token: String::new(),
            })?;
            let plan = catalog::prepare_tactic(catalog::TacticInput {
                name: "Earlier fork",
                route: &chess::Route {
                    fen: UNPROVED_FEN.into(),
                    moves: vec![UNPROVED_FIRST_MOVE.into()],
                },
                answers: &[UNPROVED_FIRST_MOVE.into()],
                source: Some((&game, 0, "b2b3")),
            })?;
            let card = catalog::apply_tactic(&db, &plan)?;
            db.execute("UPDATE tactics SET game_discovery=1 WHERE id=?1", [&card])?;
            db.execute(
                "UPDATE fork_findings SET outcome='published',verified_move=?3,evidence=?4
                 WHERE game_id=?1 AND ply=?2",
                params![
                    game,
                    0,
                    UNPROVED_FIRST_MOVE,
                    serde_json::to_string(&evidence)?
                ],
            )?;
            let now = chrono::Utc::now().timestamp();
            assert!(crate::queue_store::seed_batch(&mut db)?);
            crate::daily_store::prepare_test_day(&mut db, now)?;
            let dataset = db::dataset(&db)?;
            let current = || Next {
                after: None,
                dataset: Some(dataset.clone()),
            };
            let issued = review::next(&mut db, current())?.unwrap();
            let answer = || AnswerIntentV1 {
                attempt: issued.attempt,
                dataset: dataset.clone(),
                action: AnswerAction::Reveal,
            };
            let mut accepted = already_accepted
                .then(|| review::answer(&mut db, answer()))
                .transpose()?
                .map(serde_json::to_value)
                .transpose()?;
            if let Some(receipt) = &mut accepted {
                receipt.as_object_mut().unwrap().remove("correction");
            }
            if already_accepted {
                crate::daily_store::prepare_test_day(&mut db, now)?;
            }
            let counts = crate::daily_store::with_predecessor_queue_preferences(&mut db, review::counts)?
                .context("predecessor Study counts")?;
            assert_eq!(counts["preparing"], false);
            // The predecessor did not persist the display category.
            db.execute(
                "UPDATE attempts SET summary_bucket=NULL WHERE id=?1",
                [issued.attempt],
            )?;
            let before = serde_json::to_value(review::next(&mut db, current())?)?;
            assert_eq!(
                db.query_row(
                    "SELECT (SELECT count(*) FROM queue_issued WHERE card_id=?1)
                       +(SELECT count(*) FROM queue_pending WHERE card_id=?1)",
                    [&card],
                    |r| r.get::<_, u8>(0),
                )?,
                1
            );
            Database::remove_card_action_fixture(&db)?;
            drop(db);

            Database::migrate_games(&path)?;
            Database::migrate_games(&path)?;
            let mut db = Database::init(&path)?;
            assert_eq!(review::counts(&mut db)?.unwrap()["preparing"], true);
            assert!(!crate::queue_store::can_repeat(&db, &card)?);
            assert!(catalog::tactics(&db, "")?.is_empty());
            assert_eq!(
                serde_json::to_value(review::next(&mut db, current())?)?,
                before
            );
            assert_eq!(
                db.query_row(
                    "SELECT (SELECT count(*) FROM queue_issued WHERE card_id=?1)
                       +(SELECT count(*) FROM queue_pending WHERE card_id=?1)",
                    [&card],
                    |r| r.get::<_, u8>(0),
                )?,
                0
            );
            let graded = serde_json::to_value(review::answer(&mut db, answer())?)?;
            if let Some(previous) = accepted {
                assert_eq!(graded, previous);
            }
            let changes = db.total_changes();
            assert_eq!(
                serde_json::to_value(review::answer(&mut db, answer())?)?,
                graded
            );
            assert_eq!(db.total_changes(), changes);
            review::complete_test_correction(&mut db, &dataset, issued.attempt)?;
            crate::daily_store::prepare_test_day(&mut db, now)?;
            assert!(
                review::next(
                    &mut db,
                    Next {
                        after: Some(issued.attempt),
                        dataset: Some(dataset.clone())
                    }
                )?
                .is_none()
            );
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM learning WHERE card_id=?1",
                    [&card],
                    |r| r.get::<_, u8>(0)
                )?,
                1
            );
        }
        Ok(())
    }

    #[test]
    fn scored_fork_payoffs_accept_both_reported_captures_and_replay_old_results() -> Result<()> {
        for (schema, fen, color, san, played, fork, reply, weaker, better) in [
            (
                62,
                "r1b2r2/pp4k1/2nb3p/3pp1pB/8/4P1B1/Pq1N1P2/3K3R b - - 3 25",
                "Black",
                "25... Rxf2",
                "f8f2",
                "b2a1",
                "d1e2",
                "a1a2",
                "a1h1",
            ),
            (
                63,
                "r1b1k2r/1p2p1b1/p2pqp1n/3N3P/2P1PPp1/1P1QB2P/P6K/3RR1N1 w kq - 0 25",
                "White",
                "25. hxg4",
                "h3g4",
                "d5c7",
                "e8d7",
                "c7a8",
                "c7e6",
            ),
        ] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("db");
            let mut db = Database::predecessor(&path, schema)?;
            let (white, black) = if color == "White" {
                ("Learner", "Opponent")
            } else {
                ("Opponent", "Learner")
            };
            let pgn = format!(
                "[White \"{white}\"]\n[Date \"2026.12.01\"]\n[Black \"{black}\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n{san} 1/2-1/2"
            );
            let game = crate::games::archive_game(
                chess::parse_pgn(&pgn, false, 1)?.remove(0)?,
                "Learner",
            )?;
            crate::games::accept_game(&db, &game)?;
            let board = chess::position(fen)?;
            let roots = chess::forks::roots(&board, test_deadline())?;
            let card = chess::id(&["game-puzzle-v1", &game.game.id, "0"]);
            let (legacy, label, _) = fork_lesson(&card, &board, &roots, fork, test_deadline())?;
            assert_eq!(&legacy.route().moves[1..3], [reply, weaker]);
            db.execute(
                "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots,outcome,verified_move)
                 VALUES (?1,0,1,?2,?3,?4,?5,'published',?6)",
                params![game.game.id,chess::position_id(&board),played,fen,serde_json::to_string(&roots)?,fork],
            )?;
            let retained = candidate_at(&db, FindingKind::Fork, &game.game.id, 0, false)?
                .unwrap()
                .work;
            let evidence = fixture_evidence(&retained, fork)?;
            db.execute(
                "UPDATE fork_findings SET evidence=?2 WHERE game_id=?1 AND ply=0",
                params![game.game.id, serde_json::to_string(&evidence)?],
            )?;
            let tx = db.transaction()?;
            assert!(catalog::publish_game_line(
                &tx,
                &game.game.id,
                0,
                played,
                &legacy,
                label,
                catalog::GameLineClass::Fork,
            )?);
            tx.commit()?;
            let dataset = db::dataset(&db)?;
            let issue = |db: &Connection| -> Result<i64> {
                study_store::issue(db, Some((&card, "tactic")))?;
                Ok(
                    crate::full_line_store::for_review(db, study_store::state(db)?.unwrap())?
                        .unwrap(),
                )
            };
            let answer = |db: &mut Connection, play, step, movement: &str| {
                review::move_full_line(
                    db,
                    crate::full_line::Move {
                        dataset: dataset.clone(),
                        play,
                        step,
                        played: Some(movement.to_owned()),
                    },
                    review::FullLineSurface::Study,
                )
            };
            let old = issue(&db)?;
            assert_eq!(answer(&mut db, old, 0, fork)?.view.step, 2);
            let miss = answer(&mut db, old, 2, better)?;
            assert_eq!(miss.view.result.as_ref().unwrap().rating.label(), "Again");
            let receipt = serde_json::to_value(miss)?;
            if schema == 63 {
                let tx = db.transaction()?;
                catalog::retire_unverified_game_tactic(&tx, &card)?;
                tx.execute(
                    "INSERT INTO game_mate_audit(card,outcome) VALUES (?1,'awaiting_capture')",
                    [&card],
                )?;
                tx.execute(
                    "INSERT INTO missed_captures VALUES (?1,0,?2,?3,json_array(?3),?4,1)",
                    params![game.game.id, chess::position_id(&board), played, fen],
                )?;
                tx.commit()?;
            }
            drop(db);

            Database::migrate_games(&path)?;
            let mut db = Database::init(&path)?;
            assert!(!crate::queue_store::can_repeat(&db, &card)?);
            let awaiting_mate: bool = db.query_row(
                "SELECT awaiting_mate FROM fork_payoff_recheck WHERE card=?1",
                [&card],
                |row| row.get(0),
            )?;
            assert!(awaiting_mate);
            if schema == 62 {
                assert!(next(&db, 0)?.is_none());
                let audit = db.query_row(
                    "SELECT id FROM jobs WHERE operation='mate_audit'",
                    [],
                    |row| row.get(0),
                )?;
                crate::game_pipeline::tests::run_mate_scan(&mut db, &game.game.id, audit)?;
            } else {
                let capture = next(&db, 0)?.unwrap();
                assert_eq!(capture.kind, FindingKind::Capture);
                let mut evidence = fixture_evidence(&capture, played)?;
                if let Evidence::Evaluated { lines, .. } = &mut evidence {
                    lines[0].score = Score::Centipawns { white: 0 };
                }
                assert_eq!(
                    submit(&mut db, &capture, &evidence, test_deadline())?,
                    "kept"
                );
            }
            assert!(!crate::queue_store::can_repeat(&db, &card)?);
            let work = next(&db, 0)?.unwrap();
            let evidence = fixture_evidence(&work, fork)?;
            retry(
                &mut db,
                &work,
                Failure::EngineUnavailable,
                0,
                test_deadline(),
            )?;
            assert!(next(&db, 0)?.is_none());
            let Some(PreparedMaterial::NeedPosition(fen)) =
                prepare_submission(&db, &work, &evidence, &[], test_deadline())?
            else {
                panic!("Expected a position to qualify after the defense")
            };
            let mut position = work.clone();
            position.fen = fen.clone();
            let mut followup = fixture_evidence(&position, better)?;
            let Evidence::Evaluated { lines, .. } = &mut followup else {
                unreachable!()
            };
            let best_score = lines[0].score;
            let runner_up = lines[1].score;
            lines[1].score = best_score;
            let ambiguous = ScoredPosition {
                fen: fen.clone(),
                evidence: serde_json::to_value(&followup)?,
            };
            assert!(matches!(
                prepare_submission(&db, &work, &evidence, &[ambiguous], test_deadline())?,
                Some(PreparedMaterial::Unproved(_))
            ));
            let Evidence::Evaluated { lines, .. } = &mut followup else {
                unreachable!()
            };
            lines[1].score = runner_up;
            let scored = ScoredPosition {
                fen,
                evidence: serde_json::to_value(followup)?,
            };
            let prepared = prepare_submission(&db, &work, &evidence, &[scored], test_deadline())?;
            assert_eq!(
                submit_prepared(&mut db, &work, &evidence, prepared, test_deadline())?,
                "published"
            );
            assert_eq!(
                submit_prepared(&mut db, &work, &evidence, None, test_deadline())?,
                "published"
            );
            let current = issue(&db)?;
            assert_eq!(answer(&mut db, current, 0, fork)?.view.step, 2);
            let correct = answer(&mut db, current, 2, better)?;
            assert_eq!(correct.view.result.unwrap().rating.label(), "Good");
            assert_eq!(
                serde_json::to_value(answer(&mut db, old, 2, better)?)?,
                receipt
            );
        }
        Ok(())
    }

    #[test]
    fn schema_62_preserves_the_issued_fork_and_updates_future_issuance() -> Result<()> {
        let fen = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";
        let best = "d8h4";
        let played = "d8d4";
        for predecessor in [None, Some(60), Some(61)] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("db");
            let mut db = if let Some(version) = predecessor {
                Database::predecessor(&path, version)?
            } else {
                Database::init(&path)?
            };
            let pgn = format!(
                "[White \"Opponent\"]\n[Date \"2026.12.01\"]\n[Black \"Learner\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n15... Qxd4 1/2-1/2"
            );
            let game = crate::games::archive_game(
                chess::parse_pgn(&pgn, false, 1)?.remove(0)?,
                "Learner",
            )?;
            crate::games::accept_game(&db, &game)?;
            let board = chess::position(fen)?;
            db.execute(
                "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
                 VALUES (?1,0,1,?2,?3,?4,?5)",
                params![
                    game.game.id, chess::position_id(&board), played, fen,
                    serde_json::to_string(&chess::forks::roots(&board, test_deadline())?)?,
                ],
            )?;
            let work = candidate_at(&db, FindingKind::Fork, &game.game.id, 0, false)?
                .unwrap()
                .work;
            let mut evidence = fixture_evidence(&work, best)?;
            if let Evidence::Evaluated { lines, .. } = &mut evidence {
                for line in lines.iter_mut() {
                    line.score = Score::Centipawns {
                        white: match line.first_move.as_str() {
                            movement if movement == best => -300,
                            movement if movement == played => -196,
                            _ => 300,
                        },
                    };
                }
                lines.sort_by_key(|line| match line.score {
                    Score::Centipawns { white } => white,
                    _ => unreachable!(),
                });
            }

            if predecessor.is_none() {
                assert_eq!(
                    submit(&mut db, &work, &evidence, test_deadline())?,
                    "published"
                );
                assert_eq!(catalog::tactics(&db, "")?[0].route.moves[0], best);
                continue;
            }
            let card = chess::id(&["game-puzzle-v1", &work.game, "0"]);
            let legacy_moves = vec![played.to_owned()];
            let roots = chess::forks::roots(&board, test_deadline())?;
            let (strict, _, _) = fork_lesson(&card, &board, &roots, best, test_deadline())?;
            let legacy = PublishedExercise::from_source(
                "exercise",
                &card,
                "1".into(),
                chess::Route {
                    fen: fen.into(),
                    moves: legacy_moves.clone(),
                },
            )?
            .with_branches(vec![
                Branch {
                    moves: legacy_moves,
                    endings: vec![],
                    checkmate_finish: false,
                },
                strict.branches()[0].clone(),
            ])?;
            let tx = db.transaction()?;
            catalog::publish_game_line(
                &tx,
                &work.game,
                work.ply,
                played,
                &legacy,
                "Earlier fork",
                catalog::GameLineClass::Fork,
            )?;
            tx.commit()?;
            db.execute(
                "UPDATE fork_findings SET outcome='published',verified_move=?3,evidence=?4
                 WHERE game_id=?1 AND ply=?2",
                params![work.game, work.ply, best, serde_json::to_string(&evidence)?],
            )?;
            let dataset = db::dataset(&db)?;
            let issue = |db: &Connection| -> Result<(i64, i64)> {
                study_store::issue(db, Some((&card, "tactic")))?;
                let attempt = study_store::state(db)?.unwrap();
                Ok((
                    attempt,
                    crate::full_line_store::for_review(db, attempt)?.unwrap(),
                ))
            };
            let (_, old_play) = issue(&db)?;
            let answer = |db: &mut Connection, play, movement: &str| {
                review::move_full_line(
                    db,
                    crate::full_line::Move {
                        dataset: dataset.clone(),
                        play,
                        step: 0,
                        played: Some(movement.to_owned()),
                    },
                    review::FullLineSurface::Study,
                )
            };
            drop(db);
            Database::migrate_games(&path)?;
            let mut db = Database::init(&path)?;
            assert_eq!(Database::version(&db)?, crate::db::SCHEMA);
            let audit: i64 = db.query_row(
                "SELECT id FROM jobs WHERE operation='mate_audit'",
                [],
                |r| r.get(0),
            )?;
            use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
            db.flush_prepared_statement_cache();
            db.authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read {
                    table_name: "game_tactic_feedback",
                    ..
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
            crate::game_pipeline::tests::run_mate_scan(&mut db, &work.game, audit)?;
            db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
            let recheck = next(&db, 0)?.unwrap();
            assert_eq!(
                submit(&mut db, &recheck, &evidence, test_deadline())?,
                "published"
            );
            let old_result = answer(&mut db, old_play, played)?;
            assert_eq!(
                old_result.view.result.as_ref().unwrap().rating.label(),
                "Good"
            );
            assert!(
                study_store::settled_tactic_root(&db, study_store::state(&db)?.unwrap())?
                    .is_some_and(|root| root.tried.is_none())
            );
            let (new_attempt, new_play) = issue(&db)?;
            let miss = answer(&mut db, new_play, played)?;
            assert_eq!(miss.view.result.as_ref().unwrap().rating.label(), "Again");
            let disclosure = study_store::settled_tactic_root(&db, new_attempt)?.unwrap();
            let feedback = serde_json::to_value(game_tactic_feedback::read(
                &db,
                &disclosure.card,
                &disclosure.fen,
                &disclosure.best,
                &disclosure.version,
                disclosure.tried.as_deref(),
            )?)?;
            assert_eq!(feedback["best"], best);
            assert_eq!(feedback["game"]["first_move"], played);
            assert_eq!(feedback["targets"].as_array().unwrap().len(), 2);
            assert_eq!(
                serde_json::to_value(answer(&mut db, old_play, played)?)?,
                serde_json::to_value(old_result)?
            );
            let visible = catalog::tactics(&db, "")?;
            assert_eq!(visible[0].id, card);
            assert_eq!(visible[0].route.moves[0], best);
            assert!(crate::queue_store::can_repeat(&db, &card)?);
        }
        Ok(())
    }

    #[tokio::test]
    async fn retained_fork_converted_to_capture_discloses_its_accepted_scores() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let fen = "r2qr1k1/ppp2p1p/6p1/5b2/2PN4/PQ6/1P2P1PP/R1B1KB1R b KQ - 0 15";
        let played = "a7a6";
        let fork_move = "d8h4";
        let capture_move = "d8d4";
        let pgn = format!(
            "[White \"Opponent\"]\n[Date \"2026.12.01\"]\n[Black \"Learner\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n15... a6 1/2-1/2"
        );
        let game =
            crate::games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        let game_id = &game.game.id;
        let board = chess::position(fen)?;
        let position = chess::position_id(&board);
        let card = chess::id(&["game-puzzle-v1", game_id, "0"]);
        let roots = chess::forks::roots(&board, test_deadline())?;
        let (fork, label, targets) =
            fork_lesson(&card, &board, &roots, fork_move, test_deadline())?;
        let evidence = |best: &str, score| {
            use crate::tactic_qualification::Root;
            let mut moves = chess::legal(&board);
            moves.sort_by_key(|movement| movement != best);
            Evidence::Evaluated {
                engine: "fixture".into(),
                depth: tactic_qualification::DEPTH,
                lines: moves
                    .into_iter()
                    .map(|first_move| Root {
                        score: Score::Centipawns {
                            white: if first_move == best { score } else { 0 },
                        },
                        first_move,
                    })
                    .collect(),
            }
        };
        let fork_evidence = evidence(fork_move, -300);
        let capture_evidence = evidence(capture_move, -450);

        let mut db = Database::predecessor(&path, 62)?;
        let tx = db.transaction()?;
        crate::games::accept_game(&tx, &game)?;
        tx.execute(
            "INSERT INTO fork_findings
               (game_id,ply,detector_version,position_id,played_move,fen,roots,outcome,evidence,verified_move)
             VALUES (?1,0,1,?2,?3,?4,?5,'published',?6,?7)",
            params![game_id, position, played, fen, serde_json::to_string(&roots)?,
                serde_json::to_string(&fork_evidence)?, fork_move],
        )?;
        catalog::publish_game_line(&tx, game_id, 0, played, &fork, label, catalog::GameLineClass::Fork)?;
        game_tactic_feedback::publish(
            &tx,
            &card,
            fen,
            fork_move,
            fork.version(),
            played,
            &fork_evidence,
            &targets,
        )?;
        tx.execute(
            "INSERT INTO missed_captures VALUES (?1,0,?2,?3,json_array(?4),?5,1)",
            params![game_id, position, played, capture_move, fen],
        )?;
        tx.execute(
            "UPDATE capture_qualification SET outcome='kept',evidence=?2 WHERE game_id=?1 AND ply=0",
            params![game_id, serde_json::to_string(&capture_evidence)?],
        )?;
        tx.commit()?;

        let dataset = db::dataset(&db)?;
        let comparison = crate::db::interactive::tactic_feedback::query(path.clone());
        let issue = |db: &Connection| {
            study_store::issue(db, Some((&card, "tactic")))?;
            Ok::<_, anyhow::Error>(study_store::state(db)?.unwrap())
        };
        let old_attempt = issue(&db)?;
        let play = crate::full_line_store::for_review(&db, old_attempt)?.unwrap();
        drop(db);
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        let job = db.query_row(
            "SELECT id FROM jobs WHERE operation='mate_audit'",
            [],
            |row| row.get(0),
        )?;
        crate::game_pipeline::tests::run_mate_scan(&mut db, game_id, job)?;
        let outcome: String = db.query_row(
            "SELECT outcome FROM game_mate_audit WHERE card=?1",
            [&card],
            |row| row.get(0),
        )?;
        assert_eq!(outcome, "replaced");
        let old_answer = review::move_full_line(
            &mut db,
            crate::full_line::Move {
                dataset: dataset.clone(),
                play,
                step: 0,
                played: Some(played.into()),
            },
            review::FullLineSurface::Study,
        )?;
        assert_eq!(old_answer.view.result.unwrap().rating.label(), "Again");
        let old_feedback: Value =
            serde_json::from_slice(&comparison.execute((dataset.clone(), old_attempt)).await?)?;
        assert_eq!(old_feedback["best"], fork_move);
        assert_eq!(old_feedback["best_score"]["white"], -300);

        let new_attempt = issue(&db)?;
        let new_play = crate::full_line_store::for_review(&db, new_attempt)?
            .context("Converted capture uses its published exercise")?;
        let new_answer = review::move_full_line(
            &mut db,
            crate::full_line::Move {
                dataset: dataset.clone(),
                play: new_play,
                step: 0,
                played: Some(played.into()),
            },
            review::FullLineSurface::Study,
        )?;
        assert_eq!(new_answer.view.result.unwrap().rating.label(), "Again");
        let new_feedback: Value =
            serde_json::from_slice(&comparison.execute((dataset, new_attempt)).await?)?;
        assert_eq!(
            new_feedback["best"], capture_move,
            "missing converted capture score"
        );
        assert_eq!(new_feedback["best_score"]["white"], -450);
        assert_eq!(new_feedback["game"]["first_move"], played);
        assert_eq!(new_feedback["targets"], json!([]));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retained_capture_qualification_and_mate_audit_settle_in_either_order() -> Result<()> {
        use crate::{tactic_worker_protocol as wire, writer::Writer};
        use tokio::net::UnixStream;

        let fen = "r3k3/2b5/8/1N6/3n4/8/7P/7K w - - 0 1";
        let played = "h1g1";
        let best = "b5c7";
        let other = "b5d4";
        let now = chrono::Utc::now().timestamp();
        let today = crate::daily_store::day_at(now)?;
        let source_day = today.replace('-', ".");
        let pgn = format!(
            "[White \"Learner\"]\n[Date \"{source_day}\"]\n[Black \"Opponent\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. Kg1 1/2-1/2"
        );
        let game =
            crate::games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        let game_id = &game.game.id;
        let old_day = crate::daily_store::day_at(now - 180 * 86_400)?;
        let board = chess::position(fen)?;
        let position = chess::position_id(&board);
        let hanging = chess::missed_captures(&board, chess::parse_move(&board, played)?);
        assert!(hanging.iter().any(|movement| movement == best));
        assert!(hanging.iter().any(|movement| movement == other));
        let card = chess::id(&["game-puzzle-v1", game_id, "0"]);
        let roots = chess::forks::roots(&board, test_deadline())?;
        let (fork, label, targets) = fork_lesson(&card, &board, &roots, best, test_deadline())?;

        let qualified = Score::Centipawns { white: 75 };
        let tied = Score::Centipawns { white: 0 };
        let long_mate = Score::Mate {
            winner: crate::tactic_worker_protocol::Side::White,
            moves: 3,
        };
        let cases = [
            (best, qualified, Some((best, 75))),
            (other, qualified, Some((other, 75))),
            (best, tied, Some((best, 31))),
            (best, long_mate, None),
        ];
        for ((audit_first, found_first), (capture_best, capture_score, expected)) in
            [(true, false), (true, true), (false, true)]
                .into_iter()
                .flat_map(|order| cases.map(|case| (order, case)))
        {
            let directory = tempfile::tempdir_in("/tmp")?;
            let path = directory.path().join("db");
            let mut db = Database::predecessor(&path, 62)?;
            let tx = db.transaction()?;
            crate::games::accept_game(&tx, &game)?;
            tx.execute(
                "UPDATE games SET played_on=?2 WHERE id=?1",
                (game_id, &old_day),
            )?;
            tx.execute(
                "INSERT INTO fork_findings
                   (game_id,ply,detector_version,position_id,played_move,fen,roots)
                 VALUES (?1,0,1,?2,?3,?4,?5)",
                params![
                    game_id,
                    position,
                    played,
                    fen,
                    serde_json::to_string(&roots)?
                ],
            )?;
            let fork_work = candidate_at(&tx, FindingKind::Fork, game_id, 0, false)?
                .unwrap()
                .work;
            let fork_evidence = fixture_evidence(&fork_work, best)?;
            let mut capture_evidence = fixture_evidence(&fork_work, capture_best)?;
            if let Evidence::Evaluated { lines, .. } = &mut capture_evidence {
                lines[0].score = capture_score;
            }
            tx.execute(
                "UPDATE fork_findings SET outcome='published',evidence=?2,verified_move=?3
                 WHERE game_id=?1 AND ply=0",
                params![game_id, serde_json::to_string(&fork_evidence)?, best],
            )?;
            catalog::publish_game_line(&tx, game_id, 0, played, &fork, label, catalog::GameLineClass::Fork)?;
            game_tactic_feedback::publish(
                &tx,
                &card,
                fen,
                best,
                fork.version(),
                played,
                &fork_evidence,
                &targets,
            )?;
            tx.commit()?;
            drop(db);

            Database::migrate_games(&path)?;
            let mut db = Database::init(&path)?;
            db.execute(
                "UPDATE games SET played_on=?2 WHERE id=?1",
                (game_id, &today),
            )?;
            let audit = db.query_row(
                "SELECT id FROM jobs WHERE operation='mate_audit'",
                [],
                |row| row.get(0),
            )?;
            let run_audit = |db: &mut Connection| {
                crate::game_pipeline::tests::run_mate_scan(db, game_id, audit)
            };
            let comparison = |db: &Connection, answer, version| {
                Ok::<_, anyhow::Error>(serde_json::to_value(game_tactic_feedback::read(
                    db,
                    &card,
                    fen,
                    answer,
                    version,
                    Some(played),
                )?)?)
            };
            let audit_state = |db: &Connection| {
                Ok::<_, anyhow::Error>(db.query_row(
                    "SELECT outcome FROM game_mate_audit WHERE card=?1",
                    [&card],
                    |row| row.get::<_, Option<String>>(0),
                )?)
            };
            if found_first {
                crate::game_pipeline::tests::run_capture_scan(&mut db, game_id)?;
            }
            let mut captured_during_audit = None;
            if audit_first {
                run_audit(&mut db)?;
                if !found_first {
                    captured_during_audit = next(&db, 0)?;
                }
                let scanned = db.query_row(
                    "SELECT scanned FROM job_games WHERE job_id=?1 AND game_id=?2",
                    params![audit, game_id],
                    |row| row.get::<_, bool>(0),
                )?;
                assert!(scanned);
                if found_first {
                    assert_eq!(audit_state(&db)?.as_deref(), Some("awaiting_capture"));
                    assert!(catalog::tactics(&db, "")?.is_empty());
                    assert!(comparison(&db, best, "")?.is_null());
                }
                assert!(game_mates::audit_plies(&db, game_id)?.is_empty());

                // A separate scan can have sealed the same negative before
                // the first committed. Deliver that older frame after reopening.
                db.execute(
                    "INSERT INTO jobs(provider,username,operation,status)
                     VALUES ('archive','','mate_audit','running')",
                    [],
                )?;
                let overlapping = db.last_insert_rowid();
                crate::game_payload_store::create_legacy(&db, "overlap", crate::game_payload_store::Kind::Detector, 0)?;
                crate::game_pipeline::seal_detector(&mut db, overlapping, game_id, "overlap")?;
                drop(db);
                db = Database::init(&path)?;
                db.execute(
                    "UPDATE jobs SET status='running' WHERE id=?1",
                    [overlapping],
                )?;
                let observation = crate::scanner::Observation::NoShortMate {
                    ply: 0,
                    capture: None,
                };
                crate::game_pipeline::apply_detector(
                    &mut db,
                    &crate::game_pipeline::DetectorBatch {
                        job: overlapping,
                        detector: crate::scanner::Detector::Mate,
                        version: 1,
                        game: game_id.clone(),
                        file: Some("overlap".into()),
                        before: 0,
                        after: serde_json::to_vec(&observation)?.len() as u64 + 1,
                        findings: vec![observation],
                        prefixes: Default::default(),
                        finished: true,
                        cursor: None,
                    },
                )?;
                if found_first {
                    assert_eq!(audit_state(&db)?.as_deref(), Some("awaiting_capture"));
                } else {
                    crate::game_pipeline::tests::run_capture_scan(&mut db, game_id)?;
                }
            }
            let work = next(&db, 0)?.unwrap();
            if audit_first && found_first && expected == Some((best, 75)) {
                let before = status(&db)?;
                assert_eq!(audit_state(&db)?.as_deref(), Some("awaiting_capture"));
                let writer = Writer::start(Database::open(&path)?, None)?;
                let (stop, stopping) = tokio::sync::watch::channel(false);
                let handoff = crate::tactic_worker_socket::start(&path, writer.clone(), stopping)?;
                let send = || async {
                    let mut stream = UnixStream::connect(wire::socket_path(&path)).await?;
                    wire::send(
                        &mut stream,
                        &wire::Request::Submit {
                            work: work.clone(),
                            evidence: serde_json::to_value(&capture_evidence)?,
                            followups: vec![],
                        },
                    )
                    .await?;
                    wire::read::<Value>(&mut stream).await
                };
                let changes = || writer.foreground(|db| Ok(db.total_changes()));
                let limit = catalog::ONLINE_WRITE_LIMIT as u64;
                let deferred_before = changes().await?;
                // This offer writes a tentative capture verdict before it discovers
                // that reactivating the audited card requires an order offer.
                assert_eq!(send().await?, json!({"status":"queue_deferred"}));
                let deferred_changes = changes().await? - deferred_before;
                assert!((1..=limit).contains(&deferred_changes), "{deferred_changes} deferred row changes");
                assert_eq!(status(&db)?, before);
                assert_eq!(next(&db, 0)?.unwrap().token, work.token);
                assert_eq!(audit_state(&db)?.as_deref(), Some("awaiting_capture"));
                assert!(catalog::tactics(&db, "")?.is_empty());
                writer.foreground(move |db| {
                    while !queue_store::seed_batch(db)? {}
                    crate::daily_store::prepare_test_day(db, now)
                }).await?;
                let accepted_before = changes().await?;
                assert_eq!(send().await?, json!({"status":"ok","outcome":"kept"}));
                let accepted_changes = changes().await? - accepted_before;
                assert!(
                    ((deferred_changes + 1)..=limit).contains(&accepted_changes),
                    "{accepted_changes} accepted row changes, including the speculative prefix"
                );
                eprintln!("Late-audit socket row changes: deferred {deferred_changes}, accepted {accepted_changes}");

                assert_eq!(audit_state(&db)?.as_deref(), Some("replaced"));
                stop.send_replace(true);
                handoff.join().await?;
                writer.close();
            }
            assert_eq!(
                submit(&mut db, &work, &capture_evidence, test_deadline())?,
                "kept"
            );
            if !found_first {
                assert_eq!(captured_during_audit.unwrap().token, work.token);
                let records = db.query_row(
                    "SELECT count(*) FROM missed_captures WHERE game_id=?1 AND ply=0",
                    [game_id],
                    |row| row.get::<_, usize>(0),
                )?;
                assert_eq!(records, 1);
            }
            if !audit_first {
                assert_eq!(audit_state(&db)?, None);
                assert!(catalog::tactics(&db, "")?.is_empty());
                run_audit(&mut db)?;
            }
            assert!(next(&db, 0)?.is_none(), "capture verdict is still pending");
            let before = db.total_changes();
            assert_eq!(
                submit(&mut db, &work, &capture_evidence, test_deadline())?,
                "kept"
            );
            assert_eq!(db.total_changes(), before);
            assert_eq!(
                comparison(&db, best, fork.version())?["best_score"]["white"],
                31
            );
            let visible = catalog::tactics(&db, "")?;
            if let Some((answer, score)) = expected {
                assert_eq!(audit_state(&db)?.as_deref(), Some("replaced"));
                let day: Option<String> = db.query_row(
                    "SELECT game_played_day FROM prepared_queue WHERE card_id=?1",
                    [&card],
                    |row| row.get(0),
                )?;
                assert_eq!(day.as_deref(), Some(today.as_str()));
                assert_eq!(visible[0].route.moves, [answer]);
                assert_eq!(comparison(&db, answer, "")?["best_score"]["white"], score);
            } else {
                assert_eq!(audit_state(&db)?.as_deref(), Some("withdrawn"));
                assert!(visible.is_empty());
                assert!(comparison(&db, best, "")?.is_null());
            }
            while !queue_store::seed_batch(&mut db)? {}
            crate::daily_store::prepare_test_day(&mut db, now)?;
            let tx = db.transaction()?;
            let offered = queue_store::select_tactic(&tx, now, queue_store::TacticSource::Games)?;
            assert_eq!(
                offered.as_ref().map(|selected| selected.card.as_str()),
                expected.map(|_| card.as_str())
            );
            tx.rollback()?;
        }
        Ok(())
    }

    #[test]
    fn played_best_fork_is_verified_for_browse_without_study_publication() -> Result<()> {
        use crate::games::{self, fork_review};

        // Both are unique engine choices for Forks. In the first position
        // a legal defense draws the exchange, so only the second qualifies.
        let winning = "8/p7/8/1Nn2r2/8/5k2/8/6K1 w - - 0 1";
        for (fen, wins_material, catalog_revision, late, retained) in [
            ("8/8/8/1Nn2r2/8/5k2/8/6K1 w - - 0 1", false, 0, false, false),
            (winning, true, 0, false, false),
            (winning, true, 1, false, false),
            (winning, true, 1, true, false),
            (winning, true, 1, false, true),
        ] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("db");
            let mut db = if retained { Database::predecessor(&path, 118)? } else { Database::init(&path)? };
            let movement = "b5d4";
            let pgn = format!(
                "[White \"Learner\"]\n[Black \"Opponent\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. Nd4+ 1/2-1/2"
            );
            let game = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
            games::accept_game(&db, &game)?;
            let board = chess::position(fen)?;
            let roots = chess::forks::roots(&board, test_deadline())?;
            db.execute(
                "INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
             VALUES(?1,0,1,?2,?3,?4,?5)",
                params![
                    game.game.id,
                    chess::position_id(&board),
                    movement,
                    fen,
                    serde_json::to_string(&roots)?
                ],
            )?;
            let work = next(&db, 0)?.expect("ready fork qualification");
            assert_eq!(work.kind, FindingKind::Fork);
            let evidence = fixture_evidence(&work, movement)?;
            let expected = if catalog_revision == 0 { "played_best" } else { "kept" };
            let early = if late {
                prepare_submission(&db, &work, &evidence, &[], test_deadline())?
            } else { None };
            if catalog_revision != 0 {
                let tx = db.transaction()?;
                catalog::accept_material_verdict(&tx, &work.game, work.ply, catalog_revision)?;
                tx.commit()?;
            }
            assert_eq!(games::missed_tactics::material_verdict_revision(&db, &work.game, work.ply)?, 0);
            db.execute_batch(if catalog_revision == 0 {
                "CREATE TEMP TRIGGER deny_fork_fact BEFORE INSERT ON game_fork_review
                 BEGIN SELECT RAISE(ABORT, 'failed review intake'); END;"
            } else {
                "CREATE TEMP TRIGGER deny_fork_fact BEFORE UPDATE ON fork_findings
                 BEGIN SELECT RAISE(ABORT, 'failed settlement'); END;"
            })?;
            assert!(submit(&mut db, &work, &evidence, test_deadline()).is_err());
            assert_eq!(next(&db, 0)?.unwrap().token, work.token);
            assert_eq!(db.query_row("SELECT count(*) FROM game_fork_review", [], |row| row.get::<_, u64>(0))?, 0);
            assert_eq!(db.query_row("SELECT verified_move FROM fork_findings", [], |row| row.get::<_, Option<String>>(0))?, None);
            if !retained {
                assert!(!db.prepare("SELECT 1 FROM trend_fact")?.exists([])?);
            }
            db.execute_batch("DROP TRIGGER deny_fork_fact;")?;
            let result = if late {
                submit_prepared(&mut db, &work, &evidence, early, test_deadline())?
            } else {
                submit(&mut db, &work, &evidence, test_deadline())?
            };
            assert_eq!(result, expected);
            if retained {
                drop(db);
                Database::migrate_games(&path)?;
                db = Database::open(&path)?;
            }
            assert_eq!(db.prepare("SELECT 1 FROM trend_fact WHERE game=?1 AND ply=0
                AND first AND motif='Fork' AND outcome='found' AND played=?2 AND solution=?2")?
                .exists(params![game.game.id, movement])?, wins_material);
            assert!(catalog::tactics(&db, "")?.is_empty());
            drop(db);

            let mut db = Database::init(&path)?;
            let before = db.total_changes();
            assert_eq!(
                submit(&mut db, &work, &evidence, test_deadline())?,
                expected
            );
            assert_eq!(db.total_changes(), before);
            assert_eq!(status(&db)?["forks"]["published"], 0);
            assert!(catalog::tactics(&db, "")?.is_empty());
            let filter = serde_json::from_value(json!({"dataset": db::dataset(&db)?}))?;
            let page = serde_json::to_value(fork_review::browse(&mut db, filter)?)?;
            assert_eq!(page["moves"], 1);
            assert_eq!(page["rows"][0]["movement"], movement);
        }
        Ok(())
    }

    const QUEEN_CAPTURE_FEN: &str = "r1b1k1nr/p1p2p1p/1p1pp1p1/8/8/2NQ3q/PPPK1P2/4RB2 w kq - 0 28";
    const QUEEN_CAPTURE_BEST: &str = "f1h3";
    const QUEEN_CAPTURE_ALTERNATE: &str = "d3h3";
    const QUEEN_CAPTURE_PLAYED: &str = "d2d1";

    fn queen_capture_work(db: &Connection, day: &str) -> Result<(Work, Evidence)> {
        use crate::tactic_qualification::Root;

        let board = chess::position(QUEEN_CAPTURE_FEN)?;
        games::test_puzzle_game(db, "game", Some(day))?;
        let captures =
            chess::missed_captures(&board, chess::parse_move(&board, QUEEN_CAPTURE_PLAYED)?);
        assert_eq!(captures.len(), 2);
        games::record_capture(
            db,
            "game",
            crate::scanner::CAPTURE_V1,
            &crate::scanner::CaptureFinding {
                ply: 54,
                position: chess::position_id(&board),
                fen: QUEEN_CAPTURE_FEN.into(),
                played: QUEEN_CAPTURE_PLAYED.into(),
                captures,
            },
        )?;
        let work = next(db, 0)?.unwrap();
        let white = |root: &str| match root {
            QUEEN_CAPTURE_BEST => 652,
            QUEEN_CAPTURE_ALTERNATE => 573,
            QUEEN_CAPTURE_PLAYED => -970,
            _ => -639,
        };
        let mut lines = chess::legal(&board);
        lines.sort_by_key(|root| std::cmp::Reverse(white(root)));
        let evidence = Evidence::Evaluated {
            engine: "fixture".into(),
            depth: work.depth,
            lines: lines
                .into_iter()
                .map(|first_move| Root {
                    score: Score::Centipawns {
                        white: white(&first_move),
                    },
                    first_move,
                })
                .collect(),
        };
        Ok((work, evidence))
    }

    #[test]
    fn replaced_capture_keeps_receipt_without_supplemental_proof() -> Result<()> {
        for recheck in [false, true] {
            for enough_time in [false, true] {
                let directory = tempfile::tempdir()?;
                let mut db = Database::init(&directory.path().join("db"))?;
                let (mut work, evidence) = queen_capture_work(&db, "2026.09.01")?;
                if recheck {
                    db.execute("UPDATE capture_qualification SET outcome='kept',evidence=?1",
                        [serde_json::to_string(&evidence)?])?;
                    db.execute("INSERT INTO capture_answer_recheck(game_id,ply) VALUES(?1,?2)",
                        params![work.game, work.ply])?;
                    db.execute("UPDATE capture_answer_recheck_status SET unresolved=1", [])?;
                    work = next(&db, 0)?.context("retained answer recheck")?;
                }
                let tx = db.transaction()?;
                catalog::accept_material_verdict(&tx, &work.game, work.ply, 1)?;
                tx.commit()?;
                // The mandatory learner-mate check can run, but a short turn
                // must not prepare capture answers or start supplemental proof.
                let deadline = if enough_time {
                    test_deadline()
                } else {
                    Instant::now() + Duration::from_millis(90)
                };
                let prepared = prepare_submission(&db, &work, &evidence, &[], deadline)?;
                assert_eq!(prepared.is_some(), enough_time);
                assert_eq!(submit_prepared(&mut db, &work, &evidence, prepared, deadline)?, "kept");
                assert_eq!(db.prepare("SELECT 1 FROM trend_fact WHERE game=?1 AND ply=?2
                    AND first AND outcome='missed' AND solution=?3")?
                    .exists(params![work.game, work.ply, QUEEN_CAPTURE_BEST])?, enough_time);
                assert!(catalog::tactics(&db, "")?.is_empty());
                let before = db.total_changes();
                assert_eq!(submit(&mut db, &work, &evidence, test_deadline())?, "kept");
                assert_eq!(db.total_changes(), before);
            }
        }
        Ok(())
    }

    #[test]
    fn material_audit_uses_committed_capture_answers_and_does_not_requalify_legacy_scores()
    -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        let day = crate::learning::day_at(now)?;
        let best = QUEEN_CAPTURE_BEST;
        for freshly_prepared in [false, true] {
            let directory = tempfile::tempdir()?;
            let mut db = Database::init(&directory.path().join("db"))?;
            let (work, evidence) = queen_capture_work(&db, &day)?;
            let card = chess::id(&["game-puzzle-v1", &work.game, &work.ply.to_string()]);
            let tx = db.transaction()?;
            catalog::qualify_game_tactic(
                &tx,
                &work.game,
                work.ply,
                &work.fen,
                QUEEN_CAPTURE_PLAYED,
                Some(&[best.to_owned()]),
            )?;
            tx.execute("INSERT INTO game_mate_audit(card) VALUES (?1)", [&card])?;
            tx.execute("UPDATE tactics SET retired=1 WHERE id=?1", [&card])?;
            tx.commit()?;
            if freshly_prepared {
                assert_eq!(submit(&mut db, &work, &evidence, test_deadline())?, "kept");
            } else {
                db.execute("UPDATE capture_qualification SET outcome='narrowed',evidence=?1 WHERE game_id=?2 AND ply=?3",
                    params![serde_json::to_string(&evidence)?, work.game, work.ply])?;
            }
            let safety = prepare_material_audit_safety(&db, &work.game, work.ply, test_deadline())?;
            let tx = db.transaction()?;
            finish_material_audit(&tx, &work.game, work.ply, None, safety.as_ref())?;
            tx.commit()?;
            let (retired, answers): (bool, String) = db.query_row(
                "SELECT retired,answers FROM cards WHERE id=?1",
                [&card],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert!(!retired);
            assert_eq!(
                serde_json::from_str::<Value>(&answers)?,
                if freshly_prepared {
                    json!([best, QUEEN_CAPTURE_ALTERNATE])
                } else {
                    json!([best])
                }
            );
        }
        Ok(())
    }

    #[test]
    fn missed_queen_capture_issues_one_card_with_both_safe_answers() -> Result<()> {
        let best = QUEEN_CAPTURE_BEST;
        let alternate = QUEEN_CAPTURE_ALTERNATE;
        let played = QUEEN_CAPTURE_PLAYED;
        let now = chrono::Utc::now().timestamp();
        let day = crate::learning::day_at(now)?;
        for (movement, rating) in [(best, "Good"), (alternate, "Good"), (played, "Again")] {
            let directory = tempfile::tempdir()?;
            let mut db = Database::init(&directory.path().join("db"))?;
            let (work, evidence) = queen_capture_work(&db, &day)?;

            assert_eq!(
                submit(&mut db, &work, &evidence, test_deadline())?,
                "published"
            );
            assert_eq!(catalog::tactics(&db, "")?.len(), 1);
            while !queue_store::seed_batch(&mut db)? {}
            crate::daily_store::prepare_test_day(&mut db, now)?;
            let view = review::next_at(
                &mut db,
                Next {
                    after: None,
                    dataset: None,
                },
                now,
            )?
            .unwrap();
            let crate::study::Activity::FullLine { puzzle, .. } = view.activity else {
                anyhow::bail!("Newly issued game exercise should use the published branches");
            };
            assert!(puzzle.result.is_none() && puzzle.solution.is_none());
            assert!(study_store::settled_tactic_root(&db, view.attempt)?.is_none());
            let exercise = crate::full_line_store::game_exercise_for_card(
                &db, &study_store::test_attempt_card(&db, view.attempt)?,
            )?.context("Shared published exercise")?;
            let answers = exercise.branches().iter().map(|branch| branch.moves[0].as_str()).collect::<Vec<_>>();
            assert_eq!(answers, [best, alternate]);
            let answer = || crate::full_line::Move {
                play: puzzle.play,
                dataset: view.dataset.clone(),
                step: 0,
                played: Some(movement.into()),
            };
            let accepted = serde_json::to_value(review::move_full_line(&mut db, answer(), review::FullLineSurface::Study)?)?;
            assert_eq!(accepted["result"]["rating"], rating);
            let display = if rating == "Good" { movement } else { best };
            assert_eq!(accepted["solution"]["moves"][0], display);
            let miss = study_store::settled_tactic_root(&db, view.attempt)?;
            if rating == "Again" {
                let miss = miss.unwrap();
                let feedback = game_tactic_feedback::read(
                    &db,
                    &miss.card,
                    &miss.fen,
                    &miss.best,
                    &miss.version,
                    miss.tried.as_deref(),
                )?;
                let feedback = serde_json::to_value(feedback.unwrap())?;
                assert_eq!(feedback["best"], best);
                assert_eq!(feedback["game"]["first_move"], played);
            } else {
                assert!(miss.is_some_and(|root| root.tried.is_none()));
            }
            let writes = db.total_changes();
            assert_eq!(
                serde_json::to_value(review::move_full_line(&mut db, answer(), review::FullLineSurface::Study)?)?,
                accepted
            );
            assert_eq!(db.total_changes(), writes);
        }
        Ok(())
    }

    #[test]
    fn narrowing_retains_the_issued_answer_set_and_exact_replay() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let mut db = Database::init(&path)?;
        let id = existing(&db, Some(FEN))?;
        assert!(crate::queue_store::seed_batch(&mut db)?);
        study_store::issue(&db, Some((&id, "tactic")))?;
        let view = study_store::current(&db)?.unwrap();
        assert!(crate::full_line_store::published_version(&db, &id)?.is_none());
        let work = next(&db, 0)?.unwrap();
        assert_eq!(work.fen, FEN);
        let evidence = fixture_evidence(&work, B)?;
        db.execute("UPDATE cards SET title='Display only' WHERE id=?1", [&id])?;
        assert_eq!(
            submit(&mut db, &work, &evidence, test_deadline())?,
            "narrowed"
        );
        assert_eq!(catalog::tactics(&db, "")?[0].route.moves, [B]);
        // The issued answers still grade this attempt, but it cannot
        // schedule the new full-line publication.
        let replacement = crate::full_line_store::published_version(&db, &id)?
            .context("narrowing must publish a full-line replacement")?;
        let answer = || AnswerIntentV1 {
            attempt: view.attempt,
            dataset: view.dataset.clone(),
            action: AnswerAction::Play(A.into()),
        };
        let accepted = serde_json::to_value(review::answer(&mut db, answer())?)?;
        assert_eq!(accepted["rating"], "Good");
        drop(db);
        let mut db = Database::init(&path)?;
        let writes = db.total_changes();
        assert_eq!(
            serde_json::to_value(review::answer(&mut db, answer())?)?,
            accepted
        );
        assert_eq!(db.total_changes(), writes);
        assert_eq!(
            submit(&mut db, &work, &evidence, test_deadline())?,
            "narrowed"
        );
        assert_eq!(
            db.query_row("SELECT answers FROM cards WHERE id=?1", [&id], |r| r
                .get::<_, String>(0))?,
            "[\"d1d5\"]"
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM learning WHERE card_id=?1",
                [&id],
                |r| r.get::<_, u32>(0)
            )?,
            0
        );
        assert_eq!(crate::full_line_store::published_version(&db, &id)?, Some(replacement));
        Ok(())
    }

    #[test]
    fn qualification_publication_cannot_read_or_write_study_state_when_narrowing() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("db"))?;
        let card = existing(&db, Some(FEN))?;
        study_store::issue(&db, Some((&card, "tactic")))?;
        let work = next(&db, 0)?.unwrap();
        let evidence = fixture_evidence(&work, B)?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "study" | "attempts" | "study_work",
                ..
            }
            | AuthAction::Update {
                table_name: "study" | "attempts" | "study_work",
                ..
            }
            | AuthAction::Insert {
                table_name: "study" | "attempts" | "study_work",
            }
            | AuthAction::Delete {
                table_name: "study" | "attempts" | "study_work",
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        assert_eq!(
            submit(&mut db, &work, &evidence, test_deadline())?,
            "narrowed"
        );
        Ok(())
    }

    #[test]
    fn retire_removes_due_and_committed_work_but_keeps_the_current_receipt() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("db"))?;
        let id = existing(&db, Some(FEN))?;
        assert!(crate::queue_store::seed_batch(&mut db)?);
        crate::daily_store::prepare_test_day(&mut db, chrono::Utc::now().timestamp())?;
        study_store::issue(&db, Some((&id, "tactic")))?;
        let view = study_store::current(&db)?.unwrap();
        let answer = || AnswerIntentV1 {
            attempt: view.attempt,
            dataset: view.dataset.clone(),
            action: AnswerAction::Reveal,
        };
        let receipt = serde_json::to_value(review::answer(&mut db, answer())?)?;
        assert_eq!(receipt["rating"], "Again");
        let work = next(&db, 0)?.unwrap();
        let evidence = fixture_evidence(&work, "e1e2")?;
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "tactics",
                ..
            } if context.accessor == Some("capture_status_transition") => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        assert_eq!(
            submit(&mut db, &work, &evidence, test_deadline())?,
            "best_outside_candidates"
        );
        assert!(catalog::tactics(&db, "")?.is_empty());
        assert!(!crate::queue_store::can_repeat(&db, &id)?);
        assert_eq!(db.query_row(
            "SELECT active,(SELECT count(*) FROM queue_issued),(SELECT count(*) FROM queue_pending) FROM prepared_queue WHERE card_id=?1",
            [&id], |r| Ok((r.get::<_,u8>(0)?,r.get::<_,u8>(1)?,r.get::<_,u8>(2)?)))?, (0,0,0));
        assert_eq!(
            serde_json::to_value(review::answer(&mut db, answer())?)?,
            receipt
        );
        crate::daily_store::prepare_test_day(&mut db, chrono::Utc::now().timestamp())?;
        // Retirement blocks future issues, but the already accepted reveal still
        // requires its original on-board correction before Next can advance.
        let retained = review::next(&mut db, Next {
            after: Some(view.attempt), dataset: Some(view.dataset.clone()),
        })?.expect("pending correction must survive retirement");
        assert_eq!(retained.attempt, view.attempt);
        review::complete_test_correction(&mut db, &view.dataset, view.attempt)?;
        assert!(
            review::next(
                &mut db,
                Next {
                    after: Some(view.attempt),
                    dataset: Some(view.dataset)
                }
            )?
            .is_none()
        );
        assert_eq!(status(&db)?["removed"], 1);
        Ok(())
    }

    #[test]
    fn retained_pin_is_independent_of_capture_order_and_lesson() -> Result<()> {
        use crate::scanner::{CaptureFinding, LineFinding};
        let fen = "4k3/4n3/8/2RbR3/8/8/8/K3R3 w - - 0 1";
        let text = format!(
            "[White \"Learner\"]\n[Black \"Other\"]\n[Date \"2026.09.01\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. Kb1 1/2-1/2"
        );
        let archived = games::archive_game(chess::parse_pgn(&text, false, 1)?.remove(0)?, "Learner")?;
        let board = chess::position(fen)?;
        let played = "a1b1";
        let capture = CaptureFinding {
            ply: 0, position: chess::position_id(&board), played: played.into(), fen: fen.into(),
            captures: chess::missed_captures(&board, chess::parse_move(&board, played)?),
        };
        let pin = LineFinding {
            ply: 0, position: capture.position.clone(), played: played.into(), fen: fen.into(),
            roots: line_tactics::roots(&board, line_tactics::Family::Pin, test_deadline())?,
        };
        assert!(capture.captures.iter().any(|m| m == "c5d5"));
        assert!(pin.roots.iter().any(|r| r.movement == "c5d5"));
        for retained in [false, true] {
            for (order, recheck, kept) in [
                (&[false, true][..], false, false),
                (&[true, false][..], false, false),
                (&[true][..], true, false),
                (&[true][..], true, true),
            ] {
                let dir = tempfile::tempdir()?;
                let path = dir.path().join("pin.sqlite");
                let mut db = if retained {
                    Database::predecessor(&path, 118)?
                } else {
                    Database::init(&path)?
                };
                let games::Acceptance::Added(game) = games::accept_game(&db, &archived)? else {
                    anyhow::bail!("Expected a new game")
                };
                let check = |db: &Connection| -> Result<()> {
                    let fact: (String, String, String) = db.query_row(
                        "SELECT motif,outcome,solution FROM trend_fact WHERE game=?1 AND ply=0 AND first=1",
                        [&game], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
                    )?;
                    assert_eq!(fact, ("Pin".into(), "missed".into(), "c5d5".into()));
                    assert_eq!(db.query_row("SELECT sum(missed) FROM trend_daily", [], |r| r.get::<_,usize>(0))?, 1);
                    Ok(())
                };
                for &is_capture in order {
                    let tx = db.transaction()?;
                    if is_capture {
                        games::record_capture(&tx, &game, 1, &capture)?;
                    } else {
                        record_line(&tx, "pin", 1, &game, &pin)?;
                    }
                    tx.commit()?;
                    let mut work = next(&db, 0)?.context("retained comparison")?;
                    let mut evidence = fixture_evidence(&work, "c5d5")?;
                    if recheck {
                        // The predecessor rejected two close roots. The accepted
                        // same-piece comparison still needs a causal motif proof.
                        let Evidence::Evaluated { lines, .. } = &mut evidence else { unreachable!() };
                        lines.sort_by_key(|line| match line.first_move.as_str() {
                            "c5d5" => 0, "e5d5" => 1, _ => 2,
                        });
                        lines[0].score = Score::Centipawns { white: 500 };
                        lines[1].score = Score::Centipawns { white: 495 };
                        let predecessor = if kept { "kept" } else { "equivalent" };
                        db.execute("UPDATE capture_qualification SET outcome=?2,evidence=?1",
                            params![serde_json::to_string(&evidence)?, predecessor])?;
                        db.execute("INSERT INTO capture_answer_recheck(game_id,ply) VALUES(?1,0)", [&game])?;
                        db.execute("UPDATE capture_answer_recheck_status SET unresolved=1", [])?;
                        work = next(&db, 0)?.context("retained answer recheck")?;
                    }
                    let result = submit(&mut db, &work, &evidence, test_deadline())?;
                    if kept {
                        assert_eq!(result, "kept");
                        assert!(catalog::tactics(&db, "")?.is_empty());
                    } else if recheck {
                        assert_eq!(result, "published");
                    } else if !is_capture {
                        assert_eq!(result, "kept");
                    }
                    if !retained {
                        check(&db)?;
                    }
                }
                if retained {
                    drop(db);
                    Database::migrate_games(&path)?;
                    check(&Database::open(&path)?)?;
                }
            }
        }
        Ok(())
    }
