import { pgnBatches, moveText } from "./pgn_records.js";
const MAX_PGN_BYTES = 64 * 1024 * 1024;
// Match the Games PGN JSON ingress envelope, including escaping and identity.
const MAX_UPLOAD_BODY_BYTES = MAX_PGN_BYTES * 2 + 4096;

export function fitsGameUploadBody(command, limit = MAX_UPLOAD_BODY_BYTES) {
  const { pgn } = command;
  const envelopeBytes = new Blob([JSON.stringify({ ...command, pgn: "" })]).size;
  const pgnBytes = new Blob([pgn]).size;
  let remaining = limit - envelopeBytes - pgnBytes;
  if (remaining < 0) return false;
  if (remaining >= pgnBytes * 5) return true;

  // Inspect only JSON escape bytes. This avoids building a second copy of a
  // potentially large serialized body before the journal commits.
  for (let index = 0; index < pgn.length; index++) {
    const code = pgn.charCodeAt(index);
    if (code === 34 || code === 92 || (code >= 8 && code <= 13 && code !== 11)) {
      remaining--;
    } else if (code < 32) {
      remaining -= 5;
    }
    if (remaining < 0) return false;
  }
  return true;
}

function openJournal() {
  return new Promise((resolve, reject) => {
    const request = indexedDB.open("tempo-game-upload-journal", 1);
    request.onupgradeneeded = () => request.result.createObjectStore("uploads");
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
    request.onblocked = () => reject(new Error("Upload storage unavailable."));
  });
}

async function uploadRecord(dataset, mode, update = prior => prior) {
  let db;
  try {
    db = await openJournal();
    return await new Promise((resolve, reject) => {
      const transaction = mode === "readwrite"
        ? db.transaction("uploads", mode, { durability: "strict" })
        : db.transaction("uploads", mode);
      const store = transaction.objectStore("uploads");
      let value;
      let failure;
      transaction.onabort = () => reject(failure ?? transaction.error);
      transaction.oncomplete = () => resolve(value);
      const current = store.get(dataset);
      current.onsuccess = () => {
        try {
          if (current.result !== undefined) validateUpload(current.result, dataset);
          value = update(current.result, store);
        } catch (error) {
          failure = error;
          transaction.abort();
        }
      };
    });
  } catch (cause) {
    throw new Error("Tempo could not access the saved games upload on this device.", { cause });
  } finally {
    db?.close();
  }
}

function validateUpload(command, dataset) {
  if (command?.dataset !== dataset ||
      typeof command.request !== "string" || !/^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(command.request) ||
      typeof command.username !== "string" || !/^[a-zA-Z0-9_-]{1,80}$/.test(command.username.trim()) ||
      (command.source instanceof Blob
        ? !Array.isArray(command.windows) || !Number.isSafeInteger(command.index) ||
          command.windows[command.index]?.request !== command.request
        : typeof command.pgn !== "string" || !command.pgn.trim())) {
    throw new Error("The stored games upload is invalid.");
  }
}

export function readGameUpload(dataset) {
  return uploadRecord(dataset, "readonly");
}

export function saveGameUpload(dataset, username, pgn) {
  const command = { dataset, request: crypto.randomUUID(), username, pgn };
  // A lone UTF-16 surrogate serializes to an escape that the JSON decoder
  // cannot decode as Unicode. Apply preflight only to new, unsent commands.
  if (/[\uD800-\uDFFF]/u.test(pgn)) throw new Error("Enter valid Unicode PGN text.");
  if (!fitsGameUploadBody(command)) throw new Error("The encoded PGN request is too large. Choose a smaller PGN.");
  return retainGameUpload(command);
}

export function retainGameUpload(command) {
  const { dataset } = command;
  validateUpload(command, dataset);
  return uploadRecord(dataset, "readwrite", (prior, store) => {
    if (prior) return prior;
    store.add(command, dataset);
    return command;
  });
}

export function clearGameUpload({ dataset, request }) {
  return uploadRecord(dataset, "readwrite", (prior, store) => {
    if (prior?.request === request) store.delete(dataset);
  });
}

// Store the original Blob once. A retry resumes the exact in-flight window,
// including when its response was lost before this checkpoint advanced.
export async function beginCollection(dataset, username, source, signal, progress) {
  const windows = [];
  for await (const { start, end } of pgnBatches(source, signal, progress)) {
    windows.push({ start, end, request: crypto.randomUUID() });
  }
  signal?.throwIfAborted();
  const command = { dataset, username, request: windows[0].request, source, windows, index: 0 };
  const saved = await retainGameUpload(command);
  if (saved.request !== command.request) throw new Error("A previous PGN upload is awaiting confirmation. Reload to resume it.");
  return saved;
}

export async function collectionWindow(command) {
  const { source, windows, index, dataset, username, request } = command;
  const { start, end } = windows[index];
  const slice = source.slice(start, end);
  // The archive stores moves and game tags. A single annotated game can
  // exceed a transport window, so read its move text incrementally.
  const pgn = slice.size > 4194304 ? await moveText(slice) : await slice.text();
  return { dataset, username, request, pgn };
}

export function advanceCollection(command) {
  const { dataset, request, index } = command;
  return uploadRecord(dataset, "readwrite", (prior, store) => {
    if (!prior || prior.request !== request || prior.index !== index) throw new Error("Reload the current upload to resume.");
    const next = prior.windows[index + 1];
    if (!next) { store.delete(dataset); return null; }
    const updated = { ...prior, request: next.request, index: index + 1 };
    store.put(updated, dataset);
    return updated;
  });
}
