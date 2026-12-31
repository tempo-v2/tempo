import React, { useEffect, useRef, useState } from "react";
import { Chess } from "chess.js";
import { readWorkspaceView } from "./api.js";

// Required authoring remains separate from this disposable proposed line.
export function StockfishContinuation({ board, onUseLine }) {
  const [shown, show] = useState(false);
  const [lastMove, setLastMove] = useState(board.moveNumber() + 5);
  const [result, setResult] = useState(null);
  const delivery = useRef(null);
  useEffect(() => {
    function hide() { if (document.hidden) { delivery.current?.abort(); setResult(null); } }
    document.addEventListener("visibilitychange", hide);
    return () => { delivery.current?.abort(); document.removeEventListener("visibilitychange", hide); };
  }, []);
  async function preview() {
    if (delivery.current || document.hidden) return;
    const controller = new AbortController();
    delivery.current = controller;
    setResult({ status: "loading" });
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(12000)]);
    try {
      const draft = new Chess(board.fen());
      const moves = [];
      const notation = [];
      const dispatchDeadline = performance.now() + 7000;
      while (draft.moveNumber() <= lastMove && draft.moves().length) {
        if (performance.now() >= dispatchDeadline) throw new Error("Stockfish continuation timed out.");
        const reply = await readWorkspaceView("openings/engine-moves", signal, {
          key: "openings/continuation", data: { fen: draft.fen() }, timeoutMs: 12000,
        });
        if (reply?.status !== "ranked") throw new Error("Stockfish is unavailable. Try again.");
        const move = draft.moves({ verbose: true }).find(candidate => candidate.lan === reply.first_moves?.[0]);
        if (!move) throw new Error("Stockfish returned an illegal continuation.");
        notation.push(`${draft.moveNumber()}${move.color === "w" ? "." : "..."}${move.san}`);
        moves.push(move.lan); draft.move(move);
      }
      if (!controller.signal.aborted) setResult({ status: "line", moves, notation });
    } catch (error) { if (!controller.signal.aborted) setResult({ status: "error", message: error.message }); }
    finally { if (delivery.current === controller) delivery.current = null; }
  }
  if (!shown) return <button type="button" onClick={() => show(true)}>Build a line with Stockfish</button>;
  const loading = result?.status === "loading";
  return <section aria-label="Stockfish continuation">
    <label>Through full move <input type="number" min={board.moveNumber()} max={board.moveNumber() + 7}
      value={Number.isNaN(lastMove) ? "" : lastMove} disabled={loading} onChange={event => { setLastMove(event.target.valueAsNumber); setResult(null); }} /></label>
    <button type="button" disabled={loading || !Number.isInteger(lastMove) || lastMove < board.moveNumber() || lastMove >= board.moveNumber() + 8}
      onClick={preview}>Preview Stockfish continuation</button>
    {loading && <p role="status">Checking Stockfish…</p>}
    {result?.status === "error" && <p role="status">{result.message}</p>}
    {result?.status === "line" && <><p>{result.notation.join(" ")}</p><button type="button" onClick={() => onUseLine(result.moves)}>Use this continuation</button></>}
  </section>;
}
