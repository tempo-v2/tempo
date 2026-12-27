import { score } from "./opening_analysis.jsx";
import { Chess } from "chess.js";
import React, { useLayoutEffect, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { api, disposableAttempt } from "./api.js";
import { play, position } from "./board.jsx";
import { AnalysisWorkspace, WorkspaceBoard, WorkspaceTools, moveLabel, useWorkspaceAnalysis } from "./opening_workspace.jsx";
import { playerColor, scanPlan, scanRules, scanState, scanTurns, terminalGap } from "./paste_review.js";
import { reviewWriter, restoreRecords, forgetReview, loadReview, saveReview } from "./paste_checkpoint.js";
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
      setWriter(reviewWriter(dataset, retained, route, side));
    }
    setColor(side);
  }
  function pick(side) {
    if (side === source.previousSide) {
      const latest = loadReview(dataset, position, true);
      const route = source.route;
      if (latest?.color === side && latest.route.fen === route.fen &&
          latest.route.moves.length === route.moves.length &&
          latest.route.moves.every((move, index) => move === route.moves[index])) {
        setSource({ ...source, route: latest.route });
        choose(side, latest.route, latest);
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
      {source && <button onClick={() => { setSaved(loadReview(dataset, position)); setSource(null); choose(null); setPgn(""); }}>New game</button>}
      <button onClick={close}>Back to Games</button></div>
    {!source ? <form onSubmit={event => { event.preventDefault(); void parse(); }}>
      <p>Resume the latest game in this browser for 24 hours after your last check. Starting another review replaces it.</p>
      {saved && <div className="controls">
        <button type="button" disabled={busy || clearing} onClick={() => {
          const current = loadReview(dataset, position, true);
          setSaved(current);
          if (current) { setSource({ route: current.route }); choose(current.color, current.route, current); }
          else setError("This review has expired or is unavailable.");
        }}>Resume review</button>
        <button type="button" disabled={busy || clearing} onClick={async () => {
          const active = request.current;
          setClearing(true);
          setError("");
          const cleared = await forgetReview(dataset, saved);
          setClearing(false);
          if (active !== request.current) return;
          if (cleared) setSaved(null);
          else {
            const latest = loadReview(dataset, position);
            if (!latest) {
              setSaved(null);
              setError("This review has expired or is unavailable.");
            } else if (latest.token !== saved.token) {
              setSaved(latest);
              setError("The latest review changed. Choose Clear review again to remove the new one.");
            } else setError("Could not clear this review from browser storage.");
          }
        }}>Clear review</button>
      </div>}
      <label>Game PGN<textarea rows={8} readOnly={busy} value={pgn} onInput={event => setPgn(event.target.value)} /></label>
      <button disabled={busy || !pgn.trim()}>{busy ? "Reading game…" : "Review game"}</button>
      {error && <p role="alert">{error}</p>}
    </form> : !color ? <><h2>Which side did you play?</h2>
      {["white", "black"].map(side => <button key={side} onClick={() => pick(side)}>
        {side === "white" ? "White" : "Black"} {source[side]}</button>)}</> :
      <Lookup key={color} {...{ dataset, color, sounds, saved, writer }} route={source.route} change={() => { setSource({ ...source, previousSide: color }); setColor(null); }} />}
  </section>;
}

// The disconnected preview may still own the server slot. All deliveries
// and backoff share one comparison deadline, including suspended wall time.
async function compareReview(input, signal) {
  const deadline = Date.now() + 15000;
  try {
    return await comparisonPass(input, signal, deadline);
  } catch (error) {
    // Like the scan timer, allow a delayed wake without a visibility event.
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

function Lookup({ dataset, color, route, sounds, change, saved, writer }) {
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
        <Session {...{ dataset, color, route, sounds, book, saved, writer }} />}
  </>;
}

// The browser owns one pasted-game delivery, even across side changes and
// replacement games. Only settlement releases it. Never queue a second scan.
let evaluating = false;
const listeners = new Set();
function subscribeEvaluation(listener) {
  listeners.add(listener);
  return () => listeners.delete(listener);
}
function setEvaluating(value) {
  evaluating = value;
  for (const notify of listeners) notify();
}
function Resume({ onClick }) {
  const busy = useSyncExternalStore(subscribeEvaluation, () => evaluating);
  return <button disabled={busy} onClick={onClick}>Resume</button>;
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

function useScan(plan, route, history, dataset, color, book, saved, writer) {
  const [state, update] = useState(() => scanState(plan,
    restoreRecords(saved, route, color, book, plan, history)));
  const progress = useRef(state);
  const delivery = useRef(null);
  const [temporary, setTemporary] = useState(false);
  const [message, status] = useState("Starting Stockfish");
  const [paused, pause] = useState(false);
  const [attempt, retry] = useState(0);
  const [failed, fail] = useState(false);
  useLayoutEffect(() => {
    if (paused) return;
    let controller, expired = false, offline = window.navigator.onLine === false;
    // One bounded pass. A return after a long suspension starts a fresh pass.
    const deadline = Date.now() + 120000;
    const expires = performance.now() + 120000;
    function remaining() {
      const ms = Math.ceil(Math.min(deadline - Date.now(), expires - performance.now()));
      if (ms <= 0) throw Object.assign(new Error("Analysis incomplete · time limit reached"), { stopScan: true });
      return ms;
    }
    const stop = () => controller?.abort();
    const publish = value => {
      // Ownership claims and failed attempts preserve the last successful stage's expiry.
      const previous = progress.current;
      const advanced = value.checked > previous.checked ||
        value.records.some((entry, index) => entry?.confirm && !previous.records[index]?.confirm);
      progress.current = value;
      update(value);
      void saveReview(dataset, route, color, book, value.records, writer, advanced).then(ok => setTemporary(!ok));
    };
    publish(progress.current);
    if (progress.current.checked === plan.turns.length) return;
    const timer = setTimeout(() => {
      stop();
      // A suspended visible page may only receive its overdue timer on wake.
      if (!document.hidden && Date.now() > deadline + 2000 && window.navigator.onLine !== false) {
        retry(value => value + 1);
        return;
      }
      expired = !document.hidden && !offline;
      status("Analysis incomplete · time limit reached");
      fail(true);
    }, 120_000);
    async function run(signal) {
      const evaluate = async (ply, depth, pass) => {
        const label = moveLabel(history[ply]);
        const input = { fen: route.fen, moves: route.moves.slice(0, ply), played: route.moves[ply], depth };
        for (let i = 0; ; i++) {
          signal.throwIfAborted();
          status((pass || i ? "Retrying " : "Checking ") + label + " at depth " + depth);
          try {
            const budget = Math.min(remaining(), depth === scanRules.quick ? 15000 : 65000);
            if (evaluating) throw Object.assign(new Error("Analysis incomplete · previous check settling"), { stopScan: true });
            setEvaluating(true);
            delivery.current = api("games/evaluate", input, AbortSignal.any([signal, AbortSignal.timeout(budget)]),
              { requireJson: true }).finally(() => {
                delivery.current = null;
                setEvaluating(false);
              });
            const result = await delivery.current;
            remaining();
            return result;
          } catch (error) {
            signal.throwIfAborted();
            remaining();
            const busy = error.status === 503;
            const network = error instanceof TypeError;
            if (!busy && !network) throw error;
            if (i === 3) throw Object.assign(new Error(busy ? "Stockfish busy" : "Connection interrupted"), { stopScan: true });
            status((busy ? "Waiting for Stockfish" : "Reconnecting") + " · " + label);
            await waitForRetry(signal, Math.min(remaining(), 1000 * 2 ** i));
          }
        }
      };
      try {
        await scanTurns(plan, progress.current, evaluate, publish, signal);
        if (progress.current.checked === plan.turns.length) clearTimeout(timer);
        else if (!signal.aborted) {
          status("Analysis incomplete");
          fail(true);
        }
      } catch (error) {
        if (!signal.aborted) {
          status(error.message);
          fail(true);
        }
      }
    }
    function refresh(event) {
      if (event?.type === "pageshow" && !event.persisted) return;
      if (event?.type === "pageshow" || (event?.type === "visibilitychange" && !document.hidden))
        offline = window.navigator.onLine === false;
      if (event?.type === "offline") offline = true;
      if (event?.type === "online") offline = false;
      if (expired && event?.type !== "online") return;
      stop();
      if (document.hidden || progress.current.checked === plan.turns.length) return;
      fail(false);
      if (offline || window.navigator.onLine === false) {
        status("Offline · waiting to reconnect");
        return;
      }
      if (event && (Date.now() >= deadline || performance.now() >= expires)) {
        retry(value => value + 1);
        return;
      }
      controller = new AbortController();
      const signal = controller.signal;
      if (delivery.current) {
        status("Waiting for the previous check");
        const resume = () => { if (!signal.aborted) void run(signal); };
        void delivery.current.then(resume, resume);
      } else void run(signal);
    }
    document.addEventListener("visibilitychange", refresh);
    window.addEventListener("online", refresh);
    window.addEventListener("offline", refresh);
    window.addEventListener("pagehide", stop);
    window.addEventListener("pageshow", refresh);
    refresh();
    return () => {
      stop();
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", refresh);
      window.removeEventListener("online", refresh);
      window.removeEventListener("offline", refresh);
      window.removeEventListener("pagehide", stop);
      window.removeEventListener("pageshow", refresh);
    };
  }, [plan, route, history, dataset, color, book, writer, attempt, paused]);
  return { ...state, temporary, message, paused, failed, pause: () => pause(true),
    resume() { if (evaluating) return; fail(false); pause(false); retry(value => value + 1); } };
}

function Session({ dataset, color, route, sounds, book, saved, writer }) {
  const history = useMemo(() => position(route).history({ verbose: true }), [route]);
  const plan = useMemo(() => scanPlan(history, color, book), [history, color, book]);
  const scan = useScan(plan, route, history, dataset, color, book, saved, writer);
  const [selection, select] = useState({ id: 0 });
  const departure = history[book.ply];
  const start = book.kind === "covered" ? history.length : book.ply + Number(departure.color !== color[0]);
  const finished = scan.checked === plan.turns.length;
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
    <p role="status">{finished ? "Analysis complete" : scan.paused ? "Analysis paused" : scan.message}
      {" · "}{scan.checked} of {plan.turns.length} checked{" "}
      {!finished && (scan.paused || scan.failed ? <Resume onClick={scan.resume} /> :
        <button onClick={scan.pause}>Pause</button>)}</p>
    {scan.temporary && <p>Progress could not be saved in this browser. Keep this review open to continue.</p>}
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
