import React, { useCallback, useContext, useEffect, useEffectEvent, useLayoutEffect, useRef, useState } from "react";
import { Chess } from "chess.js";
import { api, readView } from "./api.js";
import {
  acknowledgeOpeningLeave, hasOpeningLeave, hasPendingOpeningAction, hasPendingOpeningLeave, isMove,
  nextOpeningAction, resolveOpeningAction,
  resolveOpeningLeave, saveOpeningAction,
} from "./answer-journal.js";
import { ChessBoard, play } from "./board.jsx";
import { ExerciseLayout } from "./exercise_layout.jsx";
import { ExerciseFeedback, moveShapes } from "./exercise_feedback.jsx";
import { openingPause } from "./opening_playback.js";
import { PieceGlideContext } from "./piece_glide.js";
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
  return typeof line.repertoire_label === "string"
    ? body : { ...body, opening: { ...line, repertoire_label: undefined } };
}

function openingReceipt(body, { version, intent, issued }) {
  const invalid = () => new Error("The opening exercise receipt was incomplete. Retry.");
  const { dataset, run, revision, action } = intent;
  if (body?.dataset !== dataset || body.run !== run || body.revision !== revision ||
      body.action?.kind !== action.kind || body.action.movement !== action.movement ||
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
    const body = await api("study/opening-line", entry.intent, undefined, { requireJson: true });
    return openingReceipt(body, entry);
  } catch (error) {
    if (!terminal.includes(error.code)) throw error;
    return undefined;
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
  // Historical receipts settle before refreshing Current. Failed Current
  // reads retry independently of the delivered command.
  return view?.opening.repertoire_label?.trim() ? view : undefined;
}

function deliverOpeningAction(entry, recovering = false) {
  const { dataset, run, revision, action } = entry.intent;
  const key = JSON.stringify([dataset, run, revision, action.kind, action.movement ?? ""]);
  let delivery = openingDeliveries.get(key);
  if (!delivery) {
    const operation = action.kind === "leave" ? deliverOpeningLeave(entry, key) : settleOpeningAction(entry, key, recovering);
    delivery = operation.finally(() => openingDeliveries.delete(key));
    openingDeliveries.set(key, delivery);
  }
  return delivery;
}

export async function recoverOpeningLeaveAcknowledgements() {
  const hadAcceptedLeave = acceptedOpeningLeaves.size > 0;
  for (const { intent } of acceptedOpeningLeaves.values()) await settleOpeningLeave(intent);
  return hadAcceptedLeave;
}

export async function recoverOpeningActions() {
  let handledLeave = false;
  let entry;
  while ((entry = await nextOpeningAction(entry))) {
    const result = await deliverOpeningAction(entry, true);
    if (result === null || result === settledOpeningLeave) handledLeave = true;
  }
  return handledLeave;
}

export function openingActionDelivery(intent, card) {
  const { index, phase, prompts, role, guide } = card.opening;
  const entry = { version: 2, intent, issued: {
    index, phase, prompts, role, guide, fen: card.fen,
  } };
  let saved = false;
  return async () => {
    if (!saved) {
      const status = await saveOpeningAction(entry);
      if (status === "settled") return settledOpeningLeave;
      if (status === "handoff") return null;
      saved = true;
    }
    return deliverOpeningAction(entry);
  };
}

function playbackSteps(fen, moves, color) {
  const game = new Chess(fen);
  return moves.map(uci => {
    const move = play(game, uci);
    return {
      fen: game.fen(), lastMove: [move.from, move.to],
      cue: moveCue(move, game, move.color === color[0] ? "move-self" : "move-opponent"),
    };
  });
}

function presentation(card, previous) {
  const { revision, phase, arrival, feedback } = card.opening;
  const viewFen = card.fen;
  if (!previous) {
    return {
      revision, phase, viewFen, fen: arrival?.fen ?? viewFen, lastMove: null, motionDuration: null,
      steps: arrival ? playbackSteps(arrival.fen, arrival.moves, card.color) : [],
    };
  }
  // Only contiguous feedback that starts at the board's position (or whose
  // first move is already staged locally) gets playback and sound.
  const successor = revision === previous.revision + 1;
  const steps = successor && feedback?.moves.length ? playbackSteps(feedback.before, feedback.moves, card.color) : [];
  if (steps.length) {
    if (sameBoard(steps[0].fen, previous.fen)) steps.shift();
    else if (!sameBoard(feedback.before, previous.fen)) steps.length = 0;
  }
  if (!steps.length && !sameBoard(previous.fen, viewFen)) {
    // Reconcile any other authoritative position silently before the
    // mounted board can accept input or continue.
    steps.push({ fen: viewFen, lastMove: null });
  }
  return { ...previous, revision, phase, viewFen, steps, submitted: null };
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
        setResult({ query, before, movement: cue.movement,
          note: `On ${gameDay.format(date)}, you played ${san} here.` });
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

export function OpeningLineBoard({
  card, heading, sounds, send, refresh, blocked, overlay, nextButton, playbackDelayMs, completionPauseMs, children,
}) {
  const line = card.opening;
  const label = line.repertoire_label?.trim();
  const [lastVerifiedLabel, setLastVerifiedLabel] = useState(label);
  const [promotionTarget, setPromotionTarget] = useState(null);
  const [cursor, setCursor] = useState(() => presentation(card));
  const pieceGlideMs = useContext(PieceGlideContext);
  const [visible, setVisible] = useState(!document.hidden);
  const auto = useRef(null);
  const replayResultRevision = useRef(null);
  const submittedCard = useRef(null);
  const openingHeader = useRef(null);
  const openingBoardRegion = useRef(null);
  const alignOpeningBoard = useCallback(() => {
    const boardRegion = openingBoardRegion.current;
    if (!boardRegion) return;
    const height = window.visualViewport?.height ?? window.innerHeight;
    const target = boardRegion.getBoundingClientRect().height <= height ? boardRegion : openingHeader.current;
    target?.scrollIntoView({ block: "nearest" });
  }, []);
  const feedback = line.feedback;
  const held = !visible || overlay;
  const animating = cursor.motionDuration !== null;
  // The renderer captures the duration when the movement starts. Keep its
  // input and the settlement timer aligned when settings change mid-move.
  const motionDuration = cursor.motionDuration ?? pieceGlideMs;
  const moving = animating || cursor.steps.length > 0;
  const correction = line.phase === "correction";
  const changed = line.phase === "changed";
  // Changed has no feedback, so a queued step can only restore the board.
  const canStage = Boolean(label) || changed;
  const replay = ["replay", "show"].includes(line.role);
  const interactive = line.phase === "prompt" && !replay || correction;
  // Study keys this board by dataset and run. Keep the verified heading for
  // that run while a label read fails. Only the current label unlocks play.
  if (label && label !== lastVerifiedLabel) setLastVerifiedLabel(label);
  const headingLabel = label || lastVerifiedLabel;
  const locked = held || blocked || moving || !interactive || !label || Boolean(cursor.submitted);
  const playbackDelay = playbackDelayMs ?? openingPause.min;

  useEffect(() => {
    const update = () => setVisible(!document.hidden);
    document.addEventListener("visibilitychange", update);
    return () => document.removeEventListener("visibilitychange", update);
  }, []);
  useLayoutEffect(() => {
    if (held) sounds.cancel();
  }, [held, sounds]);
  useLayoutEffect(() => {
    const boardRegion = openingBoardRegion.current;
    if (locked || !boardRegion || document.hidden) return;
    alignOpeningBoard();
    // The board can set its initial size after the ready view has committed.
    const observer = new ResizeObserver(() => {
      if (!document.hidden) alignOpeningBoard();
    });
    observer.observe(boardRegion);
    return () => observer.disconnect();
  }, [alignOpeningBoard, locked, line.revision]);

  useLayoutEffect(() => {
    if (held || (!animating && (!canStage || !cursor.steps.length || blocked))) return;
    let timer;
    let frame;
    if (animating) {
      // The board applies the FEN in a child layout effect. Allow a frame
      // for the renderer before timing the full movement window.
      frame = requestAnimationFrame(() => {
        timer = setTimeout(() => {
          frame = requestAnimationFrame(() => setCursor({ ...cursor, motionDuration: null }));
        }, motionDuration);
      });
    } else {
      timer = setTimeout(() => {
        if (document.hidden) return;
        alignOpeningBoard();
        const [step, ...steps] = cursor.steps;
        if (step.cue) sounds.play(step.cue);
        setCursor({ ...cursor, ...step, steps, motionDuration });
      }, playbackDelay);
    }
    return () => { cancelAnimationFrame(frame); clearTimeout(timer); };
  }, [alignOpeningBoard, cursor, animating, motionDuration, held, canStage, blocked, playbackDelay, sounds]);

  useEffect(() => {
    if ((line.phase !== "accepted" && !replay) || !label || blocked || held || moving ||
        auto.current === line.revision) return;
    auto.current = line.revision;
    if (replay) replayResultRevision.current = line.revision + 1;
    send({ kind: replay ? "replay" : "advance" });
  }, [line, replay, label, held, blocked, moving, send]);

  const complete = line.phase === "complete";
  const completionReady = complete && !blocked && !held && !moving;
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

  const answeredPrefix = line.phase === "accepted" && line.revision !== replayResultRevision.current;
  const departure = useGameDeparture(card, !held && !moving && !cursor.submitted &&
    (correction || line.role === "teach" || answeredPrefix || complete));

  // React restarts this render before committing its children. Board never
  // receives the receipt's final FEN ahead of the presentation cursor.
  if (cursor.revision !== line.revision || cursor.phase !== line.phase || cursor.viewFen !== card.fen ||
      (cursor.submitted && cursor.submitted !== card)) {
    setCursor(presentation(card, cursor));
    return null;
  }

  const game = new Chess(cursor.fen);
  const acceptMove = movement => {
    if (locked || submittedCard.current === card || (correction && movement !== line.guide)) return;
    submittedCard.current = card;
    alignOpeningBoard();
    const [step] = playbackSteps(card.fen, [movement], card.color);
    sounds.play(step.cue);
    setCursor({ ...cursor, ...step, motionDuration, submitted: card });
    send({ kind: "play", movement });
  };
  const shown = line.guide ?? feedback?.shown;
  const directed = line.role === "teach" || correction;
  const instruction = moving || replay ? "Playing the line" : line.role === "teach"
    ? `Play ${play(new Chess(card.fen), shown).san}`
    : line.phase === "prompt" ? "Your move" : null;
  const drawDeparture = departure && !moving && sameBoard(cursor.fen, feedback?.before ?? card.fen);
  const guideShapes = shown && !moving && directed
    ? moveShapes(shown, line.role === "teach" ? "yellow" : "green") : [];
  const shapes = drawDeparture ? departureShapes(guideShapes, departure.movement) : guideShapes;
  const board = <ChessBoard game={game} legal={correction ? [line.guide] : card.legal} orientation={card.color}
    identity={`opening/${card.dataset}/${line.run}`} locked={locked}
    animationDurationMs={motionDuration}
    lastMove={cursor.lastMove}
    promotionTarget={promotionTarget} shapes={shapes}
    onRejectedMove={() => sounds.play("illegal")} onMove={!locked ? acceptMove : undefined} />;
  const waitingForLabel = !label && !changed && (!complete || cursor.steps.length > 0);
  const leave = <button ref={changed ? nextButton : undefined} aria-keyshortcuts={changed ? "Space" : undefined}
    disabled={blocked || held || animating || Boolean(canStage && cursor.steps.length)}
    onClick={() => send({ kind: "leave" })}>{changed ? "Next card" : "Leave line"}</button>;
  const openingBoard = <div ref={openingBoardRegion}>
    <div className="opening-board-heading" ref={openingHeader}>
      <h2 className="opening-repertoire-heading">
        {headingLabel ? `${headingLabel} · ${card.color === "black" ? "Black" : "White"}` : "Opening line"}
      </h2>
      <button className="opening-correction-button" hidden={!correction} disabled={!correction || locked}
        ref={correction ? nextButton : undefined} aria-keyshortcuts={correction ? "Space" : undefined}
        onClick={() => acceptMove(shown)}>
        Play shown move
      </button>
    </div>
    {board}
  </div>;
  return <ExerciseLayout label="Study" board={openingBoard}>
    {heading}
    {waitingForLabel && <div role="status">
      Repertoire label unavailable. <button disabled={blocked || held} onClick={refresh}>Refresh exercise</button>
      {complete && leave}
    </div>}
    {!changed && label && instruction && <p className="opening-instruction">{instruction}</p>}
    <div ref={setPromotionTarget} />
    {children}
    {["accepted", "complete"].includes(line.phase) && feedback?.rating === "Good" &&
      <ExerciseFeedback fen={feedback.before} answers={[feedback.moves[0]]} rating={feedback.rating} />}
    {!complete && (line.phase === "correction"
      ? <ExerciseFeedback fen={card.fen} answers={[shown]} guide
        rating={feedback.rating ?? (feedback.correct ? "Accepted reply" : "Try this move")}>
        {feedback.correct && <span>Play the saved move to continue.</span>}
        {leave}
      </ExerciseFeedback>
      : <div className="controls">
      {line.phase === "prompt" && !replay && <>
        <button disabled={locked} onClick={() => send({ kind: "reveal" })}>Reveal answer</button>
      </>}
      {changed && <span role="status">Opening work changed. Return to Study to continue.</span>}
      {leave}
    </div>)}
    {departure && <p>{departure.note}</p>}
  </ExerciseLayout>;
}
