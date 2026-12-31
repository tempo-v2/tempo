import React, { useEffect, useMemo, useRef, useState } from "react";
import { readSource } from "./view_lifetime.js";
import { analysisRead, useAnalysisSource, useWorkspaceDisclosure } from "./analysis_source.js";
import { explorerLink, gameTotal, mastersResults, positionGameTotal } from "./opening_explorer.js";

const sourceLabels = {
  stockfish: "Stockfish",
  similar: "Similar moves",
  maia: "Maia",
  lichess: "Lichess rated",
  masters: "Masters",
};

function stockfish(reply) {
  return reply.status === "evaluated" && Array.isArray(reply.lines)
    ? { kind: "ready", depth: reply.depth, moves: reply.lines.filter(line => line?.score &&
      (line.score.kind === "mate" || Number.isFinite(line.score.white))) }
    : { kind: reply.status };
}

// One bounded delivery; each complete depth replaces the previous score set.
async function streamStockfish(fen, deadline, publish) {
  let latest = null;
  let reader;
  try {
    const response = await fetch("/api/openings/engine-moves", {
      method: "POST", signal: deadline, headers: { "Content-Type": "application/json", Accept: "application/x-ndjson" },
      body: JSON.stringify({ fen, move_analysis: true }),
    });
    deadline.throwIfAborted();
    if (!response.ok) throw new Error("Stockfish unavailable");
    if (response.headers.get("content-type")?.split(";")[0].trim() !== "application/x-ndjson") {
      return { kind: "unavailable" };
    }
    reader = response.body.getReader();
    const decoder = new TextDecoder("utf-8", { fatal: true });
    let buffer = "", bytes = 0, frameBytes = 0;
    while (true) {
      const { done, value } = await reader.read();
      deadline.throwIfAborted();
      if (done) break;
      bytes += value.byteLength;
      if (bytes > 7 * (65536 + 1)) throw new Error("Oversized analysis");
      for (let start = 0; start < value.length;) {
        const newline = value.indexOf(10, start);
        const end = newline === -1 ? value.length : newline;
        frameBytes += end - start;
        if (frameBytes > 65536) throw new Error("Oversized analysis frame");
        buffer += decoder.decode(value.subarray(start, end), { stream: newline === -1 });
        if (newline === -1) break;
        const frame = stockfish(JSON.parse(buffer));
        buffer = "";
        frameBytes = 0;
        start = end + 1;
        if (frame.kind !== "ready") return latest ? { ...latest, pending: false, incomplete: true } : frame;
        if (!Number.isInteger(frame.depth) || frame.depth < 8 || frame.depth > 20 ||
            frame.depth % 2 || frame.depth <= (latest?.depth ?? 0)) throw new Error("Invalid analysis depth");
        latest = { ...frame, pending: frame.depth < 20 };
        publish(latest);
        if (!latest.pending) return latest;
      }
    }
  } catch (error) {
    if (deadline.aborted) throw error;
  } finally {
    if (reader) await reader.cancel().catch(() => {});
  }
  return latest ? { ...latest, pending: false, incomplete: true } : { kind: "unavailable" };
}

// Only Maia and Similar moves opt in. The visible read owns the whole loop,
// including backoff. Each attempt gets a fresh transport deadline.
function retryTransient(read) {
  return async (signal, publish) => {
    let delay = 1000;
    while (!signal.aborted) {
      let value;
      try {
        value = await read(signal);
      } catch (error) {
        if (signal.aborted || (error?.status >= 400 && error.status < 500 &&
            error.status !== 408 && error.status !== 429)) throw error;
        value = { kind: "unavailable" };
      }
      if (signal.aborted || (value.kind !== "busy" && value.kind !== "unavailable")) return value;
      publish({ ...value, retrying: true });
      await new Promise(resolve => {
        function finish() {
          clearTimeout(timer);
          signal.removeEventListener("abort", finish);
          resolve();
        }
        const timer = setTimeout(finish, delay);
        signal.addEventListener("abort", finish, { once: true });
      });
      delay = Math.min(8000, delay * 2);
    }
  };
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

function GameResults({ label, counts, total }) {
  const games = gameTotal(counts);
  if (!games) return <span className="analysis-source-cell">
    <span className="analysis-source-label" aria-hidden="true">{label}</span>
    <span className="analysis-missing"><span className="analysis-result-accessible">{label}: </span>—</span>
  </span>;
  const share = total > 0 && total >= games ? ` (${(100 * games / total).toFixed(1)}%)` : "";
  const outcomes = ["white", "draws", "black"].map(kind => 100 * counts[kind] / games);
  const description = outcomes.map(value => value.toFixed(1) + "%").join(" / ");
  return <span className="analysis-source-cell">
    <span className="analysis-source-label" aria-hidden="true">{label}</span>
    <span className="analysis-result">
    <span className="analysis-result-count"><span className="analysis-result-accessible">{label}: </span><span className="analysis-result-label">{games.toLocaleString()} games{share}</span></span>
    <span className="analysis-result-bar" title={`White / Draw / Black: ${description}`}>
      {outcomes.map((value, index) => <span key={index} aria-hidden="true" className={["white", "draw", "black"][index]}
        style={{ flexBasis: value + "%" }}><span>{value.toFixed(1)}%</span></span>)}
      <span className="analysis-result-accessible">White / Draw / Black: {description}</span>
    </span>
    </span>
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
    case "ready": return source === "stockfish" && Number.isInteger(value.depth)
      ? <li role="status">Stockfish depth {value.depth}/20{value.pending ? " · Analyzing…" : value.incomplete ? " · Analysis interrupted" : ""}{value.incomplete && <>{" "}<button type="button" onClick={retry}>Retry Stockfish</button></>}</li>
      : <li role="status">{source === "similar" && value.moves?.length ? "Similar positions available" : label + " ready"}</li>;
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
      {value.retrying && "Retrying automatically… "}
      <button type="button" onClick={retry}>Retry {label}</button></li>;
  }
}

export function useOpeningAnalysis({ game, route, book, dataset, staleSources, onScopedDatasetChanged,
  active = true, pauseEngine = false, allRepertoires = false, allRatedMoves = false }) {
  const fen = game.fen();
  const bookKey = book ? book.id + "/" + book.color : "";
  const routeKey = JSON.stringify([route.fen, route.moves]);
  const legal = useMemo(() => new Map(game.moves({ verbose: true }).map(move =>
    [move.lan, { san: move.san, castle: move.isKingsideCastle() || move.isQueensideCastle() }])), [game]);
  const playable = active && legal.size > 0;
  const scopedReads = Boolean(dataset) && playable;
  const similarChanged = Boolean(dataset && staleSources?.similar === dataset);
  const ratedChanged = Boolean(dataset && staleSources?.lichess === dataset);
  async function checkDataset(source, read, signal) {
    const result = await read;
    if (result.kind === "dataset_changed" && !signal.aborted) onScopedDatasetChanged(source, dataset);
    return result;
  }
  const stock = useAnalysisSource(fen, playable, (signal, publish) =>
    readSource("analysis/stockfish", signal, 91000, active => streamStockfish(fen, active, publish)), pauseEngine);
  const disclosure = useWorkspaceDisclosure(scopedReads && !similarChanged && Boolean(book));
  const matches = useAnalysisSource(JSON.stringify([dataset, fen, bookKey, allRepertoires, disclosure]), disclosure !== null, retryTransient(signal =>
    checkDataset("similar", analysisRead("openings/similar-moves", {
      dataset, fen, repertoire_id: book.id, color: book.color, other_positions: true,
      ...(allRepertoires ? { all_repertoires: true } : {}),
    }, 1500, signal).then(similar), signal)));
  const human = useAnalysisSource(routeKey, playable,
    retryTransient(signal => analysisRead("openings/maia", route, 9000, signal)));
  const community = useAnalysisSource(JSON.stringify([dataset, fen, allRatedMoves]), scopedReads && !ratedChanged,
    signal => checkDataset("lichess", analysisRead("openings/explorer",
      { dataset, fen, ...(allRatedMoves ? { all_moves: true } : {}) }, 5500, signal), signal));
  const masters = useAnalysisSource(fen, playable, async signal => ({
    kind: "ready", ...await readSource("analysis/masters", signal, 5000, active => mastersResults(fen, legal, active)),
  }));
  const unavailable = { value: { kind: "dataset_changed" } };
  const sources = { stockfish: stock, similar: similarChanged && active && book ? unavailable : matches,
    maia: human, lichess: ratedChanged && active ? unavailable : community, masters };
  return { legal, sources };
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

export function OpeningAnalysis({ data, book, side, practiceColor, next, dataset, onMove, onSettings, game, selectedMove, playedMove, gapMode = false, onHighlight, highlightedMove }) {
  const [showAll, setShowAll] = useState(false);
  const candidateList = useRef(null);
  const pointerIntents = useRef(new Map());
  const releasedIntents = useRef(new Map());
  useEffect(() => {
    // Release/cancel can occur outside a row. Keep active contacts and
    // at most one released primary contact per pointer type until its click
    // or the next press of that type.
    function pressed(event) {
      if (!candidateList.current?.contains(event.target)) pointerIntents.current.delete(event.pointerId);
      if (event.isPrimary !== false) releasedIntents.current.delete(event.pointerType);
    }
    function released(event) {
      const intent = pointerIntents.current.get(event.pointerId);
      pointerIntents.current.delete(event.pointerId);
      if (!intent) return;
      releasedIntents.current.delete(intent.pointerType);
      if (candidateList.current?.contains(event.target)) releasedIntents.current.set(intent.pointerType, intent);
    }
    function cancelled(event) {
      pointerIntents.current.delete(event.pointerId);
      const intent = releasedIntents.current.get(event.pointerType);
      if (intent?.pointerId === event.pointerId) releasedIntents.current.delete(event.pointerType);
    }
    function clear() {
      pointerIntents.current.clear();
      releasedIntents.current.clear();
    }
    window.addEventListener("blur", clear);
    document.addEventListener("pointerdown", pressed, true);
    document.addEventListener("pointerup", released, true);
    document.addEventListener("pointercancel", cancelled, true);
    return () => {
      document.removeEventListener("pointerdown", pressed, true);
      document.removeEventListener("pointerup", released, true);
      document.removeEventListener("pointercancel", cancelled, true);
      window.removeEventListener("blur", clear);
      clear();
    };
  }, []);
  const activeHighlight = useRef({ hover: null, focus: null });
  const fen = game?.fen();
  useEffect(() => () => {
    activeHighlight.current = { hover: null, focus: null };
    onHighlight?.(null);
  }, [fen, onHighlight]);
  function highlight(kind, move, entering) {
    const current = activeHighlight.current;
    const other = kind === "hover" ? "focus" : "hover";
    if (entering) {
      current[kind] = move;
      onHighlight?.(move);
    } else if (current[kind] === move) {
      current[kind] = null;
      onHighlight?.(current[other]);
    }
  }
  const { legal, sources } = data;
  const { stockfish: stock, similar: matches, maia: human, lichess: community, masters } = sources;
  const color = practiceColor ?? book?.color;
  const primarySort = !color || color === side ? "stockfish" : "maia";
  const evaluations = new Map(stock.value.moves?.map(move => [move.first_move, move]));
  const distances = new Map(matches.value.moves?.map(move => [move.first_move, move.distance]));
  const rated = new Map(community.value.moves?.map(move => [move.uci, move]));
  const ratedTotal = positionGameTotal(community.value);
  const master = new Map(masters.value.moves?.map(move => [move.uci, move]));
  const recommendation = gapMode || stock.value.pending || stock.value.incomplete
    ? null : nearbyRecommendation(stock.value, matches.value, next, side);
  const probabilities = human.value.probabilities ?? {};
  const likely = Object.entries(probabilities).sort((a, b) => b[1] - a[1]).slice(0, 5).map(([uci]) => uci);
  const suggested = [...new Set([...(selectedMove ? [selectedMove] : []), ...(playedMove ? [playedMove] : []), ...next, ...[...evaluations.keys()].slice(0, 5),
    ...likely, ...[...distances.keys()].slice(0, 5), ...[...rated.keys()].slice(0, 5),
    ...[...master.keys()].slice(0, 5)])].filter(uci => legal.has(uci));
  const ranks = new Map([...evaluations.keys()].map((uci, index) => [uci, index]));
  const rows = (showAll ? [...new Set([...suggested, ...legal.keys()])] : suggested).sort((a, b) => {
    // The server ranks complete root sets from the side-to-move perspective,
    // including mate distance. Unknown values follow known ones.
    const engineRank = uci => ranks.get(uci) ?? Infinity;
    const probability = uci => Number.isFinite(probabilities[uci]) ? probabilities[uci] : -Infinity;
    const byEngine = engineRank(a) - engineRank(b);
    const byMaia = probability(b) - probability(a);
    return primarySort === "stockfish" ? (byEngine || byMaia) : (byMaia || byEngine);
  });
  useEffect(() => {
    const current = activeHighlight.current;
    if (current.hover && !rows.includes(current.hover)) current.hover = null;
    if (current.focus && !rows.includes(current.focus)) current.focus = null;
    if (highlightedMove && !rows.includes(highlightedMove)) onHighlight?.(current.hover ?? current.focus);
  }, [highlightedMove, rows, onHighlight]);
  return <section aria-label="Move analysis" className="opening-analysis">
    {!book && <p>Choose a repertoire to see similar moves.</p>}
    {!dataset && <p role="status">Lichess rated is available after Tempo verifies the profile.</p>}
    <ul className="analysis-status" aria-label="Analysis sources">{Object.entries(sources).map(([source, state]) =>
      <SourceStatus key={source} source={source} state={state} onSettings={onSettings} />)}</ul>
    {legal.has(recommendation) && <p><strong>Suggested move · {legal.get(recommendation).san}</strong>{" "}
      Closest saved match among Stockfish’s top five moves within 0.30 of its best score or preserving its best mate.</p>}
    {rows.length > 0 && <div className="analysis-table">
      <div className="analysis-candidate-header" aria-hidden="true" data-primary-sort={primarySort}>
        <span>Move</span>
        <span title="White’s evaluation; best for the side to move sorts first">Stockfish{primarySort === "stockfish" && " ▾"}</span>
        <span title="Loss relative to the best move for the side to move">Δ</span>
        <span title="Maia move probability, highest first on the opponent’s turn">Maia{primarySort === "maia" && " ▾"}</span>
        <span title="Repertoire distance">Distance</span>
        <span className="analysis-source-header">Lichess rated</span>
        <span className="analysis-source-header">Masters</span>
      </div>
      <span className="analysis-result-accessible">
        Sorted by {primarySort === "stockfish" ? "Stockfish ranking for the side to move" : "Maia probability, highest first"}.
      </span>
      <div ref={candidateList} className="analysis-moves" role="list" aria-label="Move candidates">
        {rows.map(uci => {
          const evaluation = evaluations.get(uci)?.score;
          const loss = scoreLoss(evaluation, stock.value.moves?.[0]?.score, side);
          const san = legal.get(uci).san;
          return <div className="analysis-move" role="listitem" key={uci}>
            <button type="button" className="analysis-move-row" data-san={san}
              aria-pressed={gapMode ? selectedMove === uci : undefined}
              onPointerDown={event => {
                if (event.isPrimary !== false) {
                  pointerIntents.current.set(event.pointerId, {
                    fen, uci, pointerId: event.pointerId, pointerType: event.pointerType,
                  });
                } else {
                  pointerIntents.current.delete(event.pointerId);
                }
              }}
              onClick={event => {
                // A streaming update may move a different row under the pointer.
                // Keyboard and assistive-technology activation do not require a pointer.
                if (event.detail > 0) {
                  const pointerId = event.nativeEvent.pointerId;
                  const releases = [...releasedIntents.current.values()];
                  // A legacy MouseEvent cannot identify overlapping releases.
                  // Discard the ambiguous gestures; further pointer clicks need
                  // a matching release before they can select a candidate.
                  if (pointerId === undefined && releases.length > 1) {
                    releasedIntents.current.clear();
                    return;
                  }
                  const intent = pointerId === undefined ? releases[0]
                    : releases.find(contact => contact.pointerId === pointerId);
                  if (!intent) return;
                  releasedIntents.current.delete(intent.pointerType);
                  if (intent.fen !== fen || intent.uci !== uci) return;
                }
                if (!gapMode) {
                  activeHighlight.current = { hover: null, focus: null };
                  onHighlight?.(null);
                }
                onMove(uci);
              }}
              onPointerEnter={() => highlight("hover", uci, true)} onPointerLeave={() => highlight("hover", uci, false)}
              onFocus={() => highlight("focus", uci, true)} onBlur={() => highlight("focus", uci, false)}>
              <strong className="analysis-san">{san}{next.includes(uci) && <small>In book</small>}{uci === playedMove && <small>Played</small>}</strong>
              <span className="analysis-eval-value" title={evaluation ? score(evaluation) : "Stockfish unavailable"}>
                <span className="analysis-result-accessible">Stockfish: {evaluation?.kind === "mate" && score(evaluation)}</span>
                {evaluation?.kind === "mate" ? <span aria-hidden="true">{(evaluation.winner === "white" ? "+" : "−") + "M" + evaluation.moves}</span> : score(evaluation)}
              </span>
              <span className="analysis-loss" title="Loss versus best move for side to move">
                <span className="analysis-result-accessible">Evaluation loss: </span>{loss ?? "—"}
              </span>
              <span className="analysis-maia-value" title="Maia move probability">
                <span className="analysis-result-accessible">Maia: </span>{Number.isFinite(probabilities[uci]) ? (100 * probabilities[uci]).toFixed(1) + "%" : "—"}
              </span>
              <span className="analysis-distance-value" title="Repertoire distance">
                <span className="analysis-result-accessible">Distance: </span>{distances.get(uci) ?? "—"}
              </span>
              <GameResults label="Lichess rated" counts={rated.get(uci)} total={ratedTotal} />
              <GameResults label="Masters" counts={master.get(uci)} total={masters.value.total} />
            </button>
          </div>;
        })}
      </div>
    </div>}
    <div className="analysis-actions">
      {game && <a href={explorerLink(fen, book?.color ?? side)} target="_blank" rel="noreferrer">Open game examples in Lichess Explorer</a>}
      {legal.size > suggested.length && <button type="button" onClick={() => setShowAll(value => !value)}>
        {showAll ? "Show suggested moves" : "Show all legal moves"}
      </button>}
    </div>
  </section>;
}
