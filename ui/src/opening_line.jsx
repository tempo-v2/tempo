import { usePracticeLook } from "./practice_look.js";
import { MistakeNote } from "./mistake_note.jsx";
import { arrowBrush } from "./arrow_presentation.js";
import { boardGlyphs, MoveGlyphs, useMoveGlyphs } from "./move_glyphs.jsx";
import React, { useEffect, useLayoutEffect, useRef, useState } from "react";
import { Chess } from "chess.js";
import { commandAttempt, readView, visibleRead } from "./api.js";
import {
  acknowledgeOpeningLeave, hasOpeningLeave, hasPendingOpeningAction, hasPendingOpeningLeave, isMove,
  resolveOpeningAction,
  resolveOpeningLeave, saveOpeningAction,
} from "./answer-journal.js";
import { ChessBoard, moveSquares, play, useBoardPlayback } from "./board.jsx";
import { ExerciseLayout } from "./exercise_layout.jsx";
import { ActionMenuButton, ActionMenuSlot } from "./floating_actions.jsx";
import { moveShapes } from "./exercise_feedback.jsx";
import { useLearningFeedback } from "./learning_feedback.jsx";
import { useSuccessContinuation } from "./success_continuation.js";
import { openingPause } from "./opening_playback.js";
import { moveCue } from "./sounds.js";

const phases = ["prompt", "accepted", "correction", "complete", "changed"];
const roles = ["scheduled", "recall", "teach", "replay", "show"];
const terminal = ["stale_attempt", "stale_dataset", "answer_conflict", "illegal_move", "refresh_required"];

// Keep known receipts through guarded Next, including when recovery already
// read a pending Leave before its acknowledgement committed. A hard reload
// before that commit can only recover the immutable pending command.
const acceptedOpeningLeaves = new Map();
// An interrupted local acknowledgement can outlive the Study mount. Retain
// its resolved outcome until the journal commits and join in-flight deliveries.
const resolvedOpeningActions = new Map();
const openingDeliveries = new Map();
export const settledOpeningLeave = Symbol("settled opening Leave");
const staleOpeningDataset = Symbol("stale opening dataset");

const leaveIdentity = ({ dataset, run, revision }) => JSON.stringify([dataset, run, revision]);
const sameBoard = (a, b) => new Chess(a).fen() === new Chess(b).fen();
const knownOpeningLeave = intent => intent.action?.kind === "leave" && acceptedOpeningLeaves.has(leaveIdentity(intent));

function settleOpeningLeave(intent) {
  const key = leaveIdentity(intent);
  let accepted = acceptedOpeningLeaves.get(key);
  if (!accepted) {
    accepted = { intent, acknowledged: false, commit: null };
    acceptedOpeningLeaves.set(key, accepted);
  }
  if (!accepted.commit) {
    const settle = accepted.acknowledged ? hasOpeningLeave : acknowledgeOpeningLeave;
    accepted.commit = settle(accepted.intent).then(hasHandoff => {
      accepted.acknowledged = hasHandoff;
      if (!hasHandoff && acceptedOpeningLeaves.get(key) === accepted) acceptedOpeningLeaves.delete(key);
      return hasHandoff;
    }).finally(() => { accepted.commit = null; });
  }
  return accepted.commit;
}

export async function finishOpeningHandoff(leave) {
  const key = leaveIdentity(leave);
  const accepted = acceptedOpeningLeaves.get(key);
  await resolveOpeningLeave(leave);
  if (acceptedOpeningLeaves.get(key) === accepted) acceptedOpeningLeaves.delete(key);
}

export function decodeOpeningLine(body, dataset) {
  const invalid = () => new Error("The opening exercise reply was incomplete. Retry.");
  const line = body?.opening;
  const prompt = line?.phase === "prompt";
  const automatic = ["replay", "show"].includes(line?.role);
  const correction = line?.phase === "correction";
  const changed = line?.phase === "changed";
  const guided = correction || ["teach", "show"].includes(line?.role);
  if (body?.activity_mode !== "opening_line" || body.kind !== "opening" || body.result !== null ||
      typeof body.fen !== "string" || !body.fen || typeof body.dataset !== "string" || !body.dataset ||
      (dataset && body.dataset !== dataset) || !["white", "black"].includes(body.color) ||
      !Number.isSafeInteger(line?.run) || line.run < 1 || body.attempt !== line.run ||
      !Number.isSafeInteger(line.revision) || line.revision < 0 || !phases.includes(line.phase) ||
      !Number.isInteger(line.index) || line.index < 0 || !Number.isInteger(line.prompts) ||
      line.prompts <= line.index || line.prompts > 512 ||
      (guided ? !isMove(line.guide) : line.guide !== undefined) ||
      (line.phase === "complete" && line.index + 1 !== line.prompts &&
        (line.feedback?.correct !== false || line.feedback.rating !== "Again" ||
          line.feedback.moves?.[0] !== line.feedback.shown)) ||
      (line.phase === "accepted" && line.index + 1 >= line.prompts) ||
      (prompt ? !roles.includes(line.role) : line.role !== null) ||
      !(line.assessment === null || Number.isSafeInteger(line.assessment) && line.assessment > 0) ||
      (line.last_move !== undefined && (!isMove(line.last_move) || (!prompt && !correction && !changed))) ||
      !Array.isArray(body.legal) || !body.legal.every(isMove)) throw invalid();
  try {
    const board = new Chess(body.fen);
    const feedback = line.feedback;
    if (line.arrival !== undefined) {
      if (!prompt || line.index !== 0 || line.revision !== 0 ||
          !Array.isArray(line.arrival.moves) || line.arrival.moves.length !== 1 ||
          !line.arrival.moves.every(isMove)) throw invalid();
      const arrival = new Chess(line.arrival.fen);
      for (const movement of line.arrival.moves) play(arrival, movement);
      if (arrival.fen() !== board.fen()) throw invalid();
    }
    if ((prompt || changed) && (feedback !== null || line.assessment !== null)) throw invalid();
    if (line.repertoire_nudge !== undefined &&
        (line.repertoire_nudge !== true || !prompt || !["scheduled", "recall"].includes(line.role))) throw invalid();
    if (prompt && board.turn() !== body.color[0]) throw invalid();
    const playable = new Set(board.moves({ verbose: true }).map(move => move.lan));
    if (guided && !playable.has(line.guide)) throw invalid();
    if (prompt && !automatic || correction) {
      if (!body.legal.length || body.legal.length !== playable.size ||
          new Set(body.legal).size !== playable.size || body.legal.some(move => !playable.has(move))) throw invalid();
    } else if (body.legal.length) throw invalid();
    if (!prompt && !changed) {
      if (!feedback || typeof feedback.before !== "string" || !feedback.before ||
          typeof feedback.correct !== "boolean" || !Array.isArray(feedback.moves) ||
          feedback.moves.length > 2 || !feedback.moves.every(isMove) ||
          !(feedback.rating === null || ["Good", "Again"].includes(feedback.rating)) ||
          ((feedback.rating === null) !== (line.assessment === null)) ||
          !(feedback.shown === null || isMove(feedback.shown)) ||
          (correction ? feedback.moves.length || line.guide !== feedback.shown
            : !feedback.moves.length)) throw invalid();
      const prior = new Chess(feedback.before);
      if (feedback.shown) play(new Chess(feedback.before), feedback.shown);
      for (const movement of feedback.moves) play(prior, movement);
      if (prior.fen() !== board.fen()) throw invalid();
    }
  } catch {
    throw invalid();
  }
  return body;
}

function openingReceipt(body, { version, intent, issued }) {
  const invalid = () => new Error("The opening exercise receipt was incomplete. Retry.");
  const { dataset, run, revision, action } = intent;
  if (body?.accepted === true &&
      ["opening_answer_withheld", "view_unavailable"].includes(body.code) &&
      body.dataset === dataset && body.run === run && body.revision === revision &&
      !Object.hasOwn(body, "view") && !Object.hasOwn(body, "action")) {
    // The writer verified the exact command. Leave never needs a board.
    return action.kind === "leave" ? null : undefined;
  }
  if (body?.dataset !== dataset || body.run !== run || body.revision !== revision ||
      body.action?.kind !== action.kind || body.action.movement !== action.movement ||
      body.action.repertoire_retry !== action.repertoire_retry ||
      !Object.hasOwn(body, "view")) throw invalid();
  if (action.kind === "leave") {
    if (body.view !== null) throw invalid();
    return null;
  }
  // A retained command from the retired controller may already be accepted.
  // Settle its exact receipt, then refresh Current; never interpret its old view.
  if (version !== 2) return undefined;
  const view = decodeOpeningLine(body.view, dataset);
  const { opening: line } = view;
  const feedback = line.feedback;
  if (line.run !== run || line.revision !== revision + 1 || line.prompts !== issued.prompts) throw invalid();
  if (line.phase === "changed") {
    // Invalidating Advance keeps the current index but clears its feedback,
    // so the server projects the prefix position before the accepted playback.
    const matchesIssued = action.kind === "advance" ? issued.phase === "accepted" : sameBoard(view.fen, issued.fen);
    if (line.index !== issued.index || !matchesIssued) throw invalid();
    return view;
  }
  if (line.repertoire_nudge) {
    if (action.kind !== "play" || action.repertoire_retry !== true ||
        issued.phase !== "prompt" || issued.repertoireNudge ||
        line.role !== issued.role || line.index !== issued.index ||
        !sameBoard(view.fen, issued.fen)) throw invalid();
    return view;
  }
  if (action.kind === "advance") {
    if (issued.phase === "accepted" && issued.correct !== true &&
        line.phase === "complete" && feedback?.correct === false &&
        line.index === issued.index && sameBoard(view.fen, issued.fen)) return view;
    if (issued.phase !== "accepted" || line.phase !== "prompt" ||
        line.index !== issued.index + 1 || !sameBoard(view.fen, issued.fen)) throw invalid();
    return view;
  }
  if (!["play", "reveal", "replay"].includes(action.kind) || line.index !== issued.index ||
      !feedback || !sameBoard(feedback.before, issued.fen)) throw invalid();
  if (issued.phase === "correction") {
    if (feedback.moves[0] !== issued.guide) throw invalid();
    if (action.kind === "replay") {
      if (feedback.correct || line.phase !== "complete") throw invalid();
    } else if (action.kind !== "play" || action.movement !== issued.guide ||
        !["accepted", "complete"].includes(line.phase)) throw invalid();
  } else {
    if (issued.phase !== "prompt") throw invalid();
    if (action.kind === "replay") {
      if (!["replay", "show"].includes(issued.role) || !["accepted", "complete"].includes(line.phase)) throw invalid();
    } else if ((action.kind === "reveal" && feedback.correct) ||
        (action.kind === "play" && feedback.correct && line.phase !== "correction" && feedback.moves[0] !== action.movement) ||
        (feedback.correct ? !["accepted", "complete", "correction"].includes(line.phase) : line.phase !== "correction")) throw invalid();
  }
  return view;
}

async function postOpeningAction(entry, send) {
  try {
    const body = await send("study/opening-line", entry.intent);
    return openingReceipt(body, entry);
  } catch (error) {
    if (!terminal.includes(error.code)) throw error;
    return error.code === "stale_dataset" ? staleOpeningDataset : undefined;
  }
}

async function deliverOpeningLeave(entry, key, send) {
  const { intent } = entry;
  if (knownOpeningLeave(intent)) return await settleOpeningLeave(intent) ? null : settledOpeningLeave;
  // A journal cursor can outlive the entry it read during another mount.
  if (!resolvedOpeningActions.has(key) && !await hasPendingOpeningLeave(intent)) return settledOpeningLeave;
  return settleOpeningAction(entry, key, false, send);
}

async function settleOpeningAction(entry, key, recovering, send) {
  const { intent } = entry;
  if (!resolvedOpeningActions.has(key)) {
    // Recovery may have read an entry while another mount was settling it.
    if (recovering && !await hasPendingOpeningAction(intent)) return undefined;
    resolvedOpeningActions.set(key, await postOpeningAction(entry, send));
  }
  const view = resolvedOpeningActions.get(key);
  if (view === staleOpeningDataset) {
    resolvedOpeningActions.delete(key);
    return view;
  }
  if (view === null) {
    resolvedOpeningActions.delete(key);
    return await settleOpeningLeave(intent) ? null : settledOpeningLeave;
  }
  try {
    await resolveOpeningAction(intent);
  } catch (cause) {
    // Keep the acknowledgement, never a previously authorized board.
    resolvedOpeningActions.set(key, undefined);
    throw new Error("Tempo received the opening response. Retry to finish saving it.", { cause });
  }
  resolvedOpeningActions.delete(key);
  return view;
}

export async function deliverOpeningAction(entry, recovering = false, onStaleDataset, send = commandAttempt) {
  const { dataset, run, revision, action } = entry.intent;
  const key = JSON.stringify([dataset, run, revision, action.kind, action.movement ?? ""]);
  let delivery = openingDeliveries.get(key);
  if (!delivery) {
    const operation = action.kind === "leave" ? deliverOpeningLeave(entry, key, send)
      : settleOpeningAction(entry, key, recovering, send);
    delivery = operation.finally(() => openingDeliveries.delete(key));
    openingDeliveries.set(key, delivery);
  }
  const view = await delivery;
  if (view !== staleOpeningDataset) return view;
  onStaleDataset?.(dataset);
  return undefined;
}

export function openingActionDelivery(intent, card, onStaleDataset) {
  const { index, phase, prompts, role, guide } = card.opening;
  let entry = { version: 2, intent, issued: {
    index, phase, prompts, role, guide, fen: card.fen, correct: card.opening.feedback?.correct,
    repertoireNudge: card.opening.repertoire_nudge,
  } };
  let saved = false;
  return async () => {
    if (!saved) {
      const result = await saveOpeningAction(entry);
      entry = result.saved;
      const { status } = result;
      if (status === "settled") return settledOpeningLeave;
      if (status === "handoff") return null;
      saved = true;
    }
    return deliverOpeningAction(entry, false, onStaleDataset);
  };
}

function departureShapes(guideShapes, movement) {
  const [played, ring] = moveShapes(movement, arrowBrush.historicalMistake);
  const guide = guideShapes[0];
  if (guide?.orig === played.orig && guide.dest === played.dest) {
    // Alternative promotions share the entire path. The wider prepared
    // arrow outlines the historical move, including its arrowhead.
    return [{ ...guide, modifiers: { lineWidth: 14 } },
      { ...played, modifiers: { lineWidth: 6 } }, ring];
  }
  return [played, ring, ...guideShapes.filter(shape => shape.dest || shape.orig !== played.dest)];
}

function useGameDeparture(card, visible) {
  const { run, revision, feedback } = card.opening;
  const before = feedback?.before ?? card.fen;
  const query = visible ? new URLSearchParams({ dataset: card.dataset, run, revision }).toString() : null;
  const [result, setResult] = useState(null);
  useEffect(() => {
    if (!query) { setResult(null); return; }
    const controller = new AbortController();
    let expiry;
    async function refresh() {
      setResult(null);
      try {
        const cue = await readView("study/game-departure?" + query, controller.signal);
        if (!cue || !isMove(cue.movement) || !/^\d{4}-\d{2}-\d{2}$/.test(cue.day)) return;
        const date = new Date(cue.day + "T00:00:00Z");
        if (date.toISOString().slice(0, 10) !== cue.day) return;
        play(new Chess(before), cue.movement);
        if (controller.signal.aborted) return;
        setResult({ query, before, movement: cue.movement });
        expiry = setTimeout(refresh, 5000);
      } catch {
        // A missing or expired observation has no effect on the exercise.
      }
    }
    void refresh();
    return () => { controller.abort(); clearTimeout(expiry); };

  }, [query, before]);
  return query && result?.query === query && result.before === before ? result : null;
}

const repertoireName = value => typeof value === "string" ? value.trim() : "";

function useOpeningLabel(dataset, run, overlay) {
  const [name, setName] = useState(null);
  useEffect(() => {
    if (overlay) return;
    const query = new URLSearchParams({ dataset, run });
    return visibleRead(async signal => {
      let label = null;
      try {
        label = repertoireName(await readView("study/opening-label?" + query, signal));
      } catch {
        // The board and color are sufficient to practise the line.
      }
      if (!signal.aborted) setName({ dataset, run, label });
    }, undefined, { refreshOnReturn: true });
  }, [dataset, run, overlay]);
  return name?.dataset === dataset && name.run === run ? name.label : null;
}

export function OpeningLineBoard({
  card, heading, sounds, send, blocked, overlay, nextButton, playbackDelayMs, cardActions, actionsOpen, analysisControls,
}) {
  const line = card.opening;
  const look = usePracticeLook(["opening", card.dataset, line.run]);
  const auto = useRef(null);
  const submittedCard = useRef(null);
  const feedback = line.feedback;
  const correction = line.phase === "correction";
  const changed = line.phase === "changed";
  const complete = line.phase === "complete";
  const replay = ["replay", "show"].includes(line.role);
  const blind = line.phase === "prompt" && !replay && line.role !== "teach";
  const missed = correction && feedback?.correct === false;
  const interactive = line.phase === "prompt" && !replay || correction;
  const { arrival } = line;
  const motion = useBoardPlayback({
    identity: `opening/${card.dataset}/${line.run}`, revision: line.revision,
    version: line.phase, source: card, fen: card.fen, instant: line.repertoire_nudge,
    lastMove: moveSquares(line.last_move),
    playback: arrival ? { before: arrival.fen, moves: arrival.moves, reset: true }
      : feedback ? { before: feedback.before, moves: feedback.moves, reset: false } : null,
  }, {
    pauseMs: playbackDelayMs ?? openingPause.min, overlay, blocked, canStage: !actionsOpen,
    onStep: step => {
      if (step.move) sounds.play(moveCue(step.move, new Chess(step.fen),
        step.move.color === card.color[0] ? "move-self" : "move-opponent"));
    },
  });
  const { held, moving, animating } = motion;
  const label = useOpeningLabel(card.dataset, line.run, overlay);
  const locked = held || blocked || moving || !interactive || motion.previewed;

  useLayoutEffect(() => {
    if (held) sounds.cancel();
  }, [held, sounds]);
  const accepted = line.phase === "accepted";
  // A retained correction can also end at the accepted prefix revision.
  const corrected = (complete || accepted) && feedback?.correct === false;
  const automaticAction = changed ? "leave" : replay ? "replay" : accepted && !corrected ? "advance" : null;
  const outcome = missed || line.repertoire_nudge ? "wrong" : complete && feedback?.correct ? "correct"
    : corrected ? "corrected" : null;
  const resultKey = JSON.stringify([card.dataset, line.run, line.revision]);
  const paused = blocked || held || moving || actionsOpen || motion.previewed;
  const resultCue = useLearningFeedback(outcome ? resultKey : null, outcome, paused);
  useSuccessContinuation(outcome === "correct" ? resultKey : null, paused, () => send({ kind: "leave" }));
  useEffect(() => {
    if (!automaticAction || blocked || held || moving || actionsOpen || resultCue.waiting) return;
    const decision = `${line.revision}/${automaticAction}`;
    function resume() {
      if (document.hidden || auto.current === decision) return;
      auto.current = decision;
      send({ kind: automaticAction });
    }
    document.addEventListener("visibilitychange", resume);
    resume();
    return () => document.removeEventListener("visibilitychange", resume);
  }, [automaticAction, line.revision, held, blocked, moving, send, actionsOpen, resultCue.waiting]);

  const settledFeedback = line.settled_feedback === true && (line.phase === "accepted" || correction || complete);
  const answeredPrefix = line.phase === "accepted" && settledFeedback;
  const feedbackAvailable = !blocked && !held && !moving && !motion.previewed;
  const departure = useGameDeparture(card, feedbackAvailable &&
    (correction || line.role === "teach" || answeredPrefix || complete) &&
    sameBoard(motion.fen, feedback?.before ?? card.fen));

  const cueLocked = outcome === "wrong" && resultCue.waiting;
  const acceptMove = movement => {
    if (locked || cueLocked || submittedCard.current === card || (correction && movement !== line.guide) ||
        !motion.preview(movement)) return;
    submittedCard.current = card;
    send({ kind: "play", movement, repertoire_retry: true });
  };
  const shown = line.guide ?? feedback?.shown;
  const shownNotation = correction ? play(new Chess(card.fen), shown).san : null;
  const directed = line.role === "teach" || correction;
  const guideShapes = shown && !moving && !motion.previewed && directed
    ? moveShapes(shown, line.role === "teach" ? arrowBrush.teaching : arrowBrush.correction) : [];
  const shapes = departure ? departureShapes(guideShapes, departure.movement) : guideShapes;
  const visibleResult = feedbackAvailable && settledFeedback;
  const { key, ...boardProps } = motion.boardProps;
  const displayedAnswer = visibleResult && feedback?.moves.length === 1
    ? play(new Chess(feedback.before), feedback.moves[0]) : null;
  const canShowBadge = displayedAnswer?.after === motion.fen;
  const annotations = useMoveGlyphs("opening", card.dataset, line.run, line.revision,
    visibleResult && (canShowBadge || actionsOpen));
  const badges = canShowBadge
    ? boardGlyphs([displayedAnswer.from, displayedAnswer.to], boardProps.game, annotations?.move) : null;
  const board = <ChessBoard look={look} boardKey={key} {...boardProps} legal={correction ? [line.guide] : card.legal} orientation={card.color} learnerColor={card.color}
    shortcutsBlocked={held || blocked || moving || motion.previewed}
    locked={locked || cueLocked} badges={badges}
    feedbackOverlay={resultCue.overlay} shapes={shapes}
    onRejectedMove={() => sounds.play("illegal")} onMove={!locked && !cueLocked ? acceptMove : undefined} />;
  const leaveProps = {
    disabled: blocked || held || animating || motion.queued,
    onClick: () => send({ kind: "leave" }),
  };
  const context = <><h2 className="opening-repertoire-heading">{label || "Opening line"}</h2>
      {line.role === "teach" && line.phase === "prompt" && !moving && !motion.previewed &&
        <p role="status">Play {play(new Chess(card.fen), shown).san} on the board. Select {shown.slice(0, 2)}, then {shown.slice(2, 4)}.</p>}
      {analysisControls?.(() => send({kind:"reveal"}), moving || blocked)}
    </>;
  return <>
    <ExerciseLayout label="Study" top={heading} detailIdentity={line.run} context={context} board={board}>
      {!moving && (correction ? <>
        {missed && <MistakeNote key={JSON.stringify([card.dataset, line.run, line.revision])}
          dataset={card.dataset} run={line.run} revision={line.revision} color={card.color}
          active={!overlay && !actionsOpen && !blocked} />}
        <p role="status">Correct the move: {shownNotation}{missed ? " · Marked for review" : ""}</p>
      </> : line.repertoire_nudge ? <p role="status">That move belongs to another repertoire. You're studying {label || "this repertoire"}. Try again.</p>
        : corrected ? <><p role="status">Correction complete</p>
          <button ref={nextButton} className="primary" aria-keyshortcuts="Space" title="Next card (Space)"
            disabled={paused || resultCue.waiting} onClick={leaveProps.onClick}>Next card</button></>
        : complete ? <p role="status">Line complete</p> : null)}
    </ExerciseLayout>
    {blind && <ActionMenuButton group="exercise" icon="reveal" disabled={locked}
      onClick={() => send({ kind: "reveal" })}>Reveal answer</ActionMenuButton>}
    {!complete && !changed && !missed && !corrected && <ActionMenuButton group="exercise" {...leaveProps}>Leave line</ActionMenuButton>}
    {!changed && cardActions?.(moving || held || blocked || missed)}
    {actionsOpen && visibleResult && (annotations?.played.length > 0 || !badges && annotations?.move.length > 0) &&
      <ActionMenuSlot group="card">
        {annotations.played.length > 0 && <p className="feedback">Played in Study <MoveGlyphs glyphs={annotations.played} /></p>}
        {!badges && annotations.move.length > 0 && <p className="feedback">Repertoire move <MoveGlyphs glyphs={annotations.move} /></p>}
      </ActionMenuSlot>}
  </>;
}
