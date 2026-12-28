import { useLayoutEffect, useMemo, useSyncExternalStore } from "react";

const preference = "tempo-v2-shuffle-practice";
const changed = "tempo-shuffle-changed";
function enabled() {
  try { return window.localStorage.getItem(preference) !== "off"; }
  catch { return true; }
}

export function saveShuffle(value) {
  if (typeof value !== "boolean") throw new TypeError("Expected a shuffle choice.");
  window.localStorage.setItem(preference, value ? "on" : "off");
  window.dispatchEvent(new window.Event(changed));
}

function subscribe(refresh) {
  window.addEventListener(changed, refresh);
  window.addEventListener("storage", refresh);
  return () => {
    window.removeEventListener(changed, refresh);
    window.removeEventListener("storage", refresh);
  };
}

export function useShuffle() {
  return useSyncExternalStore(subscribe, enabled, () => true);
}

const palettes = ["brown", "green", "blue", "walnut", "grey"];
const sets = ["cburnett", "merida", "geometric", "staunton", "minimal"];

export function drawLook(random = Math.random) {
  return { palette: palettes[Math.floor(random() * palettes.length)],
    set: sets[Math.floor(random() * sets.length)] };
}

// A bounded per-tab cache keeps interrupted exercises stable across remounts.
// The identity only addresses a draw. It never seeds the random choices.
const cacheKey = "tempo-v2-practice-looks";
let recent;
function readRecent() {
  if (recent) return recent;
  try {
    const rows = JSON.parse(window.sessionStorage.getItem(cacheKey));
    if (Array.isArray(rows)) return rows.slice(-128).filter(row =>
      typeof row?.id === "string" && palettes.includes(row.palette) && sets.includes(row.set));
  } catch {}
  return [];
}

export function usePracticeLook(identity, round = 0) {
  const shuffle = useShuffle();
  const id = shuffle && identity ? JSON.stringify(identity) : null;
  const look = useMemo(() => id && (readRecent().find(row => row.id === id && (!round || round === row.round)) ??
    { id, round, ...drawLook() }), [id, round]);
  useLayoutEffect(() => {
    if (!look) return;
    recent = [...readRecent().filter(row => row.id !== id).slice(-127), look];
    try { window.sessionStorage.setItem(cacheKey, JSON.stringify(recent)); } catch {}
  }, [id, look]);
  return look;
}
