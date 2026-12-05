import React, { useEffect, useMemo, useState } from "react";
import { api, visibleRead } from "./api.js";
import { mastersResults } from "./opening_explorer.js";

const sourceLabels = {
  stockfish: "Stockfish",
  similar: "Similar moves",
  maia: "Maia",
  lichess: "Lichess rated",
  masters: "Masters",
};
export const analysisSources = { stockfish: true, similar: true, maia: true, lichess: false, masters: false };
const empty = { kind: "empty" };

function useSource(key, enabled, load) {
  const [attempt, retry] = useState(0);
  const [result, setResult] = useState(null);
  useEffect(() => {
    if (!enabled) {
      setResult(null);
      return;
    }
    return visibleRead(async signal => {
      setResult(null);
      try {
        const value = await load(signal);
        if (!signal.aborted) setResult({ key, value });
      } catch {
        if (!signal.aborted) setResult({ key, value: { kind: "unavailable" } });
      }
    }, undefined, { refreshOnReturn: true });
  }, [key, enabled, attempt]);
  return {
    value: enabled ? (result?.key === key ? result.value : { kind: "loading" }) : empty,
    retry: () => retry(n => n + 1),
  };
}

function post(path, data, ms, signal) {
  return api(path, data, AbortSignal.any([signal, AbortSignal.timeout(ms)]), { requireJson: true });
}

function stockfish(reply) {
  return reply.status === "evaluated"
    ? { kind: "ready", moves: reply.lines, label: "Depth " + reply.depth }
    : { kind: reply.status };
}

function similar(reply) {
  return reply.status === "ranked"
    ? { kind: "ready", moves: reply.moves }
    : { kind: reply.status };
}

function score(value) {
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
    case "opponent_to_move": return <li>Similar moves are available on your turn.</li>;
    case "needs_token":
    case "credential_rejected":
      return <li>{value.kind === "needs_token" ? `${label} requires an API token.` : "Lichess rejected the saved token."}{" "}
        <button type="button" onClick={onSettings}>Set up Lichess Explorer</button></li>;
    case "rate_limited": return <li>Lichess is limiting requests.{" "}<button type="button" onClick={retry}>Retry {label}</button></li>;
    default: return <li>{label} {value.kind === "busy" ? "is busy" : "is unavailable"}.{" "}
      <button type="button" onClick={retry}>Retry {label}</button></li>;
  }
}

export function useOpeningAnalysis({ game, route, book, dataset, staleSources, onScopedDatasetChanged, enabled }) {
  const fen = game.fen();
  const bookKey = book ? book.id + "/" + book.color : "";
  const routeKey = JSON.stringify(route.moves);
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
  const stock = useSource(fen, enabled.stockfish && legal.size > 0, async signal =>
    stockfish(await post("openings/engine-moves", { fen, scored: true }, 5500, signal)));
  const matches = useSource(JSON.stringify([dataset, fen, bookKey]), enabled.similar && scopedReads && !similarChanged && Boolean(book), signal =>
    checkDataset("similar", post("openings/similar-moves", {
      dataset, fen, repertoire_id: book.id, color: book.color, other_positions: true,
    }, 1500, signal).then(similar), signal));
  const human = useSource(routeKey, enabled.maia && legal.size > 0, signal => post("openings/maia", route, 9000, signal));
  const community = useSource(JSON.stringify([dataset, fen]), enabled.lichess && scopedReads && !ratedChanged,
    signal => checkDataset("lichess", post("openings/explorer", { dataset, fen }, 5500, signal), signal));
  const masters = useSource(fen, enabled.masters && legal.size > 0, async signal => ({
    kind: "ready",
    moves: [...await mastersResults(fen, legal, AbortSignal.any([signal, AbortSignal.timeout(5000)]))]
      .map(([uci, counts]) => ({ uci, ...counts })),
  }));
  const unavailable = { value: { kind: "dataset_changed" } };
  const sources = { stockfish: stock, similar: similarChanged && enabled.similar && book ? unavailable : matches,
    maia: human, lichess: ratedChanged && enabled.lichess ? unavailable : community, masters };
  return { legal, sources };
}

export function OpeningAnalysis({ data, book, side, next, dataset, onMove, onSettings, enabled, setEnabled }) {
  const [showAll, setShowAll] = useState(false);
  const { legal, sources } = data;
  const { stockfish: stock, similar: matches, maia: human, lichess: community, masters } = sources;
  const color = book?.color ?? side;
  const evaluations = new Map(stock.value.moves?.map(move => [move.first_move, move.score]));
  const distances = new Map(matches.value.moves?.map(move => [move.first_move, move.distance]));
  const rated = new Map(community.value.moves?.map(move => [move.uci, move]));
  const master = new Map(masters.value.moves?.map(move => [move.uci, move]));
  const probabilities = human.value.probabilities ?? {};
  const likely = Object.entries(probabilities).sort((a, b) => b[1] - a[1]).slice(0, 5).map(([uci]) => uci);
  const suggested = [...new Set([...next, ...[...evaluations.keys()].slice(0, 5),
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
    {rows.length > 0 && <div className="line-review-table"><table>
      <thead><tr><th scope="col">Play move</th>
        {enabled.stockfish && <th scope="col">Stockfish · White</th>}
        {enabled.similar && <th scope="col">Repertoire distance</th>}
        {enabled.maia && <th scope="col">Maia 1500 · Move chance</th>}
        {enabled.lichess && <th scope="col">Lichess rated</th>}
        {enabled.masters && <th scope="col">Masters</th>}
      </tr></thead>
      <tbody>{rows.map(uci => <tr key={uci}>
        <th scope="row"><button type="button" onClick={() => onMove(uci)}>{legal.get(uci).san}</button>
          {next.includes(uci) && <small> In book</small>}</th>
        {enabled.stockfish && <td>{score(evaluations.get(uci))}</td>}
        {enabled.similar && <td>{distances.get(uci) ?? "—"}</td>}
        {enabled.maia && <td>{probabilities[uci] === undefined ? "—" : (100 * probabilities[uci]).toFixed(1) + "%"}</td>}
        {enabled.lichess && <td>{rates(rated.get(uci), color)}</td>}
        {enabled.masters && <td>{rates(master.get(uci), color)}</td>}
      </tr>)}</tbody>
    </table></div>}
    {(enabled.lichess || enabled.masters) && <p>Game counts and win / draw / loss for {color === "white" ? "White" : "Black"}.</p>}
    {legal.size > suggested.length && <button type="button" onClick={() => setShowAll(value => !value)}>
      {showAll ? "Show suggested moves" : "Show all legal moves"}
    </button>}
  </section>;
}
