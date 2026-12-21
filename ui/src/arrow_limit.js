import { useSyncExternalStore } from "react";

// This is a browser-local display preference, like the board appearance.
const key = "tempo-v2-analysis-arrow-limit";
const fallback = 3;
export const arrowLimitMax = 20;
const listeners = new Set();

function valid(value) {
  return Number.isInteger(value) && value >= 1 && value <= arrowLimitMax;
}

export function readArrowLimit() {
  try {
    const raw = window.localStorage.getItem(key);
    if (raw === null || !/^\d+$/.test(raw)) return fallback;
    const value = Number(raw);
    return valid(value) ? value : fallback;
  } catch {
    return fallback;
  }
}

export function saveArrowLimit(value) {
  if (!valid(value)) throw new Error(`Choose a whole number from 1 to ${arrowLimitMax}.`);
  try {
    window.localStorage.setItem(key, String(value));
  } catch {
    throw new Error("The browser couldn’t save the arrow limit.");
  }
  for (const listener of listeners) listener();
}

function subscribe(listener) {
  listeners.add(listener);
  const refresh = event => {
    if (event.key === key || event.key === null) listener();
  };
  window.addEventListener("storage", refresh);
  return () => { listeners.delete(listener); window.removeEventListener("storage", refresh); };
}

export function useArrowLimit() {
  return useSyncExternalStore(subscribe, readArrowLimit, () => fallback);
}
