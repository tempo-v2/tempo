use super::{Analysis, Error, Line, MODE, Score, Search};
use shakmaty::{Chess, Color, EnPassantMode, Position, fen::Fen, uci::UciMove};
use std::{collections::HashSet, future::Future, path::Path, process::Stdio, time::Instant};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout_at,
};

const MAX_LINE_BYTES: usize = 8 * 1024;
const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_VARIATION_PLIES: usize = 256;

pub(super) async fn analyze<const N: usize>(
    executable: &Path,
    positions: [(Chess, Search); N],
    deadline: Instant,
    cancel: impl Future<Output = ()>,
) -> Result<[Result<Analysis, Error>; N], Error> {
    if Instant::now() >= deadline {
        return Err(Error::Timeout);
    }
    let mut child = Command::new(executable)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| Error::EngineUnavailable)?;
    let mut frames = [const { None }; N];
    let result = tokio::select! {
        biased;
        () = cancel => Err(Error::Cancelled),
        result = timeout_at(deadline.into(), exchange(&mut child, positions, &mut frames)) => {
            result.unwrap_or(Err(Error::Timeout))
        }
    };
    // Each request owns one engine. Wait for OS acknowledgement even on timeout.
    let _ = child.start_kill();
    child.wait().await.map_err(|_| Error::Protocol)?;
    let missing = result.err().unwrap_or(Error::Protocol);
    Ok(frames.map(|frame| frame.ok_or(missing)))
}

async fn exchange<const N: usize>(
    child: &mut Child,
    positions: [(Chess, Search); N],
    frames: &mut [Option<Analysis>; N],
) -> Result<(), Error> {
    let mut input = child.stdin.take().ok_or(Error::Protocol)?;
    let mut output = Output {
        reader: BufReader::new(child.stdout.take().ok_or(Error::Protocol)?),
        remaining: MAX_OUTPUT_BYTES,
        line: Vec::new(),
    };
    input
        .write_all(b"uci\n")
        .await
        .map_err(|_| Error::Protocol)?;
    let mut engine = None;
    loop {
        let line = output.next().await?;
        if line == "uciok" {
            break;
        }
        if let Some(name) = line.strip_prefix("id name Stockfish ") {
            if name.is_empty() || name.len() > 128 {
                return Err(Error::Protocol);
            }
            engine = Some(format!("Stockfish {name}"));
        }
    }
    let engine = engine.ok_or(Error::Protocol)?;
    input
        .write_all(b"setoption name Threads value 1\nsetoption name Hash value 16\n")
        .await
        .map_err(|_| Error::Protocol)?;
    for (index, (board, search)) in positions.into_iter().enumerate() {
        if index != 0 {
            input
                .write_all(b"ucinewgame\n")
                .await
                .map_err(|_| Error::Protocol)?;
        }
        frames[index] =
            Some(search_position(&mut input, &mut output, &engine, board, search).await?);
    }
    Ok(())
}

async fn search_position(
    input: &mut ChildStdin,
    output: &mut Output,
    engine: &str,
    board: Chess,
    search: Search,
) -> Result<Analysis, Error> {
    let configure = format!("setoption name MultiPV value {}\nisready\n", search.lines);
    input
        .write_all(configure.as_bytes())
        .await
        .map_err(|_| Error::Protocol)?;
    while output.next().await? != "readyok" {}
    let fen = Fen::from_position(&board, EnPassantMode::Legal);
    let command = format!("position fen {fen}\n{}", search.command());
    input
        .write_all(command.as_bytes())
        .await
        .map_err(|_| Error::Protocol)?;

    let mut frame = Vec::with_capacity(search.lines);
    let mut frame_depth = 0;
    let mut complete = None;
    loop {
        let line = output.next().await?;
        if let Some(rest) = line.strip_prefix("bestmove ") {
            let best = rest
                .split_ascii_whitespace()
                .next()
                .ok_or(Error::Protocol)?;
            if search.quick_min_depth.is_some() {
                // With time and node stopping, bestmove can come from a deeper,
                // partial search. It is not evidence in this complete frame.
                let best = best.parse::<UciMove>().map_err(|_| Error::Protocol)?;
                if !search.roots.contains(&best) {
                    return Err(Error::Protocol);
                }
                let (depth, lines) = complete.ok_or(Error::Incomplete)?;
                return Ok(Analysis::Evaluated {
                    engine: engine.to_owned(),
                    depth,
                    lines,
                });
            }
            let lines = complete_frame(frame, search.lines)?;
            if lines.first().is_none_or(|line| line.first_move != best) {
                return Err(Error::Protocol);
            }
            return Ok(Analysis::Evaluated {
                engine: engine.to_owned(),
                depth: search.depth,
                lines,
            });
        }
        if let Some((depth, rank, line)) = parse_line(line, &board, &search)? {
            if rank == 1 {
                frame.clear();
                frame_depth = depth;
            }
            if rank != frame.len() + 1 || depth != frame_depth {
                if search.quick_min_depth.is_none() {
                    return Err(Error::Protocol);
                }
                frame.clear();
                continue;
            }
            frame.push(line);
            if search.quick_min_depth.is_some()
                && frame.len() == search.lines
                && complete.as_ref().is_none_or(|(saved, _)| depth >= *saved)
                && let Ok(lines) = complete_frame(std::mem::take(&mut frame), search.lines)
            {
                complete = Some((depth, lines));
            }
        }
    }
}

fn complete_frame(frame: Vec<Option<Line>>, expected: usize) -> Result<Vec<Line>, Error> {
    if frame.len() != expected {
        return Err(Error::Incomplete);
    }
    let lines: Vec<_> = frame
        .into_iter()
        .collect::<Option<_>>()
        .ok_or(Error::Incomplete)?;
    let unique: HashSet<_> = lines.iter().map(|line| &line.first_move).collect();
    if unique.len() != lines.len() {
        return Err(Error::Protocol);
    }
    Ok(lines)
}

struct Output {
    reader: BufReader<ChildStdout>,
    remaining: usize,
    line: Vec<u8>,
}

impl Output {
    async fn next(&mut self) -> Result<&str, Error> {
        self.line.clear();
        let limit = MAX_LINE_BYTES.min(self.remaining);
        let count = (&mut self.reader)
            .take((limit + 1) as u64)
            .read_until(b'\n', &mut self.line)
            .await
            .map_err(|_| Error::Protocol)?;
        if count == 0 || count > limit || !self.line.ends_with(b"\n") {
            return Err(Error::Protocol);
        }
        self.remaining -= count;
        let line = std::str::from_utf8(&self.line).map_err(|_| Error::Protocol)?;
        Ok(line.trim_end_matches(['\r', '\n']))
    }
}

fn parse_line(
    line: &str,
    board: &Chess,
    search: &Search,
) -> Result<Option<(u8, usize, Option<Line>)>, Error> {
    let Some(info) = line.strip_prefix("info depth ") else {
        return Ok(None);
    };
    let mut fields = info.split_ascii_whitespace().peekable();
    let depth = fields
        .next()
        .and_then(|field| field.parse::<u8>().ok())
        .ok_or(Error::Protocol)?;
    let minimum = search.quick_min_depth.unwrap_or(search.depth);
    if !(minimum..=search.depth).contains(&depth) || fields.peek() == Some(&"currmove") {
        return Ok(None);
    }
    let mut rank = None;
    let mut score = None;
    let mut variation = None;
    let mut bounded = false;
    while let Some(field) = fields.next() {
        match field {
            "multipv" => {
                rank = fields
                    .next()
                    .and_then(|number| number.parse::<usize>().ok())
            }
            "score" => score = Some(parse_score(fields.next(), fields.next(), board.turn())?),
            "lowerbound" | "upperbound" => bounded = true,
            "pv" => {
                let roots_only = search.quick_min_depth.is_some();
                let limit = if roots_only {
                    1
                } else {
                    MAX_VARIATION_PLIES + 1
                };
                variation = Some(parse_variation(board, fields.take(limit))?);
                break;
            }
            _ => {}
        }
    }
    let rank = rank
        .filter(|rank| (1..=search.lines).contains(rank))
        .ok_or(Error::Protocol)?;
    if bounded {
        return Ok(Some((depth, rank, None)));
    }
    let score = score.ok_or(Error::Protocol)?;
    let (root, variation) = variation.ok_or(Error::Protocol)?;
    if !search.roots.contains(&root) {
        return Err(Error::Protocol);
    }
    Ok(Some((
        depth,
        rank,
        Some(Line {
            first_move: root.to_string(),
            variation,
            score,
        }),
    )))
}

fn parse_score(kind: Option<&str>, value: Option<&str>, turn: Color) -> Result<Score, Error> {
    let value = value
        .and_then(|number| number.parse::<i32>().ok())
        .ok_or(Error::Protocol)?;
    match kind {
        Some("cp") => {
            let white = if turn.is_white() {
                value
            } else {
                value.checked_neg().ok_or(Error::Protocol)?
            };
            Ok(Score::Centipawns { white })
        }
        Some("mate") if value != 0 => Ok(Score::Mate {
            winner: if value > 0 {
                turn.into()
            } else {
                (!turn).into()
            },
            moves: value.unsigned_abs(),
        }),
        _ => Err(Error::Protocol),
    }
}

fn parse_variation<'a>(
    board: &Chess,
    fields: impl Iterator<Item = &'a str>,
) -> Result<(UciMove, Vec<String>), Error> {
    let mut board = board.clone();
    let mut roots = None;
    let mut moves = Vec::new();
    for field in fields {
        if moves.len() == MAX_VARIATION_PLIES {
            return Err(Error::Protocol);
        }
        let uci: UciMove = field.parse().map_err(|_| Error::Protocol)?;
        let play = uci.to_move(&board).map_err(|_| Error::Protocol)?;
        let canonical = UciMove::from_move(play, MODE);
        roots.get_or_insert(canonical);
        moves.push(canonical.to_string());
        board.play_unchecked(play);
    }
    Ok((roots.ok_or(Error::Protocol)?, moves))
}
