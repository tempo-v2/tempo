//! Prepare one explicit replacement of a repertoire's canonical learner reply.
//! The planner reads a coherent authored snapshot; publication owns all writes.
use crate::{catalog, chess, db, opening_catalog, opening_edit::Rejected, opening_replacement};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const MAX_LINES: usize = 2_000;
const MAX_ROUTE_BYTES: usize = 4 * 1024 * 1024;
const MAX_PLIES: usize = 100_000;
const MAX_CONTEXT_WORK: usize = 8_000_000;
const MAX_CARD_CONTEXT_BYTES: usize = 32 * 1024;
const MAX_TOTAL_CONTEXT_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReplaceReply {
    pub dataset: String,
    pub request: String,
    pub line_id: String,
    pub revision: i64,
    pub ply: usize,
    pub movement: String,
}

pub struct ReplyEditPlan {
    pub repertoire: String,
    pub color: String,
    pub revision: i64,
    pub reply_revision: i64,
    pub head: i64,
    pub old_card: String,
    pub new_card: String,
    pub line_id: String,
    pub(crate) selected_name: String,
    pub(crate) new_reply: catalog::OpeningCard,
    pub live_lines: Vec<String>,
    pub(crate) rewritten: Vec<(String, catalog::OpeningPlan)>,
    pub live_cards: Vec<String>,
    pub retired_cards: Vec<String>,
    pub context_overrides: BTreeMap<String, String>,
}

struct SavedLine {
    id: String,
    name: String,
    route: chess::Route,
    start_at: usize,
}

struct Reply {
    position: String,
    movement: String,
}

impl Reply {
    fn occurs(&self, position: &str, movement: &str) -> bool {
        self.position == position && self.movement == movement
    }

    fn card(&self, repertoire: &str) -> String {
        catalog::opening_card_id(
            repertoire,
            &self.position,
            &chess::id(&["answer-v1", &self.movement]),
        )
    }
}

type Support = BTreeMap<String, (usize, usize)>;

impl ReplaceReply {
    pub fn command_id(&self) -> String {
        chess::id(&[
            "replace-opening-reply-v1",
            &self.dataset,
            &self.request,
            &self.line_id,
            &self.revision.to_string(),
            &self.ply.to_string(),
            &self.movement,
        ])
    }

    pub fn validate(&self) -> Result<()> {
        let valid_request = self.request.len() == 36
            && self.request.bytes().enumerate().all(|(index, byte)| {
                if matches!(index, 8 | 13 | 18 | 23) {
                    byte == b'-'
                } else {
                    byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')
                }
            });
        ensure!(
            valid_request
                && !self.dataset.is_empty()
                && self.dataset.len() <= 64
                && !self.line_id.is_empty()
                && self.line_id.len() <= 64
                && self.revision >= 0
                && self.ply < chess::MAX_PLIES
                && matches!(self.movement.len(), 4 | 5)
                && self.movement.is_ascii(),
            Rejected::Invalid("Invalid repertoire reply edit.".into())
        );
        Ok(())
    }

    pub fn prepare(
        &self,
        db: &Connection,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<ReplyEditPlan> {
        self.validate()?;
        let tx = db.unchecked_transaction()?;
        ensure!(db::dataset(&tx)? == self.dataset, Rejected::OtherDataset);
        let (repertoire, color, route, start_at) = tx
            .query_row(
                "SELECT repertoire_id,color,route,start_at FROM authored_openings WHERE id=?1",
                [&self.line_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, usize>(3)?,
                    ))
                },
            )
            .optional()?
            .ok_or(Rejected::Stale)?;
        let revision = opening_replacement::revision(&tx, &repertoire)?;
        ensure!(revision == self.revision, Rejected::Stale);
        let reply_revision = opening_catalog::reply_revision(&tx, &repertoire)?;
        let head = opening_catalog::head(&tx, &repertoire, &color)?;
        let selected: chess::Route = serde_json::from_str(&route)?;
        let (old, new) = self.replies(&selected, start_at, &color)?;
        let old_card = old.card(&repertoire);
        let new_card = new.card(&repertoire);
        let current = catalog::current_opening_reply(&tx, &repertoire, &old.position)?;
        ensure!(
            current.is_some_and(|reply| !reply.quarantined && reply.id == old_card),
            Rejected::Stale
        );

        let mut live_lines = Vec::new();
        let mut rewritten = BTreeMap::new();
        let mut removed_support = BTreeSet::new();
        let mut surviving_routes = Vec::new();
        let mut surviving_support = Support::new();
        let mut selected_line = None;
        for mut line in saved_lines(&tx, &repertoire, &color, check)? {
            let mut replies = Vec::new();
            let mut cut = None;
            chess::visit_route(&line.route, |ply, board, movement| {
                check()?;
                if chess::color_name(board.turn()) == color {
                    let position = chess::position_id(board);
                    let movement = chess::uci(movement);
                    if cut.is_none() && old.occurs(&position, &movement) {
                        cut = Some(ply);
                    }
                    if ply >= line.start_at {
                        replies.push((Reply { position, movement }.card(&repertoire), ply));
                    }
                }
                Ok(())
            })?;
            if let Some(ply) = cut {
                removed_support.extend(replies.iter().map(|(card, _)| card.clone()));
                let is_selected = line.id == self.line_id;
                if ply < line.start_at && !is_selected {
                    continue;
                }
                line.start_at = line.start_at.min(ply);
                line.route.moves.truncate(ply);
                line.route.moves.push(new.movement.clone());
                replies.retain(|(_, reply_ply)| *reply_ply < ply);
                replies.push((new_card.clone(), ply));
                let plan = catalog::prepare_opening(&catalog::OpeningInput {
                    name: line.name,
                    color: color.clone(),
                    route: line.route.clone(),
                    start_at: line.start_at,
                })?;
                let (id, _) = catalog::opening_destination(&tx, &plan, Some(&repertoire))?;
                if is_selected {
                    let payload = plan
                        .cards
                        .last()
                        .context("The replacement learner reply is missing")?;
                    selected_line = Some((id.clone(), plan.name.clone(), payload.clone()));
                    rewritten.insert(id, plan);
                } else {
                    rewritten.entry(id).or_insert(plan);
                }
            } else {
                live_lines.push(line.id);
            }
            for (card, ply) in replies {
                surviving_support
                    .entry(card)
                    .or_insert((surviving_routes.len(), ply));
            }
            surviving_routes.push(line.route);
        }
        let (line_id, selected_name, new_reply) =
            selected_line.context("The selected authored reply was not found in its line")?;
        ensure!(!surviving_support.contains_key(&old_card), Rejected::Stale);

        let mut retired_cards = Vec::new();
        let mut live_cards = Vec::new();
        let mut context_overrides = BTreeMap::new();
        let mut context_work = 0;
        let mut context_bytes = 0;
        opening_catalog::visit_replies(
            &tx,
            &repertoire,
            &color,
            MAX_PLIES + 1,
            MAX_CARD_CONTEXT_BYTES,
            |card, source| {
                check()?;
                ensure!(
                    live_cards.len() + retired_cards.len() < MAX_PLIES,
                    Rejected::OverBudget
                );
                let source = match source {
                    opening_catalog::ReplyContext::Missing => None,
                    opening_catalog::ReplyContext::Text(source) => Some(source),
                    opening_catalog::ReplyContext::Oversized => {
                        return Err(Rejected::OverBudget.into());
                    }
                };
                context_bytes += source.map_or(0, str::len);
                ensure!(
                    context_bytes <= MAX_TOTAL_CONTEXT_BYTES,
                    Rejected::OverBudget
                );
                let support = surviving_support.get(card);
                let discarded = removed_support.contains(card);
                if support.is_none() && discarded {
                    retired_cards.push(card.to_owned());
                    return Ok(());
                }
                let source =
                    source.and_then(|source| serde_json::from_str::<chess::Route>(source).ok());
                let crosses = match source {
                    Some(route) => {
                        context_work += route.moves.len();
                        ensure!(context_work <= MAX_CONTEXT_WORK, Rejected::OverBudget);
                        context_crosses(&route, &old, check)?
                    }
                    None => None,
                };
                match support {
                    Some(&(route, ply))
                        if crosses == Some(true) || crosses.is_none() && discarded =>
                    {
                        context_overrides
                            .insert(card.to_owned(), context_at(&surviving_routes[route], ply)?);
                    }
                    None if crosses == Some(true) => {
                        retired_cards.push(card.to_owned());
                        return Ok(());
                    }
                    _ => {}
                }
                live_cards.push(card.to_owned());
                Ok(())
            },
        )?;
        ensure!(retired_cards.contains(&old_card), Rejected::Stale);
        let &(route, ply) = surviving_support
            .get(&new_card)
            .context("The replacement reply must have a surviving authored route")?;
        context_overrides.insert(new_card.clone(), context_at(&surviving_routes[route], ply)?);
        live_cards.push(new_card.clone());
        live_cards.sort_unstable();
        live_cards.dedup();
        Ok(ReplyEditPlan {
            repertoire,
            color,
            revision,
            reply_revision,
            head,
            old_card,
            new_card,
            line_id,
            selected_name,
            new_reply,
            live_lines,
            rewritten: rewritten.into_iter().collect(),
            live_cards,
            retired_cards,
            context_overrides,
        })
    }

    fn replies(
        &self,
        route: &chess::Route,
        start_at: usize,
        color: &str,
    ) -> Result<(Reply, Reply)> {
        let Some(original) = route.moves.get(self.ply).filter(|_| self.ply >= start_at) else {
            return Err(Rejected::Invalid("Choose a saved learner move to replace.".into()).into());
        };
        let board = chess::board_at(route, self.ply)?;
        ensure!(
            chess::color_name(board.turn()) == color,
            Rejected::Invalid("Choose a saved learner move to replace.".into())
        );
        let movement = chess::parse_move(&board, &self.movement)
            .map(chess::uci)
            .map_err(|_| Rejected::Invalid("Play a legal reply at this position.".into()))?;
        let original = chess::uci(chess::parse_move(&board, original)?);
        ensure!(
            movement == self.movement && movement != original,
            Rejected::Invalid("Choose a different legal reply at this position.".into())
        );
        let position = chess::position_id(&board);
        Ok((
            Reply {
                position: position.clone(),
                movement: original,
            },
            Reply { position, movement },
        ))
    }
}

fn saved_lines(
    db: &Connection,
    repertoire: &str,
    color: &str,
    check: &dyn Fn() -> Result<()>,
) -> Result<Vec<SavedLine>> {
    let mut statement = db.prepare(
        "SELECT id,name,route,start_at FROM authored_openings
         WHERE repertoire_id=?1 AND color=?2 ORDER BY id LIMIT ?3",
    )?;
    let mut rows = statement.query((repertoire, color, MAX_LINES + 1))?;
    let mut lines = Vec::new();
    let mut bytes = 0;
    let mut plies = 0;
    let mut context_work = 0;
    while let Some(row) = rows.next()? {
        check()?;
        let source = row.get_ref(2)?.as_str()?;
        bytes += source.len();
        ensure!(
            lines.len() < MAX_LINES && bytes <= MAX_ROUTE_BYTES,
            Rejected::OverBudget
        );
        let route: chess::Route = serde_json::from_str(source)?;
        plies += route.moves.len();
        context_work += route.moves.len().pow(2);
        ensure!(
            plies <= MAX_PLIES && context_work <= MAX_CONTEXT_WORK,
            Rejected::OverBudget
        );
        lines.push(SavedLine {
            id: row.get(0)?,
            name: row.get(1)?,
            route,
            start_at: row.get(3)?,
        });
    }
    Ok(lines)
}

fn context_crosses(
    route: &chess::Route,
    reply: &Reply,
    check: &dyn Fn() -> Result<()>,
) -> Result<Option<bool>> {
    if route.moves.len() >= chess::MAX_PLIES {
        return Ok(None);
    }
    let Ok(mut board) = chess::position(&route.fen) else {
        return Ok(None);
    };
    for played in &route.moves {
        check()?;
        let Ok(movement) = chess::parse_move(&board, played) else {
            return Ok(None);
        };
        if chess::uci(movement) == reply.movement && chess::position_id(&board) == reply.position {
            return Ok(Some(true));
        }
        board.play_unchecked(movement);
    }
    Ok(Some(false))
}

fn context_at(route: &chess::Route, ply: usize) -> Result<String> {
    Ok(serde_json::to_string(&chess::Route {
        fen: route.fen.clone(),
        moves: route.moves[..ply].to_vec(),
    })?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn authored(
        db: &Connection,
        name: &str,
        moves: &str,
        start_at: usize,
        repertoire: Option<&str>,
    ) -> Result<String> {
        catalog::save_opening(db, &input(name, moves, start_at), repertoire)
    }

    fn input(name: &str, moves: &str, start_at: usize) -> catalog::OpeningInput {
        catalog::OpeningInput {
            name: name.into(),
            color: "white".into(),
            route: chess::Route {
                fen: String::new(),
                moves: moves.split_whitespace().map(str::to_owned).collect(),
            },
            start_at,
        }
    }

    fn card_at(repertoire: &str, route: &chess::Route, ply: usize) -> Result<String> {
        Ok(Reply {
            position: chess::position_id(&chess::board_at(route, ply)?),
            movement: route.moves[ply].clone(),
        }
        .card(repertoire))
    }

    #[test]
    fn shared_transpositions_cut_legal_suffixes_and_rehome_supported_replies() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = db::Database::init(&dir.path().join("shared-replies.db"))?;
        let main = "g1f3 g8f6 g2g3 g7g6 f1g2 f8g7 e1g1 e8g8 d2d3";
        let transposed = "g1f3 g7g6 g2g3 g8f6 f1g2";
        let independent = "g1f3 g7g6 g2g3 f8g7 f1g2 g8f6 e1g1 e8g8 d2d3";
        let lead_in = "g1f3 g8f6 g2g3 g7g6 f1g2 f8g7 e1g1 d7d6 c2c3";
        let repertoire = authored(&db, "First route", main, 0, None)?;
        authored(&db, "Transposed route", transposed, 0, Some(&repertoire))?;
        let independent_id = authored(&db, "Independent", independent, 0, Some(&repertoire))?;
        let lead_in_id = authored(&db, "Lead-in", lead_in, 6, Some(&repertoire))?;
        let other = authored(&db, "Other repertoire", main, 0, None)?;

        let old_card = card_at(&repertoire, &input("", main, 0).route, 4)?;
        let shared_suffix = card_at(&repertoire, &input("", main, 0).route, 8)?;
        let discarded_suffix = card_at(&repertoire, &input("", lead_in, 6).route, 8)?;
        let unrelated = card_at(&other, &input("", main, 0).route, 4)?;
        let prior: String = db.query_row(
            "SELECT context FROM active_cards WHERE id=?1",
            [&shared_suffix],
            |row| row.get(0),
        )?;
        assert_eq!(
            serde_json::from_str::<chess::Route>(&prior)?.moves[4],
            "f1g2"
        );
        db.execute(
            "UPDATE openings SET canonical_route=json_object('fen','poison','moves',json_array('invalid')) WHERE id=?1",
            [&other],
        )?;
        let before = db.total_changes();
        let command = ReplaceReply {
            dataset: db::dataset(&db)?,
            request: "ead61288-10fb-4c48-9e72-ed5534454bb0".into(),
            line_id: repertoire.clone(),
            revision: opening_replacement::revision(&db, &repertoire)?,
            ply: 4,
            movement: "d2d3".into(),
        };
        let edit = command.prepare(&db, &|| Ok(()))?;
        assert_eq!(db.total_changes(), before);
        assert_eq!(edit.old_card, old_card);
        assert_eq!(edit.selected_name, "First route");
        assert_eq!(edit.live_lines, [independent_id]);
        assert_eq!(edit.retired_cards.len(), 2);
        assert!(edit.retired_cards.contains(&old_card));
        assert!(edit.retired_cards.contains(&discarded_suffix));
        assert!(edit.live_cards.contains(&shared_suffix));
        assert!(!edit.live_cards.contains(&unrelated));
        let context: chess::Route = serde_json::from_str(&edit.context_overrides[&shared_suffix])?;
        let independent = input("", independent, 0).route;
        assert_eq!(context.moves, independent.moves[..8]);
        assert_eq!(edit.rewritten.len(), 2);
        for moves in ["g1f3 g8f6 g2g3 g7g6 d2d3", "g1f3 g7g6 g2g3 g8f6 d2d3"] {
            let cut = catalog::prepare_opening(&input("Cut", moves, 0))?;
            let (id, _) = catalog::opening_destination(&db, &cut, Some(&repertoire))?;
            assert!(edit.rewritten.iter().any(|(planned, _)| planned == &id));
        }
        let mut alternate = command.clone();
        alternate.movement = "b1c3".into();
        let alternate = alternate.prepare(&db, &|| Ok(()))?;
        assert_ne!(edit.new_card, alternate.new_card);
        assert_eq!(edit.retired_cards, alternate.retired_cards);

        // An archived origin can still be the source of a current retained card's
        // Study context, even when no route being cut supports that card today.
        opening_catalog::archive_line(&db, &repertoire)?;
        opening_catalog::archive_line(&db, &lead_in_id)?;
        let remaining = authored(
            &db,
            "Remaining",
            "g1f3 g8f6 g2g3 g7g6 f1g2",
            0,
            Some(&repertoire),
        )?;
        let mut command = command;
        command.line_id = remaining;
        command.revision = opening_replacement::revision(&db, &repertoire)?;
        let edit = command.prepare(&db, &|| Ok(()))?;
        assert!(edit.retired_cards.contains(&discarded_suffix));
        assert!(edit.live_cards.contains(&shared_suffix));
        let context: chess::Route = serde_json::from_str(&edit.context_overrides[&shared_suffix])?;
        assert_eq!(context.moves, independent.moves[..8]);
        Ok(())
    }

    #[test]
    fn capped_context_rejects_oversized_retained_and_retired_replies() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = db::Database::init(&dir.path().join("reply-context-budget.db"))?;
        let moves = "e2e4 e7e5 g1f3";
        let repertoire = authored(&db, "Opening", moves, 0, None)?;
        let route = input("Opening", moves, 0).route;
        let retained = card_at(&repertoire, &route, 0)?;
        let retired = card_at(&repertoire, &route, 2)?;
        let command = ReplaceReply {
            dataset: db::dataset(&db)?,
            request: "ead61288-10fb-4c48-9e72-ed5534454bb0".into(),
            line_id: repertoire.clone(),
            revision: opening_replacement::revision(&db, &repertoire)?,
            ply: 2,
            movement: "b1c3".into(),
        };

        for (card, discarded) in [(retired, true), (retained, false)] {
            let mut context: String =
                db.query_row("SELECT context FROM cards WHERE id=?1", [&card], |row| {
                    row.get(0)
                })?;
            context.push_str(&" ".repeat(MAX_CARD_CONTEXT_BYTES - context.len()));
            db.execute("UPDATE cards SET context=?2 WHERE id=?1", (&card, &context))?;
            let plan = command.prepare(&db, &|| Ok(()))?;
            assert_eq!(plan.retired_cards.contains(&card), discarded);

            context.push('é');
            db.execute(
                "UPDATE opening_catalog_reply SET context=?2 WHERE card=?1",
                (&card, &context),
            )?;
            let before = db.total_changes();
            let rejected = command.prepare(&db, &|| Ok(())).err();
            assert!(
                matches!(
                    rejected.as_ref().and_then(|error| error.downcast_ref()),
                    Some(Rejected::OverBudget)
                ),
                "Oversized effective context must fail before planning reply {card}, retired={discarded}",
            );
            assert_eq!(db.total_changes(), before);
            db.execute(
                "UPDATE opening_catalog_reply SET context=NULL WHERE card=?1",
                [&card],
            )?;
        }
        Ok(())
    }

    #[test]
    fn collapsed_routes_choose_the_selected_label() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = db::Database::init(&dir.path().join("collapsed-replies.db"))?;
        let repertoire = authored(&db, "Early route", "e2e4 e7e5 g1f3", 0, None)?;
        let selected = authored(
            &db,
            "Selected route",
            "e2e4 c7c5 g1f3",
            0,
            Some(&repertoire),
        )?;
        let command = ReplaceReply {
            dataset: db::dataset(&db)?,
            request: "ead61288-10fb-4c48-9e72-ed5534454bb0".into(),
            line_id: selected,
            revision: opening_replacement::revision(&db, &repertoire)?,
            ply: 0,
            movement: "d2d4".into(),
        };
        let plan = command.prepare(&db, &|| Ok(()))?;
        assert!(plan.live_lines.is_empty());
        assert_eq!(plan.rewritten.len(), 1);
        assert_eq!(plan.rewritten[0].0, plan.line_id);
        assert_eq!(plan.rewritten[0].1.name, "Selected route");
        assert_eq!(plan.retired_cards.len(), 3);
        assert_eq!(plan.live_cards, [plan.new_card]);
        Ok(())
    }
}
