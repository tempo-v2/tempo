import { useCallback, useMemo, useSyncExternalStore } from "react";

const inaccessible = Symbol("opening journal unavailable");
const settledEntries = new Map();

function publish(key, event, state) {
  if (state) settledEntries.set(key, state);
  else settledEntries.delete(key);
  window.dispatchEvent(new Event(event));
}

export async function retryOpeningCleanup(key, event) {
  const settled = settledEntries.get(key);
  if (!settled || settled.kind === "settling") return;
  const clearing = { ...settled, kind: "settling" };
  publish(key, event, clearing);
  let cleared = false;
  try {
    cleared = await navigator.locks.request(key, { ifAvailable: true }, lock => {
      if (!lock) return false;
      if (localStorage.getItem(key) === clearing.raw) {
        clearing.cleanup?.();
        localStorage.removeItem(key);
      }
      return true;
    });
  } catch {
    // A conclusive server result and its exact retry bytes survive a local failure.
  }
  if (settledEntries.get(key) === clearing) {
    publish(key, event, cleared ? null : { ...clearing, kind: "cleanup" });
  }
}

export function settleOpeningJournal(key, event, raw, cleanup) {
  settledEntries.set(key, { raw, kind: "cleanup", cleanup });
  void retryOpeningCleanup(key, event);
}

function readRaw(key) {
  if (!key) return null;
  try {
    return localStorage.getItem(key);
  } catch {
    return inaccessible;
  }
}

function decode(raw, valid, settled) {
  if (raw === null) return { kind: "empty" };
  if (settled?.raw === raw) return settled;
  if (raw !== inaccessible) {
    try {
      const entry = JSON.parse(raw);
      if (valid(entry)) return { kind: "pending", entry };
    } catch {
      // The retained entry remains available for recovery outside this view.
    }
  }
  return { kind: "unavailable" };
}

export function readOpeningJournal(key, valid) {
  return decode(readRaw(key), valid, settledEntries.get(key));
}

export function useOpeningJournal(key, event, valid) {
  const watch = useCallback(refresh => {
    const storageChanged = change => {
      if (change.key === null || change.key === key) refresh();
    };
    window.addEventListener("storage", storageChanged);
    window.addEventListener(event, refresh);
    return () => {
      window.removeEventListener("storage", storageChanged);
      window.removeEventListener(event, refresh);
    };
  }, [key, event]);
  const raw = useSyncExternalStore(watch, () => readRaw(key));
  const settled = useSyncExternalStore(watch, () => settledEntries.get(key));
  return useMemo(() => decode(raw, valid, settled), [raw, valid, settled]);
}
