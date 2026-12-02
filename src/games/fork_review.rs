//! Games archive review. Read detector moves and the qualification owner's
//! verified move. Review never schedules detector, engine, or Study work.
use anyhow::{Result, ensure};
use rusqlite::{Connection, params};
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

// Group the displayed candidate moves before counting games. The stats and
// page each use the same filters in one SQLite snapshot. No replay is hydrated.
const MATCHES: &str = "
 WITH candidates AS (
   SELECT g.id, f.ply, substr(g.white,1,128) AS white, substr(g.black,1,128) AS black,
     substr(g.played_on,1,32) AS played_on, root.value ->> '$.piece' AS piece,
     root.value ->> '$.movement' AS movement,
     coalesce(f.verified_move = (root.value ->> '$.movement'),0) AS verified,
     d.learner_rating, d.time_control, coalesce(d.time_class,'unknown') AS time_class,
     coalesce(d.source,'unknown') AS source,
     CASE WHEN g.source_url GLOB 'https://lichess.org/*' THEN 'lichess'
          WHEN g.source_url GLOB 'https://www.chess.com/*' OR g.source_url GLOB 'https://chess.com/*' THEN 'chesscom'
          ELSE 'unknown' END AS website
   FROM fork_findings f
   JOIN games g ON g.id=f.game_id
   LEFT JOIN game_import_details d ON d.game_id=g.id
   JOIN json_each(f.roots) root
   WHERE NOT ?6 OR f.verified_move IS NOT NULL
 ), matches AS (
   SELECT * FROM candidates
   WHERE (?1 IS NULL OR piece=?1) AND (?2 IS NULL OR source=?2)
     AND (?3 IS NULL OR website=?3)
     AND (?4 IS NULL OR (?4=4000 AND learner_rating IS NULL)
       OR learner_rating BETWEEN ?4 AND ?4+199)
     AND (?5 IS NULL OR time_class=?5) AND (NOT ?6 OR verified)
 ) ";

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
    let filters = (
        &piece,
        &source,
        &website,
        filter.rating,
        &time_class,
        filter.verified,
    );
    let snapshot = db.transaction()?;
    ensure!(
        crate::db::dataset(&snapshot)? == filter.dataset,
        super::DatasetChanged
    );
    let (moves, games, verified) = snapshot.query_row(
        &format!(
            "{MATCHES} SELECT count(*),count(DISTINCT id),coalesce(sum(verified),0) FROM matches"
        ),
        filters,
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let offset = filter.page * PAGE_SIZE;
    let rows = if offset < moves {
        let mut statement = snapshot.prepare(&format!(
            "{MATCHES} SELECT * FROM matches ORDER BY played_on DESC,id,ply,movement
             LIMIT {PAGE_SIZE} OFFSET ?7"
        ))?;
        let mut cursor = statement.query(params![
            piece,
            source,
            website,
            filter.rating,
            time_class,
            filter.verified,
            offset
        ])?;
        let mut rows = Vec::new();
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
        rows
    } else {
        Vec::new()
    };
    snapshot.commit()?;
    Ok(Page {
        moves,
        games,
        verified,
        next: (offset + PAGE_SIZE < moves).then_some(filter.page + 1),
        rows,
    })
}
