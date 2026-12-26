//! Prepare one explicit replacement of a repertoire's canonical learner reply.
//! The planner reads a coherent authored snapshot; publication owns all writes.
use crate::{
    catalog, chess, db, opening_catalog,
    opening_replacement::{self, EditRejected as Rejected},
};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

pub struct ReplyEditPlan {
    pub repertoire: String,
    pub color: String,
    pub revision: i64,
    pub reply_revision: i64,
    pub head: i64,
    pub old_reply: Option<(String, String)>,
    pub shared_suffix_cards: usize,
    pub destination: Option<ReplacementReply>,
    pub impact: Vec<RemovedContinuation>,
    pub(crate) affected_positions: BTreeSet<String>,
    // Retained membership and expected standard-start edges including the terminal position.
    pub live_lines: Vec<(String, usize)>,
    pub(crate) rewritten: Vec<(String, catalog::OpeningPlan)>,
    pub live_cards: Vec<String>,
    pub retired_cards: Vec<String>,
    pub context_overrides: BTreeMap<String, String>,
}

pub(crate) struct ReplacementReply {
    pub card: String,
    pub line: String,
    pub name: String,
    pub payload: catalog::OpeningCard,
}

#[derive(Serialize)]
pub(crate) struct RemovedContinuation {
    pub name: String,
    pub route: chess::Route,
    pub keep: Option<usize>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RemoveReply {
    pub dataset: String,
    pub request: String,
    pub card: String,
    pub preview: String,
}

#[derive(Deserialize)]
pub(crate) struct RemoveQuery {
    pub dataset: String,
    pub card: String,
    pub version: String,
}

#[derive(Serialize)]
pub(crate) struct RemovalPreview {
    pub basis: String,
    pub affected: Vec<RemovedContinuation>,
    pub removed_cards: usize,
}

pub(crate) fn preview_removal(
    db: &Connection,
    input: RemoveQuery,
    stopped: &dyn Fn() -> bool,
) -> Result<RemovalPreview> {
    let selected = removal_selection(db, &input.dataset, &input.card)?;
    let plan = prepare_change(db, selected.repertoire, selected.color, selected.reply, None, &|| {
        ensure!(!stopped(), crate::optional_read::Unavailable);
        Ok(())
    })?;
    ensure!(plan.old_reply.as_ref().is_some_and(|(_, version)| *version == input.version), Rejected::Stale);
    Ok(RemovalPreview {
        basis: removal_basis(&plan),
        removed_cards: plan.retired_cards.len(),
        affected: plan.impact,
    })
}

fn removal_basis(plan: &ReplyEditPlan) -> String {
    let (card, version) = plan.old_reply.as_ref().expect("single reply removal");
    chess::id(&[
        "remove-opening-basis-v1",
        card,
        version,
        &plan.revision.to_string(),
        &plan.reply_revision.to_string(),
        &plan.head.to_string(),
    ])
}

fn is_token(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn valid_request(request: &str) -> bool {
    request.len() == 36
        && request.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')
            }
        })
}

impl RemoveReply {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            valid_request(&self.request)
                && self.dataset.len() <= 64
                && is_token(&self.card)
                && is_token(&self.preview),
            Rejected::Invalid("Invalid repertoire deletion.".into())
        );
        Ok(())
    }

    pub(crate) fn command_id(&self) -> String {
        chess::id(&[
            "remove-opening-reply-v1",
            &self.dataset,
            &self.request,
            &self.card,
            &self.preview,
        ])
    }

    pub(crate) fn selection(&self, db: &Connection) -> Result<RemovalSelection> {
        self.validate()?;
        removal_selection(db, &self.dataset, &self.card)
    }

    pub(crate) fn prepare_selected(
        &self,
        db: &Connection,
        selected: RemovalSelection,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<ReplyEditPlan> {
        let plan = prepare_change(db, selected.repertoire, selected.color, selected.reply, None, check)?;
        ensure!(removal_basis(&plan) == self.preview, Rejected::Stale);
        Ok(plan)
    }
}

#[derive(Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct BranchQuery {
    pub dataset: String,
    pub repertoire: String,
    pub color: String,
    pub revision: i64,
    pub moves: Vec<String>,
}

#[derive(Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct TrimBranch {
    #[serde(flatten)]
    pub branch: BranchQuery,
    pub request: String,
    pub preview: String,
}

impl BranchQuery {
    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=64).contains(&self.dataset.len())
                && (1..=128).contains(&self.repertoire.len())
                && matches!(self.color.as_str(), "white" | "black")
                && self.revision >= 0
                && (1..=chess::MAX_PLIES).contains(&self.moves.len())
                && self.moves.iter().all(|m| matches!(m.len(), 4 | 5) && m.is_ascii()),
            Rejected::Invalid("Select a saved move to delete.".into())
        );
        Ok(())
    }

    pub(crate) fn basis(&self, plan: &ReplyEditPlan) -> Result<String> {
        Ok(chess::id(&[
            "trim-opening-branch-v1",
            &serde_json::to_string(self)?,
            &plan.head.to_string(),
            &plan.reply_revision.to_string(),
        ]))
    }

    pub(crate) fn prepare(
        &self, tx: &Connection, withheld: &[String], check: &dyn Fn() -> Result<()>,
    ) -> Result<ReplyEditPlan> {
        self.validate()?;
        ensure!(db::dataset(tx)? == self.dataset, Rejected::OtherDataset);
        ensure!(opening_replacement::revision(tx, &self.repertoire)? == self.revision,
            Rejected::Stale);
        let mut board = chess::position("")?;
        let mut shown = BTreeSet::new();
        let (last, prefix) = self.moves.split_last().ok_or(Rejected::Stale)?;
        for movement in prefix {
            check()?;
            let position = chess::position_id(&board);
            ensure!(!withheld.contains(&position), crate::study_disclosure::OpeningAnswerWithheld);
            shown.insert(position);
            let played = chess::parse_move(&board, movement).map_err(|_| Rejected::Stale)?;
            ensure!(chess::uci(played) == *movement, Rejected::Stale);
            board.play_unchecked(played);
        }
        let position = chess::position_id(&board);
        ensure!(!withheld.contains(&position), crate::study_disclosure::OpeningAnswerWithheld);
        ensure!(!crate::opening_edges::support(
            tx, &self.repertoire, &self.color, &position, Some(last), 1
        )?.is_empty(), Rejected::Stale);
        let mut plan = prepare_publication(
            tx, self.repertoire.clone(), self.color.clone(),
            Reply { position, movement: last.clone() }, None, None, check,
        )?;
        plan.affected_positions.extend(shown);
        Ok(plan)
    }
}

impl TrimBranch {
    pub(crate) fn command_id(&self) -> Result<String> {
        self.branch.validate()?;
        ensure!(valid_request(&self.request) && is_token(&self.preview),
            Rejected::Invalid("Preview this branch before deleting it.".into()));
        Ok(chess::id(&["trim-opening-command-v1", &serde_json::to_string(self)?]))
    }
}

impl ReplyEditPlan {
    pub(crate) fn branch_counts(&self, kind: &str, revision: i64) -> serde_json::Value {
        serde_json::json!({
            "kind": kind, "revision": revision,
            "lines": self.impact.len(),
            "removed": self.retired_cards.len(),
            "shared": self.shared_suffix_cards,
            "archived": self.impact.iter().filter(|line| line.keep.is_none()).count(),
        })
    }
}

pub(crate) struct RemovalSelection {
    repertoire: String,
    color: String,
    reply: Reply,
}

impl RemovalSelection {
    pub(crate) fn position(&self) -> &str {
        &self.reply.position
    }
}

fn removal_selection(db: &Connection, dataset: &str, card: &str) -> Result<RemovalSelection> {
    ensure!(
        dataset.len() <= 64 && is_token(card),
        Rejected::Invalid("Invalid opening card.".into())
    );
    ensure!(db::dataset(db)? == dataset, Rejected::OtherDataset);
    let (repertoire, color, position, answers): (String, String, String, String)  = db.query_row(
        "SELECT repertoire_id,color,position_id,answers FROM active_cards WHERE id=?1 AND kind='opening'",
        [card], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).optional()?.ok_or(Rejected::Stale)?;
    let answers: Vec<String> = serde_json::from_str(&answers)?;
    let movement = answers.into_iter().next().ok_or(Rejected::Stale)?;
    let old = Reply { position, movement };
    ensure!(old.card(&repertoire) == card, Rejected::Stale);
    Ok(RemovalSelection { repertoire, color, reply: old })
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

pub(crate) struct ReplySelection {
    repertoire: String,
    color: String,
    pub route: chess::Route,
    start_at: usize,
}

impl ReplaceReply {
    pub fn command_id(&self) -> String {
        let previous = chess::id(&[
            "replace-opening-reply-v1",
            &self.dataset,
            &self.request,
            &self.line_id,
            &self.revision.to_string(),
            &self.ply.to_string(),
            &self.movement,
        ]);
        self.preview.as_ref().map_or_else(|| previous.clone(),
            |preview| chess::id(&["previewed-opening-reply-v1", &previous, preview]))
    }

    pub(crate) fn preview_basis(&self, plan: &ReplyEditPlan) -> String {
        chess::id(&["opening-reply-preview-v1", &self.dataset, &self.line_id,
            &self.request, &self.ply.to_string(), &self.movement, &plan.old_reply.as_ref().expect("single reply replacement").1,
            &plan.revision.to_string(), &plan.head.to_string(), &plan.reply_revision.to_string()])
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            valid_request(&self.request)
                && !self.dataset.is_empty()
                && self.dataset.len() <= 64
                && !self.line_id.is_empty()
                && self.line_id.len() <= 64
                && self.revision >= 0
                && self.ply < chess::MAX_PLIES
                && matches!(self.movement.len(), 4 | 5)
                && self.movement.is_ascii()
                && self.preview.as_deref().is_none_or(is_token),
            Rejected::Invalid("Invalid repertoire reply edit.".into())
        );
        Ok(())
    }

    #[cfg(test)]
    pub fn prepare(
        &self,
        db: &Connection,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<ReplyEditPlan> {
        let tx = db.unchecked_transaction()?;
        let selection = self.selection(&tx)?;
        self.prepare_selected(&tx, selection, check)
    }

    pub(crate) fn selection(&self, tx: &Connection) -> Result<ReplySelection> {
        self.validate()?;
        ensure!(db::dataset(tx)? == self.dataset, Rejected::OtherDataset);
        let (repertoire, color, route, route_bytes, start_at) = tx
            .query_row(
                "SELECT repertoire_id,color,
                        CASE WHEN octet_length(route)<=?2 THEN route END,
                        octet_length(route),start_at
                 FROM authored_openings WHERE id=?1",
                (&self.line_id, catalog::MAX_PUBLISHED_ROUTE_BYTES),
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<usize>>(3)?,
                        row.get::<_, usize>(4)?,
                    ))
                },
            )
            .optional()?
            .ok_or(Rejected::Stale)?;
        let route_bytes = route_bytes.ok_or(catalog::RouteUnavailable)?;
        ensure!(route_bytes <= catalog::MAX_PUBLISHED_ROUTE_BYTES, Rejected::OverBudget);
        let revision = opening_replacement::revision(tx, &repertoire)?;
        ensure!(revision == self.revision, Rejected::Stale);
        Ok(ReplySelection {
            repertoire, color, start_at,
            route: serde_json::from_str(&route.ok_or(catalog::RouteUnavailable)?)?,
        })
    }

    pub(crate) fn prepare_selected(
        &self,
        tx: &Connection,
        selection: ReplySelection,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<ReplyEditPlan> {
        let (board, existing) = self.selected_reply(&selection)?;
        let movement = chess::parse_move(&board, &self.movement)
            .map(chess::uci)
            .map_err(|_| Rejected::Invalid("Play a legal reply at this position.".into()))?;
        ensure!(
            movement == self.movement && movement != existing.movement,
            Rejected::Invalid("Choose a different legal reply at this position.".into())
        );
        let proposed = Reply { position: existing.position.clone(), movement };
        let plan = prepare_change(tx, selection.repertoire, selection.color, existing,
            Some((&self.line_id, proposed)), check)?;
        if let Some(preview) = &self.preview {
            ensure!(self.preview_basis(&plan) == *preview, Rejected::Stale);
        }
        Ok(plan)
    }

    fn selected_reply(
        &self,
        selection: &ReplySelection,
    ) -> Result<(pgn_reader::shakmaty::Chess, Reply)> {
        let Some(original) = selection.route.moves.get(self.ply).filter(|_| self.ply >= selection.start_at) else {
            return Err(Rejected::Invalid("Choose a saved learner move to replace.".into()).into());
        };
        let board = chess::board_at(&selection.route, self.ply)?;
        ensure!(
            chess::color_name(board.turn()) == selection.color,
            Rejected::Invalid("Choose a saved learner move to replace.".into())
        );
        let existing = Reply {
            position: chess::position_id(&board),
            movement: chess::uci(chess::parse_move(&board, original)?),
        };
        Ok((board, existing))
    }
}

fn current_reply_version(tx: &Connection, repertoire: &str, reply: &Reply) -> Result<(String, String)> {
    let card = reply.card(repertoire);
    let current = catalog::current_opening_reply(tx, repertoire, &reply.position)?;
    ensure!(current.is_some_and(|active| !active.quarantined && active.id == card), Rejected::Stale);
    let (epoch, answer): (i64, String) = tx.query_row(
        "SELECT r.epoch,c.answer_version FROM current_opening_catalog_reply r
         JOIN cards c ON c.id=r.card WHERE r.card=?1",
        [&card],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok((card, crate::card_revision::opening_version(epoch, &answer)))
}

fn prepare_change(
    tx: &Connection,
    repertoire: String,
    color: String,
    old: Reply,
    replacement: Option<(&str, Reply)>,
    check: &dyn Fn() -> Result<()>,
) -> Result<ReplyEditPlan> {
    let old_reply = current_reply_version(tx, &repertoire, &old)?;
    prepare_publication(tx, repertoire, color, old, Some(old_reply), replacement, check)
}

// A browser branch is an edge on either side of the board. In particular,
// deleting an opponent move must not retire the learner's preceding reply.
fn prepare_publication(
    tx: &Connection,
    repertoire: String,
    color: String,
    old: Reply,
    old_reply: Option<(String, String)>,
    replacement: Option<(&str, Reply)>,
    check: &dyn Fn() -> Result<()>,
) -> Result<ReplyEditPlan> {
    let revision = opening_replacement::revision(tx, &repertoire)?;
    let reply_revision = opening_catalog::reply_revision(tx, &repertoire)?;
    let head = opening_catalog::head(tx, &repertoire, &color)?;
    let mut suffix = BTreeSet::new();
    let new_card = replacement
        .as_ref()
        .map(|(_, reply)| reply.card(&repertoire));
    let mut impact = Vec::new();
    let mut affected_positions = BTreeSet::new();
    let mut live_lines = Vec::new();
    let standard_start = chess::fen(&chess::position("")?);
    let mut rewritten = BTreeMap::new();
    let mut removed_support = BTreeSet::new();
    let mut surviving_routes = Vec::new();
    let mut surviving_support = Support::new();
    let mut selected_line = None;
    for mut line in saved_lines(tx, &repertoire, &color, check)? {
        let mut replies = Vec::new();
        let mut route_positions = Vec::new();
        let mut cut = None;
        chess::visit_route(&line.route, |ply, board, movement| {
            check()?;
            let position = chess::position_id(board);
            let learner = chess::color_name(board.turn()) == color;
            let movement = chess::uci(movement);
            if (learner || old_reply.is_none()) && cut.is_none() && old.occurs(&position, &movement) {
                cut = Some(ply);
            }
            if learner {
                if ply >= line.start_at {
                    replies.push((Reply { position: position.clone(), movement }.card(&repertoire), ply));
                }
            }
            route_positions.push(position);
            Ok(())
        })?;
        if let Some(ply) = cut {
            affected_positions.extend(route_positions);
            removed_support.extend(replies.iter().map(|(card, _)| card.clone()));
            suffix.extend(replies.iter().filter(|(_, at)| *at >= ply).map(|(card, _)| card.clone()));
            replies.retain(|(_, reply_ply)| *reply_ply < ply);
            let selected = replacement.as_ref().is_some_and(|(id, _)| *id == line.id);
            let archived = match replacement {
                None => replies.is_empty(),
                Some(_) => ply < line.start_at && !selected,
            };
            impact.push(RemovedContinuation {
                name: line.name.clone(),
                route: line.route.clone(),
                keep: (!archived).then_some(ply),
            });
            if archived {
                continue;
            }
            line.start_at = line.start_at.min(ply);
            line.route.moves.truncate(ply);
            if let Some((_, reply)) = &replacement {
                line.route.moves.push(reply.movement.clone());
                replies.push((new_card.clone().expect("replacement card"), ply));
            }
            let plan = catalog::prepare_opening(&catalog::OpeningInput {
                name: line.name,
                color: color.clone(),
                route: line.route.clone(),
                start_at: line.start_at,
            })?;
            let (id, _) = catalog::opening_destination(tx, &plan, Some(&repertoire))?;
            if selected {
                let payload = plan
                    .cards
                    .last()
                    .context("The replacement learner reply is missing")?;
                selected_line = Some(ReplacementReply {
                    card: new_card.clone().expect("replacement card"),
                    line: id.clone(),
                    name: plan.name.clone(),
                    payload: payload.clone(),
                });
                rewritten.insert(id, plan);
            } else {
                rewritten.entry(id).or_insert(plan);
            }
        } else {
            let edge_count = if line.route.fen == standard_start { line.route.moves.len() + 1 } else { 0 };
            live_lines.push((line.id, edge_count));
        }
        for (card, ply) in replies {
            surviving_support
                .entry(card)
                .or_insert((surviving_routes.len(), ply));
        }
        surviving_routes.push(line.route);
    }
    ensure!(
        replacement.is_some() == selected_line.is_some(),
        Rejected::Stale
    );
    ensure!(!impact.is_empty(), Rejected::Stale);
    if let Some((old_card, _)) = &old_reply {
        ensure!(!surviving_support.contains_key(old_card), Rejected::Stale);
    } else {
        // Keep the label of a prefix which is already a saved route.
        for (id, _) in &live_lines {
            rewritten.remove(id);
        }
    }

    let mut retired_cards = Vec::new();
    let mut live_cards = Vec::new();
    let mut context_overrides = BTreeMap::new();
    let mut context_work = 0;
    let mut context_bytes = 0;
    opening_catalog::visit_replies(
        tx,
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
                Some(&(route, ply)) if crosses == Some(true) || crosses.is_none() && discarded => {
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
    if let Some((old_card, _)) = &old_reply {
        ensure!(retired_cards.contains(old_card), Rejected::Stale);
    }
    if let Some(new_card) = new_card {
        let &(route, ply) = surviving_support
            .get(&new_card)
            .context("The replacement reply must have a surviving authored route")?;
        context_overrides.insert(new_card.clone(), context_at(&surviving_routes[route], ply)?);
        live_cards.push(new_card);
    }
    live_cards.sort_unstable();
    live_cards.dedup();
    Ok(ReplyEditPlan {
        repertoire,
        color,
        revision,
        reply_revision,
        head,
        old_reply,
        shared_suffix_cards: suffix.iter().filter(|id| surviving_support.contains_key(*id)).count(),
        destination: selected_line,
        impact,
        affected_positions,
        live_lines,
        rewritten: rewritten.into_iter().collect(),
        live_cards,
        retired_cards,
        context_overrides,
    })
}

fn saved_lines(
    db: &Connection,
    repertoire: &str,
    color: &str,
    check: &dyn Fn() -> Result<()>,
) -> Result<Vec<SavedLine>> {
    let mut statement = db.prepare(
        "SELECT id,name,octet_length(route),start_at FROM authored_openings
         WHERE repertoire_id=?1 AND color=?2 ORDER BY id LIMIT ?3",
    )?;
    let mut rows = statement.query((repertoire, color, catalog::MAX_PUBLISHED_ROUTE_SCAN + 1))?;
    let mut payload = db.prepare_cached(
        "SELECT CASE WHEN octet_length(route)<=?2 THEN route END
         FROM authored_openings WHERE id=?1",
    )?;
    let mut lines = Vec::new();
    let mut remaining_bytes = MAX_ROUTE_BYTES;
    let mut plies = 0;
    let mut context_work = 0;
    while let Some(row) = rows.next()? {
        check()?;
        ensure!(lines.len() < catalog::MAX_PUBLISHED_ROUTE_SCAN, Rejected::OverBudget);
        let id: String = row.get(0)?;
        let size = row.get::<_, Option<usize>>(2)?.ok_or(catalog::RouteUnavailable)?;
        ensure!(size <= remaining_bytes, Rejected::OverBudget);
        let mut addressed = payload.query((&id, remaining_bytes))?;
        let source = addressed.next()?.ok_or(catalog::RouteUnavailable)?;
        let source = source.get_ref(0)?.as_str()?;
        let route: chess::Route = serde_json::from_str(source)?;
        remaining_bytes -= size;
        plies += route.moves.len();
        context_work += route.moves.len().pow(2);
        ensure!(
            plies <= MAX_PLIES && context_work <= MAX_CONTEXT_WORK,
            Rejected::OverBudget
        );
        lines.push(SavedLine {
            id,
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

    #[test]
    fn reply_edit_bounds_the_selected_and_other_published_routes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = db::Database::init(&temp.path().join("route-budget.sqlite3"))?;
        let root = authored(&db, "Root", "e2e4 e7e5", 0, None)?;
        let sibling = authored(&db, "Branch", "e2e4 c7c5", 0, Some(&root))?;
        let command = ReplaceReply {
            preview: None,
            dataset: db::dataset(&db)?,
            request: "ead61288-10fb-4c48-9e72-ed5534454bb0".into(),
            line_id: root.clone(),
            revision: opening_replacement::revision(&db, &root)?,
            ply: 0,
            movement: "d2d4".into(),
        };
        let initial = db.total_changes();
        command.prepare(&db, &|| Ok(()))?;
        assert_eq!(db.total_changes(), initial);
        let padding = " ".repeat(MAX_ROUTE_BYTES);
        for line in [&root, &sibling] {
            let original: String = db.query_row(
                "SELECT canonical_route FROM openings WHERE id=?1",
                [line],
                |row| row.get(0),
            )?;
            db.execute(
                "UPDATE openings SET canonical_route=canonical_route || ?2 WHERE id=?1",
                (line, &padding),
            )?;
            let writes = db.total_changes();
            assert!(matches!(
                command.prepare(&db, &|| Ok(())),
                Err(error) if matches!(error.downcast_ref::<Rejected>(), Some(Rejected::OverBudget))
            ));
            assert_eq!(db.total_changes(), writes);
            db.execute("UPDATE openings SET canonical_route=?2 WHERE id=?1", (line, original))?;
        }
        Ok(())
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
            preview: None,
            dataset: db::dataset(&db)?,
            request: "ead61288-10fb-4c48-9e72-ed5534454bb0".into(),
            line_id: repertoire.clone(),
            revision: opening_replacement::revision(&db, &repertoire)?,
            ply: 4,
            movement: "d2d3".into(),
        };
        let edit = command.prepare(&db, &|| Ok(()))?;
        assert_eq!(db.total_changes(), before);
        assert_eq!(edit.old_reply.as_ref().unwrap().0, old_card);
        assert_eq!(edit.destination.as_ref().unwrap().name, "First route");
        assert_eq!(edit.live_lines, [(independent_id, 10)]);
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
        assert_ne!(
            edit.destination.as_ref().unwrap().card,
            alternate.destination.as_ref().unwrap().card
        );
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
            preview: None,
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
            preview: None,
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
        assert_eq!(plan.rewritten[0].0, plan.destination.as_ref().unwrap().line);
        assert_eq!(plan.rewritten[0].1.name, "Selected route");
        assert_eq!(plan.retired_cards.len(), 3);
        assert_eq!(
            plan.live_cards,
            [plan.destination.as_ref().unwrap().card.clone()]
        );
        Ok(())
    }
}
