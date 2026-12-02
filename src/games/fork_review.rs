//! Games archive review. Read detector moves and the qualification owner's
//! verified move. Review never schedules detector, engine, or Study work.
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
    verified: bool,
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
    verified: bool,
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
    verified: u32,
    next: Option<u32>,
    rows: Vec<Finding>,
}

const PAGE_SIZE: u32 = 25;

const WEBSITE: &str = "CASE
    WHEN substr(g.source_url,1,22) GLOB 'https://lichess.org/*' THEN 'lichess'
    WHEN substr(g.source_url,1,22) GLOB 'https://www.chess.com/*'
      OR substr(g.source_url,1,22) GLOB 'https://chess.com/*' THEN 'chesscom'
    ELSE 'unknown' END";

const ROOT_FILTER: &str = "
    (NOT :verified OR f.verified_move IS NOT NULL)
    AND (:piece IS NULL OR root.value ->> '$.piece' = :piece)
    AND (NOT :verified OR f.verified_move = (root.value ->> '$.movement'))";

fn tally_sql() -> String {
    // Group in the compact findings index. Join each matching game once and
    // sort only the game totals. Deep pages use the same work as page one.
    format!(
        "WITH totals AS (
            SELECT f.game_id, count(*) AS moves,
                coalesce(sum(f.verified_move = (root.value ->> '$.movement')),0) AS verified
            FROM fork_findings f INDEXED BY fork_review_findings
            CROSS JOIN json_each(f.roots) root
            WHERE {ROOT_FILTER}
            GROUP BY f.game_id
        )
        SELECT totals.game_id,totals.moves,totals.verified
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
            SELECT f.ply,root.value ->> '$.piece' AS piece,root.value ->> '$.movement' AS movement,
                coalesce(f.verified_move = (root.value ->> '$.movement'),0) AS verified
            FROM fork_findings f INDEXED BY fork_review_findings
            CROSS JOIN json_each(f.roots) root
            WHERE f.game_id=:game AND {ROOT_FILTER}
            ORDER BY f.ply,movement
            LIMIT :limit OFFSET :skip
        )
        SELECT g.id,page.ply,substr(g.white,1,128),substr(g.black,1,128),
            substr(g.played_on,1,32),page.piece,page.movement,page.verified,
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

pub(crate) fn browse(db: &mut Connection, filter: Filter) -> Result<Page> {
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
    let snapshot = db.transaction()?;
    ensure!(
        crate::db::dataset(&snapshot)? == filter.dataset,
        super::DatasetChanged
    );
    let offset = filter.page * PAGE_SIZE;
    let page_end = offset + PAGE_SIZE;
    let mut moves = 0;
    let mut games = 0;
    let mut verified = 0;
    let mut slices = Vec::new();
    {
        let mut statement = snapshot.prepare(&tally_sql())?;
        let mut cursor = statement.query(named_params! {
            ":piece": piece,
            ":source": source,
            ":website": website,
            ":rating": filter.rating,
            ":time_class": time_class,
            ":verified": filter.verified,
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
            verified += row.get::<_, u32>(2)?;
        }
    }
    let mut rows = Vec::new();
    if !slices.is_empty() {
        let mut statement = snapshot.prepare(&page_sql())?;
        for (id, limit, skip) in slices {
            let mut cursor = statement.query(named_params! {
                ":piece": piece,
                ":verified": filter.verified,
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
                    verified: row.get(7)?,
                    learner_rating: row.get(8)?,
                    time_control: row.get(9)?,
                    time_class: row.get(10)?,
                    source: row.get(11)?,
                    website: row.get(12)?,
                });
            }
        }
    }
    snapshot.commit()?;
    Ok(Page {
        moves,
        games,
        verified,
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
                   '[{"movement":"h1h8","piece":"rook","targets":["b8","h6"]},{"movement":"a1b3","piece":"knight","targets":["a5","d4"]}]',
                   CASE WHEN ply=0 THEN 'a1b3' END
            FROM games CROSS JOIN plies;
            "#,
        )?;
        drop(db);
        let mut db = Database::read(&path)?;
        let dataset = crate::db::dataset(&db)?;
        for (filters, totals, first, last) in [
            (
                serde_json::json!({"dataset":dataset,"page":2001}),
                (56_000, 7_000, 7_000),
                ("game-05643", 0, "h1h8"),
                ("game-05733", 0, "h1h8"),
            ),
            (
                serde_json::json!({"dataset":dataset,"piece":"knight","source":"pgn",
                "website":"lichess","time":"rapid","rating":1200,"page":501}),
                (14_000, 3_500, 3_500),
                ("game-02942", 2, "a1b3"),
                ("game-03122", 2, "a1b3"),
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
            assert_eq!((page.moves, page.games, page.verified), totals);
            for (row, expected) in [(&page.rows[0], first), (page.rows.last().unwrap(), last)] {
                assert_eq!((row.id.as_str(), row.ply, row.movement.as_str()), expected);
            }
            assert_eq!(page.rows.len(), PAGE_SIZE as usize);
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
