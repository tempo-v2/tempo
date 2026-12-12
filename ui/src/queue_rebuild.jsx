import React, { useEffect, useRef, useState } from "react";
import { commandAttempt, readView, visibleRead } from "./api.js";
import { ProgressBar } from "./progress_bar.jsx";

const path = "settings/queue-rebuild";
const requestPattern = /^[a-f0-9]{32}$/i;
const dayPattern = /^\d{4}-\d{2}-\d{2}$/;
const stages = { preparing: "Preparing the Study queue…", publishing: "Publishing the rebuilt queue…" };
const terminal = {
  rebuilt: "Study queue rebuilt.",
  expired: "This rebuild expired. Select Rebuild queue to try again.",
  unavailable: "The queue could not be rebuilt. Select Rebuild queue to try again.",
  busy: "A queue rebuild is already running.",
};

const keyFor = dataset => "tempo.queue-rebuild:" + dataset;

function recover(dataset) {
  try {
    const entry = JSON.parse(sessionStorage.getItem(keyFor(dataset)));
    if (entry?.dataset === dataset && requestPattern.test(entry.request) && dayPattern.test(entry.day)) return entry;
  } catch {
    // Server status remains available when session storage is unavailable.
  }
  return null;
}

function settle(command) {
  try {
    if (recover(command.dataset)?.request === command.request) sessionStorage.removeItem(keyFor(command.dataset));
  } catch {
    // The server already settled the request.
  }
}

function checked(value, entry) {
  if (!dayPattern.test(value?.day) || !["idle", "missing", ...Object.keys(stages), ...Object.keys(terminal)].includes(value.state)
    || (value.state === "idle" ? value.request !== null : !requestPattern.test(value.request))
    || (["idle", "missing"].includes(value.state) ? value.request_day !== null : !dayPattern.test(value.request_day))
    || (entry && (value.request !== entry.request || (value.request_day !== null && value.request_day !== entry.day)))) {
    throw new Error("Queue rebuild status is unavailable.");
  }
  return value;
}

export function QueueRebuild() {
  const [snapshot, setSnapshot] = useState(null);
  const [error, setError] = useState("");
  const [sending, setSending] = useState(false);
  const [reload, setReload] = useState(0);
  const command = useRef(null);
  const posting = useRef(false);
  const pending = Boolean(stages[snapshot?.status.state]);

  useEffect(() => {
    if (sending) return;
    return visibleRead(async signal => {
      try {
        const { dataset } = await readView("context", signal);
        if (typeof dataset !== "string" || !dataset) throw new Error("Study dataset is unavailable.");
        const entry = command.current?.dataset === dataset ? command.current : recover(dataset);
        command.current = entry;
        const params = new URLSearchParams({ dataset });
        if (entry) params.set("request", entry.request);
        const status = checked(await readView(path + "?" + params, signal), entry);
        if (signal.aborted) return;
        if (entry && terminal[status.state]) {
          settle(entry);
          command.current = null;
        }
        if (entry && status.state === "missing" && entry.day !== status.day) {
          settle(entry);
          command.current = null;
          status.state = "expired";
        }
        setSnapshot(current => {
          const previous = current?.status;
          if (current?.dataset === dataset && status.state === "idle" && previous?.state === "rebuilt"
            && previous.request_day < status.day) {
            return { dataset, status: { ...previous, day: status.day } };
          }
          return { dataset, status };
        });
        setError("");
      } catch (failure) {
        if (!signal.aborted) setError(failure.message);
      }
    }, pending ? 1000 : undefined, { refreshOnReturn: true });
  }, [pending, sending, reload]);

  async function start() {
    if (!snapshot || posting.current || pending) return;
    const { dataset, status } = snapshot;
    const entry = command.current?.dataset === dataset ? command.current : {
      dataset, day: status.day, request: crypto.randomUUID().replaceAll("-", ""),
    };
    posting.current = true;
    command.current = entry;
    try {
      sessionStorage.setItem(keyFor(dataset), JSON.stringify(entry));
    } catch {
      // Retain the same identity in memory and use the server status on reload.
    }
    setSending(true);
    setError("");
    try {
      const next = checked(await commandAttempt(path, entry), entry);
      if (terminal[next.state]) {
        settle(entry);
        command.current = null;
      }
      setSnapshot({ dataset, status: next });
    } catch (failure) {
      setError(failure.message);
    } finally {
      posting.current = false;
      setSending(false);
    }
  }

  const status = snapshot?.status;
  const state = status?.state;
  const message = state === "rebuilt" && status.request_day !== status.day
    ? "Study queue rebuilt for " + status.request_day + "."
    : terminal[state];
  const progress = sending ? "Requesting a queue rebuild…" : stages[state];
  return <div className="queue-rebuild">
    <p>Refresh today’s Study order. Higher-priority moves can take the place of unissued moves within today’s remaining slots.</p>
    <button type="button" disabled={!snapshot || sending || pending || Boolean(error)} onClick={start}>
      {state === "missing" ? "Retry rebuild request" : "Rebuild queue"}
    </button>
    {progress && <ProgressBar label={progress} />}
    {message && <p role={state === "rebuilt" ? "status" : "alert"}>{message}</p>}
    {state === "missing" && <p role="status">The request was not found. Retry to confirm the rebuild.</p>}
    {error && <p role="alert">{error} <button type="button" onClick={() => setReload(n => n + 1)}>Reload rebuild status</button></p>}
  </div>;
}
