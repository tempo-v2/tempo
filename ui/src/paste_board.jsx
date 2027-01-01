import React, { useLayoutEffect, useMemo, useRef, useState } from "react";
import { Chess } from "chess.js";
import { readWorkspaceView } from "./api.js";
import { play, position } from "./board.jsx";
import { score } from "./opening_analysis.jsx";
import { AnalysisWorkspace, WorkspaceBoard, WorkspaceTools, useWorkspaceAnalysis } from "./opening_workspace.jsx";
import { terminalGap } from "./paste_review.js";
import { PasteSave } from "./paste_save.jsx";
import { moveCue } from "./sounds.js";
import { arrowBrush } from "./arrow_presentation.js";

function arrow(move, brush) {
  return { orig: move.slice(0, 2), dest: move.slice(2, 4), brush };
}

export function ReviewBoard({ dataset, color, route, sounds, history, book, start, hit, withheld, onWithheld }) {
  const miss = !hit && book.kind === "miss";
  const gap = !hit && book.kind === "gap";
  const [feedback, say] = useState("");
  const [analysisOpen, analyze] = useState(false);
  const [save, setSave] = useState(null);
  const [branch, setBranch] = useState(route.moves);
  const [ply, seek] = useState(start);
  const path = useMemo(() => ({ fen: route.fen, moves: branch.slice(0, ply) }), [route, branch, ply]);
  const game = useMemo(() => position(path), [path]);
  const timeline = useMemo(() => branch === route.moves ? history :
    position({ fen: route.fen, moves: branch }).history({ verbose: true }), [branch, route, history]);
  const active = !withheld && analysisOpen && !save;
  const analysis = useWorkspaceAnalysis({ game, route: path, book: null, dataset, active });
  const [revealed, reveal] = useState([]);
  const checking = useRef(null);
  const answers = hit ? [hit.best] : revealed;
  useLayoutEffect(() => {
    if (!miss) return;
    function conceal() {
      if (!document.hidden && !withheld) return;
      checking.current?.abort();
      checking.current = null;
      reveal([]); analyze(false); say("");
      setBranch(route.moves); seek(start);
    }
    conceal();
    document.addEventListener("visibilitychange", conceal);
    return () => {
      document.removeEventListener("visibilitychange", conceal);
      checking.current?.abort();
    };
  }, [miss, route, start, withheld]);

  async function loadResponse() {
    if (document.hidden || checking.current) return;
    const controller = new AbortController();
    checking.current = controller;
    say("Checking repertoire…");
    try {
      const data = { dataset, color, ...route,
        response: { revision: book.revision, ply: start } };
      const result = await readWorkspaceView("games/preview", controller.signal, { data, timeoutMs: 6000 });
      if (controller.signal.aborted || document.hidden) return;
      if (result.withheld) return onWithheld();
      if (result.kind !== "miss" || result.revision !== book.revision || result.ply !== start) {
        throw new Error("Unavailable");
      }
      if (!result.answers.length) throw new Error("Unavailable");
      reveal(result.answers);
      say("");
    } catch {
      if (!controller.signal.aborted) say("Answer unavailable. Check the current repertoire or finish any blind exercise.");
    } finally {
      if (checking.current === controller) checking.current = null;
    }
  }
  const played = route.moves[start];
  const atStart = ply === start && path.moves.every((move, index) => move === route.moves[index]);
  const prefix = route.moves.slice(0, start);
  const line = branch !== route.moves && ply > start && prefix.every((move, index) => move === branch[index])
    ? path.moves.slice(start) : [];
  const suggested = hit && !line.length ? [hit.best] : line;
  const startGame = useMemo(() => position(route, start), [route, start]);
  const terminal = useMemo(() => gap && terminalGap(startGame, history, start), [gap, startGame, history, start]);
  const san = move => play(new Chess(startGame.fen()), move).san;
  function reset() {
    setBranch(route.moves); seek(start); analyze(false);
  }
  function move(uci) {
    if (ply >= 1024) return;
    const copy = position(path);
    sounds.play(moveCue(play(copy, uci), copy));
    setBranch([...path.moves, uci]);
    seek(ply + 1);
  }
  const show = answers.length > 0;
  const shapes = show && atStart && !active
    ? [arrow(played, arrowBrush.historicalMistake), ...answers.map(answer => arrow(answer, arrowBrush.correction))]
    : analysis.arrows;
  const margin = hit?.secondScore && Number.isFinite(hit.bestScore?.white) && Number.isFinite(hit.secondScore.white)
    ? Math.abs(hit.bestScore.white - hit.secondScore.white) : null;
  return <>
    {!withheld && <AnalysisWorkspace label="Game review" board={<WorkspaceBoard
    game={game} orientation={color} learnerColor={color} identity={JSON.stringify([start, branch])}
    history={timeline} ply={ply} seek={seek}
    onMove={move} onRejectedMove={() => sounds.play("illegal")} threatActive={active}
    analysis={{ ...analysis, arrows: shapes }} />}
    tools={active && <WorkspaceTools game={game} analysis={analysis} dataset={dataset} book={null}
      practiceColor={color} onMove={move} playedMove={atStart ? played : undefined} comparison={false} />}>
    <h2>{gap ? "Extend your repertoire" :
      hit ? "Review the mistake" : miss ? "Repertoire response" : "Game replay"}</h2>
    {feedback && <p role="status">{feedback}</p>}
    {show && <p>You played <strong>{san(played)}</strong> {hit && score(hit.playedScore)} · {hit ? "Best" : "In book"}{" "}
      <strong>{answers.map(san).join(" or ")}</strong> {hit && score(hit.bestScore)}</p>}
    {show && hit && <p>Depth 20 · {margin !== null ? "Next best is " + margin + " cp behind." : "Check alternatives before saving."}
      {margin !== null && margin < 50 && " Several moves are close. A single-answer card may be too strict."}</p>}
    {gap && <p>{terminal ? "The position ends the game." : "Play your preferred response on the board. You can extend the line before saving."}</p>}
    <div className="controls">
      <button onClick={reset}>Return to position</button>
      {miss && !show && <button onClick={() => loadResponse()}>Show repertoire moves</button>}
      {gap && !terminal && <button disabled={!line.length} onClick={() => setSave("gap")}>Add to repertoire</button>}
      {hit && <button onClick={() => setSave("card")}>Create card</button>}
      <button onClick={() => analyze(!analysisOpen)}>
        {active ? "Hide analysis" : "Analyze"}
      </button>
    </div>
    </AnalysisWorkspace>}
    {save && <PasteSave mode={save} withheld={withheld} dataset={dataset} fen={route.fen} moves={prefix} color={color}
      line={suggested} onClose={() => setSave(null)} />}
  </>;
}
