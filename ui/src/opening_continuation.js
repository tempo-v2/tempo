// Durable handoff for replacement and continuation authoring in the browser.
const topic = "tempo-opening-continuation";
const key = dataset => topic + ":" + dataset;

export function readContinuation(dataset) {
  if (!dataset) return null;
  return localStorage.getItem(key(dataset));
}

export function isContinuationDraft(draft) {
  return draft?.source === "browser" || draft?.source === "game" || draft?.source === "study" || draft?.source === "library";
}

export function decodeContinuation(raw, dataset) {
  if (!raw) return null;
  const draft = JSON.parse(raw);
  if (!isContinuationDraft(draft) || draft.dataset !== dataset ||
    typeof draft.continuationId !== "string" || !Array.isArray(draft.moves) ||
    (draft.replacementEntry && draft.replacementEntry.command.dataset !== dataset) ||
    (draft.saveRequest && draft.saveRequest.dataset !== dataset)) {
    throw new Error("Could not read the retained opening continuation.");
  }
  return draft;
}

export function resumeContinuation(retained, parked) {
  if (!retained) return parked;
  if (retained.saveRequest || retained.replacementEntry || !parked ||
    parked.dataset !== retained.dataset || parked.source !== retained.source || parked.continuationId !== retained.continuationId) return retained;
  return { ...parked, saveRequest: null, replacementEntry: null, replacementSaved: retained.replacementSaved };
}

export function subscribeContinuation(refresh) {
  window.addEventListener("storage", refresh);
  window.addEventListener(topic, refresh);
  return () => {
    window.removeEventListener("storage", refresh);
    window.removeEventListener(topic, refresh);
  };
}

async function update(dataset, project) {
  return navigator.locks.request(key(dataset), () => {
    const current = decodeContinuation(readContinuation(dataset), dataset);
    const value = project(current);
    if (value === current) return current;
    if (value) localStorage.setItem(key(dataset), JSON.stringify(value));
    else localStorage.removeItem(key(dataset));
    window.dispatchEvent(new Event(topic));
    return value;
  });
}

export function retainContinuation(draft) {
  return update(draft.dataset, current => {
    if (current && (current.continuationId !== draft.continuationId || current.source !== draft.source ||
      (current.replacementEntry && JSON.stringify(current.replacementEntry.command) !== JSON.stringify(draft.replacementEntry?.command)) ||
      (current.saveRequest && JSON.stringify(current.saveRequest) !== JSON.stringify(draft.saveRequest)))) {
      throw new Error("Resume the retained opening continuation before starting another save.");
    }
    return draft;
  });
}

export function startLineSave(id, command, deliver) {
  return navigator.locks.request(key(command.dataset), () => {
    const current = decodeContinuation(readContinuation(command.dataset), command.dataset);
    if (!current || current.continuationId !== id || current.replacementEntry ||
        JSON.stringify(current.saveRequest) !== JSON.stringify(command)) return null;
    const response = deliver();
    // Fetch can reject before the lock promise returns the started request.
    response?.catch(() => {});
    // Start delivery while the journal still owns the command. Release the lock before its response.
    return { response };
  });
}

export function settleReplacement(dataset, id, request, accepted) {
  return update(dataset, current => current?.continuationId === id &&
    current.replacementEntry?.command.request === request
    ? { ...current, replacementEntry: null, replacementSaved: accepted || current.replacementSaved }
    : current);
}

export function settleLineSave(dataset, id, request, accepted) {
  return update(dataset, current => current?.continuationId === id && !current.replacementEntry &&
    (current.saveRequest?.request ?? null) === request
    ? (accepted ? null : { ...current, saveRequest: null })
    : current);
}
