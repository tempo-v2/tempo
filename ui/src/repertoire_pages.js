import { useCallback, useEffect, useRef, useState } from "react";
import { readViewWithRetry } from "./api.js";

export const repertoireKey = ({ id, color }) => id + "/" + color;

export function useRepertoirePages(reload, enabled = true, learnerColor, dataset) {
  const [scope, setScope] = useState(() => ({ learnerColor, dataset }));
  const [rows, setRows] = useState([]);
  const [loaded, setLoaded] = useState(false);
  const [more, setMore] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(null);
  const controller = useRef(null);
  const inFlightNames = useRef(null);
  const load = useCallback((append = false) => controller.current?.(append), []);
  if (scope.learnerColor !== learnerColor || scope.dataset !== dataset) {
    setScope({ learnerColor, dataset });
    setRows([]);
    setLoaded(false);
    setMore(false);
    setBusy(false);
    setError(null);
  }

  useEffect(() => {
    if (!enabled) return;
    let active = true;
    let request;
    let refresh = true;
    let tail;
    async function read(append = false) {
      if (!active) return;
      if (!append) refresh = true;
      if (request || document.hidden || (append && !tail)) return;
      const current = new AbortController();
      request = current;
      const confirmed = new Map();
      inFlightNames.current = confirmed;
      const appendPage = append && !refresh;
      refresh = false;
      setBusy(true);
      try {
        const params = new URLSearchParams();
        if (dataset) params.set("dataset", dataset);
        if (appendPage) {
          params.set("after", tail.id);
          if (!learnerColor) params.set("color", tail.color);
        }
        if (learnerColor) params.set("learner_color", learnerColor);
        const suffix = params.size ? "?" + params : "";
        const page = await readViewWithRetry("openings/repertoires" + suffix, current.signal);
        if (!active || current.signal.aborted || refresh) return;
        tail = page.at(-1);
        setRows(prior => {
          const displayed = new Map(prior.map(entry => [repertoireKey(entry), entry]));
          const freshPage = page.map(entry => {
            const key = repertoireKey(entry);
            const known = displayed.get(key);
            const saved = confirmed.get(key);
            const latest = known?.name_revision > saved?.name_revision ? known : saved ?? known;
            return latest?.name_revision > entry.name_revision
              ? { ...entry, example_line: latest.example_line, name_revision: latest.name_revision }
              : entry;
          });
          return appendPage ? [...prior, ...freshPage] : freshPage;
        });
        setLoaded(true);
        setMore(page.length === 50);
        setError(null);
      } catch (failure) {
        if (active && !current.signal.aborted && !refresh) {
          if (failure.code === "stale_dataset") {
            tail = undefined;
            setRows([]);
            setLoaded(false);
            setMore(false);
          }
          setError({ message: failure.message, append: failure.code !== "stale_dataset" && appendPage, code: failure.code });
        }
      } finally {
        request = undefined;
        if (inFlightNames.current === confirmed) inFlightNames.current = null;
        if (active) {
          setBusy(false);
          if (refresh && !document.hidden) void read();
        }
      }
    }
    function visibilityChanged() {
      if (document.hidden) {
        if (request) refresh = true;
        request?.abort();
      } else if (refresh) {
        void read();
      }
    }
    controller.current = read;
    document.addEventListener("visibilitychange", visibilityChanged);
    void read();
    return () => {
      active = false;
      controller.current = null;
      request?.abort();
      document.removeEventListener("visibilitychange", visibilityChanged);
    };
  }, [reload, enabled, learnerColor, dataset]);

  function updateName(entry, name, revision) {
    const key = repertoireKey(entry);
    const confirmed = inFlightNames.current;
    const update = { example_line: name, name_revision: revision };
    if (confirmed && !(confirmed.get(key)?.name_revision > revision)) confirmed.set(key, update);
    setRows(prior => prior.map(row => repertoireKey(row) === key && row.name_revision <= revision
      ? { ...row, ...update } : row));
  }
  return { rows, loaded, more, busy, error, load, updateName };
}
