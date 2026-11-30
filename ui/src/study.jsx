import {
  decodeOpeningLine, finishOpeningHandoff, openingActionDelivery, OpeningLineBoard, recoverOpeningActions,
  recoverOpeningLeaveAcknowledgements, settledOpeningLeave,
} from "./opening_line.jsx";
import { StudyAddNew } from "./study_add_new.jsx";
import { ExerciseLayout } from "./exercise_layout.jsx";
import { decodePuzzle, PuzzleBoard, recoverPuzzleActions } from "./puzzle_play.jsx";
import React, { useCallback, useEffect, useEffectEvent, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Chess } from "chess.js";
import { api, readView } from "./api.js";
import {
  answerIntent, answerPayload, hasOpeningLeave, importPredecessorAnswer, isMove, nextSavedAnswer, resolveAnswer,
  saveAnswer, savedOpeningLeave,
} from "./answer-journal.js";
import { ChessBoard, play } from "./board.jsx";
import { openingPlaybackDelay } from "./opening_playback.js";
import { moveCue } from "./sounds.js";
import { OpeningEditStatus, StudyMoveReview, useOpeningEdit } from "./study_move_review.jsx";
import { successPauseMs, useSuccessContinuation } from "./success_continuation.js";

const openingPlyMs = 260;
const preparationRetryDelays = [300, 900, 1800];

function openingFrames(route, targetFen, learner) {
  if (!route?.moves?.length) return null;
  try {
    const game = new Chess(route.fen);
    const frames = [{ fen: game.fen() }];
    for (const uci of route.moves) {
      const move = play(game, uci);
      frames.push({ fen: game.fen(), lastMove: [move.from, move.to], movedBy: move.color,
        cue: moveCue(move, game, move.color === learner ? "move-self" : "move-opponent") });
    }
    // Display context may be missing in older content or invalid. The issued
    // position remains the sole input and grading position.
    return game.fen() === new Chess(targetFen).fen() ? frames : null;
  } catch {
    return null;
  }
}

function markedMove(move, brush) {
  if (!move) return [];
  const [orig, dest] = move;
  return [{ orig, dest, brush }, { orig: dest, brush }];
}

function validStudyCount(value) {
  return (Number.isSafeInteger(value) && value >= 0) ||
    (Number.isSafeInteger(value?.at_least) && value.at_least > 0);
}

function formatStudyCount(value) {
  return typeof value === "number" ? String(value) : `${value.at_least.toLocaleString("en-US")}+`;
}

const dailyOpeningOrder = {
  maia: "New openings use today’s Maia order.",
  saved: "New openings use the last saved Maia order.",
  standard: "New openings use Standard order.",
};

function useStudyCounts(dataset) {
  const [snapshot, setSnapshot] = useState(null);
  const invalidate = useRef(null);
  useEffect(() => {
    let active = true;
    let pending = null;
    let dirty = false;
    async function refresh() {
      if (!active || pending || document.hidden) return;
      const request = new AbortController();
      pending = request;
      dirty = false;
      markUnconfirmed();
      const timeout = setTimeout(() => request.abort(), 1000);
      try {
        const response = await fetch("/api/study/counts", { signal: request.signal });
        const totals = response.ok ? await response.json() : null;
        const valid = [totals?.new, totals?.reviews].every(validStudyCount) &&
          typeof totals.dataset === "string" && Boolean(totals.dataset) &&
          typeof totals.preparing === "boolean" && typeof totals.day === "string" &&
          /^\d{4}-\d{2}-\d{2}$/.test(totals.day) &&
          Object.hasOwn(dailyOpeningOrder, totals.opening_order);
        if (active && !dirty && valid) {
          setSnapshot(previous => ({
            latest: totals,
            ready: !totals.preparing ? totals
              : previous?.ready?.day === totals.day && previous.ready.dataset === totals.dataset
                ? previous.ready : null,
            fresh: true,
          }));
        } else if (active && !dirty) {
          markUnconfirmed();
        }
      } catch {
        if (active && !dirty) markUnconfirmed();
      } finally {
        clearTimeout(timeout);
        pending = null;
        if (dirty) refresh();
      }
    }
    function markUnconfirmed() {
      setSnapshot(previous => previous?.fresh ? { ...previous, fresh: false } : previous);
    }
    invalidate.current = () => {
      markUnconfirmed();
      dirty = true;
      refresh();
    };
    function onVisibility() {
      if (document.hidden) {
        dirty = true;
        markUnconfirmed();
        pending?.abort();
      } else {
        refresh();
      }
    }
    refresh();
    const timer = setInterval(refresh, 15_000);
    window.addEventListener("focus", refresh);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      active = false;
      invalidate.current = null;
      pending?.abort();
      clearInterval(timer);
      window.removeEventListener("focus", refresh);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, []);
  const matching = !dataset || snapshot?.latest.dataset === dataset ? snapshot : null;
  return [matching, invalidate];
}

function playableMoves(fen, incompleteReply) {
  try {
    return new Set(new Chess(fen).moves({ verbose: true }).map((move) => move.lan));
  } catch {
    throw new Error(incompleteReply);
  }
}

function decodeResult(body, incompleteReply, playable) {
  if (!["Good", "Again"].includes(body?.rating) ||
      !Array.isArray(body.answers) || !body.answers.length || !body.answers.every(isMove) ||
      (playable && body.answers.some((move) => !playable.has(move))) ||
      !(body.repeat_after === null || Number.isInteger(body.repeat_after) &&
        body.repeat_after >= 0 && body.repeat_after <= 255)) {
    throw new Error(incompleteReply);
  }
  return {
    ...body,
    display_move: body.answers.includes(body.display_move) ? body.display_move : body.answers[0],
    played_in_game: isMove(body.played_in_game) ? body.played_in_game : null,
  };
}

function decodeStudyReply(body, dataset) {
  if (body === null) return null;
  if (body?.activity_mode === "opening_line") return decodeOpeningLine(body, dataset);
  const incomplete = "The Study reply was incomplete. Retry.";
  if (!Number.isSafeInteger(body?.attempt) || body.attempt <= 0 ||
      typeof body.dataset !== "string" || !body.dataset || (dataset && body.dataset !== dataset) ||
      !["opening", "tactic"].includes(body.kind) || !["white", "black"].includes(body.color) ||
      !["single_answer", "full_line"].includes(body.activity_mode) ||
      typeof body.fen !== "string" || !body.fen ||
      !Array.isArray(body.legal) || !body.legal.every(isMove)) {
    throw new Error(incomplete);
  }
  // The server supplies the allowed moves. Verify that the board can render
  // those moves and the feedback from this position before replacing the card.
  const playable = playableMoves(body.fen, incomplete);
  const fullLine = body.activity_mode === "full_line";
  if (fullLine ? body.result !== null : body.puzzle !== undefined) throw new Error(incomplete);
  const puzzle = fullLine ? decodePuzzle(body.puzzle, "study", { dataset: body.dataset }) : null;
  const result = body.result === null ? null : decodeResult(body.result, incomplete, playable);
  const introduction = body.introduction_move;
  if (introduction !== undefined &&
      (fullLine || body.kind !== "opening" || result !== null || !isMove(introduction) ||
       !body.legal.includes(introduction) || !playable.has(introduction))) {
    throw new Error(incomplete);
  }
  if (body.legal.some((move) => !playable.has(move)) || (result === null && body.legal.length === 0)) {
    throw new Error(incomplete);
  }
  return {
    ...body,
    puzzle,
    title: typeof body.title === "string" ? body.title : "",
    result,
  };
}

// A typed terminal reply ends this exact intent. Transport failure keeps it pending.
async function deliverAnswer(intent, fen) {
  let result;
  try {
    const body = await api("study/answer", answerPayload(intent));
    const incomplete = "The Answer reply was incomplete. Retry.";
    // A mounted answer renders here. Startup replay renders from Current instead.
    const playable = fen === undefined ? undefined : playableMoves(fen, incomplete);
    result = decodeResult(body, incomplete, playable);
  } catch (error) {
    if (error.code === "refresh_required") {
      // The server rejected this exact legacy action before grading.
      await resolveAnswer(intent);
      return null;
    }
    if (!["stale_dataset", "stale_attempt", "answer_conflict"].includes(error.code)) throw error;
  }
  // A failed journal cleanup can cause an exact replay. Acceptance stays authoritative.
  void resolveAnswer(intent).catch(() => {});
  return result;
}

export function Study({ openGame, sounds, playbackSpeed, overlayOpen = false, allowOpeningEdits = true }) {
  const [card, setCard] = useState(null);
  const [counts, invalidateCounts] = useStudyCounts(card?.dataset);
  const confirmedCounts = counts?.ready;
  const freshCounts = counts?.fresh ? counts.latest : null;
  const onOpeningSaved = useCallback(() => invalidateCounts.current?.(), [invalidateCounts]);
  const openingEdit = useOpeningEdit(onOpeningSaved, allowOpeningEdits);
  const [reviewMarked, setReviewMarked] = useState(null);
  const [reviewOpen, setReviewOpen] = useState(null);
  const [reviewPosition, setReviewPosition] = useState(null);
  const [solutionReview, setSolutionReview] = useState(null);
  const reviewButton = useRef(null);
  const [sourceRead, setSource] = useState(null);
  const [opponent, setOpponent] = useState(null);
  const [loaded, setLoaded] = useState(false);
  const [error, setError] = useState(null);
  const [pending, setPending] = useState(false);
  const [submitted, setSubmitted] = useState(null);
  const waiting = useRef(false);
  const retry = useRef(null);
  const preparationRetries = useRef({ identity: null, count: 0 });
  const nextButton = useRef(null);
  const currentRead = useRef(null);
  async function loadCurrent() {
    currentRead.current?.abort();
    const request = new AbortController();
    currentRead.current = request;
    try {
      return decodeStudyReply(await readView("study", request.signal));
    } finally {
      if (currentRead.current === request) currentRead.current = null;
    }
  }
  const [promotionTarget, setPromotionTarget] = useState(null);
  const [epoch, setEpoch] = useState(0);
  const [queuedNext, setQueuedNext] = useState(null);
  const mounted = useRef(true);
  const covered = useRef(overlayOpen);
  const [openingProgress, setOpeningProgress] = useState(null);
  const attemptKey = card ? `${card.dataset}/${card.activity_mode}/${card.attempt}` : null;
  useLayoutEffect(() => sounds.cancel, [sounds, attemptKey]);
  useLayoutEffect(() => { covered.current = overlayOpen; }, [overlayOpen]);
  const reviewing = Boolean(card?.result && reviewOpen === attemptKey);
  const reviewingSolution = solutionReview !== null && solutionReview === attemptKey;
  const canReview = allowOpeningEdits && card?.kind === "opening" && card.activity_mode === "single_answer";

  function openReview() {
    setReviewPosition(null);
    setReviewOpen(attemptKey);
  }

  function closeReview() {
    setReviewOpen(null);
    setReviewPosition(null);
    // Focus after React re-enables the trigger.
    requestAnimationFrame(() => reviewButton.current?.focus());
  }

  const source = sourceRead?.key === attemptKey ? sourceRead.result : null;
  const learner = card?.color?.[0];
  const frames = useMemo(() => openingFrames(card?.lead_in, card?.fen, learner), [card?.lead_in, card?.fen, learner]);
  const openingPly = openingProgress?.key === attemptKey ? openingProgress.ply : 0;
  const lastPly = frames ? frames.length - 1 : 0;
  const openingPlaying = Boolean(card?.kind === "opening" && frames && !card.result && openingPly < lastPly);
  const openingDelay = openingPlaybackDelay(playbackSpeed, openingPlyMs);

  useLayoutEffect(() => {
    if (!openingPlaying || overlayOpen) return;
    let timer;
    function schedule() {
      clearTimeout(timer);
      if (document.hidden) return;
      timer = setTimeout(() => {
        if (document.hidden) return;
        sounds.play(frames[openingPly + 1].cue);
        setOpeningProgress((current) => current?.key === attemptKey && current.ply > openingPly
          ? current : { key: attemptKey, ply: openingPly + 1 });
      }, openingDelay);
    }
    schedule();
    document.addEventListener("visibilitychange", schedule);
    return () => {
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", schedule);
    };
  }, [attemptKey, frames, openingPlaying, openingPly, openingDelay, overlayOpen, sounds]);
  async function run(op) {
    if (!op || waiting.current) return;
    waiting.current = true;
    retry.current = op;
    setError(previous => (previous?.openingAdvance || previous?.studyNext) ? previous : null);
    setPending(true);
    try { await op(); retry.current = null; setError(null); }
    catch (error) { setError(error); setEpoch((n) => n + 1); }
    finally { waiting.current = false; setPending(false); }
  }
  const retryPreparation = useEffectEvent(() => { void run(retry.current); });
  const preparingAdvance = error?.openingAdvance;
  const preparingNext = error?.studyNext && error.code === "study_preparing";
  const preparingIdentity = preparingAdvance &&
    JSON.stringify([preparingAdvance.dataset, preparingAdvance.run, preparingAdvance.revision]);
  const preparationIdentity = preparingIdentity || (preparingNext && JSON.stringify(error.studyNext));
  useEffect(() => {
    if (!preparationIdentity || pending || overlayOpen || reviewing || reviewingSolution) return;
    if (preparationRetries.current.identity !== preparationIdentity) {
      preparationRetries.current = { identity: preparationIdentity, count: 0 };
    }
    let timer;
    function schedule() {
      clearTimeout(timer);
      const delay = preparationRetryDelays[preparationRetries.current.count];
      if (document.hidden || delay === undefined) return;
      timer = setTimeout(() => {
        if (document.hidden || covered.current || waiting.current) return;
        preparationRetries.current.count += 1;
        retryPreparation();
      }, delay);
    }
    schedule();
    document.addEventListener("visibilitychange", schedule);
    return () => {
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", schedule);
    };
  }, [error, preparationIdentity, pending, overlayOpen, reviewing, reviewingSolution]);
  function showCard(view) {
    setCard(view);
    setLoaded(true);
    invalidateCounts.current?.();
  }
  async function requestNext(payload) {
    try {
      const body = await api("study/next", payload, undefined, { requireJson: true });
      return decodeStudyReply(body, payload.dataset);
    } catch (error) {
      error.studyNext = payload;
      throw error;
    }
  }
  async function loadNext(payload) {
    const view = await requestNext(payload);
    if (mounted.current) showCard(view);
  }
  async function loadOpeningNext(leave) {
    const requeue = () => setQueuedNext({ leave });
    retry.current = requeue;
    const stillPending = await hasOpeningLeave(leave);
    if (!mounted.current) return;
    if (!stillPending) {
      showCard(null);
      return;
    }
    if (document.hidden || covered.current) {
      requeue();
      return;
    }
    retry.current = () => loadOpeningNext(leave);
    let view;
    let staleDataset;
    try {
      view = await requestNext({ after: null, dataset: leave.dataset });
    } catch (error) {
      if (error.code !== "stale_dataset") throw error;
      staleDataset = error;
    }
    // Once Next is resolved, a journal error only retries cleanup.
    async function finishNext() {
      await finishOpeningHandoff(leave);
      if (!mounted.current) return;
      if (staleDataset) {
        retry.current = resumeStudy;
        throw staleDataset;
      }
      showCard(view);
    }
    retry.current = finishNext;
    await finishNext();
  }
  function next(after = null) {
    const payload = { after, dataset: card?.dataset };
    return run(() => loadNext(payload));
  }
  const resumeQueuedNext = useEffectEvent(({ leave, ...payload }) => {
    if (!mounted.current || document.hidden || overlayOpen || waiting.current) return;
    setQueuedNext(null);
    void run(leave ? () => loadOpeningNext(leave) : () => loadNext(payload));
  });
  useLayoutEffect(() => {
    if (!queuedNext || overlayOpen || pending) return;
    const resume = () => resumeQueuedNext(queuedNext);
    document.addEventListener("visibilitychange", resume);
    resume();
    return () => document.removeEventListener("visibilitychange", resume);
  }, [queuedNext, overlayOpen, pending]);

  async function resumeCurrent() {
    const active = await loadCurrent();
    if (!mounted.current) return;
    if (active !== null) showCard(active);
    else setQueuedNext({ after: null });
  }
  async function resumeStudy() {
    const knownLeave = await recoverOpeningLeaveAcknowledgements();
    await importPredecessorAnswer();
    let intent;
    while ((intent = await nextSavedAnswer(intent))) {
      await deliverAnswer(intent);
    }
    await recoverPuzzleActions("study");
    let recoveredLeave;
    try {
      recoveredLeave = await recoverOpeningActions();
    } catch (error) {
      const intent = error.openingAdvance;
      if (intent && mounted.current) {
        const current = await loadCurrent().catch(() => null);
        if (mounted.current && current?.dataset === intent.dataset &&
            current.opening?.run === intent.run && current.opening.revision === intent.revision &&
            current.opening.phase === "accepted") showCard(current);
      }
      throw error;
    }
    const leave = await savedOpeningLeave();
    if (!mounted.current) return;
    if (leave) {
      setQueuedNext({ leave });
      return;
    }
    if (knownLeave || recoveredLeave) {
      showCard(null);
      return;
    }
    retry.current = resumeCurrent;
    await resumeCurrent();
  }
  useLayoutEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      currentRead.current?.abort();
    };
  }, []);
  useEffect(() => { void run(resumeStudy); }, []);
  useEffect(() => {
    if (!attemptKey || card.kind === "opening" || card.activity_mode === "full_line") return;
    const request = new AbortController();
    readView(`study/${card.attempt}/opponent-move`, request.signal)
      .then((move) => {
        if (!request.signal.aborted && move) {
          setOpponent({ key: attemptKey, move: [move.slice(0, 2), move.slice(2, 4)] });
        }
      }).catch(() => {});
    return () => {
      request.abort();
    };
  }, [attemptKey, card?.kind, card?.activity_mode]);

  useEffect(() => {
    setSource(null);
    if (!card?.result) return;
    const request = new AbortController();
    readView(`study/${card.attempt}/context`, request.signal).then((result) => {
      if (!request.signal.aborted) setSource({ key: attemptKey, result });
    }).catch(() => {});
    return () => request.abort();
  }, [attemptKey, Boolean(card?.result)]);

  const correctSingle = card?.result?.rating === "Good";
  useSuccessContinuation(correctSingle ? attemptKey : null, pending || reviewing || overlayOpen || Boolean(error),
    () => next(card.attempt));

  useEffect(() => {
    function advanceOnSpace(event) {
      const button = nextButton.current;
      if (overlayOpen || !button || button.disabled || event.defaultPrevented || event.isComposing ||
          event.code !== "Space" || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
      const target = event.target;
      if (target instanceof HTMLElement && target !== button &&
          (target.isContentEditable || target.closest("button, a[href], input, select, textarea, summary, [role=button]"))) return;
      event.preventDefault();
      if (!event.repeat) button.click();
    }
    window.addEventListener("keydown", advanceOnSpace);
    return () => window.removeEventListener("keydown", advanceOnSpace);
  }, [overlayOpen]);

  function answer(played) {
    if (waiting.current) return;
    const intent = answerIntent({ attempt: card.attempt, dataset: card.dataset, played });
    if (played) {
      const board = new Chess(card.fen);
      sounds.play(moveCue(play(board, played), board));
    }
    run(async () => {
      // Render the drop in the same update that locks the board.
      if (played) setSubmitted({ key: attemptKey, move: played });
      await saveAnswer(intent);
      const result = await deliverAnswer(intent, card.fen);
      if (!mounted.current) return;
      if (!result) {
        setSubmitted(null);
        async function refreshCurrent() {
          const current = await loadCurrent();
          if (!mounted.current) return;
          setCard(current);
          invalidateCounts.current?.();
        }
        retry.current = refreshCurrent;
        await refreshCurrent();
        return;
      }
      setCard((old) => ({ ...old, result }));
      invalidateCounts.current?.();
      if (result.display_move && result.display_move !== played) {
        const board = new Chess(card.fen);
        const move = play(board, result.display_move);
        sounds.play(moveCue(move, board));
      }
      if (canReview && reviewMarked === attemptKey) openReview();
    });
  }

  const heading = <>
    <h1>Study</h1>
    <div className="study-queue-summary">
      <p>{confirmedCounts && `${formatStudyCount(confirmedCounts.new)} new · ${formatStudyCount(confirmedCounts.reviews)} ${confirmedCounts.reviews === 1 ? "review" : "reviews"}`}</p>
      <small>{counts?.latest.preparing ? "Preparing today’s queue…"
        : confirmedCounts && dailyOpeningOrder[confirmedCounts.opening_order]}</small>
    </div>
    <StudyAddNew day={counts?.latest.day} dataset={counts?.latest.dataset} ready={Boolean(freshCounts)}
      refreshCounts={invalidateCounts} />
  </>;
  const retryControl = <button disabled={pending} onClick={() => run(retry.current)}>{error?.studyNext?.after != null ? "Retry next card" : "Retry"}</button>;
  if (card?.activity_mode === "opening_line") return <OpeningLineBoard
    key={`${card.dataset}/${card.opening.run}`}
    card={card} heading={heading} sounds={sounds} blocked={pending || Boolean(error)}
    preparing={Boolean(preparingAdvance)} overlay={overlayOpen} nextButton={nextButton}
    playbackSpeed={playbackSpeed} completionPauseMs={successPauseMs}
    canEdit={allowOpeningEdits} saveEdit={openingEdit}
    send={action => {
      const intent = { dataset: card.dataset, run: card.opening.run, revision: card.opening.revision, action };
      const deliver = openingActionDelivery(intent, card);
      return run(async () => {
        const view = await deliver();
        if (!mounted.current) return;
        if (view === null) {
          setCard(null);
          setLoaded(false);
          invalidateCounts.current?.();
          setQueuedNext({ leave: intent });
        } else if (view === undefined) {
          const refresh = async () => {
            const current = await loadCurrent();
            if (mounted.current) showCard(current);
          };
          retry.current = refresh;
          await refresh();
        } else {
          showCard(view === settledOpeningLeave ? null : view);
        }
      });
    }}>
    {allowOpeningEdits && <OpeningEditStatus save={openingEdit}
      card={card.opening.assessment ? { ...card, attempt: card.opening.assessment } : null} />}
    {preparingAdvance ? retryControl : error && <div role="alert">{error.message} {retryControl}</div>}
  </OpeningLineBoard>;
  if (card?.activity_mode === "full_line") return <PuzzleBoard key={card.puzzle.play} view={card.puzzle} scope="study" sounds={sounds}
    onView={(puzzle) => showCard({ ...card, puzzle })}
    onRefresh={async () => {
      const current = await loadCurrent();
      if (mounted.current) showCard(current);
    }}
    heading={heading}
    onSolved={() => next(card.attempt)}
    holdContinuation={pending || overlayOpen || Boolean(error)}
    continuationPending={pending}
    onSolutionVisibilityChange={visible => setSolutionReview(visible ? attemptKey : null)}
    continuation={card.puzzle.result?.rating === "Again" &&
      <button ref={nextButton} disabled={pending || Boolean(error)} onClick={() => next(card.attempt)}>Next</button>}>
    {allowOpeningEdits && <OpeningEditStatus save={openingEdit} card={card} />}
    {error && <div role={preparingNext ? "status" : "alert"}>{error.message} {retryControl}</div>}
  </PuzzleBoard>;

  const frame = openingPlaying ? frames[openingPly] : frames?.at(-1);
  const game = card && new Chess(openingPlaying ? frame.fen : card.fen);
  const movePrompt = game?.turn() === "w" ? "White to move" : "Black to move";
  const displayed = card?.result?.display_move;
  const awaitingResult = !card?.result && !openingPlaying && submitted?.key === attemptKey ? submitted?.move : undefined;
  const boardMove = displayed ?? awaitingResult;
  const played = displayed ? [displayed.slice(0, 2), displayed.slice(2, 4)] : undefined;
  const lastMove = boardMove ? [boardMove.slice(0, 2), boardMove.slice(2, 4)] : frame?.lastMove;
  const previous = card?.kind === "opening"
    ? (frame?.movedBy !== learner ? frame?.lastMove : undefined)
    : (opponent?.key === attemptKey ? opponent?.move : undefined);
  let playedInGame;
  const gameMove = card?.result?.played_in_game ?? source?.played;
  if (isMove(gameMove)) {
    try {
      playedInGame = play(new Chess(card.fen), gameMove).san;
    } catch { /* Optional context can be unavailable for the issued position. */ }
  }
  const introduction = !openingPlaying && !card?.result && !awaitingResult && !pending && !error
    ? card?.introduction_move : undefined;
  const shapes = [...markedMove(previous, "red"), ...markedMove(played, "green")];
  if (introduction) shapes.push({ orig: introduction.slice(0, 2), dest: introduction.slice(2, 4), brush: "yellow" });
  const introductionPrompt = introduction && `Play ${play(new Chess(card.fen), introduction).san}`;
  if (boardMove) play(game, boardMove);
  const reviewBoard = reviewing && <ChessBoard game={new Chess(reviewPosition?.fen ?? card.fen)}
    orientation={card.color} identity={`review-${attemptKey}-${reviewPosition?.fen ?? card.fen}`}
    shapes={reviewPosition?.move ? markedMove(
      [reviewPosition.move.slice(0, 2), reviewPosition.move.slice(2, 4)], "green") : []} />;
  const board = card && <ChessBoard game={game} legal={openingPlaying ? undefined : card.legal} orientation={card.color}
    identity={`study-${card.attempt}-${epoch}`} locked={openingPlaying || pending || Boolean(error) || Boolean(card.result) || Boolean(awaitingResult)}
    lastMove={lastMove}
    shapes={shapes}
    promotionTarget={promotionTarget}
    onRejectedMove={() => sounds.play("illegal")}
    onMove={openingPlaying || card.result || awaitingResult ? undefined : answer} />;
  return <ExerciseLayout label="Study" board={reviewBoard || board}>
    {heading}
    {allowOpeningEdits && <OpeningEditStatus save={openingEdit} card={card} />}
    {error && <div className="error" role={error.code === "study_preparing" ? "status" : "alert"}>{error.message} {retryControl}</div>}
    {!loaded && !error && <p>Loading your deck…</p>}
    {loaded && !card && !error && <>
      {freshCounts && !freshCounts.preparing && freshCounts.new === 0 && freshCounts.reviews === 0 &&
        <p>No cards are ready in today’s queue.</p>}
      <button onClick={() => next()} disabled={pending}>Check deck</button></>}
    {card && <>
      <h2>{card.result ? card.title : openingPlaying ? "Playing opening moves" : introductionPrompt ?? movePrompt}</h2>
      <div ref={setPromotionTarget} />
      <div className="controls">
        {card.result ? <>
          <strong role="status">{card.result.rating}</strong>
          {canReview && <button ref={reviewButton} aria-expanded={reviewing} disabled={pending || reviewing}
            onClick={openReview}>Review move</button>}
          {!correctSingle && <button ref={nextButton} className="primary" aria-keyshortcuts="Space" title="Next card (Space)" disabled={pending || Boolean(error)} onClick={() => next(card.attempt)}>Next card</button>}
        </> : openingPlaying
          ? <button onClick={() => {
            sounds.cancel();
            setOpeningProgress({ key: attemptKey, ply: lastPly });
          }}>Skip to your move</button>
          : <>
            <button disabled={pending || Boolean(error)} onClick={() => answer(null)}>Reveal answer</button>
            {canReview && <button className={reviewMarked === attemptKey ? "selected" : undefined}
              disabled={pending || Boolean(error)} aria-pressed={reviewMarked === attemptKey}
              onClick={() => setReviewMarked(reviewMarked === attemptKey ? null : attemptKey)}>Review after answer</button>}
          </>}
      </div>
      {reviewing && <StudyMoveReview key={attemptKey} card={card} boardPosition={setReviewPosition}
        save={openingEdit} onClose={closeReview} />}
      {card.result && !reviewing && <div className="feedback">
        <p>Answer: {card.result.answers.map((move) => play(new Chess(card.fen), move).san).join(" or ")}</p>
        {playedInGame && <p>In the game you played {playedInGame}.</p>}
        {openGame && source?.game_id && <button onClick={() => openGame(source.game_id, source.ply)}>View source game</button>}
      </div>}
    </>}
  </ExerciseLayout>;
}
