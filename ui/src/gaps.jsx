import React, { useEffect, useLayoutEffect, useRef, useState } from "react";
import { Chess } from "chess.js";
import { AUTHORING_ATTEMPT_MS, commandAttempt, disposableAttempt, readView, readViewWithRetry, visibleRead } from "./api.js";
import { useNotifications } from "./notifications.jsx";
import { play, position } from "./board.jsx";
import { VariantEditor, VariantPicker, VariantReplacements, useVariantChoices, useVariantSave } from "./opening_variants.jsx";
import { GapReview } from "./gap_review.jsx";
import { TempoDataTable } from "./tempo_data_table.jsx";
import { ReplacementImpact } from "./replacement_impact.jsx";
import { repertoireKey, useRepertoirePages } from "./repertoire_pages.js";

const predecessor = "tempo-lean-gap-draft-v1";
const storageFor = dataset => predecessor + ":" + encodeURIComponent(dataset);
function stored(key) {
  try { return JSON.parse(localStorage.getItem(key)); } catch { return null; }
}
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

function viewIdentity(draft) {
  const report = reportOf(draft);
  const accepted = draft.saveAcknowledgement?.report === report ? draft.saveAcknowledgement?.command : null;
  return JSON.stringify([report, accepted]);
}

function gapIndexOf(draft) {
  return draft.pending?.draft.gap ?? draft.index;
}

function evidenceAddress(draft) {
  return JSON.stringify([viewIdentity(draft), gapIndexOf(draft)]);
}

const journalChanged = predecessor + ".changed";
const acknowledgementKey = (storage, kind) => storage + (kind === "save" ? ".saved" : ".applied");

async function claimCommand(storage, kind, command) {
  return navigator.locks.request(storage + "." + kind, () => {
    const key = storage + "." + kind;
    const current = stored(key);
    if (current) return JSON.stringify(current) === JSON.stringify(command);
    if (stored(acknowledgementKey(storage, kind))?.command === command.command) return false;
    localStorage.setItem(key, JSON.stringify(command));
    window.dispatchEvent(new window.Event(journalChanged));
    return true;
  });
}

async function settleCommand(storage, kind, command, acknowledgement) {
  return navigator.locks.request(storage + "." + kind, () => {
    const key = storage + "." + kind;
    if (JSON.stringify(stored(key)) !== JSON.stringify(command)) return false;
    if (acknowledgement) {
      localStorage.setItem(acknowledgementKey(storage, kind), JSON.stringify({
        command: command.command, ...acknowledgement,
      }));
    }
    localStorage.removeItem(key);
    window.dispatchEvent(new window.Event(journalChanged));
    return true;
  });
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
    url:"https://lichess.org/analysis/pgn/" + encodeURIComponent(pgn.replaceAll("+", "")) + "?color=" + report.scan.color,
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
const percent = n => (100*n).toLocaleString(undefined,{maximumFractionDigits:2}) + "%";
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

function withheldGap(gap) {
  return { withheld: true, probability: gap.probability };
}

function firstReportPage(page, prior, delivery) {
  return { report: keepReportFreshness(page, prior?.report), routeDelivery: delivery,
    redactedThrough: page.scan.route ? 0 : delivery, selection: null };
}

// Page rows belong to their offset. The scan route is shared across offsets,
// so an older page can fill its slot without undoing a newer redaction.
function observeGapPage(current, page, delivery, offset, selectedIndex) {
  if (current?.report.id !== page.id ||
      (selectedIndex == null && current.report.gaps.length !== offset)) return current;
  const report = keepReportFreshness(current.report, page);
  const newestRoute = delivery >= current.routeDelivery;
  const redactRoute = newestRoute && !page.scan.route;
  const redactedThrough = redactRoute ? delivery : current.redactedThrough;
  const redactRows = !page.scan.route || delivery <= redactedThrough;
  const rows = redactRows ? page.gaps.map(withheldGap) : page.gaps;
  const gaps = redactRoute ? report.gaps.map(withheldGap) : report.gaps;
  let selection = current.selection;
  if (selectedIndex != null) selection = { index: selectedIndex, gap: rows[selectedIndex - offset] };
  else if (redactRoute && selection) selection = { ...selection, gap: withheldGap(selection.gap) };
  return {
    report: { ...report, scan: newestRoute ? page.scan : report.scan,
      gaps: selectedIndex == null ? [...gaps, ...rows] : gaps },
    routeDelivery: Math.max(delivery, current.routeDelivery),
    redactedThrough,
    selection,
  };
}

function requireReportPage(page, id, dataset) {
  if (page?.id !== id || page.dataset !== dataset || !Array.isArray(page.gaps)) {
    throw new Error("The gap page does not match this Coverage report.");
  }
  return page;
}

// A retained selection and an explicit append may address the same Coverage page.
function subscribeGapPage(requests, dataset, view, id, offset, delivery) {
  const key = JSON.stringify([dataset, view, offset]);
  let request = requests.get(key);
  if (!request || request.controller.signal.aborted) {
    const controller = new AbortController();
    const result = readViewWithRetry("coverage/" + id + "/gaps?offset=" + offset, controller.signal)
      .then(page => requireReportPage(page, id, dataset)).finally(() => {
        if (requests.get(key)?.controller === controller) requests.delete(key);
      });
    request = { view, controller, result, delivery, consumers: 0 };
    requests.set(key, request);
  }
  request.consumers++;
  return {
    result: request.result,
    delivery: request.delivery,
    signal: request.controller.signal,
    release() {
      if (--request.consumers === 0) request.controller.abort();
    },
  };
}


export function Gaps() {
  const onVariantSaved = useRef(null);
  const variantSave = useVariantSave(accepted => onVariantSaved.current?.(accepted));
  if (!variantSave.dataset) return <section><h2>Repertoire gaps</h2>
    {variantSave.contextError && <><p role="alert">{variantSave.contextError}</p>
      <button type="button" onClick={variantSave.retryContext}>Retry Coverage context</button></>}
  </section>;
  return <DatasetGaps key={variantSave.dataset} variantSave={variantSave} onVariantSaved={onVariantSaved} />;
}

function DatasetGaps({ variantSave, onVariantSaved }) {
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
  const reportDelivery = useRef(0);
  const observedDelivery = useRef(0);
  const firstPageRequest = useRef(null);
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
      if (document.hidden) {
        cancelGapPages();
        scanOwner.current?.controller.abort();
        previewOwner.current?.controller.abort();
      }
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
  const [showOverride, setShowOverride] = useState(false);
  const [variantEditRevision, setVariantEditRevision] = useState(0);
  useLayoutEffect(() => {
    onVariantSaved.current = accepted => {
      setReload(value => value + 1);
      if (accepted) setVariantEditRevision(value => value + 1);
    };
    return () => { onVariantSaved.current = null; };
  }, [onVariantSaved]);
  const [loadedPage, setReportPage] = useState(null);
  const [loadingFirstPage, setLoadingFirstPage] = useState(false);
  const [reportDataset, setReportDataset] = useState(null);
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
  const [withheldEvidence, setWithheldEvidence] = useState(null);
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
      request?.index === gapIndexOf(current) ? request : null);
    setDraft(current);
  }
  function cancelGapPages() {
    for (const request of gapPages.current.values()) request.controller.abort();
  }
  function observeDelivery(delivery) {
    if (delivery < observedDelivery.current) return false;
    observedDelivery.current = delivery;
    return true;
  }
  function update(patch) {
    const { pending, applyCommand, saveAcknowledgement, applyAcknowledgement, ...fields } = currentDraft();
    localStorage.setItem(storage, JSON.stringify({ ...fields, ...patch }));
    refreshJournal();
  }
  const requestedReport = reportOf(draft);
  const reportView = viewIdentity(draft);
  const loadedReport = loadedPage?.report;
  const report = loadedReport && loadedReport.id === requestedReport
    && (!loadedReport.scan.variant || (variantSave.dataset && reportDataset === variantSave.dataset)) ? loadedReport : null;
  const pendingSave = draft.pending;
  const gapIndex = gapIndexOf(draft);
  const selectedGap = loadedPage?.selection;
  const selectedRow = report?.gaps[gapIndex] ??
    (report && selectedGap && selectedGap.index === gapIndex ? selectedGap.gap : null);
  const gap = !report?.scan.route || selectedRow?.withheld ? null : selectedRow;
  const gapAddress = evidenceAddress(draft);
  const pageWithheld = gapIndex != null && Boolean(report && (!report.scan.route || selectedRow?.withheld));
  useLayoutEffect(() => {
    if (pageWithheld) withholdEvidence(gapAddress);
  }, [gapAddress, pageWithheld]);
  const nextGap = report?.gaps.findIndex(row => !row.withheld) ?? -1;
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
    if (!requestedReport || (requestedReport === report?.id && !reload)) return;
    return visibleRead(async signal => {
      const delivery = ++reportDelivery.current;
      firstPageRequest.current = delivery;
      cancelGapPages();
      setAppendState(null);
      setLoadingFirstPage(true);
      try {
        const result = await readViewWithRetry("coverage/" + requestedReport + "/gaps", signal);
        if (!signal.aborted && reportOf(currentDraft()) === requestedReport) {
          const page = requireReportPage(result, requestedReport, dataset);
          if (!observeDelivery(delivery)) return;
          setReportPage(current => firstReportPage(page, current, delivery));
          setReportDataset(variantSave.dataset);
        }
      } catch (error) {
        if (!signal.aborted && reportOf(currentDraft()) === requestedReport) setError(error.message);
      } finally {
        if (firstPageRequest.current === delivery) {
          firstPageRequest.current = null;
          if (mounted.current) setLoadingFirstPage(false);
        }
      }
    });
  }, [reload, requestedReport, variantSave.dataset]);
  const needsGapPage = Boolean(!loadingFirstPage && report && gapIndex >= report.gaps.length && gapIndex < report.total);
  useEffect(() => {
    if (!needsGapPage || firstPageRequest.current !== null) return;
    const offset = Math.floor(gapIndex / 30) * 30;
    const generation = reportGeneration.current;
    return visibleRead(async signal => {
      const request = subscribeGapPage(gapPages.current, dataset, reportView, requestedReport, offset,
        ++reportDelivery.current);
      const release = request.release;
      signal.addEventListener("abort", release, { once: true });
      try {
        const page = await request.result;
        const latest = currentDraft();
        if (signal.aborted || request.signal.aborted || generation !== reportGeneration.current ||
            viewIdentity(latest) !== reportView || gapIndexOf(latest) !== gapIndex) return;
        if (!page.gaps[gapIndex - offset]) throw new Error("The saved gap was unavailable.");
        observeDelivery(request.delivery);
        setReportPage(current => observeGapPage(current, page, request.delivery, offset, gapIndex));
      } catch (error) {
        if (!signal.aborted && !request.signal.aborted && generation === reportGeneration.current) setError(error.message);
      } finally {
        signal.removeEventListener("abort", release);
        if (!signal.aborted) release();
      }
    });
  }, [dataset, reload, requestedReport, reportView, gapIndex, needsGapPage]);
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
  async function scan(request, previous) {
    if (!mounted.current || document.hidden) return;
    scanOwner.current?.controller.abort();
    const controller = new AbortController();
    const { variant, ...baseRequest } = request;
    delete baseRequest.dataset;
    const confirmedVariant = variant && request.repertoire === book?.id && request.color === book?.color
      && (variant === selectedId || (request === report?.scan && canRetryReport));
    scanOwner.current = { controller, view: viewIdentity(currentDraft()), dataset };
    const signal = controller.signal;
    const scanDraft = localStorage.getItem(storage);
    const acceptedSave = localStorage.getItem(acknowledgementKey(storage, "save"));
    const acceptedApply = localStorage.getItem(acknowledgementKey(storage, "apply"));
    try {
      const { id } = await disposableAttempt("coverage", { ...baseRequest, ...(confirmedVariant ? { variant } : {}), dataset },
        signal, AUTHORING_ATTEMPT_MS);
      const delivery = ++reportDelivery.current;
      const next = requireReportPage(await readViewWithRetry("coverage/" + id + "/gaps", signal), id, dataset);
      signal.throwIfAborted();
      if (scanOwner.current?.controller !== controller || localStorage.getItem(storage) !== scanDraft ||
          localStorage.getItem(acknowledgementKey(storage, "save")) !== acceptedSave ||
          localStorage.getItem(acknowledgementKey(storage, "apply")) !== acceptedApply ||
          stored(storage + ".save") || stored(storage + ".apply") || !observeDelivery(delivery)) return;
      reportGeneration.current++;
      cancelGapPages();
      setAppendState(null);
      setReportPage(current => firstReportPage(next, current, delivery));
      setReportDataset(variantSave.dataset);
      clearPreview();
      if (reportId === id) setSummaryRetry(n => n + 1);
      setRequestedReview(null);
      update({report:id,index:null,pgn:"",stagedReply:null,replacements:noReplacements,previous:null,savedReport:null});
      setCoverageChange(previous == null ? null : { report: id, previous });
    } catch (failure) {
      if (["variant_dataset_changed", "stale_dataset"].includes(failure.code)) variantSave.retryContext();
      throw failure;
    } finally {
      if (scanOwner.current?.controller === controller) scanOwner.current = null;
    }
  }
  function inputScan() {
    const game=new Chess();
    if(draft.line?.trim())game.loadPgn(draft.line);
    const history=game.history({verbose:true});
    return {repertoire:book.id,color:book.color, ...(selectedId ? {variant:selectedId} : {}), through:Number(draft.through??10),
      route:{fen:history[0]?.before??game.fen(),moves:history.map(m=>m.lan)}};
  }
  function open(index) {
    const latest = currentDraft();
    if (latest.report !== report.id || latest.pending || latest.applyCommand ||
        latest.saveAcknowledgement?.report === report.id || latest.savedReport === report.id) return;
    if (latest.index !== index) {
      clearPreview();
      update({index,pgn:"",stagedReply:null,replacements:noReplacements});
    }
    setRequestedReview({ report: report.id, index });
  }

  function stageReply(movement) {
    const latest = currentDraft();
    if (blocked || latest.report !== report.id || latest.index !== gapIndex ||
        latest.pending || latest.applyCommand || latest.saveAcknowledgement?.report === report.id ||
        latest.savedReport === report.id || Object.keys(latest.replacements ?? noReplacements).length ||
        (latest.pgn?.trim() && !stagedLead(report, gap, gapIndex, latest))) return;
    try {
      const { pgn } = lead(report, gap, movement);
      clearPreview();
      update({ pgn, stagedReply: { report: report.id, gap: gapIndex, movement } });
    } catch (failure) {
      setError(failure.message);
    }
  }
  function save(command, batched) {
    const scoped = command.dataset === undefined ? { ...command, dataset } : command;
    return run(() => {
      if (scoped.dataset !== dataset) throw new Error("Return to the original Tempo profile to retry this save.");
      return sendSave(scoped, batched);
    }, { command: scoped.command });
  }
  async function sendSave(command, batched) {
    const showProgress = message => setCommandFeedback({ command: command.command, message });
    showProgress(batched ? "Saving continuation in batches…" : "Saving continuation…");
    if (!await claimCommand(storage, "save", command)) {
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
      if (e.code === "coverage_reply_withheld") {
        const latest = currentDraft();
        if (latest.pending?.command === command.command) withholdEvidence(evidenceAddress(latest));
      }
      const stale = e.code === "stale_gap" || e.code === "gap_save_interrupted";
      if(stale || e.code==="opening_reply_conflict" || e.code==="replacement_over_budget" || e.code==="replacement_preview_unavailable") {
        if (await settleCommand(storage, "save", command)) {
          clearPreview();
          if (stale) setReportPage(current => current?.report.id === command.draft.report
            ? { ...current, report: { ...current.report, stale: true } } : current);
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
    const accepted = await settleCommand(storage, "save", command, {
      report: command.draft.report, replacement: Boolean(command.replacements), previous,
    });
    if (accepted && mounted.current && stored(storage)?.report === command.draft.report) {
      clearPreview();
      if (savedReport) await run(() => scan(savedReport.scan, previous));
    }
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
    if (!await claimCommand(storage, "apply", pending)) {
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
      await settleCommand(storage, "apply", pending, { report: reply.id, cards: reply.cards });
    } catch(e) {
      if (mounted.current && e.code === "stale_dataset") variantSave.retryContext();
      if (e.code === "stale_gap" || e.code === "coverage_model_superseded") {
        if (await settleCommand(storage, "apply", pending)) setError(e.message);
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
      const proof = await readView("coverage/" + encodeURIComponent(report) + "/identity");
      if (!mounted.current) return;
      if (proof?.id !== report) throw new Error("Coverage recovery could not verify the original report.");
      if (proof.dataset !== dataset || proof.verified_dataset !== dataset) {
        throw new Error("Return to the original Tempo profile to recover this Coverage command.");
      }
      await navigator.locks.request(key, { ifAvailable: true }, predecessorLock => {
        if (!predecessorLock) throw new Error("This Coverage command is being recovered in another tab. Retry.");
        return navigator.locks.request(storage + "." + kind, { ifAvailable: true }, currentLock => {
          if (!currentLock) throw new Error("This Coverage command is being recovered in another tab. Retry.");
          if (!mounted.current || JSON.stringify(stored(key)) !== JSON.stringify(candidate)) return;
          const existing = currentDraft();
          if (existing.pending || existing.applyCommand) throw new Error("Resolve the current Coverage command first.");
          localStorage.setItem(storage + "." + kind, JSON.stringify({ ...candidate, dataset }));
          localStorage.setItem(storage, JSON.stringify({ ...stored(storage), report }));
          localStorage.removeItem(key);
          window.dispatchEvent(new window.Event(journalChanged));
        });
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
  const hasReplacements = Object.keys(replacements).length > 0;

  function clearPreview() {
    previewOwner.current?.controller.abort();
    previewOwner.current = null;
    setPreview(null);
    setTrim(null);
    setConfirmation(null);
  }
  function withholdEvidence(address) {
    if (!mounted.current || address !== evidenceAddress(currentDraft())) return;
    clearPreview();
    setRequestedReview(null);
    setWithheldEvidence(prior => ({ address, revision: (prior?.revision ?? 0) + 1 }));
  }
  function isCurrent(candidate, choices) {
    const latest = currentDraft();
    const anchor = stagedFor(report, gapIndex, latest) ? "recorded_lead_in" : undefined;
    return candidate.anchor === anchor && mounted.current && latest.report === candidate.report && latest.index === candidate.gap &&
      latest.pgn === candidate.pgn && latest.saveAcknowledgement?.report !== candidate.report &&
      latest.savedReport !== candidate.report &&
      JSON.stringify(latest.replacements ?? noReplacements) === JSON.stringify(choices);
  }
  async function readDraftPreview(path, payload, candidate, choices, show) {
    if (document.hidden || !isCurrent(candidate, choices)) return;
    previewOwner.current?.controller.abort();
    const controller = new AbortController();
    const address = evidenceAddress(currentDraft());
    const request = { controller, owns: () => isCurrent(candidate, choices) };
    previewOwner.current = request;
    try {
      const reply = await disposableAttempt(path, payload, controller.signal, AUTHORING_ATTEMPT_MS);
      if (previewOwner.current === request && request.owns()) return show(reply);
    } catch (failure) {
      if (failure.code === "coverage_reply_withheld" && previewOwner.current === request && request.owns()) {
        withholdEvidence(address);
      }
      throw failure;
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
    update({ pgn: next.pgn, replacements: correction.nextChoices });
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
    update({ replacements: next });
    await previewDraft(edit, next);
  }
  async function showMoreGaps() {
    if (document.hidden || appendRequest.current || firstPageRequest.current !== null) return;
    const { id, gaps } = report;
    const offset = gaps.length;
    const view = viewIdentity(currentDraft());
    const generation = reportGeneration.current;
    const request = subscribeGapPage(gapPages.current, dataset, view, id, offset, ++reportDelivery.current);
    appendRequest.current = request;
    setAppendState({ view, offset, busy: true });
    try {
      const page = await request.result;
      if (!mounted.current || request.signal.aborted || generation !== reportGeneration.current ||
          viewIdentity(currentDraft()) !== view) return;
      observeDelivery(request.delivery);
      setReportPage(current => observeGapPage(current, page, request.delivery, offset));
    } catch (failure) {
      if (mounted.current && !request.signal.aborted && generation === reportGeneration.current && viewIdentity(currentDraft()) === view) {
        setAppendState({ view, offset, error: failure.message });
      }
    } finally {
      request.release();
      appendRequest.current = null;
      if (mounted.current) setAppendState(prior => prior?.busy ? null : prior);
    }
  }
  const append = appendState?.view === viewIdentity(draft) &&
    appendState.offset === report?.gaps.length ? appendState : null;
  const currentPreview = preview && isCurrent(preview.draft, preview.choices) ? preview : null;
  const conflicts = currentPreview?.conflicts ?? [];
  const replacement = currentPreview?.replacement;
  const confirming = replacement && confirmation === replacement.command;
  const saveAcknowledgement = draft.saveAcknowledgement?.report === reportId ? draft.saveAcknowledgement : null;
  const saved = saveAcknowledgement || (draft.savedReport && draft.savedReport === reportId);
  const previous = saveAcknowledgement ? saveAcknowledgement.previous : draft.previous;
  const pendingFeedback = commandFeedback && isPending(commandFeedback.command) ? commandFeedback : null;
  const alert = error || pendingFeedback?.error;
  const status = pendingFeedback?.message;
  const blocked = locked || report?.stale || Boolean(saved);
  const blockedSelection = locked || Boolean(saved);
  const reviewWithheld = withheldEvidence?.address === gapAddress ? withheldEvidence : null;
  const reviewStart = requestedReview?.report === reportId && requestedReview?.index === gapIndex ? requestedReview : null;
  const hasGap = Boolean(gap);
  useEffect(() => {
    if (!reviewStart || !hasGap || !gapHeading.current) return;
    gapHeading.current.focus({ preventScroll: true });
    gapHeading.current.scrollIntoView({ block: "start" });
  }, [reviewStart, hasGap]);
  return <section><h2>Repertoire gaps</h2>
    <fieldset><label>Repertoire <select disabled={locked} value={book ? repertoireKey(book) : ""} onChange={e=>{setShowOverride(false);update({book:e.target.value,variant:"",variantDataset:null});}}>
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
      <label>Through my move <input disabled={locked} type="number" min="1" max="100" value={draft.through??10} onChange={e=>update({through:e.target.value})}/></label>
      <button disabled={locked || !book || Boolean(variantPending)} onClick={()=>run(()=>scan(inputScan()))}>Scan repertoire</button></fieldset>
    {showOverride && book && selectedId && <React.Fragment key={variantChoices.scope + ":" + selectedId + ":" + variantEditRevision}>
      <VariantReplacements address={{ base:book.id,color:book.color,variant:selectedId }}
        saveBlocked={variantSaveBlocked} dataset={variantSave.dataset} save={variantSave.save} />
      <VariantEditor override={{ base:book.id,color:book.color,variant:selectedId }} baseName={book.example_line}
        variantName="variant" saveBlocked={variantSaveBlocked} dataset={variantSave.dataset} save={variantSave.save} />
    </React.Fragment>}
    {variantSave.pending && <>
      <button type="button" disabled={variantSave.saving}
        onClick={() => variantSave.save(variantSave.pending)}>Retry same variant save</button>
      <button type="button" disabled={variantSave.saving}
        onClick={() => variantSave.discard(variantSave.pending)}>Discard pending variant save</button>
    </>}
    {variantSave.notice && <p role="status">{variantSave.notice}</p>}
    {variantSave.contextError && <><p role="status">Variant saves are unavailable. {variantSave.contextError}</p>
      <button type="button" onClick={variantSave.retryContext}>Retry connecting variant saves</button>
    </>}
    {busy && <p role="status">Working…</p>}{alert && <p role="alert">{alert}</p>}
    {error && (!report || !books.length) && <button disabled={busy} onClick={() => setReload(n => n + 1)}>Reload gaps</button>}{status && <p role="status">{status}</p>}
    {legacy.map(kind => <button key={kind} disabled={locked}
      onClick={() => recoverPredecessor(kind)}>Recover previous Coverage {kind === "save" ? "save" : "order"}</button>)}
    {draft.applyCommand && <button disabled={busy} onClick={() => applyOrder(draft.applyCommand)}>Retry applying order</button>}
    {pendingSave && (!report || !gap) && <button disabled={busy} onClick={() => save(pendingSave)}>Retry same save</button>}
    {report && <><h3>{report.variant_name ?? reportBook?.example_line ?? "Repertoire"} · {report.scan.color}</h3>
      <p>{report.scan.route ? <>From {notation(position(report.scan.route)) || "the starting position"} </> :
        <>Starting line hidden during Study · </>}through your move {report.scan.through} · {report.model}</p>
      <p>Authored {range(report.authored,report.unresolved)}
        {coverageChange?.report === report.id && ` (from ${percent(coverageChange.previous)} before save)`} {!report.scan.variant && <>· Personally studied {currentSummary?.unavailable ? <button onClick={() => setSummaryRetry(n => n + 1)}>Retry summary</button> : currentSummary ? range(currentSummary.studied,report.unresolved) : "Loading…"}</>}</p>
      <p>Ended early {percent(report.ended)} · Unresolved {percent(report.unresolved)} (conflicting replies {percent(report.conflict)})</p>
      {report.model_superseded && !report.scan.variant && <p>Rescan with the current model before applying this order to due opening reviews.</p>}
      {(report.model_superseded||report.stale||error||saved||previous!=null) && <button disabled={locked || !canRetryReport || !report.scan.route} onClick={()=>run(()=>scan(report.scan,report.model_superseded ? null : previous))}>Retry scan</button>}
      {!report.scan.variant && <button disabled={blocked||report.model_superseded} onClick={()=>applyOrder({ report: report.id, command: crypto.randomUUID() })}>Apply to opening order for due reviews</button>}
      {nextGap >= 0 && <button disabled={blockedSelection} onClick={()=>open(nextGap)}>Work on next gap</button>}
      {(!report.scan.route || selectedRow?.withheld || report.gaps.some(row => row.withheld)) && <p role="status">
        Some lines are hidden during your active Study exercise.{" "}
        <button type="button" onClick={() => setReload(value => value + 1)}>Reload gaps</button>
      </p>}
      {gap && report.scan.variant && <section>
        <h3 ref={gapHeading} tabIndex={-1}>Your {report.scan.color} reply</h3>
        <p>{lead(report,gap).text}</p>
        <a href={lead(report,gap).url} target="_blank" rel="noreferrer">Open line in Lichess</a>
        {selectedId === report.scan.variant && book?.id === report.scan.repertoire && book?.color === report.scan.color
          ? <VariantEditor key={report.id + ":" + gapIndex} gap={{report:report.id,gap:gapIndex}}
            initial={lead(report,gap).pgn.replace(/\*\s*$/, "").trimEnd()} disabled={report.stale} saveBlocked={variantSaveBlocked}
            baseName={reportBook?.example_line ?? "base repertoire"} variantName={report.variant_name ?? "variant"}
            dataset={variantSave.dataset} save={variantSave.save} />
          : <p role="status">Select this variant to edit the gap.</p>}
      </section>}
      {gap && !report.scan.variant && <section><h3 ref={gapHeading} tabIndex={-1}>Your {report.scan.color} reply</h3><p>{lead(report,gap).text}</p>
        {!saved && <GapReview
          key={JSON.stringify([gapAddress, reviewWithheld?.revision])}
          report={report.id} index={gapIndex} fen={gap.fen} color={report.scan.color}
          start={reviewStart} initiallyWithheld={Boolean(reviewWithheld)}
          onWithheld={() => withholdEvidence(gapAddress)}
          staged={staged ? draft.stagedReply.movement : null} canReview={!locked}
          canStage={!blocked && !hasReplacements && (!draft.pgn?.trim() || !!staged)}
          canRescan={!locked} onStage={stageReply}
          onRescan={() => run(() => scan(report.scan))} />}
        <a href={(staged ?? lead(report,gap)).url} target="_blank" rel="noreferrer">
          {staged ? "Extend staged reply in Lichess" : "Open line in Lichess"}
        </a>
        <label>Paste PGN from Lichess <textarea disabled={locked} value={draft.pgn??""} onChange={e=>{clearPreview();update({pgn:e.target.value});}}/></label>
        {stagedFor(report, gapIndex, draft) && !staged && <button type="button" disabled={locked}
          onClick={() => { clearPreview(); update({stagedReply:null,replacements:noReplacements}); }}>
          Use pasted line’s own lead-in
        </button>}
        <div className="controls">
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
        </div>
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
          <button disabled={locked} onClick={() => { clearPreview(); update({ replacements: noReplacements }); }}>Clear staged repertoire changes</button>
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
      {report.gaps.length > 0 && <>
        <TempoDataTable key={report.id} label="Forecast gaps" rows={report.gaps.map((_, index) => index)}
          rowKey={index => index} columnOrder={["probability", "line"]} sortable maxRows={20} columns={{
            probability: { label: "Probability", compare: (a, b) => report.gaps[a].probability - report.gaps[b].probability,
              render: index => percent(report.gaps[index].probability) },
            line: { label: "Lead-in", render: index => report.gaps[index].withheld ? "Hidden during Study" :
              <button type="button" aria-pressed={index === gapIndex} disabled={blockedSelection}
                onClick={() => open(index)}>{gapLeadIn(report, report.gaps[index])}</button> },
          }} />
        {report.gaps.length < report.total && <p>Sorting applies to the {report.gaps.length} loaded gaps.</p>}
      </>}
      {append?.error && <p role="alert">{append.error}</p>}
      {report.gaps.length < report.total && <button type="button" disabled={loadingFirstPage || append?.busy} onClick={showMoreGaps}>
        {append?.error ? "Retry gap page" : "Show more gaps"}
      </button>}
    </>}
  </section>;
}
