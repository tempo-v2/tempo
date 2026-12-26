import { mergeAnalysisBranches } from "./analysis_pgn.js";
import React, { useEffect, useEffectEvent, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { Chess } from "chess.js";
import { api, disposableAttempt, readViewWithRetry, retryView, visibleRead } from "./api.js";
import { MistakeNote, MistakeSaveJournal } from "./mistake_note.jsx";
import { RepertoireNotes } from "./repertoire_notes.jsx";
import { play, position } from "./board.jsx";
import { moveCue } from "./sounds.js";
import { moveLabel, WorkspaceBoard, WorkspaceTools, useWorkspaceAnalysis, WorkspacePgnImport } from "./opening_workspace.jsx";
import { checkLineEditRecovery, deliverLineEdit, retryLineEditCleanup, subscribeTrimSettlement, usePendingLineEdit } from "./line_edit_journal.js";
import { repertoireKey } from "./repertoire_pages.js";
import { decodeContinuation, readContinuation, resumeContinuation, subscribeContinuation } from "./opening_continuation.js";

const rootFen = new Chess().fen();
const MAX_PLIES = 1024;
const storageKey = "tempo-opening-browser";
const fresh = { game: [], gamePly: 0, analysis: null, selected: null, flipped: false };

function restore(dataset) {
  try {
    const saved = JSON.parse(sessionStorage.getItem(storageKey));
    if (!saved || saved.dataset !== dataset) return fresh;
    // Saved example routes are disclosure-scoped server reads. Every visit
    // must obtain them again rather than restoring the previously shown tape.
    if (usesSavedTape(saved.analysis)) saved.analysis = null;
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
  return Boolean(analysis?.sourceLine || analysis?.savedReply);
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
    const cleanup = visibleRead(async parent => {
      // The move itself is local. Collapse rapid play and seek only the latest prefix.
      if (parent.aborted) return;
      const delayed = AbortSignal.any([parent, AbortSignal.timeout(70)]);
      await new Promise(resolve => delayed.addEventListener("abort", resolve, { once: true }));
      if (parent.aborted) return;
      await load({}, parent);
    }, undefined, { refreshOnReturn: true });
    return () => {
      document.removeEventListener("visibilitychange", hide);
      cleanup();
    };
  }, [key, handoff, reload]);

  function invalidatePages() {
    setResult(null);
    discardSavedTape();
    retry(n => n + 1);
  }

  async function load(page, signal) {
    const append = Boolean(page.after || page.line_after);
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
          dataset, moves, book: address(selected), ...page,
          ...(append && { disclosure_basis: basis }),
        };
        const reply = await retryView(() => disposableAttempt("openings/browse", addressPage, delivery), delivery);
        if (signal.aborted || controller.signal.aborted) return;
        if (reply.kind === "changed" || (append && reply.kind === "page" && reply.disclosure_basis !== basis)) {
          invalidatePages();
          return;
        }
        if (reply.kind !== "page") throw new Error(reply.kind === "missing_book"
          ? "This repertoire is unavailable." : "The active profile changed. Reopen Tempo to continue.");
        if (typeof reply.disclosure_basis !== "string" || !reply.disclosure_basis ||
            !Array.isArray(reply.books) || reply.books.some(book =>
              !book?.repertoire || !Array.isArray(book.next) || !Array.isArray(book.lines))) {
          throw new Error("The saved lines could not be verified. Retry book lookup.");
        }
        setResult(prior => {
          if (append && (prior?.key !== key || prior.handoff !== handoff || prior.reload !== reload || prior.disclosure_basis !== basis)) return prior;
          if (page.after) reply.books = [...prior.books, ...reply.books];
          if (page.line_after && reply.books[0]) {
            reply.books[0].lines = [...prior.books[0].lines, ...reply.books[0].lines];
          }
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

export function OpeningBrowser({ overlayOpen = false, sounds, onDraft, onSettings, readParkedDraft, onStudyOpening, onCoverage, onSparLine, start, onStarted, renderEditor }) {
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
    onStudyOpening={onStudyOpening} onCoverage={onCoverage} onSparLine={onSparLine} start={start} onStarted={onStarted} renderEditor={renderEditor} />
  </MistakeSaveJournal>;
}

function DeleteLineMoves({ dataset, target, busy, onCancel, onConfirm }) {
  const recovery = usePendingLineEdit(dataset);
  const retained = recovery.entry?.command.kind === "trim_route" ? recovery.entry : null;
  const [cut, setCut] = useState("");
  const [error, setError] = useState("");
  const mounted = useRef(false);
  const moveChoice = useRef(null);
  useLayoutEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);
  useLayoutEffect(() => {
    if (target && !retained) {
      moveChoice.current?.focus({ preventScroll: true });
      moveChoice.current?.scrollIntoView?.({ block: "nearest" });
    }
  }, [target, retained]);
  const moves = target ? position({ fen: rootFen, moves: target.line.moves }).history({ verbose: true }) : [];
  const firstPractice = target ? target.line.start_at + Number((target.line.start_at % 2 ? "black" : "white") !== target.book.color) : 0;
  const archive = cut !== "" && Number(cut) <= firstPractice;
  async function confirm() {
    if (busy || document.hidden || (!retained && (!target || cut === "" || recovery.kind !== "empty"))) return;
    const entry = retained ?? {
      name: target.line.name, expectedRepertoire: address(target.book), expectedArchived: archive, command: {
        kind: "trim_route", dataset, line_id: target.line.id, revision: target.revision,
        moves: target.line.moves.slice(0, Number(cut)),
      },
    };
    setError("");
    try {
      await onConfirm(entry, () => mounted.current && !document.hidden);
    } catch (problem) {
      if (mounted.current) setError(problem.message);
    }
  }

  if (!target && !retained) {
    if (recovery.kind === "cleanup") return <p role="alert">A saved line edit needs recovery cleanup.{" "}
      <button type="button" onClick={() => retryLineEditCleanup(dataset)}>Retry recovery cleanup</button></p>;
    if (recovery.kind === "unavailable") return <p role="alert">Saved line edit recovery is unavailable.{" "}
      <button type="button" onClick={checkLineEditRecovery}>Check line edit recovery again</button></p>;
    return null;
  }
  return <section aria-label="Delete moves from repertoire" className="opening-delete-preview">
    <h2>Delete moves from repertoire</h2>
    {retained ? <p>Resume the pending deletion from {retained.name}.</p> : target && <>
      <p>{target.line.name} · {target.book.color}</p>
      <fieldset>
        <legend>First move to delete</legend>
        <div className="controls" aria-label="Saved line moves">
          {moves.map((move, index) => <button key={index} type="button" ref={index === 0 ? moveChoice : undefined}
            aria-pressed={cut === String(index)} disabled={busy} onClick={() => setCut(String(index))}>{moveLabel(move)}</button>)}
        </div>
      </fieldset>
      {cut !== "" && <dl>
        <dt>Keep</dt><dd>{archive ? "None — archive the saved line" : moves.slice(0, Number(cut)).map(moveLabel).join(" ")}</dd>
        <dt>Delete from this line</dt><dd>{moves.slice(Number(cut)).map(moveLabel).join(" ")}</dd>
      </dl>}
      <p>Other saved lines are kept. Moves shared with those lines stay in the repertoire.</p>
    </>}
    {error && <p role="alert">{error}</p>}
    {recovery.kind === "cleanup" && <button type="button" onClick={() => retryLineEditCleanup(dataset)}>Retry recovery cleanup</button>}
    {!retained && target && recovery.kind !== "empty" && <p role="status">Resolve the previous saved line edit before deleting moves.</p>}
    <div className="controls">
      <button type="button" className="primary" disabled={busy || (!retained && (!target || cut === "" || recovery.kind !== "empty"))}
        onClick={confirm}>{busy ? "Saving…" : retained ? "Retry deletion" : "Confirm deletion"}</button>
      {!retained && <button type="button" disabled={busy} onClick={onCancel}>Cancel</button>}
    </div>
  </section>;
}

function OpeningBoard({ dataset, overlayOpen, contextError, retryContext, sounds, onDraft, onSettings, readParkedDraft, onStudyOpening, onCoverage, onSparLine, start, onStarted, renderEditor }) {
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
  const visibleAnalysis = Boolean(analysis) && !comparingEdit;
  const workspace = useWorkspaceAnalysis({ game, route, book: selected, dataset, active: visibleAnalysis });
  const legalMoves = useMemo(() => [...workspace.data.legal.keys()], [workspace.data.legal]);
  const history = useMemo(() => position({ fen: rootFen, moves: moveHistory }).history({ verbose: true }), [moveHistory]);
  // Keep the first departure of the original entry visible while rewinding it.
  const queryMoves = analysis ? shown : entered;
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
  const matched = chosen?.matched;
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
  const missedMove = learnerDeparture && chosen.next.length > 0;
  const continuationStart = departed ? matched + Number(history[matched].color !== selected.color[0]) : 0;
  const completeBranches = analysis?.variations?.length ? mergeAnalysisBranches([], [analysis.moves, ...analysis.variations]) : null;
  const commonStart = completeBranches ? completeBranches[0].findIndex((move, index) =>
    completeBranches.some(branch => branch[index] !== move)) : -1;
  const branchStart = completeBranches ? Math.min(analysis.authorStart ?? 0, commonStart < 0 ? completeBranches[0].length : commonStart) : continuationStart;
  const branchColor = selected?.color ?? "white";
  const branchesReady = Boolean(completeBranches?.length > 1 && completeBranches.every(branch =>
    branch.length > branchStart + Number((branchStart % 2 ? "black" : "white") !== branchColor)));
  const possibleReplacement = Boolean(departed && chosen?.next.length &&
    history[matched]?.color === selected?.color[0]);
  const canAddPlayedLine = dataset && departureMove && !current.error && !resumableDraft && continuationStart < entered.length;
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

  function select(book) {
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
      if (!prior.analysis) return prior;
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

  function analyze(line = null, book = selected) {
    let moves = shown;
    if (line) moves = line.moves;
    else if (departureMove && book === selected) {
      moves = entered.slice(0, continuationStart);
    }
    const lastGameMove = !line && learnerDeparture
      ? { ply: matched, uci: entered[matched], san: departureMove.san } : null;
    setSession(prior => ({ ...prior, selected: book, analysis: {
      moves, ply: line ? Math.min(ply, moves.length) : moves.length, lastGameMove,
      sourceLine: line ? { id: line.id, name: line.name } : null,
      disclosureBasis: line ? current?.disclosure_basis : undefined,
    } }));
  }

  function studyOpening(line) {
    onStudyOpening({ dataset, repertoire: selected.id, color: selected.color,
      name: line?.name ?? selectedName, line: line?.id });
  }

  function draft(moves) {
    if (!enteredRoute || !dataset || replyWithheld || resumableDraft || (selected && (!current || current.error))) return;
    if (completeBranches?.length > 1) {
      if (!branchesReady) return;
      const [main, ...variations] = completeBranches;
      onDraft({ fen: rootFen, moves: main, variations, start_at: branchStart, color: selected?.color,
        destination: selected, dataset, source: "browser", continuationId: crypto.randomUUID() });
      return;
    }
    if (matched === moves.length || continuationStart >= moves.length) return;
    onDraft({ fen: rootFen, moves, start_at: continuationStart, color: selected?.color, possibleReplacement,
      destination: selected, dataset, source: "browser", continuationId: crypto.randomUUID() });
  }

  const next = !replyWithheld && matched === shown.length ? chosen.next : [];
  const noteFen = notesOpen && !comparingEdit && !overlayOpen && !document.hidden &&
    next.length > 0 && selected?.color?.[0] === game.turn() ? game.fen() : null;
  const savedNext = replyWithheld ? undefined : chosen?.next;
  const savedMoves = useMemo(() => {
    if (!savedNext?.length) return "";
    const board = matched === shown.length && shown.every((move, index) => move === queryMoves[index])
      ? game : position({ fen: rootFen, moves: queryMoves.slice(0, matched) });
    const legal = board.moves({ verbose: true });
    return savedNext.map(uci => legal.find(move => move.lan === uci)?.san).filter(Boolean).join(", ");
  }, [game, matched, queryMoves, savedNext, shown]);
  const replacementMove = possibleReplacement ? history[matched].san : null;
  const replacementLabel = replacementMove && (savedNext.length === 1
    ? `Replace ${savedMoves} with ${replacementMove}` : `Review replacement with ${replacementMove}`);
  const matchingBooks = replyWithheld ? [] : groups.filter(group => group.matched === shown.length);
  const canReviewReply = enteredRoute && selected && game.turn() === selected.color[0] && next.length > 0;
  const choosingReply = replacementPrompt?.route === route && replacementPrompt?.book === selected;
  const noNewMove = replyWithheld || !dataset || (completeBranches?.length > 1
    ? !branchesReady || Boolean(selected && (!current || current.error))
    : !shown.length || Boolean(selected && (!current || current.error || matched === shown.length || continuationStart >= shown.length)));
  const deletable = line => dataset && selected && !replyWithheld && !current?.error &&
    Number.isSafeInteger(chosen?.revision) && Number.isInteger(line.start_at);
  const activeDeletion = deleteTarget && deleteTarget.dataset === dataset && deleteTarget.book.id === selected?.id &&
    deleteTarget.book.color === selected?.color && !replyWithheld && current?.disclosure_basis === deleteTarget.disclosureBasis &&
    chosen?.revision === deleteTarget.revision ? deleteTarget : null;
  if (deleteTarget && !activeDeletion) setDeleteTarget(null);
  function requestDeletion(line) {
    setDeleteNotice("");
    setDeleteTarget({ dataset, book: selected, revision: chosen.revision, line, disclosureBasis: current.disclosure_basis });
  }
  const refreshAfterTrim = useEffectEvent(({ dataset: addressedDataset, message }) => {
    if (activeDataset !== addressedDataset) return;
    setDeleteTarget(null);
    setDeleteNotice(message ?? "");
    primaryPgn.current = null;
    externalTape.current = null;
    setParkedTape(null);
    setSession(prior => usesSavedTape(prior.analysis) ? { ...prior, analysis: null } : prior);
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
  const matchingGroups = groups.filter(item => item.matched === entered.length);
  const priorGroups = groups.filter(item => item.matched !== null)
    .sort((a, b) => b.matched - a.matched);
  return <section aria-label="Browse openings" className="opening-browser">
    <h1>Browse openings</h1>
    <div className="split analysis-workspace">
      <div inert={comparingEdit || undefined}>
        <WorkspaceBoard game={game} orientation={orientation} learnerColor={selected?.color} identity={analysis ? "opening-analysis" : "opening-game"}
          threatActive={!comparingEdit}
          history={history} ply={ply} seek={seek} analysis={workspace}
          flipped={flipped} onFlip={() => setSession(prior => ({ ...prior, flipped: !prior.flipped }))}
          departure={departureMove ? matched : undefined} moveLabelText={analysis ? "Analysis moves" : "Game moves"}
          onMove={ply < MAX_PLIES ? enter : undefined} onRejectedMove={() => sounds.play("illegal")} />
        {analysis && <WorkspacePgnImport route={route} color={orientation} scope={[dataset ?? activeDataset, selected?.id, selected?.color, analysis.sourceLine, analysis.savedReply, analysis.disclosureBasis]}
          active={Boolean(dataset && dataset === activeDataset && !comparingEdit && !overlayOpen && !document.hidden)} retainedDraft={primaryPgn} initialOpen={Boolean(analysis.pasteOpen)} onExternal={() => { externalTape.current = { dataset, session, primary: true }; }}
          onImport={importContinuation} onChoose={importContinuation} />}
        <form onSubmit={enterNotation} className="controls">
          <label>Move notation <input ref={notationInput} value={notation} placeholder="e4 or Nf3" maxLength={12}
            aria-invalid={Boolean(notationError)} autoCapitalize="off" spellCheck={false}
            onChange={event => { setNotation(event.target.value); setNotationError(""); }} /></label>
          <button type="submit" disabled={!notation.trim() || ply >= MAX_PLIES}>Play move</button>
        </form>
        {notationError && <p role="alert">{notationError}</p>}
        <div className="controls">
          {analysis
            ? <button type="button" onClick={() => { primaryPgn.current = null; setSession(prior => ({ ...prior, analysis: null })); }}>Back to game</button>
            : <button type="button" disabled={!entered.length} onClick={() =>
              setSession(prior => ({ ...prior, game: [], gamePly: 0 }))}>Start over</button>}
        </div>
      </div>
      <div>
        <div inert={comparingEdit || undefined}>
        {deleteNotice && <p role="status">{deleteNotice}</p>}
        {dataset && <DeleteLineMoves key={dataset + ":" + (activeDeletion?.line.id ?? "recovery")} dataset={dataset}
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
        <label>Repertoire <select aria-label="Repertoire" value={dataset && selected ? repertoireKey(selected) : ""} onChange={event =>
          select(catalogChoices.get(event.target.value) ?? null)}>
          <option value="">All repertoires</option>
          {choices.map(book => <option key={repertoireKey(book)} value={repertoireKey(book)}>
            {book.example_line ?? "Selected repertoire"} ({book.color})
          </option>)}
        </select></label>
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
        {chosen && <>
            {chosen.lines.length > 0 && <h2>{departed ? "Lines at the departure" : "Matching lines"}</h2>}
            <ul>{chosen.lines.map(line => <li key={line.id} className="controls">
              <button type="button" onClick={() => analyze(line)}>{line.name}</button>
              {deletable(line) && <button type="button" onClick={() => requestDeletion(line)}>Delete from a move onward in {line.name}…</button>}
              {onStudyOpening && dataset && <button type="button" aria-label={`Study line ${line.name}`}
                onClick={() => studyOpening(line)}>Study line</button>}
            </li>)}</ul>
            {chosen.more_lines && <button type="button" disabled={busy}
              onClick={() => setExtra({ line_after: chosen.more_lines })}>More saved lines</button>}
        </>}
        {onSparLine && dataset && selected && chosen?.spar_basis &&
          shown.length > 0 && shown.length <= 64 && matched >= shown.length &&
          shown.every((move,index)=>move===queryMoves[index]) &&
          <button type="button" onClick={()=>onSparLine({dataset,repertoire:selected.id,color:selected.color,moves:shown})}>Save as Spar line</button>}
        {onStudyOpening && dataset && selected && <button type="button" onClick={() => studyOpening(null)}>
          Study repertoire
        </button>}
        {current?.error && <p role="alert">{current.error}{" "}<button type="button" onClick={retry}>Retry book lookup</button></p>}
        {!current && dataset && !checkingHandoff && <p role="status">Checking saved lines…</p>}
        {replyWithheld && <p role="status">Saved replies are hidden during your active Study exercise.</p>}
        {onCoverage && dataset && selected && !replyWithheld && enteredRoute &&
            ply > 0 && ply <= (selected.color === "white" ? 19 : 20) && history[ply - 1] && <button type="button"
          onClick={() => onCoverage({ dataset, outside: {
            color: selected.color, target: selected.id, name: selectedName,
            route: { fen: route.fen, moves: route.moves.slice(0, ply - 1) },
            movement: history[ply - 1].lan,
          } })}>Review marking {moveLabel(history[ply - 1])} outside repertoire</button>}
        {!analysis && <>
          {!entered.length && <p>Choose a repertoire to browse or delete saved lines. Play moves on the board to narrow the matches.</p>}
          {chosen && <>
            {departureMove && <p role="status"><strong>{chosen.next.length ? "First move out of book" : "Book ends here"}</strong>
              {" · "}{moveLabel(departureMove)}{" · "}{departureMove.color === selected.color[0] ? "Your move" : "Opponent’s move"}</p>}
            {matched === null && <p>No standard-start line in this repertoire.</p>}
            {!replyWithheld && typeof matched === "number" && !departed && !chosen.next.length && <p>Book ends here.</p>}
            {savedMoves && <p>Book moves · {savedMoves}</p>}
          </>}
          <div className="controls">
            <button className="primary" type="button" onClick={() => analyze()}>{missedMove ? "Review your missed move" : departureMove ? "Analyze departure" : !replyWithheld && chosen && matched === shown.length ? "Edit repertoire at this position" : "Analyze position"}</button>
            {canAddPlayedLine && <button type="button" onClick={() => draft(entered)}>
              {replacementLabel || `Add played line through ${moveLabel(history.at(-1))}`}
            </button>}
          </div>
          {!chosen && <>
            {matchingGroups.length > 0 && <h2>Matching repertoires</h2>}
            {!replyWithheld && !matchingGroups.length && priorGroups.length > 0 && <h2>Check a repertoire for the departure</h2>}
            {!replyWithheld && !matchingGroups.length && !priorGroups.length && current && !current.error &&
              <p>{current.more_books ? "No matches on this page." : "No saved lines match these moves."}</p>}
            <ul>{(matchingGroups.length ? matchingGroups : priorGroups).map(group => <li key={repertoireKey(group.repertoire)}>
              <button type="button" onClick={() => select(group.repertoire)}>
                Browse or delete saved lines · {group.repertoire.example_line} ({group.repertoire.color})
              </button>
              {matchingBooks.includes(group) && <button type="button" onClick={() => analyze(null, group.repertoire)}>
                Edit {group.repertoire.example_line} at this position
              </button>}
            </li>)}</ul>
            {current?.more_books && <button type="button" disabled={busy}
              onClick={() => setExtra({ after: address(groups.at(-1).repertoire) })}>More repertoires</button>}
          </>}
        </>}
        {analysis && <>
          <div className="controls">
            {onStudyOpening && dataset && selected && analysis.sourceLine && <button type="button"
              onClick={() => studyOpening(analysis.sourceLine)}>Study line {analysis.sourceLine.name}</button>}
            {canTryGameMove && <button type="button" onClick={() => enter(gameMove.uci)}>
              Try your game move · {gameMove.san}
            </button>}
            {canReviewReply && !choosingReply && !resumableDraft && <button className="primary" type="button" onClick={() => {
              setReplacementPrompt({ route, book: selected });
              notationInput.current?.focus();
            }}>{next.length === 1 ? `Replace ${savedMoves} and its variations` : "Replace a saved reply"}</button>}
            {enteredRoute && (!selected || departed || !noNewMove) && <button className="primary" type="button" disabled={noNewMove || Boolean(resumableDraft)}
              onClick={() => draft(shown)}>{completeBranches?.length > 1 ? "Add branches to repertoire" : replacementLabel || "Add to repertoire"}</button>}
          </div>
          {choosingReply && canReviewReply && <p role="status">Choose the new reply from Move analysis, or play it on the board. You can review the affected variations before saving.</p>}
          {chosen && !replyWithheld && !current.error && <div aria-label="Coverage at this position">
            {matched === shown.length
              ? <p>{next.length === 1 ? "1 saved continuation" : `${next.length} saved continuations`}{savedMoves && ` · ${savedMoves}`}.
                {" "}{game.turn() !== selected.color[0] && "Play an opponent reply to build the next branch."}</p>
              : <p>This route has no saved continuation here.{replacementMove && " Preview the affected variations before confirming a replacement."}</p>}
          </div>}
          <div className="controls">
            {onCoverage && dataset && selected && !replyWithheld && enteredRoute && <button type="button"
              onClick={() => onCoverage({ dataset, book: address(selected), route: enteredRoute })}>Check coverage from here</button>}
          </div>
          {selected && noNewMove && !resumableDraft && analysis.lastGameMove &&
            <p>Play your reply here, or return to the game to check the full played line against this repertoire.</p>}
          {selected && departed && noNewMove && !analysis.lastGameMove && <p>Play your reply to add this continuation.</p>}
        </>}
        </div>
        {(analysis || parkedTape) && <WorkspaceTools game={parkedGame ?? game} analysis={workspace}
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
