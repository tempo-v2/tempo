import React, { useCallback, useImperativeHandle, useLayoutEffect, useRef, useSyncExternalStore } from "react";

export const desktopBoardQuery = "(min-width: 761px) and (not ((pointer: coarse) and (max-height: 500px)))";

function subscribeDesktopBoard(change) {
  const query = window.matchMedia(desktopBoardQuery);
  query.addEventListener("change", change);
  return () => query.removeEventListener("change", change);
}

export function useDesktopBoard() {
  return useSyncExternalStore(subscribeDesktopBoard, () => window.matchMedia(desktopBoardQuery).matches);
}

export function useBoardDetails(identity) {
  const desktop = useDesktopBoard();
  const ref = useRef(null);
  useLayoutEffect(() => {
    if (desktop && ref.current) ref.current.scrollTop = 0;
  }, [desktop, identity]);
  return { desktop, ref };
}

export function ExerciseLayout({ label, board, top, context, boardNote, viewportRef, viewportPaused, viewportRevision, detailIdentity, children }) {
  const { desktop, ref: detailRef } = useBoardDetails(detailIdentity);
  const topRef = useRef(null);
  const boardRef = useRef(null);
  const contextRef = useRef(null);
  const formFitFrame = useRef(0);
  const formWasOpen = useRef(false);
  const alignedScroll = useRef(null);
  const fitBoard = Boolean(top && board);
  const align = useCallback((mayScroll, passive = false) => {
    const region = boardRef.current;
    const viewport = window.visualViewport;
    if (window.matchMedia(desktopBoardQuery).matches || !region || document.hidden || viewport?.scale > 1 || document.activeElement?.closest("dialog[open]")) return;
    const compact = getComputedStyle(region).getPropertyValue("--fit-study-board").trim() === "1";
    const height = viewport?.height ?? window.innerHeight;
    const form = topRef.current.querySelector("form");
    const formChanged = Boolean(form) !== formWasOpen.current;
    formWasOpen.current = Boolean(form);
    if (mayScroll && (!passive || formChanged)) alignedScroll.current = window.scrollY;
    // A scroll we did not perform yields alignment until the next direct interaction.
    if (alignedScroll.current !== window.scrollY) {
      alignedScroll.current = null;
      mayScroll = false;
    }
    const scrollBy = top => {
      window.scrollBy({ top, behavior: "instant" });
      alignedScroll.current = window.scrollY;
    };
    if (form) {
      if (!compact) return;
      // Let the heading form keep focus and let its actual height set the board's budget.
      const { top, bottom } = region.getBoundingClientRect();
      const space = Math.max(0, Math.floor(height - Math.max(0, top)));
      region.style.setProperty("--study-board-form-space", `${space}px`);
      if (!mayScroll || bottom <= height || formFitFrame.current) return;
      const initialScroll = window.scrollY;
      // Give the board renderer a frame to apply its new width before measuring the overflow.
      formFitFrame.current = requestAnimationFrame(() => {
        formFitFrame.current = requestAnimationFrame(() => {
          formFitFrame.current = 0;
          const active = document.activeElement;
          if (!form.isConnected || document.hidden || viewport?.scale > 1 ||
              form.contains(active) || active?.closest("dialog[open]") ||
              alignedScroll.current !== initialScroll || window.scrollY !== initialScroll) return;
          const visibleHeight = viewport?.height ?? window.innerHeight;
          const offset = Math.ceil(region.getBoundingClientRect().bottom - visibleHeight);
          if (offset > 0 && form.getBoundingClientRect().top >= offset) scrollBy(offset);
        });
      });
      return;
    }
    region.style.removeProperty("--study-board-form-space");
    if (!mayScroll || (!compact && !contextRef.current)) return;
    const { top, bottom, height: boardHeight } = region.getBoundingClientRect();
    if (boardHeight <= height) {
      const contextTop = contextRef.current?.getBoundingClientRect().top ?? top;
      const visibleTop = bottom - contextTop <= height ? contextTop : top;
      const offset = bottom > height ? Math.ceil(bottom - height) : Math.floor(Math.min(0, visibleTop));
      if (offset) scrollBy(offset);
    } else if (contextRef.current) {
      contextRef.current.scrollIntoView({ block: "nearest", behavior: "instant" });
      alignedScroll.current = window.scrollY;
    }
  }, []);
  useImperativeHandle(viewportRef, () => ({ align: () => align(true) }), [align]);
  useLayoutEffect(() => {
    if (!fitBoard) return;
    const region = boardRef.current;
    const resizeTarget = window.visualViewport ?? window;
    align(!viewportPaused);
    const keepBoardVisible = () => align(!viewportPaused, true);
    const keepUserScroll = () => {
      if (alignedScroll.current !== window.scrollY) alignedScroll.current = null;
    };
    const observer = new ResizeObserver(keepBoardVisible);
    observer.observe(region);
    observer.observe(topRef.current);
    if (contextRef.current) observer.observe(contextRef.current);
    resizeTarget.addEventListener("resize", keepBoardVisible);
    window.addEventListener("scroll", keepUserScroll, { passive: true });
    return () => {
      observer.disconnect();
      resizeTarget.removeEventListener("resize", keepBoardVisible);
      window.removeEventListener("scroll", keepUserScroll);
      cancelAnimationFrame(formFitFrame.current);
      formFitFrame.current = 0;
    };
  }, [align, desktop, fitBoard, viewportPaused, viewportRevision]);

  const heading = top && <div className="study-top" ref={topRef}>{top}</div>;
  const contextBlock = context && <div className="study-context" ref={contextRef}>{context}</div>;
  return <section className={top ? "study study-main" : "study"} aria-label={label}>
    {!desktop && heading}
    {!desktop && contextBlock}
    <div className="study-board" ref={boardRef}>{board}</div>
    <div className="study-detail" ref={detailRef} tabIndex={desktop ? 0 : undefined} role="region" aria-label={label + " details"}>
      {desktop && heading}
      {desktop && contextBlock}
      <div className="study-panel">{children}</div>
      {boardNote && <div className="study-board-note">{boardNote}</div>}
    </div>
  </section>;
}
