//! A browser save owns one unpublished catalog generation until the receipt
//! and head switch commit together. Each turn releases the shared writer.
use super::*;
use crate::db::interactive::commands::OpeningSave;
use crate::{daily_store, opening_edges, study_disclosure, writer::Writer};
use rusqlite::OptionalExtension;
use std::{sync::Arc, time::Instant};

pub(crate) struct Publisher(pub(crate) Writer);

struct Batch {
    input: OpeningSave,
    rep: String,
    root: String,
    old: i64,
    new: i64,
    lines: i64,
    replies: i64,
    archived: Vec<String>,
    retired: Vec<String>,
}

enum Step {
    Lines(String),
    Edges(String, usize),
    Replies(String),
    Route(usize),
    Moves(usize, String, usize),
    Cards(usize, String, usize),
    Finish,
    Done(SavedOpening),
}

impl Batch {
    fn begin(db: &mut Connection, input: OpeningSave) -> Result<Result<Self, SavedOpening>> {
        let tx = db.transaction_with_behavior(Immediate)?;
        if let Some(dataset) = &input.dataset {
            ensure!(db::dataset(&tx)? == *dataset, Rejected::OtherDataset);
        }
        if let Some(identity) = &input.identity
            && let Some(saved) = identity.replay(&tx)?
        {
            return Ok(Err(saved));
        }
        let withheld = study_disclosure::withheld_opening_positions(&tx)?;
        check_positions(&input.positions, &withheld)?;
        let dest = destination_for(
            &tx,
            &input.plan,
            input.destination.as_ref(),
            input.source.as_deref(),
        )?;
        let (root, rep) = catalog::opening_destination(&tx, &input.plan, dest.as_deref())?;
        let color = &input.plan.color;
        tx.execute("INSERT OR IGNORE INTO opening_catalog_head(repertoire,color,generation) VALUES(?1,?2,0)",(&rep,color))?;
        let old = opening_catalog::head(&tx, &rep, color)?;
        let new = opening_catalog::reserve(&tx, &rep, color)?;
        tx.execute(
            "INSERT INTO opening_addition(generation,repertoire,color,reclaim,expires)
                    VALUES(?1,?2,?3,?1,unixepoch()+120)",
            (new, &rep, color),
        )?;
        let lines = opening_replacement::revision(&tx, &rep)?;
        let replies = opening_catalog::reply_revision(&tx, &rep)?;
        tx.commit()?;
        Ok(Ok(Self {
            input,
            rep,
            root,
            old,
            new,
            lines,
            replies,
            archived: Vec::new(),
            retired: Vec::new(),
        }))
    }

    fn plan(&self, index: usize) -> &OpeningPlan {
        if index == 0 {
            &self.input.plan
        } else {
            &self.input.variations[index - 1]
        }
    }

    fn advance(&self, db: &mut Connection, step: Step) -> Result<Step> {
        let tx = db.transaction_with_behavior(Immediate)?;
        let before = tx.total_changes();
        let rep = &self.rep;
        let color = &self.input.plan.color;
        if let Some(identity) = &self.input.identity
            && let Some(saved) = identity.replay(&tx)?
        {
            return Ok(Step::Done(saved));
        }
        ensure!(
            opening_catalog::head(&tx, rep, color)? == self.old
                && opening_replacement::revision(&tx, rep)? == self.lines
                && opening_catalog::reply_revision(&tx, rep)? == self.replies,
            catalog::Stale
        );
        check_positions(
            &self.input.positions,
            &study_disclosure::withheld_opening_positions(&tx)?,
        )?;
        ensure!(
            tx.execute(
                "UPDATE opening_addition SET expires=unixepoch()+120
            WHERE generation=?1 AND published=0 AND expires>unixepoch()",
                [self.new]
            )? == 1,
            crate::writer::Unavailable
        );
        let next = match step {
            Step::Lines(after) => {
                let line=tx.query_row("SELECT line FROM opening_catalog_line WHERE (repertoire,color,generation)=(?1,?2,?3) AND line>?4 ORDER BY line LIMIT 1",
                    (rep,color,self.old,after),|r|r.get::<_,String>(0)).optional()?;
                if let Some(line) = line {
                    if self.archived.binary_search(&line).is_ok() {
                        Step::Lines(line)
                    } else {
                        opening_catalog::stage_line(&tx, rep, color, self.new, &line)?;
                        Step::Edges(line, 0)
                    }
                } else {
                    Step::Replies(String::new())
                }
            }
            Step::Edges(line, offset) => {
                opening_edges::copy(&tx, &line, self.old, self.new, offset, 96)?;
                if tx.changes() == 96 {
                    Step::Edges(line, offset + 96)
                } else {
                    Step::Lines(line)
                }
            }
            Step::Replies(after) => {
                let mut query=tx.prepare("SELECT card FROM opening_catalog_reply WHERE (repertoire,color,generation)=(?1,?2,?3) AND card>?4 ORDER BY card LIMIT 96")?;
                let mut last = None;
                for id in
                    query.query_map((rep, color, self.old, after), |row| row.get::<_, String>(0))?
                {
                    let id = id?;
                    if self.retired.binary_search(&id).is_ok() {
                        tx.execute("INSERT INTO opening_addition_retirement(generation,card) VALUES(?1,?2)",(self.new,&id))?;
                    } else {
                        opening_catalog::stage_reply(&tx, rep, color, self.new, &id, None)?;
                    }
                    last = Some(id);
                }
                last.map_or(Step::Route(0), Step::Replies)
            }
            Step::Route(i) => {
                let plan = self.plan(i);
                let id = if i == 0 {
                    self.root.clone()
                } else {
                    catalog::opening_destination(&tx, plan, Some(rep))?.0
                };
                opening_catalog::stage_addition(&tx, rep, color, self.new, plan, &id)?;
                Step::Moves(i, id, 0)
            }
            Step::Moves(i, id, offset) => {
                let plan = self.plan(i);
                let end = plan.edges.len().min(offset + 96);
                opening_edges::write_generation(
                    &tx,
                    rep,
                    color,
                    self.new,
                    &id,
                    &plan.edges[offset..end],
                    offset,
                )?;
                if end < plan.edges.len() {
                    Step::Moves(i, id, end)
                } else {
                    Step::Cards(i, id, 0)
                }
            }
            Step::Cards(i, id, offset) => {
                let plan = self.plan(i);
                let end = plan.cards.len().min(offset + 4);
                let cards = &plan.cards[offset..end];
                if let Err(mut error) = catalog::prepare_replacing_write(
                    &tx,
                    plan,
                    Some(rep),
                    None,
                    cards,
                    false,
                    &self.retired,
                ) {
                    if let Some(conflict) = error.downcast_mut::<catalog::OpeningConflict>()
                        && let Some(pair) = &mut conflict.replies
                    {
                        pair.branch = Some(i);
                    }
                    return Err(error);
                }
                for card in cards {
                    let key = card.id(rep);
                    let previous=tx.query_row("SELECT card FROM opening_catalog_reply WHERE repertoire=?1 AND repertoire<>'' AND color=?2 AND generation=?3 AND position=?4 AND quarantined=0",
                        (rep,color,self.new,&card.position),|r|r.get::<_,String>(0)).optional()?;
                    if let Some(prior) = previous {
                        if prior != key {
                            let (answers,other)=tx.query_row(
                                "SELECT c.answers,r.branch FROM opening_addition_reply r JOIN cards c ON c.id=r.card WHERE r.generation=?1 AND r.card=?2",
                                (self.new,&prior),|r| Ok((r.get::<_,String>(0)?,r.get::<_,usize>(1)?)))?;
                            return Err(catalog::imported_conflict(card, &answers, i, other).into());
                        }
                    } else {
                        // An earlier retirement may still be waiting for its
                        // projection cleanup. Only reclaim unpublished cards.
                        if matches!(
                            catalog::reply_publication(&tx, &key)?,
                            ReplyPublication::Restored
                        ) {
                            queue_store::reclaim_opening_projection(&tx, &key)?;
                            db::withdraw_opening_miss(&tx, &key)?;
                        }
                        tx.execute(
                            "INSERT INTO opening_addition_reply VALUES(?1,?2,?3)",
                            (self.new, &key, i),
                        )?;
                        opening_catalog::stage_reply_payload(&tx, rep, &plan.name, color, card)?;
                        opening_catalog::stage_replacement_reply(
                            &tx,
                            rep,
                            color,
                            self.new,
                            &key,
                            &plan.name,
                            Some(&card.context_json()?),
                        )?;
                    }
                    tx.execute("INSERT OR IGNORE INTO opening_reply_line(card,line,provisional) VALUES(?1,?2,1)",(&key,&id))?;
                    tx.execute(
                        "INSERT OR IGNORE INTO opening_addition_link
                         SELECT ?1,card,line FROM opening_reply_line
                         WHERE (card,line)=(?2,?3) AND provisional=1",
                        (self.new, &key, &id),
                    )?;
                }
                if end < plan.cards.len() {
                    Step::Cards(i, id, end)
                } else if i < self.input.variations.len() {
                    Step::Route(i + 1)
                } else {
                    Step::Finish
                }
            }
            Step::Finish => Step::Done(self.finish_in(&tx)?),
            Step::Done(_) => unreachable!(),
        };
        catalog::check_opening_write_budget(&tx, before)?;
        tx.commit()?;
        Ok(next)
    }
    fn finish_in(&self, tx: &rusqlite::Transaction<'_>) -> Result<SavedOpening> {
        let rep = &self.rep;
        let color = &self.input.plan.color;
        ensure!(tx.query_row("SELECT EXISTS(SELECT 1 FROM opening_addition WHERE generation=?1 AND published=0 AND expires>unixepoch())",[self.new],|r|r.get::<_,bool>(0))?,catalog::Stale);
        let withheld = study_disclosure::withheld_opening_positions(&tx)?;
        check_positions(&self.input.positions, &withheld)?;
        if let Some(dataset) = &self.input.dataset {
            ensure!(db::dataset(&tx)? == *dataset, Rejected::OtherDataset);
        }
        let dest = destination_for(
            &tx,
            &self.input.plan,
            self.input.destination.as_ref(),
            self.input.source.as_deref(),
        )?;
        ensure!(
            catalog::opening_destination(&tx, &self.input.plan, dest.as_deref())?
                == (self.root.clone(), rep.clone()),
            catalog::Stale
        );
        tx.execute("INSERT OR IGNORE INTO repertoire_choices(repertoire_id,color,example_line) VALUES(?1,?2,?3)",(rep,color,&self.input.plan.name))?;
        ensure!(
            opening_catalog::publish(
                &tx,
                rep,
                color,
                self.old,
                self.new,
                self.lines,
                self.replies
            )?,
            catalog::Stale
        );
        tx.execute(
            "UPDATE opening_addition SET published=1,reclaim=?2,expires=0 WHERE generation=?1",
            (self.new, self.old),
        )?;
        daily_store::opening_catalog_changed(&tx)?;
        let saved = SavedOpening {
            id: self.root.clone(),
            repertoire: catalog::RepertoireScope {
                id: rep.clone(),
                color: color.clone(),
            },
        };
        record(&tx, self.input.identity.as_ref(), &saved)?;

        Ok(saved)
    }
}

/// A caller with its own command identity must record its receipt and
/// publish this generation in the same writer transaction.
pub(crate) struct SharedAddition(Arc<Batch>);

impl SharedAddition {
    pub(crate) fn publish(self, tx: &rusqlite::Transaction<'_>) -> Result<()> {
        self.0.finish_in(tx)?;
        Ok(())
    }
}

impl Publisher {
    pub(crate) async fn stage_shared(
        &self,
        dataset: String,
        repertoire: String,
        mut plans: Vec<OpeningPlan>,
        mut positions: Vec<String>,
        replacement: Option<opening_replacement::Replacement>,
        deadline: Instant,
    ) -> Result<SharedAddition> {
        ensure!(!plans.is_empty(), catalog::Stale);
        positions.sort_unstable();
        let mut archived = Vec::new();
        let mut retired = Vec::new();
        let mut expected = None;
        if let Some(change) = replacement {
            expected = Some(change.line_revision);
            archived = change.archived;
            retired = change.retired;
            archived.sort_unstable();
            retired.sort_unstable();
            plans.extend(change.rewritten);
        }
        let input = OpeningSave {
            plan: plans.remove(0),
            variations: plans,
            positions,
            dataset: Some(dataset),
            identity: None,
            destination: Some(OpeningDestination::Existing {
                repertoire_id: repertoire,
            }),
            source: None,
        };
        let batch = self
            .0
            .foreground_until(deadline, move |db| Batch::begin(db, input))
            .await?;
        let mut batch = batch.map_err(|_| catalog::Stale)?;
        ensure!(
            expected.is_none_or(|revision| revision == batch.lines),
            catalog::Stale
        );
        batch.archived = archived;
        batch.retired = retired;
        let batch = Arc::new(batch);
        let mut step = Step::Lines(String::new());
        while !matches!(step, Step::Finish) {
            let work = batch.clone();
            step = self
                .0
                .foreground_until(deadline, move |db| work.advance(db, step))
                .await?;
        }
        Ok(SharedAddition(batch))
    }
}

fn check_positions(sorted: &[String], withheld: &[String]) -> Result<()> {
    ensure!(
        !withheld.iter().any(|p| sorted.binary_search(p).is_ok()),
        study_disclosure::OpeningAnswerWithheld
    );
    Ok(())
}

impl Publisher {
    #[cfg(test)]
    pub(crate) async fn execute(&self, input: OpeningSave) -> Result<SavedOpening> {
        self.execute_before(input, Instant::now() + std::time::Duration::from_secs(10))
            .await
    }

    pub(crate) async fn execute_before(
        &self,
        mut input: OpeningSave,
        deadline: Instant,
    ) -> Result<SavedOpening> {
        // Small saves can finish in one turn. A cost estimate is never a rejection.
        if input.variations.is_empty()
            && input.plan.cards.len() <= 10
            && input.plan.edges.len() <= 20
        {
            let attempt = self
                .0
                .foreground_until(deadline, move |db| {
                    let result = apply_in_destination(
                        db,
                        &input.plan,
                        &[],
                        input.destination.as_ref(),
                        input.source.as_deref(),
                        input.dataset.as_deref(),
                        input.identity.as_ref(),
                        Some(&input.positions),
                    );
                    match result {
                        Err(e) if e.is::<OverBudget>() => Ok(Err(input)),
                        other => other.map(Ok),
                    }
                })
                .await?;
            match attempt {
                Ok(saved) => return Ok(saved),
                Err(original) => input = original,
            }
        }
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let slot = SLOTS
            .try_acquire()
            .map_err(|_| crate::writer::Unavailable)?;
        let writer = self.0.clone();
        tokio::spawn(async move {
            let _slot = slot;
            Self(writer).stage(input, deadline).await
        })
        .await?
    }

    async fn stage(&self, mut input: OpeningSave, deadline: Instant) -> Result<SavedOpening> {
        input.positions.sort_unstable();
        input.positions.dedup();
        let batch = match self
            .0
            .foreground_until(deadline, move |db| Batch::begin(db, input))
            .await?
        {
            Ok(batch) => Arc::new(batch),
            Err(saved) => return Ok(saved),
        };
        let mut step = Step::Lines(String::new());
        let result = loop {
            let b = batch.clone();
            match self
                .0
                .foreground_until(deadline, move |db| b.advance(db, step))
                .await
            {
                Ok(Step::Done(saved)) => break Ok(saved),
                Ok(next) => step = next,
                Err(error) => break Err(error),
            }
        };
        let generation = batch.new;
        drop(batch);
        if result.is_err() {
            let _ = self
                .0
                .foreground(move |db| {
                    db.execute(
                        "UPDATE opening_addition SET expires=0 WHERE generation=?1",
                        [generation],
                    )?;
                    Ok(())
                })
                .await;
        }
        // The durable recovery worker owns projection and reclamation.
        // Returning a committed receipt never waits for maintenance.
        result
    }
}

pub(crate) fn next_addition(db: &Connection) -> Result<Option<i64>> {
    Ok(db
        .query_row(
            "SELECT generation FROM opening_addition WHERE expires<=unixepoch()
        ORDER BY expires,generation LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn reclaim_addition(db: &mut Connection, generation: i64) -> Result<bool> {
    let tx = db.transaction_with_behavior(Immediate)?;
    let Some((rep,color,obsolete,published))=tx.query_row(
        "SELECT repertoire,color,reclaim,published FROM opening_addition WHERE generation=?1 AND expires<=unixepoch()",
        [generation],|row|Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,i64>(2)?,row.get::<_,bool>(3)?))
    ).optional()? else{return Ok(false)};
    let before = tx.total_changes();
    if let Some(card)=tx.query_row("SELECT card FROM opening_addition_retirement WHERE generation=?1 ORDER BY card LIMIT 1",[generation],|r|r.get::<_,String>(0)).optional()?{
        if published && !opening_catalog::has_published_reply(&tx,&card)?{
            queue_store::reclaim_opening_projection(&tx,&card)?;
            db::withdraw_opening_miss(&tx,&card)?;
        }
        tx.execute("DELETE FROM opening_addition_retirement WHERE generation=?1 AND card=?2",(generation,card))?;
        catalog::check_opening_write_budget(&tx,before)?;
        tx.commit()?;
        return Ok(true);
    }
    let cards = {
        let mut q = tx.prepare_cached(
            "SELECT card FROM opening_addition_reply WHERE generation=?1 ORDER BY card LIMIT 12",
        )?;
        q.query_map([generation], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if !cards.is_empty() {
        for card in cards {
            if published && opening_catalog::reply_epoch(&tx, &card)? == Some(generation) {
                queue_store::ensure_published_opening(&tx, &card)?;
            }
            tx.execute(
                "DELETE FROM opening_addition_reply WHERE generation=?1 AND card=?2",
                (generation, card),
            )?;
        }
    } else if opening_catalog::prune(&tx, &rep, &color, obsolete)? && tx.total_changes() == before {
        let links = {
            let mut q=tx.prepare_cached("SELECT card,line FROM opening_addition_link WHERE generation=?1 ORDER BY card,line LIMIT 32")?;
            q.query_map([generation], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if links.is_empty() {
            tx.execute(
                "DELETE FROM opening_addition WHERE generation=?1",
                [generation],
            )?;
        }
        for (card, line) in links {
            if published {
                tx.execute("UPDATE opening_reply_line SET provisional=0 WHERE (card,line)=(?1,?2) AND provisional=1",(&card,&line))?;
            } else {
                tx.execute(
                    "DELETE FROM opening_reply_line WHERE card=?1 AND line=?2 AND provisional=1
                     AND NOT EXISTS(SELECT 1 FROM opening_catalog_line WHERE line=?2)
                     AND NOT EXISTS(SELECT 1 FROM opening_addition_link
                         WHERE card=?1 AND line=?2 AND generation<>?3)",
                    (&card, &line, generation),
                )?;
            }
            tx.execute(
                "DELETE FROM opening_addition_link WHERE generation=?1 AND card=?2 AND line=?3",
                (generation, card, line),
            )?;
        }
    }
    catalog::check_opening_write_budget(&tx, before)?;
    tx.commit()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{chess, db::Database};

    fn submission(db: &Connection) -> Result<OpeningSave> {
        let input = catalog::OpeningInput {
            name: "Taimanov".into(),
            color: "black".into(),
            start_at: 0,
            route: chess::parse_gap_pgn("1. e4 c5 2. Nf3 e6 *")?.main,
        };
        let dataset = db::dataset(db)?;
        let destination = OpeningDestination::New;
        let extra = chess::parse_gap_pgn("1. e4 c5 2. c3 e6 *")?.main;
        let identity = SaveIdentity::new(
            &dataset,
            "caa00000-0000-0000-0000-000000000000",
            &input,
            Some(&destination),
            None,
        )?
        .with_variations(std::slice::from_ref(&extra))?;
        let (plan, mut positions) = catalog::prepare_opening_save_until(&input, &|| false)?;
        let (branch, other) = catalog::prepare_opening_save_until(
            &catalog::OpeningInput {
                route: extra,
                ..input
            },
            &|| false,
        )?;
        positions.extend(other);
        positions.sort_unstable();
        Ok(OpeningSave {
            plan,
            positions,
            variations: vec![branch],
            dataset: Some(dataset),
            identity: Some(identity),
            destination: Some(destination),
            source: None,
        })
    }

    #[test]
    fn checkpoint_adopts_staged_membership_before_aborted_add_cleanup() -> Result<()> {
        for negative in [true, false] {
            let dir = tempfile::tempdir()?;
            let mut db = Database::init(&dir.path().join("add.db"))?;
            let input = submission(&db)?;
            let batch = Batch::begin(&mut db, input)?.ok().unwrap();
            let mut step = Step::Lines(String::new());
            while !matches!(step, Step::Finish) {
                step = batch.advance(&mut db, step)?;
            }
            let plan = batch.plan(0);
            let card = plan.cards[0].id(&batch.rep);
            if negative {
                // Former INSERT OR IGNORE checkpoint, with no ownership transfer.
                opening_catalog::stage_line_card(&db, &batch.root, &card)?;
            } else {
                assert_eq!(
                    catalog::index_predecessor_prefix(&db, plan, &batch.rep, 0, 1)?,
                    1
                );
            }
            db.execute("UPDATE opening_addition SET expires=0", [])?;
            while let Some(generation) = next_addition(&db)? {
                reclaim_addition(&mut db, generation)?;
            }
            let kept = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM opening_reply_line WHERE card=?1 AND line=?2)",
                (card, &batch.root),
                |r| r.get::<_, bool>(0),
            )?;
            assert_eq!(kept, !negative, "a checkpoint must retain its adopted link");
        }
        Ok(())
    }

    #[test]
    fn interrupted_generation_is_hidden_reclaimed_and_retryable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("add.db");
        let mut db = Database::init(&file)?;
        let input = submission(&db)?;
        let batch = Batch::begin(&mut db, input)?.ok().unwrap();
        let mut step = Step::Lines(String::new());
        while !matches!(step, Step::Finish) {
            step = batch.advance(&mut db, step)?;
        }
        assert_eq!(
            db.query_row("SELECT count(*) FROM authored_openings", [], |r| r
                .get::<_, usize>(0))?,
            0
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM current_opening_cards", [], |r| r
                .get::<_, usize>(0))?,
            0
        );
        assert!(next_addition(&db)?.is_none());
        db.execute("UPDATE opening_addition SET expires=0", [])?;
        drop(db);
        let mut db = Database::init(&file)?;
        assert!(batch.advance(&mut db, step).is_err());
        while let Some(generation) = next_addition(&db)? {
            reclaim_addition(&mut db, generation)?;
        }
        for table in [
            "opening_addition",
            "opening_addition_link",
            "opening_addition_reply",
            "opening_catalog_line",
            "opening_reply_line",
            "opening_line_edge",
        ] {
            assert_eq!(
                db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                    .get::<_, usize>(0))?,
                0,
                "{table}"
            );
        }
        let input = submission(&db)?;
        let retry = Batch::begin(&mut db, input)?.ok().unwrap();
        let mut step = Step::Lines(String::new());
        while !matches!(step, Step::Done(_)) {
            step = retry.advance(&mut db, step)?;
        }
        drop(db);
        let mut db = Database::init(&file)?;
        while let Some(generation) = next_addition(&db)? {
            reclaim_addition(&mut db, generation)?;
        }
        assert_eq!(db.query_row("SELECT count(*) FROM current_opening_cards c JOIN prepared_queue p ON p.card_id=c.id AND p.active",[],|r|r.get::<_,usize>(0))?,3);
        let input = submission(&db)?;
        assert!(Batch::begin(&mut db, input)?.is_err());
        Ok(())
    }
}
