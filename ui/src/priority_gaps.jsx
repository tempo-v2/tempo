import { DefaultShortcut, suggestedDestination, useCoverageDefaults } from "./coverage_defaults.jsx";
import React, { useEffect, useLayoutEffect, useRef, useState } from "react";
import { AUTHORING_ATTEMPT_MS, commandAttempt, disposableAttempt, readViewWithRetry, visibleRead } from "./api.js";
import { Gaps } from "./gaps.jsx";
import { acknowledgementKey, claimCommand, journalChanged, settleCommand, storageFor, stored } from "./gap_journal.js";
import { position } from "./board.jsx";
import { GapAnalysisWorkspace } from "./gap_analysis.jsx";
import { exclusionEndpoint, OutsideMoves } from "./coverage_exclusions.jsx";

const endpoint = "coverage/priority";
const pageSize = 30;
const pct = value => value == null ? "Unavailable" : (value * 100).toLocaleString(undefined, { maximumFractionDigits: 1 }) + "%";

export function OpeningGaps({ start, onSettings, onDurableDenial, renderEditor }) {
  const [navigation, setNavigation] = useState({ mode: null, visit: 0 });
  const [scanMark, setScanMark] = useState(null);
  const [context, setContext] = useState(null);
  const scanStart = start?.outside ? null : start;
  const { mode, visit } = navigation;
  const scoped = mode === "scoped" || mode === null && Boolean(scanStart);
  const showScan = scoped && !scanMark;
  const markStart = scanMark ?? (mode === null ? start : null);
  const dataset = scanMark?.dataset ?? context?.dataset;
  const outsideStart = markStart?.dataset === dataset ? markStart?.outside : null;
  function selectMode(mode) {
    setScanMark(null);
    setNavigation(previous => ({
      mode, visit: mode === "scoped" && scoped ? previous.visit : previous.visit + 1,
    }));
  }
  useEffect(() => {
    if (scoped || scanMark) return;
    return visibleRead(async signal => {
      try {
        const result = await readViewWithRetry("context", signal);
        if (!signal.aborted) setContext(result);
      } catch (error) {
        if (!signal.aborted) setContext({ error: error.message });
      }
    }, undefined, { refreshOnReturn: true });
  }, [scoped, scanMark]);
  return <section className="coverage-workspace">
    <nav aria-label="Coverage views" className="opening-browser-actions coverage-views">
      <button type="button" aria-pressed={!scoped && !scanMark && !outsideStart} onClick={() => selectMode("priority")}>Priority gaps</button>
      <button type="button" aria-pressed={scoped || Boolean(scanMark)} onClick={() => selectMode("scoped")}>Scan a repertoire</button>
    </nav>
    {scoped && <Gaps key={visit} start={scanStart} suspended={!showScan} onSettings={onSettings} renderEditor={renderEditor}
      onDurableDenial={onDurableDenial} onOutside={setScanMark} />}
    {!showScan && (dataset
      ? <PriorityGaps key={JSON.stringify([dataset, visit, Boolean(scanMark)])} dataset={dataset} onSettings={onSettings} renderEditor={renderEditor}
        onDurableDenial={onDurableDenial} outsideStart={outsideStart} returnToScan={Boolean(scanMark)}
        onCloseOutside={scanMark ? () => setScanMark(null) : outsideStart ? () => selectMode("priority") : null} />
      : <p role={context?.error ? "alert" : "status"}>{context?.error ?? "Reading Tempo profile…"}</p>)}
  </section>;
}

function PriorityGaps({ dataset, onSettings, onDurableDenial, renderEditor, outsideStart, returnToScan, onCloseOutside }) {
  const [view, setView] = useState(null);
  const [active, setActive] = useState(null);
  const [owner, setOwner] = useState("");
  const [reason, setReason] = useState("");
  const defaults = useCoverageDefaults(dataset);
  const rules = useRef([]);
  rules.current = defaults.saved?.rules ?? [];
  function suggest(board) {
    const choice = suggestedDestination(board.row, board.owners, rules.current);
    setOwner(choice.id);
    setReason(choice.reason);
  }
  // A late settings response may only fill an empty picker.
  useEffect(() => {
    if (active && !owner && defaults.saved) suggest(active);
  }, [active, owner, defaults.saved]);
  const [closed, setClosed] = useState(null);
  const [continuation, setContinuation] = useState(null);
  const [error, setError] = useState("");
  const [refresh, setRefresh] = useState(0);
  const [boardCheck, setBoardCheck] = useState(0);
  const [saveBusy, setSaveBusy] = useState(false);
  const [appending, setAppending] = useState(false);
  const [outside, setOutside] = useState(Boolean(outsideStart));
  const [markStart, setMarkStart] = useState(outsideStart);
  const [markBusy, setMarkBusy] = useState(false);
  const [markError, setMarkError] = useState("");
  const [message, setMessage] = useState("");
  const [outsideRefresh, setOutsideRefresh] = useState(0);
  const storage = storageFor(dataset) + ".priority";
  const [pending, setPending] = useState(() => stored(storage + ".save"));
  const observedSave = useRef(pending);
  const markStorage = storage + ".marks";
  const [pendingMark, setPendingMark] = useState(() => stored(markStorage + ".save"));
  const activeBoard = useRef(null);
  const resume = useRef(null);
  const external = useRef(false);
  const draftCache = useRef(new Map());
  const currentOwner = useRef(owner);
  currentOwner.current = owner;
  const boardRead = useRef(null);
  const markAdvance = useRef(null);
  const latest = useRef(null);
  const rankedPage = useRef(null);
  const staleRanks = useRef(null);
  const mounted = useRef(false);
  const preview = useRef(null);
  const append = useRef(null);
  const initialPage = useRef(null);
  const receiptEpoch = useRef(0);
  const authorization = useRef(0);
  useEffect(() => {
    const sync = () => {
      const previous = observedSave.current;
      const current = stored(storage + ".save");
      observedSave.current = current;
      setPending(current);
      setPendingMark(stored(markStorage + ".save"));
      if (!current && previous?.dataset === dataset) {
        const address = draftAddress(previous);
        const receipt = stored(acknowledgementKey(storage, "save"));
        if (receipt?.command === previous.command && receipt.report === address.report) closeGap(address);
      }
    };
    mounted.current = true;
    window.addEventListener("storage", sync);
    window.addEventListener(journalChanged, sync);
    sync();
    return () => {
      mounted.current = false;
      preview.current?.abort();
      append.current?.abort();
      window.removeEventListener("storage", sync);
      window.removeEventListener(journalChanged, sync);
    };
  }, [dataset, storage, markStorage]);

  function cancelMarkAdvance() {
    markAdvance.current = null;
  }

  function returnToList() {
    preview.current?.abort();
    cancelMarkAdvance();
    activeBoard.current = null;
    rankedPage.current = null;
    setActive(null);
    setOwner("");
  }
  function retireRankedView() {
    latest.current = null;
    rankedPage.current = null;
    setView(null);
  }
  function invalidate() {
    authorization.current += 1;
    initialPage.current?.abort();
    append.current?.abort();
    returnToList();
    retireRankedView();
  }
  function rankedReadFailed(error) {
    retireRankedView();
    const board = activeBoard.current;
    // Let the addressed check finish its retry before asking for another.
    if (board && boardRead.current?.board !== board) setBoardCheck(value => value + 1);
    setError(error.message);
  }
  useLayoutEffect(() => {
    if (!onDurableDenial) return;
    function deny(commandDataset, address, message) {
      if (commandDataset !== dataset || address.kind !== "priority") return;
      invalidate();
      setError(message);
    }
    onDurableDenial.current = deny;
    return () => {
      if (onDurableDenial.current === deny) onDurableDenial.current = null;
    };
  }, [dataset, onDurableDenial]);
  useEffect(() => {
    function hide() {
      if (!document.hidden) return;
      if (external.current && activeBoard.current) resume.current = { board: activeBoard.current, owner: currentOwner.current };
      external.current = false;
      invalidate();
      setError("");
      setMarkError("");
    }
    document.addEventListener("visibilitychange", hide);
    return () => document.removeEventListener("visibilitychange", hide);
  }, []);

  function adopt(next) {
    const prior = latest.current;
    const basis = prior?.disclosure_basis ?? activeBoard.current?.snapshot.disclosure_basis;
    if (next.dataset !== dataset) throw new Error("The Tempo profile changed.");
    if (basis && basis !== next.disclosure_basis) {
      invalidate();
    } else if (prior && next.generation === prior.generation && next.gaps) {
      next = { ...next, gaps: [...next.gaps, ...prior.gaps.slice(next.gaps.length)] };
    } else {
      rankedPage.current = null;
    }
    latest.current = next;
    setView(next);
    const retained = resume.current;
    if (retained && next.gaps && !document.hidden) {
      resume.current = null;
      const { board, owner } = retained;
      if (board.snapshot.generation === next.generation && board.snapshot.disclosure_basis === next.disclosure_basis) {
        const restore = page => {
          if (!page || document.hidden || activeBoard.current ||
              latest.current?.generation !== board.snapshot.generation ||
              latest.current?.disclosure_basis !== board.snapshot.disclosure_basis || !visibleRow(page, board.index)) return;
          open(page, board.index);
          const restored = activeBoard.current;
          if (restored?.index === board.index && restored.owners.some(target => target.id === owner)) { setOwner(owner); setReason(""); }
        };
        if (board.index < next.gaps.length) restore(next);
        else void more(next, Math.floor(board.index / pageSize) * pageSize).then(restore);
      }
    }
    return next;
  }

  useLayoutEffect(() => {
    if (outside) return;
    let admitted = null;
    return visibleRead(async signal => {
      if (append.current) return;
      const revision = authorization.current;
      const epoch = receiptEpoch.current;
      const request = new AbortController();
      const pageSignal = AbortSignal.any([signal, request.signal]);
      initialPage.current = request;
      try {
        const page = await readViewWithRetry(endpoint + "?" + new URLSearchParams({ dataset }), pageSignal, endpoint);
        if (initialPage.current === request) initialPage.current = null;
        if (pageSignal.aborted || revision !== authorization.current || epoch !== receiptEpoch.current) return;
        adopt(page);
        const adopted = authorization.current;
        if (admitted !== page.input_version && !page.refreshing &&
            (refresh || page.stale || page.status === "unavailable")) {
          admitted = page.input_version;
          try {
            await disposableAttempt(endpoint, { dataset }, signal, 2500);
          } catch (error) {
            if (!signal.aborted && adopted === authorization.current) setError(error.message);
          }
        }
      } catch (error) {
        if (!pageSignal.aborted && revision === authorization.current) rankedReadFailed(error);
      } finally {
        if (initialPage.current === request) initialPage.current = null;
      }
    }, 1800, { refreshOnReturn: true });
  }, [dataset, refresh, outside]);

  function settledRow(generation, index, settled = closed) {
    return settled?.generation === generation && settled.ordinals.has(index);
  }

  function visibleRow(snapshot, index, settled = closed) {
    const row = snapshot.gaps[index - (snapshot.offset ?? 0)];
    const stale = staleRanks.current;
    return row && !row.withheld && !settledRow(snapshot.generation, index, settled) &&
      !(stale?.generation === snapshot.generation && stale.disclosure_basis === snapshot.disclosure_basis && stale.ordinals.has(index));
  }

  function open(snapshot, index, settled = closed) {
    const current = latest.current;
    if (document.hidden || !current || (snapshot !== current && snapshot !== rankedPage.current) ||
        current.generation !== snapshot.generation ||
        current.disclosure_basis !== snapshot.disclosure_basis || !visibleRow(snapshot, index, settled)) return;
    const row = snapshot.gaps[index - (snapshot.offset ?? 0)];
    const targets = snapshot.summary.find(side => side.color === row.color)?.targets ?? [];
    const owners = targets.filter((_, index) => row.destinations.includes(index));
    const { generation, disclosure_basis } = snapshot;
    preview.current?.abort();
    cancelMarkAdvance();
    setError("");
    if (snapshot === current) rankedPage.current = null;
    const board = { snapshot: { generation, disclosure_basis }, index, row, owners, targets };
    activeBoard.current = board;
    setActive(board);
    suggest(board);
  }

  function matchingRank(snapshot, skip) {
    if (!skip || skip.disclosure_basis !== snapshot.disclosure_basis) return -1;
    return snapshot.gaps.findIndex(row => row.color === skip.color && row.position === skip.position);
  }

  function next(current, direction = 1, settled = closed, skip = current.row && {
    color: current.row.color, position: current.row.position, disclosure_basis: current.snapshot.disclosure_basis,
  }) {
    const currentView = latest.current;
    if (document.hidden || append.current || !currentView?.gaps ||
        currentView.disclosure_basis !== current.snapshot.disclosure_basis) return;
    // A newly published order is adopted at navigation, never during editing.
    if (currentView.generation !== current.snapshot.generation) {
      const index = matchingRank(currentView, skip);
      if (direction > 0 || index > 0) {
        next({ snapshot: currentView, index }, direction, settled, skip);
      }
      return;
    }
    const snapshot = current === activeBoard.current ? rankedPage.current ?? currentView : current.snapshot;
    if (!snapshot?.gaps) return;
    const start = snapshot.offset ?? 0;
    const end = start + snapshot.gaps.length;
    let index = current.index + direction;
    for (; index >= start && index < end; index += direction) {
      if (visibleRow(snapshot, index, settled)) {
        open(snapshot, index, settled);
        return;
      }
    }
    if (index >= 0 && index < snapshot.total) {
      if (index < currentView.gaps.length) return next({ snapshot: currentView, index: index - direction }, direction, settled, skip);
      // A recovered save can start beyond the loaded prefix. Seek its next
      // rank directly, while allowing Previous to fetch the preceding page.
      const offset = direction > 0 ? index : Math.max(0, index + 1 - pageSize);
      const revision = authorization.current;
      const continueAfterPublication = direction > 0 ? () => {
        setContinuation({ generation: snapshot.generation, index: index - direction, skip });
        setRefresh(value => value + 1);
      } : undefined;
      void more(snapshot, offset, continueAfterPublication).then(page => {
        if (revision !== authorization.current || document.hidden || !latest.current?.gaps) return;
        if (page && index < (page.offset ?? 0) + page.gaps.length) {
          next({ snapshot: page, index: index - direction }, direction, settled, skip);
        } else returnToList();
      });
      return;
    }
    returnToList();
  }

  function skipStale(current) {
    const snapshot = rankedPage.current ?? latest.current;
    if (!mounted.current || document.hidden || activeBoard.current !== current ||
        !snapshot?.gaps || snapshot.disclosure_basis !== current.snapshot.disclosure_basis ||
        latest.current?.disclosure_basis !== snapshot.disclosure_basis) return;
    const command = stored(storage + ".save");
    if (command && draftAddress(command).report === current.snapshot.generation &&
        draftAddress(command).gap === current.index) return;
    if (snapshot.generation !== current.snapshot.generation) {
      next(current);
      return;
    }
    if (staleRanks.current?.generation !== snapshot.generation ||
        staleRanks.current.disclosure_basis !== snapshot.disclosure_basis) {
      staleRanks.current = { generation: snapshot.generation, disclosure_basis: snapshot.disclosure_basis, ordinals: new Set() };
    }
    staleRanks.current.ordinals.add(current.index);
    next(current);
  }

  async function more(snapshot = view, offset = snapshot?.gaps?.length, onPublication) {
    if (!snapshot?.gaps || append.current || document.hidden) return null;
    const request = new AbortController();
    append.current = request;
    // A requested continuation takes precedence over the periodic first page.
    initialPage.current?.abort();
    setAppending(true);
    try {
      const query = new URLSearchParams({ dataset, generation: snapshot.generation, offset });
      const page = await readViewWithRetry(endpoint + "?" + query, request.signal, endpoint + "/page");
      const current = latest.current;
      if (request.signal.aborted || current?.generation !== snapshot.generation) return;
      if (page.dataset === dataset && page.status === "changed") {
        invalidate();
        onPublication?.();
        return;
      }
      if (page.dataset !== dataset || page.generation !== current.generation ||
          page.disclosure_basis !== current.disclosure_basis) {
        invalidate();
        return;
      }
      if (offset !== current.gaps.length) {
        rankedPage.current = { ...page, offset };
        return rankedPage.current;
      }
      return adopt({ ...current, gaps: [...current.gaps, ...page.gaps] });
    } catch (error) {
      if (!request.signal.aborted) rankedReadFailed(error);
    } finally {
      if (append.current === request) append.current = null;
      if (mounted.current) setAppending(false);
    }
  }

  function draftAddress(command) {
    return command.draft.address ?? command.draft;
  }

  function closeGap({ report: generation, gap: index }) {
    setClosed(previous => {
      const ordinals = new Set(previous?.generation === generation ? previous.ordinals : []);
      ordinals.add(index);
      return { generation, ordinals };
    });
    // A receipt invalidates any first-page request already in flight.
    receiptEpoch.current += 1;
    initialPage.current?.abort();
    setContinuation({ generation, index });
    setRefresh(value => value + 1);
  }

  useEffect(() => {
    if (!continuation || outside || document.hidden || append.current ||
        !view?.gaps || view !== latest.current) return;
    setContinuation(null);
    if (active && (active.snapshot.generation !== continuation.generation || active.index !== continuation.index)) return;
    const index = view.generation === continuation.generation ? continuation.index : matchingRank(view, continuation.skip);
    const current = active?.snapshot.generation === view.generation ? active : { snapshot: view, index };
    next(current, 1, closed, continuation.skip ?? null);
  }, [continuation, outside, view, appending, active]);

  async function save(command) {
    if (!await claimCommand(storage, "save", command)) return;
    let receipt;
    const address = draftAddress(command);
    const variant = address.kind === "priority";
    try {
      receipt = await commandAttempt(variant ? "coverage/variants/save" : "coverage/save", command, AUTHORING_ATTEMPT_MS);
    } catch (error) {
      if (error.code === "opening_answer_withheld" &&
          JSON.stringify(stored(storage + ".save")) === JSON.stringify(command)) {
        onDurableDenial?.current?.(dataset, { kind: "priority", report: address.report }, error.message);
      }
      if (["stale_gap", "opening_reply_conflict"].includes(error.code) ||
          (command.atomic && error.code === "content_over_budget")) {
        await settleCommand(storage, "save", command);
      }
      throw error;
    }
    const verified = variant ? receipt?.dataset === dataset &&
      receipt?.address?.kind === "priority" && receipt.address.report === address.report &&
      receipt.address.gap === address.gap && receipt.address.variant === address.variant &&
      ["base", "variant"].includes(receipt.destination)
      : Array.isArray(receipt?.lines) && receipt.lines.length && receipt.lines.every(line => typeof line === "string" && line.length);
    if (receipt?.command !== command.command || !verified) {
      throw new Error("Save acknowledgement was incomplete. Retry the same save.");
    }
    await settleCommand(storage, "save", command, { report: address.report });
  }

  async function saveAction(getCommand) {
    if (saveBusy || document.hidden) return;
    const revision = authorization.current;
    cancelMarkAdvance();
    setSaveBusy(true);
    setError("");
    try {
      const command = await getCommand();
      if (command && mounted.current && revision === authorization.current) await save(command);
    } catch (error) {
      if (mounted.current && !document.hidden && revision === authorization.current && error.name !== "AbortError") {
        if (error.code === "opening_answer_withheld") invalidate();
        setError(error.message);
      }
    } finally {
      if (mounted.current) setSaveBusy(false);
    }
  }

  function confirm(pgn) {
    const current = active;
    if (!current || !owner || pending || settledRow(current.snapshot.generation, current.index)) return;
    void saveAction(async () => {
      const report = current.snapshot.generation;
      const gap = current.index;
      const target = current.owners.find(item => item.id === owner);
      const variant = target?.variant;
      const draft = variant ? { address: { kind: "priority", report, gap, variant: owner }, pgn }
        : { report, gap, pgn, priority_repertoire: owner };
      const request = new AbortController();
      preview.current = request;
      try {
        const result = await disposableAttempt(variant ? "coverage/variants/preview" : "coverage/preview",
          variant ? { ...draft, dataset } : draft, request.signal, AUTHORING_ATTEMPT_MS);
        if (request.signal.aborted) return null;
        if (!variant && result?.conflicts?.length) {
          throw new Error(result.conflicts.map(conflict => `Move ${conflict.number}: saved ${conflict.saved?.reply ?? "unresolved"}; proposed ${conflict.proposed.map(reply => reply.reply).join(", ")}. Resolve the reply on the board or in the pasted PGN.`).join(" "));
        }
        if (!result?.command || (!variant && (result.batched || !result.new_replies))) {
          throw new Error("This continuation cannot be saved within the current gap. Check the line and try again.");
        }
        return { dataset, draft, command: result.command, ...(!variant ? { atomic: true } : {}) };
      } finally {
        if (preview.current === request) preview.current = null;
      }
    });
  }

  function activeMarkGap(command) {
    const current = activeBoard.current;
    return current && current.snapshot.generation === command.generation && current.index === command.ordinal ? current : null;
  }

  function clearMarkHandoff(command) {
    if (!command.excluded) return;
    setMarkStart(start => start && start.color === command.color && start.movement === command.movement &&
      JSON.stringify(start.route) === JSON.stringify(command.route) ? null : start);
  }

  async function deliverMark(command) {
    if (markBusy || document.hidden) return;
    const permission = authorization.current;
    setMarkBusy(true);
    setMarkError("");
    try {
      if (!await claimCommand(markStorage, "save", command)) return;
      const receipt = await commandAttempt(exclusionEndpoint, command, AUTHORING_ATTEMPT_MS);
      if (receipt?.command !== command.command || receipt.dataset !== dataset ||
          receipt.excluded !== command.excluded || receipt.movement !== command.movement || receipt.target !== command.target ||
          !Number.isSafeInteger(receipt.revision) || receipt.revision < command.revision) {
        throw new Error("Retry the same coverage change.");
      }
      const settled = await settleCommand(markStorage, "save", command, { revision: receipt.revision });
      const advance = markAdvance.current === command.command;
      if (advance) cancelMarkAdvance();
      if (!settled || !mounted.current) return;
      setOutsideRefresh(value => value + 1);
      clearMarkHandoff(command);
      setMessage(command.excluded ? "Move marked outside repertoire." : "Move restored to coverage.");
      const current = activeMarkGap(command);
      if (advance && current && permission === authorization.current && !document.hidden) next(current);
      // An active board already has its own disclosure-aware report poll.
      if (!activeBoard.current) setRefresh(value => value + 1);
    } catch (error) {
      // These replies come from the addressed transaction after receipt lookup.
      const stale = error.status === 409 && error.code === "stale_gap";
      const withheld = error.status === 409 && error.code === "opening_answer_withheld";
      const rejected = error.status === 422 && error.code === "coverage_exclusion_rejected";
      if (stale || withheld || rejected) {
        await settleCommand(markStorage, "save", command);
        if (markAdvance.current === command.command) cancelMarkAdvance();
      }
      if (mounted.current) setOutsideRefresh(value => value + 1);
      if (mounted.current && withheld) clearMarkHandoff(command);
      if (mounted.current && !document.hidden && permission === authorization.current) {
        if (withheld) {
          if (activeMarkGap(command)) invalidate();
          if (!activeBoard.current) setRefresh(value => value + 1);
        }
        setMarkError(error.message);
      }
    } finally {
      if (mounted.current) setMarkBusy(false);
    }
  }

  function mark(edge, revision) {
    if (!active || markBusy || pendingMark) return;
    const command = { ...edge, dataset, command: crypto.randomUUID(), revision, excluded: true,
      generation: active.snapshot.generation, ordinal: active.index };
    // A mark can advance its untouched board visit. Receipt recovery can run on any view.
    markAdvance.current = saveBusy || pending ? null : command.command;
    void deliverMark(command);
  }

  const currentTargets = active?.owners ?? [];
  const selectedTarget = currentTargets.find(item => item.id === owner);
  const markTargets = active?.targets ?? [];
  const canNavigate = active && view?.gaps && view.disclosure_basis === active.snapshot.disclosure_basis;
  const rankedBoard = canNavigate && view.generation === active.snapshot.generation;
  const previousRank = rankedBoard ? active.index : canNavigate ? matchingRank(view, {
    color: active.row.color, position: active.row.position, disclosure_basis: active.snapshot.disclosure_basis,
  }) : -1;
  const saveDisabled = saveBusy || appending || Boolean(pending) || Boolean(continuation);
  const markDisabled = markBusy || Boolean(pendingMark) || Boolean(continuation);
  return <>
    {(!active || outside) && <h2>Priority gaps</h2>}
    {error && <p role="alert">{error}</p>}
    {markError && <p role="alert">{markError}</p>}
    {message && <p role="status">{message}</p>}
    {pendingMark && <button type="button" disabled={markBusy} onClick={() => deliverMark(pendingMark)}>
      Retry coverage change
    </button>}
    {pending && <button type="button" disabled={saveBusy} onClick={() => saveAction(() => pending)}>
      Retry same save
    </button>}
    {outside ? <OutsideMoves dataset={dataset} refresh={outsideRefresh}
      busy={markDisabled} start={markStart} returnToScan={returnToScan}
      onClose={onCloseOutside ?? (() => { setOutside(false); setMarkStart(null); })}
      onCancelMark={() => setMarkStart(null)}
      onMark={(mark, revision) => deliverMark({ ...mark, dataset, revision, command: crypto.randomUUID(), excluded: true })}
      onRestore={(mark, revision) => deliverMark({ ...mark, dataset, revision, command: crypto.randomUUID(), excluded: false })} />
      : active ? <div className="priority-gap-review">
      <nav aria-label="Gap navigation" className="priority-gap-toolbar">
        <button type="button" disabled={saveBusy || appending} onClick={() => { setContinuation(null); returnToList(); }}>Back to list</button>
        <button type="button" disabled={saveBusy || appending || Boolean(continuation) || previousRank <= 0} onClick={() => next(active, -1)}>Previous gap</button>
        <span className="priority-gap-progress">{rankedBoard
          ? `Gap ${(active.index + 1).toLocaleString()} of ${view.total.toLocaleString()}` : `Gap ${(active.index + 1).toLocaleString()}`}</span>
        <button type="button" disabled={!canNavigate || saveBusy || appending || Boolean(continuation)} onClick={() => next(active)}>Skip</button>
        {currentTargets.length > 0 && <label className="priority-gap-destination">Save to:
          <select aria-label="Save to repertoire" value={owner} title={selectedTarget?.name}
            disabled={saveDisabled} onChange={event => { cancelMarkAdvance(); setReason(""); setOwner(event.target.value); }}>
            {!owner && <option value="">Choose repertoire</option>}
            {currentTargets.map(item => <option key={item.id} value={item.id}>{item.name}</option>)}
          </select>
        </label>}
        {reason && <small className="priority-gap-progress">{reason}</small>}
        <DefaultShortcut key={JSON.stringify([active.snapshot.generation, active.index, owner])}
          defaults={defaults} row={active.row} target={selectedTarget} disabled={saveDisabled} />
      </nav>
      {continuation && <p role="status">Opening the next gap…</p>}
      {!currentTargets.length && <p>{markTargets.length ? "No repertoire can receive this route. Restore an outside move or choose another gap." : "Create a repertoire for " + active.row.color + " to save a reply."}</p>}
      <AddressedBoard key={JSON.stringify([active.snapshot.generation, active.index])}
        dataset={dataset} active={active} boardCheck={boardCheck} boardRead={boardRead}
        owner={owner} target={selectedTarget} targets={markTargets}
        onSettings={onSettings} renderEditor={renderEditor} onConfirm={confirm} onMark={mark} markRefresh={outsideRefresh}
        onExternal={() => { external.current = true; }} draftCache={draftCache.current} onWithheld={invalidate} onStale={skipStale} onBoardEdit={cancelMarkAdvance} saveDisabled={saveDisabled} markDisabled={markDisabled} />
    </div> : <>
      <p>Gaps across all repertoires, highest priority first. A saved reply in any repertoire for the same side covers that position.</p>
      <button type="button" onClick={() => {
        invalidate();
        setError("");
        setOutside(true);
      }}>Outside repertoire moves</button>
      {view?.prepared_at && <p>Last prepared {new Date(view.prepared_at).toLocaleString()}</p>}
      {view?.nightly?.status === "unavailable" && <p role="status">Nightly preparation was unavailable. You can refresh now.</p>}
      <button type="button" disabled={view?.refreshing || view?.status === "preparing"} onClick={() => setRefresh(n => n + 1)}>
        Refresh priorities
      </button>
      {(!view || view.status === "preparing" || view.refreshing) && <p role="status">Preparing coverage and game evidence…</p>}
      {view?.stale && <p role="status">Showing the last prepared priorities.</p>}
      {view?.status === "unavailable" && <p role="status">Priorities are not ready. Refresh to try again.</p>}
      {!!view?.summary?.length && <details aria-label="Combined repertoire coverage">
        <summary>Combined coverage through move 10</summary>
        {view.summary_withheld ? <p>Coverage totals are hidden during Study.</p> : view.summary.map(side => <div key={side.color}>
          <h4>{side.color === "white" ? "White" : "Black"}</h4>
          {side.maia ? <p>Maia · Covered {pct(side.maia.covered)} · Open gaps {pct(side.maia.open)} ·
            Outside repertoire {pct(side.maia.outside)} · Ended {pct(side.maia.ended)} · Unresolved {pct(side.maia.unresolved)}</p>
            : <p>Maia forecast unavailable</p>}
          {side.games ? <p>{side.games.total} games · Covered {side.games.covered} · Open gaps {side.games.open} ·
            Outside repertoire {side.games.outside} · Ended {side.games.ended} · Played a different reply {side.games.deviated} ·
            Unresolved {side.games.unresolved}</p> : <p>Game evidence unavailable</p>}
        </div>)}
      </details>}
      {Boolean(view?.total) && <p>Choose a line to add your reply for the side shown. Gaps from your last 30 days come first. Maia estimates how often you may see the position. Games counts your actual encounters.</p>}
      {view?.status === "ready" && !view.total && <p>No gaps in the available evidence.</p>}
      <ol>{view?.gaps?.map((row, index) => {
        if (row.withheld) return <li key={index}>Hidden during Study</li>;
        if (!visibleRow(view, index)) return null;
        const line = position(row.route).history().join(" ") || "Starting position";
        return <li key={row.color + row.position}><strong>Play as {row.color === "white" ? "White" : "Black"} </strong><button type="button" onClick={() => open(view, index)}>{line}</button>
          <div>Maia {pct(row.maia)} ·
            Games {row.encounters ?? "Unavailable"}{row.reached_anchor != null ? " of " + row.reached_anchor : ""}
            {row.last_played && " · Last played " + row.last_played}
            {row.score != null ? " · Priority " + pct(row.score) : ""}
            {row.provisional ? " · Provisional" : ""}</div>
        </li>;
      })}</ol>
      {view?.gaps?.length < view?.total && <button type="button" disabled={appending} onClick={() => more()}>Show more gaps</button>}
    </>}
  </>;
}

function AddressedBoard({ dataset, active, boardCheck, boardRead, owner, target, targets, onSettings, onConfirm, onMark, markRefresh,
  onWithheld, onStale, onBoardEdit, saveDisabled, markDisabled, draftCache, onExternal, renderEditor }) {
  const [result, setResult] = useState(null);
  const book = target?.base ?? targets[0]?.base;
  useEffect(() => visibleRead(async signal => {
    const read = { board: active };
    boardRead.current = read;
    try {
      const query = new URLSearchParams({ dataset, generation: active.snapshot.generation, ordinal: active.index });
      const page = await readViewWithRetry(endpoint + "/gap?" + query, signal, endpoint + "/gap");
      if (signal.aborted) return;
      if (page.status === "withheld" || page.disclosure_basis !== active.snapshot.disclosure_basis) onWithheld();
      else if (page.position !== active.row.position || page.color !== active.row.color) setResult({ error: "The selected position changed." });
      else if (page.status === "stale") {
        if (page.dataset !== dataset || page.generation !== active.snapshot.generation || page.ordinal !== active.index) {
          setResult({ error: "The selected gap changed." });
        } else {
          setResult(page);
          onStale(active);
        }
      } else setResult(page);
    } catch (error) {
      if (!signal.aborted) setResult({ error: error.message });
    } finally {
      if (boardRead.current === read) boardRead.current = null;
    }
  }, undefined, { refreshOnReturn: true }), [dataset, active, boardCheck]);
  if (result?.error) return <p role="alert">{result.error}</p>;
  if (result?.status === "stale") return <p role="status">This gap is no longer current.</p>;
  if (result?.status !== "ready") return <p role="status">Opening the gap…</p>;
  return <PriorityAnalysis key={JSON.stringify([dataset, active.snapshot.generation, active.snapshot.disclosure_basis, active.index])} route={result.route} color={result.color} dataset={dataset}
    book={book} owner={owner} saveDisabled={saveDisabled} markDisabled={markDisabled}
    draftCache={draftCache} draftKey={JSON.stringify([dataset, active.snapshot.generation, active.snapshot.disclosure_basis, active.index])} onExternal={onExternal}
    onSettings={onSettings} renderEditor={renderEditor} onConfirm={onConfirm} onMark={onMark} markRefresh={markRefresh}
    onWithheld={onWithheld} onBoardEdit={onBoardEdit} />;
}

function PriorityAnalysis(props) {
  return <GapAnalysisWorkspace {...props} allRepertoires />;
}
