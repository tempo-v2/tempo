import React, { useEffect, useLayoutEffect, useState } from "react";
import { createRoot } from "react-dom/client";
import "@tempo-v2/core-components/styles.css";
import "./style.css";
import { Study } from "./study.jsx";
import { Drill } from "./drill.jsx";
import { StudyOpeningEditor } from "./edit_opening.jsx";
import { MarkedCards } from "./marked_cards.jsx";
import { DeleteOpeningCard, PersonalTacticEditor } from "./card_editors.jsx";
import { OpeningBrowser } from "./opening_browser.jsx";
import { decodeContinuation, readContinuation } from "./opening_continuation.js";
import { Openings, Tactics } from "./library.jsx";
import { Games } from "./games.jsx";
import { Settings } from "./settings.jsx";
import { TacticCapture } from "./tactic_capture.jsx";
import { createBoardSounds } from "./sounds.js";
import { PieceGlideContext, usePieceGlide } from "./piece_glide.js";
import { useOpeningPlayback } from "./opening_playback.js";
import { Notifications, ToastOutlet, useNotifications } from "./notifications.jsx";

import { Gaps } from "./gaps.jsx";
import { RepertoireConsistency } from "./repertoire_consistency.jsx";

const openingDraftKey = "tempo-opening-browser-draft";
function savedBrowserDraft() {
  try {
    const saved = JSON.parse(sessionStorage.getItem(openingDraftKey));
    return saved ? decodeContinuation(readContinuation(saved.dataset), saved.dataset) ?? saved : null;
  } catch { return null; }
}

const tabs = ["Study", "Drill", "Openings", "Tactics", "Games", "Settings"];

function App({ privateAccess }) {
  const { showOn } = useNotifications();
  const [sounds] = useState(createBoardSounds);
  const [resumedDraft] = useState(savedBrowserDraft);
  const [page, setPage] = useState(resumedDraft ? "Openings" : "Study");
  const openingPlayback = useOpeningPlayback(page);
  const pieceGlide = usePieceGlide();
  const [openingEdit, setOpeningEdit] = useState(null);
  const [marked, setMarked] = useState(null);
  const [openingEdited, setOpeningEdited] = useState(null);
  const [openingTab,setOpeningTab] = useState(resumedDraft ? "Library" : "Browse");
  const [captureOpener, setCaptureOpener] = useState(null);
  const [captured, setCaptured] = useState(null);
  const [libraryJump, setLibraryJump] = useState(null);
  const [game, setGame] = useState(null);
  const [createOpening, setCreateOpening] = useState(false);
  const [draft, setDraft] = useState(resumedDraft);
  const [openingSettings, setOpeningSettings] = useState(false);
  function parkDraft(value) {
    if (value) sessionStorage.setItem(openingDraftKey, JSON.stringify(value));
    else sessionStorage.removeItem(openingDraftKey);
    setDraft(value);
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
      {page === "Openings" && <nav aria-label="Openings">{["Browse","Library","Gaps","Review similar positions"].map(t=><button key={t} aria-pressed={openingTab===t} onClick={()=>setOpeningTab(t)}>{t}</button>)}</nav>}
      {page === "Openings" && openingTab==="Browse" && <OpeningBrowser
        sounds={sounds} onDraft={editBrowserDraft} onSettings={openExplorerSettings}
        onResumeDraft={draft?.source === "browser" ? () => setOpeningTab("Library") : undefined} />}
      {page === "Openings" && openingTab==="Gaps" && <Gaps/>}
      {page === "Openings" && openingTab==="Review similar positions" && <RepertoireConsistency/>}
      {page === "Openings" && openingTab==="Library" && <Openings sounds={sounds} beginCreate={createOpening} fromGame={draft}
        onBrowserDraft={draft?.source === "browser" ? parkDraft : undefined}
        onBackToBoard={draft?.source === "browser" ? backToBoard : undefined}
        onSaved={() => { try { parkDraft(null); } catch { setDraft(null); } }} />}
      {page === "Tactics" && <Tactics sounds={sounds} overlayOpen={Boolean(captureOpener)}
        openGame={openGame} openCapture={openCapture} captured={captured}
        libraryJump={libraryJump} onLibraryJump={setLibraryJump} />}
      {page === "Games" && <Games sounds={sounds} jump={game} addOpening={addOpening} openBoard={openBoard} settings={() => setPage("Settings")} />}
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
