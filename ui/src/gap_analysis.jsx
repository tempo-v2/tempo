import React, { useEffect, useMemo, useRef, useState } from "react";
import { AUTHORING_ATTEMPT_MS, disposableAttempt } from "./api.js";
import { analysisPgnRoutes, analysisBranchesPgn } from "./analysis_pgn.js";
import { play, position } from "./board.jsx";
import { AnalysisWorkspace, AnalysisPgn, WorkspaceBoard, WorkspaceTools, moveLabel, useWorkspaceAnalysis } from "./opening_workspace.jsx";
import { recommendGapMove } from "./gap_recommendation.js";
import { OutsideMove } from "./coverage_exclusions.jsx";

const reasons = {
  similar: "Closest saved position within 30 centipawns of Stockfish’s best.",
  masters: "Most played move in Masters games.",
  stockfish: "Stockfish’s best is in the top three by rated Lichess win percentage.",
  loading: "Checking for a suggested reply…",
  none: "No reply meets the recommendation rules. Choose a move to continue.",
};

export function GapAnalysisWorkspace({ route, color, dataset, book, owner, saveDisabled, markDisabled,
  onSettings, onConfirm, onMark, markRefresh, onWithheld, onBoardEdit = () => {}, allRepertoires = false,
  pastedPgn, onPastedPgn, actions, draftCache, draftKey, onExternal }) {
  const root = route.moves.length;
  const retained = draftCache?.get(draftKey);
  const [moves, setMoves] = useState(retained?.moves ?? route.moves);
  const [ply, seek] = useState(retained?.ply ?? root);
  const [branches, setBranches] = useState(retained?.branches ?? []);
  const [pasteOpen, setPasteOpen] = useState(retained?.pasteOpen ?? Boolean(pastedPgn));
  const [localPgn, setLocalPgn] = useState(retained?.pgn ?? "");
  const [imported, setImported] = useState(retained?.imported ?? null);
  const [importError, setImportError] = useState("");
  const pgn = pastedPgn ?? localPgn;
  const editPgn = onPastedPgn ?? setLocalPgn;
  useEffect(() => {
    if (!draftCache || !draftKey) return;
    draftCache.clear();
    draftCache.set(draftKey, { moves, ply, pgn, imported, pasteOpen, branches });
  }, [draftCache, draftKey, moves, ply, pgn, imported, pasteOpen, branches]);
  const importRequest = useRef(null);
  const [importing, setImporting] = useState(false);
  useEffect(() => () => importRequest.current?.abort(), []);
  async function importPgn() {
    importRequest.current?.abort();
    const controller = new AbortController();
    importRequest.current = controller;
    setImporting(true);
    try {
      const parsed = await disposableAttempt("openings/pgn", { pgn, variations: true }, controller.signal, AUTHORING_ATTEMPT_MS);
      if (controller.signal.aborted) return;
      const branches = analysisPgnRoutes(parsed, route);
      setImported({ pgn, branches });
      setBranches(branches);
      setMoves(branches[0]);
      seek(branches[0].length);
      setImportError("");
    } catch (error) { if (!controller.signal.aborted) setImportError(error.message); }
    finally { if (importRequest.current === controller) { importRequest.current = null; setImporting(false); } }
  }
  const history = useMemo(() => position({ fen: route.fen, moves }).history({ verbose: true }), [route.fen, moves]);
  const shown = useMemo(() => ({ fen: route.fen, moves: moves.slice(0, ply) }), [route.fen, moves, ply]);
  const game = useMemo(() => position(shown), [shown]);
  const analysis = useWorkspaceAnalysis({ game, route: shown, book: book ? { id: book, color } : null,
    dataset, allRepertoires, allRatedMoves: true });
  const withheld = analysis.data.sources.similar.value.kind === "withheld";
  useEffect(() => { if (withheld) onWithheld(); }, [withheld]);
  const atGap = ply === root;
  const extended = branches.length > 0 || moves.length > root;
  const recommendation = atGap && !extended ? recommendGapMove(analysis.data, color) : null;
  const selected = recommendation?.move;
  const arrival = history[ply - 1] ?? null;
  const markPly = arrival ? ply - 1 : ply;
  const forMark = arrival?.lan ?? selected ?? history[ply]?.lan;
  const markLabel = arrival ? moveLabel(arrival) : analysis.data.legal.get(forMark)?.san;
  function select(move) {
    if (ply < root || saveDisabled || pgn.trim()) return;
    onBoardEdit();
    const next = [...shown.moves, move];
    const existing = branches.find(branch => next.every((uci, index) => branch[index] === uci));
    if (existing) { setMoves(existing); seek(ply + 1); return; }
    setBranches(prior => [...prior.filter(branch => !branch.every((uci, index) => next[index] === uci)), next]);
    setMoves(next);
    seek(ply + 1);
  }
  function confirm() {
    if (pgn.trim() && imported?.pgn === pgn) return onConfirm(analysisBranchesPgn(route.fen, imported.branches));
    if (branches.length) return onConfirm(analysisBranchesPgn(route.fen, branches));
    const board = position({ fen: route.fen, moves });
    if (!extended && selected) play(board, selected);
    onConfirm(board.pgn());
  }
  const complete = Boolean(pgn.trim() ? imported?.pgn === pgn : extended || selected);
  const single = extended && branches.length <= 1 && moves.length === root + 1 ? history[root]?.san : selected && analysis.data.legal.get(selected)?.san;
  const confirmLabel = single && !pgn.trim() ? `Confirm ${single} and next` : "Confirm and next";
  if (withheld) return null;
  return <AnalysisWorkspace className="priority-analysis-workspace" label="Review gap"
    board={<WorkspaceBoard identity={"gap-analysis"} game={game} orientation={color} history={history} maxBoardSize={1200}
      threatScope={JSON.stringify([dataset, book, route.fen, route.moves])} ply={ply}
      seek={next => { onBoardEdit(); seek(next); }} onMove={ply < root || pgn.trim() ? undefined : select} analysis={analysis}>
      <AnalysisPgn route={shown} color={color} value={pgn} open={pasteOpen || Boolean(pgn)} onExternal={onExternal} onOpen={() => setPasteOpen(true)} onChange={value => { importRequest.current?.abort(); editPgn(value); setImported(null); setImportError(""); }} disabled={saveDisabled} />
      {pgn.trim() && <button type="button" onClick={importPgn} disabled={saveDisabled || importing}>Import PGN branches</button>}
      {importError && <p role="alert">{importError}</p>}
      {!pgn.trim() && branches.length > 1 && <label>Draft branches ({branches.length})
        <select value={branches.indexOf(moves)} onChange={event => { const branch = branches[Number(event.target.value)]; setMoves(branch); seek(branch.length); }}>
          {branches.map((branch, index) => <option key={index} value={index}>Branch {index + 1} · {branch.length - root} plies</option>)}
        </select><button type="button" disabled={saveDisabled} onClick={() => {
          const remaining = branches.filter(branch => branch !== moves);
          setBranches(remaining); setMoves(remaining[0]); seek(remaining[0].length);
        }}>Remove selected branch</button></label>}
      {imported?.pgn === pgn && imported?.branches && <label>Imported branches ({imported.branches.length})
        <select value={imported.branches.indexOf(moves)} onChange={event => { const branch = imported.branches[Number(event.target.value)]; setMoves(branch); seek(branch.length); }}>
          {imported.branches.map((branch, index) => <option key={index} value={index}>Branch {index + 1} · {branch.length - root} plies</option>)}
        </select>{imported.branches.length > 1 && <button type="button" disabled={saveDisabled} onClick={() => {
          const remaining = imported.branches.filter(branch => branch !== moves);
          const text = analysisBranchesPgn(route.fen, remaining);
          editPgn(text); setImported({ pgn: text, branches: remaining }); setBranches(remaining); setMoves(remaining[0]); seek(remaining[0].length);
        }}>Remove selected imported branch</button>}</label>}
    </WorkspaceBoard>}
    tools={<WorkspaceTools game={game} analysis={analysis} practiceColor={color} dataset={dataset}
      book={book ? { id: book, color } : null} onMove={select} onSettings={onSettings} comparison={!allRepertoires} selectedMove={selected} gapMode={Boolean(selected)} />}>
    <div className="priority-gap-actions">
      <div className="priority-gap-reply" role="status">
        {extended ? <strong>{moves.length - root} added plies · {history.slice(root).map(moveLabel).join(" ")}</strong> :
          selected ? <strong>Suggested reply: {analysis.data.legal.get(selected)?.san}</strong> : <span>Choose a reply at the gap position.</span>}
        {recommendation && <span>{reasons[recommendation.kind]}</span>}
        {atGap && analysis.data.sources.similar.value.coverage?.kind === "saved" &&
          <span>Already covered · {analysis.data.legal.get(analysis.data.sources.similar.value.coverage.first_move)?.san}</span>}
      </div>
      <div className="priority-gap-buttons">
        {!atGap && <button type="button" onClick={() => seek(root)}>Return to gap</button>}
        {extended && <button type="button" disabled={saveDisabled} onClick={() => { setBranches([]); setMoves(route.moves); seek(root); setImported(null); editPgn(""); }}>Clear continuation</button>}
        <button type="button" className="primary" disabled={!owner || !complete || saveDisabled} onClick={confirm}>{confirmLabel}</button>
        {onMark && <OutsideMove key={JSON.stringify([markPly, forMark, owner])} dataset={dataset} label={markLabel}
          disabled={markDisabled} refresh={markRefresh} onMark={onMark}
          start={{ route: { fen: route.fen, moves: moves.slice(0, markPly) }, color, movement: forMark, target: owner || null }} />}
        {actions}
      </div>
    </div>
  </AnalysisWorkspace>;
}
