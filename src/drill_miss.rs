//! Address one introduced learner decision on an authored path. The receipt
//! contains no answer or board view, so recovery cannot bypass disclosure.
use crate::{chess, drill_routes::Root, opening_catalog, opening_miss, opening_retry, review};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension};

pub(crate) struct Command<'a> {
    pub session: &'a str,
    pub incarnation: &'a str,
    pub revision: u64,
    pub action: &'a str,
}

impl Command<'_> {
    pub fn accepted(&self, db: &Connection) -> Result<bool> {
        let matched: Option<bool> = db.query_row(
            "SELECT dataset=?5 FROM drill_miss_receipt
             WHERE (session,incarnation,revision,action)=(?1,?2,?3,?4)",
            (self.session, self.incarnation, self.revision, self.action, crate::db::dataset(db)?),
            |r| r.get(0),
        ).optional()?;
        ensure!(matched != Some(false), crate::db::DatasetMismatch);
        Ok(matched.is_some())
    }

    pub fn apply(
        &self,
        db: &Connection,
        dataset: &str,
        root: &Root,
        line: Option<&str>,
        prefix: &[String],
        answer: &str,
        board: &pgn_reader::shakmaty::Chess,
        version: &str,
    ) -> Result<()> {
        let before = db.total_changes();
        let (card, epoch): (String, i64) = db.query_row(
            "SELECT c.id,r.epoch FROM active_opening_position c
             JOIN opening_introduction_order i ON i.card=c.id AND i.version=c.answer_version AND i.repertoire=c.repertoire_id
             JOIN current_opening_catalog_reply r ON r.card=c.id
             WHERE (c.repertoire_id,c.color,c.position_id,c.answer_version)=(?1,?2,?3,?4)
               AND i.sequence<=?5",
            (&root.repertoire,&root.color,chess::position_id(board),version,root.introduced_through),
            |r| Ok((r.get(0)?,r.get(1)?)),
        )?;

        // Exact recall retains the selected line. Color Drill has no line
        // selection, so address one indexed continuation of the actual prefix.
        let line = match line {
            Some(id) => id.to_owned(),
            None => {
                let mut path = prefix.to_vec();
                path.push(answer.to_owned());
                let mut key = serde_json::to_string(&path)?;
                key.pop();
                db.query_row(
                    "SELECT m.line FROM opening_catalog_head h
                     CROSS JOIN opening_catalog_line m INDEXED BY opening_catalog_drill
                     ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
                     WHERE (h.repertoire,h.color,m.drill_root)=(?1,?2,?3)
                       AND m.drill_path>=?4 AND m.drill_path<?5
                     ORDER BY m.drill_path,m.line LIMIT 1",
                    (
                        &root.repertoire,
                        &root.color,
                        &root.fen,
                        &key,
                        format!("{key}~"),
                    ),
                    |r| r.get(0),
                )?
            }
        };
        let raw: String = db.query_row(
            "SELECT route FROM active_opening_routes WHERE id=?1 AND octet_length(route)<=32768",
            [&line],
            |r| r.get(0),
        )?;
        let route = opening_retry::Address {
            route_epoch: opening_catalog::line_epoch(db, &line)?
                .ok_or_else(|| anyhow::anyhow!("Unavailable Drill route"))?,
            line,
            version: chess::id(&[&raw]),
            ply: prefix.len(),
        };
        let assessment = opening_miss::record_assessment(db, &card)?;
        review::practice_opening_again(
            db,
            &route,
            &card,
            version,
            epoch,
            assessment,
            chrono::Utc::now().timestamp(),
        )?;
        db.execute(
            "INSERT INTO drill_miss_receipt(id,session,incarnation,revision,action,card,version,dataset)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            (
                assessment,
                self.session,
                self.incarnation,
                self.revision,
                self.action,
                &card,
                version,
                dataset,
            ),
        )?;
        ensure!(
            db.total_changes() - before <= opening_miss::WRITE_LIMIT,
            "Drill miss write limit exceeded"
        );
        Ok(())
    }
}
