import React, { useEffect, useState } from "react";
import { readView, visibleRead } from "./api.js";
import { ProgressBar } from "./progress_bar.jsx";

const number = value => value.toLocaleString();
const seconds = value => value < 60 ? `${value}s` : `${Math.floor(value / 60)}m ${value % 60}s`;
const average = (total, calls) => calls ? `${(total / calls).toFixed(1)} ms` : "—";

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
    <h1 id="activity-title">Tempo Activity</h1>
    {error && <p role="status">Activity is temporarily unavailable.</p>}
    {!snapshot && !error && <p role="status">Loading activity…</p>}
    {snapshot && <>
      <h2>Progress</h2>
      {snapshot.truncated && <p role="status">The activity limit was reached. Some observations are missing.</p>}
      {snapshot.progress.length === 0 && <p>No measured jobs.</p>}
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
      <h2>Service timings</h2>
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
      <details><summary>Recent history</summary>
        <table>
          <thead><tr><th>Minutes ago</th><th>Operation</th><th>Calls</th><th>Longest wait</th><th>Longest run</th><th>Peak CPU</th></tr></thead>
          <tbody>{[...(snapshot.history ?? [])].reverse().flatMap(minute => {
            const age = Math.floor(snapshot.second / 60) - minute.minute;
            return [
              ...[...new Set([...Object.keys(minute.operations), ...Object.keys(minute.child_cpu_peak_percent ?? {})])]
                .map(key => {
                  const item = minute.operations[key];
                  const cpu = minute.child_cpu_peak_percent?.[key];
                  return <tr key={`${minute.minute}/${key}`}>
                    <td>{age}</td><td>{key.replaceAll("_", " ")}</td><td>{item?.calls ?? 0}</td>
                    <td>{item ? `${item.max_wait_ms} ms` : "—"}</td><td>{item ? `${item.max_run_ms} ms` : "—"}</td>
                    <td>{cpu != null ? `${cpu}%` : "—"}</td>
                  </tr>;
                }),
              ...Object.entries(minute.cpu_peak_percent ?? {}).map(([source, cpu]) => <tr key={`${minute.minute}/${source}`}>
                <td>{age}</td><td>{source.replaceAll("_", " ")} process</td>
                <td>—</td><td>—</td><td>—</td><td>{cpu}%</td>
              </tr>),
            ];
          })}</tbody>
        </table>
      </details>
      <h2>Telemetry sources</h2>
      {snapshot.producers.map(producer => <p key={producer.source}>
        {({ server: "Tempo server", tactic_worker: "Tactic worker", daily_queue: "Daily queue worker" })[producer.source]}
        {" · "}{producer.stale ? "Stale" : "Reporting"} · {number(producer.dropped)} dropped
        {!producer.stale && producer.cpu_percent != null && ` · CPU ${producer.cpu_percent}%`}
        {producer.reaped_cpu_ms != null && ` · Finished child CPU ${seconds(Math.floor(producer.reaped_cpu_ms / 1000))}`}
      </p>)}
    </>}
  </section>;
}
