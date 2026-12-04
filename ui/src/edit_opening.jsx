import { authorizeCardEditor } from "./study_card_actions.js";
import React, { useCallback, useEffect, useEffectEvent, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { Chess } from "chess.js";
import { api, readView, readViewWithRetry, visibleRead } from "./api.js";
import { ChessBoard, position } from "./board.jsx";
import { useDesktopBoard } from "./exercise_layout.jsx";
import { moveCue } from "./sounds.js";
import { LineMoveReview } from "./line_move_review.jsx";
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

function parseMoves(line, text, focus) {
  const game = new Chess(line.route.fen || undefined);
  const draft = { game, text };
  // Keep original character offsets while scanning past move numbers.
  const tokens = [...text.replace(/(?:^|\s)\d+\.(?:\.\.)?/g, number => " ".repeat(number.length)).matchAll(/\S+/g)];
  let firstChange;
  for (const [ply, match] of tokens.entries()) {
    if (ply === 1024) return { ...draft, error: "A line can contain up to 1,024 half-moves." };
    const [token] = match;
    let move;
    try { move = game.move(token, { strict: true }); }
    catch { return { ...draft, error: "Check the move “" + token + "”." }; }
    const savedMove = line.route.moves[ply];
    if (move.lan !== savedMove && firstChange === undefined) {
      if (focus !== null && ply < focus) return { ...draft, error: "Keep the moves leading to this position." };
      if (ply >= line.start_at && savedMove && move.color === line.color[0]) {
        const end = match.index + token.length;
        return { ...draft, text: text.slice(end).trim() ? text.slice(0, end) : text,
          replacement: { ply, movement: move.lan, san: move.san } };
      }
      firstChange = ply;
    }
    if (ply === focus) break;
  }
  return draft;
}

const directRejectionStatuses = new Map([
  ["invalid_opening_edit", [400, 409]], ["opening_edit_over_budget", [413, 409]],
  ["stale_opening_edit", [409]], ["opening_reply_conflict", [409]], ["superseded_opening_edit", [409]],
  ["opening_edit_expired", [409]], ["opening_edit_failed", [409]],
]);
export const terminalLineEditRejection = problem =>
  Boolean(directRejectionStatuses.get(problem?.code)?.includes(problem?.status) && problem.serverMessage?.trim());
const journalEvent = "tempo-line-edit";
const journalKey = dataset => journalEvent + ":" + dataset;
const statusKey = dataset => "tempo-line-edit-status:" + dataset;
const validRepertoireScope = scope => typeof scope?.id === "string" && Boolean(scope.id.trim()) &&
  ["white", "black"].includes(scope.color);

function validLineEdit(entry, dataset) {
  const command = entry?.command;
  if (command?.kind === "remove_reply") {
    return typeof entry.name === "string" && command.dataset === dataset &&
      /^[a-f0-9]{64}$/.test(command.card) && /^[a-f0-9]{64}$/.test(command.preview) &&
      /^[a-f0-9-]{36}$/.test(command.request);
  }
  if (typeof entry?.name !== "string" || command?.dataset !== dataset ||
      typeof command.line_id !== "string" || !command.line_id ||
      !Number.isSafeInteger(command.revision) || command.revision < 0) return false;
  if (command.kind === "replace_reply") {
    return Number.isSafeInteger(command.ply) && command.ply >= 0 && command.ply < 1024 &&
      typeof command.movement === "string" && /^[a-h][1-8][a-h][1-8][qrbn]?$/.test(command.movement) &&
      typeof command.request === "string" && /^[a-f0-9-]{36}$/.test(command.request) &&
      (entry.expectedRepertoire === undefined || validRepertoireScope(entry.expectedRepertoire));
  }
  return (command.kind === undefined || command.kind === "edit_route") && Array.isArray(command.moves) &&
    command.moves.length > 0 && command.moves.length <= 1024 && command.moves.every(move => typeof move === "string");
}

function watchPending(refresh) {
  window.addEventListener("storage", refresh);
  window.addEventListener(journalEvent, refresh);
  return () => {
    window.removeEventListener("storage", refresh);
    window.removeEventListener(journalEvent, refresh);
  };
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

function knownStatus(entry, serialized = JSON.stringify(entry)) {
  if (!entry || !stagedLineEdit(entry.command)) return null;
  try {
    const record = JSON.parse(localStorage.getItem(statusKey(entry.command.dataset)));
    return record?.entry === serialized && typeof record.command === "string" && /^[a-f0-9]{64}$/.test(record.command)
      ? record.command : null;
  } catch {
    return null;
  }
}

function editJournal(entry, update) {
  const dataset = entry.command.dataset;
  const key = journalKey(dataset);
  const serialized = JSON.stringify(entry);
  return navigator.locks.request(key, () => update({ key, status: statusKey(dataset), serialized,
    current: localStorage.getItem(key), announce: checkLineEditRecovery }));
}

function readLineEdit(entry) {
  const { dataset } = entry.command;
  return readOpeningJournal(journalKey(dataset), value => validLineEdit(value, dataset));
}

function entryPending(entry, current = readLineEdit(entry)) {
  return current.kind === "pending" && JSON.stringify(current.entry) === JSON.stringify(entry);
}

function settleLineEdit(entry) {
  const current = readLineEdit(entry);
  const matched = entryPending(entry, current);
  if (!matched && current.kind !== "unavailable") return false;
  const { dataset } = entry.command;
  settleOpeningJournal(journalKey(dataset), journalEvent, JSON.stringify(entry),
    () => localStorage.removeItem(statusKey(dataset)));
  return true;
}

function clearLineEditStatus(entry, command) {
  return editJournal(entry, ({ status, current, serialized, announce }) => {
    if (current !== serialized || knownStatus(entry, serialized) !== command) return false;
    localStorage.removeItem(status);
    announce();
    return true;
  });
}

function stagedLineEdit(command) {
  return command.kind === "replace_reply" || command.kind === "remove_reply";
}

function savedReceipt({ command, expectedRepertoire }, result) {
  if (!Number.isSafeInteger(result?.revision) || result.revision < 0) return false;
  const scope = result.repertoire;
  const hasScope = validRepertoireScope(scope);
  const changedLine = typeof result.id === "string" && Boolean(result.id.trim()) && result.id !== command.line_id;
  switch (command.kind) {
    case "remove_reply": return result.kind === "removed" && hasScope;
    case "replace_reply":
      return result.kind === undefined && changedLine && hasScope && [0, 1].includes(result.requeued)
        && result.revision === command.revision + 1 && (expectedRepertoire === undefined ||
          (expectedRepertoire?.id === scope.id && expectedRepertoire?.color === scope.color));
    case "edit_route":
      return result.kind === "route_edited" && changedLine && hasScope && result.requeued === 0
        && result.revision > command.revision;
    case undefined:
      // Untagged requests can replay either retained predecessor receipt shape.
      return result.kind === undefined && scope === undefined && changedLine && result.revision > command.revision
        && (result.requeued === undefined || (Number.isSafeInteger(result.requeued) && result.requeued >= 0));
    default: return false;
  }
}

export async function deliverLineEdit(entry, originActive) {
  const { command } = entry;
  const known = await editJournal(entry, ({ key, current, serialized, announce }) => {
    if (current && current !== serialized) throw new Error("Return to saved lines to retry the previous save.");
    if (!current) {
      localStorage.setItem(key, serialized);
      announce();
    }
    return knownStatus(entry, serialized);
  });
  if (originActive && !originActive()) return { kind: "retained" };
  if (known) return { kind: "pending", command: known };
  try {
    const result = await api("openings/edit", command);
    if (stagedLineEdit(command) && result?.kind === "pending" && typeof result.command === "string"
        && /^[a-f0-9]{64}$/.test(result.command)) {
      await editJournal(entry, ({ status, current, serialized, announce }) => {
        if (current !== serialized) return;
        const known = knownStatus(entry, serialized);
        if (known && known !== result.command) throw new Error("Save confirmation was incomplete. Retry this save.");
        if (!known) {
          localStorage.setItem(status, JSON.stringify({ entry: serialized, command: result.command }));
          announce();
        }
      });
      return result;
    }
    if (!savedReceipt(entry, result)) throw new Error("Save confirmation was incomplete. Retry this save.");
    settleLineEdit(entry);
    return result;
  } catch (problem) {
    if (terminalLineEditRejection(problem)) settleLineEdit(entry);
    throw problem;
  }
}

export function useLineEditStatus(entry, { onSaved, onDetachedSaved, onRejected, onRead, onMissing, command: received = null }) {
  const known = useSyncExternalStore(watchPending, () => knownStatus(entry));
  const command = entry && stagedLineEdit(entry.command) ? received ?? known : null;
  const saved = useEffectEvent(onSaved);
  const savedDetached = useEffectEvent(entry => onDetachedSaved?.(entry));
  const rejected = useEffectEvent(onRejected);
  const read = useEffectEvent(onRead);
  const missing = useEffectEvent(onMissing);
  const mounted = useRef(false);
  useLayoutEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);
  useEffect(() => {
    if (!entry || !command) return;
    const query = new URLSearchParams({ dataset: entry.command.dataset, command });
    let settled = false;
    return visibleRead(async signal => {
      if (settled) return;
      try {
        const status = await readView("openings/edit/status?" + query, signal);
        if (status?.kind === "pending") return read("");
        if (status?.kind === "saved" && savedReceipt(entry, status.receipt)) {
          const matched = settleLineEdit(entry);
          settled = true;
          if (matched || received) {
            if (mounted.current) saved(status.receipt, entry);
            else await savedDetached(entry);
          }
        } else if (status?.kind === "failed" && typeof status.code === "string" && typeof status.error === "string") {
          if (!directRejectionStatuses.has(status.code) || !status.error.trim()) return read(status.error);
          const matched = settleLineEdit(entry);
          settled = true;
          if (matched || received) await rejected(Object.assign(new Error(status.error), { code: status.code }), entry);
        } else if (status?.kind === "missing") {
          const matched = await clearLineEditStatus(entry, command);
          settled = true;
          if (mounted.current && (matched || received)) missing();
        } else {
          throw new Error("Save confirmation was incomplete.");
        }
      } catch (problem) {
        if (!signal.aborted) read(problem.message);
      }
    }, 1000);
  }, [entry, command, received]);
  return Boolean(command);
}

export function EditOpening({ line, initialPly = null, initialMovement, saveLabel = "Save changes",
  sounds, onCancel, onReload, onSaved, onAttempt, onTerminalRejection, onDetachedAcceptance }) {
  const desktop = useDesktopBoard();
  const [promotionTarget, setPromotionTarget] = useState(null);
  const previous = useMemo(() => moveLabels(position(line.route)), [line]);
  const [cursor, setCursor] = useState(initialMovement ? initialPly + 1 : initialPly);
  const [reviewing, setReviewing] = useState(false);
  const [draft, setDraft] = useState(() => {
    if (!initialMovement) return parseMoves(line, previous.join(" "), initialPly);
    const preview = position({ fen: line.route.fen, moves: [...line.route.moves.slice(0, initialPly), initialMovement] });
    return parseMoves(line, notation(preview), initialPly);
  });
  const [attempt, setAttempt] = useState(null);
  const [pendingCommand, setPendingCommand] = useState(null);
  const [saving, setSaving] = useState(false);
  const [stale, setStale] = useState(false);
  const [failure, setFailure] = useState("");
  const [statusError, setStatusError] = useState("");
  const editRecovery = usePendingLineEdit(line.dataset);
  const recoveryUnavailable = editRecovery.kind === "unavailable";
  const cleanupBlockingSave = ["cleanup", "settling"].includes(editRecovery.kind);
  const mounted = useRef(false);
  const activeLine = useRef(line);
  useLayoutEffect(() => { activeLine.current = line; }, [line]);
  useLayoutEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);
  const focused = initialPly !== null;
  const { game, text, error, replacement } = draft;
  const moves = game.history({ verbose: true }).map(move => move.lan);
  const ply = Math.min(cursor ?? moves.length, moves.length);
  const board = cursor === null ? game : position({ fen: line.route.fen, moves }, ply);
  const invalidPrefix = line.route.moves.slice(0, line.start_at).some((move, i) => move !== moves[i]);
  const issue = error || (invalidPrefix ? "Keep the moves leading to this line’s starting position." : "") ||
    (focused && moves.length < initialPly ? "Keep the moves leading to this position." : "");
  const changed = JSON.stringify(moves) !== JSON.stringify(line.route.moves);
  const canSave = replacement || (!focused && changed && moves.length > line.start_at);
  const difference = moves.findIndex((move, index) => line.route.moves[index] !== move);
  const firstChanged = difference < 0 ? moves.length : difference;
  const locked = Boolean(issue || saving || attempt);
  const playing = !initialMovement && !locked && (!focused || ply === initialPly) && (!replacement || ply <= replacement.ply);
  const history = game.history({ verbose: true });
  const reviewPly = !focused && !changed && !locked
    ? history.findLastIndex((move, index) => index <= ply && index >= line.start_at && move.color === line.color[0])
    : -1;
  function comparison(labels) {
    return <>{labels.slice(0, firstChanged).join(" ")}{" "}
      <mark>{labels.slice(firstChanged).join(" ")}</mark></>;
  }
  function change(value) { setReviewing(false); setCursor(null); setDraft(parseMoves(line, value, initialPly)); setFailure(""); }
  function finish(result, entry) {
    if (!mounted.current) return;
    const route = entry.command.kind === "edit_route" ? { ...line.route, moves: entry.command.moves } : undefined;
    onSaved({ ...line, ...result, route }, entry);
  }
  function reject(problem, message = problem.message) {
    setAttempt(null);
    setPendingCommand(null);
    setStatusError("");
    setFailure(message);
    if (["stale_opening_edit", "superseded_opening_edit"].includes(problem.code)) setStale(true);
  }
  async function rejectTerminal(problem, entry) {
    let message = problem.message;
    try { await onTerminalRejection?.(entry, problem.message); }
    catch (failure) { message += " " + failure.message; }
    if (mounted.current) reject(problem, message);
  }
  const awaitingStatus = useLineEditStatus(attempt, {
    command: pendingCommand, onSaved: finish, onRejected: rejectTerminal, onRead: setStatusError,
    onDetachedSaved: onDetachedAcceptance,
    onMissing: () => { setPendingCommand(null); setFailure("The save could not be found. Retry the original save."); },
  });
  async function save() {
    if (!mounted.current || saving) return;
    const basis = { dataset: line.dataset, line_id: line.id, revision: line.revision };
    const scope = { id: line.repertoire_id, color: line.color };
    const expectedRepertoire = replacement && validRepertoireScope(scope) ? scope : undefined;
    const entry = attempt ?? { name: line.name, expectedRepertoire, command: replacement ? {
      kind: "replace_reply", ...basis, ply: replacement.ply, movement: replacement.movement, request: crypto.randomUUID(),
    } : { kind: "edit_route", ...basis, moves } };
    setSaving(true);
    setFailure("");
    try {
      const originActive = () => mounted.current && activeLine.current === line;
      if (await onAttempt?.(entry, originActive) === false || !originActive()) return;
      const result = await deliverLineEdit(entry, originActive);
      if (result.kind === "retained") return;
      if (!originActive()) {
        if (result.kind !== "pending") await onDetachedAcceptance?.(entry);
        return;
      }
      if (result.kind === "pending") {
        setAttempt(entry);
        setPendingCommand(result.command);
      } else {
        finish(result, entry);
      }
    } catch (problem) {
      if (terminalLineEditRejection(problem)) {
        await rejectTerminal(problem, entry);
        return;
      }
      if (!mounted.current) return;
      if (entryPending(entry)) {
        setAttempt(entry);
        setFailure(problem.message);
      } else {
        reject(problem);
      }
    } finally {
      if (mounted.current) setSaving(false);
    }
  }
  function chooseMove(uci) {
    const next = position({ fen: line.route.fen, moves: [...moves.slice(0, ply), uci] });
    sounds.play(moveCue(next.history({ verbose: true }).at(-1), next));
    change(notation(next));
  }
  const positionControls = focused ? (!initialMovement && ply > initialPly &&
    <button disabled={locked} onClick={() => setCursor(initialPly)}>Choose another move</button>) : <>
    {!issue && <label>Board position<select value={ply} disabled={locked}
      onChange={event => { setReviewing(false); setCursor(Number(event.target.value)); }}>
      {line.start_at === 0 && <option value={0}>Starting position</option>}
      {game.history({ verbose: true }).map((move, index) => index + 1 >= line.start_at &&
        <option value={index + 1} key={index}>After {move.before.split(" ")[5]}{move.color === "w" ? ". " : "... "}{move.san}</option>)}
    </select></label>}
  </>;
  return <section aria-label="Edit repertoire line"><h1>Edit line</h1>{!desktop && <h2>{line.name}</h2>}
    <div className="split"><div>
      <ChessBoard game={board} orientation={line.color} identity={line.id} promotionTarget={promotionTarget} locked={locked}
        legal={playing ? board.moves({ verbose: true }).map(move => move.lan) : []}
        onRejectedMove={() => sounds.play("illegal")} onMove={playing ? chooseMove : undefined} />
    </div><div tabIndex={desktop ? 0 : undefined} role="region" aria-label="Line details">
      {desktop && <h2>{line.name}</h2>}
      <div ref={setPromotionTarget} />
      {positionControls}
      {reviewPly >= 0 && <button type="button" aria-expanded={reviewing} onClick={() => {
        setCursor(reviewPly);
        setReviewing(!reviewing);
      }}>{reviewing ? "Close move review" : "Review " + previous[reviewPly]}</button>}
      {reviewing && reviewPly === ply && reviewPly >= 0 &&
        <LineMoveReview key={JSON.stringify([line.dataset, reviewPly])} board={board} label={previous[reviewPly]} saved={moves[reviewPly]}
          dataset={line.dataset} repertoire={line.repertoire_id} color={line.color} onUse={chooseMove} />}
      <label>Line moves<textarea value={text} readOnly={Boolean(initialMovement)} disabled={Boolean(saving || attempt)} maxLength={16384}
        onChange={event => change(event.target.value)} /></label>
      <p>{focused ? (initialMovement ? "Confirm this reply to continue with your analysis line." : "Choose a new repertoire move on the board or edit it in the notation.")
        : "Edit the notation, or choose a board position and play a move."}</p>
      {!focused && <button disabled={locked || moves.length <= line.start_at}
        onClick={() => change(notation(position({ fen: line.route.fen, moves: moves.slice(0, -1) })))}>
        Remove final move</button>}
      {replacement && <><p>Every saved line that uses this reply will end after {replacement.san}.</p>
        <dl><dt>Saved reply</dt><dd>{previous[replacement.ply]}</dd>
          <dt>New reply</dt><dd>{moveLabels(game).at(-1)}</dd></dl></>}
      {!replacement && canSave && !issue && <dl><dt>Previously saved</dt><dd>{comparison(previous)}</dd>
        <dt>After this edit</dt><dd>{comparison(moveLabels(game))}</dd></dl>}
      {(issue || failure) && <p role="alert" className="error">{issue || failure}</p>}
      {recoveryUnavailable && <p role="alert" className="error">Saved line edit recovery is unavailable.{" "}
        <button type="button" onClick={checkLineEditRecovery}>Check line edit recovery again</button></p>}
      {editRecovery.kind === "cleanup" && <p role="alert" className="error">Could not clear the saved line edit recovery entry.{" "}
        <button type="button" onClick={() => retryLineEditCleanup(line.dataset)}>Retry line edit cleanup</button></p>}
      {awaitingStatus && <p role="status">{statusError ? "Could not check this save yet. Tempo will retry." : "Saving the repertoire…"}</p>}
      <div className="controls"><button className="primary" disabled={saving || awaitingStatus || stale ||
        recoveryUnavailable || cleanupBlockingSave || !!issue || !canSave}
        onClick={save}>{saving || awaitingStatus ? "Saving…" : attempt ? "Retry save" : saveLabel}</button>
        <button disabled={saving} onClick={stale || attempt ? onReload : onCancel}>{stale || attempt ? "Return to saved lines" : "Cancel"}</button></div>
    </div></div></section>;
}

export function StudyOpeningEditor({ target, sounds, onCancel, onSaved, onPendingSave }) {
  const [state, setState] = useState(null);
  const [load, setLoad] = useState(0);
  useEffect(() => visibleRead(async signal => {
    const qs = new URLSearchParams({ dataset: target.dataset, card: target.card,
      ...(target.version ? { version: target.version } : {}) });
    try {
      const line = await readViewWithRetry("openings/edit?" + qs, signal);
      if (!signal.aborted) setState(line);
    } catch (error) {
      if (!signal.aborted) setState({ kind: "failed", message: error.message, code: error.code, activity: error.activity, authorization: error.authorization });
    }
  }), [target, load]);
  async function unlock() {
    setState(null);
    try {
      await authorizeCardEditor(target, state);
      setLoad(load + 1);
    } catch (error) {
      setState({ kind: "failed", message: error.message, code: error.code, activity: error.activity, authorization: error.authorization });
    }
  }
  if (state?.kind === "editable") return <EditOpening line={state} initialPly={state.ply} saveLabel="Save and return to Study"
    sounds={sounds} onCancel={onCancel} onReload={onPendingSave} onSaved={onSaved} />;
  const message = !state ? "Loading the saved line…"
    : state.kind === "failed" ? state.message : "The saved line for this move is unavailable.";
  return <section aria-label="Edit repertoire line"><h1>Edit line</h1>
    <p role={state ? "alert" : "status"}>{message}</p>
    {state?.kind === "failed" && (state.code === "card_answer_hidden"
      ? <button onClick={unlock}>End exercise and open editor</button>
      : <button onClick={() => { setState(null); setLoad(load + 1); }}>Retry</button>)}
    <button onClick={onCancel}>Back to Study</button>
  </section>;
}
