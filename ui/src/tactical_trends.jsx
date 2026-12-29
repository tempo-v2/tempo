import { tacticalReport, useTacticalReport } from "./tactical_report.js";
import React, { useEffect, useMemo, useState } from "react";
import { readViewWithRetry, readWorkspaceViewWithRetry, visibleRead } from "./api.js";
import { TempoDataTable } from "./tempo_data_table.jsx";
import { compareMetric, count, dashboardRows, decodeImpact, decodeTrends, outcomes, practiceSet, previousDay, shuffledAddresses } from "./tactical_trends.js";

const pct = value => value == null ? "—" : value.toFixed(1) + "%";
const number = n => n.toLocaleString();
const move = value => typeof value === "string" && /^[a-h][1-8][a-h][1-8][qrbn]?$/.test(value);
const ranges = [[30, "30 days"], [90, "90 days"], [365, "Year"], ["all", "All history"]];

function Opportunities({ dataset, revision, start, end, motif, selected, retained, open, close, refresh, onDatasetChanged }) {
  const [outcome, filter] = useState("");
  const [pages, setPages] = useState([null]);
  const cursor = pages.at(-1);
  const query = new URLSearchParams({ dataset, revision, start, end, ...(motif && { motif }),
    ...(outcome && { outcome }), ...(cursor && { cursor }) }).toString();
  const pageReport = useMemo(() => tacticalReport(query, async signal => {
    const data = await readWorkspaceViewWithRetry("games/tactical-opportunities?" + query, signal, "games/tactical-opportunities");
    if (data?.dataset !== dataset || data.revision !== revision || !Array.isArray(data.items) ||
        data.items.length > 25 || !(data.next === null || (typeof data.next === "string" && data.next)) ||
        !data.items.every(row => row.day >= start && row.day <= end && typeof row.game === "string" &&
          typeof row.white === "string" && typeof row.black === "string" && typeof row.motif === "string" &&
          (!motif || row.motif === motif) && (!outcome || row.outcome === outcome) && Object.hasOwn(outcomes, row.outcome) &&
          count(row.ply) && row.ply < 1024 && move(row.played) && (row.solution === "" || move(row.solution)))) {
      throw new Error("The tactical opportunities reply was incomplete.");
    }
    return { ...data, rows: data.items.map(row => ({
      id: row.game, ply: row.ply, played: row.played, motif: row.motif,
      trendOutcome: outcomes[row.outcome], movement: row.solution, continuation: row.solution ? [row.solution] : [],
    })) };
  }), [query]);
  const report = retained?.query === query ? retained : pageReport;
  const visible = useTacticalReport(report, onDatasetChanged);
  const stale = visible?.failure?.status === 409 && visible.failure.code !== "opening_answer_withheld";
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
    {visible?.error && <p role="alert">{stale ? "Analysis has changed. Reload to see the latest results." : visible.error} <button onClick={refresh}>Reload trends</button></p>}
    {data?.items.length === 0 && <p>No verified opportunities match these filters.</p>}
    {data?.items.map(row => <button className="trend-game" key={row.game + ":" + row.ply}
      aria-pressed={selected?.id === row.game && selected.ply === row.ply}
      onClick={() => open({ id: row.game, dataset, ply: row.ply, report })}>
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

export function TacticalTrends({ dataset, onDatasetChanged, ...replay }) {
  const [range, chooseRange] = useState(90);
  const [impactView, showImpact] = useState(false);
  const [width, setWidth] = useState(0);
  const [filter, setFilter] = useState("");
  const [ends, setEnds] = useState([]);
  const [result, setResult] = useState(null);
  const [retry, setRetry] = useState(0);
  const end = ends.at(-1);
  const query = new URLSearchParams({ dataset, range, ...(end && { end }) }).toString();
  // A retry of the chart read retains the established query basis. A
  // revision conflict explicitly invalidates it, including its impact view.
  const retryChart = () => setRetry(n => n + 1);
  const refresh = () => { setResult(null); retryChart(); };
  useEffect(() => visibleRead(async signal => {
    try {
      const data = decodeTrends(await readViewWithRetry("games/tactical-trends?" + query, signal), dataset);
      if (!signal.aborted) setResult(prev => prev?.query === query && prev.data?.revision === data.revision &&
        prev.data.end === data.end && !prev.error ? prev : { query, data });
    } catch (error) {
      if (signal.aborted) return;
      if (error.code === "game_dataset_changed") {
        setResult(null);
        onDatasetChanged();
      } else {
        const invalid = [401, 403, 409].includes(error.status);
        setResult(prev => ({ query, data: !invalid && prev?.query === query ? prev.data : null, error: error.message }));
      }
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
    {visible?.error && <p role="alert">{data && "Showing the last update. "}{visible.error} <button onClick={retryChart}>Retry</button></p>}
    {data && <>
      {range === "all" && (ends.length > 0 || (data.earliest && data.start > data.earliest)) &&
        <p>Showing up to 1,095 days at a time.</p>}
      {(range === "all" || range === 30) && data.earliest && data.start > data.earliest &&
        <button onClick={() => setEnds([...ends, previousDay(data.start)])}>{range === 30 ? "Previous 30 days" : "Earlier history"}</button>}
      {ends.length > 0 && <button onClick={() => setEnds(ends.slice(0, -1))}>{range === 30 ? "Next 30 days" : "Later history"}</button>}
      <Dashboard key={query} impactView={impactView} showImpact={showImpact} latest={!end} data={data} refresh={refresh} width={width} setWidth={setWidth} filter={filter} setFilter={setFilter}
        dataset={dataset} onDatasetChanged={onDatasetChanged} {...replay} />
    </>}
  </section>;
}

const pp = value => value == null ? "—" : (value > 0 ? "+" : "") + value.toFixed(1) + " pp";
const per100 = (value, games) => !games || value == null ? "—" : (value * 100 / games).toFixed(1);
const attempts = row => row.found + row.missed;
function Sample({ point, showCount = false }) {
  const scored = attempts(point);
  if (!scored) return <small>No scored opportunities</small>;
  if (!showCount) return scored < 10 && <small>Small sample</small>;
  return <small>{number(scored)} scored{scored < 10 && " · Small sample"}</small>;
}
const major = row => row.impact?.scored ? row.impact.major : null;
const direction = gap => gap == null || !gap ? undefined : gap < 0 ? "trend-down" : "trend-up";

function Strokes({ row, widths }) {
  return widths.map(width => <path key={width} className={"trend-line trend-" + width}
    d={curve(row.windows[width].points)} vectorEffect="non-scaling-stroke" />);
}

function Chart({ row, widths, index, choose, show }) {
  const { points } = row.windows[widths.at(-1)];
  const point = points[index];
  const fraction = points.length === 1 ? 0.5 : index / (points.length - 1);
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
      <h3>Rolling accuracy · {point.end}</h3>
      <div className="trend-legend">{widths.map(w =>
        <span key={w} className={"trend-" + w}>{w} days</span>)}
        {stripe && <span className="trend-key">Partial coverage</span>}
      </div>
    </div>
    <div className="trend-plot">
      {[0, 25, 50, 75, 100].map(value => <span key={value} style={{ top: 100 - value + "%" }}>{value}%</span>)}
      <svg viewBox="0 0 1000 100" preserveAspectRatio="none" aria-hidden="true"
        onClick={event => {
          const rect = event.currentTarget.getBoundingClientRect();
          const x = Math.max(0, Math.min(1, (event.clientX - rect.left) / rect.width));
          choose(Math.round(x * (points.length - 1)));
        }}>
        <path d={stripe} fill="var(--warning)" opacity=".10" />
        <path d="M0,0H1000M0,25H1000M0,50H1000M0,75H1000M0,100H1000" stroke="var(--border)" vectorEffect="non-scaling-stroke" />
        <Strokes row={row} widths={widths} />
        <line x1={fraction * 1000} x2={fraction * 1000} y1="0" y2="100" stroke="currentColor" vectorEffect="non-scaling-stroke" strokeDasharray="4 4" />
      </svg>
      {widths.map(w => {
        const { accuracy } = row.windows[w].points[index];
        return accuracy != null && <i key={w} className={"trend-" + w}
          style={{ left: (fraction * 100) + "%", top: (100 - accuracy) + "%" }} />;
      })}
    </div>
    <input type="range" aria-label="Rolling window ending on" aria-valuetext={point.end}
      min="0" max={points.length - 1} value={index} disabled={points.length === 1}
      onInput={event => choose(Number(event.currentTarget.value))} />
    <div className="trend-axis"><span>{points[0].end}</span><span>{points.at(-1).end}</span></div>
    <div className="trend-readout" aria-live="polite">{widths.map(width => {
      const series = row.windows[width];
      const value = series.points[index];
      return <div key={width}>
        <strong className={"trend-" + width}>{width} days · {pct(value.accuracy)}</strong>
        <span>{value.start} – {value.end}{value.partial && " · Partial"}</span>
        <span>{number(value.found)} found · {number(value.missed)} missed · {number(value.equivalent)} equivalent</span>
        <Sample point={value} />
        {index === points.length - 1 && series.delta != null &&
          <span>{pp(series.delta)} vs previous {width} days{series.partialComparison && " (partial)"}
            {attempts(series.previous) < 10 && " · Small sample in previous window"}</span>}
        <button disabled={!value.opportunities} onClick={() => show(value)}>View this {width}-day window</button>
      </div>;
    })}</div>
  </div>;
}

function Breakdown({ rows, widths, motif, select, impactView, active, games }) {
  const [sort, setSort] = useState(impactView
    ? { column: "major", direction: "descending" } : { column: "gap", direction: "ascending" });
  const compare = metric => compareMetric(metric, sort.direction === "descending");
  const score = (label, metric, render) => ({ label, compare: compare(metric), render });
  const impact = impactView ? ["major", "results", "swing", "coverage", "missRate", "frequency"] :
    ["gap", "week", "month", "trend", "frequency", "missed", ...(active ? ["major"] : [])];
  return <TempoDataTable label={impactView ? "Impact by motif" : "Accuracy by motif"}
    rows={rows} rowKey={row => row.motif} maxRows={32} sortBy={sort} onSortChange={setSort}
    columnOrder={["motif", ...impact]} columns={{
      motif: { label: "Motif", rowHeader: true, render: row =>
        <button aria-pressed={motif === row.motif} onClick={() => select(row.motif)}>{row.motif}</button> },
      gap: score("7d − 30d", row => row.gap, row => <strong className={direction(row.gap)}>{pp(row.gap)}</strong>),
      week: score("7 days", row => row.recent.accuracy, row => <>{pct(row.recent.accuracy)}
        <Sample point={row.recent} showCount /></>),
      month: score("30 days", row => row.baseline.accuracy, row => <>{pct(row.baseline.accuracy)}
        <Sample point={row.baseline} showCount /></>),
      trend: { label: "Trend", render: row => <svg className="trend-mini" aria-hidden="true"
        viewBox="0 0 1000 100" preserveAspectRatio="none"><Strokes row={row} widths={widths} /></svg> },
      frequency: score(impactView ? "Chances / 100" : "Chances", row => row.baseline.opportunities,
        row => impactView ? per100(row.baseline.opportunities, games) : number(row.baseline.opportunities)),
      missed: score("Missed", row => row.baseline.missed, row => number(row.baseline.missed)),
      missRate: score("Misses / 100", row => row.baseline.missed, row => per100(row.baseline.missed, games)),
      major: score("Major / 100", major, row => <>{per100(major(row), games)}
        <small>{games == null ? "Unavailable" : major(row) == null ? "No scores" : number(row.impact.major) + (row.impact.major === 1 ? " game" : " games")}</small></>),
      results: { label: "W–D–L", render: row => major(row) ? <>{row.impact.wins}–{row.impact.draws}–{row.impact.losses}
        {row.impact.unknown > 0 && <small>{row.impact.unknown} unknown</small>}</> : "—" },
      swing: score("Avg. swing", row => row.impact?.average_swing, row =>
        row.impact?.average_swing == null ? "—" : row.impact.average_swing.toFixed(1) + " pp"),
      coverage: score("Evaluated", row => row.impact?.scored, row =>
        row.impact ? number(row.impact.scored) + " / " + number(row.impact.missed) : "—"),
    }} />;
}

function useImpact(data, active, onDatasetChanged) {
  const { dataset, revision, end } = data;
  const [result, setResult] = useState(null);
  const [retry, setRetry] = useState(0);
  const query = new URLSearchParams({ dataset, revision, end }).toString();
  useEffect(() => {
    if (!active) return;
    return visibleRead(async signal => {
      try {
        const value = decodeImpact(await readViewWithRetry("games/tactical-impact?" + query, signal), data);
        if (!signal.aborted) setResult({ query, value });
      } catch (error) {
        if (signal.aborted) return;
        if (error.code === "game_dataset_changed") onDatasetChanged();
        else setResult({ query, stale: error.status === 409, error: error.status === 409
          ? "Analysis has changed." : "Impact unavailable. " + error.message });
      }
    }, 15000);
  }, [active, query, retry]);
  return { ...(active && result?.query === query && result), retry: () => { setResult(null); setRetry(n => n + 1); } };
}

function Recommendations({ impact, motif, onPracticeSet }) {
  const key = "tempo.tactical-practice.previous." + impact.dataset;
  const [previous, setPrevious] = useState(() => {
    try {
      const saved = JSON.parse(sessionStorage.getItem(key));
      if (Array.isArray(saved) && saved.length <= 10 && saved.every(value => typeof value === "string")) return saved;
    } catch { /* Optional repetition avoidance never gates practice. */ }
    return [];
  });
  const mixed = practiceSet(impact.candidates, "", previous);
  const focused = motif ? practiceSet(impact.candidates, motif, previous) : [];
  const launch = set => {
    const entries = shuffledAddresses(set);
    const ids = entries.map(row => row.puzzle);
    setPrevious(ids);
    try { sessionStorage.setItem(key, JSON.stringify(ids)); } catch { /* Best effort in this tab. */ }
    onPracticeSet(entries);
  };
  const reasons = new Map();
  for (const item of mixed) {
    const group = reasons.get(item.motif) ?? { major: 0, unscored: 0, other: 0 };
    if (item.major) group.major++;
    else if (item.swing == null) group.unscored++;
    else group.other++;
    reasons.set(item.motif, group);
  }
  return <section className="trend-practice" aria-label="Study priorities">
    <div className="page-heading">
      <h3>Study priorities · Last 30 days</h3>
      {mixed.length > 0 && <div className="controls">
        <button className="trend-launch" onClick={() => launch(mixed)}>Practise recommended set</button>
        {motif && <button disabled={!focused.length} onClick={() => launch(focused)}>Practise this motif</button>}
      </div>}
    </div>
    {mixed.length ? <>
      <p>{mixed.length} {mixed.length === 1 ? "puzzle" : "puzzles"} from your games, shuffled. Eligible misses return in Daily Study.</p>
      <details><summary>Why these puzzles?</summary>
        <p>We prioritize large evaluation drops and save two places for unevaluated misses from losses or draws.
          Other missed positions can fill gaps. Each game contributes once, with up to three puzzles per motif in a mixed set.</p>
        <ul>{[...reasons].map(([name, group]) => <li key={name}><strong>{name}</strong> · {[
          group.major && group.major + " major", group.unscored && group.unscored + " unevaluated",
          group.other && group.other + " other"].filter(Boolean).join(" · ")}</li>)}</ul>
      </details>
      {motif && !focused.length && <p>No recent puzzles available for {motif}.</p>}
    </> : <p>No matching game puzzles are available yet.</p>}
  </section>;
}

function Dashboard({ data, latest, impactView, showImpact, refresh, width, setWidth, filter, setFilter, onPracticeSet, ...replay }) {
  const [day, setDay] = useState(null);
  const [list, inspect] = useState(null);
  const practice = Boolean(onPracticeSet && latest);
  const active = impactView || practice;
  const { value, error, stale, retry } = useImpact(data, active, replay.onDatasetChanged);
  const quarter = width === 90;
  const rows = useMemo(() => dashboardRows(data, quarter), [data, quarter]);
  const series = rows.find(row => row.motif === filter) || rows[0];
  const { period, motif, recent, baseline, gap } = series;
  const { points } = series.windows[7];
  const index = day && day < data.end ? Math.max(0, points.findIndex(row => row.end === day)) : points.length - 1;
  const show = value => inspect({ start: value.start, end: value.end, motif, revision: data.revision });
  const select = value => { setFilter(value); inspect(null); };
  const widths = width ? [width] : [7, 30];
  const byMotif = new Map(value?.rows.map(row => [row.motif, row]));
  const impact = byMotif.get(motif);
  const breakdown = rows.slice(1).filter(row => !impactView || row.baseline.opportunities)
    .map(row => ({ ...row, impact: byMotif.get(row.motif) }));
  return <>
    <div className="page-heading">
      <div className="controls">
        <select aria-label="Motif" value={motif} onChange={event => select(event.target.value)}>
          {rows.map(row => <option key={row.motif} value={row.motif}>{row.motif || "All motifs"}</option>)}
        </select>
        {motif && <button onClick={() => select("")}>Clear motif</button>}
      </div>
      <span>{data.start} – {data.end}</span>
    </div>
    {!period.games && <p>No dated games in this period.</p>}
    {filter && !motif && <p>{filter} has no recent history. Showing all motifs. <button onClick={() => select("")}>Clear motif</button></p>}
    <dl className="trend-summary">
      <div><dt>7-day accuracy<Sample point={recent} /></dt><dd>{pct(recent.accuracy)}</dd></div>
      <div><dt>30-day accuracy<Sample point={baseline} /></dt><dd>{pct(baseline.accuracy)}</dd></div>
      <div><dt>7d − 30d</dt><dd className={direction(gap)}>{pp(gap)}</dd></div>
      <div><dt>Scored · 30d</dt><dd>{number(attempts(baseline))}</dd></div>
      <div><dt>Missed · 30d</dt><dd>{number(baseline.missed)}</dd></div>
      <div><dt>Analyzed · 30d</dt><dd>{number(baseline.complete)} / {number(baseline.games)}</dd></div>
    </dl>
    <p>{number(period.complete)} of {number(period.games)} games fully analyzed in this period
      {data.pending > 0 && <strong> · Partial coverage · {number(data.pending)} incomplete</strong>}
      {data.undated > 0 && <> · {number(data.undated)} undated games excluded</>}</p>
    <div className="page-heading">
      <div role="group" aria-label="Motif report" className="controls view-switch">
        <button aria-pressed={!impactView} onClick={() => { showImpact(false); inspect(null); }}>Accuracy</button>
        <button aria-pressed={impactView} onClick={() => { showImpact(true); inspect(null); }}>Impact</button>
      </div>
      {!impactView && <div className="controls view-switch" role="group" aria-label="Rolling window">
        {[0, 7, 30, 90].map(size => <button key={size} aria-pressed={width === size}
          onClick={() => { setWidth(size); inspect(null); }}>{size ? size + "d" : "7d + 30d"}</button>)}
      </div>}
    </div>
    {!impactView && <>
      <Chart row={series} widths={widths} index={index} choose={i => { setDay(points[i].end); inspect(null); }} show={show} />
      <details><summary>How accuracy is calculated</summary>
        <p>Found ÷ (found + missed). Equivalent alternatives count as opportunities and are excluded from accuracy.
          Only the first chance in a run of the same motif on consecutive turns counts. All forks form one family, as do short mates.
          Results use the original game date. Shading marks dates with partial coverage in either displayed window.
          Partial periods may change as more games are analyzed.</p></details>
      <div className="controls"><button disabled={!period.opportunities} onClick={() => show(data)}>View period opportunities</button>
        <span>{pct(period.accuracy)} · {number(period.found)} found · {number(period.missed)} missed · {number(period.equivalent)} equivalent</span>
      </div>
    </>}
    {active && !value && (error ? <p role="alert">{error} <button onClick={stale ? refresh : retry}>{stale ? "Reload trends" : "Retry impact"}</button></p>
      : <p role="status">Loading impact…</p>)}
    {impactView && value && <>
      <h3>{motif || "All motifs"} · {value.start} – {value.end}</h3>
      <dl className="trend-summary">
        <div><dt>Major / 100 games</dt><dd>{per100(major({ impact }), value.games)}</dd></div>
        <div><dt>Major games</dt><dd>{impact?.scored ? number(impact.major) : "—"}</dd></div>
        <div><dt>Wins–draws–losses</dt><dd>{impact?.major ? [impact.wins, impact.draws, impact.losses].join("–") : "—"}</dd>
          {impact?.unknown > 0 && <small>{impact.unknown} unknown</small>}</div>
        <div><dt>Misses evaluated</dt><dd>{number(impact?.scored ?? 0)} / {number(baseline.missed)}</dd></div>
      </dl>
      <p>A major miss costs at least 20 percentage points on the engine’s evaluation scale.
        Count each affected game once per motif and once overall. Results show how those games ended. Later moves also affect the outcome.</p>
      <p>Rates use {number(value.games)} games over 30 days. {number(value.complete)} fully analyzed.
        Unevaluated misses have unknown impact. Average swing covers evaluated misses only.</p>
      <button disabled={!baseline.opportunities} onClick={() => show(baseline)}>View this 30-day window</button>
    </>}
    {list && (list.revision !== data.revision ? <p role="status">Analysis has changed.{" "}
      <button onClick={() => show(list)}>Update list</button></p>
      : <Opportunities key={JSON.stringify(list)} {...list} {...replay} refresh={refresh} close={() => inspect(null)} />)}
    {practice && value && <Recommendations impact={value} motif={motif} onPracticeSet={onPracticeSet} />}
    {(!impactView || value) && <>
      <h3>By motif</h3>
      {!impactView && <p>7d − 30d compares rolling accuracy in percentage points. Counts and impact cover the last 30 days of the period.</p>}
      {breakdown.length ? <Breakdown key={String(impactView) + String(active)} active={active} rows={breakdown} widths={widths} motif={motif}
        select={select} impactView={impactView} games={value?.games} /> : <p>No verified opportunities in this period.</p>}
    </>}
  </>;
}
