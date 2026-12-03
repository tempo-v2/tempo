import React, { useEffect, useRef, useState } from "react";
import { ChessBoard, position } from "./board.jsx";
import { readView, visibleRead } from "./api.js";
import { pendingCardAction } from "./answer-journal.js";
import { usePendingLineEdit } from "./edit_opening.jsx";
import { authorizeCardEditor, cardAction, cardActionRejected, deliverCardAction } from "./study_card_actions.js";

const squares = Array.from({ length: 64 }, (_, index) =>
  "abcdefgh"[index % 8] + (8 - Math.floor(index / 8)));

export function AnnotationBoard({ route, color, ply, onPly, shapes }) {
  const game = position(route, ply);
  return <div className="card-annotation-board">
    <ChessBoard game={game} identity={JSON.stringify([route.fen, route.moves, ply])}
      orientation={color ?? (position(route, 0).turn() === "w" ? "white" : "black")} legal={[]} locked
      shapes={shapes.filter(shape => shape.ply === ply).map(shape => ({
        orig: shape.orig, ...(shape.dest ? { dest: shape.dest } : {}), brush: "blue",
      }))} />
    <div className="controls">
      <button disabled={ply === 0} onClick={() => onPly(ply - 1)}>Previous position</button>
      <span aria-live="polite">{ply ? `Move ${ply} of ${route.moves.length}` : "Starting position"}</span>
      <button disabled={ply === route.moves.length} onClick={() => onPly(ply + 1)}>Next position</button>
    </div>
  </div>;
}

export function CardAnnotations({ annotation }) {
  const [ply, setPly] = useState(0);
  if (!annotation) return null;
  const { route, saved_notes } = annotation;
  const { notes } = saved_notes;
  if (!notes.explanation && !notes.annotation && !notes.shapes.length) return null;
  return <section aria-label="Card notes" className="card-annotation">
    {notes.explanation && <p>{notes.explanation}</p>}
    {notes.annotation && <p>{notes.annotation}</p>}
    {notes.shapes.length > 0 && <details>
      <summary>Board annotations</summary>
      <AnnotationBoard route={route} ply={ply} onPly={setPly} shapes={notes.shapes} />
    </details>}
  </section>;
}

export function useCardFeedback(card, available) {
  const [value, setValue] = useState(null);
  let query = null;
  if (card && available) {
    if (card.opening) {
      const line = card.opening;
      if (line.index + 1 === line.prompts && (["correction", "accepted", "complete"].includes(line.phase)
          || (line.phase === "prompt" && line.role === "teach"))) {
        query = new URLSearchParams({ dataset: card.dataset, run: line.run, revision: line.revision }).toString();
      }
    } else if (card.puzzle?.result ?? card.result) {
      query = new URLSearchParams({ dataset: card.dataset, attempt: card.attempt }).toString();
    }
  }
  const shown = Boolean(card?.puzzle?.result ?? card?.result);
  useEffect(() => {
    if (!query) return;
    return visibleRead(async signal => {
      try {
        const view = await readView("study/card-notes?" + query, signal);
        if (!signal.aborted) setValue({ query, shown, view });
      } catch {
        // Card controls and grading remain available if annotation loading fails.
      }
    });
  }, [query, shown]);
  return value?.query === query && value.shown === shown ? value.view : null;
}

function NoteEditor({ detail, submit, disabled }) {
  const [notes, setNotes] = useState(detail.saved_notes.notes);
  const [revision, setRevision] = useState(detail.saved_notes.revision);
  const [ply, setPly] = useState(0);
  const [orig, setOrig] = useState("e2");
  const [dest, setDest] = useState("");
  const [saved, setSaved] = useState(false);
  function update(change) {
    setSaved(false);
    setNotes(current => ({ ...current, ...change }));
  }
  function addShape() {
    if (notes.shapes.length >= 32 || orig === dest ||
        notes.shapes.some(shape => shape.ply === ply && shape.orig === orig && shape.dest === (dest || null))) return;
    update({ shapes: [...notes.shapes, { ply, orig, dest: dest || null }] });
  }
  return <div className="card-annotation-editor">
    <AnnotationBoard route={detail.route} ply={ply} onPly={setPly} shapes={notes.shapes} />
    <div>
      <label>Explanation<textarea rows={4} maxLength={4096} disabled={disabled}
        value={notes.explanation} onChange={event => update({ explanation: event.target.value })} /></label>
      <label>Annotations<textarea rows={3} maxLength={4096} disabled={disabled}
        value={notes.annotation} onChange={event => update({ annotation: event.target.value })} /></label>
      <fieldset disabled={disabled}>
        <legend>Board markings for this position</legend>
        <div className="controls">
          <label>Square or arrow start <select value={orig} onChange={event => setOrig(event.target.value)}>
            {squares.map(square => <option key={square}>{square}</option>)}
          </select></label>
          <label>Arrow end <select value={dest} onChange={event => setDest(event.target.value)}>
            <option value="">Highlight square</option>
            {squares.map(square => <option key={square}>{square}</option>)}
          </select></label>
          <button disabled={notes.shapes.length >= 32 || orig === dest} onClick={addShape}>Add marking</button>
        </div>
        {notes.shapes.map((shape, index) => shape.ply === ply && <button
          key={`${shape.orig}/${shape.dest}`}
          onClick={() => update({ shapes: notes.shapes.filter((_, at) => at !== index) })}>
          Remove {shape.dest ? `${shape.orig} to ${shape.dest} arrow` : `${shape.orig} highlight`}
        </button>)}
      </fieldset>
      <button className="primary" disabled={disabled} onClick={() => submit(
        { kind: "annotate", target: detail.target, revision, notes },
        receipt => { setRevision(receipt.revision); setSaved(true); },
      )}>Save notes</button>
      {saved && <span role="status"> Notes saved.</span>}
    </div>
  </div>;
}

export function MarkedCards({ dataset, onBack, onEdit, onDeleteOpening }) {
  const [page, setPage] = useState(null);
  const [before, setBefore] = useState(null);
  const [history, setHistory] = useState([]);
  const [selected, setSelected] = useState(null);
  const [detailView, setDetailView] = useState(null);
  const [issue, setIssue] = useState(null);
  const [reload, setReload] = useState(0);
  const [pending, setPending] = useState(false);
  const [savedAction, setSavedAction] = useState(null);
  const fault = issue?.error;
  const detail = detailView?.item;
  const savedReplacement = savedAction?.action.kind === "replace_tactic";
  const lineEdit = usePendingLineEdit(dataset);
  const savedRemoval = lineEdit.entry?.command.kind === "remove_reply" ? lineEdit.entry : null;
  const inFlight = useRef(false);
  const retry = useRef(null);
  const detailReadRevision = useRef(0);
  const mounted = useRef(false);
  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);
  useEffect(() => {
    return visibleRead(async signal => {
      try {
        const saved = await pendingCardAction(dataset, "manage");
        if (!signal.aborted) setSavedAction(saved ?? null);
      } catch {
        // The marked list remains readable when the local journal is unavailable.
      }
    });
  }, [dataset, reload]);
  useEffect(() => {
    if (selected) return;
    const query = new URLSearchParams({ dataset });
    if (before !== null) query.set("before", before);
    return visibleRead(async signal => {
      try {
        const items = await readView("study/marked?" + query, signal);
        if (!signal.aborted) setPage(items);
      } catch (error) {
        if (!signal.aborted) setIssue(current => current?.removal ? current : { error });
      }
    });
  }, [dataset, before, reload, selected]);
  useEffect(() => {
    if (!selected?.current) return;
    const query = new URLSearchParams({ dataset, mark: selected.id });
    return visibleRead(async signal => {
      const revision = detailReadRevision.current;
      try {
        const item = await readView("study/marked/card?" + query, signal);
        if (!signal.aborted && revision === detailReadRevision.current) setDetailView({ item, reload });
      } catch (error) {
        if (!signal.aborted && revision === detailReadRevision.current) {
          if (error.code === "card_answer_hidden") setDetailView(null);
          setIssue({ error });
        }
      }
    });
  }, [dataset, selected, reload]);
  function run(work, command) {
    if (inFlight.current) return;
    inFlight.current = true;
    setPending(true);
    setIssue(null);
    retry.current = () => run(work, command);
    void work().then(() => { retry.current = null; }, error => {
      if (cardActionRejected(error, command.action.kind)) retry.current = null;
      if (!mounted.current) return;
      const removal = error.code === "card_answer_hidden" && command.action.kind === "remove_tactic"
        ? command : null;
      if (removal) {
        detailReadRevision.current++;
        setDetailView(null);
        setSavedAction(removal);
      }
      setIssue({ error, removal });
    }).finally(() => {
      inFlight.current = false;
      if (mounted.current) setPending(false);
    });
  }
  function submit(action, success) {
    submitCommand(cardAction(dataset, action), success);
  }
  function submitCommand(command, success, disclosure) {
    run(async () => {
      if (disclosure) await authorizeCardEditor({ dataset: command.dataset, ...command.action.target }, disclosure);
      let receipt;
      try {
        receipt = await deliverCardAction(command);
      } catch (error) {
        if (mounted.current && cardActionRejected(error, command.action.kind)) {
          setSavedAction(saved => saved?.request === command.request ? null : saved);
        }
        throw error;
      }
      if (mounted.current) {
        setSavedAction(saved => saved?.request === command.request ? null : saved);
        success?.(receipt);
      }
    }, command);
  }
  function returnToList() {
    setSelected(null);
    setDetailView(null);
    setIssue(null);
    setReload(value => value + 1);
  }
  function open(item) {
    setIssue(null);
    setDetailView(null);
    setSelected(item);
  }
  function removeTactic() {
    const message = detail.editable ? "Delete this personal puzzle?" : "Remove this puzzle from Study?";
    if (window.confirm(message)) submit({ kind: "remove_tactic", target: detail.target }, returnToList);
  }
  function resumeSavedAction() {
    if (savedReplacement) {
      onEdit({ target: savedAction.action.target, kind: "tactic" });
      return;
    }
    submitCommand(savedAction, returnToList);
  }
  const error = fault && fault.code !== "card_answer_hidden" && <p role="alert">
    {fault.message}{" "}
    {retry.current && <button disabled={pending} onClick={retry.current}>Retry saved action</button>}
    {!retry.current && <button disabled={pending} onClick={() => { setIssue(null); setReload(value => value + 1); }}>
      {detail?.saved_notes ? "Reload saved notes" : "Reload"}
    </button>}
  </p>;
  return <section aria-label="Marked cards">
    <button disabled={pending} onClick={selected ? returnToList : onBack}>
      {selected ? "Back to marked cards" : "Back to Study"}
    </button>
    <h1>Marked cards</h1>
    {error}
    {savedAction && !issue?.removal && <p role="status">A card change is pending.{" "}
      <button disabled={pending} onClick={resumeSavedAction}>
        {savedReplacement ? "Resume puzzle edit" : "Retry saved card change"}
      </button>
    </p>}
    {savedRemoval && <button disabled={pending} onClick={() => onDeleteOpening({
      target: { card: savedRemoval.command.card }, title: savedRemoval.name,
    })}>Resume opening deletion</button>}
    {!selected && !page && !issue && <p role="status">Loading marked cards…</p>}
    {!selected && page?.length === 0 && <p>No marked cards on this page.</p>}
    {!selected && page?.length > 0 && <ul className="marked-card-list">
      {page.map(item => <li key={item.id}><button onClick={() => open(item)}>{item.title || "Study card"}</button>
        {!item.current && <span> Previous version</span>}</li>)}
    </ul>}
    {!selected && page && <div className="controls">
      {history.length > 0 && <button onClick={() => {
        setBefore(history.at(-1)); setHistory(history.slice(0, -1)); setPage(null);
      }}>Newer cards</button>}
      {page.length === 30 && <button onClick={() => {
        setHistory([...history, before]); setBefore(page.at(-1).id); setPage(null);
      }}>Older cards</button>}
    </div>}
    {issue?.removal && <div>
      <p>Removing this card ends the current exercise without grading unanswered moves.</p>
      <button disabled={pending} onClick={() => submitCommand(issue.removal, returnToList, fault)}>
        End exercise and remove card
      </button>
    </div>}
    {selected && !issue?.removal && fault?.code === "card_answer_hidden" && <div>
      <p>Opening this card reveals the answer and ends the current exercise without grading unanswered moves.</p>
      <button disabled={pending} onClick={() => submit(
        { kind: "review", mark: selected.id, activity: fault.activity, authorization: fault.authorization }, () => setReload(value => value + 1),
      )}>End exercise and open card</button>
    </div>}
    {selected && selected.current && !detail && !issue && <p role="status">Loading card…</p>}
    {selected && !selected.current && <p>This version is no longer in Study.</p>}
    {detail && <>
      <h2>{detail.title || "Study card"}</h2>
      {detail.saved_notes ? <NoteEditor
        key={JSON.stringify([detail.target.card, detail.target.version, detail.saved_notes.revision])}
        detail={detail} submit={submit} disabled={pending || detailView.reload !== reload || Boolean(issue && retry.current)} />
        : <p role="status">Saved notes are unavailable. You can still edit or remove the card.</p>}
    </>}
    {selected && <div className="controls">
      {detail?.editable && <button disabled={pending} onClick={() => onEdit(detail)}>Edit moves</button>}
      {detail?.kind === "opening" && <button disabled={pending} onClick={() => onDeleteOpening(detail)}>Delete</button>}
      {detail?.kind === "tactic" && <button disabled={pending} onClick={removeTactic}>
        {detail.editable ? "Delete" : "Remove from Study"}
      </button>}
      <button disabled={pending || Boolean(issue?.removal)}
        onClick={() => submit({ kind: "done", mark: selected.id }, returnToList)}>Done</button>
    </div>}
  </section>;
}
