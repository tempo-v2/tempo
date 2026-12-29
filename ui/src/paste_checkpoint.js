import { api, readWorkspaceView } from "./api.js";
import { scanRules } from "./paste_review.js";
import { decodeLegacyRecords, decodeLegacyReview } from "./paste_legacy.js";

const key = dataset => "tempo.paste.v1." + dataset;
const limit = 524288;

// Caller holds the dataset lock. Only the exact checkpoint may be retired.
function removeLegacy(dataset, saved) {
  try {
    if (window.localStorage.getItem(key(dataset)) !== saved.raw) return false;
    window.localStorage.removeItem(key(dataset));
    return true;
  } catch { return false; }
}

async function forgetReview(dataset, saved) {
  try {
    return await navigator.locks.request(key(dataset), { signal: AbortSignal.timeout(1000) },
      () => !read(dataset) && removeLegacy(dataset, saved));
  } catch { return false; }
}

function loadLegacy(dataset, position, cleanup = false) {
  let raw;
  try {
    raw = window.localStorage.getItem(key(dataset));
    if (!raw) return null;
    if (raw.length > limit) throw Error();
    const saved = decodeLegacyReview(JSON.parse(raw), Date.now());
    position(saved.route);
    return { ...saved, raw, dataset };
  } catch {
    if (cleanup && raw) void forgetReview(dataset, { raw });
    return null;
  }
}

function boundary(book) {
  return JSON.stringify([book.kind, book.ply, book.revision, scanRules]);
}

export function restoreRecords(saved, route, color, book, plan, history) {
  if (!saved || saved.route !== route ||
      saved.color !== color || saved.boundary !== boundary(book) ||
      saved.records.length > plan.turns.length) return [];
  return decodeLegacyRecords(saved.records, plan, history);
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
    if (!entry.browser || !entry.review || (entry.dataset !== undefined && entry.dataset !== dataset) ||
        (entry.pending && !["start","clear","resume","pause"].includes(entry.pending.action))) throw Error();
    return entry;
  } catch { throw unavailable(); }
}

export const concernsReview = (event, dataset) => !event.key || event.key === journal(dataset);

export function loadReview(dataset, position, cleanup = false) {
  try {
    const current = read(dataset);
    if (!current) return loadLegacy(dataset, position, cleanup);
    return current.cleared ? null : identity(dataset, current);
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

// Entries in one dataset journal still belong to distinct browser slots.
function matches(entry, browser, review) {
  return entry && entry.browser === browser && entry.review === review;
}

function checkDelivery(dataset, entry) {
  // A late receipt or rejection may settle only the command that was sent.
  const latest = currentReview(dataset, identity(dataset, entry));
  if (latest.command !== entry.command || JSON.stringify(latest.pending) !== JSON.stringify(entry.pending)) throw stale();
}

async function deliver(dataset, entry, signal) {
  const { action, body, prior } = entry.pending ?? { action: "status", body: identity(dataset, entry) };
  if (body?.dataset !== dataset || !matches(body, entry.browser, entry.review)) throw stale();
  if (entry.pending) {
    const previous = action === "start" ? body.previous : body.review;
    if (prior) {
      if (!matches(prior, body.browser, previous) || prior.pending ||
          (prior.dataset !== undefined && prior.dataset !== dataset)) throw stale();
    } else if (previous != null) throw stale();
  }
  let result;
  try {
    if (entry.pending) {
      // Once journaled, commands keep their original delivery budget even on hide.
      const keepalive = new Blob([JSON.stringify(body)]).size <= 60 * 1024;
      result = await api("games/review/" + action, body, AbortSignal.timeout(6000), { requireJson: true, keepalive });
    } else {
      // Abort releases the journal lock. The next status still waits for physical settlement.
      result = await readWorkspaceView("games/review/status", signal, { data: body, timeoutMs: 6000 });
    }
  } catch (error) {
    // A different library or predecessor server cannot settle this journal.
    const owned = { 404: "review_absent", 409: "review_conflict", 410: "review_expired", 422: "review_invalid" };
    if (!Object.hasOwn(owned, error.status) || error.code !== owned[error.status]) throw error;
    checkDelivery(dataset, entry);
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
    if (error.status === 409 || error.status === 422) {
      if (entry.pending) write(dataset, entry.pending.prior);
      if (error.status === 409) throw stale();
      throw Object.assign(new Error("This game could not be analyzed."), { terminal: true });
    }
    throw error;
  }
  if (entry.pending && result.command !== body.command) throw Error("Unconfirmed review command");
  checkDelivery(dataset, entry);
  if (result.state === "cleared") {
    // Keep the opaque tombstone address so a subsequent start reuses this browser slot.
    write(dataset, { browser: entry.browser, review: entry.review, cleared: true });
    return result;
  }
  if (!["running","waiting","paused","complete","failed"].includes(result.state) ||
      (result.withheld !== true && !Array.isArray(result.records)) || !result.command) throw Error("Invalid review receipt");
  const confirmed = { browser: entry.browser, review: entry.review, command: result.command };
  if (entry.pending || entry.command !== result.command) write(dataset, confirmed);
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

function currentReview(dataset, saved) {
  const latest = read(dataset);
  if (saved.dataset !== dataset || !matches(latest, saved.browser, saved.review) || latest.cleared) throw stale();
  return latest;
}

export function openReview(dataset, entry, signal) {
  return locked(dataset, signal, async () => {
    const latest = currentReview(dataset, entry);
    const result = await deliver(dataset, latest, signal);
    if (result.state === "cleared") throw stale();
    return result;
  });
}

export async function clearReview(dataset, saved, signal) {
  if (saved.dataset !== dataset) throw stale();
  if (!saved.review) return forgetReview(dataset, saved);
  return locked(dataset, signal, async () => {
    let latest = currentReview(dataset, saved);
    if (latest.pending) {
      if ((await deliver(dataset, latest, signal)).state === "cleared") return true;
      latest = currentReview(dataset, saved);
    }
    await send(dataset, latest, "clear", identity(dataset, latest), signal);
    return true;
  });
}

function send(dataset, prior, action, input, signal, onJournaled) {
  signal.throwIfAborted();
  const body = { ...input, command: crypto.randomUUID(), issued: Date.now() };
  // Use the actual issue time for admission. Pending replay bypasses this check.
  if (body.migrated_expires !== undefined && body.migrated_expires <= body.issued) throw stale();
  const entry = { browser: body.browser, review: body.review, pending: { action, body, prior } };
  write(dataset, entry);
  onJournaled?.();
  return deliver(dataset, entry, signal);
}

export function reviewSession(dataset, saved, route, color) {
  // Resume already selected its predecessor. A legacy checkpoint observed no v2 review.
  const session = { dataset, saved, route, color, review: crypto.randomUUID() };
  try {
    if (saved && saved.dataset !== dataset) throw stale();
    const prior = saved ?? read(dataset);
    session.browser = prior?.browser ?? crypto.randomUUID();
    session.previous = prior?.review;
  } catch (error) { session.error = error; }
  return session;
}

export function selectedReview(session) {
  return session.sent ? identity(session.dataset, session) : session.saved;
}

export function syncReview(session, book, plan, history, signal, action, onJournaled) {
  if (session.error) return Promise.reject(session.error);
  const { dataset, browser, route, color, previous, saved } = session;
  return locked(dataset, signal, async () => {
    let latest = read(dataset);
    const basis = { kind: book.kind, ply: book.ply, revision: book.revision };
    // A protected Resume has no comparison basis. Recover the same address
    // before deciding whether a changed repertoire calls for replacement.
    if (saved?.review && !saved.boundary) {
      const current = currentReview(dataset, saved);
      const report = await deliver(dataset, current, signal);
      signal.throwIfAborted();
      if (report.withheld) return report;
      if (!report.boundary) throw stale();
      saved.boundary = report.boundary;
      if (boundary(book) === boundary(saved.boundary)) return report;
      latest = read(dataset);
    }
    const reuse = saved?.review && boundary(book) === boundary(saved.boundary);
    const target = reuse ? saved.review : session.review;
    const atTarget = matches(latest, browser, target);
    const atPrior = latest ? matches(latest, browser, previous) : previous === undefined;
    if (!atTarget && (session.sent || action || !atPrior || reuse)) throw stale();
    if (latest?.pending) {
      const result = await deliver(dataset, latest, signal);
      if (atTarget) {
        if (result.state === "cleared") throw stale();
        return result;
      }
      latest = read(dataset);
      if (latest && !matches(latest, browser, previous)) throw stale();
    }
    if (atTarget) {
      if (latest.cleared) throw stale();
      if (!action || session.command !== latest.command) return deliver(dataset, latest, signal);
      return send(dataset, latest, action, { ...identity(dataset, latest), expected: latest.command }, signal, onJournaled);
    }
    if (saved?.review && (!latest || latest.cleared)) throw stale();
    const migrating = saved && !saved.review;
    if (migrating) {
      let raw;
      try { raw = window.localStorage.getItem(key(dataset)); }
      catch { throw unavailable(); }
      if (saved.dataset !== dataset || raw !== saved.raw) throw stale();
    }
    const records = migrating ? restoreRecords(saved, route, color, book, plan, history) : [];
    const input = { dataset, browser, review: target,
      previous: latest?.review ?? null, fen: route.fen, moves: route.moves, color, boundary: basis, records,
      ...(saved?.review && { revalidate: true }),
      ...(migrating && { migrated_expires: saved.expires }) };
    const result = await send(dataset, latest, "start", input, signal, () => { session.sent = true; });
    // Only explicit migration knows the original bytes. Its receipt is already settled.
    if (migrating) removeLegacy(dataset, saved);
    return result;
  });
}
