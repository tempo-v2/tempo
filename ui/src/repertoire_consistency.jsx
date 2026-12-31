import { PracticePair, savedPractice } from "./contrast.jsx";
import React, { useEffect, useLayoutEffect, useRef, useState } from "react";
import { api, commandAttempt, readView, readWorkspaceView, visibleOpeningReport, visibleRead } from "./api.js";
import { useNotifications } from "./notifications.jsx";
import { PositionAnalysis } from "./opening_workspace.jsx";
import { TempoDataTable } from "./tempo_data_table.jsx";
import { ReplacementImpact } from "./replacement_impact.jsx";
import { repertoireKey, useRepertoirePages } from "./repertoire_pages.js";

const endpoint = "openings/consistency/";
const journal = "tempo-opening-reply-save:";
const saveEvent = "tempo-opening-reply-save-changed";
const engineBatch = 8;
const terminalSaveErrors = new Set([
  "invalid_repertoire_review", "stale_repertoire_review", "replacement_over_budget",
  "replacement_preview_unavailable", "review_source_would_disappear",
]);

const pairKey = ({ address }) => address.positions.join("/");
const replyNames = pair => pair.replies.map(reply => reply.san).join(" and ");
const canCompare = pair => pair.replies.every(reply => reply.cross_san);
const selectedMove = (pair, i) => pair.replies[i].san;
const validTarget = target => typeof target?.card === "string" && Boolean(target.card) &&
  typeof target.version === "string" && Boolean(target.version);
const sameTarget = (first, second) => validTarget(first) && validTarget(second) && first.card === second.card && first.version === second.version;

function pendingSave(dataset) {
  const value = localStorage.getItem(journal + dataset);
  return value && JSON.parse(value);
}

async function journalSave(dataset, change) {
  return navigator.locks.request(journal + dataset, () => {
    const current = pendingSave(dataset);
    const next = change(current);
    if (current === next) return false;
    if (next) localStorage.setItem(journal + dataset, JSON.stringify(next));
    else localStorage.removeItem(journal + dataset);
    window.dispatchEvent(new Event(saveEvent));
    return true;
  });
}

function timed(signal, millis) {
  return AbortSignal.any([signal, AbortSignal.timeout(millis)]);
}

function scoreText(score, color) {
  if (score.kind === "mate") {
    return score.winner === color ? `Mate in ${score.moves}` : `Mated in ${score.moves}`;
  }
  const points = score.white * (color === "white" ? 1 : -1) / 100;
  return `${points > 0 ? "+" : ""}${points.toFixed(2)}`;
}

function recommendation(evidence) {
  return evidence?.assessment?.kind === "prefer" ? evidence.assessment.keep : null;
}

function priority(evidence) {
  const keep = recommendation(evidence);
  if (keep === null) return -Infinity;
  return evidence.boards[1 - keep].gain_cp ?? Infinity;
}

function assessmentLabel(pair, evidence) {
  const keep = recommendation(evidence);
  if (keep !== null) return `Consider ${selectedMove(pair, keep)} in both`;
  if (!canCompare(pair)) return "A saved reply is illegal on the other board";
  if (evidence?.assessment?.kind === "each_favors_own") return "Each position favors its current reply";
  if (evidence?.status === "compared") return "No clear shared reply";
  if (evidence?.status === "busy") return "Stockfish is busy";
  if (evidence?.status === "unavailable") return "Stockfish unavailable";
  return "Stockfish unchecked";
}

function PositionEvaluations({ board, reply, color, index }) {
  const rows = [
    { role: "Saved", move: reply.san, score: board.saved.score },
    { role: "From other position", move: reply.cross_san, score: board.alternative.score },
    { role: "Best legal move", move: board.best_san, score: board.best },
  ];
  return <>
    <TempoDataTable label={`Position ${index + 1} evaluations`} rows={rows} rowKey={row => row.role}
      maxRows={20} columnOrder={["move", "role", "score"]} columns={{
        move: { label: "Move", render: row => row.move },
        role: { label: "Role", render: row => row.role },
        score: { label: "Evaluation", render: row => scoreText(row.score, color) },
      }} />
    {board.gain_cp !== null && <p>Change in evaluation{" "}
      {board.gain_cp > 0 ? "+" : ""}{(board.gain_cp / 100).toFixed(2)}</p>}
  </>;
}

function ReviewPair({ pair, practise, evidence, analyze, analyzing, keepBoth, save, saveDisabled, onAuthor, reportAuthorized, authorized, verifiedRoutes, onDisclosureLost }) {
  const { color, dataset, repertoire } = pair.address.basis.selection;
  const [activePosition, setActivePosition] = useState(null);
  const [routes, setRoutes] = useState(null);
  const [routesError, setRoutesError] = useState("");
  const [routeAttempt, setRouteAttempt] = useState(0);
  const [preview, setPreview] = useState(null);
  const [previewError, setPreviewError] = useState("");
  const [previewing, setPreviewing] = useState(false);
  const reviewing = useRef(null);
  const authoring = useRef(null);
  const [authoringError, setAuthoringError] = useState("");
  const activeKey = pairKey(pair);

  useEffect(() => {
    if (!authorized || verifiedRoutes) return;
    return visibleRead(async signal => {
      setRoutesError("");
      try {
        const result = await api(endpoint + "routes", pair.address, timed(signal, 3000), { requireJson: true });
        if (!signal.aborted) setRoutes(result);
      } catch (error) {
        if (!signal.aborted) {
          if (["repertoire_reply_withheld", "stale_repertoire_review"].includes(error.code)) onDisclosureLost(error);
          else setRoutesError(error.message);
        }
      }
    });
  }, [pair, routeAttempt, authorized, verifiedRoutes]);

  useEffect(() => {
    function visibilityChanged() {
      if (document.hidden) { reviewing.current?.abort(); authoring.current?.abort(); }
    }
    document.addEventListener("visibilitychange", visibilityChanged);
    return () => {
      reviewing.current?.abort();
      authoring.current?.abort();
      document.removeEventListener("visibilitychange", visibilityChanged);
    };
  }, [pair]);

  async function authorPosition(index, draft) {
    if (!onAuthor || document.hidden || saveDisabled) return;
    authoring.current?.abort();
    const request = new AbortController();
    authoring.current = request;
    setAuthoringError("");
    try {
      const result = await api(endpoint + "routes", pair.address, timed(request.signal, 3000), { requireJson: true });
      if (request.signal.aborted || document.hidden || authoring.current !== request) return;
      if (!Array.isArray(result.targets) || result.targets.length !== 2 || !result.targets.every(validTarget)) {
        throw new Error("The saved pair could not be verified. Scan again.");
      }
      onAuthor({ ...result.targets[index], dataset }, draft, index);
    } catch (error) {
      if (!request.signal.aborted) {
        setAuthoringError(error.message);
        if (["repertoire_reply_withheld", "stale_repertoire_review"].includes(error.code)) onDisclosureLost(error);
      }
    } finally { if (authoring.current === request) authoring.current = null; }
  }

  async function previewMove(keep) {
    if (reviewing.current || document.hidden) return;
    const request = new AbortController();
    reviewing.current = request;
    setPreview(null);
    setPreviewError("");
    setPreviewing(true);
    try {
      const result = await api(endpoint + "preview", { address: pair.address, keep },
        timed(request.signal, 3000), { requireJson: true });
      if (!request.signal.aborted && !document.hidden) setPreview(result);
    } catch (error) {
      if (!request.signal.aborted) setPreviewError(error.message);
    } finally {
      reviewing.current = null;
      setPreviewing(false);
    }
  }

  useLayoutEffect(() => {
    if (!reportAuthorized) { reviewing.current?.abort(); setPreview(null); setPreviewError(""); }
  }, [reportAuthorized]);
  useLayoutEffect(() => {
    if (!authorized) { authoring.current?.abort(); setRoutes(null); setAuthoringError(""); }
  }, [authorized]);
  const visibleRoutes = verifiedRoutes ?? routes;
  const preferred = recommendation(evidence);
  return <section className={authorized ? "repertoire-review-pair" : undefined} aria-label={authorized ? "Selected position pair" : undefined}>
    {authorized && <h3>{assessmentLabel(pair, evidence)}</h3>}
    <div className="repertoire-review-boards">
      {pair.replies.map((reply, index) => {
        const board = evidence?.boards?.[index];
        return <article key={pair.address.positions[index]}>
          {authorized && <h4>Position {index + 1} · Saved reply {reply.san}</h4>}
          <PositionAnalysis fen={reply.fen} color={color} dataset={dataset} book={{ id: repertoire, color }}
            identity={activeKey + "/" + index} active={activePosition === index} authorized={authorized}
            onAuthor={onAuthor && !saveDisabled ? draft => authorPosition(index, draft) : undefined}
            onOpen={() => setActivePosition(activePosition === index ? null : index)} />
          {authorized && <><p>{visibleRoutes?.lines[index] ?? (visibleRoutes?.limited ? "Saved route search limit reached"
            : visibleRoutes || routesError ? "Saved route unavailable" : "Loading saved route…")}</p>
          {board ? <>
            <PositionEvaluations board={board} reply={reply} color={color} index={index} />
            <small>Stockfish depth {evidence.depth} · Scores from {color === "white" ? "White" : "Black"}’s side</small>
            <details><summary>Engine lines</summary>
              <p>{board.saved.variation}</p><p>{board.alternative.variation}</p>
            </details>
          </> : reply.cross_san && <p>Other reply here · {reply.cross_san}</p>}</>}
        </article>;
      })}
    </div>
    {authorized && <>{authoringError && <p role="alert">{authoringError}</p>}
    {routesError && <p className="error" role="alert">{routesError}{" "}
      <button onClick={() => setRouteAttempt(value => value + 1)}>Retry saved routes</button>
    </p>}</>}
    {reportAuthorized && <><div className="repertoire-review-actions">
      {practise && <button onClick={practise} disabled={saveDisabled}>Practise this pair</button>}
      <button onClick={keepBoth} disabled={saveDisabled}>Keep both replies</button>
      {canCompare(pair) && evidence?.status !== "compared" &&
        <button onClick={analyze} disabled={analyzing}>Check this pair with Stockfish</button>}
      {pair.replies.map((reply, keep) => pair.replies[1 - keep].cross_san &&
        <button key={keep} onClick={() => previewMove(keep)}
          disabled={previewing || saveDisabled}
          className={preferred === keep ? "primary" : undefined}>
          Preview {reply.san} in both
        </button>)}
    </div>
    {previewing && <p role="status">Preparing replacement preview…</p>}
    {previewError && <p className="error" role="alert">{previewError}</p>}
    {preview && <section aria-label="Replacement preview">
      <h4>Use {selectedMove(pair, preview.edit.keep)} in both positions</h4>
      <p>{preview.impact.length} saved {preview.impact.length === 1 ? "line changes" : "lines change"}.</p>
      <ReplacementImpact impact={preview.impact} />
      {preview.over_budget && <p>This edit exceeds the atomic save limit.</p>}
      <button className="primary" disabled={preview.over_budget || saveDisabled}
        onClick={() => save({ command: preview.command, edit: preview.edit })}>Confirm and save</button>{" "}
      <button disabled={saveDisabled} onClick={() => setPreview(null)}>Cancel preview</button>
    </section>}</>}
  </section>;
}

// Offers belong to one visible scan page in its original address order.
// Sorting, selecting and keeping pairs do not start another lookup.
function usePracticeOffers(report) {
  const [offers, setOffers] = useState(null);
  useEffect(() => {
    setOffers(null);
    if (!report) return;
    return visibleRead(async signal => {
      const { selection, pairs } = report;
      try {
        const result = await api(endpoint + "offers", {
          selection, addresses: pairs.map(pair => pair.address),
        }, timed(signal, 3000), { requireJson: true });
        if (signal.aborted || document.hidden || !Array.isArray(result?.available) ||
            !Array.isArray(result.cross_pairs) || result.cross_pairs.length > 24) return;
        const cross = result.cross_pairs.filter(offer => {
          const scope = offer?.address?.selection;
          return scope?.dataset === selection.dataset && scope.repertoire === selection.repertoire &&
            scope.color === selection.color && typeof offer.address.contrast_id === "string" &&
            (offer.other_label == null || typeof offer.other_label === "string");
        });
        const eligible = new Set(result.available.filter(Number.isInteger).map(index => pairs[index]));
        setOffers({ report, eligible, cross });
      } catch {
        // Missing practice never withholds the authored comparison or its actions.
      }
    });
  }, [report]);
  return offers?.report === report ? offers : null;
}

export function RepertoireConsistency({ onCreate, renderEditor, overlayOpen } = {}) {
  const { notify } = useNotifications();
  const repertoires = useRepertoirePages();
  const [dataset, setDataset] = useState("");
  const [contextAttempt, setContextAttempt] = useState(0);
  const [contextError, setContextError] = useState("");
  const [contextFresh, setContextFresh] = useState(false);
  const [resuming, setResuming] = useState(false);
  const [verified, setVerified] = useState(null);
  const [refusal, setRefusal] = useState(null);
  const [staleReport, setStaleReport] = useState(null);
  const disclosure = useRef(null);
  const [refreshError, setRefreshError] = useState("");
  const [verificationAttempt, retryVerification] = useState(0);
  const [selection, setSelection] = useState("");
  const [practice, setPractice] = useState(null);
  const [report, setReport] = useState(null);
  const [authorEditor, setAuthorEditor] = useState(null);
  const [selected, setSelected] = useState("");
  const [pairSort, setPairSort] = useState(null);
  const [kept, setKept] = useState([]);
  const [evidence, setEvidence] = useState({});
  const [scanning, setScanning] = useState(false);
  const [analyzing, setAnalyzing] = useState(false);
  const [saving, setSaving] = useState(false);
  const [pending, setPending] = useState(null);
  const [error, setError] = useState("");
  const scanRequest = useRef(null);
  const engineRequest = useRef(null);
  const savingRef = useRef(false);
  const activeDataset = useRef(dataset);
  useLayoutEffect(() => {
    activeDataset.current = dataset;
    return () => { activeDataset.current = null; };
  }, [dataset]);

  useEffect(() => visibleRead(async signal => {
    setContextError("");
    setContextFresh(false);
    try {
      const context = await readView("context", signal);
      if (!context?.dataset) throw new Error("Repertoire review context is unavailable.");
      if (signal.aborted) return;
      if (activeDataset.current && activeDataset.current !== context.dataset) { clearReport(); setSelection(""); }
      setPractice(savedPractice(context.dataset));
      setDataset(context.dataset);
      setContextFresh(true);
    } catch (failure) {
      if (!signal.aborted) setContextError(failure.message);
    }
  }, undefined, { refreshOnReturn: true }), [contextAttempt]);

  useEffect(() => {
    function refresh() {
      if (!dataset) return;
      try {
        setPending(pendingSave(dataset));
      } catch (failure) {
        setError(failure.message);
      }
    }
    window.addEventListener("storage", refresh);
    window.addEventListener(saveEvent, refresh);
    refresh();
    return () => {
      window.removeEventListener("storage", refresh);
      window.removeEventListener(saveEvent, refresh);
    };
  }, [dataset]);

  useEffect(() => {
    function cancelReads() {
      scanRequest.current?.abort();
      engineRequest.current?.abort();
    }
    function visibilityChanged() {
      if (document.hidden) { cancelReads(); setContextFresh(false); setResuming(true); setVerified(null); setRefusal(null); }
    }
    document.addEventListener("visibilitychange", visibilityChanged);
    return () => {
      cancelReads();
      document.removeEventListener("visibilitychange", visibilityChanged);
    };
  }, []);

  const repertoire = repertoires.rows.find(entry => repertoireKey(entry) === selection);
  const pairs = (report?.pairs ?? []).filter(pair => !kept.includes(pairKey(pair))).sort((a, b) =>
    priority(evidence[pairKey(b)]) - priority(evidence[pairKey(a)]) || a.distance - b.distance);
  const currentCandidate = pairs.find(pair => pairKey(pair) === selected) ?? pairs[0];
  const current = currentCandidate?.address.basis.selection.dataset === dataset ? currentCandidate : null;
  const unchecked = pairs.filter(pair => canCompare(pair) && evidence[pairKey(pair)]?.status !== "compared");
  const [confirmed, setConfirmed] = useState(null);
  const display = authorEditor ?? report;
  const verificationError = refusal?.pair === current ? refusal.message : "";
  function refuseDetail(failure) {
    setVerified(null);
    setResuming(true);
    setRefusal({ pair: current, message: failure.message || "Saved pair authorization is unavailable." });
    if (failure.code === "stale_repertoire_review") setStaleReport(report);
    // A refusal can also race a new protected answer. Recheck the page basis
    // before showing any rows, without requesting the refused route again.
    if (failure.code === "repertoire_reply_withheld" && !authorEditor) disclosure.current?.invalidate();
  }
  // One visible disclosure read at a time. Never poll the similarity search,
  // engine, preview or save. Rebuild the page only on a changed basis.
  useLayoutEffect(() => {
    if (!report || practice || !contextFresh || report.selection.dataset !== dataset) return;
    let checkedBasis = report.disclosure_basis;
    let retry;
    function hide() {
      engineRequest.current?.abort();
      setConfirmed(null);
      setVerified(null);
    }
    const subscription = visibleOpeningReport(async signal => {
      try {
        const state = await readWorkspaceView(endpoint + "disclosure", signal);
        if (signal.aborted || document.hidden) return;
        if (state?.dataset !== dataset || typeof state.disclosure_basis !== "string" || !state.disclosure_basis) {
          throw new Error("Saved reply disclosure unavailable.");
        }
        if (state.disclosure_basis === checkedBasis) {
          retry = undefined;
          setRefreshError("");
          setConfirmed(display);
          return;
        }
        hide();
        setEvidence({});
        // An open editor must keep its draft and verify its original pair.
        if (authorEditor) {
          setResuming(true);
          checkedBasis = state.disclosure_basis;
          setConfirmed(authorEditor);
          setRefusal(null);
          retryVerification(count => count + 1);
          return;
        }
        // Only a still-changed basis can retry. Reuse the single visible
        // disclosure loop, with 5, 10, then at most 20 seconds between attempts.
        if (retry?.basis !== state.disclosure_basis) retry = undefined;
        if (retry && Date.now() < retry.after) return;
        let result;
        try {
          result = await readWorkspaceView(endpoint + "scan", signal, {
            data: { selection: report.selection, after: report.after }, timeoutMs: 3000,
          });
        } catch (failure) {
          if (!signal.aborted) {
            const transient = failure.status >= 500 || [408, 429].includes(failure.status) ||
              failure.name === "TimeoutError" || failure instanceof TypeError;
            const delay = Math.min((retry?.delay ?? 2500) * 2, 20000);
            retry = { basis: state.disclosure_basis, delay, after: transient ? Date.now() + delay : Infinity };
            setRefreshError(failure.message);
          }
          return;
        }
        if (signal.aborted || document.hidden || result?.disclosure_basis !== state.disclosure_basis) return;
        setResuming(false);
        setRefusal(null);
        setRefreshError("");
        setReport({ ...result, selection: report.selection, after: report.after });
      } catch {
        if (!signal.aborted) hide();
      }
    }, 5000, hide);
    disclosure.current = subscription;
    return () => { disclosure.current = null; subscription.stop(); };
  }, [report, dataset, contextFresh, practice, authorEditor, display]);
  // The disclosure read authorizes scan rows independently of the selected
  // historical lead-in. A stale repertoire revision invalidates the whole page.
  const reportAuthorized = contextFresh && !document.hidden && confirmed === display && report !== staleReport;
  const authorized = reportAuthorized && (!resuming || verified?.pair === current);
  const offers = usePracticeOffers(reportAuthorized && !practice && !authorEditor &&
    report?.selection.dataset === dataset ? report : null);
  useEffect(() => {
    if (practice || !resuming || !contextFresh || document.hidden || confirmed !== display) return;
    if (!current) { setResuming(false); return; }
    if (verificationError) return;
    const request = new AbortController();
    const cancel = () => { if (document.hidden) request.abort(); };
    document.addEventListener("visibilitychange", cancel);
    setRefusal(null);
    void (async () => {
      try {
        const routes = await api(endpoint + "routes", current.address, timed(request.signal, 3000), { requireJson: true });
        if (request.signal.aborted || document.hidden) return;
        if (!Array.isArray(routes.lines) || routes.lines.length !== 2 || !Array.isArray(routes.targets) ||
            routes.targets.length !== 2 || !routes.targets.every(validTarget)) throw new Error("Saved pair authorization is unavailable.");
        setStaleReport(null);
        setVerified({ pair: current, routes });
      } catch (failure) {
        if (!request.signal.aborted) refuseDetail(failure);
      }
    })();
    return () => { request.abort(); document.removeEventListener("visibilitychange", cancel); };
  }, [practice, resuming, contextFresh, current, verificationAttempt, confirmed, display, verificationError]);

  function leaveDetail() {
    setResuming(false);
    setVerified(null);
    setRefusal(null);
  }

  function clearReport() {
    setStaleReport(null);
    setRefreshError("");
    leaveDetail();
    setAuthorEditor(null);
    engineRequest.current?.abort();
    setConfirmed(null);
    setReport(null);
    setSelected("");
    setEvidence({});
    setKept([]);
  }

  async function scan(after = null) {
    if (!repertoire || !dataset || scanRequest.current || document.hidden) return;
    const request = new AbortController();
    scanRequest.current = request;
    if (!after) setPairSort(null);
    clearReport();
    setError("");
    setScanning(true);
    try {
      const scope = { dataset, repertoire: repertoire.id, color: repertoire.color };
      const result = await readWorkspaceView(endpoint + "scan", request.signal, {
        data: { selection: scope, after }, timeoutMs: 3000,
      });
      if (request.signal.aborted || document.hidden) return;
      setReport({ ...result, selection: scope, after });
      setSelected(result.pairs[0] ? pairKey(result.pairs[0]) : "");
    } catch (failure) {
      if (!request.signal.aborted) {
        if (failure.code === "stale_repertoire_review") setContextAttempt(count => count + 1);
        setError(failure.message);
      }
    } finally {
      scanRequest.current = null;
      setScanning(false);
    }
  }

  async function compare(batch) {
    if (!batch.length || engineRequest.current || document.hidden) return;
    const request = new AbortController();
    engineRequest.current = request;
    setAnalyzing(true);
    setError("");
    try {
      for (const pair of batch) {
        request.signal.throwIfAborted();
        const result = await api(endpoint + "engine", pair.address, timed(request.signal, 10500), { requireJson: true });
        if (request.signal.aborted || document.hidden) return;
        setEvidence(previous => ({ ...previous, [pairKey(pair)]: result }));
        if (result.status === "busy" || result.status === "unavailable") break;
      }
    } catch (failure) {
      if (!request.signal.aborted) setError(failure.message);
    } finally {
      engineRequest.current = null;
      setAnalyzing(false);
    }
  }

  async function save(command) {
    if (!dataset || savingRef.current) return;
    savingRef.current = true;
    setSaving(true);
    setError("");
    try {
      const serialized = JSON.stringify(command);
      const matches = current => JSON.stringify(current) === serialized;
      const currentDataset = () => activeDataset.current === dataset;
      const settle = () => journalSave(dataset, current => matches(current) ? null : current);
      await journalSave(dataset, current => {
        if (current && !matches(current)) {
          throw new Error("Resolve the existing repertoire save before confirming another edit.");
        }
        return current ?? command;
      });
      if (!currentDataset()) return;
      let accepted;
      try {
        accepted = await commandAttempt(endpoint + "save", command);
      } catch (failure) {
        if (terminalSaveErrors.has(failure.code)) {
          if (await settle() && currentDataset()) clearReport();
        }
        throw failure;
      }
      if (accepted?.command !== command.command) throw new Error("Save confirmation was incomplete. Retry the same save.");
      if (await settle() && currentDataset()) {
        clearReport();
        notify("Repertoire change saved. Scan again to see the updated replies.");
      }
    } catch (failure) {
      if (activeDataset.current === dataset) setError(failure.message);
    } finally {
      savingRef.current = false;
      setSaving(false);
    }
  }

  function practise(address) {
    engineRequest.current?.abort();
    setConfirmed(null);
    setPractice({ dataset, request: crypto.randomUUID(), address });
  }

  if (practice && practice.dataset === dataset && contextFresh) {
    return <PracticePair start={practice} overlayOpen={overlayOpen} onClose={() => { setPractice(null); setVerified(null); setResuming(true); }} />;
  }
  if (authorEditor && authorEditor.target.dataset === dataset && renderEditor) {
    const targetChanged = verified?.pair === current && !sameTarget(verified.routes.targets[authorEditor.index], authorEditor.target);
    const editorAuthorized = authorized && !targetChanged;
    return <>{renderEditor(authorEditor.target, {
      analysisDraft: authorEditor.draft, authorized: editorAuthorized,
      onCancel: () => setAuthorEditor(null),
      onSaved: () => clearReport(),
    })}
      {!editorAuthorized && !document.hidden && <section aria-label="Recheck comparison editor">
        <p role={contextError || verificationError || targetChanged ? "alert" : "status"}>
          {contextError || verificationError || (targetChanged ? "The saved reply changed. Return to comparison to reopen it." : "Rechecking saved position disclosure…")}
        </p>
        {contextError && <button onClick={() => setContextAttempt(count => count + 1)}>Retry context</button>}
        {verificationError && <button onClick={() => setRefusal(null)}>Retry saved pair</button>}
        <button onClick={() => setAuthorEditor(null)}>Back to comparison</button>
      </section>}
    </>;
  }

  return <section aria-label="Review similar positions">
    <h1>Review similar positions</h1>
    <p>Find similar positions where you saved different replies. Use Stockfish to check whether either reply works in both positions.</p>
    {repertoires.loaded && !repertoires.rows.length && <p>Save an opening first. {onCreate && <button onClick={onCreate}>Create a line</button>}</p>}
    <div className="repertoire-review-actions">
      <label htmlFor="repertoire-review-choice">Repertoire</label>
      <select id="repertoire-review-choice" value={selection} disabled={scanning || saving || Boolean(pending)}
        onChange={event => { setSelection(event.target.value); clearReport(); setError(""); }}>
        <option value="">Choose a repertoire</option>
        {repertoires.rows.map(entry => <option key={repertoireKey(entry)} value={repertoireKey(entry)}>
          {entry.color === "white" ? "White" : "Black"} · {entry.example_line}
        </option>)}
      </select>
      <button className="primary" disabled={!contextFresh || !dataset || !repertoire || scanning || saving || Boolean(pending)}
        onClick={() => scan()}>{scanning ? "Scanning…" : "Scan repertoire"}</button>
      {repertoires.more && <button disabled={repertoires.busy} onClick={() => repertoires.load(true)}>More repertoires</button>}
    </div>
    {repertoires.error && <p className="error" role="alert">{repertoires.error.message}{" "}
      <button disabled={repertoires.busy} onClick={() => repertoires.load(repertoires.error.append)}>Retry repertoires</button>
    </p>}
    {contextError && <p className="error" role="alert">{contextError}{" "}
      <button onClick={() => setContextAttempt(count => count + 1)}>Retry context</button>
    </p>}
    {error && <p className="error" role="alert">{error}</p>}
    {pending && <p role="status">{saving ? "Saving repertoire change…" : "A repertoire save is awaiting confirmation. "}
      {!saving && <button onClick={() => save(pending)}>Retry the same save</button>}
    </p>}
    {refreshError && <p role="alert">{refreshError}</p>}
    {report && !authorized && !refreshError && <p role="status">{verificationError || "Rechecking saved position disclosure…"}{" "}
      {verificationError && <button onClick={() => setRefusal(null)}>Retry saved pair</button>}
    </p>}
    {report && <>
      {reportAuthorized && <div className="repertoire-review-actions">
        <p>{report.matches === 0 ? `No different replies among similar positions within this repertoire (${report.positions} saved positions).`
          : `${report.matches} ${report.matches === 1 ? "pair uses" : "pairs use"} different replies across ${report.positions} saved positions.`}
        </p>
        {report.next && <button disabled={saving || Boolean(pending)}
          onClick={() => scan(report.next)}>More position pairs</button>}
        {unchecked.length > 0 && <button disabled={analyzing} onClick={() => compare(unchecked.slice(0, engineBatch))}>
          {analyzing ? "Checking with Stockfish…" : `Check ${Math.min(engineBatch, unchecked.length)} ${Math.min(engineBatch, unchecked.length) === 1 ? "pair" : "pairs"} with Stockfish`}
        </button>}
      </div>}
      {reportAuthorized && offers?.cross.length > 0 && <section aria-label="Across repertoires">
        <h2>Across repertoires</h2>
        <p>Compare this repertoire with another one for the same color. Both moves stay hidden until you answer.</p>
        <div className="repertoire-review-actions">
          {offers.cross.map(({ address, other_label }, index) =>
            <button key={address.contrast_id} disabled={saving || Boolean(pending)} onClick={() => practise(address)}>
              Practise pair {index + 1}{other_label && " · " + other_label}
            </button>)}
        </div>
      </section>}
      {current ? <div className="repertoire-review-layout">
        {reportAuthorized && <TempoDataTable label="Position pairs" rows={pairs} rowKey={pairKey}
          maxRows={24} sortBy={pairSort} onSortChange={setPairSort}
          columnOrder={["replies", "distance", "assessment"]} columns={{
            replies: { label: "Replies",
              compare: (a, b) => replyNames(a).localeCompare(replyNames(b)),
              render: pair => <button type="button" aria-pressed={pair === current}
                onClick={() => {
                  if (pair !== current) leaveDetail();
                  setSelected(pairKey(pair));
                }}>{replyNames(pair)}</button> },
            distance: { label: "Distance", compare: (a, b) => a.distance - b.distance, render: pair => pair.distance },
            assessment: { label: "Assessment", render: pair => assessmentLabel(pair, evidence[pairKey(pair)]) },
          }} />}
        <ReviewPair practise={offers?.eligible.has(current) ? () => practise(current.address) : null} key={pairKey(current)} pair={current} evidence={evidence[pairKey(current)]}
          reportAuthorized={reportAuthorized} authorized={authorized} verifiedRoutes={verified?.pair === current ? verified.routes : null}
          onDisclosureLost={refuseDetail}
          analyzing={analyzing} analyze={() => compare([current])} save={save}
          saveDisabled={saving || Boolean(pending)}
          onAuthor={renderEditor && ((target, draft, index) => { if (activeDataset.current === target.dataset) setAuthorEditor({ target, draft, index }); })}
          keepBoth={() => { leaveDetail(); setKept(previous => [...previous, pairKey(current)]); }} />
      </div> : authorized && kept.length > 0 && <p role="status">You kept both replies for every displayed pair.</p>}
    </>}
  </section>;
}
