import { useEffect, useRef, useState } from "react";
import { api, readView } from "./api.js";

const path = "settings/opening-playback";
export const openingPause = { min: 100, max: 750, step: 25 };

function decodeDelay(reply) {
  const delay = reply?.delay_ms;
  if (!Number.isInteger(delay) || delay < openingPause.min || delay > openingPause.max ||
      delay % openingPause.step !== 0) {
    throw new Error("Tempo returned an invalid opening move pause.");
  }
  return delay;
}

export function useOpeningPlayback(page, privateAccess) {
  const [delay, setDelay] = useState(null);
  const [readError, setReadError] = useState("");
  const [attempt, setAttempt] = useState(0);
  const [saving, setSaving] = useState(false);
  const read = useRef(null);
  const saveInFlight = useRef(false);
  const reload = () => setAttempt(n => n + 1);

  useEffect(() => {
    if (page !== "Study" && page !== "Drill" && (page !== "Settings" || privateAccess)) return;
    let active = true;
    async function refresh() {
      if (!active || document.hidden || read.current || saveInFlight.current) return;
      const request = new AbortController();
      read.current = request;
      try {
        const saved = decodeDelay(await readView(path, request.signal));
        if (request.signal.aborted) return;
        setDelay(saved);
        setReadError("");
      } catch (error) {
        if (!request.signal.aborted) setReadError(error.message);
      } finally {
        if (read.current === request) read.current = null;
        if (request.signal.aborted) void refresh();
      }
    }
    function onVisibility() {
      if (document.hidden) read.current?.abort();
      else void refresh();
    }
    void refresh();
    window.addEventListener("focus", refresh);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      active = false;
      read.current?.abort();
      read.current = null;
      window.removeEventListener("focus", refresh);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [page, privateAccess, attempt]);

  async function save(next) {
    if (saveInFlight.current) throw new Error("An opening move pause save is already in progress.");
    saveInFlight.current = true;
    setSaving(true);
    read.current?.abort();
    try {
      const saved = decodeDelay(await api(path, { delay_ms: next }, undefined, { requireJson: true }));
      setDelay(saved);
      setReadError("");
    } catch (error) {
      // An interrupted response can leave the write committed. Read it back.
      reload();
      throw error;
    } finally {
      saveInFlight.current = false;
      setSaving(false);
    }
  }

  return { delay, readError, reload, save, saving };
}
