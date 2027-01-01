import React, { useEffect, useState } from "react";
import { readViewWithRetry, visibleRead } from "./api.js";
import { decodeLesson, presentLessonFrame } from "./tactic_lesson.js";

const empty = { shapes: [], panel: null };

// Seeking and correcting select frames locally. A retained Practice lesson
// may disclose defenses absent from the play, so it needs its own authorization.
export function useTacticExplanation(address, visible, displayedPly, displayedFen) {
  const [selection, select] = useState(null);
  const [saved, setSaved] = useState(null);
  const [options, setOptions] = useState(null);
  const key = address && JSON.stringify([address.dataset, address.kind, address.activity,
    address.missPly, address.fen, address.moves.slice(0, 12)]);
  const active = visible && key;
  const practice = address?.kind === "tactics-play";
  const reused = !practice && saved?.key === active;
  useEffect(() => {
    if (!active || reused) return;
    const [dataset, kind, id, ply] = JSON.parse(active);
    const load = async signal => {
      try {
        const value = await readViewWithRetry(`tactics/explanations/${kind}/${id}?dataset=${encodeURIComponent(dataset)}&miss_ply=${ply}`,
          signal, "tactics/explanations/" + kind);
        if (!signal.aborted) setSaved({ key: active, lesson: decodeLesson(value, active) });
      } catch {
        if (!signal.aborted) setSaved(null);
      }
    };
    if (!practice) return visibleRead(load);
    const clear = () => setSaved(null);
    const stop = visibleRead(load, 5000, { clearOnDisclosure: clear });
    return () => {
      stop();
      clear();
    };
  }, [active, practice, reused]);

  if (!active || saved?.key !== active || !saved.lesson) return empty;
  const { lesson } = saved;
  const { hidden = false, details = false } = options?.key === key ? options : {};
  const frame = presentLessonFrame(lesson, displayedPly, displayedFen, details);
  if (!frame) return empty;
  const toggle = <button type="button" onClick={() => setOptions({ key, details, hidden: !hidden })}>
    {hidden ? "Show clues" : "Hide clues"}</button>;
  if (hidden) return { shapes: [], panel: toggle };
  const examples = displayedPly <= 1 ? lesson.outcomes : [];
  const branchKey = JSON.stringify(examples.map(line => line.steps.map(s => s.move.lan)));
  const selected = selection?.branchKey === branchKey && selection?.key === key && selection.ply === displayedPly ? selection : null;
  const example = examples[selected?.index ?? 0];
  const preview = example?.steps[selected?.step];
  const stage = selected?.stage ?? 3;
  const update = changes => select({ key, branchKey, ply: displayedPly, stage, ...selected, ...changes });
  return { shapes: frame.shapes, preview, panel: <section className="tactic-lesson" aria-label="Tactical explanation">
    <div className="controls"><strong>{example?.exchange ? "Winning the exchange" : example?.mate ? "Checkmate in this line" : lesson.title}</strong>{toggle}</div>
    {example ? <>
      {details && <p>{frame.text} {lesson.tip}</p>}
      <p><b>After {example.steps[1].move.san} · {example.summary}</b></p>
      {stage >= 1 && <p>{example.clue}</p>}
      {stage >= 2 && <>
        {examples.length > 1 && <div className="controls">{examples.map((line, index) =>
          <button type="button" key={index} aria-pressed={example === line}
            onClick={() => update({ index, step: undefined })}>If {line.steps[1].move.san}</button>)}</div>}
        <p className="lesson-tip">{example.engine ? "Stockfish line · depth 14" : "Example line"} · Select a move to preview</p>
        <div className="controls">{example.steps.map(({move}, step) =>
          <button type="button" key={step} aria-pressed={selected?.step === step}
            onClick={() => update({ step })}>{move.san}</button>)}</div>
        {preview && <p>Material so far {preview.balance > 0 ? "+" : ""}{preview.balance} <button type="button"
          onClick={() => update({ step: undefined })}>Close preview</button></p>}
      </>}
      {stage >= 3 && example.ledger && <p>{example.ledger}</p>}
      <button type="button" onClick={() => update({ stage: (stage + 1) % 4, step: undefined })}>
        {["Show idea", "Show moves", "Count trades", "Objective only"][stage]}</button>
    </> : <p>{frame.text}</p>}
    {(!example || details) && frame.replies.length > 0 && <div className="check-replies">
      <strong>{frame.replies.length === 1 ? "Only reply" : frame.replies.length + " legal replies"}</strong>
      {frame.replies.slice(0, details ? undefined : 3).map(reply => <p key={reply}>{reply}</p>)}
    </div>}
    {frame.progress && <p aria-live="polite">{frame.progress}</p>}
    {lesson.contrast && displayedPly === 0 && <p><b>Your move</b> · {lesson.contrast}</p>}
    {!example && <p className="lesson-tip">{lesson.tip}</p>}
    {Boolean(example || frame.details.length || frame.extra.length || frame.replies.length > 3) && <>
      <button type="button" aria-expanded={details} onClick={() => setOptions({ key, details: !details })}>
        {details ? "Hide details" : "Show details"}</button>
      {details && frame.details.map(item => <p key={item}>{item}</p>)}
    </>}
  </section> };
}
