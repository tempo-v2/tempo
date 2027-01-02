import React, { useEffect, useRef, useState } from "react";
import { AUTHORING_ATTEMPT_MS, commandAttempt, disposableAttempt, readView, subscribeOpeningDisclosure, visibleOpeningReport } from "./api.js";
import { annotateMistakes, mistakeKey, pgnPositions, readMistakes, repertoirePgn } from "./mistake_pgn.js";
import { mistakeSan, validNote, validRevision } from "./mistake_values.js";

const endpoint = "openings/mistake-notes";
const live = note => Boolean(note?.text || note?.shapes.length);

function sameNote(a, b) {
  return a?.text === b.text && a.shapes.length === b.shapes.length &&
    a.shapes.every(([from, to], index) => from === b.shapes[index][0] && to === b.shapes[index][1]);
}

export function RepertoireNotes({ dataset, selected, active = true }) {
  if (!dataset || !selected) return null;
  const scope = { dataset, repertoire: selected.id, color: selected.color };
  const key = "tempo.mistake-import:" + JSON.stringify(scope);
  return <Transfer key={key} journal={key} scope={scope} active={active} />;
}

function pendingImport(storage, journal, scope) {
  try {
    const stored = storage.getItem(journal);
    if (stored === null) return null;
    const command = JSON.parse(stored);
    if (command?.dataset === scope.dataset && command.repertoire === scope.repertoire &&
        command.color === scope.color && typeof command.request === "string" && /^[a-f0-9]{32}$/.test(command.request) &&
        Array.isArray(command.notes) && command.notes.length > 0 &&
        command.notes.every(row => validNote(row?.note) && live(row.note) && validRevision(row.expected) &&
          mistakeSan(row, scope.color))) return command;
  } catch {
    // A damaged journal blocks new imports until recovery is available.
  }
  return undefined;
}

// The browser owns the user's PGN. Only a current server snapshot can
// supply saved annotations, conflict text and the import revisions.
function projectNotes({ incoming, annotate }, rows, color) {
  if (!Array.isArray(rows) || !rows.every(row =>
    validNote(row?.note) && validRevision(row.revision) && mistakeSan(row, color))) {
    throw new Error("Mistake note preview unavailable.");
  }
  if (annotate) {
    const previous = new Map(incoming.map(row => [mistakeKey(row), row.note]));
    const conflicts = [];
    for (const row of rows) {
      const note = previous.get(mistakeKey(row));
      if (note && !sameNote(note, row.note)) conflicts.push({ ...row, previous: note });
    }
    return { rows, conflicts };
  }
  const saved = new Map(rows.map(row => [mistakeKey(row), row]));
  const changes = [];
  for (const row of incoming) {
    const prior = saved.get(mistakeKey(row));
    if (!sameNote(prior?.note, row.note)) {
      changes.push({ ...row, expected: prior?.revision ?? 0, previous: prior?.note });
    }
  }
  return { changes };
}

function downloadNotes({ source, incoming }, rows) {
  const merged = new Map(incoming.map(row => [mistakeKey(row), row]));
  for (const row of rows) merged.set(mistakeKey(row), row);
  download(annotateMistakes(source, [...merged.values()]), "annotated.pgn");
}

async function lookup(input, signal) {
  const rows = [];
  const { notes, ...scope } = input.query;
  for (let offset = 0; offset < notes.length; offset += 128) {
    const snapshot = await disposableAttempt(endpoint + "/preview",
      { ...scope, notes: notes.slice(offset, offset + 128) }, signal, AUTHORING_ATTEMPT_MS);
    signal.throwIfAborted();
    if (!Array.isArray(snapshot?.notes)) throw new Error("Mistake note preview unavailable.");
    rows.push(...snapshot.notes);
  }
  return projectNotes(input, rows, scope.color);
}

function Transfer({ journal, scope, active }) {
  const [storage] = useState(() => {
    try { return sessionStorage; } catch { return null; }
  });
  const [pending, setPending] = useState(() => pendingImport(storage, journal, scope));
  const [input, setInput] = useState(null);
  const [view, setView] = useState(null);
  const [busy, setBusy] = useState(false);
  const [saving, setSaving] = useState(false);
  const [status, setStatus] = useState("");
  const request = useRef(null);
  const annotationRequest = useRef(null);
  const visible = active && !document.hidden && view?.input === input;
  const preview = visible ? view.changes ?? [] : [];
  const replacement = visible && view.conflicts ? view : null;

  function clearFile() {
    annotationRequest.current = null;
    setInput(null);
    setView(null);
  }
  useEffect(() => {
    const cancel = () => {
      request.current?.abort();
      annotationRequest.current = null;
      setView(null);
    };
    const visibility = () => { if (document.hidden) cancel(); };
    if (!active) cancel();
    const stop = subscribeOpeningDisclosure(cancel);
    document.addEventListener("visibilitychange", visibility);
    return () => {
      stop();
      document.removeEventListener("visibilitychange", visibility);
      request.current?.abort();
    };
  }, [active]);

  // Keep local input on invalidation. A refresh can restore a preview, but
  // cannot initiate a download, confirm an import or retry a saved command.
  useEffect(() => {
    if (!active || !input) return;
    return visibleOpeningReport(async signal => {
      const explicitAnnotation = input === annotationRequest.current;
      annotationRequest.current = null;
      try {
        const next = await lookup(input, signal);
        if (signal.aborted || document.hidden) return;
        if (explicitAnnotation && !next.conflicts.length) {
          downloadNotes(input, next.rows);
          clearFile();
          setStatus("Added saved notes for " + next.rows.length + " mistakes.");
        } else if (next.changes?.length === 0) {
          clearFile();
          setStatus("All imported notes already match.");
        } else {
          setView({ ...next, input });
          setStatus("");
        }
      } catch (error) {
        if (!signal.aborted) {
          setView(null);
          setStatus(error.message);
        }
      }
    }, 5000, () => setView(null)).stop;
  }, [active, input]);

  async function prepare(file, annotate = false, confirm = null) {
    if (!active || document.hidden || request.current || (file && !annotate && pending !== null)) return;
    const controller = new AbortController();
    const { signal } = controller;
    request.current = controller;
    setBusy(true);
    setStatus("");
    try {
      if (confirm) {
        const next = await lookup(confirm.input, signal);
        if (signal.aborted || document.hidden) return;
        const same = next.rows.length === confirm.rows.length && next.rows.every((row, i) => {
          const prior = confirm.rows[i];
          return mistakeKey(row) === mistakeKey(prior) && row.revision === prior.revision && sameNote(row.note, prior.note);
        });
        if (!same) {
          setView({ ...next, input: confirm.input });
          setStatus("Saved notes changed. Review them before downloading.");
          return;
        }
        downloadNotes(confirm.input, next.rows);
        clearFile();
        return;
      }
      if (!file) {
        const snapshot = await readView(endpoint + "?" + new URLSearchParams(scope), signal, AUTHORING_ATTEMPT_MS);
        if (signal.aborted || document.hidden) return;
        download(repertoirePgn(snapshot.lines, snapshot.notes.filter(row => live(row.note))), "repertoire.pgn");
        if (snapshot.omitted) setStatus(snapshot.omitted + " notes are outside the current repertoire.");
        return;
      }
      clearFile();
      const source = await file.text();
      signal.throwIfAborted();
      const incoming = readMistakes(source);
      if (!annotate && !incoming.length) throw new Error("No mistake notes found.");
      const notes = annotate ? pgnPositions(source) : incoming.map(({ fen, movement }) => ({ fen, movement }));
      if (!notes.length) throw new Error("No moves found.");
      const selection = { source, incoming, annotate, query: { ...scope, notes } };
      if (annotate) annotationRequest.current = selection;
      setInput(selection);
    } catch (error) {
      if (!signal.aborted) {
        if (confirm) setView(null);
        setStatus(error.message);
      }
    } finally {
      request.current = null;
      setBusy(false);
    }
  }

  async function save() {
    if (saving || pending === undefined || (!pending && (!preview.length || document.hidden))) return;
    const command = pending ?? {
      ...scope,
      request: crypto.randomUUID().replaceAll("-", ""),
      notes: preview.map(({ previous, ...row }) => row),
    };
    const payload = JSON.stringify(command);
    try {
      const saved = storage.getItem(journal);
      if (saved !== null && saved !== payload) {
        setPending(pendingImport(storage, journal, scope));
        setStatus("Retry the pending import first.");
        return;
      }
      storage.setItem(journal, payload);
    } catch {
      setStatus("Could not keep this import for retry.");
      return;
    }
    request.current?.abort();
    clearFile();
    setPending(command);
    setSaving(true);
    try {
      // Each group has a stable receipt. A lost response repeats the exact
      // command, including its original expected revisions.
      for (let offset = 0; offset < command.notes.length; offset += 128) {
        const request = offset === 0 ? command.request :
          command.request.slice(0, 20) + offset.toString(16).padStart(12, "0");
        const part = { ...command, request, notes: command.notes.slice(offset, offset + 128) };
        const receipt = await commandAttempt(endpoint, part, AUTHORING_ATTEMPT_MS);
        if (receipt?.request !== request || receipt.saved !== part.notes.length) {
          throw new Error("Import confirmation missing.");
        }
        setStatus("Imported " + Math.min(offset + 128, command.notes.length) + " of " + command.notes.length + " notes.");
      }
      request.current?.abort();
      clearFile();
      if (storage.getItem(journal) === payload) storage.removeItem(journal);
      setPending(null);
      setStatus("Imported " + command.notes.length + " notes.");
    } catch (error) {
      if (error.code === "mistake_import_rejected") {
        if (storage.getItem(journal) === payload) storage.removeItem(journal);
        setPending(null);
        setStatus(error.serverMessage);
      } else {
        setStatus("Import unconfirmed. Retry the same request.");
      }
    } finally {
      setSaving(false);
    }
  }

  const conflicts = preview.filter(row => live(row.previous));
  return <details onToggle={event => { if (!event.currentTarget.open) { request.current?.abort(); clearFile(); } }}>
    <summary>Repertoire PGN and mistake notes</summary>
    {pending === undefined && <p>Import recovery is unavailable. Check browser storage.</p>}
    {pending && <button type="button" disabled={saving} onClick={save}>Retry note import</button>}
    <fieldset disabled={busy}>
      <button type="button" onClick={() => prepare()}>Export repertoire PGN</button>
      <label>Download annotated PGN<input type="file" accept=".pgn,text/plain" onChange={event => {
        const file = event.target.files?.[0];
        event.target.value = "";
        if (file) prepare(file, true);
      }} /></label>
      {replacement && <>
        <p>{replacement.conflicts.length ? "These notes differ from the saved notes. Replace them in the downloaded PGN?"
          : "The saved notes are available again. Download the updated PGN?"}</p>
        <ul>{replacement.conflicts.map(row => <li key={mistakeKey(row)}>
          <strong>{row.movement}</strong> {row.fen}
          <p>PGN {describe(row.previous)}</p>
          <p>Saved {describe(row.note)}</p>
        </li>)}</ul>
        <button type="button" onClick={() => prepare(null, true, replacement)}>
          {replacement.conflicts.length ? "Replace notes and download" : "Download annotated PGN"}</button>
        <button type="button" onClick={clearFile}>Cancel</button>
      </>}
      {pending === null && <>
        <label>Preview notes from PGN<input type="file" accept=".pgn,text/plain" onChange={event => {
          const file = event.target.files?.[0];
          event.target.value = "";
          if (file) prepare(file);
        }} /></label>
        {preview.length > 0 && <>
          <p>{preview.length - conflicts.length} new notes. {conflicts.length} replacements.</p>
          <ul>{preview.map(row => <li key={mistakeKey(row)}>
            <strong>{row.movement}</strong> {row.fen}
            {live(row.previous) && <p>Saved {describe(row.previous)}</p>}
            <p>Import {describe(row.note)}</p>
          </li>)}</ul>
          <button type="button" onClick={save}>{conflicts.length ? "Replace conflicting notes and import" : "Import notes"}</button>
          <button type="button" onClick={clearFile}>Cancel</button>
        </>}
      </>}
    </fieldset>
    {status && <p role="status">{status}</p>}
  </details>;
}

function download(pgn, name) {
  const url = URL.createObjectURL(new Blob([pgn], { type: "application/x-chess-pgn;charset=utf-8" }));
  const link = document.createElement("a");
  link.href = url;
  link.download = name;
  link.click();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

function describe(note) {
  return [note.text, ...note.shapes.map(([from, to]) => to ? from + " → " + to : from)].join(" ");
}
