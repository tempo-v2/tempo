import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { api, fileText, readView, visibleRead } from "./api.js";
import { useBoardDetails } from "./exercise_layout.jsx";
import { play, position, Replay } from "./board.jsx";
import { BetterCaptures } from "./better_captures.jsx";
import { GameFeedback } from "./game_feedback.jsx";
import { More, useList } from "./library.jsx";
import { ForkReview, forkLabel } from "./fork_review.jsx";

const labels = { chesscom: "Chess.com", lichess: "Lichess", pgn: "PGN", archive: "Archive scan" };

export function Games({ jump, addOpening, settings, sounds }) {
  const [game, setGame] = useState(null);
  const { desktop, ref: details } = useBoardDetails(game?.id);
  const [controlsTarget, setControlsTarget] = useState(null);
  const [mode, setMode] = useState("games");
  const list = useList("games", mode === "games");
  const [context, setContext] = useState(null);
  const [contextRetry, setContextRetry] = useState(0);
  const dataset = context?.dataset;
  const [fork, setFork] = useState(null);
  const visibleGame = game && (mode === "games" ? !fork : dataset && fork?.dataset === dataset);
  const [{ ply, variation }, setReplayPosition] = useState({ ply: 0, variation: null });
  const setPly = (ply) => setReplayPosition(current => ({ ...current, ply }));
  const [repertoire, setRepertoire] = useState(null);
  const [username, setUsername] = useState("");
  const [pgn, setPgn] = useState("");
  const [jobs, setJobs] = useState([]);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const refreshJobs = useRef(null);
  const cancelReplay = useRef(null);
  const boardHeading = useRef(null);
  const forkReviewPanel = useRef(null);
  const reviewingFork = Boolean(visibleGame && fork);
  useLayoutEffect(() => {
    if (reviewingFork) forkReviewPanel.current?.focus({ preventScroll: true });
  }, [game, reviewingFork]);
  const closeCaptureVariation = useCallback(() => {
    setReplayPosition(current => current.variation?.kind === "capture"
      ? { ply: current.variation.ply, variation: null } : current);
  }, []);
  const [replayFailure, setReplayFailure] = useState(null);
  function openReplay(selection) {
    cancelReplay.current?.();
    setReplayFailure(null);
    cancelReplay.current = visibleRead(async (signal) => {
      try {
        const query = selection.dataset ? "?" + new URLSearchParams({ dataset: selection.dataset }) : "";
        const result = await readView("games/archive/" + encodeURIComponent(selection.id) + query, signal);
        if (signal.aborted) return;
        if (result?.id !== selection.id || !Array.isArray(result.route?.moves) ||
            (selection.dataset && result.dataset !== selection.dataset)) {
          throw new Error("The game replay reply was incomplete.");
        }
        const targetPly = Math.min(selection.ply ?? 0, result.route.moves.length);
        setGame(result);
        setFork(selection.movement ? selection : null);
        if (selection.movement && !desktop) {
          requestAnimationFrame(() => boardHeading.current?.scrollIntoView({ block: "start" }));
        }
        setReplayPosition({ ply: targetPly, variation: null });
        setReplayFailure(null);
      } catch (failure) {
        if (signal.aborted) return;
        if (failure.code === "game_dataset_changed") invalidateForkDataset();
        else setReplayFailure({ selection, message: failure.message });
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
  useEffect(() => {
    if (mode !== "forks") return;
    return visibleRead(async signal => {
      try {
        const next = await readView("context", signal);
        if (!next.dataset) throw new Error("The game archive could not be identified.");
        if (!signal.aborted) setContext({ dataset: next.dataset });
      } catch (error) {
        if (!signal.aborted) setContext(prior => prior?.dataset ? prior : { error: error.message });
      }
    }, 5000);
  }, [mode, contextRetry]);
  useEffect(() => {
    if (mode === "forks") clearReplay();
  }, [dataset]);
  function reviewPosition(target) {
    setReplayPosition({ ply: target, variation: null });
    if (!desktop) boardHeading.current?.scrollIntoView({ block: "nearest" });
  }
  function showVariation(kind, ply, movement) {
    setReplayPosition({ ply: ply + 1, variation: { kind, ply, movement } });
    if (!desktop) boardHeading.current?.scrollIntoView({ block: "nearest" });
  }
  function draftOpening(at, destination, uncoveredReply) {
    if (variation) return;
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
  function clearReplay() {
    cancelReplay.current?.();
    setReplayFailure(null);
    setGame(null);
    setFork(null);
    setReplayPosition({ ply: 0, variation: null });
  }
  function invalidateForkDataset() {
    clearReplay();
    setContext(null);
    setContextRetry(n => n + 1);
  }
  function chooseArchive(next) {
    if (next === mode) return;
    clearReplay();
    setContext(null);
    setMode(next);
  }
  const scan = jobs.find(entry => entry.operation === "scan");
  const forkPly = fork?.ply;
  const forkMove = fork?.movement;
  const reviewRoute = useMemo(() => variation && game ? {
    fen: game.route.fen, moves: [...game.route.moves.slice(0, variation.ply), variation.movement],
  } : game?.route, [variation, game]);
  const forkSan = useMemo(() => forkMove && game
    ? play(position(game.route, forkPly), forkMove).san : "", [forkMove, forkPly, game]);
  const playedSan = useMemo(() => forkPly !== undefined && game
    ? play(position(game.route, forkPly), game.route.moves[forkPly]).san : "", [forkPly, game]);
  return <section aria-label="Games"><h1>Games</h1>
    <div className="split">
      <div>{visibleGame && <>
        {!desktop && <h2 ref={boardHeading}>{game.white} vs {game.black}</h2>}
        <Replay sounds={sounds} route={reviewRoute} color={game.learner_color} ply={ply} onPly={setPly}
          controlsTarget={controlsTarget}>
          <div className="controls">
            <button disabled={Boolean(variation)} onClick={() => draftOpening(ply)}>Add line from board position</button>
            {game.source_url && <a href={game.source_url} target="_blank" rel="noreferrer">Original game</a>}
          </div>
        </Replay>
      </>}</div>
      <div ref={details} tabIndex={desktop ? 0 : undefined} role="region" aria-label="Game details">
        {desktop && visibleGame && <h2>{game.white} vs {game.black}</h2>}
        {visibleGame && fork && <section aria-label="Review fork" tabIndex={-1} ref={forkReviewPanel}>
          <h3>{forkLabel(fork.piece)}</h3>
          <p>Verified fork move · {forkSan}</p>
          <div className="controls">
            <button onClick={() => reviewPosition(fork.ply)}>Before the fork</button>
            <button aria-pressed={!variation && ply > fork.ply}
              onClick={() => reviewPosition(fork.ply + 1)}>Played continuation · {playedSan}</button>
            <button aria-pressed={Boolean(variation)} onClick={() =>
              showVariation("fork", fork.ply, fork.movement)}>Correct fork · {forkSan}</button>
          </div>
        </section>}
        {visibleGame && <div ref={setControlsTarget} />}
        {visibleGame && !fork && <BetterCaptures key={JSON.stringify([game.dataset, game.id])}
          game={game} variation={variation} onReview={reviewPosition}
          onShow={(ply, movement) => showVariation("capture", ply, movement)} onReset={closeCaptureVariation} />}
        {visibleGame && !fork && !variation && <GameFeedback key={game.id} game={game} ply={ply} onPly={reviewPosition}
          retained={repertoire} onSelect={setRepertoire} onAddLine={draftOpening} />}
        <h2>Game archive</h2>
        {replayFailure && <p className="error" role="alert">{replayFailure.message}{" "}
          <button onClick={() => openReplay(replayFailure.selection)}>Retry replay</button></p>}
        <div className="controls" aria-label="Archive motif">
          <button aria-pressed={mode === "games"} onClick={() => chooseArchive("games")}>All games</button>
          <button aria-pressed={mode === "forks"} onClick={() => chooseArchive("forks")}>Forks</button>
          <button disabled={busy} onClick={() => job("games/jobs", { provider: "archive", operation: "scan" })}>Scan archive</button>
        </div>
        {scan && <p role="status">{scan.status === "done" ? `Archive scan complete · ${scan.added} games scanned`
          : scan.status === "failed" ? "Archive scan failed. See Recent jobs."
          : "Scanning archive…"}</p>}
        {mode === "forks" && dataset && <ForkReview key={dataset} dataset={dataset}
          selected={fork} open={openReplay} onFilter={clearReplay} onDatasetChanged={invalidateForkDataset} />}
        {mode === "forks" && !dataset && (context?.error
          ? <p role="alert">{context.error}{" "}<button onClick={() => {
            setContext(null); setContextRetry(n => n + 1);
          }}>Retry</button></p>
          : <p role="status">Loading archive…</p>)}
        {mode === "games" && <>
          {!list.rows.length && !list.busy && !list.error && <p>No games imported yet.</p>}
          <ul className="items">{list.rows.map((row) => <li key={row.id}><button
            aria-pressed={game?.id === row.id} className={game?.id === row.id ? "selected" : undefined}
            onClick={() => {
              cancelReplay.current?.(); setReplayFailure(null); setGame(row); setFork(null);
              setReplayPosition({ ply: 0, variation: null });
              if (!desktop) window.scrollTo(0, 0);
            }}>
            {row.white} vs {row.black} <small>{row.played_on}</small>
          </button></li>)}</ul>
          <More list={list} />
        </>}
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
