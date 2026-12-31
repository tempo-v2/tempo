import { MAX_PLIES, mergeAnalysisBranches } from "./analysis_pgn.js";
import React, { useEffect, useEffectEvent, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { Chess } from "chess.js";
import { readWorkspaceView, readViewWithRetry, retryView, subscribeOpeningDisclosure, visibleRead } from "./api.js";
import { MistakeNote, MistakeSaveJournal } from "./mistake_note.jsx";
import { RepertoireNotes } from "./repertoire_notes.jsx";
import { play, position } from "./board.jsx";
import { moveCue } from "./sounds.js";
import { moveLabel, WorkspaceBoard, WorkspaceTools, useWorkspaceAnalysis, WorkspacePgnImport } from "./opening_workspace.jsx";
import { deliverLineEdit, subscribeTrimSettlement } from "./line_edit_journal.js";
import { BranchDelete } from "./branch_delete.jsx";
import { arrowBrush } from "./arrow_presentation.js";
import { repertoireKey } from "./repertoire_pages.js";
import { decodeContinuation, readContinuation, resumeContinuation, subscribeContinuation } from "./opening_continuation.js";

const rootFen = new Chess().fen();
const storageKey = "tempo-opening-browser";
const fresh = { game: [], gamePly: 0, analysis: null, selected: null, flipped: false };

function restore(dataset) {
  try {
    const saved = JSON.parse(sessionStorage.getItem(storageKey));
    if (!saved || saved.dataset !== dataset) return fresh;
    // Saved example routes are disclosure-scoped server reads. Every visit
    // must obtain them again rather than restoring the previously shown tape.
    if (saved.analysis?.sourceLine || usesSavedTape(saved.analysis)) saved.analysis = null;
    if (saved.game.length > MAX_PLIES || saved.analysis?.moves.length > MAX_PLIES ||
      !Number.isInteger(saved.gamePly) || saved.gamePly < 0 || saved.gamePly > saved.game.length) return fresh;
    if (saved.analysis && (!Number.isInteger(saved.analysis.ply) ||
      saved.analysis.ply < 0 || saved.analysis.ply > saved.analysis.moves.length)) return fresh;
    position({ fen: rootFen, moves: saved.game });
    if (saved.analysis) position({ fen: rootFen, moves: saved.analysis.moves });
    const { game, gamePly, analysis = null, selected = null, flipped = false } = saved;
    return { game, gamePly, analysis, selected, flipped };
  } catch {
    return fresh;
  }
}

function address(book) {
  return book ? { id: book.id, color: book.color } : null;
}

function usesSavedTape(analysis) {
  return Boolean(analysis?.savedReply);
}

function useBook(dataset, moves, selected, handoff, discardSavedTape) {
  const key = JSON.stringify([dataset, moves, address(selected)]);
  const [result, setResult] = useState(null);
  const [reload, retry] = useState(0);
  const [extra, setExtra] = useState(null);
  const pending = useRef(null);
  const current = result?.key === key && result.handoff === handoff && result.reload === reload ? result : null;
  useEffect(() => {
    if (!dataset) return;
    setExtra(null);
    const hide = () => {
      if (!document.hidden) return;
      pending.current?.controller.abort();
      setResult(null);
    };
    document.addEventListener("visibilitychange", hide);
    const unsubscribe = subscribeOpeningDisclosure(() => {
      pending.current?.controller.abort();
      setExtra(null);
      invalidatePages();
    });
    let polling = false;
    const cleanup = visibleRead(async parent => {
      // The move itself is local. Collapse rapid play and seek only the latest prefix.
      if (parent.aborted) return;
      const delayed = AbortSignal.any([parent, AbortSignal.timeout(70)]);
      await new Promise(resolve => delayed.addEventListener("abort", resolve, { once: true }));
      if (parent.aborted) return;
      if (!polling || !pending.current) await load({}, parent, polling);
      polling = true;
    }, 5000, { refreshOnReturn: true });
    return () => {
      document.removeEventListener("visibilitychange", hide);
      unsubscribe();
      cleanup();
    };
  }, [key, handoff, reload]);

  function invalidatePages() {
    setResult(null);
    discardSavedTape();
    retry(n => n + 1);
  }

  async function load(page, signal, polling = false) {
    const append = Boolean(page.after);
    const basis = current?.disclosure_basis;
    if (append && !basis) { invalidatePages(); return; }
    while (pending.current) {
      const previous = pending.current;
      previous.controller?.abort();
      await previous.done;
      if (signal.aborted) return;
    }
    const controller = new AbortController();
    const request = { controller };
    pending.current = request;
    request.done = (async () => {
      try {
        const delivery = AbortSignal.any([signal, controller.signal]);
        const addressPage = {
          dataset, moves, book: address(selected), ...(selected && { projection: "position" }), ...page,
          ...(append && { disclosure_basis: basis }),
        };
        const reply = await retryView(() => readWorkspaceView("openings/browse", delivery, {
          key: "openings/browse:" + dataset, data: addressPage,
        }), delivery);
        if (signal.aborted || controller.signal.aborted) return;
        if (reply.kind === "changed" || (append && reply.kind === "page" && reply.disclosure_basis !== basis)) {
          invalidatePages();
          return;
        }
        if (reply.kind !== "page") throw new Error(reply.kind === "missing_book"
          ? "This repertoire is unavailable." : "The active profile changed. Reopen Tempo to continue.");
        if (typeof reply.disclosure_basis !== "string" || !reply.disclosure_basis ||
            !Array.isArray(reply.books) || reply.books.some(book =>
              !book?.repertoire || !Array.isArray(book.next))) {
          throw new Error("The saved lines could not be verified. Retry book lookup.");
        }
        setResult(prior => {
          if (append && (prior?.key !== key || prior.handoff !== handoff || prior.reload !== reload || prior.disclosure_basis !== basis)) return prior;
          // A periodic check of the same disclosure must preserve later pages.
          if (polling && prior?.key === key && prior.handoff === handoff && prior.reload === reload &&
              prior.disclosure_basis === reply.disclosure_basis && prior.books.length > reply.books.length) return prior;
          if (page.after) reply.books = [...prior.books, ...reply.books];
          return { ...reply, key, handoff, reload };
        });
      } catch (error) {
        if (!signal.aborted && !controller.signal.aborted) {
          const replies_withheld = error.code === "opening_answer_withheld";
          setResult({ key, handoff, reload, error: error.message, replies_withheld });
        }
      } finally {
        if (pending.current === request) pending.current = null;
      }
    })();
    await request.done;
  }

  useEffect(() => {
    if (!extra) return;
    const controller = new AbortController();
    void load(extra, controller.signal).finally(() => {
      if (!controller.signal.aborted) setExtra(null);
    });
    const hide = () => {
      if (document.hidden) {
        controller.abort();
        setExtra(null);
      }
    };
    document.addEventListener("visibilitychange", hide);
    return () => {
      controller.abort();
      document.removeEventListener("visibilitychange", hide);
    };
  }, [extra, key, handoff, reload]);
  return { current, retry: () => {
    pending.current?.controller.abort();
    setExtra(null);
    setResult(null);
    retry(n => n + 1);
  }, setExtra, busy: Boolean(extra) };
}

export function OpeningBrowser({ overlayOpen = false, sounds, onDraft, onSettings, readParkedDraft, onPractice, onStudyOpening, onCoverage, onSparLine, start, onStarted, renderEditor }) {
  const [context, setContext] = useState(null);
  const [retry, setRetry] = useState(0);
  useEffect(() => visibleRead(async signal => {
    setContext(null);
    try {
      const result = await readViewWithRetry("context", signal);
      if (!signal.aborted) setContext(typeof result?.dataset === "string" && result.dataset
        ? result : { error: "Tempo profile unavailable." });
    } catch (error) {
      if (!signal.aborted) setContext({ error: error.message });
    }
  }, undefined, { refreshOnReturn: true }), [retry]);
  return <MistakeSaveJournal dataset={context?.dataset}>
    <OpeningBoard dataset={context?.dataset} overlayOpen={overlayOpen}
    contextError={context?.error} retryContext={() => setRetry(n => n + 1)}
    sounds={sounds} onDraft={onDraft} onSettings={onSettings} readParkedDraft={readParkedDraft}
    onPractice={onPractice} onStudyOpening={onStudyOpening} onCoverage={onCoverage} onSparLine={onSparLine} start={start} onStarted={onStarted} renderEditor={renderEditor} />
  </MistakeSaveJournal>;
}

function OpeningBoard({ dataset, overlayOpen, contextError, retryContext, sounds, onDraft, onSettings, readParkedDraft, onPractice, onStudyOpening, onCoverage, onSparLine, start, onStarted, renderEditor }) {
  const [session, setSession] = useState(fresh);
  const [noteKey, setNoteKey] = useState(null);
  const [notesOpen, setNotesOpen] = useState(false);
  const [parkedTape, setParkedTape] = useState(null);
  const [parkedLocalComparison, setParkedLocalComparison] = useState(null);
  const externalTape = useRef(null);
  const primaryPgn = useRef(null);
  const [activeDataset, setActiveDataset] = useState(null);
  const [comparingEdit, setComparingEdit] = useState(false);
  const [notation, setNotation] = useState("");
  const [notationError, setNotationError] = useState("");
  const [replacementPrompt, setReplacementPrompt] = useState(null);
  const [deleteTarget, setDeleteTarget] = useState(null);
  const [deleteNotice, setDeleteNotice] = useState("");
  const [pendingDeletions, setPendingDeletions] = useState(() => new Set());
  const pendingDeletionRef = useRef(new Set());
  const deletionDataset = useRef(null);
  useLayoutEffect(() => {
    deletionDataset.current = activeDataset;
    return () => { deletionDataset.current = null; };
  }, [activeDataset]);
  const [handoff, setHandoff] = useState(() => start ? { request: start, origin: fresh, state: "checking" } : null);
  const notationInput = useRef(null);
  if (start && handoff?.request !== start) {
    const origin = usesSavedTape(session.analysis) ? { ...session, analysis: null } : session;
    if (origin !== session) setSession(origin);
    setHandoff({ request: start, origin, state: "checking" });
  }
  const checkingHandoff = handoff?.state === "checking" && handoff.request === start;
  if (dataset && activeDataset !== dataset) {
    setActiveDataset(dataset);
    setDeleteNotice("");
    // Every local session edit replaces fresh, including a reset back to the starting position.
    if (activeDataset || (session === fresh && !notation)) {
      if (activeDataset) primaryPgn.current = null;
      const restored = restore(dataset);
      setSession(restored);
      setNotation("");
      setNotationError("");
      if (checkingHandoff && handoff.origin === session) setHandoff({ ...handoff, origin: restored });
    }
  }
  const validStart = checkingHandoff && start.dataset === dataset && start.route?.fen === rootFen &&
    Array.isArray(start.route.moves) && start.route.moves.length > 0 && start.route.moves.length <= MAX_PLIES &&
    typeof start.book?.id === "string" && start.book.id && ["white", "black"].includes(start.book.color);
  if (checkingHandoff && (handoff.origin !== session || notation)) {
    setHandoff({ ...handoff, state: "cancelled" });
  } else if (checkingHandoff && dataset && !validStart) {
    setHandoff({ ...handoff, state: "unavailable" });
  }
  const pendingStart = validStart && dataset === activeDataset ? start : null;
  useEffect(() => {
    if (start && handoff?.request === start && handoff.state !== "checking") onStarted?.();
  }, [start, handoff, onStarted]);
  const retained = useSyncExternalStore(subscribeContinuation, () => {
    try { return readContinuation(dataset); }
    catch { return false; }
  });
  let continuation;
  let continuationError = retained === false;
  try { continuation = decodeContinuation(retained, dataset); }
  catch { continuationError = true; }
  const parkedDraft = useMemo(() => dataset ? readParkedDraft?.(dataset) : null, [dataset, readParkedDraft]);
  const resumableDraft = resumeContinuation(continuation, parkedDraft);
  const { game: entered, gamePly, analysis, selected, flipped } = session;
  const moveHistory = analysis?.moves ?? entered;
  const ply = analysis?.ply ?? gamePly;
  const shown = useMemo(() => moveHistory.slice(0, ply), [moveHistory, ply]);
  const route = useMemo(() => ({ fen: rootFen, moves: shown }), [shown]);
  // Saved playback can stay on this board but cannot seed an independently retained route.
  const enteredRoute = usesSavedTape(analysis) ? null : route;
  const game = useMemo(() => position(route), [route]);
  const analyzing = Boolean(analysis && !analysis.fromBrowse);
  const visibleAnalysis = analyzing && !comparingEdit;
  const workspace = useWorkspaceAnalysis({ game, route, book: selected, dataset, active: visibleAnalysis });
  const legalMoves = useMemo(() => [...workspace.data.legal.keys()], [workspace.data.legal]);
  const history = useMemo(() => position({ fen: rootFen, moves: moveHistory }).history({ verbose: true }), [moveHistory]);
  // Keep the first departure of the original entry visible while rewinding it.
  const queryMoves = shown;
  // Keep an explicitly exported saved tape in memory only. The board and
  // authoring UI use the ordinary local position until a fresh, same-profile
  // book read reauthorizes the exported position against its disclosure basis.
  const resumeTape = parkedTape && dataset === parkedTape.dataset && activeDataset === dataset &&
    session === parkedTape.origin && !notation && !pendingStart ? parkedTape : null;
  if (parkedLocalComparison && (contextError || session !== parkedLocalComparison.session ||
      (dataset && dataset !== parkedLocalComparison.dataset))) setParkedLocalComparison(null);
  const parkedGame = useMemo(() => parkedTape ? position({ fen: rootFen, moves: parkedTape.queryMoves }) : null, [parkedTape]);
  if (parkedTape && ((dataset && dataset !== parkedTape.dataset) || session !== parkedTape.origin || notation || pendingStart)) {
    primaryPgn.current = null;
    setParkedTape(null);
  }
  const { current: bookResult, retry, setExtra, busy } = useBook(dataset,
    pendingStart?.route.moves ?? resumeTape?.queryMoves ?? queryMoves,
    pendingStart?.book ?? resumeTape?.origin.selected ?? selected, resumeTape ?? handoff?.request, () => {
      setReplacementPrompt(null);
      setDeleteTarget(null);
      setNoteKey(null);
      setNotesOpen(false);
      primaryPgn.current = null;
      setParkedTape(null);
      setSession(prior => usesSavedTape(prior.analysis) ? { ...prior, analysis: null } : prior);
    });
  if (resumeTape && bookResult && !document.hidden) {
    const matchingBook = bookResult.books?.some(item => item.repertoire.id === selected?.id && item.repertoire.color === selected?.color);
    if (!bookResult.error && bookResult.replies_withheld === false && matchingBook &&
        bookResult.disclosure_basis === resumeTape.analysis.disclosureBasis) {
      setSession({ ...session, analysis: { ...resumeTape.analysis, pasteOpen: resumeTape.primary || resumeTape.analysis.pasteOpen } });
      setParkedTape(null);
    } else if (!bookResult.error) {
      primaryPgn.current = null;
      setParkedTape(null);
    }
  }
  // Pending reply content never becomes board input or ordinary catalog evidence.
  const current = pendingStart || resumeTape ? null : bookResult;
  const authorizedBook = pendingStart && bookResult?.books?.length === 1 ? bookResult.books[0] : null;
  if (authorizedBook && bookResult.replies_withheld === false &&
      authorizedBook.repertoire.id === pendingStart.book.id &&
      authorizedBook.repertoire.color === pendingStart.book.color &&
      authorizedBook.matched === pendingStart.route.moves.length && !document.hidden) {
    const { moves } = pendingStart.route;
    setSession({ ...session, selected: authorizedBook.repertoire, flipped: false,
      analysis: { moves, ply: moves.length, savedReply: true, disclosureBasis: bookResult.disclosure_basis } });
    setHandoff({ ...handoff, state: "opened" });
  }
  const groups = current?.books ?? [];
  const chosen = selected ? groups[0] : null;
  const matched = chosen?.covered ?? chosen?.matched;
  const inBook = Boolean(chosen?.in_book);
  const departureNext = chosen?.departure_next ?? [];
  const replyWithheld = Boolean(current?.replies_withheld);
  if (usesSavedTape(analysis)) {
    const currentBasis = current?.disclosure_basis;
    if (!dataset || current?.error || replyWithheld ||
        (currentBasis && analysis.disclosureBasis && currentBasis !== analysis.disclosureBasis)) {
      if (replyWithheld || (currentBasis && analysis.disclosureBasis && currentBasis !== analysis.disclosureBasis)) primaryPgn.current = null;
      setSession({ ...session, analysis: null });
    } else if (currentBasis && !analysis.disclosureBasis) {
      setSession({ ...session, analysis: { ...analysis, disclosureBasis: currentBasis } });
    }
  }
  const departed = !replyWithheld && typeof matched === "number" && matched < queryMoves.length;
  const catalogCache = useRef({ dataset, choices: new Map() });
  // Names belong to the profile. Only moves and saved lines depend on disclosure.
  // Hide choices while confirming the profile, then reuse them only for the same dataset.
  if (dataset && catalogCache.current.dataset !== dataset) {
    catalogCache.current = { dataset, choices: new Map() };
  }
  const catalogChoices = dataset ? catalogCache.current.choices : new Map();
  if (dataset && activeDataset === dataset && selected && !catalogChoices.has(repertoireKey(selected))) {
    catalogChoices.set(repertoireKey(selected), address(selected));
  }
  for (const group of groups) catalogChoices.set(repertoireKey(group.repertoire), group.repertoire);
  const selectedName = selected ? catalogChoices.get(repertoireKey(selected))?.example_line : null;
  const choices = [...catalogChoices.values()];
  const orientation = selected?.color ?? "white";
  const departureMove = !analysis && departed ? history[matched] : null;
  const gameMove = analysis?.lastGameMove;
  const canTryGameMove = gameMove && ply === gameMove.ply &&
    shown.every((move, index) => move === entered[index]) && legalMoves.includes(gameMove.uci);
  const learnerDeparture = departureMove?.color === selected?.color[0] && Boolean(departureMove);
  const missedMove = learnerDeparture && departureNext.length > 0;
  const continuationStart = departed ? matched + Number(history[matched].color !== selected.color[0]) : 0;
  const completeBranches = analysis?.variations?.length ? mergeAnalysisBranches([], [analysis.moves, ...analysis.variations]) : null;
  const commonStart = completeBranches ? completeBranches[0].findIndex((move, index) =>
    completeBranches.some(branch => branch[index] !== move)) : -1;
  // A pasted suffix may follow a learner move that still needs to be saved.
  const branchStart = completeBranches ? Math.min(analysis.authorStart ?? 0,
    commonStart < 0 ? completeBranches[0].length : commonStart,
    departed ? continuationStart : completeBranches[0].length) : continuationStart;
  const branchColor = selected?.color ?? "white";
  const branchesReady = Boolean(completeBranches?.length > 1 && completeBranches.every(branch =>
    branch.length > branchStart + Number((branchStart % 2 ? "black" : "white") !== branchColor)));
  const possibleReplacement = Boolean(departed && departureNext.length &&
    history[matched]?.color === selected?.color[0]);
  const canAddPlayedLine = dataset && departureMove && !current.error && !resumableDraft && continuationStart < shown.length;
  useLayoutEffect(() => sounds.cancel, [sounds, selected?.id, flipped, Boolean(analysis)]);
  useEffect(() => {
    const hide = () => {
      if (!document.hidden) return;
      setDeleteTarget(null);
      const exported = externalTape.current;
      externalTape.current = null;
      setParkedLocalComparison(null);
      if (usesSavedTape(session.analysis)) {
        const origin = { ...session, analysis: null };
        if (exported?.session === session && exported.dataset === dataset && session.analysis.disclosureBasis) {
          setParkedTape({ dataset, origin, analysis: session.analysis, queryMoves, primary: exported.primary });
        } else {
          primaryPgn.current = null;
        }
        setSession(origin);
      } else if (session.analysis && exported?.session === session && exported.dataset === dataset && !exported.primary) {
        setParkedLocalComparison({ dataset, session });
      }
    };
    document.addEventListener("visibilitychange", hide);
    return () => document.removeEventListener("visibilitychange", hide);
  }, [session, dataset, queryMoves]);
  useEffect(() => {
    if (!dataset) return;
    const retainedSession = usesSavedTape(session.analysis) ? { ...session, analysis: null } : session;
    try { sessionStorage.setItem(storageKey, JSON.stringify({ ...retainedSession, selected: address(retainedSession.selected), dataset })); }
    catch { /* The current session is still usable without browser storage. */ }
  }, [session, dataset]);

  const boardPanel = useRef(null);
  function select(book) {
    if (book) boardPanel.current?.scrollIntoView?.({ block: "start" });
    setSession(prior => ({ ...prior, selected: book, flipped: false,
      analysis: usesSavedTape(prior.analysis) && (book?.id !== prior.selected?.id || book?.color !== prior.selected?.color)
        ? null : prior.analysis }));
  }

  function seek(next) {
    setNotation("");
    setNotationError("");
    setSession(prior => prior.analysis
      ? { ...prior, analysis: { ...prior.analysis, ply: next } }
      : { ...prior, gamePly: next });
  }

  function enter(move) {
    if (ply >= MAX_PLIES || !legalMoves.includes(move)) return;
    const board = position(route);
    const played = play(board, move);
    sounds.play(moveCue(played, board));
    const moves = [...shown, played.lan];
    setNotation("");
    setNotationError("");
    setSession(prior => {
      if (!prior.analysis) return { ...prior, game: moves, gamePly: moves.length };
      const [selected, ...variations] = mergeAnalysisBranches(prior.analysis.drafted ? [prior.analysis.moves, ...(prior.analysis.variations ?? [])] : [], [moves]);
      return { ...prior, analysis: { ...prior.analysis, moves: selected, variations, ply: moves.length, drafted: true, authorStart: Math.min(prior.analysis.authorStart ?? ply, ply) } };
    });
  }

  function importContinuation(moves, variations) {
    setSession(prior => {
      if (!prior.analysis) {
        if (!variations.length) return { ...prior, game: moves, gamePly: moves.length };
        return { ...prior, analysis: { moves, ply: moves.length, variations, drafted: true, fromBrowse: true, authorStart: ply } };
      }
      const [selected, ...alternatives] = mergeAnalysisBranches(prior.analysis.drafted ? [prior.analysis.moves, ...(prior.analysis.variations ?? [])] : [], [moves, ...variations]);
      return { ...prior, analysis: { ...prior.analysis, moves: selected, variations: alternatives, ply: selected.length, drafted: true, authorStart: Math.min(prior.analysis.authorStart ?? ply, ply) } };
    });
  }

  function enterNotation(event) {
    event.preventDefault();
    try {
      const board = position(route);
      const move = board.move(notation.trim(), { strict: true });
      enter(move.lan);
    } catch {
      setNotationError("Enter a legal move for this position.");
    }
  }

  function analyze() {
    const moves = departureMove ? shown.slice(0, continuationStart) : shown;
    const lastGameMove = learnerDeparture
      ? { ply: matched, uci: shown[matched], san: departureMove.san } : null;
    setSession(prior => ({ ...prior, analysis: { moves, ply: moves.length, lastGameMove } }));
  }

  function studyOpening() {
    onStudyOpening({ dataset, repertoire: selected.id, color: selected.color,
      name: selectedName, moves: shown, revision: chosen.revision });
  }

  function draft(moves) {
    if (!enteredRoute || !dataset || replyWithheld || resumableDraft || (selected && (!current || current.error))) return;
    if (completeBranches?.length > 1) {
      if (!branchesReady) return;
      const [main, ...variations] = completeBranches;
      onDraft({ fen: rootFen, moves: main, variations, start_at: branchStart, color: selected?.color,
        destination: selected, dataset, source: "browser", analysisRef: null, continuationId: crypto.randomUUID() });
      return;
    }
    if (matched === moves.length || continuationStart >= moves.length) return;
    onDraft({ fen: rootFen, moves, start_at: continuationStart, color: selected?.color, possibleReplacement,
      destination: selected, dataset, source: "browser", analysisRef: null, continuationId: crypto.randomUUID() });
  }

  const next = !replyWithheld && inBook ? chosen.next : [];
  const noteFen = notesOpen && !comparingEdit && !overlayOpen && !document.hidden &&
    next.length > 0 && selected?.color?.[0] === game.turn() ? game.fen() : null;
  const options = next.map(uci => ({ uci, san: workspace.data.legal.get(uci)?.san })).filter(move => move.san);
  const savedMoves = (departed ? position({ fen: rootFen, moves: shown.slice(0, matched) }).moves({ verbose: true })
    .filter(move => departureNext.includes(move.lan)) : options).map(move => move.san).join(", ");
  const arrows = [...new Set(options.map(({ uci }) => uci.slice(0, 4)))].map(path => ({
    orig: path.slice(0, 2), dest: path.slice(2), brush: arrowBrush.highlight, modifiers: { lineWidth: options.length > 6 ? 6 : 10 },
  }));
  const replacementMove = possibleReplacement ? history[matched].san : null;
  const replacementLabel = replacementMove && (departureNext.length === 1
    ? `Replace ${savedMoves} with ${replacementMove}` : `Review replacement with ${replacementMove}`);
  const canReviewReply = enteredRoute && selected && game.turn() === selected.color[0] && next.length > 0;
  const choosingReply = replacementPrompt?.route === route && replacementPrompt?.book === selected;
  const noNewMove = replyWithheld || !dataset || (completeBranches?.length > 1
    ? !branchesReady || Boolean(selected && (!current || current.error))
    : !shown.length || Boolean(selected && (!current || current.error || matched === shown.length || continuationStart >= shown.length)));
  const deletable = dataset && selected && !replyWithheld && chosen?.saved_last && shown.length > 0 &&
    Number.isSafeInteger(chosen.revision);
  const activeDeletion = deletable && deleteTarget?.route === route && deleteTarget.book === selected &&
    deleteTarget.command.dataset === dataset && current.disclosure_basis === deleteTarget.disclosureBasis &&
    chosen.revision === deleteTarget.command.revision ? deleteTarget : null;
  if (deleteTarget && !activeDeletion) setDeleteTarget(null);
  function requestDeletion() {
    setDeleteNotice("");
    setDeleteTarget({ book: selected, route, label: moveLabel(history[ply - 1]), disclosureBasis: current.disclosure_basis,
      command: { dataset, repertoire: selected.id, color: selected.color, revision: chosen.revision, moves: shown } });
  }
  const refreshAfterTrim = useEffectEvent(({ dataset: addressedDataset, message, accepted, command }) => {
    if (activeDataset !== addressedDataset) return;
    setDeleteTarget(null);
    setDeleteNotice(message ?? "");
    primaryPgn.current = null;
    externalTape.current = null;
    setParkedTape(null);
    if (accepted && command.kind === "trim_branch" && command.repertoire === selected?.id &&
        command.color === selected.color && JSON.stringify(shown) === JSON.stringify(command.moves)) {
      const moves = shown.slice(0, -1);
      setSession(prior => ({ ...prior, game: moves, gamePly: moves.length, analysis: null }));
    } else setSession(prior => usesSavedTape(prior.analysis) ? { ...prior, analysis: null } : prior);
    retry();
  });
  useLayoutEffect(() => subscribeTrimSettlement(detail => refreshAfterTrim(detail)), []);

  async function confirmDeletion(entry, originActive) {
    const addressedDataset = entry.command.dataset;
    if (deletionDataset.current !== addressedDataset || pendingDeletionRef.current.has(addressedDataset)) return;
    pendingDeletionRef.current.add(addressedDataset);
    setPendingDeletions(new Set(pendingDeletionRef.current));
    try {
      await deliverLineEdit(entry, originActive);
    } finally {
      pendingDeletionRef.current.delete(addressedDataset);
      if (deletionDataset.current !== null) setPendingDeletions(new Set(pendingDeletionRef.current));
    }
  }
  const matchingGroups = groups.filter(item => item.matched === shown.length);
  const priorGroups = groups.filter(item => item.matched !== null)
    .sort((a, b) => b.matched - a.matched);
  return <section aria-label="Browse openings" className="opening-browser">
    <h1 className="analysis-result-accessible">Browse openings</h1>
    <div className="book-header" ref={boardPanel}>
        <label>Repertoire <select aria-label="Repertoire" value={dataset && selected ? repertoireKey(selected) : ""} onChange={event =>
          select(catalogChoices.get(event.target.value) ?? null)}>
          <option value="">All repertoires</option>
          {choices.map(book => <option key={repertoireKey(book)} value={repertoireKey(book)}>
            {book.example_line ?? "Selected repertoire"} ({book.color})
          </option>)}
        </select></label>
    </div>
    <div className="split analysis-workspace">
      <div inert={comparingEdit || undefined}>
        <WorkspaceBoard game={game} orientation={orientation} learnerColor={selected?.color} identity={analyzing ? "opening-analysis" : "opening-game"}
          threatActive={!comparingEdit}
          history={history} ply={ply} seek={seek} analysis={analyzing ? workspace : { ...workspace, arrows }}
          flipped={flipped} onFlip={() => setSession(prior => ({ ...prior, flipped: !prior.flipped }))}
          departure={departureMove ? matched : undefined} moveLabelText={analyzing ? "Analysis moves" : "Game moves"}
          onMove={ply < MAX_PLIES ? enter : undefined} onRejectedMove={() => sounds.play("illegal")} />
      </div>
      <div>
        <div inert={comparingEdit || undefined}>
        <div className="book-actions">
        {selected && !replyWithheld && chosen && <>
          {options.length > 0 && <div role="group" className="controls book-options" aria-label="Repertoire moves">
            {options.map(({ uci, san }) => <button key={uci} type="button" disabled={ply >= MAX_PLIES} onClick={() => enter(uci)}>{san}</button>)}
          </div>}
          {!options.length && inBook && <small>Book ends here.</small>}
          {!analysis && departed && <div className="controls">
            <strong>Unsaved continuation</strong>
            {canAddPlayedLine && !replacementLabel && <small>Save a new variation here. To change an existing line, use Repertoires → View saved lines → Edit line.</small>}
            {canAddPlayedLine ? <button className="primary" onClick={() => draft(shown)}>
              {replacementLabel || "Save continuation"}</button> : !resumableDraft && <span>Play your reply to save.</span>}
            <button onClick={() => setSession(prior => ({ ...prior, game: shown.slice(0, matched), gamePly: matched }))}>Discard</button>
          </div>}
          {onStudyOpening && dataset && inBook && <button type="button" className="primary" onClick={studyOpening}>
            Study this line
          </button>}
          {onPractice && dataset && inBook && options.length > 0 && <button type="button"
            onClick={() => onPractice({ ...address(selected), id: selected.id, example_line: selectedName, dataset, prefix: shown })}>
            {ply ? "Choose a guided walkthrough" : "Walk through a saved line"}
          </button>}
        </>}
        {!parkedTape && (analysis || selected) && <WorkspacePgnImport key={analyzing ? "analysis" : "browse"} route={route} color={orientation} scope={[dataset ?? activeDataset, selected?.id, selected?.color, analysis?.savedReply, analysis?.disclosureBasis]}
          active={Boolean(dataset && dataset === activeDataset && !comparingEdit && !overlayOpen && !document.hidden && !replyWithheld)}
          allowContinuation={!analyzing} compact={!analyzing} retainedDraft={primaryPgn} initialOpen={Boolean(analysis?.pasteOpen)} onExternal={() => { externalTape.current = { dataset, session, primary: true }; }}
          onImport={importContinuation} onChoose={importContinuation} />}
        </div>
        {ply >= MAX_PLIES && <small role="status">Move limit reached. Step back to play another move.</small>}
        <details open={analyzing || !selected ? true : undefined} className="book-input">
          <summary>Type a move</summary>
        <form onSubmit={enterNotation} className="controls">
          <label>Move notation <input ref={notationInput} value={notation} placeholder="e4 or Nf3" maxLength={12}
            aria-invalid={Boolean(notationError)} autoCapitalize="off" spellCheck={false}
            onChange={event => { setNotation(event.target.value); setNotationError(""); }} /></label>
          <button type="submit" disabled={!notation.trim() || ply >= MAX_PLIES}>Play move</button>
        </form>
        {notationError && <p role="alert">{notationError}</p>}
        </details>
        <div className="controls">
          {analysis
            ? <button type="button" onClick={() => { primaryPgn.current = null; setSession(prior => ({ ...prior, analysis: null })); }}>Back to game</button>
            : <button type="button" disabled={!entered.length} onClick={() =>
              setSession(prior => ({ ...prior, game: [], gamePly: 0 }))}>Start over</button>}
        </div>
        {deleteNotice && <p role="status">{deleteNotice}</p>}
        {deletable && !activeDeletion && <button className="branch-delete" onClick={requestDeletion}>Delete from here…</button>}
        {dataset && <BranchDelete key={dataset + ":" + (activeDeletion?.label ?? "recovery")} dataset={dataset}
          target={activeDeletion} busy={pendingDeletions.has(dataset)} onCancel={() => setDeleteTarget(null)}
          onConfirm={confirmDeletion} />}
        {resumableDraft && <button type="button"
          onClick={() => onDraft(resumableDraft)}>Resume line draft</button>}
        {continuationError && <p role="status">The retained opening continuation could not be checked.</p>}
        {contextError && <p role="alert">{contextError}{" "}<button type="button" onClick={retryContext}>Retry profile</button></p>}
        {resumeTape && bookResult?.error && <p role="alert">Saved analysis authorization is unavailable.{" "}<button type="button" onClick={retry}>Retry saved analysis</button></p>}
        {handoff?.state === "unavailable" && <p role="status">The saved reply is unavailable in this profile.</p>}
        {checkingHandoff && <p role="status">{bookResult?.replies_withheld
          ? "The saved reply is hidden during your active Study exercise."
          : bookResult ? "The saved reply could not be verified." : "Checking the saved reply…"}{" "}
          {bookResult && <button type="button" onClick={retry}>Retry saved reply</button>}{" "}
          <button type="button" onClick={() => setHandoff({ ...handoff, state: "cancelled" })}>Keep my board</button></p>}
        {dataset && selected &&
          <RepertoireNotes dataset={dataset} selected={selected} active={!overlayOpen && !comparingEdit} />}
        {next.length > 0 && selected?.color?.[0] === game.turn() && <details open={notesOpen}
          onToggle={event => setNotesOpen(event.currentTarget.open)}>
          <summary>Mistake notes</summary>
          {noteFen && legalMoves.filter(move => !next.includes(move)).map(move => {
            const browse = { dataset, repertoire: selected.id, color: selected.color, fen: noteFen, movement: move };
            const key = JSON.stringify(browse);
            return <details key={key} open={noteKey === key} onToggle={event => {
              if (event.currentTarget.open) setNoteKey(key);
              else setNoteKey(old => old === key ? null : old);
            }}><summary>{workspace.data.legal.get(move).san}</summary>
              {noteKey === key && <MistakeNote browse={browse} color={selected.color} active />}
            </details>;
          })}
        </details>}
        <details className="book-secondary" open={!selected || departed ? true : undefined}><summary>Analysis and more</summary>
        {onSparLine && dataset && selected && chosen?.spar_basis &&
          shown.length > 0 && shown.length <= 64 && chosen.matched === shown.length &&
          <button type="button" onClick={()=>onSparLine({dataset,repertoire:selected.id,color:selected.color,moves:shown})}>Save as Spar line</button>}
        {onCoverage && dataset && selected && !replyWithheld && enteredRoute &&
            ply > 0 && ply <= (selected.color === "white" ? 19 : 20) && history[ply - 1] && <button type="button"
          onClick={() => onCoverage({ dataset, outside: {
            color: selected.color, target: selected.id, name: selectedName,
            route: { fen: route.fen, moves: route.moves.slice(0, ply - 1) },
            movement: history[ply - 1].lan,
          } })}>Review marking {moveLabel(history[ply - 1])} outside repertoire</button>}
        {analysis?.fromBrowse && <button type="button" onClick={() =>
          setSession(prior => ({ ...prior, analysis: { ...prior.analysis, fromBrowse: false } }))}>
          Analyze position</button>}
        {!analysis &&
          <div className="controls">
            <button type="button" onClick={analyze}>{missedMove ? "Review your missed move" : departureMove ? "Analyze departure" : "Analyze position"}</button>
          </div>}
        </details>
        {current?.error && <p role="alert">{current.error}{" "}<button type="button" onClick={retry}>Retry book lookup</button></p>}
        {!current && dataset && !checkingHandoff && <p role="status">Checking moves…</p>}
        {replyWithheld && <p role="status">Saved replies are hidden during your active Study exercise. To start a guided walkthrough, finish the exercise in Daily study or use Study actions → Leave line if available.</p>}
        {!analysis && <>
          {!selected && <>
            {matchingGroups.length > 0 && <h2>Matching repertoires</h2>}
            {!replyWithheld && !matchingGroups.length && priorGroups.length > 0 && <h2>Check a repertoire for the departure</h2>}
            {!replyWithheld && !matchingGroups.length && !priorGroups.length && current && !current.error &&
              <p>{current.more_books ? "No matches on this page." : "No saved lines match these moves. To start a new line, choose Repertoires → Create a line."}</p>}
            <ul>{(matchingGroups.length ? matchingGroups : priorGroups).map(group => <li key={repertoireKey(group.repertoire)}>
              <button type="button" onClick={() => select(group.repertoire)}>
                {group.repertoire.example_line} ({group.repertoire.color})
              </button>
            </li>)}</ul>
            {current?.more_books && <button type="button" disabled={busy}
              onClick={() => setExtra({ after: address(groups.at(-1).repertoire) })}>More repertoires</button>}
          </>}
        </>}
        {analysis && <>
          <div className="controls">
            {canTryGameMove && <button type="button" onClick={() => enter(gameMove.uci)}>
              Try your game move · {gameMove.san}
            </button>}
            {analyzing && canReviewReply && !choosingReply && !resumableDraft && <button className="primary" type="button" onClick={() => {
              setReplacementPrompt({ route, book: selected });
              notationInput.current?.focus();
            }}>{next.length === 1 ? `Replace ${savedMoves} and its variations` : "Replace a saved reply"}</button>}
            {enteredRoute && (!selected || departed || !noNewMove) && <button className="primary" type="button" disabled={noNewMove || Boolean(resumableDraft)}
              onClick={() => draft(shown)}>{completeBranches?.length > 1 ? "Add branches to repertoire" : replacementLabel || "Add to repertoire"}</button>}
          </div>
          {choosingReply && canReviewReply && <p role="status">Choose the new reply from Move analysis, or play it on the board. You can review the affected variations before saving.</p>}
          <div className="controls">
            {onCoverage && dataset && selected && !replyWithheld && enteredRoute && <button type="button"
              onClick={() => onCoverage({ dataset, book: address(selected), route: enteredRoute })}>Check coverage from here</button>}
          </div>
          {selected && noNewMove && !resumableDraft && analysis.lastGameMove &&
            <p>Play your reply here, or return to the game to check the full played line against this repertoire.</p>}
          {selected && departed && noNewMove && !analysis.lastGameMove && <p>Play your reply to add this continuation.</p>}
        </>}
        </div>
        {(analyzing || parkedTape) && <WorkspaceTools game={parkedGame ?? game} analysis={workspace}
          book={parkedTape?.origin.selected ?? selected} dataset={parkedTape?.dataset ?? dataset ?? parkedLocalComparison?.dataset}
          visible={Boolean(analysis && (!parkedLocalComparison || (dataset && dataset === activeDataset)))}
          onExternal={() => { externalTape.current = { dataset, session, primary: false }; }}
          next={next} onMove={enter} onSettings={onSettings}
          onEditing={setComparingEdit} onEdited={retry}
          renderEditor={renderEditor} />}
      </div>
    </div>
  </section>;
}
