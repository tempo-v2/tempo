import React, { useEffect, useRef, useState } from "react";
import { ReplacementImpact } from "./replacement_impact.jsx";
import { useWorkspaceDisclosure } from "./analysis_source.js";
import { readView, visibleRead } from "./api.js";
import { pendingCardAction } from "./answer-journal.js";
import { AnnotationBoard } from "./marked_cards.jsx";
import { position } from "./board.jsx";
import { deliverLineEdit, retryLineEditCleanup, useLineEditStatus, usePendingLineEdit } from "./line_edit_journal.js";
import { authorizeCardEditor, cardAction, cardActionRejected, deliverCardAction } from "./study_card_actions.js";

export function PersonalTacticEditor({ target, onBack, onSaved }) {
  const [loaded, setDetail] = useState(null);
  const [draft, setDraft] = useState(null);
  const [ready, setReady] = useState(null);
  const [ply, setPly] = useState(0);
  const [issue, setIssue] = useState(null);
  const [pending, setPending] = useState(false);
  const [reload, setReload] = useState(0);
  const [attempt, setAttempt] = useState(null);
  const query = new URLSearchParams({ dataset: target.dataset, card: target.card, version: target.version }).toString();
  const disclosure = useWorkspaceDisclosure(ready === query && !attempt);
  const detail = loaded?.disclosure === disclosure && loaded.query === query ? loaded.view : null;
  const name = draft?.query === query ? draft.name : detail?.title;
  const pgn = draft?.query === query ? draft.pgn : loaded?.pgn;
  const mounted = useRef(false);
  const busy = useRef(false);
  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);
  useEffect(() => {
    if (attempt || ready === query) return;
    return visibleRead(async signal => {
      try {
        const saved = await pendingCardAction(target.dataset, "manage");
        if (signal.aborted) return;
        const action = saved?.action;
        if (action?.kind === "replace_tactic" &&
            action.target.card === target.card && action.target.version === target.version) {
          // Retry the exact saved payload without rendering its private PGN.
          setAttempt(saved);
          return;
        }
        setReady(query);
      } catch (error) {
        if (!signal.aborted) setIssue(error);
      }
    });
  }, [target, query, ready, attempt, reload]);
  useEffect(() => {
    if (disclosure === null) return;
    return visibleRead(async signal => {
      try {
        const view = await readView("tactics/edit?" + query, signal);
        if (!signal.aborted) {
          setDetail({ view, query, disclosure, pgn: position(view.route).pgn() });
          setIssue(null);
        }
      } catch (error) {
        if (!signal.aborted) {
          setDetail(null);
          setIssue(error);
        }
      }
    });
  }, [query, disclosure, reload]);
  async function save(event) {
    event.preventDefault();
    if (busy.current) return;
    busy.current = true;
    const command = attempt ?? cardAction(target.dataset, {
      kind: "replace_tactic", target: { card: target.card, version: target.version }, name, pgn,
    });
    setAttempt(command);
    setIssue(null);
    setPending(true);
    try {
      await deliverCardAction(command);
      if (mounted.current) onSaved();
    } catch (error) {
      if (mounted.current) {
        if (error.code === "card_answer_hidden") setDetail(null);
        setIssue(/^capture_/.test(error.code ?? "")
          ? new Error("Tempo could not verify the saved replacement.") : error);
        if (cardActionRejected(error, command.action.kind)) {
          setAttempt(null);
          if (!detail) setReload(value => value + 1);
        }
      }
    } finally {
      busy.current = false;
      if (mounted.current) setPending(false);
    }
  }
  async function unlock() {
    if (busy.current) return;
    busy.current = true;
    setPending(true);
    try {
      await authorizeCardEditor(target, issue);
      if (mounted.current) {
        setIssue(null);
        if (!detail && !attempt) setReload(value => value + 1);
      }
    } catch (error) {
      if (mounted.current) setIssue(error);
    } finally {
      busy.current = false;
      if (mounted.current) setPending(false);
    }
  }
  return <section aria-label="Edit personal puzzle">
    <h1>Edit puzzle</h1>
    {detail && <AnnotationBoard route={detail.route} ply={ply} onPly={setPly} shapes={[]} review />}
    {issue && <p role="alert">{issue.message} {!target.fromAnalysis && issue.code === "card_answer_hidden"
      ? <button disabled={pending} onClick={unlock}>End exercise and open editor</button>
      : !detail && <button onClick={() => { setIssue(null); setReload(value => value + 1); }}>Retry load</button>}</p>}
    {!detail && !attempt && !issue && <p role="status">Loading puzzle…</p>}
    {attempt && !detail && <button disabled={pending || issue?.code === "card_answer_hidden"}
      onClick={save}>Retry saved change</button>}
    {detail && <form onSubmit={save}>
      <label>Name <input value={name} maxLength={160} required disabled={pending || Boolean(attempt)}
        onChange={event => setDraft({ query, name: event.target.value, pgn })} /></label>
      <label>Solution PGN <textarea rows={8} value={pgn} required disabled={pending || Boolean(attempt)}
        onChange={event => setDraft({ query, name, pgn: event.target.value })} /></label>
      <p>Enter the solver’s move first. Changes to the solution require verification.</p>
      <button className="primary" disabled={pending}>{pending ? "Saving…" : attempt ? "Retry save" : "Save puzzle"}</button>
    </form>}
    <button disabled={pending} onClick={onBack}>Back</button>
  </section>;
}

export function DeleteOpeningCard({ target, onBack, onSaved }) {
  const [loaded, setPreview] = useState(null);
  const [attempt, setAttempt] = useState(null);
  const [pending, setPending] = useState(false);
  const [issue, setIssue] = useState(null);
  const [reload, setReload] = useState(0);
  const recovery = usePendingLineEdit(target.dataset);
  const recovered = recovery.entry?.command.kind === "remove_reply" &&
    recovery.entry.command.card === target.card ? recovery.entry : null;
  const entry = recovered ?? attempt;
  const disclosure = useWorkspaceDisclosure(!entry);
  const preview = loaded?.disclosure === disclosure && loaded.target === target ? loaded.result : null;
  const mounted = useRef(false);
  const busy = useRef(false);
  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);
  useEffect(() => {
    if (disclosure === null) return;
    const query = new URLSearchParams({ dataset: target.dataset, card: target.card, version: target.version });
    return visibleRead(async signal => {
      try {
        const result = await readView("openings/removal-preview?" + query, signal);
        if (!signal.aborted) {
          setPreview({ disclosure, target, result });
          setIssue(null);
        }
      } catch (error) {
        if (!signal.aborted) {
          setPreview(null);
          setIssue(error);
        }
      }
    });
  }, [target, disclosure, reload]);
  const checking = useLineEditStatus(entry, {
    onSaved, onRead: message => setIssue(message || null),
    onRejected: error => { setAttempt(null); setPreview(null); setIssue(error); },
    onMissing: () => setIssue("The removal has no status yet. Retry the saved request."),
  });
  async function remove() {
    if (busy.current || (!entry && !preview)) return;
    const command = entry ?? { name: target.title || "Opening card", command: {
      kind: "remove_reply", dataset: target.dataset, card: target.card,
      preview: preview.basis, request: crypto.randomUUID(),
    } };
    busy.current = true;
    setAttempt(command);
    setPending(true);
    setIssue(null);
    try {
      const result = await deliverLineEdit(command);
      if (mounted.current && result.kind === "removed") onSaved();
    } catch (error) {
      if (mounted.current) {
        setIssue(error);
        if (["stale_opening_edit", "invalid_opening_edit"].includes(error.code)) {
          setAttempt(null);
          setPreview(null);
        }
      }
    } finally {
      busy.current = false;
      if (mounted.current) setPending(false);
    }
  }
  async function unlock() {
    if (busy.current) return;
    busy.current = true;
    setPending(true);
    try {
      await authorizeCardEditor(target, issue);
      if (mounted.current) { setIssue(null); setReload(value => value + 1); }
    } catch (error) {
      if (mounted.current) setIssue(error);
    } finally {
      busy.current = false;
      if (mounted.current) setPending(false);
    }
  }
  return <section aria-label="Delete opening card">
    <h1>Delete opening card</h1>
    {issue && <p role="alert">{issue.message ?? issue} {!entry && (!target.fromAnalysis && issue.code === "card_answer_hidden"
      ? <button disabled={pending} onClick={unlock}>End exercise and open preview</button>
      : <button onClick={() => { setIssue(null); setReload(value => value + 1); }}>Reload preview</button>)}</p>}
    {!preview && !issue && !entry && <p role="status">Preparing repertoire preview…</p>}
    {preview && <>
      <p>{preview.affected.length} saved {preview.affected.length === 1 ? "line" : "lines"} affected.
        {" "}{preview.removed_cards} Study {preview.removed_cards === 1 ? "card leaves" : "cards leave"} the repertoire.</p>
      {preview.affected.length > 0 && <ReplacementImpact key={preview.basis} sortable={false}
        impact={preview.affected.map(({ name, route, keep }, id) => {
          const moves = position(route).history();
          return { id, name, before: moves.join(" "),
            after: keep === null ? "Archive entire line" : `Keep ${moves.slice(0, keep).join(" ")}` };
        })} />}
    </>}
    {checking && <p role="status">Saving repertoire changes…</p>}
    {recovery.kind === "cleanup" && <button onClick={() => retryLineEditCleanup(target.dataset)}>Retry recovery cleanup</button>}
    {(preview || entry) && <button className="primary" disabled={pending || checking || recovery.kind === "cleanup"}
      onClick={remove}>{entry ? "Retry deletion" : "Confirm delete from repertoire"}</button>}
    <button disabled={pending} onClick={onBack}>{entry ? "Back to marked cards" : "Cancel"}</button>
  </section>;
}
