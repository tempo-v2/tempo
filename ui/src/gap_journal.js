export const predecessor = "tempo-lean-gap-draft-v1";
export const storageFor = dataset => predecessor + ":" + encodeURIComponent(dataset);
export function stored(key) {
  try { return JSON.parse(localStorage.getItem(key)); } catch { return null; }
}
export const journalChanged = predecessor + ".changed";
export const acknowledgementKey = (storage, kind) => storage + (kind === "save" ? ".saved" : ".applied");

export async function claimCommand(storage, kind, command) {
  return navigator.locks.request(storage + "." + kind, () => {
    const key = storage + "." + kind;
    const current = stored(key);
    if (current) return JSON.stringify(current) === JSON.stringify(command);
    if (stored(acknowledgementKey(storage, kind))?.command === command.command) return false;
    localStorage.setItem(key, JSON.stringify(command));
    window.dispatchEvent(new window.Event(journalChanged));
    return true;
  });
}

export async function settleCommand(storage, kind, command, acknowledgement) {
  return navigator.locks.request(storage + "." + kind, () => {
    const key = storage + "." + kind;
    if (JSON.stringify(stored(key)) !== JSON.stringify(command)) return false;
    if (acknowledgement) {
      localStorage.setItem(acknowledgementKey(storage, kind), JSON.stringify({
        command: command.command, ...acknowledgement,
      }));
    }
    localStorage.removeItem(key);
    window.dispatchEvent(new window.Event(journalChanged));
    return true;
  });
}

export function draftIdentity(pgn, anchor, replacements) {
  return JSON.stringify([pgn ?? "", anchor ?? null,
    Object.entries(replacements ?? {}).sort(([left], [right]) => left.localeCompare(right))]);
}

export async function draftDigest(identity) {
  try {
    const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(identity));
    return Array.from(new Uint8Array(digest), byte => byte.toString(16).padStart(2, "0")).join("");
  } catch {
    return null;
  }
}
