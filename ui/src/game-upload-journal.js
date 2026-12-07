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
      typeof command.pgn !== "string" || !command.pgn.trim() || new Blob([command.pgn]).size > 64 * 1024 * 1024) {
    throw new Error("The stored games upload is invalid.");
  }
}

export function readGameUpload(dataset) {
  return uploadRecord(dataset, "readonly");
}

export function saveGameUpload(dataset, username, pgn) {
  const command = { dataset, request: crypto.randomUUID(), username, pgn };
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
