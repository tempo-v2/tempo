import { useCallback, useEffect, useEffectEvent, useLayoutEffect, useRef, useSyncExternalStore } from "react";
import { commandAttempt, readView, visibleRead } from "./api.js";
import { readOpeningJournal, retryOpeningCleanup, settleOpeningJournal, useOpeningJournal } from "./opening_journal.js";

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
const activeTrimDeliveries = new Map();

// Browse can remount while a saved line edit is still being delivered. A
// verified trim receipt invalidates the addressed dataset regardless of which
// preview originally issued it. Other journal changes carry no success claim.
export function subscribeTrimSettlement(listener) {
  const settled = event => {
    if (event.detail?.kind === "trim_settled") listener(event.detail);
  };
  const external = event => {
    // A peer may have accepted, rejected or replaced an exact trim. Storage
    // cannot distinguish these outcomes, but the previous authorized page can
    // no longer be trusted. Never claim a receipt from journal removal alone.
    if (typeof event.key !== "string" || !event.key.startsWith(journalEvent + ":") ||
        (event.storageArea && event.storageArea !== localStorage) || !event.oldValue || event.oldValue === event.newValue) return;
    const dataset = event.key.slice(journalEvent.length + 1);
    try {
      const prior = JSON.parse(event.oldValue);
      if (isTrim(prior?.command) && validLineEdit(prior, dataset)) listener({ dataset });
    } catch { /* An unreadable journal does not establish a trim scope. */ }
  };
  window.addEventListener(journalEvent, settled);
  window.addEventListener("storage", external);
  return () => {
    window.removeEventListener(journalEvent, settled);
    window.removeEventListener("storage", external);
  };
}

const isTrim = command => ["trim_route", "trim_branch"].includes(command?.kind);
function announceTrimSettlement(entry, message, accepted = false) {
  if (!isTrim(entry.command)) return;
  window.dispatchEvent(new window.CustomEvent(journalEvent, { detail: {
    kind: "trim_settled", dataset: entry.command.dataset, message, accepted, command: entry.command,
  } }));
}
export const validRepertoireScope = scope => typeof scope?.id === "string" && Boolean(scope.id.trim()) &&
  ["white", "black"].includes(scope.color);

function validLineEdit(entry, dataset) {
  const command = entry?.command;
  if (command?.kind === "trim_branch") {
    return typeof entry.name === "string" && command.dataset === dataset &&
      validRepertoireScope({ id: command.repertoire, color: command.color }) &&
      Number.isSafeInteger(command.revision) && command.revision >= 0 &&
      /^[a-f0-9-]{36}$/.test(command.request) && /^[a-f0-9]{64}$/.test(command.preview) &&
      Array.isArray(command.moves) && command.moves.length > 0 && command.moves.length <= 1024 &&
      command.moves.every(move => /^[a-h][1-8][a-h][1-8][qrbn]?$/.test(move));
  }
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
  if (command.kind === "trim_route" && (!validRepertoireScope(entry.expectedRepertoire) ||
    (entry.expectedArchived !== undefined && typeof entry.expectedArchived !== "boolean") ||
    (Array.isArray(command.moves) && command.moves.length === 0 && entry.expectedArchived === false))) return false;
  return (command.kind === undefined || command.kind === "edit_route" || command.kind === "trim_route") && Array.isArray(command.moves) &&
    (command.kind === "trim_route" || command.moves.length > 0) && command.moves.length <= 1024 && command.moves.every(move => typeof move === "string");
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

export function entryPending(entry, current = readLineEdit(entry)) {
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
  return command.kind === "trim_branch" || command.kind === "replace_reply" || command.kind === "remove_reply";
}

function savedReceipt({ command, expectedRepertoire, expectedArchived }, result) {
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
    case "trim_branch":
      return result.kind === "branch_trimmed" && hasScope && scope.id === command.repertoire &&
        scope.color === command.color && result.revision > command.revision;
    case "trim_route":
      return result.kind === "route_trimmed" && hasScope && result.requeued === 0 &&
        result.revision > command.revision &&
        // Older retained trims did not store whether a nonempty prefix contains a learner move.
        (command.moves.length > 0 || result.archived === true) &&
        (expectedArchived === undefined || result.archived === expectedArchived) &&
        (result.archived === true ? result.id === command.line_id :
          result.archived === false && changedLine) && expectedRepertoire?.id === scope.id && expectedRepertoire?.color === scope.color;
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
  const trim = isTrim(command);
  const serialized = JSON.stringify(entry);
  let admission;
  if (trim) {
    admission = activeTrimDeliveries.get(command.dataset);
    if (admission && admission.serialized !== serialized) throw new Error("Return to saved lines to retry the previous save.");
    if (!admission) {
      admission = { serialized, callers: 0, delivery: null };
      activeTrimDeliveries.set(command.dataset, admission);
    }
    admission.callers++;
  }
  try {
    // Journal admission is not delivery. Every caller waiting for the lock
    // must preserve its own liveness and intent until a POST actually starts.
    if (admission?.delivery) return await admission.delivery;
    const known = await editJournal(entry, ({ key, current, serialized, announce }) => {
      // A peer may have dispatched (and even settled) while this caller was
      // waiting. Join that delivery without resurrecting its journal bytes.
      if (admission?.delivery) return null;
      if (current && current !== serialized) throw new Error("Return to saved lines to retry the previous save.");
      if (!current) {
        localStorage.setItem(key, serialized);
        announce();
      }
      return knownStatus(entry, serialized);
    });
    if (admission?.delivery) return await admission.delivery;
    if (originActive && !originActive()) return { kind: "retained" };
    if (known) return { kind: "pending", command: known };
    if (!trim) return await sendLineEdit(entry);
    admission.delivery = sendLineEdit(entry);
    return await admission.delivery;
  } finally {
    // Retain a dispatched promise until all callers admitted before it
    // settled have resolved, including those still waiting for the lock.
    if (admission && --admission.callers === 0) activeTrimDeliveries.delete(command.dataset);
  }
}

async function sendLineEdit(entry) {
  const { command } = entry;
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
    announceTrimSettlement(entry, `Moves deleted from ${entry.name}.`, true);
    return result;
  } catch (problem) {
    if (terminalLineEditRejection(problem)) {
      settleLineEdit(entry);
      announceTrimSettlement(entry, problem.message);
    }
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
            announceTrimSettlement(entry, `Moves deleted from ${entry.name}.`, true);
            if (mounted.current) saved(status.receipt, entry);
            else await savedDetached(entry);
          }
        } else if (status?.kind === "failed" && typeof status.code === "string" && typeof status.error === "string") {
          if (!directRejectionStatuses.has(status.code) || !status.error.trim()) return read(status.error);
          const matched = settleLineEdit(entry);
          settled = true;
          if (matched || received) announceTrimSettlement(entry, status.error);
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
