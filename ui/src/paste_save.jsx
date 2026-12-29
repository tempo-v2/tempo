import React, { useLayoutEffect, useRef, useState } from "react";
import { AUTHORING_ATTEMPT_MS, commandAttempt } from "./api.js";
import { analysisBranchesPgn, MAX_PLIES } from "./analysis_pgn.js";
import { position } from "./board.jsx";
import { useNotifications } from "./notifications.jsx";
import {
  isContinuationSaveReceipt, isContinuationSaveRejection, retainContinuation,
  settleLineSave, startLineSave,
} from "./opening_continuation.js";
import { useRepertoirePages } from "./repertoire_pages.js";
import { TacticCapture } from "./tactic_capture.jsx";

// Snapshot the selected variation once. Later engine updates cannot change
// the position, solution or save request being reviewed in the dialog.
export function PasteSave({ mode, dataset, fen, moves, color, line, onClose, withheld }) {
  const [draft] = useState(() => {
    const start = position({ fen, moves });
    if (!dataset || !line?.length || line.length > MAX_PLIES || start.turn() !== color[0]) return null;
    if (mode === "card") return {
      dataset, pgn: analysisBranchesPgn(start.fen(), [line]),
      format: "generic_pgn", first_move_is_setup: false,
    };
    const route = { fen, moves: [...moves, ...line] };
    if (route.moves.length > MAX_PLIES) return null;
    return { ...route, color, dataset, start_at: moves.length, source: "game",
      continuationId: crypto.randomUUID() };
  });
  if (!draft) return <div role="alert">Choose a legal reply within the game length limit.
    <button onClick={onClose}>Back to review</button></div>;
  return mode === "card" ? <TacticCapture solverDraft={draft} withheld={withheld} onClose={onClose} />
    : <SaveReply draft={draft} withheld={withheld} onClose={onClose} />;
}

function SaveReply({ draft, onClose, withheld }) {
  const { dataset, color, continuationId, fen, moves, start_at } = draft;
  const [notation] = useState(() => position(draft).history().join(" "));
  const { notify } = useNotifications();
  const dialog = useRef(null);
  const sending = useRef(false);
  const [name, setName] = useState(() => notation.length > 160 ? "… " + notation.slice(-158).replace(/^\S* /, "") : notation);
  const [book, setBook] = useState("");
  const [pending, setPending] = useState(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const pages = useRepertoirePages(undefined, !pending && !withheld, color, dataset);
  const selected = pages.rows.find(row => row.id === book);
  useLayoutEffect(() => {
    if (withheld) return;
    const element = dialog.current;
    element.showModal();
    return () => element.close();
  }, [withheld]);

  async function save(event) {
    event.preventDefault();
    if (sending.current || !pending && (!name.trim() || !selected && book !== "new")) return;
    sending.current = true;
    setBusy(true);
    setError("");
    const command = pending ?? {
      dataset, request: crypto.randomUUID(), color, name: name.trim(), route: { fen, moves }, start_at,
      destination: selected ? { kind: "existing", repertoire_id: selected.id } : { kind: "new" },
    };
    let retained = Boolean(pending);
    let accepted = false;
    try {
      if (!pending) {
        await retainContinuation({ ...draft, name: command.name, destination: selected ?? "new", saveRequest: command });
        retained = true;
        setPending(command);
      }
      const delivery = await startLineSave(continuationId, command,
        () => commandAttempt("openings", command, AUTHORING_ATTEMPT_MS));
      if (!delivery) {
        setError("This request was settled elsewhere. Check your repertoire.");
        return;
      }
      const receipt = await delivery.response;
      if (!isContinuationSaveReceipt(receipt, command)) throw new Error("Incomplete save receipt.");
      accepted = true;
      await settleLineSave(dataset, continuationId, command.request, true);
      notify("Line saved to your repertoire.");
      onClose();
    } catch (failure) {
      if (retained && isContinuationSaveRejection(failure)) {
        try {
          await settleLineSave(dataset, continuationId, command.request, false);
          await settleLineSave(dataset, continuationId, null, true);
          setPending(null);
          retained = false;
        } catch {
          setError("Save rejected. Retry to clear the saved request.");
          return;
        }
      }
      setError(accepted ? "Line saved. Retry to clear the saved request." :
        retained ? "Save unconfirmed. Retry this save or resume in Openings." : failure.message);
    } finally {
      sending.current = false;
      setBusy(false);
    }
  }

  if (withheld) return null;
  return <dialog ref={dialog} className="tactic-capture" aria-label="Add to repertoire"
    onCancel={event => { event.preventDefault(); if (!sending.current) onClose(); }}>
    <div className="tactic-capture-heading"><h2>Add to repertoire</h2>
      <button disabled={busy} onClick={onClose}>Close</button></div>
    <form onSubmit={save}>
      <p>{notation}</p>
      <fieldset className="puzzle-import-fields" disabled={busy || Boolean(pending)}>
        <label>Repertoire<select value={book} onChange={e => setBook(e.target.value)} required>
          <option value="" disabled>Choose a repertoire</option>
          {pages.rows.map(row => <option key={row.id} value={row.id}>{row.example_line}</option>)}
          <option value="new">New repertoire</option>
        </select></label>
        {pages.error && <p role="alert">{pages.error.message}</p>}
        {(pages.more || pages.error) && <button type="button" disabled={pages.busy}
          onClick={() => pages.load(pages.error ? pages.error.append : true)}>Load repertoires</button>}
        <label>Line name<input value={name} maxLength={160} required onChange={e => setName(e.target.value)} /></label>
      </fieldset>
      {error && <p role="alert">{error}</p>}
      <button className="primary" disabled={busy || !book || !name.trim()}>
        {pending ? "Retry save" : "Save to repertoire"}</button>
    </form>
  </dialog>;
}
