import { useEffect, useRef, useState } from "react";
import { api, readView } from "./api.js";

const path = "settings/opening-playback";
export const openingPlaybackSpeeds = {
  normal: { label: "Normal" },
  slow: { label: "Slow", delay: 500 },
  very_slow: { label: "Very slow", delay: 750 },
};

export function openingPlaybackDelay(speed, normalDelay) {
  return openingPlaybackSpeeds[speed]?.delay ?? normalDelay;
}

function decodeSpeed(reply) {
  if (typeof reply?.speed !== "string" || !Object.hasOwn(openingPlaybackSpeeds, reply.speed)) {
    throw new Error("Tempo returned an invalid opening playback speed.");
  }
  return reply.speed;
}

export function useOpeningPlayback(page, privateAccess) {
  const [speed, setSpeed] = useState(null);
  const [readError, setReadError] = useState("");
  const [attempt, setAttempt] = useState(0);
  const [saving, setSaving] = useState(false);
  const read = useRef(null);
  const saveInFlight = useRef(false);
  const reload = () => setAttempt(n => n + 1);

  useEffect(() => {
    if (page !== "Study" && (page !== "Settings" || privateAccess)) return;
    let active = true;
    async function refresh() {
      if (!active || document.hidden || read.current || saveInFlight.current) return;
      const request = new AbortController();
      read.current = request;
      try {
        const saved = decodeSpeed(await readView(path, request.signal));
        if (request.signal.aborted) return;
        setSpeed(saved);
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
    if (saveInFlight.current) throw new Error("A playback speed save is already in progress.");
    saveInFlight.current = true;
    setSaving(true);
    read.current?.abort();
    try {
      const saved = decodeSpeed(await api(path, { speed: next }, undefined, { requireJson: true }));
      setSpeed(saved);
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

  return { speed, readError, reload, save, saving };
}
