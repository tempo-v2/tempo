import React, { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { AUTHORING_ATTEMPT_MS, commandAttempt, disposableAttempt, readViewWithRetry, visibleRead } from "./api.js";
import { Gaps } from "./gaps.jsx";
import { claimCommand, journalChanged, settleCommand, storageFor, stored } from "./gap_journal.js";
import { play, position } from "./board.jsx";
import { LichessAnalysis } from "./lichess_analysis.jsx";
import { analysisSources } from "./opening_analysis.jsx";
import { WorkspaceBoard, WorkspaceTools, useWorkspaceAnalysis } from "./opening_workspace.jsx";
import { recommendGapMove } from "./gap_recommendation.js";

const endpoint = "coverage/priority";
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
  const scoped = mode === "scoped" || mode === null && Boolean(start);
  useEffect(() => {
    if (scoped) return;
    return visibleRead(async signal => {
      setContext(null);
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
        onDurableDenial={onDurableDenial} />
      : <p role={context?.error ? "alert" : "status"}>{context?.error ?? "Reading Tempo profile…"}</p>}
  </section>;
}

function PriorityGaps({ dataset, onSettings, onDurableDenial }) {
  const [view, setView] = useState(null);
  const [active, setActive] = useState(null);
  const [owner, setOwner] = useState("");
  const [closed, setClosed] = useState(null);
  const [error, setError] = useState("");
  const [refresh, setRefresh] = useState(0);
  const [busy, setBusy] = useState(false);
  const [appending, setAppending] = useState(false);
  const storage = storageFor(dataset) + ".priority";
  const [pending, setPending] = useState(() => stored(storage + ".save"));
  const latest = useRef(null);
  const mounted = useRef(false);
  const preview = useRef(null);
  const append = useRef(null);
  const initialPage = useRef(null);
  const authorization = useRef(0);
  useEffect(() => {
    const sync = () => setPending(stored(storage + ".save"));
    mounted.current = true;
    window.addEventListener("storage", sync);
    window.addEventListener(journalChanged, sync);
    return () => {
      mounted.current = false;
      preview.current?.abort();
      append.current?.abort();
      window.removeEventListener("storage", sync);
      window.removeEventListener(journalChanged, sync);
    };
  }, [storage]);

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

  useEffect(() => {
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
  }, [dataset, refresh]);

  function openOwners(snapshot, row, settled = closed) {
    const saved = settled?.generation === snapshot.generation ? settled.rows[row.position] : undefined;
    return row.owners?.filter(entry => !saved?.includes(entry.repertoire)) ?? [];
  }

  function open(snapshot, index, settled = closed) {
    if (document.hidden || latest.current?.disclosure_basis !== snapshot.disclosure_basis) return;
    const row = snapshot.gaps[index];
    const options = openOwners(snapshot, row, settled);
    if (!options.length) return;
    preview.current?.abort();
    setError("");
    setActive({ snapshot, index, row });
    setOwner(options.length === 1 ? options[0].repertoire : "");
  }
  function next(current, direction = 1, settled = closed) {
    if (document.hidden || append.current) return;
    for (let index = current.index + direction; index >= 0 && index < current.snapshot.gaps.length; index += direction) {
      if (openOwners(current.snapshot, current.snapshot.gaps[index], settled).length) {
        open(current.snapshot, index, settled);
        return;
      }
    }
    if (direction > 0 && current.snapshot.gaps.length < current.snapshot.total &&
        latest.current?.generation === current.snapshot.generation) {
      const first = current.snapshot.gaps.length;
      const currentView = latest.current;
      if (currentView.gaps.length > first) {
        return next({ ...current, snapshot: currentView }, direction, settled);
      }
      const revision = authorization.current;
      void more(currentView).then(page => {
        if (revision !== authorization.current || document.hidden) return;
        if (page) next({ ...current, snapshot: page, index: first - 1 }, direction, settled);
        else returnToList();
      });
      return;
    }
    returnToList();
  }

  async function more(snapshot = view) {
    if (!snapshot?.gaps || append.current || document.hidden) return null;
    const request = new AbortController();
    append.current = request;
    // A requested continuation takes precedence over the periodic first page.
    initialPage.current?.abort();
    setAppending(true);
    try {
      const query = new URLSearchParams({ dataset, generation: snapshot.generation, offset: snapshot.gaps.length });
      const page = await readViewWithRetry(endpoint + "?" + query, request.signal);
      const current = latest.current;
      if (request.signal.aborted || current?.generation !== snapshot.generation) return;
      if (page.dataset !== dataset || page.generation !== current.generation ||
          page.disclosure_basis !== current.disclosure_basis) {
        invalidate();
        return;
      }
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

  async function save(command, current, revision) {
    if (!await claimCommand(storage, "save", command)) return;
    let receipt;
    try {
      receipt = await commandAttempt("coverage/save", command, AUTHORING_ATTEMPT_MS);
    } catch (error) {
      if (error.code === "opening_answer_withheld" &&
          JSON.stringify(stored(storage + ".save")) === JSON.stringify(command)) {
        onDurableDenial?.current?.(dataset, { kind: "priority", report: command.draft.report }, error.message);
      }
      if (["stale_gap", "opening_reply_conflict"].includes(error.code)) {
        await settleCommand(storage, "save", command);
        if (mounted.current && revision === authorization.current && current) next(current);
      }
      throw error;
    }
    if (receipt?.command !== command.command || !Array.isArray(receipt.lines) ||
        !receipt.lines.length || !receipt.lines.every(line => typeof line === "string" && line.length)) {
      throw new Error("Save acknowledgement was incomplete. Retry the same save.");
    }
    const accepted = await settleCommand(storage, "save", command, { report: command.draft.report });
    if (!accepted || !mounted.current) return;
    if (current) {
      const key = current.row.position;
      const generation = current.snapshot.generation;
      const rows = closed?.generation === generation ? closed.rows : {};
      const settled = { generation, rows: { ...rows, [key]: [...(rows[key] ?? []), command.draft.priority_repertoire] } };
      setClosed(settled);
      if (revision === authorization.current && !document.hidden &&
          latest.current?.disclosure_basis === current.snapshot.disclosure_basis) next(current, 1, settled);
    }
    setRefresh(value => value + 1);
  }

  async function saveAction(getCommand, current) {
    if (busy || document.hidden) return;
    const revision = authorization.current;
    setBusy(true);
    setError("");
    try {
      const command = await getCommand();
      if (command && mounted.current && revision === authorization.current) await save(command, current, revision);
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
    if (!current || !owner || pending) return;
    void saveAction(async () => {
      const board = position(route);
      play(board, move);
      const draft = { report: current.snapshot.generation, gap: current.index, pgn: board.pgn(), priority_repertoire: owner };
      const request = new AbortController();
      preview.current = request;
      try {
        const result = await disposableAttempt("coverage/preview", draft, request.signal, AUTHORING_ATTEMPT_MS);
        if (request.signal.aborted) return null;
        if (!result?.command || result.batched || result.new_replies !== 1 || result.conflicts?.length) {
          throw new Error("This position changed. Choose another gap or refresh the list.");
        }
        return { dataset, draft, command: result.command };
      } finally {
        if (preview.current === request) preview.current = null;
      }
    }, current);
  }

  const names = new Map(view?.summary?.map(scope => [scope.repertoire, scope.name]));
  return <>
    <h2>Priority gaps</h2>
    {error && <p role="alert">{error}</p>}
    {pending && <button type="button" disabled={busy} onClick={() => saveAction(() => pending,
      active?.snapshot.generation === pending.draft.report && active.index === pending.draft.gap ? active : null)}>
      Retry same save
    </button>}
    {active ? <>
      <nav aria-label="Gap navigation" className="opening-browser-actions">
        <button type="button" disabled={busy || appending} onClick={returnToList}>Back to list</button>
        <button type="button" disabled={busy || appending || active.index === 0} onClick={() => next(active, -1)}>Previous gap</button>
        <button type="button" disabled={busy || appending} onClick={() => next(active)}>Skip</button>
      </nav>
      <p>Gap {active.index + 1} of {active.snapshot.total}</p>
      <label>Save to repertoire <select value={owner} disabled={busy || appending || Boolean(pending)}
        onChange={event => setOwner(event.target.value)}>
        {!owner && <option value="">Choose repertoire</option>}
        {openOwners(active.snapshot, active.row).map(item => <option key={item.repertoire} value={item.repertoire}>
          {names.get(item.repertoire) ?? item.repertoire}</option>)}
      </select></label>
      <AddressedBoard key={JSON.stringify([active.snapshot.generation, active.index, owner])}
        dataset={dataset} active={active} owner={owner} onSettings={onSettings} onConfirm={confirm}
        onWithheld={invalidate} onStale={() => next(active)} busy={busy || appending || Boolean(pending)} />
    </> : <>
      <p>Through move 10 · Games from the last 30 days</p>
      <button type="button" disabled={view?.refreshing || view?.status === "preparing"} onClick={() => setRefresh(n => n + 1)}>
        Refresh priorities
      </button>
      {(!view || view.status === "preparing" || view.refreshing) && <p role="status">Preparing coverage and game evidence…</p>}
      {view?.stale && <p role="status">Showing the last prepared priorities.</p>}
      {view?.status === "unavailable" && <p role="status">Priorities are not ready. Refresh to try again.</p>}
      {!!view?.summary?.length && <details open>
        <summary>Repertoire coverage</summary>
        <ul>{view.summary.map((scope, index) => <li key={index}>
          {scope.name} · {scope.color} · {scope.maia ? <>
            Covered {pct(scope.maia.authored)} · Open {pct(scope.maia.open)} ·
            Ended {pct(scope.maia.ended)} · Unresolved {pct(scope.maia.unresolved)}
          </> : "Maia forecast unavailable"} · Games reaching this scope {scope.games ?? "Unavailable"}
        </li>)}</ul>
      </details>}
      {view?.status === "ready" && !view.total && <p>No gaps in the available evidence.</p>}
      <ol>{view?.gaps?.map((row, index) => {
        const owners = openOwners(view, row);
        if (row.withheld) return <li key={index}>Hidden during Study</li>;
        if (!owners.length) return null;
        const line = position(owners[0].lead_in).history().join(" ") || "Starting position";
        const rankingName = row.owners.length > 1 && names.get(row.ranking_repertoire);
        return <li key={row.position}><button type="button" onClick={() => open(view, index)}>{line}</button>
          <div>{owners.map(item => names.get(item.repertoire) ?? item.repertoire).join(", ")}
            {rankingName ? " · Ranked using " + rankingName : ""} ·
            Maia {pct(row.maia)} · Games {row.encounters ?? "Unavailable"}{row.reached_anchor != null ? " of " + row.reached_anchor : ""}
            {row.provisional ? " · Provisional" : ""}</div>
        </li>;
      })}</ol>
      {view?.gaps?.length < view?.total && <button type="button" disabled={appending} onClick={() => more()}>Show more gaps</button>}
    </>}
  </>;
}

function AddressedBoard({ dataset, active, owner, onSettings, onConfirm, onWithheld, onStale, busy }) {
  const [result, setResult] = useState(null);
  const book = owner || active.row.owners[0].repertoire;
  useEffect(() => visibleRead(async signal => {
    setResult(null);
    try {
      const query = new URLSearchParams({ dataset, generation: active.snapshot.generation, ordinal: active.index, repertoire: book });
      const page = await readViewWithRetry(endpoint + "/gap?" + query, signal);
      if (signal.aborted) return;
      if (page.status === "withheld" || page.disclosure_basis !== active.snapshot.disclosure_basis) onWithheld();
      else if (page.position !== active.row.position || page.repertoire !== book) setResult({ error: "The selected position changed." });
      else setResult(page);
    } catch (error) {
      if (signal.aborted) return;
      if (error.code === "stale_gap") onStale();
      else setResult({ error: error.message });
    }
  }, undefined, { refreshOnReturn: true }), [dataset, active, book]);
  if (result?.error) return <p role="alert">{result.error}</p>;
  if (result?.status !== "ready") return <p role="status">Opening the gap…</p>;
  return <PriorityAnalysis route={result.route} color={result.color} dataset={dataset}
    book={book} owned={Boolean(owner)} busy={busy} onSettings={onSettings} onConfirm={onConfirm} onWithheld={onWithheld} />;
}

function PriorityAnalysis({ route, color, dataset, book, owned, busy, onSettings, onConfirm, onWithheld }) {
  const [ply, seek] = useState(route.moves.length);
  const [enabled, setEnabled] = useState(analysisSources);
  const [chosen, choose] = useState(null);
  const history = useMemo(() => position(route).history({ verbose: true }), [route]);
  const game = useMemo(() => position(route, ply), [route, ply]);
  const analysis = useWorkspaceAnalysis({ game, route: { fen: route.fen, moves: route.moves.slice(0, ply) },
    book: { id: book, color }, dataset, enabled, allRepertoires: true, allRatedMoves: true });
  const withheld = analysis.data.sources.similar.value.kind === "withheld";
  useEffect(() => { if (withheld) onWithheld(); }, [withheld]);
  const atGap = ply === route.moves.length;
  const recommendation = recommendGapMove(analysis.data, color);
  const selected = atGap ? chosen ?? recommendation.move : null;
  if (withheld) return null;
  return <div className="split">
    <WorkspaceBoard identity={game.fen()} game={game} orientation={color} history={history}
      ply={ply} seek={seek} onMove={atGap ? choose : undefined} enabled={enabled} analysis={analysis}>
      <LichessAnalysis route={route} color={color} opening />
    </WorkspaceBoard>
    <div>
      <p role="status">{atGap ? chosen ? "Reply selected." : reasons[recommendation.kind] : "Return to the gap to choose a reply."}</p>
      <button type="button" disabled={!owned || !selected || busy} onClick={() => onConfirm(route, selected)}>
        {selected ? "Confirm " + (analysis.data.legal.get(selected)?.san ?? selected) + " and next" : "Confirm and next"}
      </button>
      <WorkspaceTools game={game} analysis={analysis} enabled={enabled} setEnabled={setEnabled}
        dataset={dataset} book={{ id: book, color }} onMove={atGap ? choose : () => {}}
        onSettings={onSettings} comparison={false} selectedMove={selected} gapMode />
    </div>
  </div>;
}
