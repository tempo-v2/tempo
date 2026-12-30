import React, { useEffect, useState } from "react";
import { readViewWithRetry, visibleRead } from "./api.js";
import { decodeLesson, presentLessonFrame } from "./tactic_lesson.js";

const empty = { shapes: [], panel: null };

// A single delivery covers the demonstrated suffix. Seeking and correcting
// select frames locally and never start work for a different decision.
export function useTacticExplanation(address, visible, displayedPly, displayedFen) {
  const [saved, setSaved] = useState(null);
  const [options, setOptions] = useState(null);
  const key = address && JSON.stringify([address.dataset, address.kind, address.activity,
    address.missPly, address.fen, address.moves.slice(0, 12)]);
  const active = visible && key;
  useEffect(() => {
    if (!active || saved?.key === active) return;
    const [dataset, kind, id, ply] = JSON.parse(active);
    return visibleRead(async signal => {
      try {
        const value = await readViewWithRetry(`tactics/explanations/${kind}/${id}?dataset=${encodeURIComponent(dataset)}&miss_ply=${ply}`, signal);
        if (!signal.aborted) setSaved({ key: active, lesson: decodeLesson(value, active) });
      } catch { /* Correction and review are already available. */ }
    });
  }, [active, saved?.key]);

  if (!active || saved?.key !== active || !saved.lesson) return empty;
  const { lesson } = saved;
  const { hidden = false, details = false } = options?.key === key ? options : {};
  const frame = presentLessonFrame(lesson, displayedPly, displayedFen, details);
  if (!frame) return empty;
  const toggle = <button type="button" onClick={() => setOptions({ key, details, hidden: !hidden })}>
    {hidden ? "Show clues" : "Hide clues"}</button>;
  if (hidden) return { shapes: [], panel: toggle };
  return { shapes: frame.shapes, panel: <section className="tactic-lesson" aria-label="Tactical explanation">
    <div className="controls"><strong>{lesson.title}</strong>{toggle}</div>
    <p>{frame.text}</p>
    {frame.replies.length > 0 && <div className="check-replies">
      <strong>{frame.replies.length === 1 ? "Only reply" : frame.replies.length + " legal replies"}</strong>
      {frame.replies.slice(0, details ? undefined : 3).map(reply => <p key={reply}>{reply}</p>)}
    </div>}
    {frame.progress && <p aria-live="polite">{frame.progress}</p>}
    {lesson.contrast && displayedPly === 0 && <p><b>Your move</b> · {lesson.contrast}</p>}
    <p className="lesson-tip">{lesson.tip}</p>
    {Boolean(frame.details.length || frame.extra.length || frame.replies.length > 3) && <>
      <button type="button" aria-expanded={details} onClick={() => setOptions({ key, details: !details })}>
        {details ? "Hide details" : "Show details"}</button>
      {details && frame.details.map(item => <p key={item}>{item}</p>)}
    </>}
  </section> };
}
