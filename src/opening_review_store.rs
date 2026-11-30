//! Prepared opening review and display facts, published with the daily due head.
use crate::{
    chess,
    opening_review_plan::{self as plan, Projection, Reply, Route},
};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior::Immediate};
use std::collections::{HashMap, VecDeque};

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(untagged)]
enum Exposure {
    Exact {
        card: String,
        availability: i64,
        movement: String,
    },
    Predecessor(String),
}

impl Exposure {
    fn card(&self) -> &str {
        match self {
            Self::Exact { card, .. } | Self::Predecessor(card) => card,
        }
    }
}

#[derive(Default)]
pub struct Draft {
    projections: Vec<Projection>,
    setups: Vec<(String, i64, Vec<Exposure>)>,
}

const CAPTURE_BYTES: usize = 32 * 1024 * 1024;
const SETUP_PLIES: usize = 24;
pub const ALGORITHM: i64 = 3;
pub const DIRECT_WHILE_PREPARING: i64 = 0;

#[derive(Debug)]
pub struct ProjectionCapacity;

impl std::fmt::Display for ProjectionCapacity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Opening route preparation exceeds its 32 MiB limit")
    }
}
impl std::error::Error for ProjectionCapacity {}

pub fn capture(
    db: &Connection,
    due_bytes: usize,
    expired: impl Fn() -> bool,
) -> Result<Preparation> {
    let mut bytes = due_bytes;
    let mut routes = Vec::new();
    let mut stmt = db.prepare(
        "SELECT o.repertoire_id,o.line_key,o.color,o.start_at,a.route,coalesce(v.revision,0)
         FROM authored_openings a JOIN openings o ON o.id=a.id
         LEFT JOIN opening_line_revision v ON v.repertoire=o.repertoire_id
         ORDER BY o.repertoire_id,o.line_key",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let encoded: String = row.get(4)?;
        let repertoire: String = row.get(0)?;
        let key: String = row.get(1)?;
        bytes += encoded.len() + repertoire.len() + key.len() + std::mem::size_of::<Route>();
        anyhow::ensure!(!expired(), plan::Expired);
        anyhow::ensure!(bytes <= CAPTURE_BYTES, ProjectionCapacity);
        let Ok(route) = serde_json::from_str(&encoded) else {
            continue;
        };
        routes.push(Route {
            revision: row.get(5)?,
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
                p.schedule_version,c.color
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
        let color: String = row.get(7)?;
        bytes += repertoire.len()
            + position.len()
            + card.len()
            + answers.len()
            + prefix.as_ref().map_or(0, String::len)
            + std::mem::size_of::<Reply>();
        anyhow::ensure!(!expired(), plan::Expired);
        anyhow::ensure!(bytes <= CAPTURE_BYTES, ProjectionCapacity);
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
            },
        );
    }

    Ok(Preparation {
        routes: routes.into(),
        replies,
        prefixes: prefixes.into(),
        ..Preparation::default()
    })
}

type Prefix = (String, String, String, i64, String);

#[derive(Default)]
pub struct Preparation {
    routes: VecDeque<Route>,
    replies: plan::Replies,
    prefixes: VecDeque<Prefix>,
    projections: Vec<Projection>,
    projection_bytes: usize,
    setups: Vec<(String, i64, Vec<Exposure>)>,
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
            let Ok(projection) = plan::compile(route, &self.replies) else {
                continue;
            };
            if projection.positions.is_empty() {
                continue;
            }
            self.projection_bytes += projection.root_position.len() + projection.moves.len();
            self.projection_bytes += projection
                .positions
                .iter()
                .map(|occurrence| {
                    let step = &occurrence.fact.step;
                    std::mem::size_of::<plan::Occurrence>()
                        + occurrence.fact.identity.len()
                        + step.fen.len()
                        + step.card.len()
                        + step.answers.iter().map(String::len).sum::<usize>()
                        + 24
                })
                .sum::<usize>();
            anyhow::ensure!(self.projection_bytes <= CAPTURE_BYTES, ProjectionCapacity);
            self.projections.push(projection);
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
            projections: std::mem::take(&mut self.projections),
            setups: std::mem::take(&mut self.setups),
        }))
    }
}

fn setup_proof(
    (card, repertoire, color, availability, prefix): Prefix,
    replies: &plan::Replies,
) -> Option<(String, i64, Vec<Exposure>)> {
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
            seen.push(Exposure::Exact {
                card: reply.card.clone(),
                availability: reply.availability,
                movement: chess::uci(movement),
            });
        }
        Ok(())
    })
    .ok()?;
    Some((card, availability, seen))
}

impl Draft {
    pub fn batches(self) -> Result<Vec<Vec<StageRow>>> {
        let mut rows = Vec::new();
        let mut memberships = HashMap::new();
        for (key, route) in self.projections.into_iter().enumerate() {
            rows.push(StageRow::Route {
                key,
                repertoire: route.repertoire,
                line: route.line,
                color: route.color,
                revision: route.revision,
                arrival: route
                    .arrival
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?,
                root_position: route.root_position,
                moves: route.moves,
                prompts: route.positions.len(),
            });
            for (ordinal, occurrence) in route.positions.into_iter().enumerate() {
                let step = &occurrence.fact.step;
                if occurrence.matches {
                    let (previous, count) =
                        memberships.entry(step.card.clone()).or_insert((None, 0));
                    if *count < plan::ROUTES && *previous != Some(key) {
                        *previous = Some(key);
                        *count += 1;
                        rows.push(StageRow::Anchor(step.card.clone(), key));
                    }
                }
                rows.push(StageRow::Position(
                    key,
                    ordinal,
                    occurrence.card,
                    step.availability,
                    step.schedule,
                    occurrence.matches,
                    occurrence.teaches,
                    serde_json::to_string(&occurrence.fact)?,
                ));
            }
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
    Route {
        key: usize,
        repertoire: String,
        line: String,
        color: String,
        revision: i64,
        arrival: Option<String>,
        root_position: String,
        moves: Vec<u8>,
        prompts: usize,
    },
    Position(usize, usize, Option<String>, i64, i64, bool, bool, String),
    Anchor(String, usize),
    Setup(String, i64, String),
}

pub fn stage(db: &mut Connection, day: &str, generation: i64, rows: &[StageRow]) -> Result<()> {
    let tx = db.transaction_with_behavior(Immediate)?;
    for row in rows {
        match row {
            StageRow::Route {
                key,
                repertoire,
                line,
                color,
                revision,
                arrival,
                root_position,
                moves,
                prompts,
            } => {
                tx.execute(
                    "INSERT INTO opening_root_route
                     (day,generation,route,repertoire,line,color,revision,arrival,root_position,moves,prompts)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                    (
                        day, generation, key, repertoire, line, color, revision, arrival,
                        root_position, moves, prompts,
                    ),
                )?;
            }
            StageRow::Position(
                key,
                ordinal,
                card,
                availability,
                schedule,
                matches,
                teaches,
                fact,
            ) => {
                tx.execute(
                    "INSERT INTO opening_root_step VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                    (
                        day,
                        generation,
                        key,
                        ordinal,
                        card,
                        availability,
                        schedule,
                        matches,
                        teaches,
                        fact,
                    ),
                )?;
            }
            StageRow::Anchor(card, key) => {
                tx.execute(
                    "INSERT INTO opening_root_anchor VALUES(?1,?2,?3,?4)",
                    (day, generation, card, key),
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

pub fn predecessor_exposure(db: &Connection, day: &str, card: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM opening_recall_seen WHERE day=?1 AND card=?2)",
        (day, card),
        |row| row.get(0),
    )?)
}

/// Preserve the predecessor's conservative card-only record where the issued
/// board or older payload did not bind an exact presented movement.
pub fn mark_seen(db: &Connection, day: &str, card: &str) -> Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO opening_recall_seen VALUES (?1,?2)",
        (day, card),
    )?;
    Ok(())
}

pub fn presented(
    db: &Connection,
    day: &str,
    identity: &str,
    availability: i64,
    movement: &str,
) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM opening_root_seen
          WHERE (day,identity,availability,movement)=(?1,?2,?3,?4)) OR EXISTS(
              SELECT 1 FROM opening_direct_seen s CROSS JOIN json_each(s.answers) a
              WHERE (s.day,s.card,s.availability)=(?1,?2,?3) AND a.value=?4)",
        (day, identity, availability, movement),
        |row| row.get(0),
    )?)
}

pub fn mark_direct_result(
    db: &Connection,
    day: &str,
    card: &str,
    availability: Option<i64>,
    answers: &[String],
) -> Result<()> {
    if let Some(availability) = availability {
        db.execute(
            "INSERT OR IGNORE INTO opening_direct_seen VALUES (?1,?2,?3,?4)",
            (day, card, availability, serde_json::to_string(answers)?),
        )?;
        Ok(())
    } else {
        mark_seen(db, day, card)
    }
}

pub fn mark_presented(
    db: &Connection,
    day: &str,
    identity: &str,
    availability: i64,
    movement: &str,
) -> Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO opening_root_seen VALUES (?1,?2,?3,?4)",
        (day, identity, availability, movement),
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
        let targets: Vec<Exposure> = serde_json::from_str(&encoded)?;
        let mut safe = true;
        for target in &targets {
            if target.card() == card || original_owed(db, day, target.card(), now)? {
                safe = false;
                break;
            }
        }
        if safe {
            for target in targets {
                match target {
                    Exposure::Predecessor(card) => mark_seen(db, day, &card)?,
                    Exposure::Exact {
                        card,
                        availability,
                        movement,
                    } => {
                        mark_presented(db, day, &card, availability, &movement)?;
                    }
                }
            }
            route = Some(prefix);
        }
    }
    db.execute(
        "INSERT INTO study_opening_setup(attempt,route,availability,issued_day)
         VALUES (?1,?2,(SELECT availability_version FROM prepared_queue WHERE card_id=?3),?4)",
        (attempt, route, card, day),
    )?;
    Ok(())
}

pub fn prune(db: &Connection, day: &str) -> Result<()> {
    for table in [
        "opening_root_anchor",
        "opening_root_step",
        "opening_root_route",
    ] {
        // Keep the authoritative prepared route of the sole resumable run.
        db.execute(&format!(
            "DELETE FROM {table} WHERE rowid IN (
                SELECT rowid FROM {table} a WHERE a.day<date(?1,'-1 day')
                AND NOT EXISTS(SELECT 1 FROM opening_line_current c JOIN opening_root_run r ON r.run=c.run
                    WHERE r.day=a.day AND r.generation=a.generation AND r.route=a.route)
                UNION ALL
                SELECT rowid FROM {table} a WHERE a.day=?1
                    AND a.generation<(SELECT due_head FROM daily_day WHERE day=?1)
                    AND NOT EXISTS(SELECT 1 FROM opening_line_current c JOIN opening_root_run r ON r.run=c.run
                        WHERE r.day=a.day AND r.generation=a.generation AND r.route=a.route)
                LIMIT 24)"
        ), [day])?;
    }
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
        "opening_root_seen",
        "opening_direct_seen",
    ] {
        db.execute(
            &format!(
                "DELETE FROM {table} WHERE rowid IN (
                SELECT rowid FROM {table} WHERE day<date(?1,'-1 day') LIMIT 16)"
            ),
            [day],
        )?;
    }
    db.execute(
        "DELETE FROM opening_route_completion WHERE (day,repertoire,color,root_position,moves) IN (
            SELECT day,repertoire,color,root_position,moves FROM opening_route_completion
            WHERE day<date(?1,'-1 day') ORDER BY day,repertoire,color,root_position,moves LIMIT 16)",
        [day],
    )?;
    Ok(())
}
