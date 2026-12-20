import { admitStudyDecision, isMove, SavedStudyDecision } from "./answer-journal.js";

function openJournal() {
  return new Promise((resolve, reject) => {
    // Keep the existing version so retained commands in still-loaded tabs
    // remain usable. Target reservations use addressed records in this store.
    const request = indexedDB.open("tempo-puzzle-command-journal", 1);
    request.onupgradeneeded = () => request.result.createObjectStore("pending");
    request.onsuccess = () => {
      resolve(request.result);
    };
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
  return left.puzzle === right.puzzle && left.revision === right.revision && left.practice === right.practice;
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

// Reserve by the actual Start target, not a randomly generated request ID.
// Concurrent tabs serialize the lookup and insertion in one readwrite
// transaction; a retained matching intent is replayed byte-for-byte.
function gameStartTarget(command) {
  const { dataset, puzzle, revision } = command.intent;
  // Separate namespace: generic game-puzzle journal scans never see markers.
  return ["game-puzzle-start-target", dataset, puzzle, revision];
}

export async function reserveGamePuzzleStart(command) {
  const scope = "game-puzzles";
  const key = commandKey(scope, command);
  if (command.kind !== "start" || command.intent.practice !== true) {
    throw new Error("Invalid game puzzle start.");
  }
  // Session-storage predecessor data belongs to this tab. Import a matching
  // old intent first; an unreadable old value cannot safely prove independence.
  const scalar = sessionStorage.getItem(`tempo.lichess.v1.${scope}`);
  if (scalar) {
    let value;
    try { value = JSON.parse(scalar); }
    catch (error) { throw new Error("A saved puzzle start could not be identified. Retry recovery.", { cause: error }); }
    if (value?.kind !== "move") {
      if (value?.kind !== "start" || typeof value.intent?.dataset !== "string" ||
          typeof value.intent?.puzzle !== "string" || typeof value.intent?.revision !== "string" ||
          typeof value.intent?.practice !== "boolean") {
        throw new Error("A saved puzzle start could not be identified. Retry recovery.");
      }
      if (value.intent.dataset === command.intent.dataset && sameStartIntent(value.intent, command.intent)) {
        const predecessor = preparePuzzleCommandImport(scope, command.intent.dataset);
        if (predecessor.error) throw new Error("A saved puzzle start could not be identified. Retry recovery.", { cause: predecessor.error });
        if (!await predecessor.candidate.save()) throw new Error("The saved puzzle start changed. Retry recovery.");
        predecessor.candidate.clear();
      }
    }
  }
  const target = gameStartTarget(command);
  const first = [scope, command.intent.dataset, "start"];
  let saved;
  let unavailable = false;
  try {
    await pending("readwrite", (store, transaction) => {
      const deny = () => { unavailable = true; transaction.abort(); };
      const valid = (value, address) => {
        try { return value?.kind === "start" && indexedDB.cmp(commandKey(scope, value), address) === 0; }
        catch { return false; }
      };
      function searchLegacy() {
        const request = store.openCursor(IDBKeyRange.bound(first, [...first, []], true, true));
        let checked = 0;
        request.onsuccess = () => {
          const cursor = request.result;
          if (!cursor) {
            store.add(command, key);
            store.put({ request: command.intent.request }, target);
            saved = command;
            return;
          }
          if (++checked > 8 || !valid(cursor.value, cursor.primaryKey)) { deny(); return; }
          if (sameStartIntent(cursor.value.intent, command.intent)) {
            saved = cursor.value;
            store.put({ request: saved.intent.request }, target);
            return;
          }
          cursor.continue();
        };
      }
      const marker = store.get(target);
      marker.onsuccess = () => {
        if (!marker.result) { searchLegacy(); return; }
        if (typeof marker.result.request !== "string") { deny(); return; }
        const oldKey = [scope, command.intent.dataset, "start", marker.result.request];
        const prior = store.get(oldKey);
        prior.onsuccess = () => {
          if (!prior.result) { store.delete(target); searchLegacy(); return; }
          if (!valid(prior.result, oldKey) || !sameStartIntent(prior.result.intent, command.intent)) { deny(); return; }
          saved = prior.result;
        };
      };
    });
  } catch (error) {
    if (unavailable) throw new Error("Saved starts could not be safely checked. Retry recovery first.");
    throw error;
  }
  if (!saved) throw new Error("The puzzle start could not be reserved. Retry.");
  return saved;
}

export function hasPendingPuzzleCommand(scope, command) {
  return pending("readonly", store => store.getKey(commandKey(scope, command)))
    .then(key => key !== undefined);
}

export function resolvePuzzleCommand(scope, command) {
  const key = commandKey(scope, command);
  return pending("readwrite", (store) => {
    if (scope === "game-puzzles" && command.kind === "start" && command.intent.practice === true) {
      const target = gameStartTarget(command);
      const marker = store.get(target);
      marker.onsuccess = () => {
        if (marker.result?.request === command.intent.request) store.delete(target);
      };
    }
    return store.delete(key);
  });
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

export function saveEditableTacticCapture(dataset, draft) {
  return pending("readwrite", (store) => {
    const command = store.get(["capture", dataset]);
    command.onsuccess = () => {
      if (command.result) return;
      const key = ["capture-draft", dataset];
      if (draft) store.put(draft, key);
      else store.delete(key);
    };
  });
}

export function saveTacticCapture(command) {
  const key = ["capture", command.dataset];
  return pending("readwrite", (store, transaction) => {
    const prior = store.get(key);
    prior.onsuccess = () => {
      if (!prior.result) {
        store.add(command, key);
        store.delete(["capture-draft", command.dataset]);
      } else if (prior.result.request !== command.request) transaction.abort();
    };
  });
}

export function resolveTacticCapture(command, draft) {
  const key = ["capture", command.dataset];
  return pending("readwrite", (store) => {
    const prior = store.get(key);
    prior.onsuccess = () => {
      if (prior.result?.request === command.request) {
        store.delete(key);
        if (draft) store.put(draft, ["capture-draft", command.dataset]);
      }
    };
  });
}
