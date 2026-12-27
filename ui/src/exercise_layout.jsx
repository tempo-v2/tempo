import React, { useLayoutEffect, useRef, useSyncExternalStore } from "react";

const desktopQuery = "(min-width: 761px) and (not ((pointer: coarse) and (max-height: 500px)))";

function subscribeDesktopBoard(change) {
  const desktopBoardMedia = window.matchMedia(desktopQuery);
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
  return useSyncExternalStore(subscribeDesktopBoard, () => window.matchMedia(desktopQuery).matches);
}

export function useBoardDetails(identity, alwaysScroll = false) {
  const desktop = useDesktopBoard();
  const ref = useRef(null);
  useLayoutEffect(() => {
    if ((desktop || alwaysScroll) && ref.current) ref.current.scrollTop = 0;
  }, [alwaysScroll, desktop, identity]);
  return { desktop, ref };
}

export function ExerciseLayout({ label, board, top, context, detailIdentity, children }) {
  const studyLayout = Boolean(top);
  const { desktop, ref: detailRef } = useBoardDetails(detailIdentity, studyLayout);
  return <section className={studyLayout ? "study study-main" : "study"} aria-label={label}>
    <div className="study-board">{board}</div>
    <div className="study-detail" ref={detailRef} tabIndex={studyLayout || desktop ? 0 : undefined}
      role="region" aria-label={label + " details"}>
      {top && <div className="study-top">{top}</div>}
      {context && <div className="study-context">{context}</div>}
      {children && <div className="study-panel">{children}</div>}
    </div>
  </section>;
}
