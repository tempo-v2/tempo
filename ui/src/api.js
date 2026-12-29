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

// One report poll may retry or read several times. Its UI deadline and
// invalidation fence are independent of when fetch and body decoding finish.
const reportReads = new WeakMap();

async function attemptApi(path, data, timeoutMs, timeoutMessage, requireJson, parentSignal, pending, onSettled) {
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
    if (pending || onSettled) {
      pending?.add(delivery);
      const release = () => {
        pending?.delete(delivery);
        onSettled?.();
      };
      delivery.then(release, release);
    }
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

export function selectionAttempt(path, data, timeoutMs = SELECTION_ATTEMPT_MS) {
  return attemptApi(path, data, timeoutMs, "Study selection timed out. Retry to continue.", true);
}

export function disposableAttempt(path, data, signal, timeoutMs = 1000) {
  return deliverView(path, data, signal, timeoutMs);
}

function deliverView(path, data, signal, timeoutMs, onSettled) {
  return attemptApi(path, data, timeoutMs, "The request timed out. Try again.", true, signal, reportReads.get(signal), onSettled);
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

// A workspace read can outlive its last reader. Pages and changing prefixes
// share their operation's key. Admission and delivery use one attempt budget.
// Keep only the physical delivery slot, never an old authorization or result.
// Each mounted waiter leaves immediately on cancellation, even during a burst.
const workspaceReads = new Map();
export async function readWorkspaceView(path, signal, { key = path, data, timeoutMs = 1000 } = {}) {
  signal.throwIfAborted();
  const deadline = performance.now() + timeoutMs;
  // The monotonic clock may pause during system sleep.
  const wallDeadline = Date.now() + timeoutMs;
  let remaining = timeoutMs;
  while (workspaceReads.has(key)) {
    const waiting = workspaceReads.get(key);
    await new Promise(resolve => {
      const timer = setTimeout(wake, Math.ceil(remaining));
      function wake() {
        clearTimeout(timer);
        waiting.delete(wake);
        signal.removeEventListener("abort", wake);
        resolve();
      }
      waiting.add(wake);
      signal.addEventListener("abort", wake, { once: true });
    });
    signal.throwIfAborted();
    remaining = Math.min(deadline - performance.now(), wallDeadline - Date.now());
    if (remaining <= 0) throw new DOMException("The request timed out. Try again.", "TimeoutError");
  }
  const waiting = new Set();
  workspaceReads.set(key, waiting);
  // The UI timeout may win the race before fetch or JSON decoding settles.
  return deliverView(path, data, signal, remaining, () => {
    workspaceReads.delete(key);
    for (const wake of waiting) wake();
  });
}

export function readWorkspaceViewWithRetry(path, signal, key) {
  return retryView(() => readWorkspaceView(path, signal, { key }), signal);
}

export function readViewWithRetry(path, signal) {
  return retryView(() => readView(path, signal), signal);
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
  if (reportReads.get(signal)?.size) throw failure;
  return deliver();
}

export function visibleRead(load, refreshMs, { refreshOnReturn = false } = {}) {
  let request;
  let timer;
  let settled = false;
  const refresh = () => {
    if (document.hidden) {
      clearTimeout(timer);
      request?.abort();
      if (refreshMs || refreshOnReturn) settled = false;
    } else if (!request && !settled) {
      const current = new AbortController();
      request = current;
      void load(current.signal).finally(() => {
        request = undefined;
        settled = !current.signal.aborted && !(refreshOnReturn && document.hidden);
        if (!active || document.hidden) return;
        if (!settled) refresh();
        else if (refreshMs) timer = setTimeout(() => {
          settled = false;
          refresh();
        }, refreshMs);
      });
    }
  };
  let active = true;
  document.addEventListener("visibilitychange", refresh);
  refresh();
  return () => {
    active = false;
    clearTimeout(timer);
    request?.abort();
    document.removeEventListener("visibilitychange", refresh);
  };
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
  let request;
  let timer;
  let active = true;
  async function poll() {
    if (!active || document.hidden || request) return;
    const current = new AbortController();
    request = current;
    const pending = new Set();
    reportReads.set(current.signal, pending);
    try {
      await load(current.signal);
    } finally {
      if (pending.size) await Promise.allSettled(pending);
      reportReads.delete(current.signal);
      request = null;
      if (active && !document.hidden) {
        if (current.signal.aborted) void poll();
        else timer = setTimeout(poll, interval);
      }
    }
  }
  function invalidate() {
    if (!active) return;
    clearTimeout(timer);
    request?.abort();
    clear();
    void poll();
  }
  const unsubscribe = subscribeOpeningDisclosure(invalidate);
  document.addEventListener("visibilitychange", invalidate);
  void poll();
  return {
    invalidate,
    stop() {
      active = false;
      clearTimeout(timer);
      request?.abort();
      unsubscribe();
      document.removeEventListener("visibilitychange", invalidate);
    },
  };
}
