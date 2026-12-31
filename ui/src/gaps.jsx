import { lichessPgnUrl } from "./lichess_analysis.jsx";
import React, { useEffect, useLayoutEffect, useRef, useState } from "react";
import { Chess } from "chess.js";
import { AUTHORING_ATTEMPT_MS, commandAttempt, disposableAttempt, readView, readViewWithRetry, readWorkspaceView, visibleRead } from "./api.js";
import { useNotifications } from "./notifications.jsx";
import { play, position } from "./board.jsx";
import {
  matchesVariantReceipt, sameAddress, VariantEditor, VariantPicker, VariantReplacements, useVariantChoices, useVariantSave,
} from "./opening_variants.jsx";
import { analysisBranchesPgn } from "./analysis_pgn.js";
import { GapAnalysisWorkspace, hasRetainedGapEditor, hasRetainedGapDraft } from "./gap_analysis.jsx";
import { TempoDataTable } from "./tempo_data_table.jsx";
import { ReplacementImpact } from "./replacement_impact.jsx";
import { repertoireKey, useRepertoirePages } from "./repertoire_pages.js";

import { predecessor, storageFor, stored, journalChanged, acknowledgementKey, claimCommand, settleCommand, draftIdentity, draftDigest, withDraftLock } from "./gap_journal.js";

const standardStart = new Chess().fen();

function restore(storage, dataset) {
  const scoped = stored(storage);
  const { book, line, through, variant, variantDataset, report, index } = stored(predecessor) ?? {};
  return {
    ...(scoped ?? { book, line, through, variant, variantDataset,
      ...(variant && variantDataset === dataset ? { report, index } : {}) }),
    pending: stored(storage + ".save"),
    applyCommand: stored(storage + ".apply"),
    saveAcknowledgement: stored(storage + ".saved"),
    applyAcknowledgement: stored(storage + ".applied"),
  };
}
function reportOf(draft) {
  return draft.pending?.draft.report ?? draft.report;
}
function gapOf(draft) {
  return draft.pending?.draft.gap ?? draft.index;
}

function settledGap(draft, report, index) {
  if (!report) return false;
  const receipt = draft.saveAcknowledgement;
  return draft.savedReport === report || (receipt?.report === report &&
    (!Number.isSafeInteger(receipt.gap) || receipt.gap === index)) ||
    (draft.closedReport === report && draft.closedGaps?.includes(index));
}

function acknowledgedGap(draft, report, index) {
  const receipt = draft.saveAcknowledgement;
  return !draft.pending && Number.isSafeInteger(receipt?.gap) && receipt.report === report && receipt.gap === index &&
    !(draft.closedReport === report && draft.closedGaps?.includes(index)) ? receipt : null;
}

function acknowledgedVariantGap(draft, profile, report, index, receipt, pending) {
  const address = { kind: "gap", report, gap: index };
  return !draft.pending && !pending && !settledGap(draft, report, index) && draft.report === report && draft.index === index &&
    receipt?.dataset === profile && sameAddress(receipt.address, address) ? receipt : null;
}

function hasStagedChoices(draft) {
  return Object.keys(draft.replacements ?? noReplacements).length > 0;
}

function currentDraftIdentity(draft) {
  const anchor = draft.stagedReply?.report === draft.report && draft.stagedReply?.gap === draft.index
    ? "recorded_lead_in" : null;
  return draftIdentity(draft.pgn, anchor, draft.replacements);
}

function cachedBranchPgn(cache, key, fen) {
  const branches = cache.get(key)?.branches;
  return branches?.length ? analysisBranchesPgn(fen, branches) : "";
}

function nextRank(draft, report, index, direction = 1) {
  for (let rank = index + direction; rank >= 0 && rank < report.total; rank += direction) {
    if (!settledGap(draft, report.id, rank)) return rank;
  }
  return null;
}

function sameScan(left, right) {
  return left.repertoire === right.repertoire && left.color === right.color &&
    (left.variant ?? null) === (right.variant ?? null) && left.through === right.through &&
    left.route.fen === right.route.fen && JSON.stringify(left.route.moves) === JSON.stringify(right.route.moves);
}

function matchingGap(report, gap) {
  if (!gap) return -1;
  const position = fen => fen.split(" ").slice(0, 4).join(" ");
  return report.gaps.findIndex(row => position(row.fen) === position(gap.fen) &&
    Boolean(row.variant_owned) === Boolean(gap.variant_owned));
}

function replacementRank(replacement, selected, direction) {
  if (!replacement || !selected) return null;
  const page = replacement.page;
  const match = matchingGap(page, selected);
  if (match >= 0) return match;
  // Absence from a partial refreshed page does not establish a new rank.
  // Even confirmed absence cannot identify a previous gap in the new order.
  return direction > 0 && page.gaps.length === page.total ? -1 : null;
}

function viewIdentity(draft) {
  const report = reportOf(draft);
  const accepted = draft.saveAcknowledgement?.report === report ? draft.saveAcknowledgement?.command : null;
  return JSON.stringify([report, accepted]);
}

function variantScope(address) {
  return address?.variant ? JSON.stringify([address.base, address.color, address.variant]) : null;
}

function reportVariantScope(page) {
  const scan = page?.scan;
  return scan ? variantScope({ base: scan.repertoire, color: scan.color, variant: scan.variant }) : null;
}

function evidenceScope(draft, basis) {
  return JSON.stringify([viewIdentity(draft), gapOf(draft), basis]);
}

function notation(game) {
  return game.history({verbose:true}).map(m => (m.color === "w" ? m.before.split(" ")[5] + ". " : "") + m.san).join(" ");
}
function gapPosition(report, gap) {
  const route = report.scan.route;
  return position({ fen: route.fen, moves: [...route.moves, ...gap.moves] });
}

function gapLeadIn(report, gap) {
  const board = gapPosition(report, gap);
  return notation(board) || board.fen();
}

function lead(report, gap, reply) {
  const board = gapPosition(report, gap);
  if (reply) {
    const positionFields = fen => fen.split(" ").slice(0, 4).join(" ");
    if (positionFields(board.fen()) !== positionFields(gap.fen)) {
      throw new Error("The recorded line no longer reaches this gap.");
    }
    play(board, reply);
  }
  const pgn = board.pgn();
  return {
    pgn,
    text:notation(board) || board.fen(),
    url:lichessPgnUrl(pgn, report.scan.color),
  };
}

function stagedFor(report, index, draft) {
  return draft.stagedReply?.report === report?.id && draft.stagedReply?.gap === index
    ? draft.stagedReply : null;
}

function stagedLead(report, gap, index, draft) {
  const staged = stagedFor(report, index, draft);
  if (!staged) return null;
  try {
    const line = lead(report, gap, staged.movement);
    return draft.pgn === line.pgn ? line : null;
  } catch {
    return null;
  }
}
const percent = n => (100*(n === 0 ? 0 : n)).toLocaleString(undefined,{maximumFractionDigits:2}) + "%";
const range = (value, unknown) => percent(value) + (unknown > 0.000001 ? " – " + percent(Math.min(1,value+unknown)) : "");

const noReplacements = Object.freeze({});

function savedRoute(conflict) {
  const { saved } = conflict;
  return <>
    {conflict.saved_route_recorded && <strong>Recorded repertoire route</strong>}
    <div>{saved ? (saved.line ?? `${saved.reply} (${conflict.saved_route_limited ? "saved route search limit reached" : "saved route unavailable"})`) :
      conflict.unresolved ? "Saved replies are unresolved at this position." : "No saved reply."}</div>
    {conflict.saved_route_recorded && <div>{conflict.saved_route_limited
      ? "Current route search limit reached." : "Current saved route unavailable."}</div>}
  </>;
}

function ConflictActions({ conflict, disabled, correct }) {
  const { saved, proposed } = conflict;
  return saved ? <div className="gap-conflict-actions">
      <button className="gap-recommended" disabled={disabled} onClick={() => correct(conflict)}>
        Use repertoire reply · {saved.reply} <span className="gap-recommendation">Recommended</span>
      </button>
      {proposed.filter(reply => reply.movement !== saved.movement).map(reply =>
        <button key={reply.movement} disabled={disabled} onClick={() => correct(conflict, reply)}>
          Use new reply in both · {reply.reply}
        </button>)}
      {proposed.some(reply => reply.movement !== saved.movement) && <small>Using a new reply changes saved repertoire lines after confirmation.</small>}
    </div> : <p>Edit the pasted PGN to resolve the competing replies.</p>;
}


// A report ID pins the model and repertoire revision. An observation that it
// is obsolete remains authoritative for that ID, even if an older read arrives.
function keepReportFreshness(report, observed) {
  if (report.id !== observed?.id) return report;
  const stale = Boolean(report.stale || observed.stale);
  const model_superseded = Boolean(report.model_superseded || observed.model_superseded);
  return stale === report.stale && model_superseded === report.model_superseded
    ? report
    : { ...report, stale, model_superseded };
}

const withheldReportMessage = "Finish the active Study exercise before viewing these coverage gaps.";
const changedReportMessage = "Coverage changed while loading gaps. Reload gaps to continue.";

function isWithheldReportPage(page, id, dataset) {
  return page?.id === id && page.dataset === dataset && page.withheld === true;
}

function isReportPage(page, id, dataset) {
  return page?.id === id && page.dataset === dataset && page.scan?.route && Array.isArray(page.gaps) &&
    typeof page.disclosure_basis === "string" && Boolean(page.disclosure_basis);
}

function requireReportPage(page, id, dataset) {
  if (isWithheldReportPage(page, id, dataset)) {
    throw Object.assign(new Error(withheldReportMessage),
      { code: "opening_answer_withheld" });
  }
  if (!isReportPage(page, id, dataset)) {
    throw new Error("The gap page does not match this Coverage report.");
  }
  return page;
}

// A retained selection and an explicit append may address the same Coverage page.
function subscribeGapPage(requests, dataset, view, id, offset) {
  const key = JSON.stringify([dataset, view, offset]);
  let request = requests.get(key);
  if (!request || request.controller.signal.aborted) {
    const controller = new AbortController();
    const result = readViewWithRetry("coverage/" + id + "/gaps?offset=" + offset, controller.signal, "coverage/append")
      .then(page => requireReportPage(page, id, dataset)).finally(() => {
        if (requests.get(key)?.controller === controller) requests.delete(key);
      });
    request = { view, controller, result, consumers: 0 };
    requests.set(key, request);
  }
  request.consumers++;
  return {
    result: request.result,
    signal: request.controller.signal,
    release() {
      if (--request.consumers === 0) request.controller.abort();
    },
  };
}


function useVariantDraft({ dataset, receipt, save }) {
  const [value, render] = useState(null);
  const latest = useRef(null);
  const submitted = useRef(null);

  function update(edit) {
    const input = typeof edit === "function" ? edit(latest.current) : edit;
    latest.current = input;
    render(input);
  }

  function submit(payload) {
    const input = latest.current;
    if (input?.dataset === payload.expected.dataset && input.pgn === payload.draft.pgn &&
        sameAddress(input.address, payload.draft.address)) {
      submitted.current = { input, payload };
    }
    return save(payload);
  }

  function settleAccepted(reply) {
    const pending = submitted.current;
    if (!pending || !matchesVariantReceipt(reply, pending.payload)) return false;
    submitted.current = null;
    if (pending.input !== latest.current) return false;
    update(null);
    return true;
  }
  useLayoutEffect(() => { settleAccepted(receipt); }, [receipt]);

  function read(profile, address) {
    const input = latest.current;
    return input?.dataset === profile && sameAddress(input.address, address) ? input : null;
  }

  return { input: value?.dataset === dataset ? value : null, update, read, submit, settleAccepted };
}

export function Gaps({ start, onDurableDenial, onOutside, suspended, onSettings, renderEditor }) {
  const onVariantSaved = useRef(null);
  const analysisDrafts = useRef(new Map());
  const comparisonOnlyDrafts = useRef(new Map());
  const analysisDataset = useRef(null);
  const variantSave = useVariantSave(receipt => onVariantSaved.current?.(receipt));
  if (variantSave.dataset && analysisDataset.current !== variantSave.dataset) {
    analysisDrafts.current.clear();
    comparisonOnlyDrafts.current.clear();
    analysisDataset.current = variantSave.dataset;
  }
  const gapDraft = useVariantDraft(variantSave);
  const overrideDraft = useVariantDraft(variantSave);
  if (suspended) return null;
  if (!variantSave.dataset) return <section><h2>Repertoire gaps</h2>
    {variantSave.contextError ? <><p role="alert">{variantSave.contextError}</p>
      <button type="button" onClick={variantSave.retryContext}>Retry Coverage context</button></>
      : <p role="status">Loading Coverage for the current profile…</p>}
  </section>;
  return <DatasetGaps key={variantSave.dataset} variantSave={variantSave} onVariantSaved={onVariantSaved}
    onDurableDenial={onDurableDenial} onOutside={onOutside} onSettings={onSettings} renderEditor={renderEditor}
    gapDraft={gapDraft} overrideDraft={overrideDraft} analysisDrafts={analysisDrafts.current} comparisonOnlyDrafts={comparisonOnlyDrafts.current}
    start={start?.dataset === variantSave.dataset ? start : null} />;
}

function DatasetGaps({
  variantSave, onVariantSaved, onDurableDenial, onOutside, start, gapDraft, overrideDraft, onSettings, analysisDrafts, comparisonOnlyDrafts, renderEditor,
}) {
  const dataset = variantSave.dataset;
  const storage = storageFor(dataset);
  const currentDraft = () => restore(storage, dataset);
  const { notify, dismiss } = useNotifications();
  const [draft, setDraft] = useState(currentDraft);
  const [legacy, setLegacy] = useState(() => ["save", "apply"].filter(kind => stored(predecessor + "." + kind)));
  const acknowledgementToast = useRef(null);
  const observedDraft = useRef(draft);
  const scanOwner = useRef(null);
  const previewOwner = useRef(null);
  const gapPages = useRef(new Map());
  const reportGeneration = useRef(0);
  const reportOwner = useRef(null);
  const readingReportPages = useRef(new Set());
  const appendRequest = useRef(null);
  const [appendState, setAppendState] = useState(null);
  const saveProgress = useRef(null);
  const mounted = useRef(false);
  useEffect(() => {
    mounted.current = true;
    const storageChanged = event => {
      if (event.key === null || event.key === storage || event.key.startsWith(storage + ".") || event.key.startsWith(predecessor + ".")) refreshJournal();
    };
    const visibilityChanged = () => {
      if (document.hidden) concealReport();
    };
    document.addEventListener("visibilitychange", visibilityChanged);
    window.addEventListener(journalChanged, refreshJournal);
    window.addEventListener("storage", storageChanged);
    refreshJournal();
    return () => {
      mounted.current = false;
      if (acknowledgementToast.current) {
        dismiss(acknowledgementToast.current.id);
        acknowledgementToast.current = null;
      }
      scanOwner.current?.controller.abort();
      previewOwner.current?.controller.abort();
      cancelGapPages();
      document.removeEventListener("visibilitychange", visibilityChanged);
      saveProgress.current?.stop();
      window.removeEventListener(journalChanged, refreshJournal);
      window.removeEventListener("storage", storageChanged);
    };
  }, []);
  const [boardStart, setBoardStart] = useState(start);
  const [showOverride, setShowOverride] = useState(false);
  const mountedVariantScope = useRef(null);
  const [variantEvidenceRevision, setVariantEvidenceRevision] = useState({ editor: 0, replacements: 0 });
  const [variantEditRevision, setVariantEditRevision] = useState(0);
  useLayoutEffect(() => {
    onVariantSaved.current = () => {
      setReload(value => value + 1);
      setVariantEditRevision(value => value + 1);
    };
    return () => { onVariantSaved.current = null; };
  });
  useLayoutEffect(() => {
    const receive = (profile, address, message) => {
      if (profile !== dataset) return;
      if (address.kind === "report") withholdReport(address.report, message);
      else if (["gap", "override", "remove"].includes(address.kind)) withholdVariantReport(address, message);
    };
    onDurableDenial.current = receive;
    return () => {
      if (onDurableDenial.current === receive) onDurableDenial.current = null;
    };
  }, [dataset, onDurableDenial]);
  const [loadedReport,setReport] = useState(null);
  const [reportDataset, setReportDataset] = useState(null);
  const [selectedGap, setSelectedGap] = useState(null);
  const [checkedGap, setCheckedGap] = useState(null);
  const [staleDraft, setStaleDraft] = useState(null);
  const [detachedEdit, setDetachedEdit] = useState(null);
  const [gapEditor, setGapEditor] = useState(null);
  const [inspectionRetry, setInspectionRetry] = useState(0);
  const inspectionEpoch = useRef(0);
  const [fastReport, setFastReport] = useState(null);
  const [preparedReport, renderPreparedReport] = useState(null);
  const preparedReportRef = useRef(null);
  function setPreparedReport(replacement) {
    preparedReportRef.current = replacement;
    renderPreparedReport(replacement);
  }
  const [refreshingScan, setRefreshingScan] = useState(false);
  const [waitingNext, setWaitingNext] = useState(null);
  const navigationDirection = useRef(1);
  const [summary, setSummary] = useState(null);
  const [summaryRetry, setSummaryRetry] = useState(0);
  const [preview,setPreview] = useState(null);
  const [trim,setTrim] = useState(null);
  const [confirmation,setConfirmation] = useState(null);
  const [work, setWork] = useState(null);
  const running = useRef(null);
  const [error,setError] = useState("");
  const [coverageChange, setCoverageChange] = useState(null);
  const [commandFeedback, setCommandFeedback] = useState(null);
  const [reload, setReload] = useState(0);
  const picker = useRepertoirePages(reload, true, undefined, dataset);
  const [addressed, setAddressed] = useState({});
  const [pickerLookupFailed, setPickerLookupFailed] = useState(false);
  const [pickerLookupRetry, setPickerLookupRetry] = useState(0);
  const [requestedReview, setRequestedReview] = useState(null);
  const gapHeading = useRef(null);
  function refreshJournal() {
    const current = currentDraft();
    setLegacy(["save", "apply"].filter(kind => stored(predecessor + "." + kind)));
    const prior = observedDraft.current;
    observedDraft.current = current;
    if (mounted.current) {
      const toast = acknowledgementToast.current;
      if (toast && (toast.kind === "save" ? current.pending : current.applyCommand)) {
        dismiss(toast.id);
        acknowledgementToast.current = null;
      }
      const reportMatches = id => id === reportOf(prior) || id === reportOf(current);
      const saved = current.saveAcknowledgement;
      if (!current.pending && saved?.command && reportMatches(saved.report)
          && (saved.command !== prior.saveAcknowledgement?.command || saved.command === prior.pending?.command)) {
        const id = notify(saved.replacement ? "Repertoire changes and continuation saved." : "Continuation saved.");
        acknowledgementToast.current = { kind: "save", id };
      }
      const applied = current.applyAcknowledgement;
      if (!current.applyCommand && applied?.command && reportMatches(applied.report)
          && (applied.command !== prior.applyAcknowledgement?.command || applied.command === prior.applyCommand?.command)) {
        const id = notify(`Applied opening order for ${applied.cards} reached cards. Due opening reviews use this order.`);
        acknowledgementToast.current = { kind: "apply", id };
      }
    }
    if (scanOwner.current && scanOwner.current.view !== viewIdentity(current)) {
      scanOwner.current.controller.abort();
    }
    const view = viewIdentity(current);
    for (const request of gapPages.current.values()) {
      if (request.view !== view) request.controller.abort();
    }
    if (previewOwner.current && !previewOwner.current.owns()) previewOwner.current.controller.abort();
    if (saveProgress.current && !saveProgress.current.owns(current)) saveProgress.current.stop();
    setRequestedReview(request => request?.report === reportOf(current) &&
      request?.index === gapOf(current) ? request : null);
    setDraft(current);
  }
  function cancelGapPages() {
    for (const request of gapPages.current.values()) request.controller.abort();
  }
  function updateLocked(patch) {
    const { pending, applyCommand, saveAcknowledgement, applyAcknowledgement, ...fields } = currentDraft();
    localStorage.setItem(storage, JSON.stringify({ ...fields, ...patch }));
    refreshJournal();
  }
  function update(patch, expectedIdentity = null, retainDetached = expectedIdentity === null) {
    const source = reportOf(draft);
    const index = gapOf(draft);
    const basis = disclosureBasis;
    return withDraftLock(storage, () => {
      const latest = currentDraft();
      if (!mounted.current || document.hidden || reportOf(latest) !== source || gapOf(latest) !== index ||
          observedReport()?.basis !== basis) {
        if (mounted.current && retainDetached && patch.pgn?.trim()) setDetachedEdit({ pgn: patch.pgn, basis });
        refreshJournal();
        return false;
      }
      if (expectedIdentity !== null && (latest.pending || latest.applyCommand || currentDraftIdentity(latest) !== expectedIdentity)) {
        refreshJournal();
        setError("The draft changed. Review the current draft and preview again.");
        return false;
      }
      updateLocked(patch);
      return true;
    });
  }
  function navigateFromView(action) {
    const identity = currentDraftIdentity(draft);
    const scope = evidenceScope(draft, disclosureBasis);
    const branches = report ? cachedBranchPgn(analysisDrafts, activeDraftKey, report.scan.route.fen) : "";
    return withDraftLock(storage, () => {
      const latest = currentDraft();
      if (!mounted.current || document.hidden || latest.pending || latest.applyCommand || latest.pgn?.trim() || hasStagedChoices(latest) ||
          evidenceScope(latest, observedReport()?.basis) !== scope || currentDraftIdentity(latest) !== identity ||
          (report && cachedBranchPgn(analysisDrafts, activeDraftKey, report.scan.route.fen) !== branches) ||
          gapDraft.read(dataset, { kind: "gap", report: reportOf(latest), gap: gapOf(latest) })?.pgn.trim() ||
          [analysisDrafts, comparisonOnlyDrafts].some(cache => hasRetainedGapEditor(cache, activeDraftKey))) {
        refreshJournal();
        return;
      }
      action();
    });
  }
  const requestedReport = reportOf(draft);
  const reportView = viewIdentity(draft);
  const report = loadedReport && loadedReport.id === requestedReport
    && (!loadedReport.scan.variant || (variantSave.dataset && reportDataset === variantSave.dataset)) ? loadedReport : null;
  const pendingSave = draft.pending;
  const gapIndex = gapOf(draft);
  const disclosureBasis = report?.disclosure_basis;
  const currentEvidence = evidenceScope(draft, disclosureBasis);
  const linkedReport = Boolean(report?.scan.variant);
  const receiptAddress = { kind: "gap", report: requestedReport, gap: gapIndex };
  const receiptWaiting = linkedReport
    ? acknowledgedVariantGap(draft, dataset, requestedReport, gapIndex, variantSave.readAccepted(dataset, receiptAddress), variantSave.pending)
    : acknowledgedGap(draft, requestedReport, gapIndex);
  const receiptPgn = linkedReport ? gapDraft.read(dataset, receiptAddress)?.pgn ?? "" : draft.pgn;
  const receiptDraftIdentity = receiptWaiting ? (linkedReport ? draftIdentity(receiptPgn) : currentDraftIdentity(draft)) : null;
  const activeDraftKey = report ? JSON.stringify([dataset, report.id, disclosureBasis, gapIndex]) : null;
  const receiptDraftKey = receiptWaiting ? activeDraftKey : null;
  const nestedCache = activeDraftKey && [analysisDrafts, comparisonOnlyDrafts].find(cache => hasRetainedGapEditor(cache, activeDraftKey));
  const nestedEditorOpen = Boolean(activeDraftKey && (gapEditor?.key === activeDraftKey ? gapEditor.open : nestedCache));
  const receiptBranchPgn = receiptDraftKey ? cachedBranchPgn(analysisDrafts, receiptDraftKey, report.scan.route.fen) : null;
  const candidateGap = report?.gaps[gapIndex] ?? (disclosureBasis && selectedGap?.basis === disclosureBasis &&
    selectedGap.report === requestedReport && selectedGap.index === gapIndex ? selectedGap.gap : null);
  const needsInspection = Boolean(candidateGap && (report?.stale || fastReport === requestedReport) && !pendingSave &&
    !receiptWaiting && !settledGap(draft, requestedReport, gapIndex));
  const retainedStaleDraft = staleDraft?.evidence === currentEvidence && report &&
    (!receiptWaiting || staleDraft.receipt === receiptWaiting.command) ? staleDraft : null;
  const closedRank = draft.closedReport === requestedReport && draft.closedGaps?.includes(gapIndex);
  const gap = !closedRank && !receiptWaiting && (!needsInspection || checkedGap === currentEvidence) ? candidateGap : null;
  const nestedRecovery = Boolean(!gap && candidateGap && nestedEditorOpen && nestedCache);
  const headingKey = report && repertoireKey({ id: report.scan.repertoire, color: report.scan.color });
  const pagedSelection = picker.rows.find(book => repertoireKey(book) === draft.book);
  const pagedHeading = picker.rows.find(book => repertoireKey(book) === headingKey);
  const missingSelection = !pagedSelection ? draft.book : null;
  const missingHeading = !pagedHeading ? headingKey : null;
  const firstMissing = missingSelection || missingHeading;
  const secondMissing = missingHeading === firstMissing ? null : missingHeading;
  useEffect(() => {
    setPickerLookupFailed(false);
    const keys = [firstMissing, secondMissing].filter(Boolean);
    setAddressed(prior => Object.fromEntries(keys.filter(key => prior[key]).map(key => [key, prior[key]])));
    if (!keys.length) return;
    return visibleRead(async signal => {
      let failed = false;
      for (const key of keys) {
        const separator = key.lastIndexOf("/");
        const id = key.slice(0, separator);
        const color = key.slice(separator + 1);
        try {
          if (!id || !["white", "black"].includes(color)) throw new Error("Invalid repertoire address");
          const address = "openings/repertoires/" + encodeURIComponent(id) + "/" + color;
          const row = await readViewWithRetry(address + "?" + new URLSearchParams({ dataset }), signal);
          signal.throwIfAborted();
          if (!row) {
            setAddressed(prior => Object.fromEntries(Object.entries(prior).filter(([id]) => id !== key)));
            throw new Error("Repertoire unavailable");
          }
          if (repertoireKey(row) !== key) throw new Error("Repertoire unavailable");
          setAddressed(prior => ({ ...prior, [key]: row }));
        } catch (error) {
          if (signal.aborted) return;
          if (error.code === "stale_dataset") setAddressed({});
          failed = true;
        }
      }
      if (!signal.aborted) setPickerLookupFailed(failed);
    });
  }, [dataset, firstMissing, secondMissing, reload, pickerLookupRetry]);
  const book = draft.book ? pagedSelection ?? addressed[draft.book] : picker.rows[0];
  const books = book && !pagedSelection && draft.book ? [book, ...picker.rows] : picker.rows;
  const reportBook = pagedHeading ?? addressed[headingKey];
  const variantChoices = useVariantChoices(book, variantSave.dataset);
  const selectedVariant = draft.variantDataset === variantSave.dataset
    ? variantChoices.rows.find(row => row.id === draft.variant) : null;
  const selectedId = selectedVariant?.id;
  const override = book && selectedId ? { base: book.id, color: book.color, variant: selectedId } : null;
  const overrideScope = showOverride ? variantScope(override) : null;
  useLayoutEffect(() => {
    mountedVariantScope.current = overrideScope;
  }, [overrideScope]);
  function matchesOverride(input) {
    return override && input?.dataset === dataset && sameAddress(input.address, {
      kind: "override", ...override, ply: input.address.ply,
    });
  }
  const overrideInput = matchesOverride(overrideDraft.input) ? overrideDraft.input : null;
  function editOverride(edit) {
    overrideDraft.update(input => edit(matchesOverride(input) ? input
      : { dataset, address: { kind: "override", ...override, ply: null }, pgn: "" }));
  }
  const variantPending = draft.variant && draft.variantDataset === dataset && !selectedId && !variantChoices.confirmed;
  const canRetryReport = !report?.scan.variant || Boolean(
    reportDataset === variantSave.dataset && book?.id === report.scan.repertoire && book?.color === report.scan.color
    && variantChoices.rows.some(row => row.id === report.scan.variant),
  );
  useEffect(() => { setShowOverride(false); }, [variantChoices.scope, selectedId]);
  useLayoutEffect(() => {
    const active = scanOwner.current;
    if (active?.dataset && active.dataset !== variantSave.dataset) active.controller.abort();
  }, [variantSave.dataset]);
  useEffect(() => {
    if (!requestedReport) return;
    let justLoaded = requestedReport === report?.id && !reload && !document.hidden;
    return visibleRead(async signal => {
      if (justLoaded) {
        justLoaded = false;
        return;
      }
      const before = currentDraft();
      if (reportOf(before) !== requestedReport) return;
      const view = viewIdentity(before);
      const generation = reportGeneration.current;
      const ownsRead = () => !signal.aborted && generation === reportGeneration.current &&
        viewIdentity(currentDraft()) === view;
      try {
        await readReportPage(requestedReport, signal, (result, denial) => {
          if (!ownsRead()) return;
          const page = requireReportPage(result, requestedReport, dataset);
          if (denial) {
            rejectReport(denial);
            return;
          }
          const observed = observedReport();
          if (observed && observed.id === page.id && observed.basis === page.disclosure_basis) {
            // Keep appended pages and the user's selection during an unchanged poll.
            setReport(current => current ? keepReportFreshness(current, page) : current);
            return;
          }
          if (observed) resetReportReads();
          publishReport(page);
        });
      } catch (error) {
        if (ownsRead()) rejectReport(error.message);
      }
    }, 5000, { clearOnDisclosure: () => {
      justLoaded = false;
      concealReport();
    } });
  }, [reload, requestedReport, variantSave.dataset]);
  const needsGapPage = Boolean(report && gapIndex >= report.gaps.length && gapIndex < report.total);
  useEffect(() => {
    if (!needsGapPage) return;
    const offset = Math.floor(gapIndex / 30) * 30;
    const generation = reportGeneration.current;
    return visibleRead(async signal => {
      const request = subscribeGapPage(gapPages.current, dataset, reportView, requestedReport, offset);
      const release = request.release;
      signal.addEventListener("abort", release, { once: true });
      const ownsRead = () => {
        if (signal.aborted || request.signal.aborted || generation !== reportGeneration.current) return false;
        const current = currentDraft();
        return viewIdentity(current) === reportView && gapOf(current) === gapIndex;
      };
      try {
        const page = await request.result;
        if (!ownsRead()) return;
        if (!allowPage(page, disclosureBasis)) return;
        setReport(current => current?.id === requestedReport && current.disclosure_basis === disclosureBasis
          ? keepReportFreshness(current, page) : current);
        const gap = page.gaps[gapIndex - offset];
        if (!gap) throw new Error("The saved gap was unavailable.");
        setSelectedGap({ report: requestedReport, index: gapIndex, basis: disclosureBasis, gap });
      } catch (error) {
        if (ownsRead()) rejectReport(error.message);
      } finally {
        signal.removeEventListener("abort", release);
        if (!signal.aborted) release();
      }
    });
  }, [dataset, reload, requestedReport, reportView, gapIndex, needsGapPage, disclosureBasis]);
  useEffect(() => {
    if (!needsInspection || checkedGap === currentEvidence || retainedStaleDraft) return;
    return visibleRead(async signal => {
      const generation = reportGeneration.current;
      const epoch = inspectionEpoch.current;
      const owns = () => !signal.aborted && generation === reportGeneration.current && epoch === inspectionEpoch.current &&
        evidenceScope(currentDraft(), observedReport()?.basis) === currentEvidence;
      try {
        const query = new URLSearchParams({ dataset, ordinal: gapIndex });
        const result = await readViewWithRetry(`coverage/${encodeURIComponent(requestedReport)}/gap?${query}`, signal);
        if (!owns()) return;
        if (result?.id !== requestedReport || result.dataset !== dataset || result.ordinal !== gapIndex) {
          throw new Error("The selected gap changed.");
        }
        if (result.status === "withheld" || result.disclosure_basis !== disclosureBasis) {
          rejectReport(result.status === "withheld" ? withheldReportMessage : changedReportMessage);
        } else if (result.status === "stale") {
          await withDraftLock(storage, () => {
            if (!owns()) return;
            const address = { kind: "gap", report: requestedReport, gap: gapIndex };
            const key = JSON.stringify([dataset, requestedReport, disclosureBasis, gapIndex]);
            const pendingVariant = report.scan.variant ? variantSave.readPending(dataset, address) : null;
            const snapshot = gapDraftSnapshot(report, gapIndex, key, currentDraft(), pendingVariant);
            if (snapshot.pgn || snapshot.branchPgn || snapshot.hasChoices || pendingVariant || [analysisDrafts, comparisonOnlyDrafts].some(cache => hasRetainedGapEditor(cache, key))) {
              setStaleDraft({ evidence: currentEvidence, key, ...snapshot });
            } else {
              closeRank(report, gapIndex);
              navigate(navigationDirection.current, report, gapIndex, candidateGap);
            }
          });
        } else if (result.status === "ready") {
          setCheckedGap(currentEvidence);
        } else throw new Error("The selected gap is unavailable.");
      } catch (failure) {
        if (owns()) setError(failure.message);
      }
    });
  }, [dataset, currentEvidence, needsInspection, checkedGap, inspectionRetry, retainedStaleDraft]);
  const reportId = report?.id;
  useEffect(() => {
    if (!reportId || report.scan.variant) return;
    return visibleRead(async signal => {
      try {
        const value = await readView("coverage/" + reportId + "/studied", signal);
        if (!signal.aborted && value.id === reportId) setSummary(value);
      } catch {
        if (!signal.aborted) setSummary({ id: reportId, unavailable: true });
      }
    });
  }, [reportId, report?.scan.variant, reload, summaryRetry]);
  const currentSummary = summary?.id === reportId ? summary : null;
  async function run(fn, { command } = {}) {
    const task = command ? { command } : { view: viewIdentity(currentDraft()) };
    running.current = task;
    setWork(task);
    setError("");
    setCommandFeedback(null);
    try {
      await fn();
    } catch (failure) {
      if (failure.name === "AbortError" || !mounted.current ||
          running.current !== task || (task.view && task.view !== viewIdentity(currentDraft()))) return;
      if (command) setCommandFeedback({ command, error: failure.message });
      else setError(failure.message);
    } finally {
      if (running.current === task) {
        running.current = null;
        if (mounted.current) setWork(null);
      }
    }
  }
  function addressedDraft(current) {
    const report = reportOf(current);
    const index = gapOf(current);
    const address = { kind: "gap", report, gap: index };
    const variant = gapDraft.read(dataset, address);
    const pendingVariant = variantSave.readPending(dataset, address);
    const entries = [];
    if (report && Number.isSafeInteger(index)) {
      for (const cache of [analysisDrafts, comparisonOnlyDrafts]) for (const [key, entry] of cache) {
        const [profile, id, , rank] = JSON.parse(key);
        if (profile === dataset && id === report && rank === index && hasRetainedGapDraft(cache, key)) entries.push({ cache, key, entry });
      }
    }
    const dirty = Boolean(report && Number.isSafeInteger(index) && (current.pgn?.trim() || hasStagedChoices(current) || variant?.pgn.trim() || pendingVariant || entries.length));
    return { report, index, address, identity: currentDraftIdentity(current), variant, entries, dirty };
  }
  function sameAddressedDraft(left, right) {
    return left.report === right.report && left.index === right.index && left.identity === right.identity &&
      left.variant === right.variant && left.entries.length === right.entries.length &&
      left.entries.every((entry, index) => entry.cache === right.entries[index].cache && entry.key === right.entries[index].key && entry.entry === right.entries[index].entry);
  }
  function discardUnavailableDraft(snapshot) {
    return withDraftLock(storage, () => {
      const current = currentDraft();
      const latest = addressedDraft(current);
      if (!mounted.current || document.hidden || current.pending || current.applyCommand ||
          (currentReportOwner()?.visible && !settledGap(current, latest.report, latest.index)) ||
          variantSave.readPending(dataset, latest.address) || !sameAddressedDraft(snapshot, latest)) {
        refreshJournal();
        return;
      }
      if (latest.variant) gapDraft.update(null);
      for (const { cache, key } of latest.entries) cache.delete(key);
      clearPreview();
      updateLocked({ pgn: "", stagedReply: null, replacements: noReplacements });
    });
  }
  async function scan(request, previous, boardForm, advance = false, background = false) {
    if (!mounted.current || document.hidden) return;
    const before = background ? currentDraft() : await withDraftLock(storage, () => {
      if (!mounted.current || document.hidden) return null;
      const current = currentDraft();
      if (current.pending || current.applyCommand || addressedDraft(current).dirty || (boardForm && current.pgn?.trim())) {
        throw new Error("Save or clear the current gap draft before scanning.");
      }
      return current;
    });
    if (!before) return;
    const currentVariantInput = () => gapDraft.read(dataset, { kind: "gap", report: reportOf(before), gap: gapOf(before) });
    const scanVariantInput = currentVariantInput();
    const verifyScanDraft = () => {
      const current = currentDraft();
      if (!background && (currentVariantInput() !== scanVariantInput || addressedDraft(current).dirty || (boardForm && current.pgn?.trim()))) {
        throw new Error("The gap draft changed during the scan. Save or clear it before scanning again.");
      }
    };
    scanOwner.current?.controller.abort();
    const controller = new AbortController();
    const { variant, ...baseRequest } = request;
    delete baseRequest.dataset;
    const confirmedVariant = variant && (background || (request.repertoire === book?.id && request.color === book?.color
      && (variant === selectedId || (request === report?.scan && canRetryReport))));
    const source = viewIdentity(currentDraft());
    scanOwner.current = { controller, view: source, dataset };
    if (background) setRefreshingScan(true);
    else { setRefreshingScan(false); setPreparedReport(null); setWaitingNext(null); setFastReport(null); }
    const signal = controller.signal;
    const scanDraft = localStorage.getItem(storage);
    const acceptedSave = localStorage.getItem(acknowledgementKey(storage, "save"));
    const acceptedApply = localStorage.getItem(acknowledgementKey(storage, "apply"));
    try {
      const { id } = await disposableAttempt("coverage", { ...baseRequest, ...(confirmedVariant ? { variant } : {}), dataset },
        signal, AUTHORING_ATTEMPT_MS);
      await readReportPage(id, signal, (page, denial) => {
        signal.throwIfAborted();
        if (scanOwner.current?.controller !== controller) return;
        let next, pageError;
        try {
          next = requireReportPage(page, id, dataset);
        } catch (failure) {
          pageError = failure;
        }
        const changedBasis = (next || pageError?.code === "opening_answer_withheld") && reportBasisChanged(page);
        if (pageError?.code === "opening_answer_withheld" && (reportOf(currentDraft()) === id || changedBasis)) {
          rejectReport(withheldReportMessage);
          return;
        }
        if (denial && next) {
          withholdReport(id, denial);
          throw new Error(denial);
        }
        if (changedBasis) {
          // A new disclosure observation retires the old projection even if a local edit wins draft arbitration.
          rejectReport(changedReportMessage);
          if (!background && addressedDraft(currentDraft()).dirty) return;
        }
        verifyScanDraft();
        if (background) {
          if (pageError) throw pageError;
          if (!sameScan(next.scan, request)) throw new Error("The refreshed scan no longer matches this repertoire.");
          if (changedBasis || document.hidden || source !== viewIdentity(currentDraft()) || next.id === reportOf(before)) return;
          setPreparedReport({ source: reportOf(before), page: next, previous });
          return;
        }
        if (localStorage.getItem(storage) !== scanDraft ||
            localStorage.getItem(acknowledgementKey(storage, "save")) !== acceptedSave ||
            localStorage.getItem(acknowledgementKey(storage, "apply")) !== acceptedApply ||
            stored(storage + ".save") || stored(storage + ".apply")) return;
        if (pageError) throw pageError;
        if (changedBasis) setError("");
        reportGeneration.current++;
        cancelGapPages();
        setAppendState(null);
        setSelectedGap(null);
        if (scanVariantInput) gapDraft.update(null);
        publishReport(next);
        clearPreview();
        if (reportId === id) setSummaryRetry(n => n + 1);
        const index = advance && next.gaps.length ? 0 : null;
        setRequestedReview(index === null ? null : { report: id, index, basis: next.disclosure_basis });
        updateLocked({ ...boardForm, report:id,index,pgn:"",stagedReply:null,replacements:noReplacements,previous:null,savedReport:null,closedReport:null,closedGaps:[] });
        setCoverageChange(previous == null ? null : { report: id, previous });
      }, true);
    } catch (failure) {
      if (["variant_dataset_changed", "stale_dataset"].includes(failure.code)) variantSave.retryContext();
      if (!background) throw failure;
      if (!signal.aborted && mounted.current && source === viewIdentity(currentDraft())) setError(failure.message);
    } finally {
      if (scanOwner.current?.controller === controller) {
        scanOwner.current = null;
        if (background && mounted.current) setRefreshingScan(false);
      }
    }
  }
  async function scanBoardPosition() {
    const { route, book } = boardStart;
    const through = Number(currentDraft().through ?? 10);
    await scan({ repertoire: book.id, color: book.color, route, through }, undefined, {
      book: repertoireKey(book), line: position(route).pgn(), variant: "", variantDataset: null,
    });
  }
  function inputScan() {
    const game=new Chess();
    if(draft.line?.trim())game.loadPgn(draft.line);
    const history=game.history({verbose:true});
    return {repertoire:book.id,color:book.color, ...(selectedId ? {variant:selectedId} : {}), through:Number(draft.through??10),
      route:{fen:history[0]?.before??game.fen(),moves:history.map(m=>m.lan)}};
  }
  function open(index, source = report, direction = 1) {
    const latest = currentDraft();
    if (!source || latest.report !== source.id || latest.pending || latest.applyCommand ||
        (index !== null && settledGap(latest, source.id, index))) return;
    navigationDirection.current = direction;
    setWaitingNext(null);
    if (latest.index !== index) {
      gapDraft.update(null);
      clearPreview();
      setCheckedGap(null);
      updateLocked({index,pgn:"",stagedReply:null,replacements:noReplacements});
    }
    setRequestedReview(index === null ? null : { report: source.id, index, basis: source.disclosure_basis });
  }

  function closeRank(source, index) {
    const current = currentDraft();
    const closed = new Set(current.closedReport === source.id ? current.closedGaps : []);
    closed.add(index);
    updateLocked({ closedReport: source.id, closedGaps: [...closed] });
  }

  function availableReplacement(source, replacement = preparedReportRef.current) {
    return replacement && source && replacement.source === source.id && replacement.page.disclosure_basis === source.disclosure_basis
      ? replacement : null;
  }

  function adoptPrepared(replacement, index, stale = false, direction = 1) {
    const { previous } = replacement;
    const page = stale ? { ...replacement.page, stale: true } : replacement.page;
    if (document.hidden || currentDraft().report !== replacement.source || currentDraft().pending || currentDraft().applyCommand) return false;
    reportGeneration.current++;
    cancelGapPages();
    setAppendState(null);
    setSelectedGap(null);
    setCheckedGap(null);
    setFastReport(page.id);
    setPreparedReport(null);
    setWaitingNext(null);
    clearPreview();
    gapDraft.update(null);
    publishReport(page);
    navigationDirection.current = direction;
    setRequestedReview(index === null ? null : { report: page.id, index, basis: page.disclosure_basis });
    updateLocked({ report:page.id,index,pgn:"",stagedReply:null,replacements:noReplacements,previous:null,savedReport:null,closedReport:null,closedGaps:[] });
    setCoverageChange(previous == null ? null : { report: page.id, previous });
    return true;
  }

  function navigate(direction, source = report, index = gapIndex, selected = candidateGap) {
    if (!source || document.hidden || currentDraft().report !== source.id) return;
    const replacement = availableReplacement(source);
    const match = replacementRank(replacement, selected, direction);
    if (match !== null) {
      const next = nextRank({ ...currentDraft(), closedReport: null, closedGaps: [] }, replacement.page, match, direction);
      adoptPrepared(replacement, next, false, direction);
      return;
    }
    const next = nextRank(currentDraft(), source, index, direction);
    open(next, source, direction);
    if (direction > 0 && next === null && source.stale) setWaitingNext(source.id);
  }

  function advanceAfterSave(source, index, previous) {
    if (!mounted.current || document.hidden || currentDraft().report !== source.id || currentDraft().index !== index) return;
    closeRank(source, index);
    const replacement = availableReplacement(source);
    let refreshSource = source;
    if (replacement && adoptPrepared(replacement, replacement.page.total ? 0 : null, true)) {
      refreshSource = replacement.page;
      if (!replacement.page.total) setWaitingNext(replacement.page.id);
    } else {
      setReport(old => old?.id === source.id ? { ...old, stale: true } : old);
      setFastReport(source.id);
      const next = nextRank(currentDraft(), source, index);
      open(next, source);
      if (next === null) setWaitingNext(source.id);
    }
    void scan(refreshSource.scan, previous, undefined, false, true);
  }

  function currentReceipt(source, index) {
    const current = currentDraft();
    return source.scan.variant
      ? acknowledgedVariantGap(current, dataset, source.id, index, variantSave.readAccepted(dataset, { kind: "gap", report: source.id, gap: index }), null)
      : acknowledgedGap(current, source.id, index);
  }
  function receiptInput(source, index, current) {
    if (!source.scan.variant) return { pgn: current.pgn ?? "", identity: currentDraftIdentity(current) };
    const pgn = gapDraft.read(dataset, { kind: "gap", report: source.id, gap: index })?.pgn ?? "";
    return { pgn, identity: draftIdentity(pgn) };
  }
  function gapDraftSnapshot(source, index, key, current, pendingVariant = null) {
    const { pgn: localPgn, identity } = receiptInput(source, index, current);
    const pgn = source.scan.variant
      ? gapDraft.read(dataset, { kind: "gap", report: source.id, gap: index })?.pgn ?? pendingVariant?.draft.pgn ?? localPgn
      : localPgn;
    const branchPgn = cachedBranchPgn(analysisDrafts, key, source.scan.route.fen);
    return { pgn: pgn.trim() ? pgn : "", identity, branchPgn, branchIdentity: branchPgn, hasChoices: !source.scan.variant && hasStagedChoices(current) };
  }
  useEffect(() => {
    if (!report || !receiptWaiting || document.hidden || nestedEditorOpen) return;
    const receipt = receiptWaiting;
    const generation = reportGeneration.current;
    let cancelled = false;
    async function continueAcceptedSave() {
      const initial = currentDraft();
      const { pgn, identity, branchPgn, hasChoices } = gapDraftSnapshot(report, gapIndex, receiptDraftKey, initial);
      const digest = receipt.draftDigest && (pgn.trim() || hasChoices) ? draftDigest(identity) : null;
      const branchDigest = receipt.draftDigest && branchPgn
        ? draftDigest(draftIdentity(branchPgn, linkedReport ? null : "recorded_lead_in", noReplacements)) : null;
      await withDraftLock(storage, () => {
        const latest = currentDraft();
        if (cancelled || !mounted.current || document.hidden || generation !== reportGeneration.current ||
            evidenceScope(latest, observedReport()?.basis) !== currentEvidence ||
            currentReceipt(report, gapIndex)?.command !== receipt.command ||
            [analysisDrafts, comparisonOnlyDrafts].some(cache => hasRetainedGapEditor(cache, receiptDraftKey))) return;
        const currentSnapshot = gapDraftSnapshot(report, gapIndex, receiptDraftKey, latest);
        if (currentSnapshot.identity !== identity || currentSnapshot.branchIdentity !== branchPgn) {
          refreshJournal();
          return;
        }
        const pastedMatches = Boolean(digest && digest === receipt.draftDigest);
        const branchesMatch = (branchPgn === pgn && pastedMatches) || Boolean(branchDigest && branchDigest === receipt.draftDigest);
        const retainedPgn = pgn.trim() && !pastedMatches ? pgn : "";
        const retainedBranches = branchPgn && !branchesMatch ? branchPgn : "";
        const retainedChoices = hasChoices && !pastedMatches;
        if (retainedPgn || retainedBranches || retainedChoices) {
          setStaleDraft({ evidence: currentEvidence, pgn: retainedPgn, branchPgn: retainedBranches, hasChoices: retainedChoices, key: receiptDraftKey,
            receipt: receipt.command, identity, branchIdentity: branchPgn });
          return;
        }
        advanceAfterSave(report, gapIndex, linkedReport ? report.authored : receipt.previous);
      });
    }
    void continueAcceptedSave();
    return () => { cancelled = true; };
  }, [receiptWaiting?.command, receiptWaiting?.draftDigest, receiptDraftIdentity, receiptBranchPgn, report?.id, gapIndex, disclosureBasis, nestedEditorOpen]);

  useEffect(() => {
    if (!waitingNext || !preparedReport || waitingNext !== report?.id) return;
    void withDraftLock(storage, () => {
      const latest = currentDraft();
      if (!mounted.current || document.hidden || latest.report !== report.id || latest.index !== null || latest.pgn?.trim()) return;
      const replacement = availableReplacement(report);
      if (replacement) adoptPrepared(replacement, replacement.page.total ? 0 : null);
    });
  }, [waitingNext, preparedReport, report?.id]);

  function save(command, batched) {
    const scoped = command.dataset === undefined ? { ...command, dataset } : command;
    return run(() => {
      if (scoped.dataset !== dataset) throw new Error("Return to the original Tempo profile to retry this save.");
      return sendSave(scoped, batched);
    }, { command: scoped.command });
  }
  async function sendSave(command, batched) {
    const digest = draftDigest(draftIdentity(command.draft.pgn, command.draft.anchor, command.replacements));
    const showProgress = message => setCommandFeedback({ command: command.command, message });
    showProgress(batched ? "Saving continuation in batches…" : "Saving continuation…");
    const claimed = await withDraftLock(storage, () => {
      const latest = currentDraft();
      if (!latest.pending && (latest.report !== command.draft.report || latest.index !== command.draft.gap ||
          currentDraftIdentity(latest) !== draftIdentity(command.draft.pgn, command.draft.anchor, command.replacements))) return false;
      return claimCommand(storage, "save", command);
    });
    if (!claimed) {
      refreshJournal();
      setReload(n => n + 1);
      return;
    }
    refreshJournal();
    const stopProgress = command.replacements ? undefined : observeSaveProgress(command, showProgress);
    let receipt;
    try {
      receipt = await commandAttempt(command.replacements ? "coverage/replace" : "coverage/save", command, AUTHORING_ATTEMPT_MS);
    } catch(e) {
      if (mounted.current && e.code === "stale_dataset") variantSave.retryContext();
      if (e.code === "opening_answer_withheld") {
        const latest = currentDraft();
        if (JSON.stringify(latest.pending) === JSON.stringify(command)) {
          onDurableDenial.current?.(dataset, { kind: "report", report: command.draft.report }, e.message);
        }
      }
      const stale = e.code === "stale_gap" || e.code === "gap_save_interrupted";
      if(stale || e.code==="opening_reply_conflict" || e.code==="replacement_over_budget" || e.code==="replacement_preview_unavailable" ||
          (command.atomic && e.code === "content_over_budget")) {
        if (await withDraftLock(storage, () => settleCommand(storage, "save", command)) && (!stale || invalidateGapProof(dataset, command.draft))) {
          clearPreview();
          setError(e.message);
        }
        return;
      }
      throw e;
    } finally {
      stopProgress?.();
    }
    if (receipt?.command !== command.command || !Array.isArray(receipt.lines) || !receipt.lines.length ||
        !receipt.lines.every(line => typeof line === "string" && line.length > 0))
      throw new Error("Save acknowledgement was incomplete. Retry the same save.");
    const savedReport = report?.id === command.draft.report ? report : null;
    const previous = !savedReport || savedReport.model_superseded ? null : savedReport.authored;
    await withDraftLock(storage, () => settleCommand(storage, "save", command, {
      report: command.draft.report, gap: command.draft.gap, replacement: Boolean(command.replacements), previous,
      draftDigest: digest,
    }));
  }
  function observeSaveProgress(command, showProgress) {
    const delivery = running.current;
    const view = viewIdentity(currentDraft());
    let timer;
    let request;
    const observer = { owns, stop };

    function owns(current) {
      return mounted.current && running.current === delivery &&
        current.pending?.command === command.command && viewIdentity(current) === view;
    }
    function eligible() {
      return saveProgress.current === observer && owns(currentDraft()) && !document.hidden;
    }
    function schedule() {
      clearTimeout(timer);
      if (eligible() && !request) timer = setTimeout(poll, 750);
    }
    async function poll() {
      if (!eligible() || request) return;
      const reading = new AbortController();
      request = reading;
      try {
        const state = await readView("coverage/save/" + command.command, reading.signal);
        if (state && eligible() && !reading.signal.aborted) {
          showProgress(`Saving continuation. ${state.finished} of ${state.total} lines complete…`);
        }
      } catch { /* The save command has its own acknowledgement. */ }
      finally {
        request = undefined;
        schedule();
      }
    }
    function visibilityChanged() {
      if (document.hidden) {
        clearTimeout(timer);
        request?.abort();
      } else {
        schedule();
      }
    }
    function stop() {
      if (saveProgress.current === observer) saveProgress.current = null;
      clearTimeout(timer);
      request?.abort();
      document.removeEventListener("visibilitychange", visibilityChanged);
    }

    if (!owns(currentDraft())) return;
    saveProgress.current?.stop();
    saveProgress.current = observer;
    document.addEventListener("visibilitychange", visibilityChanged);
    schedule();
    return stop;
  }
  function applyOrder(pending) {
    const scoped = { ...pending, dataset };
    return run(() => sendApply(scoped), { command: scoped.command });
  }
  async function sendApply(pending) {
    if (!await withDraftLock(storage, () => claimCommand(storage, "apply", pending))) {
      refreshJournal();
      return;
    }
    refreshJournal();
    try {
      const reply = await commandAttempt("coverage/" + pending.report + "/apply", { command: pending.command, dataset }, AUTHORING_ATTEMPT_MS);
      if (reply?.command !== pending.command || reply.id !== pending.report ||
          !Number.isSafeInteger(reply.cards) || reply.cards < 0) {
        throw new Error("Retry applying the opening order.");
      }
      await withDraftLock(storage, () => settleCommand(storage, "apply", pending, { report: reply.id, cards: reply.cards }));
    } catch(e) {
      if (mounted.current && e.code === "stale_dataset") variantSave.retryContext();
      if (e.code === "stale_gap" || e.code === "coverage_model_superseded") {
        if (await withDraftLock(storage, () => settleCommand(storage, "apply", pending))) setError(e.message);
        return;
      }
      throw e;
    }
  }
  async function recoverPredecessor(kind) {
    const key = predecessor + "." + kind;
    const candidate = stored(key);
    const report = kind === "save" ? candidate?.draft?.report : candidate?.report;
    if (!report) return;
    await run(async () => {
      const generation = reportGeneration.current;
      const proof = await readWorkspaceView("coverage/" + encodeURIComponent(report) + "/gaps", undefined,
        { key: "coverage/recovery" });
      if (!mounted.current) return;
      if (proof?.id !== report) throw new Error("Coverage recovery could not verify the original report.");
      if (proof.dataset === dataset) {
        observeReportDisclosure(proof);
        if (reportOf(currentDraft()) === report) {
          if (isWithheldReportPage(proof, report, dataset)) withholdReport(report, withheldReportMessage);
          else if (reportBasisChanged(proof)) rejectReport(changedReportMessage);
          else if (generation === reportGeneration.current && proof.verified_dataset === dataset &&
              !observedReport() && isReportPage(proof, report, dataset)) {
            const earlier = [...readingReportPages.current].filter(reading => reading.id === report);
            if (earlier.length) {
              for (const reading of earlier) reading.controller.abort();
              publishReport(proof);
            }
          }
        }
      }
      if (proof.dataset !== dataset || proof.verified_dataset !== dataset) {
        throw new Error("Return to the original Tempo profile to recover this Coverage command.");
      }
      await navigator.locks.request(key, { ifAvailable: true }, predecessorLock => {
        if (!predecessorLock) throw new Error("This Coverage command is being recovered in another tab. Retry.");
        return withDraftLock(storage, () => navigator.locks.request(storage + "." + kind, { ifAvailable: true }, currentLock => {
          if (!currentLock) throw new Error("This Coverage command is being recovered in another tab. Retry.");
          if (!mounted.current || JSON.stringify(stored(key)) !== JSON.stringify(candidate)) return;
          const existing = currentDraft();
          if (existing.pending || existing.applyCommand) throw new Error("Resolve the current Coverage command first.");
          localStorage.setItem(storage + "." + kind, JSON.stringify({ ...candidate, dataset }));
          localStorage.setItem(storage, JSON.stringify({ ...stored(storage), report }));
          localStorage.removeItem(key);
          window.dispatchEvent(new window.Event(journalChanged));
        }));
      });
    });
  }

  const isPending = command => command === draft.pending?.command || command === draft.applyCommand?.command;
  const busy = !!work && (work.command ? isPending(work.command) : work.view === viewIdentity(draft));
  const locked = busy || !!draft.pending || !!draft.applyCommand;
  const variantSaveBlocked = variantSave.saving || !!variantSave.pending;
  const staged = gap && report ? stagedLead(report, gap, gapIndex, draft) : null;
  const edit={report:report?.id,gap:draft.index,pgn:draft.pgn??"",
    ...(stagedFor(report, gapIndex, draft) ? { anchor: "recorded_lead_in" } : {})};
  const replacements = draft.replacements ?? noReplacements;
  const hasReplacements = hasStagedChoices(draft);

  async function readReportPage(id, signal, consume, mutate = false) {
    const controller = new AbortController();
    const reading = { id, controller, revokedVariants: new Set(), observedBasis: null, denial: null };
    readingReportPages.current.add(reading);
    try {
      const page = await readViewWithRetry("coverage/" + encodeURIComponent(id) + "/gaps",
        AbortSignal.any([signal, controller.signal]), mutate ? "coverage/scan-result" : "coverage/first-page");
      const deliver = () => {
        if (controller.signal.aborted || signal.aborted) return;
        let denial = reading.denial;
        if (reading.revokedVariants.has(reportVariantScope(page))) denial = withheldReportMessage;
        if (!denial && reading.observedBasis !== null && reading.observedBasis !== page?.disclosure_basis) denial = changedReportMessage;
        return consume(page, denial);
      };
      return mutate ? await withDraftLock(storage, deliver) : deliver();
    } catch (error) {
      if (!controller.signal.aborted) throw error;
    } finally {
      readingReportPages.current.delete(reading);
    }
  }

  function observeReportDisclosure(proof) {
    // A recovery proof can arrive before the same report's first page has published an owner.
    for (const reading of readingReportPages.current) {
      if (reading.id !== proof.id) continue;
      if (proof.withheld === true) reading.denial = withheldReportMessage;
      else if (typeof proof.disclosure_basis === "string" && proof.disclosure_basis) {
        if (reading.observedBasis === null) reading.observedBasis = proof.disclosure_basis;
        else if (reading.observedBasis !== proof.disclosure_basis) reading.denial ??= changedReportMessage;
      }
    }
  }

  function observedReport() {
    const owner = reportOwner.current;
    return owner?.visible ? owner : null;
  }

  function reportBasisChanged(page) {
    const owner = currentReportOwner();
    return typeof page.disclosure_basis === "string" && owner?.basis && owner.basis !== page.disclosure_basis;
  }

  function publishReport(page) {
    reportOwner.current = { id: page.id, variant: reportVariantScope(page), basis: page.disclosure_basis, visible: true };
    setReport(current => keepReportFreshness(page, current));
    setReportDataset(dataset);
  }

  function resetVariantEvidence(scope, source) {
    if (!scope || mountedVariantScope.current !== scope) return;
    // The source has already cleared its own cache or returned freshly filtered rows.
    setVariantEvidenceRevision(prior => ({
      editor: prior.editor + (source === "override" ? 0 : 1),
      replacements: prior.replacements + (source === "replacements" ? 0 : 1),
    }));
  }

  function currentReportOwner() {
    const owner = reportOwner.current;
    return owner && owner.id === reportOf(currentDraft()) ? owner : null;
  }

  function resetReportReads(source) {
    reportGeneration.current++;
    const owner = reportOwner.current;
    resetVariantEvidence((observedReport() ?? currentReportOwner())?.variant, source);
    if (owner) reportOwner.current = { ...owner, visible: false };
    scanOwner.current?.controller.abort();
    cancelGapPages();
    setAppendState(null);
    setSelectedGap(null);
    setCheckedGap(null);
    setStaleDraft(null);
    setFastReport(null);
    setPreparedReport(null);
    setRefreshingScan(false);
    setWaitingNext(null);
    setRequestedReview(null);
    setSummary(null);
    clearPreview();
  }

  function concealReport(source) {
    resetReportReads(source);
    setReport(null);
  }

  function rejectReport(message, source) {
    concealReport(source);
    setError(message);
  }

  function allowPage(page, basis) {
    if (page.disclosure_basis === basis) return true;
    rejectReport(changedReportMessage);
    return false;
  }

  function clearPreview() {
    previewOwner.current?.controller.abort();
    previewOwner.current = null;
    setPreview(null);
    setTrim(null);
    setConfirmation(null);
  }
  function withholdReport(id, message, basis) {
    if (!mounted.current || reportOf(currentDraft()) !== id ||
        (basis !== undefined && observedReport()?.basis !== basis)) return;
    // An addressed denial can cover the lead-in as well as the optional result.
    observeReportDisclosure({ id, withheld: true });
    rejectReport(message);
  }
  function withholdVariantReport(address, message, source) {
    if (!mounted.current) return;
    const owner = currentReportOwner();
    const scope = address.kind === "gap"
      ? (owner && address.report === owner.id ? owner.variant : null)
      : variantScope(address);
    if (address.kind === "gap") {
      observeReportDisclosure({ id: address.report, withheld: true });
      if (!scope) {
        withholdReport(address.report, message);
        return;
      }
    }
    if (!scope) return;
    // A first page has no published owner yet. Check its delivered variant against denials received during the read.
    for (const reading of readingReportPages.current) reading.revokedVariants.add(scope);
    // Concealment retires the projection, but a reload still addresses the retained report owner.
    if (scope === owner?.variant) rejectReport(message, source);
    else resetVariantEvidence(scope, source);
  }
  function invalidateGapProof(profile, address) {
    const current = currentDraft();
    if (!mounted.current || profile !== dataset || reportOf(current) !== address.report || gapOf(current) !== address.gap) return;
    inspectionEpoch.current++;
    setCheckedGap(null);
    setInspectionRetry(value => value + 1);
    setReport(old => old?.id === address.report ? { ...old, stale: true } : old);
    return true;
  }
  async function submitVariant(payload, submit = variantSave.save) {
    const result = await submit(payload);
    if (result?.status === "withheld") {
      onDurableDenial.current?.(payload.expected.dataset, payload.draft.address, result.message);
    } else if (result?.status === "stale" && payload.draft.address.kind === "gap") {
      invalidateGapProof(payload.expected.dataset, payload.draft.address);
    }
  }
  function isCurrent(candidate, choices) {
    const latest = currentDraft();
    const anchor = stagedFor(report, gapIndex, latest) ? "recorded_lead_in" : undefined;
    return candidate.anchor === anchor && mounted.current && latest.report === candidate.report && latest.index === candidate.gap &&
      latest.pgn === candidate.pgn && !settledGap(latest, candidate.report, candidate.gap) &&
      JSON.stringify(latest.replacements ?? noReplacements) === JSON.stringify(choices);
  }
  async function readDraftPreview(path, payload, candidate, choices, show) {
    const scope = currentEvidence;
    const owns = () => scope === evidenceScope(currentDraft(), observedReport()?.basis) &&
      isCurrent(candidate, choices);
    if (document.hidden || !owns()) return;
    previewOwner.current?.controller.abort();
    const controller = new AbortController();
    const request = { controller, owns };
    previewOwner.current = request;
    try {
      const reply = await disposableAttempt(path, payload, controller.signal, AUTHORING_ATTEMPT_MS);
      if (previewOwner.current === request && request.owns()) return show(reply);
    } catch (error) {
      if (previewOwner.current === request && error.code === "opening_answer_withheld") {
        withholdReport(candidate.report, error.message, disclosureBasis);
      } else if (error.code === "stale_gap") {
        if (previewOwner.current !== request || !request.owns()) return;
        invalidateGapProof(dataset, candidate);
      }
      throw error;
    } finally {
      if (previewOwner.current === request) previewOwner.current = null;
    }
  }
  function previewDraft(candidate, choices) {
    clearPreview();
    return readDraftPreview("coverage/preview", { ...candidate, replacements: choices }, candidate, choices,
      view => setPreview({ ...view, draft: candidate, choices }));
  }
  async function applyCorrection(correction) {
    if (!isCurrent(correction.draft, correction.choices)) return;
    const next = { ...correction.draft, pgn: correction.pgn };
    if (!await update({ pgn: next.pgn, replacements: correction.nextChoices },
      draftIdentity(correction.draft.pgn, correction.draft.anchor, correction.choices))) return;
    await previewDraft(next, correction.nextChoices);
  }
  function correct(conflict, reply) {
    setTrim(null);
    setConfirmation(null);
    return readDraftPreview("coverage/correct", {
      draft: edit, position: conflict.position, movement: reply?.movement,
    }, edit, replacements, correction => {
      const nextChoices = reply ? { ...replacements, [conflict.position]: reply.movement } : replacements;
      const outcome = { ...correction, draft: edit, choices: replacements, nextChoices };
      if (outcome.trims.length) setTrim(outcome);
      else return applyCorrection(outcome);
    });
  }
  async function removeChoice(position) {
    const next = { ...replacements };
    delete next[position];
    if (!await update({ replacements: next }, draftIdentity(edit.pgn, edit.anchor, replacements))) return;
    await previewDraft(edit, next);
  }
  async function showMoreGaps() {
    if (document.hidden || appendRequest.current) return;
    const { id, gaps } = report;
    const offset = gaps.length;
    const view = viewIdentity(currentDraft());
    const generation = reportGeneration.current;
    const request = subscribeGapPage(gapPages.current, dataset, view, id, offset);
    appendRequest.current = request;
    setAppendState({ view, offset });
    try {
      const page = await request.result;
      if (!mounted.current || request.signal.aborted || generation !== reportGeneration.current || viewIdentity(currentDraft()) !== view) return;
      if (!allowPage(page, disclosureBasis)) return;
      setReport(current => current?.id === id && current.gaps.length === offset && current.disclosure_basis === disclosureBasis
        ? { ...keepReportFreshness(current, page), gaps: [...current.gaps, ...page.gaps] }
        : current);
    } catch (failure) {
      if (mounted.current && !request.signal.aborted && generation === reportGeneration.current && viewIdentity(currentDraft()) === view) {
        rejectReport(failure.message);
      }
    } finally {
      request.release();
      appendRequest.current = null;
      if (mounted.current) setAppendState(null);
    }
  }
  const append = appendState?.view === viewIdentity(draft) &&
    appendState.offset === report?.gaps.length ? appendState : null;
  const currentPreview = preview && isCurrent(preview.draft, preview.choices) ? preview : null;
  const conflicts = currentPreview?.conflicts ?? [];
  const replacement = currentPreview?.replacement;
  const confirming = replacement && confirmation === replacement.command;
  const saveAcknowledgement = draft.saveAcknowledgement?.report === reportId ? draft.saveAcknowledgement : null;
  const saved = reportId && settledGap(draft, reportId, gapIndex);
  const previous = saveAcknowledgement ? saveAcknowledgement.previous : draft.previous;
  const pendingFeedback = commandFeedback && isPending(commandFeedback.command) ? commandFeedback : null;
  const alert = error || pendingFeedback?.error;
  const status = pendingFeedback?.message;
  const blocked = locked || ((report?.stale || fastReport === reportId) && !gap) || Boolean(saved);
  const legacySaved = draft.savedReport === reportId || (saveAcknowledgement && !Number.isSafeInteger(saveAcknowledgement.gap));
  const blockedSelection = locked || Boolean(legacySaved);
  const reviewStart = requestedReview?.report === reportId && requestedReview?.index === gapIndex &&
    requestedReview?.basis === disclosureBasis ? requestedReview : null;
  const hasGap = Boolean(gap);
  useEffect(() => {
    if (!reviewStart || !hasGap || !gapHeading.current) return;
    gapHeading.current.focus({ preventScroll: true });
    gapHeading.current.scrollIntoView({ block: "start" });
  }, [reviewStart, hasGap]);
  const gapAddress = { kind: "gap", report: requestedReport, gap: gapIndex };
  const gapInput = sameAddress(gapDraft.input?.address, gapAddress) ? gapDraft.input : null;
  const variantDraftDirty = Boolean(gapInput?.pgn.trim());
  const scanDraft = addressedDraft(draft);
  const boardDraftDirty = Boolean(retainedStaleDraft || receiptWaiting || nestedEditorOpen) || variantDraftDirty || hasReplacements || Boolean(draft.pgn?.trim());
  const markBoard = onOutside && gap && report.scan.route?.fen === standardStart ? gapPosition(report, gap) : null;
  const markMove = markBoard?.history({ verbose: true }).at(-1);
  const markAction = markMove && markBoard.moveNumber() <= 10 && <button type="button" onClick={() => {
    const { repertoire, variant, color, route } = report.scan;
    onOutside({ dataset, outside: {
      color, target: variant ?? repertoire, name: report.variant_name ?? reportBook?.example_line,
      route: { fen: route.fen, moves: [...route.moves, ...gap.moves].slice(0, -1) }, movement: markMove.lan,
    } });
  }}>Review marking {markMove.san} outside repertoire</button>;
  const throughMove = <label>Through my move <input disabled={locked} type="number" min="1" max="100"
    value={draft.through ?? 10} onChange={event => update({ through: event.target.value })} /></label>;
  const activeReview = Boolean(report && Number.isSafeInteger(gapIndex) && (!saved || receiptWaiting));
  const preparedNavigation = availableReplacement(report, preparedReport);
  const previousRank = replacementRank(preparedNavigation, candidateGap, -1) ?? gapIndex;
  const skipRank = replacementRank(preparedNavigation, candidateGap, 1);
  return <section className={activeReview ? "scoped-gap-review" : undefined}>
    {detachedEdit?.basis && report && detachedEdit.basis === disclosureBasis && <section>
      <p role="status">Another tab moved to a different gap. Your edit is retained here.</p>
      <pre style={{ whiteSpace: "pre-wrap" }}>{detachedEdit.pgn}</pre>
      <button type="button" onClick={() => setDetachedEdit(null)}>Discard retained edit</button>
    </section>}
    {activeReview && <nav className="priority-gap-toolbar" aria-label="Gap navigation">
      <button type="button" disabled={locked || boardDraftDirty} onClick={() => navigateFromView(() => {
        const replacement = availableReplacement(report);
        return replacement ? adoptPrepared(replacement, null) : open(null);
      })}>Back to list</button>
      <button type="button" disabled={blockedSelection || boardDraftDirty || previousRank <= 0} onClick={() => navigateFromView(() => navigate(-1))}>Previous gap</button>
      <span>Gap {gapIndex + 1} of {report.total} · {report.variant_name ?? reportBook?.example_line ?? "Repertoire"}</span>
      <button type="button" disabled={blockedSelection || boardDraftDirty || (skipRank === null && gapIndex + 1 >= report.total)} onClick={() => navigateFromView(() => navigate(1))}>Skip</button>
    </nav>}
    {activeReview && nestedRecovery && <GapAnalysisWorkspace key={currentEvidence}
      route={{ fen: report.scan.route.fen, moves: [...report.scan.route.moves, ...candidateGap.moves] }}
      draftCache={nestedCache} draftKey={activeDraftKey} color={report.scan.color} dataset={dataset}
      book={report.scan.repertoire} saveDisabled nestedOnly onSettings={onSettings} renderEditor={renderEditor}
      onEditingChange={open => setGapEditor({ key: activeDraftKey, open })}
      onWithheld={() => withholdReport(report.id, withheldReportMessage, disclosureBasis)} />}
    {activeReview && retainedStaleDraft && !nestedRecovery && <section>
      <p role="status">This gap is no longer open. Your unsaved draft is retained.</p>
      {retainedStaleDraft.pgn && <><p>Pasted draft</p>
        <pre className="retained-gap-draft" style={{ whiteSpace: "pre-wrap" }}>{retainedStaleDraft.pgn}</pre></>}
      {retainedStaleDraft.branchPgn && <><p>Draft branches</p>
        <pre className="retained-gap-branches" style={{ whiteSpace: "pre-wrap" }}>{retainedStaleDraft.branchPgn}</pre></>}
      {retainedStaleDraft.hasChoices && <p>Staged repertoire changes are retained.</p>}
      <button type="button" disabled={locked || sameAddress(variantSave.pending?.draft.address, gapAddress)} onClick={() => withDraftLock(storage, () => {
        if (variantSave.readPending(dataset, gapAddress) ||
            [analysisDrafts, comparisonOnlyDrafts].some(cache => hasRetainedGapEditor(cache, activeDraftKey))) return;
        const latest = currentDraft();
        if (latest.pending || latest.applyCommand ||
            evidenceScope(latest, observedReport()?.basis) !== retainedStaleDraft.evidence ||
            currentReceipt(report, gapIndex)?.command !== retainedStaleDraft.receipt) {
          refreshJournal();
          return;
        }
        const snapshot = gapDraftSnapshot(report, gapIndex, retainedStaleDraft.key, latest);
        if (snapshot.identity !== retainedStaleDraft.identity || snapshot.branchIdentity !== retainedStaleDraft.branchIdentity) {
          if (!retainedStaleDraft.receipt) setStaleDraft({ ...retainedStaleDraft, ...snapshot });
          refreshJournal();
          return;
        }
        analysisDrafts.delete(retainedStaleDraft.key);
        setStaleDraft(null);
        if (retainedStaleDraft.receipt) advanceAfterSave(report, gapIndex, linkedReport ? report.authored : receiptWaiting.previous);
        else {
          closeRank(report, gapIndex);
          navigate(navigationDirection.current, report, gapIndex, candidateGap);
        }
      })}>Discard draft and continue</button>
    </section>}
    {activeReview && !gap && !nestedRecovery && !error && !retainedStaleDraft && <p role="status">Opening the next gap…</p>}
    {activeReview && !gap && !nestedRecovery && error && !retainedStaleDraft && <button type="button" disabled={locked} onClick={() => {
      setError("");
      setInspectionRetry(value => value + 1);
    }}>Retry gap check</button>}
    {refreshingScan && !activeReview && <p role="status">Refreshing the repertoire scan…</p>}
    <div hidden={activeReview}><h2>Repertoire gaps</h2>
    {boardStart ? <fieldset>
      <legend>Coverage from the board</legend>
      <p>{notation(position(boardStart.route)) || "Starting position"} · {boardStart.book.color}</p>
      {throughMove}
      <button type="button" disabled={locked || boardDraftDirty || scanDraft.dirty}
        onClick={() => run(scanBoardPosition)}>Scan from board position</button>
      <button type="button" disabled={locked} onClick={() => setBoardStart(null)}>Choose another starting line</button>
      {(boardDraftDirty || scanDraft.dirty) && <p>Save or clear the current gap draft to scan from the board.</p>}
    </fieldset> : <fieldset><label>Repertoire <select disabled={locked} value={book ? repertoireKey(book) : ""} onChange={e=>{setShowOverride(false);update({book:e.target.value,variant:"",variantDataset:null});}}>
      {!book && <option value="" disabled>Select a repertoire</option>}
      {books.map(b=><option key={repertoireKey(b)} value={repertoireKey(b)}>{b.example_line} ({b.color})</option>)}</select></label>
      {picker.error && <p role="alert">{picker.error.message}</p>}
      {(picker.error || picker.more) && <button type="button" disabled={locked || picker.busy}
        onClick={() => picker.load(picker.error?.append ?? true)}>
        {picker.error ? "Retry loading repertoires" : "Load more repertoires"}
      </button>}
      {pickerLookupFailed && <button type="button" disabled={locked} onClick={() => setPickerLookupRetry(count => count + 1)}>
        Retry saved repertoire lookup
      </button>}
      {book && <VariantPicker dataset={variantSave.dataset} retryContext={variantSave.retryContext} key={repertoireKey(book)} book={book} choices={variantChoices} variant={selectedId}
        onSelect={variant => {setShowOverride(false);update({variant,variantDataset:variantSave.dataset});}} />}
      {book && draft.variant && !selectedId && <p role="status">{variantPending
        ? "Waiting to confirm the saved variant."
        : "The saved variant is unavailable. Scans use the base repertoire."}</p>}
      {book && selectedId && <button type="button" onClick={() => setShowOverride(value => !value)}>
        {showOverride ? "Close variant editor" : "Edit variant"}
      </button>}
      <label>Starting line (PGN) <input disabled={locked} placeholder="1. e4 e5 2. Nf3 Nc6 3. Bc4" value={draft.line??""} onChange={e=>update({line:e.target.value})}/></label>
      {throughMove}
      <button disabled={locked || scanDraft.dirty || !book || Boolean(variantPending)} onClick={()=>run(()=>scan(inputScan()))}>Scan repertoire</button>
      {scanDraft.dirty && <p>Save or clear the current gap draft before scanning.</p>}
    </fieldset>}
    {showOverride && override && <React.Fragment key={variantChoices.scope + ":" + selectedId + ":" + variantEditRevision}>
      <VariantReplacements key={"replacements:" + variantEvidenceRevision.replacements} address={override}
        saveBlocked={variantSaveBlocked} dataset={variantSave.dataset} save={submitVariant}
        onWithheld={(address, message) => withholdVariantReport(address, message, "replacements")} />
      <VariantEditor key={"override:" + variantEvidenceRevision.editor} override={override} baseName={book.example_line}
        editedPgn={overrideInput?.pgn ?? ""} onEditPgn={pgn => editOverride(input => ({ ...input, pgn }))}
        editedPly={overrideInput?.address.ply?.toString() ?? ""}
        onEditPly={ply => editOverride(input => ({ ...input, address: { ...input.address, ply: ply === "" ? null : Number(ply) } }))}
        variantName="variant" saveBlocked={variantSaveBlocked} dataset={variantSave.dataset}
        onWithheld={(address, message) => withholdVariantReport(address, message, "override")}
        save={payload => submitVariant(payload, overrideDraft.submit)} />
    </React.Fragment>}
    </div>
    {(!report || (!activeReview && saved)) && scanDraft.dirty && <section>
      <p role="status">An unsaved draft belongs to a gap that is unavailable for editing. Reload it or discard the draft before scanning.</p>
      <button type="button" disabled={locked || sameAddress(variantSave.pending?.draft.address, scanDraft.address)}
        onClick={() => discardUnavailableDraft(scanDraft)}>Discard unavailable gap draft</button>
    </section>}
    {variantSave.pending && <>
      <button type="button" disabled={variantSave.saving}
        onClick={() => submitVariant(variantSave.pending)}>Retry same variant save</button>
      <button type="button" disabled={variantSave.saving}
        onClick={() => variantSave.discard(variantSave.pending)}>Discard pending variant save</button>
    </>}
    {variantSave.notice && <p role="status">{variantSave.notice}</p>}
    {variantSave.contextError && <><p role="status">Variant saves are unavailable. {variantSave.contextError}</p>
      <button type="button" onClick={variantSave.retryContext}>Retry connecting variant saves</button>
    </>}
    {busy && <p role="status">Working…</p>}{alert && <p role="alert">{alert}</p>}
    {error && (!report || !books.length) && <button disabled={busy} onClick={() => {
      setError("");
      setReload(n => n + 1);
    }}>Reload gaps</button>}{status && <p role="status">{status}</p>}
    {legacy.map(kind => <button key={kind} disabled={locked}
      onClick={() => recoverPredecessor(kind)}>Recover previous Coverage {kind === "save" ? "save" : "order"}</button>)}
    {draft.applyCommand && <button disabled={busy} onClick={() => applyOrder(draft.applyCommand)}>Retry applying order</button>}
    {pendingSave && (!report || !gap) && <button disabled={busy} onClick={() => save(pendingSave)}>Retry same save</button>}
    {report && <><div hidden={activeReview}><h3>{report.variant_name ?? reportBook?.example_line ?? "Repertoire"} · {report.scan.color}</h3>
      <p>From {notation(position(report.scan.route))||"the starting position"} through your move {report.scan.through} · {report.model}</p>
      <p>Outside-repertoire marks apply to Priority gaps. This scan shows the forecast for the selected repertoire.</p>
      <p>Authored {range(report.authored,report.unresolved)}
        {coverageChange?.report === report.id && ` (from ${percent(coverageChange.previous)} before save)`} {!report.scan.variant && <>· Personally studied {currentSummary?.unavailable ? <button onClick={() => setSummaryRetry(n => n + 1)}>Retry summary</button> : currentSummary ? range(currentSummary.studied,report.unresolved) : "Loading…"}</>}</p>
      <p>{report.total === 1 ? "1 gap to cover" : `${report.total} gaps to cover`} · Ended early {percent(report.ended)} · Unresolved {percent(report.unresolved)} (conflicting replies {percent(report.conflict)})</p>
      {report.stale && <p role="status">Showing an earlier scan until refreshed results are available.</p>}
      {report.model_superseded && !report.scan.variant && <p>Rescan with the current model before applying this order to due opening reviews.</p>}
      {(report.model_superseded||report.stale||error||saved||previous!=null) && <button disabled={locked || scanDraft.dirty || !canRetryReport} onClick={()=>run(()=>scan(report.scan,report.model_superseded ? null : previous))}>Retry scan</button>}
      {!report.scan.variant && <button disabled={locked||Boolean(saved)||report.stale||report.model_superseded} onClick={()=>applyOrder({ report: report.id, command: crypto.randomUUID() })}>Apply to opening order for due reviews</button>}
      {report.gaps.length>0 && <button disabled={blockedSelection} onClick={()=>navigateFromView(() => open(nextRank(currentDraft(),report,-1)))}>Work on next gap</button>}
      </div>
      {gap && report.scan.variant && <section>
        <h3 className="analysis-result-accessible" ref={gapHeading} tabIndex={-1}>Your {report.scan.color} reply</h3>
        <p className="analysis-result-accessible">{lead(report,gap).text}</p>
        {selectedId === report.scan.variant && book?.id === report.scan.repertoire && book?.color === report.scan.color
          ? <GapAnalysisWorkspace key={currentEvidence}
            route={{ fen: report.scan.route.fen, moves: [...report.scan.route.moves, ...gap.moves] }}
            draftCache={analysisDrafts} draftKey={activeDraftKey} onEditingChange={open => setGapEditor({ key: activeDraftKey, open })}
            color={report.scan.color} dataset={dataset} book={report.scan.repertoire} owner={report.scan.variant}
            actions={markAction} saveDisabled={blocked || variantSaveBlocked} onSettings={onSettings} renderEditor={renderEditor}
            pastedPgn={gapInput?.pgn ?? ""}
            onPastedPgn={pgn => gapDraft.update({ dataset, address: gapAddress, pgn })}
            onWithheld={() => withholdVariantReport(gapAddress, withheldReportMessage)}
            onConfirm={pgn => {
              gapDraft.update({ dataset, address: gapAddress, pgn });
              void run(async () => {
                const candidate = { address: gapAddress, pgn };
                const controller = new AbortController();
                previewOwner.current?.controller.abort();
                const input = gapDraft.read(dataset, gapAddress);
                const owns = () => !document.hidden && gapDraft.read(dataset, gapAddress) === input &&
                  currentDraft().report === gapAddress.report && currentDraft().index === gapAddress.gap &&
                  observedReport()?.basis === disclosureBasis;
                const delivery = { controller, owns };
                previewOwner.current = delivery;
                let result;
                try {
                  result = await disposableAttempt("coverage/variants/preview", { ...candidate, dataset }, controller.signal, AUTHORING_ATTEMPT_MS);
                  if (controller.signal.aborted || previewOwner.current !== delivery || !owns()) return;
                  if (result.dataset !== dataset || !sameAddress(result.address, gapAddress) || !result.command || !result.draft || !["base", "variant"].includes(result.destination)) throw new Error("Variant preview was incomplete.");
                } catch (error) {
                  if (controller.signal.aborted || previewOwner.current !== delivery) return;
                  if (error.code === "opening_answer_withheld") withholdVariantReport(gapAddress, error.message);
                  else if (error.code === "stale_gap") {
                    if (!owns()) return;
                    invalidateGapProof(dataset, gapAddress);
                  }
                  throw error;
                } finally { if (previewOwner.current === delivery) previewOwner.current = null; }
                const expected = { dataset, address: result.address, command: result.command, draft: result.draft, destination: result.destination };
                await submitVariant({ draft: candidate, command: result.command, expected }, gapDraft.submit);
              });
            }} />
          : <><GapAnalysisWorkspace key={currentEvidence} route={{ fen: report.scan.route.fen, moves: [...report.scan.route.moves, ...gap.moves] }}
            draftCache={comparisonOnlyDrafts} draftKey={activeDraftKey} onEditingChange={open => setGapEditor({ key: activeDraftKey, open })}
            color={report.scan.color} dataset={dataset} book={report.scan.repertoire} saveDisabled
            onSettings={onSettings} renderEditor={renderEditor} onWithheld={() => withholdVariantReport(gapAddress, withheldReportMessage)} />
            <p role="status">Select this variant to edit the gap.</p></>}
        {selectedId === report.scan.variant && book?.id === report.scan.repertoire && book?.color === report.scan.color &&
          <details><summary>Preview or resolve variant changes</summary>
            <VariantEditor key={currentEvidence} gap={{report:report.id,gap:gapIndex}}
              initial={lead(report,gap).pgn.replace(/\*\s*$/, "").trimEnd()} disabled={blocked} saveBlocked={variantSaveBlocked}
              editedPgn={gapInput?.pgn} onEditPgn={pgn => gapDraft.update({ dataset, address: gapAddress, pgn })}
              baseName={reportBook?.example_line ?? "base repertoire"} variantName={report.variant_name ?? "variant"}
              dataset={dataset} onWithheld={withholdVariantReport} onStale={address => invalidateGapProof(dataset, address)}
              save={payload => submitVariant(payload, gapDraft.submit)} />
          </details>}
      </section>}
      {gap && !report.scan.variant && <section><h3 className="analysis-result-accessible" ref={gapHeading} tabIndex={-1}>Your {report.scan.color} reply</h3><p className="analysis-result-accessible">{lead(report,gap).text}</p>
        {!saved && <GapAnalysisWorkspace key={currentEvidence}
          route={{ fen: report.scan.route.fen, moves: [...report.scan.route.moves, ...gap.moves] }}
          draftCache={analysisDrafts} draftKey={activeDraftKey} onEditingChange={open => setGapEditor({ key: activeDraftKey, open })}
          color={report.scan.color} dataset={dataset} book={report.scan.repertoire} owner={report.scan.repertoire}
          actions={markAction} saveDisabled={blocked || hasReplacements} onSettings={onSettings} renderEditor={renderEditor}
          pastedPgn={draft.pgn ?? ""} onPastedPgn={pgn => { clearPreview(); update({ pgn, stagedReply: null }); }}
          onWithheld={() => withholdReport(report.id, withheldReportMessage, disclosureBasis)}
          onConfirm={pgn => {
            const candidate = { report: report.id, gap: gapIndex, pgn, anchor: "recorded_lead_in" };
            clearPreview();
            void run(async () => {
              if (!await update({ pgn, stagedReply: { report: report.id, gap: gapIndex }, replacements: noReplacements }, currentDraftIdentity(draft), true)) return;
              return readDraftPreview("coverage/preview", candidate, candidate, noReplacements, async result => {
                if (result.batched && !result.command) throw new Error("Continuation preview was incomplete.");
                if (result.batched || result.conflicts?.length || result.responses?.some(reply => reply.status === "conflict")) {
                  setPreview({ ...result, draft: candidate, choices: noReplacements });
                  return;
                }
                if (!result.command) throw new Error("Continuation preview was incomplete.");
                await save({ draft: candidate, command: result.command, atomic: true });
              });
            });
          }} />}
        {stagedFor(report, gapIndex, draft) && !staged && <button type="button" disabled={locked}
          onClick={() => { clearPreview(); update({stagedReply:null,replacements:noReplacements}, currentDraftIdentity(draft)); }}>
          Use pasted line’s own lead-in
        </button>}
        {(edit.pgn || pendingSave || hasReplacements || currentPreview) && <div className="controls">
          <button disabled={blocked || !edit.pgn}
            onClick={() => run(() => previewDraft(edit, replacements))}>Preview</button>
          {pendingSave
            ? <button disabled={busy} onClick={() => save(pendingSave)}>Retry same save</button>
            : hasReplacements
              ? <button disabled={blocked || !!trim || !replacement || replacement.over_budget || confirming}
                  onClick={() => setConfirmation(replacement.command)}>Review repertoire changes</button>
              : <button disabled={blocked || !!trim || !currentPreview || conflicts.length > 0 ||
                    currentPreview.responses.some(reply => reply.status === "conflict")}
                  onClick={() => save({ draft: currentPreview.draft, command: currentPreview.command }, currentPreview.batched)}>Save to repertoire</button>}
        </div>}
        {currentPreview?.batched && <p role="status">This continuation requires a reviewed batch save. Review the preview and choose Save to repertoire.</p>}
        {currentPreview && <p role="status">{currentPreview.new_replies} new {currentPreview.new_replies === 1 ? "reply" : "replies"} · {conflicts.length ? `${conflicts.length} ${conflicts.length === 1 ? "conflict" : "conflicts"}` : "No remaining conflicts"}</p>}
        {!!conflicts.length && <TempoDataTable key={currentPreview.command} label="Repertoire conflicts"
          rows={conflicts} rowKey={conflict => conflict.position} columnOrder={["position", "saved", "pasted", "resolution"]}
          sortable maxRows={20} columns={{
            position: { label: "Position", compare: (a, b) => a.number - b.number || b.turn.localeCompare(a.turn),
              render: conflict => <>
                <strong>{conflict.turn === "white" ? "White" : "Black"} to move, move {conflict.number}</strong>
                {conflict.transposition && <div>Same position by transposition</div>}
              </> },
            saved: { label: "In your repertoire", render: savedRoute },
            pasted: { label: "In the pasted PGN", render: conflict => conflict.proposed.map(reply =>
              <React.Fragment key={reply.movement}>
                <div>{reply.line}</div>
                {reply.alternate_line && <div>{reply.alternate_line}</div>}
              </React.Fragment>) },
            resolution: { label: "Resolution", render: conflict =>
              <ConflictActions conflict={conflict} disabled={blocked || !!trim}
                correct={(item, reply) => run(() => correct(item, reply))} /> },
          }} />}
        {trim && <section className="gap-confirmation" aria-label="Review PGN trims">
          <h4>These branches would lose later moves</h4>
          <TempoDataTable label="Branches losing later moves" rows={trim.trims.map((item, index) => ({ ...item, index }))}
            rowKey={item => item.index} columnOrder={["branch", "stop"]} sortable maxRows={20} columns={{
              branch: { label: "Branch", compare: (a, b) => a.line.localeCompare(b.line), render: item => item.line },
              stop: { label: "Stops before", render: item => item.first_removed },
            }} />
          <div className="controls">
            <button disabled={blocked} onClick={() => run(() => applyCorrection(trim))}>Keep legal moves</button>
            <button disabled={locked} onClick={() => setTrim(null)}>Keep editing</button>
          </div>
        </section>}
        {currentPreview?.staged?.length > 0 && <section aria-label="Staged repertoire changes">
          <h4>Staged repertoire changes</h4>
          <TempoDataTable key={currentPreview.command} label="Staged changes" rows={currentPreview.staged}
            rowKey={choice => choice.position} columnOrder={["saved", "proposed", "actions"]} sortable maxRows={20}
            columns={{
              saved: { label: "Saved reply", render: choice => choice.old ?? "—" },
              proposed: { label: "Proposed reply", compare: (a, b) => a.new.localeCompare(b.new),
                render: choice => choice.valid ? choice.new : `${choice.new} no longer matches this draft` },
              actions: { label: "Actions", render: choice =>
                <button type="button" disabled={blocked || !!trim}
                  onClick={() => run(() => removeChoice(choice.position))}>Remove change</button> },
            }} />
        </section>}
        {!currentPreview && hasReplacements && <div className="controls">
          <button disabled={locked} onClick={() => { clearPreview(); update({ replacements: noReplacements }, currentDraftIdentity(draft)); }}>Clear staged repertoire changes</button>
        </div>}
        {replacement && <section className={confirming ? "gap-confirmation" : undefined} aria-label="Saved line changes">
          <h4>{confirming ? "Confirm changes to your saved repertoire" : "Affected saved lines"}</h4>
          {replacement.impact.length ? <ReplacementImpact key={replacement.command} impact={replacement.impact} /> : <p>The saved reply will change at the selected position.</p>}
          {replacement.over_budget && <p>This change is too large to save at once. Split the PGN and preview again.</p>}
          {confirming && <div className="controls">
            <button disabled={blocked} onClick={() => setConfirmation(null)}>Cancel</button>
            <button disabled={blocked} onClick={() => save({
              draft: currentPreview.draft, replacements, command: replacement.command, revision: replacement.revision,
              line_revision: replacement.line_revision,
            })}>Confirm repertoire changes and save</button>
          </div>}
        </section>}
      </section>}
      {!activeReview && report.gaps.length > 0 && <>
        <TempoDataTable key={report.id} label="Forecast gaps" rows={report.gaps.map((_, index) => index).filter(index => !settledGap(draft, report.id, index))}
          rowKey={index => index} columnOrder={["probability", "line"]} sortable maxRows={20} columns={{
            probability: { label: "Probability", compare: (a, b) => report.gaps[a].probability - report.gaps[b].probability,
              render: index => percent(report.gaps[index].probability) },
            line: { label: "Lead-in", render: index =>
              <button type="button" aria-pressed={index === gapIndex} disabled={blockedSelection}
                onClick={() => navigateFromView(() => open(index))}>{gapLeadIn(report, report.gaps[index])}</button> },
          }} />
        {report.gaps.length < report.total && <p>Sorting applies to the {report.gaps.length} loaded gaps.</p>}
      </>}
      {report.gaps.length < report.total && <button type="button" disabled={Boolean(append)} onClick={showMoreGaps}>
        Show more gaps
      </button>}
    </>}
  </section>;
}
