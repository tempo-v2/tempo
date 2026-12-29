import React, { useCallback, useEffect, useRef, useState } from "react";
import { Chess } from "chess.js";
import { AnalysisBoard } from "./board.jsx";
import { readWorkspaceView, readView, visibleRead, visibleOpeningReport } from "./api.js";
import { repertoireKey, useRepertoirePages } from "./repertoire_pages.js";
import { TempoDataTable } from "./tempo_data_table.jsx";

const path = "openings/patterns";
const pageSize = 20;
const kinds = {
  miss: "Missed repertoire move",
  gap: "Uncovered opponent reply",
  extension: "Reached the end of a line",
};

function patternQuery(scope, days, provider, extra) {
  const query = new URLSearchParams({ ...scope, days, ...extra });
  if (provider) query.set("provider", provider);
  return path + "?" + query;
}

function SourceStatus({ name, status, noun }) {
  if (!status || status.state === "preparing") return <li>{name} · Preparing</li>;
  if (status.state === "unavailable") return <li>{name} · Temporarily unavailable</li>;
  return <li>{name} · {status.evaluated} {noun} evaluated</li>;
}

function exampleIdentity(example) {
  return JSON.stringify([example.source, example.reference]);
}

function Examples({ row, scope, days, provider, book, onReplay, onDraft, onDatasetChanged }) {
  const [view, setView] = useState(null);
  const [offset, setOffset] = useState(0);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [shown, setShown] = useState(null);
  const [retry, setRetry] = useState(0);
  const action = useRef(null);
  useEffect(() => {
    const cancel = () => {
      action.current?.abort();
      action.current = null;
    };
    const onVisibility = () => {
      if (document.hidden && action.current) {
        cancel();
        setBusy(false);
      }
    };
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      cancel();
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, []);

  useEffect(() => visibleOpeningReport(async signal => {
    try {
      const reply = await readWorkspaceView(patternQuery(scope, days, provider, { pattern: row.id, offset }), signal,
        { key: "openings/patterns/examples" });
      if (signal.aborted) return;
      if (reply.dataset !== scope.dataset) {
        onDatasetChanged(scope.dataset);
        return;
      }
      setView(reply);
      setError("");
    } catch (failure) {
      if (signal.aborted) return;
      if (failure.code === "stale_dataset") onDatasetChanged(scope.dataset);
      else {
        setView(null);
        setError(failure.message);
      }
    }
  }, 2500, () => setView(null)).stop, [scope, days, provider, row.id, offset, retry, onDatasetChanged]);

  async function draft(example) {
    if (document.hidden) return;
    action.current?.abort();
    const controller = new AbortController();
    action.current = controller;
    setBusy(true);
    setError("");
    try {
      const game = await readView("games/archive/" + encodeURIComponent(example.reference) + "?"
        + new URLSearchParams({ dataset: scope.dataset }), controller.signal);
      if (controller.signal.aborted || document.hidden) return;
      if (game.dataset !== scope.dataset) {
        onDatasetChanged(scope.dataset);
        return;
      }
      if (!Array.isArray(game.route?.moves) || !Number.isInteger(example.ply) || example.ply > game.route.moves.length) {
        throw new Error("This game position is unavailable.");
      }
      onDraft({ dataset: scope.dataset, fen: game.route.fen, moves: game.route.moves.slice(0, example.ply),
        start_at: example.ply, color: book.color, destination: book,
        ...(row.kind === "gap" ? { source: "game", uncoveredReply: example.played } : {}) });
    } catch (failure) {
      if (!controller.signal.aborted && !document.hidden) {
        if (failure.code === "game_dataset_changed") onDatasetChanged(scope.dataset);
        else setError(failure.message);
      }
    } finally {
      if (action.current === controller) {
        action.current = null;
        setBusy(false);
      }
    }
  }

  if (!view && !error) return <p role="status">Loading examples…</p>;
  const example = view?.examples.find(item => exampleIdentity(item) === shown) ?? view?.examples[0];
  return <div className="pattern-examples">
    {error && <p role="alert">{error} <button onClick={() => setRetry(n => n + 1)}>Retry</button></p>}
    {view?.moves.length > 0 && <TempoDataTable label="Pattern move counts" rows={view.moves}
      rowKey={move => move.played} maxRows={32} columnOrder={["move", "games", "study"]}
      columns={{
        move: { label: "Move played", rowHeader: true, render: move => move.played },
        games: { label: "Games", render: move => view.games_state === "ready" ? move.games : "—" },
        study: { label: "Study", render: move => row.kind === "miss" && view.study_state === "ready" ? move.study : "—" },
      }} />}
    {example?.fen && <div className="pattern-board" aria-label="Example position">
      <AnalysisBoard game={new Chess(example.fen)} orientation={book.color} identity={row.id} />
    </div>}
    {view?.examples.length > 0 && <TempoDataTable label="Examples" rows={view.examples}
      rowKey={exampleIdentity} maxRows={pageSize} columnOrder={["source", "day", "move", "actions"]}
      columns={{
        source: { label: "Source", rowHeader: true, render: example =>
          example.source === "games" ? "Game vs. " + (example.label || "opponent") : "Study answer" },
        day: { label: "Date", render: example => example.day },
        move: { label: "Move", render: example => example.played },
        actions: { label: "Actions", render: example => <div className="controls">
          {example.fen && <button onClick={() => setShown(exampleIdentity(example))}>Show position</button>}
          {example.source === "games" && <button onClick={() => onReplay(example.reference, example.ply, scope.dataset)}>Replay game</button>}
          {example.source === "games" && row.kind !== "miss" && <button className="primary" disabled={busy} onClick={() => void draft(example)}>
            {row.kind === "gap" ? "Add line" : "Extend line"}
          </button>}
        </div> },
      }} />}
    <div className="controls">
      {offset > 0 && <button onClick={() => { setView(null); setOffset(offset - pageSize); }}>Previous examples</button>}
      {view?.more && <button onClick={() => { setView(null); setOffset(offset + pageSize); }}>More examples</button>}
    </div>
  </div>;
}

function PatternRows({ book, scope, days, provider, onReplay, onDraft, onDatasetChanged }) {
  const [view, setView] = useState(null);
  const [offset, setOffset] = useState(0);
  const [expanded, setExpanded] = useState(null);
  const [error, setError] = useState("");
  const [retry, setRetry] = useState(0);
  const [busy, setBusy] = useState(true);

  useEffect(() => {
    let requestedBasis;
    return visibleOpeningReport(async signal => {
      try {
        const reply = await readWorkspaceView(patternQuery(scope, days, provider, { offset }), signal, { key: path });
        if (signal.aborted) return;
        if (reply.dataset !== scope.dataset) {
          onDatasetChanged(scope.dataset);
          return;
        }
        setView(reply);
        setError("");
        setBusy(false);
        const sources = [reply.games, reply.study];
        if (requestedBasis !== reply.basis || sources.some(source => source.state === "preparing")) {
          try {
            // The worker hint shares cancellation, but its physical completion
            // belongs to its own slot and cannot delay the next disclosure poll.
            const preparation = AbortSignal.any([signal]);
            await readWorkspaceView(path, preparation, { key: "openings/patterns/prepare", data: scope });
            requestedBasis = reply.basis;
          } catch (failure) {
            if (signal.aborted) return;
            if (["stale_dataset", "opening_answer_withheld"].includes(failure.code)) throw failure;
            // Preparation cannot revoke a successful read.
            setError(failure.message);
          }
        }
      } catch (failure) {
        if (signal.aborted) return;
        if (failure.code === "stale_dataset") onDatasetChanged(scope.dataset);
        else {
          setView(null);
          setError(failure.message);
          setBusy(false);
        }
      }
    }, 2500, () => setView(null)).stop;
  }, [scope, days, provider, offset, retry, onDatasetChanged]);

  return <>
    <ul className="pattern-source-status" aria-label="Evidence evaluated">
      <SourceStatus name="Games" status={view?.games} noun="games" />
      <SourceStatus name="Study" status={view?.study} noun="graded plays" />
    </ul>
    {!error && [view?.games, view?.study].some(source => source?.state === "unavailable") &&
      <button onClick={() => setRetry(n => n + 1)}>Retry preparation</button>}
    {error && <p role="alert">{error} <button onClick={() => setRetry(n => n + 1)}>Retry</button></p>}
    {view && [view.games, view.study].some(source => source.state === "preparing") &&
      <p role="status">Results appear here as each source finishes.</p>}
    {view?.rows.length === 0 && view.games.state === "ready" && view.study.state === "ready" &&
      <p>No opening patterns in this selection.</p>}
    {view?.rows.length > 0 && <TempoDataTable label="Opening pattern results" rows={view.rows}
      rowKey={row => row.id} maxRows={pageSize} columnOrder={["pattern", "games", "study", "lastSeen"]}
      columns={{
        pattern: { label: "Pattern", rowHeader: true, render: row =>
          <button type="button" aria-expanded={expanded === row.id}
            onClick={() => setExpanded(expanded === row.id ? null : row.id)}>
            <strong>{kinds[row.kind]}</strong>
            {" · "}{row.expected || (row.move_count > 1 ? row.move_count + " different moves" : row.example_move)}
          </button> },
        games: { label: "Games", render: row => view.games.state === "ready" ? row.games : "—" },
        study: { label: "Study", render: row => row.kind === "miss" && view.study.state === "ready" ? row.study : "—" },
        lastSeen: { label: "Last seen", render: row => row.last_seen },
      }}
      renderRowDetail={row => expanded === row.id ? <Examples key={row.id + view.basis}
        {...{ row, scope, days, provider, book, onReplay, onDraft, onDatasetChanged }} /> : null} />}
    <div className="controls">
      {offset > 0 && <button disabled={busy} onClick={() => { setBusy(true); setExpanded(null); setView(null); setOffset(offset - pageSize); }}>Previous patterns</button>}
      {view?.more && <button disabled={busy} onClick={() => { setBusy(true); setExpanded(null); setView(null); setOffset(offset + pageSize); }}>More patterns</button>}
    </div>
  </>;
}

function PatternsForDataset({ dataset, onCreate, filters, setFilters, onReplay, onDraft, onDatasetChanged }) {
  const { color, days, provider } = filters;
  const [retry, setRetry] = useState(0);
  const [bookKey, setBookKey] = useState("");
  const books = useRepertoirePages(retry, Boolean(dataset), color || undefined, dataset);
  const stale = books.error?.code === "stale_dataset";
  const matchesColor = stale ? [] : books.rows.filter(book => !color || book.color === color);
  const book = matchesColor.find(item => repertoireKey(item) === bookKey) ?? matchesColor[0];
  useEffect(() => {
    if (stale) onDatasetChanged(dataset);
  }, [stale, dataset, onDatasetChanged]);

  const bookId = book?.id;
  const bookColor = book?.color;
  const scope = React.useMemo(() => dataset && bookId && { dataset, repertoire: bookId, color: bookColor },
    [dataset, bookId, bookColor]);
  return <>
    <div className="pattern-filters">
      <label>Period <select value={days} onChange={event => setFilters({ ...filters, days: Number(event.target.value) })}>
        {[7, 30, 90].map(value => <option key={value} value={value}>Last {value} days</option>)}
      </select></label>
      <label>Color <select value={color} onChange={event => setFilters({ ...filters, color: event.target.value })}>
        <option value="">Either color</option><option value="white">White</option><option value="black">Black</option>
      </select></label>
      <label>Repertoire <select disabled={!book} value={book ? repertoireKey(book) : ""} onChange={event => setBookKey(event.target.value)}>
        {!book && <option value="">{books.loaded ? "No repertoire" : "Loading repertoires…"}</option>}
        {matchesColor.map(item => <option key={repertoireKey(item)} value={repertoireKey(item)}>{item.example_line} · {item.color}</option>)}
      </select></label>
      <label>Game source <select value={provider} onChange={event => setFilters({ ...filters, provider: event.target.value })}>
        <option value="">All game sources</option><option value="chesscom">Chess.com</option><option value="lichess">Lichess</option>
        <option value="pgn">PGN imports</option>
      </select></label>
    </div>
    {books.more && !stale && <button disabled={books.busy} onClick={() => books.load(true)}>More repertoires</button>}
    {books.error && !stale && <p role="alert">{books.error.message}
      {" "}<button onClick={() => setRetry(n => n + 1)}>Retry</button></p>}
    {books.loaded && !book && !stale && <p>{color ? "No saved repertoire for this color. Choose another color." : "No saved openings yet."} {onCreate && <button onClick={() => onCreate(color || undefined)}>Create a line</button>}</p>}
    {scope && !stale && <PatternRows key={JSON.stringify([scope, days, provider])}
      {...{ book, scope, days, provider, onReplay, onDraft, onDatasetChanged }} />}
  </>;
}

export function OpeningPatterns({ onReplay, onDraft, onCreate, onGames }) {
  const [context, setContext] = useState({ dataset: null, rejected: null, reload: 0, error: "" });
  const [filters, setFilters] = useState({ color: "", days: 30, provider: "" });
  const onDatasetChanged = useCallback(dataset => {
    setContext(current => current.dataset === dataset
      ? { dataset: null, rejected: dataset, reload: current.reload + 1, error: "" }
      : current);
  }, []);
  useEffect(() => visibleRead(async signal => {
    try {
      const { dataset } = await readView("context", signal);
      if (signal.aborted) return;
      if (typeof dataset !== "string" || !dataset) throw new Error("Opening Patterns could not identify the active dataset.");
      setContext(current => dataset === current.rejected
        ? { ...current, error: "Opening Patterns could not confirm the active dataset." }
        : { ...current, dataset, rejected: null, error: "" });
    } catch (failure) {
      if (!signal.aborted) setContext(current => ({ ...current, error: failure.message }));
    }
  }, undefined, { refreshOnReturn: true }), [context.reload]);

  return <section className="opening-patterns">
    <h1>Opening Patterns</h1>
    {onGames && <button onClick={onGames}>Game archive</button>}
    {context.error && <p role="alert">{context.error}{" "}<button onClick={() => {
      setContext(current => ({ ...current, rejected: null, reload: current.reload + 1 }));
    }}>Retry</button></p>}
    <PatternsForDataset onCreate={onCreate} key={context.dataset} dataset={context.dataset}
      {...{ filters, setFilters, onReplay, onDraft, onDatasetChanged }} />
  </section>;
}
