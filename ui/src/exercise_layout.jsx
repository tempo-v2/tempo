import React from "react";

export function ExerciseLayout({ label, board, top, context, boardNote, children }) {
  if (top) return <section className="study study-main" aria-label={label}>
    <div className="study-top">{top}</div>
    {context && <div className="study-context">{context}</div>}
    <div className="study-panel">{children}</div>
    {board && <div className="study-board">{board}</div>}
    {boardNote && <div className="study-board-note">{boardNote}</div>}
  </section>;
  return <section className="study" aria-label={label}>
    <div className="study-board">{board}</div>
    <div className="study-panel">{children}</div>
  </section>;
}
