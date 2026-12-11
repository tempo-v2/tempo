import React, { useEffect, useMemo, useRef, useState } from "react";
import { api, visibleRead } from "./api.js";
import { explorerLink, mastersResults } from "./opening_explorer.js";

const sourceLabels = {
  stockfish: "Stockfish",
  similar: "Similar moves",
  maia: "Maia",
  lichess: "Lichess rated",
  masters: "Masters",
};
export const analysisSources = { stockfish: true, similar: true, maia: true, lichess: true, masters: true };
const empty = { kind: "empty" };

export function useAnalysisSource(key, enabled, load) {
  const [attempt, retry] = useState(0);
  const [result, setResult] = useState(null);
  const delivery = useRef(null);
  useEffect(() => {
    if (!enabled) {
      setResult(null);
      return;
    }
    return visibleRead(async signal => {
      setResult(null);
      await new Promise(resolve => {
        const timer = setTimeout(resolve, 110);
        signal.addEventListener("abort", () => { clearTimeout(timer); resolve(); }, { once: true });
      });
      while (delivery.current) {
        await delivery.current;
        if (signal.aborted) return;
      }
      if (signal.aborted) return;
      const pending = Promise.resolve().then(() => load(signal));
      delivery.current = pending.then(() => {}, () => {});
      const settled = delivery.current;
      try {
        const value = await pending;
        if (!signal.aborted) setResult({ key, value });
      } catch {
        if (!signal.aborted) setResult({ key, value: { kind: "unavailable" } });
      } finally {
        if (delivery.current === settled) delivery.current = null;
      }
    }, undefined, { refreshOnReturn: true });
  }, [key, enabled, attempt]);
  return {
    value: enabled ? (result?.key === key ? result.value : { kind: "loading" }) : empty,
    retry: () => retry(n => n + 1),
  };
}

export function analysisRead(path, data, ms, signal) {
  return api(path, data, AbortSignal.any([signal, AbortSignal.timeout(ms)]), { requireJson: true });
}

function stockfish(reply) {
  return reply.status === "evaluated" && Array.isArray(reply.lines)
    ? { kind: "ready", moves: reply.lines.filter(line => line?.score &&
      (line.score.kind === "mate" || Number.isFinite(line.score.white))), label: "Depth " + reply.depth }
    : { kind: reply.status };
}

function similar(reply) {
  return reply.status === "ranked" && Array.isArray(reply.moves)
    ? { kind: "ready", moves: reply.moves, coverage: reply.coverage, nearbyDistance: reply.nearby_distance }
    : { kind: reply.status };
}

export function score(value) {
  if (!value) return "—";
  if (value.kind === "mate") return `${value.winner === "white" ? "White" : "Black"} mates in ${value.moves}`;
  return new Intl.NumberFormat(undefined, {
    signDisplay: "exceptZero", minimumFractionDigits: 2, maximumFractionDigits: 2,
  }).format(value.white / 100);
}

function rates(counts, color) {
  if (!counts) return "—";
  const total = counts.white + counts.black + counts.draws;
  if (!total) return "0 games";
  const wins = counts[color];
  return total.toLocaleString() + " · " + [wins, counts.draws, total - wins - counts.draws]
    .map(n => (100 * n / total).toFixed(1) + "%").join(" / ");
}

function SourceStatus({ source, state, onSettings }) {
  const { value, retry } = state;
  const label = sourceLabels[source];
  switch (value.kind) {
    case "empty": return null;
    case "loading": return <li role="status">Checking {label}…</li>;
    case "ready": return value.label ? <li>{label} · {value.label}</li> : null;
    case "terminal": return null;
    case "dataset_changed": return <li role="status">The Tempo profile changed for {label}. Reopen Tempo to use this source.</li>;
    case "withheld": return <li>Saved replies are hidden during your active Study exercise.</li>;
    case "opponent_to_move": return <li>Similar moves are available on your turn.</li>;
    case "needs_token":
    case "credential_rejected":
      return <li>{value.kind === "needs_token" ? `${label} requires an API token.` : "Lichess rejected the saved token."}{" "}
        {onSettings ? <button type="button" onClick={onSettings}>Set up Lichess Explorer</button> : "Set the token in Settings."}</li>;
    case "rate_limited": return <li>Lichess is limiting requests.{" "}<button type="button" onClick={retry}>Retry {label}</button></li>;
    default: return <li>{label} {value.kind === "busy" ? "is busy" : "is unavailable"}.{" "}
      <button type="button" onClick={retry}>Retry {label}</button></li>;
  }
}

export function useOpeningAnalysis({ game, route, book, dataset, staleSources, onScopedDatasetChanged,
  enabled, allRepertoires = false, allRatedMoves = false }) {
  const fen = game.fen();
  const bookKey = book ? book.id + "/" + book.color : "";
  const routeKey = JSON.stringify([route.fen, route.moves]);
  const legal = useMemo(() => new Map(game.moves({ verbose: true }).map(move =>
    [move.lan, { san: move.san, castle: move.isKingsideCastle() || move.isQueensideCastle() }])), [game]);
  const scopedReads = Boolean(dataset) && legal.size > 0;
  const similarChanged = Boolean(dataset && staleSources?.similar === dataset);
  const ratedChanged = Boolean(dataset && staleSources?.lichess === dataset);
  async function checkDataset(source, read, signal) {
    const result = await read;
    if (result.kind === "dataset_changed" && !signal.aborted) onScopedDatasetChanged(source, dataset);
    return result;
  }
  const stock = useAnalysisSource(fen, enabled.stockfish && legal.size > 0, async signal =>
    stockfish(await analysisRead("openings/engine-moves", { fen, scored: true }, 5500, signal)));
  const matches = useAnalysisSource(JSON.stringify([dataset, fen, bookKey, allRepertoires]), enabled.similar && scopedReads && !similarChanged && Boolean(book), signal =>
    checkDataset("similar", analysisRead("openings/similar-moves", {
      dataset, fen, repertoire_id: book.id, color: book.color, other_positions: true,
      ...(allRepertoires ? { all_repertoires: true } : {}),
    }, 1500, signal).then(similar), signal));
  const human = useAnalysisSource(routeKey, enabled.maia && legal.size > 0, signal => analysisRead("openings/maia", route, 9000, signal));
  const community = useAnalysisSource(JSON.stringify([dataset, fen, allRatedMoves]), enabled.lichess && scopedReads && !ratedChanged,
    signal => checkDataset("lichess", analysisRead("openings/explorer",
      { dataset, fen, ...(allRatedMoves ? { all_moves: true } : {}) }, 5500, signal), signal));
  const masters = useAnalysisSource(fen, enabled.masters && legal.size > 0, async signal => ({
    kind: "ready",
    moves: [...await mastersResults(fen, legal, AbortSignal.any([signal, AbortSignal.timeout(5000)]))]
      .map(([uci, counts]) => ({ uci, ...counts })),
  }));
  const unavailable = { value: { kind: "dataset_changed" } };
  const sources = { stockfish: stock, similar: similarChanged && enabled.similar && book ? unavailable : matches,
    maia: human, lichess: ratedChanged && enabled.lichess ? unavailable : community, masters };
  return { legal, sources };
}

function engineLine(game, moves) {
  if (!game) return moves.join(" ");
  const copy = new game.constructor(game.fen());
  try { return moves.map(move => copy.move(move).san).join(" "); }
  catch { return ""; }
}

function nearbyRecommendation(stock, matches, next, side) {
  const saved = matches.coverage;
  const roots = stock.moves?.slice(0, 5) ?? [];
  if (saved?.kind !== "saved" || !next.includes(saved.first_move) || !roots.length) return null;
  const best = roots[0].score;
  const acceptable = new Set(roots.filter(({ score }) => {
    if (score.kind !== best.kind) return false;
    if (best.kind === "mate") return score.winner === best.winner && score.moves === best.moves;
    const difference = best.white - score.white;
    return (side === "white" ? difference : -difference) <= 30;
  }).map(line => line.first_move));
  return matches.moves?.find(move => acceptable.has(move.first_move))?.first_move ?? null;
}

function EngineVariation({ game, move, other }) {
  const fen = game.fen();
  const result = useAnalysisSource(JSON.stringify([fen, move, other]), true, signal =>
    analysisRead("openings/engine-moves", { fen, roots: [move, other] }, 5500, signal)
      .then(reply => ({ ...reply, kind: reply.status })));
  const variation = result.value.lines?.find(line => line.first_move === move)?.variation;
  if (Array.isArray(variation) && variation.length <= 5 && variation[0] === move) {
    const notation = engineLine(game, variation);
    if (notation) return <span>{notation}</span>;
  }
  if (result.value.kind === "loading") return <span role="status">Checking variation…</span>;
  return <button type="button" onClick={result.retry}>Retry variation</button>;
}

export function OpeningAnalysis({ data, book, side, next, dataset, onMove, onSettings, enabled, setEnabled, game, selectedMove, gapMode = false }) {
  const [showAll, setShowAll] = useState(false);
  const [openedLine, openLine] = useState(null);
  const { legal, sources } = data;
  const { stockfish: stock, similar: matches, maia: human, lichess: community, masters } = sources;
  const color = book?.color ?? side;
  const evaluations = new Map(stock.value.moves?.map(move => [move.first_move, move]));
  const distances = new Map(matches.value.moves?.map(move => [move.first_move, move.distance]));
  const rated = new Map(community.value.moves?.map(move => [move.uci, move]));
  const master = new Map(masters.value.moves?.map(move => [move.uci, move]));
  const recommendation = gapMode ? null : nearbyRecommendation(stock.value, matches.value, next, side);
  const probabilities = human.value.probabilities ?? {};
  const likely = Object.entries(probabilities).sort((a, b) => b[1] - a[1]).slice(0, 5).map(([uci]) => uci);
  const suggested = [...new Set([...(selectedMove ? [selectedMove] : []), ...next, ...[...evaluations.keys()].slice(0, 5),
    ...likely, ...[...distances.keys()].slice(0, 5), ...[...rated.keys()].slice(0, 5),
    ...[...master.keys()].slice(0, 5)])].filter(uci => legal.has(uci));
  const rows = showAll ? [...new Set([...suggested, ...legal.keys()])] : suggested;
  return <section aria-label="Move analysis" className="opening-analysis">
    <h2>Move analysis</h2>
    <div className="controls" role="group" aria-label="Analysis sources">
      {Object.entries(sourceLabels).map(([source, label]) => <label key={source}>
        <input type="checkbox" checked={enabled[source]}
          onChange={event => setEnabled({ ...enabled, [source]: event.target.checked })} /> {label}
      </label>)}
    </div>
    {enabled.similar && !book && <p>Choose a repertoire to see similar moves.</p>}
    {!dataset && enabled.lichess && <p role="status">Lichess rated is available after Tempo verifies the profile.</p>}
    <ul className="analysis-status">{Object.entries(sources).map(([source, state]) =>
      <SourceStatus key={source} source={source} state={state} onSettings={onSettings} />)}</ul>
    {legal.has(recommendation) && <p><strong>Suggested move · {legal.get(recommendation).san}</strong>{" "}
      Closest saved match among Stockfish’s top five moves within 0.30 of its best score or preserving its best mate.</p>}
    {rows.length > 0 && <div className="line-review-table"><table>
      <thead><tr><th scope="col">Play move</th>
        {enabled.stockfish && <th scope="col">Stockfish · White</th>}
        {enabled.similar && <th scope="col">Repertoire distance</th>}
        {enabled.maia && <th scope="col">Maia 1500 · Move chance</th>}
        {enabled.lichess && <th scope="col">Lichess rated</th>}
        {enabled.masters && <th scope="col">Masters</th>}
      </tr></thead>
      <tbody>{rows.map(uci => <tr key={uci}>
        <th scope="row"><button type="button" aria-pressed={gapMode ? selectedMove === uci : undefined}
          onClick={() => onMove(uci)}>{legal.get(uci).san}</button>
          {next.includes(uci) && <small> In book</small>}</th>
        {enabled.stockfish && <td>{score(evaluations.get(uci)?.score)}
          {game && evaluations.has(uci) && evaluations.size > 1 && <div>
            <button type="button" aria-expanded={openedLine?.fen === game.fen() && openedLine.move === uci}
              onClick={() => openLine(openedLine?.fen === game.fen() && openedLine.move === uci ? null : { fen: game.fen(), move: uci })}>
              Engine line
            </button>
            {openedLine?.fen === game.fen() && openedLine.move === uci && <EngineVariation
              game={game} move={uci} other={[...evaluations.keys()].find(move => move !== uci)} />}
          </div>}
        </td>}
        {enabled.similar && <td>{distances.get(uci) ?? "—"}</td>}
        {enabled.maia && <td>{probabilities[uci] === undefined ? "—" : (100 * probabilities[uci]).toFixed(1) + "%"}</td>}
        {enabled.lichess && <td>{rates(rated.get(uci), color)}</td>}
        {enabled.masters && <td>{rates(master.get(uci), color)}</td>}
      </tr>)}</tbody>
    </table></div>}
    {(enabled.lichess || enabled.masters) && <p>Game counts and win / draw / loss for {color === "white" ? "White" : "Black"}.</p>}
    {(enabled.lichess || enabled.masters) && game && <a href={explorerLink(game.fen(), color)}
      target="_blank" rel="noreferrer">Open game examples in Lichess Explorer</a>}
    {legal.size > suggested.length && <button type="button" onClick={() => setShowAll(value => !value)}>
      {showAll ? "Show suggested moves" : "Show all legal moves"}
    </button>}
  </section>;
}
