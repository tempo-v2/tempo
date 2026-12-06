export async function api(path, data, signal, { requireJson = data === undefined } = {}) {
  const response = await fetch("/api/" + path, data === undefined ? { signal } : {
    method: "POST",
    signal,
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(data),
  });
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
    if (error.code === "card_answer_hidden") {
      error.activity = body?.activity;
      error.authorization = body?.authorization;
    }
    if (error.code === "opening_reply_conflict") error.replies = body.replies;
    throw error;
  }
  return body;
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
  const deadline = AbortSignal.timeout(timeoutMs);
  return api(path, undefined, signal ? AbortSignal.any([signal, deadline]) : deadline);
}

export async function readViewWithRetry(path, signal) {
  try {
    return await readView(path, signal);
  } catch (error) {
    if (signal.aborted || error.status !== 503 || error.code !== "view_unavailable") throw error;
  }
  const retry = AbortSignal.any([signal, AbortSignal.timeout(300)]);
  await new Promise(resolve => retry.addEventListener("abort", resolve, { once: true }));
  signal.throwIfAborted();
  return readView(path, signal);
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
