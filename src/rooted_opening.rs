//! Addressed access to the authored route prepared by the daily worker.
use crate::{
    chess,
    daily_store::RootScope,
    opening_review_plan::{self as plan, Arrival, Fact, Role, Segment, Step, Work, WorkAt},
    opening_review_store,
};
use anyhow::Result;
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension};

pub struct Prepared {
    pub route: i64,
    pub segment: Segment,
    pub work: Work,
    prompts: usize,
    cursor: usize,
    start_arrival: Option<Arrival>,
}

pub struct Rooted {
    pub cursor: usize,
    pub prompts: usize,
    pub role: Option<Role>,
    pub fact: Fact,
    pub arrival: Option<Arrival>,
    pub final_step: Option<Step>,
    pub full_route: bool,
}

pub fn select(
    db: &Connection,
    scope: &RootScope,
    anchor: &str,
    introduction: bool,
) -> Result<Option<Prepared>> {
    let mut candidates = db.prepare_cached(
        "SELECT r.route,r.repertoire,r.line,r.color,r.prompts
         FROM opening_root_anchor a CROSS JOIN opening_root_route r
          ON (r.day,r.generation,r.route)=(a.day,a.generation,a.route)
         WHERE a.day=?1 AND a.generation=?2 AND a.card=?3
         ORDER BY a.route LIMIT 32",
    )?;
    let mut work = db.prepare_cached(
        "SELECT s.ordinal,s.card,
            q.card_id IS NOT NULL AND s.matches=1 AND p.active=1 AND p.reserved=0
              AND p.schedule_version=q.schedule_version AND p.schedule_version=s.schedule
              AND p.availability_version=s.availability AND g.card IS NULL AND lone.card IS NULL AS eligible,
            q.card_id IS NOT NULL OR g.card IS NOT NULL OR d.card IS NOT NULL AS owed,
            CASE WHEN s.teaches=1 AND p.active=1 AND p.reserved=0 AND p.due_at IS NULL
               AND p.availability_version=s.availability
            THEN CASE WHEN n.waiting=0 THEN '[]'
                 WHEN n.waiting>0 THEN (SELECT json_group_array(j.value) FROM json_each(n.parents) j
                     WHERE NOT EXISTS(SELECT 1 FROM learning l WHERE l.card_id=j.value)) END END
         FROM opening_root_step s
           LEFT JOIN prepared_queue p ON p.card_id=s.card
           LEFT JOIN daily_due q ON (q.day,q.generation,q.card_id)=(?1,?2,s.card)
           LEFT JOIN opening_review_claim g ON g.card=s.card AND g.schedule=p.schedule_version
           LEFT JOIN opening_review_singleton lone
             ON (lone.day,lone.card,lone.schedule)=(?1,s.card,p.schedule_version)
           LEFT JOIN opening_due_deck d ON d.card=s.card
           LEFT JOIN daily_new n ON (n.day,n.generation,n.card_id)=(?1,?4,s.card)
             AND n.committed=0 AND n.availability_version=s.availability
         WHERE (s.day,s.generation,s.route)=(?1,?2,?3) AND s.card IS NOT NULL
         ORDER BY s.ordinal",
    )?;
    let mut best: Option<Prepared> = None;
    let mut rows = candidates.query((&scope.day, scope.generation, anchor))?;
    while let Some(row) = rows.next()? {
        let route: i64 = row.get(0)?;
        let facts = work
            .query_map(
                (&scope.day, scope.generation, route, scope.introductions),
                |r| {
                    let eligible = r.get(2)?;
                    let owed: bool = r.get(3)?;
                    let parents: Option<String> = r.get(4)?;
                    Ok((r.get(0)?, r.get(1)?, eligible, owed, parents))
                },
            )?
            .map(|row| {
                let (ordinal, card, due, owed, parents) = row?;
                Ok(WorkAt {
                    ordinal,
                    card,
                    due,
                    blocks: owed && !due,
                    parents: parents.as_deref().map(serde_json::from_str).transpose()?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        // Queue grants the anchor's original kind. The route can add work,
        // including earlier authored obligations, without changing that grant.
        let anchor_role = if introduction {
            Role::Teach
        } else {
            Role::Scheduled
        };
        let Some(work) = plan::choose(anchor, anchor_role, facts) else {
            continue;
        };
        let rank = |work: &Work| {
            (
                work.targets.len(),
                std::cmp::Reverse(work.through_last_target() - work.targets.len()),
            )
        };
        if best
            .as_ref()
            .is_none_or(|best| rank(&work) > rank(&best.work))
        {
            best = Some(Prepared {
                route,
                segment: Segment {
                    repertoire: row.get(1)?,
                    line: row.get(2)?,
                    color: row.get(3)?,
                    start_at: 0,
                    steps: Vec::new(),
                },
                work,
                prompts: row.get(4)?,
                cursor: 0,
                start_arrival: None,
            });
        }
    }
    if let Some(prepared) = &mut best {
        prepare_branch(db, scope, prepared)?;
    }
    Ok(best)
}

fn prepare_branch(db: &Connection, scope: &RootScope, prepared: &mut Prepared) -> Result<()> {
    let (root_position, moves, arrival): (String, Vec<u8>, Option<String>) = db.query_row(
        "SELECT root_position,moves,arrival FROM opening_root_route
         WHERE (day,generation,route)=(?1,?2,?3)",
        (&scope.day, scope.generation, prepared.route),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    // In byte order, the longest prefix match is at one of the two neighbors.
    let mut shared = 0;
    for sql in [
        "SELECT moves FROM opening_route_completion
         WHERE (day,repertoire,color,root_position)=(?1,?2,?3,?4) AND moves<=?5
         ORDER BY moves DESC LIMIT 1",
        "SELECT moves FROM opening_route_completion
         WHERE (day,repertoire,color,root_position)=(?1,?2,?3,?4) AND moves>?5
         ORDER BY moves LIMIT 1",
    ] {
        let neighbor: Option<Vec<u8>> = db
            .query_row(
                sql,
                (
                    &scope.day,
                    &prepared.segment.repertoire,
                    &prepared.segment.color,
                    &root_position,
                    &moves,
                ),
                |r| r.get(0),
            )
            .optional()?;
        if let Some(neighbor) = neighbor {
            let common = moves
                .as_chunks::<{ plan::MOVE_BYTES }>()
                .0
                .iter()
                .zip(neighbor.as_chunks::<{ plan::MOVE_BYTES }>().0)
                .take_while(|(a, b)| a == b)
                .count();
            shared = shared.max(common);
        }
    }
    let offset = usize::from(arrival.is_some());
    let branch = (shared + 1 - offset) / 2;
    let first_work = *prepared
        .work
        .targets
        .first_key_value()
        .expect("Work includes its anchor")
        .0;
    prepared.cursor = branch.min(first_work);
    // At an opponent branch, animate just the divergent reply. The preceding
    // learner move is already covered and is outside this run's input.
    if shared == 0 {
        prepared.start_arrival = arrival.as_deref().map(serde_json::from_str).transpose()?;
    } else if prepared.cursor > 0 && shared + 1 == 2 * prepared.cursor + offset {
        let encoded: String = db.query_row(
            "SELECT fact FROM opening_root_step WHERE (day,generation,route,ordinal)=(?1,?2,?3,?4)",
            (
                &scope.day,
                scope.generation,
                prepared.route,
                prepared.cursor - 1,
            ),
            |r| r.get(0),
        )?;
        let previous: Fact = serde_json::from_str(&encoded)?;
        let mut board = chess::position(&previous.step.fen)?;
        let played = chess::parse_move(&board, &previous.step.movement)?;
        board.play_unchecked(played);
        prepared.start_arrival = Some(Arrival {
            fen: chess::fen(&board),
            movement: previous
                .step
                .opponent
                .expect("Branch has an opponent reply"),
        });
    }
    Ok(())
}

pub fn insert(db: &Connection, run: i64, scope: &RootScope, prepared: &Prepared) -> Result<Rooted> {
    db.execute(
        "INSERT INTO opening_root_run(run,day,generation,route,prompts,work,cursor,start_arrival,full_route)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,1)",
        (
            run,
            &scope.day,
            scope.generation,
            prepared.route,
            prepared.prompts,
            serde_json::to_string(&prepared.work.targets)?,
            prepared.cursor,
            prepared
                .start_arrival
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
        ),
    )?;
    Ok(load(db, run)?.expect("Inserted opening route"))
}

pub fn load(db: &Connection, run: i64) -> Result<Option<Rooted>> {
    let raw = db.query_row(
        "SELECT r.cursor,r.prompts,r.role,s.fact,
            CASE WHEN r.full_route=1 THEN r.start_arrival WHEN r.cursor=0 THEN a.arrival END,
            CASE WHEN r.cursor+1=r.prompts THEN r.final_step END,
            r.full_route
         FROM opening_root_run r CROSS JOIN opening_root_step s
          ON (s.day,s.generation,s.route,s.ordinal)=(r.day,r.generation,r.route,r.cursor)
         CROSS JOIN opening_root_route a ON (a.day,a.generation,a.route)=(r.day,r.generation,r.route)
         WHERE r.run=?1",
        [run], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<String>>(2)?,
            r.get::<_, String>(3)?, r.get::<_, Option<String>>(4)?, r.get::<_, Option<String>>(5)?,
            r.get::<_, bool>(6)?)),
    ).optional()?;
    raw.map(
        |(cursor, prompts, role, fact, arrival, final_step, full_route)| {
            let mut fact: Fact = serde_json::from_str(&fact)?;
            if cursor + 1 == prompts && !full_route {
                fact.step.opponent = None;
            }
            let final_step = final_step
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?;
            Ok(Rooted {
                cursor,
                prompts,
                role: role
                    .map(|name| serde_json::from_value(serde_json::Value::String(name)))
                    .transpose()?,
                fact,
                arrival: arrival.as_deref().map(serde_json::from_str).transpose()?,
                final_step,
                full_route,
            })
        },
    )
    .transpose()
}

pub fn record_completion(db: &Connection, run: i64, day: &str) -> Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO opening_route_completion(day,repertoire,color,root_position,moves)
         SELECT r.day,a.repertoire,a.color,a.root_position,a.moves
         FROM opening_root_run r CROSS JOIN opening_root_route a
          ON (a.day,a.generation,a.route)=(r.day,r.generation,r.route)
         WHERE r.run=?1 AND r.day=?2 AND r.cursor+1=a.prompts AND r.full_route=1",
        (run, day),
    )?;
    Ok(())
}

pub fn role_name(role: Role) -> &'static str {
    match role {
        Role::Scheduled => "scheduled",
        Role::Teach => "teach",
        Role::Recall => "recall",
        Role::Rehearsal => "rehearsal",
        Role::Replay => "replay",
    }
}

pub fn authoring_current(db: &Connection, run: i64) -> Result<bool> {
    Ok(db.query_row(
        "SELECT a.revision=coalesce(v.revision,0)
         FROM opening_root_run r CROSS JOIN opening_root_route a
          ON (a.day,a.generation,a.route)=(r.day,r.generation,r.route)
         LEFT JOIN opening_line_revision v ON v.repertoire=a.repertoire
         WHERE r.run=?1",
        [run],
        |r| r.get(0),
    )?)
}

pub fn move_to(db: &Connection, run: i64, cursor: usize) -> Result<Rooted> {
    db.execute(
        "UPDATE opening_root_run SET cursor=?2 WHERE run=?1",
        (run, cursor),
    )?;
    Ok(load(db, run)?.expect("Opening route cursor remains within its prepared route"))
}

pub fn persist(db: &Connection, run: i64, rooted: &Rooted, role: Option<Role>) -> Result<()> {
    // Cursor (and the exceptional alternate reply) are updated separately.
    db.execute(
        "UPDATE opening_root_run SET role=?2 WHERE run=?1",
        (run, role.map(role_name)),
    )?;
    debug_assert!(rooted.cursor < rooted.prompts);
    Ok(())
}

pub fn finish_with_alternate(
    db: &Connection,
    run: i64,
    rooted: &mut Rooted,
    movement: &str,
) -> Result<()> {
    let mut step = rooted.fact.step.clone();
    step.movement = movement.to_owned();
    step.answers = vec![movement.to_owned()];
    step.opponent = None;
    rooted.prompts = rooted.cursor + 1;
    rooted.final_step = Some(step);
    db.execute(
        "UPDATE opening_root_run SET prompts=?2,final_step=?3 WHERE run=?1",
        (
            run,
            rooted.prompts,
            serde_json::to_string(&rooted.final_step)?,
        ),
    )?;
    Ok(())
}

pub fn practice(db: &Connection, source: i64, run: i64) -> Result<Rooted> {
    db.execute(
        "INSERT INTO opening_root_run(run,day,generation,route,prompts,work,final_step,full_route,start_arrival)
         SELECT ?2,r.day,r.generation,r.route,r.prompts,'{}',r.final_step,r.full_route,a.arrival
         FROM opening_root_run r CROSS JOIN opening_root_route a
          ON (a.day,a.generation,a.route)=(r.day,r.generation,r.route)
         WHERE r.run=?1",
        (source, run),
    )?;
    Ok(load(db, run)?.expect("Inserted opening practice"))
}

pub fn seen(db: &Connection, fact: &Fact, day: &str) -> Result<bool> {
    let step = &fact.step;
    opening_review_store::presented(db, day, &fact.identity, step.availability, &step.movement)
}
pub fn target(db: &Connection, run: i64, cursor: usize) -> Result<Option<Role>> {
    let name: Option<String> = db.query_row(
        "SELECT json_extract(work,?2) FROM opening_root_run WHERE run=?1",
        (run, format!("$.\"{cursor}\"")),
        |r| r.get(0),
    )?;
    name.map(|name| Ok(serde_json::from_value(serde_json::Value::String(name))?))
        .transpose()
}

pub fn reserve(db: &Connection, run: i64, day: &str, cursor: usize) -> Result<()> {
    let held: usize = db.query_row(
        "SELECT count(*) FROM opening_review_claim WHERE run=?1",
        [run],
        |r| r.get(0),
    )?;
    if held != 0 {
        return Ok(());
    }
    db.execute(
        "INSERT INTO opening_review_claim
         SELECT s.card,r.run,?2,s.schedule,s.availability
         FROM opening_root_run r CROSS JOIN json_each(r.work) j
           CROSS JOIN opening_root_step s ON (s.day,s.generation,s.route,s.ordinal)
             =(r.day,r.generation,r.route,CAST(j.key AS INTEGER))
           CROSS JOIN prepared_queue p ON p.card_id=s.card
           CROSS JOIN daily_day d ON d.day=?2
           CROSS JOIN daily_due q ON (q.day,q.generation,q.card_id)=(d.day,d.due_head,s.card)
         WHERE r.run=?1 AND j.value='scheduled' AND s.ordinal>=?3 AND s.ordinal<r.prompts
           AND p.active=1 AND p.reserved=0 AND p.schedule_version=s.schedule
           AND q.schedule_version=s.schedule AND p.availability_version=s.availability
         ORDER BY s.ordinal LIMIT ?4",
        (run, day, cursor, plan::CLAIMS),
    )?;
    Ok(())
}

pub fn requires_filler_hold(db: &Connection) -> Result<bool> {
    // A committed repeat and its draw are durable while unused filler might
    // otherwise claim work needed by the current route's next window.
    Ok(db.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM opening_line_current c JOIN opening_line_run l ON l.id=c.run
           JOIN opening_root_run r ON r.run=c.run CROSS JOIN json_each(r.work) j
           WHERE l.practice=0 AND l.phase IN ('prompt','accepted','correction')
             AND CAST(j.key AS INTEGER)>r.cursor AND CAST(j.key AS INTEGER)<r.prompts
             AND (j.value='teach' OR NOT EXISTS(
                 SELECT 1 FROM opening_root_step s JOIN opening_review_claim g ON g.card=s.card AND g.run=r.run
                 WHERE (s.day,s.generation,s.route,s.ordinal)=(r.day,r.generation,r.route,CAST(j.key AS INTEGER)))))",
        [],
        |r| r.get(0),
    )?)
}

pub fn show_is_safe(db: &Connection, day: &str, fact: &Fact, now: i64) -> Result<bool> {
    match &fact.guard {
        Some(card) => Ok(!opening_review_store::original_owed(db, day, card, now)?),
        None => Ok(true),
    }
}

pub fn practice_safe(db: &Connection, run: i64, day: &str, now: i64) -> Result<bool> {
    let mut query = db.prepare_cached(
        "SELECT s.card,s.matches,s.availability,p.active,p.availability_version
         FROM opening_root_run r CROSS JOIN opening_root_step s
           ON (s.day,s.generation,s.route)=(r.day,r.generation,r.route)
         LEFT JOIN prepared_queue p ON p.card_id=s.card
         WHERE r.run=?1 AND s.ordinal<r.prompts AND s.card IS NOT NULL",
    )?;
    let mut rows = query.query([run])?;
    while let Some(row) = rows.next()? {
        let card: String = row.get(0)?;
        if row.get::<_, bool>(1)?
            && (!row.get::<_, bool>(3)? || row.get::<_, i64>(2)? != row.get::<_, i64>(4)?)
            || opening_review_store::original_owed(db, day, &card, now)?
        {
            return Ok(false);
        }
    }
    Ok(true)
}
