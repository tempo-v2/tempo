import { PgnPicker } from "./pgn_picker.jsx";
import { arrowBrush } from "./arrow_presentation.js";
import React, { useCallback, useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Chess } from "chess.js";
import { AnalysisBoard, MoveSteps, position, play } from "./board.jsx";
import { OpeningAnalysis, useOpeningAnalysis, score } from "./opening_analysis.jsx";
import { analysisRead, useAnalysisSource, useWorkspaceDisclosure } from "./analysis_source.js";
import { MoveArrowControl, moveArrows } from "./opening_arrows.jsx";
import { useArrowLimit } from "./arrow_limit.js";
import { AUTHORING_ATTEMPT_MS, disposableAttempt, readViewWithRetry } from "./api.js";
import { importAnalysisPgn } from "./analysis_pgn.js";
import { LichessAnalysis } from "./lichess_analysis.jsx";
import { repertoireKey, useRepertoirePages } from "./repertoire_pages.js";

export function moveLabel(move) {
  return move.before.split(" ").at(-1) + (move.color === "w" ? ". " : "… ") + move.san;
}

export function useWorkspaceAnalysis({ game, route, book, dataset, active = true, pauseEngine = false, allRepertoires, allRatedMoves }) {
  const [staleSources, setStaleSources] = useState({});
  const [arrowMeasure, setArrowMeasure] = useState("stockfish");
  const data = useOpeningAnalysis({ game, route, book, dataset, staleSources,
    onScopedDatasetChanged: (source, scope) => setStaleSources(prior => ({ ...prior, [source]: scope })),
    active, pauseEngine, allRepertoires, allRatedMoves });
  const measure = active ? arrowMeasure : "off";
  const side = game.turn() === "w" ? "white" : "black";
  const fen = game.fen();
  const [highlight, setHighlight] = useState(null);
  const onHighlight = useCallback(move => setHighlight(move ? { fen, move } : null), [fen]);
  const arrowLimit = useArrowLimit();
  const arrows = moveArrows(measure, data.sources[measure]?.value, data.legal, side, arrowLimit);
  const movement = highlight?.fen === fen && data.legal.has(highlight.move) ? highlight.move : null;
  const path = movement && { orig: movement.slice(0, 2), dest: movement.slice(2, 4), brush: arrowBrush.highlight };
  const shown = path ? [{ ...path, modifiers: { lineWidth: 20 } }] : arrows;
  return { active, data, measure, setArrowMeasure, side, arrows: shown, onHighlight, highlightedMove: movement };
}

export function WorkspaceBoard({ identity, game, orientation, learnerColor, history, ply, seek, onMove, onRejectedMove,
  analysis, departure, children, flipped: flip, onFlip, focusTimeline, moveLabelText = "Line moves",
  threatActive, threatScope, maxBoardSize }) {
  const [localFlip, setFlipped] = useState(false);
  const flipped = flip ?? localFlip;
  const flipBoard = onFlip ?? (() => setFlipped(value => !value));
  const shortcutScope = useId();
  const timeline = useRef(null);
  useLayoutEffect(() => {
    if (focusTimeline) timeline.current?.focus({ preventScroll: true });
  }, [focusTimeline]);
  const last = history[ply - 1];
  return <AnalysisBoard className="opening-workspace-board" game={game}
    orientation={flipped ? (orientation === "white" ? "black" : "white") : orientation}
    learnerColor={learnerColor} identity={identity} legal={onMove ? [...analysis.data.legal.keys()] : []} shapes={analysis.arrows}
    onMove={onMove} onRejectedMove={onRejectedMove} lastMove={last && [last.from, last.to]}
    onFlip={flipBoard} shortcutScope={shortcutScope} timeline={{ seek, ply, end: history.length }}
    threatScope={threatScope} threatActive={threatActive} maxBoardSize={maxBoardSize}>
    <div className="controls opening-workspace-controls" data-board-shortcuts={shortcutScope}>
      <MoveSteps ply={ply} end={history.length} seek={seek} />
      <button type="button" onClick={flipBoard} title="Flip board (F)" aria-keyshortcuts="F">Flip board</button>
    </div>
    <div ref={timeline} className="opening-browser-moves" role="group" aria-label={moveLabelText} tabIndex={0}
      data-board-shortcuts={shortcutScope}
      aria-keyshortcuts="ArrowLeft ArrowRight Shift+ArrowLeft Shift+ArrowRight Home End F">
      {history.map((move, index) => <button type="button" key={index} aria-current={ply === index + 1 ? "step" : undefined}
        className={index === departure ? "opening-departure-ply" : undefined}
        onClick={() => seek(index + 1)}>{moveLabel(move)}</button>)}
    </div>
    {analysis.active && <MoveArrowControl measure={analysis.measure} onMeasure={analysis.setArrowMeasure}
      arrows={analysis.arrows} highlightedMove={analysis.highlightedMove} />}
    {children}
  </AnalysisBoard>;
}

export function AnalysisWorkspace({ board, tools, children, className = "", label }) {
  return <div className={"analysis-workspace " + className} aria-label={label}>
    {board}<div className="analysis-workspace-panel">{children}{tools}</div>
  </div>;
}

export function AnalysisPgn({ route, color, value, onChange, disabled, open, onOpen, onExternal, compact }) {
  const [localShown, show] = useState(Boolean(value));
  const shown = open ?? localShown;
  const reveal = () => { show(true); onOpen?.(); };
  return <div className="analysis-pgn">
    {!compact && <LichessAnalysis route={route} color={color} opening fromCurrentPosition onOpen={() => { reveal(); onExternal?.(); }} />}
    {!shown && <button type="button" onClick={reveal}>Paste PGN</button>}
    {shown && <PgnPicker label="Upload continuation PGN" onChoose={onChange} disabled={disabled} scope={pgnRouteIdentity(route)}><label>{compact ? "Continuation or full PGN" : "Paste PGN from Lichess"} <textarea value={value ?? ""} disabled={disabled}
      onInput={event => onChange(event.target.value)} /></label></PgnPicker>}
  </div>;
}

// Analysis-only consumers may inspect all imported branches and explicitly
// choose a route for their existing addressed line editor.
function pgnRouteIdentity(route) {
  return JSON.stringify([route.fen, route.moves]);
}

export function WorkspacePgnImport(props) {
  return useWorkspacePgnImport(props);
}

// The authoring owner can retain this disposable draft while it rechecks
// disclosure. Inactive imports expose no controls and admit no callbacks.
export function useWorkspacePgnImport({ route, color, scope, onChoose, onImport, compact = false, allowContinuation = false, active = true, initialOpen = false, onExternal, retainedDraft }) {
  const routeKey = pgnRouteIdentity(route);
  const scopeKey = JSON.stringify([color, scope]);
  const saved = retainedDraft?.current?.routeKey === routeKey && retainedDraft.current.scopeKey === scopeKey
    ? retainedDraft.current : null;
  const [shown, setShown] = useState(saved?.shown ?? initialOpen);
  const [pgn, setPgn] = useState(saved?.pgn ?? "");
  const [branches, setBranches] = useState(saved?.branches ?? []);
  const [error, setError] = useState(saved?.error ?? "");
  const request = useRef(null);
  const current = useRef({ routeKey, scopeKey, route, onChoose, onImport, active, allowContinuation });
  const anchor = useRef(saved?.anchor ?? route);
  const expectedRoute = useRef(saved?.expectedRoute ?? null);

  function cancel() {
    request.current?.abort();
    request.current = null;
  }

  useLayoutEffect(() => {
    const previous = current.current;
    current.current = { routeKey, scopeKey, route, onChoose, onImport, active, allowContinuation };
    if (!active || previous.allowContinuation !== allowContinuation) cancel();
    if (previous.scopeKey === scopeKey && previous.routeKey === routeKey) return;
    cancel();
    // An accepted import or branch choice intentionally moves the board. Its
    // sibling branches still belong to the original import. Any other route
    // or destination change retires the old draft and its controls.
    const expected = expectedRoute.current;
    expectedRoute.current = null;
    if (previous.scopeKey === scopeKey && expected === routeKey) return;
    anchor.current = route;
    if (previous.scopeKey !== scopeKey) setShown(false);
    setPgn("");
    setBranches([]);
    setError("");
  });

  useLayoutEffect(() => {
    if (retainedDraft) retainedDraft.current = { routeKey, scopeKey, shown, pgn, branches, error, anchor: anchor.current, expectedRoute: expectedRoute.current };
  });

  useLayoutEffect(() => {
    function visibilityChanged() {
      if (document.hidden) cancel();
    }
    document.addEventListener("visibilitychange", visibilityChanged);
    return () => {
      document.removeEventListener("visibilitychange", visibilityChanged);
      cancel();
    };
  }, []);

  function deliver(callback, branch, siblings, origin) {
    if (!callback || !current.current.active || document.hidden) return;
    const destination = pgnRouteIdentity({ fen: origin.fen, moves: branch });
    expectedRoute.current = destination === current.current.routeKey ? null : destination;
    callback(branch, siblings);
  }

  async function read() {
    if (document.hidden || !current.current.active) return;
    cancel();
    const controller = new AbortController();
    request.current = controller;
    const origin = anchor.current;
    const identity = current.current;
    const stillCurrent = () => request.current === controller && !controller.signal.aborted &&
      !document.hidden && current.current.active && current.current.scopeKey === identity.scopeKey &&
      current.current.routeKey === identity.routeKey && anchor.current === origin;
    try {
      const parse = text => disposableAttempt("openings/pgn", { pgn: text, variations: true }, controller.signal, AUTHORING_ATTEMPT_MS);
      const imported = await importAnalysisPgn({ parse, text: pgn, anchor: origin, allowContinuation, stillCurrent });
      if (!stillCurrent()) return;

      setBranches(imported);
      setError("");
      deliver(current.current.onImport, imported[0], imported.slice(1), origin);
    } catch (failure) {
      if (stillCurrent()) setError(failure.message);
    } finally {
      if (request.current === controller) request.current = null;
    }
  }

  function open() {
    if (!current.current.active || document.hidden) return;
    setShown(true);
    cancel();
    expectedRoute.current = null;
    if (pgnRouteIdentity(anchor.current) !== routeKey) setPgn("");
    anchor.current = route;
    setBranches([]);
    setError("");
  }

  if (!active) return null;
  return <><AnalysisPgn compact={compact} route={route} color={color} value={pgn} open={shown} onChange={value => {
    cancel();
    // Existing sibling choices share the import anchor. Edited text is a
    // new continuation of the board the user is looking at.
    if (allowContinuation) anchor.current = route;
    setPgn(value); setBranches([]); setError("");
  }} onOpen={open} onExternal={onExternal} />
    {pgn.trim() && <button type="button" onClick={read}>Import PGN branches</button>}
    {error && <p role="alert">{error}</p>}
    {branches.map((branch, index) => <button type="button" key={index} onClick={() =>
      deliver(current.current.onChoose, branch, branches.filter(item => item !== branch), anchor.current)}>View imported branch {index + 1}</button>)}
  </>;
}

export function PositionAnalysis({ fen, color, dataset, book, identity, active, authorized = true, onOpen, onAuthor, onExternal, retainedDraft }) {
  const [moves, setMoves] = useState(retainedDraft?.moves ?? []);
  const [variations, setVariations] = useState(retainedDraft?.variations ?? []);
  const [ply, seek] = useState(retainedDraft?.ply ?? 0);
  useLayoutEffect(() => { if (retainedDraft) Object.assign(retainedDraft, { moves, variations, ply }); }, [retainedDraft, moves, variations, ply]);
  const route = useMemo(() => ({ fen, moves: moves.slice(0, ply) }), [fen, moves, ply]);
  const game = useMemo(() => position(route), [route]);
  const history = useMemo(() => position({ fen, moves }).history({ verbose: true }), [fen, moves]);
  const analysis = useWorkspaceAnalysis({ game, route, book, dataset, active: active && authorized, pauseEngine: active && !authorized });
  function selectBranch(branch, imported = [], cursor = branch.length) {
    const combined = [...new Map([moves, ...variations, ...imported, branch]
      .filter(line => line.length).map(line => [line.join(" "), line])).values()];
    setVariations(combined.filter(line => line.join(" ") !== branch.join(" ") &&
      !combined.some(other => other.length > line.length && line.every((move, index) => other[index] === move))));
    setMoves(branch);
    seek(cursor);
  }
  const select = move => {
    const next = [...route.moves, move];
    const existing = [moves, ...variations].find(branch => next.every((uci, index) => branch[index] === uci));
    selectBranch(existing ?? next, [], next.length);
  };
  const pgnImport = useWorkspacePgnImport({ route, color, scope: [dataset, book?.id, identity],
    active: active && authorized, onImport: selectBranch, onChoose: selectBranch, onExternal, retainedDraft: retainedDraft?.pgn });
  if (!authorized) return null;
  if (!active) return <><AnalysisBoard game={new Chess(fen)} orientation={color} identity={identity} locked />
    <button type="button" onClick={onOpen}>Analyze position</button></>;
  return <AnalysisWorkspace board={<WorkspaceBoard identity={identity} game={game} orientation={color} learnerColor={color}
    history={history} ply={ply} seek={seek} analysis={analysis} onMove={select}>
    {pgnImport}
    {variations.length > 0 && <p>{variations.length + 1} draft branches</p>}
  </WorkspaceBoard>} tools={<WorkspaceTools game={game} analysis={analysis} book={book} dataset={dataset}
    practiceColor={color} comparison={false} onMove={select} />}>
    {onAuthor && moves.length > 0 && <button type="button" onClick={() => {
      if (!document.hidden) onAuthor({ fen, moves, variations, dataset, repertoire: book.id, color });
    }}>Edit reply with draft branches</button>}
    <button type="button" onClick={onOpen}>Close analysis</button>
  </AnalysisWorkspace>;
}

export function hasRetainedEditor(retainedComparison) {
  return Boolean(retainedComparison?.current?.nearby?.editor);
}

export function WorkspaceTools({ game, analysis, next = [], dataset, book, practiceColor,
  onMove, onSettings, comparison = true, renderEditor, onEdited, onEditing, visible = true, selectedMove, playedMove, gapMode, onExternal, retainedComparison, editorOnly = false }) {
  const scope = comparison && dataset ? JSON.stringify([dataset, book?.id, book?.color ?? game.turn()]) : null;
  const draftKey = JSON.stringify([scope, game.fen()]);
  if (retainedComparison && retainedComparison.current?.key !== draftKey) retainedComparison.current = { key: draftKey, nearby: {} };
  const draft = retainedComparison?.current;
  const [compare, setCompare] = useState(draft?.open ?? false);
  useLayoutEffect(() => { if (draft) draft.open = compare; }, [draft, compare]);
  const [pageVisible, setPageVisible] = useState(() => !document.hidden);
  useLayoutEffect(() => {
    const change = () => setPageVisible(!document.hidden);
    document.addEventListener("visibilitychange", change);
    return () => document.removeEventListener("visibilitychange", change);
  }, []);
  visible = visible && pageVisible;
  const [editorScope, setEditorScope] = useState(draft?.nearby.editor ? scope : null);
  const editing = editorScope !== null && editorScope === scope;
  function editState(value) {
    setEditorScope(value ? scope : null);
    onEditing?.(value);
  }
  useLayoutEffect(() => {
    if (editorScope === null || editing) return;
    setEditorScope(null);
    onEditing?.(false);
  }, [editorScope, editing, onEditing]);
  return <div>
    {visible && !editing && !editorOnly && <OpeningAnalysis data={analysis.data} book={book} practiceColor={practiceColor} side={analysis.side} game={game} dataset={dataset}
      next={next} onMove={onMove} onSettings={onSettings}
      selectedMove={selectedMove} playedMove={playedMove} gapMode={gapMode} onHighlight={analysis.onHighlight} highlightedMove={analysis.highlightedMove} />}
    {comparison && dataset && <>
      {visible && !editing && !editorOnly && <button type="button" aria-expanded={compare} onClick={() => setCompare(value => !value)}>
        Similar positions
      </button>}
      {compare && (!editorOnly || editing) && <NearbyPositions key={draft ? draftKey : scope}
        visible={visible} dataset={dataset} game={game} book={book} renderEditor={renderEditor} onEdited={onEdited} onEditing={editState} onExternal={onExternal} retainedDraft={draft?.nearby} />}
    </>}
  </div>;
}

function findNearby(dataset, fen, book, signal) {
  return analysisRead("openings/similar-moves", {
    dataset, fen, repertoire_id: book.id, color: book.color, nearby: true,
  }, 1500, signal, "openings/nearby").then(reply => ({ ...reply, kind: reply.status }));
}

function NearbyPositions({ visible, dataset, game, book, renderEditor, onEdited, onEditing, onExternal, retainedDraft }) {
  const turn = game.turn() === "w" ? "white" : "black";
  const color = book?.color ?? turn;
  const relevant = color === turn;
  const [selected, select] = useState(retainedDraft?.selected ?? null);
  const [pinned, pin] = useState(retainedDraft?.pinned ?? null);
  const [editor, openEditor] = useState(retainedDraft?.editor ?? null);
  useLayoutEffect(() => { if (retainedDraft) Object.assign(retainedDraft, { selected, pinned, editor }); }, [retainedDraft, selected, pinned, editor]);
  const [revision, refresh] = useState(0);
  const pages = useRepertoirePages(revision, visible && relevant && !editor, color, dataset);
  const origin = book?.color === color ? book : null;
  const choices = [...new Map([origin, ...pages.rows].filter(Boolean).map(entry => [repertoireKey(entry), entry])).values()];
  const repertoire = choices.find(entry => repertoireKey(entry) === selected) ?? (selected && retainedDraft && !pages.loaded ? null : origin ?? choices[0]);
  const fen = game.fen();
  const scope = JSON.stringify([dataset, fen, repertoire?.id, color]);
  const disclosure = useWorkspaceDisclosure(visible && relevant && Boolean(repertoire) && !editor);
  const nearby = useAnalysisSource(JSON.stringify([scope, revision, disclosure]), disclosure !== null, signal => findNearby(dataset, fen, repertoire, signal));
  const distinctBook = origin && repertoire && origin.id !== repertoire.id;
  const source = useAnalysisSource(JSON.stringify([dataset, fen, origin?.id, color, revision, disclosure]),
    disclosure !== null && Boolean(distinctBook && pinned?.scope === scope), signal =>
      analysisRead("openings/consistency/reply", { dataset, fen, repertoire: origin.id, color }, 1500, signal));
  const example = pinned?.scope === scope
    ? nearby.value.nearby?.find(item => item.example.position_id === pinned.position) : null;
  const current = distinctBook ? source.value.target : nearby.value.current;
  const movement = distinctBook ? source.value.first_move : nearby.value.coverage?.first_move;
  const retained = useRef(null);
  const ready = visible && example && (!distinctBook || ["saved", "empty"].includes(source.value.kind));
  if (ready) retained.current = { scope, example, current, movement, books: [distinctBook ? origin : repertoire, repertoire] };
  if (retained.current && (retained.current.scope !== scope || retained.current.example.example.position_id !== pinned?.position ||
      nearby.value.kind === "dataset_changed" || source.value.kind === "dataset_changed" ||
      (nearby.value.kind === "ranked" && !example))) retained.current = null;
  const comparison = retained.current;
  const comparisonKey = comparison && JSON.stringify([scope, comparison.example.example.fen, comparison.example.target, comparison.current]);
  if (retainedDraft && (nearby.value.kind === "dataset_changed" || source.value.kind === "dataset_changed" ||
      (nearby.value.kind === "ranked" && pinned && !example))) {
    retainedDraft.comparison = null;
  }
  if (retainedDraft && comparisonKey && retainedDraft.comparison?.key !== comparisonKey) {
    retainedDraft.comparison = { key: comparisonKey, positions: [{ pgn: {} }, { pgn: {} }] };
  }
  const onEdit = renderEditor && ((target, analysisDraft) => {
    const next = { target: { ...target, dataset }, analysisDraft, draftRetention: retainedDraft ? { current: null } : undefined };
    if (retainedDraft) retainedDraft.editor = next;
    openEditor(next);
    onEditing(true);
  });
  function closeEditor() {
    if (retainedDraft) retainedDraft.editor = null;
    openEditor(null);
    onEditing(false);
  }
  return <section aria-label={visible ? "Similar positions" : undefined} className={visible || editor ? "opening-nearby" : undefined}>
    {editor ? renderEditor(editor.target, {
      analysisDraft: editor.analysisDraft, authorized: visible, draftRetention: editor.draftRetention, onExternal,
      onCancel: closeEditor,
      onSaved: updated => { closeEditor(); refresh(value => value + 1); onEdited?.(updated); },
    }) : !visible ? null : !relevant ? <p>Step to your repertoire’s turn to compare saved replies.</p> : <>
      {choices.length > 0 && <label>Compare with repertoire <select value={repertoire ? repertoireKey(repertoire) : selected ?? ""}
        onChange={event => { if (retainedDraft) retainedDraft.comparison = null; select(event.target.value); pin(null); }}>
        {choices.map(entry => <option key={repertoireKey(entry)} value={repertoireKey(entry)}>
          {entry.example_line ?? entry.id}
        </option>)}
      </select></label>}
      {pages.more && <button type="button" disabled={pages.busy} onClick={() => pages.load(true)}>More repertoires</button>}
      {pages.error && <p role="status">{pages.error.message}{" "}
        <button type="button" onClick={() => pages.load(pages.error.append)}>Retry repertoires</button></p>}
      {!repertoire && pages.loaded && <p>No saved repertoire for this side to move.</p>}
      {nearby.value.kind === "withheld" && <p role="status">This reply is hidden during your active Study exercise.</p>}
      {nearby.value.kind === "loading" && <p role="status">Checking similar positions…</p>}
      {["unavailable", "dataset_changed"].includes(nearby.value.kind) && <p role="status">Similar positions unavailable.{" "}
        <button type="button" onClick={nearby.retry}>Retry similar positions</button></p>}
      {nearby.value.kind === "ranked" && !nearby.value.nearby?.length && <p>No close saved positions in this repertoire.</p>}
      {nearby.value.nearby?.length > 0 && <ul className="opening-nearby-results">
        {nearby.value.nearby.map(result => <li key={result.target.card}>
          <button type="button" aria-pressed={example?.target.card === result.target.card}
            onClick={() => pin({ scope, position: result.example.position_id })}>{result.san} · Distance {result.distance}</button>
        </li>)}
      </ul>}
      {example && distinctBook && source.value.kind === "withheld" &&
        <p role="status">The current saved reply is hidden during your active Study exercise.</p>}
      {example && distinctBook && ["unavailable", "dataset_changed"].includes(source.value.kind) &&
        <p role="status">The current saved reply is unavailable.{" "}
          <button type="button" onClick={source.retry}>Retry current reply</button></p>}
    </>}
    {!editor && comparison && <ComparePositions key={comparisonKey} dataset={dataset} fen={fen} color={color} books={comparison.books}
      authorized={Boolean(ready)} current={comparison.current} movement={comparison.movement} result={comparison.example} onEdit={onEdit} onExternal={onExternal} retainedDraft={retainedDraft?.comparison} />}
  </section>;
}

function sanAt(fen, uci) {
  if (!uci) return null;
  try { return new Chess(fen).move(uci).san; }
  catch { return null; }
}

function positionDifferences(first, second) {
  const [piecesA, sideA, castlesA, epA] = first.split(" ");
  const [piecesB, sideB, castlesB, epB] = second.split(" ");
  const expand = pieces => pieces.replaceAll("/", "").replace(/\d/g, count => ".".repeat(Number(count)));
  const other = expand(piecesB);
  const squares = [...expand(piecesA)].flatMap((piece, index) => piece === other[index] ? [] :
    ["abcdefgh"[index % 8] + (8 - Math.floor(index / 8))]);
  return [squares.length && "Different pieces or squares: " + squares.join(", "),
    sideA !== sideB && "Different side to move",
    castlesA !== castlesB && "Different castling rights",
    epA !== epB && "Different en passant rights"].filter(Boolean).join(" · ");
}

function SavedMoveList({ dataset, target }) {
  const [shown, show] = useState(false);
  const query = new URLSearchParams({ dataset, card: target.card, version: target.version });
  const result = useAnalysisSource(query.toString(), shown, signal =>
    readViewWithRetry("openings/edit?" + query, signal));
  return <details onToggle={event => show(event.currentTarget.open)}>
    <summary>Saved line moves</summary>
    {result.value.kind === "editable" && <>
      <p>{result.value.name}</p>
      <p>{position(result.value.route).history({ verbose: true }).map((move, index) =>
        index === result.value.ply ? <strong key={index}>{moveLabel(move)} </strong> :
          <React.Fragment key={index}>{moveLabel(move)} </React.Fragment>)}</p>
    </>}
    {result.value.kind === "loading" && <p role="status">Reading saved line…</p>}
    {["unavailable", "failed"].includes(result.value.kind) &&
      <p>Saved line moves are unavailable. Use Edit reply to open the line.</p>}
  </details>;
}

function ComparePositions({ dataset, fen, color, current, movement, result, onEdit, books, authorized, onExternal, retainedDraft }) {
  const [check, setCheck] = useState(false);
  useLayoutEffect(() => {
    if (!authorized) setCheck(false);
  }, [authorized]);
  const [activePosition, setActivePosition] = useState(retainedDraft?.activePosition ?? null);
  useLayoutEffect(() => { if (retainedDraft) retainedDraft.activePosition = activePosition; }, [retainedDraft, activePosition]);
  const other = result.example.fen;
  const targets = [current, result.target];
  const moves = [movement, result.first_move];
  const positions = [fen, other];
  const canCheck = Boolean(current && movement && movement !== result.first_move &&
    positions.every(board => moves.every(move => sanAt(board, move))));
  const engine = useAnalysisSource(JSON.stringify([dataset, targets]), authorized && check && canCheck, signal =>
    analysisRead("openings/consistency/compare", { dataset, targets }, 9500, signal)
      .then(reply => ({ ...reply, kind: reply.status }))
      .catch(error => {
        if (error.code === "repertoire_reply_withheld") return { kind: "withheld" };
        throw error;
      }));
  const differences = positionDifferences(fen, other);
  return <section aria-label={authorized ? "Compare positions" : undefined}>
    {authorized && differences && <p>{differences}</p>}
    <div className="repertoire-review-boards">
      {positions.map((board, i) => {
        const evidence = engine.value.boards?.[i];
        const saved = sanAt(board, moves[i]);
        const alternative = sanAt(board, moves[1 - i]);
        return <article key={i}>
          {authorized && <h4>{i === 0 ? "Current position" : "Similar saved position"}</h4>}
          <PositionAnalysis fen={board} color={color} dataset={dataset} book={books[i]} identity={board} authorized={authorized} onExternal={onExternal} retainedDraft={retainedDraft?.positions[i]}
            onAuthor={onEdit && targets[i] ? draft => onEdit(targets[i], draft) : undefined}
            active={activePosition === i} onOpen={() => setActivePosition(activePosition === i ? null : i)} />
          {authorized && <><dl>
            <dt>Saved reply</dt><dd>{saved ?? "Unavailable"}</dd>
            {moves[1 - i] && <><dt>Other reply here</dt><dd>{alternative ?? "Illegal in this position"}</dd></>}
            {evidence && <>
              <dt>{saved} · {score(evidence.saved.score)}</dt><dd>{evidence.saved.variation}</dd>
              <dt>{alternative} · {score(evidence.alternative.score)}</dt><dd>{evidence.alternative.variation}</dd>
              <dt>Best legal move</dt><dd>{evidence.best_san} · {score(evidence.best)}</dd>
            </>}
          </dl>
          {targets[i] && <SavedMoveList key={targets[i].card + targets[i].version} dataset={dataset} target={targets[i]} />}
          {onEdit && targets[i] && <button type="button" onClick={() => onEdit(targets[i])}>
            Edit {i === 0 ? "current" : "similar"} reply
          </button>}</>}
        </article>;
      })}
    </div>
    {authorized && <>{canCheck && <button type="button" disabled={engine.value.kind === "loading"}
      onClick={() => check ? engine.retry() : setCheck(true)}>
      {engine.value.kind === "loading" ? "Checking both positions…" : "Check both with Stockfish"}
    </button>}
    {engine.value.kind === "withheld" && <p role="status">A saved reply is hidden during your active Study exercise.</p>}
    {check && ["busy", "unavailable", "different_legal_moves"].includes(engine.value.kind) &&
      <p role="status">Stockfish could not compare both replies. Check the saved positions and retry.</p>}
    {engine.value.kind === "compared" && <p>
      Stockfish depth {engine.value.depth} · Scores from White’s side.
      {engine.value.assessment?.kind === "each_favors_own" && " Each position favors its current reply."}
      {engine.value.assessment?.kind === "prefer" &&
        " Consider " + sanAt(positions[engine.value.assessment.keep], moves[engine.value.assessment.keep]) + " in both."}
    </p>}</>}
  </section>;
}
