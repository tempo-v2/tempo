import { useSuccessContinuation } from "./success_continuation.js";
import React, { useLayoutEffect, useRef, useState } from "react";
import { Chess } from "chess.js";
import { ExerciseLayout } from "./exercise_layout.jsx";
import { answerPresentation, ExerciseFeedback } from "./exercise_feedback.jsx";
import { api } from "./api.js";
import { ChessBoard, play, position } from "./board.jsx";
import { isMove, SavedStudyDecision } from "./answer-journal.js";
import { moveCue } from "./sounds.js";
import { nextPuzzleCommand, preparePuzzleCommandImport, resolvePuzzleCommand, savedPuzzleStart, savePuzzleCommand } from "./puzzle-journal.js";

const endpoint = {
  tactics: "tactics/plays/move",
  study: "study/puzzle-move",
};
const terminalErrors = ["stale_attempt", "stale_dataset", "answer_conflict", "illegal_move", "pack_changed"];

export function decodePuzzle(value, scope, intent, issuedFen) {
  const failed = "The puzzle reply was incomplete. Retry.";
  if (!value || !Number.isSafeInteger(value.play) || value.play < 1 ||
      !Number.isSafeInteger(value.step) || value.step < 0 ||
      typeof value.puzzle !== "string" || typeof value.dataset !== "string" ||
      !(scope === "study" ? value.mode === "study" : ["first", "practice"].includes(value.mode)) ||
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

export async function deliverPuzzleCommand(scope, command, onAccepted, onStaleDataset) {
  let reply = null;
  try {
    const url = command.kind === "start" ? "tactics/plays" : endpoint[scope];
    const body = await api(url, command.intent, undefined, { requireJson: true });
    reply = decodePuzzle(body, scope, command.intent, command.issuedFen);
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

async function sendPuzzleAction(scope, command, onAccepted) {
  await savePuzzleCommand(scope, command);
  return deliverPuzzleCommand(scope, command, onAccepted);
}

export async function recoverPuzzleActions(scope, {
  active, start, onAccepted, onFailure, onActiveChecked, onStartChecked, signal, scanRemaining = false,
  deliverCommand = (command, accepted) => deliverPuzzleCommand(scope, command, accepted),
}) {
  const activeEntry = active && !active.result && await nextPuzzleCommand(scope, undefined, active.dataset, active);
  let predecessor;
  let predecessorReadable = true;
  try { predecessor = preparePuzzleCommandImport(scope); }
  catch (error) { predecessorReadable = false; onFailure(error); }
  async function deliver(command) {
    try {
      await deliverCommand(command, onAccepted);
      return true;
    }
    catch (error) { onFailure(error, command); }
  }
  function clearPredecessor() {
    try { predecessor.clear(); }
    catch (error) { onFailure(error); }
    predecessor = null;
  }
  async function deliverSaved(entry) {
    if (predecessor && indexedDB.cmp(predecessor.key, entry.key) === 0) {
      try { predecessor.checkDuplicate(entry.command); }
      catch (error) { onFailure(error, entry.command); predecessor = null; return; }
      clearPredecessor();
    }
    return deliver(entry.command);
  }
  async function deliverPredecessor() {
    let saved;
    try { saved = await predecessor.save(); }
    catch (error) { onFailure(error, predecessor.command); predecessor = null; return; }
    clearPredecessor();
    if (saved && !signal.aborted) return deliver(saved);
  }
  let settledActive = false;
  let activeKey = activeEntry?.key;
  if (signal.aborted) return;
  if (activeEntry) {
    settledActive = await deliverSaved(activeEntry);
  } else if (active && !active.result && predecessor?.matchesMove(active)) {
    activeKey = predecessor.key;
    settledActive = await deliverPredecessor();
  }
  if (signal.aborted) return;
  await onActiveChecked?.(settledActive);
  if (!scanRemaining) return;
  let startKey;
  if (start && !signal.aborted) {
    const entry = await savedPuzzleStart(start);
    let settled = predecessorReadable;
    if (entry) {
      startKey = entry.key;
      if (!signal.aborted) settled = await deliverSaved(entry);
    } else if (predecessor?.command.kind === "start" && predecessor.command.intent.dataset === start.dataset &&
        predecessor.command.intent.request === start.request) {
      startKey = predecessor.key;
      if (predecessor.command.intent.revision === start.revision) {
        if (!signal.aborted) settled = await deliverPredecessor();
      } else {
        onFailure(new Error("The saved puzzle start does not match this request. Retry."), predecessor.command);
        predecessor = null;
        settled = false;
      }
    }
    if (signal.aborted) return;
    await onStartChecked(settled);
  }
  let entry;
  while (!signal.aborted && (entry = await nextPuzzleCommand(scope, entry?.key)) && !signal.aborted) {
    if (activeKey && indexedDB.cmp(activeKey, entry.key) === 0) continue;
    if (startKey && indexedDB.cmp(startKey, entry.key) === 0) continue;
    await deliverSaved(entry);
  }
  if (predecessor && !signal.aborted) await deliverPredecessor();
}

export function startPuzzle(intent, onAccepted) {
  return sendPuzzleAction("tactics", { kind: "start", intent }, onAccepted);
}

export function PuzzleBoard({ view, scope, sounds, onView, onRefresh, continuation, heading, children, onSolved, onStaleDataset, blocked = false, holdContinuation }) {
  const [delivery, setDelivery] = useState(null);
  const [promotionTarget, setPromotionTarget] = useState(null);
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
        setDelivery(current => current?.operation === operation ? { operation, error: error.message } : current);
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
    void run(async operation => {
      if (!saved) {
        saved = await savePuzzleCommand(scope, { kind: "move", intent, issuedFen: view.fen }, true);
        if (played && isCurrent()) {
          const board = new Chess(view.fen);
          sounds.play(moveCue(play(board, played), board));
        }
      }
      const next = await deliverPuzzleCommand(scope, saved, undefined, onStaleDataset);
      if (!isCurrent()) return;
      if (next) {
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
  const finished = view.result !== null;
  const solved = onSolved && view.result?.rating === "Good";
  useSuccessContinuation(solved ? JSON.stringify([view.dataset, view.play, view.step]) : null,
    blocked || pending || Boolean(issue) || holdContinuation, onSolved);
  // The receipt remains at the failed decision. Only its presentation applies
  // the shown answer; rendering or resuming this result never submits a move.
  const failed = view.result?.rating === "Again";
  const answerIndex = finished ? (failed ? view.step : 2 * Math.floor((view.step - 1) / 2)) : null;
  const answerFen = finished ? (failed ? view.fen : position(view.solution, answerIndex).fen()) : null;
  const answers = finished ? [view.solution.moves[answerIndex]] : [];
  const presentation = finished ? answerPresentation(answerFen, answers) : null;
  const lastMove = view.last_move ? [view.last_move.slice(0, 2), view.last_move.slice(2, 4)] : undefined;
  // A solved route can end with an opponent reply. Keep that final board while
  // identifying the learner's accepted answer in the shared feedback.
  const board = <ChessBoard game={failed ? presentation.game : new Chess(view.fen)} orientation={view.color}
    legal={view.legal} identity={`${scope}/${view.dataset}/${view.play}/${view.step}`}
    lastMove={failed ? presentation.lastMove : lastMove} shapes={presentation?.shapes} promotionTarget={promotionTarget}
    onRejectedMove={() => sounds.play("illegal")}
    onMove={finished ? undefined : move} locked={blocked || pending || Boolean(issue)} retainMoveOnLock={pending} />;
  const retryControl = issue && <span role="alert">{issue} <button disabled={pending}
    onClick={() => run(addressedDelivery.operation.retry)}>Retry</button></span>;
  return <ExerciseLayout label={scope === "study" ? "Study" : "Play puzzle"} board={board}>
    {heading}
    {!finished && <h2>{view.color === "white" ? "White to move" : "Black to move"}</h2>}
    <div ref={setPromotionTarget} />
    {finished
      ? <ExerciseFeedback fen={answerFen} answers={answers} rating={view.result.rating}>
        {continuation}
        {retryControl}
      </ExerciseFeedback>
      : <div className="controls">
        <button disabled={blocked || pending || Boolean(issue)} onClick={() => move(null)}>Reveal answer</button>
        {retryControl}
      </div>}
    {children}
  </ExerciseLayout>;
}
