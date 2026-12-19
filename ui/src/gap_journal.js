import { sha256 } from "@noble/hashes/sha2.js";
import { bytesToHex } from "@noble/hashes/utils.js";

export const predecessor = "tempo-lean-gap-draft-v1";
export const storageFor = dataset => predecessor + ":" + encodeURIComponent(dataset);
export function stored(key) {
  try { return JSON.parse(localStorage.getItem(key)); } catch { return null; }
}
export const journalChanged = predecessor + ".changed";
export const acknowledgementKey = (storage, kind) => storage + (kind === "save" ? ".saved" : ".applied");

export function withDraftLock(storage, action) {
  return navigator.locks.request(storage + ".draft", { mode: "exclusive" }, action);
}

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
      const key = acknowledgementKey(storage, kind);
      const receipt = { command: command.command, ...acknowledgement };
      try {
        localStorage.setItem(key, JSON.stringify(receipt));
      } catch (error) {
        if (kind !== "save" || !Object.hasOwn(receipt, "draftDigest")) throw error;
        // An optional fingerprint must not consume the room needed for the receipt.
        const { draftDigest: _draftDigest, ...legacyReceipt } = receipt;
        localStorage.setItem(key, JSON.stringify(legacyReceipt));
      }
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

export function draftDigest(identity) {
  // Cover the 128 KiB authoring PGN and its encoded draft metadata, with a finite local budget.
  const maximumBytes = 256 * 1024;
  if (identity.length > maximumBytes) return null;
  try {
    const bytes = new TextEncoder().encode(identity);
    return bytes.length <= maximumBytes ? bytesToHex(sha256(bytes)) : null;
  } catch {
    return null;
  }
}
