import { boardGlyphs, MoveGlyphs, useMoveGlyphs } from "./move_glyphs.jsx";
import React, { useEffect, useEffectEvent, useLayoutEffect, useRef, useState } from "react";
import { Chess } from "chess.js";
import { commandAttempt, readView, visibleRead } from "./api.js";
import {
  acknowledgeOpeningLeave, hasOpeningLeave, hasPendingOpeningAction, hasPendingOpeningLeave, isMove,
  resolveOpeningAction,
  resolveOpeningLeave, saveOpeningAction,
} from "./answer-journal.js";
import { ChessBoard, play, useBoardPlayback } from "./board.jsx";
import { ExerciseLayout } from "./exercise_layout.jsx";
import { ActionMenuButton } from "./floating_actions.jsx";
import { ExerciseFeedback, moveShapes } from "./exercise_feedback.jsx";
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
      (line.phase === "complete" && line.index + 1 !== line.prompts) ||
      (line.phase === "accepted" && line.index + 1 >= line.prompts) ||
      (prompt ? !roles.includes(line.role) : line.role !== null) ||
      !(line.assessment === null || Number.isSafeInteger(line.assessment) && line.assessment > 0) ||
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
    if (issued.phase !== "accepted" || line.phase !== "prompt" ||
        line.index !== issued.index + 1 || !sameBoard(view.fen, issued.fen)) throw invalid();
    return view;
  }
  if (!["play", "reveal", "replay"].includes(action.kind) || line.index !== issued.index ||
      !feedback || !sameBoard(feedback.before, issued.fen)) throw invalid();
  if (issued.phase === "correction") {
    if (action.kind !== "play" || action.movement !== issued.guide ||
        feedback.moves[0] !== issued.guide || !["accepted", "complete"].includes(line.phase)) throw invalid();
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

async function postOpeningAction(entry) {
  try {
    const body = await commandAttempt("study/opening-line", entry.intent);
    return openingReceipt(body, entry);
  } catch (error) {
    if (!terminal.includes(error.code)) throw error;
    return error.code === "stale_dataset" ? staleOpeningDataset : undefined;
  }
}

async function deliverOpeningLeave(entry, key) {
  const { intent } = entry;
  if (knownOpeningLeave(intent)) return await settleOpeningLeave(intent) ? null : settledOpeningLeave;
  // A journal cursor can outlive the entry it read during another mount.
  if (!resolvedOpeningActions.has(key) && !await hasPendingOpeningLeave(intent)) return settledOpeningLeave;
  return settleOpeningAction(entry, key, false);
}

async function settleOpeningAction(entry, key, recovering) {
  const { intent } = entry;
  if (!resolvedOpeningActions.has(key)) {
    // Recovery may have read an entry while another mount was settling it.
    if (recovering && !await hasPendingOpeningAction(intent)) return undefined;
    resolvedOpeningActions.set(key, await postOpeningAction(entry));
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
    throw new Error("Tempo received the opening response. Retry to finish saving it.", { cause });
  }
  resolvedOpeningActions.delete(key);
  return view;
}

export async function deliverOpeningAction(entry, recovering = false, onStaleDataset) {
  const { dataset, run, revision, action } = entry.intent;
  const key = JSON.stringify([dataset, run, revision, action.kind, action.movement ?? ""]);
  let delivery = openingDeliveries.get(key);
  if (!delivery) {
    const operation = action.kind === "leave" ? deliverOpeningLeave(entry, key)
      : settleOpeningAction(entry, key, recovering);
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
    index, phase, prompts, role, guide, fen: card.fen, repertoireNudge: card.opening.repertoire_nudge,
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
  const [played, ring] = moveShapes(movement, "red");
  const guide = guideShapes[0];
  if (guide?.orig === played.orig && guide.dest === played.dest) {
    // Alternative promotions share the entire path. The wider prepared
    // arrow outlines the historical move, including its arrowhead.
    return [{ ...guide, modifiers: { lineWidth: 14 } },
      { ...played, modifiers: { lineWidth: 6 } }, ring];
  }
  return [played, ring, ...guideShapes.filter(shape => shape.dest || shape.orig !== played.dest)];
}

const gameDay = new Intl.DateTimeFormat(undefined, { dateStyle: "long", timeZone: "UTC" });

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
        const { san } = play(new Chess(before), cue.movement);
        if (controller.signal.aborted) return;
        setResult({ query, before, movement: cue.movement, san, day: gameDay.format(date) });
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

function useOpeningLabel(dataset, run, overlay, issuedValue) {
  const issued = repertoireName(issuedValue);
  const [fallback, setFallback] = useState(null);
  useEffect(() => {
    if (issued) {
      setFallback(null);
      return;
    }
    if (overlay || fallback !== null) return;
    const query = new URLSearchParams({ dataset, run });
    return visibleRead(async signal => {
      try {
        const value = await readView("study/opening-label?" + query, signal);
        if (!signal.aborted) setFallback(repertoireName(value));
      } catch {
        // The issued board and color are sufficient to practise the line.
      }
    });
  }, [dataset, run, overlay, issued, fallback]);
  return issued || fallback;
}

export function OpeningLineBoard({
  card, heading, sounds, send, blocked, overlay, nextButton, playbackDelayMs, completionPauseMs, isHandoff, cardActions, children,
  pauseContinuation,
}) {
  const line = card.opening;
  const auto = useRef(null);
  const submittedCard = useRef(null);
  const feedback = line.feedback;
  const correction = line.phase === "correction";
  const changed = line.phase === "changed";
  const replay = ["replay", "show"].includes(line.role);
  const blind = line.phase === "prompt" && !replay && line.role !== "teach";
  const interactive = line.phase === "prompt" && !replay || correction;
  const { arrival } = line;
  const motion = useBoardPlayback({
    identity: `opening/${card.dataset}/${line.run}`, revision: line.revision,
    version: line.phase, source: card, fen: card.fen, instant: line.repertoire_nudge,
    playback: arrival ? { before: arrival.fen, moves: arrival.moves, reset: true }
      : feedback ? { before: feedback.before, moves: feedback.moves, reset: false } : null,
  }, {
    pauseMs: playbackDelayMs ?? openingPause.min, overlay, blocked,
    onStep: step => {
      if (step.move) sounds.play(moveCue(step.move, new Chess(step.fen),
        step.move.color === card.color[0] ? "move-self" : "move-opponent"));
    },
  });
  const { held, moving, animating } = motion;
  const label = useOpeningLabel(card.dataset, line.run, overlay, line.repertoire_label);
  const locked = held || blocked || moving || !interactive || motion.previewed;

  useLayoutEffect(() => {
    if (held) sounds.cancel();
  }, [held, sounds]);
  useEffect(() => {
    if ((line.phase !== "accepted" && !replay) || blocked || held || moving || pauseContinuation ||
        auto.current === line.revision) return;
    auto.current = line.revision;
    send({ kind: replay ? "replay" : "advance" });
  }, [line, replay, held, blocked, moving, send, pauseContinuation]);

  const complete = line.phase === "complete";
  const completionReady = complete && !blocked && !held && !moving && !pauseContinuation;
  const leaveCompleted = useEffectEvent(revision => {
    if (!completionReady || document.hidden || line.revision !== revision || auto.current === revision) return;
    auto.current = revision;
    send({ kind: "leave" });
  });
  useLayoutEffect(() => {
    const { revision } = line;
    if (!completionReady || auto.current === revision) return;
    const timer = setTimeout(() => leaveCompleted(revision), completionPauseMs);
    return () => clearTimeout(timer);
  }, [completionReady, completionPauseMs, line.revision]);

  const settledFeedback = line.settled_feedback === true && (line.phase === "accepted" || correction || complete);
  const answeredPrefix = line.phase === "accepted" && settledFeedback;
  const feedbackAvailable = !blocked && !held && !moving && !motion.previewed;
  const departure = useGameDeparture(card, feedbackAvailable &&
    (correction || line.role === "teach" || answeredPrefix || complete));

  const acceptMove = movement => {
    if (locked || submittedCard.current === card || (correction && movement !== line.guide) ||
        !motion.preview(movement)) return;
    submittedCard.current = card;
    send({ kind: "play", movement, repertoire_retry: true });
  };
  const shown = line.guide ?? feedback?.shown;
  const directed = line.role === "teach" || correction;
  const instruction = moving || replay ? "Playing the line" : line.role === "teach"
    ? `Play ${play(new Chess(card.fen), shown).san}`
    : line.phase === "prompt" ? "Your move" : null;
  const drawDeparture = departure && !moving && sameBoard(motion.fen, feedback?.before ?? card.fen);
  const guideShapes = shown && !moving && directed
    ? moveShapes(shown, line.role === "teach" ? "yellow" : "green") : [];
  const shapes = drawDeparture ? departureShapes(guideShapes, departure.movement) : guideShapes;
  const visibleResult = feedbackAvailable && settledFeedback;
  const annotations = useMoveGlyphs("opening", card.dataset, line.run, line.revision, visibleResult);
  const { key, ...boardProps } = motion.boardProps;
  const displayedAnswer = visibleResult && feedback?.moves.length === 1
    ? play(new Chess(feedback.before), feedback.moves[0]) : null;
  const badges = displayedAnswer?.after === motion.fen
    ? boardGlyphs([displayedAnswer.from, displayedAnswer.to], boardProps.game, annotations?.move) : null;
  const board = <ChessBoard key={key} {...boardProps} legal={correction ? [line.guide] : card.legal} orientation={card.color}
    locked={locked} badges={badges}
    shapes={shapes}
    onRejectedMove={() => sounds.play("illegal")} onMove={!locked ? acceptMove : undefined} />;
  const leaveProps = {
    disabled: blocked || held || animating || motion.queued,
    onClick: () => send({ kind: "leave" }),
  };
  const leave = changed
    ? <button ref={nextButton} aria-keyshortcuts="Space" {...leaveProps}>Next card</button>
    : <ActionMenuButton group="exercise" {...leaveProps}>Leave line</ActionMenuButton>;
  const context = <div className="opening-board-heading">
    <h2 className="opening-repertoire-heading">{label || "Opening line"}</h2>
    <span className="study-side">Play as {card.color === "black" ? "Black" : "White"}</span>
  </div>;
  return <ExerciseLayout label="Study" top={heading} detailIdentity={line.run} context={context} board={board}
    boardNote={<details className="opening-game-help">
      <summary>Looking for a game miss?</summary>
      <p>Follow the Study prompts. At a matching position, Study can show the date and move from your game once the repertoire answer is visible.</p>
    </details>}>
    <div className="study-action">
      {isHandoff && !changed && !correction && !complete && (line.revision === 0 || replay || moving) &&
        <p className="study-action-state" role="status">Next opening move</p>}
      {line.repertoire_nudge && !moving &&
        <p className="study-action-state" role="status">{label ? `Try the move for ${label}.` : "Try the move for this repertoire."}</p>}
      {!changed && !correction && instruction && <h3 className="opening-instruction" role={moving || replay ? "status" : undefined}>{instruction}</h3>}
      {children}
      {visibleResult && annotations?.played.length > 0 &&
        <p className="feedback">Played in Study <MoveGlyphs glyphs={annotations.played} /></p>}
      {!badges && visibleResult && annotations?.move.length > 0 &&
        <p className="feedback">Repertoire move <MoveGlyphs glyphs={annotations.move} /></p>}
      {!changed && cardActions?.(locked && (moving || held || blocked))}
      {["accepted", "complete"].includes(line.phase) && feedback?.rating === "Good" &&
        <ExerciseFeedback fen={feedback.before} answers={[feedback.moves[0]]} rating={feedback.rating} />}
      {correction && <>
        <strong className="study-action-state" role="status">
          {feedback.rating === "Again" ? "Marked for review" : feedback.rating ?? (feedback.correct ? "Accepted reply" : "Try this move")}
        </strong>
        <h3>Your repertoire move is {play(new Chess(card.fen), shown).san}.</h3>
        <div className="controls">
          <button className="primary" disabled={locked} ref={nextButton} aria-keyshortcuts="Space"
            onClick={() => acceptMove(shown)}>Play shown move</button>
          {leave}
        </div>
      </>}
      {departure && <p className="opening-game-move">
        You played <strong>{departure.san}</strong> here in your {departure.day} game.
      </p>}
      {!complete && !correction && <>
        {blind && <p>Reveal shows the saved move and marks this move for review.</p>}
        {changed && <p role="status">Opening work changed. Continue to the next card.</p>}
        <div className="controls">
          {blind && <ActionMenuButton group="exercise" icon="reveal" disabled={locked}
            onClick={() => send({ kind: "reveal" })}>Reveal answer</ActionMenuButton>}
          {leave}
        </div>
      </>}
    </div>
  </ExerciseLayout>;
}
