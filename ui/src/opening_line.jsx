import React, { useEffect, useEffectEvent, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Chess } from "chess.js";
import { api } from "./api.js";
import {
  acknowledgeOpeningLeave, hasOpeningLeave, hasPendingOpeningLeave, isMove, nextOpeningAction, resolveOpeningAction,
  resolveOpeningLeave, saveOpeningAction, validRepeat,
} from "./answer-journal.js";
import { ChessBoard, play } from "./board.jsx";
import { ExerciseLayout } from "./exercise_layout.jsx";
import { ExerciseFeedback, moveShapes } from "./exercise_feedback.jsx";
import { openingPlaybackDelay } from "./opening_playback.js";
import { moveCue } from "./sounds.js";
import { StudyMoveReview } from "./study_move_review.jsx";

const phases = ["prompt", "accepted", "correction", "complete", "changed"];
const roles = ["scheduled", "recall", "rehearsal", "teach", "replay"];
const terminal = ["stale_attempt", "stale_dataset", "answer_conflict", "illegal_move"];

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
  const rooted = line?.rooted === true;
  const fullRoute = line?.full_route === true;
  const replay = line?.role === "replay";
  const correction = rooted && line?.phase === "correction";
  const guided = correction || line?.role === "teach";
  if (body?.activity_mode !== "opening_line" || body.kind !== "opening" || body.result !== null ||
      body.lead_in !== undefined || typeof body.fen !== "string" || !body.fen || typeof body.dataset !== "string" || !body.dataset ||
      (dataset && body.dataset !== dataset) || !["white", "black"].includes(body.color) ||
      !Number.isSafeInteger(line?.run) || line.run < 1 || body.attempt !== line.run ||
      !Number.isSafeInteger(line.revision) || line.revision < 0 || !phases.includes(line.phase) ||
      !Number.isInteger(line.index) || line.index < 0 || !Number.isInteger(line.prompts) ||
      line.prompts <= line.index || line.prompts > (rooted ? 512 : 12) || typeof line.practice !== "boolean" ||
      (!rooted && (line.rooted !== undefined || replay || guided || line.arrival !== undefined)) ||
      (line.full_route !== undefined && (!fullRoute || !rooted || replay)) ||
      (guided ? !isMove(line.guide) : line.guide !== undefined) ||
      (line.phase === "complete" && line.index + 1 !== line.prompts) ||
      (line.phase === "accepted" && line.index + 1 >= line.prompts) ||
      !Number.isInteger(line.reviews_remaining) || line.reviews_remaining < 0 || line.reviews_remaining > 6 ||
      (["complete", "changed"].includes(line.phase) && line.reviews_remaining !== 0) ||
      (prompt && line.role === "scheduled" && line.reviews_remaining === 0) ||
      (line.practice && (line.reviews_remaining !== 0 || (prompt && line.role !== "rehearsal"))) ||
      (prompt ? !roles.includes(line.role) : line.role !== null) ||
      !(line.assessment === null || Number.isSafeInteger(line.assessment) && line.assessment > 0) ||
      !Array.isArray(body.legal) || !body.legal.every(isMove)) throw invalid();
  try {
    const board = new Chess(body.fen);
    const feedback = line.feedback;
    if (line.arrival !== undefined) {
      if (!prompt || (!fullRoute && line.index !== 0) || line.revision !== 0 || !isMove(line.arrival.movement)) throw invalid();
      const arrival = new Chess(line.arrival.fen);
      if (arrival.turn() === body.color[0]) throw invalid();
      play(arrival, line.arrival.movement);
      if (arrival.fen() !== board.fen()) throw invalid();
    }
    if (prompt && (feedback !== null || line.assessment !== null || board.turn() !== body.color[0])) throw invalid();
    if (prompt && !replay || correction) {
      const playable = new Set(board.moves({ verbose: true }).map(move => move.lan));
      if (!body.legal.length || body.legal.length !== playable.size ||
          new Set(body.legal).size !== playable.size || body.legal.some(move => !playable.has(move)) ||
          (guided && !playable.has(line.guide))) throw invalid();
    } else if (body.legal.length) throw invalid();
    if (!prompt) {
      if (!feedback && !(rooted && line.phase === "changed" && line.assessment === null)) throw invalid();
      if (feedback) {
        if (typeof feedback.before !== "string" || !feedback.before) throw invalid();
        const prior = new Chess(feedback.before);
        const returning = feedback.return_to_route === true;
        if (typeof feedback.correct !== "boolean" || !Array.isArray(feedback.moves) ||
            feedback.moves.length > 2 || !feedback.moves.every(isMove) ||
            !(feedback.rating === null || ["Good", "Again"].includes(feedback.rating)) ||
            (line.practice && feedback.rating !== null) ||
            (feedback.rating === "Good" && (!feedback.correct || feedback.repeat !== "None")) ||
            (feedback.rating === "Again" && feedback.correct) ||
            (feedback.correct && feedback.moves.length === 0) ||
            ((feedback.rating === null) !== (line.assessment === null)) ||
            (feedback.rating === null ? feedback.repeat !== null : !validRepeat(feedback.repeat)) ||
            !(feedback.review_move === null || (line.assessment !== null && isMove(feedback.review_move) &&
              feedback.review_move === (feedback.correct ? feedback.moves[0] : feedback.shown))) ||
            (feedback.correct ? feedback.shown !== null : !isMove(feedback.shown)) ||
            (feedback.return_to_route !== undefined && (!returning || !fullRoute || line.practice ||
              !correction || !feedback.correct || feedback.moves.length !== 1 || feedback.moves[0] === line.guide)) ||
            (line.phase === "correction" && !returning && (feedback.correct || feedback.moves.length ||
              (rooted && line.guide !== feedback.shown))) ||
            (line.phase !== "correction" && !feedback.moves.length) ||
            (line.phase === "accepted" && feedback.moves.length !== 2) ||
            (line.phase === "complete" && !fullRoute && feedback.moves.length !== 1) ||
            (!feedback.correct && feedback.moves.length && feedback.moves[0] !== feedback.shown)) throw invalid();
        if (feedback.shown) play(new Chess(feedback.before), feedback.shown);
        if (feedback.review_move) play(new Chess(feedback.before), feedback.review_move);
        if (returning) play(new Chess(feedback.before), feedback.moves[0]);
        else for (const movement of feedback.moves) play(prior, movement);
        if (prior.fen() !== board.fen()) throw invalid();
      }
    }
  } catch {
    throw invalid();
  }
  return body;
}

function openingReceipt(body, { intent, issued }, recovering) {
  const invalid = () => new Error("The opening exercise receipt was incomplete. Retry.");
  const { dataset, run, revision, action } = intent;
  if (body?.dataset !== dataset || body.run !== run || body.revision !== revision ||
      body.action?.kind !== action.kind || body.action.movement !== action.movement) throw invalid();
  if (action.kind === "leave") {
    if (body.view !== null) throw invalid();
    return null;
  }
  const view = decodeOpeningLine(body.view, dataset);
  const { opening: line } = view;
  const feedback = line.feedback;
  // A predecessor tab can journal a command against a newly issued full route.
  const modeMatches = recovering && issued.full_route === undefined ||
    (line.full_route === true) === issued.full_route;
  if (action.kind === "repeat" && line.run !== run) {
    if (line.phase !== "prompt" || !line.practice || line.revision !== 0 || line.index !== 0 ||
        line.prompts !== issued.prompts || line.rooted !== issued.rooted || !modeMatches) throw invalid();
    return view;
  }
  if (line.run !== run || line.revision !== revision + 1 || line.practice !== issued.practice ||
      line.rooted !== issued.rooted || !modeMatches) throw invalid();
  const correcting = issued.phase === "correction" && action.kind === "play";
  const answering = !correcting && (action.kind === "play" || action.kind === "reveal");
  const settled = answering && issued.role === "scheduled" ? 1 : 0;
  const refilled = issued.rooted && action.kind === "advance" && issued.reviews_remaining === 0 &&
    line.phase === "prompt" && line.role === "scheduled";
  if (!refilled && line.reviews_remaining > issued.reviews_remaining - settled) throw invalid();
  if (answering && line.phase === "changed" && issued.rooted &&
      ["recall", "rehearsal"].includes(issued.role)) {
    if (line.index !== issued.index || line.prompts !== issued.prompts || feedback ||
        view.fen !== issued.fen) throw invalid();
    return view;
  }
  if (answering) {
    if (line.index !== issued.index || !feedback ||
        new Chess(feedback.before).fen() !== new Chess(issued.fen).fen() ||
        (action.kind === "reveal" && feedback.correct) ||
        (feedback.correct && feedback.moves[0] !== action.movement)) throw invalid();
    const expected = ["scheduled", "teach"].includes(issued.role) ? (feedback.correct ? "Good" : "Again")
      : issued.role === "recall" && !feedback.correct ? "Again" : null;
    if (feedback.rating !== expected ||
        (feedback.correct && !feedback.return_to_route
          ? !["accepted", "complete"].includes(line.phase) : line.phase !== "correction") ||
        (line.prompts !== issued.prompts &&
          (line.phase !== "complete" || (line.full_route && !line.practice)))) throw invalid();
  }
  if (action.kind === "advance" || correcting) {
    const advanced = issued.phase === "accepted"
      ? (line.phase === "prompt" && line.index === issued.index + 1) ||
        (line.phase === "changed" && line.index === issued.index)
      : ["accepted", "complete"].includes(line.phase) && line.index === issued.index;
    if (!advanced || line.prompts !== issued.prompts) throw invalid();
    const sameBoard = (a, b) => new Chess(a).fen() === new Chess(b).fen();
    if (issued.phase === "accepted") {
      if (!sameBoard(view.fen, issued.fen)) throw invalid();
    } else if (correcting && issued.feedback.return_to_route) {
      if (!feedback?.correct || feedback.return_to_route || !sameBoard(feedback.before, issued.fen) ||
          action.movement !== issued.guide || feedback.moves[0] !== issued.guide ||
          feedback.rating !== null || line.assessment !== null) throw invalid();
    } else if (!feedback || !sameBoard(feedback.before, issued.fen) || feedback.correct ||
        (correcting && action.movement !== issued.feedback.shown) ||
        feedback.moves[0] !== issued.feedback.shown || feedback.rating !== issued.feedback.rating ||
        JSON.stringify(feedback.repeat) !== JSON.stringify(issued.feedback.repeat) ||
        line.assessment !== issued.assessment) throw invalid();
  }
  if (action.kind === "replay") {
    if (!issued.rooted || issued.role !== "replay" || line.index !== issued.index ||
        line.prompts !== issued.prompts || !["accepted", "complete", "changed"].includes(line.phase) ||
        (line.phase !== "changed" && (!feedback?.correct || feedback.rating !== null ||
          new Chess(feedback.before).fen() !== new Chess(issued.fen).fen())) ||
        (line.phase === "changed" && (feedback || view.fen !== issued.fen))) throw invalid();
  }
  if (action.kind === "repeat" && (line.phase !== "changed" || line.index !== issued.index)) throw invalid();
  return view;
}

async function postOpeningAction(entry, recovering = false) {
  const { intent } = entry;
  let view;
  try {
    const body = await api("study/opening-line", intent, undefined, { requireJson: true });
    view = openingReceipt(body, entry, recovering);
  } catch (error) {
    if (intent.action.kind === "advance" && error.code === "study_preparing") {
      error.openingAdvance = intent;
    }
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

function deliverOpeningAction(entry, recovering = false) {
  if (entry.intent.action?.kind !== "leave") return postOpeningAction(entry, recovering);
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
    const result = await deliverOpeningAction(entry, true);
    if (result === null || result === settledOpeningLeave) handledLeave = true;
  }
  return handledLeave;
}

export function openingActionDelivery(intent, card) {
  const { index, phase, prompts, practice, role, feedback, assessment, reviews_remaining, rooted, full_route, guide } = card.opening;
  const entry = { intent, issued: {
    index, phase, prompts, practice, role, feedback, assessment, reviews_remaining, rooted, full_route: full_route === true, guide, fen: card.fen,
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
  rehearsal: "Practice · ungraded",
  replay: "Reviewing the moves already covered today",
};

export function OpeningLineBoard({
  card, heading, sounds, send, blocked, preparing, overlay, nextButton, playbackSpeed, completionPauseMs, canEdit, saveEdit, children,
}) {
  const line = card.opening;
  const [promotionTarget, setPromotionTarget] = useState(null);
  const [staged, setStaged] = useState(null);
  const [animation, setAnimation] = useState(null);
  const [arrived, setArrived] = useState(false);
  const [visible, setVisible] = useState(!document.hidden);
  const [marked, setMarked] = useState(null);
  const [reviewMark, setReviewMark] = useState(null);
  const [editing, setEditing] = useState(null);
  const [editPosition, setEditPosition] = useState(null);
  const [lastRoleLabel, setLastRoleLabel] = useState(null);
  const previous = useRef(line);
  const auto = useRef(null);
  const openedReview = useRef(null);
  const submittedRevision = useRef(null);
  const pendingAnimation = useRef(null);
  const lastMove = useRef(null);
  const feedback = line.feedback;
  const displayedAnimation = animation?.revision === line.revision ? animation : null;
  const submitted = staged?.revision === line.revision ? staged : null;
  const held = !visible || overlay || Boolean(editing);
  const arrival = !arrived && line.arrival;
  const correction = line.rooted && line.phase === "correction";
  const replay = line.role === "replay";
  const interactive = line.phase === "prompt" && !replay || correction;
  const locked = held || blocked || Boolean(arrival) || !interactive || Boolean(submitted);
  const playbackDelay = openingPlaybackDelay(playbackSpeed, 100);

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
      const movement = play(board, arrival.movement);
      lastMove.current = [movement.from, movement.to];
      sounds.play(moveCue(movement, board, "move-opponent"));
      setArrived(true);
    }, playbackDelay);
    return () => clearTimeout(timer);
  }, [arrival, held, blocked, playbackDelay, sounds]);

  useLayoutEffect(() => {
    const prior = previous.current;
    previous.current = line;
    if (feedback?.return_to_route) {
      lastMove.current = null;
      return;
    }
    if (!feedback?.moves.length || arraysEqual(prior.feedback?.moves ?? [], feedback.moves)) return;
    if (prior.role === "replay") {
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

  const assessment = useMemo(() => feedback?.review_move && canEdit ? {
    dataset: card.dataset,
    color: card.color,
    attempt: line.assessment,
    fen: feedback.before,
    legal: new Chess(feedback.before).moves({ verbose: true }).map(move => move.lan),
    result: { answers: [feedback.review_move] },
  } : null, [feedback, card.dataset, card.color, line.assessment, canEdit]);

  const markResolved = marked === line.index && line.phase !== "prompt";
  useEffect(() => {
    if (!markResolved) return;
    setMarked(null);
    setReviewMark({ assessment });
  }, [markResolved, assessment]);

  useEffect(() => {
    if ((line.phase !== "accepted" && !replay) || blocked || held || arrival || displayedAnimation ||
        pendingAnimation.current === line.revision || auto.current === line.revision) return;
    auto.current = line.revision;
    send({ kind: replay ? "replay" : "advance" });
  }, [line, replay, arrival, held, blocked, displayedAnimation, send]);

  const complete = line.phase === "complete";
  const reviewRequested = canEdit && (markResolved || reviewMark !== null);
  const finalReview = markResolved ? assessment : reviewMark?.assessment;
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
    if (reviewRequested && openedReview.current !== revision) {
      openedReview.current = revision;
      setEditing({ assessment: finalReview });
      return;
    }
    const timer = setTimeout(() => leaveCompleted(revision), completionPauseMs);
    return () => clearTimeout(timer);
  }, [completionReady, completionPauseMs, line.revision, reviewRequested, finalReview]);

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
  const shapes = shown && !arrival && (line.phase === "correction" || line.role === "teach")
    ? moveShapes(shown, line.role === "teach" ? "yellow" : "green") : [];
  const editCard = editing?.assessment;
  function closeReview() {
    setEditing(null);
    setEditPosition(null);
  }
  const board = editCard
    ? <ChessBoard game={new Chess(editPosition?.fen ?? editCard.fen)} orientation={card.color}
        identity={`opening-review/${editCard.attempt}`} shapes={moveShapes(editPosition?.move)} />
    : <ChessBoard game={game} legal={correction ? [line.guide] : card.legal} orientation={card.color}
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
    <h2>{line.practice ? "Practice this line" : "Opening line"}</h2>
    {!changed && <p className="opening-instruction">
      {preparing ? <span role="status">Preparing the next opening move…</span>
        : arrival ? null
        : instruction ?? (line.phase === "accepted" ? lastRoleLabel : null)}
    </p>}
    <div ref={setPromotionTarget} />
    {children}
    {editCard && <StudyMoveReview key={editCard.attempt} card={editCard}
      boardPosition={setEditPosition} save={saveEdit} onClose={closeReview} />}
    {editing && !editCard && <div className="controls">
      <span role="status">Review is unavailable for the marked move.</span>
      <button onClick={closeReview}>Close review</button>
    </div>}
    {["accepted", "complete"].includes(line.phase) && feedback?.rating === "Good" &&
      <ExerciseFeedback fen={feedback.before} answers={[feedback.moves[0]]} rating={feedback.rating} />}
    {!complete && (line.phase === "correction"
      ? <ExerciseFeedback fen={card.fen} answers={[shown]} guide
        rating={feedback.rating ?? (feedback.return_to_route ? "Accepted reply" : "Try this move")}>
        {feedback.return_to_route && <span>Play the saved move to continue.</span>}
        <button ref={nextButton} aria-keyshortcuts="Space" disabled={correction ? locked : blocked || held}
          onClick={() => correction ? acceptMove(shown) : send({ kind: "advance" })}>
          {correction ? "Play shown move" : "Continue"}
        </button>
        {leave}
      </ExerciseFeedback>
      : <div className="controls">
      {line.phase === "prompt" && !replay && <>
        <button disabled={locked} onClick={() => send({ kind: "reveal" })}>Reveal answer</button>
        {canEdit && ["scheduled", "teach"].includes(line.role) && <button disabled={locked} aria-pressed={marked === line.index}
          onClick={() => setMarked(marked === line.index ? null : line.index)}>Review after line</button>}
      </>}
      {changed && <span role="status">Opening work changed. Return to Study to continue.</span>}
      {leave}
    </div>)}
  </ExerciseLayout>;
}
