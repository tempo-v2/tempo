import React, { useEffect, useRef, useState } from "react";
import { Chess } from "chess.js";
import { api, readView, visibleRead } from "./api.js";

const pendingKey = "tempo-lean-variant-save-v1";
const acknowledgementKey = pendingKey + ".accepted";
const journalChanged = pendingKey + ".changed";
const savedNotice = "Saved. Run a new scan to see the updated coverage.";

function stored(key) {
  try { return JSON.parse(localStorage.getItem(key)); } catch { return null; }
}

function sameAddress(expected, actual) {
  return expected && actual && typeof actual === "object"
    && Object.keys(expected).length === Object.keys(actual).length
    && Object.entries(expected).every(([key, value]) => actual[key] === value);
}

function addressedOutcome(reply, draft) {
  if (!reply || !sameAddress(draft.address, reply.address)
      || ![reply.command, reply.dataset, reply.draft].every(value => typeof value === "string" && value.length)
      || !["base", "variant"].includes(reply.destination)) return null;
  const { command, dataset, address, draft: draftId, destination } = reply;
  return { command, dataset, address, draft: draftId, destination };
}

function matchesOutcome(reply, payload) {
  if (!payload?.draft?.address) return false;
  const outcome = addressedOutcome(reply, payload.draft);
  const expected = payload.expected;
  return outcome && expected && outcome.command === payload.command
    && outcome.dataset === expected.dataset && outcome.draft === expected.draft
    && outcome.destination === expected.destination && sameAddress(expected.address, outcome.address);
}

function pendingSave() {
  const pending = stored(pendingKey);
  return matchesOutcome(stored(acknowledgementKey), pending) ? null : pending;
}

export function useVariantSave(onSaved) {
  const [pending, setPending] = useState(pendingSave);
  const [saving, setSaving] = useState(false);
  const [notice, setNotice] = useState(() => !pendingSave() && stored(acknowledgementKey) ? savedNotice : null);
  const sending = useRef(false);
  const callback = useRef(onSaved);
  const observed = useRef(stored(acknowledgementKey)?.command);
  useEffect(() => { callback.current = onSaved; }, [onSaved]);

  useEffect(() => {
    function sync() {
      setPending(pendingSave());
      const command = stored(acknowledgementKey)?.command;
      if (command && command !== observed.current) {
        observed.current = command;
        setNotice(savedNotice);
        callback.current(true);
      }
    }
    const syncStorage = event => {
      if (event.key === pendingKey || event.key === acknowledgementKey || event.key === null) sync();
    };
    window.addEventListener("storage", syncStorage);
    window.addEventListener(journalChanged, sync);
    sync();
    return () => {
      window.removeEventListener("storage", syncStorage);
      window.removeEventListener(journalChanged, sync);
    };
  }, []);

  async function save(payload) {
    if (sending.current) return;
    sending.current = true;
    setSaving(true);
    setNotice(null);
    try {
      await navigator.locks.request(pendingKey, async () => {
        if (matchesOutcome(stored(acknowledgementKey), payload)) {
          setPending(pendingSave());
          setNotice(savedNotice);
          return;
        }
        const existing = pendingSave();
        if (existing && existing.command !== payload.command) throw new Error("Retry the pending save first.");
        const command = existing ?? payload;
        localStorage.setItem(pendingKey, JSON.stringify(command));
        window.dispatchEvent(new window.Event(journalChanged));
        try {
          const { draft, command: id } = command;
          const reply = await api("coverage/variants/save", { draft, command: id }, undefined, { requireJson: true });
          if (!matchesOutcome(reply, command)) throw new Error("Retry this save to confirm the result.");
          localStorage.setItem(acknowledgementKey, JSON.stringify(addressedOutcome(reply, draft)));
        } catch (error) {
          if (error.code === "stale_gap" || [400, 413, 422].includes(error.status)) {
            localStorage.removeItem(pendingKey);
            window.dispatchEvent(new window.Event(journalChanged));
            onSaved(false);
          }
          throw error;
        }
        try {
          localStorage.removeItem(pendingKey);
        } finally {
          // The accepted outcome still owns the command if local cleanup fails.
          window.dispatchEvent(new window.Event(journalChanged));
        }
      });
    } catch (error) {
      if (!matchesOutcome(stored(acknowledgementKey), payload)) setNotice(error.message);
    } finally {
      sending.current = false;
      setSaving(false);
    }
  }

  return { pending, saving, notice, save };
}

export function VariantPicker({ book, variant, onSelect, disabled }) {
  const [rows, setRows] = useState([]);
  const [name, setName] = useState("");
  const [error, setError] = useState("");
  const [generation, refresh] = useState(0);
  const [busy, setBusy] = useState(false);
  const mounted = useRef(false);
  const listEpoch = useRef(0);
  useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);

  useEffect(() => visibleRead(async signal => {
    const epoch = listEpoch.current;
    try {
      const path = "coverage/variants/" + encodeURIComponent(book.id) + "/" + book.color;
      const reply = await readView(path, signal);
      if (!signal.aborted && listEpoch.current === epoch) setRows(reply.variants);
    } catch (error) {
      if (!signal.aborted) setError(error.message);
    }
  }), [book.id, book.color, generation]);

  async function create() {
    setBusy(true);
    setError("");
    try {
      const created = await api("coverage/variants", {
        base: book.id, color: book.color, name,
      }, undefined, { requireJson: true });
      if (!mounted.current) return;
      listEpoch.current++;
      setRows(current => [...current.filter(row => row.id !== created.id), created]);
      refresh(value => value + 1);
      setName("");
      onSelect(created.id);
    } catch (error) {
      setError(error.message);
    } finally {
      setBusy(false);
    }
  }

  return <fieldset disabled={disabled || busy}>
    <label>Coverage version <select value={variant || ""} onChange={event => onSelect(event.target.value)}>
      <option value="">Base repertoire</option>
      {rows.map(row => <option key={row.id} value={row.id}>{row.name}</option>)}
    </select></label>
    <label>New variant name <input maxLength={160} value={name} onChange={event => setName(event.target.value)} /></label>
    <button type="button" disabled={!name.trim()} onClick={create}>Create linked variant</button>
    {error && <><p role="alert">{error}</p><button type="button" onClick={() => { setError(""); refresh(value => value + 1); }}>Reload variants</button></>}
  </fieldset>;
}

function plyOptions(pgn, color) {
  try {
    const chess = new Chess();
    chess.loadPgn(pgn);
    return chess.history({ verbose: true }).flatMap((move, ply) => move.color === color[0]
      ? [{ ply, label: move.before.split(" ")[5] + (move.color === "w" ? ". " : "... ") + move.san }]
      : []);
  } catch {
    return [];
  }
}

function evaluation(score) {
  if (score.kind === "mate") return `${score.winner === "white" ? "White" : "Black"} mates in ${score.moves}`;
  return (score.white > 0 ? "+" : "") + (score.white / 100).toFixed(2);
}

export function VariantEditor({ override, gap, initial = "", disabled, save, baseName, variantName }) {
  const [pgn, setPgn] = useState(initial);
  const [ply, setPly] = useState("");
  const [preview, setPreview] = useState(null);
  const [comparison, setComparison] = useState(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const previewRequest = useRef(null);
  const comparisonRequest = useRef(null);
  useEffect(() => () => {
    previewRequest.current?.abort();
    comparisonRequest.current?.abort();
  }, []);

  const choices = override ? plyOptions(pgn, override.color) : [];
  const address = override ? { kind: "override", ...override, ply: Number(ply) } : { kind: "gap", ...gap };
  const draft = { address, pgn };
  const valid = pgn.trim() && (!override || choices.some(choice => String(choice.ply) === ply));

  function clearComparison() {
    comparisonRequest.current?.abort();
    comparisonRequest.current = null;
    setComparison(null);
  }

  async function readPreview() {
    clearComparison();
    previewRequest.current?.abort();
    const controller = new AbortController();
    previewRequest.current = controller;
    setBusy(true);
    setPreview(null);
    setError("");
    try {
      const preview = await api("coverage/variants/preview", draft, controller.signal, { requireJson: true });
      const expected = addressedOutcome(preview, draft);
      if (!expected) throw new Error("Preview was incomplete. Try again.");
      setPreview({ ...preview, expected });
    } catch (error) {
      if (!controller.signal.aborted) setError(error.message);
    } finally {
      if (!controller.signal.aborted) setBusy(false);
    }
  }

  async function compare() {
    if (comparisonRequest.current) return;
    const controller = new AbortController();
    comparisonRequest.current = controller;
    setComparison({ pending: true });
    try {
      setComparison(await api("coverage/variants/compare", draft, controller.signal, { requireJson: true }));
    } catch (error) {
      if (!controller.signal.aborted) setComparison({ error: error.message });
    } finally {
      if (comparisonRequest.current === controller) comparisonRequest.current = null;
    }
  }

  function change(action) {
    setPreview(null);
    clearComparison();
    setError("");
    action();
  }

  const selectedName = preview?.variant_name ?? variantName;
  const destination = preview?.destination === "base" ? baseName : selectedName;
  const engine = comparison?.evaluation;
  return <fieldset disabled={disabled || busy}>
    <legend>{override ? "Add a replacement move" : "Fill this gap"}</legend>
    <label>{override ? "PGN with the alternate move" : "Continue this PGN"} <textarea maxLength={16384} value={pgn}
      onChange={event => change(() => setPgn(event.target.value))} /></label>
    {override && <label>First move to replace <select value={ply} onChange={event => change(() => setPly(event.target.value))}>
      <option value="">Select your alternate move</option>
      {choices.map(choice => <option key={choice.ply} value={choice.ply}>{choice.label}</option>)}
    </select></label>}
    <button type="button" disabled={!valid} onClick={readPreview}>Preview</button>
    {preview?.moves && <p>{baseName} plays {preview.moves[0]}. {selectedName} plays {preview.moves[1]}.</p>}
    {preview?.comparison && <button type="button" disabled={comparison?.pending} onClick={compare}>Compare with Stockfish</button>}
    {comparison?.pending && <p role="status">Comparing with Stockfish…</p>}
    {comparison?.error && <p role="status">{comparison.error}</p>}
    {preview && <button type="button" onClick={() => { clearComparison(); save({ draft, command: preview.command, expected: preview.expected }); }}>
      Save to {destination}{preview.destination === "base" ? " · shared by its variants" : ""}
    </button>}
    {engine && (engine.status === "evaluated"
      ? <ul>{engine.lines.map(line => <li key={line.first_move}>
          {comparison.notation[line.first_move] ?? line.first_move} · {evaluation(line.score)} · {line.variation.join(" ")}
        </li>)}</ul>
      : <p role="status">{engine.status === "busy" ? "Stockfish is busy." : "Stockfish is unavailable."}</p>)}
    {error && <p role="alert">{error}</p>}
  </fieldset>;
}

export function VariantReplacements({ address, disabled, save }) {
  const [rows, setRows] = useState([]);
  const [preview, setPreview] = useState(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const request = useRef(null);
  useEffect(() => () => request.current?.abort(), []);
  useEffect(() => visibleRead(async signal => {
    try {
      const result = await readView("coverage/variants/" + encodeURIComponent(address.variant), signal);
      if (!signal.aborted) setRows(result.replacements);
    } catch (error) {
      if (!signal.aborted) setError(error.message);
    }
  }), [address.variant]);

  async function previewRemoval(position) {
    const controller = new AbortController();
    request.current?.abort();
    request.current = controller;
    setBusy(true);
    setError("");
    setPreview(null);
    try {
      const draft = { address: { kind: "remove", ...address, position }, pgn: "" };
      const result = await api("coverage/variants/preview", draft, controller.signal, { requireJson: true });
      const expected = addressedOutcome(result, draft);
      if (!expected) throw new Error("Preview was incomplete. Try again.");
      setPreview({ draft, command: result.command, removes: result.removes, expected });
    } catch (error) {
      if (!controller.signal.aborted) setError(error.message);
    } finally {
      if (!controller.signal.aborted) setBusy(false);
    }
  }

  function notation(route, ply) {
    try {
      const game = new Chess(route.fen);
      for (const move of route.moves.slice(0, ply + 1)) game.move(move);
      return game.history().join(" ");
    } catch {
      return "";
    }
  }

  return <fieldset disabled={disabled || busy}>
    <legend>Saved replacement moves</legend>
    {rows.length > 0 && <ul>{rows.map(row => <li key={row.position}>
      {notation(row.route, row.ply) || row.movement} <button type="button"
        onClick={() => previewRemoval(row.position)}>Review removal</button>
    </li>)}</ul>}
    {preview && <>
      <p>Remove the replacement and {preview.removes} saved variant {preview.removes === 1 ? "line" : "lines"}?</p>
      <button type="button" onClick={() => setPreview(null)}>Cancel</button>
      <button type="button" onClick={() => save({ draft: preview.draft, command: preview.command, expected: preview.expected })}>Confirm removal</button>
    </>}
    {error && <p role="alert">{error}</p>}
  </fieldset>;
}
