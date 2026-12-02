import React, { useEffect, useRef, useState } from "react";
import { api, fileText, readView, visibleRead } from "./api.js";
import { useBoardDetails } from "./exercise_layout.jsx";
import { Replay } from "./board.jsx";
import { GameFeedback } from "./game_feedback.jsx";
import { More, useList } from "./library.jsx";

const labels = { chesscom: "Chess.com", lichess: "Lichess", pgn: "PGN", archive: "Archive scan" };

export function Games({ jump, addOpening, settings, sounds }) {
  const list = useList("games");
  const [game, setGame] = useState(null);
  const { desktop, ref: details } = useBoardDetails(game?.id);
  const [controlsTarget, setControlsTarget] = useState(null);
  const [ply, setPly] = useState(0);
  const [repertoire, setRepertoire] = useState(null);
  const [username, setUsername] = useState("");
  const [pgn, setPgn] = useState("");
  const [jobs, setJobs] = useState([]);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const refreshJobs = useRef(null);
  const cancelReplay = useRef(null);
  const boardHeading = useRef(null);
  const [replayFailure, setReplayFailure] = useState(null);
  function openReplay(selection) {
    cancelReplay.current?.();
    setReplayFailure(null);
    cancelReplay.current = visibleRead(async (signal) => {
      try {
        const result = await readView("games/archive/" + encodeURIComponent(selection.id), signal);
        if (signal.aborted) return;
        if (result?.id !== selection.id || !Array.isArray(result.route?.moves)) {
          throw new Error("The game replay reply was incomplete.");
        }
        const targetPly = Math.min(selection.ply ?? 0, result.route.moves.length);
        setGame(result);
        setPly(targetPly);
        setReplayFailure(null);
      } catch (failure) {
        if (!signal.aborted) setReplayFailure({ selection, message: failure.message });
      }
    });
  }
  useEffect(() => {
    let live = true;
    let timer;
    let pending;
    let dirty = false;
    let prior = "";
    async function poll() {
      clearTimeout(timer);
      if (!live || document.hidden || pending) return;
      const request = new AbortController();
      pending = request;
      dirty = false;
      try {
        const result = await readView("games/jobs", request.signal);
        if (!live || request.signal.aborted) return;
        const fingerprint = JSON.stringify(result.map(({ id, added, status }) => [id, added, status]));
        if (prior && prior !== fingerprint) list.load();
        prior = fingerprint;
        setJobs(result);
      } catch (error) {
        if (live && !request.signal.aborted && error.code !== "view_unavailable") setError(error.message);
      } finally {
        pending = null;
        if (live && !document.hidden) timer = setTimeout(poll, dirty ? 0 : 2000);
      }
    }
    refreshJobs.current = () => {
      dirty = true;
      poll();
    };
    function visibilityChanged() {
      if (document.hidden) {
        clearTimeout(timer);
        pending?.abort();
      } else {
        refreshJobs.current?.();
      }
    }
    document.addEventListener("visibilitychange", visibilityChanged);
    poll();
    return () => {
      live = false;
      refreshJobs.current = null;
      clearTimeout(timer);
      pending?.abort();
      document.removeEventListener("visibilitychange", visibilityChanged);
    };
  }, []);
  useEffect(() => {
    if (jump) openReplay(jump);
    return () => cancelReplay.current?.();
  }, [jump]);
  function reviewPosition(target) {
    setPly(target);
    if (!desktop) boardHeading.current?.scrollIntoView({ block: "nearest" });
  }
  function draftOpening(at, destination, uncoveredReply) {
    addOpening({
      fen: game.route.fen, moves: game.route.moves.slice(0, at), start_at: at,
      color: game.learner_color, destination, uncoveredReply,
    });
  }
  async function job(path, body) {
    setBusy(true); setError("");
    try { await api(path, body); refreshJobs.current?.(); }
    catch (error) { setError(error.message); }
    finally { setBusy(false); }
  }
  return <section aria-label="Games"><h1>Games</h1>
    <div className="split">
      <div>{game && <>
        {!desktop && <h2 ref={boardHeading}>{game.white} vs {game.black}</h2>}
        <Replay sounds={sounds} route={game.route} color={game.learner_color} ply={ply} onPly={setPly}
          controlsTarget={controlsTarget}>
          <div className="controls">
            <button onClick={() => draftOpening(ply)}>Add line from board position</button>
            {game.source_url && <a href={game.source_url} target="_blank" rel="noreferrer">Original game</a>}
          </div>
        </Replay>
      </>}</div>
      <div ref={details} tabIndex={desktop ? 0 : undefined} role="region" aria-label="Game details">
        {desktop && game && <h2>{game.white} vs {game.black}</h2>}
        {game && <div ref={setControlsTarget} />}
        {game && <GameFeedback key={game.id} game={game} ply={ply} onPly={reviewPosition}
          retained={repertoire} onSelect={setRepertoire} onAddLine={draftOpening} />}
        <h2>Game archive</h2>
        {replayFailure && <p className="error" role="alert">{replayFailure.message}{" "}
          <button onClick={() => openReplay(replayFailure.selection)}>Retry replay</button></p>}
        {!list.rows.length && !list.busy && !list.error && <p>No games imported yet.</p>}
        <ul className="items">{list.rows.map((row) => <li key={row.id}><button
          aria-pressed={game?.id === row.id} className={game?.id === row.id ? "selected" : undefined}
          onClick={() => {
            cancelReplay.current?.(); setReplayFailure(null); setGame(row); setPly(0);
            if (!desktop) window.scrollTo(0, 0);
          }}>
          {row.white} vs {row.black} <small>{row.played_on}</small>
        </button></li>)}</ul>
        <More list={list} />
        <details open={!list.rows.length}><summary>Import games</summary>
          {["chesscom", "lichess"].map((provider) => <div key={provider} className="provider">
            <strong>{labels[provider]}</strong>
            <button disabled={busy} onClick={() => job("games/jobs", { provider, operation: "all" })}>Import all games</button>
            <button disabled={busy} onClick={() => job("games/jobs", { provider, operation: "new" })}>Import new games</button>
          </div>)}
          <button onClick={settings}>Set provider usernames</button>
          <form onSubmit={(e) => { e.preventDefault(); job("games/uploads", { username, pgn }); }}>
            <label>PGN player name<input required value={username} onChange={(e) => setUsername(e.target.value)} /></label>
            <label>Games PGN<textarea required value={pgn} onChange={(e) => setPgn(e.target.value)} /></label>
            <label>Upload games PGN<input type="file" accept=".pgn,text/plain" onChange={(e) => fileText(e, setPgn, setError)} /></label>
            <button className="primary" disabled={busy}>Import PGN</button>
          </form>
        </details>
        <button disabled={busy} onClick={() => job("games/jobs", { provider: "archive", operation: "scan" })}>Scan archive</button>
        {error && <p className="error" role="alert">{error}</p>}
        {jobs.length > 0 && <details><summary>Recent jobs</summary><ul className="items">{jobs.map((j) =>
          <li key={j.id}><strong>{j.operation === "compare_new" ? "Compare repertoires" :
            j.operation === "fork_new" ? "Scan for forks" :
            j.operation === "publish" ? "Publish tactics" : j.provider === "archive" ? "Scan games" : labels[j.provider]}</strong> · {j.status}
            {j.operation !== "compare_new" && <div>{j.operation === "publish" ? `${j.found} puzzles published` : j.operation === "scan" ? `${j.added} games scanned · ${j.found} new findings` : j.provider === "archive" ? `${j.found} new findings` : `${j.added} added · ${j.existing} already present · ${j.rejected} rejected`}</div>}
            {j.error && <p className="error">{j.error}</p>}
            {j.status === "failed" && <button disabled={busy} onClick={() => job(`games/jobs/${j.id}/retry`, {})}>Retry</button>}
          </li>)}</ul></details>}
      </div>
    </div>
  </section>;
}
