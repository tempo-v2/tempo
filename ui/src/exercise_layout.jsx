import React, { useCallback, useImperativeHandle, useLayoutEffect, useRef } from "react";

export function ExerciseLayout({ label, board, top, context, boardNote, viewportRef, viewportPaused, viewportRevision, children }) {
  const topRef = useRef(null);
  const boardRef = useRef(null);
  const contextRef = useRef(null);
  const formFitFrame = useRef(0);
  const fitBoard = Boolean(top && board);
  const align = useCallback((mayScroll, mayScrollBack = true) => {
    const region = boardRef.current;
    const viewport = window.visualViewport;
    if (!region || document.hidden || viewport?.scale > 1 || document.activeElement?.closest("dialog[open]")) return;
    const compact = getComputedStyle(region).getPropertyValue("--fit-study-board").trim() === "1";
    const height = viewport?.height ?? window.innerHeight;
    const form = topRef.current.querySelector("form");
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
              form.contains(active) || active?.closest("dialog[open]") || window.scrollY !== initialScroll) return;
          const visibleHeight = viewport?.height ?? window.innerHeight;
          const offset = Math.ceil(region.getBoundingClientRect().bottom - visibleHeight);
          if (offset > 0 && form.getBoundingClientRect().top >= offset) {
            window.scrollBy({ top: offset, behavior: "instant" });
          }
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
      if (offset > 0 || (offset < 0 && mayScrollBack)) window.scrollBy({ top: offset, behavior: "instant" });
    } else if (mayScrollBack) {
      contextRef.current?.scrollIntoView({ block: "nearest" });
    }
  }, []);
  useImperativeHandle(viewportRef, () => ({ align: () => align(true) }), [align]);
  useLayoutEffect(() => {
    if (!fitBoard) return;
    const region = boardRef.current;
    const resizeTarget = window.visualViewport ?? window;
    align(!viewportPaused);
    // Passive geometry changes can fit the board without reversing a user's scroll toward the controls.
    const keepBoardVisible = () => align(!viewportPaused, false);
    const observer = new ResizeObserver(keepBoardVisible);
    observer.observe(region);
    observer.observe(topRef.current);
    if (contextRef.current) observer.observe(contextRef.current);
    resizeTarget.addEventListener("resize", keepBoardVisible);
    return () => {
      observer.disconnect();
      resizeTarget.removeEventListener("resize", keepBoardVisible);
      cancelAnimationFrame(formFitFrame.current);
      formFitFrame.current = 0;
    };
  }, [align, fitBoard, viewportPaused, viewportRevision]);

  if (top) return <section className="study study-main" aria-label={label}>
    <div className="study-top" ref={topRef}>{top}</div>
    {context && <div className="study-context" ref={contextRef}>{context}</div>}
    {board && <div className="study-board" ref={boardRef}>{board}</div>}
    <div className="study-panel">{children}</div>
    {boardNote && <div className="study-board-note">{boardNote}</div>}
  </section>;
  return <section className="study" aria-label={label}>
    <div className="study-board">{board}</div>
    <div className="study-panel">{children}</div>
  </section>;
}
