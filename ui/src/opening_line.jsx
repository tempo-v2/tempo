import React, { useEffect, useEffectEvent, useLayoutEffect, useRef, useState } from "react";
import { Chess } from "chess.js";
import { api, readView } from "./api.js";
import {
  acknowledgeOpeningLeave, hasOpeningLeave, hasPendingOpeningLeave, isMove, nextOpeningAction, resolveOpeningAction,
  resolveOpeningLeave, saveOpeningAction,
} from "./answer-journal.js";
import { ChessBoard, play } from "./board.jsx";
import { ExerciseLayout } from "./exercise_layout.jsx";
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
const openingLeaveDeliveries = new Map();
export const settledOpeningLeave = Symbol("settled opening Leave");

const leaveIdentity = ({ dataset, run, revision }) => JSON.stringify([dataset, run, revision]);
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
    if (prompt && (feedback !== null || line.assessment !== null || board.turn() !== body.color[0])) throw invalid();
    const playable = new Set(board.moves({ verbose: true }).map(move => move.lan));
    if (guided && !playable.has(line.guide)) throw invalid();
    if (prompt && !automatic || correction) {
      if (!body.legal.length || body.legal.length !== playable.size ||
          new Set(body.legal).size !== playable.size || body.legal.some(move => !playable.has(move))) throw invalid();
    } else if (body.legal.length) throw invalid();
    if (!prompt) {
      if (!feedback && !(line.phase === "changed" && line.assessment === null)) throw invalid();
      if (feedback) {
        if (typeof feedback.before !== "string" || !feedback.before ||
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
  const sameBoard = (a, b) => new Chess(a).fen() === new Chess(b).fen();
  if (line.run !== run || line.revision !== revision + 1 || line.prompts !== issued.prompts) throw invalid();
  if (line.phase === "changed") {
    if (line.index !== issued.index || feedback || !sameBoard(view.fen, issued.fen)) throw invalid();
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
  const { intent } = entry;
  let view;
  try {
    const body = await api("study/opening-line", intent, undefined, { requireJson: true });
    view = openingReceipt(body, entry);
  } catch (error) {
    if (!terminal.includes(error.code)) throw error;
  }
  if (view === null) return await settleOpeningLeave(intent) ? null : settledOpeningLeave;
  void resolveOpeningAction(intent).catch(() => {});
  return view;
}

async function deliverOpeningLeave(entry) {
  const { intent } = entry;
  if (knownOpeningLeave(intent)) return await settleOpeningLeave(intent) ? null : settledOpeningLeave;
  // A journal cursor can outlive the entry it read during another mount.
  if (!await hasPendingOpeningLeave(intent)) return settledOpeningLeave;
  return postOpeningAction(entry);
}

function deliverOpeningAction(entry) {
  if (entry.intent.action?.kind !== "leave") return postOpeningAction(entry);
  const key = leaveIdentity(entry.intent);
  let delivery = openingLeaveDeliveries.get(key);
  if (!delivery) {
    delivery = deliverOpeningLeave(entry).finally(() => {
      if (openingLeaveDeliveries.get(key) === delivery) openingLeaveDeliveries.delete(key);
    });
    openingLeaveDeliveries.set(key, delivery);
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
    const result = await deliverOpeningAction(entry);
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

function arraysEqual(a, b) {
  return a?.length === b?.length && a.every((value, index) => value === b[index]);
}

const roleLabels = {
  scheduled: "Scheduled review",
  recall: "Recall · a miss schedules a review",
  show: "Following the moves before this review",
  replay: "Reviewing the moves already covered today",
};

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
  card, heading, sounds, send, blocked, overlay, nextButton, playbackDelayMs, completionPauseMs, children,
}) {
  const line = card.opening;
  const [promotionTarget, setPromotionTarget] = useState(null);
  const [staged, setStaged] = useState(null);
  const [animation, setAnimation] = useState(null);
  const [arrived, setArrived] = useState(false);
  const [visible, setVisible] = useState(!document.hidden);
  const [lastRoleLabel, setLastRoleLabel] = useState(null);
  const previous = useRef(line);
  const auto = useRef(null);
  const submittedRevision = useRef(null);
  const pendingAnimation = useRef(null);
  const lastMove = useRef(null);
  const feedback = line.feedback;
  const displayedAnimation = animation?.revision === line.revision ? animation : null;
  const submitted = staged?.revision === line.revision ? staged : null;
  const held = !visible || overlay;
  const arrival = !arrived && line.arrival;
  const correction = line.phase === "correction";
  const replay = ["replay", "show"].includes(line.role);
  const interactive = line.phase === "prompt" && !replay || correction;
  const locked = held || blocked || Boolean(arrival) || !interactive || Boolean(submitted);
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
    if (!arrival || held || blocked) return;
    const timer = setTimeout(() => {
      if (document.hidden) return;
      const board = new Chess(arrival.fen);
      const movement = play(board, arrival.moves[0]);
      lastMove.current = [movement.from, movement.to];
      sounds.play(moveCue(movement, board, "move-opponent"));
      setArrived(true);
    }, playbackDelay);
    return () => clearTimeout(timer);
  }, [arrival, held, blocked, playbackDelay, sounds]);

  useLayoutEffect(() => {
    const prior = previous.current;
    previous.current = line;
    if (!feedback?.moves.length || arraysEqual(prior.feedback?.moves ?? [], feedback.moves)) return;
    if (["replay", "show"].includes(prior.role)) {
      pendingAnimation.current = line.revision;
      setAnimation({ revision: line.revision, fen: feedback.before,
        own: feedback.moves[0], opponent: feedback.moves[1] });
      return;
    }
    const board = new Chess(feedback.before);
    const own = play(board, feedback.moves[0]);
    lastMove.current = [own.from, own.to];
    if (prior.phase === "correction" && !held) sounds.play(moveCue(own, board));
    if (feedback.moves.length === 2) {
      // Passive effects for this render may run before React displays the
      // animation state set here. Hold continuation synchronously.
      pendingAnimation.current = line.revision;
      setAnimation({ revision: line.revision, fen: board.fen(), opponent: feedback.moves[1] });
    }
  }, [line, feedback, held, sounds]);
  useLayoutEffect(() => {
    if (!displayedAnimation || held) return;
    const timer = setTimeout(() => {
      if (document.hidden) return;
      const board = new Chess(displayedAnimation.fen);
      const move = play(board, displayedAnimation.own ?? displayedAnimation.opponent);
      lastMove.current = [move.from, move.to];
      sounds.play(moveCue(move, board, displayedAnimation.own ? undefined : "move-opponent"));
      if (displayedAnimation.own && displayedAnimation.opponent) {
        setAnimation({ revision: line.revision, fen: board.fen(), opponent: displayedAnimation.opponent });
      } else {
        pendingAnimation.current = null;
        setAnimation(null);
      }
    }, playbackDelay);
    return () => clearTimeout(timer);
  }, [displayedAnimation, held, line.revision, playbackDelay, sounds]);

  useEffect(() => {
    if ((line.phase !== "accepted" && !replay) || blocked || held || arrival || displayedAnimation ||
        pendingAnimation.current === line.revision || auto.current === line.revision) return;
    auto.current = line.revision;
    send({ kind: replay ? "replay" : "advance" });
  }, [line, replay, arrival, held, blocked, displayedAnimation, send]);

  const complete = line.phase === "complete";
  const completionReady = complete && !blocked && !held && !displayedAnimation;
  const leaveCompleted = useEffectEvent(revision => {
    if (!completionReady || document.hidden || line.revision !== revision ||
        pendingAnimation.current === revision || auto.current === revision) return;
    auto.current = revision;
    send({ kind: "leave" });
  });
  useLayoutEffect(() => {
    const { revision } = line;
    if (!completionReady || pendingAnimation.current === revision || auto.current === revision) return;
    const timer = setTimeout(() => leaveCompleted(revision), completionPauseMs);
    return () => clearTimeout(timer);
  }, [completionReady, completionPauseMs, line.revision]);

  const game = new Chess(arrival?.fen ?? displayedAnimation?.fen ?? card.fen);
  if (submitted) play(game, submitted.movement);
  const acceptMove = movement => {
    if (locked || submittedRevision.current === line.revision || (correction && movement !== line.guide)) return;
    submittedRevision.current = line.revision;
    const after = new Chess(card.fen);
    sounds.play(moveCue(play(after, movement), after));
    setStaged({ revision: line.revision, movement });
    send({ kind: "play", movement });
  };
  const shown = line.guide ?? feedback?.shown;
  const directed = line.role === "teach" || line.phase === "correction";
  const roleLabel = line.role === "teach" ? "Guided move" : roleLabels[line.role];
  const instruction = line.phase === "correction" ? null : directed
    ? `Play ${play(new Chess(card.fen), shown).san}`
    : roleLabel;
  useLayoutEffect(() => {
    if (line.phase === "prompt" || line.phase === "correction") setLastRoleLabel(roleLabel);
  }, [line.phase, roleLabel]);
  const departure = useGameDeparture(card, !held && !arrival && !submitted &&
    (directed || line.phase === "accepted" || line.phase === "complete"));
  const drawDeparture = departure && !displayedAnimation && game.fen() === new Chess(feedback?.before ?? card.fen).fen();
  const guideShapes = shown && !arrival && (line.phase === "correction" || line.role === "teach")
    ? moveShapes(shown, line.role === "teach" ? "yellow" : "green") : [];
  const shapes = drawDeparture
    ? [...moveShapes(departure.movement, "red"), ...guideShapes.filter(shape =>
      shape.dest || shape.orig !== departure.movement.slice(2, 4))]
    : guideShapes;
  const board = <ChessBoard game={game} legal={correction ? [line.guide] : card.legal} orientation={card.color}
    identity={`opening/${card.dataset}/${line.run}`} locked={locked}
    lastMove={submitted ? [submitted.movement.slice(0, 2), submitted.movement.slice(2, 4)] : lastMove.current}
    promotionTarget={promotionTarget} shapes={shapes}
    onRejectedMove={() => sounds.play("illegal")} onMove={!locked ? acceptMove : undefined} />;
  const changed = line.phase === "changed";
  const leave = <button ref={changed ? nextButton : undefined} aria-keyshortcuts={changed ? "Space" : undefined}
    disabled={blocked || held || Boolean(displayedAnimation)}
    onClick={() => send({ kind: "leave" })}>{changed ? "Next card" : "Leave line"}</button>;
  return <ExerciseLayout label="Study" board={board}>
    {heading}
    <h2>Opening line</h2>
    {!changed && <p className="opening-instruction">
      {arrival ? null : instruction ?? (line.phase === "accepted" ? lastRoleLabel : null)}
    </p>}
    <div ref={setPromotionTarget} />
    {children}
    {["accepted", "complete"].includes(line.phase) && feedback?.rating === "Good" &&
      <ExerciseFeedback fen={feedback.before} answers={[feedback.moves[0]]} rating={feedback.rating} />}
    {!complete && (line.phase === "correction"
      ? <ExerciseFeedback fen={card.fen} answers={[shown]} guide
        rating={feedback.rating ?? (feedback.correct ? "Accepted reply" : "Try this move")}>
        {feedback.correct && <span>Play the saved move to continue.</span>}
        <button ref={nextButton} aria-keyshortcuts="Space" disabled={locked}
          onClick={() => acceptMove(shown)}>
          Play shown move
        </button>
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
