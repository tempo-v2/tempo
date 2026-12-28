import { score } from "./opening_analysis.jsx";
import { Chess } from "chess.js";
import React, { useLayoutEffect, useEffect, useMemo, useRef, useState } from "react";
import { api, disposableAttempt } from "./api.js";
import { play, position } from "./board.jsx";
import { AnalysisWorkspace, WorkspaceBoard, WorkspaceTools, moveLabel, useWorkspaceAnalysis } from "./opening_workspace.jsx";
import { playerColor, scanPlan, scanState, terminalGap } from "./paste_review.js";
import { reviewSession, openReview, concernsReview, syncReview, clearReview, loadReview } from "./paste_checkpoint.js";
import { PasteSave } from "./paste_save.jsx";
import { moveCue } from "./sounds.js";
import { arrowBrush } from "./arrow_presentation.js";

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
        current = { review: current.review, route, color: result.color, boundary: result.boundary, expires: result.expires };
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
    if (side === source.previousSide) {
      const latest = loadReview(dataset, position, true);
      if (latest?.review && (latest.review === writer?.review || latest.review === writer?.saved?.review)) {
        void reopen(latest);
        return;
      }
    }
    choose(side);
  }
  async function parse() {
    if (busy || !pgn.trim()) return;
    if (new Blob([pgn]).size > 1048576) return setError("Paste one game up to 1 MiB.");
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
      <label>Game PGN<textarea rows={8} readOnly={busy} value={pgn} onInput={event => setPgn(event.target.value)} /></label>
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
      const result = await disposableAttempt("games/preview", input, signal, remaining());
      remaining();
      return result;
    } catch (error) {
      if (attempt === 3 || !(error instanceof TypeError || error.status === 503)) throw error;
      await waitForRetry(signal, Math.min(remaining(), 1000 * 2 ** attempt));
    }
  }
}

function Lookup({ dataset, color, route, sounds, change, writer }) {
  const [book, setBook] = useState(null);
  const retry = useRef(null);
  useEffect(() => {
    let request, settled = false, away = false, offline = window.navigator.onLine === false;
    async function refresh(event) {
      if (settled) return;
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
      setBook(null);
      request = new AbortController();
      const { signal } = request;
      try {
        const result = await compareReview({ dataset, color, ...route }, signal);
        if (!signal.aborted) {
          settled = result.kind !== "unavailable";
          setBook(result);
        }
      } catch {
        if (!signal.aborted) setBook({ kind: "unavailable" });
      } finally {
        request = null;
        // A fast return can arrive while the previous abort is settling.
        if (signal.aborted && !settled && !away && !document.hidden && !offline) void refresh();
      }
    }
    retry.current = () => { offline = false; void refresh(); };
    const events = ["online", "offline", "pagehide", "pageshow"];
    for (const name of events) window.addEventListener(name, refresh);
    document.addEventListener("visibilitychange", refresh);
    void refresh();
    return () => {
      settled = true;
      request?.abort();
      retry.current = null;
      for (const name of events) window.removeEventListener(name, refresh);
      document.removeEventListener("visibilitychange", refresh);
    };
  }, [dataset, color, route]);
  return <>
    <button onClick={change}>Playing as {color} · Change side</button>
    {!book ? <p role="status">Finding the first departure…</p> :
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
  const [view, update] = useState({ records: [], message: "Starting analysis" });
  const control = useRef();
  useEffect(() => {
    let stopped = false, away = false, offline = window.navigator.onLine === false;
    let timer, request, action, failures = 0;
    const message = value => update(last => ({ ...last, message: value }));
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
        update({ ...result, message: labels[result.state] });
        if (result.state === "waiting" || result.state === "running") delay = 1500;
      } catch (error) {
        if (signal.aborted) return;
        if (error.terminal) {
          stopped = true;
          update({ records: [], message: error.message });
        } else {
          message("Reconnecting to Tempo…");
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
        if (offline) message("Offline · waiting to reconnect");
      } else void refresh();
    }
    control.current = next => {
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
      clearTimeout(timer);
      request?.abort();
      for (const event of events) window.removeEventListener(event, changed);
      document.removeEventListener("visibilitychange", changed);
    };
  }, [plan, history, book, writer]);
  return { ...scanState(plan, view.records), message: view.message, paused: view.state === "paused",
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
    <div className="controls">
      <button aria-pressed={!selection.hit} onClick={() => pick()}>Opening · {opening}</button>
      {stop(same ? "First mistake · Endgame" : "First mistake", scan.first)}
      {!same && (plan.ending ? stop("Endgame mistake", scan.ending) : <span>Endgame not reached</span>)}
    </div>
    <p role="status">{scan.message}
      {" · "}{scan.checked} of {plan.turns.length} checked{" "}
      {!finished && scan.active && (scan.paused || scan.failed ? <button onClick={() => scan.send("resume")}>Resume</button> :
        <button onClick={() => scan.send("pause")}>Pause</button>)}</p>
    <ReviewBoard key={selection.id} {...{ dataset, color, route, sounds, book, history }}
      start={selection.hit?.ply ?? start} hit={selection.hit} />
  </>;
}

function arrow(move, brush) {
  return { orig: move.slice(0, 2), dest: move.slice(2, 4), brush };
}

function ReviewBoard({ dataset, color, route, sounds, history, book, start, hit }) {
  const miss = !hit && book.kind === "miss";
  const gap = !hit && book.kind === "gap";
  const [blind, hide] = useState(miss || Boolean(hit));
  const [attempt, advance] = useState(0);
  const [feedback, say] = useState("");
  const [analysisOpen, analyze] = useState(false);
  const [save, setSave] = useState(null);
  const [branch, setBranch] = useState(route.moves);
  const [ply, seek] = useState(start);
  const path = useMemo(() => ({ fen: route.fen, moves: branch.slice(0, ply) }), [route, branch, ply]);
  const game = useMemo(() => position(path), [path]);
  const timeline = useMemo(() => branch === route.moves ? history :
    position({ fen: route.fen, moves: branch }).history({ verbose: true }), [branch, route, history]);
  const active = analysisOpen && !blind && !save;
  const analysis = useWorkspaceAnalysis({ game, route: path, book: null, dataset, active });
  const [revealed, reveal] = useState([]);
  const checking = useRef(null);
  const answers = hit ? [hit.best] : revealed;
  useLayoutEffect(() => {
    if (!miss) return;
    function conceal() {
      if (!document.hidden) return;
      checking.current?.abort();
      checking.current = null;
      reveal([]); hide(true); analyze(false); say("");
      setBranch(route.moves); seek(start);
    }
    document.addEventListener("visibilitychange", conceal);
    return () => {
      document.removeEventListener("visibilitychange", conceal);
      checking.current?.abort();
    };
  }, [miss, route, start]);

  async function practice(movement, openAnalysis = false) {
    if (document.hidden || checking.current) return;
    const controller = new AbortController();
    checking.current = controller;
    say("Checking repertoire…");
    try {
      const result = await api("games/preview", { dataset, color, ...route,
        practice: { revision: book.revision, ply: start, movement } },
        AbortSignal.any([controller.signal, AbortSignal.timeout(6000)]), { requireJson: true });
      if (controller.signal.aborted || document.hidden) return;
      if (result.kind !== "miss" || result.revision !== book.revision || result.ply !== start) {
        throw new Error("Unavailable");
      }
      if (movement && !result.answers.includes(movement)) {
        say("Try another move. This review is ungraded.");
        return;
      }
      if (!result.answers.length) throw new Error("Unavailable");
      reveal(result.answers);
      say(movement ? "Correct. No grade recorded." : "");
      hide(false); analyze(openAnalysis);
    } catch {
      if (!controller.signal.aborted) say("Answer unavailable. Check the current repertoire or finish any blind exercise.");
    } finally {
      if (checking.current === controller) checking.current = null;
    }
  }
  const played = route.moves[start];
  const atStart = ply === start && path.moves.every((move, index) => move === route.moves[index]);
  const prefix = route.moves.slice(0, start);
  const line = branch !== route.moves && ply > start && prefix.every((move, index) => move === branch[index])
    ? path.moves.slice(start) : [];
  const suggested = hit && !line.length ? [hit.best] : line;
  const startGame = useMemo(() => position(route, start), [route, start]);
  const terminal = useMemo(() => gap && terminalGap(startGame, history, start), [gap, startGame, history, start]);
  const san = move => play(new Chess(startGame.fen()), move).san;
  function reset(practice) {
    if (practice) reveal([]);
    setBranch(route.moves); seek(start); hide(practice); say(""); analyze(false);
  }
  function move(uci) {
    // The board stages a legal move until its position identity changes.
    // Even a rejected practice move must restore input at the same FEN.
    if (blind) advance(value => value + 1);
    if (blind && miss) return void practice(uci);
    if (blind) {
      if (!answers.includes(uci)) { say("Try another move. This review is ungraded."); return; }
      say("Correct. No grade recorded."); hide(false); return;
    }
    if (ply >= 1024) return;
    const copy = position(path);
    sounds.play(moveCue(play(copy, uci), copy));
    setBranch([...path.moves, uci]);
    seek(ply + 1);
  }
  const show = !blind && (hit || miss);
  const shapes = show && atStart && !active
    ? [arrow(played, arrowBrush.historicalMistake), ...answers.map(answer => arrow(answer, arrowBrush.correction))]
    : analysis.arrows;
  const margin = hit?.secondScore && Number.isFinite(hit.bestScore?.white) && Number.isFinite(hit.secondScore.white)
    ? Math.abs(hit.bestScore.white - hit.secondScore.white) : null;
  return <AnalysisWorkspace label="Game review" board={<WorkspaceBoard
    game={game} orientation={color} learnerColor={color} identity={JSON.stringify([start, branch, blind, attempt])}
    history={blind ? history.slice(0, start) : timeline} ply={ply} seek={blind ? () => {} : seek}
    onMove={move} onRejectedMove={() => sounds.play("illegal")} threatActive={active}
    analysis={{ ...analysis, arrows: shapes }} />}
    tools={active && <WorkspaceTools game={game} analysis={analysis} dataset={dataset} book={null}
      practiceColor={color} onMove={move} playedMove={atStart ? played : undefined} comparison={false} />}>
    <h2>{blind ? "What do you play here?" : gap ? "Extend your repertoire" :
      hit ? "Review the mistake" : miss ? "Repertoire response" : "Game replay"}</h2>
    {feedback && <p role="status">{feedback}</p>}
    {show && <p>You played <strong>{san(played)}</strong> {hit && score(hit.playedScore)} · {hit ? "Best" : "In book"}{" "}
      <strong>{answers.map(san).join(" or ")}</strong> {hit && score(hit.bestScore)}</p>}
    {show && hit && <p>Depth 20 · {margin !== null ? "Next best is " + margin + " cp behind." : "Check alternatives before saving."}
      {margin !== null && margin < 50 && " Several moves are close. A single-answer card may be too strict."}</p>}
    {gap && <p>{terminal ? "The position ends the game." : "Play your preferred response on the board. You can extend the line before saving."}</p>}
    <div className="controls">
      {blind ? <button onClick={() => { if (miss) return void practice(null); say(""); hide(false); }}>Reveal answer</button> :
        <>{(miss || hit) && <button onClick={() => reset(true)}>Try again</button>}
          <button onClick={() => reset(false)}>Return to position</button>
          {gap && !terminal && <button disabled={!line.length} onClick={() => setSave("gap")}>Add to repertoire</button>}
          {hit && <button onClick={() => setSave("card")}>Create card</button>}</>}
      <button onClick={() => { if (blind && miss) return void practice(null, true); hide(false); say(""); analyze(!analysisOpen); }}>{active ? "Hide analysis" : "Analyze"}</button>
    </div>
    {save && <PasteSave mode={save} dataset={dataset} fen={route.fen} moves={prefix} color={color}
      line={suggested} onClose={() => setSave(null)} />}
  </AnalysisWorkspace>;
}
