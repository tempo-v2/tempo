import { admitStudyDecision, isMove, SavedStudyDecision } from "./answer-journal.js";

function openJournal() {
  return new Promise((resolve, reject) => {
    // Leave the ordinary Answer database at version 1 for still-loaded tabs.
    const request = indexedDB.open("tempo-puzzle-command-journal", 1);
    request.onupgradeneeded = () => request.result.createObjectStore("pending");
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
  });
}

async function pending(mode, operation, signal) {
  try {
    const db = await openJournal();
    try {
      if (signal?.aborted) throw new DOMException("Recovery canceled.", "AbortError");
      return await new Promise((resolve, reject) => {
        const transaction = db.transaction("pending", mode);
        const cancel = () => { try { transaction.abort(); } catch {} };
        signal?.addEventListener("abort", cancel, { once: true });
        const cleanup = () => signal?.removeEventListener("abort", cancel);
        transaction.onabort = () => { cleanup(); reject(signal?.aborted ? new DOMException("Recovery canceled.", "AbortError") : transaction.error); };
        let request;
        transaction.oncomplete = () => { cleanup(); resolve(request?.result); };
        request = operation(transaction.objectStore("pending"), transaction);
      });
    } finally {
      db.close();
    }
  } catch (cause) {
    if (signal?.aborted && cause?.name === "AbortError") throw cause;
    throw new Error("Tempo could not access its saved puzzle commands. Retry.", { cause });
  }
}

function commandKey(scope, command) {
  const intent = command?.intent;
  if (typeof intent?.dataset === "string" && intent.dataset) {
    if (["study", "tactics", "game-puzzles"].includes(scope) && command.kind === "move" &&
        Number.isSafeInteger(intent.play) && intent.play > 0 &&
        Number.isSafeInteger(intent.step) && intent.step >= 0 &&
        (command.issuedFen === undefined || typeof command.issuedFen === "string" && command.issuedFen) &&
        (intent.played === null || isMove(intent.played))) {
      return [scope, intent.dataset, "move", intent.play, intent.step, intent.played ?? "reveal"];
    }
    if (["tactics", "game-puzzles"].includes(scope) && command.kind === "start" &&
        typeof intent.request === "string" && /^[a-f0-9-]{36}$/i.test(intent.request) &&
        typeof intent.puzzle === "string" && intent.puzzle &&
        typeof intent.revision === "string" && intent.revision && typeof intent.practice === "boolean") {
      return [scope, intent.dataset, "start", intent.request];
    }
  }
  throw new Error("The saved puzzle command is invalid.");
}

function sameStartIntent(left, right) {
  return left.puzzle === right.puzzle && left.revision === right.revision && left.practice === right.practice &&
    (left.misses_only ?? false) === (right.misses_only ?? false);
}

export async function savePuzzleCommand(scope, command, guardDecision = false, signal) {
  const key = commandKey(scope, command);
  let saved = guardDecision ? undefined : command;
  await pending("readwrite", (store, transaction) => {
    if (guardDecision) {
      admitStudyDecision(store, key.slice(0, 5), key, retained => {
        if (!retained) store.put(command, key);
        saved = retained ?? command;
      });
      return;
    }
    const prior = store.get(key);
    prior.onsuccess = () => {
      if (!prior.result) {
        store.add(command, key);
      } else if (command.kind === "start" && !sameStartIntent(prior.result.intent, command.intent)) {
        transaction.abort();
      }
      if (prior.result) saved = prior.result;
    };
  }, signal);
  if (!saved) throw new SavedStudyDecision();
  return saved;
}

export function hasPendingPuzzleCommand(scope, command) {
  return pending("readonly", store => store.getKey(commandKey(scope, command)))
    .then(key => key !== undefined);
}

export function resolvePuzzleCommand(scope, command) {
  const key = commandKey(scope, command);
  return pending("readwrite", (store) => store.delete(key));
}

export async function nextPuzzleCommand(scope, after, dataset, decision, { first, last } = {}) {
  // The array prefix limits recovery to the mounting controller's surface.
  const prefix = decision ? [scope, dataset, "move", decision.play] : dataset ? [scope, dataset] : [scope];
  if (decision?.step !== undefined) prefix.push(decision.step);
  if (after && last && indexedDB.cmp(after, last) >= 0) return null;
  const range = IDBKeyRange.bound(after ?? first ?? prefix, last ?? [...prefix, []],
    Boolean(after || !first), !last);
  const [command] = await pending("readonly", (store) => store.getAll(range, 1));
  return command ? { command, key: commandKey(scope, command) } : null;
}

export async function savedPuzzleStart({ dataset, request, revision }, scope = "tactics") {
  const key = [scope, dataset, "start", request];
  const command = await pending("readonly", store => store.get(key));
  if (command === undefined) return null;
  if (indexedDB.cmp(key, commandKey(scope, command)) !== 0 || command.intent.revision !== revision) {
    throw new Error("The saved puzzle start does not match this request. Retry.");
  }
  return { command, key };
}

export function preparePuzzleCommandImport(scope, dataset, decision, start) {
  const scalar = `tempo.lichess.v1.${scope}`;
  const previous = sessionStorage.getItem(scalar);
  if (!previous) return { inspected: false };
  let command;
  try { command = JSON.parse(previous); }
  catch (error) {
    if (!decision && !start) return { inspected: true, error };
    return { inspected: true };
  }
  if (dataset && command?.intent?.dataset !== dataset) return { inspected: true };
  if (start && (command?.kind !== "start" || command.intent.request !== start.request)) return { inspected: true };
  if (decision && (command.intent.play !== decision.play ||
      (decision.step !== undefined && command.intent.step !== decision.step))) return { inspected: true };
  let key;
  try { key = commandKey(scope, command); }
  catch (error) { return { inspected: true, error }; }
  return { inspected: true, candidate: {
    key,
    command,
    matchesMove: view => command.kind === "move" && command.intent.dataset === view.dataset &&
      command.intent.play === view.play && command.intent.step === view.step,
    save: signal => sessionStorage.getItem(scalar) === previous
      ? savePuzzleCommand(scope, command, command.kind === "move", signal) : null,
    checkDuplicate: retained => {
      if (retained && command.kind === "start" && !sameStartIntent(retained.intent, command.intent)) {
        throw new Error("Saved puzzle starts disagree for the same request. Retry.");
      }
    },
    clear: () => { if (sessionStorage.getItem(scalar) === previous) sessionStorage.removeItem(scalar); },
  } };
}

export async function importPuzzleCommand(scope, dataset, decision, signal) {
  const result = preparePuzzleCommandImport(scope, dataset, decision);
  if (result.error) throw result.error;
  const previous = result.candidate;
  if (!previous) return false;
  try { await previous.save(signal); }
  catch (error) {
    if (error instanceof SavedStudyDecision) return true;
    throw error;
  }
  previous.clear();
  return true;
}

export function pendingTacticCapture(dataset) {
  return pending("readonly", (store) => store.get(["capture", dataset]));
}

export function editableTacticCapture(dataset) {
  return pending("readonly", (store) => store.get(["capture-draft", dataset]));
}

// Older clients wrote unversioned drafts. Compare their entire saved value;
// every new write adds a revision, even for an identical rejected input.
async function changeCapture(dataset, expected, command, next) {
  const key = ["capture", dataset];
  const draftKey = ["capture-draft", dataset];
  let occupied = false;
  await pending("readwrite", store => {
    const prior = store.get(key);
    prior.onsuccess = () => {
      if (prior.result) {
        occupied = !command || prior.result.request !== command.request;
        return;
      }
      const draft = store.get(draftKey);
      draft.onsuccess = () => {
        if (JSON.stringify(draft.result ?? null) !== JSON.stringify(expected ?? null)) {
          occupied = true;
          return;
        }
        if (command) store.add(command, key);
        if (next) store.put({ ...next, revision: crypto.randomUUID() }, draftKey);
        else if (draft.result) store.delete(draftKey);
      };
    };
  });
  if (occupied) throw Object.assign(new Error("Capture changed in another tab. Reopen Capture to check the previous puzzle."), {
    code: "capture_draft_occupied",
  });
}

export function saveEditableTacticCapture(dataset, draft, expected) {
  return changeCapture(dataset, expected, null, draft);
}

export function saveTacticCapture(command, expected) {
  return changeCapture(command.dataset, expected, command, null);
}

// Start fetch while the readonly transaction still excludes other tabs'
// writers. Release the transaction without waiting for network delivery.
export async function dispatchTacticCapture(command, send) {
  let response;
  await pending("readonly", store => {
    const current = store.get(["capture", command.dataset]);
    current.onsuccess = () => {
      if (JSON.stringify(current.result) !== JSON.stringify(command)) return;
      response = send();
      response.catch(() => {});
    };
  });
  if (!response) throw Object.assign(new Error("Capture changed in another tab. Reopen Capture to check the save."), {
    code: "capture_superseded",
  });
  return response;
}

export async function resolveTacticCapture(command, draft) {
  const key = ["capture", command.dataset];
  let retained = null;
  await pending("readwrite", store => {
    const prior = store.get(key);
    prior.onsuccess = () => {
      if (JSON.stringify(prior.result) === JSON.stringify(command)) {
        store.delete(key);
        if (draft) {
          retained = { ...draft, revision: crypto.randomUUID() };
          store.put(retained, ["capture-draft", command.dataset]);
        }
      }
    };
  });
  return retained;
}
