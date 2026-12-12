import React, { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { AUTHORING_ATTEMPT_MS, commandAttempt, disposableAttempt, readViewWithRetry, visibleRead } from "./api.js";
import { Gaps } from "./gaps.jsx";
import { acknowledgementKey, claimCommand, journalChanged, settleCommand, storageFor, stored } from "./gap_journal.js";
import { play, position } from "./board.jsx";
import { LichessAnalysis } from "./lichess_analysis.jsx";
import { analysisSources } from "./opening_analysis.jsx";
import { WorkspaceBoard, WorkspaceTools, useWorkspaceAnalysis } from "./opening_workspace.jsx";
import { recommendGapMove } from "./gap_recommendation.js";
import { exclusionEndpoint, OutsideMove, OutsideMoves } from "./coverage_exclusions.jsx";

const endpoint = "coverage/priority";
const pageSize = 30;
const pct = value => value == null ? "Unavailable" : (value * 100).toLocaleString(undefined, { maximumFractionDigits: 1 }) + "%";
const reasons = {
  similar: "Closest saved position within 30 centipawns of Stockfish’s best.",
  masters: "Most played move in Masters games.",
  stockfish: "Stockfish’s best is in the top three by rated Lichess win percentage.",
  loading: "Checking for a suggested reply…",
  none: "No reply meets the recommendation rules. Choose a move to continue.",
};

export function OpeningGaps({ start, onSettings, onDurableDenial }) {
  const [mode, setMode] = useState(null);
  const [context, setContext] = useState(null);
  const scoped = mode === "scoped" || mode === null && Boolean(start && !start.outside);
  useEffect(() => {
    if (scoped) return;
    return visibleRead(async signal => {
      try {
        const result = await readViewWithRetry("context", signal);
        if (!signal.aborted) setContext(result);
      } catch (error) {
        if (!signal.aborted) setContext({ error: error.message });
      }
    }, undefined, { refreshOnReturn: true });
  }, [scoped]);
  return <section>
    <nav aria-label="Coverage views" className="opening-browser-actions">
      <button type="button" aria-pressed={!scoped} onClick={() => setMode("priority")}>Priority gaps</button>
      <button type="button" aria-pressed={scoped} onClick={() => setMode("scoped")}>Scan a repertoire</button>
    </nav>
    {scoped ? <Gaps start={start} onDurableDenial={onDurableDenial} /> : context?.dataset
      ? <PriorityGaps key={context.dataset} dataset={context.dataset} onSettings={onSettings}
        onDurableDenial={onDurableDenial} outsideStart={start?.dataset === context.dataset ? start.outside : null} />
      : <p role={context?.error ? "alert" : "status"}>{context?.error ?? "Reading Tempo profile…"}</p>}
  </section>;
}

function PriorityGaps({ dataset, onSettings, onDurableDenial, outsideStart }) {
  const [view, setView] = useState(null);
  const [active, setActive] = useState(null);
  const [owner, setOwner] = useState("");
  const [closed, setClosed] = useState(null);
  const [continuation, setContinuation] = useState(null);
  const [error, setError] = useState("");
  const [refresh, setRefresh] = useState(0);
  const [busy, setBusy] = useState(false);
  const [appending, setAppending] = useState(false);
  const [outside, setOutside] = useState(Boolean(outsideStart));
  const [markStart, setMarkStart] = useState(outsideStart);
  const [message, setMessage] = useState("");
  const [markedRevision, setMarkedRevision] = useState(0);
  const [outsideRefresh, setOutsideRefresh] = useState(0);
  const storage = storageFor(dataset) + ".priority";
  const [pending, setPending] = useState(() => stored(storage + ".save"));
  const observedSave = useRef(pending);
  const markStorage = storage + ".marks";
  const [pendingMark, setPendingMark] = useState(() => stored(markStorage + ".save"));
  const latest = useRef(null);
  const mounted = useRef(false);
  const preview = useRef(null);
  const append = useRef(null);
  const initialPage = useRef(null);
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

  function returnToList() {
    preview.current?.abort();
    setActive(null);
    setOwner("");
  }
  function invalidate() {
    authorization.current += 1;
    initialPage.current?.abort();
    append.current?.abort();
    returnToList();
    latest.current = null;
    setView(null);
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
      invalidate();
      setError("");
    }
    document.addEventListener("visibilitychange", hide);
    return () => document.removeEventListener("visibilitychange", hide);
  }, []);

  function adopt(next) {
    const prior = latest.current;
    if (next.dataset !== dataset) throw new Error("The Tempo profile changed.");
    if (prior?.disclosure_basis && prior.disclosure_basis !== next.disclosure_basis) {
      invalidate();
    } else if (prior && next.generation === prior.generation && next.gaps) {
      next = { ...next, gaps: [...next.gaps, ...prior.gaps.slice(next.gaps.length)] };
    }
    latest.current = next;
    setView(next);
  }

  useLayoutEffect(() => {
    if (outside) return;
    let admitted = null;
    return visibleRead(async signal => {
      if (append.current) return;
      const revision = authorization.current;
      const request = new AbortController();
      const pageSignal = AbortSignal.any([signal, request.signal]);
      initialPage.current = request;
      try {
        const page = await readViewWithRetry(endpoint + "?" + new URLSearchParams({ dataset }), pageSignal);
        if (initialPage.current === request) initialPage.current = null;
        if (pageSignal.aborted || revision !== authorization.current) return;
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
        if (!pageSignal.aborted && revision === authorization.current) { invalidate(); setError(error.message); }
      } finally {
        if (initialPage.current === request) initialPage.current = null;
      }
    }, 1800, { refreshOnReturn: true });
  }, [dataset, refresh, outside]);

  function visibleRow(snapshot, index, settled = closed) {
    const row = snapshot.gaps[index - (snapshot.offset ?? 0)];
    return row && !row.withheld && !(settled?.generation === snapshot.generation && settled.ordinals.has(index));
  }

  function openOwners(snapshot, row) {
    return snapshot.summary.find(side => side.color === row.color)?.targets
      .filter((_, index) => row.destinations.includes(index)) ?? [];
  }

  function open(snapshot, index, settled = closed) {
    const current = latest.current;
    if (document.hidden || !current || current.generation !== snapshot.generation ||
        current.disclosure_basis !== snapshot.disclosure_basis || !visibleRow(snapshot, index, settled)) return;
    const row = snapshot.gaps[index - (snapshot.offset ?? 0)];
    const options = openOwners(snapshot, row);
    preview.current?.abort();
    setError("");
    setActive({ snapshot, index, row });
    setOwner(options.find(option => option.id === row.destination)?.id
      ?? (options.length === 1 ? options[0].id : ""));
  }
  useEffect(() => {
    if (!active || !view?.gaps || view.generation === active.snapshot.generation ||
        continuation || pending || pendingMark || busy || document.hidden) return;
    const visible = (_row, index) => visibleRow(view, index);
    const same = view.gaps.findIndex((row, index) => visibleRow(view, index) &&
      row.color === active.row.color && row.position === active.row.position);
    const index = same < 0 ? view.gaps.findIndex(visible) : same;
    if (index < 0) returnToList();
    else open(view, index);
  }, [view, active, continuation, pending, pendingMark, busy]);

  function next(current, direction = 1, settled = closed) {
    const snapshot = current.snapshot;
    const currentView = latest.current;
    if (document.hidden || append.current || !currentView || currentView.generation !== snapshot.generation ||
        currentView.disclosure_basis !== snapshot.disclosure_basis) return;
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
      if (index < currentView.gaps.length) return next({ snapshot: currentView, index: index - direction }, direction, settled);
      // A recovered save can start beyond the loaded prefix. Seek its next
      // rank directly, while allowing Previous to fetch the preceding page.
      const offset = direction > 0 ? index : Math.max(0, index + 1 - pageSize);
      const revision = authorization.current;
      void more(snapshot, offset).then(page => {
        if (revision !== authorization.current || document.hidden) return;
        if (page && index < (page.offset ?? 0) + page.gaps.length) {
          next({ snapshot: page, index: index - direction }, direction, settled);
        } else returnToList();
      });
      return;
    }
    returnToList();
  }

  async function more(snapshot = view, offset = snapshot?.gaps?.length) {
    if (!snapshot?.gaps || append.current || document.hidden) return null;
    const request = new AbortController();
    append.current = request;
    // A requested continuation takes precedence over the periodic first page.
    initialPage.current?.abort();
    setAppending(true);
    try {
      const query = new URLSearchParams({ dataset, generation: snapshot.generation, offset });
      const page = await readViewWithRetry(endpoint + "?" + query, request.signal);
      const current = latest.current;
      if (request.signal.aborted || current?.generation !== snapshot.generation) return;
      if (page.dataset !== dataset || page.generation !== current.generation ||
          page.disclosure_basis !== current.disclosure_basis) {
        invalidate();
        return;
      }
      if (offset !== current.gaps.length) return { ...page, offset };
      const next = { ...current, gaps: [...current.gaps, ...page.gaps] };
      adopt(next);
      return next;
    } catch (error) {
      if (!request.signal.aborted) setError(error.message);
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
    setContinuation({ generation, index });
    setRefresh(value => value + 1);
  }

  useEffect(() => {
    if (!continuation || outside || document.hidden || append.current ||
        !view?.gaps || view !== latest.current) return;
    setContinuation(null);
    if (view.generation !== continuation.generation ||
        active && (active.snapshot.generation !== continuation.generation || active.index !== continuation.index)) return;
    next({ snapshot: view, index: continuation.index });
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
      if (["stale_gap", "opening_reply_conflict"].includes(error.code)) {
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
    if (busy || document.hidden) return;
    const revision = authorization.current;
    setBusy(true);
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
      if (mounted.current) setBusy(false);
    }
  }

  function confirm(route, move) {
    const current = active;
    if (!current || !owner || pending || pendingMark || !visibleRow(current.snapshot, current.index)) return;
    void saveAction(async () => {
      const board = position(route);
      play(board, move);
      const report = current.snapshot.generation;
      const gap = current.index;
      const target = openOwners(current.snapshot, current.row).find(item => item.id === owner);
      const variant = target?.variant;
      const draft = variant ? { address: { kind: "priority", report, gap, variant: owner }, pgn: board.pgn() }
        : { report, gap, pgn: board.pgn(), priority_repertoire: owner };
      const request = new AbortController();
      preview.current = request;
      try {
        const result = await disposableAttempt(variant ? "coverage/variants/preview" : "coverage/preview",
          variant ? { ...draft, dataset } : draft, request.signal, AUTHORING_ATTEMPT_MS);
        if (request.signal.aborted) return null;
        if (!result?.command || (!variant && (result.batched || result.new_replies !== 1 || result.conflicts?.length))) {
          throw new Error("This position changed. Choose another gap or refresh the list.");
        }
        return { dataset, draft, command: result.command };
      } finally {
        if (preview.current === request) preview.current = null;
      }
    });
  }

  async function deliverMark(command, current) {
    if (busy || document.hidden) return;
    const permission = authorization.current;
    setBusy(true);
    setError("");
    try {
      if (!await claimCommand(markStorage, "save", command)) return;
      const receipt = await commandAttempt(exclusionEndpoint, command, AUTHORING_ATTEMPT_MS);
      if (receipt?.command !== command.command || receipt.dataset !== dataset ||
          receipt.excluded !== command.excluded || receipt.movement !== command.movement || receipt.target !== command.target ||
          !Number.isSafeInteger(receipt.revision) || receipt.revision < command.revision) {
        throw new Error("Retry the same coverage change.");
      }
      if (!await settleCommand(markStorage, "save", command, { revision: receipt.revision }) || !mounted.current) return;
      setMarkedRevision(value => Math.max(value, receipt.revision));
      setOutsideRefresh(value => value + 1);
      if (!current) setMarkStart(null);
      setMessage(command.excluded ? "Move marked outside repertoire." : "Move restored to coverage.");
      if (current && permission === authorization.current && !document.hidden) next(current);
      setRefresh(value => value + 1);
    } catch (error) {
      // These replies come from the addressed transaction after receipt lookup.
      const stale = error.status === 409 && error.code === "stale_gap";
      const withheld = error.status === 409 && error.code === "opening_answer_withheld";
      const rejected = error.status === 422 && error.code === "coverage_exclusion_rejected";
      if (stale || withheld || rejected) await settleCommand(markStorage, "save", command);
      if (mounted.current) setOutsideRefresh(value => value + 1);
      if (mounted.current && withheld && command.excluded && !current) {
        setMarkStart(start => start?.color === command.color && start.movement === command.movement &&
          JSON.stringify(start.route) === JSON.stringify(command.route) ? null : start);
      }
      if (mounted.current && !document.hidden && permission === authorization.current) {
        if (withheld) invalidate();
        setError(error.message);
      }
    } finally {
      if (mounted.current) setBusy(false);
    }
  }

  function mark(route, movement, target) {
    if (!active || pending || pendingMark) return;
    const revision = Math.max(latest.current?.exclusion_revision ?? 0, markedRevision);
    void deliverMark({ dataset, command: crypto.randomUUID(), revision, excluded: true,
      color: active.row.color, movement, target, route,
      generation: active.snapshot.generation, ordinal: active.index }, active);
  }

  const currentTargets = active ? openOwners(active.snapshot, active.row) : [];
  const selectedTarget = currentTargets.find(item => item.id === owner);
  const markTargets = active?.snapshot.summary?.find(side => side.color === active.row.color)?.targets ?? [];
  return <>
    <h2>Priority gaps</h2>
    {error && <p role="alert">{error}</p>}
    {message && <p role="status">{message}</p>}
    {pendingMark && <button type="button" disabled={busy} onClick={() => deliverMark(pendingMark,
      active && active.snapshot.generation === pendingMark.generation && active.index === pendingMark.ordinal ? active : null)}>
      Retry coverage change
    </button>}
    {pending && <button type="button" disabled={busy} onClick={() => saveAction(() => pending)}>
      Retry same save
    </button>}
    {outside ? <OutsideMoves dataset={dataset} refresh={outsideRefresh}
      busy={busy || Boolean(pendingMark)} start={markStart} onClose={() => { setOutside(false); setMarkStart(null); }}
      onMark={(mark, revision) => deliverMark({ ...mark, dataset, revision, command: crypto.randomUUID(), excluded: true }, null)}
      onRestore={(mark, revision) => deliverMark({ ...mark, dataset, revision, command: crypto.randomUUID(), excluded: false }, null)} />
      : active ? <>
      <nav aria-label="Gap navigation" className="opening-browser-actions">
        <button type="button" disabled={busy || appending} onClick={returnToList}>Back to list</button>
        <button type="button" disabled={busy || appending || active.index === 0} onClick={() => next(active, -1)}>Previous gap</button>
        <button type="button" disabled={busy || appending} onClick={() => next(active)}>Skip</button>
      </nav>
      <p>Gap {active.index + 1} of {active.snapshot.total}</p>
      {currentTargets.length > 0 && <label>Save to repertoire <select value={owner} disabled={busy || appending || Boolean(pending || pendingMark)}
        onChange={event => setOwner(event.target.value)}>
        {!owner && <option value="">Choose repertoire</option>}
        {currentTargets.map(item => <option key={item.id} value={item.id}>
          {item.name}</option>)}
      </select></label>}
      {!currentTargets.length && <p>{markTargets.length ? "No repertoire can receive this route. Restore an outside move or choose another gap." : "Create a repertoire for " + active.row.color + " to save a reply."}</p>}
      <AddressedBoard key={JSON.stringify([active.snapshot.generation, active.index])}
        dataset={dataset} active={active} owner={owner} target={selectedTarget} targets={markTargets}
        onSettings={onSettings} onConfirm={confirm} onMark={mark}
        onWithheld={invalidate} busy={busy || appending || Boolean(pending || pendingMark)} />
    </> : <>
      <p>All repertoires together, through move 10. Game evidence covers the last 30 days.</p>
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
      {!!view?.summary?.length && <section aria-label="Combined repertoire coverage">
        <h3>Combined coverage</h3>
        {view.summary_withheld ? <p>Coverage totals are hidden during Study.</p> : view.summary.map(side => <div key={side.color}>
          <h4>{side.color === "white" ? "White" : "Black"}</h4>
          {side.maia ? <p>Maia · Covered {pct(side.maia.covered)} · Open gaps {pct(side.maia.open)} ·
            Outside repertoire {pct(side.maia.outside)} · Ended {pct(side.maia.ended)} · Unresolved {pct(side.maia.unresolved)}</p>
            : <p>Maia forecast unavailable</p>}
          {side.games ? <p>{side.games.total} games · Covered {side.games.covered} · Open gaps {side.games.open} ·
            Outside repertoire {side.games.outside} · Ended {side.games.ended} · Played a different reply {side.games.deviated} ·
            Unresolved {side.games.unresolved}</p> : <p>Game evidence unavailable</p>}
        </div>)}
      </section>}
      {view?.status === "ready" && !view.total && <p>No gaps in the available evidence.</p>}
      <ol>{view?.gaps?.map((row, index) => {
        if (row.withheld) return <li key={index}>Hidden during Study</li>;
        if (!visibleRow(view, index)) return null;
        const line = position(row.route).history().join(" ") || "Starting position";
        return <li key={row.color + row.position}><button type="button" onClick={() => open(view, index)}>{line}</button>
          <div>{row.color === "white" ? "White" : "Black"} · Maia {pct(row.maia)} ·
            Games {row.encounters ?? "Unavailable"}{row.reached_anchor != null ? " of " + row.reached_anchor : ""}
            {row.provisional ? " · Provisional" : ""}</div>
        </li>;
      })}</ol>
      {view?.gaps?.length < view?.total && <button type="button" disabled={appending} onClick={() => more()}>Show more gaps</button>}
    </>}
  </>;
}

function AddressedBoard({ dataset, active, owner, target, targets, onSettings, onConfirm, onMark, onWithheld, busy }) {
  const [result, setResult] = useState(null);
  const book = target?.base ?? targets[0]?.base;
  useEffect(() => visibleRead(async signal => {
    setResult(null);
    try {
      const query = new URLSearchParams({ dataset, generation: active.snapshot.generation, ordinal: active.index });
      const page = await readViewWithRetry(endpoint + "/gap?" + query, signal);
      if (signal.aborted) return;
      if (page.status === "withheld" || page.disclosure_basis !== active.snapshot.disclosure_basis) onWithheld();
      else if (page.position !== active.row.position || page.color !== active.row.color) setResult({ error: "The selected position changed." });
      else setResult(page);
    } catch (error) {
      if (!signal.aborted) setResult({ error: error.message });
    }
  }, undefined, { refreshOnReturn: true }), [dataset, active]);
  if (result?.error) return <p role="alert">{result.error}</p>;
  if (result?.status !== "ready") return <p role="status">Opening the gap…</p>;
  return <PriorityAnalysis route={result.route} color={result.color} dataset={dataset}
    book={book} owner={owner} targets={targets} busy={busy} onSettings={onSettings} onConfirm={onConfirm}
    onMark={onMark} onWithheld={onWithheld} />;
}

function PriorityAnalysis({ route, color, dataset, book, owner, targets, busy, onSettings, onConfirm, onMark, onWithheld }) {
  const [ply, seek] = useState(route.moves.length);
  const [enabled, setEnabled] = useState(analysisSources);
  const [choice, choose] = useState(null);
  const chosen = choice?.ply === ply ? choice.move : null;
  const select = move => choose({ ply, move });

  const history = useMemo(() => position(route).history({ verbose: true }), [route]);
  const game = useMemo(() => position(route, ply), [route, ply]);
  const analysis = useWorkspaceAnalysis({ game, route: { fen: route.fen, moves: route.moves.slice(0, ply) },
    book: book ? { id: book, color } : null, dataset, enabled, allRepertoires: true, allRatedMoves: true });
  const withheld = analysis.data.sources.similar.value.kind === "withheld";
  useEffect(() => { if (withheld) onWithheld(); }, [withheld]);
  const atGap = ply === route.moves.length;
  const recommendation = recommendGapMove(analysis.data, color);
  const selected = atGap ? chosen ?? recommendation.move : null;
  const forMark = atGap ? selected : chosen ?? history[ply]?.lan;
  const san = analysis.data.legal.get(forMark)?.san;
  if (withheld) return null;
  return <div className="split">
    <WorkspaceBoard identity={game.fen()} game={game} orientation={color} history={history}
      threatScope={JSON.stringify([dataset, book, route.fen, route.moves])}
      ply={ply} seek={seek} onMove={select} enabled={enabled} analysis={analysis}>
      <LichessAnalysis route={route} color={color} opening />
    </WorkspaceBoard>
    <div>
      <p role="status">{atGap ? chosen ? "Reply selected." : reasons[recommendation.kind] : "Return to the gap to choose a reply."}</p>
      <button type="button" disabled={!owner || !selected || busy} onClick={() => onConfirm(route, selected)}>
        {selected ? "Confirm " + (analysis.data.legal.get(selected)?.san ?? selected) + " and next" : "Confirm and next"}
      </button>
      <OutsideMove key={JSON.stringify([ply, forMark, owner])}
        targets={targets} owner={owner} san={san} disabled={busy}
        onMark={target => onMark({ fen: route.fen, moves: route.moves.slice(0, ply) }, forMark, target)} />
      <WorkspaceTools game={game} analysis={analysis} enabled={enabled} setEnabled={setEnabled}
        dataset={dataset} book={book ? { id: book, color } : null} onMove={select}
        onSettings={onSettings} comparison={false} selectedMove={selected} gapMode />
    </div>
  </div>;
}
