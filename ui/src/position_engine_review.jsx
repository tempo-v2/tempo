import React, { useEffect, useEffectEvent, useRef, useState } from "react";
import { TempoDataTable } from "./tempo_data_table.jsx";
import { Chess } from "chess.js";
import { api } from "./api.js";

function evaluation(score) {
  if (score?.kind === "centipawns" && Number.isInteger(score.white)) {
    return new Intl.NumberFormat(undefined, {
      signDisplay: "exceptZero", minimumFractionDigits: 2, maximumFractionDigits: 2,
    }).format(score.white / 100);
  }
  if (score?.kind === "mate" && ["white", "black"].includes(score.winner) &&
      Number.isInteger(score.moves) && score.moves >= 0) {
    return `${score.winner === "white" ? "White" : "Black"} mates in ${score.moves}`;
  }
  return null;
}

export function PositionEngineReview({ board, played, onUse, onUseLine, intent, onIntentSettled }) {
  const panel = useRef(null);
  const review = useRef(null);
  const [result, setResult] = useState(null);
  const [showContinuation, setShowContinuation] = useState(false);
  const [lastMove, setLastMove] = useState(board.moveNumber() + 5);
  const legal = new Map(board.moves({ verbose: true }).map(move => [move.lan, move.san]));
  const validEnd = Number.isInteger(lastMove) && lastMove >= board.moveNumber() && lastMove < board.moveNumber() + 8;

  useEffect(() => {
    function onHide() {
      if (!document.hidden || !review.current) return;
      review.current.request.abort();
      setResult(null);
    }
    document.addEventListener("visibilitychange", onHide);
    return () => {
      review.current?.request.abort();
      document.removeEventListener("visibilitychange", onHide);
    };
  }, []);

  async function requestAnalysis(load, ms, requested = null) {
    if (document.hidden) {
      if (requested) onIntentSettled?.(requested);
      return;
    }
    if (review.current) {
      if (requested) review.current.intent = requested;
      return;
    }
    const request = new AbortController();
    const delivery = { request, intent: requested };
    review.current = delivery;
    setResult({ status: "loading" });
    try {
      const signal = AbortSignal.any([request.signal, AbortSignal.timeout(ms)]);
      const next = await load(signal);
      if (!request.signal.aborted) setResult(next);
    } catch {
      if (!request.signal.aborted) setResult({ status: "unavailable" });
    } finally {
      review.current = null;
      if (delivery.intent) onIntentSettled?.(delivery.intent);
    }
  }

  async function analyze(signal) {
    const reply = await api("openings/engine-moves", { fen: board.fen(), scored: true }, signal, { requireJson: true });
    if (reply?.status !== "evaluated") return { status: reply?.status === "busy" ? "busy" : "unavailable" };
    const roots = reply.lines.map(root => ({
      move: root.first_move, san: legal.get(root.first_move), score: evaluation(root.score),
    }));
    if (roots.length !== legal.size || new Set(roots.map(root => root.move)).size !== legal.size ||
        roots.some(root => !root.san || root.score === null)) {
      throw new Error("Stockfish returned an incomplete result.");
    }
    const shown = roots.slice(0, 3);
    const playedRoot = roots.find(root => root.move === played);
    if (playedRoot && !shown.includes(playedRoot)) shown.push(playedRoot);
    return { status: "evaluated", depth: reply.depth, roots: shown };
  }

  async function suggestLine(signal) {
    const draft = new Chess(board.fen());
    const moves = [];
    const notation = [];
    // Reserve the engine endpoint's full five-second lifecycle for the last request.
    const dispatchDeadline = performance.now() + 7000;
    while (draft.moveNumber() <= lastMove && draft.moves().length) {
      if (performance.now() >= dispatchDeadline) return { status: "unavailable" };
      const reply = await api("openings/engine-moves", { fen: draft.fen() }, signal, { requireJson: true });
      if (reply?.status !== "ranked") return { status: reply?.status === "busy" ? "busy" : "unavailable" };
      const first = reply.first_moves?.[0];
      const move = draft.moves({ verbose: true }).find(legalMove => legalMove.lan === first);
      if (!move) return { status: "unavailable" };
      notation.push(`${draft.moveNumber()}${move.color === "w" ? "." : "..."}${move.san}`);
      moves.push(first);
      draft.move(move);
    }
    return { status: "line", moves, notation };
  }

  const startRequestedAnalysis = useEffectEvent(() => {
    panel.current?.scrollIntoView?.({ block: "nearest" });
    void requestAnalysis(analyze, 5500, intent);
  });
  useEffect(() => {
    if (intent) startRequestedAnalysis();
  }, [intent]);

  if (!legal.size) return null;
  const done = result?.status === "evaluated";
  const loading = result?.status === "loading";
  return <section ref={panel} aria-label={played ? "Game move analysis" : "Opening move suggestions"}>
    {onUseLine && !showContinuation && <button className="primary" type="button" onClick={() => setShowContinuation(true)}>
      Build a line with Stockfish
    </button>}
    {!done && <button type="button" disabled={loading} onClick={() => requestAnalysis(analyze, 5500)}>
      {played ? `Analyze ${board.moveNumber()}${board.turn() === "w" ? "." : "..."}${legal.get(played)} with Stockfish` :
        "Suggest moves with Stockfish"}
    </button>}
    {onUseLine && showContinuation && <div>
      <label>Through full move <input type="number" min={board.moveNumber()} max={board.moveNumber() + 7}
        value={Number.isNaN(lastMove) ? "" : lastMove} disabled={loading} onChange={event => {
          setLastMove(event.target.valueAsNumber);
          setResult(null);
        }} onKeyDown={event => { if (event.key === "Enter") event.preventDefault(); }} /></label>
      <button type="button" disabled={loading || !validEnd} onClick={() => requestAnalysis(suggestLine, 12000)}>
        Preview Stockfish continuation
      </button>
    </div>}
    {loading && <p role="status">Checking Stockfish…</p>}
    {result?.status === "busy" && <p role="status">Stockfish is busy. Try again.</p>}
    {result?.status === "unavailable" && <p role="status">Stockfish is unavailable. Try again.</p>}
    {result?.status === "line" && <>
      <p>{result.notation.join(" ")}</p>
      <button type="button" onClick={() => onUseLine(result.moves)}>Use this continuation</button>
    </>}
    {done && <>
      <p>Stockfish · Depth {result.depth} · Scores from White’s side</p>
      <TempoDataTable label="Stockfish move results"
        rows={result.roots.map((root, index) => ({ ...root, best: index === 0 }))}
        rowKey={row => row.move} maxRows={Math.max(1, result.roots.length)}
        columnOrder={["move", "score", "status"]}
        columns={{
          move: { label: "Move", rowHeader: true, render: ({ move, san }) =>
            onUse ? <button type="button" onClick={() => onUse(move)}>Play {san}</button> : san },
          score: { label: "Score", render: row => row.score },
          status: { label: "Status", render: row =>
            [row.best && "Best move", row.move === played && "Played"].filter(Boolean).join(" · ") },
        }} />
    </>}
  </section>;
}
