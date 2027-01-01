import { sha256 } from "@noble/hashes/sha2.js";
import { bytesToHex } from "@noble/hashes/utils.js";
import React, { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import { commandAttempt, readViewWithRetry, reservedCommand, visibleRead } from "./api.js";
import { readPracticePlay, usePracticeVisibility, useWithheldResume, decodePuzzle, deliverPuzzleCommand, PuzzleBoard, iteratePuzzleRecovery } from "./puzzle_play.jsx";
import { nextPuzzleCommand, savePuzzleCommand } from "./puzzle-journal.js";
import { TacticalTrends } from "./tactical_trends.jsx";

const scope = "game-puzzles";
const base = "tactics/game-puzzles";
const archiveURL = base + "/archive";
// Start command delivery belongs to the collection, including deliveries
// admitted before a view unmount. Keep physical admission until settlement.
const activeStarts = new Map();
const startListeners = new Set();
let deliveryState = { foreground: 0, recovery: 0, departedFailures: 0 };
function subscribeStarts(listener) {
  startListeners.add(listener);
  return () => startListeners.delete(listener);
}
function readStartDeliveries() { return deliveryState; }
function startKey(intent) { return JSON.stringify([intent.dataset, intent.request]); }
// One successor per completed collection play, automatic or manual. Reconstruct its
// journal address even when the tab still points to that predecessor.
// Start receipts bind this UUID to the exact puzzle, revision and mode.
function successorRequest(dataset, play) {
  const input = JSON.stringify(["tempo.game-puzzle.successor.v1", dataset, play]);
  const bytes = sha256(new TextEncoder().encode(input)).slice(0, 16);
  bytes[6] = (bytes[6] & 15) | 128;
  bytes[8] = (bytes[8] & 63) | 128;
  const id = bytesToHex(bytes);
  return [id.slice(0, 8), id.slice(8, 12), id.slice(12, 16), id.slice(16, 20), id.slice(20)].join("-");
}
function publishStartDelivery(kind, delta, departedFailure = false) {
  deliveryState = { ...deliveryState, [kind]: deliveryState[kind] + delta,
    departedFailures: deliveryState.departedFailures + Number(departedFailure) };
  for (const listener of startListeners) listener();
}
function admitStartDelivery(kind, intent) {
  const key = startKey(intent);
  if (activeStarts.has(key) || deliveryState[kind] >= (kind === "foreground" ? 2 : 1)) return false;
  activeStarts.set(key, kind);
  publishStartDelivery(kind, 1);
  return true;
}
function finishStartDelivery(kind, intent, departedFailure) {
  activeStarts.delete(startKey(intent));
  publishStartDelivery(kind, -1, departedFailure);
}

// Move recovery follows the submitted decision, independent of the
// collection Start slots. A returning board can join its own delivery.
const moveDeliveries = new Map();
function deliverMove(lane, command) {
  const { dataset, play, step, played } = command.intent;
  const key = JSON.stringify([dataset, play, step, played]);
  for (const pending of moveDeliveries.values()) {
    if (pending.key === key) return pending.result;
  }
  if (moveDeliveries.has(lane)) throw new Error("Another move is still being confirmed. Retry.");
  const reservation = reservedCommand();
  const result = deliverPuzzleCommand(scope, command, undefined, undefined, reservation.send)
    .finally(() => reservation.release(() => moveDeliveries.delete(lane)));
  moveDeliveries.set(lane, { key, result });
  return result;
}

const pieces = {
  pawn: "Pawn", knight: "Knight", bishop: "Bishop", rook: "Rook", queen: "Queen", king: "King",
};
const phases = {
  idle: "Archive scan has not started",
  previous: "Archive was scanned with an earlier detector",
  scanning: "Scanning your game archive…",
  qualifying: "Verifying tactics from your games…",
  pausing: "Pausing after the current game…",
  paused: "Archive qualification paused",
  complete: "Archive qualification complete",
  failed: "Archive qualification needs a retry",
};

function decodePage(value, dataset) {
  if (value?.dataset !== dataset || !Array.isArray(value.rows) || value.rows.length > 25 ||
      !Array.isArray(value.motifs) || value.motifs.length > 32 || value.motifs.some(motif => typeof motif !== "string") ||
      !(value.next === null || typeof value.next === "string") || value.rows.some(row =>
        typeof row.puzzle !== "string" || typeof row.revision !== "string" ||
        typeof row.game !== "string" || !Number.isSafeInteger(row.ply) || row.ply < 0 ||
        typeof row.motif !== "string" ||
        !Object.hasOwn(pieces, row.first_piece) || typeof row.played_day !== "string")) {
    throw new Error("Could not read the game puzzle list.");
  }
  return value;
}

export function GamePuzzles({ dashboard = false, ...props }) {
  const [dataset, setDataset] = useState(null);
  const [issue, setIssue] = useState(null);
  const [reload, setReload] = useState(0);
  const refreshDataset = useCallback(() => {
    setDataset(null);
    setIssue(null);
    setReload(value => value + 1);
  }, []);
  useEffect(() => visibleRead(async signal => {
    try {
      const context = await readViewWithRetry("context", signal);
      if (typeof context?.dataset !== "string" || !context.dataset) throw new Error("Could not identify the Tempo dataset.");
      if (!signal.aborted) setDataset(context.dataset);
    } catch (error) {
      if (!signal.aborted) setIssue(error.message);
    }
  }), [reload]);
  if (issue) return <p role="alert">{issue} <button onClick={refreshDataset}>Retry</button></p>;
  if (!dataset) return <p role="status">{dashboard ? "Loading dashboard…" : "Loading game puzzles…"}</p>;
  const Page = dashboard ? Dashboard : Collection;
  return <Page key={dataset} {...props} dataset={dataset} onDatasetChanged={refreshDataset} />;
}

// A set remembers the chosen order, exact Start identities and displayed
// results. Only the normal puzzle journal and server receipts settle plays.
function readSet(key, dataset) {
  try {
    const value = JSON.parse(sessionStorage.getItem(key));
    if (Array.isArray(value?.entries) && value.entries.length && value.entries.length <= 10 &&
        value.entries.every(entry => entry.dataset === dataset && typeof entry.puzzle === "string" &&
          typeof entry.revision === "string" && typeof entry.game === "string" &&
          typeof entry.motif === "string" && Number.isSafeInteger(entry.ply) &&
          /^[a-f0-9-]{36}$/i.test(entry.practiceRequest)) &&
        Array.isArray(value.results) && value.results.length <= value.entries.length &&
        value.results.every(result => ["Again", "Good", "Skipped"].includes(result))) return value;
  } catch { /* Browsing still works if session storage is unavailable. */ }
  return null;
}

function decodeDraw(value, dataset) {
  const { weights, entry } = value ?? {};
  if (value?.dataset !== dataset || !Array.isArray(weights) || weights.length > 32 ||
      weights.some(pair => !Array.isArray(pair) || pair.length !== 2 || typeof pair[0] !== "string" ||
        !pair[0] || pair[0].length > 80 || !Number.isSafeInteger(pair[1]) || pair[1] <= 0) ||
      (entry !== null && (!weights.length || entry?.dataset !== dataset ||
        ![entry.puzzle, entry.game, entry.revision, entry.motif].every(field => typeof field === "string" && field) ||
        !Number.isSafeInteger(entry.ply) || entry.ply < 0 || entry.ply >= 1024))) {
    throw new Error("Could not read the random game puzzle.");
  }
  return { entry, weights };
}

// Cache only the current address, not an answer or a list of prior draws.
// A remount retries the same Start, even if its receipt was lost.
function savedDraw(key, dataset) {
  try {
    const saved = JSON.parse(sessionStorage.getItem(key));
    const draw = decodeDraw(saved, dataset);
    if (/^[a-f0-9-]{36}$/i.test(draw.entry?.practiceRequest)) return draw;
    if (!draw.entry && draw.weights.length && typeof saved.previous === "string" && saved.previous.length <= 100)
      return { weights: draw.weights, previous: saved.previous };
  } catch { /* The command journal remains authoritative. */ }
  return {};
}

function RandomPractice({ dataset, leave, ...props }) {
  const key = "tempo.random-game-puzzle." + dataset;
  const [draw, setDraw] = useState(() => savedDraw(key, dataset));
  const { entry, weights, previous, issue } = draw;
  const pause = () => {
    try { sessionStorage.removeItem(key); } catch {}
    leave();
  };
  useEffect(() => {
    if (entry || issue || props.overlayOpen) return;
    return visibleRead(async signal => {
      const params = new URLSearchParams({ dataset });
      if (weights) params.set("weights", JSON.stringify(weights));
      if (previous) params.set("previous", previous);
      try {
        const next = decodeDraw(await readViewWithRetry(base + "/random?" + params, signal), dataset);
        if (signal.aborted) return;
        if (!next.entry) {
          setDraw({ ...draw, issue: "No game puzzles match your recent misses." });
          return;
        }
        const selected = { dataset, weights: weights ?? next.weights,
          entry: { ...next.entry, practiceRequest: crypto.randomUUID() } };
        try { sessionStorage.setItem(key, JSON.stringify(selected)); } catch {}
        setDraw(selected);
      } catch (error) {
        if (signal.aborted) return;
        if (error.code === "stale_dataset") props.onDatasetChanged();
        else setDraw({ ...draw, issue: error.message });
      }
    });
  }, [dataset, draw, props.overlayOpen]);
  if (!entry) return <>
    <button onClick={pause}>Back to dashboard</button>
    {issue ? <p role="alert">{issue} <button onClick={() => setDraw({ weights, previous })}>Retry</button></p>
      : <p role="status">Choosing a game puzzle…</p>}
  </>;
  function advance() {
    const next = { dataset, weights, entry: null, previous: entry.puzzle };
    try { sessionStorage.setItem(key, JSON.stringify(next)); } catch {}
    setDraw(next);
  }
  return <Collection {...props} key={entry.practiceRequest} dataset={dataset} startAt={entry}
    focus={{ continuous: true, pause, advance }} />;
}

function Dashboard({ dataset, openOpportunity, ...props }) {
  const key = "tempo.tactical-practice." + dataset;
  const [session, setSession] = useState(() => readSet(key, dataset));
  const [active, setActive] = useState(false);
  const [random, setRandom] = useState(false);
  const [temporary, setTemporary] = useState(false);
  const current = session?.entries[session.results.length];
  function show(next) {
    try {
      sessionStorage.setItem(key, JSON.stringify(next));
      setTemporary(false);
    } catch { setTemporary(true); }
    setSession(next);
    setActive(true);
  }
  function begin(entries) {
    show({ entries: entries.map(entry => ({ ...entry, practiceRequest: crypto.randomUUID() })), results: [] });
  }
  if (random) return <RandomPractice {...props} dataset={dataset} leave={() => setRandom(false)} />;
  if (!active) return <>
    <div className="controls">
      <button className="primary" onClick={() => setRandom(true)}>Random game puzzle</button>
    </div>
    {session && <div className="controls">
      <button onClick={() => setActive(true)}>{current ? "Resume practice set" : "View last set"}</button>
      <span>{session.results.length} of {session.entries.length} finished</span>
    </div>}
    <TacticalTrends dataset={dataset} onDatasetChanged={props.onDatasetChanged} open={openOpportunity}
      onPracticeSet={current ? undefined : begin} />
  </>;
  const { entries, results } = session;
  const pause = () => setActive(false);
  return <section aria-label="Focused practice">
    {temporary && <p role="status">This tab could not save your set. Individual puzzle commands still use normal recovery.</p>}
    {current ? <Collection {...props} key={current.practiceRequest} dataset={dataset} startAt={current}
      focus={{ number: results.length + 1, total: entries.length, pause,
        advance: result => show({ entries, results: [...results, result] }) }} />
      : <>
        <div className="page-heading">
          <h2>Practice set complete</h2>
          <button onClick={pause}>Back to dashboard</button>
        </div>
        <p role="status">{results.filter(result => result === "Good").length} solved · {results.filter(result => result === "Again").length} missed · {results.filter(result => result === "Skipped").length} skipped</p>
        <ol>{entries.map((entry, i) => <li key={entry.practiceRequest}>
          {entry.motif} · {results[i] === "Again" ? "Missed" : results[i] === "Good" ? "Solved" : "Skipped"}{" "}
          <button onClick={() => props.openGame(entry.game, entry.ply, dataset)}>View game · {entry.played_day}</button>
        </li>)}</ol>
      </>}
  </section>;
}

function ArchiveStatus({ dataset, onDatasetChanged }) {
  const [status, setStatus] = useState(null);
  const [issue, setIssue] = useState(null);
  const [pending, setPending] = useState(null);
  const [accepted, setAccepted] = useState(null);
  const [refresh, setRefresh] = useState(0);
  const inFlight = useRef(false);
  useEffect(() => visibleRead(async signal => {
    try {
      const reply = await readViewWithRetry(archiveURL + "?" + new URLSearchParams({ dataset }), signal);
      if (!Object.hasOwn(phases, reply?.phase) || !Number.isSafeInteger(reply.revision)) throw new Error("Invalid archive status.");
      if (!signal.aborted) setStatus(current => current?.revision > reply.revision ? current : reply);
    } catch (error) {
      if (signal.aborted) return;
      if (error.code === "stale_dataset") onDatasetChanged();
      else setStatus(null);
    }
  }, 5000), [dataset, onDatasetChanged, refresh]);

  async function control(intent) {
    if (inFlight.current) return;
    inFlight.current = true;
    setPending(intent);
    setIssue(null);
    try {
      const reply = await commandAttempt(archiveURL, intent);
      if (reply?.revision !== intent.revision + 1 || typeof reply.paused !== "boolean" ||
          (!intent.retry_recent && reply.paused !== intent.paused)) {
        throw new Error("Could not confirm the archive command.");
      }
      setAccepted({ revision: reply.revision, retryRecent: intent.retry_recent, paused: reply.paused });
      setPending(null);
      setRefresh(value => value + 1);
    } catch (error) {
      if (error.code === "stale_dataset") onDatasetChanged();
      else if (error.code === "answer_conflict") {
        setPending(null);
        setIssue("Archive status changed. Try again after it refreshes.");
        setRefresh(value => value + 1);
      } else setIssue(error.message);
    } finally {
      inFlight.current = false;
    }
  }

  async function scanArchive() {
    if (inFlight.current) return;
    inFlight.current = true;
    setPending({ scan: true });
    setIssue(null);
    try {
      const receipt = await commandAttempt("games/jobs", { provider: "archive", operation: "scan" });
      if (!Number.isSafeInteger(receipt?.id) || receipt.id <= 0) throw new Error("Could not confirm the archive scan.");
      setRefresh(value => value + 1);
    } catch (error) {
      setIssue(error.message);
    } finally {
      inFlight.current = false;
      setPending(null);
    }
  }

  const current = status && status.revision >= (accepted?.revision ?? 0) ? status : null;
  const active = current?.phase === "scanning" || current?.phase === "qualifying";
  const paused = ["paused", "pausing"].includes(current?.phase);
  const action = active ? "Pause archive qualification" :
    paused ? "Resume archive qualification" :
    current?.phase === "failed" ? "Retry archive qualification" : null;
  const confirmation = accepted?.retryRecent ? "Recent game qualification retry accepted" :
    accepted?.paused ? "Archive pause accepted" : "Archive resume accepted";
  return <div className="controls">
    {!current && accepted && <span role="status">{confirmation}</span>}
    <span role="status">{current ? phases[current.phase] : "Archive status unavailable"}</span>
    {action && current?.retained_controls !== false && !pending && <button onClick={() => control({ dataset, revision: current.revision, paused: active })}>{action}</button>}
    {current?.retained_controls === false && !active && !pending &&
      <button onClick={scanArchive}>Scan archive</button>}
    {current?.recent_failed && !pending && <button onClick={() => control({
      dataset, revision: current.revision, retry_recent: true, paused,
    })}>Retry recent game qualification</button>}
    {pending && !issue && <span role="status">Confirming archive command…</span>}
    {issue && <span role="alert">{issue} {pending && <button onClick={() => control(pending)}>Retry</button>}</span>}
  </div>;
}

function themeOf(entry) {
  return entry.motif.trim() || "Unclassified";
}

function Collection({ dataset, sounds, openGame, overlayOpen, onDatasetChanged, startAt, onJumpSettled, focus }) {
  usePracticeVisibility();
  const [theme, setTheme] = useState("");
  const [piece, setPiece] = useState("");
  const [from, setFrom] = useState("");
  const [through, setThrough] = useState("");
  const [blind, setBlind] = useState(true);
  const [pages, setPages] = useState([null]);
  const [snapshot, setSnapshot] = useState(null);
  const [listRetry, setListRetry] = useState(0);
  const [play, setPlay] = useState(null);
  const [startState, setStartState] = useState(null);
  const [startRecovery, setStartRecovery] = useState(0);
  const [recoveryIssue, setRecoveryIssue] = useState(null);
  const [restoreIssue, setRestoreIssue] = useState(null);
  const [restoreRetry, setRestoreRetry] = useState(null);
  const startCursor = useRef(null);
  const startFailure = useRef(null);
  const startRecoveryRunning = useRef(false);
  const startRecoveryRequested = useRef(false);
  const selection = useRef(0);
  const foregroundRequest = useRef(null);
  const hasSelection = useRef(false);
  const mounted = useRef(false);
  const refreshPlay = useRef(null);
  const [moveRecovery, setMoveRecovery] = useState(0);
  const [moveIssue, setMoveIssue] = useState(null);
  const moveCursor = useRef(null);
  const moveFailure = useRef(null);
  const deliveries = useSyncExternalStore(subscribeStarts, readStartDeliveries);
  const startSlots = deliveries.foreground;
  const startRecoveryWaiting = useRef(false);
  const observedFailures = useRef(deliveries.departedFailures);
  const requested = useRef(startAt);
  requested.current = startAt;
  const [nextEntry, setNextEntry] = useState(false);
  const invalidRange = from && through && from > through;
  const params = new URLSearchParams({ dataset });
  if (theme) params.set("motif", theme);
  if (piece) params.set("piece", piece);
  if (from) params.set("from", from);
  if (through) params.set("through", through);
  if (pages.at(-1)) params.set("after", pages.at(-1));
  const viewIdentity = params.toString();
  const visible = snapshot?.identity === viewIdentity ? snapshot : null;
  const storageKey = "tempo.game-puzzle-play." + dataset;

  useEffect(() => {
    mounted.current = true;
    const hide = () => { if (document.hidden) refreshPlay.current?.abort(); };
    document.addEventListener("visibilitychange", hide);
    return () => {
      mounted.current = false;
      selection.current++;
      refreshPlay.current?.abort();
      document.removeEventListener("visibilitychange", hide);
    };
  }, []);

  function retrySavedStarts() {
    if (startRecoveryRunning.current) {
      startRecoveryRequested.current = true;
      return;
    }
    startCursor.current = null;
    startFailure.current = null;
    setRecoveryIssue(null);
    setStartRecovery(value => value + 1);
  }

  useEffect(() => {
    if (deliveries.departedFailures !== observedFailures.current) {
      observedFailures.current = deliveries.departedFailures;
      retrySavedStarts();
    } else if (startRecoveryWaiting.current && !deliveries.recovery) {
      startRecoveryWaiting.current = false;
      setStartRecovery(value => value + 1);
    }
  }, [deliveries.departedFailures, deliveries.recovery]);

  function resetPage() {
    setNextEntry(false);
    setPages([null]);
  }

  function restoreCollection(entry) {
    const address = entry.drill ?? entry.collection;
    if (typeof address !== "string") return;
    const query = new URLSearchParams(address);
    if (query.get("dataset") !== dataset || Boolean(query.get("motif")) !== Boolean(entry.drill)) return;
    setTheme(query.get("motif") || "");
    if (entry.drill || query.get("piece")) setBlind(false);
    setPiece(query.get("piece") || "");
    setFrom(query.get("from") || "");
    setThrough(query.get("through") || "");
    setPages([query.get("after")]);
  }

  function collectionEntry({ puzzle, revision, game, ply, motif }) {
    const sequence = theme ? { drill: viewIdentity } : { collection: viewIdentity };
    return { puzzle, revision, game, ply, motif, ...sequence };
  }

  function forgetCompleted(playId) {
    try {
      if (JSON.parse(sessionStorage.getItem(storageKey))?.play === playId) sessionStorage.removeItem(storageKey);
    } catch { /* An unavailable browser cache cannot undo acceptance. */ }
  }

  function remember(view, entry) {
    const saved = { play: view.play, entry, ...(!view.result || view.correction?.guide ? { checkCorrection: true } : {}) };
    try { sessionStorage.setItem(storageKey, JSON.stringify(saved)); } catch { /* Retain the address in this mount. */ }
    if (view.acceptedRequest) {
      setPlay(null);
      setRestoreRetry({ saved, confirmed: selection.current });
    } else setPlay({ view, entry });
  }

  function leave() {
    selection.current++;
    hasSelection.current = true;
    foregroundRequest.current = null;
    setStartState(null);
    setRestoreIssue(null);
    retrySavedStarts();
    try { sessionStorage.removeItem(storageKey); } catch { /* Storage may be unavailable. */ }
    setPlay(null);
    moveCursor.current = null;
    moveFailure.current = null;
    setMoveIssue(null);
    setMoveRecovery(value => value + 1);
  }

  useEffect(() => {
    const restoringCollection = (play?.entry.drill ?? play?.entry.collection) === viewIdentity &&
      (!visible?.page || visible.error);
    if (focus || (play && !restoringCollection) || invalidRange) return;
    return visibleRead(async signal => {
      try {
        const page = decodePage(await readViewWithRetry(base + "?" + viewIdentity, signal), dataset);
        if (!signal.aborted) setSnapshot({ identity: viewIdentity, page });
      } catch (error) {
        if (signal.aborted) return;
        if (error.code === "stale_dataset") onDatasetChanged();
        else if (error.code === "stale_puzzle_cursor" && pages.at(-1)) {
          // The old page has no reliable successor. Refresh without starting a different puzzle.
          setSnapshot(null);
          resetPage();
        } else setSnapshot(prior => prior?.identity === viewIdentity && prior?.page
          ? { ...prior, error: error.message } : { identity: viewIdentity, error: error.message });
      }
    }, !play && pages.length === 1 ? 5000 : undefined);
  }, [viewIdentity, listRetry, Boolean(play), Boolean(invalidRange)]);

  async function loadPlay(id, entry, signal, generation = selection.current) {
    const addressed = { dataset, play: id, puzzle: entry.puzzle };
    const read = async () => decodePuzzle(await readPracticePlay(id, signal), scope, addressed);
    let view = await read();
    const item = await nextPuzzleCommand(scope, undefined, dataset, { play: id });
    signal?.throwIfAborted();
    if (item) {
      await deliverMove("selected", item.command);
      view = await read();
    }
    if (mounted.current && !signal?.aborted && selection.current === generation) {
      // A preceding game puzzle is only shown when it needs correction.
      if (!focus || entry.practiceRequest === startAt.practiceRequest || view.correction?.guide) remember(view, entry);
      return view;
    }
  }

  async function start(entry, prior, { jump, predecessor } = {}) {
    const command = prior ?? {
      kind: "start", entry, intent: { dataset, puzzle: entry.puzzle, revision: entry.revision,
        practice: true, request: focus ? entry.practiceRequest : predecessor ? successorRequest(dataset, predecessor) : crypto.randomUUID() },
    };
    if (!admitStartDelivery("foreground", command.intent)) {
      if (focus || play?.view.result || predecessor) setStartState({ issue: "Another puzzle is opening. Try again.", command, entry });
      return;
    }
    const generation = ++selection.current;
    hasSelection.current = true;
    const superseding = foregroundRequest.current && foregroundRequest.current !== command.intent.request;
    foregroundRequest.current = command.intent.request;
    if (superseding) retrySavedStarts();
    const current = () => mounted.current && selection.current === generation &&
      (!jump || requested.current === jump);
    setRestoreIssue(null);
    setStartState({ pending: true });
    const delivery = reservedCommand();
    let failed = false;
    try {
      const saved = await savePuzzleCommand(scope, command);
      // Cleanup is optional. Recovery checks this Start by the predecessor's
      // stable address before offering another continuation.
      if (predecessor) forgetCompleted(predecessor);
      const view = await deliverPuzzleCommand(scope, saved, accepted => {
        if (current()) remember(accepted, saved.entry);
      }, undefined, delivery.send);
      if (!current()) return;
      foregroundRequest.current = null;
      if (!view) {
        setStartState({ issue: focus ? "This puzzle is no longer available." : "This puzzle changed. Choose it again from the refreshed list.", stale: true });
        setListRetry(value => value + 1);
      } else {
        setStartState(null);
      }
    } catch (error) {
      failed = true;
      if (!current()) return;
      if (error.code === "stale_dataset") onDatasetChanged();
      else setStartState({ issue: error.message, command, entry });
    } finally {
      delivery.release(() => finishStartDelivery("foreground", command.intent, failed && !current()));
    }
  }

  // An unrelated Move sweep cannot gate an independent Start. Retain the
  // cursor across bounded pages when confirmed-receipt cleanup fails.
  useEffect(() => visibleRead(async signal => {
    try {
      const first = [scope, dataset, "move"];
      const page = { first, last: [...first, []], after: moveCursor.current };
      const iterator = iteratePuzzleRecovery(scope, { dataset, page, signal });
      let decision, complete;
      for (;;) {
        const step = await iterator.next(decision);
        if (signal.aborted) return;
        decision = undefined;
        if (step.done) { complete = step.value; break; }
        if (step.value.kind === "progress") moveCursor.current = step.value.key;
        else if (step.value.kind === "candidate") decision = "deliver";
        else if (step.value.kind === "failure") moveFailure.current ??= step.value.error;
        else if (step.value.kind === "deliver") {
          try { await deliverMove("recovery", step.value.command); decision = true; }
          catch (error) {
            if (error.code === "stale_dataset") throw error;
            moveFailure.current ??= error;
            decision = false;
          }
        }
      }
      if (signal.aborted) return;
      setMoveIssue(moveFailure.current?.message ?? null);
      if (!complete) setMoveRecovery(value => value + 1);
    } catch (error) {
      if (signal.aborted) return;
      if (error.code === "stale_dataset") onDatasetChanged();
      else setMoveIssue(error.message);
    }
  }), [dataset, moveRecovery]);

  // Recover the original request IDs in a separate, cursor-bounded lane.
  // A receipt may restore an idle view, but has no authority over a new selection.
  useEffect(() => visibleRead(async signal => {
    if (startRecoveryRunning.current) {
      startRecoveryRequested.current = true;
      return;
    }
    startRecoveryRunning.current = true;
    startRecoveryWaiting.current = false;
    const generation = selection.current;
    try {
      const first = [scope, dataset, "start"];
      const page = { first, last: [...first, []], after: startCursor.current };
      const iterator = iteratePuzzleRecovery(scope, { dataset, page, signal });
      let decision, complete;
      for (;;) {
        const step = await iterator.next(decision);
        if (signal.aborted) return;
        decision = undefined;
        if (step.done) { complete = step.value; break; }
        if (step.value.kind === "progress") startCursor.current = step.value.key;
        else if (step.value.kind === "candidate") {
          if (step.value.command.intent.request !== startAt?.practiceRequest &&
              step.value.command.intent.request !== foregroundRequest.current &&
              !activeStarts.has(startKey(step.value.command.intent))) decision = "deliver";
        } else if (step.value.kind === "failure") startFailure.current ??= step.value.error;
        else if (step.value.kind === "deliver") {
          if (step.value.command.intent.request === foregroundRequest.current ||
              activeStarts.has(startKey(step.value.command.intent))) continue;
          if (!admitStartDelivery("recovery", step.value.command.intent)) {
            startRecoveryWaiting.current = true;
            return;
          }
          const delivery = reservedCommand();
          let failed = false;
          try {
            await deliverPuzzleCommand(scope, step.value.command, accepted => {
              if (!signal.aborted && mounted.current && selection.current === generation &&
                  !requested.current && !hasSelection.current) {
                restoreCollection(step.value.command.entry);
                hasSelection.current = true;
                selection.current++;
                remember(accepted, step.value.command.entry);
              }
            }, undefined, delivery.send);
            decision = true;
          } catch (error) {
            failed = true;
            if (error.code === "stale_dataset") throw error;
            startFailure.current ??= error;
            decision = false;
          } finally {
            delivery.release(() => finishStartDelivery("recovery", step.value.command.intent, failed && signal.aborted));
          }
        }
      }
      if (signal.aborted) return;
      setRecoveryIssue(startFailure.current?.message ?? null);
      if (!complete && !startRecoveryRequested.current) setStartRecovery(value => value + 1);
    } catch (error) {
      if (signal.aborted) return;
      if (error.code === "stale_dataset") onDatasetChanged();
      else setRecoveryIssue(error.message);
    } finally {
      startRecoveryRunning.current = false;
      if (startRecoveryRequested.current && mounted.current) {
        startRecoveryRequested.current = false;
        retrySavedStarts();
      }
    }
  }), [dataset, startRecovery]);

  useEffect(() => visibleRead(async signal => {
    const generation = selection.current;
    let saved;
    try {
      if (restoreRetry?.confirmed !== undefined) {
        if (generation !== restoreRetry.confirmed) return;
      } else if (requested.current?.dataset === dataset) return;
      saved = restoreRetry?.saved ?? JSON.parse(sessionStorage.getItem(storageKey));
      if (saved?.play > 0 && typeof saved.entry?.puzzle === "string") {
        hasSelection.current = true;
        if (saved.entry.collection || saved.entry.drill) {
          // Reserve the exact request synchronously so the unrelated Start
          // sweep cannot consume it while we restore this tab's selection.
          const request = successorRequest(dataset, saved.play);
          const key = [scope, dataset, "start", request];
          foregroundRequest.current = request;
          const pending = await nextPuzzleCommand(scope, undefined, dataset, undefined, { first: key, last: key });
          if (signal.aborted || selection.current !== generation) return;
          if (pending) {
            if (indexedDB.cmp(pending.key, key) !== 0) throw new Error("The saved successor does not match this puzzle.");
            const { command } = pending;
            restoreCollection(command.entry);
            await start(command.entry, command, { predecessor: saved.play });
            return;
          }
          foregroundRequest.current = null;
        }
        restoreCollection(saved.entry);
        await loadPlay(saved.play, saved.entry, signal, generation);
        if (!signal.aborted && selection.current === generation) setRestoreIssue(null);
      }
    } catch (error) {
      if (signal.aborted || selection.current !== generation) return;
      if (error.code === "stale_dataset") onDatasetChanged();
      else setRestoreIssue({ code: error.code, message: error.message, saved, confirmed: restoreRetry?.confirmed });
    }
  }), [dataset, restoreRetry]);

  useEffect(() => {
    if (!nextEntry || !visible?.page || visible.error || overlayOpen || startSlots >= 2 || startAt || play) return;
    function openNext() {
      if (document.hidden || selection.current !== nextEntry.generation) return;
      setNextEntry(false);
      if (visible.page.rows.length) void start(collectionEntry(visible.page.rows[0]), undefined, { predecessor: nextEntry.predecessor });
    }
    document.addEventListener("visibilitychange", openNext);
    openNext();
    return () => document.removeEventListener("visibilitychange", openNext);
  }, [nextEntry, visible, overlayOpen, startSlots, startAt, play]);

  const openedAddress = useRef(null);
  const jumpRead = useRef(null);
  useEffect(() => () => { jumpRead.current?.abort(); jumpRead.current = null; }, [startAt, dataset]);
  useEffect(() => {
    if (!startAt || startAt.dataset !== dataset || deliveryState.foreground >= 2 || openedAddress.current === startAt) return;
    if (focus && activeStarts.has(startKey({ dataset, request: startAt.practiceRequest }))) return;
    openedAddress.current = startAt;
    async function openRequested() {
      if (play?.view.correction?.guide) return;
      let saved;
      try { saved = JSON.parse(sessionStorage.getItem(storageKey)); } catch {}
      const resumingSet = focus && saved?.entry?.practiceRequest === startAt.practiceRequest;
      let checkCorrection = false;
      if (saved?.play > 0 && typeof saved.entry?.puzzle === "string") {
        try {
          checkCorrection = resumingSet || saved.checkCorrection === true || saved.pendingCorrection === true ||
            Boolean(await nextPuzzleCommand(scope, undefined, dataset, {play:saved.play}));
        } catch (error) {
          if (mounted.current) setRestoreIssue({message:error.message,saved});
          return;
        }
      }
      if (checkCorrection) {
        if (!mounted.current || requested.current !== startAt) return;
        const controller = new AbortController();
        jumpRead.current = controller;
        try {
          const previous = await loadPlay(saved.play, saved.entry, controller.signal, selection.current);
          if (controller.signal.aborted) return;
          if (previous?.correction?.guide || resumingSet) return;
        } catch (error) {
          if (mounted.current && !controller.signal.aborted) setRestoreIssue({ code: error.code, message: error.message, saved });
          return;
        } finally {
          if (jumpRead.current === controller) jumpRead.current = null;
        }
      }
      if (mounted.current && requested.current === startAt) await start(startAt, undefined, { jump: startAt });
    }
    void openRequested().finally(() => onJumpSettled?.(startAt));
  }, [startAt, dataset, startSlots, deliveries.recovery, restoreRetry]);

  function retryRestore() {
    if (restoreIssue.confirmed === undefined) openedAddress.current = null;
    setRestoreIssue(null);
    setRestoreRetry({ saved: restoreIssue.saved, confirmed: restoreIssue.confirmed });
  }
  useWithheldResume(overlayOpen || play ? null : restoreIssue, retryRestore);
  const rows = visible?.page?.rows ?? [];
  const motifs = snapshot?.page?.motifs ?? [];
  const themeOptions = theme && !motifs.includes(theme) ? [...motifs, theme] : motifs;

  const focusedPlay = focus && play?.entry.practiceRequest === startAt.practiceRequest;
  const setControls = focus && <>
    <div className="page-heading">
      <h2>{play && !focusedPlay ? "Previous puzzle" : focus.continuous ? "Random game puzzle" : `Practice · ${focus.number} of ${focus.total}`}</h2>
      <button onClick={focus.pause}>{focus.continuous ? "Back to dashboard" : "Pause set"}</button>
    </div>
    {startState?.stale && <button onClick={() => focus.advance("Skipped")}>Skip unavailable puzzle</button>}
  </>;

  if (play) {
    const { view, entry } = play;
    const collection = entry.drill ?? entry.collection;
    const index = collection !== viewIdentity || visible?.error ? -1 : rows.findIndex(item =>
      item.game === entry.game && item.ply === entry.ply && item.puzzle === entry.puzzle && item.revision === entry.revision);
    const following = index >= 0 && rows[index + 1];
    const nextPage = index >= 0 && visible?.page?.next;
    const hasNext = focus ? focusedPlay : Boolean(following || nextPage);
    function advance() {
      const predecessor = view.play;
      if (focusedPlay) {
        focus.advance(view.result.rating);
        forgetCompleted(view.play);
      } else if (following) {
        void start(collectionEntry(following), undefined, { predecessor });
      } else if (nextPage) {
        leave();
        setPages(prior => [...prior, nextPage]);
        setNextEntry({ generation: selection.current, predecessor });
      }
    }
    return <PuzzleBoard key={view.play} view={view} scope={scope} sounds={sounds} allowDemonstration
      beginDelivery={() => command => deliverMove("selected", command)}
      onView={next => remember(next, entry)} onRefresh={() => {
        refreshPlay.current?.abort();
        const request = new AbortController();
        refreshPlay.current = request;
        if (document.hidden) request.abort();
        return loadPlay(view.play, entry, request.signal);
      }}
      onSolved={hasNext && !startState && (focusedPlay || !startAt && startSlots < 2) ? advance : undefined}
      onCorrected={focusedPlay && focus.continuous && !startState ? advance : undefined}
      blocked={Boolean(startState?.pending)} holdContinuation={overlayOpen} heading={<>
        {setControls || <>
          <button disabled={Boolean(view.correction?.guide)} onClick={leave}>Back to game puzzles</button>
          <h2>{entry.drill ? "Motif drill" : "Game puzzle"}</h2>
          {collection === viewIdentity && visible?.error && <span role="alert">{visible.error}{" "}
            <button onClick={() => setListRetry(value => value + 1)}>Retry puzzle list</button></span>}
        </>}
        {startState?.pending && <span role="status">Opening puzzle…</span>}
        {recoveryIssue && <span role="alert">{recoveryIssue} <button onClick={retrySavedStarts}>Retry saved starts</button></span>}
        {startState?.issue && <span role="alert">{startState.issue} {startState.command &&
          <button onClick={() => start(startState.entry, startState.command)}>Retry</button>}</span>}
      </>}
      continuation={<>
        <p>{entry.motif}</p>
        <button onClick={() => openGame(entry.game, entry.ply, dataset)}>View source game</button>
        {focus && !focusedPlay && !startState &&
          <button disabled={startSlots >= 2} onClick={() => start(startAt)}>{focus.continuous ? "Continue random practice" : "Continue practice set"}</button>}
        {view.result?.rating === "Again" && hasNext && !startState && (!focus?.continuous || !view.correction) &&
          <button disabled={!focusedPlay && startSlots >= 2} onClick={advance}>
            {focusedPlay && !focus.continuous && focus.number === focus.total ? "Finish set" : "Next puzzle"}</button>}
      </>} />;
  }

  if (focus) return <>
    {setControls}
    {restoreIssue ? <p role="alert">{restoreIssue.message} <button
      onClick={retryRestore}>Retry saved play</button></p>
      : startState?.issue ? <p role="alert">{startState.issue} {startState.command &&
        <button onClick={() => start(startState.entry, startState.command)}>Retry</button>}</p>
      : <p role="status">Opening puzzle…</p>}
  </>;
  return <section aria-label="Game puzzle collection">
    <h2>Practice from your games</h2>
    <p>Practise tactics you missed in your games. Only the first missed mate from each game is included.</p>
    <div className="controls game-puzzle-filters" role="group" aria-label="Game puzzle metadata">
      <button onClick={() => {
        if (!blind && (theme || piece)) {
          setTheme("");
          setPiece("");
          resetPage();
        }
        setBlind(!blind);
      }}>{blind ? "Choose a motif to drill" : "Hide themes and pieces"}</button>
      {!blind && <>
        <label>Motif <select value={theme} onChange={event => { setTheme(event.target.value); resetPage(); }}>
          <option value="">All themes</option>
          {themeOptions.map(value => <option key={value} value={value}>{value}</option>)}
        </select></label>
        <label>First-move piece <select value={piece} onChange={event => { setPiece(event.target.value); resetPage(); }}>
          <option value="">All pieces</option>
          {Object.entries(pieces).map(([value, label]) => <option key={value} value={value}>{label}</option>)}
        </select></label>
      </>}
      <label>Game date from <input type="date" value={from} onChange={event => {
        setFrom(event.target.value); resetPage();
      }} /></label>
      <label>Through <input type="date" value={through} onChange={event => {
        setThrough(event.target.value); resetPage();
      }} /></label>
      {(theme || piece || from || through) && <button onClick={() => {
        setTheme("");
        setPiece("");
        setFrom("");
        setThrough("");
        resetPage();
      }}>Clear filters</button>}
    </div>
    <p>Misses and reveals go to Study as Again. Correct solves leave your schedule unchanged.</p>
    {theme && !invalidRange && <div>
      <button disabled={!rows.length || startSlots >= 2 || startState?.pending}
        onClick={() => start(collectionEntry(rows[0]))}>Drill {theme}</button>
    </div>}
    {invalidRange && <p role="alert">The end date must be on or after the start date.</p>}
    {startState?.pending && <p role="status">Opening puzzle…</p>}
    {startSlots >= 2 && !startState?.pending && <p role="status">Waiting for saved starts to settle…</p>}
    {startState?.issue && <p role="alert">{startState.issue} {startState.command &&
      <button onClick={() => start(startState.entry, startState.command)}>Retry</button>}
    </p>}
    {restoreIssue && <p role="alert">{restoreIssue.message} <button
      onClick={retryRestore}>Retry saved play</button></p>}
    {recoveryIssue && <p role="alert">{recoveryIssue} <button onClick={retrySavedStarts}>Retry saved starts</button></p>}
    {moveIssue && <p role="alert">{moveIssue} <button onClick={() => {
      moveCursor.current = null;
      moveFailure.current = null;
      setMoveIssue(null);
      setMoveRecovery(value => value + 1);
    }}>Retry saved moves</button></p>}
    {!visible && !invalidRange && <p role="status">Loading game puzzles…</p>}
    {visible?.error && <p role="alert">{visible.error} <button onClick={() => setListRetry(value => value + 1)}>Retry</button></p>}
    {visible?.page && <>
      {visible.page.rows.length === 0 && <p>No playable game puzzles match this filter yet.</p>}
      <ul className="game-puzzle-list">
        {rows.map(entry => <li key={`${entry.game}:${entry.ply}`}>
          <button className="puzzle-row" disabled={startSlots >= 2 || startState?.pending} onClick={() => start(collectionEntry(entry))}>
            <strong>{blind ? "Game puzzle" : themeOf(entry) + " · " + pieces[entry.first_piece]}</strong>
            <span>Move {Math.floor(entry.ply / 2) + 1}</span>
            <span>{entry.played_day || "Undated game"}</span>
            <strong>{theme ? "Drill →" : "Practice →"}</strong>
          </button>
        </li>)}
      </ul>
      {(pages.length > 1 || visible.page.next) && <div className="controls">
        <button disabled={pages.length === 1} onClick={() => {
          setNextEntry(false);
          setPages(prior => prior.slice(0, -1));
        }}>Previous page</button>
        <span>Page {pages.length}</span>
        <button disabled={!visible.page.next} onClick={() => {
          setNextEntry(false);
          setPages(prior => [...prior, visible.page.next]);
        }}>Next page</button>
      </div>}
    </>}
    <ArchiveStatus dataset={dataset} onDatasetChanged={onDatasetChanged} />
  </section>;
}
