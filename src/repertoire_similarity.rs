//! Read-only similarity evidence for one repertoire's authored replies.
use crate::{catalog, chess, db};
use anyhow::ensure;
use pgn_reader::shakmaty::{ByColor, ByRole, Chess, Position, san::SanPlus};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const MAX_REPLIES: usize = 16_384;
const DEFAULT_RESULTS: usize = 5;

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Error {
    InvalidRequest,
    InvalidSnapshot,
    WorkLimit,
    Unavailable,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Error {}

pub struct PositionIr(Chess);

impl PositionIr {
    pub fn parse(fen: &str) -> Result<Self, Error> {
        let board = chess::strict_position(fen).map_err(|_| Error::InvalidRequest)?;
        Ok(Self(board))
    }
}

#[derive(Serialize)]
pub struct Basis {
    dataset: String,
    repertoire_id: String,
    color: String,
    reply_revision: i64,
}

#[cfg_attr(test, derive(Serialize))]
pub struct RepertoireIr {
    basis: Basis,
    replies: Vec<Reply>,
}

#[cfg_attr(test, derive(Serialize))]
struct Reply {
    fen: String,
    movement: String,
    answer_version: String,
}

#[derive(Serialize)]
pub struct Analysis {
    position_id: String,
    basis: Basis,
    ranking_version: u8,
    #[serde(flatten)]
    outcome: Outcome,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Outcome {
    Ranked { moves: Vec<Candidate> },
    OpponentToMove,
    Terminal { outcome: Terminal },
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Terminal {
    Checkmate { winner: &'static str },
    Stalemate,
}

#[derive(Clone, Serialize)]
pub struct Candidate {
    pub first_move: String,
    pub san: String,
    pub distance: u32,
    pub example: Example,
}

#[derive(Clone, Serialize)]
pub struct Example {
    pub position_id: String,
    pub fen: String,
    pub answer_version: String,
}

struct Fingerprint {
    pawns: [u64; 2],
    pieces: [u64; 10],
    castles: u64,
    en_passant: Option<pgn_reader::shakmaty::Square>,
}

impl Fingerprint {
    fn of(board: &Chess) -> Self {
        let pieces = ByColor::new_with(|color| {
            ByRole::new_with(|role| board.board().by_piece(role.of(color)).0)
        });
        let mut other = pieces.into_iter().flat_map(|roles| {
            [
                roles.knight,
                roles.bishop,
                roles.rook,
                roles.queen,
                roles.king,
            ]
        });
        Self {
            pawns: [pieces.white.pawn, pieces.black.pawn],
            pieces: std::array::from_fn(|_| other.next().expect("two sets of five roles")),
            castles: board.castles().castling_rights().0,
            en_passant: board.legal_ep_square(),
        }
    }

    fn pawn_distance(&self, other: &Self) -> u32 {
        3 * ((self.pawns[0] ^ other.pawns[0]).count_ones()
            + (self.pawns[1] ^ other.pawns[1]).count_ones())
    }

    fn other_distance(&self, other: &Self, limit: u32) -> u32 {
        let mut distance = (self.castles ^ other.castles).count_ones()
            + u32::from(self.en_passant != other.en_passant);
        for i in 0..self.pieces.len() {
            distance += (self.pieces[i] ^ other.pieces[i]).count_ones();
            if distance > limit {
                break;
            }
        }
        distance
    }

    fn distance(&self, other: &Self) -> u32 {
        self.pawn_distance(other) + self.other_distance(other, u32::MAX)
    }
}

pub fn close_enough(first: &str, second: &str) -> Result<bool, Error> {
    let first = PositionIr::parse(first)?;
    let second = PositionIr::parse(second)?;
    Ok(Fingerprint::of(&first.0).distance(&Fingerprint::of(&second.0)) <= MAX_DISTANCE)
}

const SCAN_REPLIES: usize = 8192;
const SCAN_PAIRS: usize = 24;
const MAX_DISTANCE: u32 = 8;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairCursor {
    pub distance: u32,
    pub positions: [String; 2],
}

pub struct SimilarReply {
    pub position: String,
    pub fen: String,
    pub movement: String,
}

pub struct SimilarPair {
    pub distance: u32,
    pub replies: [SimilarReply; 2],
}

pub struct SimilarPairs {
    pub positions: usize,
    pub matches: usize,
    pub next: Option<PairCursor>,
    pub pairs: Vec<SimilarPair>,
}

pub fn scan_snapshot(
    db: &Connection,
    repertoire: &str,
    color: &str,
) -> anyhow::Result<RepertoireIr> {
    snapshot_with_limit(db, repertoire, color, SCAN_REPLIES)
}

/// Scan distinct authored positions with different replies in structural order.
pub fn close_pairs(
    input: RepertoireIr,
    after: Option<PairCursor>,
    stopped: &dyn Fn() -> bool,
) -> Result<SimilarPairs, Error> {
    let mut positions = BTreeMap::new();
    for reply in input.replies {
        if stopped() {
            return Err(Error::Unavailable);
        }
        let PositionIr(board) =
            PositionIr::parse(&reply.fen).map_err(|_| Error::InvalidSnapshot)?;
        let position = chess::position_id(&board);
        if positions
            .insert(position, (reply, Fingerprint::of(&board)))
            .is_some()
        {
            return Err(Error::InvalidSnapshot);
        }
    }
    let positions: Vec<_> = positions.into_iter().collect();
    let after = after
        .map(|cursor| {
            let index = |position: &String| {
                positions
                    .binary_search_by(|(id, _)| id.cmp(position))
                    .map_err(|_| Error::InvalidRequest)
            };
            let [left, right] = [index(&cursor.positions[0])?, index(&cursor.positions[1])?];
            if left >= right || cursor.distance > MAX_DISTANCE {
                return Err(Error::InvalidRequest);
            }
            Ok((cursor.distance, left, right))
        })
        .transpose()?;
    // Every pair of pawn structures has one pawn distance. Test this
    // lower bound before crossing the position lists within those groups.
    let mut by_pawns = BTreeMap::<_, Vec<usize>>::new();
    for (index, (_, (_, features))) in positions.iter().enumerate() {
        by_pawns.entry(features.pawns).or_default().push(index);
    }
    let groups: Vec<_> = by_pawns.into_values().collect();
    let mut nearest = std::collections::BinaryHeap::new();
    let mut matches = 0;
    let mut remaining = 0;
    for (left_group, a_group) in groups.iter().enumerate() {
        if stopped() {
            return Err(Error::Unavailable);
        }
        let a_features = &positions[a_group[0]].1.1;
        for (offset, b_group) in groups[left_group..].iter().enumerate() {
            let b_features = &positions[b_group[0]].1.1;
            let pawns = a_features.pawn_distance(b_features);
            if pawns > MAX_DISTANCE {
                continue;
            }
            for (index, &a) in a_group.iter().enumerate() {
                if stopped() {
                    return Err(Error::Unavailable);
                }
                let (reply, features) = &positions[a].1;
                let start = if offset == 0 { index + 1 } else { 0 };
                for &b in &b_group[start..] {
                    let (other_reply, other) = &positions[b].1;
                    if reply.movement == other_reply.movement {
                        continue;
                    }
                    let distance = pawns + features.other_distance(other, MAX_DISTANCE - pawns);
                    if distance > MAX_DISTANCE {
                        continue;
                    }
                    matches += 1;
                    let candidate = (distance, a.min(b), a.max(b));
                    if after.is_some_and(|cursor| candidate <= cursor) {
                        continue;
                    }
                    remaining += 1;
                    if nearest.len() < SCAN_PAIRS {
                        nearest.push(candidate);
                    } else if let Some(mut worst) = nearest.peek_mut()
                        && candidate < *worst
                    {
                        *worst = candidate;
                    }
                }
            }
        }
    }
    let next = (remaining > SCAN_PAIRS).then(|| {
        let &(distance, left, right) = nearest.peek().expect("full page");
        PairCursor {
            distance,
            positions: [positions[left].0.clone(), positions[right].0.clone()],
        }
    });
    let pairs = nearest
        .into_sorted_vec()
        .into_iter()
        .map(|(distance, left, right)| SimilarPair {
            distance,
            replies: [left, right].map(|index| {
                let (position, (reply, _)) = &positions[index];
                SimilarReply {
                    position: position.clone(),
                    fen: reply.fen.clone(),
                    movement: reply.movement.clone(),
                }
            }),
        })
        .collect();
    Ok(SimilarPairs {
        positions: positions.len(),
        matches,
        next,
        pairs,
    })
}

pub fn all_candidates(
    position: PositionIr,
    repertoire: RepertoireIr,
    withheld: &[String],
    cancelled: impl Fn() -> bool,
) -> Result<Vec<Candidate>, Error> {
    match analyze_all(position, repertoire, false, None, withheld, cancelled)?.outcome {
        Outcome::Ranked { moves } => Ok(moves),
        Outcome::OpponentToMove | Outcome::Terminal { .. } => Ok(Vec::new()),
    }
}

fn analyze_all(
    PositionIr(board): PositionIr,
    repertoire: RepertoireIr,
    other_positions: bool,
    mut nearby: Option<&mut Vec<Candidate>>,
    withheld: &[String],
    cancelled: impl Fn() -> bool,
) -> Result<Analysis, Error> {
    if !matches!(repertoire.basis.color.as_str(), "white" | "black")
        || repertoire.basis.dataset.is_empty()
        || repertoire.basis.repertoire_id.is_empty()
        || repertoire.basis.reply_revision < 0
    {
        return Err(Error::InvalidSnapshot);
    }
    if repertoire.replies.len() > MAX_REPLIES {
        return Err(Error::WorkLimit);
    }
    let legal: BTreeMap<_, _> = board
        .legal_moves()
        .into_iter()
        .map(|movement| (chess::uci(movement), movement))
        .collect();
    let features = Fingerprint::of(&board);
    let reviewed_position = chess::position_id(&board);
    let mut best: BTreeMap<String, Candidate> = BTreeMap::new();
    let mut authored = BTreeMap::new();
    for reply in repertoire.replies {
        if cancelled() {
            return Err(Error::Unavailable);
        }
        let PositionIr(example) =
            PositionIr::parse(&reply.fen).map_err(|_| Error::InvalidSnapshot)?;
        let example_move =
            chess::parse_move(&example, &reply.movement).map_err(|_| Error::InvalidSnapshot)?;
        if chess::color_name(example.turn()) != repertoire.basis.color
            || chess::uci(example_move) != reply.movement
            || reply.answer_version.is_empty()
        {
            return Err(Error::InvalidSnapshot);
        }
        let position_id = chess::position_id(&example);
        let saved = (reply.movement.clone(), reply.answer_version.clone());
        if authored
            .insert(position_id.clone(), saved.clone())
            .is_some_and(|prev| prev != saved)
        {
            return Err(Error::InvalidSnapshot);
        }
        if board.turn() != example.turn() || (other_positions && position_id == reviewed_position)
            || withheld.contains(&position_id) {
            continue;
        }
        let score = features.distance(&Fingerprint::of(&example));
        let legal_move = legal.get(&reply.movement).copied().filter(|_| {
            best.get(&reply.movement).is_none_or(|old| {
                (score, &position_id) < (old.distance, &old.example.position_id)
            })
        });
        let nearby_index = nearby.as_deref().filter(|_| score <= MAX_DISTANCE)
            .map(|results| results.partition_point(|old| {
                (old.distance, &old.example.position_id) < (score, &position_id)
            })).filter(|index| *index < 10);
        if legal_move.is_none() && nearby_index.is_none() {
            continue;
        }
        let witness = Example {
            position_id,
            fen: chess::fen(&example),
            answer_version: reply.answer_version,
        };
        if let (Some(results), Some(index)) = (nearby.as_deref_mut(), nearby_index) {
            results.insert(index, Candidate {
                first_move: reply.movement.clone(),
                san: SanPlus::from_move(example, example_move).to_string(),
                distance: score,
                example: witness.clone(),
            });
            results.truncate(10);
        }
        if let Some(movement) = legal_move {
            best.insert(reply.movement.clone(), Candidate {
                first_move: reply.movement,
                san: SanPlus::from_move(board.clone(), movement).to_string(),
                distance: score,
                example: witness,
            });
        }
    }
    let outcome = if legal.is_empty() {
        Outcome::Terminal {
            outcome: if board.is_check() {
                Terminal::Checkmate {
                    winner: chess::color_name(!board.turn()),
                }
            } else {
                Terminal::Stalemate
            },
        }
    } else if chess::color_name(board.turn()) != repertoire.basis.color {
        Outcome::OpponentToMove
    } else {
        let mut moves: Vec<_> = best.into_values().collect();
        moves.sort_by(|a, b| (a.distance, &a.first_move).cmp(&(b.distance, &b.first_move)));
        Outcome::Ranked { moves }
    };
    Ok(Analysis {
        position_id: reviewed_position,
        basis: repertoire.basis,
        ranking_version: 1,
        outcome,
    })
}

pub fn snapshot(db: &Connection, repertoire_id: &str, color: &str) -> anyhow::Result<RepertoireIr> {
    snapshot_with_limit(db, repertoire_id, color, MAX_REPLIES)
}

fn snapshot_with_limit(
    db: &Connection,
    repertoire_id: &str,
    color: &str,
    limit: usize,
) -> anyhow::Result<RepertoireIr> {
    catalog::existing_repertoire(db, repertoire_id, color).map_err(|error| {
        if error.is::<catalog::MissingRepertoire>() {
            Error::InvalidRequest.into()
        } else {
            error
        }
    })?;
    let basis = Basis {
        dataset: db::dataset(db)?,
        repertoire_id: repertoire_id.into(),
        color: color.into(),
        reply_revision: catalog::authored_reply_revision(db, repertoire_id)?,
    };
    let mut query = db.prepare(
        "SELECT c.fen,p.answers,p.answer_version FROM active_opening_position p
         CROSS JOIN cards c ON c.id=p.id
         WHERE (p.repertoire_id,p.color)=(?1,?2)
         ORDER BY p.position_id LIMIT ?3",
    )?;
    let mut rows = query.query((repertoire_id, color, limit + 1))?;
    let mut replies = Vec::new();
    while let Some(row) = rows.next()? {
        if replies.len() == limit {
            return Err(Error::WorkLimit.into());
        }
        let fen = row.get_ref(0)?.as_str()?;
        let answers = row.get_ref(1)?.as_str()?;
        let answer_version = row.get_ref(2)?.as_str()?;
        // Canonical rows fit below the byte budget even at the row limit.
        if fen.len() > 256
            || answers.len() > 32
            || answer_version.len() > 128
            || ![fen, answer_version].into_iter().all(|value| {
                value.bytes().all(|byte| {
                    byte == b' ' || (byte.is_ascii_graphic() && !matches!(byte, b'"' | b'\\'))
                })
            })
        {
            return Err(Error::InvalidSnapshot.into());
        }
        let [movement]: [String; 1] =
            serde_json::from_str(answers).map_err(|_| Error::InvalidSnapshot)?;
        replies.push(Reply {
            fen: fen.into(),
            movement,
            answer_version: answer_version.into(),
        });
    }
    if basis.dataset.len() > 256 || basis.repertoire_id.len() > 256 {
        return Err(Error::InvalidSnapshot.into());
    }
    Ok(RepertoireIr {
        basis,
        replies,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowseRequest {
    dataset: String,
    fen: String,
    repertoire_id: String,
    color: String,
    #[serde(default)]
    other_positions: bool,
    #[serde(default)]
    nearby: bool,
    #[serde(default)]
    all_repertoires: bool,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Coverage {
    Gap,
    Saved { first_move: String },
    Conflict,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BrowseStatus {
    DatasetChanged,
    Withheld,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum BrowseReply {
    Unavailable {
        status: BrowseStatus,
    },
    Evidence {
        #[serde(flatten)]
        analysis: Analysis,
        coverage: Coverage,
        #[serde(skip_serializing_if = "Option::is_none")]
        current: Option<crate::catalog::OpeningReplyTarget>,
        #[serde(skip_serializing_if = "Option::is_none")]
        nearby: Option<Vec<NearbyExample>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        nearby_distance: Option<u32>,
    },
}

#[derive(Serialize)]
pub(crate) struct NearbyExample {
    #[serde(flatten)]
    candidate: Candidate,
    target: crate::catalog::OpeningReplyTarget,
}

impl BrowseRequest {
    pub(crate) fn matches_dataset(&self, db: &Connection) -> anyhow::Result<bool> {
        Ok(db::dataset(db)? == self.dataset)
    }

    pub(crate) fn read(
        self,
        db: &Connection,
        withheld: &[String],
        stopped: &dyn Fn() -> bool,
    ) -> anyhow::Result<BrowseReply> {
        let position = PositionIr::parse(&self.fen)?;
        let id = chess::position_id(&position.0);
        if withheld.contains(&id) {
            return Ok(BrowseReply::Unavailable { status: BrowseStatus::Withheld });
        }
        let snapshot = snapshot(db, &self.repertoire_id, &self.color)?;
        ensure!(!self.all_repertoires || (self.other_positions && !self.nearby), Error::InvalidRequest);
        let mut remaining = MAX_REPLIES - snapshot.replies.len();
        let coverage = match catalog::current_opening_reply(db, &self.repertoire_id, &id)? {
            None => Coverage::Gap,
            Some(reply) if reply.quarantined => Coverage::Conflict,
            Some(reply) => {
                let [first_move]: [String; 1] =
                    serde_json::from_str(&reply.answers).map_err(|_| Error::InvalidSnapshot)?;
                Coverage::Saved { first_move }
            }
        };
        let scope = (self.repertoire_id.as_str(), self.color.as_str());
        let on_repertoire_turn = chess::color_name(position.0.turn()) == self.color;
        let current = if self.nearby && on_repertoire_turn {
            catalog::opening_comparison_target(db, scope, &id, None)?
        } else {
            None
        };
        let mut examples = Vec::new();
        let mut analysis = analyze_all(
            position, snapshot, self.other_positions || self.nearby,
            (self.nearby && on_repertoire_turn).then_some(&mut examples), withheld, stopped,
        )?;
        if self.all_repertoires && let Outcome::Ranked { moves } = &mut analysis.outcome {
            let mut best: BTreeMap<String, Candidate> = moves.drain(..)
                .map(|move_| (move_.first_move.clone(), move_)).collect();
            let mut after = String::new();
            let mut visited = 0;
            while let Some(repertoire) = catalog::next_repertoire(db, &self.color, &after)? {
                ensure!(!stopped(), Error::Unavailable);
                visited += 1;
                ensure!(visited <= 128, Error::WorkLimit);
                if repertoire != self.repertoire_id {
                    let source = snapshot_with_limit(db, &repertoire, &self.color, remaining)?;
                    remaining -= source.replies.len();
                    let target = PositionIr::parse(&self.fen)?;
                    if let Outcome::Ranked { moves } = analyze_all(target, source, false, None, withheld, stopped)?.outcome {
                        for move_ in moves {
                            if best.get(&move_.first_move).is_none_or(|existing| {
                                (move_.distance, &move_.example.position_id) < (existing.distance, &existing.example.position_id)
                            }) {
                                best.insert(move_.first_move.clone(), move_);
                            }
                        }
                    }
                }
                after = repertoire;
            }
            *moves = best.into_values().collect();
            moves.sort_by(|a, b| (a.distance, &a.first_move).cmp(&(b.distance, &b.first_move)));
        }
        if !self.nearby && !self.other_positions
            && let Outcome::Ranked { moves } = &mut analysis.outcome
        {
            moves.truncate(DEFAULT_RESULTS);
        }
        let nearby = if self.nearby {
            let mut matches = Vec::with_capacity(examples.len());
            for candidate in examples {
                if stopped() {
                    return Err(Error::Unavailable.into());
                }
                if let Some(target) = catalog::opening_comparison_target(
                    db, scope, &candidate.example.position_id, Some(&candidate.example.answer_version),
                )? {
                    matches.push(NearbyExample { candidate, target });
                }
            }
            Some(matches)
        } else {
            None
        };
        Ok(BrowseReply::Evidence {
            analysis, coverage, current, nearby,
            nearby_distance: self.all_repertoires.then_some(MAX_DISTANCE),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PositionReplyRequest {
    pub dataset: String,
    pub fen: String,
    pub repertoire: String,
    pub color: String,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum PositionReply {
    Saved { first_move: String, target: catalog::OpeningReplyTarget },
    Empty,
    Withheld,
    DatasetChanged,
}

impl PositionReplyRequest {
    pub(crate) fn read(
        &self,
        db: &Connection,
        withheld: &[String],
    ) -> anyhow::Result<PositionReply> {
        let board = PositionIr::parse(&self.fen)?.0;
        if chess::color_name(board.turn()) != self.color {
            return Ok(PositionReply::Empty);
        }
        let id = chess::position_id(&board);
        if withheld.contains(&id) {
            return Ok(PositionReply::Withheld);
        }
        let scope = (self.repertoire.as_str(), self.color.as_str());
        let Some(target) = catalog::opening_comparison_target(db, scope, &id, None)? else {
            return Ok(PositionReply::Empty);
        };
        let reply = catalog::opening_comparison_reply(db, &target)?.ok_or(Error::InvalidSnapshot)?;
        Ok(PositionReply::Saved { first_move: reply.movement, target })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const START: &str = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
    const AFTER_E5: &str = "rnbqkbnr/pppp1ppp/8/4p3/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2";
    const AFTER_C5: &str = "rnbqkbnr/pp1ppppp/8/2p5/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2";

    fn query(fen: &str, rows: &[(&str, &str)]) -> (bool, Value) {
        let repertoire = RepertoireIr {
            basis: Basis {
                dataset: "test".into(),
                repertoire_id: "test".into(),
                color: "white".into(),
                reply_revision: 3,
            },
            replies: rows.iter().map(|(fen, movement)| Reply {
                fen: (*fen).into(),
                movement: (*movement).into(),
                answer_version: "test".into(),
            }).collect(),
        };
        match PositionIr::parse(fen)
            .and_then(|position| analyze_all(position, repertoire, false, None, &[], || false))
        {
            Ok(result) => (true, serde_json::to_value(result).unwrap()),
            Err(error) => (false, json!({"error": error})),
        }
    }

    #[test]
    fn ranks_the_closest_example_once_per_legal_saved_move() {
        let clock_variant = AFTER_C5.replace("0 2", "1 4");
        let rows = [
            (START, "e2e4"),
            (START, "e2e4"),
            (AFTER_E5, "g1f3"),
            (&clock_variant, "d2d4"),
        ];
        let (success, result) = query(AFTER_C5, &rows);
        assert!(success);
        let moves = result["moves"].as_array().unwrap();
        assert_eq!(moves.len(), 2);
        assert_eq!(moves[0]["first_move"], "d2d4");
        assert_eq!(moves[0]["distance"], 0);
        assert_eq!(moves[1]["san"], "Nf3");
        assert_eq!(moves[1]["distance"], 12);
        let (_, result) = query(START, &[(AFTER_E5, "g1f3"), (AFTER_C5, "g1f3")]);
        assert_eq!(result["moves"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn all_repertoires_can_match_an_exact_position_owned_by_another_book() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let db = crate::Database::init(&root.path().join("similar.sqlite"))?;
        let save = |name: &str, pgn: &str, start_at| {
            catalog::save_opening(&db, &catalog::OpeningInput {
                name: name.into(), color: "white".into(), start_at,
                route: chess::parse_gap_pgn(pgn)?.main,
            }, None)
        };
        let current = save("Current", "1. e4 e5 2. Nf3", 2)?;
        save("Another book", "1. e4 c5 2. c3", 2)?;
        let analyze = |all_repertoires| -> anyhow::Result<serde_json::Value> {
            let request = BrowseRequest {
                dataset: db::dataset(&db)?, fen: AFTER_C5.into(), repertoire_id: current.clone(),
                color: "white".into(), other_positions: true, nearby: false, all_repertoires,
            };
            Ok(serde_json::to_value(request.read(&db, &[], &|| false)?)?)
        };
        let scoped = analyze(false)?;
        assert!(scoped["moves"].as_array().unwrap().iter().all(|m| m["first_move"] != "c2c3"));
        let cross = analyze(true)?;
        assert_eq!(cross["moves"][0]["first_move"], "c2c3");
        assert_eq!(cross["moves"][0]["distance"], 0);
        assert_eq!(cross["nearby_distance"], MAX_DISTANCE);
        Ok(())
    }

    #[test]
    fn distinguishes_empty_terminal_and_invalid() {
        assert_eq!(query(START, &[]).1["moves"], json!([]));
        let mate = "7k/6Q1/6K1/8/8/8/8/8 b - - 0 1";
        assert_eq!(
            query(mate, &[]).1["outcome"],
            json!({"kind":"checkmate","winner":"white"})
        );
        let (success, error) = query(START, &[(START, "e2e5")]);
        assert!(!success);
        assert_eq!(error["error"], "invalid_snapshot");
    }

    #[test]
    fn compares_exact_special_move_identity() {
        let castle = "r3k2r/8/8/8/8/8/8/R3K2R w KQkq - 0 1";
        assert_eq!(
            query(castle, &[(castle, "e1g1")]).1["moves"][0]["first_move"],
            "e1g1"
        );
        let check = "7k/P7/8/8/8/8/8/7K w - - 0 1";
        assert_eq!(
            query(check, &[(check, "a7a8q")]).1["moves"][0]["san"],
            "a8=Q+"
        );
        let promotion = "7k/P7/8/8/8/8/8/7K w - - 0 1";
        assert_eq!(
            query(promotion, &[(promotion, "a7a8n")]).1["moves"][0]["first_move"],
            "a7a8n"
        );
    }

    #[test]
    fn rejects_variant_encoding_and_zero_fullmove() {
        let variant = START.replace("RNBQKBNR", "RNBQKBNR[N]");
        let zero = START.replace("0 1", "0 0");
        for fen in [&variant, &zero] {
            let (success, reply) = query(fen, &[]);
            assert!(!success);
            assert_eq!(reply["error"], "invalid_request");
            let (success, reply) = query(START, &[(fen, "e2e4")]);
            assert!(!success);
            assert_eq!(reply["error"], "invalid_snapshot");
        }
    }
}
