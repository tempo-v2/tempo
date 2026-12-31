pub(crate) mod evidence;
pub(crate) mod limit;
pub(crate) mod exchanges;

pub mod forks;
pub(crate) mod line_tactics;
pub(crate) mod mates;

use anyhow::{Context, Result, bail, ensure};
use pgn_reader::shakmaty::{
    CastlingMode, Chess, Color, EnPassantMode, Move, Position, Role, Square, fen::Fen, uci::UciMove,
};
use pgn_reader::{RawTag, Reader, SanPlus, Visitor};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::{self, Read},
    ops::ControlFlow,
    time::Instant,
};

/// Candidate geometry for the supported ordinary material families.
pub(crate) struct MaterialCandidates {
    pub captures: Vec<String>,
    pub forks: Vec<forks::ForkRoot>,
    pub lines: Vec<line_tactics::Root>,
}
pub(crate) fn material_candidates(board: &Chess, deadline: Instant) -> Result<MaterialCandidates> {
    let captures = board.legal_moves().into_iter()
        .filter(|&movement| clean_piece_capture(board, movement)
            && !board.clone().play(movement).expect("legal capture").is_stalemate())
        .map(uci).collect();
    let forks = forks::roots(board, deadline)?;
    let mut lines = Vec::new();
    for family in [line_tactics::Family::Pin, line_tactics::Family::Skewer, line_tactics::Family::Discovery] {
        lines.extend(line_tactics::roots(board, family, deadline)?);
    }
    Ok(MaterialCandidates { captures,forks,lines })
}

pub const MAX_PLIES: usize = 1024;
const MODE: CastlingMode = CastlingMode::Standard;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Route {
    pub fen: String,
    pub moves: Vec<String>,
}

#[derive(Clone, Copy)]
pub(crate) enum PuzzleTheme {
    MateInOne,
    MateInTwo,
    HangingPiece,
    WinningExchange,
    Fork(forks::ForkPiece),
    Line(line_tactics::Kind),
    Unclassified,
}

impl PuzzleTheme {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::MateInOne => "Mate in 1",
            Self::MateInTwo => "Mate in 2",
            Self::HangingPiece => "Hanging piece",
            Self::WinningExchange => "Winning exchange",
            Self::Fork(piece) => piece.label(),
            Self::Line(kind) => kind.label(),
            Self::Unclassified => "Unclassified",
        }
    }
}

/// Recover a theme only when the exact canonical route exhibits that motif.
pub(crate) fn recover_material_theme(
    board: &Chess,
    movement: Move,
    moves: &[String],
    deadline: Instant,
) -> Result<PuzzleTheme> {
    use line_tactics::{Kind, Root};

    let mut theme = None;
    for kind in [
        Kind::Skewer,
        Kind::Pin,
        Kind::DiscoveredCheck,
        Kind::DiscoveredAttack,
    ] {
        let root = Root {
            movement: moves[0].clone(),
            kind,
        };
        if line_tactics::prove(board, &root, deadline)?
            .is_some_and(|proof| proof.payoff.movements == moves)
            && theme.replace(PuzzleTheme::Line(kind)).is_some()
        {
            return Ok(PuzzleTheme::Unclassified);
        }
    }

    if matches!(moves.len(), 3 | 5)
        && let Some(fork) = forks::root_for_move(board, movement, deadline)?
        && let Some(draft) = forks::payoff(board, &fork, deadline)?
        && draft.movements[..2] == moves[..2]
        && let Some(proof) = forks::scored_capture(board, &moves[..2], &moves[2], deadline)?
        && (proof.movements == moves
            || (moves.len() == 5
                && proof.movements.len() == 5
                && proof.movements[..4] == moves[..4]
                && proof.endings.contains(&moves[4])))
    {
        return Ok(if theme.is_some() {
            PuzzleTheme::Unclassified
        } else {
            PuzzleTheme::Fork(fork.piece)
        });
    }
    if let Some(theme) = theme {
        return Ok(theme);
    }

    Ok(
        if moves.len() == 1
            && clean_piece_capture(board, movement)
            && !board.clone().play(movement)?.is_game_over()
        {
            PuzzleTheme::HangingPiece
        } else {
            PuzzleTheme::Unclassified
        },
    )
}

/// The exact position and moves already disclosed by the decision owner.
pub(crate) struct MoveContext {
    pub fen: String,
    pub movement: String,
    pub played: Option<String>,
}

/// Address of one normalized move available for background analysis.
pub(crate) struct PublishedMove {
    pub row: i64,
    pub index: usize,
    pub position: Option<(String, String)>,
}

#[derive(Debug)]
pub struct Pgn {
    pub tags: BTreeMap<String, String>,
    pub main: Route,
    pub variations: Vec<Route>,
    pub finished: bool,
    pub terminal_outcome: Option<pgn_reader::Outcome>,
    moves_read: usize,
}

pub fn position(fen: &str) -> Result<Chess> {
    if fen.trim().is_empty() {
        return Ok(Chess::default());
    }
    Ok(fen.parse::<Fen>()?.into_position(MODE)?)
}

pub fn strict_position(fen: &str) -> Result<Chess> {
    let fields = fen.split_ascii_whitespace();
    if fen.len() > 256
        || !fen
            .bytes()
            .all(|byte| byte == b' ' || (byte.is_ascii_graphic() && byte != b'_'))
        || fields.clone().count() != 6
    {
        bail!("Invalid standard FEN");
    }
    let mut counters = fields.clone().rev();
    let fullmove = counters.next().unwrap_or_default();
    let halfmove = counters.next().unwrap_or_default();
    if !fullmove.bytes().all(|byte| byte.is_ascii_digit())
        || !fullmove.bytes().any(|byte| byte != b'0')
        || !halfmove.bytes().all(|byte| byte.is_ascii_digit())
    {
        bail!("Invalid standard FEN");
    }
    let board = position(fen)?;
    // The generic parser also accepts variant FEN and normalizes its fields.
    let standard = self::fen(&board);
    if fields
        .step_by(2)
        .take(2)
        .ne(standard.split_ascii_whitespace().step_by(2).take(2))
    {
        bail!("Invalid standard FEN");
    }
    Ok(board)
}

pub fn fen(board: &Chess) -> String {
    Fen::from_position(board, EnPassantMode::Legal).to_string()
}

pub enum PassUnavailable {
    Terminal,
    InCheck,
    Invalid,
}

pub fn position_after_pass(board: &Chess) -> Result<Chess, PassUnavailable> {
    if board.is_game_over() {
        return Err(PassUnavailable::Terminal);
    }
    if board.is_check() {
        return Err(PassUnavailable::InCheck);
    }
    // Swapping turns clears en passant. The hypothetical pass changes no
    // pieces, castling rights, or move counters.
    let other = board.clone().swap_turn().map_err(|_| PassUnavailable::Invalid)?;
    if other.is_game_over() {
        return Err(PassUnavailable::Terminal);
    }
    Ok(other)
}

/// Compare a legal reply capture with the position before the move it answers.
/// The move offered the victim if it moved that piece or opened the attack.
pub(crate) fn offers_capture(before: &Chess, played: Move, reply: Move) -> bool {
    let (attacker, victim) = match reply {
        Move::Normal {
            from,
            to,
            capture: Some(_),
            ..
        } => (from, to),
        Move::EnPassant { from, to } => (from, Square::from_coords(to.file(), from.rank())),
        _ => return false,
    };
    let moved = if let Some(side) = played.castling_side() {
        Square::from_coords(side.rook_to_file(), played.to().rank())
    } else {
        played.to()
    };
    moved == victim
        || !before
            .board()
            .attacks_to(victim, !before.turn(), before.board().occupied())
            .contains(attacker)
}

pub fn id(parts: &[&str]) -> String {
    let mut hasher = blake3::Hasher::new();
    for part in parts {
        hasher.update(&(part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    hasher.finalize().to_hex().to_string()
}

pub(crate) fn position_key(fen: &str) -> &str {
    let (position, _) = fen.rsplit_once(' ').expect("fullmove number");
    let (position, _) = position.rsplit_once(' ').expect("halfmove clock");
    position
}

pub(crate) fn is_position_id(value: &str) -> bool {
    blake3::Hash::from_hex(value).is_ok_and(|hash| hash.to_hex().as_str() == value)
}

// Retained evidence has no board. Validate the canonical coordinate form
// and possible geometry only. Legal interpretation requires the original board.
pub(crate) fn is_standard_uci(value: &str) -> bool {
    let Ok(movement @ UciMove::Normal { from, to, promotion }) = value.parse::<UciMove>() else {
        return false;
    };
    if from == to || movement.to_string() != value {
        return false;
    }
    let files = from.file().distance(to.file());
    let ranks = from.rank().distance(to.rank());
    match promotion {
        None => files == 0 || ranks == 0 || files == ranks || files * ranks == 2,
        Some(Role::Knight | Role::Bishop | Role::Rook | Role::Queen) => {
            use pgn_reader::shakmaty::Rank::{First, Second, Seventh, Eighth};
            files <= 1 && matches!((from.rank(), to.rank()), (Second, First) | (Seventh, Eighth))
        }
        _ => false,
    }
}

pub fn position_id(board: &Chess) -> String {
    id(&["standard-position-v1", position_key(&fen(board))])
}

pub(crate) fn opening_prefix_root(board: &Chess) -> String {
    id(&["opening-study-prefix-v1", &position_id(board)])
}

pub(crate) fn extend_opening_prefix(prefix: &str, movement: &str) -> String {
    id(&["opening-study-prefix-move-v1", prefix, movement])
}

pub fn uci(m: Move) -> String {
    UciMove::from_move(m, MODE).to_string()
}

/// Both the issued answer set and the already validated submission use canonical UCI.
pub fn answer_matches(accepted: &[String], played: Option<&str>) -> bool {
    played.is_some_and(|played| accepted.iter().any(|answer| answer == played))
}

pub fn legal(board: &Chess) -> Vec<String> {
    board.legal_moves().into_iter().map(uci).collect()
}

pub fn parse_move(board: &Chess, uci: &str) -> Result<Move> {
    Ok(uci.parse::<UciMove>()?.to_move(board)?)
}

pub fn color_name(color: Color) -> &'static str {
    if color == Color::White {
        "white"
    } else {
        "black"
    }
}

/// A position can still reach the learner's decision on the last full move.
pub(crate) fn within_learner_horizon(board: &Chess, learner: Color, horizon: u32) -> bool {
    let fullmove = board.fullmoves().get();
    fullmove < horizon
        || fullmove == horizon && (board.turn() == Color::White || learner == Color::Black)
}

/// Walk the legal source move order using the board before each ply.
pub fn visit_route(
    route: &Route,
    mut visit: impl FnMut(usize, &Chess, Move) -> Result<()>,
) -> Result<()> {
    ensure!(route.moves.len() <= MAX_PLIES, "invalid route length");
    let mut board = position(&route.fen)?;
    for (ply, input) in route.moves.iter().enumerate() {
        let movement = parse_move(&board, input)?;
        visit(ply, &board, movement)?;
        board.play_unchecked(movement);
    }
    Ok(())
}

/// Test whether a route discloses a move from one of the supplied positions.
pub(crate) fn route_crosses_positions(
    route: &Route,
    positions: &[String],
    check: &dyn Fn() -> Result<()>,
) -> Result<bool> {
    if positions.is_empty() {
        return Ok(false);
    }
    ensure!(route.moves.len() <= MAX_PLIES, "invalid route length");
    let mut board = position(&route.fen)?;
    for movement in &route.moves {
        check()?;
        if positions.contains(&position_id(&board)) {
            return Ok(true);
        }
        let movement = parse_move(&board, movement)?;
        board.play_unchecked(movement);
    }
    Ok(false)
}

pub fn board_at(route: &Route, ply: usize) -> Result<Chess> {
    ensure!(
        ply <= route.moves.len() && route.moves.len() <= MAX_PLIES,
        "invalid route length"
    );
    let mut board = position(&route.fen)?;
    for m in &route.moves[..ply] {
        let legal = parse_move(&board, m).with_context(|| format!("invalid move {m}"))?;
        board.play_unchecked(legal);
    }
    Ok(board)
}

/// Check an issued solver route and make its starting position explicit on the wire.
pub fn validate_solver_route(mut route: Route) -> Result<Route> {
    ensure!(
        (1..=MAX_PLIES).contains(&route.moves.len()),
        "invalid solver route length"
    );
    let mut board = position(&route.fen)?;
    route.fen = fen(&board);
    for input in &route.moves {
        let movement = parse_move(&board, input)?;
        ensure!(
            *input == uci(movement),
            "solver move must use canonical UCI"
        );
        board.play_unchecked(movement);
    }
    Ok(route)
}

/// The result of interpreting one learner action in an issued solution.
pub enum PuzzleMove {
    Illegal,
    Again,
    Continue {
        ply: usize,
    },
    Solved {
        ply: usize,
        alternate: Option<String>,
    },
}

pub enum PuzzleEndings<'a> {
    LegacyMate,
    Certified(&'a [String]),
    Checkmate,
}

pub fn score_puzzle_move_with_endings(
    route: &Route,
    ply: usize,
    played: Option<&str>,
    endings: PuzzleEndings<'_>,
) -> Result<PuzzleMove> {
    let board = board_at(route, ply)?;
    let expected = parse_move(
        &board,
        route.moves.get(ply).context("No solver move at this ply")?,
    )?;
    let Some(submitted) = played else {
        return Ok(PuzzleMove::Again);
    };
    let Ok(played) = parse_move(&board, submitted) else {
        return Ok(PuzzleMove::Illegal);
    };
    // Parsing can normalize a malformed input into a legal move.
    if uci(played) != submitted {
        return Ok(PuzzleMove::Illegal);
    }
    if played == expected {
        let next = (ply + 2).min(route.moves.len());
        return Ok(if next == route.moves.len() {
            PuzzleMove::Solved {
                ply: next,
                alternate: None,
            }
        } else {
            PuzzleMove::Continue { ply: next }
        });
    }
    if ply + 1 == route.moves.len() {
        let accepted = match endings {
            PuzzleEndings::Certified(moves) => moves.iter().any(|ending| ending == submitted),
            PuzzleEndings::Checkmate => board.play(played)?.is_checkmate(),
            PuzzleEndings::LegacyMate => {
                board.clone().play(expected)?.is_checkmate() && board.play(played)?.is_checkmate()
            }
        };
        if accepted {
            return Ok(PuzzleMove::Solved {
                ply: ply + 1,
                alternate: Some(uci(played)),
            });
        }
    }
    Ok(PuzzleMove::Again)
}

#[cfg(test)]
#[test]
fn certified_puzzle_endings_do_not_inherit_legacy_mating_alternatives() -> Result<()> {
    let route = Route {
        fen: "6k1/5ppp/8/8/8/8/8/R3R1K1 w - - 0 1".into(),
        moves: vec!["e1e8".into()],
    };
    assert!(matches!(
        score_puzzle_move_with_endings(&route, 0, Some("a1a8"), PuzzleEndings::LegacyMate)?,
        PuzzleMove::Solved { .. }
    ));
    assert!(matches!(
        score_puzzle_move_with_endings(&route, 0, Some("a1a8"), PuzzleEndings::Certified(&[]))?,
        PuzzleMove::Again
    ));
    assert!(matches!(
        score_puzzle_move_with_endings(
            &route,
            0,
            Some("a1a8"),
            PuzzleEndings::Certified(&["a1a8".into()]),
        )?,
        PuzzleMove::Solved { .. }
    ));
    Ok(())
}

#[derive(Clone)]
struct Line {
    board: Chess,
    before: Option<Chess>,
    moves: Vec<String>,
}

struct Movetext {
    tags: BTreeMap<String, String>,
    fen: String,
    current: Line,
    stack: Vec<Line>,
    variations: Vec<Route>,
    terminal_outcome: Option<pgn_reader::Outcome>,
    moves_read: usize,
    expanded_work: usize,
}

struct Parser {
    branches: bool,
    max_expanded_work: Option<usize>,
}

fn record_pgn_tag(tags: &mut BTreeMap<String, String>, key: &[u8], value: RawTag<'_>) {
    if let Ok(key) = std::str::from_utf8(key)
        && [
            "White",
            "WhiteElo",
            "BlackElo",
            "TimeControl",
            "Black",
            "Result",
            "FEN",
            "Variant",
            "UTCDate",
            "UTCTime",
            "Date",
            "Round",
            "Site",
            "Link",
            "Event",
            "ChapterURL",
            "ChapterName",
        ]
        .contains(&key)
    {
        tags.insert(key.to_owned(), value.decode_utf8_lossy().into_owned());
    }
}

struct TagsOnly;

impl Visitor for TagsOnly {
    type Tags = BTreeMap<String, String>;
    type Movetext = std::convert::Infallible;
    type Output = Self::Tags;

    fn begin_tags(&mut self) -> ControlFlow<Self::Output, Self::Tags> {
        ControlFlow::Continue(BTreeMap::new())
    }

    fn tag(
        &mut self,
        tags: &mut Self::Tags,
        key: &[u8],
        value: RawTag<'_>,
    ) -> ControlFlow<Self::Output> {
        record_pgn_tag(tags, key, value);
        ControlFlow::Continue(())
    }

    fn begin_movetext(&mut self, tags: Self::Tags) -> ControlFlow<Self::Output, Self::Movetext> {
        ControlFlow::Break(tags)
    }

    fn end_game(&mut self, movetext: Self::Movetext) -> Self::Output {
        match movetext {}
    }
}

pub fn read_pgn_tags(input: impl Read) -> Result<BTreeMap<String, String>> {
    Ok(Reader::new(input)
        .read_game(&mut TagsOnly)?
        .unwrap_or_default())
}

impl Visitor for Parser {
    type Tags = BTreeMap<String, String>;
    type Movetext = Movetext;
    type Output = Result<Pgn>;

    fn begin_tags(&mut self) -> ControlFlow<Self::Output, Self::Tags> {
        ControlFlow::Continue(BTreeMap::new())
    }

    fn tag(
        &mut self,
        tags: &mut Self::Tags,
        key: &[u8],
        value: RawTag<'_>,
    ) -> ControlFlow<Self::Output> {
        record_pgn_tag(tags, key, value);
        ControlFlow::Continue(())
    }

    fn begin_movetext(&mut self, tags: Self::Tags) -> ControlFlow<Self::Output, Self::Movetext> {
        if tags.get("Variant").is_some_and(|v| {
            !v.eq_ignore_ascii_case("standard") && !v.eq_ignore_ascii_case("chess")
        }) {
            return ControlFlow::Break(Err(anyhow::anyhow!("unsupported variant")));
        }
        match position(tags.get("FEN").map_or("", String::as_str)) {
            Ok(board) => ControlFlow::Continue(Movetext {
                tags,
                fen: fen(&board),
                current: Line {
                    board,
                    before: None,
                    moves: vec![],
                },
                stack: vec![],
                variations: vec![],
                terminal_outcome: None,
                moves_read: 0,
                expanded_work: 0,
            }),
            Err(error) => ControlFlow::Break(Err(error)),
        }
    }

    fn san(&mut self, text: &mut Movetext, san: SanPlus) -> ControlFlow<Self::Output> {
        text.moves_read += 1;
        if text.current.moves.len() >= MAX_PLIES || text.moves_read > 20_000 {
            return ControlFlow::Break(Err(anyhow::anyhow!("PGN move limit exceeded")));
        }
        match san.san.to_move(&text.current.board) {
            Ok(m) => {
                text.current.before = Some(text.current.board.clone());
                text.current.moves.push(uci(m));
                text.current.board.play_unchecked(m);
                ControlFlow::Continue(())
            }
            Err(error) => ControlFlow::Break(Err(anyhow::anyhow!(
                "illegal PGN move {}: {error}",
                san.san
            ))),
        }
    }

    fn begin_variation(
        &mut self,
        text: &mut Movetext,
    ) -> ControlFlow<Self::Output, pgn_reader::Skip> {
        if !self.branches {
            return ControlFlow::Continue(pgn_reader::Skip(true));
        }
        if text.stack.len() >= 32 {
            return ControlFlow::Break(Err(anyhow::anyhow!(
                "PGN variation nesting limit exceeded"
            )));
        }
        let Some(board) = text.current.before.clone() else {
            return ControlFlow::Break(Err(anyhow::anyhow!("variation has no preceding move")));
        };
        let mut moves = text.current.moves.clone();
        moves.pop();
        let original = std::mem::replace(
            &mut text.current,
            Line {
                board,
                before: None,
                moves,
            },
        );
        text.stack.push(original);
        ControlFlow::Continue(pgn_reader::Skip(false))
    }

    fn end_variation(&mut self, text: &mut Movetext) -> ControlFlow<Self::Output> {
        if let Some(parent) = text.stack.pop() {
            let branch = std::mem::replace(&mut text.current, parent);
            // The authoring planner may store a route prefix for each response.
            text.expanded_work += branch.moves.len().pow(2);
            if self
                .max_expanded_work
                .is_some_and(|max| text.expanded_work > max)
            {
                return ControlFlow::Break(Err(ExpandedPgn.into()));
            }
            text.variations.push(Route {
                fen: text.fen.clone(),
                moves: branch.moves,
            });
        }
        ControlFlow::Continue(())
    }

    fn outcome(
        &mut self,
        text: &mut Movetext,
        outcome: pgn_reader::Outcome,
    ) -> ControlFlow<Self::Output> {
        if text.stack.is_empty() {
            text.terminal_outcome = Some(outcome);
        }
        ControlFlow::Continue(())
    }

    fn end_game(&mut self, text: Movetext) -> Self::Output {
        ensure!(
            self.max_expanded_work
                .is_none_or(|max| text.expanded_work + text.current.moves.len().pow(2) <= max),
            ExpandedPgn
        );
        ensure!(!text.current.moves.is_empty(), "PGN has no moves");
        ensure!(text.stack.is_empty(), "unclosed PGN variation");
        let finished = text
            .terminal_outcome
            .is_some_and(|outcome| !matches!(outcome, pgn_reader::Outcome::Unknown))
            || text
                .tags
                .get("Result")
                .is_some_and(|r| matches!(r.as_str(), "1-0" | "0-1" | "1/2-1/2"));
        Ok(Pgn {
            tags: text.tags,
            main: Route {
                fen: text.fen,
                moves: text.current.moves,
            },
            variations: text.variations,
            finished,
            terminal_outcome: text.terminal_outcome,
            moves_read: text.moves_read,
        })
    }
}

pub fn read_pgn(
    text: &str,
    branches: bool,
    visit: impl FnMut(Result<Pgn>) -> Result<()>,
) -> Result<()> {
    if text.trim().is_empty() {
        bail!("enter a PGN");
    }
    read_pgn_from(text.as_bytes(), branches, visit)
}

fn read_pgn_from(
    input: impl Read,
    branches: bool,
    mut visit: impl FnMut(Result<Pgn>) -> Result<()>,
) -> Result<()> {
    let mut reader = Reader::new(input);
    let mut parser = Parser {
        branches,
        max_expanded_work: None,
    };
    let first = reader.read_game(&mut parser)?.context("PGN has no games")?;
    visit(first)?;
    while let Some(game) = reader.read_game(&mut parser)? {
        visit(game)?;
    }
    Ok(())
}

/// Preview a single mainline. The caller supplies the bounded input reader.
pub fn preview_pgn(input: impl Read) -> Result<Route> {
    Ok(preview_game(input)?.main)
}

pub fn preview_game(input: impl Read) -> Result<Pgn> {
    let mut game = None;
    read_pgn_from(input, false, |record| {
        ensure!(game.is_none(), "too many games in this batch");
        game = Some(record);
        Ok(())
    })?;
    game.context("PGN has no games")?
}

/// Read one record at a committed PGN boundary, excluding reader lookahead from the next offset.
pub fn pgn_record<R: std::io::Read + std::io::Seek>(
    mut input: R,
    offset: u64,
) -> Result<Option<(Result<Pgn>, u64)>> {
    input.seek(std::io::SeekFrom::Start(offset))?;
    let mut reader = Reader::new(input);
    let mut parser = Parser {
        branches: false,
        max_expanded_work: None,
    };
    let Some(game) = reader.read_game(&mut parser)? else {
        ensure!(offset != 0, "PGN has no games");
        return Ok(None);
    };
    // An early visitor result leaves the rest of the physical game pending.
    // Complete that skip before recording a restart checkpoint.
    reader.has_more()?;
    let buffered = reader.buffer().len() as u64;
    let next = reader
        .get_mut()
        .stream_position()?
        .checked_sub(buffered)
        .context("invalid PGN checkpoint")?;
    ensure!(next > offset, "PGN checkpoint did not advance");
    Ok(Some((game, next)))
}

pub fn parse_pgn(text: &str, branches: bool, limit: usize) -> Result<Vec<Result<Pgn>>> {
    let mut games = Vec::new();
    read_pgn(text, branches, |game| {
        ensure!(games.len() < limit, "too many games in this batch");
        games.push(game);
        Ok(())
    })?;
    Ok(games)
}

#[derive(Debug)]
pub struct ExpandedPgn;
impl std::fmt::Display for ExpandedPgn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This PGN expands to too many variation prefixes.")
    }
}
impl std::error::Error for ExpandedPgn {}

pub fn parse_gap_pgn(text: &str) -> Result<Pgn> {
    read_gap_pgn(text.as_bytes())
}

pub(crate) fn read_gap_pgn(input: impl Read) -> Result<Pgn> {
    single_authored_pgn(input, 8_000_000)
}

pub fn parse_tactic_pgn(text: &str) -> Result<Pgn> {
    parse_tactic_pgn_before(text, None)
}

struct TacticPgnBytes<'a> {
    bytes: &'a [u8],
    deadline: Option<Instant>,
    cancelled: Option<&'a std::sync::atomic::AtomicBool>,
}

pub(crate) fn check_pgn_deadline(deadline: Option<Instant>, cancelled: Option<&std::sync::atomic::AtomicBool>) -> io::Result<()> {
    if deadline.is_some_and(|deadline| Instant::now() >= deadline)
        || cancelled.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
    {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(())
}

impl Read for TacticPgnBytes<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        check_pgn_deadline(self.deadline, self.cancelled)?;
        self.bytes.read(buffer)
    }
}

pub fn parse_tactic_pgn_before(text: &str, deadline: Option<Instant>) -> Result<Pgn> {
    parse_tactic_pgn_controlled(text, deadline, None)
}

pub(crate) fn parse_tactic_pgn_controlled(
    text: &str,
    deadline: Option<Instant>,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Pgn> {
    let bytes = text.as_bytes();
    let mut reader = Reader::new(TacticPgnBytes { bytes, deadline, cancelled });
    reader
        .read_game(&mut TagsOnly)?
        .context("PGN has no games")?;
    let start = bytes.len() - reader.get_ref().bytes.len() - reader.buffer().len();
    let tokens = tactic_move_tokens(&bytes[start..], deadline, cancelled)?;
    let game = single_authored_pgn(TacticPgnBytes { bytes, deadline, cancelled }, 2_000_000)?;
    ensure!(
        tokens == game.moves_read,
        "The PGN reader did not account for every authored move."
    );
    Ok(game)
}

// pgn-reader deliberately skips malformed SAN. Check the bounded movetext
// tokens before legal replay so a discarded token cannot shorten a solution.
fn tactic_move_tokens(mut rest: &[u8], deadline: Option<Instant>, cancelled: Option<&std::sync::atomic::AtomicBool>) -> Result<usize> {
    let mut count = 0;
    let mut depth = 0;
    let mut ended = false;
    let mut at_line_start = true;
    while let Some((&first, tail)) = rest.split_first() {
        check_pgn_deadline(deadline, cancelled)?;
        match first {
            b' ' | b'\t' | b'\r' | b'\n' => {
                at_line_start |= first == b'\n';
                rest = tail;
                continue;
            }
            b'{' => {
                let close = tail
                    .iter()
                    .position(|&byte| byte == b'}')
                    .context("Unterminated PGN comment.")?;
                rest = &tail[close + 1..];
                at_line_start = false;
                continue;
            }
            b';' | b'%' if first == b';' || at_line_start => {
                rest = &tail[tail
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .unwrap_or(tail.len())..];
                continue;
            }
            _ => {}
        }
        ensure!(!ended, "PGN has movetext after its result.");
        at_line_start = false;
        match first {
            b'(' => {
                depth += 1;
                rest = tail;
            }
            b')' => {
                ensure!(depth > 0, "PGN has an unmatched variation close.");
                depth -= 1;
                rest = tail;
            }
            b'}' => bail!("PGN has an unmatched comment close."),
            b'!' | b'?' => rest = tail,
            b'$' => {
                let digits = tail.iter().take_while(|byte| byte.is_ascii_digit()).count();
                ensure!((1..=3).contains(&digits), "Invalid numeric PGN annotation.");
                rest = &tail[digits..];
            }
            b'*' => {
                ended = depth == 0;
                rest = tail;
            }
            _ => {
                let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
                if digits > 0 && rest.get(digits) == Some(&b'.') {
                    let dots = rest[digits..]
                        .iter()
                        .take_while(|&&byte| byte == b'.')
                        .count();
                    ensure!(dots == 1 || dots == 3, "Invalid PGN move number.");
                    rest = &rest[digits + dots..];
                    continue;
                }
                let end = rest
                    .iter()
                    .position(|byte| byte.is_ascii_whitespace() || b"(){}$*;!?".contains(byte))
                    .unwrap_or(rest.len());
                let token = &rest[..end];
                if matches!(token, b"1-0" | b"0-1" | b"1/2-1/2") || token == "½-½".as_bytes() {
                    ended = depth == 0;
                } else {
                    let castle = matches!(
                        token,
                        b"0-0" | b"0-0+" | b"0-0#" | b"0-0-0" | b"0-0-0+" | b"0-0-0#"
                    );
                    ensure!(
                        castle || SanPlus::from_ascii(token).is_ok(),
                        "Invalid SAN token in authored puzzle."
                    );
                    count += 1;
                }
                rest = &rest[end..];
            }
        }
    }
    ensure!(depth == 0, "Unclosed PGN variation.");
    Ok(count)
}

fn single_authored_pgn(input: impl Read, max_expanded_work: usize) -> Result<Pgn> {
    let mut reader = Reader::new(input);
    let mut parser = Parser {
        branches: true,
        // Conservatively bounds both expanded route storage and card contexts.
        max_expanded_work: Some(max_expanded_work),
    };
    let game = reader
        .read_game(&mut parser)?
        .context("PGN has no games")??;
    ensure!(!reader.has_more()?, "Paste exactly one PGN game.");
    Ok(game)
}

fn value(role: Role) -> u8 {
    match role {
        Role::Pawn => 1,
        Role::Knight | Role::Bishop => 3,
        Role::Rook => 5,
        Role::Queen => 9,
        Role::King => 0,
    }
}

pub fn missed_captures(board: &Chess, played: Move) -> Vec<String> {
    if played.is_capture() || played.promotion().is_some() {
        return vec![];
    }
    let mut actual = board.clone();
    actual.play_unchecked(played);
    if actual.is_check() {
        return vec![];
    }
    board
        .legal_moves()
        .into_iter()
        .filter_map(|m| clean_piece_capture(board, m).then(|| uci(m)))
        .collect()
}

pub(crate) fn clean_piece_capture(board: &Chess, movement: Move) -> bool {
    clean_capture_before(board, movement, Unlimited).expect("unlimited proof")
}

#[derive(Clone, Copy)]
struct Unlimited;
impl limit::Limit for Unlimited {
    fn visit(self) -> bool { true }
}

fn clean_capture_before(board: &Chess, movement: Move, limit: impl limit::Limit) -> Result<bool> {
    let Some(victim) = movement.capture().filter(|&role| value(role) >= 3) else {
        return Ok(false);
    };
    let mut after = board.clone();
    after.play_unchecked(movement);
    for reply in after.legal_moves() {
        ensure!(limit.visit(), "Capture proof interrupted");
        if reply.capture().is_some_and(|role| reply.to() == movement.to() || value(role) >= value(victim)) {
            return Ok(false);
        }
        let mut response = after.clone();
        response.play_unchecked(reply);
        if response.is_checkmate() { return Ok(false); }
    }
    Ok(true)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gap_preparation_bounds_expanded_variations() -> Result<()> {
        let mut pgn = String::new();
        for move_number in (1..301).step_by(2) {
            pgn.push_str(&format!(
                "{move_number}. Nf3 Nf6 {}. Ng1 Ng8 ",
                move_number + 1
            ));
        }
        pgn.push_str("301. e4 ");
        for _ in 0..8 {
            pgn.push_str("(301. d4) ");
        }
        pgn.push('*');
        assert_eq!(parse_gap_pgn(&pgn)?.variations.len(), 8);
        pgn.pop();
        for _ in 0..16 {
            pgn.push_str("(301. d4) ");
        }
        pgn.push('*');
        assert!(parse_gap_pgn(&pgn).unwrap_err().is::<ExpandedPgn>());
        Ok(())
    }

    #[test]
    fn clean_capture_and_recapture_are_distinct() -> Result<()> {
        for (fen, expected) in [
            ("4k3/8/8/3n4/8/8/8/3RK3 w - - 0 1", vec!["d1d5"]),
            ("4k3/8/4p3/3n4/8/8/8/3RK3 w - - 0 1", vec![]),
        ] {
            let board = position(fen)?;
            assert_eq!(
                missed_captures(&board, parse_move(&board, "e1e2")?),
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn variation_keeps_the_correct_prefix() -> Result<()> {
        let game = parse_pgn("1. e4 c5 (1... e5 2. Nf3) 2. Nc3 *", true, 1)?.remove(0)?;
        assert_eq!(game.main.moves, ["e2e4", "c7c5", "b1c3"]);
        assert_eq!(game.variations[0].moves, ["e2e4", "e7e5", "g1f3"]);
        Ok(())
    }
}

/// Game outcome uses the actual route, including repetition history.
pub(crate) fn spar_outcome(route: &Route) -> Result<(Option<String>, bool)> {
    let mut board = position(&route.fen)?;
    let mut counts = BTreeMap::new();
    *counts.entry(position_id(&board)).or_insert(0) += 1;
    for movement in &route.moves {
        let legal = parse_move(&board, movement)?;
        board.play_unchecked(legal);
        *counts.entry(position_id(&board)).or_insert(0) += 1;
    }
    let repetitions = counts[&position_id(&board)];
    let claim = repetitions >= 3 || board.halfmoves() >= 100;
    let result = if board.is_checkmate() {
        Some(format!("{} wins by checkmate", color_name(!board.turn())))
    } else if board.is_stalemate() || board.is_insufficient_material() || board.halfmoves() >= 150 || repetitions >= 5 {
        Some("Draw".into())
    } else { None };
    Ok((result, claim))
}
