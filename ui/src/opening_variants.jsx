import { PgnPicker } from "./pgn_picker.jsx";
import React, { useEffect, useLayoutEffect, useRef, useState } from "react";
import { TempoDataTable } from "./tempo_data_table.jsx";
import { Chess } from "chess.js";
import { api, AUTHORING_ATTEMPT_MS, commandAttempt, disposableAttempt, readView, readViewWithRetry, subscribeOpeningDisclosure, visibleRead } from "./api.js";

import { draftIdentity, draftDigest } from "./gap_journal.js";

const pendingKey = "tempo-lean-variant-save-v1";
const journalChanged = pendingKey + ".changed";
const savedNotice = "Saved. Run a new scan to see the updated coverage.";

function variantJournalLock(key, action) {
  return navigator.locks.request(key, { ifAvailable: true }, lock => {
    if (!lock) throw new Error("Another tab is using this save. Retry shortly.");
    return action();
  });
}

function stored(key) {
  try { return JSON.parse(localStorage.getItem(key)); } catch { return null; }
}

export function sameAddress(expected, actual) {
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

export function matchesVariantReceipt(reply, payload) {
  if (!payload?.draft?.address) return false;
  const outcome = addressedOutcome(reply, payload.draft);
  const expected = payload.expected;
  return outcome && expected && outcome.command === payload.command
    && outcome.dataset === expected.dataset && outcome.draft === expected.draft
    && outcome.destination === expected.destination && sameAddress(expected.address, outcome.address);
}

function matchesDiscard(reply, payload) {
  return reply?.discarded === true && reply.destination === undefined && reply.command === payload.command &&
    reply.dataset === payload.expected.dataset && reply.draft === payload.expected.draft &&
    sameAddress(payload.draft.address, reply.address);
}

function journalFor(dataset) {
  const key = pendingKey + ":" + encodeURIComponent(dataset);
  const acceptedKey = key + ".accepted";
  const acceptedDraftKey = acceptedKey + ".draft";
  const accepted = stored(acceptedKey);
  const saved = accepted?.dataset === dataset ? accepted : null;
  const candidate = stored(key);
  const pending = candidate?.expected?.dataset === dataset && !matchesVariantReceipt(saved, candidate) ? candidate : null;
  const metadata = stored(acceptedDraftKey);
  const savedDraftDigest = metadata?.command === saved?.command ? metadata?.digest : null;
  return { dataset, key, acceptedKey, acceptedDraftKey, saved, savedDraftDigest, pending };
}

export function useVariantSave(onSaved) {
  const [journal, setJournal] = useState(null);
  const [savingDatasets, setSavingDatasets] = useState(() => new Set());
  const [failure, setFailure] = useState(null);
  const [contextError, setContextError] = useState("");
  const [generation, refresh] = useState(0);
  const active = useRef(null);
  const sending = useRef(new Set());
  const callback = useRef(onSaved);
  const observed = useRef(null);
  useEffect(() => { callback.current = onSaved; }, [onSaved]);

  useEffect(() => {
    function invalidate() {
      active.current = null;
      setJournal(null);
    }
    function hide() {
      if (document.hidden) invalidate();
    }
    document.addEventListener("visibilitychange", hide);
    const stop = visibleRead(async signal => {
      invalidate();
      setContextError("");
      try {
        const { dataset } = await readViewWithRetry("context", signal);
        if (typeof dataset !== "string" || !dataset) throw new Error("Tempo dataset was unavailable.");
        const next = journalFor(dataset);
        observed.current = next.saved?.command;
        active.current = dataset;
        setJournal(next);
      } catch (error) {
        if (!signal.aborted) setContextError(error.message);
      }
    }, undefined, { refreshOnReturn: true });
    return () => {
      stop();
      active.current = null;
      document.removeEventListener("visibilitychange", hide);
    };
  }, [generation]);

  useEffect(() => {
    function sync() {
      if (!active.current) return;
      const next = journalFor(active.current);
      setJournal(next);
      const command = next.saved?.command;
      if (command && command !== observed.current) {
        observed.current = command;
        setFailure(null);
        callback.current(next.saved);
      }
    }
    const syncStorage = event => {
      if (!active.current) return;
      const { key, acceptedKey, acceptedDraftKey } = journalFor(active.current);
      if (event.key === key || event.key === acceptedKey || event.key === acceptedDraftKey || event.key === null) sync();
    };
    window.addEventListener("storage", syncStorage);
    window.addEventListener(journalChanged, sync);
    return () => {
      window.removeEventListener("storage", syncStorage);
      window.removeEventListener(journalChanged, sync);
    };
  }, []);

  function retryContext() {
    active.current = null;
    setJournal(null);
    refresh(value => value + 1);
  }

  async function save(payload, discard = false) {
    const dataset = payload.expected?.dataset;
    if (!dataset || dataset !== active.current || sending.current.has(dataset)) return;
    const { key, acceptedKey, acceptedDraftKey } = journalFor(dataset);
    sending.current.add(dataset);
    setSavingDatasets(previous => new Set(previous).add(dataset));
    setFailure(null);
    let command;
    try {
      // The journal lock protects only the claim. A peer may retry the exact
      // same intent, but cannot replace unresolved work while delivery waits.
      command = await variantJournalLock(key, () => {
        if (dataset !== active.current) return null;
        const { pending, saved } = journalFor(dataset);
        if (matchesVariantReceipt(saved, payload)) return null;
        if (pending && JSON.stringify(pending) !== JSON.stringify(payload)) throw new Error("Retry the pending save first.");
        if (pending) return pending;
        if (discard) return null;
        localStorage.setItem(key, JSON.stringify(payload));
        return payload;
      });
      if (!command) return;
      window.dispatchEvent(new window.Event(journalChanged));
      const { draft, command: id } = command;
      const digest = draft.address.kind === "gap" ? draftDigest(draftIdentity(draft.pgn)) : null;
      const request = { draft, command: id, dataset };
      const reply = await commandAttempt("coverage/variants/save", discard ? { discard: request } : request, AUTHORING_ATTEMPT_MS);
      const discarded = matchesDiscard(reply, command);
      if (!discarded && !matchesVariantReceipt(reply, command)) throw new Error("Retry this save to confirm the result.");
      try {
        const acceptance = !discarded ? addressedOutcome(reply, command.draft) : null;
        const acceptedDraft = acceptance && digest ? { command: acceptance.command, digest } : null;
        const settled = await variantJournalLock(key, () => {
          if (JSON.stringify(journalFor(dataset).pending) !== JSON.stringify(command)) return false;
          if (!discarded) {
            // Old optional metadata should relinquish its storage before publishing a new receipt.
            try { localStorage.removeItem(acceptedDraftKey); } catch { /* Mandatory write still reports its own failure. */ }
            localStorage.setItem(acceptedKey, JSON.stringify(acceptance));
          }
          localStorage.removeItem(key);
          if (acceptedDraft) {
            // The optional fingerprint must use only space left after the accepted receipt.
            try { localStorage.setItem(acceptedDraftKey, JSON.stringify(acceptedDraft)); } catch { /* Legacy receipt recovery retains unverifiable drafts. */ }
          }
          return true;
        });
        if (settled && discarded && dataset === active.current) {
          setFailure({ dataset, message: "Pending variant save discarded. Preview a new edit to continue." });
        }
      } finally {
        window.dispatchEvent(new window.Event(journalChanged));
      }
    } catch (error) {
      if (error.code === "variant_dataset_changed") {
        if (dataset === active.current) retryContext();
      }
      // Another tab's identical attempt may still commit after this response.
      // Only an addressed receipt can settle shared durable intent.
      const { saved, pending } = journalFor(dataset);
      if (!matchesVariantReceipt(saved, payload)
          && (!command || JSON.stringify(pending) === JSON.stringify(command))) {
        if (dataset === active.current) setFailure({ dataset, message: error.message });
        if (command && !discard && error.code === "opening_answer_withheld") {
          return { status: "withheld", message: error.message };
        }
        if (command && !discard && error.code === "stale_gap") return { status: "stale" };
      }
    } finally {
      sending.current.delete(dataset);
      setSavingDatasets(previous => { const next = new Set(previous); next.delete(dataset); return next; });
    }
  }

  function readPending(profile, address) {
    if (profile !== active.current) return null;
    const pending = journalFor(profile).pending;
    return sameAddress(pending?.draft.address, address) ? pending : null;
  }

  function readAccepted(profile, address) {
    if (profile !== active.current) return null;
    const { saved, savedDraftDigest, pending } = journalFor(profile);
    return !pending && sameAddress(saved?.address, address) ? { ...saved, draftDigest: savedDraftDigest } : null;
  }

  const dataset = journal?.dataset;
  const pending = journal?.pending ?? null;
  const notice = failure?.dataset === dataset ? failure?.message : (!pending && journal?.saved ? savedNotice : null);
  return { dataset, pending, readPending, readAccepted, receipt: journal?.saved, saving: savingDatasets.has(dataset), notice, save,
    discard: payload => save(payload, true), contextError, retryContext };
}

export function useVariantChoices(book, dataset) {
  const scope = book && dataset ? JSON.stringify([dataset, book.id, book.color]) : null;
  const [listing, setListing] = useState(null);
  const [generation, reload] = useState(0);
  const epoch = useRef(0);
  const current = listing?.scope === scope ? listing : null;

  useEffect(() => {
    if (!scope) return;
    return visibleRead(async signal => {
      const revision = epoch.current;
      try {
        const query = new URLSearchParams({ dataset });
        const path = "coverage/variants/" + encodeURIComponent(book.id) + "/" + book.color + "?" + query;
        const reply = await readViewWithRetry(path, signal);
        if (reply?.dataset !== dataset) {
          throw Object.assign(new Error("Coverage variants no longer match this dataset."), { code: "variant_dataset_changed" });
        }
        if (!Array.isArray(reply.variants)
            || reply.variants.some(row => typeof row?.id !== "string" || !row.id || typeof row.name !== "string")) {
          throw new Error("Coverage variants no longer match this dataset.");
        }
        if (!signal.aborted && revision === epoch.current) {
          setListing({ scope, rows: reply.variants, confirmed: true });
        }
      } catch (error) {
        if (!signal.aborted && revision === epoch.current) {
          setListing(prior => {
            const keep = prior?.scope === scope && error.code !== "variant_dataset_changed";
            return { scope, rows: keep ? prior.rows : [], confirmed: keep && prior.confirmed, error: error.message };
          });
        }
      }
    }, undefined, { refreshOnReturn: true });
  }, [scope, generation]);

  function refresh() {
    reload(value => value + 1);
  }

  function include(row) {
    epoch.current++;
    setListing(prior => ({
      scope,
      rows: [...(prior?.scope === scope ? prior.rows.filter(item => item.id !== row.id) : []), row],
      confirmed: prior?.scope === scope && prior.confirmed,
    }));
    refresh();
  }

  return { scope, rows: current?.rows ?? [], confirmed: current?.confirmed ?? false, error: current?.error, refresh, include };
}

export function VariantPicker({ book, variant, onSelect, disabled, dataset, retryContext, choices }) {
  const [name, setName] = useState("");
  const [error, setError] = useState("");
  const [busyScope, setBusyScope] = useState(null);
  const busy = busyScope === choices.scope;
  const mounted = useRef(false);
  const activeScope = useRef(null);
  useLayoutEffect(() => {
    activeScope.current = choices.scope;
    setError("");
    return () => { activeScope.current = null; };
  }, [choices.scope]);
  useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);

  async function create() {
    if (!choices.scope || choices.scope !== activeScope.current || !name.trim() || busy) return;
    const scope = choices.scope;
    setBusyScope(scope);
    setError("");
    try {
      const created = await commandAttempt("coverage/variants", {
        base: book.id, color: book.color, name, dataset,
      }, AUTHORING_ATTEMPT_MS);
      if (choices.scope !== activeScope.current) return;
      if (created?.dataset !== dataset || typeof created.id !== "string" || !created.id || typeof created.name !== "string") {
        throw new Error("Create acknowledgement was incomplete. Reload variants.");
      }
      choices.include(created);
      setName("");
      onSelect(created.id);
    } catch (error) {
      if (choices.scope !== activeScope.current) return;
      if (error.code === "variant_dataset_changed") retryContext();
      else setError(error.message);
    } finally {
      if (mounted.current) setBusyScope(current => current === scope ? null : current);
    }
  }

  const failure = error || choices.error;
  return <fieldset disabled={disabled || busy}>
    <label>Coverage version <select value={variant || ""} onChange={event => onSelect(event.target.value)}>
      <option value="">Base repertoire</option>
      {choices.rows.map(row => <option key={row.id} value={row.id}>{row.name}</option>)}
    </select></label>
    <details><summary>Try a different reply in a linked variant</summary>
    <label>New variant name <input maxLength={160} value={name} onInput={event => setName(event.target.value)} /></label>
    <button type="button" disabled={!dataset || !name.trim()} onClick={create}>Create linked variant</button></details>
    {failure && <><p role="alert">{failure}</p><button type="button" onClick={() => { setError(""); choices.refresh(); }}>Reload variants</button></>}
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

export function VariantEditor({
  override, gap, initial = "", editedPgn, onEditPgn, editedPly, onEditPly, disabled, dataset, save, saveBlocked,
  baseName, variantName, onWithheld, onStale,
}) {
  const [localPgn, setLocalPgn] = useState(initial);
  const pgn = editedPgn ?? localPgn;
  const setPgn = onEditPgn ?? setLocalPgn;
  const [localPly, setLocalPly] = useState("");
  const ply = editedPly ?? localPly;
  const setPly = onEditPly ?? setLocalPly;
  const [loadedPreview, setPreview] = useState(null);
  const [loadedComparison, setComparison] = useState(null);
  const preview = loadedPreview?.expected.dataset === dataset ? loadedPreview : null;
  const comparison = loadedComparison?.dataset === dataset ? loadedComparison : null;
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const previewRequest = useRef(null);
  const comparisonRequest = useRef(null);
  const lastDataset = useRef(dataset);
  useLayoutEffect(() => {
    const retire = () => {
      cancelPreview();
      clearComparison();
      setPreview(null);
      setError("");
    };
    const hide = () => { if (document.hidden) retire(); };
    const stop = subscribeOpeningDisclosure(retire);
    document.addEventListener("visibilitychange", hide);
    return () => {
      stop();
      document.removeEventListener("visibilitychange", hide);
      previewRequest.current?.abort();
      comparisonRequest.current?.abort();
    };
  }, []);

  const choices = override ? plyOptions(pgn, override.color) : [];
  const address = override ? { kind: "override", ...override, ply: Number(ply) } : { kind: "gap", ...gap };
  const draft = { address, pgn };
  const valid = dataset && pgn.trim() && (!override || choices.some(choice => String(choice.ply) === ply));

  function clearComparison() {
    comparisonRequest.current?.abort();
    comparisonRequest.current = null;
    setComparison(null);
  }

  function cancelPreview() {
    previewRequest.current?.abort();
    previewRequest.current = null;
    setBusy(false);
  }

  useLayoutEffect(() => {
    if (lastDataset.current === dataset) return;
    lastDataset.current = dataset;
    cancelPreview();
    clearComparison();
    setPreview(null);
    setError("");
  }, [dataset]);

  async function readPreview() {
    if (!valid) return;
    clearComparison();
    previewRequest.current?.abort();
    const controller = new AbortController();
    previewRequest.current = controller;
    setBusy(true);
    setPreview(null);
    setError("");
    try {
      const result = await disposableAttempt("coverage/variants/preview", { ...draft, dataset }, controller.signal, 3000);
      const expected = addressedOutcome(result, draft);
      if (!expected) throw new Error("Preview was incomplete. Try again.");
      if (expected.dataset !== dataset) throw new Error("Preview belongs to another Tempo profile.");
      if (previewRequest.current === controller) setPreview({ ...result, expected });
    } catch (error) {
      if (!controller.signal.aborted) {
        if (error.code === "opening_answer_withheld") onWithheld?.(draft.address, error.message);
        else if (error.code === "stale_gap" && previewRequest.current === controller) onStale?.(draft.address);
        setError(error.message);
      }
    } finally {
      if (previewRequest.current === controller) {
        previewRequest.current = null;
        setBusy(false);
      }
    }
  }

  async function compare() {
    if (!preview?.comparison || comparisonRequest.current) return;
    const { command, dataset } = preview.expected;
    const controller = new AbortController();
    comparisonRequest.current = controller;
    setComparison({ pending: true, dataset });
    try {
      const result = await disposableAttempt("coverage/variants/compare", { draft, command, dataset }, controller.signal, 7000);
      if (comparisonRequest.current !== controller) return;
      if (result?.command !== command || result.dataset !== dataset) {
        throw new Error("Comparison no longer matches this preview. Try Preview again.");
      }
      setComparison(result);
    } catch (error) {
      if (!controller.signal.aborted) {
        if (error.code === "opening_answer_withheld") {
          setPreview(null);
          onWithheld?.(draft.address, error.message);
        } else if (error.code === "stale_gap" && comparisonRequest.current === controller && onStale) {
          setPreview(null);
          onStale(draft.address);
        }
        setComparison({ error: error.message, dataset });
      }
    } finally {
      if (comparisonRequest.current === controller) comparisonRequest.current = null;
    }
  }

  function change(action) {
    cancelPreview();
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
    <PgnPicker label="Upload variant PGN" scope={dataset} disabled={disabled || busy} onChoose={text => change(() => setPgn(text))}>
    <label>{override ? "PGN with the alternate move" : "Continue this PGN"} <textarea value={pgn}
      onInput={event => change(() => setPgn(event.target.value))} /></label>
    </PgnPicker>
    {override && <label>First move to replace <select value={ply} onChange={event => change(() => setPly(event.target.value))}>
      <option value="">Select your alternate move</option>
      {choices.map(choice => <option key={choice.ply} value={choice.ply}>{choice.label}</option>)}
    </select></label>}
    <button type="button" disabled={!valid} onClick={readPreview}>Preview</button>
    {preview?.moves && <p>{baseName} plays {preview.moves[0]}. {selectedName} plays {preview.moves[1]}.</p>}
    {preview?.shared_reentry === true && <p>Tempo saves this line up to where it rejoins the base repertoire, then uses the shared continuation.</p>}
    {preview?.comparison && <button type="button" disabled={comparison?.pending} onClick={compare}>Compare with Stockfish</button>}
    {comparison?.pending && <p role="status">Comparing with Stockfish…</p>}
    {comparison?.error && <p role="status">{comparison.error}</p>}
    {preview && <button type="button" disabled={saveBlocked || dataset !== preview.expected.dataset} onClick={() => {
      const intent = { draft, command: preview.command, expected: preview.expected };
      clearComparison();
      setPreview(null);
      save(intent);
    }}>
      Save to {destination}{preview.destination === "base" ? " · shared by its variants" : ""}
    </button>}
    {engine && (engine.status === "evaluated"
      ? <TempoDataTable label="Stockfish variant lines" rows={engine.lines}
        rowKey={line => line.first_move} maxRows={Math.max(1, engine.lines.length)}
        columnOrder={["move", "score", "variation"]}
        columns={{
          move: { label: "Move", rowHeader: true, render: line => comparison.notation[line.first_move] ?? line.first_move },
          score: { label: "Score", render: line => evaluation(line.score) },
          variation: { label: "Variation", render: line => line.variation.join(" ") },
        }} />
      : <p role="status">{engine.status === "busy" ? "Stockfish is busy." : "Stockfish is unavailable."}</p>)}
    {error && <p role="alert">{error}</p>}
  </fieldset>;
}

export function VariantReplacements({ address, disabled, dataset, save, saveBlocked, onWithheld }) {
  const [listing, setListing] = useState(null);
  const [confirmation, setConfirmation] = useState(null);
  const [error, setError] = useState("");
  const [listError, setListError] = useState("");
  const [generation, refresh] = useState(0);
  const [busy, setBusy] = useState(false);
  const request = useRef(null);
  const scope = JSON.stringify([dataset, address.base, address.color, address.variant]);
  const rows = listing?.scope === scope ? listing.rows : [];
  const preview = confirmation?.scope === scope ? confirmation : null;

  const prior = useRef(null);
  function clearView() {
    prior.current = null;
    request.current?.abort();
    request.current = null;
    setListing(null);
    setConfirmation(null);
    setBusy(false);
    setError("");
    setListError("");
  }

  useLayoutEffect(() => {
    clearView();
    if (!dataset) return;
    const stop = visibleRead(async signal => {
      try {
        const query = new URLSearchParams({ dataset });
        const result = await readView("coverage/variants/" + encodeURIComponent(address.variant) + "?" + query, signal);
        if (result?.dataset !== dataset || !Array.isArray(result.replacements)
            || result.replacements.some(row => typeof row?.position !== "string" || !row.position || typeof row.movement !== "string"
              || !/^[a-h][1-8][a-h][1-8][nbrq]?$/.test(row.alternate ?? ""))) {
          throw new Error("Saved replacement moves no longer match this dataset.");
        }
        if (signal.aborted) return;
        const withheld = result.withheld === true;
        const rows = result.replacements;
        const signature = JSON.stringify([withheld, rows]);
        if (signature !== prior.current) {
          clearView();
          prior.current = signature;
          if (withheld) onWithheld?.(address, "Some replacement moves are hidden during your active Study exercise.");
          setListing({ scope, rows, withheld });
        }
      } catch (error) {
        if (!signal.aborted) {
          clearView();
          setListError(error.message);
        }
      }
    }, 5000, { clearOnDisclosure: clearView });
    return () => {
      stop();
      request.current?.abort();
      request.current = null;
    };
  }, [scope, generation]);

  async function previewRemoval(row) {
    if (!dataset || listing?.scope !== scope || !rows.includes(row)) return;
    const controller = new AbortController();
    request.current?.abort();
    request.current = controller;
    setBusy(true);
    setError("");
    setConfirmation(null);
    try {
      const draft = {
        address: { kind: "remove", ...address, dataset, position: row.position, alternate: row.alternate },
        pgn: "",
      };
      const result = await disposableAttempt("coverage/variants/preview", { ...draft, dataset }, controller.signal, 3000);
      const expected = addressedOutcome(result, draft);
      if (!expected || expected.dataset !== dataset || !Number.isSafeInteger(result.removes) || result.removes < 0) {
        throw new Error("Removal preview no longer matches this replacement. Try again.");
      }
      if (request.current === controller) {
        setConfirmation({ scope, draft, command: result.command, removes: result.removes, expected, movement: row.movement });
      }
    } catch (error) {
      if (controller.signal.aborted) return;
      if (["stale_gap", "variant_dataset_changed", "opening_answer_withheld"].includes(error.code)) {
        clearView();
        setListError(error.message);
        if (error.code === "opening_answer_withheld") onWithheld?.(address, error.message);
      } else {
        setError(error.message);
      }
    } finally {
      if (request.current === controller) {
        request.current = null;
        setBusy(false);
      }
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
    {listing?.scope === scope && listing.withheld && <p role="status">Some replacement moves are hidden during your active Study exercise.</p>}
    {rows.length > 0 && <TempoDataTable label="Saved replacement moves" rows={rows}
      rowKey={row => row.position} maxRows={Math.max(1, rows.length)} columnOrder={["move", "action"]}
      columns={{
        move: { label: "Move", rowHeader: true, render: row => notation(row.route, row.ply) || row.movement },
        action: { label: "Action", render: row =>
          <button type="button" onClick={() => previewRemoval(row)}>Review removal</button> },
      }} />}
    {preview && <>
      <p>Remove {preview.movement} and {preview.removes} saved variant {preview.removes === 1 ? "line" : "lines"}?</p>
      <button type="button" onClick={() => setConfirmation(null)}>Cancel</button>
      <button type="button" disabled={saveBlocked || dataset !== preview.expected.dataset} onClick={() => save({ draft: preview.draft, command: preview.command, expected: preview.expected })}>Confirm removal</button>
    </>}
    {error && <p role="alert">{error}</p>}
    {listError && <><p role="alert">{listError}</p>
      <button type="button" onClick={() => refresh(value => value + 1)}>Retry saved replacement moves</button>
    </>}
  </fieldset>;
}
