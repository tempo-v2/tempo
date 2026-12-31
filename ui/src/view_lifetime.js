// Track physical browser work independently of the visible result. UI cancellation
// can finish before the actual fetch or decoder. Never cache the result.
const deliveries = new WeakMap();

export function busy(signal) {
  return Boolean(deliveries.get(signal)?.size);
}

export function trackDelivery(signal, delivery, release) {
  const pending = deliveries.get(signal);
  if (!pending && !release) return;
  pending?.add(delivery);
  const settled = () => {
    pending?.delete(delivery);
    release?.();
  };
  delivery.then(settled, settled);
}

// Headers can arrive after a caller has gone away. A transport slot
// still belongs to that delivery until its unread body has settled.
export async function discardBody(response) {
  await response.body?.cancel().catch(() => {});
}

export async function fetchResponse(url, options) {
  const response = await fetch(url, options);
  if (options.signal?.aborted) {
    await discardBody(response);
    options.signal.throwIfAborted();
  }
  return response;
}

// An abort can resolve a pending read before the underlying cancel finishes.
// Await the original acknowledgment, including on early exit from the loop.
export async function* responseChunks(response, signal) {
  const reader = response.body.getReader();
  let cancellation;
  function cancel() {
    cancellation ??= reader.cancel().catch(() => {});
  }
  signal?.addEventListener("abort", cancel, { once: true });
  try {
    signal?.throwIfAborted();
    while (true) {
      const { done, value } = await reader.read();
      signal?.throwIfAborted();
      if (done) return;
      yield value;
    }
  } finally {
    signal?.removeEventListener("abort", cancel);
    cancel();
    await cancellation;
    reader.releaseLock();
  }
}

// A workspace read can outlive its last reader. Pages and changing prefixes
// share their operation's key. Admission and delivery use one attempt budget.
// Keep only the physical delivery slot, never an old authorization or result.
// Each mounted waiter leaves immediately on cancellation, even during a burst.
const activeDeliveries = new Map();
export async function admitView(key, signal, timeoutMs, send) {
  signal.throwIfAborted();
  const deadline = performance.now() + timeoutMs;
  // The monotonic clock may pause during system sleep.
  const wallDeadline = Date.now() + timeoutMs;
  let remaining = timeoutMs;
  while (activeDeliveries.has(key)) {
    const waiting = activeDeliveries.get(key);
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
  return occupy(key, release => send(remaining, release));
}

// An automatic command retry must check its controller's current visibility,
// scope and journal again before sending. Never queue a stale command here.
export async function admitRetry(key, signal, send) {
  signal?.throwIfAborted();
  if (activeDeliveries.has(key)) {
    throw new DOMException("Previous delivery still in progress.", "TimeoutError");
  }
  return occupy(key, send);
}

function occupy(key, send) {
  const waiting = new Set();
  activeDeliveries.set(key, waiting);
  // The UI timeout may win the race before fetch or JSON decoding settles.
  return send(() => {
    activeDeliveries.delete(key);
    for (const wake of waiting) wake();
  });
}

export async function timedDelivery(load, timeoutMs, timeoutMessage, parentSignal, onDelivery) {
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
    const delivery = load(signal);
    onDelivery?.(delivery);
    return await Promise.race([delivery, expired]);
  } finally {
    clearTimeout(timer);
    signal.removeEventListener("abort", stop);
  }
}

// Streamed and external sources have their own decoders. Give their full
// physical operation the same admission and absolute budget as JSON reads.
export function readSource(key, signal, timeoutMs, load) {
  return admitView(key, signal, timeoutMs, (remaining, release) =>
    timedDelivery(load, remaining, "The request timed out. Try again.", signal,
      delivery => trackDelivery(signal, delivery, release)));
}

// A visible owner has one active read, including the physical work of a
// cancelled request. Coalesce multiple invalidations into one fresh read.
export function observeView(load, interval, refreshOnReturn, clear, subscribe) {
  const page = document;
  let request, timer;
  let active = true;
  let due = true;
  async function run() {
    if (!active || page.hidden || request || !due) return;
    due = false;
    const current = new AbortController();
    request = current;
    const pending = new Set();
    deliveries.set(current.signal, pending);
    try {
      await load(current.signal);
    } finally {
      if (pending.size) await Promise.allSettled(pending);
      deliveries.delete(current.signal);
      request = null;
      if (active && !page.hidden) {
        if (due) void run();
        else if (interval) timer = setTimeout(function poll() {
          due = true;
          return run();
        }, interval);
      }
    }
  }
  function invalidate() {
    if (!active) return;
    clearTimeout(timer);
    due = true;
    request?.abort();
    clear?.();
    void run();
  }
  function visibility() {
    if (clear || (page.hidden && (interval || request || refreshOnReturn))) invalidate();
    else if (!page.hidden) void run();
  }
  const unsubscribe = subscribe?.(invalidate);
  page.addEventListener("visibilitychange", visibility);
  void run();
  return {
    invalidate,
    stop() {
      active = false;
      clearTimeout(timer);
      request?.abort();
      unsubscribe?.();
      page.removeEventListener("visibilitychange", visibility);
    },
  };
}
