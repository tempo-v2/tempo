import React, { useEffect, useLayoutEffect, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import "@tempo-v2/core-components/styles.css";
import "./style.css";
import { Study } from "./study.jsx";
import { Drill } from "./drill.jsx";
import { StudyOpeningEditor } from "./edit_opening.jsx";
import { MarkedCards } from "./marked_cards.jsx";
import { DeleteOpeningCard, PersonalTacticEditor } from "./card_editors.jsx";
import { OpeningBrowser } from "./opening_browser.jsx";
import { isContinuationDraft } from "./opening_continuation.js";
import { Openings, Tactics } from "./library.jsx";
import { Games } from "./games.jsx";
import { Settings } from "./settings.jsx";
import { TacticCapture } from "./tactic_capture.jsx";
import { createBoardSounds } from "./sounds.js";
import { PieceGlideContext, usePieceGlide } from "./piece_glide.js";
import { useOpeningPlayback } from "./opening_playback.js";
import { Notifications, ToastOutlet, useNotifications } from "./notifications.jsx";

import { Gaps } from "./gaps.jsx";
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

const tabs = ["Study", "Drill", "Openings", "Tactics", "Games", "Settings"];

function App({ privateAccess }) {
  const { showOn } = useNotifications();
  const [sounds] = useState(createBoardSounds);
  const [page, setPage] = useState(() => hasParkedContinuation() ? "Openings" : "Study");
  const [navigationOpen, setNavigationOpen] = useState(false);
  const navigationToggle = useRef(null);
  function closeNavigation() {
    setNavigationOpen(false);
    if (navigationOpen) navigationToggle.current?.focus({ preventScroll: true });
  }
  const openingPlayback = useOpeningPlayback(page);
  const pieceGlide = usePieceGlide();
  const [openingEdit, setOpeningEdit] = useState(null);
  const [marked, setMarked] = useState(null);
  const [openingEdited, setOpeningEdited] = useState(null);
  const [openingTab,setOpeningTab] = useState("Browse");
  const [captureOpener, setCaptureOpener] = useState(null);
  const [captured, setCaptured] = useState(null);
  const [libraryJump, setLibraryJump] = useState(null);
  const [game, setGame] = useState(null);
  const [createOpening, setCreateOpening] = useState(false);
  const [draft, setDraft] = useState(null);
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
    if (current.page === "Openings" && current.openingTab === "Library" && sameContinuation(current.draft, value)) {
      openingView.current = { ...current, draft: value };
      setDraft(draft => sameContinuation(draft, value) ? value : draft);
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
      if (expected.source === "game") setCreateOpening(false);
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
    setOpeningTab("Browse");
    setPage("Openings");
  }
  function openContinuation(route) {
    try { parkDraft(route); } catch { /* The editor can still open. */ }
    setDraft({ ...route, resumed: true });
    setOpeningTab("Library");
  }
  function openExplorerSettings() {
    setOpeningSettings(true);
    setPage("Settings");
  }
  useEffect(() => sounds.watchSavedPreference(), [sounds]);
  useEffect(() => { sounds.preload(); }, [sounds]);
  useLayoutEffect(() => sounds.cancel, [sounds, page, openingTab, openingEdit]);
  function openPatterns() {
    setPage("Openings");
    setOpeningTab("Opening Patterns");
  }
  function openGame(id, ply, dataset) { setGame({ id, ply, dataset }); setPage("Games"); }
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
  function viewCaptured(puzzle) {
    setCaptured(puzzle);
    setLibraryJump(puzzle.id);
    showOn("page");
    setCaptureOpener(null);
    setPage("Tactics");
  }
  function addOpening(route) {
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
  return <PieceGlideContext value={pieceGlide.duration}>
  <div onPointerDownCapture={sounds.unlock} onPointerUpCapture={sounds.unlock} onKeyDownCapture={sounds.unlock}>
    <header className="app-header" onKeyDown={event => {
      if (navigationOpen && event.key === "Escape") closeNavigation();
    }} onBlur={event => {
      // A touch activation in WebKit may blur the toggle before dispatching the tab click.
      if (event.relatedTarget && !event.currentTarget.contains(event.relatedTarget)) setNavigationOpen(false);
    }}>
    <div className="header-actions"><strong>Tempo</strong>
      <button className="primary" onClick={openCapture}>Capture</button>
    </div>
    <button className="navigation-toggle" type="button" aria-label="Menu" aria-controls="main-navigation"
      aria-expanded={navigationOpen} ref={navigationToggle} onClick={event => {
        if (!navigationOpen) event.currentTarget.focus({ preventScroll: true });
        setNavigationOpen(!navigationOpen);
      }}>
      <span aria-hidden="true">☰</span>
    </button>
    <nav id="main-navigation" className={navigationOpen ? "navigation-open" : undefined} aria-label="Main navigation">
      {tabs.map((tab) => <button key={tab} onClick={() => { closeNavigation(); setPage(tab); setOpeningSettings(false); if (tab === "Openings")
        setOpeningTab("Browse"); setCreateOpening(false); setOpeningEdit(null); setMarked(null); setOpeningEdited(null); }}
        aria-current={page === tab ? "page" : undefined}>{tab}</button>)}
    </nav></header>
    <main>
      {page === "Drill" && <Drill overlayOpen={Boolean(captureOpener)} playbackDelayMs={openingPlayback.delay} />}
      {page === "Study" && openingEdit?.kind === "opening" && <StudyOpeningEditor target={openingEdit} sounds={sounds}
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
      {page === "Study" && !openingEdit && !marked && <Study key={openingEdited ? "edited-return" : "study"}
        onOpenGame={openGame} onEditCard={editCard} onMarkedCards={setMarked} openingEdited={openingEdited}
        sounds={sounds} playbackDelayMs={openingPlayback.delay} overlayOpen={Boolean(captureOpener)}
        showLichessAnalysis={!privateAccess}
        onAddOpening={() => addOpening(null)}
        onBrowseTactics={() => setPage("Tactics")} onCapture={privateAccess ? openCapture : undefined} />}
      {page === "Openings" && <nav aria-label="Openings">{["Browse","Library","Opening Patterns","Gaps","Review similar positions"].map(t=><button key={t} aria-pressed={openingTab===t} onClick={()=> {
        if (t === "Library" && openingTab !== t && isContinuationDraft(draft)) setDraft(null);
        setOpeningTab(t);
      }}>{t}</button>)}</nav>}
      {page === "Openings" && openingTab==="Browse" && <OpeningBrowser
        sounds={sounds} onDraft={openContinuation} onSettings={openExplorerSettings}
        readParkedDraft={readParkedDraft} />}
      {page === "Openings" && openingTab==="Opening Patterns" && <OpeningPatterns onReplay={openGame} onDraft={addOpening} />}
      {page === "Openings" && openingTab==="Gaps" && <Gaps/>}
      {page === "Openings" && openingTab==="Review similar positions" && <RepertoireConsistency/>}
      {page === "Openings" && openingTab==="Library" && <Openings sounds={sounds} beginCreate={createOpening} fromGame={draft}
        onContinuationDraft={isContinuationDraft(draft) ? parkDraft : undefined}
        onDiscardContinuation={expected => updateParkedContinuation(expected, () => null)}
        onBackToBoard={draft?.source === "browser" ? backToBoard : undefined}
        onBrowserReplacementSettled={browserReplacementSettled}
        continuationSettlement={continuationSettlement} onContinuationSaveSettled={continuationSaveSettled} onSaved={() => setDraft(null)} />}
      {page === "Tactics" && <Tactics sounds={sounds} overlayOpen={Boolean(captureOpener)}
        openGame={openGame} openCapture={openCapture} captured={captured}
        libraryJump={libraryJump} onLibraryJump={setLibraryJump}
        playbackDelayMs={openingPlayback.delay} showLichessAnalysis={!privateAccess} onEditCard={editCard} />}
      {page === "Games" && <Games sounds={sounds} jump={game} addOpening={addOpening}
        openBoard={openBoard} onOpeningPatterns={openPatterns} settings={() => setPage("Settings")} />}
      {page === "Settings" && <Settings sounds={sounds} pieceGlide={pieceGlide} openingPlayback={openingPlayback}
        openExplorer={openingSettings} onBackToOpenings={openingSettings ? openBoard : undefined} />}
    </main>
    <ToastOutlet surface="page" />
    {captureOpener && <TacticCapture onSaved={setCaptured} onViewSaved={viewCaptured} onClose={closeCapture} />}
  </div>
  </PieceGlideContext>;
}
const root = document.getElementById("root");
createRoot(root).render(<Notifications>
  <App privateAccess={root.dataset.profile === "private"} />
</Notifications>);
