import React, { useCallback, useEffect, useRef, useState } from "react";
import { commandAttempt, readViewWithRetry, visibleRead } from "./api.js";
import { decodePuzzle, deliverPuzzleCommand, PuzzleBoard, iteratePuzzleRecovery } from "./puzzle_play.jsx";
import { nextPuzzleCommand, reserveGamePuzzleStart } from "./puzzle-journal.js";

const scope = "game-puzzles";
const base = "tactics/game-puzzles";
const archiveURL = base + "/archive";
const filters = [["all", "All"], ["found", "Found"], ["missed", "Missed"]];
const pieces = {
  pawn: "Pawn", knight: "Knight", bishop: "Bishop", rook: "Rook", queen: "Queen", king: "King",
};
const phases = {
  idle: "Archive scan has not started",
  previous: "Archive was scanned with an earlier detector",
  scanning: "Scanning your game archive…",
  qualifying: "Verifying tactics from your games…",
  pausing: "Pausing after the current game…",
  paused: "Archive qualification paused",
  complete: "Archive qualification complete",
  failed: "Archive qualification needs a retry",
};

function decodePage(value, dataset) {
  if (value?.dataset !== dataset || !Array.isArray(value.rows) || value.rows.length > 25 ||
      !Array.isArray(value.motifs) || value.motifs.length > 32 || value.motifs.some(motif => typeof motif !== "string") ||
      !(value.next === null || typeof value.next === "string") || value.rows.some(row =>
        typeof row.puzzle !== "string" || typeof row.revision !== "string" ||
        typeof row.game !== "string" || !Number.isSafeInteger(row.ply) || row.ply < 0 ||
        typeof row.found !== "boolean" || typeof row.motif !== "string" ||
        !Object.hasOwn(pieces, row.first_piece) || typeof row.played_day !== "string")) {
    throw new Error("Could not read the game puzzle list.");
  }
  return value;
}

export function GamePuzzleCollection(props) {
  const [dataset, setDataset] = useState(null);
  const [issue, setIssue] = useState(null);
  const [reload, setReload] = useState(0);
  const refreshDataset = useCallback(() => {
    setDataset(null);
    setIssue(null);
    setReload(value => value + 1);
  }, []);
  useEffect(() => visibleRead(async signal => {
    try {
      const context = await readViewWithRetry("context", signal);
      if (typeof context?.dataset !== "string" || !context.dataset) throw new Error("Could not identify the Tempo dataset.");
      if (!signal.aborted) setDataset(context.dataset);
    } catch (error) {
      if (!signal.aborted) setIssue(error.message);
    }
  }), [reload]);
  if (issue) return <p role="alert">{issue} <button onClick={refreshDataset}>Retry</button></p>;
  if (!dataset) return <p role="status">Loading game puzzles…</p>;
  return <Collection key={dataset} {...props} dataset={dataset} onDatasetChanged={refreshDataset} />;
}

function ArchiveStatus({ dataset, onDatasetChanged }) {
  const [status, setStatus] = useState(null);
  const [issue, setIssue] = useState(null);
  const [pending, setPending] = useState(null);
  const [accepted, setAccepted] = useState(null);
  const [refresh, setRefresh] = useState(0);
  const inFlight = useRef(false);
  useEffect(() => visibleRead(async signal => {
    try {
      const reply = await readViewWithRetry(archiveURL + "?" + new URLSearchParams({ dataset }), signal);
      if (!Object.hasOwn(phases, reply?.phase) || !Number.isSafeInteger(reply.revision)) throw new Error("Invalid archive status.");
      if (!signal.aborted) setStatus(current => current?.revision > reply.revision ? current : reply);
    } catch (error) {
      if (signal.aborted) return;
      if (error.code === "stale_dataset") onDatasetChanged();
      else setStatus(null);
    }
  }, 5000), [dataset, onDatasetChanged, refresh]);

  async function control(intent) {
    if (inFlight.current) return;
    inFlight.current = true;
    setPending(intent);
    setIssue(null);
    try {
      const reply = await commandAttempt(archiveURL, intent);
      if (reply?.revision !== intent.revision + 1 || typeof reply.paused !== "boolean" ||
          (!intent.retry_recent && reply.paused !== intent.paused)) {
        throw new Error("Could not confirm the archive command.");
      }
      setAccepted({ revision: reply.revision, retryRecent: intent.retry_recent, paused: reply.paused });
      setPending(null);
      setRefresh(value => value + 1);
    } catch (error) {
      if (error.code === "stale_dataset") onDatasetChanged();
      else if (error.code === "answer_conflict") {
        setPending(null);
        setIssue("Archive status changed. Try again after it refreshes.");
        setRefresh(value => value + 1);
      } else setIssue(error.message);
    } finally {
      inFlight.current = false;
    }
  }

  async function scanArchive() {
    if (inFlight.current) return;
    inFlight.current = true;
    setPending({ scan: true });
    setIssue(null);
    try {
      const receipt = await commandAttempt("games/jobs", { provider: "archive", operation: "scan" });
      if (!Number.isSafeInteger(receipt?.id) || receipt.id <= 0) throw new Error("Could not confirm the archive scan.");
      setRefresh(value => value + 1);
    } catch (error) {
      setIssue(error.message);
    } finally {
      inFlight.current = false;
      setPending(null);
    }
  }

  const current = status && status.revision >= (accepted?.revision ?? 0) ? status : null;
  const active = current?.phase === "scanning" || current?.phase === "qualifying";
  const paused = ["paused", "pausing"].includes(current?.phase);
  const action = active ? "Pause archive qualification" :
    paused ? "Resume archive qualification" :
    current?.phase === "failed" ? "Retry archive qualification" : null;
  const confirmation = accepted?.retryRecent ? "Recent game qualification retry accepted" :
    accepted?.paused ? "Archive pause accepted" : "Archive resume accepted";
  return <div className="controls">
    {!current && accepted && <span role="status">{confirmation}</span>}
    <span role="status">{current ? phases[current.phase] : "Archive status unavailable"}</span>
    {action && current?.retained_controls !== false && !pending && <button onClick={() => control({ dataset, revision: current.revision, paused: active })}>{action}</button>}
    {current?.retained_controls === false && !active && !pending &&
      <button onClick={scanArchive}>Scan archive</button>}
    {current?.recent_failed && !pending && <button onClick={() => control({
      dataset, revision: current.revision, retry_recent: true, paused,
    })}>Retry recent game qualification</button>}
    {pending && !issue && <span role="status">Confirming archive command…</span>}
    {issue && <span role="alert">{issue} {pending && <button onClick={() => control(pending)}>Retry</button>}</span>}
  </div>;
}

function GameStudyFeedback({ result }) {
  switch (result?.game_study) {
    case "scheduled": {
      const due = new Date(result.due_day + "T12:00:00");
      const label = Number.isNaN(due.getTime()) ? null :
        new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric" }).format(due);
      return <p role="status">{label ? "Scheduled for " + label : "Scheduled in Study"}</p>;
    }
    case "review_queued":
      return <p role="status">Queued for Study review</p>;
    case "already_counted":
      return <p role="status">Today’s Study grade already counted</p>;
    case "unavailable":
      return <p role="status">Study scheduling is unavailable for this puzzle</p>;
    default:
      return null;
  }
}

function themeOf(entry) {
  return entry.motif.trim() || "Unclassified";
}

function Collection({ dataset, sounds, openGame, overlayOpen, onDatasetChanged, startAt, onJumpSettled }) {
  const [filter, setFilter] = useState("all");
  const [theme, setTheme] = useState("");
  const [piece, setPiece] = useState("");
  const [from, setFrom] = useState("");
  const [through, setThrough] = useState("");
  const [blind, setBlind] = useState(true);
  const [pages, setPages] = useState([null]);
  const [snapshot, setSnapshot] = useState(null);
  const [listRetry, setListRetry] = useState(0);
  const [play, setPlay] = useState(null);
  const [startState, setStartState] = useState(null);
  const [moveRecovery, setMoveRecovery] = useState(0);
  const [startRecovery, setStartRecovery] = useState(0);
  const [startRecoveryIssue, setStartRecoveryIssue] = useState(null);
  const startCursor = useRef(null);
  const startFailure = useRef(null);
  const activeStarts = useRef(new Map());
  const selection = useRef(0);
  const [moveIssue, setMoveIssue] = useState(null);
  const moveCursor = useRef(null);
  const moveFailure = useRef(null);
  const running = useRef(false);
  const requested = useRef(startAt);
  requested.current = startAt;
  const [nextEntry, setNextEntry] = useState(false);
  const invalidRange = from && through && from > through;
  const params = new URLSearchParams({ dataset });
  if (filter !== "all") params.set("filter", filter);
  if (theme) params.set("motif", theme);
  if (piece) params.set("piece", piece);
  if (from) params.set("from", from);
  if (through) params.set("through", through);
  if (pages.at(-1)) params.set("after", pages.at(-1));
  const viewIdentity = params.toString();
  const visible = snapshot?.identity === viewIdentity ? snapshot : null;
  const storageKey = "tempo.game-puzzle-play." + dataset;

  function resetPage() {
    setNextEntry(false);
    setPages([null]);
  }

  function remember(view, entry) {
    try { sessionStorage.setItem(storageKey, JSON.stringify({ play: view.play, entry })); } catch { /* Journal remains authoritative. */ }
    setPlay({ view, entry });
  }

  function leave() {
    try { sessionStorage.removeItem(storageKey); } catch { /* Storage may be unavailable. */ }
    selection.current++;
    setPlay(null);
    moveCursor.current = null;
    moveFailure.current = null;
    setMoveIssue(null);
    setMoveRecovery(value => value + 1);
  }

  useEffect(() => {
    if (play || invalidRange) return;
    return visibleRead(async signal => {
      try {
        const page = decodePage(await readViewWithRetry(base + "?" + viewIdentity, signal), dataset);
        if (!signal.aborted) setSnapshot({ identity: viewIdentity, page });
      } catch (error) {
        if (signal.aborted) return;
        if (error.code === "stale_dataset") onDatasetChanged();
        else setSnapshot(prior => prior?.identity === viewIdentity && prior?.page
          ? { ...prior, error: error.message } : { identity: viewIdentity, error: error.message });
      }
    }, pages.length === 1 ? 5000 : undefined);
  }, [viewIdentity, listRetry, Boolean(play), Boolean(invalidRange)]);

  async function loadPlay(id, entry, signal, restoreSelection) {
    const addressed = { dataset, play: id };
    const read = async () => decodePuzzle(await readViewWithRetry("tactics/plays/" + id, signal), scope, addressed);
    let view = await read();
    const item = await nextPuzzleCommand(scope, undefined, dataset, { play: id });
    signal?.throwIfAborted();
    if (restoreSelection !== undefined && (selection.current !== restoreSelection || requested.current)) return;
    if (item) {
      await deliverPuzzleCommand(scope, item.command);
      view = await read();
    }
    if (!signal?.aborted && view.puzzle === entry.puzzle &&
        (restoreSelection === undefined || selection.current === restoreSelection && !requested.current)) remember(view, entry);
  }

  function startWork(command, signal, reserve = false) {
    const { dataset, puzzle, revision, practice } = command.intent;
    const target = JSON.stringify([dataset, puzzle, revision, practice]);
    let requests = activeStarts.current.get(target);
    if (!requests) { requests = new Map(); activeStarts.current.set(target, requests); }
    // An explicit selection may join an in-flight request for this target.
    // Background recovery, however, must settle each distinct saved request.
    const existing = reserve ? requests.values().next().value : requests.get(command.intent.request);
    if (existing) return existing.result;
    let accept, reject;
    const result = new Promise((resolve, fail) => { accept = resolve; reject = fail; });
    const flight = { result };
    requests.set(command.intent.request, flight);
    flight.done = Promise.resolve().then(async () => {
      const saved = reserve ? await reserveGamePuzzleStart(command) : command;
      const already = requests.get(saved.intent.request);
      if (already && already !== flight) {
        already.result.then(accept, reject);
        await already.done;
        return;
      }
      requests.set(saved.intent.request, flight);
      signal?.throwIfAborted();
      // Present a known accepted receipt immediately; keep the physical
      // delivery registered until addressed journal cleanup has finished.
      const view = await deliverPuzzleCommand(scope, saved, accept);
      accept(view);
    }).catch(reject).finally(() => {
      for (const [request, pending] of requests) if (pending === flight) requests.delete(request);
      if (!requests.size && activeStarts.current.get(target) === requests) activeStarts.current.delete(target);
    });
    return result;
  }

  async function start(entry, prior, jump) {
    if (running.current) return;
    running.current = true;
    const current = ++selection.current;
    const command = prior ?? {
      kind: "start", entry, intent: { dataset, puzzle: entry.puzzle, revision: entry.revision,
        practice: true, request: crypto.randomUUID() },
    };
    setStartState({ pending: true });
    try {
      let view;
      try { view = await startWork(command, undefined, true); }
      catch (error) {
        // A hidden background sweep may have reserved this exact command but
        // canceled before sending it. The explicit selection can deliver it.
        if (error.name !== "AbortError") throw error;
        view = await startWork(command, undefined, true);
      }
      if (selection.current !== current) return;
      if (jump && requested.current !== jump) { setStartState(null); return; }
      if (!view) {
        setStartState({ issue: "This puzzle changed. Choose it again from the refreshed list." });
        setListRetry(value => value + 1);
      } else {
        remember(view, entry);
        setStartState(null);
      }
    } catch (error) {
      if (selection.current !== current) return;
      if (jump && requested.current !== jump) { setStartState(null); return; }
      if (error.code === "stale_dataset") onDatasetChanged();
      else setStartState({ issue: error.message, command, entry });
    } finally {
      running.current = false;
    }
  }

  // Move receipts are independent of opening another puzzle. Keep the
  // indexed cursor across bounded pages, including when receipt cleanup fails.
  useEffect(() => visibleRead(async signal => {
    try {
      const first = [scope, dataset, "move"];
      const page = { first, last: [...first, []], after: moveCursor.current };
      const iterator = iteratePuzzleRecovery(scope, { dataset, page, signal });
      let decision, complete;
      for (;;) {
        const step = await iterator.next(decision);
        if (signal.aborted) return;
        decision = undefined;
        if (step.done) { complete = step.value; break; }
        if (step.value.kind === "progress") moveCursor.current = step.value.key;
        else if (step.value.kind === "candidate") decision = "deliver";
        else if (step.value.kind === "failure") moveFailure.current ??= step.value.error;
        else if (step.value.kind === "deliver") {
          try { await deliverPuzzleCommand(scope, step.value.command); decision = true; }
          catch (error) {
            if (error.code === "stale_dataset") throw error;
            moveFailure.current ??= error;
            decision = false;
          }
        }
      }
      if (signal.aborted) return;
      setMoveIssue(moveFailure.current?.message ?? null);
      if (!complete) setMoveRecovery(value => value + 1);
    } catch (error) {
      if (signal.aborted) return;
      if (error.code === "stale_dataset") onDatasetChanged();
      else setMoveIssue(error.message);
    }
  }), [dataset, moveRecovery]);

  // Retained Starts have their own bounded sweep. They settle their original
  // request identities without claiming the foreground selection.
  useEffect(() => visibleRead(async signal => {
    const initialSelection = selection.current;
    let presented = false;
    try {
      const first = [scope, dataset, "start"];
      const page = { first, last: [...first, []], after: startCursor.current };
      const iterator = iteratePuzzleRecovery(scope, { dataset, page, signal });
      let decision, complete;
      for (;;) {
        const step = await iterator.next(decision);
        if (signal.aborted) return;
        decision = undefined;
        if (step.done) { complete = step.value; break; }
        if (step.value.kind === "progress") startCursor.current = step.value.key;
        else if (step.value.kind === "candidate") decision = "deliver";
        else if (step.value.kind === "failure") startFailure.current ??= step.value.error;
        else if (step.value.kind === "deliver") {
          try {
            const view = await startWork(step.value.command, signal);
            decision = true;
            if (view && !signal.aborted && !presented && selection.current === initialSelection && !requested.current) {
              presented = true;
              remember(view, step.value.command.entry);
            }
          } catch (error) {
            if (signal.aborted) return;
            if (error.code === "stale_dataset") throw error;
            startFailure.current ??= error;
            decision = false;
          }
        }
      }
      if (signal.aborted) return;
      setStartRecoveryIssue(startFailure.current?.message ?? null);
      if (!complete) setStartRecovery(value => value + 1);
    } catch (error) {
      if (signal.aborted) return;
      if (error.code === "stale_dataset") onDatasetChanged();
      else setStartRecoveryIssue(error.message);
    }
  }), [dataset, startRecovery]);

  // The optional retained view cannot replace a newer explicit selection.
  useEffect(() => visibleRead(async signal => {
    const current = selection.current;
    try {
      if (requested.current?.dataset === dataset) return;
      const saved = JSON.parse(sessionStorage.getItem(storageKey));
      if (saved?.play > 0 && typeof saved.entry?.puzzle === "string") await loadPlay(saved.play, saved.entry, signal, current);
    } catch (error) {
      if (signal.aborted || selection.current !== current || requested.current) return;
      if (error.code === "stale_dataset") onDatasetChanged();
      else setStartRecoveryIssue(error.message);
    }
  }), [dataset]);

  useEffect(() => () => { selection.current++; }, []);

  useEffect(() => {
    if (!nextEntry || !visible?.page) return;
    setNextEntry(false);
    if (visible.page.rows.length) void start(visible.page.rows[0]);
  }, [nextEntry, visible]);

  const openedAddress = useRef(null);
  useEffect(() => {
    if (!startAt || startAt.dataset !== dataset || running.current || openedAddress.current === startAt) return;
    if (play && play.entry.game === startAt.game && play.entry.ply === startAt.ply &&
        play.entry.puzzle === startAt.puzzle && play.entry.revision === startAt.revision) {
      openedAddress.current = startAt;
      onJumpSettled?.(startAt);
      return;
    }
    openedAddress.current = startAt;
    void start(startAt, undefined, startAt).finally(() => onJumpSettled?.(startAt));
  }, [startAt, dataset, play, startState]);

  const rows = visible?.page?.rows ?? [];
  const motifs = snapshot?.page?.motifs ?? [];
  const themeOptions = theme && !motifs.includes(theme) ? [...motifs, theme] : motifs;

  if (play) {
    const { view, entry } = play;
    const index = rows.findIndex(item => item.game === entry.game && item.ply === entry.ply);
    const following = index >= 0 && rows[index + 1];
    const nextPage = index >= 0 && visible?.page?.next;
    return <PuzzleBoard key={view.play} view={view} scope={scope} sounds={sounds} allowDemonstration
      onView={next => remember(next, entry)} onRefresh={() => loadPlay(view.play, entry)}
      holdContinuation={overlayOpen} heading={<>
        <button onClick={leave}>Back to game puzzles</button>
        <h2>Game puzzle</h2>
      </>}
      continuation={<>
        <GameStudyFeedback result={view.result} />
        <p>{entry.motif} · {entry.found ? "Found in game" : "Missed in game"}</p>
        <button onClick={() => openGame(entry.game, entry.ply, dataset)}>View source game</button>
        {(following || nextPage) && <button disabled={startState?.pending || Boolean(startState?.command)} onClick={() => {
          if (following) void start(following);
          else {
            leave();
            setPages(prior => [...prior, nextPage]);
            setNextEntry(true);
          }
        }}>Next puzzle</button>}
        {startState?.issue && <span role="alert">{startState.issue} {startState.command &&
          <button onClick={() => start(startState.entry, startState.command)}>Retry</button>}</span>}
      </>} />;
  }

  return <section aria-label="Game puzzle collection">
    <h2>Practice from your games</h2>
    <p>Found and missed refer to your original move. Solve a puzzle to advance its Study schedule. Miss or reveal it to queue a review.</p>
    <div className="controls" role="group" aria-label="Filter game puzzles">
      <strong>In game</strong>
      {filters.map(([value, label]) => <button key={value} aria-pressed={filter === value} onClick={() => {
        if (filter === value) return;
        setFilter(value);
        resetPage();
      }} className={filter === value ? "primary" : ""}>{label}</button>)}
      <button onClick={() => {
        if (!blind && (theme || piece)) {
          setTheme("");
          setPiece("");
          resetPage();
        }
        setBlind(!blind);
      }}>{blind ? "Show themes and pieces" : "Hide themes and pieces"}</button>
    </div>
    <div className="controls game-puzzle-filters" role="group" aria-label="Game puzzle metadata">
      {!blind && <>
        <label>Theme <select value={theme} onChange={event => { setTheme(event.target.value); resetPage(); }}>
          <option value="">All themes</option>
          {themeOptions.map(value => <option key={value} value={value}>{value}</option>)}
        </select></label>
        <label>First-move piece <select value={piece} onChange={event => { setPiece(event.target.value); resetPage(); }}>
          <option value="">All pieces</option>
          {Object.entries(pieces).map(([value, label]) => <option key={value} value={value}>{label}</option>)}
        </select></label>
      </>}
      <label>Game date from <input type="date" value={from} onChange={event => {
        setFrom(event.target.value); resetPage();
      }} /></label>
      <label>Through <input type="date" value={through} onChange={event => {
        setThrough(event.target.value); resetPage();
      }} /></label>
      {(filter !== "all" || theme || piece || from || through) && <button onClick={() => {
        setFilter("all");
        setTheme("");
        setPiece("");
        setFrom("");
        setThrough("");
        resetPage();
      }}>Clear filters</button>}
    </div>
    {invalidRange && <p role="alert">The end date must be on or after the start date.</p>}
    {startState?.pending && <p role="status">Opening puzzle…</p>}
    {startState?.issue && <p role="alert">{startState.issue} {startState.command &&
      <button onClick={() => start(startState.entry, startState.command)}>Retry</button>}
      {startState.recover && <button onClick={onDatasetChanged}>Retry recovery</button>}
    </p>}
    {startRecoveryIssue && <p role="alert">{startRecoveryIssue} <button onClick={() => {
      startCursor.current = null;
      startFailure.current = null;
      setStartRecoveryIssue(null);
      setStartRecovery(value => value + 1);
    }}>Retry saved starts</button></p>}
    {moveIssue && <p role="alert">{moveIssue} <button onClick={() => {
      moveCursor.current = null;
      moveFailure.current = null;
      setMoveIssue(null);
      setMoveRecovery(value => value + 1);
    }}>Retry saved moves</button></p>}
    {!visible && !invalidRange && <p role="status">Loading game puzzles…</p>}
    {visible?.error && <p role="alert">{visible.error} <button onClick={() => setListRetry(value => value + 1)}>Retry</button></p>}
    {visible?.page && <>
      {visible.page.rows.length === 0 && <p>No playable game puzzles match this filter yet.</p>}
      <ul className="game-puzzle-list">
        {rows.map(entry => <li key={`${entry.game}:${entry.ply}`}>
          <button className="puzzle-row" disabled={startState?.pending} onClick={() => start(entry)}>
            <strong>{blind ? "Game puzzle" : themeOf(entry) + " · " + pieces[entry.first_piece]}</strong>
            <span className={entry.found ? "found" : "missed"}>{entry.found ? "Found" : "Missed"}</span>
            <span>Move {Math.floor(entry.ply / 2) + 1}</span>
            <span>{entry.played_day || "Undated game"}</span>
            <strong>Practice →</strong>
          </button>
        </li>)}
      </ul>
      {(pages.length > 1 || visible.page.next) && <div className="controls">
        <button disabled={pages.length === 1} onClick={() => {
          setNextEntry(false);
          setPages(prior => prior.slice(0, -1));
        }}>Previous page</button>
        <span>Page {pages.length}</span>
        <button disabled={!visible.page.next} onClick={() => {
          setNextEntry(false);
          setPages(prior => [...prior, visible.page.next]);
        }}>Next page</button>
      </div>}
    </>}
    <ArchiveStatus dataset={dataset} onDatasetChanged={onDatasetChanged} />
  </section>;
}
