import React, { useEffect, useMemo, useRef, useState } from "react";
import { api } from "./api.js";
import { explorerLink, mastersResults } from "./opening_explorer.js";

const topCount = 5;
const maxLoss = 30;
const timeout = (controller, ms) => AbortSignal.any([controller.signal, AbortSignal.timeout(ms)]);

function evaluation(score) {
  if (!score) return "—";
  if (score.kind === "mate") return `${score.winner === "white" ? "White" : "Black"} mates in ${score.moves}`;
  return new Intl.NumberFormat(undefined, {
    signDisplay: "exceptZero", minimumFractionDigits: 2, maximumFractionDigits: 2,
  }).format(score.white / 100);
}

function closeToBest(score, best, color) {
  if (score.kind !== best.kind) return false;
  if (best.kind === "mate") return score.winner === best.winner && score.moves === best.moves;
  const difference = best.white - score.white;
  return (color === "white" ? difference : -difference) <= maxLoss;
}

function gameResults(result, color) {
  if (!result) return "—";
  const total = result.white + result.draws + result.black;
  if (!total) return "0 games";
  const loss = result[color === "white" ? "black" : "white"];
  const percentages = [result[color], result.draws, loss].map(n => (100 * n / total).toFixed(1) + "%");
  return `${total.toLocaleString()} · ${percentages.join(" / ")}`;
}

export function LineMoveReview({ board, label, saved, dataset, repertoire, color, onUse }) {
  const fen = board.fen();
  const legal = useMemo(() => new Map(board.moves({ verbose: true })
    .map(move => [move.lan, { san: move.san, castle: move.isKingsideCastle() || move.isQueensideCastle() }])), [board]);
  const [engine, setEngine] = useState(null);
  const [similarity, setSimilarity] = useState(null);
  const [masters, setMasters] = useState(null);
  const [engineRetry, setEngineRetry] = useState(0);
  const [similarityRetry, setSimilarityRetry] = useState(0);
  const mastersRequest = useRef(null);

  useEffect(() => {
    const request = new AbortController();
    const hide = () => {
      if (document.hidden && !request.signal.aborted) {
        request.abort();
        setEngine(current => current ?? { status: "unavailable" });
      }
    };
    document.addEventListener("visibilitychange", hide);
    setEngine(null);
    if (document.hidden) hide();
    else api("openings/engine-moves", { fen, scored: true }, timeout(request, 5500), { requireJson: true })
      .then(reply => { if (!request.signal.aborted) setEngine(reply); })
      .catch(() => { if (!request.signal.aborted) setEngine({ status: "unavailable" }); });
    return () => {
      request.abort();
      document.removeEventListener("visibilitychange", hide);
    };
  }, [fen, engineRetry]);

  useEffect(() => {
    if (!dataset) return;
    const request = new AbortController();
    const hide = () => {
      if (document.hidden && !request.signal.aborted) {
        request.abort();
        setSimilarity(current => current ?? { status: "unavailable" });
      }
    };
    document.addEventListener("visibilitychange", hide);
    setSimilarity(null);
    if (document.hidden) hide();
    else api("openings/similar-moves", { dataset, fen, repertoire_id: repertoire, color, other_positions: true },
      timeout(request, 1500), { requireJson: true })
      .then(reply => { if (!request.signal.aborted) setSimilarity(reply); })
      .catch(() => { if (!request.signal.aborted) setSimilarity({ status: "unavailable" }); });
    return () => {
      request.abort();
      document.removeEventListener("visibilitychange", hide);
    };
  }, [dataset, fen, repertoire, color, similarityRetry]);

  useEffect(() => {
    const hide = () => {
      if (document.hidden && mastersRequest.current) {
        mastersRequest.current.abort();
        setMasters({ error: true });
      }
    };
    document.addEventListener("visibilitychange", hide);
    return () => {
      mastersRequest.current?.abort();
      document.removeEventListener("visibilitychange", hide);
    };
  }, []);

  async function loadMasters() {
    if (mastersRequest.current) return;
    const request = new AbortController();
    mastersRequest.current = request;
    setMasters({ pending: true });
    try {
      const results = await mastersResults(fen, legal, timeout(request, 5000));
      if (!request.signal.aborted) setMasters({ results });
    } catch {
      if (!request.signal.aborted) setMasters({ error: true });
    } finally {
      mastersRequest.current = null;
    }
  }

  const scores = engine?.status === "evaluated" ? engine.lines : [];
  const top = scores.slice(0, topCount);
  const approved = top.filter(({ score }) => closeToBest(score, scores[0].score, color))
    .map(({ first_move }) => first_move);
  const familiar = similarity?.status === "ranked" ? similarity.moves : [];
  const scoreByMove = new Map(scores.map(({ first_move, score }) => [first_move, score]));
  const distanceByMove = new Map(familiar.map(({ first_move, distance }) => [first_move, distance]));
  const recommended = similarity?.coverage?.kind === "saved" && similarity.coverage.first_move === saved
    ? familiar.find(({ first_move }) => approved.includes(first_move))?.first_move
    : undefined;
  const shown = new Set([saved, ...(recommended ? [recommended] : []), ...top.map(line => line.first_move), ...familiar.slice(0, 5).map(move => move.first_move)]);

  return <section className="line-move-review" aria-label="Move review">
    <h3>Review {label}</h3>
    {!engine && <p role="status">Checking Stockfish…</p>}
    {engine?.status === "evaluated" && <p>{engine.engine} · Depth {engine.depth} · Scores from White’s side</p>}
    {engine && !scores.length && <p>Stockfish {engine.status === "busy" ? "is busy" : "unavailable"}.{" "}
      <button type="button" onClick={() => setEngineRetry(n => n + 1)}>Retry Stockfish</button></p>}
    {dataset && !similarity && <p role="status">Looking for other repertoire positions…</p>}
    {!dataset && <p>Repertoire matches unavailable.</p>}
    {similarity?.status === "dataset_changed" && <p role="status">The Tempo profile changed. Reopen Tempo to find repertoire matches.</p>}
    {dataset && similarity && !["ranked", "dataset_changed"].includes(similarity.status) && <p>Repertoire matches unavailable.{" "}
      <button type="button" onClick={() => setSimilarityRetry(n => n + 1)}>Retry repertoire matches</button></p>}
    {similarity?.coverage?.kind === "conflict" && <p>This position has an unresolved repertoire conflict.</p>}
    {recommended && <p><strong>Suggested move · {legal.get(recommended)?.san}</strong><br />
      Closest repertoire match among Stockfish’s top five.
      {scores[0].score.kind === "mate" ? " Preserves the same mate result." : " Within 0.30 of its best score."}</p>}
    {scores.length > 0 && similarity?.status === "ranked" && !recommended && <p>No repertoire match close enough to Stockfish’s best move.</p>}
    <div className="line-review-table">
      <table>
        <thead><tr><th scope="col">Move</th><th scope="col">Stockfish</th><th scope="col">Repertoire distance</th>
          <th scope="col">Masters games · Win / draw / loss</th></tr></thead>
        <tbody>{[...shown].map(uci => <tr key={uci}>
          <th scope="row">{legal.get(uci)?.san}{uci === saved ? " (saved)" : uci === recommended ? " (suggested)" : ""}</th>
          <td>{evaluation(scoreByMove.get(uci))}</td>
          <td>{distanceByMove.get(uci) ?? "—"}</td>
          <td>{gameResults(masters?.results?.get(uci), color)}</td>
        </tr>)}</tbody>
      </table>
    </div>
    <p>Lower distance means a closer match to another saved position. Game results show how games ended for {color === "white" ? "White" : "Black"}.</p>
    <div className="controls">
      {!masters?.results && <button type="button" onClick={loadMasters} disabled={masters?.pending}>
        {masters?.pending ? "Loading Masters games…" : masters?.error ? "Retry Masters games" : "Load Masters games"}
      </button>}
      <a href={explorerLink(fen, color)} target="_blank" rel="noreferrer">Open Lichess Explorer</a>
    </div>
    {masters?.error && <p role="status">Masters results unavailable. You can open this position on Lichess.</p>}
    {masters?.results && <p>Masters results via Lichess. Sign in on Lichess to compare rated games and play through examples.</p>}
    {recommended && recommended !== saved && <button type="button" onClick={() => onUse(recommended)}>
      Preview {legal.get(recommended)?.san} instead
    </button>}
  </section>;
}
