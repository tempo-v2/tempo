import { useSyncExternalStore } from "react";
import { api } from "./api.js";

export function repertoirePath({ id, color }) {
  return "openings/repertoires/" + encodeURIComponent(id) + "/" + encodeURIComponent(color);
}

const event = "tempo-repertoire-rename";
const keyFor = dataset => event + ":" + dataset;

function watch(refresh) {
  window.addEventListener("storage", refresh);
  window.addEventListener(event, refresh);
  return () => {
    window.removeEventListener("storage", refresh);
    window.removeEventListener(event, refresh);
  };
}

export function usePendingRename(dataset) {
  const entry = useSyncExternalStore(watch, () => dataset ? localStorage.getItem(keyFor(dataset)) : null);
  return entry && JSON.parse(entry);
}

export async function deliverRename(entry) {
  const { command } = entry;
  const key = keyFor(command.dataset);
  const serialized = JSON.stringify(entry);
  await navigator.locks.request(key, () => {
    const existing = localStorage.getItem(key);
    if (existing && existing !== serialized) throw new Error("Retry the pending rename first.");
    localStorage.setItem(key, serialized);
    window.dispatchEvent(new Event(event));
  });
  const result = await api(repertoirePath(entry), command, undefined, { requireJson: true });
  const named = ["saved", "changed"].includes(result?.status);
  if (named ? typeof result.name !== "string" || !Number.isSafeInteger(result.revision)
    : !["unavailable", "invalid"].includes(result?.status)) {
    throw new Error("The rename confirmation was incomplete. Retry the rename.");
  }
  await navigator.locks.request(key, () => {
    if (localStorage.getItem(key) === serialized) localStorage.removeItem(key);
    window.dispatchEvent(new Event(event));
  });
  return result;
}
