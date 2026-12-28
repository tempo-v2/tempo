import { sha256 } from "@noble/hashes/sha2.js";
import { useLayoutEffect, useMemo, useState, useSyncExternalStore } from "react";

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

// One browser seed, no attempt history. A storage event reconciles tabs
// that initialized concurrently. Blocked storage degrades to this page.
const seedKey = "tempo-v2-practice-seed";
let pageSeed;
function browserSeed() {
  try {
    const saved = window.localStorage.getItem(seedKey);
    if (saved && /^[a-f0-9]{32}$/.test(saved)) return saved;
  } catch {}
  pageSeed ??= Array.from({ length: 32 }, () => Math.floor(Math.random() * 16).toString(16)).join("");
  try { window.localStorage.setItem(seedKey, pageSeed); } catch {}
  return pageSeed;
}

function assignedLook(seed, id) {
  let block = 0, bytes = [], index = 0;
  function pick(options) {
    const limit = 256 - 256 % options.length;
    for (;;) {
      if (index === bytes.length) {
        bytes = sha256(new TextEncoder().encode(JSON.stringify([seed, id, block++])));
        index = 0;
      }
      const byte = bytes[index++];
      if (byte < limit) return options[byte % options.length];
    }
  }
  return { palette: pick(palettes), set: pick(sets) };
}

export function usePracticeLook(identity) {
  const shuffle = useShuffle();
  const id = shuffle && identity ? JSON.stringify(identity) : null;
  const active = Boolean(id);
  const [seed, setSeed] = useState(null);
  useLayoutEffect(() => {
    if (!active) return;
    const refresh = event => {
      if (event.key === seedKey || event.key === null) setSeed(browserSeed());
    };
    window.addEventListener("storage", refresh);
    setSeed(browserSeed());
    return () => window.removeEventListener("storage", refresh);
  }, [active]);
  return useMemo(() => seed && id && assignedLook(seed, id), [seed, id]);
}
