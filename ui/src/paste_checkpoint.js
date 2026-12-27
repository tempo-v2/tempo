import { Chess } from "chess.js";

// One disposable review per dataset. Never retain PGN headers, book answers,
// practice state or commands. The server rechecks the departure on every open.
const key = dataset => "tempo.paste.v1." + dataset;
const lifetime = 86400000;

export function forgetReview(dataset) {
  try { window.localStorage.removeItem(key(dataset)); return true; }
  catch { return false; }
}

export function loadReview(dataset, position) {
  try {
    const raw = window.localStorage.getItem(key(dataset));
    if (!raw) return null;
    if (raw.length > 524288) throw Error();
    const saved = JSON.parse(raw);
    const { route, color, expires, records } = saved;
    if (!Number.isFinite(expires) || expires <= Date.now() || expires > Date.now() + lifetime ||
        !["white", "black"].includes(color) || typeof route.fen !== "string" ||
        !Array.isArray(route.moves) || !route.moves.length || route.moves.length > 1024 ||
        !route.moves.every(move => typeof move === "string" && /^[a-h][1-8][a-h][1-8][qrbn]?$/.test(move)) ||
        !Array.isArray(records) || records.length > route.moves.length) throw Error();
    const clean = { fen: route.fen, moves: route.moves };
    position(clean);
    return { route: clean, color, expires, records, boundary: saved.boundary };
  } catch {
    forgetReview(dataset);
    return null;
  }
}

function boundary(book) {
  return JSON.stringify([book.kind, book.ply, book.revision]);
}

export function saveReview(dataset, route, color, book, records) {
  try {
    const value = JSON.stringify({ route: { fen: route.fen, moves: route.moves }, color,
      boundary: boundary(book), records, expires: Date.now() + lifetime });
    if (value.length > 524288) return false;
    window.localStorage.setItem(key(dataset), value);
    return true;
  } catch { return false; }
}

export function restoreRecords(saved, route, color, book, plan, history) {
  if (!saved || saved.expires <= Date.now() || saved.route !== route ||
      saved.color !== color || saved.boundary !== boundary(book) ||
      saved.records.length > plan.turns.length) return [];
  return saved.records.map((entry, index) => {
    if (entry?.confirm === true && !entry.done) return { confirm: true };
    if (entry?.done !== true || entry.confirm) return null;
    if (entry.hit == null) return { done: true };
    const hit = entry.hit;
    if (!(Number.isFinite(hit.loss) && hit.loss >= 100) &&
        !["missed", "allowed"].includes(hit.mate)) return null;
    const board = new Chess(history[plan.turns[index].ply].before);
    if (!board.moves({ verbose: true }).some(move => move.lan === hit.best)) return null;
    const score = value => !value || Number.isFinite(value.white) ||
      (value.kind === "mate" && ["white", "black"].includes(value.winner) && Number.isInteger(value.moves));
    if (![hit.bestScore, hit.playedScore, hit.secondScore].every(score)) return null;
    return { done: true, hit };
  });
}
