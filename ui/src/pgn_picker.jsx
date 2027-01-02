import React, { useRef, useState, useLayoutEffect } from "react";
import { gameRanges, moveText } from "./pgn_records.js";

// Keep the original file outside the textarea. Only decode the chosen game.
export function PgnPicker({ children, label, onChoose, onAll, disabled, scope }) {
  const [source, setSource] = useState(null);
  const [number, setNumber] = useState("1");
  const [status, setStatus] = useState("");
  const [error, setError] = useState("");
  const current = useRef(null);
  const reset = () => {
    current.current?.abort();
    setSource(null); setError(""); setStatus(""); setNumber("1");
  };
  useLayoutEffect(() => {
    reset();
    return () => current.current?.abort();
  }, [scope, disabled]);
  async function run(work) {
    current.current?.abort();
    const controller = new AbortController();
    current.current = controller;
    setError("");
    try { await work(controller.signal); }
    catch (e) { if (!controller.signal.aborted) setError(e.message); }
    finally { if (!controller.signal.aborted) setStatus(""); }
  }
  async function choose(source, n, signal) {
    const {start,end} = source.games[n - 1];
    setStatus("Reading game " + n + "…");
    const pgn = await moveText(source.blob.slice(start,end), signal);
    signal.throwIfAborted();
    onChoose(pgn);
    setSource(null);
  }
  function read(blob) {
    reset();
    void run(async signal => {
      setStatus("Reading PGN…");
      const games = [];
      for await (const range of gameRanges(blob, signal, (bytes,size) =>
        setStatus("Reading PGN " + Math.floor(100 * bytes / size) + "%"))) games.push(range);
      signal.throwIfAborted();
      if (games.length === 1) await choose({blob,games},1,signal);
      else setSource({blob,games});
    });
  }
  const n = Number(number), count = source?.games.length;
  return <div onPaste={event => {
    const value = event.clipboardData?.getData("text/plain");
    if (disabled || !value || (value.length < 16384 && !/(?:\*|1-0|0-1|1\/2-1\/2)\s+(?:\[|1\.)/.test(value))) return;
    event.preventDefault();
    read(new Blob([value]));
  }} onInput={event => { if (event.target.tagName === "TEXTAREA") reset(); }}>
    {children}
    <label>{label}<input type="file" accept=".pgn,text/plain" disabled={disabled} onChange={event => {
      const file = event.target.files?.[0];
      event.target.value = "";
      if (file) read(file);
    }} /></label>
    {source && <fieldset disabled={!!status || disabled}>
      <legend>{count.toLocaleString()} games found</legend>
      <label>Game number<input type="number" min={1} max={count} value={number} onInput={e => setNumber(e.target.value)} /></label>
      <button type="button" disabled={!Number.isInteger(n) || n < 1 || n > count}
        onClick={() => run(signal => choose(source,n,signal))}>Use selected game</button>
      {onAll && <button type="button" onClick={() => run(async signal => {
        await onAll(source.blob,signal,setStatus);
        if (!signal.aborted) setSource(null);
      })}>Load all games and variations</button>}
    </fieldset>}
    {status && <p role="status">{status}</p>}
    {error && <p role="alert">{error}</p>}
    {(source || status) && <button type="button" onClick={reset}>Cancel import</button>}
  </div>;
}
