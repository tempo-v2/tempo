import { admitRetry, busy, observeView, readSource, timedDelivery, trackDelivery } from "./view_lifetime.js";

export async function api(path, data, signal, { requireJson = data === undefined, keepalive = false } = {}) {
  const response = await fetch("/api/" + path, data === undefined ? { signal } : {
    method: "POST",
    ...(keepalive && { keepalive: true }),
    signal,
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(data),
  });
  signal?.throwIfAborted();
  const body = await response.json().catch((error) => {
    if (response.ok && requireJson) throw error;
    return null;
  });
  signal?.throwIfAborted();
  if (!response.ok) {
    const error = new Error(body?.error ?? `Request failed (${response.status}).`);
    if (typeof body?.error === "string") error.serverMessage = body.error;
    error.status = response.status;
    error.code = body?.code;
    error.verification = body?.verification;
    error.current = body?.current;
    if (error.code === "game_upload_payload_rejected") {
      error.dataset = body.dataset;
      error.request = body.request;
    }
    if (error.code === "card_answer_hidden") {
      error.activity = body?.activity;
      error.authorization = body?.authorization;
    }
    if (error.code === "opening_reply_conflict") error.replies = body.replies;
    throw error;
  }
  return body;
}

// A transport timeout says nothing about whether the server committed. Callers
// retain journaled intent and retry the exact command; selection has its own
// retry rules. Both budgets include headers and complete JSON decoding.
const COMMAND_ATTEMPT_MS = 5000;
const SELECTION_ATTEMPT_MS = 3000;
// Authored commands can consume the server's ten-second request budget.
export const AUTHORING_ATTEMPT_MS = 15000;

// Application routes that can change which opening moves are protected.
const disclosureCommands = new Set([
  "study/next", "study/opening-line", "study/contrast", "study/contrast/practice",
  "study/answer", "study/puzzle-move", "study/card-action", "study/opening-focus",
]);

async function attemptApi(path, data, timeoutMs, timeoutMessage, requireJson, parentSignal, onDelivery) {
  parentSignal?.throwIfAborted();
  try {
    return await timedDelivery(signal => api(path, data, signal, { requireJson }), timeoutMs,
      timeoutMessage, parentSignal, onDelivery);
  } finally {
    if (data !== undefined && disclosureCommands.has(path.split("?")[0])) {
      // Even an uncertain delivery can have committed. Send no attempt data.
      const channel = studyChannel ?? openingChannel();
      try { channel?.postMessage(null); } catch { /* Visible reports also poll. */ }
      if (channel !== studyChannel) channel?.close();
    }
  }
}

export function commandAttempt(path, data, timeoutMs = COMMAND_ATTEMPT_MS, signal, onDelivery) {
  // Command callers validate the addressed receipt. Treat malformed success as
  // missing so their confirmation error never exposes an untrusted body.
  return attemptApi(path, data, timeoutMs, "The request timed out. Its outcome is unknown. Retry to confirm.", false, signal, onDelivery);
}

// One admitted command. The caller finishes its own bookkeeping at the
// logical deadline, but must keep its reservation through physical settlement.
export function reservedCommand() {
  let physical;
  return {
    send: (path, data) => commandAttempt(path, data, undefined, undefined, work => {
      physical = work;
      const done = () => { physical = null; };
      work.then(done, done);
    }),
    release(finish) {
      if (physical) physical.then(finish, finish);
      else finish();
    },
  };
}

// The caller rechecks scope before every automatic retry. A pending
// transport cannot queue another send or prevent a separate status read.
export function automaticAttempt(key, path, data, timeoutMs, signal,
  { message = "The request timed out. Retry to confirm.", requireJson = false } = {}) {
  return admitRetry("command:" + key, signal, release =>
    attemptApi(path, data, timeoutMs, message, requireJson, signal,
      delivery => trackDelivery(undefined, delivery, release)));
}

// Recovery shares one physical slot across journal types. A busy slot leaves
// the intent parked for deliberate retry without blocking user input.
export function recoveryAttempt(path, data) {
  return automaticAttempt("study/recovery", path, data, COMMAND_ATTEMPT_MS);
}

export function selectionAttempt(path, data, timeoutMs = SELECTION_ATTEMPT_MS) {
  return automaticAttempt("study/next", path, data, timeoutMs, undefined,
    { message: "Study selection timed out. Retry to continue.", requireJson: true });
}

export function additionAttempt(data, signal) {
  return automaticAttempt("study/add-new", "study/add-new", data, COMMAND_ATTEMPT_MS, signal);
}

export function disposableAttempt(path, data, signal, timeoutMs = 1000) {
  return readWorkspaceView(path, signal, { key: path.split("?")[0], data, timeoutMs });
}

export function fileText(event, setter, setError, signal, maxMiB = 64) {
  const file = event.target.files?.[0];
  if (!file) return;
  if (file.size > maxMiB * 1024 * 1024) { setError(`Choose a PGN up to ${maxMiB} MiB.`); return; }
  return file.text().then((text) => {
    if (!signal?.aborted) setter(text);
  }, (error) => {
    if (!signal?.aborted) setError(error.message);
  });
}

// Only disposable reads use this deadline. Durable commands keep their recovery rules.
export function readView(path, signal, timeoutMs = 1000) {
  return disposableAttempt(path, undefined, signal, timeoutMs);
}

export function readWorkspaceView(path, signal = new AbortController().signal,
  { key = path, data, timeoutMs = 1000 } = {}) {
  return readSource(key, signal, timeoutMs, active => api(path, data, active, { requireJson: true }));
}

export function readViewWithRetry(path, signal, key) {
  return retryView(() => key === undefined ? readView(path, signal) : readWorkspaceView(path, signal, { key }), signal);
}

// Only retry disposable reads with a transient delivery failure.
export async function retryView(deliver, signal) {
  let failure;
  try {
    return await deliver();
  } catch (error) {
    failure = error;
    const unavailable = error.status === 503 && error.code === "view_unavailable";
    if (signal?.aborted || globalThis.document?.hidden ||
        (!unavailable && error.name !== "TimeoutError")) throw error;
  }
  signal?.throwIfAborted();
  await new Promise(resolve => {
    function finish() {
      clearTimeout(timer);
      signal?.removeEventListener("abort", finish);
      resolve();
    }
    const timer = setTimeout(finish, 300);
    signal?.addEventListener("abort", finish, { once: true });
  });
  signal?.throwIfAborted();
  if (globalThis.document?.hidden) throw new DOMException("View is hidden.", "AbortError");
  if (busy(signal)) throw failure;
  return deliver();
}

export function visibleRead(load, refreshMs, { refreshOnReturn = false, clearOnDisclosure } = {}) {
  return observeView(load, refreshMs, refreshOnReturn, clearOnDisclosure,
    clearOnDisclosure && subscribeOpeningDisclosure).stop;
}

// A hint only invalidates. Only a new addressed server read can authorize reuse.
function openingChannel() {
  try { return new BroadcastChannel("tempo-opening-disclosure"); }
  catch { return null; }
}

// Study already owns its local transitions. Sending on its listening port
// prevents a committed answer from retiring its own just-accepted view.
// Other report ports still receive the empty hint in this tab and peers.
let studyChannel;
const studyListeners = new Set();
export function subscribeStudyPeer(invalidate) {
  studyListeners.add(invalidate);
  if (!studyChannel) {
    studyChannel = openingChannel();
    if (studyChannel) studyChannel.onmessage = () => {
      for (const listener of studyListeners) listener();
    };
  }
  return () => {
    studyListeners.delete(invalidate);
    if (studyListeners.size === 0) {
      studyChannel?.close();
      studyChannel = null;
    }
  };
}

export function subscribeOpeningDisclosure(invalidate) {
  const channel = openingChannel();
  if (channel) channel.onmessage = invalidate;
  return () => channel?.close();
}

export function visibleOpeningReport(load, interval, clear) {
  return observeView(load, interval, true, clear, subscribeOpeningDisclosure);
}
