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

function hasParkedBrowserDraft() {
  try { return Boolean(sessionStorage.getItem(lastOpeningDraftKey) || sessionStorage.getItem(openingDraftKey)); }
  catch { return false; }
}

function savedBrowserDraft(dataset) {
  try {
    const saved = JSON.parse(sessionStorage.getItem(openingDraftFor(dataset)) ?? sessionStorage.getItem(openingDraftKey));
    return saved?.source === "browser" && saved.dataset === dataset ? saved : null;
  } catch { return null; }
}

const tabs = ["Study", "Drill", "Openings", "Tactics", "Games", "Settings"];

function App({ privateAccess }) {
  const { showOn } = useNotifications();
  const [sounds] = useState(createBoardSounds);
  const [page, setPage] = useState(() => hasParkedBrowserDraft() ? "Openings" : "Study");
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
  const parkedDrafts = useRef(new Map());
  const [openingSettings, setOpeningSettings] = useState(false);
  function readParkedDraft(dataset) {
    return parkedDrafts.current.get(dataset) ?? savedBrowserDraft(dataset);
  }
  function parkDraft(value) {
    setDraft(value);
    if (value) {
      parkedDrafts.current.set(value.dataset, value);
      sessionStorage.setItem(openingDraftFor(value.dataset), JSON.stringify(value));
      sessionStorage.setItem(lastOpeningDraftKey, value.dataset);
    } else if (draft?.source === "browser") {
      const { dataset } = draft;
      parkedDrafts.current.delete(dataset);
      try {
        const legacy = JSON.parse(sessionStorage.getItem(openingDraftKey));
        if (legacy?.dataset === dataset) sessionStorage.removeItem(openingDraftKey);
      } catch { /* An unusable legacy entry cannot restore a draft. */ }
      sessionStorage.removeItem(openingDraftFor(dataset));
      if (sessionStorage.getItem(lastOpeningDraftKey) === dataset) sessionStorage.removeItem(lastOpeningDraftKey);
    }
  }
  function backToBoard() {
    try { parkDraft(null); } catch { setDraft(null); }
    openBoard();
  }
  function openBoard() {
    setOpeningTab("Browse");
    setPage("Openings");
  }
  function editBrowserDraft(route) {
    try { parkDraft(route); } catch { setDraft(route); }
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
  function addOpening(route) { setCreateOpening(true); setOpeningTab("Library"); setDraft(route); setPage("Openings"); }
  function editCard(target) {
    setOpeningEdited(null);
    setOpeningEdit(target);
  }
  return <PieceGlideContext value={pieceGlide.duration}>
  <div onPointerDownCapture={sounds.unlock} onPointerUpCapture={sounds.unlock} onKeyDownCapture={sounds.unlock}>
    <header><div className="header-actions"><strong>Tempo</strong>
      <button className="primary" onClick={openCapture}>Capture</button>
    </div><nav aria-label="Main navigation">
      {tabs.map((tab) => <button key={tab} onClick={() => { setPage(tab); setOpeningSettings(false); if (tab === "Openings")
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
        if (t === "Library" && openingTab !== t && draft?.source === "browser") setDraft(null);
        setOpeningTab(t);
      }}>{t}</button>)}</nav>}
      {page === "Openings" && openingTab==="Browse" && <OpeningBrowser
        sounds={sounds} onDraft={editBrowserDraft} onSettings={openExplorerSettings}
        readParkedDraft={readParkedDraft} />}
      {page === "Openings" && openingTab==="Opening Patterns" && <OpeningPatterns onReplay={openGame} onDraft={addOpening} />}
      {page === "Openings" && openingTab==="Gaps" && <Gaps/>}
      {page === "Openings" && openingTab==="Review similar positions" && <RepertoireConsistency/>}
      {page === "Openings" && openingTab==="Library" && <Openings sounds={sounds} beginCreate={createOpening} fromGame={draft}
        onBrowserDraft={draft?.source === "browser" ? parkDraft : undefined}
        onBackToBoard={draft?.source === "browser" ? backToBoard : undefined}
        onSaved={() => { try { parkDraft(null); } catch { setDraft(null); } }} />}
      {page === "Tactics" && <Tactics sounds={sounds} overlayOpen={Boolean(captureOpener)}
        openGame={openGame} openCapture={openCapture} captured={captured}
        libraryJump={libraryJump} onLibraryJump={setLibraryJump} />}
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
