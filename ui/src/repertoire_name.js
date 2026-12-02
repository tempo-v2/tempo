import { useCallback } from "react";
import { retryOpeningCleanup, settleOpeningJournal, useOpeningJournal } from "./opening_journal.js";
import { api } from "./api.js";

export function repertoirePath({ id, color }) {
  return "openings/repertoires/" + encodeURIComponent(id) + "/" + encodeURIComponent(color);
}

export function trimmedRepertoireName(name) {
  const whitespace = /^\p{White_Space}$/u;
  let start = 0;
  let end = name.length;
  while (start < end && whitespace.test(name[start])) start += 1;
  while (start < end && whitespace.test(name[end - 1])) end -= 1;
  return name.slice(start, end);
}

const event = "tempo-repertoire-rename";
const keyFor = dataset => event + ":" + dataset;

export function usePendingRename(dataset) {
  const valid = useCallback(entry => {
    const command = entry?.command;
    return typeof entry?.id === "string" && entry.id.length > 0 &&
      ["white", "black"].includes(entry.color) && command?.dataset === dataset &&
      typeof command.request === "string" && /^[a-f0-9]{32}$/.test(command.request) &&
      Number.isSafeInteger(command.revision) && command.revision >= 0 &&
      typeof command.name === "string" && trimmedRepertoireName(command.name).length > 0;
  }, [dataset]);
  return useOpeningJournal(dataset ? keyFor(dataset) : null, event, valid);
}

export function checkRenameRecovery() {
  window.dispatchEvent(new Event(event));
}

export function retryRenameCleanup(dataset) {
  return retryOpeningCleanup(keyFor(dataset), event);
}

export async function deliverRename(entry) {
  const { command } = entry;
  const key = keyFor(command.dataset);
  const serialized = JSON.stringify(entry);
  await navigator.locks.request(key, () => {
    const existing = localStorage.getItem(key);
    if (existing !== null && existing !== serialized) throw new Error("Retry the pending rename first.");
    localStorage.setItem(key, serialized);
    window.dispatchEvent(new Event(event));
  });
  const result = await api(repertoirePath(entry), command, undefined, { requireJson: true });
  const named = ["saved", "changed"].includes(result?.status);
  if (named ? typeof result.name !== "string" || !Number.isSafeInteger(result.revision)
    : !["unavailable", "invalid"].includes(result?.status)) {
    throw new Error("The rename confirmation was incomplete. Retry the rename.");
  }
  settleOpeningJournal(key, event, serialized);
  return result;
}
