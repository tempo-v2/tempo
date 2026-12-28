import { sha256 } from "@noble/hashes/sha2.js";
import { useMemo, useSyncExternalStore } from "react";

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

const palettes = ["brown", "green", "blue", "walnut", "grey",
  "plum", "lagoon", "terracotta", "maple", "rosewood", "carrara", "jade"];
const sets = ["cburnett", "merida", "geometric", "staunton", "minimal",
  "arcade", "deco", "bubble", "imperial", "blade"];

export function drawLook(random = Math.random) {
  return { palette: palettes[Math.floor(random() * palettes.length)],
    set: sets[Math.floor(random() * sets.length)] };
}

// Issued addresses already include a random dataset or session identity.
// Hash the opaque address in a presentation-only domain so every browser
// can reproduce the same independent draws without storing attempt history.
function assignedLook(id) {
  let block = 0, bytes = [], index = 0;
  function pick(options) {
    const limit = 256 - 256 % options.length;
    for (;;) {
      if (index === bytes.length) {
        bytes = sha256(new TextEncoder().encode(JSON.stringify(["tempo.practice.look.v1", id, block++])));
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
  return useMemo(() => id && assignedLook(id), [id]);
}
