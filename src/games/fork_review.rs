//! Games archive review of qualified fork moves. Review never schedules work.
use super::report_positions::{Address, Report};
use anyhow::{Result, ensure};
use rusqlite::{Connection, named_params};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Filter {
    dataset: String,
    piece: Option<crate::chess::forks::ForkPiece>,
    source: Option<Source>,
    website: Option<Website>,
    rating: Option<u16>,
    time: Option<TimeClass>,
    #[serde(default)]
    page: u32,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Source {
    Pgn,
    Chesscom,
    Lichess,
    Unknown,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Website {
    Chesscom,
    Lichess,
    Unknown,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum TimeClass {
    Bullet,
    Blitz,
    Rapid,
    Classical,
    Unknown,
}

#[derive(Serialize)]
pub(crate) struct Finding {
    id: String,
    ply: usize,
    white: String,
    black: String,
    played_on: Option<String>,
    piece: String,
    movement: String,
    learner_rating: Option<u16>,
    time_control: Option<String>,
    time_class: String,
    source: String,
    website: String,
}

#[derive(Serialize)]
pub(crate) struct Page {
    moves: u32,
    games: u32,
    next: Option<u32>,
    rows: Vec<Finding>,
}

const PAGE_SIZE: u32 = 25;

const WEBSITE: &str = "CASE
    WHEN substr(g.source_url,1,22) GLOB 'https://lichess.org/*' THEN 'lichess'
    WHEN substr(g.source_url,1,22) GLOB 'https://www.chess.com/*'
      OR substr(g.source_url,1,22) GLOB 'https://chess.com/*' THEN 'chesscom'
    ELSE 'unknown' END";

fn tally_sql() -> String {
    // Group in the compact findings index. Join each matching game once and
    // sort only the game totals. Deep pages use the same work as page one.
    format!(
        "WITH totals AS (
            SELECT f.game_id, count(*) AS moves
            FROM game_fork_review f
            WHERE (:piece IS NULL OR f.piece = :piece)
            GROUP BY f.game_id
        )
        SELECT totals.game_id,totals.moves
        FROM totals
        CROSS JOIN games g INDEXED BY fork_review_games ON g.id=totals.game_id
        LEFT JOIN game_import_details d ON d.game_id=g.id
            AND (:source IS NOT NULL OR :rating IS NOT NULL OR :time_class IS NOT NULL)
        WHERE (:source IS NULL OR coalesce(d.source,'unknown')=:source)
          AND (:website IS NULL OR {WEBSITE}=:website)
          AND (:rating IS NULL OR (:rating=4000 AND d.learner_rating IS NULL)
               OR d.learner_rating BETWEEN :rating AND :rating+199)
          AND (:time_class IS NULL OR coalesce(d.time_class,'unknown')=:time_class)
        ORDER BY substr(g.played_on,1,32) DESC,totals.game_id"
    )
}

fn page_sql() -> String {
    // The tally already selected the matching games and the slice within
    // each game. Resolve display fields after limiting that game to its slice.
    format!(
        "WITH page AS MATERIALIZED (
            SELECT f.ply,f.piece,f.movement
            FROM game_fork_review f
            WHERE f.game_id=:game AND (:piece IS NULL OR f.piece = :piece)
            ORDER BY f.ply,movement
            LIMIT :limit OFFSET :skip
        )
        SELECT g.id,page.ply,substr(g.white,1,128),substr(g.black,1,128),
            substr(g.played_on,1,32),page.piece,page.movement,
            d.learner_rating,d.time_control,coalesce(d.time_class,'unknown'),
            coalesce(d.source,'unknown'),{WEBSITE}
        FROM page
        JOIN games g ON g.id=:game
        LEFT JOIN game_import_details d ON d.game_id=g.id
        ORDER BY page.ply,page.movement"
    )
}

fn key<T: Serialize>(value: Option<T>) -> Result<Option<String>> {
    value
        .map(|value| Ok(serde_json::to_value(value)?.as_str().unwrap().to_owned()))
        .transpose()
}

impl Report for Page {
    fn addresses(&self) -> impl Iterator<Item = Address<'_>> {
        self.rows.iter().map(|row| Address::root(&row.id, row.ply))
    }
}

pub(crate) fn browse(snapshot: &Connection, filter: Filter) -> Result<Page> {
    ensure!(filter.page <= 10_000, "Fork review page is out of range");
    ensure!(
        filter
            .rating
            .is_none_or(|rating| rating <= 4000 && rating % 200 == 0),
        "Invalid rating band"
    );
    let piece = key(filter.piece)?;
    let source = key(filter.source)?;
    let website = key(filter.website)?;
    let time_class = key(filter.time)?;
    ensure!(
        crate::db::dataset(snapshot)? == filter.dataset,
        super::DatasetChanged
    );
    let offset = filter.page * PAGE_SIZE;
    let page_end = offset + PAGE_SIZE;
    let mut moves = 0;
    let mut games = 0;
    let mut slices = Vec::new();
    {
        let mut statement = snapshot.prepare(&tally_sql())?;
        let mut cursor = statement.query(named_params! {
            ":piece": piece,
            ":source": source,
            ":website": website,
            ":rating": filter.rating,
            ":time_class": time_class,
        })?;
        while let Some(row) = cursor.next()? {
            let game_moves: u32 = row.get(1)?;
            let start = offset.max(moves);
            let end = page_end.min(moves + game_moves);
            if start < end {
                slices.push((row.get::<_, String>(0)?, end - start, start - moves));
            }
            moves += game_moves;
            games += 1;
        }
    }
    let mut rows = Vec::new();
    if !slices.is_empty() {
        let mut statement = snapshot.prepare(&page_sql())?;
        for (id, limit, skip) in slices {
            let mut cursor = statement.query(named_params! {
                ":piece": piece,
                ":game": id,
                ":limit": limit,
                ":skip": skip,
            })?;
            while let Some(row) = cursor.next()? {
                rows.push(Finding {
                    id: row.get(0)?,
                    ply: row.get(1)?,
                    white: row.get(2)?,
                    black: row.get(3)?,
                    played_on: row.get(4)?,
                    piece: row.get(5)?,
                    movement: row.get(6)?,
                    learner_rating: row.get(7)?,
                    time_control: row.get(8)?,
                    time_class: row.get(9)?,
                    source: row.get(10)?,
                    website: row.get(11)?,
                });
            }
        }
    }
    Ok(Page {
        moves,
        games,
        next: (page_end < moves).then_some(filter.page + 1),
        rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Database, optional_read};
    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    };

    #[tokio::test]
    async fn http_fork_review_reads_games_facts_without_tactics_storage() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("archive.sqlite3");
        let mut db = Database::init(&path)?;
        db.execute_batch(
            "INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome)
             VALUES ('game','w','b','white',zeroblob(8),'fixture','*');",
        )?;
        let dataset = crate::db::dataset(&db)?;
        {
            let tx = db.transaction()?;
            crate::games::publish_fork_review(
                &tx, "game", 0, crate::chess::forks::ForkPiece::Knight, "a1b3",
            )?;
            tx.commit()?;
        }
        db.execute_batch("ALTER TABLE fork_findings RENAME TO unavailable_tactics_findings;")?;
        let writer = crate::writer::Writer::start(db, None)?;
        let app = Arc::new(crate::application::Runtime::new(path, writer, None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let router = crate::router(directory.path(), address.port(), app);
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(2)).build()?;
        let result = client.get(format!("http://{address}/api/games/forks"))
            .query(&[("dataset", dataset.as_str()), ("piece", "knight")])
            .send().await;
        server.abort();
        let _ = server.await;
        let response: serde_json::Value = result?.error_for_status()?.json().await?;
        assert_eq!(response["moves"], 1);
        assert_eq!(response["games"], 1);
        assert_eq!(response["rows"][0]["movement"], "a1b3");
        assert_eq!(response["rows"][0]["piece"], "knight");
        Ok(())
    }

    #[test]
    fn browse_keeps_exact_counts_and_deep_pages_under_the_reader_step_budget() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("archive.sqlite3");
        let db = Database::init(&path)?;
        db.execute_batch(
            r#"
            WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < 7000)
            INSERT INTO games(id,white,black,learner_color,game_ir,source_url,played_on,occurrence,outcome)
            SELECT printf('game-%05d',i),'w','b','white',zeroblob(2213),
                   CASE WHEN i%2=0 THEN 'https://lichess.org/example' END,
                   printf('2026.11.%02d',i%30+1),'fixture','*'
            FROM n;

            INSERT INTO game_import_details(game_id,source,learner_rating,time_class,time_control)
            SELECT id,'pgn',1200,'rapid','600+5' FROM games WHERE ordinal%2=0;

            WITH plies(ply) AS (VALUES(0),(2),(4),(6))
            INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots,verified_move)
            SELECT id,ply,1,'position','a1a2','sealed',
                   CASE WHEN ply=0
                        THEN '[{"movement":"h1h8","piece":"rook","targets":["b8","h6"]},{"movement":"a1b3","piece":"knight","targets":["a5","d4"]}]'
                        ELSE 'poisoned pending roots' END,
                   CASE WHEN ply=0 THEN 'a1b3' END
            FROM games CROSS JOIN plies;

            INSERT INTO game_fork_review(game_id,ply,piece,movement)
            SELECT id,0,'knight','a1b3' FROM games;
            "#,
        )?;
        drop(db);
        let mut db = Database::read(&path)?;
        let dataset = crate::db::dataset(&db)?;
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name: "fork_findings" | "fork_payoff_recheck" | "json_each", .. } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        for (filters, totals, first, last) in [
            (
                serde_json::json!({"dataset":dataset,"page":201}),
                (7_000, 7_000),
                "game-03908",
                "game-04628",
            ),
            (
                serde_json::json!({"dataset":dataset,"piece":"knight","source":"pgn",
                "website":"lichess","time":"rapid","rating":1200,"page":101}),
                (3_500, 3_500),
                "game-05828",
                "game-06548",
            ),
        ] {
            let steps = Arc::new(AtomicU32::new(0));
            let counter = steps.clone();
            db.progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, Ordering::Relaxed) + 1 >= optional_read::VM_BUDGET
                }),
            );
            let page = browse(&mut db, serde_json::from_value(filters)?)?;
            assert_eq!((page.moves, page.games), totals);
            assert!(
                page.rows
                    .iter()
                    .all(|row| row.ply == 0 && row.movement == "a1b3")
            );
            assert_eq!(page.rows.len(), PAGE_SIZE as usize);
            assert_eq!(page.rows.first().map(|row| row.id.as_str()), Some(first));
            assert_eq!(page.rows.last().map(|row| row.id.as_str()), Some(last));
            assert!(page.next.is_some());
            assert!(page.rows.windows(2).all(|pair| {
                let [a, b] = pair else { unreachable!() };
                a.played_on > b.played_on
                    || a.played_on == b.played_on
                        && (&a.id, a.ply, &a.movement) < (&b.id, b.ply, &b.movement)
            }));
            assert!(steps.load(Ordering::Relaxed) < optional_read::VM_BUDGET);
        }
        assert_eq!(db.total_changes(), 0);
        Ok(())
    }
}
