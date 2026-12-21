import { mergeAnalysisBranches } from "./analysis_pgn.js";
import { authorizeCardEditor } from "./study_card_actions.js";
import { ReplacementImpact } from "./replacement_impact.jsx";
import React, { useCallback, useEffect, useEffectEvent, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { Chess } from "chess.js";
import { api, commandAttempt, readView, readViewWithRetry, visibleRead } from "./api.js";
import { play, position } from "./board.jsx";
import { useDesktopBoard } from "./exercise_layout.jsx";
import { moveCue } from "./sounds.js";
import { AnalysisWorkspace, WorkspaceBoard, WorkspaceTools, useWorkspaceAnalysis, useWorkspacePgnImport } from "./opening_workspace.jsx";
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
  ["opening_edit_expired", [409]], ["opening_edit_failed", [409]], ["opening_answer_withheld", [409]],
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
      (command.preview === undefined || /^[a-f0-9]{64}$/.test(command.preview)) &&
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
    const result = await commandAttempt("openings/edit", command);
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

function analysisContinuation(line, startAt, moves, variations = []) {
  if (!line.dataset || !line.repertoire_id || startAt < line.start_at ||
      [moves, ...variations].some(branch => branch.length <= startAt ||
        moves.slice(0, startAt).some((move, index) => branch[index] !== move))) {
    throw new Error("Return to the shared starting position before saving these branches.");
  }
  return { fen: line.route.fen, moves, variations, start_at: startAt, dataset: line.dataset,
    color: line.color, destination: { id: line.repertoire_id, color: line.color,
      example_line: line.repertoire_example ?? line.name } };
}

function analysisGameContinuation(line, startAt, moves, variations) {
  if (!Number.isSafeInteger(startAt) || startAt < 0 ||
      [moves, ...variations].some(branch => branch.length <= startAt ||
        moves.slice(0, startAt).some((move, index) => branch[index] !== move))) {
    throw new Error("Return to the shared starting position before saving these branches.");
  }
  return { fen: line.route.fen, moves, variations, start_at: startAt };
}

function importedExploration(line, source, ply) {
  if (!source) return { exploration: null, error: "" };
  try {
    const prefix = line.route.moves.slice(0, ply);
    const canonical = fen => position({ fen, moves: [] }).fen().split(" ").slice(0, 4).join(" ");
    if (!Number.isSafeInteger(ply) || ply < line.start_at || ply > line.route.moves.length ||
        source.dataset !== line.dataset || source.repertoire !== line.repertoire_id ||
        source.color !== line.color || canonical(source.fen) !== canonical(position(line.route, ply).fen())) {
      throw new Error("The comparison position no longer matches the saved line. Return to comparison and import again.");
    }
    const branches = [source.moves, ...(source.variations ?? [])].map(suffix => {
      if (!Array.isArray(suffix) || !suffix.length || prefix.length + suffix.length > 1024) {
        throw new Error("The imported comparison branch is incomplete or too long.");
      }
      const moves = [...prefix, ...suffix];
      position({ fen: line.route.fen, moves });
      return moves;
    });
    return { exploration: { base: ply, moves: branches[0], variations: branches.slice(1), imported: true }, error: "" };
  } catch (problem) {
    return { exploration: null, error: problem.message };
  }
}

export function EditOpening({ line, initialPly = null, initialMovement, saveLabel = "Save changes",
  sounds, onCancel, onReload, onSaved, onAttempt, onTerminalRejection, onDetachedAcceptance,
  cancelLabel = "Cancel", allowComparison = true, authorized = true, onAuthor, analysisDraft,
  draftRetention, witnessKey, onExternal }) {
  const desktop = useDesktopBoard();
  const previous = useMemo(() => moveLabels(position(line.route)), [line]);
  const [seed] = useState(() => importedExploration(line, analysisDraft, initialPly));
  // An unmounted gap comparison can retain local work, but only the freshly
  // read identical addressed line can hydrate it. Its authorization is never cached.
  const [retention] = useState(() => draftRetention?.current && draftRetention.current.key === witnessKey
    ? draftRetention.current : { key: witnessKey, pgn: { current: null } });
  const [cursor, setCursor] = useState(Object.hasOwn(retention, "cursor") ? retention.cursor : seed.exploration?.moves.length ?? (initialMovement ? initialPly + 1 : initialPly));
  const [exploration, setExploration] = useState(Object.hasOwn(retention, "exploration") ? retention.exploration : seed.exploration);
  const [importEpoch, setImportEpoch] = useState(retention.importEpoch ?? 0);
  const [savedView, setSavedView] = useState(retention.savedView ?? false);
  const [toolsOpen, setToolsOpen] = useState(retention.toolsOpen ?? !initialMovement);
  const [comparingEdit, setComparingEdit] = useState(false);
  const [impact, setImpact] = useState(null);
  const [checkingImpact, setCheckingImpact] = useState(false);
  const impactRead = useRef(null);
  const [draft, setDraft] = useState(() => {
    if (retention.text !== undefined) return parseMoves(line, retention.text, initialPly);
    if (!initialMovement) return parseMoves(line, previous.join(" "), initialPly);
    const preview = position({ fen: line.route.fen, moves: [...line.route.moves.slice(0, initialPly), initialMovement] });
    return parseMoves(line, notation(preview), initialPly);
  });
  const [attempt, setAttempt] = useState(null);
  const [pendingCommand, setPendingCommand] = useState(null);
  const [saving, setSaving] = useState(false);
  const [stale, setStale] = useState(false);
  const [failure, setFailure] = useState("");
  const [authorError, setAuthorError] = useState(seed.error);
  const [statusError, setStatusError] = useState("");
  useLayoutEffect(() => {
    if (!draftRetention || !witnessKey) return;
    Object.assign(retention, { cursor, exploration, importEpoch, savedView, toolsOpen, text: draft.text });
    draftRetention.current = retention;
  }, [draftRetention, witnessKey, retention, cursor, exploration, importEpoch, savedView, toolsOpen, draft.text]);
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
  const moves = useMemo(() => game.history({ verbose: true }).map(move => move.lan), [game]);
  const viewingMoves = exploration?.moves ?? (savedView || focused && !replacement ? line.route.moves : moves);
  const viewingRoute = useMemo(() => ({ fen: line.route.fen, moves: viewingMoves }), [line.route.fen, viewingMoves]);
  const history = useMemo(() => position(viewingRoute).history({ verbose: true }), [viewingRoute]);
  const ply = Math.min(cursor ?? moves.length, history.length);
  const route = useMemo(() => ({ fen: viewingRoute.fen, moves: viewingRoute.moves.slice(0, ply) }), [viewingRoute, ply]);
  const board = useMemo(() => position(route), [route]);
  const book = line.repertoire_id ? { id: line.repertoire_id, color: line.color, example_line: line.repertoire_example ?? line.name } : null;
  const analysis = useWorkspaceAnalysis({ game: board, route, book, dataset: line.dataset, active: authorized && toolsOpen && !comparingEdit });
  const invalidPrefix = line.route.moves.slice(0, line.start_at).some((move, i) => move !== moves[i]);
  const issue = error || (invalidPrefix ? "Keep the moves leading to this line’s starting position." : "") ||
    (focused && moves.length < initialPly ? "Keep the moves leading to this position." : "");
  const changed = JSON.stringify(moves) !== JSON.stringify(line.route.moves);
  const stagedEdit = focused ? Boolean(replacement) || text !== previous.join(" ") : changed;
  const canSave = replacement || (!focused && changed && moves.length > line.start_at);
  const difference = moves.findIndex((move, index) => line.route.moves[index] !== move);
  const firstChanged = difference < 0 ? moves.length : difference;
  const locked = Boolean(issue || saving || attempt || checkingImpact || stale);
  const basePly = exploration?.base ?? ply;
  const canStage = !initialMovement && !locked && basePly >= line.start_at &&
    (!focused || basePly === initialPly) && (!replacement || basePly <= replacement.ply);
  const alternative = exploration && position(viewingRoute, basePly + 1).history({ verbose: true }).at(-1);
  const savedNext = line.route.moves[ply] && line.route.moves.slice(0, ply).every((move, i) => move === route.moves[i])
    ? [line.route.moves[ply]] : [];
  const previewKey = replacement ? JSON.stringify([line.dataset, line.id, line.revision, replacement.ply, replacement.movement]) : null;
  const approvedImpact = impact?.key === previewKey ? impact : null;
  useEffect(() => {
    const hide = () => { if (document.hidden) impactRead.current?.abort(); };
    document.addEventListener("visibilitychange", hide);
    return () => {
      impactRead.current?.abort();
      document.removeEventListener("visibilitychange", hide);
    };
  }, []);
  useLayoutEffect(() => {
    if (authorized) return;
    impactRead.current?.abort();
    setImpact(null);
  }, [authorized]);
  function comparison(labels) {
    return <>{labels.slice(0, firstChanged).join(" ")}{" "}
      <mark>{labels.slice(firstChanged).join(" ")}</mark></>;
  }
  function change(value) {
    setExploration(null);
    setSavedView(false);
    setImpact(null);
    setCursor(null);
    setDraft(parseMoves(line, value, initialPly));
    setFailure("");
  }

  function editEntry() {
    const basis = { dataset: line.dataset, line_id: line.id, revision: line.revision };
    const scope = { id: line.repertoire_id, color: line.color };
    const expectedRepertoire = replacement && validRepertoireScope(scope) ? scope : undefined;
    return { name: line.name, expectedRepertoire, command: replacement ? {
      kind: "replace_reply", ...basis, ply: replacement.ply, movement: replacement.movement, request: crypto.randomUUID(),
    } : { kind: "edit_route", ...basis, moves } };
  }

  async function previewReplacement(entry = editEntry()) {
    if (!authorized || impactRead.current || document.hidden) return;
    const controller = new AbortController();
    impactRead.current = controller;
    setCheckingImpact(true);
    setFailure("");
    try {
      const { kind, ...input } = entry.command;
      const result = await api("openings/edit/preview", input,
        AbortSignal.any([controller.signal, AbortSignal.timeout(3000)]), { requireJson: true });
      if (controller.signal.aborted) return;
      if (result?.kind === "ready" && Array.isArray(result.affected) && /^[a-f0-9]{64}$/.test(result.basis ?? "")) {
        setImpact({ key: previewKey, entry: { ...entry, command: { ...entry.command, preview: result.basis } },
          affected: result.affected });
      } else if (result?.kind === "blind") {
        setImpact({ key: previewKey, withheld: true });
      } else {
        setFailure("Tempo could not confirm the affected saved lines.");
      }
    } catch (problem) {
      if (!controller.signal.aborted) reject(problem);
    } finally {
      if (impactRead.current === controller) impactRead.current = null;
      if (mounted.current) setCheckingImpact(false);
    }
  }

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
    if (!mounted.current || !authorized || document.hidden || saving) return;
    if (replacement && !attempt && !approvedImpact?.affected) {
      await previewReplacement();
      return;
    }
    const entry = attempt ?? approvedImpact?.entry ?? editEntry();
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
  function explore(uci) {
    if (history.length >= 1024 && ply >= 1024) return;
    const next = position(route);
    const move = play(next, uci);
    sounds.play(moveCue(move, next));
    const base = exploration && ply >= exploration.base ? exploration.base : ply;
    const incoming = [...route.moves, move.lan];
    const [branch, ...others] = mergeAnalysisBranches(exploration ? [exploration.moves, ...(exploration.variations ?? [])] : [], [incoming]);
    setExploration({ ...exploration, base, moves: branch, variations: others });
    setCursor(ply + 1);
  }
  function returnToLine() {
    if (exploration.imported) setImportEpoch(value => value + 1);
    setExploration(null);
    setCursor(exploration.base);
  }
  function stageImport(branch, others, base) {
    setAuthorError("");
    const [selected, ...variations] = mergeAnalysisBranches(exploration ? [exploration.moves, ...(exploration.variations ?? [])] : [], [branch, ...others]);
    setExploration({ base: Math.min(exploration?.base ?? base, base), moves: selected, variations, imported: true });
    setCursor(selected.length);
  }
  function handoff() {
    if (!authorized || document.hidden || locked || stagedEdit || !exploration || !onAuthor) return;
    try {
      onAuthor(analysisContinuation(line, exploration.base, exploration.moves, exploration.variations));
    } catch (problem) { setAuthorError(problem.message); }
  }
  function stageMove() {
    if (canStage && alternative) change(notation(position(viewingRoute, basePly + 1)));
  }
  const pgnImport = useWorkspacePgnImport({ route, color: line.color,
    retainedDraft: retention.pgn, onExternal,
    active: authorized && toolsOpen && !comparingEdit,
    scope: [line.dataset, line.repertoire_id, line.color, line.id, line.revision, importEpoch, toolsOpen],
    onImport: (branch, others) => stageImport(branch, others, ply),
    onChoose: (branch, others) => stageImport(branch, others, exploration?.imported ? exploration.base : ply) });
  return <section className="opening-line-editor" aria-label={authorized ? "Edit repertoire line" : undefined}>
    {authorized && <><h1>Edit line</h1>{!desktop && <h2>{line.name}</h2>}</>}
    <div className="split analysis-workspace opening-editor-split">{authorized && <div inert={comparingEdit || undefined}>
      <WorkspaceBoard game={board} focusTimeline orientation={line.color} learnerColor={line.color} identity={line.id} analysis={analysis}
        threatActive={!comparingEdit}
        history={history} ply={ply} seek={setCursor}
        onRejectedMove={() => sounds.play("illegal")} onMove={comparingEdit || ply >= 1024 ? undefined : explore} />
      {pgnImport}
      {exploration?.imported && <><p>{1 + exploration.variations.length} imported branches are available for repertoire authoring.</p>
        {onAuthor && <button type="button" disabled={locked || stagedEdit || comparingEdit || recoveryUnavailable || cleanupBlockingSave || Boolean(pendingCommand)}
          onClick={handoff}>Add imported branches to repertoire</button>}
        {stagedEdit && <p>Save or undo the staged line edit before adding these branches.</p>}
        </>}
      {authorError && <p role="alert">{authorError}</p>}
    </div>}<div tabIndex={authorized && desktop ? 0 : undefined} role={authorized ? "region" : undefined}
      aria-label={authorized ? "Line details" : undefined}>
      {authorized && (exploration || replacement) && <div className="controls opening-stage-actions" inert={comparingEdit || undefined}>
          {exploration && <button type="button" onClick={returnToLine}>{exploration.imported ? "Discard imported branches and return to line" : "Back to line"}</button>}
          {replacement && !exploration && <button type="button" onClick={() => {
            setSavedView(!savedView);
            setCursor(savedView ? replacement.ply + 1 : replacement.ply);
          }}>{savedView ? "View staged reply" : "View saved line"}</button>}
          {canStage && alternative && !exploration?.imported && <button className="primary" type="button" onClick={stageMove}>Use {alternative.san} in this edit</button>}
      </div>}
      {authorized && <div inert={comparingEdit || undefined}>
      {desktop && <h2>{line.name}</h2>}
      <label>Line moves<textarea value={text} readOnly={Boolean(initialMovement)} disabled={Boolean(saving || attempt)} maxLength={16384}
        onChange={event => change(event.target.value)} /></label>
      <p>{replacement ? "Preview all affected lines before replacing this reply. You can build new continuations after confirmation." :
        "Try moves on the board, then choose Use move to stage an edit. You can also edit the notation."}</p>
      {!focused && <button disabled={locked || moves.length <= line.start_at}
        onClick={() => change(notation(position({ fen: line.route.fen, moves: moves.slice(0, -1) })))}>
        Remove final move</button>}
      {replacement && <><dl><dt>Saved reply</dt><dd>{previous[replacement.ply]}</dd>
          <dt>New reply</dt><dd>{moveLabels(game).at(-1)}</dd></dl></>}
      {!replacement && canSave && !issue && <dl><dt>Previously saved</dt><dd>{comparison(previous)}</dd>
        <dt>After this edit</dt><dd>{comparison(moveLabels(game))}</dd></dl>}
      {approvedImpact?.affected && <section aria-label="Replacement preview">
        <h3>Affected saved lines</h3>
        <ReplacementImpact key={previewKey} columnOrder={["line", "after"]} sortable={false}
          impact={approvedImpact.affected.map((entry, id) => ({
            id, name: entry.name, after: entry.keep == null ? "Archive this continuation" :
              "Retain through " + (moveLabels(position(entry.route, entry.keep)).at(-1) ?? "the starting position"),
          }))} />
      </section>}
      {approvedImpact?.withheld && <p role="alert">Finish the current Study exercise, then retry the preview.</p>}
      {stale && <p role="alert">This saved line changed. Copy any unsaved notation before reopening the line.</p>}
      {(issue || failure) && <p role="alert" className="error">{issue || failure}</p>}
      {recoveryUnavailable && <p role="alert" className="error">Saved line edit recovery is unavailable.{" "}
        <button type="button" onClick={checkLineEditRecovery}>Check line edit recovery again</button></p>}
      {editRecovery.kind === "cleanup" && <p role="alert" className="error">Could not clear the saved line edit recovery entry.{" "}
        <button type="button" onClick={() => retryLineEditCleanup(line.dataset)}>Retry line edit cleanup</button></p>}
      {awaitingStatus && <p role="status">{statusError ? "Could not check this save yet. Tempo will retry." : "Saving the repertoire…"}</p>}
      <div className="controls"><button className="primary" disabled={saving || awaitingStatus || stale || comparingEdit ||
        checkingImpact || recoveryUnavailable || cleanupBlockingSave || !!issue || !canSave}
        onClick={save}>{saving || awaitingStatus ? "Saving…" : attempt ? "Retry save" :
          checkingImpact ? "Checking affected lines…" : replacement && !approvedImpact?.affected ? "Preview reply replacement" : saveLabel}</button>
        <button disabled={saving || comparingEdit} onClick={stale || attempt ? onReload : onCancel}>
          {stale || attempt ? "Return to saved lines" : cancelLabel}</button></div>
      <button type="button" aria-expanded={toolsOpen} disabled={comparingEdit}
        onClick={() => setToolsOpen(value => !value)}>{toolsOpen ? "Hide analysis" : "Show analysis"}</button>
      </div>}
      {toolsOpen && <WorkspaceTools visible={authorized} game={board} analysis={analysis}
        next={savedNext} dataset={line.dataset} book={book} practiceColor={line.color} onMove={explore}
        comparison={allowComparison} onEdited={updated => {
          if (updated.repertoire?.id === line.repertoire_id) {
            setStale(true);
            setImpact(null);
          }
        }}
        onEditing={setComparingEdit} renderEditor={(target, handlers) => renderComparisonEditor(target, { ...handlers, sounds, onAuthor })} />}
    </div></div></section>;
}

function editorAddress({ dataset, card, version }) {
  return new URLSearchParams({ dataset, card, ...(version ? { version } : {}) }).toString();
}

export function renderComparisonEditor(target, handlers) {
  return <AddressedOpeningEditor key={editorAddress(target)} target={target}
    saveLabel="Save and return to comparison" cancelLabel="Back to comparison"
    onReload={handlers.onCancel} {...handlers} allowComparison={false} />;
}

function AddressedOpeningEditor({ target, sounds, onCancel, onSaved, onReload,
  saveLabel, cancelLabel, allowComparison, authorized: parentAuthorized = true, onAuthor, analysisDraft,
  draftRetention, onExternal }) {
  const [state, setState] = useState(null);
  const [witness, setWitness] = useState(null);
  const [load, setLoad] = useState(0);
  const query = editorAddress(target);
  const dataset = target.dataset;
  useLayoutEffect(() => {
    const hide = () => { if (document.hidden) setState(null); };
    document.addEventListener("visibilitychange", hide);
    return () => document.removeEventListener("visibilitychange", hide);
  }, []);
  function failed(error) {
    setState({ kind: "failed", message: error.message, code: error.code,
      activity: error.activity, authorization: error.authorization });
  }
  useLayoutEffect(() => {
    if (!parentAuthorized) setState(null);
  }, [parentAuthorized]);
  useEffect(() => {
    if (!parentAuthorized) return;
    return visibleRead(async signal => {
      try {
        const line = await readViewWithRetry("openings/edit?" + query, signal);
        if (signal.aborted || document.hidden) return;
        if (line?.kind === "editable" && line.dataset === dataset) {
          const key = JSON.stringify([line.dataset, line.id, line.revision, line.ply, line.route]);
          setWitness(previous => previous?.key === key ? previous : { key, line });
          setState({ kind: "editable" });
        } else {
          setState({ kind: "unavailable" });
        }
      } catch (error) {
        if (!signal.aborted && !document.hidden) failed(error);
      }
    }, undefined, { refreshOnReturn: true });
  }, [query, dataset, load, parentAuthorized]);
  async function unlock() {
    setState(null);
    try {
      await authorizeCardEditor(target, state);
      setLoad(value => value + 1);
    } catch (error) {
      if (!document.hidden) failed(error);
    }
  }

  const authorized = parentAuthorized && !document.hidden && state?.kind === "editable";
  const message = !state ? "Loading the saved line…"
    : state.kind === "failed" ? state.message : "The saved line for this move is unavailable.";
  return <>
    {witness && <EditOpening key={witness.key} authorized={authorized} line={witness.line}
      initialPly={witness.line.ply} saveLabel={saveLabel} cancelLabel={cancelLabel}
      sounds={sounds} onCancel={onCancel} onReload={onReload} onSaved={onSaved} allowComparison={allowComparison} onAuthor={onAuthor} analysisDraft={analysisDraft}
      draftRetention={draftRetention} witnessKey={witness.key} onExternal={onExternal} />}
    {parentAuthorized && !authorized && <section aria-label="Edit repertoire line"><h1>Edit line</h1>
      <p role={state ? "alert" : "status"}>{message}</p>
      {state?.kind === "failed" && (state.code === "card_answer_hidden" && state.activity && state.authorization
        ? <button onClick={unlock}>End exercise and open editor</button>
        : <button onClick={() => { setState(null); setLoad(value => value + 1); }}>Retry</button>)}
      <button onClick={onCancel}>{cancelLabel}</button>
    </section>}
  </>;
}

export function StudyOpeningEditor({ target, onPendingSave, ...props }) {
  return <AddressedOpeningEditor key={editorAddress(target)} target={target} {...props} onReload={onPendingSave}
    saveLabel="Save and return to Study" cancelLabel="Back to Study" />;
}


export function AnalyzeLine({ line, playedRoute, startPly, sounds, backLabel, onBack, onEdited, authored = false, onAuthor, onAuthorComparison = onAuthor, authorized = true }) {
  const [moves, setMoves] = useState(line.route.moves);
  const [variations, setVariations] = useState([]);
  const [authorStart, setAuthorStart] = useState(null);
  const [authorError, setAuthorError] = useState("");
  const [ply, setPly] = useState(startPly);
  const [editing, setEditing] = useState(false);
  const [stale, setStale] = useState(false);
  const history = useMemo(() => position({ fen: line.route.fen, moves }).history({ verbose: true }), [line.route.fen, moves]);
  const route = useMemo(() => ({ fen: line.route.fen, moves: moves.slice(0, ply) }), [line.route.fen, moves, ply]);
  const game = useMemo(() => position(route), [route]);
  const book = line.repertoire_id ? { id: line.repertoire_id, color: line.color, example_line: line.repertoire_example ?? line.name } : null;
  const analysis = useWorkspaceAnalysis({ game, route, book, dataset: line.dataset, active: authorized && !editing });
  const next = authored && !stale && line.route.moves[ply] && route.moves.every((move, i) => move === line.route.moves[i])
    ? [line.route.moves[ply]] : [];
  function explore(uci) {
    if (ply >= 1024) return;
    const copy = position(route);
    const move = play(copy, uci);
    sounds.play(moveCue(move, copy));
    const [selected, ...others] = mergeAnalysisBranches(authorStart === null ? [] : [moves, ...variations], [[...route.moves, move.lan]]);
    setAuthorStart(previous => Math.min(previous ?? ply, ply));
    setMoves(selected);
    setVariations(others);
    setPly(ply + 1);
  }
  const effectiveStart = authorStart ?? startPly;
  function importContinuation(branch, others) {
    const [selected, ...alternatives] = mergeAnalysisBranches(authorStart === null ? [] : [moves, ...variations], [branch, ...others]);
    setAuthorStart(previous => Math.min(previous ?? ply, ply));
    setMoves(selected); setVariations(alternatives); setPly(selected.length);
  }
  const pgnImport = useWorkspacePgnImport({ route, color: line.color, active: authorized && !editing,
    scope: [line.dataset, line.repertoire_id, line.color, line.id, line.revision],
    onImport: importContinuation, onChoose: importContinuation });
  return <section aria-label={authorized ? "Opening analysis" : undefined}>
    {authorized && <><h1>Analyze position</h1>
    {stale && <p role="status">The saved line changed. This board still shows the line you opened.</p>}
    <div className="controls" inert={editing || undefined}>
      <button type="button" onClick={onBack}>{backLabel}</button>
      <button type="button" disabled={moves === line.route.moves} onClick={() => {
        setMoves(line.route.moves);
        setVariations([]);
        setAuthorStart(null);
        setPly(startPly);
      }}>Back to original line</button>
    </div></>}
    <AnalysisWorkspace board={authorized && <div inert={editing || undefined}>
        <WorkspaceBoard game={game} focusTimeline orientation={line.color} learnerColor={line.color} identity={line.id} history={history} ply={ply} seek={setPly}
          threatActive={!editing}
          onMove={ply < 1024 ? explore : undefined} onRejectedMove={() => sounds.play("illegal")} analysis={analysis} />
        {pgnImport}
        {onAuthor && moves.length > effectiveStart && <button type="button" disabled={stale || editing} onClick={() => {
          if (document.hidden) return;
          try { onAuthor(authored ? analysisContinuation(line, effectiveStart, moves, variations) : analysisGameContinuation(line, effectiveStart, moves, variations)); }
          catch (problem) { setAuthorError(problem.message); }
        }}>Add analysis line to repertoire</button>}
        {authorError && <p role="alert">{authorError}</p>}
      </div>} tools={<WorkspaceTools visible={authorized} game={game} analysis={analysis} book={book} practiceColor={line.color} dataset={line.dataset}
        next={next} onMove={explore}
        playedMove={playedRoute && playedRoute.fen === route.fen && route.moves.every((move, index) => move === playedRoute.moves[index])
          ? playedRoute.moves[ply] : undefined}
        onEditing={setEditing} onEdited={updated => {
          if (authored && updated.repertoire?.id === line.repertoire_id) setStale(true);
          onEdited?.(updated);
        }}
        renderEditor={(target, handlers) => renderComparisonEditor(target, { ...handlers, sounds, onAuthor: onAuthorComparison })} />} />
  </section>;
}
