import React, { useEffect, useMemo, useState } from "react";
import { readViewWithRetry, visibleRead } from "./api.js";
import { TempoDataTable } from "./tempo_data_table.jsx";
import { count, decodeTrends, outcomes, previousDay, summarize } from "./tactical_trends.js";

const pct = value => value == null ? "—" : value.toFixed(1) + "%";
const number = n => n.toLocaleString();
const move = value => typeof value === "string" && /^[a-h][1-8][a-h][1-8][qrbn]?$/.test(value);
const ranges = [[30, "30 days"], [90, "90 days"], [365, "Year"], ["all", "All history"]];

function Opportunities({ dataset, revision, start, end, motif, selected, open, close, refresh, onDatasetChanged }) {
  const [outcome, filter] = useState("");
  const [pages, setPages] = useState([null]);
  const [result, setResult] = useState(null);
  const cursor = pages.at(-1);
  const query = new URLSearchParams({ dataset, revision, start, end, ...(motif && { motif }),
    ...(outcome && { outcome }), ...(cursor && { cursor }) }).toString();
  useEffect(() => visibleRead(async signal => {
    try {
      const data = await readViewWithRetry("games/tactical-opportunities?" + query, signal);
      if (data?.dataset !== dataset || data.revision !== revision || !Array.isArray(data.items) ||
          data.items.length > 25 || !(data.next === null || (typeof data.next === "string" && data.next)) ||
          !data.items.every(row => row.day >= start && row.day <= end && typeof row.game === "string" &&
            typeof row.white === "string" && typeof row.black === "string" && typeof row.motif === "string" &&
            (!motif || row.motif === motif) && (!outcome || row.outcome === outcome) && Object.hasOwn(outcomes, row.outcome) &&
            count(row.ply) && row.ply < 1024 && move(row.played) && (row.solution === "" || move(row.solution)))) {
        throw new Error("The tactical opportunities reply was incomplete.");
      }
      if (!signal.aborted) setResult({ query, data });
    } catch (error) {
      if (signal.aborted) return;
      if (error.code === "game_dataset_changed") onDatasetChanged();
      else setResult({ query, error: error.status === 409 ? "Analysis has changed. Reload to see the latest results." : error.message });
    }
  }, undefined, { refreshOnReturn: true }), [query]);
  const visible = result?.query === query ? result : null;
  const data = visible?.data;
  return <section className="trend-results" aria-label="Tactical opportunities">
    <div className="page-heading"><h3>{motif || "All motifs"} · {start} – {end}</h3>
      <button onClick={close}>Close list</button></div>
    <div role="group" aria-label="Tactical outcome" className="controls view-switch">
      {Object.entries({ "": "All outcomes", ...outcomes }).map(([value, label]) =>
        <button key={value} aria-pressed={outcome === value} onClick={() => {
          filter(value); setPages([null]);
        }}>{label}</button>)}
    </div>
    {!visible && <p role="status">Loading opportunities…</p>}
    {visible?.error && <p role="alert">{visible.error} <button onClick={refresh}>Reload trends</button></p>}
    {data?.items.length === 0 && <p>No verified opportunities match these filters.</p>}
    {data?.items.map(row => <button className="trend-game" key={row.game + ":" + row.ply}
      aria-pressed={selected?.id === row.game && selected.ply === row.ply}
      onClick={() => open({ id: row.game, dataset, ply: row.ply, played: row.played, motif: row.motif,
        trendOutcome: outcomes[row.outcome], movement: row.solution, continuation: row.solution ? [row.solution] : [] })}>
      <span>{row.day} · {row.white} vs {row.black} · Ply {row.ply + 1}</span>
      <strong>{row.motif} · {outcomes[row.outcome]}</strong>
    </button>)}
    {pages.length > 1 && <button onClick={() => setPages(pages.slice(0, -1))}>Previous page</button>}
    {data?.next && <button onClick={() => setPages([...pages, data.next])}>Next page</button>}
  </section>;
}

// One disconnected stroke per run of dates with a defined accuracy.
function curve(points) {
  let previous = false;
  let path = "";
  for (let i = 0; i < points.length; i++) {
    const { accuracy } = points[i];
    if (accuracy != null) {
      const x = points.length === 1 ? 500 : i * 1000 / (points.length - 1);
      path += (previous ? "L" : "M") + x.toFixed(2) + "," + (100 - accuracy).toFixed(2);
      if (!previous) path += "h0.01";
    }
    previous = accuracy != null;
  }
  return path;
}

function Chart({ series, width, index, choose }) {
  const { points, motif } = series;
  const point = points[index];
  const fraction = points.length === 1 ? 0.5 : index / (points.length - 1);
  const path = useMemo(() => curve(points), [points]);
  const stripe = useMemo(() => {
    let d = "";
    for (let i = 0; i < points.length;) {
      if (!points[i].partial) { i++; continue; }
      const first = i;
      while (i < points.length && points[i].partial) i++;
      const x = n => n === 0 ? 0 : n === points.length ? 1000 : (n - .5) * 1000 / (points.length - 1);
      d += "M" + x(first) + ",0H" + x(i) + "V100H" + x(first) + "Z";
    }
    return d;
  }, [points]);
  return <div className="trend-chart">
    <div className="page-heading">
      <h3>{motif || "All motifs"} · Rolling {width}-day accuracy</h3>
      {stripe && <span className="trend-key">Shaded dates have partial coverage</span>}
    </div>
    <div className="trend-plot">
      {[0, 50, 100].map(value => <span key={value} style={{ top: 100 - value + "%" }}>{value}%</span>)}
      <svg viewBox="0 0 1000 100" preserveAspectRatio="none" aria-hidden="true"
        onClick={event => {
          const rect = event.currentTarget.getBoundingClientRect();
          const x = Math.max(0, Math.min(1, (event.clientX - rect.left) / rect.width));
          choose(Math.round(x * (points.length - 1)));
        }}>
        <path d={stripe} fill="var(--warning)" opacity=".15" />
        <path d="M0,0H1000M0,50H1000M0,100H1000" stroke="var(--border)" vectorEffect="non-scaling-stroke" />
        <path d={path} className="trend-line" vectorEffect="non-scaling-stroke" />
        <line x1={fraction * 1000} x2={fraction * 1000} y1="0" y2="100" stroke="currentColor" vectorEffect="non-scaling-stroke" strokeDasharray="4 4" />
      </svg>
      {point.accuracy != null && <i style={{ left: (fraction * 100) + "%", top: (100 - point.accuracy) + "%" }} />}
    </div>
    <input type="range" aria-label="Rolling window ending on" aria-valuetext={point.end}
      min="0" max={points.length - 1} value={index} disabled={points.length === 1}
      onInput={event => choose(Number(event.currentTarget.value))} />
    <div className="trend-axis"><span>{points[0].end}</span><span>{points.at(-1).end}</span></div>
    <div aria-live="polite"><strong>{pct(point.accuracy)}</strong> · {point.start} – {point.end}
      {point.partial && " · Partial coverage"}<br />
      {number(point.found)} found · {number(point.missed)} missed · {number(point.equivalent)} equivalent
      {point.accuracy == null && " · No scored opportunities"}
    </div>
  </div>;
}

function Breakdown({ rows, width, motif, select }) {
  return <>
    <h3>By motif</h3>
    <p>Counts and accuracy cover the selected period. Change compares the latest {width} days with the preceding {width} days in percentage points.</p>
    <TempoDataTable label="Accuracy by motif" rows={rows} rowKey={row => row.motif} maxRows={33}
      columnOrder={["motif", "found", "missed", "equivalent", "accuracy", "trend", "change"]}
      columns={{
        motif: { label: "Motif", rowHeader: true, render: row =>
          <button aria-pressed={motif === row.motif} onClick={() => select(row.motif)}>{row.motif || "All motifs"}</button> },
        found: { label: "Found", render: row => number(row.period.found) },
        missed: { label: "Missed", render: row => number(row.period.missed) },
        equivalent: { label: "Equivalent", render: row => number(row.period.equivalent) },
        accuracy: { label: "Accuracy", render: row => pct(row.period.accuracy) },
        trend: { label: "Trend", render: row => <svg className="trend-mini" aria-hidden="true"
          viewBox="0 0 1000 100" preserveAspectRatio="none">
          <path className="trend-line" d={curve(row.points)} vectorEffect="non-scaling-stroke" />
        </svg> },
        change: { label: "Change", render: row => row.delta == null ? "—" :
          (row.delta > 0 ? "+" : "") + row.delta.toFixed(1) + " pp" + (row.partialComparison ? " (partial)" : "") },
      }} />
  </>;
}

function Dashboard({ data, refresh, width, setWidth, filter, setFilter, ...replay }) {
  const [day, setDay] = useState(null);
  const [list, inspect] = useState(null);
  const rows = useMemo(() => summarize(data, width), [data, width]);
  const series = rows.find(row => row.motif === filter) || rows[0];
  const { period, motif, points } = series;
  const index = day && day < data.end ? Math.max(0, points.findIndex(row => row.end === day)) : points.length - 1;
  const point = points[index];
  const show = value => inspect({ start: value.start, end: value.end, motif, revision: data.revision });
  const select = value => { setFilter(value); inspect(null); };
  return <>
    <div className="page-heading"><h3>{motif || "All motifs"} · {data.start} – {data.end}</h3>
      {motif && <button onClick={() => select("")}>Clear motif</button>}</div>
    {!period.games && <p>No dated games in this period.</p>}
    {filter && !motif && <p>{filter} has no recent history. Showing all motifs. <button onClick={() => select("")}>Clear motif</button></p>}
    <dl className="trend-summary">
      {Object.entries({ Accuracy: pct(period.accuracy), Opportunities: number(period.opportunities),
        Found: number(period.found), Missed: number(period.missed), Equivalent: number(period.equivalent) })
        .map(([name, value]) => <div key={name}><dt>{name}</dt><dd>{value}</dd></div>)}
    </dl>
    <p>{number(period.complete)} of {number(period.games)} games fully analyzed
      {data.pending > 0 && <strong> · Partial coverage · {number(data.pending)} incomplete</strong>}
      {data.undated > 0 && <> · {number(data.undated)} undated games excluded</>}</p>
    <details><summary>How accuracy is calculated</summary>
      <p>Found ÷ (found + missed). Equivalent alternatives count as opportunities and are excluded from accuracy.
        Only the first chance in a run of the same motif on consecutive turns counts. All forks form one family, as do short mates.
        Results use the original game date. Partial periods may change as more games are analyzed.</p></details>
    <div className="controls view-switch" role="group" aria-label="Rolling window">
      <select aria-label="Motif" value={motif} onChange={event => select(event.target.value)}>
        {rows.map(row => <option key={row.motif} value={row.motif}>{row.motif || "All motifs"}</option>)}
      </select>
      {[7, 30, 90].map(size => <button key={size} aria-pressed={width === size}
        onClick={() => { setWidth(size); inspect(null); }}>{size}d</button>)}
    </div>
    <Chart series={series} width={width} index={index} choose={i => { setDay(points[i].end); inspect(null); }} />
    <div className="controls">
      <button disabled={!point.opportunities} onClick={() => show(point)}>View this {width}-day window</button>
      <button disabled={!period.opportunities} onClick={() => show(data)}>View period opportunities</button>
    </div>
    {list && (list.revision !== data.revision ? <p role="status">Analysis has changed.{" "}
      <button onClick={() => show(list)}>Update list</button></p>
      : <Opportunities key={JSON.stringify(list)} {...list} {...replay} refresh={refresh} close={() => inspect(null)} />)}
    <Breakdown rows={rows} width={width} motif={motif} select={select} />
  </>;
}

export function TacticalTrends({ dataset, onDatasetChanged, ...replay }) {
  const [range, chooseRange] = useState(90);
  const [width, setWidth] = useState(30);
  const [filter, setFilter] = useState("");
  const [ends, setEnds] = useState([]);
  const [result, setResult] = useState(null);
  const [retry, setRetry] = useState(0);
  const end = ends.at(-1);
  const query = new URLSearchParams({ dataset, range, ...(end && { end }) }).toString();
  const refresh = () => { setResult(null); setRetry(n => n + 1); };
  useEffect(() => visibleRead(async signal => {
    try {
      const data = decodeTrends(await readViewWithRetry("games/tactical-trends?" + query, signal), dataset);
      if (!signal.aborted) setResult(prev => prev?.query === query && prev.data?.revision === data.revision &&
        prev.data.end === data.end && !prev.error ? prev : { query, data });
    } catch (error) {
      if (signal.aborted) return;
      if (error.code === "game_dataset_changed") onDatasetChanged();
      else setResult(prev => ({ query, data: prev?.query === query ? prev.data : null, error: error.message }));
    }
  }, 15000), [query, retry]);
  const visible = result?.query === query ? result : null;
  const data = visible?.data;
  return <section className="tactical-trends" aria-label="Tactical trends">
    <div className="page-heading"><h2>Tactical trends</h2>
      <div role="group" aria-label="Game dates" className="controls view-switch">
        {ranges.map(([value, label]) => <button key={value} aria-pressed={value === range}
          onClick={() => { chooseRange(value); setEnds([]); }}>{label}</button>)}
      </div>
    </div>
    {!visible && <p role="status">Loading tactical trends…</p>}
    {visible?.error && <p role="alert">{data && "Showing the last update. "}{visible.error} <button onClick={refresh}>Retry</button></p>}
    {data && <>
      {range === "all" && (ends.length > 0 || (data.earliest && data.start > data.earliest)) &&
        <p>Showing up to 1,095 days at a time.</p>}
      {range === "all" && data.earliest && data.start > data.earliest &&
        <button onClick={() => setEnds([...ends, previousDay(data.start)])}>Earlier history</button>}
      {ends.length > 0 && <button onClick={() => setEnds(ends.slice(0, -1))}>Later history</button>}
      <Dashboard data={data} refresh={refresh} width={width} setWidth={setWidth} filter={filter} setFilter={setFilter}
        dataset={dataset} onDatasetChanged={onDatasetChanged} {...replay} />
    </>}
  </section>;
}
