import React, { createContext, useContext, useEffect, useRef, useState } from "react";
import { Chess } from "chess.js";
import { play } from "./board.jsx";
import { AnnotationBoard } from "./marked_cards.jsx";
import { commandAttempt, readView, visibleRead } from "./api.js";

const Journal = createContext(null);

function pendingSave(key, dataset) {
  const command = JSON.parse(sessionStorage.getItem(key));
  if (command === null) return null;
  if ((command.step ?? command.browse)?.dataset !== dataset ||
      !/^[a-f0-9]{32}$/.test(command.request) || !Number.isSafeInteger(command.expected) ||
      command.expected < 0 || typeof command.note?.text !== "string" || !Array.isArray(command.note.shapes)) {
    throw new Error("Invalid stored mistake request");
  }
  return command;
}

// One optional, dataset-scoped save survives closing the editor or advancing Study.
export function MistakeSaveJournal({ dataset, children }) {
  const key = "tempo.mistake-note:" + JSON.stringify(dataset);
  const [pending, setPending] = useState(null);
  useEffect(() => {
    delivering.current = false;
    setBusy(false);
    setResult(null);
    try {
      setPending(dataset ? pendingSave(key, dataset) : null);
    } catch {
      setPending(undefined);
    }
  }, [dataset, key]);
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState(null);
  const delivering = useRef(false);
  const parkedDraft = useRef(null);

  async function save(input) {
    if (!dataset || delivering.current || pending === undefined) return;
    delivering.current = key;
    setBusy(true);
    setResult(null);
    try {
      let command = pending;
      if (!command) {
        command = { ...input, request: crypto.randomUUID().replaceAll("-", "") };
        sessionStorage.setItem(key, JSON.stringify(command));
        setPending(command);
      }
      const reply = await commandAttempt("study/mistake", command);
      const conflict = reply?.status === "conflict" && Number.isSafeInteger(reply.revision) &&
        typeof reply.note?.text === "string" && Array.isArray(reply.note.shapes);
      if (reply?.request !== command.request || (!conflict && reply.status !== "unavailable" &&
          (reply.status !== undefined || reply.revision !== command.expected + 1))) {
        throw new Error("Unconfirmed note save");
      }
      if (pendingSave(key, dataset)?.request === command.request) sessionStorage.removeItem(key);
      if (delivering.current === key) {
        setPending(null);
        setResult({ command, reply });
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

  return <Journal.Provider value={{ pending, busy, result, save, parkedDraft }}>
    {children}
    {dataset && pending === undefined && <p role="alert">Mistake note recovery is unavailable.</p>}
    {dataset && pending && <div role="status">
      {busy ? "Saving mistake note…" : <button onClick={() => save()}>Retry mistake note save</button>}
    </div>}
    {result?.error && !pending && <p role="alert">Couldn’t store the note request. Try again.</p>}
    {result?.reply?.status === "unavailable" && <p role="alert">The mistake is no longer available. The note was not saved.</p>}
    {result?.reply?.status === "conflict" && <p role="alert">The saved note changed. Compare it with your draft before saving.</p>}
  </Journal.Provider>;
}

export function MistakeNote({ dataset, run, revision, color, browse, active }) {
  const [saved, setSaved] = useState(null);
  const [draft, setDraft] = useState(null);
  const { busy, pending, save, result, parkedDraft } = useContext(Journal);
  const [conflict, setConflict] = useState(false);
  const [error, setError] = useState("");
  const step = browse ? undefined : { dataset, run, revision };
  const address = JSON.stringify(browse ?? step);
  const matches = command => command && JSON.stringify(command.browse ?? command.step) === address;
  const locked = busy || pending !== null;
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
        setSaved(value);
        setError("");
        if (matches(pending)) setDraft(pending.note);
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
  const { movement, fen, note } = saved;
  const san = play(new Chess(fen), movement).san;
  const shown = draft ?? note;
  const hasNote = Boolean(note.text || note.shapes.length);
  const board = <AnnotationBoard route={{ fen, moves: [movement] }} color={color}
    ply={1} onPly={() => {}} shapes={shown.shapes.map(([orig, dest]) => ({ orig, dest, ply: 1 }))}
    editing={Boolean(draft)} onDrawingChange={draft && !locked && !conflict ? shapes => {
      if (shapes.length <= 32) setDraft({ ...draft, shapes: shapes.map(({ orig, dest }) => [orig, dest ?? null]) });
    } : undefined} />;
  const submit = next => save({ step, browse, expected: saved.revision, note: next });
  return <section aria-label="Mistake note">
    {hasNote && !draft && <><strong>Why {san} is wrong</strong><p style={{ whiteSpace: "pre-wrap" }}>{note.text}</p>
      {note.shapes.length > 0 && <details><summary>Show arrows</summary>{board}</details>}</>}
    {conflict && <div role="alert">
      <strong>Saved note</strong><p style={{ whiteSpace: "pre-wrap" }}>{note.text}</p>
      <p>{note.shapes.map(([from, to]) => to ? from + " → " + to : from).join(", ")}</p>
      <button onClick={() => setConflict(false)}>Keep my draft</button>
      <button onClick={() => { setConflict(false); setDraft(null); }}>Use saved note</button>
    </div>}
    {draft ? <fieldset disabled={locked || conflict}>
      <label>Why is {san} wrong?<textarea value={draft.text} onInput={event => setDraft({ ...draft, text: event.target.value })} /></label>
      {board}
      <button disabled={new TextEncoder().encode(draft.text).length > 4096} onClick={() => submit(draft)}>Save</button>
      <button onClick={() => setDraft(null)}>Cancel</button>
      {hasNote && <button onClick={() => submit({ text: "", shapes: [] })}>Delete</button>}
    </fieldset> : <button disabled={locked} onClick={() => setDraft(note)}>{hasNote ? "Edit note" : "Add note for " + san}</button>}
    {error && <p role="alert">{error}</p>}
  </section>;
}
