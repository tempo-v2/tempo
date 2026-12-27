import React, { createContext, useContext, useEffect, useLayoutEffect, useRef, useState } from "react";
import { mistakeSan, validNote, validRevision } from "./mistake_values.js";
import { useDesktopBoard } from "./exercise_layout.jsx";
import { AnnotationBoard } from "./marked_cards.jsx";
import { commandAttempt, readView, visibleRead } from "./api.js";

const Journal = createContext(null);
const bytes = text => new TextEncoder().encode(text).length;
const tooLarge = command => bytes(command.note.text) > 4096 || bytes(JSON.stringify(command)) > 32 * 1024;

function validAddress(command, dataset) {
  const { step, browse } = command;
  if (step && !browse) return step.dataset === dataset &&
    Number.isSafeInteger(step.run) && step.run > 0 && validRevision(step.revision);
  return !step && browse?.dataset === dataset && typeof browse.repertoire === "string" &&
    browse.repertoire.length > 0 && browse.repertoire.length <= 128 &&
    ["white", "black"].includes(browse.color) && Boolean(mistakeSan(browse, browse.color));
}

function validConflict(reply, command) {
  return reply?.status === "conflict" && reply.request === command.request &&
    validRevision(reply.revision) && validNote(reply.note);
}

function pendingSave(key, dataset) {
  const raw = sessionStorage.getItem(key);
  if (raw === null) return null;
  if (raw.length > 64 * 1024) throw new Error("Invalid stored mistake request");
  const stored = JSON.parse(raw);
  const command = stored.command ?? stored;
  if (!validAddress(command, dataset) || typeof command.request !== "string" ||
      !/^[a-f0-9]{32}$/.test(command.request) || !validRevision(command.expected) ||
      !validNote(command.note) || tooLarge(command) ||
      (stored.command && !validConflict(stored.reply, command))) {
    throw new Error("Invalid stored mistake request");
  }
  return stored;
}

// One optional, dataset-scoped save survives closing the editor or advancing Study.
export function MistakeSaveJournal({ dataset, children, reviewAvailable = false }) {
  const key = "tempo.mistake-note:" + JSON.stringify(dataset);
  const [pending, setPending] = useState(null);
  const [reviewing, setReviewing] = useState(false);
  useEffect(() => {
    delivering.current = false;
    setBusy(false);
    setResult(null);
    try {
      const stored = dataset ? pendingSave(key, dataset) : null;
      if (stored?.command) setResult(stored);
      setPending(stored?.command ? null : stored);
    } catch {
      setPending(undefined);
    }
  }, [dataset, key]);
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState(null);
  const delivering = useRef(false);
  const parkedDraft = useRef(null);

  const retained = result?.reply?.status === "conflict" ? result : null;
  useEffect(() => {
    if (!reviewAvailable) setReviewing(false);
  }, [reviewAvailable, dataset]);

  function dismiss() {
    if (!retained) return true;
    try {
      if (pendingSave(key, dataset)?.command?.request === retained.command.request) sessionStorage.removeItem(key);
      setResult(null);
      setReviewing(false);
      parkedDraft.current = null;
      return true;
    } catch {
      return false;
    }
  }

  async function save(input) {
    if (!dataset || delivering.current || pending === undefined || retained) return;
    delivering.current = key;
    setBusy(true);
    setResult(null);
    try {
      let command = pending;
      if (!command) {
        command = { ...input, request: crypto.randomUUID().replaceAll("-", "") };
        if (tooLarge(command)) {
          setResult({ tooLarge: true });
          return;
        }
        sessionStorage.setItem(key, JSON.stringify(command));
        setPending(command);
      }
      const reply = await commandAttempt("study/mistake", command).catch(failure => {
        // A 413 rejects the body before dispatch. Keep the editable draft.
        if (failure.status === 413) return { request: command.request, status: "too_large" };
        throw failure;
      });
      const conflict = validConflict(reply, command);
      if (reply?.request !== command.request || (!conflict && reply.status !== "unavailable" && reply.status !== "too_large" &&
          (reply.status !== undefined || reply.revision !== command.expected + 1))) {
        throw new Error("Unconfirmed note save");
      }
      if (pendingSave(key, dataset)?.request === command.request) {
        if (conflict) sessionStorage.setItem(key, JSON.stringify({ command, reply }));
        else sessionStorage.removeItem(key);
      }
      if (delivering.current === key) {
        setPending(null);
        setResult(reply.status === "too_large" ? { tooLarge: true } : { command, reply });
      }
    } catch {
      if (delivering.current === key) setResult({ error: true });
    } finally {
      if (delivering.current === key) {
        delivering.current = false;
        setBusy(false);
      }
    }
  }

  return <Journal.Provider value={{ pending, busy, result, save, parkedDraft, retained, dismiss }}>
    {children}
    {dataset && pending === undefined && <p role="alert">Mistake note recovery is unavailable.</p>}
    {dataset && pending && <div role="status">
      {busy ? "Saving mistake note…" : <button onClick={() => save()}>Retry mistake note save</button>}
    </div>}
    {result?.tooLarge && <p role="alert">The note was too large to save. Shorten it and try again.</p>}
    {result?.error && !pending && <p role="alert">Couldn’t store the note request. Try again.</p>}
    {result?.reply?.status === "unavailable" && <p role="alert">The mistake is no longer available. The note was not saved.</p>}
    {retained && dataset && <section aria-label="Mistake note conflict">
      <p role="status">A mistake note changed before your draft was saved.</p>
      {reviewAvailable && (reviewing ? <>
        <NoteComparison label="Your draft" note={retained.command.note} />
        <NoteComparison label="Saved note" note={retained.reply.note} />
      </> : <button onClick={() => setReviewing(true)}>Review note conflict</button>)}
      <button onClick={dismiss}>Dismiss note conflict</button>
    </section>}
  </Journal.Provider>;
}

function NoteComparison({ label, note }) {
  return <>
    <strong>{label}</strong><p style={{ whiteSpace: "pre-wrap" }}>{note.text}</p>
    <p>{note.shapes.map(([from, to]) => to ? from + " → " + to : from).join(", ")}</p>
  </>;
}

function DrawingSurface({ orientation, shapes, change }) {
  const start = useRef(null);
  function square(event) {
    const rect = event.currentTarget.getBoundingClientRect();
    const file = Math.floor(8 * (event.clientX - rect.left) / rect.width);
    const rank = Math.floor(8 * (event.clientY - rect.top) / rect.height);
    if (file < 0 || file > 7 || rank < 0 || rank > 7) return null;
    return orientation === "white" ? "abcdefgh"[file] + (8 - rank) : "hgfedcba"[file] + (rank + 1);
  }
  return <div className="note-drawing" onPointerDown={event => {
    if (!event.isPrimary) return;
    event.currentTarget.setPointerCapture(event.pointerId);
    start.current = square(event);
  }} onLostPointerCapture={() => { start.current = null; }} onPointerUp={event => {
    if (!event.isPrimary || !start.current) return;
    const from = start.current;
    start.current = null;
    const end = square(event);
    if (!end) return;
    const to = end === from ? null : end;
    const remaining = shapes.filter(([a, b]) => a !== from || b !== to);
    if (remaining.length < shapes.length) change(remaining);
    else if (shapes.length < 32) change([...shapes, [from, to]]);
  }} />;
}

// Keep the draft in MistakeNote across rotation and journal recovery.
// Pending and conflicting commands must leave the journal controls reachable.
function NoteEditor({ locked, san, board, inputField, actions, cancel, warning }) {
  const dialog = useRef(null);
  const [expanded, setExpanded] = useState(false);
  const modal = !useDesktopBoard() && !locked;
  useLayoutEffect(() => {
    if (modal && !expanded) dialog.current.querySelector("textarea").focus({ preventScroll: true });
  }, [modal, expanded]);
  useLayoutEffect(() => {
    if (!modal) return;
    const node = dialog.current;
    node.showModal();
    return () => node.close();
  }, [modal]);
  if (!modal) return <fieldset disabled={locked}>{inputField}{board}{actions}</fieldset>;
  function toggleBoard() {
    const input = dialog.current.querySelector("textarea");
    if (!expanded) input.blur();
    setExpanded(!expanded);
  }
  return <dialog ref={dialog} className="move-note" aria-label={"Note for " + san}
    onCancel={event => { event.preventDefault(); if (expanded) toggleBoard(); else cancel(); }}>
    <fieldset className={expanded ? "drawing" : ""}>
      {inputField}
      <div className="note-preview">
        {board}
        {!expanded && <button type="button" aria-label="Expand board to draw arrows" onClick={toggleBoard} />}
      </div>
      <div className="note-actions">
        {actions}
        <button type="button" onClick={toggleBoard}>{expanded ? "Write" : "Board"}</button>
      </div>
      {warning && <div role="alert">{warning}</div>}
    </fieldset>
  </dialog>;
}

export function MistakeNote({ dataset, run, revision, color, browse, active }) {
  const [saved, setSaved] = useState(null);
  const [draft, setDraft] = useState(null);
  const { busy, pending, save, result, parkedDraft, retained, dismiss } = useContext(Journal);
  const [conflict, setConflict] = useState(false);
  const [error, setError] = useState("");
  const step = browse ? undefined : { dataset, run, revision };
  const address = JSON.stringify(browse ?? step);
  const matches = command => command && JSON.stringify(command.browse ?? command.step) === address;
  const locked = busy || pending !== null || retained !== null;
  useEffect(() => {
    if (!matches(result?.command)) return;
    const { reply, command } = result;
    if (reply.status === "unavailable") {
      setSaved(null);
      setDraft(null);
      setError("Mistake note unavailable");
    } else if (reply.status === "conflict") {
      setSaved(old => old && { ...old, note: reply.note, revision: reply.revision });
      setDraft(command.note);
      setConflict(true);
    } else {
      setSaved(old => old && old.revision <= reply.revision
        ? { ...old, note: command.note, revision: reply.revision } : old);
      setDraft(null);
    }
  }, [result, address]);
  // Browse discards its public book on hide. Keep only the last draft and
  // compare its base revision after the addressed note is authorized again.
  useEffect(() => {
    if (draft && saved) parkedDraft.current = { address, draft, revision: saved.revision, conflict };
    else if (saved && parkedDraft.current?.address === address) parkedDraft.current = null;
  }, [address, draft, saved, conflict, parkedDraft]);

  useEffect(() => {
    if (!active || saved) return;
    const path = (browse ? "openings/mistake?" : "study/mistake?") + new URLSearchParams(browse ?? step);
    return visibleRead(async signal => {
      try {
        const value = await readView(path, signal);
        if (signal.aborted || !value) return;
        const san = mistakeSan(value, color);
        if (!san || !validRevision(value.revision) || !validNote(value.note) ||
            (browse && (browse.fen !== value.fen || browse.movement !== value.movement))) {
          throw new Error("Invalid mistake note");
        }
        setSaved({ ...value, san });
        setError("");
        if (matches(retained?.command)) {
          setDraft(retained.command.note);
          setConflict(true);
        } else if (matches(pending)) setDraft(pending.note);
        else if (parkedDraft.current?.address === address) {
          const retained = parkedDraft.current;
          setDraft(retained.draft);
          setConflict(retained.conflict || retained.revision !== value.revision);
        }
      } catch {
        if (!signal.aborted) setError("Mistake note unavailable");
      }
    });
  }, [address, active, saved]);
  if (!saved) return error && <p role="status">{error}</p>;
  const { movement, fen, note, san } = saved;
  const shown = draft ?? note;
  const hasNote = Boolean(note.text || note.shapes.length);
  const board = <AnnotationBoard annotationOverlay={draft && !locked && !conflict ? orientation =>
    <DrawingSurface key={orientation} orientation={orientation} shapes={draft.shapes}
      change={shapes => setDraft({ ...draft, shapes })} /> : undefined} route={{ fen, moves: [movement] }} color={color}
    ply={1} onPly={() => {}} shapes={shown.shapes.map(([orig, dest]) => ({ orig, dest, ply: 1 }))}
    editing={Boolean(draft)} onDrawingChange={draft && !locked && !conflict ? shapes => {
      if (shapes.length <= 32) setDraft({ ...draft, shapes: shapes.map(({ orig, dest }) => [orig, dest ?? null]) });
    } : undefined} />;
  const submit = next => save({ step, browse, expected: saved.revision, note: next });
  return <section aria-label="Mistake note">
    {hasNote && !draft && <><strong>Why {san} is wrong</strong><p style={{ whiteSpace: "pre-wrap" }}>{note.text}</p>
      {note.shapes.length > 0 && <details><summary>Show arrows</summary>{board}</details>}</>}
    {conflict && <div role="alert">
      <NoteComparison label="Saved note" note={note} />
      <button onClick={() => { if (dismiss()) setConflict(false); }}>Keep my draft</button>
      <button onClick={() => { if (dismiss()) { setConflict(false); setDraft(null); } }}>Use saved note</button>
    </div>}
    {draft ? <NoteEditor locked={locked || conflict} san={san} board={board}
      cancel={() => setDraft(null)}
      warning={bytes(draft.text) > 4096 || result?.tooLarge ? "Shorten the note to save." :
        result?.error ? "Couldn’t store the request. Try again." : null}
      inputField={<label>Why is {san} wrong?<textarea value={draft.text} onInput={event => setDraft({ ...draft, text: event.target.value })} /></label>}
      actions={<>
      <button disabled={bytes(draft.text) > 4096} onClick={() => submit(draft)}>Save</button>
      <button onClick={() => setDraft(null)}>Cancel</button>
      {hasNote && <button onClick={() => submit({ text: "", shapes: [] })}>Delete</button>}
    </>} /> : <button disabled={locked} onClick={() => setDraft(note)}>{hasNote ? "Edit note" : "Add note for " + san}</button>}
    {error && <p role="alert">{error}</p>}
  </section>;
}
