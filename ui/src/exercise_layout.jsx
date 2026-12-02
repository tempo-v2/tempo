import React, { useCallback, useImperativeHandle, useLayoutEffect, useRef } from "react";

export function ExerciseLayout({ label, board, top, context, boardNote, viewportRef, viewportPaused, viewportRevision, children }) {
  const topRef = useRef(null);
  const boardRef = useRef(null);
  const contextRef = useRef(null);
  const fitBoard = Boolean(top && board);
  const align = useCallback(mayScroll => {
    const region = boardRef.current;
    const viewport = window.visualViewport;
    if (!region || document.hidden || viewport?.scale > 1 || document.activeElement?.closest("dialog[open]")) return;
    const compact = getComputedStyle(region).getPropertyValue("--fit-study-board").trim() === "1";
    const height = viewport?.height ?? window.innerHeight;
    if (compact && topRef.current.querySelector("form")) {
      // Let the heading form keep focus and let its actual height set the board's budget.
      const { top } = region.getBoundingClientRect();
      const space = Math.max(0, Math.floor(height - Math.max(0, top)));
      region.style.setProperty("--study-board-form-space", `${space}px`);
      return;
    }
    region.style.removeProperty("--study-board-form-space");
    if (!mayScroll || (!compact && !contextRef.current)) return;
    const { top, bottom, height: boardHeight } = region.getBoundingClientRect();
    if (boardHeight <= height) {
      const contextTop = contextRef.current?.getBoundingClientRect().top ?? top;
      const visibleTop = bottom - contextTop <= height ? contextTop : top;
      const offset = bottom > height ? Math.ceil(bottom - height) : Math.floor(Math.min(0, visibleTop));
      if (offset) window.scrollBy({ top: offset, behavior: "instant" });
    } else {
      contextRef.current?.scrollIntoView({ block: "nearest" });
    }
  }, []);
  useImperativeHandle(viewportRef, () => ({ align: () => align(true) }), [align]);
  useLayoutEffect(() => {
    if (!fitBoard) return;
    const region = boardRef.current;
    const resizeTarget = window.visualViewport ?? window;
    const keepBoardVisible = () => align(!viewportPaused);
    keepBoardVisible();
    const observer = new ResizeObserver(keepBoardVisible);
    observer.observe(region);
    observer.observe(topRef.current);
    if (contextRef.current) observer.observe(contextRef.current);
    resizeTarget.addEventListener("resize", keepBoardVisible);
    return () => {
      observer.disconnect();
      resizeTarget.removeEventListener("resize", keepBoardVisible);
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
