import React, { useEffect, useEffectEvent, useLayoutEffect, useRef, useState } from "react";
import { additionAttempt, readWorkspaceView } from "./api.js";
import { ActionMenuButton } from "./floating_actions.jsx";
import { useNotifications } from "./notifications.jsx";

const legacyJournalKey = "tempo.study.add-new";
const journalFor = dataset => legacyJournalKey + ":" + dataset;
const labels = { opening: "opening moves", tactic: "tactics" };
const retryDelays = [300, 750, 1500, 3000, 5000];
function transient(error) {
  return ["writer_busy", "study_preparing", "study_preparation_unavailable", "view_unavailable"].includes(error.code) ||
    error.name === "TimeoutError" || error instanceof TypeError || error instanceof SyntaxError || (!error.code && [502, 503, 504].includes(error.status));
}

function readPending(dataset) {
  if (!dataset) return null;
  for (const key of [journalFor(dataset), legacyJournalKey]) {
    try {
      const saved = sessionStorage.getItem(key);
      const command = JSON.parse(saved);
      if (command?.dataset === dataset && /^[0-9a-f]{32}$/.test(command.request) && Object.hasOwn(labels, command.kind)) {
        return { command, key, saved };
      }
    } catch { /* Check the other supported journal key. */ }
  }
  return null;
}

export function StudyAddNew({ day, dataset, ready, canSubmit, refreshCounts, focusRequest, needsSlot = false, onAdded }) {
  const { notify } = useNotifications();
  const [open, setOpen] = useState(false);
  const [kind, setKind] = useState("opening");
  const [quantity, setQuantity] = useState("5");
  const [entry, setEntry] = useState(() => readPending(dataset));
  const command = entry?.command;
  const [retry, setRetry] = useState(0);
  const [failed, setFailed] = useState(false);
  const [status, setStatus] = useState("");
  const current = useRef(entry);
  const needsDatasetCheck = useRef(Boolean(entry));
  const reportAdded = useEffectEvent(added => onAdded?.(added));
  const typeSelect = useRef(null);
  const focusForm = useRef(false);

  useLayoutEffect(() => {
    if (open && focusForm.current) typeSelect.current?.focus();
    focusForm.current = false;
  }, [open]);

  useEffect(() => {
    if (!command || command.dataset !== dataset) return;
    const controller = new AbortController();
    let timer;
    let inFlight = false;
    let admitted = false;
    let retries = 0;
    let parked = false;
    function schedule(delay) {
      clearTimeout(timer);
      if (!document.hidden && !controller.signal.aborted) timer = setTimeout(deliver, delay);
    }
    const path = "study/add-new";
    const receiptPath = path + "/" + command.request + "?" + new URLSearchParams({ dataset: command.dataset });
    const profileMessage = "Return to the original Study profile to confirm this addition.";

    function complete(message = "") {
      // The receipt is terminal. A later form submission gets a fresh identity.
      try {
        if (sessionStorage.getItem(entry.key) === entry.saved) sessionStorage.removeItem(entry.key);
      } catch { /* The receipt already settled. */ }
      current.current = null;
      needsDatasetCheck.current = false;
      setEntry(null);
      setFailed(false);
      setStatus(message);
      refreshCounts.current?.();
    }

    async function deliver() {
      if (inFlight || document.hidden || controller.signal.aborted || parked) return;
      inFlight = true;
      try {
        if (needsDatasetCheck.current) {
          const context = await readWorkspaceView("context", controller.signal, { key: path + "/context" });
          if (document.hidden || controller.signal.aborted) return;
          if (context?.dataset !== command.dataset) {
            parked = true;
            setFailed(true);
            setStatus(profileMessage);
            return;
          }
        }
        const reply = admitted
          ? await readWorkspaceView(receiptPath, controller.signal, { key: path + "/receipt" })
          : await additionAttempt(command, controller.signal);
        if (controller.signal.aborted) return;
        needsDatasetCheck.current = false;
        if (reply?.status === "pending") {
          admitted = true;
          retries = 0;
          setFailed(false);
          setStatus("Preparing additional cards…");
          schedule(750);
          return;
        }
        switch (reply?.status) {
          case "added": {
            if (!Number.isInteger(reply.added) || reply.added < 0 || reply.added > command.quantity) break;
            const type = reply.added === 1 && command.quantity === 1
              ? (command.kind === "opening" ? "opening move" : "tactic")
              : labels[command.kind];
            const count = reply.added === command.quantity ? reply.added : `${reply.added} of ${command.quantity}`;
            complete();
            reportAdded(reply.added);
            notify(`Added ${count} ${type}.`);
            return;
          }
          case "missing":
            // An acknowledged admission has no readable receipt. Do not spin on
            // its missing status: redeliver the same immutable identity.
            if (!admitted) break;
            admitted = false;
            throw new TypeError("Missing Study addition receipt");
          case "paused":
            complete(command.kind === "opening" ? "New opening moves are paused." : "New tactics are paused.");
            return;
          case "expired":
            complete("That study day ended. Submit again for today.");
            return;
          case "unavailable":
            complete("The queue could not prepare those cards. Submit again to try once more.");
            return;
          case "conflict":
            complete("The request no longer matches this Study queue.");
            return;
        }
        throw new TypeError("Incomplete Study addition reply");
      } catch (error) {
        if (!controller.signal.aborted) {
          const profileChanged = error.status === 409 && error.code === "stale_dataset";
          if (profileChanged) needsDatasetCheck.current = true;
          if (!profileChanged && transient(error)) {
            setFailed(false);
            setStatus("Reconnecting to confirm your addition…");
            schedule(retryDelays[Math.min(retries++, retryDelays.length - 1)]);
          } else {
            parked = true;
            setFailed(true);
            setStatus(profileChanged ? profileMessage : "The addition could not be confirmed.");
          }
        }
      } finally {
        inFlight = false;
      }
    }
    const onVisibility = () => {
      clearTimeout(timer);
      if (!document.hidden) {
        // A profile change requires rechecking context before any original command.
        if (parked && needsDatasetCheck.current) parked = false;
        void deliver();
      }
    };
    document.addEventListener("visibilitychange", onVisibility);
    void deliver();
    return () => {
      controller.abort();
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [entry, command, dataset, notify, retry, refreshCounts]);

  function submit(event, oneOpening = false) {
    event.preventDefault();
    if (current.current || !day || !dataset || !ready || !canSubmit()) return;
    const amount = oneOpening ? 1 : Number(quantity);
    if (!Number.isInteger(amount) || amount < 1 || amount > 4294967295) return;
    const request = crypto.randomUUID().replaceAll("-", "");
    const intent = { request, dataset, day, kind: oneOpening ? "opening" : kind, quantity: amount,
      ...(oneOpening ? { opening_focus: focusRequest } : {}) };
    const entry = { command: intent, key: journalFor(dataset), saved: JSON.stringify(intent) };
    try {
      sessionStorage.setItem(entry.key, entry.saved);
    } catch {
      setStatus("Tempo could not save this request for retry.");
      return;
    }
    current.current = entry;
    setStatus("Preparing additional cards…");
    setFailed(false);
    setEntry(entry);
    setOpen(false);
  }

  return <div>
    {focusRequest && needsSlot && <button type="button" disabled={!ready || !!command}
      onClick={event => submit(event, true)}>Add 1 opening slot for today</button>}
    {!focusRequest && <ActionMenuButton group="session" icon="add" aria-expanded={open}
      disabled={!day || !dataset || !!command} onClick={event => {
        focusForm.current = Boolean(event.currentTarget.closest("dialog"));
        setOpen(value => !value);
      }}>Add more today</ActionMenuButton>}
    {open && <form aria-label="Add cards for today" onSubmit={submit}>
      <label>Card type <select ref={typeSelect} value={kind} onChange={event => setKind(event.target.value)}>
        <option value="opening">Opening moves</option>
        <option value="tactic">Tactics</option>
      </select></label>
      <label>Extra cards today <input type="number" required min="1" max="4294967295" step="1"
        value={quantity} onChange={event => setQuantity(event.target.value)} /></label>
      <button type="submit" disabled={!ready}>Add cards</button>
    </form>}
    {(command || status) && <span role="status">{status || "Preparing additional cards…"}</span>}
    {command && failed && <button type="button" onClick={() => {
      setFailed(false);
      setStatus("Checking your addition…");
      setRetry(value => value + 1);
    }}>Retry addition</button>}
  </div>;
}
