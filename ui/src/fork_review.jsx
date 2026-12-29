import { tacticalReport, useTacticalReport } from "./tactical_report.js";
import React, { useMemo, useState } from "react";
import { readWorkspaceViewWithRetry } from "./api.js";
import { TempoDataTable } from "./tempo_data_table.jsx";

const pieces = ["Knight", "Bishop", "Rook", "Queen", "Pawn", "King"];
const sites = { lichess: "Lichess", chesscom: "Chess.com", unknown: "Unknown" };
const sources = { pgn: "PGN upload", ...sites };
const clocks = ["Bullet", "Blitz", "Rapid", "Classical", "Unknown"];
const bands = Array.from({ length: 20 }, (_, index) => [index * 200, `${index * 200}–${index * 200 + 199}`]);
const options = (labels) => labels.map(label => [label.toLowerCase(), label]);

export function forkLabel(piece) {
  return `${pieces.find(label => label.toLowerCase() === piece) ?? "Direct"} fork`;
}

function matchesFork(row, selection) {
  return selection !== null && row.id === selection.id && row.ply === selection.ply &&
    row.movement === selection.movement;
}

const dateKey = row => row.played_on?.replaceAll(".", "-") ?? "";

export function ForkReview({ dataset, selected, retained, open, onFilter, onDatasetChanged }) {
  const [filters, setFilters] = useState({});
  const [page, setPage] = useState(0);
  const [sortBy, setSortBy] = useState(null);
  const query = new URLSearchParams({ dataset, ...filters, page }).toString();
  const pageReport = useMemo(() => {
    let debounce = true;
    return tacticalReport(query, async signal => {
      if (debounce) {
        await new Promise(resolve => {
          const timer = setTimeout(resolve, 100);
          signal.addEventListener("abort", () => { clearTimeout(timer); resolve(); }, { once: true });
        });
        signal.throwIfAborted();
        debounce = false;
      }
      return readWorkspaceViewWithRetry("games/forks?" + query, signal, "games/forks");
    });
  }, [query]);
  const report = retained?.query === query ? retained : pageReport;
  const visible = useTacticalReport(report, onDatasetChanged);

  function update(key, value) {
    onFilter();
    setPage(0);
    setFilters(prior => {
      const next = { ...prior };
      if (value) next[key] = value;
      else delete next[key];
      return next;
    });
  }
  function select(label, key, entries) {
    return <label>{label}<select value={filters[key] ?? ""} onChange={e => update(key, e.target.value)}>
      <option value="">Any</option>
      {entries.map(([value, name]) => <option key={value} value={value}>{name}</option>)}
    </select></label>;
  }
  const data = visible?.data;
  return <section aria-label="Forks from imported games">
    <div className="fork-filters">
      {select("Forking piece", "piece", options(pieces))}
      {select("Import source", "source", Object.entries(sources))}
      {select("Website", "website", Object.entries(sites))}
      {select("Your rating band", "rating", [...bands, [4000, "Unknown"]])}
      {select("Time control", "time", options(clocks))}
    </div>
    {Object.keys(filters).length > 0 && <button onClick={() => {
      onFilter(); setFilters({}); setPage(0);
    }}>Clear filters</button>}
    {visible?.error && <p role="alert">{visible.error} <button onClick={report.retry}>Retry</button></p>}
    {!visible && <p role="status">Loading forks…</p>}
    {data && <>
      <p role="status">{data.moves} fork {data.moves === 1 ? "move" : "moves"} · {data.games} {data.games === 1 ? "game" : "games"}</p>
      {!data.rows.length && <p>No forks match these filters.</p>}
      {data.rows.length > 0 && <TempoDataTable label="Fork results" rows={data.rows}
        rowKey={row => `${row.id}:${row.ply}:${row.movement}`}
        columnOrder={["fork", "played", "rating", "source", "clock"]}
        maxRows={25} sortBy={sortBy} onSortChange={setSortBy}
        columns={{
          fork: { label: "Fork", compare: (a, b) => forkLabel(a.piece).localeCompare(forkLabel(b.piece)) ||
            a.ply - b.ply || a.movement.localeCompare(b.movement),
            render: row => <button type="button" aria-pressed={matchesFork(row, selected)}
              onClick={() => open({ id: row.id, ply: row.ply, forkMove: row.movement, dataset, report })}>
              {forkLabel(row.piece)} · {row.white} vs {row.black}{" "}
              <small>Ply {row.ply + 1} · {row.movement}</small>
            </button> },
          played: { label: "Played on", compare: (a, b) => dateKey(a).localeCompare(dateKey(b)),
            render: row => row.played_on || "Unknown" },
          rating: { label: "Rating", compare: (a, b) => (a.learner_rating ?? 0) - (b.learner_rating ?? 0),
            render: row => row.learner_rating ?? "Unknown" },
          source: { label: "Source", render: row => [sites[row.website], sources[row.source]].filter(Boolean).join(" · ") },
          clock: { label: "Time control", render: row => row.time_control || "Unknown" },
        }} />}
      {(page > 0 || data.next !== null) && <div className="controls">
        <button disabled={page === 0} onClick={() => setPage(page - 1)}>Previous page</button>
        <span>Page {page + 1}</span>
        <button disabled={data.next === null} onClick={() => setPage(data.next)}>Next page</button>
      </div>}
    </>}
  </section>;
}
