import { api } from "./api.js";
import { Chess } from "chess.js";
import { candidate, scanRules } from "./paste_review.js";

// Finite import of the previous browser-only checkpoint. Preserve its original
// expiry and verify side, departure, legal continuations and analysis rules.
const key = dataset => "tempo.paste.v1." + dataset;
const lifetime = 86400000;
const limit = 524288;
const uci = /^[a-h][1-8][a-h][1-8][qrbn]?$/;

async function forgetReview(dataset, saved) {
  try {
    return await navigator.locks.request(key(dataset), { signal: AbortSignal.timeout(1000) }, () => {
      if (window.localStorage.getItem(key(dataset)) !== saved.raw) return false;
      window.localStorage.removeItem(key(dataset));
      return true;
    });
  } catch { return false; }
}

function loadLegacy(dataset, position, cleanup = false) {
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
    return { route: clean, color, expires, records, boundary: saved.boundary, raw, dataset };
  } catch {
    if (cleanup && raw) void forgetReview(dataset, { raw });
    return null;
  }
}

function boundary(book) {
  return JSON.stringify([book.kind, book.ply, book.revision, scanRules]);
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
      return entry.confirm ? { confirm:true } : null;
    }
    if (entry?.done !== true || Object.keys(entry).some(name => name !== "hit" && name !== "done")) return null;
    if (entry.hit == null) return { done: true };
    try { return { done: true, hit: restoreHit(entry.hit, history[plan.turns[index].ply]) }; }
    catch { return null; }
  });
}

// Only opaque handles survive a confirmed command. The Mac owns progress and
// expiry. A start journal contains the moves until its receipt arrives.
const journal = dataset => "tempo.paste.v2." + dataset;
const stale = () => Object.assign(new Error("The latest review changed. Reopen it from Games."), { terminal: true });
const unavailable = () => Object.assign(new Error("Allow browser storage to save and recover this review."), { terminal: true });
function read(dataset) {
  try {
    const raw = window.localStorage.getItem(journal(dataset));
    if (!raw) return null;
    if (raw.length > limit) throw Error();
    const entry = JSON.parse(raw);
    if (!entry.browser || !entry.review || (entry.pending && !["start","clear","resume","pause"].includes(entry.pending.action))) throw Error();
    return entry;
  } catch { throw unavailable(); }
}

export const concernsReview = (event, dataset) => !event.key || event.key === journal(dataset);

export function loadReview(dataset, position, cleanup = false) {
  try {
    const current = read(dataset);
    return current?.cleared ? null : current ?? loadLegacy(dataset, position, cleanup);
  }
  catch { return null; }
}

function write(dataset, entry) {
  try {
    const storage = window.localStorage;
    if (entry) {
      const raw = JSON.stringify(entry);
      if (raw.length > limit) throw Error();
      storage.setItem(journal(dataset), raw);
    } else storage.removeItem(journal(dataset));
  } catch { throw unavailable(); }
}

function identity(dataset, entry) {
  return { dataset, browser: entry.browser, review: entry.review };
}

async function deliver(dataset, entry, signal) {
  const { action, body } = entry.pending ?? { action: "status", body: identity(dataset, entry) };
  if (body.dataset !== dataset || body.browser !== entry.browser || body.review !== entry.review) throw stale();
  let result;
  try {
    // Hiding the tab cancels disposable status only. Already journaled
    // commands may finish delivery within the original attempt budget.
    const timeout = AbortSignal.timeout(6000);
    const delivery = entry.pending ? timeout : AbortSignal.any([signal, timeout]);
    const keepalive = Boolean(entry.pending) && new Blob([JSON.stringify(body)]).size <= 60 * 1024;
    result = await api("games/review/" + action, body, delivery, { requireJson: true, keepalive });
  } catch (error) {
    // A different library or predecessor server cannot settle this journal.
    if (error.status === 412 ||
        (error.status === 404 && error.code !== "review_absent") ||
        (error.status === 410 && error.code !== "review_expired") ||
        (error.status === 409 && error.code !== "review_conflict")) throw error;
    // Completion or another controller may win before a pause or resume.
    // Initial delivery and replay both resolve the exact addressed job.
    if ((action === "pause" || action === "resume") && (error.status === 409 || error.status === 410)) {
      const prior = { browser: entry.browser, review: entry.review, command: body.expected };
      write(dataset, prior);
      signal.throwIfAborted();
      return deliver(dataset, prior, signal);
    }
    if (error.status === 404 || error.status === 410) {
      write(dataset, error.status === 410 ? entry.pending?.prior : null);
      if (action === "clear" && error.status === 404) return { state: "cleared" };
      throw Object.assign(new Error("This review has expired or is unavailable."), { terminal: true });
    }
    if ([400, 409, 413, 422].includes(error.status)) {
      if (entry.pending) write(dataset, entry.pending.prior);
      if (error.status === 409) throw stale();
      throw Object.assign(new Error("This game could not be analyzed."), { terminal: true });
    }
    throw error;
  }
  if (entry.pending && result.command !== body.command) throw Error("Unconfirmed review command");
  if (result.state === "cleared") {
    // Keep the opaque tombstone address so a subsequent start reuses this browser slot.
    write(dataset, { browser: entry.browser, review: entry.review, cleared: true });
    return result;
  }
  if (!["running","waiting","paused","complete","failed"].includes(result.state) ||
      !Array.isArray(result.records) || !result.command) throw Error("Invalid review receipt");
  const confirmed = { browser: entry.browser, review: entry.review, command: result.command };
  if (entry.pending || entry.command !== result.command) write(dataset, confirmed);
  if (action === "start") window.localStorage.removeItem(key(dataset));
  return result;
}

// Serialize one bounded delivery per browser. Never replace an uncertain
// command with a later command before reconciling its immutable request.
async function locked(dataset, signal, task) {
  if (!navigator.locks?.request) throw unavailable();
  return navigator.locks.request(key(dataset), {
    signal: AbortSignal.any([signal, AbortSignal.timeout(1500)])
  }, task);
}

export function openReview(dataset, entry, signal) {
  return locked(dataset, signal, async () => {
    const latest = read(dataset);
    if (!latest || latest.review !== entry.review) throw stale();
    const result = await deliver(dataset, latest, signal);
    if (result.state === "cleared") throw stale();
    return result;
  });
}

export async function clearReview(dataset, saved, signal) {
  if (!saved.review) return forgetReview(dataset, saved);
  return locked(dataset, signal, async () => {
    let latest = read(dataset);
    if (latest?.review !== saved.review) throw stale();
    if (latest.pending) {
      if ((await deliver(dataset, latest, signal)).state === "cleared") return true;
      latest = read(dataset);
    }
    await send(dataset, latest, "clear", identity(dataset, latest), signal);
    return true;
  });
}

function send(dataset, prior, action, input, signal, onJournaled) {
  signal.throwIfAborted();
  const body = { ...input, command: crypto.randomUUID(), issued: Date.now() };
  const entry = { browser: body.browser, review: body.review, pending: { action, body, prior } };
  write(dataset, entry);
  onJournaled?.();
  return deliver(dataset, entry, signal);
}

export function reviewSession(dataset, saved, route, color) {
  let previous;
  try { previous = read(dataset)?.review; } catch { /* surfaced in syncReview */ }
  return { dataset, saved, route, color, previous, review: crypto.randomUUID() };
}

export function syncReview(session, book, plan, history, signal, action, onJournaled) {
  const { dataset, route, color, previous, saved } = session;
  return locked(dataset, signal, async () => {
    let latest = read(dataset);
    const basis = { kind: book.kind, ply: book.ply, revision: book.revision };
    const reuse = saved?.review && boundary(book) === boundary(saved.boundary);
    const target = reuse ? saved.review : session.review;
    if (latest?.review !== target && (session.sent || action || latest?.review !== previous || reuse)) throw stale();
    if (latest?.pending) {
      const result = await deliver(dataset, latest, signal);
      if (target === latest.review) {
        if (result.state === "cleared") throw stale();
        return result;
      }
      latest = read(dataset);
    }
    if (latest?.review === target) {
      if (latest.cleared) throw stale();
      if (!action || session.command !== latest.command) return deliver(dataset, latest, signal);
      return send(dataset, latest, action, { ...identity(dataset, latest), expected: latest.command }, signal, onJournaled);
    }
    if (saved?.review && (latest?.review !== saved.review || latest.cleared)) throw stale();
    const migrating = saved && !saved.review;
    if (migrating && (saved.expires <= Date.now() || window.localStorage.getItem(key(dataset)) !== saved.raw)) throw stale();
    const records = migrating ? restoreRecords(saved, route, color, book, plan, history) : [];
    const input = { dataset, browser: latest?.browser ?? crypto.randomUUID(), review: target,
      previous: latest?.review ?? null, fen: route.fen, moves: route.moves, color, boundary: basis, records,
      ...(saved?.review && { revalidate: true }),
      ...(migrating && { migrated_expires: saved.expires }) };
    signal.throwIfAborted();
    session.sent = true;
    return send(dataset, latest, "start", input, signal);
  });
}
