//! Prepared opening review and display facts, published with the daily due head.
use crate::{
    chess,
    opening_review_plan::{self as plan, Reply, Route, Segment},
};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior::Immediate};
use std::collections::{HashSet, VecDeque};

#[derive(Default)]
pub struct Draft {
    segments: Vec<(String, Segment)>,
    setups: Vec<(String, i64, Vec<String>)>,
}

const CAPTURE_BYTES: usize = 32 * 1024 * 1024;
const SETUP_PLIES: usize = 24;
pub const ALGORITHM: i64 = 1;
pub const DIRECT_WHILE_PREPARING: i64 = 0;

pub fn capture(
    db: &Connection,
    day: &str,
    opening_due: Vec<String>,
    due_bytes: usize,
    expired: impl Fn() -> bool,
) -> Result<Preparation> {
    let mut bytes = due_bytes;
    let mut routes = Vec::new();
    let mut stmt = db.prepare(
        "SELECT o.repertoire_id,o.line_key,o.color,o.start_at,a.route
         FROM authored_openings a JOIN openings o ON o.id=a.id
         ORDER BY o.repertoire_id,o.line_key",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let encoded: String = row.get(4)?;
        let repertoire: String = row.get(0)?;
        let key: String = row.get(1)?;
        bytes += encoded.len() + repertoire.len() + key.len() + std::mem::size_of::<Route>();
        anyhow::ensure!(!expired(), plan::Expired);
        if bytes > CAPTURE_BYTES {
            return Ok(Preparation::default());
        }
        let Ok(route) = serde_json::from_str(&encoded) else {
            continue;
        };
        routes.push(Route {
            repertoire,
            key,
            color: row.get(2)?,
            start_at: row.get(3)?,
            route,
        });
    }
    let mut replies = plan::Replies::new();
    let mut prefixes = Vec::new();
    let mut stmt = db.prepare(
        "SELECT c.repertoire_id,c.position_id,c.id,c.answers,c.context,p.availability_version,
                p.schedule_version,p.due_at IS NOT NULL,p.reserved,c.color,
                EXISTS(SELECT 1 FROM opening_due_deck WHERE card=c.id AND purpose='original')
         FROM active_cards c JOIN prepared_queue p ON p.card_id=c.id
         WHERE c.kind='opening' ORDER BY c.id",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let repertoire: String = row.get(0)?;
        let position: String = row.get(1)?;
        let card: String = row.get(2)?;
        let answers: String = row.get(3)?;
        let prefix: Option<String> = row.get(4)?;
        let availability: i64 = row.get(5)?;
        let color: String = row.get(9)?;
        bytes += repertoire.len()
            + position.len()
            + card.len()
            + answers.len()
            + prefix.as_ref().map_or(0, String::len)
            + std::mem::size_of::<Reply>();
        anyhow::ensure!(!expired(), plan::Expired);
        if bytes > CAPTURE_BYTES {
            return Ok(Preparation::default());
        }
        if let Some(prefix) = prefix {
            prefixes.push((
                card.clone(),
                repertoire.clone(),
                color,
                availability,
                prefix,
            ));
        }
        let Ok(answers) = serde_json::from_str(&answers) else {
            continue;
        };
        replies.insert(
            (repertoire, position),
            Reply {
                card,
                answers,
                availability,
                schedule: row.get(6)?,
                introduced: row.get(7)?,
                committed: row.get(8)?,
                blocks_setup: row.get(10)?,
            },
        );
    }

    let mut stmt = db.prepare(
        "SELECT s.card FROM opening_review_singleton s
         JOIN prepared_queue p ON p.card_id=s.card AND p.schedule_version=s.schedule
         WHERE s.day=?1",
    )?;
    let mut singleton = HashSet::new();
    let mut rows = stmt.query([day])?;
    while let Some(row) = rows.next()? {
        let card: String = row.get(0)?;
        bytes += card.len() + std::mem::size_of::<String>();
        anyhow::ensure!(!expired(), plan::Expired);
        if bytes > CAPTURE_BYTES {
            return Ok(Preparation::default());
        }
        singleton.insert(card);
    }
    Ok(Preparation {
        routes: routes.into(),
        replies,
        prefixes: prefixes.into(),
        grouping: plan::Grouping::new(opening_due, singleton),
        ..Preparation::default()
    })
}

type Prefix = (String, String, String, i64, String);

#[derive(Default)]
pub struct Preparation {
    routes: VecDeque<Route>,
    replies: plan::Replies,
    prefixes: VecDeque<Prefix>,
    grouping: plan::Grouping,
    projection_bytes: usize,
    setups: Vec<(String, i64, Vec<String>)>,
}

impl Preparation {
    /// A slice stops between complete authored routes, anchor choices or setup
    /// proofs. All cursors stay on the original coherent captured input.
    pub fn advance(&mut self, expired: impl Fn() -> bool) -> Result<Option<Draft>> {
        while !self.routes.is_empty() {
            if expired() {
                return Ok(None);
            }
            let route = self.routes.pop_front().unwrap();
            let segments = plan::compile(&[route], &self.replies, || false)?;
            for segment in segments {
                self.projection_bytes += segment
                    .steps
                    .iter()
                    .map(|step| {
                        std::mem::size_of::<plan::Step>()
                            + step.fen.len()
                            + step.card.len()
                            + step.answers.iter().map(String::len).sum::<usize>()
                            + 24
                    })
                    .sum::<usize>();
                if self.projection_bytes > CAPTURE_BYTES {
                    self.routes.clear();
                    break;
                }
                self.grouping.add(segment);
            }
        }
        if !self.grouping.advance(&expired) {
            return Ok(None);
        }
        while !self.prefixes.is_empty() {
            if expired() {
                return Ok(None);
            }
            let prefix = self.prefixes.pop_front().unwrap();
            if let Some(setup) = setup_proof(prefix, &self.replies) {
                self.setups.push(setup);
            }
        }
        Ok(Some(Draft {
            segments: std::mem::take(&mut self.grouping).finish(),
            setups: std::mem::take(&mut self.setups),
        }))
    }
}

fn setup_proof(
    (card, repertoire, color, availability, prefix): Prefix,
    replies: &plan::Replies,
) -> Option<(String, i64, Vec<String>)> {
    use pgn_reader::shakmaty::Position;
    let prefix = serde_json::from_str::<chess::Route>(&prefix).ok()?;
    if prefix.moves.len() > SETUP_PLIES {
        return None;
    }
    let mut seen = Vec::new();
    chess::visit_route(&prefix, |_, board, movement| {
        if chess::color_name(board.turn()) == color
            && let Some(reply) = replies.get(&(repertoire.clone(), chess::position_id(board)))
            && reply.answers.contains(&chess::uci(movement))
        {
            seen.push(reply.card.clone());
        }
        Ok(())
    })
    .ok()?;
    Some((card, availability, seen))
}

impl Draft {
    pub fn batches(self) -> Result<Vec<Vec<StageRow>>> {
        let mut rows = Vec::new();
        for (anchor, segment) in self.segments {
            rows.push(StageRow::Segment(anchor, serde_json::to_string(&segment)?));
        }
        for (card, version, setup) in self.setups {
            rows.push(StageRow::Setup(
                card,
                version,
                serde_json::to_string(&setup)?,
            ));
        }
        let mut batches = Vec::new();
        let mut rows = rows.into_iter();
        loop {
            let batch: Vec<_> = rows.by_ref().take(64).collect();
            if batch.is_empty() {
                break;
            }
            batches.push(batch);
        }
        // Only row values are handed over to the writer. The caller owns the
        // shared day/generation fence for both due rows and these projections.
        Ok(batches)
    }
}

#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub enum StageRow {
    Segment(String, String),
    Setup(String, i64, String),
}

pub fn stage(db: &mut Connection, day: &str, generation: i64, rows: &[StageRow]) -> Result<()> {
    let tx = db.transaction_with_behavior(Immediate)?;
    for row in rows {
        match row {
            StageRow::Segment(anchor, value) => {
                tx.execute(
                    "INSERT INTO opening_review_plan VALUES (?1,?2,?3,?4)",
                    (day, generation, anchor, value),
                )?;
            }
            StageRow::Setup(card, version, value) => {
                tx.execute(
                    "INSERT INTO opening_review_setup VALUES (?1,?2,?3,?4,?5)",
                    (day, generation, card, version, value),
                )?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

pub fn planned(
    db: &Connection,
    day: &str,
    generation: i64,
    anchor: &str,
) -> Result<Option<Segment>> {
    db.query_row(
        "SELECT segment FROM opening_review_plan WHERE day=?1 AND generation=?2 AND anchor=?3",
        (day, generation, anchor),
        |row| row.get::<_, String>(0),
    )
    .optional()?
    .map(|value| Ok(serde_json::from_str(&value)?))
    .transpose()
}

// The prior schema has no deck purpose. When its frozen due version still
// qualifies, conservatively protect it as an original until it leaves the deck.
pub fn original_owed(db: &Connection, day: &str, card: &str, now: i64) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM daily_due q JOIN daily_day d ON d.day=q.day AND d.due_head=q.generation
            WHERE q.day=?1 AND q.card_id=?2
          ) OR EXISTS(
            SELECT 1 FROM opening_review_claim g JOIN prepared_queue p ON p.card_id=g.card
            WHERE g.card=?2 AND p.active=1 AND p.schedule_version=g.schedule AND p.availability_version=g.availability
          ) OR EXISTS(
              SELECT 1 FROM opening_due_deck x JOIN prepared_queue p ON p.card_id=x.card
              LEFT JOIN daily_day d ON d.day=?1 WHERE x.card=?2
              AND (x.purpose='original' OR (p.due_at<=coalesce(d.cutoff,?3)
                AND p.schedule_version<=coalesce(d.high_water,p.schedule_version)))
            ) OR EXISTS(
              SELECT 1 FROM prepared_queue p LEFT JOIN daily_day d ON d.day=?1
              WHERE p.card_id=?2 AND p.active=1 AND p.reserved=0 AND d.due_head IS NULL
                AND p.due_at<=coalesce(d.cutoff,?3) AND p.schedule_version<=coalesce(d.high_water,p.schedule_version)
                AND p.availability_version<=coalesce(d.high_water,p.availability_version)
            )",
        (day, card, now),
        |row| row.get(0),
    )?)
}

pub fn mark_seen(db: &Connection, day: &str, card: &str) -> Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO opening_recall_seen VALUES (?1,?2)",
        (day, card),
    )?;
    Ok(())
}

pub fn setup(db: &Connection, attempt: i64, card: &str, day: &str, now: i64) -> Result<()> {
    let proof = db
        .query_row(
            "SELECT c.context,s.prefix FROM daily_day d JOIN opening_review_head h
         ON h.day=d.day AND h.generation=d.due_head
         JOIN opening_review_setup s ON s.day=h.day AND s.generation=h.generation
         JOIN prepared_queue p ON p.card_id=s.card AND p.availability_version=s.availability
         JOIN cards c ON c.id=p.card_id
         WHERE d.day=?1 AND s.card=?2 AND h.authoring=(SELECT authoring FROM daily_clock)",
            (day, card),
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    let mut route = None;
    if let Some((prefix, encoded)) = proof {
        let targets: Vec<String> = serde_json::from_str(&encoded)?;
        let mut safe = true;
        for target in &targets {
            if target == card || original_owed(db, day, target, now)? {
                safe = false;
                break;
            }
        }
        if safe {
            for target in targets {
                mark_seen(db, day, &target)?;
            }
            route = Some(prefix);
        }
    }
    db.execute(
        "INSERT INTO study_opening_setup VALUES (?1,?2)",
        (attempt, route),
    )?;
    Ok(())
}

pub fn prune(db: &Connection, day: &str) -> Result<()> {
    for table in ["opening_review_plan", "opening_review_setup"] {
        db.execute(
            &format!(
                "DELETE FROM {table} WHERE rowid IN (
                SELECT rowid FROM {table} WHERE day<date(?1,'-1 day')
                UNION ALL
                SELECT rowid FROM {table} WHERE day=?1
                    AND generation<(SELECT due_head FROM daily_day WHERE day=?1)
                LIMIT 24)"
            ),
            [day],
        )?;
    }
    for table in [
        "opening_review_singleton",
        "opening_review_head",
        "opening_recall_seen",
    ] {
        db.execute(
            &format!(
                "DELETE FROM {table} WHERE rowid IN (
                SELECT rowid FROM {table} WHERE day<date(?1,'-1 day') LIMIT 16)"
            ),
            [day],
        )?;
    }
    Ok(())
}
