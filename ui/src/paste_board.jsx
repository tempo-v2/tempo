import React, { useLayoutEffect, useMemo, useRef, useState } from "react";
import { Chess } from "chess.js";
import { api } from "./api.js";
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
  const [blind, hide] = useState(miss || Boolean(hit));
  const [attempt, advance] = useState(0);
  const [feedback, say] = useState("");
  const [analysisOpen, analyze] = useState(false);
  const [save, setSave] = useState(null);
  const [branch, setBranch] = useState(route.moves);
  const [ply, seek] = useState(start);
  const path = useMemo(() => ({ fen: route.fen, moves: branch.slice(0, ply) }), [route, branch, ply]);
  const game = useMemo(() => position(path), [path]);
  const timeline = useMemo(() => branch === route.moves ? history :
    position({ fen: route.fen, moves: branch }).history({ verbose: true }), [branch, route, history]);
  const active = !withheld && analysisOpen && !blind && !save;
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
      reveal([]); hide(true); analyze(false); say("");
      setBranch(route.moves); seek(start);
    }
    conceal();
    document.addEventListener("visibilitychange", conceal);
    return () => {
      document.removeEventListener("visibilitychange", conceal);
      checking.current?.abort();
    };
  }, [miss, route, start, withheld]);

  async function practice(movement, openAnalysis = false) {
    if (document.hidden || checking.current) return;
    const controller = new AbortController();
    checking.current = controller;
    say("Checking repertoire…");
    try {
      const result = await api("games/preview", { dataset, color, ...route,
        practice: { revision: book.revision, ply: start, movement } },
        AbortSignal.any([controller.signal, AbortSignal.timeout(6000)]), { requireJson: true });
      if (controller.signal.aborted || document.hidden) return;
      if (result.withheld) return onWithheld();
      if (result.kind !== "miss" || result.revision !== book.revision || result.ply !== start) {
        throw new Error("Unavailable");
      }
      if (movement && !result.answers.includes(movement)) {
        say("Try another move. This review is ungraded.");
        return;
      }
      if (!result.answers.length) throw new Error("Unavailable");
      reveal(result.answers);
      say(movement ? "Correct. No grade recorded." : "");
      hide(false); analyze(openAnalysis);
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
  function reset(practice) {
    if (practice) reveal([]);
    setBranch(route.moves); seek(start); hide(practice); say(""); analyze(false);
  }
  function move(uci) {
    // The board stages a legal move until its position identity changes.
    // Even a rejected practice move must restore input at the same FEN.
    if (blind) advance(value => value + 1);
    if (blind && miss) return void practice(uci);
    if (blind) {
      if (!answers.includes(uci)) { say("Try another move. This review is ungraded."); return; }
      say("Correct. No grade recorded."); hide(false); return;
    }
    if (ply >= 1024) return;
    const copy = position(path);
    sounds.play(moveCue(play(copy, uci), copy));
    setBranch([...path.moves, uci]);
    seek(ply + 1);
  }
  const show = !blind && (hit || miss);
  const shapes = show && atStart && !active
    ? [arrow(played, arrowBrush.historicalMistake), ...answers.map(answer => arrow(answer, arrowBrush.correction))]
    : analysis.arrows;
  const margin = hit?.secondScore && Number.isFinite(hit.bestScore?.white) && Number.isFinite(hit.secondScore.white)
    ? Math.abs(hit.bestScore.white - hit.secondScore.white) : null;
  return <>
    {!withheld && <AnalysisWorkspace label="Game review" board={<WorkspaceBoard
    game={game} orientation={color} learnerColor={color} identity={JSON.stringify([start, branch, blind, attempt])}
    history={blind ? history.slice(0, start) : timeline} ply={ply} seek={blind ? () => {} : seek}
    onMove={move} onRejectedMove={() => sounds.play("illegal")} threatActive={active}
    analysis={{ ...analysis, arrows: shapes }} />}
    tools={active && <WorkspaceTools game={game} analysis={analysis} dataset={dataset} book={null}
      practiceColor={color} onMove={move} playedMove={atStart ? played : undefined} comparison={false} />}>
    <h2>{blind ? "What do you play here?" : gap ? "Extend your repertoire" :
      hit ? "Review the mistake" : miss ? "Repertoire response" : "Game replay"}</h2>
    {feedback && <p role="status">{feedback}</p>}
    {show && <p>You played <strong>{san(played)}</strong> {hit && score(hit.playedScore)} · {hit ? "Best" : "In book"}{" "}
      <strong>{answers.map(san).join(" or ")}</strong> {hit && score(hit.bestScore)}</p>}
    {show && hit && <p>Depth 20 · {margin !== null ? "Next best is " + margin + " cp behind." : "Check alternatives before saving."}
      {margin !== null && margin < 50 && " Several moves are close. A single-answer card may be too strict."}</p>}
    {gap && <p>{terminal ? "The position ends the game." : "Play your preferred response on the board. You can extend the line before saving."}</p>}
    <div className="controls">
      {blind ? <button onClick={() => { if (miss) return void practice(null); say(""); hide(false); }}>Reveal answer</button> :
        <>{(miss || hit) && <button onClick={() => reset(true)}>Try again</button>}
          <button onClick={() => reset(false)}>Return to position</button>
          {gap && !terminal && <button disabled={!line.length} onClick={() => setSave("gap")}>Add to repertoire</button>}
          {hit && <button onClick={() => setSave("card")}>Create card</button>}</>}
      <button onClick={() => { if (blind && miss) return void practice(null, true); hide(false); say(""); analyze(!analysisOpen); }}>{active ? "Hide analysis" : "Analyze"}</button>
    </div>
    </AnalysisWorkspace>}
    {save && <PasteSave mode={save} withheld={withheld} dataset={dataset} fen={route.fen} moves={prefix} color={color}
      line={suggested} onClose={() => setSave(null)} />}
  </>;
}
