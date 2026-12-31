import { readWorkspaceView } from "./api.js";

// Required Current and Context deliveries share a visibility-aware retry policy.
export function watchStudyAvailability(coverChanges, notify) {
  document.addEventListener("visibilitychange", notify);
  coverChanges.addEventListener("change", notify);
  return () => {
    document.removeEventListener("visibilitychange", notify);
    coverChanges.removeEventListener("change", notify);
  };
}

function waitForStudyRead(signal, availability, delay) {
  signal.throwIfAborted();
  return new Promise((resolve, reject) => {
    const timer = delay === undefined ? undefined : setTimeout(finish, delay);
    const stopWatching = delay === undefined ? availability.watch(() => {
      if (availability.visible()) finish();
    }) : undefined;
    function finish() {
      signal.removeEventListener("abort", finish);
      stopWatching?.();
      clearTimeout(timer);
      if (signal.aborted) reject(signal.reason);
      else resolve();
    }
    signal.addEventListener("abort", finish, { once: true });
  });
}

const requiredReadRetryDelays = [300, 900, 1800];
const requiredReadTimeoutMs = 2000;

export class StudyReadUnavailable extends Error {}

// Current verification and explicit recovery address the same physical read.
export function studyRead(path, signal) {
  return readWorkspaceView(path, signal, {
    key: "study/required/" + path, timeoutMs: requiredReadTimeoutMs,
  });
}

export async function readRequiredView(path, signal, availability, consume, reconnecting) {
  let retries = 0;
  let retryDelay;
  for (;;) {
    while (!availability.visible()) await waitForStudyRead(signal, availability);
    signal.throwIfAborted();
    const visibility = new AbortController();
    const visibleSignal = AbortSignal.any([signal, visibility.signal]);
    const stopWatching = availability.watch(() => {
      if (!availability.visible()) visibility.abort();
    });
    try {
      for (;;) {
        if (retryDelay !== undefined) {
          await waitForStudyRead(visibleSignal, availability, retryDelay);
          visibleSignal.throwIfAborted();
          retries += 1;
          retryDelay = undefined;
        }
        let payload;
        try {
          payload = await studyRead(path, visibleSignal);
        } catch (error) {
          const unavailable = error.status === 503 && error.code === "view_unavailable";
          const transportFailed = error.name === "TimeoutError" || error instanceof TypeError;
          if (visibleSignal.aborted || (!unavailable && !transportFailed)) throw error;
          if (retries === requiredReadRetryDelays.length) {
            throw new StudyReadUnavailable("Study can’t reconnect right now.", { cause: error });
          }
          reconnecting();
          retryDelay = requiredReadRetryDelays[retries];
          continue;
        }
        visibleSignal.throwIfAborted();
        return consume(payload);
      }
    } catch (error) {
      if (!visibility.signal.aborted || signal.aborted) throw error;
    } finally {
      stopWatching();
    }
  }
}
