import React, { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { AUTHORING_ATTEMPT_MS, disposableAttempt } from "./api.js";
import { analysisPgnRoutes, analysisBranchesPgn, mergeAnalysisBranches } from "./analysis_pgn.js";
import { play, position } from "./board.jsx";
import { AnalysisWorkspace, AnalysisPgn, WorkspaceBoard, WorkspaceTools, moveLabel, useWorkspaceAnalysis, hasRetainedEditor } from "./opening_workspace.jsx";
import { recommendGapMove } from "./gap_recommendation.js";
import { OutsideMove } from "./coverage_exclusions.jsx";

const reasons = {
  similar: "Closest saved position within 30 centipawns of Stockfish’s best.",
  masters: "Most played move in Masters games.",
  stockfish: "Stockfish’s best is in the top three by rated Lichess win percentage.",
  loading: "Checking for a suggested reply…",
  none: "No reply meets the recommendation rules. Choose a move to continue.",
};

export function hasRetainedGapEditor(cache, key) {
  return hasRetainedEditor(cache.get(key)?.comparisonDraft);
}

export function hasRetainedGapDraft(cache, key) {
  return Boolean(cache.get(key)?.branches?.length) || hasRetainedGapEditor(cache, key);
}

export function GapAnalysisWorkspace({ route, color, dataset, book, owner, saveDisabled, markDisabled,
  onSettings, onConfirm, onMark, markRefresh, onWithheld, onBoardEdit = () => {}, allRepertoires = false,
  pastedPgn, onPastedPgn, actions, draftCache, draftKey, onExternal, renderEditor, nestedOnly = false, onEditingChange }) {
  const root = route.moves.length;
  const retained = draftCache?.get(draftKey);
  const comparisonDraft = useRef(retained?.comparisonDraft ?? { current: null });
  const [editing, setEditing] = useState(hasRetainedEditor(comparisonDraft.current));
  saveDisabled = saveDisabled || editing;
  const [moves, setMoves] = useState(retained?.moves ?? route.moves);
  const [ply, seek] = useState(retained?.ply ?? root);
  const [branches, setBranches] = useState(retained?.branches ?? []);
  const [pasteOpen, setPasteOpen] = useState(retained?.pasteOpen ?? Boolean(pastedPgn));
  const [localPgn, setLocalPgn] = useState(retained?.pgn ?? "");
  const [imported, setImported] = useState(retained?.imported ?? null);
  const [importError, setImportError] = useState("");
  const [pasteAnchor, setPasteAnchor] = useState(retained?.pasteAnchor ?? route);
  const pgn = pastedPgn ?? localPgn;
  const editPgn = onPastedPgn ?? setLocalPgn;
  useLayoutEffect(() => {
    if (!draftCache || !draftKey) return;
    draftCache.clear();
    draftCache.set(draftKey, { moves, ply, pgn, imported, pasteOpen, branches, pasteAnchor, comparisonDraft: comparisonDraft.current });
  }, [draftCache, draftKey, moves, ply, pgn, imported, pasteOpen, branches, pasteAnchor]);
  const history = useMemo(() => position({ fen: route.fen, moves }).history({ verbose: true }), [route.fen, moves]);
  const shown = useMemo(() => ({ fen: route.fen, moves: moves.slice(0, ply) }), [route.fen, moves, ply]);
  const game = useMemo(() => position(shown), [shown]);
  const analysis = useWorkspaceAnalysis({ game, route: shown, book: book ? { id: book, color } : null,
    dataset, active: !editing && !nestedOnly, allRepertoires, allRatedMoves: true });
  const withheld = analysis.data.sources.similar.value.kind === "withheld";
  useEffect(() => { if (withheld) onWithheld(); }, [withheld]);
  const importRequest = useRef(null);
  const [importing, setImporting] = useState(false);
  const importScope = JSON.stringify([dataset, book, owner, draftKey, route, shown, pasteAnchor, pgn, saveDisabled, withheld]);
  const committedScope = useRef(importScope);
  function cancelImport() {
    importRequest.current?.abort();
    importRequest.current = null;
    setImporting(false);
  }
  useLayoutEffect(() => {
    if (committedScope.current === importScope) return;
    committedScope.current = importScope;
    cancelImport();
  }, [importScope]);
  useEffect(() => {
    function hide() { if (document.hidden) cancelImport(); }
    document.addEventListener("visibilitychange", hide);
    return () => {
      document.removeEventListener("visibilitychange", hide);
      importRequest.current?.abort();
      importRequest.current = null;
    };
  }, []);
  function openPaste() {
    cancelImport();
    setImportError("");
    setPasteAnchor(shown);
    setPasteOpen(true);
  }
  async function importPgn() {
    if (document.hidden || saveDisabled || withheld) return;
    cancelImport();
    const controller = new AbortController();
    importRequest.current = controller;
    const origin = pasteAnchor;
    const stillCurrent = () => importRequest.current === controller && !controller.signal.aborted &&
      !document.hidden && committedScope.current === importScope;
    setImporting(true);
    try {
      const parsed = await disposableAttempt("openings/pgn", { pgn, variations: true }, controller.signal, AUTHORING_ATTEMPT_MS);
      if (!stillCurrent()) return;
      const incoming = analysisPgnRoutes(parsed, origin);
      if (incoming.some(branch => branch.length <= root || !route.moves.every((move, index) => branch[index] === move))) {
        throw new Error("Every PGN branch must extend the original gap lead-in.");
      }
      // A longer continuation subsumes the same shorter prefix. Keep every
      // distinct existing branch and every valid imported alternative.
      const combined = [...new Map([...branches, ...incoming].map(branch => [branch.join(" "), branch])).values()];
      const merged = combined.filter(branch => !combined.some(other => other.length > branch.length &&
        branch.every((move, index) => other[index] === move)));
      const selectedBranch = merged.find(branch => incoming[0].every((move, index) => branch[index] === move));
      setImported({ pgn, branches: merged });
      setBranches(merged);
      setMoves(selectedBranch);
      seek(selectedBranch.length);
      setImportError("");
    } catch (error) { if (stillCurrent()) setImportError(error.message); }
    finally { if (importRequest.current === controller) { importRequest.current = null; setImporting(false); } }
  }
  const atGap = ply === root;
  const extended = branches.length > 0 || moves.length > root;
  const recommendation = atGap && !extended ? recommendGapMove(analysis.data, color) : null;
  const selected = recommendation?.move;
  const arrival = history[ply - 1] ?? null;
  const markPly = arrival ? ply - 1 : ply;
  const forMark = arrival?.lan ?? selected ?? history[ply]?.lan;
  const markLabel = arrival ? moveLabel(arrival) : analysis.data.legal.get(forMark)?.san;
  const validated = Boolean(pgn.trim() && imported?.pgn === pgn);
  const canExplore = !saveDisabled && !importing && (!pgn.trim() || validated);
  function select(move) {
    if (ply < root || !canExplore || !analysis.data.legal.has(move)) return;
    onBoardEdit();
    const next = [...shown.moves, move];
    const existing = branches.find(branch => next.every((uci, index) => branch[index] === uci));
    if (existing) { setMoves(existing); seek(ply + 1); return; }
    const merged = mergeAnalysisBranches(branches, [next]);
    setBranches(merged);
    if (validated) {
      const text = analysisBranchesPgn(route.fen, merged);
      editPgn(text);
      setPasteAnchor(route);
      setImported({ pgn: text, branches: merged });
    }
    setMoves(merged[0]);
    seek(ply + 1);
  }
  function confirm() {
    if (pgn.trim() && imported?.pgn === pgn) return onConfirm(analysisBranchesPgn(route.fen, imported.branches));
    if (branches.length) return onConfirm(analysisBranchesPgn(route.fen, branches));
    const board = position({ fen: route.fen, moves });
    if (!extended && selected) play(board, selected);
    onConfirm(board.pgn());
  }
  const complete = !importing && Boolean(pgn.trim() ? validated : extended || selected);
  const single = extended && branches.length <= 1 && moves.length === root + 1 ? history[root]?.san : selected && analysis.data.legal.get(selected)?.san;
  const confirmLabel = single && !pgn.trim() ? `Confirm ${single} and next` : "Confirm and next";
  if (withheld) return null;
  const workspaceTools = <WorkspaceTools game={game} analysis={analysis} practiceColor={color} dataset={dataset}
    book={book ? { id: book, color } : null} onMove={select} onSettings={onSettings} renderEditor={renderEditor}
    onEditing={value => { setEditing(value); onEditingChange?.(value); }} retainedComparison={comparisonDraft.current}
    onExternal={onExternal} selectedMove={selected} gapMode={Boolean(selected)} editorOnly={nestedOnly} />;
  if (nestedOnly) return workspaceTools;
  return <AnalysisWorkspace className="priority-analysis-workspace" label="Review gap"
    board={<div inert={editing || undefined}><WorkspaceBoard identity={"gap-analysis"} game={game} orientation={color} learnerColor={color} history={history} maxBoardSize={1200}
      threatScope={JSON.stringify([dataset, book, route.fen, route.moves])} threatActive={!editing} ply={ply}
      seek={next => { onBoardEdit(); seek(next); }} onMove={ply < root || !canExplore ? undefined : select} analysis={analysis} /></div>}
    tools={workspaceTools}>
    <div className="priority-gap-actions" inert={editing || undefined}>
      <div className="priority-gap-reply" role="status">
        {extended ? <strong>{moves.length - root} added plies · {history.slice(root).map(moveLabel).join(" ")}</strong> :
          selected ? <strong>Suggested reply: {analysis.data.legal.get(selected)?.san}</strong> : <span>Choose a reply at the gap position.</span>}
        {recommendation && <span>{reasons[recommendation.kind]}</span>}
        {atGap && analysis.data.sources.similar.value.coverage?.kind === "saved" &&
          <span>Already covered · {analysis.data.legal.get(analysis.data.sources.similar.value.coverage.first_move)?.san}</span>}
      </div>
      <div className="priority-gap-buttons">
        {!atGap && <button type="button" onClick={() => seek(root)}>Return to gap</button>}
        {extended && <button type="button" disabled={saveDisabled} onClick={() => { cancelImport(); setBranches([]); setMoves(route.moves); seek(root); setPasteAnchor(route); setImported(null); editPgn(""); setImportError(""); }}>Clear continuation</button>}
        <button type="button" className="primary" disabled={!owner || !complete || saveDisabled} onClick={confirm}>{confirmLabel}</button>
        {onMark && <OutsideMove key={JSON.stringify([markPly, forMark, owner])} dataset={dataset} label={markLabel}
          disabled={markDisabled} refresh={markRefresh} onMark={onMark}
          start={{ route: { fen: route.fen, moves: moves.slice(0, markPly) }, color, movement: forMark, target: owner || null }} />}
        {actions}
      </div>
      <AnalysisPgn route={shown} color={color} value={pgn} open={pasteOpen || Boolean(pgn)} onExternal={onExternal} onOpen={openPaste} onChange={value => { cancelImport(); editPgn(value); setImported(null); setImportError(""); }} disabled={saveDisabled} />
      {pgn.trim() && <button type="button" onClick={importPgn} disabled={saveDisabled || importing}>Import PGN branches</button>}
      {importError && <p role="alert">{importError}</p>}
      {!pgn.trim() && branches.length > 1 && <label>Draft branches ({branches.length})
        <select value={branches.indexOf(moves)} onChange={event => { const branch = branches[Number(event.target.value)]; setMoves(branch); seek(branch.length); }}>
          {branches.map((branch, index) => <option key={index} value={index}>Branch {index + 1} · {branch.length - root} plies</option>)}
        </select><button type="button" disabled={saveDisabled} onClick={() => {
          const remaining = branches.filter(branch => branch !== moves);
          setBranches(remaining); setMoves(remaining[0]); seek(remaining[0].length);
        }}>Remove selected branch</button></label>}
      {imported?.pgn === pgn && imported?.branches && <label>Draft branches ({imported.branches.length}) · PGN validated
        <select value={imported.branches.indexOf(moves)} onChange={event => { const branch = imported.branches[Number(event.target.value)]; setMoves(branch); seek(branch.length); }}>
          {imported.branches.map((branch, index) => <option key={index} value={index}>Branch {index + 1} · {branch.length - root} plies</option>)}
        </select>{imported.branches.length > 1 && <button type="button" disabled={saveDisabled} onClick={() => {
          const remaining = imported.branches.filter(branch => branch !== moves);
          const text = analysisBranchesPgn(route.fen, remaining);
          editPgn(text); setPasteAnchor(route); setImported({ pgn: text, branches: remaining }); setBranches(remaining); setMoves(remaining[0]); seek(remaining[0].length);
        }}>Remove selected draft branch</button>}</label>}
    </div>
  </AnalysisWorkspace>;
}
