import { admitRetry, admitView, busy, observeView, trackDelivery } from "./view_lifetime.js";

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
  const controller = new AbortController();
  const signal = parentSignal ? AbortSignal.any([parentSignal, controller.signal]) : controller.signal;
  const timer = setTimeout(() => controller.abort(new DOMException(timeoutMessage, "TimeoutError")), timeoutMs);
  let stop;
  const expired = new Promise((_, reject) => {
    stop = () => reject(signal.reason);
    signal.addEventListener("abort", stop, { once: true });
  });
  try {
    const delivery = api(path, data, signal, { requireJson });
    onDelivery?.(delivery);
    return await Promise.race([delivery, expired]);
  } finally {
    clearTimeout(timer);
    signal.removeEventListener("abort", stop);
    if (data !== undefined && disclosureCommands.has(path.split("?")[0])) {
      // Even an uncertain delivery can have committed. Send no attempt data.
      const channel = openingChannel();
      try { channel?.postMessage(null); } catch { /* Visible reports also poll. */ }
      channel?.close();
    }
  }
}

export function commandAttempt(path, data, timeoutMs = COMMAND_ATTEMPT_MS, signal) {
  // Command callers validate the addressed receipt. Treat malformed success as
  // missing so their confirmation error never exposes an untrusted body.
  return attemptApi(path, data, timeoutMs, "The request timed out. Its outcome is unknown. Retry to confirm.", false, signal);
}

// Recovery shares one physical slot across journal types. A busy slot leaves
// the intent parked for deliberate retry without blocking user input.
export function recoveryAttempt(path, data) {
  return admitRetry("command:study/recovery", undefined, release =>
    attemptApi(path, data, COMMAND_ATTEMPT_MS, "The saved command is still unconfirmed.", false, undefined,
      delivery => trackDelivery(undefined, delivery, release)));
}

export function selectionAttempt(path, data, timeoutMs = SELECTION_ATTEMPT_MS) {
  return admitRetry("command:study/next", undefined, release =>
    attemptApi(path, data, timeoutMs, "Study selection timed out. Retry to continue.", true, undefined,
      delivery => trackDelivery(undefined, delivery, release)));
}

export function additionAttempt(data, signal) {
  return admitRetry("command:study/add-new", signal, release =>
    attemptApi("study/add-new", data, COMMAND_ATTEMPT_MS, "The addition timed out. Retry to confirm.", false, signal,
      delivery => trackDelivery(signal, delivery, release)));
}

export function disposableAttempt(path, data, signal, timeoutMs = 1000) {
  return readWorkspaceView(path, signal, { key: path.split("?")[0], data, timeoutMs });
}

function deliverView(path, data, signal, timeoutMs, onSettled) {
  return attemptApi(path, data, timeoutMs, "The request timed out. Try again.", true, signal,
    delivery => trackDelivery(signal, delivery, onSettled));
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
  return admitView(key, signal, timeoutMs, (remaining, release) =>
    deliverView(path, data, signal, remaining, release));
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

export function subscribeOpeningDisclosure(invalidate) {
  const channel = openingChannel();
  if (channel) channel.onmessage = invalidate;
  return () => channel?.close();
}

export function visibleOpeningReport(load, interval, clear) {
  return observeView(load, interval, true, clear, subscribeOpeningDisclosure);
}
