import React, { useEffect, useLayoutEffect, useRef, useState } from "react";
import { api, fileText, readView } from "./api.js";
import { ToastOutlet, useNotifications } from "./notifications.jsx";
import {
  editableTacticCapture, pendingTacticCapture, resolveTacticCapture, saveEditableTacticCapture, saveTacticCapture,
} from "./puzzle-journal.js";

const rejectedDraft = new Set([
  "capture_invalid", "capture_lookup_failed", "capture_setup_mismatch",
  "capture_inconclusive", "capture_retired", "capture_identity_conflict", "pgn_payload_too_large",
]);
const maxPgnBytes = 1024 * 1024;
const importFormats = {
  generic_pgn: "Generic PGN",
  chess_com_puzzle: "Chess.com puzzle",
  lichess_pgn: "Lichess PGN",
};

export function TacticCapture({ onSaved, onViewSaved, onClose }) {
  const { notify } = useNotifications();
  const dialog = useRef(null);
  const lastNotifiedRequest = useRef(null);
  const editor = useRef(null);
  const optionsPanel = useRef(null);
  const fileRead = useRef(null);
  const preview = useRef(null);
  const sending = useRef(false);
  const retainsDraft = useRef(false);
  const [dataset, setDataset] = useState(null);
  const [loadError, setLoadError] = useState("");
  const [loadRetry, setLoadRetry] = useState(0);
  const [input, setInput] = useState("");
  const [name, setName] = useState("");
  const [url, setUrl] = useState("");
  const [formatChoice, setFormatChoice] = useState(null);
  const [setupChoice, setSetupChoice] = useState(null);
  const [detected, setDetected] = useState(null);
  const [previewRetry, setPreviewRetry] = useState(0);
  const [pending, setPending] = useState(null);
  const [busy, setBusy] = useState(false);
  const [reading, setReading] = useState(false);
  const [error, setError] = useState("");
  const [saved, setSaved] = useState(null);
  const [verification, setVerification] = useState(null);
  const [focus, setFocus] = useState(0);

  const isId = /^[a-zA-Z0-9]{5}$/.test(input.trim());
  const detection = detected?.input === input && detected.url === url ? detected : null;
  const detectedFormat = detection?.options?.format ?? null;
  const format = formatChoice ?? detectedFormat;
  const hasPgn = !isId && Boolean(input.trim());
  const tooLarge = React.useMemo(() => hasPgn && new Blob([input]).size > maxPgnBytes, [hasPgn, input]);
  const starts = detection?.options?.starts ?? [];
  const canSetup = starts.some((start) => start.setup);
  const requiresSolverChoice = starts.length === 1 && !canSetup
    && (detectedFormat === "generic_pgn" || format === "generic_pgn");
  const showsStartChoices = requiresSolverChoice || format === "generic_pgn";
  const setup = setupChoice ?? (format === null || requiresSolverChoice ? null : format === "chess_com_puzzle");
  const solverStart = starts.find((start) => start.setup === setup);
  const needsPreview = hasPgn && !pending && !solverStart;
  const settingsLocked = busy || Boolean(pending);

  useLayoutEffect(() => {
    const element = dialog.current;
    element.showModal();
    return () => element.close();
  }, []);

  useLayoutEffect(() => {
    if (!settingsLocked && !reading) editor.current?.focus({ preventScroll: true });
  }, [focus, settingsLocked, reading]);

  useEffect(() => {
    const controller = new AbortController();
    async function load() {
      setLoadError("");
      try {
        const { dataset } = await readView("tactics/capture-context", controller.signal);
        const command = await pendingTacticCapture(dataset);
        const editable = command ? null : await editableTacticCapture(dataset);
        if (controller.signal.aborted) return;
        setDataset(dataset);
        const draft = command?.input ?? editable?.input;
        if (draft) {
          setPending(command ?? null);
          setInput(draft.pgn ?? draft.id);
          setName(draft.name ?? "");
          setUrl(draft.puzzle_url ?? "");
          setFormatChoice(draft.format ?? null);
          setSetupChoice(draft.first_move_is_setup ?? null);
          if (editable) {
            retainsDraft.current = true;
            setError(editable.message);
            setVerification(editable.verification);
            if (editable.verification) optionsPanel.current.open = true;
          }
        }
      } catch (failure) {
        if (!controller.signal.aborted) setLoadError(failure.message);
      }
    }
    void load();
    return () => controller.abort();
  }, [loadRetry]);

  useEffect(() => {
    if (settingsLocked || !hasPgn || tooLarge) return;
    const controller = new AbortController();
    preview.current = controller;
    const timer = setTimeout(async () => {
      try {
        const deadline = AbortSignal.timeout(10_000);
        const options = await api("tactics/import-options", { pgn: input, puzzle_url: url, include_starts: true },
          AbortSignal.any([controller.signal, deadline]), { requireJson: true });
        if (!Object.hasOwn(importFormats, options?.format) || !Array.isArray(options.starts)
            || options.starts.length < 1 || options.starts.length > 2
            || options.starts.some(start => !start || typeof start.setup !== "boolean" || !start.fen
              || !["white", "black"].includes(start.solver) || (start.setup && !start.setup_san))
            || new Set(options.starts.map(start => start.setup)).size !== options.starts.length) {
          throw new Error("The puzzle start could not be previewed.");
        }
        setDetected({ input, url, options });
      } catch (failure) {
        if (!controller.signal.aborted) setDetected({ input, url, failure: failure.name === "TimeoutError"
          ? "Puzzle start preview timed out. Try again." : failure.message });
      }
    }, 200);
    return () => {
      clearTimeout(timer);
      controller.abort();
      if (preview.current === controller) preview.current = null;
    };
  }, [input, url, hasPgn, tooLarge, settingsLocked, previewRetry]);

  useEffect(() => () => fileRead.current?.abort(), []);

  function changeInput(value) {
    fileRead.current?.abort();
    setReading(false);
    setInput(value);
    setSetupChoice(null);
    setVerification(null);
    setError("");
    setSaved(null);
  }

  async function upload(event) {
    if (!event.target.files?.length) return;
    fileRead.current?.abort();
    const current = new AbortController();
    fileRead.current = current;
    setReading(true);
    setVerification(null);
    setError("");
    setSaved(null);
    const read = fileText(event, (value) => {
      setInput(value);
      setSetupChoice(null);
    }, setError, current.signal, 1);
    event.target.value = "";
    try { await read; }
    finally {
      if (!current.signal.aborted) {
        fileRead.current = null;
        setReading(false);
      }
    }
  }

  function draftInput() {
    return isId ? { id: input.trim(), name } : {
      pgn: input, name, puzzle_url: url, format: formatChoice,
      first_move_is_setup: setupChoice,
    };
  }

  async function dismiss() {
    if (sending.current) return;
    if (dataset && !pending && retainsDraft.current) {
      sending.current = true;
      setBusy(true);
      try {
        await saveEditableTacticCapture(dataset, input.trim() ? {
          input: draftInput(), message: error, verification,
        } : null);
      } catch (failure) {
        setError(failure.message);
        return;
      } finally {
        sending.current = false;
        setBusy(false);
      }
    }
    onClose();
  }

  async function save(event) {
    event.preventDefault();
    if (sending.current || needsPreview || reading || !dataset || !input.trim()) return;
    sending.current = true;
    setBusy(true);
    setVerification(null);
    setError("");
    preview.current?.abort();
    const command = pending ?? {
      dataset, request: crypto.randomUUID(),
      input: draftInput(),
    };
    try {
      if (!pending) {
        await saveTacticCapture(command);
        setPending(command);
      }
      const endpoint = command.input.id === undefined ? "tactics/capture" : "tactics/capture/lichess";
      const receiptPath = `tactics/capture-receipts/${encodeURIComponent(command.request)}?dataset=${encodeURIComponent(command.dataset)}`;
      let result = pending ? await readView(receiptPath) : null;
      if (result === null) {
        if (command.input.pgn !== undefined && new Blob([command.input.pgn]).size > maxPgnBytes) {
          const oversized = new Error("Choose a PGN up to 1 MiB.");
          oversized.code = "pgn_payload_too_large";
          throw oversized;
        }
        result = await api(endpoint, command, undefined, { requireJson: true }).catch(async (failure) => {
          if (failure.code !== "pgn_payload_too_large") throw failure;
          const receipt = await readView(receiptPath);
          if (receipt === null) throw failure;
          return receipt;
        });
      }
      if (result?.request !== command.request || !result.id || result.puzzle?.id !== result.id) {
        throw new Error("The save response could not be confirmed. Retry the same capture.");
      }
      setSaved(result.puzzle);
      onSaved(result.puzzle);
      if (lastNotifiedRequest.current !== command.request) {
        lastNotifiedRequest.current = command.request;
        notify("Puzzle saved");
      }
      try {
        await resolveTacticCapture(command);
      } catch {
        setError("Puzzle saved. Retry to clear the pending save from this browser.");
        return;
      }
      retainsDraft.current = false;
      setPending(null);
      setInput("");
      setName("");
      setUrl("");
      setFormatChoice(null);
      setSetupChoice(null);
      setDetected(null);
      setFocus((value) => value + 1);
    } catch (failure) {
      if (rejectedDraft.has(failure.code)
          || failure.code === "capture_conflict" || failure.code === "capture_dataset_changed") {
        try {
          const keep = failure.code !== "capture_dataset_changed";
          await resolveTacticCapture(command, keep ? {
            input: command.input, message: failure.message, verification: failure.verification ?? null,
          } : null);
          retainsDraft.current = keep;
          setPending(null);
          if (!keep) setDataset(null);
          if (failure.verification) {
            setVerification(failure.verification);
            optionsPanel.current.open = true;
          }
        } catch (journalFailure) {
          setError(journalFailure.message);
          return;
        }
      }
      setError(failure.code ? failure.message : "The save could not be confirmed. Retry the same draft.");
    } finally {
      sending.current = false;
      setBusy(false);
    }
  }

  return <dialog ref={dialog} className="tactic-capture" aria-labelledby="capture-title" onCancel={(event) => {
    event.preventDefault();
    void dismiss();
  }}>
    <div className="tactic-capture-heading">
      <h2 id="capture-title">Capture puzzle</h2>
      <button type="button" disabled={busy} onClick={dismiss}>Close</button>
    </div>
    <form onSubmit={save}>
      <fieldset className="puzzle-import-fields" disabled={settingsLocked}>
        <label htmlFor="capture-paste">Puzzle PGN or Lichess puzzle ID</label>
        <textarea id="capture-paste" ref={editor} required rows={5} value={input} spellCheck={false}
          onChange={(event) => changeInput(event.target.value)} />
        <label>Upload puzzle PGN<input type="file" accept=".pgn,text/plain" onChange={upload} /></label>
        <details ref={optionsPanel}>
          <summary>Import options</summary>
          <div className="puzzle-import-fields">
            <label>Puzzle name (optional)<input value={name} maxLength={160} onChange={(event) => setName(event.target.value)} /></label>
            {!isId && <>
              <label>Puzzle URL (optional)<input value={url} inputMode="url" maxLength={2048} onChange={(event) => {
                setUrl(event.target.value); setVerification(null); setError("");
              }} /></label>
              <label>Import format<select value={format ?? ""} onChange={(event) => {
                setFormatChoice(event.target.value || null); setVerification(null); setError("");
              }}>
                <option value="">Automatic</option>
                {Object.entries(importFormats).map(([value, label]) => <option key={value} value={value}>{label}</option>)}
              </select></label>
              {format && !showsStartChoices && starts.length > 0 &&
                <label className="checkbox-label"><input type="checkbox" checked={Boolean(setup)}
                  disabled={!canSetup && !setup} onChange={(event) => {
                    setSetupChoice(event.target.checked); setVerification(null); setError("");
                  }} /> First move is setup</label>}
            </>}
          </div>
        </details>
        {tooLarge && !pending && <p role="alert">Choose a PGN up to 1 MiB.</p>}
        {hasPgn && !tooLarge && !pending && !detection && <p role="status">Reading puzzle start…</p>}
        {hasPgn && !pending && detection?.failure && <div>
          <p role="alert">{detection.failure}</p>
          <button type="button" onClick={() => { setDetected(null); setPreviewRetry(value => value + 1); }}>Retry preview</button>
        </div>}
        {showsStartChoices && starts.length > 0 &&
          <fieldset className="puzzle-start">
            <legend>Where does the puzzle start?</legend>
            {(canSetup ? [false, true] : [false]).map(choice => <label key={String(choice)} className="checkbox-label">
              <input type="radio" name="puzzle-start" checked={setup === choice}
                onChange={() => { setSetupChoice(choice); setVerification(null); setError(""); }} />
              {choice ? "The first move sets up the puzzle" : "The solver plays the first move"}
            </label>)}
            {canSetup && <small>Choose setup if the PGN starts with the opponent’s move. The solver plays second.</small>}
          </fieldset>}
        {format === "generic_pgn" && !requiresSolverChoice && verification?.verdict === "inconclusive" && setupChoice === null &&
          <button type="button" onClick={() => { setSetupChoice(false); setVerification(null); setError(""); }}>
            Confirm solver moves first
          </button>}
        {solverStart && <p className="puzzle-start-summary" role="status">
          <strong>{solverStart.solver === "black" ? "Black to move" : "White to move"}</strong>
          {solverStart.setup_san && <span>The setup move was {solverStart.setup_san}.</span>}
        </p>}
        {starts.length > 0 && setup === true && !solverStart && <p role="status">No solver move follows the setup. Choose solver-first to continue.</p>}
      </fieldset>
      {loadError && <p className="error" role="alert">{loadError}{" "}
        <button type="button" onClick={() => setLoadRetry((value) => value + 1)}>Retry opening Capture</button>
      </p>}
      {error && <p className="error" role="alert">{error}</p>}
      {verification?.proposed && <div className="puzzle-import-fields">
        {verification.current && <p>Submitted start: {verification.current.solver} to play {verification.current.move_uci}</p>}
        <p>Proposed start: {verification.proposed.solver} to play {verification.proposed.move_uci}</p>
        <button type="button" disabled={settingsLocked} onClick={() => {
          setSetupChoice(verification.proposed.setup);
          setVerification(null);
          setError("");
        }}>Use proposed start</button>
      </div>}
      <div className="controls">
        <button className="primary" disabled={busy || needsPreview || reading || !dataset || !input.trim()}>
          {busy ? "Verifying puzzle…" : pending ? "Retry save" : "Save puzzle"}
        </button>
        {saved && <button type="button" disabled={busy} onClick={() => onViewSaved(saved)}>View in Puzzle library</button>}
      </div>
    </form>
    <ToastOutlet surface="capture" />
  </dialog>;
}
