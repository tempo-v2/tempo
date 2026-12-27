import { Chess } from "chess.js";
import { candidate, scanRules } from "./paste_review.js";

// One disposable review per dataset. Never retain PGN headers, book answers,
// practice state or commands. The server rechecks the departure on every open.
const key = dataset => "tempo.paste.v1." + dataset;
const lifetime = 86400000;
const limit = 524288;
const uci = /^[a-h][1-8][a-h][1-8][qrbn]?$/;

// A writer must still own the exact snapshot it opened or last published.
// Serialize the check and mutation across tabs, including clear and expiry.
// Without coordination, keep the scan in memory only.
async function replace(dataset, matches, mutate) {
  try {
    return await navigator.locks.request(key(dataset), { signal: AbortSignal.timeout(1000) }, () => {
      const storage = window.localStorage;
      if (matches && !matches(storage.getItem(key(dataset)))) return false;
      mutate(storage);
      return true;
    });
  } catch { return false; }
}

export function forgetReview(dataset, saved) {
  // Manual clear addresses a review even as its writer saves more stages.
  // Automatic cleanup supplies only raw bytes and must match them exactly.
  return replace(dataset, current => {
    if (current === saved.raw) return true;
    return typeof saved.token === "string" && saved.token.length > 0 &&
      current && current.length <= limit && JSON.parse(current).token === saved.token;
  }, storage => storage.removeItem(key(dataset)));
}

export function loadReview(dataset, position, cleanup = false) {
  let raw;
  try {
    raw = window.localStorage.getItem(key(dataset));
    if (!raw) return null;
    if (raw.length > limit) throw Error();
    const saved = JSON.parse(raw);
    const { route, color, expires, records } = saved;
    if (!Number.isFinite(expires) || expires <= Date.now() || expires > Date.now() + lifetime ||
        !["white", "black"].includes(color) || typeof route.fen !== "string" || route.fen.length > 128 ||
        !Array.isArray(route.moves) || !route.moves.length || route.moves.length > 1024 ||
        !route.moves.every(move => typeof move === "string" && uci.test(move)) ||
        !Array.isArray(records) || records.length > route.moves.length) throw Error();
    const clean = { fen: route.fen, moves: route.moves };
    position(clean);
    return { route: clean, color, expires, records, boundary: saved.boundary, raw, dataset, token: saved.token };
  } catch {
    if (cleanup && raw) void forgetReview(dataset, { raw });
    return null;
  }
}

function boundary(book) {
  return JSON.stringify([book.kind, book.ply, book.revision, scanRules]);
}

export function reviewWriter(dataset, saved, route, color) {
  try {
    const writer = { expected: saved?.raw, expires: saved?.expires ?? Date.now() + lifetime, dataset, token: crypto.randomUUID() };
    // Only explicit side selection starts a replacement. Enqueue its claim
    // before preview, without waiting for storage or sampling the old writer.
    if (!saved) void saveReview(dataset, route, color, null, [], writer);
    return writer;
  } catch { return null; }
}

export function saveReview(dataset, route, color, book, records, writer, advanced = false) {
  if (!writer || writer.dataset !== dataset) return Promise.resolve(false);
  if (advanced) writer.expires = Date.now() + lifetime;
  writer.latest = { route: { fen: route.fen, moves: route.moves }, color,
    boundary: book && boundary(book), records, expires: writer.expires, token: writer.token };
  return flush(writer);
}

function flush(writer) {
  if (writer.pending) return writer.pending;
  const previous = writer.expected;
  writer.pending = replace(writer.dataset, previous === undefined ? null : current => current === previous, storage => {
    const value = JSON.stringify(writer.latest);
    if (value.length > limit) throw Error();
    storage.setItem(key(writer.dataset), value);
    writer.expected = value;
    writer.latest = null;
  }).then(ok => {
    writer.pending = null;
    // Never retry a failed initial claim as an unconditional replacement.
    if (!ok && previous === undefined) writer.expected = false;
    return ok && writer.latest ? flush(writer) : ok;
  });
  return writer.pending;
}

function score(value) {
  if (value?.kind === "centipawns" && Number.isInteger(value.white) &&
      value.white >= -2147483648 && value.white <= 2147483647)
    return { kind: value.kind, white: value.white };
  if (value?.kind === "mate" && ["white", "black"].includes(value.winner) &&
      Number.isInteger(value.moves) && value.moves > 0 && value.moves <= 4294967295)
    return { kind: value.kind, winner: value.winner, moves: value.moves };
  throw Error();
}

function restoreHit(hit, move) {
  const { best, loss, mate } = hit;
  if (!candidate(hit) || typeof best !== "string" || !uci.test(best) || best === move.lan ||
      !(mate === null ? Number.isInteger(loss) : loss === null && ["allowed", "missed"].includes(mate)))
    throw Error();
  const board = new Chess(move.before);
  const played = board.move({ from: best.slice(0, 2), to: best.slice(2, 4), promotion: best[4] });
  if (played.lan !== best) throw Error();
  return { best, loss, mate, bestScore: score(hit.bestScore), playedScore: score(hit.playedScore),
    secondScore: score(hit.secondScore) };
}

export function restoreRecords(saved, route, color, book, plan, history) {
  if (!saved || saved.expires <= Date.now() || saved.route !== route ||
      saved.color !== color || saved.boundary !== boundary(book) ||
      saved.records.length > plan.turns.length) return [];
  try {
    if (window.localStorage.getItem(key(saved.dataset)) !== saved.raw) return [];
  } catch { return []; }
  return saved.records.map((entry, index) => {
    if (entry && (entry.confirm === true || entry.failures !== undefined)) {
      if (Object.keys(entry).some(name => name !== "confirm" && name !== "failures") ||
          ("confirm" in entry && entry.confirm !== true) ||
          ("failures" in entry && (!Number.isSafeInteger(entry.failures) || entry.failures < 1))) return null;
      return entry;
    }
    if (entry?.done !== true || Object.keys(entry).some(name => name !== "hit" && name !== "done")) return null;
    if (entry.hit == null) return { done: true };
    try { return { done: true, hit: restoreHit(entry.hit, history[plan.turns[index].ply]) }; }
    catch { return null; }
  });
}
