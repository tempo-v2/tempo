#[test]
fn captured_game_practice_keeps_recall_until_study_confirmation() -> Result<()> {
    use crate::{capture_recall, catalog, review};
    use crate::study::GamePuzzleStudyEffect;
    let directory = tempfile::tempdir()?;
    let mut db = crate::Database::init(&directory.path().join("shared-capture.sqlite3"))?;
    let dataset = crate::db::dataset(&db)?;
    let now = chrono::Utc::now().timestamp();
    let day = crate::learning::day_at(now)?;
    let start_day = crate::daily_store::game_puzzle_start(&day)?;
    let played_day = day.parse::<chrono::NaiveDate>()?.pred_opt().unwrap();
    let proof = chess::mates::prove(&chess::position(MATE_FEN)?, Instant::now() + Duration::from_secs(2))?.unwrap();
    let moves = proof.routes[0].clone();
    let branch = Branch { moves: moves.clone(), endings: Vec::new(), checkmate_finish: true };
    let legacy = PublishedExercise::from_source("legacy-game", "shared", "v1".into(), Route {
        fen: MATE_FEN.into(), moves: moves.clone(),
    })?.with_branches(vec![branch.clone()])?;
    let tx = db.transaction()?;
    let card = catalog::apply_tactic(&tx, &catalog::prepare_tactic(catalog::TacticInput {
        name:"Shared",route:legacy.route(),answers:&moves,source:Some(("shared",7,&moves[0])),
    })?)?;
    full_line_store::bind_existing_card(&tx, &legacy, &card)?;
    tx.execute("UPDATE cards SET tactic_captured=1 WHERE id=?1", [&card])?;
    publish(&tx,"shared",7,Some(played_day),PuzzleTheme::MateInOne,&moves[0],MATE_FEN,vec![branch],false)?;
    let (puzzle,version): (String,String) = tx.query_row(
        "SELECT puzzle,version FROM game_puzzle_collection WHERE game='shared' AND ply=7", [],
        |r| Ok((r.get(0)?,r.get(1)?)),
    )?;
    assert!(prepare_study(&tx,&start_day,&day)?);
    assert_eq!(study_binding(&tx,&puzzle)?.unwrap().card,card);
    capture_recall::create_confirmation(&tx,&card,"v1",0,3)?;
    let original = capture_recall::get(&tx,&card)?.unwrap();
    tx.commit()?;
    while !crate::queue_store::seed_batch(&mut db)? {}
    crate::queue_store::sync_capture_recall(&db,&original,true)?;
    let launch = |db: &mut Connection, n: usize| start(db,Start {
        dataset:dataset.clone(),puzzle:puzzle.clone(),revision:version.clone(),
        request:format!("00000000-0000-0000-0000-{n:012}"),practice:true,
    });
    let old = launch(&mut db,1)?;
    let good = launch(&mut db,2)?;
    let action = |play, played| crate::full_line::Move { dataset:dataset.clone(), play,step:0,played };
    let surface = || review::FullLineSurface::Tactics { first_card:crate::lichess_play::first_card };
    let good_reply = review::move_full_line_at(&mut db,action(good.play,Some(moves[0].clone())),surface(),now)?;
    assert!(matches!(good_reply.view.result.unwrap().game_study,Some(GamePuzzleStudyEffect::Unavailable)));
    assert_eq!(capture_recall::get(&db,&card)?.unwrap().generation,original.generation);
    assert!(crate::db::prior_review(&db,&card)?.is_none());
    let current = launch(&mut db,3)?;
    let first = review::move_full_line_at(&mut db,action(current.play,None),surface(),now)?;
    assert!(matches!(first.view.result.unwrap().game_study,Some(GamePuzzleStudyEffect::Unavailable)));
    let newer = capture_recall::get(&db,&card)?.unwrap();
    assert_ne!(newer.generation,original.generation);
    review::move_full_line_at(&mut db,action(current.play,None),surface(),now)?;
    assert_eq!(capture_recall::get(&db,&card)?.unwrap().generation,newer.generation);
    review::move_full_line_at(&mut db,action(old.play,None),surface(),now)?;
    assert_eq!(capture_recall::get(&db,&card)?.unwrap().generation,newer.generation);
    assert!(crate::db::prior_review(&db,&card)?.is_none());
    Ok(())
}
