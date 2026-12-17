import { useEffect, useRef, useState } from "react";
import { api, visibleRead } from "./api.js";

const empty = { kind: "empty" };

export function useAnalysisSource(key, enabled, load) {
  const [attempt, retry] = useState(0);
  const [result, setResult] = useState(null);
  const delivery = useRef(null);
  useEffect(() => {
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
  }, [key, enabled, attempt]);
  return {
    value: enabled ? (result?.key === key ? result.value : { kind: "loading" }) : empty,
    retry: () => retry(n => n + 1),
  };
}

export function analysisRead(path, data, ms, signal) {
  return api(path, data, AbortSignal.any([signal, AbortSignal.timeout(ms)]), { requireJson: true });
}
