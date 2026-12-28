import { settleOpeningStart } from "./opening_focus.js";
import { usePracticeLook } from "./practice_look.js";
import { CardAnalysis, useCardAnalysis } from "./card_analysis.jsx";
import { ContrastExercise, decodeContrast } from "./contrast.jsx";
import { MistakeSaveJournal } from "./mistake_note.jsx";
import { boardGlyphs, MoveGlyphs, useMoveGlyphs } from "./move_glyphs.jsx";
import { activityAddress, cardAction, cardActionRejected, deliverCardAction } from "./study_card_actions.js";
import { pendingCardAction } from "./answer-journal.js";
import { CardAnnotations, useCardFeedback } from "./marked_cards.jsx";
import {
  decodeOpeningLine, deliverOpeningAction, finishOpeningHandoff, openingActionDelivery, OpeningLineBoard,
  settledOpeningLeave,
} from "./opening_line.jsx";
import { StudyAddNew } from "./study_add_new.jsx";
import { openingCorrectionLabel, useOpeningCorrectionCount } from "./study_opening_corrections.js";
import { ExerciseLayout, useDesktopBoard } from "./exercise_layout.jsx";
import { ActionMenuButton, ActionMenuSlot, FloatingActionMenu } from "./floating_actions.jsx";
import { useLearningFeedback, useCorrectionMove } from "./learning_feedback.jsx";
import { moveShapes } from "./exercise_feedback.jsx";
import { answerPresentation, ExerciseFeedback } from "./exercise_feedback.jsx";
import { LichessAnalysis } from "./lichess_analysis.jsx";
import { decodePuzzle, deliverPuzzleCommand, payoffDescription, PuzzleBoard } from "./puzzle_play.jsx";
import { hasPendingPuzzleCommand, importPuzzleCommand, nextPuzzleCommand } from "./puzzle-journal.js";
import React, { useCallback, useEffect, useEffectEvent, useLayoutEffect, useRef, useState } from "react";
import { Chess } from "chess.js";
import { commandAttempt, readView, retryView, selectionAttempt, visibleRead } from "./api.js";
import {
  answerIntent, answerKey, answerPayload, hasOpeningLeave, hasPendingAnswer, hasPendingOpeningAction, importPredecessorAnswer,
  isMove, nextOpeningAction, nextSavedAnswer, openingKey, resolveAnswer,
  saveAnswer, savedOpeningLeave, SavedStudyDecision,
} from "./answer-journal.js";
import { ChessBoard, play } from "./board.jsx";
import { moveCue } from "./sounds.js";
import { useSuccessContinuation } from "./success_continuation.js";
import { useNotifications } from "./notifications.jsx";
import { GameTacticComparison, remainingSubmittedGlyphs, useGameTacticFeedback } from "./game_tactic_feedback.jsx";
import { PositionNote, checkStudyNoteAddress } from "./position_note.jsx";

const nextRetryDelaysMs = [100, 250, 750, 1500, 3000, 5000];
const retryableNext = new Set(["study_preparing", "writer_busy", "study_preparation_unavailable", "view_unavailable"]);
function retryableDelivery(error) {
  return retryableNext.has(error.code) || error.name === "TimeoutError" || error instanceof TypeError || error instanceof SyntaxError ||
    (!error.code && [502, 503, 504].includes(error.status));
}
const recoveryPage = 8;
const tacticPayoffNoticeMs = 5000;
const studyActionGroups = ["exercise", "card", "session"];

function positionIdentity(fen) {
  return fen?.split(" ", 4).join(" ");
}

function hidesTacticNote(card, note) {
  if (!card || !note) return false;
  if (card.contrast) {
    return card.contrast.phase === "prompt" &&
      card.contrast.boards.some(board => positionIdentity(board.fen) === note.position);
  }
  return !card.result && !card.puzzle?.result && positionIdentity(card.fen) === note.position;
}

function studyDecision(card) {
  if (!card) return null;
  if (card.contrast) return [card.dataset, "contrast", card.contrast.id, card.contrast.revision].join("/");
  if (card.opening) return [card.dataset, "opening", card.opening.run, card.opening.revision].join("/");
  if (card.puzzle) return [card.dataset, "puzzle", card.puzzle.play, card.puzzle.step, card.puzzle.result?.rating].join("/");
  return [card.dataset, "answer", card.attempt, card.result?.rating].join("/");
}

function sameHandoff(left, right) {
  return left?.dataset === right.dataset && left.run === right.run && left.revision === right.revision;
}

function openingDecision(card, intent) {
  return card?.dataset === intent.dataset && card.opening?.run === intent.run &&
    card.opening.revision === intent.revision;
}

function puzzleDecision(card, intent) {
  return card?.dataset === intent.dataset && card.puzzle?.play === intent.play &&
    card.puzzle.step === intent.step && !card.puzzle.result;
}

function answerDecision(card, intent) {
  return card?.dataset === intent.dataset && card.activity_mode === "single_answer" &&
    card.attempt === intent.attempt && !card.result;
}

function validStudyCount(value) {
  return (Number.isSafeInteger(value) && value >= 0) ||
    (Number.isSafeInteger(value?.at_least) && value.at_least >= 0);
}

const studyCountFields = ["new", "reviews", "captured", "games"];
const isPartialStudyCount = value => typeof value !== "number" && value.at_least < 10_000;

function formatStudyCount(value) {
  if (value == null) return "—";
  return typeof value === "number" ? String(value) : `${value.at_least.toLocaleString("en-US")}+`;
}

function useStudyCounts(dataset, enabled) {
  const [snapshot, setSnapshot] = useState(null);
  const [readState, setReadState] = useState("updating");
  const invalidate = useRef(null);
  useEffect(() => {
    if (!enabled) {
      setSnapshot(null);
      setReadState("updating");
      return;
    }
    let active = true;
    let pending = null;
    let dirty = false;
    async function refresh() {
      if (!active || pending || document.hidden) return;
      const request = new AbortController();
      pending = request;
      dirty = false;
      try {
        const totals = await retryView(async () => {
          try {
            return await readView("study/counts", request.signal);
          } catch (error) {
            if (active && !dirty) {
              markUnconfirmed();
              setReadState("updating");
            }
            throw error;
          }
        }, request.signal);
        if (active && !dirty && totals === null) {
          // Queue has no row for the current Study day yet.
          setSnapshot(null);
          setReadState("empty");
          return;
        }
        const valid = [...studyCountFields, "immediate"].every(field => validStudyCount(totals?.[field])) &&
          typeof totals.dataset === "string" && Boolean(totals.dataset) &&
          typeof totals.preparing === "boolean" && typeof totals.day === "string" &&
          /^\d{4}-\d{2}-\d{2}$/.test(totals.day) &&
          (totals.order_has_work == null || typeof totals.order_has_work === "boolean");
        if (active && !dirty && valid) {
          setReadState("ready");
          setSnapshot(previous => {
            const sameDay = previous?.latest.dataset === totals.dataset &&
              previous.latest.day === totals.day;
            const confirmed = sameDay ? { ...previous.confirmed } : {};
            for (const field of studyCountFields) {
              if (!isPartialStudyCount(totals[field])) confirmed[field] = totals[field];
            }
            return { latest: totals, confirmed, fresh: true };
          });
        } else if (active && !dirty) {
          markUnconfirmed();
          setReadState("unavailable");
        }
      } catch {
        if (active && !dirty) {
          markUnconfirmed();
          setReadState("unavailable");
        }
      } finally {
        pending = null;
        if (dirty) refresh();
      }
    }
    function markUnconfirmed() {
      setSnapshot(previous => previous?.fresh ? { ...previous, fresh: false } : previous);
    }
    invalidate.current = () => {
      setReadState("updating");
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
  }, [enabled]);
  const matching = enabled && snapshot?.latest.dataset === dataset ? snapshot : null;
  return [matching, invalidate, readState];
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
      !body.answers.includes(body.display_move) ||
      (playable && body.answers.some((move) => !playable.has(move)))) {
    throw new Error(incompleteReply);
  }
  if (body.correction && (body.rating !== "Again" || ![0,1].includes(body.correction.step) ||
      body.correction.guide !== (body.correction.step === 0 ? body.display_move : null) ||
      typeof body.correction.fen !== "string")) throw new Error(incompleteReply);
  return body;
}

function TacticHeading({ dataset, attempt, receiptTitle, visible }) {
  const [title, setTitle] = useState(null);
  useEffect(() => {
    if (!visible || receiptTitle) return;
    return visibleRead(async signal => {
      try {
        const address = new URLSearchParams({ dataset, attempt });
        const label = await readView(`study/tactic-title?${address}`, signal);
        if (!signal.aborted) setTitle(typeof label === "string" ? label : null);
      } catch {
        if (!signal.aborted) setTitle(null);
      }
    }, undefined, { refreshOnReturn: true });
  }, [dataset, attempt, receiptTitle, visible]);
  return <h2>{receiptTitle || title || "Tactic"}</h2>;
}

function decodeStudyReply(body, dataset) {
  if (body === null) return null;
  if (body?.activity_mode === "contrast") return decodeContrast(body, dataset);
  if (body?.activity_mode === "opening_line") return decodeOpeningLine(body, dataset);
  const incomplete = "The Study reply was incomplete. Retry.";
  if (!Number.isSafeInteger(body?.attempt) || body.attempt <= 0 ||
      typeof body.dataset !== "string" || !body.dataset || (dataset && body.dataset !== dataset) ||
      body.kind !== "tactic" || !["white", "black"].includes(body.color) ||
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
  if (body.legal.some((move) => !playable.has(move)) || (result === null && body.legal.length === 0)) {
    throw new Error(incomplete);
  }
  return {
    ...body,
    puzzle,
    result,
  };
}

// A typed terminal reply ends this exact intent. Transport failure keeps it pending.
async function deliverAnswer(intent, fen, onStaleDataset) {
  let result;
  try {
    const body = await commandAttempt("study/answer", answerPayload(intent));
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
    if (error.code === "stale_dataset") {
      onStaleDataset?.(intent.dataset);
      return null;
    }
    if (!["stale_attempt", "answer_conflict"].includes(error.code)) throw error;
  }
  // A failed journal cleanup can cause an exact replay. Acceptance stays authoritative.
  void resolveAnswer(intent).catch(() => {});
  return result;
}

function watchStudyAvailability(coverChanges, notify) {
  document.addEventListener("visibilitychange", notify);
  coverChanges.addEventListener("change", notify);
  return () => {
    document.removeEventListener("visibilitychange", notify);
    coverChanges.removeEventListener("change", notify);
  };
}

function waitForStudyRead(signal, availability, delay) {
  signal.throwIfAborted();
  return new Promise((resolve, reject) => {
    const timer = delay === undefined ? undefined : setTimeout(finish, delay);
    const stopWatching = delay === undefined ? availability.watch(() => {
      if (availability.visible()) finish();
    }) : undefined;
    function finish() {
      signal.removeEventListener("abort", finish);
      stopWatching?.();
      clearTimeout(timer);
      if (signal.aborted) reject(signal.reason);
      else resolve();
    }
    signal.addEventListener("abort", finish, { once: true });
  });
}

const requiredReadRetryDelays = [300, 900, 1800];
const requiredReadTimeoutMs = 2000;

class StudyReadUnavailable extends Error {}

async function readRequiredView(path, signal, availability, consume, reconnecting) {
  let retries = 0;
  let retryDelay;
  for (;;) {
    while (!availability.visible()) await waitForStudyRead(signal, availability);
    signal.throwIfAborted();
    const visibility = new AbortController();
    const visibleSignal = AbortSignal.any([signal, visibility.signal]);
    const stopWatching = availability.watch(() => {
      if (!availability.visible()) visibility.abort();
    });
    try {
      for (;;) {
        if (retryDelay !== undefined) {
          await waitForStudyRead(visibleSignal, availability, retryDelay);
          visibleSignal.throwIfAborted();
          retries += 1;
          retryDelay = undefined;
        }
        let payload;
        try {
          payload = await readView(path, visibleSignal, requiredReadTimeoutMs);
        } catch (error) {
          const unavailable = error.status === 503 && error.code === "view_unavailable";
          const transportFailed = error.name === "TimeoutError" || error instanceof TypeError;
          if (visibleSignal.aborted || (!unavailable && !transportFailed)) throw error;
          if (retries === requiredReadRetryDelays.length) {
            throw new StudyReadUnavailable("Study can’t reconnect right now.", { cause: error });
          }
          reconnecting();
          retryDelay = requiredReadRetryDelays[retries];
          continue;
        }
        visibleSignal.throwIfAborted();
        return consume(payload);
      }
    } catch (error) {
      if (!visibility.signal.aborted || signal.aborted) throw error;
    } finally {
      stopWatching();
    }
  }
}

const openingFocusLabelKey = "tempo.opening-focus-label";

function readOpeningFocusLabel() {
  try { return JSON.parse(sessionStorage.getItem(openingFocusLabelKey)); }
  catch { return null; }
}

export function Study({ sounds, onAuthor, playbackDelayMs, overlayOpen = false, onAddOpening, onLearn, onDrill, onBrowseTactics, onCapture, onOpenGame, onEditCard, onMarkedCards, openingEdited, showLichessAnalysis = true, tacticBacklog, openingFocusSelection, onOpeningFocusStop }) {
  const desktop = useDesktopBoard();
  const [actionMenuOpen, setActionMenuOpen] = useState(false);
  const actionMenuShown = useRef(false);
  const changeActionMenu = useCallback(open => {
    actionMenuShown.current = open;
    setActionMenuOpen(open);
  }, []);
  const { notify, dismiss } = useNotifications();
  const [card, setCard] = useState(null);
  const opening = card?.activity_mode === "opening_line" ? card.opening : null;
  const [resuming, setResuming] = useState(false);
  const [lastTactic, setLastTactic] = useState(null);
  const [lastTacticNote, setLastTacticNote] = useState(null);
  const [noteAddress, setNoteAddress] = useState(null);
  const hideOpenNote = card?.contrast && hidesTacticNote(card, noteAddress);
  useLayoutEffect(() => {
    if (hideOpenNote) setNoteAddress(null);
  }, [hideOpenNote]);

  const pendingEditNotice = useRef(openingEdited);
  const noticeId = useRef(null);
  useLayoutEffect(() => () => {
    if (noticeId.current !== null) dismiss(noticeId.current);
  }, [dismiss]);
  const editedReturn = useRef(openingEdited?.dataset ?? null);
  const shownCard = useRef(null);
  const [recoveryDataset, setRecoveryDataset] = useState(null);
  const recoveryBasis = useRef(null);
  const staleBasis = useRef(null);
  const [staleDataset, setStaleDataset] = useState(null);
  const analysis = useCardAnalysis(card,recoveryDataset,staleDataset);
  const studyCovered = overlayOpen || Boolean(analysis.opened || noteAddress && !hideOpenNote);
  const recoveryCursors = useRef({});
  const [recoveryError, setRecoveryError] = useState(null);
  const recoveryPass = useRef(false);
  const recoveryAbort = useRef(null);
  const cancelRecovery = () => recoveryAbort.current?.abort();
  const recoveryRequested = useRef(false);
  const confirmedHandoff = useRef(null);
  const attemptedHandoff = useRef(null);
  const [counts, invalidateCounts, countsReadState] = useStudyCounts(recoveryDataset, !tacticBacklog && !staleDataset);
  const partialFields = counts ? studyCountFields.filter(field => isPartialStudyCount(counts.latest[field])) : [];
  const displayCounts = counts && Object.fromEntries(studyCountFields.map(field => {
    const current = counts.latest[field];
    if (!isPartialStudyCount(current)) return [field, current];
    return [field, counts.confirmed[field] ?? (current.at_least > 0 ? current : null)];
  }));
  const freshCounts = counts?.fresh ? counts.latest : null;
  const [observedFocus, setObservedFocus] = useState(null);
  const focusBasis = useRef(null);
  const focusContextBasis = useRef(null);
  const focus = !staleDataset && recoveryDataset && observedFocus?.dataset === recoveryDataset &&
    (!card || card.dataset === recoveryDataset) ? observedFocus : null;
  const generalSummary = !tacticBacklog && !staleDataset && !focus;
  const [corrections, invalidateCorrections] = useOpeningCorrectionCount(
    recoveryDataset, counts?.latest.day, generalSummary);
  function refreshStudySummaries() {
    invalidateCounts.current?.();
    invalidateCorrections.current?.();
  }
  function rememberFocus(value) {
    focusBasis.current = value;
    setObservedFocus(value);
  }
  function focusRequestFor(dataset) {
    const known = focusBasis.current;
    return known?.dataset === dataset ? known?.request ?? null : null;
  }
  const [focusStatusFailed, setFocusStatusFailed] = useState(false);
  const [focusStatusAttempt, setFocusStatusAttempt] = useState(0);
  const [focusError, setFocusError] = useState(null);
  const [stoppingFocus, setStoppingFocus] = useState(false);
  const focusDay = counts?.latest.day;
  const focusNewCount = counts?.latest.new;
  useEffect(() => {
    if (!recoveryDataset || staleDataset || tacticBacklog || studyCovered) return;
    return visibleRead(async signal => {
      try {
        const address = new URLSearchParams({ dataset: recoveryDataset });
        const { focus: value, revision } = await retryView(() => readView("study/opening-focus?" + address, signal), signal);
        if (signal.aborted || !hasCurrentDataset(recoveryDataset)) return;
        if (!value || value.dataset !== recoveryDataset) {
          focusContextBasis.current = null;
          rememberFocus(null);
          setFocusStatusFailed(Boolean(value));
          return;
        }
        const context = await readView("context", signal);
        if (signal.aborted || !hasCurrentDataset(recoveryDataset)) return;
        if (context?.dataset !== recoveryDataset) {
          focusContextBasis.current = null;
          rememberFocus(null);
          setFocusStatusFailed(true);
          return;
        }
        focusContextBasis.current = context.dataset;
        rememberFocus({ ...value, revision });
        setFocusStatusFailed(false);
      } catch (error) {
        if (signal.aborted || !hasCurrentDataset(recoveryDataset)) return;
        if (error.status === 409 && error.code === "stale_dataset") {
          focusContextBasis.current = null;
          rememberFocus(null);
        }
        setFocusStatusFailed(true);
      }
    }, focus?.request ? 5000 : 0, { refreshOnReturn: true });
  }, [recoveryDataset, staleDataset, tacticBacklog, studyCovered, focus?.request, focusDay, focusNewCount,
    card?.attempt, card?.opening?.run, focusStatusAttempt]);
  const [focusAvailability, setFocusAvailability] = useState(null);
  const [focusAvailabilityAttempt, setFocusAvailabilityAttempt] = useState(0);
  useEffect(() => {
    if (!focus?.request || studyCovered) return;
    const { dataset, request } = focus;
    return visibleRead(async signal => {
      let availability = null;
      try {
        const address = new URLSearchParams({ dataset });
        const reply = await retryView(() => readView("study/opening-focus/availability?" + address, signal), signal);
        if (reply?.request === request && typeof reply.unseen === "boolean") availability = { ...reply, dataset };
      } catch { /* Failed optional reads leave availability unknown. */ }
      if (!signal.aborted && hasCurrentDataset(dataset)) setFocusAvailability(availability);
    }, 5000, { refreshOnReturn: true });
  }, [focus?.request, focus?.dataset, studyCovered, focusNewCount, card?.attempt, card?.opening?.run,
    focusAvailabilityAttempt]);
  const [savedFocusLabel] = useState(readOpeningFocusLabel);
  const selectionMatchesFocus = focus?.request && focus.request === openingFocusSelection?.focusRequest &&
    focus.dataset === openingFocusSelection.dataset;
  const selectedFocusName = selectionMatchesFocus ? openingFocusSelection.name : null;
  useEffect(() => {
    if (typeof selectedFocusName !== "string" || !selectedFocusName) return;
    try {
      sessionStorage.setItem(openingFocusLabelKey, JSON.stringify({
        request: focus.request, dataset: focus.dataset, name: selectedFocusName,
      }));
    } catch { /* A display name never gates opening Study. */ }
  }, [focus?.request, focus?.dataset, selectedFocusName]);
  const savedLabelMatchesFocus = focus?.request && focus.request === savedFocusLabel?.request &&
    focus.dataset === savedFocusLabel.dataset && typeof savedFocusLabel.name === "string";
  const focusName = selectedFocusName ?? (savedLabelMatchesFocus ? savedFocusLabel.name : null);
  const scopeStatus = focusAvailability?.request === focus?.request && focusAvailability?.dataset === focus?.dataset
    ? focusAvailability : null;
  const scopeUnseen = scopeStatus?.unseen;
  const waitingForRetry = focus?.scope?.line && scopeStatus?.waiting_for_retry === true;
  function matchesStudyDataset(dataset) {
    return Boolean(dataset) && mounted.current && hasCurrentDataset(dataset) &&
      (!shownCard.current || shownCard.current.dataset === dataset);
  }
  function matchesFocus() {
    return Boolean(focus && matchesStudyDataset(focus.dataset) && focusContextBasis.current === focus.dataset &&
      focusBasis.current?.request === focus.request && focusBasis.current.dataset === focus.dataset);
  }
  const [pendingContinuation, setPendingContinuation] = useState(null);
  const continuation = pendingContinuation?.intent.dataset === recoveryDataset && !staleDataset
    ? pendingContinuation : null;
  function canChangeFocus() {
    return !continuation && matchesFocus() && !covered.current;
  }
  function continueFocus(daily) {
    if (!canChangeFocus() || stoppingFocus || waiting.current || shownCard.current) return;
    const { dataset, day, request, revision, scope: { repertoire, color } } = focus;
    if (daily) return deliverContinuation({ day, intent: { action: "stop", request, dataset } });
    try {
      const journal = "tempo.opening-focus:" + dataset;
      const saved = sessionStorage.getItem(journal);
      const intent = saved ? JSON.parse(saved) : { action: "start", dataset, day, expected: revision,
        request: crypto.randomUUID().replaceAll("-", ""), repertoire, color, line: null };
      if (!Number.isSafeInteger(revision) || intent.action !== "start" || intent.dataset !== dataset ||
          intent.day !== day || intent.expected !== revision || intent.repertoire !== repertoire ||
          intent.color !== color || intent.line !== null) {
        throw new Error("Resolve the previous selection in Learn a saved opening first.");
      }
      const envelope = saved ?? JSON.stringify(intent);
      if (!saved) sessionStorage.setItem(journal, envelope);
      return deliverContinuation({ day, intent, journal, envelope });
    } catch (problem) {
      setFocusError(problem.message);
    }
  }
  async function deliverStop(intent) {
    const receipt = await commandAttempt("study/opening-focus", intent, 3000);
    if (receipt?.request !== intent.request || receipt.active !== false) {
      throw new Error("Could not confirm the end of focused study.");
    }
  }
  async function deliverContinuation(change) {
    const { day, intent, journal, envelope } = change;
    const { dataset, request } = intent;
    const daily = intent.action === "stop";
    if (stoppingFocus || waiting.current || shownCard.current || covered.current || !matchesStudyDataset(dataset)) return;
    setStoppingFocus(true);
    setFocusError(null);
    setPendingContinuation(null);
    try {
      for (let attempt = 0; attempt < 2; attempt++) {
        if (!matchesStudyDataset(dataset)) return;
        if (!daily && sessionStorage.getItem(journal) !== envelope) {
          throw new Error("The selection changed. Check again.");
        }
        let outcome;
        try {
          if (daily) await deliverStop(intent);
          else outcome = await settleOpeningStart(journal, envelope, intent);
        } catch (problem) {
          if (problem.code === "stale_dataset") {
            invalidateDataset(dataset);
            return;
          }
          if ([400, 409, 422].includes(problem.status)) throw problem;
          if (!attempt) continue;
          // Polls can already show the accepted change or another tab's choice.
          // Retain the exact original command until we have its own receipt.
          if (matchesStudyDataset(dataset)) setPendingContinuation(change);
          throw problem;
        }
        if (outcome?.rejection) throw outcome.rejection;
        if (!daily && !outcome.receipt.active) throw new Error("The selection changed. Check again.");
        if (!matchesStudyDataset(dataset) || shownCard.current) return;
        rememberFocus(null);
        if (!daily) focusBasis.current = { dataset, request };
        invalidateCounts.current?.();
        setQueuedNext({ after: null, dataset,
          handoff: { destination: daily ? "daily" : "repertoire", day, request } });
        return;
      }
    } catch (problem) {
      if (matchesStudyDataset(dataset)) setFocusError(problem.message);
    } finally {
      setFocusStatusAttempt(attempt => attempt + 1);
      setStoppingFocus(false);
    }
  }
  async function stopOpeningFocus() {
    if (!canChangeFocus() || stoppingFocus) return;
    setStoppingFocus(true);
    setFocusError(null);
    try {
      const { dataset, request } = focus;
      await deliverStop({ action: "stop", request, dataset });
      if (matchesFocus()) {
        rememberFocus(null);
        invalidateCounts.current?.();
        onOpeningFocusStop?.();
      }
    } catch (problem) {
      if (matchesFocus()) setFocusError(problem.message);
    } finally {
      setStoppingFocus(false);
    }
  }
  const [loaded, setLoaded] = useState(false);
  const [emptyResult, setEmptyResult] = useState(null);
  useLayoutEffect(() => {
    if (!freshCounts) return;
    setEmptyResult(empty => {
      if (empty?.dataset !== freshCounts.dataset) return empty;
      const dayAdvanced = empty.day && freshCounts.day > empty.day;
      const sameDay = !empty.day || freshCounts.day === empty.day;
      const readyWork = sameDay && freshCounts.order_has_work === true;
      if (dayAdvanced || readyWork) return null;
      return empty.day ? empty : { ...empty, day: freshCounts.day };
    });
  }, [freshCounts]);
  const [error, setError] = useState(null);
  const [pending, setPending] = useState(false);
  const [submitted, setSubmitted] = useState(null);
  const waiting = useRef(false);
  const retry = useRef(null);
  const nextButton = useRef(null);
  const requiredRead = useRef(null);
  const [reconnectingRead, setReconnectingRead] = useState(false);
  const [coverChanges] = useState(() => new EventTarget());
  async function loadRequiredView(path, consume) {
    requiredRead.current?.abort();
    const request = new AbortController();
    requiredRead.current = request;
    try {
      return await readRequiredView(path, request.signal, {
        visible: () => !document.hidden && !covered.current,
        watch: notify => watchStudyAvailability(coverChanges, notify),
      }, consume, () => setReconnectingRead(true));
    } finally {
      if (requiredRead.current === request) {
        requiredRead.current = null;
        setReconnectingRead(false);
      }
    }
  }
  async function loadCurrent() {
    const staleAtStart = staleBasis.current;
    return loadRequiredView("study", payload => {
      if (payload?.dataset) requireEditedDataset(payload.dataset);
      const view = decodeStudyReply(payload);
      if (view && mounted.current) confirmDataset(view.dataset, staleAtStart);
      return view;
    });
  }
  const [epoch, setEpoch] = useState(0);
  const [queuedNext, setQueuedNext] = useState(null);
  const mounted = useRef(true);
  const covered = useRef(studyCovered);
  const attemptKey = card ? `${card.dataset}/${card.activity_mode}/${card.attempt}` : null;
  const singleBoard = !opening && !card?.contrast && card?.activity_mode !== "full_line";
  const look = usePracticeLook(singleBoard && attemptKey && ["study", attemptKey]);
  useLayoutEffect(() => sounds.cancel, [sounds, attemptKey]);
  useLayoutEffect(() => {
    covered.current = studyCovered;
    if (studyCovered) cancelRecovery();
    coverChanges.dispatchEvent(new Event("change"));
  }, [studyCovered, coverChanges]);
  async function run(op, failedNext = undefined) {
    if (!op || waiting.current) return;
    waiting.current = true;
    cancelRecovery();
    retry.current = op;
    setFocusError(null);
    setError(previous => previous?.studyNext || previous?.openingAdvance ? previous : null);
    setPending(true);
    try { await op(failedNext); retry.current = null; setError(null); }
    catch (error) {
      if (error instanceof SavedStudyDecision) retry.current = refreshOpening;
      setError(error);
      setEpoch((n) => n + 1);
    }
    finally { waiting.current = false; setPending(false); }
  }
  const retryPreparedNext = useEffectEvent((op, failure) => { void run(op, failure); });
  const nextUnavailable = error?.studyNext && [
    "study_preparing", "writer_busy", "study_preparation_unavailable", "study_unavailable",
  ].includes(error.code);
  const retryWindow = error?.nextRecovery ?? error?.openingRecovery;
  const retryDelay = retryWindow && nextRetryDelaysMs[Math.min(retryWindow.retries, nextRetryDelaysMs.length - 1)];
  useEffect(() => {
    const dataset = error?.studyNext?.dataset ?? error?.openingAdvance?.dataset;
    const op = retry.current;
    if (retryDelay === undefined || pending || staleDataset || dataset !== recoveryDataset || !op) return;
    let timer;
    let active = true;
    const currentAdvance = () => !error?.openingAdvance ||
      (shownCard.current?.dataset === dataset &&
       shownCard.current?.opening?.run === error.openingAdvance.run &&
       shownCard.current?.opening?.revision === error.openingAdvance.revision);
    // Guarded retries are fenced by Queue, even if a disposable poll is stale.
    const scopeChanged = () => !error?.studyNext?.handoff && focusRequestFor(dataset) !== retryWindow.focusRequest;
    function schedule() {
      clearTimeout(timer);
      if (!active || !mounted.current || retry.current !== op || !hasCurrentDataset(dataset) || !currentAdvance()) return;
      if (scopeChanged()) {
        setError(current => current === error ? { ...error, nextRecovery: undefined, openingRecovery: undefined } : current);
        return;
      }
      if (document.hidden || covered.current || actionMenuShown.current || waiting.current) return;
      timer = setTimeout(() => {
        if (!active || !mounted.current || retry.current !== op || !hasCurrentDataset(dataset) || !currentAdvance()) return;
        if (document.hidden || covered.current || actionMenuShown.current || waiting.current ||
            scopeChanged()) {
          schedule();
          return;
        }
        retryPreparedNext(op, error);
      }, retryDelay);
    }
    schedule();
    document.addEventListener("visibilitychange", schedule);
    return () => {
      active = false;
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", schedule);
    };
  }, [error, retryWindow, retryDelay, pending, studyCovered, actionMenuOpen, staleDataset, recoveryDataset, focus?.request]);
  function dismissStudyNotice() {
    if (noticeId.current === null) return;
    dismiss(noticeId.current);
    noticeId.current = null;
  }
  function invalidateDataset(dataset, autoRefresh = false) {
    if (!mounted.current || recoveryBasis.current !== dataset) return;
    const known = staleBasis.current;
    if (known?.dataset === dataset && (!autoRefresh || known.autoRefresh)) return;
    const stale = { dataset, autoRefresh };
    staleBasis.current = stale;
    cancelRecovery();
    focusContextBasis.current = null;
    rememberFocus(null);
    setFocusAvailability(null);
    setFocusStatusFailed(false);
    dismissStudyNotice();
    setStaleDataset(stale);
    setLastTactic(null);
    setLastTacticNote(null);
    setNoteAddress(null);
  }
  function clearStaleDataset() {
    staleBasis.current = null;
    setStaleDataset(null);
  }
  function setDataset(dataset) {
    if (recoveryBasis.current === dataset) return;
    cancelRecovery();
    clearStaleDataset();
    dismissStudyNotice();
    const firstDataset = !recoveryBasis.current;
    recoveryBasis.current = dataset;
    setPendingContinuation(null);
    setFocusError(null);
    focusContextBasis.current = null;
    rememberFocus(null);
    // The launch receipt already identifies this retry. Observing the same
    // focus later is not a change of scope. Only a status read supplies facts.
    if (firstDataset && openingFocusSelection?.dataset === dataset && openingFocusSelection.focusRequest) {
      focusBasis.current = { dataset, request: openingFocusSelection.focusRequest };
    }
    setFocusAvailability(null);
    setFocusStatusFailed(false);
    setLastTactic(null);
    setLastTacticNote(null);
    setNoteAddress(null);
    recoveryCursors.current = {};
    setRecoveryDataset(dataset);
    setRecoveryError(null);
    setQueuedNext(queued => (queued?.leave?.dataset ?? queued?.dataset) === dataset ? queued : null);
    const edit = pendingEditNotice.current;
    if (edit?.dataset === dataset) {
      pendingEditNotice.current = null;
      noticeId.current = notify(edit.requeued
        ? "Repertoire move saved. Study reset the missed position and added it back to your queue."
        : "Repertoire move saved.");
    }
  }
  function confirmDataset(dataset, staleAtStart) {
    if (staleAtStart && staleBasis.current === staleAtStart) clearStaleDataset();
    setDataset(dataset);
  }
  function showCard(view) {
    if (view) setDataset(view.dataset);
    shownCard.current = view;
    setCard(view);
    if (view?.result || view?.puzzle?.result) {
      const { dataset, attempt, fen } = view;
      setLastTactic(previous => previous?.dataset === dataset && previous.attempt === attempt
        ? previous : { dataset, attempt, position: positionIdentity(fen) });
    }
    setLoaded(true);
    refreshStudySummaries();
  }
  async function adoptView(view, resolvedDecision) {
    if (!mounted.current) return;
    showCard(view);
    if (view && studyDecision(view) !== resolvedDecision) {
      retry.current = () => recoverDisplayed(view);
      await retry.current();
    }
    if (shownCard.current && !returningFromEdit(shownCard.current)) editedReturn.current = null;
  }
  function requireEditedDataset(dataset) {
    if (editedReturn.current && dataset !== editedReturn.current) {
      throw new Error("Repertoire move saved. The edited dataset is no longer active. Select Study to use the current dataset.");
    }
  }
  async function refreshDataset() {
    const staleAtStart = staleBasis.current;
    return loadRequiredView("context", payload => {
      const dataset = payload?.dataset;
      if (typeof dataset !== "string" || !dataset) throw new Error("Study context was unavailable. Retry.");
      requireEditedDataset(dataset);
      if (mounted.current) confirmDataset(dataset, staleAtStart);
      return dataset;
    });
  }
  async function refreshOpening(resolvedDecision) {
    // Once a command hands off to Current, a read failure retries this refresh.
    retry.current = () => refreshOpening(resolvedDecision);
    const view = await loadCurrent();
    await adoptView(view, resolvedDecision);
    if (view === null && mounted.current) await refreshDataset();
  }
  async function requestNext(payload, failedNext) {
    const previous = failedNext?.nextRecovery;
    const retries = previous ? previous.retries + 1 : 0;
    const focusRequest = previous ? previous.focusRequest : focusRequestFor(payload.dataset);
    let body;
    try {
      const endpoint = tacticBacklog ? `study/next?source=${tacticBacklog.source}` : "study/next";
      body = await selectionAttempt(endpoint, payload);
    } catch (error) {
      if (error.code === "stale_dataset") invalidateDataset(payload.dataset);
      error.studyNext = payload;
      if (retryableDelivery(error) || (error.code === "study_unavailable" && retries < 2)) error.nextRecovery = { retries, focusRequest };
      throw error;
    }
    try { return decodeStudyReply(body, payload.dataset); }
    catch (error) { error.studyNext = payload; throw error; }
  }
  function hasCurrentDataset(dataset) {
    return dataset === recoveryBasis.current && staleBasis.current?.dataset !== dataset;
  }
  function recordNextResult(view, dataset) {
    setResuming(false);
    if (view === null) editedReturn.current = null;
    const day = counts?.latest.dataset === dataset ? counts.latest.day : null;
    setEmptyResult(view === null ? { dataset, day } : null);
  }
  async function loadNext(payload, failedNext) {
    if (!hasCurrentDataset(payload.dataset)) {
      await resumeStudy();
      return;
    }
    let view;
    try {
      view = await requestNext(payload, failedNext);
    } catch (error) {
      if (payload.handoff && error.code === "focus_changed") {
        if (mounted.current && hasCurrentDataset(payload.dataset)) {
          rememberFocus(null);
          setFocusError(error.message);
          setFocusStatusAttempt(attempt => attempt + 1);
        }
        return;
      }
      if (error.code === "stale_dataset") retry.current = resumeStudy;
      throw error;
    }
    if (!mounted.current || !hasCurrentDataset(payload.dataset)) return;
    recordNextResult(view, payload.dataset);
    await adoptView(view);
  }
  async function loadOpeningNext(leave, failedNext) {
    retry.current = failure => loadOpeningNext(leave, failure);
    const stillPending = await hasOpeningLeave(leave);
    if (!mounted.current) return;
    if (!hasCurrentDataset(leave.dataset)) {
      await resumeStudy();
      return;
    }
    if (!stillPending) {
      await refreshOpening();
      return;
    }
    if (failedNext && focusRequestFor(leave.dataset) !== failedNext.nextRecovery.focusRequest) {
      throw Object.assign(new Error(failedNext.message), failedNext, { nextRecovery: undefined });
    }
    // Journal inspection can outlast a visibility change. Keep the same recovery scope.
    const paused = document.hidden || covered.current || actionMenuShown.current;
    if (failedNext && paused) {
      throw Object.assign(new Error(failedNext.message), failedNext);
    }
    if (paused) {
      setQueuedNext({ leave });
      return;
    }
    attemptedHandoff.current = leave;
    let view;
    try {
      view = await requestNext({ after: null, dataset: leave.dataset }, failedNext);
    } catch (error) {
      if (error.code !== "stale_dataset") throw error;
      attemptedHandoff.current = null;
      retry.current = resumeStudy;
      throw error;
    }
    if (!mounted.current || !hasCurrentDataset(leave.dataset)) return;
    confirmedHandoff.current = leave;
    void cleanHandoff(leave);
    recordNextResult(view, leave.dataset);
    await adoptView(view);
  }
  async function cleanHandoff(leave, signal) {
    const scope = recoveryCursors.current;
    try {
      await finishOpeningHandoff(leave);
    } catch (failure) {
      if (!signal?.aborted && mounted.current && recoveryBasis.current === leave.dataset && recoveryCursors.current === scope) {
        scope.failedLeave = leave;
        setRecoveryError(failure);
      }
    }
  }
  function next(after = null) {
    const payload = { after, dataset: card?.dataset ?? recoveryDataset };
    return run(failure => loadNext(payload, failure));
  }
  const resumeQueuedNext = useEffectEvent(({ leave, ...payload }) => {
    if (!mounted.current || document.hidden || studyCovered || waiting.current ||
        leave && (covered.current || actionMenuShown.current)) return;
    setQueuedNext(null);
    void run(leave ? failure => loadOpeningNext(leave, failure) : failure => loadNext(payload, failure));
  });
  useLayoutEffect(() => {
    if (!queuedNext || studyCovered || pending) return;
    const resume = () => resumeQueuedNext(queuedNext);
    document.addEventListener("visibilitychange", resume);
    resume();
    return () => document.removeEventListener("visibilitychange", resume);
  }, [queuedNext, overlayOpen, studyCovered, actionMenuOpen, pending]);

  async function recoverDisplayed(active) {
    const { dataset } = active;
    let replay;
    let openingIntent;
    if (active.activity_mode === "opening_line") {
      const entry = await nextOpeningAction(dataset, undefined, active.opening);
      if (entry) {
        openingIntent = entry.intent;
        replay = () => deliverOpeningAction(entry, true, invalidateDataset);
      }
    } else if (active.activity_mode === "full_line" && !active.puzzle.result) {
      let entry = await nextPuzzleCommand("study", undefined, dataset, active.puzzle);
      if (!entry) {
        await importPuzzleCommand("study", dataset, active.puzzle);
        entry = await nextPuzzleCommand("study", undefined, dataset, active.puzzle);
      }
      if (entry) replay = () => deliverPuzzleCommand("study", entry.command, undefined, invalidateDataset);
    } else if (active.activity_mode === "single_answer" && !active.result) {
      let entry = await nextSavedAnswer(dataset, undefined, active.attempt);
      if (!entry) {
        await importPredecessorAnswer(dataset, active.attempt);
        entry = await nextSavedAnswer(dataset, undefined, active.attempt);
      }
      if (entry) replay = () => deliverAnswer(entry, active.fen, invalidateDataset);
    }
    if (!mounted.current || !replay) return;
    retry.current = async previousFailure => {
      const focusRequest = previousFailure?.openingRecovery
        ? previousFailure.openingRecovery.focusRequest : focusRequestFor(dataset);
      let view;
      try { view = await replay(); }
      catch (error) {
        classifyOpeningPreparation(error, openingIntent, previousFailure, focusRequest);
        throw error;
      }
      if (!mounted.current) return;
      refreshStudySummaries();
      if (active.activity_mode === "opening_line" && view === null) {
        setQueuedNext({ leave: openingIntent });
        return;
      }
      await refreshOpening(studyDecision(active));
    };
    await retry.current();
  }

  function returningFromEdit(active) {
    return active?.dataset === editedReturn.current && active?.opening?.phase === "changed";
  }

  async function resumeStudy() {
    retry.current = resumeStudy;
    const active = await loadCurrent();
    if (!mounted.current) return;
    const dataset = active?.dataset ?? await refreshDataset();
    const saved = await pendingCardAction(dataset).catch(() => null);
    if (!mounted.current) return;
    if (saved && (saved.action.kind !== "edit" || onEditCard)) {
      let receipt;
      try {
        receipt = await deliverCardAction(saved);
      } catch (error) {
        if (!cardActionRejected(error, saved.action.kind)) throw error;
      }
      if (!mounted.current) return;
      if (acceptCardAction(receipt, dataset)) return;
      if (active) {
        await refreshOpening();
        return;
      }
    }
    if (active) {
      if (tacticBacklog) setResuming(true);
      await adoptView(active);
      if (returningFromEdit(active) && shownCard.current === active) {
        await applyOpeningAction(active, { kind: "leave" });
      }
      return;
    }
    showCard(null);
    if (!mounted.current) return;
    // The accepted Leave handoff uses this same dataset-fenced Next envelope.
    // Current can be empty even while a local journal transaction is unavailable.
    setQueuedNext({ after: null, dataset });
  }

  const recoverOtherCommands = useEffectEvent(async () => {
    const dataset = recoveryDataset;
    let admission;
    const canDeliver = () => !admission?.signal.aborted && mounted.current && recoveryBasis.current === dataset && staleBasis.current?.dataset !== dataset &&
      !waiting.current && !document.hidden && !covered.current;
    if (!dataset || !canDeliver()) return;
    if (recoveryPass.current) {
      recoveryRequested.current = true;
      return;
    }
    recoveryPass.current = true;
    admission = new AbortController();
    recoveryAbort.current = admission;
    const cursors = recoveryCursors.current;
    const parked = cursors.parked ??= new Map();
    const completed = cursors.completed ??= new Set();
    const refreshDatasetAfterRecovery = stale => { if (canDeliver()) invalidateDataset(stale, true); };
    // Scanning, explicit retry and peer reconciliation share each family’s budget.
    const remaining = { answer: recoveryPage, puzzle: recoveryPage, opening: recoveryPage };
    let failure = null;
    let scanComplete = false;
    let moreCommands = false;
    let moreReconciliation = false;
    async function visitParked(cursor, limit, retry = false) {
      let visited = 0;
      while (visited < limit && canDeliver()) {
        let next = cursor.next ?? cursor.entries.next();
        if (next.done && retry) {
          cursor.entries = parked.entries();
          next = cursor.entries.next();
        }
        if (next.done) return { visited, exhausted: true };
        const [key, entry] = next.value;
        if (!remaining[entry.kind]) {
          cursor.next = next;
          break;
        }
        cursor.next = null;
        remaining[entry.kind] -= 1;
        visited += 1;
        try {
          const pending = await entry.pending();
          if (!canDeliver()) { cursor.next = next; return { visited: visited - 1, exhausted: false }; }
          if (!pending) parked.delete(key);
          else if (retry && !entry.applies()) {
            try { await entry.deliver(refreshDatasetAfterRecovery); if (canDeliver()) refreshStudySummaries(); }
            catch { /* Failed delivery stays parked for another deliberate retry. */ }
          }
        } catch (error) {
          if (!canDeliver()) { cursor.next = next; return { visited: visited - 1, exhausted: false }; }
          failure ??= error;
        }
      }
      return { visited, exhausted: false };
    }
    async function reconcileParked() {
      const cursor = cursors.reconciliation ??= { entries: parked.entries(), remaining: parked.size };
      const progress = await visitParked(cursor, Math.min(recoveryPage, cursor.remaining));
      // Completed inspections advance the iterator even if a later inspection
      // was interrupted. Retain that progress and retry only the held entry.
      cursor.remaining = progress.exhausted ? 0 : Math.max(0, cursor.remaining - progress.visited);
    }
    const retryRequested = cursors.retryRequested;
    const reconcileFirst = cursors.reconcileFirst && !retryRequested;
    try {
      if (retryRequested) {
        cursors.retryRequested = false;
        cursors.reconciliation = undefined;
        cursors.retryPosition ??= { entries: parked.entries() };
        await visitParked(cursors.retryPosition, Math.min(recoveryPage, parked.size), true);
      }
      if (reconcileFirst) await reconcileParked();
      const recover = async (kind, read, { keyFor, applies, deliver, pending, prepare }) => {
        if (!canDeliver() || completed.has(kind)) return;
        if (!remaining[kind]) {
          moreCommands = true;
          return;
        }
        let prepared = true;
        try {
          if (prepare) {
            // Reserve before the journal transaction. It reports metadata-only
            // work so the caller can return the reservation without a callback.
            remaining[kind] -= 1;
            const inspected = await prepare(admission.signal);
            if (!inspected) remaining[kind] += 1;
          }
        } catch (error) {
          if (!admission.signal.aborted) failure ??= error;
          prepared = false;
        }
        try {
          while (remaining[kind] && canDeliver()) {
            const previousCursor = cursors[kind];
            const entry = await read(previousCursor);
            if (!canDeliver()) return;
            cursors[kind] = entry;
            if (!entry) {
              if (prepared) completed.add(kind);
              return;
            }
            remaining[kind] -= 1;
            if (applies(entry)) continue;
            const key = JSON.stringify([kind, keyFor(entry)]);
            if (parked.has(key)) continue;
            let staleDuringDelivery = false;
            const replay = async () => {
              await deliver(entry, stale => {
                if (canDeliver()) staleDuringDelivery = true;
                refreshDatasetAfterRecovery(stale);
              });
              if (canDeliver()) refreshStudySummaries();
            };
            let failed = false;
            try { await replay(); }
            catch { failed = true; }
            if (failed || staleDuringDelivery) {
              // A failure delivered to an obsolete pass remains in the
              // journal; the fresh pass must decide whether to retry it.
              const currentStale = staleDuringDelivery && recoveryBasis.current === dataset && cursors === recoveryCursors.current;
              if (canDeliver() || currentStale) parked.set(key, {
                kind,
                applies: () => applies(entry),
                deliver: refresh => deliver(entry, refresh),
                pending: () => pending(entry),
              });
              if (currentStale) setRecoveryError(true);
              if ((canDeliver() || currentStale) && cursors.reconciliation) cursors.reconciliation.remaining += 1;
            }
            if (!canDeliver()) { if (!staleDuringDelivery) cursors[kind] = previousCursor; return; }
          }
          if (canDeliver()) moreCommands = true;
        } catch (error) { failure ??= error; }
      };
      await recover("answer", after => nextSavedAnswer(dataset, after), {
        keyFor: answerKey,
        applies: entry => answerDecision(shownCard.current, entry),
        deliver: (entry, refresh) => deliverAnswer(entry, undefined, refresh),
        pending: hasPendingAnswer,
        prepare: signal => importPredecessorAnswer(dataset, undefined, signal),
      });
      await recover("puzzle", after => nextPuzzleCommand("study", after?.key, dataset), {
        keyFor: entry => entry.key,
        applies: entry => puzzleDecision(shownCard.current, entry.command.intent),
        deliver: (entry, refresh) => deliverPuzzleCommand("study", entry.command, undefined, refresh),
        pending: entry => hasPendingPuzzleCommand("study", entry.command),
        prepare: signal => importPuzzleCommand("study", dataset, undefined, signal),
      });
      await recover("opening", after => nextOpeningAction(dataset, after), {
        keyFor: entry => openingKey(entry.intent),
        applies: entry => openingDecision(shownCard.current, entry.intent),
        deliver: (entry, refresh) => deliverOpeningAction(entry, true, refresh),
        pending: entry => hasPendingOpeningAction(entry.intent),
      });
      // Reconciliation visits each parked entry once per sweep. If a scan
      // used its budget, give reconciliation the first turn on the next pass.
      if (!reconcileFirst && canDeliver()) await reconcileParked();
      moreReconciliation = Boolean(cursors.reconciliation?.remaining);
      if (canDeliver()) {
        const leave = await savedOpeningLeave(dataset);
        if (!canDeliver()) return;
        scanComplete = completed.size === 3;
        if (leave && sameHandoff(cursors.failedLeave, leave) && !retryRequested) return;
        cursors.failedLeave = undefined;
        if (!leave) return;
        if (sameHandoff(confirmedHandoff.current, leave)) {
          await cleanHandoff(leave, admission.signal);
          return;
        }
        if (sameHandoff(attemptedHandoff.current, leave)) return;
        // Use the addressed acknowledgement's own reader. A parked
        // recovery probe cannot occupy the foreground Study reader.
        const successor = await readView("study/opening-handoff?" + new URLSearchParams({ dataset, run: leave.run, revision: leave.revision }));
        if (!canDeliver()) return;
        if (typeof successor !== "boolean") throw new Error("Opening handoff status was incomplete.");
        if (successor) await cleanHandoff(leave, admission.signal);
        else setQueuedNext({ leave });
      }
    } catch (error) {
      if (error.code === "stale_dataset") refreshDatasetAfterRecovery(dataset);
      else failure ??= error;
    } finally {
      recoveryPass.current = false;
      if (recoveryAbort.current === admission) recoveryAbort.current = null;
      if (admission.signal.aborted) {
        if (retryRequested) cursors.retryRequested = true;
        if (mounted.current && recoveryRequested.current) {
          recoveryRequested.current = false;
          queueMicrotask(() => { void recoverOtherCommands(); });
        }
        return;
      }
      cursors.reconcileFirst = moreReconciliation && !reconcileFirst;
      if (mounted.current && recoveryBasis.current === dataset && cursors === recoveryCursors.current) {
        // An interrupted or partial scan cannot acknowledge an earlier scan failure.
        cursors.scanFailed = Boolean(failure || cursors.scanFailed && !(scanComplete && canDeliver()));
        setRecoveryError(Boolean(cursors.scanFailed || parked.size || cursors.failedLeave));
      }
      if ((moreCommands || moreReconciliation) && canDeliver()) {
        queueMicrotask(() => { void recoverOtherCommands(); });
      } else {
        completed.clear();
        if (!moreReconciliation) cursors.reconciliation = undefined;
        if (mounted.current && recoveryRequested.current) {
          recoveryRequested.current = false;
          if (!failure || cursors.retryRequested || recoveryBasis.current !== dataset) queueMicrotask(() => { void recoverOtherCommands(); });
        }
      }
    }
  });
  useEffect(() => {
    if (!recoveryDataset) return;
    const recover = () => { if (document.hidden) cancelRecovery(); else void recoverOtherCommands(); };
    window.addEventListener("focus", recover);
    document.addEventListener("visibilitychange", recover);
    return () => {
      window.removeEventListener("focus", recover);
      document.removeEventListener("visibilitychange", recover);
    };
  }, [recoveryDataset]);
  useEffect(() => {
    if (!pending && !queuedNext && !studyCovered) void recoverOtherCommands();
  }, [recoveryDataset, pending, queuedNext, studyCovered]);
  useLayoutEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      cancelRecovery();
      requiredRead.current?.abort();
    };
  }, []);
  useEffect(() => { void run(resumeStudy); }, []);
  const requiredReadUnavailable = error instanceof StudyReadUnavailable;
  const reconnectStudy = useEffectEvent(() => {
    if (!(error instanceof StudyReadUnavailable) || document.hidden || covered.current || waiting.current) return;
    void run(retry.current);
  });
  useEffect(() => {
    if (!requiredReadUnavailable) return;
    const reconnect = () => reconnectStudy();
    const stopWatching = watchStudyAvailability(coverChanges, reconnect);
    window.addEventListener("online", reconnect);
    return () => {
      stopWatching();
      window.removeEventListener("online", reconnect);
    };
  }, [requiredReadUnavailable, coverChanges]);
  const refreshStaleDataset = useEffectEvent(() => { void run(resumeStudy); });
  useEffect(() => {
    if (staleDataset?.autoRefresh && !pending && (!error || nextUnavailable)) refreshStaleDataset();
  }, [staleDataset, pending, error, nextUnavailable]);
  const singleCorrection = card?.result?.correction;
  const correctingSingle = Boolean(singleCorrection?.guide);
  const correctiveMove = useCorrectionMove({ dataset: card?.dataset, activity: card?.attempt, correction: singleCorrection,
    endpoint: "study/answer-correction", onView: correction => showCard({...card, result: {...card.result, correction}}) });
  const singleOutcome = correctingSingle ? "wrong" : singleCorrection ? "corrected" : card?.result?.rating === "Good" ? "correct" : null;
  const singleCue = useLearningFeedback(singleOutcome ? `${attemptKey}/${singleCorrection?.step ?? ""}` : null,
    singleOutcome, pending || studyCovered || actionMenuOpen || Boolean(error || staleDataset) || correctiveMove.pending);
  const correctSingle = card?.result?.rating === "Good";
  useSuccessContinuation(correctSingle ? attemptKey : null, pending || studyCovered || actionMenuOpen || Boolean(error || staleDataset),
    () => next(card.attempt));

  useEffect(() => {
    function advanceOnSpace(event) {
      const button = nextButton.current;
      if (studyCovered || actionMenuOpen || !button || button.disabled || event.defaultPrevented || event.isComposing ||
          event.code !== "Space" || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
      const target = event.target;
      if (target instanceof HTMLElement && target !== button &&
          (target.isContentEditable || target.closest("button, a[href], input, select, textarea, summary, [role=button], [data-board-playable]"))) return;
      event.preventDefault();
      if (!event.repeat) button.click();
    }
    window.addEventListener("keydown", advanceOnSpace);
    return () => window.removeEventListener("keydown", advanceOnSpace);
  }, [studyCovered, actionMenuOpen]);

  function answer(played) {
    if (waiting.current) return;
    const intent = answerIntent({ attempt: card.attempt, dataset: card.dataset, played });
    let saved;
    run(async () => {
      if (!saved) {
        if (played) setSubmitted({ key: attemptKey, move: played });
        try {
          saved = await saveAnswer(intent);
        } catch (error) {
          setSubmitted(current => current?.key === attemptKey ? null : current);
          throw error;
        }
        if (played) {
          const board = new Chess(card.fen);
          sounds.play(moveCue(play(board, played), board));
        }
      }
      const result = await deliverAnswer(saved, card.fen, invalidateDataset);
      if (!mounted.current) return;
      if (!result) {
        setSubmitted(null);
        await refreshOpening(studyDecision(card));
        return;
      }
      showCard({ ...card, result });
      if (result.display_move && result.display_move !== played) {
        const board = new Chess(card.fen);
        const move = play(board, result.display_move);
        sounds.play(moveCue(move, board));
      }
    });
  }

  function classifyOpeningPreparation(error, intent, previousFailure, focusRequest) {
    if (intent?.action.kind !== "advance" || error.code !== "study_preparing") return;
    const previous = previousFailure?.openingRecovery;
    error.openingAdvance = intent;
    error.openingRecovery = {
      retries: previous ? previous.retries + 1 : 0,
      focusRequest,
    };
  }

  async function applyOpeningAction(active, action, previousFailure) {
    const intent = { dataset: active.dataset, run: active.opening.run, revision: active.opening.revision, action };
    retry.current = failure => applyOpeningAction(active, action, failure);
    const focusRequest = previousFailure?.openingRecovery
      ? previousFailure.openingRecovery.focusRequest : focusRequestFor(intent.dataset);
    let view;
    try {
      view = await openingActionDelivery(intent, active, invalidateDataset)();
    } catch (error) {
      classifyOpeningPreparation(error, intent, previousFailure, focusRequest);
      throw error;
    }
    if (!mounted.current) return;
    if (view === null) {
      invalidateCorrections.current?.();
      setQueuedNext({ leave: intent });
    } else if (view === undefined || view === settledOpeningLeave) {
      await refreshOpening(studyDecision(active));
    } else {
      // The receipt is exact and addresses the same run. Keep its displayed name
      // from the mounted view even when the optional label read is unavailable.
      const { repertoire_label } = active.opening;
      await adoptView(repertoire_label
        ? { ...view, opening: { ...view.opening, repertoire_label } }
        : view);
    }
  }

  function acceptCardAction(receipt, dataset) {
    if (dataset !== recoveryBasis.current) return false;
    if (receipt?.kind === "buried") {
      showCard(null);
      notify("Buried until the next Study day.");
      setQueuedNext({ after: null, dataset });
      return true;
    }
    if (receipt?.kind === "editor") {
      onEditCard?.({ dataset, ...receipt.target, kind: receipt.card_kind });
      return true;
    }
    return false;
  }

  const [marking, setMarking] = useState(false);
  const [failedMark, setFailedMark] = useState(null);
  const markDelivery = useRef(false);
  async function markCard(requested) {
    const dataset = requested?.dataset ?? recoveryBasis.current;
    if (!dataset || markDelivery.current) return;
    markDelivery.current = true;
    setMarking(true);
    let saved;
    try {
      saved = await pendingCardAction(dataset, "mark");
      if (saved) await deliverCardAction(saved);
      if (requested && JSON.stringify(saved?.action) !== JSON.stringify(requested.action)) {
        saved = requested;
        await deliverCardAction(requested);
      }
      if (mounted.current && dataset === recoveryBasis.current) {
        setFailedMark(null);
        if (saved) notify("Added to Marked cards.");
      }
    } catch (error) {
      if (mounted.current && dataset === recoveryBasis.current) {
        const retryable = !cardActionRejected(error);
        setFailedMark(retryable ? (saved ?? requested ?? null) : null);
        notify(retryable ? "Mark is still pending. Study can continue." : error.message);
      }
    } finally {
      markDelivery.current = false;
      if (mounted.current) setMarking(false);
    }
  }

  const recoverMark = useEffectEvent(() => { void markCard(null); });
  useEffect(() => {
    if (recoveryDataset) recoverMark();
  }, [recoveryDataset]);

  function manageCard(kind) {
    if (!card) return;
    const dataset = card.dataset;
    const activity = activityAddress(card);
    let command = cardAction(dataset, { kind, activity, ...(kind === "edit" ? { confirm: false } : kind === "bury" ? { day: card.study_day } : {}) });
    if (kind === "mark") { void markCard(command); return; }
    void run(async () => {
      let receipt;
      try {
        receipt = await deliverCardAction(command);
      } catch (error) {
        if (["stale_attempt", "stale_card_version", "stale_study_day"].includes(error.code)) {
          await refreshOpening();
          return;
        }
        if (error.code !== "card_answer_hidden") throw error;
        if (!window.confirm("Editing reveals the answer. End this exercise without grading unanswered moves and open the editor?")) return;
        command = cardAction(dataset, { kind, activity, confirm: true });
        receipt = await deliverCardAction(command);
      }
      if (mounted.current) acceptCardAction(receipt, dataset);
    });
  }

  const tacticFeedback = useGameTacticFeedback(card, !studyCovered && !staleDataset);
  const moveGlyphs = useMoveGlyphs("study", card?.dataset, card?.attempt, 0,
    card?.activity_mode === "single_answer" && Boolean(card.result) && !studyCovered && !staleDataset);
  const leaving = queuedNext?.leave;
  // The accepted Leave ends the run even when the menu holds Next and the
  // previous board still fills the Study viewport.
  const openingDeparted = opening && leaving?.dataset === card.dataset && leaving.run === opening.run;
  const openingBlocked = pending || openingDeparted || Boolean(staleDataset || error);
  const cardFeedback = useCardFeedback(card, !overlayOpen && (!opening || actionMenuOpen && !studyCovered && !openingBlocked));
  const annotations = cardFeedback && <CardAnnotations
    key={cardFeedback.target.version} annotation={cardFeedback} />;
  const cardActions = unavailable => {
    if (!card) return null;
    const disabled = unavailable || pending || overlayOpen || Boolean(staleDataset || error);
    const actions = <>
      <ActionMenuButton group="card" disabled={disabled} onClick={() => manageCard("bury")}>Bury</ActionMenuButton>
      <ActionMenuButton group="card" icon="mark" disabled={disabled || marking} onClick={() => manageCard("mark")}>Mark</ActionMenuButton>
      {onEditCard && (opening || card.editable === true) &&
        <ActionMenuButton group="card" icon="edit" disabled={disabled} onClick={() => manageCard("edit")}>Edit</ActionMenuButton>}
    </>;
    return opening ? actions : <div className="controls study-card-controls" aria-label="Card actions">{actions}</div>;
  };

  useEffect(() => {
    if (!lastTactic) return;
    // This optional lookup follows a settled result. It can outlive Next and
    // never adds a wait to grading, progression, or the next prompt.
    return visibleRead(async signal => {
      try {
        await checkStudyNoteAddress(lastTactic, signal);
        if (!signal.aborted) setLastTacticNote(lastTactic);
      } catch {
        // An unavailable note or a tactic without a game has no Study effect.
      }
    });
  }, [lastTactic]);

  const atResult = Boolean(card?.result || card?.puzzle?.result);
  const hidesPreviousNote = hidesTacticNote(card, lastTacticNote);
  const activeNote = lastTacticNote?.dataset === recoveryDataset && !staleDataset && !hidesPreviousNote && lastTacticNote;
  const showingTacticResult = atResult && activeNote && card.attempt === activeNote.attempt;
  const noteButton = activeNote && <ActionMenuButton group="session" icon="note" disabled={overlayOpen || pending}
    onClick={() => setNoteAddress(activeNote)}>{showingTacticResult ? "Add note" : "Last tactic note"}</ActionMenuButton>;
  const actionIdentity = JSON.stringify([recoveryDataset, opening ? attemptKey : studyDecision(card), focus?.request, focus?.day]);
  const openingAttention = opening && ((Boolean(error) && !requiredReadUnavailable && retryDelay === undefined || failedMark || recoveryError || focusError)
    ? "Study action needs attention"
    : opening.phase === "changed" ? "Next card available"
    : opening.phase === "correction" ? "Correction available"
    : opening.repertoire_nudge ? "Repertoire reminder available" : undefined);
  const analysisControls = (reveal,locked=false) => analysis.controls(reveal,
    locked || pending || studyCovered || Boolean(error || queuedNext || correctiveMove.pending));
  const withNote = exercise => <>
  {analysis.opened && !overlayOpen && <CardAnalysis opened={analysis.opened} close={analysis.close} sounds={sounds}
    onEditCard={onEditCard} onAuthor={onAuthor} showLichess={showLichessAnalysis}
    onRemoved={() => { analysis.close(); void run(resumeStudy); }} />}
  {/* Core may still measure and draw the previous move after analysis opens. */}
  <div aria-hidden={analysis.opened ? true : undefined} inert={Boolean(analysis.opened)}
    style={analysis.opened ? {
      position: "absolute", inset: 0, width: "100%", overflow: "clip", visibility: "hidden", pointerEvents: "none",
    } : { display: "contents" }}>
  <MistakeSaveJournal dataset={staleDataset ? null : recoveryDataset}
    reviewAvailable={loaded && card === null && !queuedNext && !pending && !error && !studyCovered && !actionMenuOpen && !returningToStudy}>
    <FloatingActionMenu enabled={Boolean(opening) || !desktop && !tacticBacklog} label="Study actions"
    identity={actionIdentity} covered={studyCovered || !opening && Boolean(staleDataset)} groups={studyActionGroups}
    open={actionMenuOpen} onOpenChange={changeActionMenu} attention={openingAttention}
    side="right">
    {exercise}
  </FloatingActionMenu>{noteAddress && !hideOpenNote &&
    <PositionNote key={`${noteAddress.dataset}/${noteAddress.attempt}`}
      address={noteAddress} onOpenGame={onOpenGame} onClose={() => setNoteAddress(null)} />}
  </MistakeSaveJournal></div></>;
  const savedCommandRecovery = <>
    {failedMark && <div role="status">Mark is pending.{" "}
      <button disabled={marking || overlayOpen} onClick={() => markCard(failedMark)}>Retry Mark</button>
    </div>}
    {recoveryError && <div role="status">
      A saved Study command is still pending.{" "}
      <button disabled={pending || overlayOpen || Boolean(staleDataset)}
        onClick={() => { recoveryCursors.current.retryRequested = true; void recoverOtherCommands(); }}>Retry saved command</button>
    </div>}
  </>;
  const countsUpdating = countsReadState === "updating" ||
    countsReadState === "ready" && (!counts?.fresh || partialFields.length > 0);
  const nextPreparing = retryDelay !== undefined;
  const summaryStatus = nextPreparing ? (error.code === "study_preparing" ? (error.openingAdvance ? "Preparing the next move…" : "Preparing the next card…") : "Reconnecting to Study…")
    : generalSummary && (countsUpdating || corrections.state === "updating") ? "Updating counts…"
      : generalSummary && countsReadState === "unavailable" ? (displayCounts ? "Showing last reported counts" : "Counts unavailable")
        : null;
  const readStatus = requiredReadUnavailable
    ? <div role="alert">{error.message}{" "}
      <button disabled={pending || studyCovered} onClick={() => run(retry.current)}>Retry</button>
    </div>
    : reconnectingRead ? <p role="status">Reconnecting to Study…</p> : null;
  const returningToStudy = returningFromEdit(card);
  const heading = <>
    <div className="study-title-row">
      {tacticBacklog ? <h2>{tacticBacklog.label}</h2> : <h1>Study</h1>}
      {!tacticBacklog && <div className="study-queue-summary">
        {!focus && <div className="study-counts">
          {displayCounts && <div className="study-totals">
            <span><strong>{formatStudyCount(displayCounts.new)}</strong> new</span>
            <span className="count-separator" aria-hidden="true"> · </span>
            <span><strong>{formatStudyCount(displayCounts.reviews)}</strong> {displayCounts.reviews === 1 ? "review" : "reviews"}</span>
            <span className="count-separator" aria-hidden="true"> · </span>
            <span><strong>{formatStudyCount(displayCounts.captured)}</strong> captured {displayCounts.captured === 1 ? "puzzle" : "puzzles"}</span>
            <span className="count-separator" aria-hidden="true"> · </span>
            <span><strong>{formatStudyCount(displayCounts.games)}</strong> game {displayCounts.games === 1 ? "puzzle" : "puzzles"}</span>
          </div>}
          {generalSummary && <div className="study-opening-corrections">{openingCorrectionLabel(corrections)}
            {nextPreparing && corrections.state === "updating" && corrections.confirmed !== undefined && " (updating)"}
          </div>}
          {summaryStatus && <div className="study-count-status">{summaryStatus}</div>}
        </div>}
        {!focus && !editedReturn.current && <StudyAddNew key={recoveryDataset} day={counts?.latest.day} dataset={recoveryDataset}
          ready={!staleDataset && Boolean(freshCounts)}
          canSubmit={() => matchesStudyDataset(recoveryDataset) && !covered.current}
          refreshCounts={invalidateCounts} />}
        {onMarkedCards && <ActionMenuButton group="session" disabled={pending || overlayOpen || !recoveryDataset}
          onClick={() => onMarkedCards(recoveryDataset)}>Marked cards</ActionMenuButton>}
      </div>}
    </div>
    {card && !returningToStudy && readStatus}
    {(focus || tacticBacklog) && nextPreparing &&
      <div className="study-count-status">{summaryStatus}</div>}
    {tacticBacklog && resuming && card && <p>Continuing your active Study card before the backlog.</p>}
    {!opening && savedCommandRecovery}
    {noteButton && !showingTacticResult && <div className="controls">{noteButton}</div>}
  </>;
  const focusControls = <>
    {focusError && <p role="alert">{focusError}</p>}
    {continuation && <button disabled={pending || stoppingFocus}
      onClick={() => deliverContinuation(continuation)}>Retry continuation</button>}
    {focusStatusFailed && <p role="status">Could not check focused Study. {opening && "You can still play the move on this board. "}{" "}
      <button onClick={() => setFocusStatusAttempt(attempt => attempt + 1)}>Retry focused study status</button></p>}
    {focus && !continuation && <section className="study-action" aria-label="Focused opening study">
      <h2>{focusName ? `Learning new moves from ${focusName}`
        : focus.scope?.line ? "Learning new moves from a saved line" : "Learning new moves from a repertoire"}</h2>
      {focus.paused && <p>New opening moves are paused in Settings.</p>}
      {!focus.paused && !focus.remaining_slots && scopeUnseen !== false &&
        <p>Today’s new-opening allowance is used. Add a slot to continue.</p>}
      <div className="controls">
        <StudyAddNew key={focus.dataset} day={focus.day} dataset={focus.dataset} ready canSubmit={canChangeFocus} refreshCounts={invalidateCounts}
          focusRequest={focus.request} needsSlot={!focus.paused && !focus.remaining_slots && scopeUnseen !== false}
          onAdded={count => { if (count > 0 && !shownCard.current) void next(); }} />
        <ActionMenuButton group="session" onClick={() => stopOpeningFocus()} disabled={stoppingFocus}>End focused study</ActionMenuButton>
      </div>
    </section>}
  </>;
  const continuationError = error && !requiredReadUnavailable && !nextPreparing && (nextUnavailable
    ? retryDelay === undefined
      ? <div role="alert">Study can’t load another card right now.{" "}
        <button disabled={pending} onClick={() => run(retry.current)}>Retry next card</button>
      </div>
      : null
    : <div className="error" role="alert">{error.message}{" "}
      <button disabled={pending} onClick={() => run(retry.current)}>{error.studyNext ? "Retry next card" : "Retry"}</button>
    </div>);
  if (returningToStudy) return withNote(<ExerciseLayout label="Study" top={heading}
    board={<div className="study-board-wait">
      {readStatus || continuationError || <p role="status">Returning to Study…</p>}
    </div>}>
    {focusControls}
  </ExerciseLayout>);
  if (card?.contrast) return withNote(<>
    {heading}
    {continuationError}
    {focusControls}
    <ContrastExercise analysisControls={analysisControls} key={card.dataset + "/" + card.contrast.id + "/" + epoch} view={card}
      held={studyCovered || actionMenuOpen || pending || Boolean(staleDataset || error || queuedNext)}
      onView={result => { if (hasCurrentDataset(card.dataset)) showCard({ ...result, activity_mode: "contrast" }); }}
      onRefresh={() => { setEpoch(n => n + 1); void run(resumeStudy); }}
      onFinish={() => {
        showCard(null);
        setQueuedNext({ after: null, dataset: card.dataset });
      }} />
  </>);
  if (opening) return withNote(<>
    <OpeningLineBoard analysisControls={analysisControls} key={`${card.dataset}/${opening.run}`} card={card} heading={heading} sounds={sounds}
      blocked={openingBlocked} overlay={studyCovered} nextButton={nextButton}
      actionsOpen={actionMenuOpen} playbackDelayMs={playbackDelayMs} cardActions={cardActions}
      send={action => run(() => applyOpeningAction(card, action))} />
    {(error || failedMark || recoveryError) && <ActionMenuSlot group="exercise">{continuationError}{savedCommandRecovery}</ActionMenuSlot>}
    {(focus || focusStatusFailed) && <ActionMenuSlot group="session" keepOpen>{focusControls}</ActionMenuSlot>}
    {actionMenuOpen && annotations && <ActionMenuSlot group="card" keepOpen>{annotations}</ActionMenuSlot>}
  </>);
  const canAnalyze = showLichessAnalysis && !studyCovered && !staleDataset;
  if (card?.activity_mode === "full_line") return withNote(<PuzzleBoard analysisControls={analysisControls} key={`${card.dataset}/${card.puzzle.play}`} view={card.puzzle} scope="study" sounds={sounds} tacticFeedback={tacticFeedback} allowDemonstration
    onView={(puzzle) => run(() => adoptView({ ...card, puzzle }))}
    onRefresh={() => run(refreshOpening)}
    onStaleDataset={invalidateDataset}
    heading={heading} cardActions={cardActions}
    onSolved={() => {
      if (card.puzzle.payoff) {
        const payoff = payoffDescription(card.puzzle.solution);
        noticeId.current = notify(payoff.payoff ?? payoff.notation.split(" ").at(-1), tacticPayoffNoticeMs);
      }
      return next(card.attempt);
    }}
    blocked={pending || Boolean(noteAddress || error || staleDataset)} holdContinuation={studyCovered}
    pauseContinuation={actionMenuOpen}
    continuation={<>{showingTacticResult && noteButton}
      {canAnalyze && card.puzzle.result && <ActionMenuSlot group="exercise">
        <LichessAnalysis route={card.puzzle.solution} color={card.puzzle.color} />
      </ActionMenuSlot>}
      {card.puzzle.result?.rating === "Again" &&
      <button ref={nextButton} className="primary" aria-keyshortcuts="Space" title="Next card (Space)"
        disabled={pending || Boolean(error || staleDataset)} onClick={() => next(card.attempt)}>Next card</button>}</>}>
    {continuationError}
    {annotations}
  </PuzzleBoard>);

  const feedback = card?.result && answerPresentation(card.fen, card.result.answers, card.result.display_move);
  const game = singleCorrection ? new Chess(singleCorrection.fen) : feedback?.game ?? (card && new Chess(card.fen));
  const movePrompt = game?.turn() === "w" ? "White to move" : "Black to move";
  const submittedGlyphs = remainingSubmittedGlyphs(moveGlyphs, tacticFeedback);
  const displayed = card?.result?.display_move;
  const awaitingResult = !card?.result && submitted?.key === attemptKey ? submitted.move : undefined;
  const boardMove = displayed ?? awaitingResult;
  const lastMove = correctingSingle ? undefined : boardMove ? [boardMove.slice(0, 2), boardMove.slice(2, 4)] : undefined;
  if (boardMove && !feedback) play(game, boardMove);
  const board = card && <ChessBoard look={look} game={game} legal={correctingSingle ? [singleCorrection.guide] : card.legal} orientation={card.color} learnerColor={card.color}
    feedbackOverlay={singleCue.overlay} identity={`study-${card.attempt}-${epoch}`} locked={studyCovered || pending || Boolean(error || staleDataset) || Boolean(card.result && !correctingSingle) || Boolean(awaitingResult) || correctiveMove.pending || correctingSingle && singleCue.waiting}
    badges={feedback && !studyCovered && !staleDataset ? boardGlyphs(lastMove, game, moveGlyphs?.move) : null}
    lastMove={lastMove} shapes={correctingSingle ? moveShapes(singleCorrection.guide) : singleCorrection ? [] : [...(feedback?.shapes ?? []), ...(tacticFeedback?.shapes ?? [])]}
    retainMoveOnLock={Boolean(awaitingResult)}
    onRejectedMove={() => sounds.play("illegal")}
    onMove={correctingSingle ? correctiveMove.move : card.result || awaitingResult ? undefined : answer} />;
  const waitingForCard = !card && (!loaded || queuedNext || pending || error?.studyNext);
  const boardPlaceholder = waitingForCard && (!error || requiredReadUnavailable || error.studyNext);
  const boardArea = boardPlaceholder ? <div className="study-board-wait">
    {readStatus || continuationError || <p role="status">{loaded ? "Checking for study cards…" : "Loading Study…"}</p>}
  </div> : board;
  return withNote(<ExerciseLayout label="Study" board={boardArea} top={heading} detailIdentity={card?.attempt}>
    {focusControls}
    {!boardPlaceholder && continuationError}
    {!boardPlaceholder && loaded && !card && readStatus}
    {!waitingForCard && loaded && !card && !error && !continuation && <div className="study-action">
      <p role="status">{waitingForRetry
        ? "This line is waiting for a retry. Complete other cards before trying the missed move again."
        : focus && scopeUnseen === false ? "You’ve learned the available moves in this selection."
        : emptyResult?.dataset !== recoveryDataset ? "Check whether study cards are ready."
        : tacticBacklog ? "No puzzles in this group are ready for review or learning right now."
        : !focus ? "No study cards are ready now."
        : !scopeStatus ? "Availability for this selection is unknown. Check again."
        : "No new moves from this selection are ready now."}</p>
      <div className="controls">
        {focus?.scope?.line && <>
          <button className="primary" disabled={pending || stoppingFocus}
            onClick={() => continueFocus(false)}>Continue with this repertoire</button>
          <button disabled={pending || stoppingFocus}
            onClick={() => continueFocus(true)}>Continue with Daily Study</button>
        </>}
        <button onClick={() => {
          if (focus) setFocusAvailabilityAttempt(attempt => attempt + 1);
          void next();
        }} disabled={pending || stoppingFocus || Boolean(staleDataset)}>Check again</button>
        {onDrill && focus?.scope && !waitingForRetry && scopeUnseen === false && <button className="primary" onClick={() => onDrill({
          dataset: focus.dataset, repertoire: focus.scope.repertoire, color: focus.scope.color,
          line: focus.scope.line, name: focusName ?? (focus.scope.line ? "Saved line" : "Entire repertoire"),
        })}>Drill learned moves</button>}
        {onLearn && <button onClick={onLearn}>Learn a saved opening</button>}
        {onAddOpening && <button onClick={onAddOpening}>Add an opening</button>}
        {onBrowseTactics && <button onClick={onBrowseTactics}>Browse tactics</button>}
        {onCapture && <button onClick={onCapture}>Capture puzzle</button>}
      </div>
    </div>}
    {analysisControls(() => answer(null), Boolean(awaitingResult))}
    {card && <>
      {card.result ? <TacticHeading key={JSON.stringify([card.dataset, card.attempt])}
        dataset={card.dataset} attempt={card.attempt} receiptTitle={card.result.feedback_title}
        visible={!studyCovered && !staleDataset} /> : <h2>{movePrompt}</h2>}
      {singleCorrection && !correctingSingle && singleCue.waiting ? <p role="status">Correction complete</p> : correctingSingle ? <><p role="status">Correct the move: {play(new Chess(singleCorrection.fen), singleCorrection.guide).san}</p>{correctiveMove.error}</> : card.result ? <ExerciseFeedback fen={card.fen} answers={card.result.answers} rating={card.result.rating}>
        {showingTacticResult && noteButton}
        {canAnalyze && <ActionMenuSlot group="exercise">
          <LichessAnalysis route={{ fen: card.fen, moves: [card.result.display_move] }} color={card.color} />
        </ActionMenuSlot>}
        {!correctSingle && <button ref={nextButton} className="primary" aria-keyshortcuts="Space" title="Next card (Space)"
          disabled={pending || Boolean(error || staleDataset)} onClick={() => next(card.attempt)}>Next card</button>}
      </ExerciseFeedback> : <div className="controls">
        <ActionMenuButton group="exercise" icon="reveal" disabled={pending || Boolean(error || staleDataset)}
          onClick={() => answer(null)}>Reveal answer</ActionMenuButton>
      </div>}
      {submittedGlyphs.length > 0 &&
        <p className="feedback">Played in Study <MoveGlyphs glyphs={submittedGlyphs} /></p>}
      <GameTacticComparison feedback={tacticFeedback} multipleAnswers={card.result?.answers.length > 1} />
      {cardActions(Boolean(awaitingResult) || correctingSingle)}
      {annotations}
    </>}
  </ExerciseLayout>);
}
