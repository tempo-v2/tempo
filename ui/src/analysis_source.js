import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { api, readView, visibleOpeningReport, visibleRead } from "./api.js";

// One visible, disposable observation for all mounted workspace readers.
// A hint, failed proof or changed basis can only invalidate. Even after a
// successful observation each reader needs its own new addressed response.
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
      if (typeof basis === "string" && basis && typeof proof.dataset === "string" &&
          observation?.dataset === proof.dataset && observation.basis === basis) return;
      publishObservation({ dataset: proof?.dataset, basis, generation: ++generation });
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
export function useWorkspaceDisclosure(enabled) {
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
  return enabled ? value?.generation ?? null : null;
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
