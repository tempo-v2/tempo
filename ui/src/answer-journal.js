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

async function journal(stores, mode, operation, signal) {
  try {
    const db = await openJournal();
    try {
      if (signal?.aborted) throw new DOMException("Recovery canceled.", "AbortError");
      return await new Promise((resolve, reject) => {
        const transaction = db.transaction(stores, mode);
        const cancel = () => { try { transaction.abort(); } catch {} };
        signal?.addEventListener("abort", cancel, { once: true });
        const cleanup = () => signal?.removeEventListener("abort", cancel);
        transaction.onabort = () => { cleanup(); reject(signal?.aborted ? new DOMException("Recovery canceled.", "AbortError") : transaction.error); };
        // Resolve on commit. A request success alone does not mean it is durable.
        let request;
        transaction.oncomplete = () => { cleanup(); resolve(request?.result); };
        request = operation(transaction);
      });
    } finally {
      db.close();
    }
  } catch (cause) {
    if (signal?.aborted && cause?.name === "AbortError") throw cause;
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

export function answerKey(intent) {
  const { dataset, attempt, played } = answerPayload(intent);
  return [dataset, attempt, played ?? "reveal"];
}

export class SavedStudyDecision extends Error {
  constructor() {
    super("A command for this Study decision is already saved. Retry to recover it.");
  }
}

// Decide inside the same transaction that saves the command. Another tab may
// have journaled a different move after this tab read the issued board.
export function admitStudyDecision(store, prefix, key, admit) {
  const match = store.getAllKeys(journalRange(prefix), 1);
  match.onsuccess = () => {
    const [existing] = match.result;
    if (!existing) {
      admit();
    } else if (indexedDB.cmp(existing, key) === 0) {
      const retained = store.get(existing);
      retained.onsuccess = () => admit(retained.result);
    }
  };
}

export async function saveAnswer(intent) {
  const key = answerKey(intent);
  let saved;
  await journal(["pending"], "readwrite", tx => {
    const store = tx.objectStore("pending");
    admitStudyDecision(store, key.slice(0, 2), key, retained => {
      if (!retained) store.put(intent, key);
      saved = retained ?? intent;
    });
  });
  if (!saved) throw new SavedStudyDecision();
  return saved;
}

export function hasPendingAnswer(intent) {
  return journal(["pending"], "readonly", tx => tx.objectStore("pending").getKey(answerKey(intent)))
    .then(key => key !== undefined);
}

export function resolveAnswer(intent) {
  const key = answerKey(intent);
  return journal(["pending"], "readwrite", (tx) => tx.objectStore("pending").delete(key));
}

function journalRange(prefix, after) {
  return IDBKeyRange.bound(after ?? prefix, [...prefix, []], Boolean(after), true);
}

export function nextSavedAnswer(dataset, after, attempt) {
  const prefix = attempt === undefined ? [dataset] : [dataset, attempt];
  return journal(["pending"], "readonly", tx => tx.objectStore("pending").getAll(
    journalRange(prefix, after && answerKey(after)), 1
  )).then(([intent]) => intent);
}

export async function importPredecessorAnswer(dataset, attempt, signal) {
  const raw = localStorage.getItem(predecessorKey);
  if (!raw) return false;
  // Read only. An older tab could write a new scalar while this transaction runs.
  let previous;
  try { previous = JSON.parse(raw); }
  catch (error) {
    if (attempt === undefined) throw error;
    return false;
  }
  if (previous?.dataset !== dataset || (attempt !== undefined && previous.attempt !== attempt)) return false;
  const intent = answerIntent(previous);
  const key = answerKey(intent);
  let inspected = false;
  await journal(["pending", "metadata"], "readwrite", (tx) => {
    const metadata = tx.objectStore("metadata");
    const previous = metadata.get(predecessorKey);
    previous.onsuccess = () => {
      if (previous.result === raw) return;
      inspected = true;
      const store = tx.objectStore("pending");
      admitStudyDecision(store, key.slice(0, 2), key, retained => {
        if (!retained) store.put(intent, key);
        metadata.put(raw, predecessorKey);
      });
    };
  }, signal);
  return inspected;
}

// Retained immutable commands share the same store across releases.
// Older command kinds can be looked up for receipt settlement, never newly saved.
const openingPrefix = "opening-line-v1";
const openingNextPrefix = "opening-line-next-v1";
const openingSettledPrefix = "opening-line-settled-v1";

// Study retains closed runs and allocates increasing run IDs within a dataset.
const compareOpeningLeaves = (a, b) => a.run - b.run || a.revision - b.revision;

export function openingKey(intent) {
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
  const prefix = key.slice(0, 4);
  let status;
  let saved = entry;
  await journal(["metadata"], "readwrite", tx => {
    const store = tx.objectStore("metadata");
    const save = () => admitStudyDecision(store, prefix, key, retained => {
      if (!retained) store.put(entry, key);
      saved = retained ?? entry;
      status = "pending";
    });
    if (intent.action.kind !== "leave") {
      save();
      return;
    }
    const settled = store.get([openingSettledPrefix, intent.dataset]);
    const handoff = store.get([openingNextPrefix, intent.dataset]);
    handoff.onsuccess = () => {
      if (settled.result && compareOpeningLeaves(intent, settled.result) <= 0) {
        status = "settled";
        return;
      }
      const order = handoff.result ? compareOpeningLeaves(intent, handoff.result) : 1;
      if (order <= 0) {
        status = order === 0 ? "handoff" : "settled";
        return;
      }
      save();
    };
  });
  if (!status) throw new SavedStudyDecision();
  return { status, saved };
}

export function hasPendingOpeningAction(intent) {
  return journal(["metadata"], "readonly", tx => tx.objectStore("metadata").getKey(openingKey(intent)))
    .then(key => key !== undefined);
}

export function resolveOpeningAction(intent) {
  return journal(["metadata"], "readwrite", tx => tx.objectStore("metadata").delete(openingKey(intent)));
}

export function nextOpeningAction(dataset, after, decision) {
  const prefix = decision
    ? [openingPrefix, dataset, decision.run, decision.revision]
    : [openingPrefix, dataset];
  return journal(["metadata"], "readonly", tx => tx.objectStore("metadata").getAll(
    journalRange(prefix, after && openingKey(after.intent)), 1
  )).then(([entry]) => entry);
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

export function savedOpeningLeave(dataset) {
  return journal(["metadata"], "readonly", tx =>
    tx.objectStore("metadata").get([openingNextPrefix, dataset]));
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

export const cardActionScope = command => {
  if (command.action.kind === "mark") return "mark";
  if (command.action.kind === "open_authoring") return "editor-disclosure";
  return ["bury", "edit"].includes(command.action.kind) ? "study" : "manage";
};
const cardActionKey = (dataset, scope) => ["card-action", scope, dataset];

export function pendingCardAction(dataset, scope = "study") {
  return journal(["metadata"], "readonly", tx => tx.objectStore("metadata").get(cardActionKey(dataset, scope)));
}

export async function saveCardAction(command) {
  let admitted = false;
  await journal(["metadata"], "readwrite", tx => {
    const metadata = tx.objectStore("metadata");
    const key = cardActionKey(command.dataset, cardActionScope(command));
    const read = metadata.get(key);
    read.onsuccess = () => {
      if (read.result && read.result.request !== command.request) return;
      admitted = true;
      if (!read.result) metadata.put(command, key);
    };
  });
  if (!admitted) throw new SavedStudyDecision();
}

export function acknowledgeCardAction(command) {
  return journal(["metadata"], "readwrite", tx => {
    const metadata = tx.objectStore("metadata");
    const key = cardActionKey(command.dataset, cardActionScope(command));
    const read = metadata.get(key);
    read.onsuccess = () => {
      if (read.result?.request === command.request) metadata.delete(key);
    };
  });
}
