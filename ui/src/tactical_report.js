import { useEffect, useSyncExternalStore } from "react";
import { visibleOpeningReport } from "./api.js";

// One addressed page can feed a list, a replay and its analysis. Keep a single
// delivery until the last consumer leaves. A retained jump then has no data.
export function tacticalReport(query, load) {
  const listeners = new Set();
  let current = null;
  let delivery;
  function publish(next) {
    current = next;
    for (const notify of listeners) notify();
  }
  return {
    query,
    read: () => current,
    retry: () => delivery?.invalidate(),
    subscribe(notify) {
      listeners.add(notify);
      if (!delivery) delivery = visibleOpeningReport(async signal => {
        try {
          const data = await load(signal);
          if (!signal.aborted) publish({ data });
        } catch (failure) {
          if (signal.aborted) return;
          if (failure.code === "view_unavailable" && current?.data?.rows.length === 0) return;
          publish({ failure, error: failure.message });
        }
      }, 5000, () => publish(null));
      return () => {
        listeners.delete(notify);
        if (!listeners.size) {
          delivery.stop();
          delivery = undefined;
          current = null;
        }
      };
    },
  };
}

const idle = { subscribe: () => () => {}, read: () => null };
export function useTacticalReport(report = idle, onDatasetChanged) {
  const result = useSyncExternalStore(report.subscribe, report.read);
  useEffect(() => {
    if (result?.failure?.code === "game_dataset_changed") onDatasetChanged?.();
  }, [result]);
  return result;
}
