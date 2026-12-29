import { validateFen } from "chess.js";
import { PuzzleStart, StartBoard, gameStarts } from "./puzzle_start.jsx";
import React, { useEffect, useLayoutEffect, useRef, useState } from "react";
import { api, AUTHORING_ATTEMPT_MS, commandAttempt, fileText, readView, readViewWithRetry, visibleRead } from "./api.js";
import { ToastOutlet, useNotifications } from "./notifications.jsx";
import {
  dispatchTacticCapture, editableTacticCapture, pendingTacticCapture, resolveTacticCapture, saveEditableTacticCapture, saveTacticCapture,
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

export function TacticCapture({ onSaved, onViewSaved, onClose, solverDraft, withheld = false }) {
  const { notify } = useNotifications();
  const dialog = useRef(null);
  const lastNotifiedRequest = useRef(null);
  const editor = useRef(null);
  const optionsPanel = useRef(null);
  const fileRead = useRef(null);
  const preview = useRef(null);
  const sending = useRef(false);
  const retainedDraft = useRef(null);
  const [dataset, setDataset] = useState(null);
  const [loadError, setLoadError] = useState("");
  const [loadRetry, setLoadRetry] = useState(0);
  const [startMode, setStartMode] = useState("auto");
  const [original, setOriginal] = useState(null);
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
  const setup = setupChoice ?? detection?.options?.inferred_setup;
  const solverStart = starts.find((start) => start.setup === setup);
  const gameMoves = React.useMemo(() => {
    if (detectedFormat !== "generic_pgn" || !solverStart || !hasPgn || tooLarge || pending || original || format !== "generic_pgn") return null;
    try { return gameStarts(input); } catch { return null; }
  }, [detectedFormat, solverStart, hasPgn, tooLarge, pending, original, input, format]);
  const choosing = Boolean(gameMoves && !reading && (startMode === "choose" ||
    (startMode === "auto" && gameMoves.length > 2 && !retainedDraft.current)));
  const needsPreview = hasPgn && !pending && !solverStart;
  const settingsLocked = busy || Boolean(pending);

  useLayoutEffect(() => {
    if (withheld) return;
    const element = dialog.current;
    element.showModal();
    return () => element.close();
  }, [withheld]);

  useLayoutEffect(() => {
    if (!settingsLocked && !reading) editor.current?.focus({ preventScroll: true });
  }, [focus, settingsLocked, reading]);

  useEffect(() => visibleRead(async signal => {
    setLoadError("");
    try {
      const { dataset } = await readViewWithRetry("tactics/capture-context", signal);
      const command = await pendingTacticCapture(dataset);
      const editable = command ? null : await editableTacticCapture(dataset);
      if (signal.aborted) return;
      if (solverDraft && dataset !== solverDraft.dataset) throw new Error("Return to the original Tempo profile to save this puzzle.");
      if (solverDraft && (command || editable)) throw new Error("Finish the previous puzzle in Capture before saving another.");
      setDataset(dataset);
      const draft = command?.input ?? editable?.input ?? solverDraft;
      if (solverDraft) setStartMode("keep");
      if (draft) {
        setPending(command ?? null);
        setInput(draft.pgn ?? draft.id);
        setName(draft.name ?? "");
        setUrl(draft.puzzle_url ?? "");
        setFormatChoice(draft.format ?? null);
        setSetupChoice(draft.first_move_is_setup ?? null);
        if (editable) {
          retainedDraft.current = editable;
          setError(editable.message);
          setVerification(editable.verification);
          if (editable.verification && optionsPanel.current) optionsPanel.current.open = true;
        }
      }
    } catch (failure) {
      if (!signal.aborted) setLoadError(failure.message);
    }
  }), [loadRetry, solverDraft]);

  useEffect(() => {
    if (withheld || settingsLocked || !hasPgn || tooLarge || detection) return;
    const controller = new AbortController();
    preview.current = controller;
    const timer = setTimeout(async () => {
      try {
        const deadline = AbortSignal.timeout(10_000);
        const options = await api("tactics/import-options", { pgn: input, puzzle_url: url, include_starts: true },
          AbortSignal.any([controller.signal, deadline]), { requireJson: true });
        if (!Object.hasOwn(importFormats, options?.format) || !Array.isArray(options.starts)
            || options.starts.length < 1 || options.starts.length > 2
            || options.starts.some(start => !start || typeof start.setup !== "boolean"
              || typeof start.fen !== "string" || !validateFen(start.fen).ok
              || !["white", "black"].includes(start.solver) || (start.setup && !start.setup_san))
            || new Set(options.starts.map(start => start.setup)).size !== options.starts.length
            || !options.starts.some(start => start.setup === options.inferred_setup)) {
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
  }, [input, url, hasPgn, tooLarge, settingsLocked, previewRetry, withheld, detection]);

  useEffect(() => () => fileRead.current?.abort(), []);

  function changeInput(value) {
    setStartMode(solverDraft ? "keep" : "auto");
    setOriginal(null);
    fileRead.current?.abort();
    setReading(false);
    setInput(value);
    setSetupChoice(solverDraft ? false : null);
    setVerification(null);
    setError("");
    setSaved(null);
  }

  async function upload(event) {
    if (!event.target.files?.length) return;
    fileRead.current?.abort();
    const current = new AbortController();
    fileRead.current = current;
    setStartMode("auto"); setOriginal(null);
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
      first_move_is_setup: setupChoice, setup_default: "main_line_parity",
    };
  }

  async function dismiss() {
    if (sending.current) return;
    if (dataset && !pending && retainedDraft.current) {
      sending.current = true;
      setBusy(true);
      try {
        await saveEditableTacticCapture(dataset, input.trim() ? {
          input: draftInput(), message: error, verification,
        } : null, retainedDraft.current);
      } catch (failure) {
        if (failure.code === "capture_draft_occupied") {
          retainedDraft.current = null;
          setDataset(null);
        }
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
    if (choosing || sending.current || needsPreview || reading || !dataset || !input.trim()) return;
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
        await saveTacticCapture(command, retainedDraft.current);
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
        result = await dispatchTacticCapture(command, () => commandAttempt(endpoint, command, AUTHORING_ATTEMPT_MS)).catch(async (failure) => {
          if (failure.code !== "pgn_payload_too_large") throw failure;
          const receipt = await readView(receiptPath);
          if (receipt === null) throw failure;
          return receipt;
        });
      }
      const validDetail = result?.withheld === true ? result.puzzle === undefined : result?.puzzle?.id === result?.id;
      if (result?.request !== command.request || typeof result.id !== "string" || !result.id || !validDetail) {
        throw new Error("The save response could not be confirmed. Retry the same capture.");
      }
      const accepted = { id: result.id };
      setSaved(accepted);
      onSaved?.(accepted);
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
      retainedDraft.current = null;
      if (solverDraft) { onClose(); return; }
      setPending(null);
      setOriginal(null);
      setStartMode("auto");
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
          retainedDraft.current = await resolveTacticCapture(command, keep ? {
            input: command.input, message: failure.message, verification: failure.verification ?? null,
          } : null);
          setPending(null);
          if (!keep) setDataset(null);
          if (failure.verification) {
            setVerification(failure.verification);
            if (optionsPanel.current) optionsPanel.current.open = true;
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

  if (withheld) return null;
  return <dialog ref={dialog} className="tactic-capture" aria-labelledby="capture-title" onCancel={(event) => {
    event.preventDefault();
    void dismiss();
  }}>
    <div className="tactic-capture-heading">
      <h2 id="capture-title">Capture puzzle</h2>
      <button type="button" disabled={busy} onClick={dismiss}>Close</button>
    </div>
    <form onSubmit={save}>
      <fieldset className="puzzle-import-fields" disabled={settingsLocked || Boolean(solverDraft && !dataset)}>
        <label htmlFor="capture-paste">Puzzle PGN or Lichess puzzle ID</label>
        <textarea id="capture-paste" ref={editor} required rows={5} value={input} spellCheck={false}
          onChange={(event) => changeInput(event.target.value)} />
        <label>Upload puzzle PGN<input type="file" accept=".pgn,text/plain" onChange={upload} /></label>
        <label>Puzzle name (optional)<input type="text" value={name} maxLength={160} onChange={(event) => setName(event.target.value)} /></label>
        {hasPgn && !pending && !reading && (choosing ?
          <PuzzleStart moves={gameMoves} cancel={() => setStartMode("keep")} apply={(pgn, firstMove) => {
            changeInput(pgn);
            setOriginal({ input, formatChoice, setupChoice, firstMove });
            setFormatChoice("generic_pgn");
            setSetupChoice(false);
          }} /> : original ?
          <button type="button" onClick={() => {
            changeInput(original.input);
            setFormatChoice(original.formatChoice);
            setSetupChoice(original.setupChoice);
            setStartMode("choose");
          }}>Choose a different move or restore full game</button> :
          gameMoves && <button type="button" onClick={() => setStartMode("choose")}>Choose a later start (for example, the final mate)</button>)}
        <details ref={optionsPanel} hidden={isId || choosing}>
          <summary>Import options</summary>
          <div className="puzzle-import-fields">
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
              {(canSetup || (starts.length > 0 && setupChoice === true)) && <label>Puzzle start<select value={setupChoice === null ? "" : String(setupChoice)}
                onChange={(event) => {
                  setSetupChoice(event.target.value === "" ? null : event.target.value === "true");
                  setVerification(null);
                  setError("");
                }}>
                <option value="">Automatic</option>
                <option value="false">The solver plays the first move</option>
                <option value="true" disabled={!canSetup}>The first move sets up the puzzle</option>
              </select></label>}
            </>}
          </div>
        </details>
        {tooLarge && !pending && <p role="alert">Choose a PGN up to 1 MiB.</p>}
        {hasPgn && !tooLarge && !pending && !detection && <p role="status">Reading puzzle start…</p>}
        {hasPgn && !pending && detection?.failure && <div>
          <p role="alert">{detection.failure}</p>
          <button type="button" onClick={() => { setDetected(null); setPreviewRetry(value => value + 1); }}>Retry preview</button>
        </div>}
        {!choosing && !pending && !reading && solverStart && <>
          <StartBoard start={solverStart} />
          <p className="puzzle-start-summary" role="status">
            <strong>{solverStart.solver === "black" ? "Black to move" : "White to move"}</strong>
            {original && !setup && <span>First move to solve: {original.firstMove}</span>}
            {solverStart.setup_san && <span>The puzzle starts immediately after {solverStart.setup_san}. You will play the rest of the line.</span>}
          </p>
        </>}
        {starts.length > 0 && setup === true && !solverStart && <p role="status">No solver move follows the setup.</p>}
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
        {!choosing && <button className="primary" disabled={busy || needsPreview || reading || !dataset || !input.trim()}>
          {busy ? "Verifying puzzle…" : pending ? "Retry save" : "Save puzzle"}
        </button>}
        {saved && onViewSaved && <><button type="button" disabled={busy} onClick={() => onViewSaved(saved, "captured")}>Practise captured puzzles</button>
          <button type="button" disabled={busy} onClick={() => onViewSaved(saved)}>View in Puzzle library</button></>}
      </div>
    </form>
    <ToastOutlet surface="capture" />
  </dialog>;
}
