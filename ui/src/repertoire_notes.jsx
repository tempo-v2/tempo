import React, { useEffect, useRef, useState } from "react";
import { AUTHORING_ATTEMPT_MS, commandAttempt, disposableAttempt, readView } from "./api.js";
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
    if (stored.length > 1024 * 1024) return undefined;
    const command = JSON.parse(stored);
    if (command?.dataset === scope.dataset && command.repertoire === scope.repertoire &&
        command.color === scope.color && typeof command.request === "string" && /^[a-f0-9]{32}$/.test(command.request) &&
        Array.isArray(command.notes) && command.notes.length > 0 && command.notes.length <= 128 &&
        command.notes.every(row => validNote(row?.note) && live(row.note) && validRevision(row.expected) &&
          mistakeSan(row, scope.color))) return command;
  } catch {
    // A damaged journal blocks new imports until recovery is available.
  }
  return undefined;
}

function Transfer({ journal, scope, active }) {
  const [storage] = useState(() => {
    try { return sessionStorage; } catch { return null; }
  });
  const [pending, setPending] = useState(() => pendingImport(storage, journal, scope));
  const [preview, setPreview] = useState([]);
  const [replacement, setReplacement] = useState(null);
  const [busy, setBusy] = useState(false);
  const [saving, setSaving] = useState(false);
  const [status, setStatus] = useState("");
  const request = useRef(null);
  useEffect(() => {
    const cancel = () => { if (document.hidden) request.current?.abort(); };
    if (!active) request.current?.abort();
    document.addEventListener("visibilitychange", cancel);
    return () => {
      document.removeEventListener("visibilitychange", cancel);
      request.current?.abort();
    };
  }, [active]);

  async function prepare(file, annotate = false) {
    if (!active || document.hidden || request.current || (file && !annotate && pending !== null)) return;
    const controller = new AbortController();
    request.current = controller;
    setBusy(true);
    setStatus("");
    if (file && !annotate) setPreview([]);
    setReplacement(null);
    try {
      if (file?.size > 2 * 1024 * 1024) throw new Error("Choose a PGN up to 2 MiB.");
      if (!file) {
        const snapshot = await readView(endpoint + "?" + new URLSearchParams(scope), controller.signal, AUTHORING_ATTEMPT_MS);
        download(repertoirePgn(snapshot.lines, snapshot.notes.filter(row => live(row.note))), "repertoire.pgn");
        if (snapshot.omitted) setStatus(snapshot.omitted + " notes are outside the current repertoire.");
        return;
      }
      const source = await file.text();
      controller.signal.throwIfAborted();
      const incoming = readMistakes(source);
      if (!annotate && !incoming.length) throw new Error("No mistake notes found.");
      const notes = annotate ? pgnPositions(source) : incoming.map(({ fen, movement }) => ({ fen, movement }));
      if (!notes.length) throw new Error("No moves found.");
      const snapshot = await disposableAttempt(endpoint + "/preview", { ...scope, notes }, controller.signal, AUTHORING_ATTEMPT_MS);
      if (!Array.isArray(snapshot?.notes) || !snapshot.notes.every(row =>
        validNote(row?.note) && validRevision(row.revision) && mistakeSan(row, scope.color))) {
        throw new Error("Mistake note preview unavailable.");
      }
      if (annotate) {
        const merged = new Map(incoming.map(row => [mistakeKey(row), row]));
        const conflicts = [];
        for (const row of snapshot.notes) {
          const key = mistakeKey(row);
          const previous = merged.get(key)?.note;
          if (previous && !sameNote(previous, row.note)) {
            conflicts.push({ ...row, previous });
          }
          merged.set(key, row);
        }
        const pgn = annotateMistakes(source, [...merged.values()]);
        if (conflicts.length) {
          setReplacement({ pgn, conflicts });
        } else {
          download(pgn, "annotated.pgn");
          setStatus("Added saved notes for " + snapshot.notes.length + " mistakes.");
        }
        return;
      }
      const saved = new Map(snapshot.notes.map(row => [mistakeKey(row), row]));
      const changes = [];
      for (const row of incoming) {
        const prior = saved.get(mistakeKey(row));
        if (sameNote(prior?.note, row.note)) continue;
        changes.push({ ...row, expected: prior?.revision ?? 0, previous: prior?.note });
      }
      setPreview(changes);
      if (!changes.length) setStatus("All imported notes already match.");
    } catch (error) {
      if (!controller.signal.aborted) setStatus(error.message);
    } finally {
      request.current = null;
      setBusy(false);
    }
  }

  async function save() {
    if (saving || pending === undefined) return;
    const command = pending ?? {
      ...scope,
      request: crypto.randomUUID().replaceAll("-", ""),
      notes: preview.map(({ previous, ...row }) => row),
    };
    const payload = JSON.stringify(command);
    if (new TextEncoder().encode(payload).length > 1024 * 1024) {
      setStatus("Import exceeds 1 MiB.");
      return;
    }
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
    setReplacement(null);
    setPending(command);
    setSaving(true);
    try {
      const receipt = await commandAttempt(endpoint, command, AUTHORING_ATTEMPT_MS);
      if (receipt?.request !== command.request || receipt.saved !== command.notes.length) {
        throw new Error("Import confirmation missing.");
      }
      request.current?.abort();
      setReplacement(null);
      if (storage.getItem(journal) === payload) storage.removeItem(journal);
      setPending(null);
      setPreview([]);
      setStatus("Imported " + receipt.saved + " notes.");
    } catch (error) {
      if (error.code === "mistake_import_rejected") {
        if (storage.getItem(journal) === payload) storage.removeItem(journal);
        setPending(null);
        setPreview([]);
        setStatus(error.serverMessage);
      } else {
        setStatus("Import unconfirmed. Retry the same request.");
      }
    } finally {
      setSaving(false);
    }
  }

  const conflicts = preview.filter(row => live(row.previous));
  return <details onToggle={event => { if (!event.currentTarget.open) request.current?.abort(); }}>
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
        <p>These notes differ from the saved notes. Replace them in the downloaded PGN?</p>
        <ul>{replacement.conflicts.map(row => <li key={mistakeKey(row)}>
          <strong>{row.movement}</strong> {row.fen}
          <p>PGN {describe(row.previous)}</p>
          <p>Saved {describe(row.note)}</p>
        </li>)}</ul>
        <button type="button" onClick={() => {
          download(replacement.pgn, "annotated.pgn");
          setReplacement(null);
        }}>Replace notes and download</button>
        <button type="button" onClick={() => setReplacement(null)}>Cancel</button>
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
          <button type="button" onClick={() => setPreview([])}>Cancel</button>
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
