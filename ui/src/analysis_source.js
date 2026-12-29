import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { api, readView, visibleOpeningReport, visibleRead } from "./api.js";

// One visible, disposable observation for all mounted workspace readers.
// A hint, failed proof or changed basis can only invalidate. Even after a
// successful observation each addressed reader needs its own new response.
// Only addressless predecessor drafts have an explicit permission here.
const observers = new Set();
let subscription;
let observation = null;
let generation = 0;
function publishObservation(value) {
  observation = value;
  for (const update of observers) update();
}
function observeDisclosure(update) {
  observers.add(update);
  if (!subscription) {
    subscription = visibleOpeningReport(async signal => {
      const proof = await readView("openings/consistency/disclosure", signal).catch(() => null);
      if (signal.aborted || document.hidden) return;
      const basis = proof?.disclosure_basis;
      const valid = typeof basis === "string" && basis && typeof proof.dataset === "string";
      const legacyAllowed = Boolean(valid && proof.legacy_drafts_allowed === true);
      const sameBasis = valid && observation?.dataset === proof.dataset && observation.basis === basis;
      if (sameBasis && observation.legacyAllowed === legacyAllowed) return;
      publishObservation({ dataset: proof?.dataset, basis, legacyAllowed,
        generation: sameBasis ? observation.generation : ++generation });
    }, 5000, () => publishObservation(null));
  }
  return () => {
    observers.delete(update);
    if (observers.size === 0) {
      subscription.stop();
      subscription = null;
      observation = null;
    }
  };
}
function useObservation(enabled) {
  const [value, setValue] = useState(null);
  useLayoutEffect(() => {
    if (!enabled) {
      setValue(null);
      return;
    }
    const stop = observeDisclosure(() => setValue(observation));
    setValue(observation);
    return stop;
  }, [enabled]);
  return enabled ? value : null;
}

export function useWorkspaceDisclosure(enabled) {
  return useObservation(enabled)?.generation ?? null;
}

export function useLegacyDraftPermission(dataset) {
  const proof = useObservation(Boolean(dataset));
  return !document.hidden && proof?.legacyAllowed && proof.dataset === dataset;
}

// Cancellation fences publication immediately. Keep the slot until fetch and
// JSON decoding actually settle, including across changes of address.
export function useCardRead() {
  const delivery = useRef(null);
  return useCallback(async (path, signal) => {
    if (delivery.current) await delivery.current;
    signal.throwIfAborted();
    const response = analysisRead(path, undefined, 1000, signal);
    delivery.current = response.then(() => {}, () => {});
    try {
      return await response;
    } finally {
      delivery.current = null;
    }
  }, []);
}

export function issuedAnalysisPath({ dataset, kind, id, revision }) {
  const query = new URLSearchParams({ dataset, kind, id });
  if (kind === "opening") query.set("revision", revision);
  return "study/card-analysis?" + query;
}

export function useCardDetail(path, accept, reject, identity) {
  const read = useCardRead();
  useLayoutEffect(() => {
    if (!path) return;
    const controller = new AbortController();
    const { signal } = controller;
    let retry;
    async function load() {
      if (signal.aborted || document.hidden) return;
      try {
        const detail = await read(path, signal);
        if (!signal.aborted && !document.hidden) accept(detail);
      } catch (error) {
        if (signal.aborted || document.hidden) return;
        reject(error);
        if (error.status === 503 || error.name === "TimeoutError") retry = setTimeout(load, 5000);
      }
    }
    void load();
    return () => {
      clearTimeout(retry);
      controller.abort();
    };
  }, [path, read, ...identity]);
}

const empty = { kind: "empty" };

export function useAnalysisSource(key, enabled, load, pause = false) {
  const [attempt, retry] = useState(0);
  const [result, setResult] = useState(null);
  const delivery = useRef(null);
  const started = useRef(null);
  useEffect(() => {
    // A disclosure pause may interrupt an already requested engine read.
    // Keep only that position's settled output, or offer explicit Retry.
    if (started.current?.key === key && started.current.attempt === attempt) {
      if (pause) {
        started.current.paused = true;
        setResult(previous => previous?.key === key && !previous.value.pending
          ? previous : { key, value: { kind: "unavailable" } });
        return;
      }
      if (enabled && started.current.paused) return;
    }
    started.current = null;
    if (!enabled) {
      setResult(null);
      return;
    }
    return visibleRead(async signal => {
      setResult(null);
      await new Promise(resolve => {
        const timer = setTimeout(resolve, 110);
        signal.addEventListener("abort", () => { clearTimeout(timer); resolve(); }, { once: true });
      });
      while (delivery.current) {
        await delivery.current;
        if (signal.aborted) return;
      }
      if (signal.aborted) return;
      started.current = { key, attempt };
      const pending = Promise.resolve().then(() => load(signal, value => { if (!signal.aborted) setResult({ key, value }); }));
      delivery.current = pending.then(() => {}, () => {});
      const settled = delivery.current;
      try {
        const value = await pending;
        if (!signal.aborted) setResult({ key, value });
      } catch {
        if (!signal.aborted) setResult({ key, value: { kind: "unavailable" } });
      } finally {
        if (delivery.current === settled) delivery.current = null;
      }
    }, undefined, { refreshOnReturn: true });
  }, [key, enabled, attempt, pause]);
  return {
    value: enabled ? (result?.key === key ? result.value : { kind: "loading" }) : empty,
    retry: () => retry(n => n + 1),
  };
}

export function analysisRead(path, data, ms, signal) {
  return api(path, data, AbortSignal.any([signal, AbortSignal.timeout(ms)]), { requireJson: true });
}
