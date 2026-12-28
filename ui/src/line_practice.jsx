import { useShuffle, drawLook } from "./practice_look.js";
import React, { useMemo, useState } from "react";
import { Chess } from "chess.js";
import { ChessBoard, moveSquares, position } from "./board.jsx";

function label(move) {
  return move.before.split(" ").at(-1) + (move.color === "w" ? "." : "…") + move.san;
}

// Local rehearsal of the already visible tape. No Study request or grade.
export function LinePractice({ selection, onExit }) {
  const { color, route, moves, name } = selection;
  const history = useMemo(() => position(route ?? { moves }).history({ verbose: true }), [route, moves]);
  const starts = history.flatMap((move, index) => move.color === color[0] ? [index] : []);
  const [start, setStart] = useState(selection.practiceAt ?? starts[0]);
  const [ply, setPly] = useState(null);
  const shuffle = useShuffle();
  const [look, setLook] = useState(null);
  const [retry, setRetry] = useState(0);
  const [feedback, setFeedback] = useState("");
  if (!starts.length) return <p>Include a move for {color} before practising. <button onClick={onExit}>Back to line study</button></p>;
  const done = ply >= history.length && ply !== null;
  const game = new Chess(done ? history.at(-1).after : history[ply ?? start].before);
  const last = history[(done ? history.length : ply ?? start) - 1];
  function restart() {
    setLook(shuffle ? drawLook() : null);
    setPly(start);
    setFeedback("");
  }
  function play(move) {
    if (move !== history[ply].lan) {
      setRetry(value => value + 1);
      setFeedback("That differs from the line. Try again.");
      return;
    }
    setFeedback("");
    setPly(Math.min(ply + 2, history.length));
  }
  return <section>
    <h1>{name} · Practise a continuation</h1>
    <div className="split">
      <ChessBoard look={shuffle ? look : null} game={game} orientation={color} learnerColor={color} identity="line-practice"
        boardKey={[ply, retry]} lastMove={moveSquares(last?.lan)}
        legal={game.moves({ verbose: true }).map(move => move.lan)}
        onMove={ply !== null && !done ? play : undefined} />
      <div>
        <p>Play {color} through move {history.at(-1).before.split(" ").at(-1)}. Your opponent replies automatically. Review dates stay unchanged.</p>
        {ply === null ? <>
          <label>Start at <select value={start} onChange={event => setStart(Number(event.target.value))}>
            {starts.map(i => <option key={i} value={i}>{label(history[i])}{i ? " after " + label(history[i - 1]) : ""}</option>)}
          </select></label>
          <button className="primary" onClick={restart}>Start practice</button>
        </> : done ? <>
          <p role="status">Completed {label(history[start])} through {label(history.at(-1))}.</p>
          <button onClick={restart}>Practise again</button>
        </> : <>
          <p role="status">{last && "After " + label(last) + " · "}Your move as {color}. {feedback}</p>
          <button onClick={() => setFeedback("Play " + label(history[ply]))}>Show move</button>
        </>}
        {ply !== null && <button onClick={() => { setPly(null); setLook(null); setFeedback(""); }}>Change start</button>}
        <button onClick={onExit}>Back to line study</button>
      </div>
    </div>
  </section>;
}
