import React, { useEffect, useState } from "react";
import { readView, visibleRead } from "./api.js";
import { ProgressBar } from "./progress_bar.jsx";

const number = value => value.toLocaleString();
const seconds = value => value < 60 ? `${value}s` : `${Math.floor(value / 60)}m ${value % 60}s`;
const average = (total, calls) => calls ? `${(total / calls).toFixed(1)} ms` : "—";

const engineSource = producer => ["tactic_worker", "glyph_worker"].includes(producer.source);
const sum = (values, get) => values.reduce((total, value) => total + (get(value) ?? 0), 0);
const sourceNames = {
  server: "Tempo server", tactic_worker: "Tactic worker",
  glyph_worker: "Move glyph worker", daily_queue: "Daily queue worker",
  stockfish_cache: "Stockfish cache",
};

function StockfishProgress({ snapshot }) {
  const sources = snapshot.producers.filter(producer => engineSource(producer) && !producer.stale);
  const queue = sources.map(source => source.engine_queue ?? {});
  const backlog = snapshot.stockfish_backlog;
  const cache = snapshot.producers.find(producer => producer.source === "stockfish_cache" && !producer.stale)?.stockfish_cache;
  const diskHits = ["under 1 hour", "1 hour to 1 day", "1 to 7 days", "7 days or older", "age unknown"]
    .map((label, index) => [label, sum(queue, item => item.disk_hits_by_age?.[index])]);
  const diskTotal = sum(diskHits, ([, count]) => count);
  const memoryTotal = sum(queue, item => item.memory_hits);
  const minute = (snapshot.history ?? []).at(-1);
  const admitted = minute?.minute === Math.floor(snapshot.second / 60) ? minute.enqueued : {};
  const queued = [
    [admitted?.scan_job_admission, "scan jobs"],
    [admitted?.scan_game_admission, "game scan assignments"],
    [admitted?.qualification_finding_admission, "findings queued for qualification"],
    [admitted?.qualification_search_admission, "searches queued for qualification"],
  ].filter(([value]) => value > 0);
  return <article className="activity-summary">
    <h3>Stockfish</h3>
    <p>{backlog ? `${backlog.estimated ? "About " : ""}${number(backlog.searches)}${backlog.more ? "+" : ""}${backlog.unknown_findings > 0 ? " identified" : ""} game-tactic searches remaining`
      : "Game-tactic backlog unavailable"}</p>
    {backlog?.unknown_findings > 0 && <p>
      {backlog.estimated ? "About " : ""}{number(backlog.unknown_findings)}{backlog.more ? "+" : ""}
      {" "}game-tactic {backlog.unknown_findings === 1 ? "finding has" : "findings have"} an unknown search count
    </p>}
    {backlog && (backlog.delayed > 0 || backlog.paused > 0 || backlog.retained > 0) && <p>
      {[
        backlog.delayed > 0 && `${number(backlog.delayed)} delayed until retry`,
        backlog.paused > 0 && `${number(backlog.paused)} paused`,
        backlog.retained > 0 && `${number(backlog.retained)}${backlog.retained_more ? "+" : ""} retained findings to check for reusable scores`,
      ].filter(Boolean).join(" · ")}
    </p>}
    {queued.length > 0 && <p>Added this minute · {queued.map(([value, label]) => `${number(value)} ${label}`).join(" · ")}</p>}
    {backlog?.status_partial && <small>Retry and pause counts reflect a sample of the backlog.</small>}
    {sources.length > 0
      ? <p>{number(sum(queue, item => item.waiting))} at the engine awaiting a slot
        {" · "}{number(sum(queue, item => item.running))} in flight
        {" · "}{number(sum(queue, item => item.completed))} completed
        {" · "}{number(sum(queue, item => item.reused))} reused
        {sum(queue, item => item.unsuccessful) > 0
          && ` · ${number(sum(queue, item => item.unsuccessful))} unsuccessful`}</p>
      : <p>Worker counts unavailable</p>}
    {cache && <p>{number(Math.round(cache.bytes / 1048576))} MiB on disk
      {" · "}{number(cache.evictions)} evicted since cache startup
      {cache.writes_paused && " · Cache writes paused"}</p>}
    {(diskTotal > 0 || memoryTotal > 0) && <p>
      {number(memoryTotal)} memory hits · {number(diskTotal)} disk hits
      {diskHits.filter(([, count]) => count > 0).map(([label, count]) => ` · ${number(count)} ${label}`).join("")}
    </p>}
    <small>The backlog counts identified game-tactic searches, including current offers. Other requests count when they reach Stockfish. Future scans can add work.</small>
  </article>;
}

function ResourceUse({ snapshot }) {
  const groups = ["Stockfish", "Model Analysis", "Database", "Tactic Detection", "Other Tempo Services"];
  return <section aria-labelledby="activity-resources">
    <h2 id="activity-resources">CPU and timings</h2>
    <p>Timings for the current minute. CPU is measured as a percentage of one core.</p>
    <div className="activity-resource-grid">{groups.map(group => {
      const rows = snapshot.services.filter(item => item.category === group);
      const cpu = rows.filter(item => item.child_cpu_percent != null);
      const finished = group === "Stockfish"
        ? snapshot.producers.filter(item => engineSource(item) && !item.stale && item.recent_child_cpu_percent != null)
        : [];
      const active = rows.filter(item => item.active != null);
      return <article className="activity-summary" key={group}>
        <h3>{group === "Model Analysis" ? "Maia" : group === "Tactic Detection" ? "Game detection" : group}</h3>
        {cpu.length > 0 && <p>{sum(cpu, item => item.child_cpu_percent)}% CPU sampled from running processes</p>}
        {finished.length > 0 && <p>{sum(finished, item => item.recent_child_cpu_percent)}% CPU from recently finished searches</p>}
        {active.length > 0 && <p>{sum(active, item => item.active)} active worker slots</p>}
        {rows.length > 0
          ? <p>{number(sum(rows, item => item.calls))} measured calls
            {" · "}{number(sum(rows, item => item.run_ms))} ms summed elapsed run
            {" · "}Longest queue wait {Math.max(...rows.map(item => item.max_wait_ms))} ms
            {" · "}Longest run {Math.max(...rows.map(item => item.max_run_ms))} ms</p>
          : <p>No recent timing samples</p>}
      </article>;
    })}</div>
  </section>;
}

export function Activity() {
  const [snapshot, setSnapshot] = useState(null);
  const [error, setError] = useState(false);
  useEffect(() => {
    let dataset;
    return visibleRead(async signal => {
      try {
        dataset ??= (await readView("context", signal, 500)).dataset;
        const snapshot = await readView("activity?" + new URLSearchParams({ dataset }), signal, 500);
        if (!signal.aborted) {
          setSnapshot(snapshot);
          setError(false);
        }
      } catch (error) {
        if (!signal.aborted) {
          if (error.status === 409 || error.status === 428) dataset = undefined;
          setSnapshot(null);
          setError(true);
        }
      }
    }, 2000, { refreshOnReturn: true });
  }, []);
  return <section className="activity" aria-labelledby="activity-title">
    <h1 id="activity-title">System activity</h1>
    {error && <p role="status">Activity is temporarily unavailable.</p>}
    {!snapshot && !error && <p role="status">Loading activity…</p>}
    {snapshot && <>
      <h2>Background work</h2><p>Track analysis and imports here. For cards due today, open Daily study.</p>
      {snapshot.truncated && <p role="status">The activity limit was reached. Some observations are missing.</p>}
      <StockfishProgress snapshot={snapshot} />
      {snapshot.progress.map(item => {
        const count = item.total == null ? `${number(item.completed)} games counted`
          : `${number(item.completed)} of ${number(item.total)} games`;
        const eta = item.eta_seconds == null ? "" : ` · about ${seconds(item.eta_seconds)} left`;
        return <article key={`${item.name}/${item.version}`}>
          <h3>{item.name} · {item.state}</h3>
          <ProgressBar label={count + eta} value={item.total > 0 ? item.completed : undefined}
            max={item.total > 0 ? item.total : 100} />
          <details><summary>Source details</summary>
            <p>{item.cohorts} {item.cohorts === 1 ? "job" : "jobs"} · {item.category}</p>
            <p><code>{item.file} · {item.symbol}</code></p>
          </details>
        </article>;
      })}
      <details><summary>Resource use</summary><ResourceUse snapshot={snapshot} /></details>
      <details><summary>Service timings</summary>
      {snapshot.services.length === 0 && <p>No timing samples in the current minute.</p>}
      {snapshot.services.map(item => <details key={item.name}>
        <summary>{item.category} · {item.name}</summary>
        <p>{number(item.calls)} completed{item.active != null && ` · ${number(item.active)} active`} · {number(item.busy)} busy</p>
        {item.child_cpu_percent != null && <p>Engine or model CPU {item.child_cpu_percent}%</p>}
        <p>Average wait {average(item.wait_ms, item.calls)} · average run {average(item.run_ms, item.calls)}</p>
        <p>Longest wait {item.max_wait_ms} ms · longest run {item.max_run_ms} ms · {item.failed} unsuccessful</p>
        {(item.dispatch_ms > 0 || item.open_ms > 0 || item.encode_ms > 0) &&
          <p>Average dispatch {average(item.dispatch_ms, item.calls)} · open {average(item.open_ms, item.calls)} · encode {average(item.encode_ms, item.calls)}</p>}
        {item.sql_steps > 0 && <p>{number(item.sql_steps)} sampled SQLite steps</p>}
        {item.last_sqlite_code !== 0 && <p>Last SQLite code {item.last_sqlite_code}</p>}
        <p><code>{item.file} · {item.symbol}</code></p>
      </details>)}
      </details>
      <details><summary>Recent history</summary>
        <table>
          <thead><tr><th>Minutes ago</th><th>Operation</th><th>Calls</th><th>Queued</th><th>Longest wait</th><th>Longest run</th><th>Peak CPU</th></tr></thead>
          <tbody>{[...(snapshot.history ?? [])].reverse().flatMap(minute => {
            const age = Math.floor(snapshot.second / 60) - minute.minute;
            return [
              ...[...new Set([...Object.keys(minute.operations), ...Object.keys(minute.child_cpu_peak_percent ?? {}), ...Object.keys(minute.enqueued ?? {})])]
                .map(key => {
                  const item = minute.operations[key];
                  const cpu = minute.child_cpu_peak_percent?.[key];
                  return <tr key={`${minute.minute}/${key}`}>
                    <td>{age}</td><td>{key.replaceAll("_", " ")}</td><td>{item?.calls ?? 0}</td>
                    <td>{minute.enqueued?.[key] ?? "—"}</td>
                    <td>{item ? `${item.max_wait_ms} ms` : "—"}</td><td>{item ? `${item.max_run_ms} ms` : "—"}</td>
                    <td>{cpu != null ? `${cpu}%` : "—"}</td>
                  </tr>;
                }),
              ...Object.entries(minute.cpu_peak_percent ?? {}).map(([source, cpu]) => <tr key={`${minute.minute}/${source}`}>
                <td>{age}</td><td>{source.replaceAll("_", " ")} process</td>
                <td>—</td><td>—</td><td>—</td><td>—</td><td>{cpu}%</td>
              </tr>),
            ];
          })}</tbody>
        </table>
      </details>
      <details><summary>Telemetry sources</summary>
      {snapshot.producers.map(producer => <p key={producer.source}>
        {sourceNames[producer.source]}
        {" · "}{producer.stale ? "Stale" : "Reporting"} · {number(producer.dropped)} dropped
        {!producer.stale && producer.cpu_percent != null && ` · CPU ${producer.cpu_percent}%`}
        {producer.reaped_cpu_ms != null && ` · Finished child CPU ${seconds(Math.floor(producer.reaped_cpu_ms / 1000))}`}
      </p>)}
      </details>
    </>}
  </section>;
}
