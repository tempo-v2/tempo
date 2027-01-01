import React, { useEffect, useLayoutEffect, useRef, useState } from "react";
import { commandAttempt, readView } from "./api.js";

const maximumNoteBytes = 4096;
const requestPattern = /^[a-f0-9]{32}$/;

function notePath({ game, ply }) {
  return `games/archive/${encodeURIComponent(game)}/notes/${ply}`;
}

function decodeNote(value, expected) {
  if (typeof value?.game !== "string" || !value.game || !Number.isSafeInteger(value.ply) ||
      value.ply < 0 || !Number.isSafeInteger(value.revision) || value.revision < 0 ||
      typeof value.text !== "string" || (expected && (value.game !== expected.game || value.ply !== expected.ply))) {
    throw new Error("The position note response was incomplete. Retry.");
  }
  return value;
}

export async function checkStudyNoteAddress({ attempt, dataset }, signal) {
  const value = await readView(`study/notes/${attempt}/address?${new URLSearchParams({ dataset })}`, signal);
  if (typeof value?.game !== "string" || !value.game || !Number.isSafeInteger(value.ply) || value.ply < 0) {
    throw new Error("The position note address was incomplete.");
  }
}

export async function readStudyNote({ attempt, dataset }, signal) {
  return decodeNote(await readView(`study/notes/${attempt}?${new URLSearchParams({ dataset })}`, signal));
}

function journalKey(dataset, note) {
  return `tempo.position-note:${JSON.stringify([dataset, note.game, note.ply])}`;
}

function pendingSave(key, dataset) {
  const value = JSON.parse(sessionStorage.getItem(key));
  if (value === null) return null;
  if (value.dataset !== dataset || !requestPattern.test(value.request) ||
      !Number.isSafeInteger(value.revision) || value.revision < 0 || typeof value.text !== "string") {
    throw new Error("The saved note request could not be read.");
  }
  return value;
}

// The parent mounts each editor with a stable address. No note opens or reads on its own.
export function PositionNote({ address, onClose, onOpenGame, concealed = false }) {
  const { dataset } = address;
  const dialog = useRef(null);
  const mounted = useRef(false);
  const inFlight = useRef(false);
  const [note, setNote] = useState(null);
  const [draft, setDraft] = useState("");
  const [saved, setSaved] = useState(null);
  const [loadCount, setLoadCount] = useState(0);
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState(null);
  const [conflict, setConflict] = useState(false);
  const [confirmed, setConfirmed] = useState(false);
  const textarea = useRef(null);
  const tooLong = new TextEncoder().encode(draft).byteLength > maximumNoteBytes;

  useLayoutEffect(() => {
    mounted.current = true;
    const element = dialog.current;
    element.showModal();
    return () => {
      mounted.current = false;
      element.close();
    };
  }, []);

  useEffect(() => {
    const controller = new AbortController();
    async function load() {
      setLoading(true);
      setError(null);
      try {
        const note = address.attempt === undefined
          ? decodeNote(await readView(`${notePath(address)}?${new URLSearchParams({ dataset })}`, controller.signal), address)
          : await readStudyNote(address, controller.signal);
        if (controller.signal.aborted) return;
        const pending = pendingSave(journalKey(dataset, note), dataset);
        setNote(note);
        setSaved(pending);
        if (!conflict) setDraft(pending?.text ?? note.text);
        setConflict(false);
      } catch (failure) {
        if (!controller.signal.aborted) setError(failure);
      } finally {
        if (!controller.signal.aborted) setLoading(false);
      }
    }
    void load();
    return () => controller.abort();
  }, [address, dataset, loadCount]);

  useLayoutEffect(() => {
    if (!loading && !saving && !saved && !conflict) textarea.current?.focus({ preventScroll: true });
  }, [loading, saving, saved, conflict]);

  async function save(event) {
    event.preventDefault();
    if (concealed || !note || conflict || tooLong || inFlight.current || (!saved && draft === note.text)) return;
    inFlight.current = true;
    setSaving(true);
    setError(null);
    setConfirmed(false);
    const key = journalKey(dataset, note);
    let payload = saved;
    function settle() {
      try {
        if (pendingSave(key, dataset)?.request === payload.request) sessionStorage.removeItem(key);
      } catch {
        // A persisted request is replayable even when local cleanup fails.
      }
      if (mounted.current) setSaved(null);
    }
    try {
      if (!payload) {
        payload = { dataset, request: crypto.randomUUID().replaceAll("-", ""), revision: note.revision, text: draft };
        sessionStorage.setItem(key, JSON.stringify(payload));
        setSaved(payload);
      }
      const result = decodeNote(await commandAttempt(notePath(note), payload), note);
      if (result.revision !== payload.revision + 1 || result.text !== payload.text) {
        throw new Error("The position note response did not confirm the save. Retry.");
      }
      settle();
      if (mounted.current) {
        const latest = note.revision > result.revision ? note : result;
        setNote(latest);
        setDraft(latest.text);
        setConfirmed(true);
      }
    } catch (failure) {
      if (failure.code === "note_conflict") {
        settle();
        if (mounted.current) setConflict(true);
      }
      if (mounted.current) setError(failure);
    } finally {
      inFlight.current = false;
      if (mounted.current) setSaving(false);
    }
  }

  return <dialog ref={dialog} aria-label="Position note" className="position-note"
    onCancel={event => { event.preventDefault(); onClose(); }}>
    <h2>Position note</h2>
    {concealed ? <p role="status">Checking note access…</p> : <>
    {loading && <p role="status">Loading note…</p>}
    {error && <p role="alert">{error.status === 404 ? "This tactic has no archived game position." :
      conflict ? "The note has changed. Load the latest version to keep editing your draft." : error.message}</p>}
    {note && <form onSubmit={save}>
      <label>Private note
        <textarea ref={textarea} rows={5} value={draft} disabled={saving || Boolean(saved)}
          onChange={event => { setDraft(event.target.value); setConfirmed(false); }} />
      </label>
      {tooLong && <p role="alert">Use up to 4 KiB for this note.</p>}
      {confirmed && <p role="status">Note saved.</p>}
      <div className="controls">
        <button type="submit" className="primary" disabled={loading || saving || conflict || tooLong || (!saved && draft === note.text)}>
          {saving ? "Saving…" : saved ? "Retry save" : "Save note"}
        </button>
        {conflict && <button type="button" disabled={loading} onClick={() => setLoadCount(count => count + 1)}>Load latest version</button>}
      </div>
    </form>}
    {!note && error && error.status !== 404 && <button type="button" onClick={() => setLoadCount(count => count + 1)}>Retry</button>}
    </>}
    <div className="controls">
      <button type="button" onClick={onClose}>Close</button>
      {!concealed && note && onOpenGame && <button type="button" disabled={loading || saving || Boolean(saved) || draft !== note.text}
        onClick={() => onOpenGame(note.game, note.ply, dataset)}>Open in Games</button>}
    </div>
  </dialog>;
}
