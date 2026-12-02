import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Chess } from "chess.js";
import { api, readView, visibleRead } from "./api.js";
import { ChessBoard, position } from "./board.jsx";
import { useDesktopBoard } from "./exercise_layout.jsx";
import { moveCue } from "./sounds.js";
import { readOpeningJournal, retryOpeningCleanup, settleOpeningJournal, useOpeningJournal } from "./opening_journal.js";

function moveLabels(game) {
  return game.history({ verbose: true }).map((move, index) => {
    const number = move.before.split(" ")[5];
    if (move.color === "w") return number + ". " + move.san;
    return (index === 0 ? number + "... " : "") + move.san;
  });
}

function notation(game) {
  return moveLabels(game).join(" ");
}

function parseMoves(fen, text) {
  const game = new Chess(fen || undefined);
  const tokens = text.replace(/(?:^|\s)\d+\.(?:\.\.)?/g, " ").trim().split(/\s+/).filter(Boolean);
  if (tokens.length > 1024) return { game, error: "A line can contain up to 1,024 half-moves." };
  for (const token of tokens) {
    try { game.move(token, { strict: true }); }
    catch { return { game, error: "Check the move “" + token + "”." }; }
  }
  return { game, error: "" };
}

const rejectedEdits = new Set([
  "invalid_opening_edit", "stale_opening_edit", "opening_edit_over_budget", "opening_reply_conflict",
]);
const journalEvent = "tempo-line-edit";
const journalKey = dataset => journalEvent + ":" + dataset;

function validLineEdit(entry, dataset) {
  const command = entry?.command;
  return typeof entry?.name === "string" && command?.dataset === dataset &&
    typeof command.line_id === "string" && command.line_id.length > 0 &&
    Number.isSafeInteger(command.revision) && command.revision >= 0 &&
    Array.isArray(command.moves) && command.moves.length > 0 && command.moves.length <= 1024 &&
    command.moves.every(move => typeof move === "string");
}

export function usePendingLineEdit(dataset) {
  const valid = useCallback(entry => validLineEdit(entry, dataset), [dataset]);
  return useOpeningJournal(dataset ? journalKey(dataset) : null, journalEvent, valid);
}

export function checkLineEditRecovery() {
  window.dispatchEvent(new Event(journalEvent));
}

export function retryLineEditCleanup(dataset) {
  return retryOpeningCleanup(journalKey(dataset), journalEvent);
}

export async function deliverLineEdit(entry) {
  const { command } = entry;
  const key = journalKey(command.dataset);
  const serialized = JSON.stringify(entry);
  await navigator.locks.request(key, () => {
    const existing = localStorage.getItem(key);
    if (existing !== null && existing !== serialized) throw new Error("Return to saved lines to retry the previous save.");
    localStorage.setItem(key, serialized);
    checkLineEditRecovery();
  });
  try {
    const result = await api("openings/edit", command, undefined, { requireJson: true });
    if (!result?.id || !Number.isSafeInteger(result.revision)) throw new Error("Save confirmation was incomplete. Retry this save.");
    settleOpeningJournal(key, journalEvent, serialized);
    return result;
  } catch (problem) {
    if (rejectedEdits.has(problem.code)) settleOpeningJournal(key, journalEvent, serialized);
    throw problem;
  }
}

export function EditOpening({ line, initialPly = null, saveLabel = "Save changes", sounds, onCancel, onReload, onSaved }) {
  const desktop = useDesktopBoard();
  const [promotionTarget, setPromotionTarget] = useState(null);
  const previous = useMemo(() => moveLabels(position(line.route)), [line]);
  const original = previous.join(" ");
  const [cursor, setCursor] = useState(initialPly);
  const [text, setText] = useState(original);
  const [uncertain, setUncertain] = useState(false);
  const [saving, setSaving] = useState(false);
  const [stale, setStale] = useState(false);
  const [failure, setFailure] = useState("");
  const editRecovery = usePendingLineEdit(line.dataset);
  const recoveryUnavailable = editRecovery.kind === "unavailable";
  const cleanupBlockingSave = ["cleanup", "settling"].includes(editRecovery.kind);
  const { game, error } = useMemo(() => parseMoves(line.route.fen, text), [line, text]);
  const moves = game.history({ verbose: true }).map(move => move.lan);
  const ply = Math.min(cursor ?? moves.length, moves.length);
  const board = cursor === null ? game : position({ fen: line.route.fen, moves }, ply);
  const invalidPrefix = line.route.moves.slice(0, line.start_at).some((move, i) => move !== moves[i]);
  const issue = error || (invalidPrefix ? "Keep the moves leading to this line’s starting position." : "");
  const changed = JSON.stringify(moves) !== JSON.stringify(line.route.moves);
  const difference = moves.findIndex((move, index) => line.route.moves[index] !== move);
  const firstChanged = difference < 0 ? moves.length : difference;
  function comparison(labels) {
    return <>{labels.slice(0, firstChanged).join(" ")}{" "}
      <mark>{labels.slice(firstChanged).join(" ")}</mark></>;
  }
  function change(value) { setCursor(null); setText(value); setFailure(""); }
  async function save() {
    setSaving(true);
    setFailure("");
    try {
      const result = await deliverLineEdit({ name: line.name,
        command: { dataset: line.dataset, line_id: line.id, revision: line.revision, moves } });
      onSaved({ ...line, ...result, route: { ...line.route, moves } });
    } catch (problem) {
      const current = readOpeningJournal(journalKey(line.dataset), entry => validLineEdit(entry, line.dataset));
      setUncertain(current.kind === "pending");
      setFailure(problem.message);
      if (problem.code === "stale_opening_edit") setStale(true);
    }
    finally { setSaving(false); }
  }
  const positionControls = <>
    {!issue && <label>Board position<select value={ply} disabled={saving || uncertain}
      onChange={event => setCursor(Number(event.target.value))}>
      {line.start_at === 0 && <option value={0}>Starting position</option>}
      {game.history({ verbose: true }).map((move, index) => index + 1 >= line.start_at &&
        <option value={index + 1} key={index}>After {move.before.split(" ")[5]}{move.color === "w" ? ". " : "... "}{move.san}</option>)}
    </select></label>}
    {ply < moves.length && <p>Playing a move here replaces the remaining moves in this line.</p>}
  </>;
  return <section aria-label="Edit repertoire line"><h1>Edit line</h1>{!desktop && <h2>{line.name}</h2>}
    <div className="split"><div>
      <ChessBoard game={board} orientation={line.color} identity={line.id} promotionTarget={promotionTarget}
        legal={issue || saving || uncertain ? [] : board.moves({ verbose: true }).map(move => move.lan)}
        onRejectedMove={() => sounds.play("illegal")}
        onMove={uci => {
          const next = position({ fen: line.route.fen, moves: [...moves.slice(0, ply), uci] });
          sounds.play(moveCue(next.history({ verbose: true }).at(-1), next));
          change(notation(next));
        }} />
    </div><div tabIndex={desktop ? 0 : undefined} role="region" aria-label="Line details">
      {desktop && <h2>{line.name}</h2>}
      <div ref={setPromotionTarget} />
      {positionControls}
      <label>Line moves<textarea value={text} disabled={saving || uncertain} maxLength={16384}
        onChange={event => change(event.target.value)} /></label>
      <p>Edit the notation, or choose a board position and play a move. The board follows the notation.</p>
      <button disabled={saving || uncertain || !!issue || moves.length <= line.start_at}
        onClick={() => change(notation(position({ fen: line.route.fen, moves: moves.slice(0, -1) })))}>
        Remove final move</button>
      <p>Saving changes only this line. Other saved lines keep their moves.</p>
      {changed && !issue && <dl><dt>Previously saved</dt><dd>{comparison(previous)}</dd>
        <dt>After this edit</dt><dd>{comparison(moveLabels(game))}</dd></dl>}
      {(issue || failure) && <p role="alert" className="error">{issue || failure}</p>}
      {recoveryUnavailable && <p role="alert" className="error">Saved line edit recovery is unavailable.{" "}
        <button type="button" onClick={checkLineEditRecovery}>Check line edit recovery again</button></p>}
      {editRecovery.kind === "cleanup" && <p role="alert" className="error">Could not clear the saved line edit recovery entry.{" "}
        <button type="button" onClick={() => retryLineEditCleanup(line.dataset)}>Retry line edit cleanup</button></p>}
      <div className="controls"><button className="primary" disabled={saving || stale || recoveryUnavailable ||
        cleanupBlockingSave || !!issue || !changed || moves.length <= line.start_at}
        onClick={save}>{saving ? "Saving…" : uncertain ? "Retry save" : saveLabel}</button>
        <button disabled={saving} onClick={stale || uncertain ? onReload : onCancel}>{stale || uncertain ? "Return to saved lines" : "Cancel"}</button></div>
    </div></div></section>;
}

export function StudyOpeningEditor({ target, sounds, onCancel, onSaved, onPendingSave }) {
  const [state, setState] = useState(null);
  const [load, setLoad] = useState(0);
  const mounted = useRef(false);
  useLayoutEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);
  useEffect(() => visibleRead(async signal => {
    const qs = new URLSearchParams({ dataset: target.dataset, card: target.card });
    try {
      const line = await readView("openings/edit?" + qs, signal);
      if (!signal.aborted) setState(line);
    } catch (error) {
      if (!signal.aborted) setState({ kind: "failed", message: error.message });
    }
  }), [target, load]);
  if (state?.kind === "editable") return <EditOpening line={state} initialPly={state.ply} saveLabel="Save and return to Study"
    sounds={sounds} onCancel={onCancel} onReload={onPendingSave}
    onSaved={line => {
      // Delivery settles the journal even if the editor that started it has closed.
      if (mounted.current) onSaved(line);
    }} />;
  const message = !state ? "Loading the saved line…"
    : state.kind === "shared" ? "This move is shared by multiple saved lines. Changing it here would leave those lines in conflict."
    : state.kind === "failed" ? state.message : "The saved line for this move is unavailable.";
  return <section aria-label="Edit repertoire line"><h1>Edit line</h1>
    <p role={state ? "alert" : "status"}>{message}</p>
    {state?.kind === "failed" && <button onClick={() => { setState(null); setLoad(load + 1); }}>Retry</button>}
    <button onClick={onCancel}>Back to Study</button>
  </section>;
}
