import { Chess } from "chess.js";

const MAX_NOTES = 128;
const MAX_PGN_BYTES = 2 * 1024 * 1024;
const bytes = value => new TextEncoder().encode(value).length;
const invalid = () => { throw new Error("Invalid mistake note or PGN."); };

export function mistakeKey({ fen, movement }) {
  const position = new Chess(fen).fen().split(" ").slice(0, 4).join(" ");
  return position + " " + movement;
}

function validate({ fen, movement, note }) {
  if (!/^[a-h][1-8][a-h][1-8][qrbn]?$/.test(movement)) invalid();
  const move = new Chess(fen).move({ from: movement.slice(0, 2), to: movement.slice(2, 4), promotion: movement[4] });
  if (move.lan !== movement) invalid();
  if (bytes(note.text) > 4096 || note.shapes.length > 32 || (!note.text && !note.shapes.length)) invalid();
  for (const shape of note.shapes) {
    if (!Array.isArray(shape) || shape.length !== 2) invalid();
    const [from, to] = shape;
    const square = value => /^[a-h][1-8]$/.test(value);
    if (!square(from) || (to !== null && !square(to))) invalid();
  }
}

function encode({ movement, note }) {
  // Keep prose readable and reserve brackets, braces, newlines and percent escapes.
  const prose = note.text.replace(/[%[\]{}\x00-\x1f\u0085\u2028\u2029]|^\s+|\s+$/g, encodeURIComponent) || "%EMPTY";
  const parts = ["[%tempo_mistake " + movement + "]", prose];
  let group;
  for (const [from, to] of note.shapes) {
    const tag = to ? "cal" : "csl";
    if (group?.tag !== tag) {
      group = { tag, values: [] };
      parts.push(group);
    }
    group.values.push("R" + from + (to ?? ""));
  }
  return parts.map(part => typeof part === "string" ? part : "[%" + part.tag + " " + part.values.join(",") + "]").join(" ") + " [%tempo_end]";
}

function decode(comment, fen) {
  const match = comment.trim().match(/^\[%tempo_mistake (\S+)\] ([^[]*)((?: \[%(?:cal|csl) [^\]]+\])*)$/);
  if (!match || !fen || comment.length > 16384) invalid();
  const shapes = [];
  for (const [, tag, values] of match[3].matchAll(/\[%(cal|csl) ([^\]]+)\]/g)) {
    for (const value of values.split(",")) {
      if (!/^R[a-h][1-8](?:[a-h][1-8])?$/.test(value) || value.length !== (tag === "cal" ? 5 : 3)) invalid();
      shapes.push([value.slice(1, 3), value.slice(3) || null]);
    }
  }
  const text = match[2] === "%EMPTY" ? "" : decodeURIComponent(match[2]);
  const row = { fen, movement: match[1], note: { text, shapes } };
  validate(row);
  return row;
}

// Replay the main line and each RAV from the position before its preceding
// move. Keep byte-for-byte source slices for all unrelated PGN material.
function visit(pgn, onNote) {
  if (bytes(pgn) > MAX_PGN_BYTES) throw new Error("PGN exceeds 2 MiB.");
  const tokens = /\s+|;[^\r\n]*|\{[^}]*\}|\[\w+\s+"(?:\\.|[^"\\])*"\s*\]|\d+\.{1,3}|\$\d+|[!?]+|[()*]|[^\s{}()[\]$;!?*]+/gy;
  let board = new Chess();
  let parent;
  let plies = 0;
  const stack = [];
  const moves = [];
  let current;
  while (tokens.lastIndex < pgn.length) {
    const offset = tokens.lastIndex;
    if (pgn[offset] === "%" && (offset === 0 || (offset === 1 && pgn[0] === "\uFEFF") ||
        pgn[offset - 1] === "\n" || pgn[offset - 1] === "\r")) {
      // PGN escape lines are opaque, including any apparent moves or comments.
      while (tokens.lastIndex < pgn.length && !/[\r\n]/.test(pgn[tokens.lastIndex])) {
        tokens.lastIndex++;
      }
      continue;
    }
    const token = tokens.exec(pgn)?.[0];
    if (!token) invalid();
    if (token.startsWith("{") || token.startsWith(";")) {
      const comment = token.slice(1, token.startsWith("{") ? -1 : undefined);
      const start = tokens.lastIndex - token.length;
      const ranges = [];
      let marker;
      function finish(end, closed = false) {
        const part = comment.slice(marker, end).trimEnd();
        const row = decode(part, parent);
        onNote(row);
        ranges.push({
          start: start + 1 + marker,
          end: start + 1 + (closed ? end + "[%tempo_end]".length : marker + part.length),
          key: mistakeKey(row),
        });
        marker = undefined;
      }
      for (const token of comment.matchAll(/\[%tempo_mistake\b|\[%tempo_end\]|\[%(?!cal |csl )/g)) {
        if (marker !== undefined) finish(token.index, token[0] === "[%tempo_end]");
        if (token[0] === "[%tempo_mistake") marker = token.index;
      }
      if (marker !== undefined) finish(comment.length);
      if (current && (!current.comments.length || ranges.length)) {
        current.comments.push({
          ranges,
          end: start + 1 + comment.length,
          separator: comment && !/\s$/.test(comment) ? " " : "",
          whole: ranges.length === 1 && ranges[0].start === start + 1 &&
            ranges[0].end === start + 1 + comment.length ? { start, end: tokens.lastIndex } : null,
        });
      }
    } else if (/^[$!?]/.test(token)) {
      if (current && !current.comments.length) current.offset = tokens.lastIndex;
    } else if (/^\s/.test(token)) {
      continue;
    } else if (token.startsWith("[")) {
      current = undefined;
      if (stack.length) invalid();
      if (parent) board = new Chess();
      parent = undefined;
      const fen = token.match(/^\[FEN\s+"([^"]+)"/);
      if (fen) board = new Chess(fen[1]);
    } else if (token === "(") {
      if (!parent || stack.length >= 128) invalid();
      stack.push({ board, parent, current });
      current = undefined;
      board = new Chess(parent);
      parent = undefined;
    } else if (token === ")") {
      if (!stack.length || !parent) invalid();
      ({ board, parent, current } = stack.pop());
    } else if (/^(?:1-0|0-1|1\/2-1\/2|\*)$/.test(token)) {
      current = undefined;
      if (stack.length) invalid();
      board = new Chess();
      parent = undefined;
    } else if (!/^(?:\s|\d+\.|\$|[!?])/.test(token)) {
      if (++plies > 4096) invalid();
      parent = board.fen();
      board.move(token, { strict: true });
      current = { fen: parent, offset: tokens.lastIndex, comments: [] };
      moves.push(current);
    }
  }
  if (stack.length) invalid();
  return moves;
}

export function pgnPositions(pgn) {
  const positions = new Map();
  for (const { fen } of visit(pgn, () => {})) positions.set(mistakeKey({ fen, movement: "" }), { fen });
  return [...positions.values()];
}

export function readMistakes(pgn) {
  const rows = new Map();
  visit(pgn, row => {
    const key = mistakeKey(row);
    if (rows.has(key) && JSON.stringify(rows.get(key).note) !== JSON.stringify(row.note)) {
      throw new Error("Conflicting notes for the same position and mistake.");
    }
    rows.set(key, row);
    if (rows.size > MAX_NOTES) throw new Error("A PGN can contain at most 128 mistake notes.");
  });
  return [...rows.values()];
}

export function annotateMistakes(pgn, notes) {
  if (notes.length > MAX_NOTES) throw new Error("A PGN can contain at most 128 mistake notes.");
  const pending = new Map();
  for (const row of notes) {
    validate(row);
    const key = mistakeKey(row);
    if (pending.has(key)) invalid();
    pending.set(key, row);
  }
  const edits = [];
  for (const { fen, offset, comments: existing } of visit(pgn, () => {})) {
    const position = mistakeKey({ fen, movement: "" });
    const replacements = new Map();
    for (const [key, row] of pending) {
      if (key.startsWith(position)) {
        replacements.set(key, encode(row));
        pending.delete(key);
      }
    }
    // Fold adjacent standalone note comments into one for single-comment readers.
    const combine = existing.length > 1 && existing.slice(1).every(comment => comment.whole);
    let first;
    for (const [index, comment] of existing.entries()) {
      if (index && combine) {
        edits.push({ ...comment.whole, value: "" });
        continue;
      }
      for (const range of comment.ranges) {
        const value = replacements.get(range.key) ?? "";
        replacements.delete(range.key);
        const edit = { ...(!value && comment.whole ? comment.whole : range), value };
        if (!index) first = edit;
        edits.push(edit);
      }
    }
    const text = [...replacements.values()].join(" ");
    if (text && first) {
      first.value += (first.value ? " " : "") + text;
      if (!first.key) first.value = "{" + first.value + "}";
    } else if (text && existing.length) {
      const { end, separator } = existing[0];
      edits.push({ start: end, end, value: separator + text });
    } else if (text) {
      edits.push({ start: offset, end: offset, value: " {" + text + "}" });
    }
  }
  if (pending.size) throw new Error("A note has no matching repertoire position.");
  // A parent comment can follow edits inside its variation.
  edits.sort((a, b) => a.start - b.start);
  let output = "";
  let cursor = 0;
  for (const { start, end, value } of edits) {
    output += pgn.slice(cursor, start) + value;
    // A standalone comment can be the only separator between two SAN tokens.
    if (!value && pgn[start] === "{" && /[a-zA-Z0-9+#-]/.test(output.at(-1) ?? "") &&
        /[a-zA-Z0-9*]/.test(pgn[end] ?? "")) output += " ";
    cursor = end;
  }
  output += pgn.slice(cursor);
  if (bytes(output) > MAX_PGN_BYTES) throw new Error("Annotated PGN exceeds 2 MiB.");
  return output;
}

export function repertoirePgn(lines, notes) {
  const games = lines.map(({ fen, moves }) => {
    const board = new Chess(fen || undefined);
    for (const movement of moves) {
      board.move({ from: movement.slice(0, 2), to: movement.slice(2, 4), promotion: movement[4] });
    }
    return board.pgn();
  });
  return annotateMistakes(games.join("\n\n"), notes);
}
