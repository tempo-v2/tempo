import React, { useLayoutEffect, useRef, useSyncExternalStore } from "react";

const desktopBoardMedia = window.matchMedia("(min-width: 761px) and (not ((pointer: coarse) and (max-height: 500px)))");

function subscribeDesktopBoard(change) {
  if (typeof desktopBoardMedia.addEventListener === "function" &&
      typeof desktopBoardMedia.removeEventListener === "function") {
    desktopBoardMedia.addEventListener("change", change);
    return () => desktopBoardMedia.removeEventListener("change", change);
  }
  if (typeof desktopBoardMedia.addListener === "function" &&
      typeof desktopBoardMedia.removeListener === "function") {
    desktopBoardMedia.addListener(change);
    return () => desktopBoardMedia.removeListener(change);
  }
  return () => {};
}

export function useDesktopBoard() {
  return useSyncExternalStore(subscribeDesktopBoard, () => desktopBoardMedia.matches);
}

export function useBoardDetails(identity, alwaysScroll = false) {
  const desktop = useDesktopBoard();
  const ref = useRef(null);
  useLayoutEffect(() => {
    if ((desktop || alwaysScroll) && ref.current) ref.current.scrollTop = 0;
  }, [alwaysScroll, desktop, identity]);
  return { desktop, ref };
}

export function ExerciseLayout({ label, board, top, context, boardNote, detailIdentity, children }) {
  const studyLayout = Boolean(top);
  const { desktop, ref: detailRef } = useBoardDetails(detailIdentity, studyLayout);
  const viewportOwner = useRef(null);

  useLayoutEffect(() => {
    if (!studyLayout || desktop) return;
    const app = viewportOwner.current.closest("#root > div");
    const viewport = window.visualViewport;
    if (!app || !viewport) return;
    function fitViewport() {
      // Let the browser handle deliberate zoom and keep the keyboard inside the visible layout.
      if (viewport.scale !== 1) return;
      app.style.setProperty("--study-viewport-height", `${viewport.height}px`);
    }
    fitViewport();
    viewport.addEventListener("resize", fitViewport);
    return () => {
      viewport.removeEventListener("resize", fitViewport);
      app.style.removeProperty("--study-viewport-height");
    };
  }, [desktop, studyLayout]);

  return <section className={studyLayout ? "study study-main" : "study"} aria-label={label} ref={viewportOwner}>
    <div className="study-board">{board}</div>
    <div className="study-detail" ref={detailRef} tabIndex={studyLayout || desktop ? 0 : undefined}
      role="region" aria-label={label + " details"}>
      {top && <div className="study-top">{top}</div>}
      {context && <div className="study-context">{context}</div>}
      <div className="study-panel">{children}</div>
      {boardNote && <div className="study-board-note">{boardNote}</div>}
    </div>
  </section>;
}
