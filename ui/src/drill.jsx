import { sha256 } from "@noble/hashes/sha2.js";
import { bytesToHex } from "@noble/hashes/utils.js";
import { usePracticeLook } from "./practice_look.js";
import React, { useCallback, useEffect, useRef, useState } from "react";
import { api, readViewWithRetry, visibleRead } from "./api.js";
import { ChessBoard, useBoardPlayback } from "./board.jsx";
import { ExerciseFeedback, moveShapes } from "./exercise_feedback.jsx";
import { ExerciseLayout } from "./exercise_layout.jsx";
import { useRepertoirePages } from "./repertoire_pages.js";
import { useLearningFeedback } from "./learning_feedback.jsx";
import { useSuccessContinuation } from "./success_continuation.js";
import { openingPause } from "./opening_playback.js";

export function Drill({ onLearn, overlayOpen, playbackDelayMs, opening, onExit }) {
  const [color, choose] = useState(() => {
    try { return sessionStorage.getItem("tempo.drill.color"); } catch { return null; }
  });
  const [dataset, setDataset] = useState(null);
  const [issue, setIssue] = useState(null);
  const [retry, setRetry] = useState(0);
  const confirmDataset = useCallback(async signal => {
    try {
      const context = await readViewWithRetry("context", signal);
      if (signal.aborted) return;
      if (typeof context?.dataset !== "string" || !context.dataset) throw new Error("Drill dataset unavailable.");
      setDataset(context.dataset);
      return context.dataset;
    } catch (error) {
      if (!signal.aborted) setIssue(error.message);
    }
  }, []);
  useEffect(() => visibleRead(confirmDataset), [confirmDataset, retry]);
  if (issue || (dataset && opening && opening.dataset !== dataset)) return <div role="alert">
    {issue ?? "The dataset changed. Choose the opening again."}
    <button onClick={() => { setDataset(null); setIssue(null); setRetry(value => value + 1); }}>Retry</button>
    {onExit && <button onClick={onExit}>Back to study options</button>}
  </div>;
  if (!dataset) return <p role="status">Checking drill dataset…</p>;
  const practiceColor = opening?.color ?? color;
  const identity = JSON.stringify([dataset, practiceColor, opening?.repertoire, opening?.line, opening?.reviewLaunch]);
  return practiceColor ? <Session key={identity} dataset={dataset} confirmDataset={confirmDataset}
    onLearn={onLearn} color={practiceColor} opening={opening} stop={changed => {
      if (onExit) return onExit();
      try { sessionStorage.removeItem("tempo.drill.color"); } catch {}
      choose(null);
      if (changed) {
        setDataset(null);
        setRetry(value => value + 1);
      }
    }}
    overlayOpen={overlayOpen} playbackDelayMs={playbackDelayMs} />
    : <section className="drill-start">
      <h1>Drill openings</h1>
      <p>Recall learned moves. Misses and reveals go to Study as Again. Correct moves leave your schedule unchanged.</p>
      <div className="controls">
        <button onClick={() => { try { sessionStorage.setItem("tempo.drill.color","white"); } catch {} choose("white"); }}>White</button>
        <button onClick={() => { try { sessionStorage.setItem("tempo.drill.color","black"); } catch {} choose("black"); }}>Black</button>
      </div>
    </section>;
}

const filterBodyLimit = 64 * 1024;
const filterTooLarge = "Select fewer repertoires or choose All repertoires.";

function RepertoireFilter({ dataset, color, selected, view, pending, failed, rejected, apply, close }) {
  const [draft, setDraft] = useState(() => new Set(selected));
  const { rows, loaded, more, busy, error, load } = useRepertoirePages(undefined, true, color, dataset);
  const changed = selected.length !== draft.size || selected.some(id => !draft.has(id));
  const body = view && { ...cursor(view), repertoire_ids: [...draft] };
  const tooLarge = body && new TextEncoder().encode(JSON.stringify(body)).byteLength > filterBodyLimit;
  const sameRejection = rejected?.length === draft.size && rejected.every(id => draft.has(id));

  function toggle(id) {
    setDraft(previous => {
      const next = new Set(previous);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }

  return <fieldset disabled={pending}>
    <legend>Repertoires</legend>
    <p>{draft.size ? `${draft.size} selected` : "All repertoires"}</p>
    {rows.map(row => <div key={row.id}>
      <label><input type="checkbox" checked={draft.has(row.id)} onChange={() => toggle(row.id)} />
        {row.example_line}</label>
    </div>)}
    {loaded && !rows.length && <p>No saved repertoires for this color.</p>}
    {error && <p role="alert">{error.message}</p>}
    {(tooLarge || sameRejection) && <p role="alert">{filterTooLarge}</p>}
    <div className="controls">
      {(more || error) && <button disabled={busy} onClick={() => load(error?.append ?? true)}>
        {error ? "Retry list" : "Load more repertoires"}</button>}
      {draft.size > 0 && <button onClick={() => setDraft(new Set())}>All repertoires</button>}
      <button disabled={pending || failed || !body || !changed || tooLarge || sameRejection}
        onClick={() => apply(body)}>Apply</button>
      <button onClick={close}>Close</button>
    </div>
  </fieldset>;
}

function cursor(view) {
  return { session_id: view.session_id, incarnation: view.incarnation, revision: view.revision };
}

// Dispose without requesting permission to redisplay an exercise. If an
// accepted reply was lost, only its cursor is needed for an exact retry.
async function stopSession(sessionId, saved, storageKey) {
  async function existingAddress(incarnation) {
    try {
      const current = await api("drill/stop-cursor", { session_id: sessionId, incarnation },
        AbortSignal.timeout(2000), { requireJson: true });
      if (current?.session_id !== sessionId || typeof current.incarnation !== "string" ||
          (incarnation && current.incarnation !== incarnation) || !Number.isSafeInteger(current.revision) ||
          current.revision < 0) throw new Error("Drill stop address was not confirmed.");
      return cursor(current);
    } catch (error) {
      if (error.code === "drill_session_expired") return null;
      throw error;
    }
  }
  let address = saved ?? await existingAddress();
  async function terminate(target) {
    if (!target) return { stopped: true };
    try { if (storageKey) sessionStorage.setItem(storageKey + "/stop", JSON.stringify(target)); } catch {}
    try {
      return await api("drill/stop", target, AbortSignal.timeout(2000), { requireJson: true });
    } catch (error) {
      if (error.code === "drill_session_expired") return { stopped: true };
      throw error;
    }
  }
  let receipt;
  try {
    receipt = await terminate(address);
  } catch (error) {
    if (error.code !== "drill_revision_conflict") throw error;
    address = await existingAddress(address.incarnation);
    receipt = await terminate(address);
  }
  if (receipt?.stopped !== true) throw new Error("Drill stop was not confirmed.");
}

function drillPlayback(view, operation, body, issued) {
  const playback = view?.playback;
  if (!playback || view.session_id !== body.session_id || typeof playback.before !== "string" ||
      !Array.isArray(playback.moves) || playback.moves.at(-1) !== view.last_move) return null;
  if (operation !== "start" && (view.incarnation !== body.incarnation ||
      view.revision !== body.revision + 1)) return null;
  if (playback.reset === true) {
    return playback.moves.length <= 1 &&
      (["start", "continue", "restart", "filter"].includes(operation) || view.status === "reset") ? playback : null;
  }
  return playback.reset === false && operation === "move" && playback.before === issued?.fen &&
    playback.moves[0] === body.uci && playback.moves.length <= 2 ? playback : null;
}

// A duplicated tab inherits a snapshot of sessionStorage. Share recent
// root revisions under an opaque session digest. Four candidate slots per
// address bound each lookup, with at most 256 small records across all tabs.
function sharedRound(view, revision) {
  if (!view?.session_id || !view.incarnation) return revision;
  try {
    const digest = sha256(new TextEncoder().encode(JSON.stringify([view.session_id, view.incarnation])));
    const id = bytesToHex(digest);
    let oldest;
    let roots = [];
    for (let i = 0; i < 4; i++) {
      const key = "tempo.drill.look." + (64 * i + digest[i] % 64);
      const row = JSON.parse(localStorage.getItem(key));
      if (row?.id === id) {
        if (revision === null) {
          localStorage.removeItem(key);
          return null;
        }
        // A delayed delivery may precede another tab's latest restart.
        if (Array.isArray(row.roots)) {
          roots = row.roots.slice(0, 8).filter(n => Number.isSafeInteger(n) && n > 0);
        }
        oldest = { key };
        break;
      }
      const touched = Number.isSafeInteger(row?.touched) ? row.touched : 0;
      if (!oldest || touched < oldest.touched) oldest = { key, touched };
    }
    const addressed = Math.max(revision, ...roots.filter(n => n <= view.revision));
    if (revision > 0 && !roots.includes(revision)) {
      roots = [...roots, revision].sort((a, b) => b - a).slice(0, 8);
      if (roots.includes(revision)) {
        try { localStorage.setItem(oldest.key, JSON.stringify({ id, roots, touched: Date.now() })); } catch {}
      }
    }
    return addressed;
  } catch {} // Storage is optional. The tab still owns its last known draw.
  return revision;
}

function Session({ dataset, confirmDataset, onLearn, color, opening, stop, overlayOpen, playbackDelayMs }) {
  const [filterOpen, setFilterOpen] = useState(false);
  const [selected, setSelected] = useState([]);
  // Position Review is launch-scoped. Library and general Drill retain
  // their independent resumable sessions, including pending Stop requests.
  const launch = opening?.reviewLaunch;
  const storageKey = launch ? null : JSON.stringify(["tempo.drill.session", color, dataset, opening?.repertoire, opening?.line]);
  // Preserve only the addressed command. A new Position Review can resolve
  // a lost receipt for this line, but must never display the old board.
  const pendingKey = JSON.stringify(["tempo.drill.pending", color, dataset,
    opening?.repertoire, opening?.line, Boolean(launch)]);
  const startSelection = useRef(launch ? [] : null);
  if (startSelection.current === null) {
    try { startSelection.current = JSON.parse(sessionStorage.getItem(storageKey + "/scope")) ?? []; }
    catch { startSelection.current = []; }
  }
  // A playable root carries its accepted reset revision, even when Start
  // or Resume recovers a lost reply. Later moves replace that playback.
  const roundKey = storageKey && storageKey + "/look-round";
  const round = useRef(null);
  const [response, show] = useState(null);
  const view = response?.view;
  const look = usePracticeLook(view && ["drill", view.session_id, view.incarnation,
    response.round]);
  const [busy, setBusy] = useState(true);
  const [failure, fail] = useState(null);
  const [filterRejected, rejectFilter] = useState(null);
  const active = useRef(null);
  const latest = useRef(null);
  const visibilityEpoch = useRef(0);
  const mounted = useRef(true);
  const [sessionId, setSessionId] = useState(() => {
    if (launch) return launch;
    try { return sessionStorage.getItem(storageKey) || crypto.randomUUID().replaceAll("-", ""); }
    catch { return crypto.randomUUID().replaceAll("-", ""); }
  });
  const [stopFailure, setStopFailure] = useState(null);
  const [stopping, setStopping] = useState(false);
  const stopInFlight = useRef(false);
  const stoppedSession = useRef(null);
  useEffect(() => {
    if (!storageKey) return;
    try {
      sessionStorage.setItem(storageKey, sessionId);
      sessionStorage.setItem(storageKey + "/scope", JSON.stringify(startSelection.current));
    } catch {}
  }, [storageKey, sessionId]);
  const send = useCallback(async (operation, body) => {
    if (active.current || document.hidden) return;
    if (operation === "start" || operation === "resume") {
      let pending;
      try { pending = JSON.parse(sessionStorage.getItem(pendingKey)); } catch {}
      if (["move", "reveal"].includes(pending?.operation) && pending.body?.session_id) {
        ({ operation, body } = pending);
      }
    }
    const journaled = operation === "move" || operation === "reveal";
    const intent = journaled && JSON.stringify({ operation, body });
    if (journaled) {
      try {
        const prior = sessionStorage.getItem(pendingKey);
        if (prior !== null && prior !== intent) {
          setBusy(false);
          fail({ code: "previous_drill", message: "Another drill command is waiting for confirmation. Retry to recover it." });
          return;
        }
        if (prior === null) sessionStorage.setItem(pendingKey, intent);
      }
      catch {
        setBusy(false);
        fail({ operation, body, message: "Unable to save this drill command. Enable tab storage and retry." });
        return;
      }
    }
    function settle() {
      if (!journaled) return;
      try { if (sessionStorage.getItem(pendingKey) === intent) sessionStorage.removeItem(pendingKey); } catch {}
    }
    const epoch = visibilityEpoch.current;
    const mayPresent = () => mounted.current && !document.hidden && epoch === visibilityEpoch.current;
    const issued = latest.current;
    const signal = AbortSignal.timeout(2000);
    const request = () => api("drill/" + operation, body, signal, { requireJson: true });
    const delivery = request().catch(async error => {
      if (error.status !== 503 || error.code !== "view_unavailable" || !mounted.current) throw error;
      await new Promise(resolve => setTimeout(resolve, 300));
      if (!mayPresent() || signal.aborted) throw error;
      return request();
    });
    active.current = delivery;
    setBusy(true);
    fail(null);
    if (operation === "filter") rejectFilter(null);
    try {
      const result = await delivery;
      if (journaled && (result?.session_id !== body.session_id || result.incarnation !== body.incarnation ||
          !Number.isSafeInteger(result.revision) || result.revision !== body.revision + 1)) {
        throw new Error("Drill reply was not confirmed. Retry the same command.");
      }
      if (mounted.current) settle();
      if (journaled && body.session_id !== sessionId) {
        if (launch && mounted.current) {
          // The previous launch can now be released without losing its receipt.
          void stopSession(body.session_id, cursor(result), null).catch(() => {});
        }
        if (mayPresent()) fail({ code: "previous_drill", message: result.revealed_uci
          ? "Previous drill saved as Again. Retry to start this line."
          : "Previous drill confirmed. Retry to start this line." });
        return;
      }
      latest.current = result;
      if (mayPresent()) {
        let prior = round.current;
        if (!prior && roundKey) {
          try { prior = JSON.parse(sessionStorage.getItem(roundKey)); } catch {}
        }
        const retained = prior?.session_id === result.session_id && prior.incarnation === result.incarnation &&
          Number.isSafeInteger(prior.revision) && prior.revision >= 0 && prior.revision <= result.revision ? prior.revision : 0;
        const root = result.playback?.reset === true ? result.revision : retained;
        const revision = roundKey ? sharedRound(result, root) : root;
        round.current = { session_id: result.session_id, incarnation: result.incarnation, revision };
        if (roundKey) try { sessionStorage.setItem(roundKey, JSON.stringify(round.current)); } catch {}
        if (operation === "filter" || operation === "start" || operation === "resume" || !issued) {
          setSelected(result.repertoire_ids ?? body.repertoire_ids ?? startSelection.current);
        }
        if (operation === "filter") setFilterOpen(false);
        show({ view: result, round: revision, playback: drillPlayback(result, operation, body, issued) });
      }
    } catch (e) {
      if (mayPresent()) {
        if (["drill_miss_accepted", "drill_session_expired", "drill_revision_conflict"].includes(e.code)) settle();
        if (["drill_miss_accepted", "opening_answer_withheld", "stale_dataset"].includes(e.code)) show(null);
        if (operation === "filter" && e.status === 413) rejectFilter(body.repertoire_ids);
        else fail({ message: e.code === "drill_miss_accepted"
          ? "Again saved in Study. This drill has ended. Retry to start a new drill." : e.message,
          operation, body, code: e.code });
      }
      return e.code;
    } finally {
      if (active.current === delivery) { active.current = null; if (mounted.current) setBusy(false); }
    }
  }, [roundKey, pendingKey, sessionId, launch]);
  const startBody = useCallback(() => {
    const ids = startSelection.current;
    const scope = opening ? { dataset: opening.dataset, repertoire_ids: [opening.repertoire], line: opening.line }
      : { dataset, general: true, ...(ids.length ? { repertoire_ids: ids } : {}) };
    return { session_id: sessionId, color, ...scope };
  }, [color, opening, sessionId, dataset]);
  const start = useCallback(() => send("start", startBody()), [send, startBody]);
  const finishStop = useCallback(async saved => {
    if (stopInFlight.current || active.current) return;
    stopInFlight.current = true;
    setStopping(true);
    setStopFailure(null);
    // Leaving a replaced dataset is local only. Keep its session and exact
    // command available for the next visit to that dataset.
    function leaveDataset() {
      if (mounted.current) stop(true);
    }
    try {
      if (failure?.code === "stale_dataset") return leaveDataset();
      // A stop cursor cannot distinguish a lost receipt from an undelivered
      // miss. Replay the immutable command before disposing its session.
      const pending = JSON.parse(sessionStorage.getItem(pendingKey));
      if (pending) {
        if (["move", "reveal"].includes(pending.operation) && pending.body?.session_id) {
          const context = await readViewWithRetry("context", AbortSignal.timeout(2000));
          if (!mounted.current) return;
          if (!context?.dataset) throw new Error("Drill dataset unavailable.");
          if (context.dataset !== dataset) return leaveDataset();
          if (await send(pending.operation, pending.body) === "stale_dataset") return leaveDataset();
        }
        if (sessionStorage.getItem(pendingKey) !== null) {
          throw new Error("The drill command is still unconfirmed. Retry stop to confirm it first.");
        }
        if (latest.current?.session_id === sessionId) saved = cursor(latest.current);
      }
      await stopSession(sessionId, saved, storageKey);
      if (storageKey) try {
        sharedRound(saved ?? latest.current ?? round.current, null);
        sessionStorage.removeItem(roundKey);
        sessionStorage.removeItem(storageKey);
        sessionStorage.removeItem(storageKey + "/scope");
        sessionStorage.removeItem(storageKey + "/stop");
      } catch {}
      stoppedSession.current = sessionId;
      if (launch) latest.current = null;
      if (mounted.current) stop();
    } catch (error) {
      if (error.code === "stale_dataset") return leaveDataset();
      if (mounted.current) setStopFailure(error.message);
    } finally {
      stopInFlight.current = false;
      if (mounted.current) { setStopping(false); setBusy(false); }
    }
  }, [sessionId, storageKey, stop, launch, roundKey, pendingKey, send, dataset, failure]);
  useEffect(() => {
    mounted.current = true;
    latest.current = null;
    show(null);
    let pendingStop;
    try { if (storageKey) pendingStop = JSON.parse(sessionStorage.getItem(storageKey + "/stop")); } catch {}
    // A blind exercise can begin in another tab. Forget the presentation
    // immediately, but let an issued command settle before resuming its cursor.
    let checking;
    const visibility = async () => {
      checking?.abort();
      const epoch = ++visibilityEpoch.current;
      show(null);
      if (document.hidden || stopInFlight.current || pendingStop) return;
      await active.current?.catch(() => {});
      if (!mounted.current || epoch !== visibilityEpoch.current || document.hidden || stopInFlight.current) return;
      checking = new AbortController();
      if (await confirmDataset(checking.signal) !== dataset || epoch !== visibilityEpoch.current || stopInFlight.current) return;
      if (latest.current) void send("resume", { session_id: sessionId, incarnation: latest.current.incarnation });
      else void start();
    };
    document.addEventListener("visibilitychange", visibility);
    if (pendingStop) void finishStop(pendingStop);
    else start();
    return () => {
      checking?.abort();
      document.removeEventListener("visibilitychange", visibility);
      visibilityEpoch.current++;
      mounted.current = false;
      if (!launch || stoppedSession.current === sessionId) return;
      // Main navigation can bypass the Stop button. Release the abandoned
      // session after any in-flight delivery, using only its exact cursor.
      Promise.resolve(active.current).catch(() => {}).then(() => {
        const last = latest.current;
        if (!mounted.current && !stopInFlight.current && (last?.session_id === sessionId || !last)) {
          // A failed delivery still needs the original session for exact replay.
          const pending = JSON.parse(sessionStorage.getItem(pendingKey));
          if (pending?.body?.session_id === sessionId) return;
          return stopSession(sessionId, last && cursor(last), null);
        }
      }).catch(() => {}); // Unconfirmed disposable sessions expire server-side.
    };
  }, [start, sessionId, launch, pendingKey, dataset, confirmDataset]);
  const command = useCallback((op, extra) => send(op, {
    ...cursor(view), ...extra,
  }), [view, send]);
  const playing = view && !["complete", "empty", "preparing"].includes(view.status);
  const motion = useBoardPlayback(view && {
    source: view, identity: `drill/${view.session_id}/${view.incarnation}`, revision: view.revision,
    fen: view.fen, playback: response.playback, restore: view.status === "wrong", instant: true,
    lastMove: view.last_move && [view.last_move.slice(0, 2), view.last_move.slice(2, 4)],
  }, { pauseMs: playbackDelayMs ?? openingPause.min, overlay: overlayOpen, blocked: busy || !!failure });
  const held = busy || stopping || Boolean(stopFailure || failure) || motion.held || motion.moving || motion.previewed;
  const locked = held || !playing;
  const outcome = view?.status === "wrong" || view?.revealed_uci ? "wrong"
    : view?.status === "complete" ? (view.had_miss_or_reveal ? "corrected" : "correct") : null;
  const decision = outcome ? JSON.stringify([view.session_id, view.incarnation, view.revision]) : null;
  const cue = useLearningFeedback(decision, outcome, held);
  // A resumed, unchanged completion after an interrupted restart needs an
  // explicit Next line, never a second automatic delivery.
  const [attemptedRestart, setAttemptedRestart] = useState(null);
  const recovered = attemptedRestart === decision && !busy && !failure;
  const autoNext = !opening?.line && outcome === "correct" && view.had_miss_or_reveal === false && !recovered;
  useSuccessContinuation(autoNext ? decision : null, held || filterOpen, () => {
    setAttemptedRestart(decision);
    command("restart");
  });
  useEffect(() => {
    if (view?.status !== "preparing" || held) return;
    let timer;
    function schedule() {
      clearTimeout(timer);
      if (!document.hidden) timer = setTimeout(() => command("continue"), 0);
    }
    schedule();
    document.addEventListener("visibilitychange", schedule);
    return () => {
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", schedule);
    };
  }, [view, command, held]);
  function playMove(uci) {
    if (!locked && !cue.waiting && !active.current && motion.preview(uci)) command("move", { uci });
  }
  const turnPrompt = motion.boardProps && view?.status === "playing"
    ? <>Move {motion.boardProps.game.moveNumber()} · {view.last_move &&
        <>Opponent played {view.last_move.slice(0, 2)}–{view.last_move.slice(2, 4)}. </>}Your move.{opening && " Select a piece and its destination."}</>
    : "Your move.";
  let board;
  if (view && motion.boardProps) {
    const { key, ...boardProps } = motion.boardProps;
    board = <ChessBoard look={look} boardKey={key} {...boardProps} orientation={view.color} learnerColor={view.color} legal={view.revealed_uci ? [view.revealed_uci] : view.legal_moves} feedbackOverlay={cue.overlay}
      shortcutsBlocked={motion.held || motion.moving || motion.previewed || busy}
      shapes={motion.moving || motion.previewed ? undefined : moveShapes(view.revealed_uci)} locked={locked || cue.waiting}
      onMove={locked || cue.waiting ? undefined : playMove} />;
  }
  function retry() {
    if (failure.code === "previous_drill" || (failure.body?.session_id !== sessionId &&
        ["drill_miss_accepted", "drill_session_expired", "drill_revision_conflict"].includes(failure.code))) {
      void start();
    } else if (failure.code === "drill_revision_conflict") {
      setFilterOpen(false);
      void send("resume", { session_id: sessionId, incarnation: latest.current?.incarnation ?? failure.body.incarnation });
    } else if (["drill_session_expired", "drill_miss_accepted"].includes(failure.code)) {
      if (latest.current) startSelection.current = selected;
      setFilterOpen(false);
      latest.current = null;
      setSessionId(crypto.randomUUID().replaceAll("-", ""));
    } else {
      send(failure.operation, failure.body);
    }
  }
  return <ExerciseLayout label="Repertoire drill" board={board}>
    <h1>{opening?.name ?? "Drill"}</h1><p>{color === "white" ? "White" : "Black"}</p>
    {view?.revealed_uci ? <p role="status">Again · Queued for Study review</p>
      : <p>Misses and reveals go to Study as Again. Correct moves leave your schedule unchanged.</p>}
    {!opening && <button aria-expanded={filterOpen} disabled={busy || stopping || Boolean(stopFailure) || Boolean(view?.revealed_uci)} onClick={() => setFilterOpen(open => !open)}>
      {selected.length ? `Repertoires (${selected.length})` : "Repertoires"}
    </button>}
    {filterOpen && <RepertoireFilter dataset={dataset} color={color} selected={selected} view={view}
      pending={busy || stopping || Boolean(stopFailure) || Boolean(view?.revealed_uci)} failed={!!failure} rejected={filterRejected}
      apply={body => send("filter", body)} close={() => setFilterOpen(false)} />}
    {!filterOpen && filterRejected && <p role="alert">{filterTooLarge}</p>}
    {failure && !stopFailure && !stopping && <div role="alert">{failure.message}{failure.code !== "stale_dataset" &&
      <> <button onClick={retry}>Retry</button></>}</div>}
    {motion.moving || motion.previewed && !failure ? <p role="status">Playing the line</p>
      : view?.revealed_uci && !motion.previewed ? <ExerciseFeedback fen={view.fen} answers={[view.revealed_uci]} guide rating="Correct the move" />
      : <p role="status">{{ preparing: "Finding introduced lines…", complete: "Line complete", empty: "No learned lines match this drill. Learn moves first, then return to practise them.",
        wrong: "Try again.", reset: "Repertoire changed. Starting again.",
        playing: turnPrompt }[view?.status] ?? "Starting drill…"}</p>}
    <div className="controls">
      {onLearn && view?.status === "empty" && !busy && !stopping && !failure &&
        <button onClick={() => onLearn(color)}>{opening ? "Learn new moves" : "Learn a saved opening"}</button>}
      {playing && !view.revealed_uci && <button disabled={locked} onClick={() => command("reveal")}>Show move</button>}
      {view && view.status !== "preparing" && !autoNext && <button disabled={held || Boolean(view.revealed_uci) || cue.waiting}
        onClick={() => command("restart")}>
        {view.status === "complete" ? opening?.line ? "Practice again" : "Next line" : view.status === "empty" ? "Try again" : "Restart line"}
      </button>}
      {stopFailure && <p role="alert">{stopFailure}</p>}
      <button disabled={busy || stopping} onClick={() => {
        let address;
        try { if (storageKey) address = JSON.parse(sessionStorage.getItem(storageKey + "/stop")); } catch {}
        void finishStop(address ?? (latest.current ? cursor(latest.current) : null));
      }}>{stopping ? "Stopping…" : stopFailure ? "Retry stop" : opening ? "Back to study options" : "Stop"}</button>
    </div>
  </ExerciseLayout>;
}
