const databaseName = "tempo-study-answer-journal";
const predecessorKey = "tempo.pending-answer.v2";

function openJournal() {
  return new Promise((resolve, reject) => {
    const request = indexedDB.open(databaseName, 1);
    request.onupgradeneeded = () => {
      request.result.createObjectStore("pending");
      request.result.createObjectStore("metadata");
    };
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
  });
}

async function journal(stores, mode, operation) {
  try {
    const db = await openJournal();
    try {
      return await new Promise((resolve, reject) => {
        const transaction = db.transaction(stores, mode);
        transaction.onabort = () => reject(transaction.error);
        // Resolve on commit. A request success alone does not mean it is durable.
        let request;
        transaction.oncomplete = () => resolve(request?.result);
        request = operation(transaction);
      });
    } finally {
      db.close();
    }
  } catch (cause) {
    throw new Error("Study could not access its saved Answers. Retry.", { cause });
  }
}

export const isMove = value => typeof value === "string" && /^[a-h][1-8][a-h][1-8][nbrq]?$/.test(value);

export function answerIntent({ dataset, attempt, played }) {
  if (typeof dataset !== "string" || !dataset || !Number.isSafeInteger(attempt) ||
      attempt <= 0 || !(played === null || isMove(played))) {
    throw new Error("The saved Answer is invalid.");
  }
  return {
    version: 1,
    dataset,
    attempt,
    action: played === null ? { kind: "reveal" } : { kind: "play", move: played },
  };
}

export function answerPayload(intent) {
  if (intent?.version !== 1 || !["reveal", "play"].includes(intent.action?.kind)) {
    throw new Error("The saved Answer has an unsupported format.");
  }
  const played = intent.action.kind === "reveal" ? null : intent.action.move;
  answerIntent({ ...intent, played });
  return { dataset: intent.dataset, attempt: intent.attempt, played };
}

function identity(intent) {
  const { dataset, attempt, played } = answerPayload(intent);
  return [dataset, attempt, played ?? "reveal"];
}

export function saveAnswer(intent) {
  const key = identity(intent);
  return journal(["pending"], "readwrite", (tx) => tx.objectStore("pending").put(intent, key));
}

export function resolveAnswer(intent) {
  const key = identity(intent);
  return journal(["pending"], "readwrite", (tx) => tx.objectStore("pending").delete(key));
}

export function nextSavedAnswer(after) {
  return journal(["pending"], "readonly", (tx) =>
    tx.objectStore("pending").getAll(after ? IDBKeyRange.lowerBound(identity(after), true) : null, 1)
  ).then(([intent]) => intent);
}

export async function importPredecessorAnswer() {
  const raw = localStorage.getItem(predecessorKey);
  if (!raw) return;
  // Read only. An older tab could write a new scalar while this transaction runs.
  const intent = answerIntent(JSON.parse(raw));
  const key = identity(intent);
  await journal(["pending", "metadata"], "readwrite", (tx) => {
    const metadata = tx.objectStore("metadata");
    const previous = metadata.get(predecessorKey);
    previous.onsuccess = () => {
      if (previous.result === raw) return;
      tx.objectStore("pending").put(intent, key);
      metadata.put(raw, predecessorKey);
    };
  });
}

// Retained immutable commands share the same store across releases.
// Older command kinds can be looked up for receipt settlement, never newly saved.
const openingPrefix = "opening-line-v1";
const openingNextPrefix = "opening-line-next-v1";
const openingSettledPrefix = "opening-line-settled-v1";

// Study retains closed runs and allocates increasing run IDs within a dataset.
const compareOpeningLeaves = (a, b) => a.run - b.run || a.revision - b.revision;

function openingKey(intent) {
  const { dataset, run, revision, action } = intent;
  if (typeof dataset !== "string" || !dataset || !Number.isSafeInteger(run) || run < 1 ||
      !Number.isSafeInteger(revision) || revision < 0 ||
      typeof action?.kind !== "string" || !/^[a-z_]{1,32}$/.test(action.kind) ||
      (action.kind === "play" && !isMove(action.movement))) {
    throw new Error("The saved opening move is invalid.");
  }
  return [openingPrefix, dataset, run, revision, action.kind, action.movement ?? ""];
}

export async function saveOpeningAction(entry) {
  const { intent } = entry;
  const key = openingKey(intent);
  if (!["play", "reveal", "advance", "replay", "leave"].includes(intent.action.kind)) {
    throw new Error("The opening command is unsupported.");
  }
  if (intent.action.kind !== "leave") {
    await journal(["metadata"], "readwrite", tx => tx.objectStore("metadata").put(entry, key));
    return "pending";
  }
  let status = "settled";
  await journal(["metadata"], "readwrite", tx => {
    const store = tx.objectStore("metadata");
    const settled = store.get([openingSettledPrefix, intent.dataset]);
    const handoff = store.get([openingNextPrefix, intent.dataset]);
    handoff.onsuccess = () => {
      if (settled.result && compareOpeningLeaves(intent, settled.result) <= 0) return;
      const order = handoff.result ? compareOpeningLeaves(intent, handoff.result) : 1;
      if (order <= 0) {
        if (order === 0) status = "handoff";
        return;
      }
      store.put(entry, key);
      status = "pending";
    };
  });
  return status;
}

export function hasPendingOpeningAction(intent) {
  return journal(["metadata"], "readonly", tx => tx.objectStore("metadata").getKey(openingKey(intent)))
    .then(key => key !== undefined);
}

export function resolveOpeningAction(intent) {
  return journal(["metadata"], "readwrite", tx => tx.objectStore("metadata").delete(openingKey(intent)));
}

export function nextOpeningAction(after) {
  const lower = after ? openingKey(after.intent) : [openingPrefix];
  return journal(["metadata"], "readonly", tx => tx.objectStore("metadata").getAll(
    IDBKeyRange.bound(lower, [openingPrefix, []], Boolean(after), true), 1
  )).then(([intent]) => intent);
}

export async function hasPendingOpeningLeave(intent) {
  const key = openingKey(intent);
  let pending = false;
  await journal(["metadata"], "readwrite", tx => {
    const store = tx.objectStore("metadata");
    const settled = store.get([openingSettledPrefix, intent.dataset]);
    const envelope = store.getKey(key);
    envelope.onsuccess = () => {
      if (envelope.result === undefined) return;
      if (settled.result && compareOpeningLeaves(intent, settled.result) <= 0) store.delete(key);
      else pending = true;
    };
  });
  return pending;
}

export async function acknowledgeOpeningLeave(intent) {
  const pending = openingKey(intent);
  const { dataset, run, revision } = intent;
  const key = [openingNextPrefix, dataset];
  let hasHandoff = false;
  await journal(["metadata"], "readwrite", tx => {
    const store = tx.objectStore("metadata");
    const envelope = store.getKey(pending);
    const settled = store.get([openingSettledPrefix, dataset]);
    const previous = store.get(key);
    previous.onsuccess = () => {
      if (settled.result && compareOpeningLeaves(intent, settled.result) <= 0) {
        if (envelope.result !== undefined) store.delete(pending);
        return;
      }
      const saved = previous.result;
      hasHandoff = Boolean(saved && compareOpeningLeaves(intent, saved) === 0);
      // A delayed receipt cannot reopen a handoff after its envelope is gone.
      if (envelope.result === undefined) return;
      // Commit the accepted handoff and remove the Leave envelope together.
      if (!saved || compareOpeningLeaves(intent, saved) > 0) {
        store.put({ dataset, run, revision }, key);
        hasHandoff = true;
      }
      store.delete(pending);
    };
  });
  return hasHandoff;
}

export function savedOpeningLeave() {
  return journal(["metadata"], "readonly", tx => tx.objectStore("metadata").getAll(
    IDBKeyRange.bound([openingNextPrefix], [openingNextPrefix, []], false, true), 1
  )).then(([leave]) => leave);
}

export async function hasOpeningLeave(leave) {
  let pending = false;
  await journal(["metadata"], "readonly", tx => {
    const store = tx.objectStore("metadata");
    const settled = store.get([openingSettledPrefix, leave.dataset]);
    const handoff = store.get([openingNextPrefix, leave.dataset]);
    handoff.onsuccess = () => {
      const saved = handoff.result;
      pending = Boolean(saved && compareOpeningLeaves(leave, saved) === 0 &&
        (!settled.result || compareOpeningLeaves(leave, settled.result) > 0));
    };
  });
  return pending;
}

export function resolveOpeningLeave(leave) {
  const { dataset, run, revision } = leave;
  const key = [openingNextPrefix, dataset];
  return journal(["metadata"], "readwrite", tx => {
    const store = tx.objectStore("metadata");
    const settledKey = [openingSettledPrefix, dataset];
    const settled = store.get(settledKey);
    const previous = store.get(key);
    previous.onsuccess = () => {
      const saved = previous.result;
      if (!saved || compareOpeningLeaves(leave, saved) !== 0) return;
      if (!settled.result || compareOpeningLeaves(leave, settled.result) > 0) {
        store.put({ dataset, run, revision }, settledKey);
      }
      store.delete(key);
    };
  });
}
