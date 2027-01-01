import { useTacticExplanation } from "./tactic_explanation.jsx";
import { usePracticeLook } from "./practice_look.js";
import { boardGlyphs, MoveGlyphs, useMoveGlyphs } from "./move_glyphs.jsx";
import { GameTacticComparison, remainingSubmittedGlyphs } from "./game_tactic_feedback.jsx";
import { useLearningFeedback, useCorrectionMove } from "./learning_feedback.jsx";
import { moveShapes } from "./exercise_feedback.jsx";
import { useSuccessContinuation } from "./success_continuation.js";
import React, { useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import { Chess } from "chess.js";
import { ExerciseLayout } from "./exercise_layout.jsx";
import { ActionMenuButton } from "./floating_actions.jsx";
import { answerPresentation, ExerciseFeedback } from "./exercise_feedback.jsx";
import { readWorkspaceView, readViewWithRetry, commandAttempt, visibleOpeningReport, subscribeOpeningDisclosure } from "./api.js";
import { ChessBoard, MoveSteps, AnalysisBoard, play, position, useBoardPlayback } from "./board.jsx";
import { isMove, SavedStudyDecision } from "./answer-journal.js";
import { moveCue } from "./sounds.js";
import { nextPuzzleCommand, preparePuzzleCommandImport, resolvePuzzleCommand, savedPuzzleStart, savePuzzleCommand } from "./puzzle-journal.js";

const endpoint = {
  tactics: "tactics/plays/move",
  "game-puzzles": "tactics/plays/move",
  study: "study/puzzle-move",
};
const terminalErrors = ["stale_attempt", "answer_conflict", "illegal_move", "pack_changed", "puzzle_changed"];

const pieceNames = { p: "pawn", n: "knight", b: "bishop", r: "rook", q: "queen" };

export function payoffDescription(route) {
  const board = new Chess(route.fen);
  const moves = route.moves.map(move => play(board, move));
  const last = moves.at(-1);
  const secondPawn = moves.length > 1 && moves[0].captured === "p" && last.captured === "p";
  const captured = secondPawn ? "the second pawn" : `a ${pieceNames[last.captured]}`;
  const payoff = board.isCheckmate() ? null :
    last.captured ? `${last.san} takes ${captured}.` : `${last.san} completes the solution.`;
  return { notation: `${moves[0].color === "b" ? "…" : ""}${moves.map(move => move.san).join(" ")}`, payoff };
}

export function decodePuzzle(value, scope, intent, issuedFen) {
  const failed = "The puzzle reply was incomplete. Retry.";
  if (!value || !Number.isSafeInteger(value.play) || value.play < 1 ||
      !Number.isSafeInteger(value.step) || value.step < 0 ||
      (value.payoff !== undefined && (value.payoff !== true || value.result === null || scope === "tactics")) ||
      typeof value.puzzle !== "string" || typeof value.dataset !== "string" ||
      !(scope === "study" ? value.mode === "study" : scope === "game-puzzles" ? value.mode === "practice" : ["first", "practice"].includes(value.mode)) ||
      !["white", "black"].includes(value.color) || typeof value.fen !== "string" ||
      !Array.isArray(value.legal) || !value.legal.every(isMove) ||
      !(value.step === 0 ? value.last_move === null : isMove(value.last_move)) ||
      (intent && (intent.dataset !== value.dataset ||
        (intent.play !== undefined && intent.play !== value.play) ||
        (intent.puzzle !== undefined && intent.puzzle !== value.puzzle) ||
        (intent.practice !== undefined && value.mode !== (intent.practice ? "practice" : "first"))))) throw new Error(failed);
  if (value.result !== null && (!["Good", "Again"].includes(value.result?.rating) ||
      !Array.isArray(value.solution?.moves) || !value.solution.moves.length ||
      !value.solution.moves.every(isMove) || typeof value.solution.fen !== "string")) throw new Error(failed);
  if (value.result === null) {
    if (value.solution !== null || !value.legal.length || value.step % 2 !== 0) throw new Error(failed);
  } else {
    const end = value.solution.moves.length;
    if (value.result.rating === "Good" ? value.step !== end : value.step >= end || value.step % 2 !== 0) {
      throw new Error(failed);
    }
  }
  const board = new Chess(value.fen);
  const boardFen = board.fen();
  if (value.result === null) {
    const playable = new Set(board.moves({ verbose: true }).map(move => move.lan));
    const supplied = new Set(value.legal);
    if (board.turn() !== value.color[0] || supplied.size !== playable.size ||
        supplied.size !== value.legal.length || value.legal.some(move => !playable.has(move))) throw new Error(failed);
  } else {
    const { solution, step } = value;
    const end = position(solution);
    const displayed = step === solution.moves.length ? end : position(solution, step);
    const lastMove = step === 0 ? null : solution.moves[step - 1];
    if (value.legal.length || displayed.fen() !== boardFen || value.last_move !== lastMove ||
        new Chess(solution.fen).turn() !== value.color[0]) throw new Error(failed);
    if (value.correction) {
      const c = value.correction;
      const ply = step + c.step;
      if (value.result.rating !== "Again" || !Number.isSafeInteger(c.step) || c.step < 0 ||
          ply > solution.moves.length || (ply !== solution.moves.length && c.step % 2 !== 0) ||
          c.fen !== position(solution, ply).fen() || c.guide !== (solution.moves[ply] ?? null)) throw new Error(failed);
    }
  }
  if (intent?.step !== undefined && !matchesMoveReply(value, intent, boardFen, issuedFen)) throw new Error(failed);
  return value;
}

// Move receipts project the single submitted action. Start can instead resume an existing play.
function matchesMoveReply(value, { step, played }, afterFen, issuedFen) {
  if (typeof value.before_fen !== "string" || !value.before_fen) return false;
  const before = new Chess(value.before_fen);
  const beforeFen = before.fen();
  if (before.turn() !== value.color[0] || (issuedFen && new Chess(issuedFen).fen() !== beforeFen)) return false;

  if (played === null || value.result?.rating === "Again") {
    if (played !== null) play(before, played);
    return value.result?.rating === "Again" && value.step === step &&
      (played === null || value.solution.moves[step] !== played) &&
      beforeFen === afterFen;
  }
  if (value.result === null) {
    if (value.step !== step + 2) return false;
    play(before, played);
    play(before, value.last_move);
    return before.fen() === afterFen;
  }
  const { solution } = value;
  return (value.step === step + 1 || value.step === step + 2) && solution.moves[step] === played &&
    position(solution, step).fen() === beforeFen;
}

// From request admission through presentation, a disclosure change retires
// permission to render the reply. The journal still owns exact settlement.
// The collections observe the entire lifetime, including first Start, reads
// suspended on journal work and a delivery inherited from a departed mount.
let permission = {};
const received = new WeakMap();
export function usePracticeVisibility() {
  useLayoutEffect(() => {
    const retire = () => { permission = {}; };
    const stop = subscribeOpeningDisclosure(retire);
    document.addEventListener("visibilitychange", retire);
    return () => {
      retire();
      stop();
      document.removeEventListener("visibilitychange", retire);
    };
  }, []);
}

function obsolete(view) {
  return received.has(view) && received.get(view) !== permission;
}

export async function deliverPuzzleCommand(scope, command, onAccepted, onStaleDataset, send = commandAttempt) {
  let reply = null;
  try {
    const start = scope === "game-puzzles" ? "tactics/game-puzzles/start" : "tactics/plays";
    const url = command.kind === "start" ? start : endpoint[scope];
    const basis = permission;
    const body = await send(url, command.intent);
    const { dataset, play, step } = command.intent;
    if (command.kind === "move" && body?.accepted === true) {
      if (!["opening_answer_withheld", "view_unavailable"].includes(body.code) ||
          body.dataset !== dataset || body.play !== play || body.step !== step) {
        throw new Error("The puzzle reply was incomplete. Retry.");
      }
      await resolvePuzzleCommand(scope, command).catch(() => {});
      return body;
    }
    if (scope !== "study" && command.kind === "start" && body?.accepted === true) {
      if (!["opening_answer_withheld", "view_unavailable"].includes(body.code) ||
          body.dataset !== dataset || body.request !== command.intent.request ||
          !Number.isSafeInteger(body.play) || body.play < 1) {
        throw new Error("The puzzle start receipt did not match. Retry.");
      }
      // Only the confirmed address crosses into recovery. Never display receipt data as a board.
      reply = { dataset, play: body.play, acceptedRequest: body.request,
        puzzle: command.intent.puzzle, practice: command.intent.practice };
    } else {
      reply = decodePuzzle(body, scope, command.intent, command.issuedFen);
      if (scope !== "study") received.set(reply, basis);
    }
  } catch (error) {
    if (error.code === "stale_dataset" && scope === "study") {
      onStaleDataset?.(command.intent.dataset);
      return null;
    }
    if (!terminalErrors.includes(error.code)) throw error;
  }
  if (reply) onAccepted?.(reply, command);
  // A cleanup failure can cause another exact replay. It cannot undo settlement.
  await resolvePuzzleCommand(scope, command).catch(() => {});
  return reply;
}

// Yield addressed journal facts to the caller. The caller owns selection,
// delivery and presentation policy; this iterator never invokes its callbacks.
export async function* iteratePuzzleRecovery(scope, input) {
  const allowed = new Set(["dataset", "active", "play", "start", "page", "signal"]);
  if (Object.keys(input).some(key => !allowed.has(key))) throw new Error("Unsupported puzzle recovery input.");
  const { dataset, active, play, start, page, signal } = input;
  const bounds = page && { first: page.first, last: page.last };
  let after = page?.after;
  const activeEntry = active && !active.result && await nextPuzzleCommand(scope, undefined, active.dataset, active);
  const address = play === undefined ? undefined : { play };
  let remaining = 8;
  let predecessor;
  let predecessorReadable = true;
  try {
    const inspected = preparePuzzleCommandImport(scope, dataset, active ?? address, start);
    if (inspected.inspected) remaining--;
    if (inspected.error) throw inspected.error;
    predecessor = inspected.candidate;
  } catch (error) {
    predecessorReadable = false;
    yield { kind: "failure", error };
  }
  async function* clearPredecessor() {
    try { predecessor.clear(); }
    catch (error) { yield { kind: "failure", error }; }
    predecessor = null;
  }
  async function* saved(entry) {
    if (predecessor && indexedDB.cmp(predecessor.key, entry.key) === 0) {
      try { predecessor.checkDuplicate(entry.command); }
      catch (error) { predecessor = null; yield { kind: "failure", error, command: entry.command, key: entry.key }; return false; }
      yield* clearPredecessor();
    }
    return yield { kind: "deliver", command: entry.command, key: entry.key };
  }
  async function* legacy() {
    const key = predecessor.key;
    let command;
    try { command = await predecessor.save(signal); }
    catch (error) {
      if (!signal.aborted) yield { kind: "failure", error, command: predecessor.command, key };
      predecessor = null;
      return false;
    }
    yield* clearPredecessor();
    if (signal.aborted) return false;
    return command ? yield { kind: "deliver", command, key } : true;
  }
  if (signal.aborted) return false;
  if (active) {
    if (activeEntry) return yield* saved(activeEntry);
    if (!active.result && predecessor?.matchesMove(active)) return yield* legacy();
    return false;
  }
  if (start) {
    const entry = await savedPuzzleStart(start, scope);
    if (signal.aborted) return false;
    if (entry) return yield* saved(entry);
    if (predecessor?.command.kind === "start" && predecessor.command.intent.dataset === start.dataset &&
        predecessor.command.intent.request === start.request) {
      if (predecessor.command.intent.revision === start.revision) return yield* legacy();
      yield { kind: "failure", error: new Error("The saved puzzle start does not match this request. Retry."), command: predecessor.command };
      return false;
    }
    return predecessorReadable;
  }
  while (remaining-- > 0 && !signal.aborted) {
    const entry = await nextPuzzleCommand(scope, after, dataset, address, bounds);
    if (signal.aborted) return false;
    if (!entry) {
      const withinRange = !bounds.first || (predecessor &&
        indexedDB.cmp(predecessor.key, bounds.first) >= 0 && indexedDB.cmp(predecessor.key, bounds.last) <= 0);
      if (predecessor && withinRange) {
        const decision = yield { kind: "candidate", command: predecessor.command, key: predecessor.key };
        if (decision === "deliver" && !signal.aborted) yield* legacy();
      }
      return !signal.aborted;
    }
    const decision = yield { kind: "candidate", command: entry.command, key: entry.key };
    if (decision === "deliver" && !signal.aborted) yield* saved(entry);
    if (signal.aborted) return false;
    after = entry.key;
    yield { kind: "progress", key: after };
  }
  return false;
}

// Re-enter the selected resume path once, never a fresh Start. The next
// withheld response schedules its own retry, or navigation retires it.
// An addressed play has one physical delivery slot across both collections,
// including after a component remounts or switches to another play.
export async function readPracticePlay(id, signal, retry = true) {
  const basis = permission;
  const key = "tactics/plays";
  const path = key + "/" + id;
  const value = await (retry ? readViewWithRetry(path, signal, key) : readWorkspaceView(path, signal, { key }));
  if (value && typeof value === "object") received.set(value, basis);
  return value;
}

export function useWithheldResume(issue, retry) {
  const latest = useRef(retry);
  latest.current = retry;
  useEffect(() => {
    if (issue?.code !== "opening_answer_withheld") return;
    let sent = false;
    function wake() {
      if (!sent && !document.hidden) {
        sent = true;
        latest.current();
      }
    }
    const unsubscribe = subscribeOpeningDisclosure(wake);
    const timer = setTimeout(wake, 5000);
    document.addEventListener("visibilitychange", wake);
    return () => {
      clearTimeout(timer);
      unsubscribe();
      document.removeEventListener("visibilitychange", wake);
    };
  }, [issue]);
}

function useTacticDemonstration(view, reading) {
  const [saved, setSaved] = useState(null);
  const fen = view.result && view.solution.fen;
  const key = fen ? JSON.stringify([view.dataset, view.play, fen, view.solution.moves]) : null;
  const completed = Boolean(key && saved?.key === key);
  useEffect(() => {
    if (!reading || !key) { setSaved(null); return; }
    return visibleOpeningReport(async signal => {
      try {
        const [dataset, playId, , settledMoves] = JSON.parse(key);
        const proof = await readWorkspaceView(`tactics/demonstrations/${playId}?dataset=${encodeURIComponent(dataset)}`,
          signal, { key: "tactics/demonstrations" });
        if (signal.aborted || !Number.isInteger(proof?.gain) || proof.gain < 1 ||
            !Array.isArray(proof.moves) || proof.moves.length < 1 || proof.moves.length > 12 ||
            !proof.moves.every(isMove) || !settledMoves.every((move, ply) => proof.moves[ply] === move)) {
          if (!signal.aborted) setSaved(null);
          return;
        }
        const route = { fen, moves: proof.moves };
        position(route);
        setSaved({ key, route, gain: proof.gain });
      } catch { if (!signal.aborted) setSaved(null); }
    }, 5000, () => setSaved(null)).stop;
  }, [reading, key, fen]);
  return reading && completed ? saved : null;
}

// A completed Practice reply is a report. An accepted, protected receipt
// settles its journal immediately and projects only through the addressed GET.
function usePracticeReport(view, scope, onView) {
  const [accepted, setAccepted] = useState(null);
  const [message, setMessage] = useState("");
  const [denied, setDenied] = useState(false);
  const restore = useRef(onView);
  restore.current = onView;
  const waiting = accepted === view;
  useLayoutEffect(() => {
    // A nonzero step already displays an issued prefix and opponent arrow.
    if (scope === "study") return;
    const delayed = obsolete(view);
    if (!waiting && !delayed && !view.result && view.step === 0) return;
    let fresh = !waiting && !delayed && !document.hidden;
    const clear = () => {
      fresh = false;
      setMessage("Checking puzzle…");
    };
    if (delayed || document.hidden) clear();
    return visibleOpeningReport(async signal => {
      if (fresh) { fresh = false; return; }
      try {
        const next = decodePuzzle(await readPracticePlay(view.play, signal, false), scope,
          { dataset: view.dataset, play: view.play, puzzle: view.puzzle });
        if (signal.aborted || obsolete(next)) return;
        if (waiting && (view.correction ? !(next.correction?.step > view.correction.step) :
            !next.result && next.step <= view.step)) throw new Error("Move still pending.");
        if (waiting || delayed || next.step !== view.step || next.result?.rating !== view.result?.rating ||
            next.correction?.step > (view.correction?.step ?? -1)) restore.current(next);
        else received.set(view, permission);
        setAccepted(null);
        setDenied(false);
        setMessage("");
      } catch (error) {
        if (signal.aborted) return;
        setDenied(true);
        setMessage(error.code === "opening_answer_withheld" ?
          "Finish the active Study exercise to see this puzzle." : "Reconnecting to Tempo…");
      }
    }, 5000, clear).stop;
  }, [scope, view, waiting]);
  const basis = permission;
  const checking = scope !== "study" && (view.result || view.step > 0) && obsolete(view);
  return { denied, message: message || (waiting ? "Move saved. Checking puzzle…" : checking ? "Checking puzzle…" : ""),
    withhold: () => setAccepted(view),
    corrected(correction) {
      const next = { ...view, correction };
      if (scope !== "study") received.set(next, basis);
      onView(next);
    } };
}

function PracticeStudyFeedback({ result }) {
  switch (result?.game_study) {
    case "scheduled": {
      const due = new Date(result.due_day + "T12:00:00");
      const label = Number.isNaN(due.getTime()) ? null :
        new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric" }).format(due);
      return <p role="status">{label ? "Scheduled for " + label : "Scheduled in Study"}</p>;
    }
    case "review_queued":
      return <p role="status">{result.rating === "Again" && "Again · "}Queued for Study review</p>;
    case "already_counted":
      return <p role="status">Today’s Study grade already counted</p>;
    case "unavailable":
      return <p role="status">Study scheduling is unavailable for this puzzle</p>;
    default:
      return result.rating === "Good" ? <p role="status">Solved · Study unchanged</p> : null;
  }
}

export function PuzzleBoard({
  tacticFeedback, view, scope, sounds, onView, onRefresh, continuation, heading, children, onSolved, onCorrected,
  onStaleDataset, onAcceptedWithoutView, canPresentFeedback, beginDelivery, admitMove, blocked = false, holdContinuation, pauseContinuation, cardActions,
  allowDemonstration = false, analysisControls,
}) {
  const report = usePracticeReport(view, scope, onView);
  const canReadDemo = !blocked && !holdContinuation && !report.denied;
  blocked ||= Boolean(report.message);
  const [delivery, setDelivery] = useState(null);
  const inFlight = useRef(null);
  const mounted = useRef(false);
  const decision = JSON.stringify([view.dataset, view.play, view.step, view.result !== null]);
  const currentDecision = useRef(decision);
  currentDecision.current = decision;
  const addressedDelivery = delivery?.operation.decision === decision ? delivery : null;
  const pending = addressedDelivery?.error === null;
  const issue = addressedDelivery?.error;
  useLayoutEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      sounds.cancel();
    };
  }, [sounds, view.dataset, view.play]);
  async function run(work) {
    if (inFlight.current?.decision === decision) return;
    const operation = { decision, retry: work };
    inFlight.current = operation;
    setDelivery({ operation, error: null });
    try {
      await work(operation);
      if (mounted.current) setDelivery(current => current?.operation === operation ? null : current);
    } catch (error) {
      if (error instanceof SavedStudyDecision) operation.retry = onRefresh;
      if (mounted.current && currentDecision.current === decision) {
        if (beginDelivery && error.name === "AbortError") {
          setDelivery(current => current?.operation === operation ? null : current);
          await onRefresh();
        } else {
          setDelivery(current => current?.operation === operation ? { operation, error: error.message } : current);
        }
      }
    } finally {
      if (inFlight.current === operation) inFlight.current = null;
    }
  }
  function move(played) {
    if (blocked) return;
    const intent = { dataset: view.dataset, play: view.play, step: view.step, played };
    const isCurrent = () => mounted.current && currentDecision.current === decision;
    let saved;
    // Capture visibility before the journal transaction can suspend execution.
    let send = beginDelivery?.();
    void run(async operation => {
      const deliver = send ?? beginDelivery?.();
      send = undefined;
      if (!saved) {
        const command = { kind: "move", intent, issuedFen: view.fen };
        saved = await (admitMove ? admitMove(command) : savePuzzleCommand(scope, command, true));
        if (played && isCurrent()) {
          const board = new Chess(view.fen);
          sounds.play(moveCue(play(board, played), board));
        }
      }
      const next = deliver ? await deliver(saved) :
        await deliverPuzzleCommand(scope, saved, undefined, onStaleDataset);
      if (!isCurrent()) return;
      if (next?.accepted === true || scope !== "study" && next && (document.hidden || obsolete(next))) {
        return scope === "study" ? onAcceptedWithoutView() : report.withhold();
      }
      if (next) {
        // Study must settle this exact reply even if a peer retired the
        // feedback while it was in flight. Its Current check owns display.
        if (scope === "study" && !canPresentFeedback?.()) return onView(next);
        if (next.result?.rating === "Again") {
          const corrected = new Chess(next.fen);
          sounds.play(moveCue(play(corrected, next.solution.moves[next.step]), corrected));
        } else if (next.step === intent.step + 2) {
          // The reply carries the opponent move only after accepting this step.
          const afterPlayer = new Chess(view.fen);
          play(afterPlayer, played);
          sounds.play(moveCue(play(afterPlayer, next.last_move), afterPlayer, "move-opponent"));
        }
        onView(next);
      } else {
        // A concurrent tab may already have advanced. Read the authoritative position.
        operation.retry = onRefresh;
        await onRefresh();
      }
    });
  }
  const correction = view.correction;
  const correcting = Boolean(correction?.guide);
  const motion = useBoardPlayback(correction && {
    identity: `puzzle-correction/${view.dataset}/${view.play}`, revision: Math.ceil(correction.step / 2),
    source: correction, fen: correction.fen, playback: correction.playback ? {...correction.playback, reset: false} : null,
    lastMove: correction.last_move && [correction.last_move.slice(0,2), correction.last_move.slice(2,4)],
  }, { pauseMs: 100, overlay: holdContinuation, blocked, canStage: !pauseContinuation,
    onStep: step => { if (step.move) sounds.play(moveCue(step.move, new Chess(step.fen),
      step.move.color === view.color[0] ? "move-self" : "move-opponent")); } });
  const correctionMove = useCorrectionMove({ dataset: view.dataset, activity: view.play, correction,
    onWithheld: scope === "study" ? onAcceptedWithoutView : report.withhold,
    endpoint: scope === "study" ? "study/puzzle-correction" : "tactics/plays/correction",
    onView: report.corrected });
  const outcome = correcting && correction.step === 0 ? "wrong"
    : correction && !correcting ? "corrected" : view.result?.rating === "Good" ? "correct" : null;
  const cue = useLearningFeedback(outcome ? `${view.dataset}/${view.play}/${view.step}/${correction?.step ?? ""}` : null,
    outcome, blocked || pending || Boolean(issue) || holdContinuation || pauseContinuation || correctionMove.pending || motion.moving || motion.previewed);
  const finished = view.result !== null;
  const shortcutScope = useId();
  const flipIdentity = `${scope}/${view.dataset}/${view.play}`;
  const look = usePracticeLook(["puzzle", flipIdentity]);
  const [review, setReview] = useState(null);
  const requestedPly = finished && review?.decision === decision ? review.ply : null;
  const proceed = view.result?.rating === "Good" ? onSolved
    : view.result?.rating === "Again" && correction?.guide === null ? onCorrected : undefined;
  const seek = ply => setReview({ decision, ply });
  useSuccessContinuation(proceed ? JSON.stringify([view.dataset, view.play, view.step]) : null,
    report.denied || blocked || pending || Boolean(issue) || holdContinuation || pauseContinuation || requestedPly !== null ||
      correctionMove.pending || motion.moving || motion.previewed, proceed);
  // The receipt remains at the failed decision. Only its presentation applies
  // the shown answer; rendering or resuming this result never submits a move.
  const failed = view.result?.rating === "Again";
  const demonstration = useTacticDemonstration(view,
    allowDemonstration && requestedPly !== null && canReadDemo);
  const reviewRoute = demonstration?.route ?? view.solution;
  const reviewPly = requestedPly === null ? null : Math.min(requestedPly, reviewRoute.moves.length);
  const payoff = finished && view.payoff && !demonstration ? payoffDescription(view.solution) : null;
  const answerIndex = finished ? (failed ? view.step : 2 * Math.floor((view.step - 1) / 2)) : null;
  const answerFen = finished ? (failed ? view.fen : position(view.solution, answerIndex).fen()) : null;
  const answers = finished ? [view.solution.moves[answerIndex]] : [];
  const presentation = finished ? answerPresentation(answerFen, answers) : null;
  const lastMove = view.last_move ? [view.last_move.slice(0, 2), view.last_move.slice(2, 4)] : undefined;
  // A solved route can end with an opponent reply. Keep that final board while
  // identifying the learner's accepted answer in the shared feedback.
  const feedbackIndex = finished ? (failed ? answerIndex : view.step - 1) : null;
  const displayedIndex = reviewPly === null ? feedbackIndex : reviewPly === 0 ? null : reviewPly - 1;
  const showAnnotations = displayedIndex !== null && displayedIndex < (view.solution?.moves.length ?? 0)
    && (!demonstration || reviewRoute.moves[displayedIndex] === view.solution.moves[displayedIndex])
    && !blocked && !holdContinuation && (!correction || reviewPly !== null);
  const annotations = useMoveGlyphs("puzzle", view.dataset, view.play, displayedIndex, showAnnotations);
  const submittedGlyphs = remainingSubmittedGlyphs(annotations,
    failed && view.step === 0 && displayedIndex === 0 ? tacticFeedback : null);
  const reviewing = reviewPly !== null;
  const shownGame = !reviewing && correction ? new Chess(motion.fen ?? correction.fen) : reviewing ? position(reviewRoute, Math.max(0, reviewPly - 1)) :
    failed ? presentation.game : new Chess(view.fen);
  const reviewMove = reviewPly > 0 ? play(shownGame, reviewRoute.moves[reviewPly - 1]) : null;
  const shownMove = !reviewing && correction ? motion.boardProps?.lastMove : reviewing ? reviewMove && [reviewMove.from, reviewMove.to] : failed ? presentation.lastMove : lastMove;
  const lesson = useTacticExplanation(failed && correction ? {
    dataset: view.dataset, activity: view.play, kind: scope === "study" ? "study-play" : "tactics-play",
    missPly: view.step, fen: view.fen, moves: view.solution.moves.slice(view.step, view.step + 12),
  } : null, !blocked && !holdContinuation && !pauseContinuation,
  reviewing ? reviewPly - view.step : correction?.step,
  !reviewing && (motion.moving || motion.previewed) ? null : shownGame.fen());
  const guide = correcting && !motion.moving && !motion.previewed ? moveShapes(correction.guide)
    : !reviewing && !correction ? presentation?.shapes ?? [] : [];
  const board = <AnalysisBoard look={look} game={shownGame} orientation={view.color} learnerColor={view.color}
    threatActive={reviewing} threatScope={reviewing ? decision : flipIdentity}
    badges={showAnnotations ? boardGlyphs(shownMove, shownGame, annotations?.move) : null}
    feedbackOverlay={cue.overlay} legal={correcting && !motion.moving && !motion.previewed ? [correction.guide] : view.legal} identity={`${flipIdentity}/${view.step}`} flipIdentity={flipIdentity} shortcutScope={shortcutScope}
    timeline={reviewing ? { ply: reviewPly, end: reviewRoute.moves.length, seek } : undefined}
    shortcutsBlocked={blocked || holdContinuation}
    lastMove={shownMove} shapes={[...guide, ...lesson.shapes]}
    onRejectedMove={() => sounds.play("illegal")}
    onMove={correcting ? movement => { if (motion.preview(movement)) correctionMove.move(movement); } : finished ? undefined : move}
    locked={blocked || pending || Boolean(issue) || correctionMove.pending || motion.moving || motion.previewed || correcting && cue.waiting} retainMoveOnLock={pending} />;
  const retryControl = issue && <span role="alert">{issue} <button disabled={pending}
    onClick={() => run(addressedDelivery.operation.retry)}>Retry</button></span>;
  if (report.message) return <>{heading}<p role="status">{report.message}</p>{children}</>;
  return <ExerciseLayout label={scope === "study" ? "Study" : "Play puzzle"} board={board} detailIdentity={view.play}
    top={scope === "study" ? heading : undefined}>
    {scope !== "study" && heading}
    {view.mode === "practice" && (finished
      ? <PracticeStudyFeedback result={view.result} />
      : <p>Misses and reveals go to Study as Again. Correct solves leave your schedule unchanged.</p>)}
    {!finished && <h2>{view.color === "white" ? "White to move" : "Black to move"}</h2>}
    {correction && !correcting && !motion.moving && cue.waiting ? <p role="status">Correction complete</p> : correcting || correction && motion.moving ? <>{correcting && !motion.moving && !motion.previewed && <p role="status">Correct the move: {play(new Chess(correction.fen), correction.guide).san}</p>}{correctionMove.error}</> : finished
      ? <ExerciseFeedback fen={answerFen} answers={answers} rating={view.result.rating}>
        {continuation}
        {(reviewRoute.moves.length > 1 || allowDemonstration) && !reviewing &&
          <ActionMenuButton group="exercise" onClick={() => seek(feedbackIndex + 1)}>Review solution</ActionMenuButton>}
        {retryControl}
      </ExerciseFeedback>
      : <div className="controls">
        <ActionMenuButton group="exercise" icon="reveal" disabled={blocked || pending || Boolean(issue)}
          onClick={() => move(null)}>Reveal answer</ActionMenuButton>
        {retryControl}
      </div>}
    {reviewing && <div className="controls" aria-label="Solution review" data-board-shortcuts={shortcutScope}>
      <MoveSteps ply={reviewPly} end={reviewRoute.moves.length} seek={seek} />
      <span>{reviewMove?.san ?? "Starting position"}</span>
      <button onClick={() => setReview(null)}>Close review</button>
    </div>}
    {lesson.panel}
      {lesson.preview && <ChessBoard locked look={look} identity="lesson-preview" shortcutsBlocked
        game={lesson.preview.game} lastMove={lesson.preview.lastMove} orientation={view.color} maxBoardSize={300} />}
    {submittedGlyphs.length > 0 &&
      <p className="feedback">Played in puzzle <MoveGlyphs glyphs={submittedGlyphs} /></p>}
    <GameTacticComparison feedback={tacticFeedback} />
    {demonstration && <p className="feedback">Winning exchange · +{demonstration.gain} material</p>}
    {analysisControls?.(() => move(null), pending || Boolean(issue) || correctionMove.pending || motion.moving)}
    {cardActions?.(pending || Boolean(issue) || correcting)}
    {payoff && (failed || payoff.payoff) && <div className="feedback">
      {failed && <p>Solution · {payoff.notation}</p>}
      {payoff.payoff && <p>{payoff.payoff}</p>}
    </div>}
    {children}
  </ExerciseLayout>;
}
