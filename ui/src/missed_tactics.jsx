import React, { useEffect, useState } from "react";
import { readViewWithRetry, visibleRead } from "./api.js";

const movePattern = /^[a-h][1-8][a-h][1-8][qrbn]?$/;

function decode(data, dataset) {
  if (data?.dataset !== dataset || !Array.isArray(data.rows) || data.rows.length > 25 ||
      typeof data.more !== "boolean" || (data.more && data.rows.length !== 25)) {
    throw new Error("The missed tactics reply was incomplete.");
  }
  for (const row of data.rows) {
    if (typeof row.id !== "string" || !Number.isInteger(row.ply) || row.ply < 0 || row.ply >= 1024 ||
        typeof row.white !== "string" || typeof row.black !== "string" || typeof row.motif !== "string" ||
        !movePattern.test(row.played) || !Array.isArray(row.continuation) ||
        row.continuation.length < 1 || row.continuation.length > 5 ||
        !row.continuation.every(move => movePattern.test(move)) ||
        row.continuation[0] !== row.movement || row.played === row.movement) {
      throw new Error("The missed tactics reply contained an invalid move.");
    }
  }
  return data;
}

export function MissedTactics({ dataset, selected, open, onDatasetChanged }) {
  const [pages, setPages] = useState([null]);
  const [result, setResult] = useState(null);
  const [retry, setRetry] = useState(0);
  const after = pages.at(-1);
  const query = new URLSearchParams({ dataset, ...(after
    ? { after_game: after.id, after_ply: after.ply } : {}) }).toString();
  useEffect(() => visibleRead(async signal => {
    try {
      const data = decode(await readViewWithRetry("games/missed-tactics?" + query, signal), dataset);
      if (!signal.aborted) setResult({ query, data });
    } catch (error) {
      if (signal.aborted) return;
      if (error.code === "game_dataset_changed") onDatasetChanged();
      else setResult(previous => previous?.query === query && previous.data
        ? previous : { query, error: error.message });
    }
  }, 5000), [dataset, query, retry]);

  const visible = result?.query === query ? result : null;
  const data = visible?.data;
  return <section aria-label="Missed tactics from your games">
    {!visible && <p role="status">Loading missed tactics…</p>}
    {visible?.error && <p role="alert">{visible.error}{" "}
      <button onClick={() => setRetry(count => count + 1)}>Retry</button></p>}
    {data?.rows.length === 0 && <p>No confirmed misses on this page.</p>}
    {data?.rows.length > 0 && <ul>{data.rows.map(row => <li key={row.id + ":" + row.ply}>
      <button type="button" aria-pressed={selected?.id === row.id && selected.ply === row.ply}
        onClick={() => open({ ...row, dataset })}>
        {row.motif} · {row.white} vs {row.black} · Ply {row.ply + 1}
      </button>
    </li>)}</ul>}
    {pages.length > 1 && <button onClick={() => setPages(previous => previous.slice(0, -1))}>Previous page</button>}
    {data?.more && <button onClick={() => setPages(previous => [...previous, data.rows.at(-1)])}>Next page</button>}
  </section>;
}
