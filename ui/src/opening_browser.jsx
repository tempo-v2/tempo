import React, { useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { Chess } from "chess.js";
import { api, readViewWithRetry, visibleRead } from "./api.js";
import { ChessBoard, play, position } from "./board.jsx";
import { moveCue } from "./sounds.js";
import { OpeningAnalysis, analysisSources, useOpeningAnalysis } from "./opening_analysis.jsx";
import { MoveArrowControl, moveArrows } from "./opening_arrows.jsx";
import { repertoireKey } from "./repertoire_pages.js";
import { decodeContinuation, readContinuation, resumeContinuation, subscribeContinuation } from "./opening_continuation.js";

const rootFen = new Chess().fen();
const MAX_PLIES = 1024;
const storageKey = "tempo-opening-browser";
const fresh = { game: [], gamePly: 0, analysis: null, selected: null, flipped: false, sources: analysisSources };

function restore(dataset) {
  try {
    const saved = JSON.parse(sessionStorage.getItem(storageKey));
    if (!saved || saved.dataset !== dataset) return fresh;
    if (saved.game.length > MAX_PLIES || saved.analysis?.moves.length > MAX_PLIES ||
      !Number.isInteger(saved.gamePly) || saved.gamePly < 0 || saved.gamePly > saved.game.length) return fresh;
    if (saved.analysis && (!Number.isInteger(saved.analysis.ply) ||
      saved.analysis.ply < 0 || saved.analysis.ply > saved.analysis.moves.length)) return fresh;
    position({ fen: rootFen, moves: saved.game });
    if (saved.analysis) position({ fen: rootFen, moves: saved.analysis.moves });
    return { ...fresh, ...saved, sources: { ...analysisSources, ...saved.sources } };
  } catch {
    return fresh;
  }
}

function address(book) {
  return book ? { id: book.id, color: book.color } : null;
}

function label(move) {
  const fullmove = move.before.split(" ").at(-1);
  return fullmove + (move.color === "w" ? ". " : "… ") + move.san;
}

function useBook(dataset, moves, selected) {
  const key = JSON.stringify([dataset, moves, address(selected)]);
  const [result, setResult] = useState(null);
  const [reload, retry] = useState(0);
  const [extra, setExtra] = useState(null);
  const pending = useRef(null);
  const current = result?.key === key ? result : null;
  useEffect(() => {
    if (!dataset) return;
    setExtra(null);
    return visibleRead(async parent => {
      // The move itself is local. Collapse rapid play and seek only the latest prefix.
      if (parent.aborted) return;
      const delayed = AbortSignal.any([parent, AbortSignal.timeout(70)]);
      await new Promise(resolve => delayed.addEventListener("abort", resolve, { once: true }));
      if (parent.aborted) return;
      await load({}, parent);
    }, undefined, { refreshOnReturn: true });
  }, [key, reload]);

  async function load(page, signal) {
    while (pending.current) {
      const previous = pending.current;
      previous.controller?.abort();
      await previous.done;
      if (signal.aborted) return;
    }
    const controller = new AbortController();
    const request = { controller };
    pending.current = request;
    request.done = (async () => {
      try {
        const reply = await api("openings/browse", { dataset, moves, book: address(selected), ...page },
          AbortSignal.any([signal, controller.signal, AbortSignal.timeout(1000)]), { requireJson: true });
        if (signal.aborted || controller.signal.aborted) return;
        if (reply.kind === "changed") { retry(n => n + 1); return; }
        if (reply.kind !== "page") throw new Error(reply.kind === "missing_book"
          ? "This repertoire is unavailable." : "The active profile changed. Reopen Tempo to continue.");
        setResult(prior => {
          if (prior?.key === key && page.after) reply.books = [...prior.books, ...reply.books];
          if (prior?.key === key && page.line_after && reply.books[0]) {
            reply.books[0].lines = [...prior.books[0].lines, ...reply.books[0].lines];
          }
          return { key, ...reply };
        });
      } catch (error) {
        if (!signal.aborted && !controller.signal.aborted) {
          setResult(prior => ({ ...(prior?.key === key ? prior : {}), key, error: error.message }));
        }
      } finally {
        if (pending.current === request) pending.current = null;
      }
    })();
    await request.done;
  }

  useEffect(() => {
    if (!extra) return;
    const controller = new AbortController();
    void load(extra, controller.signal).finally(() => {
      if (!controller.signal.aborted) setExtra(null);
    });
    const hide = () => {
      if (document.hidden) {
        controller.abort();
        setExtra(null);
      }
    };
    document.addEventListener("visibilitychange", hide);
    return () => {
      controller.abort();
      document.removeEventListener("visibilitychange", hide);
    };
  }, [extra, key]);
  return { current, retry: () => retry(n => n + 1), setExtra, busy: Boolean(extra) };
}

export function OpeningBrowser({ sounds, onDraft, onSettings, readParkedDraft, onStudyOpening }) {
  const [context, setContext] = useState(null);
  const [retry, setRetry] = useState(0);
  useEffect(() => visibleRead(async signal => {
    try {
      const result = await readViewWithRetry("context", signal);
      if (!signal.aborted) setContext(typeof result?.dataset === "string" && result.dataset
        ? result : { error: "Tempo profile unavailable." });
    } catch (error) {
      if (!signal.aborted) setContext({ error: error.message });
    }
  }), [retry]);
  return <OpeningBoard dataset={context?.dataset}
    contextError={context?.error} retryContext={() => setRetry(n => n + 1)}
    sounds={sounds} onDraft={onDraft} onSettings={onSettings} readParkedDraft={readParkedDraft}
    onStudyOpening={onStudyOpening} />;
}

function OpeningBoard({ dataset, contextError, retryContext, sounds, onDraft, onSettings, readParkedDraft, onStudyOpening }) {
  const [session, setSession] = useState(fresh);
  const [activeDataset, setActiveDataset] = useState(null);
  const [staleSources, setStaleSources] = useState({});
  const [arrowMeasure, setArrowMeasure] = useState("stockfish");
  const [notation, setNotation] = useState("");
  const [notationError, setNotationError] = useState("");
  if (dataset && activeDataset !== dataset) {
    setActiveDataset(dataset);
    // Every local session edit replaces fresh, including a reset back to the starting position.
    if (activeDataset || (session === fresh && !notation)) {
      setSession(restore(dataset));
      setNotation("");
      setNotationError("");
    }
  }
  const retained = useSyncExternalStore(subscribeContinuation, () => {
    try { return readContinuation(dataset); }
    catch { return false; }
  });
  let continuation;
  let continuationError = retained === false;
  try { continuation = decodeContinuation(retained, dataset); }
  catch { continuationError = true; }
  const parkedDraft = useMemo(() => dataset ? readParkedDraft?.(dataset) : null, [dataset, readParkedDraft]);
  const resumableDraft = resumeContinuation(continuation, parkedDraft);
  const { game: entered, gamePly, analysis, selected, flipped } = session;
  const moveHistory = analysis?.moves ?? entered;
  const ply = analysis?.ply ?? gamePly;
  const shown = useMemo(() => moveHistory.slice(0, ply), [moveHistory, ply]);
  const route = useMemo(() => ({ fen: rootFen, moves: shown }), [shown]);
  const game = useMemo(() => position(route), [route]);
  const side = game.turn() === "w" ? "white" : "black";
  const analysisData = useOpeningAnalysis({ game, route, book: selected, dataset, staleSources,
    onScopedDatasetChanged: (source, scopedDataset) =>
      setStaleSources(prior => ({ ...prior, [source]: scopedDataset })),
    enabled: analysis ? session.sources : {},
  });
  const legalMoves = useMemo(() => [...analysisData.legal.keys()], [analysisData.legal]);
  const measure = analysis && session.sources[arrowMeasure] ? arrowMeasure : "off";
  const arrows = moveArrows(measure, analysisData.sources[measure]?.value, analysisData.legal, side);
  const history = useMemo(() => position({ fen: rootFen, moves: moveHistory }).history({ verbose: true }), [moveHistory]);
  // Keep the first departure of the original entry visible while rewinding it.
  const queryMoves = analysis ? shown : entered;
  const { current, retry, setExtra, busy } = useBook(dataset, queryMoves, selected);
  const groups = current?.books ?? [];
  const chosen = selected ? groups[0] : null;
  const matched = chosen?.matched;
  const departed = typeof matched === "number" && matched < queryMoves.length;
  const catalogChoices = useRef(new Map());
  for (const group of groups) catalogChoices.current.set(repertoireKey(group.repertoire), group.repertoire);
  if (selected) catalogChoices.current.set(repertoireKey(selected), selected);
  const choices = [...catalogChoices.current.values()];
  const orientation = (selected?.color ?? "white") === (flipped ? "black" : "white") ? "white" : "black";
  const departureMove = !analysis && departed ? history[matched] : null;
  const gameMove = analysis?.lastGameMove;
  const canTryGameMove = gameMove && ply === gameMove.ply &&
    shown.every((move, index) => move === entered[index]) && legalMoves.includes(gameMove.uci);
  const learnerDeparture = departureMove?.color === selected?.color[0] && Boolean(departureMove);
  const missedMove = learnerDeparture && chosen.next.length > 0;
  const continuationStart = departed ? matched + Number(history[matched].color !== selected.color[0]) : 0;
  const possibleReplacement = Boolean(departed && chosen?.next.length &&
    history[matched]?.color === selected?.color[0]);
  const canAddPlayedLine = dataset && departureMove && !current.error && !resumableDraft && continuationStart < entered.length;
  useLayoutEffect(() => sounds.cancel, [sounds, selected?.id, flipped, Boolean(analysis)]);
  useEffect(() => {
    if (!dataset) return;
    try { sessionStorage.setItem(storageKey, JSON.stringify({ ...session, dataset })); }
    catch { /* The current session is still usable without browser storage. */ }
  }, [session, dataset]);

  function select(book) {
    setSession(prior => ({ ...prior, selected: book, flipped: false }));
  }

  function seek(next) {
    setNotation("");
    setNotationError("");
    setSession(prior => prior.analysis
      ? { ...prior, analysis: { ...prior.analysis, ply: next } }
      : { ...prior, gamePly: next });
  }

  function enter(move) {
    if (ply >= MAX_PLIES || !legalMoves.includes(move)) return;
    const board = position(route);
    const played = play(board, move);
    sounds.play(moveCue(played, board));
    const moves = [...shown, played.lan];
    setNotation("");
    setNotationError("");
    setSession(prior => prior.analysis
      ? { ...prior, analysis: { ...prior.analysis, moves, ply: moves.length } }
      : { ...prior, game: moves, gamePly: moves.length });
  }

  function enterNotation(event) {
    event.preventDefault();
    try {
      const board = position(route);
      const move = board.move(notation.trim(), { strict: true });
      enter(move.lan);
    } catch {
      setNotationError("Enter a legal move for this position.");
    }
  }

  function analyze(line = null) {
    let moves = shown;
    if (line) moves = line.moves;
    else if (departureMove) {
      moves = entered.slice(0, continuationStart);
    }
    const lastGameMove = !line && learnerDeparture
      ? { ply: matched, uci: entered[matched], san: departureMove.san } : null;
    setSession(prior => ({ ...prior, analysis: {
      moves, ply: line ? Math.min(ply, moves.length) : moves.length, lastGameMove,
      sourceLine: line ? { id: line.id, name: line.name } : null,
    } }));
  }

  function studyOpening(line) {
    onStudyOpening({ dataset, repertoire: selected.id, color: selected.color,
      name: line?.name ?? selected.example_line, line: line?.id });
  }

  function draft(moves) {
    if (!dataset || resumableDraft || matched === moves.length || continuationStart >= moves.length) return;
    onDraft({ fen: rootFen, moves, start_at: continuationStart, color: selected?.color, possibleReplacement,
      destination: selected, dataset, source: "browser", continuationId: crypto.randomUUID() });
  }

  const noNewMove = !dataset || !shown.length || (selected && (!current || current.error ||
    matched === shown.length || continuationStart >= shown.length));
  const matchingGroups = groups.filter(item => item.matched === entered.length);
  const priorGroups = groups.filter(item => item.matched !== null)
    .sort((a, b) => b.matched - a.matched);
  return <section aria-label="Browse openings" className="opening-browser">
    <h1>Browse openings</h1>
    <div className="split">
      <div>
        <ChessBoard game={game} orientation={orientation} identity={analysis ? "opening-analysis" : "opening-game"}
          legal={ply < MAX_PLIES ? legalMoves : []} shapes={arrows}
          lastMove={ply ? [history[ply - 1].from, history[ply - 1].to] : undefined}
          onMove={enter} onRejectedMove={() => sounds.play("illegal")} />
        {analysis && <MoveArrowControl measure={measure} onMeasure={setArrowMeasure} enabled={session.sources} />}
        <form onSubmit={enterNotation} className="controls">
          <label>Move notation <input value={notation} placeholder="e4 or Nf3" maxLength={12}
            aria-invalid={Boolean(notationError)} autoCapitalize="off" spellCheck={false}
            onChange={event => { setNotation(event.target.value); setNotationError(""); }} /></label>
          <button type="submit" disabled={!notation.trim() || ply >= MAX_PLIES}>Play move</button>
        </form>
        {notationError && <p role="alert">{notationError}</p>}
        <div className="controls">
          <button type="button" disabled={ply === 0} onClick={() => seek(ply - 1)}>Previous move</button>
          <button type="button" disabled={ply === moveHistory.length} onClick={() => seek(ply + 1)}>Next move</button>
          <button type="button" onClick={() => setSession(prior => ({ ...prior, flipped: !prior.flipped }))}>Flip board</button>
          {analysis
            ? <button type="button" onClick={() => setSession(prior => ({ ...prior, analysis: null }))}>Back to game</button>
            : <button type="button" disabled={!entered.length} onClick={() =>
              setSession(prior => ({ ...prior, game: [], gamePly: 0 }))}>Start over</button>}
        </div>
        <div className="opening-browser-moves" role="group" aria-label={analysis ? "Analysis moves" : "Game moves"}>
          {history.map((move, index) => <button type="button" key={index} aria-current={ply === index + 1 ? "step" : undefined}
            className={departureMove && index === matched ? "opening-departure-ply" : undefined}
            onClick={() => seek(index + 1)}>{label(move)}</button>)}
        </div>
      </div>
      <div>
        {resumableDraft && <button type="button"
          onClick={() => onDraft(resumableDraft)}>Resume line draft</button>}
        {continuationError && <p role="status">The retained opening continuation could not be checked.</p>}
        {contextError && <p role="alert">{contextError}{" "}<button type="button" onClick={retryContext}>Retry profile</button></p>}
        <label>Repertoire <select aria-label="Repertoire" value={selected ? repertoireKey(selected) : ""} onChange={event =>
          select(catalogChoices.current.get(event.target.value) ?? null)}>
          <option value="">All repertoires</option>
          {choices.map(book => <option key={repertoireKey(book)} value={repertoireKey(book)}>
            {book.example_line} ({book.color})
          </option>)}
        </select></label>
        {onStudyOpening && dataset && selected && <button type="button" onClick={() => studyOpening(null)}>
          Study repertoire
        </button>}
        {current?.error && <p role="alert">{current.error}{" "}<button type="button" onClick={retry}>Retry book lookup</button></p>}
        {!current && dataset && <p role="status">Checking saved lines…</p>}
        {!analysis && <>
          {!entered.length && <p>Play both sides on the board. Your saved lines narrow as you enter the moves.</p>}
          {chosen && <>
            {departureMove && <p role="status"><strong>{chosen.next.length ? "First move out of book" : "Book ends here"}</strong>
              {" · "}{label(departureMove)}{" · "}{departureMove.color === selected.color[0] ? "Your move" : "Opponent’s move"}</p>}
            {matched === null && <p>No standard-start line in this repertoire.</p>}
            {typeof matched === "number" && !departed && !chosen.next.length && <p>Book ends here.</p>}
            {chosen.next.length > 0 && <p>Book moves{" · "}{chosen.next.map(move =>
              play(position({ fen: rootFen, moves: entered.slice(0, matched) }), move).san).join(", ")}</p>}
          </>}
          <div className="controls">
            <button className="primary" type="button" onClick={() => analyze()}>{missedMove ? "Review your missed move" : departureMove ? "Analyze departure" : "Analyze position"}</button>
            {canAddPlayedLine && <button type="button" onClick={() => draft(entered)}>
              Add played line through {label(history.at(-1))}
            </button>}
          </div>
          {chosen ? <>
            {chosen.lines.length > 0 && <h2>{departed ? "Lines at the departure" : "Matching lines"}</h2>}
            <ul>{chosen.lines.map(line => <li key={line.id} className="controls">
              <button type="button" onClick={() => analyze(line)}>{line.name}</button>
              {onStudyOpening && dataset && <button type="button" aria-label={`Study line ${line.name}`}
                onClick={() => studyOpening(line)}>Study line</button>}
            </li>)}</ul>
            {chosen.more_lines && <button type="button" disabled={busy}
              onClick={() => setExtra({ line_after: chosen.more_lines })}>More saved lines</button>}
          </> : <>
            {matchingGroups.length > 0 && <h2>Matching repertoires</h2>}
            {!matchingGroups.length && priorGroups.length > 0 && <h2>Check a repertoire for the departure</h2>}
            {!matchingGroups.length && !priorGroups.length && current && !current.error &&
              <p>{current.more_books ? "No matches on this page." : "No saved lines match these moves."}</p>}
            <ul>{(matchingGroups.length ? matchingGroups : priorGroups).map(group => <li key={repertoireKey(group.repertoire)}>
              <button type="button" onClick={() => select(group.repertoire)}>
                {group.repertoire.example_line} ({group.repertoire.color})
              </button>{group.lines[0] && <small> {group.lines[0].name}</small>}
            </li>)}</ul>
            {current?.more_books && <button type="button" disabled={busy}
              onClick={() => setExtra({ after: address(groups.at(-1).repertoire) })}>More repertoires</button>}
          </>}
        </>}
        {analysis && <>
          <div className="controls">
            {onStudyOpening && dataset && selected && analysis.sourceLine && <button type="button"
              onClick={() => studyOpening(analysis.sourceLine)}>Study line {analysis.sourceLine.name}</button>}
            {canTryGameMove && <button type="button" onClick={() => enter(gameMove.uci)}>
              Try your game move · {gameMove.san}
            </button>}
            <button className="primary" type="button" disabled={noNewMove || Boolean(resumableDraft)}
              onClick={() => draft(shown)}>{possibleReplacement ? "Save line and review reply replacement" : "Add to repertoire"}</button>
          </div>
          {selected && matched === shown.length && <p>These moves are already in {selected.example_line}.</p>}
          {selected && noNewMove && !resumableDraft && analysis.lastGameMove &&
            <p>Play your reply here, or return to the game to check the full played line against this repertoire.</p>}
          {selected && departed && noNewMove && !analysis.lastGameMove && <p>Play your reply to add this continuation.</p>}
          <OpeningAnalysis data={analysisData} book={selected} side={side} dataset={dataset}
            next={matched === shown.length ? chosen.next : []} onMove={enter} onSettings={onSettings}
            enabled={session.sources} setEnabled={sources => setSession(prior => ({ ...prior, sources }))} />
        </>}
      </div>
    </div>
  </section>;
}
