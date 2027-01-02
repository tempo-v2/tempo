import { usePracticeLook } from "./practice_look.js";
import React, { useEffect, useLayoutEffect, useRef, useState } from "react";
import { Chess, SQUARES } from "chess.js";
import { commandAttempt, readWorkspaceView, visibleOpeningReport } from "./api.js";
import { arrowBrush } from "./arrow_presentation.js";
import { ChessBoard, moveSquares, play } from "./board.jsx";
import { ExerciseFeedback, moveShapes } from "./exercise_feedback.jsx";
import { useSuccessContinuation } from "./success_continuation.js";
import { useLearningFeedback } from "./learning_feedback.jsx";

const incomplete = "The comparison reply was incomplete. Retry.";
const label = side => side === 0 ? "A" : "B";

export function decodeContrast(body, dataset, practice = false) {
  const pair = body?.contrast;
  if (typeof body?.dataset !== "string" || !body.dataset || (dataset && dataset !== body.dataset) ||
      !Number.isSafeInteger(pair?.id) || pair.id <= 0 || pair.practice !== practice ||
      !Number.isSafeInteger(pair.revision) || pair.revision < 0 ||
      !["white", "black"].includes(pair.color) || !["prompt", "correction", "complete"].includes(pair.phase) ||
      !Array.isArray(pair.boards) || pair.boards.length !== 2) throw new Error(incomplete);
  const blind = pair.phase === "prompt";
  for (const [side, board] of pair.boards.entries()) {
    const game = new Chess(board.fen);
    const moves = new Set(game.moves({ verbose: true }).map(move => move.lan));
    if (game.turn() !== pair.color[0] || (board.played != null && !moves.has(board.played))) throw new Error(incomplete);
    if (blind) {
      if (board.answer != null || board.correct != null || board.corrected != null || board.confused != null || pair.passed != null ||
          (!board.played && (!Array.isArray(board.legal) || !board.legal.length ||
            !board.legal.every(move => moves.has(move))))) throw new Error(incomplete);
    } else if ((!board.played && !(board.surrendered === true && board.correct === false)) || !moves.has(board.answer) || typeof board.correct !== "boolean" ||
        typeof pair.passed !== "boolean" || typeof board.corrected !== "boolean" ||
        (board.confused && !moves.has(pair.boards[1 - side].answer))) {
      throw new Error(incomplete);
    }
  }
  if (blind ? pair.boards.every(board => board.played) :
    (pair.phase === "complete") !== pair.boards.every(board => board.correct || board.corrected)) throw new Error(incomplete);
  return body;
}

function differences(boards) {
  const [left, right] = boards.map(board => new Chess(board.fen));
  const piece = (game, square) => {
    const occupant = game.get(square);
    return occupant && occupant.color + occupant.type;
  };
  return SQUARES.filter(square => piece(left, square) !== piece(right, square))
    .map(orig => ({ orig, brush: arrowBrush.teaching }));
}

function Position({ look, pair, side, preview, held, locked, submit, highlights }) {
  const board = pair.boards[side];
  const blind = pair.phase === "prompt";
  const correcting = !blind && !board.correct && !board.corrected;
  const identity = pair.id + "/" + side;
  const outcome = blind ? null : board.correct ? "correct" : board.corrected ? "corrected" : "wrong";
  const cue = useLearningFeedback(outcome && identity + "/" + outcome, outcome, held);
  const game = new Chess(board.fen);
  const displayMove = blind ? board.played : board.corrected || (correcting && preview)
    ? board.answer : null;
  if (displayMove) play(game, displayMove);
  const played = board.played && play(new Chess(board.fen), board.played).san;
  return <article aria-label={"Position " + label(side)}>
    <h3>Position {label(side)} <span>{blind ? played ? played + " · Locked" : "Your move" : board.surrendered ? "Given up" : "You played " + played}</span></h3>
    <ChessBoard look={look} game={game} identity={identity} orientation={pair.color} learnerColor={pair.color}
      legal={correcting ? [board.answer] : blind && !displayMove ? board.legal : []}
      locked={held || locked || cue.waiting || (blind ? Boolean(displayMove) : !correcting)}
      onMove={move => submit({ side, movement: move })} lastMove={moveSquares(displayMove)}
      feedbackOverlay={cue.overlay} shapes={blind ? [] : [...highlights, ...moveShapes(board.answer)]} />
  </article>;
}

function PositionFeedback({ pair, side }) {
  const board = pair.boards[side];
  const other = pair.boards[1 - side];
  const correcting = !board.correct && !board.corrected;
  const borrowed = !board.correct && board.played === other.answer;
  return <article>
      <strong>Position {label(side)}</strong>
      <ExerciseFeedback fen={board.fen} answers={[board.answer]} guide={correcting}
        rating={board.correct ? "Correct" : board.corrected ? "Corrected" : "Incorrect"} />
      {borrowed ? <p>{play(new Chess(board.fen), board.played).san} is your reply in position {label(1 - side)}.</p> :
        board.confused && <p>You previously played {play(new Chess(board.fen), other.answer).san} here,
          the reply in position {label(1 - side)}.</p>}
  </article>;
}

// One immutable, unresolved decision per activity in this tab. On reload,
// Current (or practice replay) settles revisions that already advanced.
function acceptedAgain(result, dataset) {
  return result?.dataset === dataset && result.status === "accepted_again_withheld" &&
    Number.isSafeInteger(result.id) && result.id > 0 && [0, 1].includes(result.revision) &&
    result.contrast === undefined;
}

export function ContrastExercise({ analysisControls, view, held = false, concealed = false, onView, onFinish, onRefresh, onLeave }) {
  const { dataset, contrast: pair } = view;
  const look = usePracticeLook(["comparison", dataset, pair.practice, pair.id]);
  const key = "tempo.contrast." + dataset + (pair.practice ? ".practice" : ".study");
  const [commandInFlight, setCommandInFlight] = useState(null);
  const pending = Boolean(commandInFlight);
  const [failure, setFailure] = useState(null);
  const active = useRef(false);
  const sending = useRef(false);
  useLayoutEffect(() => {
    active.current = true;
    return () => { active.current = false; };
  }, []);

  async function send(command) {
    if (sending.current || held) return;
    sending.current = true;
    setCommandInFlight(command);
    setFailure(null);
    try {
      sessionStorage.setItem(key, JSON.stringify(command));
      const result = await commandAttempt("study/contrast", command);
      const paused = pair.practice && !command.finish && acceptedAgain(result, dataset) &&
        result.id === command.id && result.revision === command.revision;
      if (!paused && (result?.dataset !== dataset || (command.finish ? result.contrast !== null :
        result.contrast?.id !== pair.id || result.contrast.revision !== command.revision + 1))) throw new Error(incomplete);
      if (!paused && !command.finish) decodeContrast(result, dataset, pair.practice);
      if (!active.current) return;
      try { sessionStorage.removeItem(key); } catch { /* A newer Current also settles it. */ }
      if (command.finish) onFinish();
      else onView(result);
    } catch (error) {
      if (active.current) setFailure({ command, error });
    } finally {
      sending.current = false;
      if (active.current) setCommandInFlight(null);
    }
  }
  useEffect(() => {
    if (held || sending.current || failure) return;
    try {
      const saved = JSON.parse(sessionStorage.getItem(key));
      if (!saved) return;
      if (saved.dataset === dataset && saved.id === pair.id && saved.practice === pair.practice && saved.revision === pair.revision) void send(saved);
      else sessionStorage.removeItem(key);
    } catch (error) { setFailure({ error }); }
  }, [key, pair.id, pair.practice, pair.revision, held]);

  function submit(action) {
    if (!failure && !pending) void send({ dataset, id: pair.id, practice: pair.practice, revision: pair.revision, ...action });
  }
  const passed = pair.phase === "complete" && pair.passed;
  useSuccessContinuation(passed ? JSON.stringify([dataset, pair.practice, pair.id, pair.revision]) : null,
    held || concealed || pending || Boolean(failure), () => submit({ finish: true }));
  if (concealed) return <button disabled={pending || Boolean(failure && !failure.error.code)}
    onClick={onLeave}>Back to comparison</button>;
  const blind = pair.phase === "prompt";
  const highlights = blind ? [] : differences(pair.boards);
  if (failure?.error.code === "opening_answer_withheld") {
    return <section aria-label="Comparison paused">
      <p role="alert">{failure.error.message}</p>
      <button disabled={held} onClick={onRefresh}>Refresh comparison</button>
      {onLeave && <button onClick={onLeave}>Back to comparison</button>}
    </section>;
  }
  return <section className="contrast" aria-label="Contrast training">
    <h2>{blind ? "Play both positions" :
      pair.passed ? "Both moves correct" : pair.phase === "correction" ? "Play the corrections" : "Corrections complete"}</h2>
    <p>{blind ? (pair.color === "white" ? "White" : "Black") + " to move. Answer in either order." :
      "Gold marks differences. Green shows your replies."}</p>
    {failure && <p role="alert">{failure.error.message}{" "}
      {failure.command && ![400, 404, 409, 422].includes(failure.error.status)
        ? <button disabled={held} onClick={() => send(failure.command)}>Retry comparison</button>
        : <button disabled={held} onClick={onRefresh}>Refresh comparison</button>}</p>}
    {analysisControls?.(() => submit({surrender:true}),pending || Boolean(failure))}
    <div className="contrast-positions">
      {[0, 1].map(side => <Position look={look} key={side} pair={pair} side={side} held={held}
        preview={commandInFlight?.id === pair.id && commandInFlight.revision === pair.revision &&
          commandInFlight.side === side && commandInFlight.movement === pair.boards[side].answer}
        locked={pending || Boolean(failure)} submit={submit} highlights={highlights} />)}
    </div>
    {blind && pair.practice && <button disabled={held || pending || Boolean(failure)}
      onClick={() => {
        if (window.confirm("Give up? This counts as a miss for this pair. Play the corrections to continue.")) submit({ surrender: true });
      }}>Give up</button>}
    {pair.phase === "complete" && !pair.passed && <button disabled={held || pending || Boolean(failure)}
      onClick={() => submit({ finish: true })}>Continue</button>}
    {!blind && <div className="contrast-results">
      {[0, 1].map(side => <PositionFeedback key={side} pair={pair} side={side} />)}
    </div>}
    {onLeave && <button disabled={pending || Boolean(failure && !failure.error.code)} onClick={onLeave}>Back to comparison</button>}
  </section>;
}

const practiceKey = dataset => "tempo.contrast.start." + dataset;

export function savedPractice(dataset) {
  try {
    const entry = JSON.parse(sessionStorage.getItem(practiceKey(dataset)));
    return entry?.dataset === dataset && entry.request && entry.address ? entry : null;
  } catch { return null; }
}

export function PracticePair({ start, onClose, overlayOpen }) {
  const [view, setView] = useState(null);
  const [error, setError] = useState(null);
  const [attempt, setAttempt] = useState(0);
  const [confirmed, setConfirmed] = useState(null);
  const [pause, setPause] = useState("");
  // A durable response can predate a Study change. Only the addressed,
  // read-only replay can authorize displaying that graded revision.
  const requiresCheck = view ? !acceptedAgain(view, start.dataset) && view.contrast.phase !== "prompt" : error?.code === "opening_answer_withheld";
  const concealed = requiresCheck && (!view || confirmed !== view);
  useLayoutEffect(() => {
    if (!requiresCheck) return;
    function hide() { setConfirmed(null); setPause(""); }
    return visibleOpeningReport(async signal => {
      try {
        const result = await readWorkspaceView("study/contrast/practice/view", signal, { data: start });
        if (signal.aborted || document.hidden) return;
        if (result?.dataset === start.dataset && result.contrast === null) return leave();
        const current = decodeContrast(result, start.dataset, true);
        if (view && (current.contrast.id !== view.contrast.id ||
            current.contrast.revision < view.contrast.revision)) throw new Error(incomplete);
        if (!view || current.contrast.revision !== view.contrast.revision) setView(current);
        setConfirmed(view && current.contrast.revision === view.contrast.revision ? view : current);
        setPause("");
      } catch (failure) {
        if (!signal.aborted) { setConfirmed(null); setPause(failure.message); }
      }
    }, 5000, hide).stop;
  }, [start, view, requiresCheck]);
  function leave() {
    try { sessionStorage.removeItem(practiceKey(start.dataset)); } catch { /* Already unavailable. */ }
    onClose();
  }
  function refresh() {
    setView(null);
    setError(null);
    setAttempt(n => n + 1);
  }
  useEffect(() => {
    let active = true;
    async function open() {
      try {
        sessionStorage.setItem(practiceKey(start.dataset), JSON.stringify(start));
        const result = await commandAttempt("study/contrast/practice", start);
        if (!active) return;
        if (result?.dataset === start.dataset && result.contrast === null) return leave();
        if (acceptedAgain(result, start.dataset)) {
          const key = "tempo.contrast." + start.dataset + ".practice";
          try {
            const saved = JSON.parse(sessionStorage.getItem(key));
            if (saved?.practice === true && saved.dataset === start.dataset && saved.id === result.id &&
                saved.revision === result.revision) sessionStorage.removeItem(key);
          } catch { /* The receipt remains authoritative. */ }
          setView(result);
        } else setView(decodeContrast(result, start.dataset, true));
      } catch (failure) {
        if (active) setError(failure);
      }
    }
    void open();
    return () => { active = false; };
  }, [start, attempt]);
  return <section aria-label="Practise this pair">
    <h1>Contrast training</h1>
    <p>A miss schedules this pair for review. Getting both right leaves your schedule unchanged.</p>
    {concealed && <p role="status">{pause || "Rechecking comparison…"}{" "}
      {!view && <button onClick={leave}>Back to comparison</button>}</p>}
    {acceptedAgain(view, start.dataset) ? <section aria-label="Comparison paused">
      <p role="status">Miss recorded for this pair. Finish active Study to see the corrections.</p>
      <button onClick={refresh}>Refresh comparison</button>
    </section> : view ? <ContrastExercise view={view} held={overlayOpen || concealed} concealed={concealed} onView={setView} onFinish={leave} onLeave={leave} onRefresh={refresh} /> :
      concealed ? null : error ? <p role="alert">{error.message} <button onClick={refresh}>Retry practice</button></p>
      : <p role="status">Opening comparison…</p>}
    {error && !view && !concealed && <button onClick={leave}>Back to comparison</button>}
  </section>;
}
