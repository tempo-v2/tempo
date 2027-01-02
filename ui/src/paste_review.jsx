import { PgnPicker } from "./pgn_picker.jsx";
import React, { useEffect, useMemo, useRef, useState } from "react";
import { disposableAttempt, readWorkspaceView, subscribeOpeningDisclosure } from "./api.js";
import { position, Replay } from "./board.jsx";
import { moveLabel } from "./opening_workspace.jsx";
import { playerColor, scanPlan, scanState } from "./paste_review.js";
import { ReviewBoard } from "./paste_board.jsx";
import { reviewSession, selectedReview, openReview, concernsReview, syncReview, clearReview, loadReview } from "./paste_checkpoint.js";

export function PasteReview({ dataset, sounds, close }) {
  const [saved, setSaved] = useState(() => loadReview(dataset, position));
  const [pgn, setPgn] = useState("");
  const [source, setSource] = useState(null);
  const [writer, setWriter] = useState(null);
  const [color, setColor] = useState(null);
  const [error, setError] = useState("");
  const [clearing, setClearing] = useState(false);
  const [busy, setBusy] = useState(false);
  const request = useRef(null);
  useEffect(() => {
    if (!saved) loadReview(dataset, position, true);
    function hide() {
      if (document.hidden) {
        request.current?.abort();
        setBusy(false);
      }
    }
    document.addEventListener("visibilitychange", hide);
    return () => {
      document.removeEventListener("visibilitychange", hide);
      request.current?.abort();
    };
  }, []);
  function choose(side, route = source?.route, retained = null) {
    request.current?.abort();
    if (side) {
      setSaved(retained);
      setWriter(reviewSession(dataset, retained, route, side));
    }
    setColor(side);
  }
  async function reopen(current) {
    if (!current?.review) {
      const retained = loadReview(dataset, position, true);
      if (!retained || retained.raw !== current?.raw) {
        setSaved(retained);
        setError("This review has changed or expired.");
        return;
      }
    }
    request.current?.abort();
    const controller = new AbortController();
    request.current = controller;
    setBusy(true);
    setError("");
    try {
      if (current.review) {
        const result = await openReview(dataset, current, controller.signal);
        controller.signal.throwIfAborted();
        const route = { fen: result.fen, moves: result.moves };
        position(route);
        current = { ...current, route, color: result.color, boundary: result.boundary, expires: result.expires };
      }
      setBusy(false);
      setSource({ route: current.route });
      choose(current.color, current.route, current);
    } catch (error) {
      if (!controller.signal.aborted) {
        setBusy(false);
        setError(error.terminal ? error.message : "Could not reconnect. Try opening this review again.");
        setSaved(loadReview(dataset, position));
      }
    }
  }
  function pick(side) {
    if (side !== source.previousSide) return choose(side);
    const current = selectedReview(writer);
    if (current) void reopen(current);
    else setColor(side);
  }
  async function parse() {
    if (busy || !pgn.trim()) return;
    request.current?.abort();
    const controller = new AbortController();
    request.current = controller;
    setBusy(true);
    setError("");
    try {
      const signal = controller.signal;
      const game = await disposableAttempt("games/preview-pgn", { pgn }, signal, 12000);
      signal.throwIfAborted();
      setSaved(null);
      setSource({ ...game, previousSide: null });
      // The manual picker is available as soon as the PGN is parsed.
      if (game.white?.trim() || game.black?.trim()) {
        void disposableAttempt("settings", undefined, signal, 1500).then(settings => {
          const side = playerColor(game, settings);
          if (side && !signal.aborted) choose(side, game.route);
        }).catch(() => {}); // Account matching is optional.
      }
    } catch (problem) {
      if (!controller.signal.aborted) setError(problem.message);
    } finally {
      if (!controller.signal.aborted) setBusy(false);
    }
  }
  return <section aria-label="Review a game">
    <div className="page-heading"><h1>Review a game</h1>
      {source && <button onClick={() => { setBusy(false); setSaved(loadReview(dataset, position)); setSource(null); choose(null); setPgn(""); }}>New game</button>}
      <button onClick={close}>Back to Games</button></div>
    {!source ? <form onSubmit={event => { event.preventDefault(); void parse(); }}>
      <p>Your Mac keeps analyzing when you close your phone. This browser can reopen the latest review for 24 hours after the last successful check. Starting another review replaces it.</p>
      {saved && <div className="controls">
        <button type="button" disabled={busy || clearing} onClick={() => reopen(saved)}>Resume review</button>
        <button type="button" disabled={busy || clearing} onClick={async () => {
          const active = new AbortController();
          request.current = active;
          setClearing(true);
          setError("");
          try {
            if (!await clearReview(dataset, saved, active.signal)) throw Error();
            setSaved(null);
          } catch (error) {
            if (!active.signal.aborted) {
              setSaved(loadReview(dataset, position));
              setError(error.terminal ? error.message : "Could not confirm removal. Retry Clear review.");
            }
          } finally { setClearing(false); }
        }}>Clear review</button>
      </div>}
      <PgnPicker label="Upload game PGN" disabled={busy} scope={dataset} onChoose={setPgn}>
      <label>Game PGN<textarea rows={8} readOnly={busy} value={pgn} onInput={event => setPgn(event.target.value)} /></label>
      </PgnPicker>
      <button disabled={clearing || busy || !pgn.trim()}>{busy ? "Reading game…" : "Review game"}</button>
      {error && <p role="alert">{error}</p>}
    </form> : !color ? <><h2>Which side did you play?</h2>
      {["white", "black"].map(side => <button key={side} disabled={busy} onClick={() => pick(side)}>
        {side === "white" ? "White" : "Black"} {source[side]}</button>)}{error && <p role="alert">{error}</p>}</> :
      <Lookup key={color} {...{ dataset, color, sounds, writer }} route={source.route} change={() => { setSource({ ...source, previousSide: color }); setColor(null); }} />}
  </section>;
}

// The disconnected preview may still own the server slot. All deliveries
// and backoff share one comparison deadline, including suspended wall time.
async function compareReview(input, signal) {
  const deadline = Date.now() + 15000;
  try {
    return await comparisonPass(input, signal, deadline);
  } catch (error) {
    // Allow a delayed wake without a visibility event.
    // Only one fresh pass, never a late response or an unbounded restart.
    signal.throwIfAborted();
    if (Date.now() <= deadline + 2000 || document.hidden || window.navigator.onLine === false) throw error;
    return comparisonPass(input, signal, Date.now() + 15000);
  }
}

async function comparisonPass(input, signal, deadline) {
  const expires = performance.now() + 15000;
  function remaining() {
    signal.throwIfAborted();
    const ms = Math.ceil(Math.min(deadline - Date.now(), expires - performance.now()));
    if (ms <= 0) throw new Error("Comparison timed out");
    return ms;
  }
  for (let attempt = 0; ; attempt++) {
    try {
      const result = await readWorkspaceView("games/preview", signal, { data: input, timeoutMs: remaining() });
      remaining();
      return result;
    } catch (error) {
      if (attempt === 3 || !(error instanceof TypeError || error.status === 503)) throw error;
      await waitForRetry(signal, Math.min(remaining(), 1000 * 2 ** attempt));
    }
  }
}

function Withheld({ color, route, sounds, message }) {
  const [ply, seek] = useState(0);
  return <>
    <p role="status">{message || "Finish the active Study exercise to see this report."}</p>
    <Replay {...{route, color, sounds, ply}} onPly={seek} />
  </>;
}

function Lookup({ dataset, color, route, sounds, change, writer }) {
  const [book, setBook] = useState(null);
  const retry = useRef(null);
  useEffect(() => {
    let timer, request, settled = false, away = false, offline = window.navigator.onLine === false;
    async function refresh(event) {
      if (settled) return;
      clearTimeout(timer);
      if (event?.type === "pagehide") away = true;
      if (event?.type === "pageshow") away = false;
      if (event?.type === "pageshow" || (event?.type === "visibilitychange" && !document.hidden))
        offline = window.navigator.onLine === false;
      if (event?.type === "offline") offline = true;
      if (event?.type === "online") offline = false;
      if (away || document.hidden || offline) {
        request?.abort();
        if (offline) setBook({ kind: "unavailable" });
        return;
      }
      if (request) return;
      setBook(last => last?.withheld ? last : null);
      request = new AbortController();
      const { signal } = request;
      try {
        const result = await compareReview({ dataset, color, ...route }, signal);
        if (!signal.aborted) {
          settled = result.kind !== "unavailable";
          setBook(result);
          if (result.withheld) timer = setTimeout(refresh, 5000);
        }
      } catch {
        if (!signal.aborted) setBook({ kind: "unavailable" });
      } finally {
        request = null;
        // A fast return can arrive while the previous abort is settling.
        if (signal.aborted && !settled && !away && !document.hidden && !offline) void refresh();
      }
    }
    const unsubscribe = subscribeOpeningDisclosure(() => {
      if (settled) return; // Session observes the accepted job's disclosure.
      if (request) request.abort();
      else void refresh();
    });
    retry.current = () => { offline = false; void refresh(); };
    const events = ["online", "offline", "pagehide", "pageshow"];
    for (const name of events) window.addEventListener(name, refresh);
    document.addEventListener("visibilitychange", refresh);
    void refresh();
    return () => {
      settled = true;
      clearTimeout(timer);
      unsubscribe();
      request?.abort();
      retry.current = null;
      for (const name of events) window.removeEventListener(name, refresh);
      document.removeEventListener("visibilitychange", refresh);
    };
  }, [dataset, color, route]);
  return <>
    <button onClick={change}>Playing as {color} · Change side</button>
    {!book ? <p role="status">Finding the first departure…</p> :
      book.withheld ? <Withheld {...{color, route, sounds}} /> :
      book.kind === "unsupported" ? <p role="alert">Repertoire review requires a game from the standard starting position.</p> :
      book.kind === "unavailable" ? <p role="alert">Repertoire comparison unavailable. <button
        onClick={() => retry.current?.()}>Retry</button></p> :
        <Session {...{ dataset, color, route, sounds, book, writer }} />}
  </>;
}

function waitForRetry(signal, ms) {
  return new Promise((resolve, reject) => {
    signal.throwIfAborted();
    const timer = setTimeout(() => {
      signal.removeEventListener("abort", cancel);
      resolve();
    }, ms);
    function cancel() {
      clearTimeout(timer);
      reject(signal.reason);
    }
    signal.addEventListener("abort", cancel, { once: true });
  });
}

// The browser observes the job. Visibility, navigation and transport failures
// affect delivery only. The Mac owns scheduling and confirmed checkpoints.
function useScan(plan, history, book, writer) {
  const [view, update] = useState({ records: [], message: "Starting analysis",
    hidden: document.hidden || Boolean(writer.saved?.review && !writer.saved.boundary) });
  const control = useRef();
  useEffect(() => {
    let stopped = false, away = false, offline = window.navigator.onLine === false;
    let timer, request, action, failures = 0;
    const conceal = message => update({ records: [], hidden: true, message });
    const visible = () => !stopped && !document.hidden && !offline && !away;
    async function refresh() {
      if (!visible() || request) return;
      clearTimeout(timer);
      request = new AbortController();
      const { signal } = request;
      const next = action;
      let delay, journaled = false;
      try {
        const result = await syncReview(writer, book, plan, history, signal, next, () => { journaled = true; });
        if (next === action) action = null;
        signal.throwIfAborted();
        writer.command = result.command;
        failures = 0;
        const labels = { waiting: "Waiting for Stockfish", running: "Analyzing game",
          paused: "Analysis paused", failed: "Analysis incomplete", complete: "Analysis complete" };
        if (result.withheld) conceal();
        else update({ ...result, message: labels[result.state] });
        delay = !result.withheld && ["waiting", "running"].includes(result.state) ? 1500 : 5000;
      } catch (error) {
        if (signal.aborted) return;
        if (error.terminal) {
          stopped = true;
          conceal(error.message);
        } else {
          conceal("Reconnecting to Tempo…");
          delay = Math.min(15000, 1000 * 2 ** failures++);
        }
      } finally {
        request = null;
        // Until durable handoff, a lock timeout or hide must leave the
        // intent queued. Thereafter recovery uses only the journaled request.
        if (journaled && next === action) action = null;
        if (visible()) {
          if (signal.aborted) void refresh();
          else if (delay) timer = setTimeout(refresh, delay);
        }
      }
    }
    function changed(event) {
      if (event.type === "storage" && !concernsReview(event, writer.dataset)) return;
      if (event.type === "pagehide") away = true;
      if (event.type === "pageshow") away = false;
      if (event.type === "offline") offline = true;
      if (event.type === "online") offline = false;
      if (event.type === "pageshow" || (event.type === "visibilitychange" && !document.hidden))
        offline = window.navigator.onLine === false;
      if (!visible()) {
        clearTimeout(timer);
        request?.abort();
        conceal(offline ? "Offline · waiting to reconnect" : "Checking report…");
      } else void refresh();
    }
    function invalidate() {
      if (stopped) return;
      conceal("Checking report…");
      if (request) request.abort();
      else void refresh();
    }
    const unsubscribe = subscribeOpeningDisclosure(invalidate);
    control.current = next => {
      if (!next) return invalidate();
      if (action || !visible()) return;
      action = next;
      if (request) request.abort();
      else void refresh();
    };
    const events = ["online", "offline", "pagehide", "pageshow", "storage"];
    for (const event of events) window.addEventListener(event, changed);
    document.addEventListener("visibilitychange", changed);
    void refresh();
    return () => {
      stopped = true;
      unsubscribe();
      clearTimeout(timer);
      request?.abort();
      for (const event of events) window.removeEventListener(event, changed);
      document.removeEventListener("visibilitychange", changed);
    };
  }, [plan, history, book, writer]);
  return { ...scanState(plan, view.records), hidden: view.hidden, message: view.message, paused: view.state === "paused",
    failed: view.state === "failed", active: view.state, send: action => control.current(action) };
}

function Session({ dataset, color, route, sounds, book, writer }) {
  const history = useMemo(() => position(route).history({ verbose: true }), [route]);
  const plan = useMemo(() => scanPlan(history, color, book), [history, color, book]);
  const scan = useScan(plan, history, book, writer);
  const [selection, select] = useState({ id: 0 });
  const departure = history[book.ply];
  const start = book.kind === "covered" ? history.length : book.ply + Number(departure.color !== color[0]);
  const finished = scan.active === "complete" && scan.checked === plan.turns.length;
  const opening = book.kind === "covered" ? "Stayed in book" :
    moveLabel(departure) + (book.kind === "miss" ? " · Repertoire miss" : " · Outside repertoire");
  const same = scan.first && scan.first.ply === scan.ending?.ply;
  const pick = hit => select(old => ({ id: old.id + 1, hit }));
  const stop = (name, hit) => hit ? <button onClick={() => pick(hit)} aria-pressed={selection.hit?.ply === hit.ply}>
    {hit.provisional ? "Mistake (earlier moves pending)" : name} · {moveLabel(history[hit.ply])} · {hit.mate ? (hit.mate === "allowed" ? "Allowed mate" : "Missed mate") : hit.loss + " cp"}
  </button> : <span>{name} · {finished ? "No mistake found" : scan.failed ? "Incomplete" : scan.paused ? "Paused" : "Checking…"}</span>;
  return <>
    {scan.hidden ? <Withheld {...{color, route, sounds}} message={scan.message} /> : <>
    <div className="controls">
      <button aria-pressed={!selection.hit} onClick={() => pick()}>Opening · {opening}</button>
      {stop(same ? "First mistake · Endgame" : "First mistake", scan.first)}
      {!same && (plan.ending ? stop("Endgame mistake", scan.ending) : <span>Endgame not reached</span>)}
    </div>
    <p role="status">{scan.message}
      {" · "}{scan.checked} of {plan.turns.length} checked{" "}
      {!finished && scan.active && (scan.paused || scan.failed ? <button onClick={() => scan.send("resume")}>Resume</button> :
        <button onClick={() => scan.send("pause")}>Pause</button>)}</p></>}
    <ReviewBoard key={selection.id} withheld={scan.hidden} onWithheld={() => scan.send()}
      {...{ dataset, color, route, sounds, book, history }}
      start={selection.hit?.ply ?? start} hit={selection.hit} />
  </>;
}
