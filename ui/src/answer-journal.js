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

// Keep the predecessor stores and schema readable by tabs from either release.
const openingPrefix = "opening-line-v1";
const openingNextPrefix = "opening-line-next-v1";

function openingKey(intent) {
  const { dataset, run, revision, action } = intent;
  if (typeof dataset !== "string" || !dataset || !Number.isSafeInteger(run) || run < 1 ||
      !Number.isSafeInteger(revision) || revision < 0 ||
      !["play", "reveal", "advance", "replay", "leave", "repeat"].includes(action?.kind) ||
      (action.kind === "play" && !isMove(action.movement))) {
    throw new Error("The saved opening move is invalid.");
  }
  return [openingPrefix, dataset, run, revision, action.kind, action.movement ?? ""];
}

export function saveOpeningAction(entry) {
  return journal(["metadata"], "readwrite", tx => tx.objectStore("metadata").put(entry, openingKey(entry.intent)));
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

export function hasPendingOpeningAction(intent) {
  return journal(["metadata"], "readonly", tx =>
    tx.objectStore("metadata").getKey(openingKey(intent))
  ).then(key => key !== undefined);
}

export async function acknowledgeOpeningLeave(intent) {
  const pending = openingKey(intent);
  const { dataset, run, revision } = intent;
  const key = [openingNextPrefix, dataset];
  let hasHandoff;
  await journal(["metadata"], "readwrite", tx => {
    const store = tx.objectStore("metadata");
    const envelope = store.getKey(pending);
    const previous = store.get(key);
    previous.onsuccess = () => {
      const saved = previous.result;
      hasHandoff = saved?.run === run && saved.revision === revision;
      // A delayed receipt cannot reopen a handoff after its envelope is gone.
      if (envelope.result === undefined) return;
      // Commit the accepted handoff and remove the Leave envelope together.
      if (!saved || saved.run < run || (saved.run === run && saved.revision < revision)) {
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

export function hasOpeningLeave({ dataset, run, revision }) {
  return journal(["metadata"], "readonly", tx => tx.objectStore("metadata").get([openingNextPrefix, dataset]))
    .then(saved => saved?.run === run && saved.revision === revision);
}

export function resolveOpeningLeave({ dataset, run, revision }) {
  const key = [openingNextPrefix, dataset];
  return journal(["metadata"], "readwrite", tx => {
    const store = tx.objectStore("metadata");
    const previous = store.get(key);
    previous.onsuccess = () => {
      const saved = previous.result;
      if (saved?.run === run && saved.revision === revision) store.delete(key);
    };
  });
}

export function validRepeat(repeat) {
  return repeat === "None" || repeat === "Deferred" ||
    (Number.isInteger(repeat?.Placed) && repeat.Placed >= 0 && repeat.Placed <= 20);
}
