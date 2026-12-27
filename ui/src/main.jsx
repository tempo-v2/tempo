import { LinePractice } from "./line_practice.jsx";
import { trackMobileViewport } from "./mobile_viewport.js";
import { Activity } from "./activity.jsx";
import React, { useEffect, useLayoutEffect, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import "@tempo-v2/core-components/styles.css";
import "./style.css";
import { Study } from "./study.jsx";
import { Spar } from "./spar.jsx";
import { Drill } from "./drill.jsx";
import { commandAttempt, readView, readViewWithRetry } from "./api.js";
import { StudyOpeningEditor, renderComparisonEditor } from "./edit_opening.jsx";
import { MarkedCards } from "./marked_cards.jsx";
import { DeleteOpeningCard, PersonalTacticEditor } from "./card_editors.jsx";
import { selectStudyRoute, studyRouteKey } from "./position_study.js";
import { OpeningBrowser } from "./opening_browser.jsx";
import { isContinuationDraft, readContinuation } from "./opening_continuation.js";
import { Openings, Tactics } from "./library.jsx";
import { Games } from "./games.jsx";
import { Settings } from "./settings.jsx";
import { createAppearance } from "./appearance.js";
import { TacticCapture } from "./tactic_capture.jsx";
import { createBoardSounds } from "./sounds.js";
import { PieceGlideContext, usePieceGlide } from "./piece_glide.js";
import { useOpeningPlayback } from "./opening_playback.js";
import { ThreatVisibility } from "./threat_overlay.jsx";
import { Notifications, ToastOutlet, useNotifications } from "./notifications.jsx";

import { OpeningGaps } from "./priority_gaps.jsx";
import { OpeningPatterns } from "./opening_patterns.jsx";
import { RepertoireConsistency } from "./repertoire_consistency.jsx";

const openingDraftKey = "tempo-opening-browser-draft";
const lastOpeningDraftKey = openingDraftKey + ":last";
const openingDraftFor = dataset => openingDraftKey + ":dataset:" + dataset;
const sameContinuation = (left, right) => isContinuationDraft(left) && isContinuationDraft(right) &&
  left.source === right.source && left.dataset === right.dataset && left.continuationId === right.continuationId;
const sameSaveRequest = (left, right) => JSON.stringify(left.saveRequest ?? null) === JSON.stringify(right.saveRequest ?? null);
const sameReplacementRequest = (left, right) => JSON.stringify(left.replacementEntry?.command ?? null) ===
  JSON.stringify(right.replacementEntry?.command ?? null);

function readParkedContinuation(key) {
  try { return JSON.parse(sessionStorage.getItem(key)); }
  catch { return null; }
}

function hasParkedContinuation() {
  try { return Boolean(sessionStorage.getItem(lastOpeningDraftKey) || sessionStorage.getItem(openingDraftKey)); }
  catch { return false; }
}

function savedContinuation(dataset) {
  const saved = readParkedContinuation(openingDraftFor(dataset)) ?? readParkedContinuation(openingDraftKey);
  return isContinuationDraft(saved) && saved.dataset === dataset ? saved : null;
}

const sameOpeningScope = (left, right) => left.dataset === right.dataset && left.repertoire === right.repertoire &&
  left.color === right.color && (left.line ?? null) === (right.line ?? null);

function clearOpeningStart(journal) {
  sessionStorage.removeItem(journal);
  sessionStorage.removeItem(journal + ":position");
}

async function settleOpeningStart(journal, saved, intent) {
  let receipt;
  try {
    receipt = await commandAttempt("study/opening-focus", intent, 3000);
  } catch (error) {
    // A dataset change cannot resolve what happened in the original dataset.
    if (error.code === "stale_dataset" || ![400, 409, 422].includes(error.status)) throw error;
    if (sessionStorage.getItem(journal) === saved) clearOpeningStart(journal);
    return { rejection: error };
  }
  if (receipt?.request !== intent.request || typeof receipt.active !== "boolean") {
    throw new Error("Could not confirm focused study.");
  }
  if (sessionStorage.getItem(journal) === saved) clearOpeningStart(journal);
  return { receipt };
}

const tabs = { Study: "Daily study", Drill: "Drill", Spar: "Play vs computer", Openings: "Openings", Tactics: "Tactics", Games: "Games", Activity: "System activity", Settings: "Settings" };
const openingTabs = {
  Browse: "Browse", Library: "Repertoires", "Opening Patterns": "Opening Patterns",
  Gaps: "Coverage gaps", "Review similar positions": "Review similar positions",
};

function App({ privateAccess }) {
  useLayoutEffect(trackMobileViewport, []);
  const { showOn } = useNotifications();
  const [sounds] = useState(createBoardSounds);
  const [appearance] = useState(createAppearance);
  const [sparRoute, setSparRoute] = useState(null);
  const [page, setPage] = useState(() => hasParkedContinuation() ? "Openings" : "Study");
  const [navigationOpen, setNavigationOpen] = useState(false);
  const navigationToggle = useRef(null);
  function closeNavigation() {
    setNavigationOpen(false);
    if (navigationOpen) navigationToggle.current?.focus({ preventScroll: true });
  }
  const pieceGlide = usePieceGlide();
  const [openingEdit, setOpeningEdit] = useState(null);
  const [marked, setMarked] = useState(null);
  const [openingEdited, setOpeningEdited] = useState(null);
  const [coverageStart, setCoverageStart] = useState(null);
  const onCoverageSaveDenied = useRef(null);
  const [analysisStart, setAnalysisStart] = useState(null);
  const [openingTab,setOpeningTab] = useState("Browse");
  const [openingStudy, setOpeningStudy] = useState(null);
  const [learnSide, setLearnSide] = useState();
  const [openingStudyBook, setOpeningStudyBook] = useState(null);
  const [openingStudyMode, setOpeningStudyMode] = useState(null);
  const [openingStudyError, setOpeningStudyError] = useState(null);
  const [backlogStudySource, setBacklogStudySource] = useState(null);
  const scopedDrill = page === "Opening study" && openingStudy && openingStudyMode === "recall";
  const mountedStudy = page === "Study" && !openingEdit && !marked;
  const studyKey = openingEdited ? "edited-return" : "study";
  let playbackConsumer = null;
  if (scopedDrill) playbackConsumer = "scoped Drill";
  if (mountedStudy) playbackConsumer = studyKey;
  if (page === "Drill" || page === "Settings") playbackConsumer = page;
  if (page === "Tactics") playbackConsumer = backlogStudySource;
  const openingPlayback = useOpeningPlayback(playbackConsumer);
  const openingStudySelection = useRef(null);
  const openingStudyDelivery = useRef(null);
  useEffect(() => () => openingStudyDelivery.current?.abort(), []);

  // A disclosed route belongs to this visible visit only. Never retain it
  // in the Study selection or recover it through a focus receipt.
  const [practiceTape, setPracticeTape] = useState(null);
  useLayoutEffect(() => {
    const clear = () => {
      if (document.hidden || page !== "Opening study" || openingStudyMode === "recall" || openingStudyMode === "starting") {
        setPracticeTape(null);
        setOpeningStudyMode(mode => mode === "practice" ? null : mode);
      }
    };
    clear();
    document.addEventListener("visibilitychange", clear);
    return () => document.removeEventListener("visibilitychange", clear);
  }, [page, openingStudyMode]);

  function chooseOpeningStudy({ route, practiceAt, ...opening }) {
    setPracticeTape(route || opening.moves ? { route, moves: opening.moves, color: opening.color, name: opening.name, practiceAt } : null);
    openingStudyDelivery.current?.abort();
    openingStudySelection.current = opening;
    setOpeningStudy(opening);
    setOpeningStudyBook(null);
    setOpeningStudyMode(openingStudyDelivery.current ? "starting" : practiceAt != null ? "practice" : null);
    setOpeningStudyError(null);
    setPage("Opening study");
  }

  const previousRoutes = useRef(new Map());
  function rememberRoute({ key, choice }) {
    const recent = previousRoutes.current;
    recent.delete(key);
    recent.set(key, choice);
    if (recent.size > 32) recent.delete(recent.keys().next().value);
  }
  async function startOpeningIntroductions(mode = "learn") {
    const selection = openingStudySelection.current;
    if (!selection || openingStudyDelivery.current || document.hidden) return;
    const { dataset, repertoire, color } = selection;
    let line = selection.line;
    let ranked;
    const journal = "tempo.opening-focus:" + dataset;
    const delivery = new AbortController();
    // Visibility owns disposable selection and its handoff. A journaled
    // Focus command settles independently through settleOpeningStart.
    const cancelIfHidden = () => { if (document.hidden) delivery.abort(); };
    const stillSelected = () => !delivery.signal.aborted && !document.hidden &&
      openingStudySelection.current === selection;
    function showOutcome({ receipt, rejection }) {
      if (!stillSelected()) return;
      if (rejection) throw rejection;
      if (!receipt.active) {
        setOpeningStudyError("The selected Study scope changed. Choose Learn new moves again.");
        return;
      }
      setOpeningStudy(current => ({ ...current, line, focusRequest: receipt.request }));
      setPage("Study");
    }

    openingStudyDelivery.current = delivery;
    document.addEventListener("visibilitychange", cancelIfHidden);
    setOpeningStudyMode("starting");
    setOpeningStudyError(null);
    try {
      if (mode === "review") {
        if (selection.moves) {
          ranked = await selectStudyRoute(selection, mode, previousRoutes.current, delivery.signal);
          if (!stillSelected()) return;
          rememberRoute(ranked);
          // A fresh Review owns one session even if ranking returns the
          // same route. Retries within this launch reuse the same identity.
          setOpeningStudy({ ...selection, line: ranked.line,
            reviewLaunch: crypto.randomUUID().replaceAll("-", "") });
        }
        setOpeningStudyMode("recall");
        return;
      }
      const saved = sessionStorage.getItem(journal);
      if (saved !== null) {
        const previous = JSON.parse(saved);
        if (previous?.action !== "start" || previous.dataset !== dataset) {
          throw new Error("Could not recover the saved Study request.");
        }
        // A bookmark is presentation state, outside the immutable Focus command.
        const bookmark = readParkedContinuation(journal + ":position");
        const recovered = bookmark?.request === previous.request &&
          bookmark.choice?.line === previous.line && typeof bookmark.key === "string" &&
          typeof bookmark.choice?.exact === "boolean" && typeof bookmark.choice.score === "string" &&
          /^\d{0,2560}$/.test(bookmark.choice.score);
        const addressed = recovered && selection.moves && bookmark.key === studyRouteKey(selection, mode);
        const outcome = await settleOpeningStart(journal, saved, previous);
        if (recovered && outcome.receipt?.active) rememberRoute(bookmark);
        if (addressed || (!selection.moves && sameOpeningScope(previous, selection))) {
          line = previous.line;
          showOutcome(outcome);
          return;
        }
        if (!stillSelected()) return;
      }

      if (selection.moves) {
        ranked = await selectStudyRoute(selection, mode, previousRoutes.current, delivery.signal);
        if (!stillSelected()) return;
        line = ranked.line;
      }
      const context = await readView("context", delivery.signal);
      if (!stillSelected()) return;
      if (context?.dataset !== dataset) throw new Error("The Study dataset changed. Choose the opening again.");
      const basis = await readViewWithRetry("study/opening-focus?" + new URLSearchParams({ dataset }), delivery.signal);
      if (!stillSelected()) return;
      const intent = { action: "start", request: crypto.randomUUID().replaceAll("-", ""),
        dataset, repertoire, color, line, expected: basis.revision, day: basis.day };
      const envelope = JSON.stringify(intent);
      if (ranked) sessionStorage.setItem(journal + ":position",
        JSON.stringify({ request: intent.request, key: ranked.key, choice: ranked.choice }));
      sessionStorage.setItem(journal, envelope);
      const outcome = await settleOpeningStart(journal, envelope, intent);
      if (ranked && outcome.receipt?.active) rememberRoute(ranked);
      showOutcome(outcome);
    } catch (problem) {
      if (stillSelected()) setOpeningStudyError(problem.message);
    } finally {
      document.removeEventListener("visibilitychange", cancelIfHidden);
      openingStudyDelivery.current = null;
      setOpeningStudyMode(current => current === "starting" ? null : current);
    }
  }
  const [captureOpener, setCaptureOpener] = useState(null);
  const [captured, setCaptured] = useState(null);
  const [libraryJump, setLibraryJump] = useState(null);
  const [gamePuzzleJump, setGamePuzzleJump] = useState(null);
  const [game, setGame] = useState(null);
  const [createOpening, setCreateOpening] = useState(false);
  const [draft, setDraft] = useState(null);
  const [libraryMount, setLibraryMount] = useState(0);
  const [continuationSettlement, setContinuationSettlement] = useState(null);
  const parkedDrafts = useRef(new Map());
  const openingView = useRef({ page, openingTab, draft });
  useLayoutEffect(() => { openingView.current = { page, openingTab, draft }; }, [page, openingTab, draft]);
  const [openingSettings, setOpeningSettings] = useState(false);
  function readParkedDraft(dataset) {
    return parkedDrafts.current.get(dataset) ?? savedContinuation(dataset);
  }
  function parkDraft(value) {
    const current = openingView.current;
    const adoptLibraryDraft = value.source === "library" && !isContinuationDraft(current.draft);
    if (current.page === "Openings" && current.openingTab === "Library" &&
        (sameContinuation(current.draft, value) || adoptLibraryDraft)) {
      openingView.current = { ...current, draft: value };
      setDraft(draft => sameContinuation(draft, value) || adoptLibraryDraft && !isContinuationDraft(draft) ? value : draft);
    }
    parkedDrafts.current.set(value.dataset, value);
    sessionStorage.setItem(openingDraftFor(value.dataset), JSON.stringify(value));
    sessionStorage.setItem(lastOpeningDraftKey, value.dataset);
    const legacy = readParkedContinuation(openingDraftKey);
    if (sameContinuation(legacy, value) && (!legacy.saveRequest || sameSaveRequest(legacy, value))) {
      sessionStorage.removeItem(openingDraftKey);
    }
  }
  function updateParkedContinuation(expected, update, matchesRequest = sameSaveRequest) {
    const matches = value => sameContinuation(value, expected) && matchesRequest(value, expected);
    const { dataset } = expected;
    if (matches(openingView.current.draft)) openingView.current = { ...openingView.current, draft: update(openingView.current.draft) };
    setDraft(current => matches(current) ? update(current) : current);
    const parked = parkedDrafts.current.get(dataset);
    if (matches(parked)) {
      const next = update(parked);
      if (next) parkedDrafts.current.set(dataset, next);
      else parkedDrafts.current.delete(dataset);
    }
    for (const key of [openingDraftFor(dataset), openingDraftKey]) {
      const current = readParkedContinuation(key);
      if (!matches(current)) continue;
      const next = update(current);
      if (next) sessionStorage.setItem(key, JSON.stringify(next));
      else sessionStorage.removeItem(key);
    }
    if (sessionStorage.getItem(lastOpeningDraftKey) === dataset && !savedContinuation(dataset)) {
      sessionStorage.removeItem(lastOpeningDraftKey);
    }
  }
  function continuationSaveSettled(expected, { accepted, originActive, error }) {
    const active = openingView.current;
    const currentEditor = active.page === "Openings" && active.openingTab === "Library" &&
      sameContinuation(active.draft, expected) && sameSaveRequest(active.draft, expected);
    if (currentEditor) setContinuationSettlement({ dataset: expected.dataset, continuationId: expected.continuationId,
      saveRequest: expected.saveRequest, accepted, error });
    updateParkedContinuation(expected, current => accepted ? null : { ...current, saveRequest: null });
    if (currentEditor && accepted) {
      if (expected.source === "game" || expected.source === "library" || expected.source === "study") setCreateOpening(false);
      if (expected.source === "browser" && originActive) openBoard();
    }
  }
  function browserReplacementSettled(expected, { accepted, error }) {
    const active = openingView.current;
    if (active.page === "Openings" && active.openingTab === "Library" &&
      sameContinuation(active.draft, expected) && sameReplacementRequest(active.draft, expected)) {
      setContinuationSettlement({ dataset: expected.dataset, continuationId: expected.continuationId,
        replacementCommand: expected.replacementEntry.command, accepted, error });
    }
    updateParkedContinuation(expected, current => ({
      ...current, replacementEntry: null, replacementSaved: accepted || current.replacementSaved,
    }), sameReplacementRequest);
  }
  function backToBoard() {
    try { updateParkedContinuation(draft, () => null); } catch { /* Explicitly leaving the editor. */ }
    openBoard();
  }
  function openBoard() {
    setAnalysisStart(null);
    setOpeningTab("Browse");
    setPage("Openings");
  }
  function openContinuation(route) {
    try { parkDraft(route); } catch { /* The editor can still open. */ }
    setDraft({ ...route, resumed: true });
    setOpeningTab("Library");
  }
  function authorSavedAnalysis(route) {
    if (readParkedDraft(route.dataset) || readContinuation(route.dataset)) throw new Error("Resume or discard the existing repertoire draft before adding these branches.");
    openContinuation({ ...route, source: route.source === "study" ? "study" : "browser", continuationId: crypto.randomUUID() });
    setLibraryMount(value => value + 1);
    setOpeningEdit(null);
    setPage("Openings");
  }
  function openExplorerSettings() {
    setOpeningSettings(true);
    setPage("Settings");
  }
  useEffect(() => sounds.watchSavedPreference(), [sounds]);
  useEffect(() => appearance.watchSavedPreference(), [appearance]);
  useEffect(() => { sounds.preload(); }, [sounds]);
  useLayoutEffect(() => sounds.cancel, [sounds, page, openingTab, openingEdit]);
  function openPatterns() {
    setPage("Openings");
    setOpeningTab("Opening Patterns");
  }
  function openGame(id, ply, dataset) { setGamePuzzleJump(null); setGame({ id, ply, dataset }); setPage("Games"); }
  function practiceGameTactic(address) { setGamePuzzleJump(address); setPage("Tactics"); }
  function openCapture(event) {
    setNavigationOpen(false);
    showOn("capture");
    setCaptureOpener(event.currentTarget);
  }
  function closeCapture() {
    showOn("page");
    setCaptureOpener(null);
    requestAnimationFrame(() => captureOpener?.focus({ preventScroll: true }));
  }
  function viewCaptured(puzzle, tab = "library") {
    setCaptured(puzzle);
    setLibraryJump({ id: puzzle.id, tab });
    showOn("page");
    setCaptureOpener(null);
    setPage("Tactics");
  }
  function prepareSpar(route) {
    setSparRoute(route);
    setPage("Spar");
  }
  function openSavedOpenings(side) {
    setDraft(null);
    setLearnSide(side);
    setCreateOpening(false);
    setOpeningStudyBook(null);
    setOpeningTab("Library");
    setPage("Openings");
  }
  function addOpening(route, side) {
    setLearnSide(side);
    setCreateOpening(true);
    setOpeningTab("Library");
    setDraft(route?.source === "game" ? { ...route, continuationId: crypto.randomUUID() } : route);
    setPage("Openings");
  }
  function editCard(target) {
    setOpeningEdited(null);
    setOpeningEdit(target);
    setPage("Study");
  }
  const wideWorkspace = page === "Games" || (page === "Openings" &&
    ["Browse", "Opening Patterns", "Gaps", "Review similar positions"].includes(openingTab));
  return <PieceGlideContext value={pieceGlide.duration}>
  <div className={wideWorkspace ? "wide-workspace" : undefined}
    onPointerDownCapture={sounds.unlock} onPointerUpCapture={sounds.unlock} onKeyDownCapture={sounds.unlock}>
    <header className="app-header" onKeyDown={event => {
      if (navigationOpen && event.key === "Escape") closeNavigation();
    }} onBlur={event => {
      // A touch activation in WebKit may blur the toggle before dispatching the tab click.
      if (event.relatedTarget && !event.currentTarget.contains(event.relatedTarget)) setNavigationOpen(false);
    }}>
    <strong>Tempo</strong>
    <button className="navigation-toggle" type="button" aria-label="Menu" aria-controls="main-navigation"
      aria-expanded={navigationOpen} ref={navigationToggle} onClick={event => {
        if (!navigationOpen) event.currentTarget.focus({ preventScroll: true });
        setNavigationOpen(!navigationOpen);
      }}>
      <span aria-hidden="true">☰</span>
    </button>
    <nav id="main-navigation" className={navigationOpen ? "navigation-open" : undefined} aria-label="Main navigation">
      {Object.entries(tabs).map(([tab, label]) => <button key={tab} onClick={() => { closeNavigation(); setLearnSide(undefined); setAnalysisStart(null); setCoverageStart(null); openingStudyDelivery.current?.abort(); openingStudySelection.current = null; setPage(tab); setOpeningSettings(false); setOpeningStudy(null); setOpeningStudyBook(null); setOpeningStudyMode(null); if (tab === "Openings")
        setOpeningTab("Browse"); setCreateOpening(false); setOpeningEdit(null); setMarked(null); setOpeningEdited(null); }}
        aria-current={(page === "Opening study" ? "Openings" : page) === tab ? "page" : undefined}>{label}</button>)}
    </nav>
    <button className="capture-puzzle" aria-haspopup="dialog" onClick={openCapture}>Capture puzzle</button>
    </header>
    <ThreatVisibility value={!captureOpener}><main>
      {page === "Opening study" && openingStudy && (openingStudyMode === "practice" && practiceTape
        ? <LinePractice selection={practiceTape} onExit={() => setOpeningStudyMode(null)} />
        : scopedDrill
        ? <Drill opening={openingStudy} onLearn={() => startOpeningIntroductions()} onExit={() => setOpeningStudyMode(null)}
          playbackDelayMs={openingPlayback.delay} overlayOpen={Boolean(captureOpener)} />
        : <section>
          <h1>{openingStudy.name}</h1>
          <p>{openingStudy.moves ? "From move one through this position · Maia order" : openingStudy.line ? "Saved line" : "Entire repertoire"}</p>
          <button onClick={() => setPage("Openings")} disabled={openingStudyMode === "starting"}>Back to Openings</button>
          {openingStudyError && <p role="alert">{openingStudyError}</p>}
          {(practiceTape?.route?.moves.length || practiceTape?.moves?.length) > 0 && <div>
            <button disabled={openingStudyMode === "starting"} onClick={() => setOpeningStudyMode("practice")}>Practise from a chosen move</button>
            <p>Choose where to start and play to the end without changing reviews.</p>
          </div>}
          <p>Learn new moves adds them to your reviews. Recall learned moves starts a drill without changing review dates.</p>
          <div className="controls">
            {!openingStudy.moves && !openingStudy.line && <button disabled={openingStudyMode === "starting"} onClick={() => {
              setOpeningStudyBook({ id: openingStudy.repertoire, color: openingStudy.color,
                example_line: openingStudy.name, dataset: openingStudy.dataset });
              setOpeningTab("Library");
              setPage("Openings");
            }}>Choose a saved line</button>}
            <button disabled={openingStudyMode === "starting"} onClick={() => startOpeningIntroductions("review")}>{openingStudy.moves ? "Review" : "Recall learned moves"}</button>
            <button className="primary" disabled={openingStudyMode === "starting"} onClick={() => startOpeningIntroductions()}>
              {openingStudyMode === "starting" ? "Preparing study…" : "Learn new moves"}
            </button>
          </div>
        </section>)}
      {page === "Drill" && <Drill onLearn={openSavedOpenings} overlayOpen={Boolean(captureOpener)} playbackDelayMs={openingPlayback.delay} />}
      {page === "Study" && openingEdit?.kind === "opening" && <StudyOpeningEditor target={openingEdit} sounds={sounds} onAuthor={authorSavedAnalysis}
        onCancel={() => setOpeningEdit(null)}
        onPendingSave={() => { setOpeningEdit(null); setMarked(null); setOpeningTab("Library"); setPage("Openings"); }}
        onSaved={line => {
          if (!marked) setOpeningEdited({ ...openingEdit, requeued: line.requeued });
          setOpeningEdit(null);
        }} />}
      {page === "Study" && openingEdit?.kind === "tactic" && <PersonalTacticEditor target={openingEdit}
        onBack={() => setOpeningEdit(null)} onSaved={() => { setOpeningEdit(null); }} />}
      {page === "Study" && openingEdit?.kind === "delete_opening" && <DeleteOpeningCard target={openingEdit}
        onBack={() => setOpeningEdit(null)} onSaved={() => setOpeningEdit(null)} />}
      {page === "Study" && marked && !openingEdit && <MarkedCards dataset={marked}
        onBack={() => setMarked(null)}
        onEdit={detail => editCard({ ...detail.target, dataset: marked, kind: detail.kind })}
        onDeleteOpening={detail => editCard({ ...detail.target, dataset: marked, kind: "delete_opening", title: detail.title })} />}
      {mountedStudy && <Study key={studyKey} onAuthor={authorSavedAnalysis}
        onOpenGame={openGame} onEditCard={editCard} onMarkedCards={setMarked} openingEdited={openingEdited}
        openingFocusSelection={openingStudy} onOpeningFocusStop={openingStudy ? () => setPage("Opening study") : undefined}
        sounds={sounds} playbackDelayMs={openingPlayback.delay} overlayOpen={Boolean(captureOpener)}
        showLichessAnalysis={!privateAccess}
        onAddOpening={() => addOpening(null)} onLearn={() => openSavedOpenings()}
        onDrill={selection => {
          chooseOpeningStudy(selection);
          setOpeningStudyMode("recall");
          setPage("Opening study");
        }}
        onBrowseTactics={() => setPage("Tactics")} onCapture={privateAccess ? openCapture : undefined} />}
      {page === "Openings" && <nav className="section-nav" aria-label="Openings">{Object.entries(openingTabs).map(([t, label]) =><button key={t} aria-pressed={openingTab===t} onClick={()=> {
        if (t === "Library" && openingTab !== t && isContinuationDraft(draft)) setDraft(null);
        setCoverageStart(null);
        setAnalysisStart(null);
        setOpeningTab(t);
      }}>{label}</button>)}</nav>}
      {page === "Openings" && openingTab==="Browse" && <OpeningBrowser overlayOpen={Boolean(captureOpener)}
        sounds={sounds} onDraft={openContinuation} onSettings={openExplorerSettings}
        start={analysisStart} onStarted={() => setAnalysisStart(null)}
        readParkedDraft={readParkedDraft} onStudyOpening={chooseOpeningStudy}
        onPractice={book => { setOpeningStudyBook(book); setOpeningTab("Library"); }}
        onSparLine={prepareSpar}
        onCoverage={start => { setCoverageStart(start); setOpeningTab("Gaps"); }}
        renderEditor={(target, handlers) => renderComparisonEditor(target, { ...handlers, sounds, onAuthor: authorSavedAnalysis })} />}
      {page === "Openings" && openingTab==="Opening Patterns" && <OpeningPatterns onCreate={side => addOpening(null, side)} onGames={() => setPage("Games")} onReplay={openGame} onDraft={addOpening} />}
      {page === "Openings" && openingTab==="Gaps" && <OpeningGaps start={coverageStart}
        renderEditor={(target, handlers) => renderComparisonEditor(target, { ...handlers, sounds, onAuthor: authorSavedAnalysis })}
        onSettings={openExplorerSettings} onDurableDenial={onCoverageSaveDenied} />}
      {page === "Openings" && openingTab==="Review similar positions" && <RepertoireConsistency onCreate={() => addOpening(null)} renderEditor={(target, handlers) => renderComparisonEditor(target, { ...handlers, sounds, onAuthor: authorSavedAnalysis })} />}
      {page === "Openings" && openingTab==="Library" && <Openings learnSide={learnSide} onSparLine={prepareSpar} key={libraryMount} sounds={sounds} onAuthor={authorSavedAnalysis} beginCreate={createOpening} fromGame={draft}
        onStudyOpening={chooseOpeningStudy} initialRepertoire={openingStudyBook}
        onContinueReply={start => { openBoard(); setAnalysisStart(start); }}
        onContinuationDraft={parkDraft} readParkedDraft={readParkedDraft}
        onDiscardContinuation={expected => updateParkedContinuation(expected, () => null)}
        onBackToBoard={draft?.source === "browser" ? backToBoard : undefined}
        onBrowserReplacementSettled={browserReplacementSettled}
        continuationSettlement={continuationSettlement} onContinuationSaveSettled={continuationSaveSettled} onSaved={() => setDraft(null)} />}
      {page === "Tactics" && <Tactics onCapture={openCapture} sounds={sounds} overlayOpen={Boolean(captureOpener)}
        openGame={openGame} captured={captured}
        gamePuzzleJump={gamePuzzleJump} onGamePuzzleJump={setGamePuzzleJump}
        libraryJump={libraryJump} onLibraryJump={setLibraryJump}
        onBacklogStudy={setBacklogStudySource} onAuthor={authorSavedAnalysis}
        playbackDelayMs={openingPlayback.delay} showLichessAnalysis={!privateAccess} onEditCard={editCard} />}
      {page === "Spar" && <Spar onOpenings={() => openSavedOpenings()} initialRoute={sparRoute} onInitialRouteUsed={()=>setSparRoute(null)} />}
      {page === "Games" && <Games sounds={sounds} jump={game} addOpening={addOpening}
        openBoard={openBoard} onOpeningPatterns={openPatterns} onPracticeTactic={practiceGameTactic} settings={() => setPage("Settings")} />}
      {page === "Activity" && <Activity />}
      {page === "Settings" && <Settings appearance={appearance} sounds={sounds} pieceGlide={pieceGlide} openingPlayback={openingPlayback}
        openExplorer={openingSettings} onBackToOpenings={openingSettings ? openBoard : undefined} />}
    </main></ThreatVisibility>
    <ToastOutlet surface="page" />
    {captureOpener && <TacticCapture onSaved={setCaptured} onViewSaved={viewCaptured} onClose={closeCapture} />}
  </div>
  </PieceGlideContext>;
}
const root = document.getElementById("root");
createRoot(root).render(<Notifications>
  <App privateAccess={root.dataset.profile === "private"} />
</Notifications>);
