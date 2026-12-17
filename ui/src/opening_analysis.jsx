import React, { useEffect, useMemo, useState } from "react";
import { analysisRead, useAnalysisSource } from "./analysis_source.js";
import { explorerLink, mastersResults } from "./opening_explorer.js";

const sourceLabels = {
  stockfish: "Stockfish",
  similar: "Similar moves",
  maia: "Maia",
  lichess: "Lichess rated",
  masters: "Masters",
};
export const analysisSources = { stockfish: true, similar: true, maia: true, lichess: true, masters: true };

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

function gameTotal(counts) {
  if (!counts || ![counts.white, counts.draws, counts.black].every(n => Number.isSafeInteger(n) && n >= 0)) return null;
  const total = counts.white + counts.draws + counts.black;
  return Number.isSafeInteger(total) ? total : null;
}

function sourceTotal(source) {
  const total = gameTotal(source);
  const sum = (source.moves ?? []).reduce((count, move) => count + (gameTotal(move) ?? Infinity), 0);
  return total !== null && total >= sum ? total : null;
}

function GameResults({ label, counts, total }) {
  const games = gameTotal(counts);
  if (games === null) return <span className="analysis-result"><span>{label}</span><span>—</span></span>;
  const share = total > 0 && total >= games ? ` (${(100 * games / total).toFixed(1)}%)` : "";
  const outcomes = ["white", "draws", "black"].map(kind => games ? 100 * counts[kind] / games : 0);
  const description = outcomes.map(value => value.toFixed(1) + "%").join(" / ");
  return <span className="analysis-result">
    <span className="analysis-result-label">{label} · {games.toLocaleString()} games{share}</span>
    {games > 0 && <span className="analysis-result-bar" title={`White / Draw / Black: ${description}`}>
      {outcomes.map((value, index) => <span key={index} aria-hidden="true" className={["white", "draw", "black"][index]}
        style={{ flexBasis: value + "%" }}>{value >= 12 ? value.toFixed(1) + "%" : ""}</span>)}
      <span className="analysis-result-accessible">White / Draw / Black: {description}</span>
    </span>}
  </span>;
}

function scoreLoss(value, best, side) {
  if (value?.kind !== "centipawns" || best?.kind !== "centipawns") return null;
  const loss = Math.max(0, (side === "white" ? 1 : -1) * (best.white - value.white));
  return (loss ? "−" : "") + (loss / 100).toFixed(2);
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
    kind: "ready", ...await mastersResults(fen, legal, AbortSignal.any([signal, AbortSignal.timeout(5000)])),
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

export function OpeningAnalysis({ data, book, side, next, dataset, onMove, onSettings, enabled, setEnabled, game, selectedMove, gapMode = false, onHighlight, highlightedMove }) {
  const [showAll, setShowAll] = useState(false);
  const [openedLine, openLine] = useState(null);
  const fen = game?.fen();
  useEffect(() => () => onHighlight?.(null), [fen, onHighlight]);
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
  useEffect(() => { if (highlightedMove && !rows.includes(highlightedMove)) onHighlight?.(null); }, [highlightedMove, rows, onHighlight]);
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
    {rows.length > 0 && <div className="analysis-moves" role="list" aria-label="Move candidates">
      {rows.map(uci => {
        const evaluation = evaluations.get(uci)?.score;
        const loss = scoreLoss(evaluation, stock.value.moves?.[0]?.score, side);
        const expanded = openedLine?.fen === fen && openedLine?.move === uci;
        const san = legal.get(uci).san;
        return <div className="analysis-move" role="listitem" key={uci}>
          <button type="button" className="analysis-move-row" data-san={san}
            aria-pressed={gapMode ? selectedMove === uci : undefined}
            onClick={() => { onHighlight?.(null); onMove(uci); }}
            onPointerEnter={() => onHighlight?.(uci)} onPointerLeave={() => onHighlight?.(null)}
            onFocus={() => onHighlight?.(uci)} onBlur={() => onHighlight?.(null)}>
            <span className="analysis-move-summary">
              <strong>{san}{next.includes(uci) && <small> · In book</small>}</strong>
              {enabled.stockfish && <span><small>Stockfish · White</small><span>{score(evaluation)}{loss !== null && <span className="analysis-loss" title="Loss versus best move for side to move"> ({loss})</span>}</span></span>}
              {enabled.maia && <span><small>Maia 1500</small>{probabilities[uci] === undefined ? "—" : (100 * probabilities[uci]).toFixed(1) + "%"}</span>}
              {enabled.similar && distances.has(uci) && <span><small>Repertoire distance</small>{distances.get(uci)}</span>}
            </span>
            {enabled.lichess && <GameResults label="Lichess rated" counts={rated.get(uci)} total={sourceTotal(community.value)} />}
            {enabled.masters && <GameResults label="Masters" counts={master.get(uci)} total={masters.value.total} />}
          </button>
          {enabled.stockfish && game && evaluations.has(uci) && evaluations.size > 1 && <div className="analysis-engine-line">
            <button type="button" aria-expanded={expanded} onClick={() => openLine(expanded ? null : { fen, move: uci })}>Engine line</button>
            {expanded && <EngineVariation game={game} move={uci} other={[...evaluations.keys()].find(move => move !== uci)} />}
          </div>}
        </div>;
      })}
    </div>}
    {enabled.stockfish && <p className="analysis-legend">Stockfish: evaluation for White (loss versus the best move for the side to move).</p>}
    {(enabled.lichess || enabled.masters) && <p className="analysis-legend">Results: White wins / Draws / Black wins. Game share is of all games at this position, when known.</p>}
    {(enabled.lichess || enabled.masters) && game && <a href={explorerLink(game.fen(), color)}
      target="_blank" rel="noreferrer">Open game examples in Lichess Explorer</a>}
    {legal.size > suggested.length && <button type="button" onClick={() => setShowAll(value => !value)}>
      {showAll ? "Show suggested moves" : "Show all legal moves"}
    </button>}
  </section>;
}
