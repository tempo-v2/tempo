import { useCallback, useMemo, useSyncExternalStore } from "react";

const inaccessible = Symbol("opening journal unavailable");

function readRaw(key) {
  if (!key) return null;
  try {
    return localStorage.getItem(key);
  } catch {
    return inaccessible;
  }
}

function decode(raw, valid) {
  if (raw === null) return { kind: "empty" };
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
  return decode(readRaw(key), valid);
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
  return useMemo(() => decode(raw, valid), [raw, valid]);
}
