import React, { useEffect, useLayoutEffect, useRef, useState } from "react";
import { AUTHORING_ATTEMPT_MS, disposableAttempt } from "./api.js";
import { checkLineEditRecovery, retryLineEditCleanup, useLineEditStatus, usePendingLineEdit } from "./line_edit_journal.js";

export function BranchDelete({ dataset, target, busy, onCancel, onConfirm }) {
  const recovery = usePendingLineEdit(dataset);
  const retained = ["trim_route", "trim_branch"].includes(recovery.entry?.command.kind) ? recovery.entry : null;
  const [error, setError] = useState("");
  const [preview, setPreview] = useState(null);
  const [attempt, retry] = useState(0);
  const mounted = useRef(false);
  const section = useRef(null);
  useLayoutEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);
  const checking = useLineEditStatus(retained, {
    onSaved: () => {}, onRejected: problem => setError(problem.message), onRead: setError,
    onMissing: () => setError("Retry the pending deletion to check its outcome."),
  });
  useEffect(() => {
    if (!target || retained || document.hidden) return;
    section.current?.scrollIntoView?.({ block: "nearest" });
    const controller = new AbortController();
    setError("");
    setPreview(null);
    disposableAttempt("openings/edit", { kind: "preview_branch", ...target.command }, controller.signal, AUTHORING_ATTEMPT_MS)
      .then(value => {
        if (controller.signal.aborted) return;
        if (value?.kind !== "branch_preview" || value.revision !== target.command.revision ||
            !/^[a-f0-9]{64}$/.test(value.basis) || value.lines < 1 ||
            ![value.lines, value.removed, value.shared, value.archived].every(n => Number.isSafeInteger(n) && n >= 0))
          throw new Error("The deletion preview could not be verified.");
        setPreview(value);
      }).catch(problem => { if (!controller.signal.aborted) setError(problem.message); });
    return () => controller.abort();
  }, [target, Boolean(retained), attempt]);

  async function confirm() {
    if (busy || checking || document.hidden || (!retained && (!preview || recovery.kind !== "empty"))) return;
    const entry = retained ?? { name: target.label, command: {
      ...target.command, kind: "trim_branch", preview: preview.basis, request: crypto.randomUUID(),
    } };
    setError("");
    try { await onConfirm(entry, () => mounted.current && !document.hidden); }
    catch (problem) { if (mounted.current) setError(problem.message); }
  }
  if (recovery.kind === "cleanup") return <p role="alert">A saved line edit needs recovery cleanup.{" "}
    <button type="button" onClick={() => retryLineEditCleanup(dataset)}>Retry recovery cleanup</button></p>;
  if (recovery.kind === "unavailable") return <p role="alert">Saved line edit recovery is unavailable.{" "}
    <button type="button" onClick={checkLineEditRecovery}>Check line edit recovery again</button></p>;
  if (!target && !retained) return null;
  return <section ref={section} aria-label="Delete moves from repertoire" className="opening-delete-preview">
    <h2>{retained ? "Pending deletion" : "Delete from " + target.label + "?"}</h2>
    {retained ? <p>{retained.name}</p> : preview ? <>
      <p>This removes the move and its continuations in every move order reaching this position in this repertoire.</p>
      <dl>
        <dt>Affected lines</dt><dd>{preview.lines} ({preview.archived} archived)</dd>
        <dt>Practice positions removed</dt><dd>{preview.removed}</dd>
        <dt>Shared positions kept</dt><dd>{preview.shared}</dd>
      </dl>
    </> : !error && <p role="status">Checking affected lines…</p>}
    {error && <p role="alert">{error} {!preview && !retained && <button onClick={() => retry(n => n + 1)}>Retry preview</button>}</p>}
    {!retained && recovery.kind !== "empty" && <p role="status">Resolve the previous saved line edit before deleting moves.</p>}
    <div className="controls">
      <button type="button" disabled={busy || checking || (!retained && (!preview || recovery.kind !== "empty"))}
        onClick={confirm}>{busy || checking ? "Saving…" : retained ? "Retry deletion" : "Confirm deletion"}</button>
      {!retained && <button type="button" disabled={busy} onClick={onCancel}>Cancel</button>}
    </div>
  </section>;
}
