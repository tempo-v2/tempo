import React from "react";
import { position } from "./board.jsx";

const analysis = "https://lichess.org/analysis";

export function lichessPgnUrl(pgn, color) {
  // Lichess treats plus signs in the path as spaces.
  return `${analysis}/pgn/${encodeURIComponent(pgn.replaceAll("+", ""))}?color=${color}`;
}

export function LichessAnalysis({ route, color, opening = false, fromCurrentPosition = false, onOpen }) {
  const game = position(route);
  const pgn = game.pgn();
  const url = lichessPgnUrl(pgn, color);
  // Lichess clips long inline PGNs.
  if (url.length - `${analysis}/pgn/?color=${color}`.length <= 5000) {
    return <a className="lichess-analysis-link" href={url} onClick={onOpen}
      target="_blank" rel="noopener noreferrer">Analyze on Lichess</a>;
  }
  return <>
    <a className="lichess-analysis-link" href={`${analysis}/standard/${encodeURIComponent(fromCurrentPosition ? game.fen() : route.fen)}?color=${color}`}
      onClick={onOpen} target="_blank" rel="noopener noreferrer">Analyze {fromCurrentPosition ? "current" : "starting"} position on Lichess</a>
    <a className="lichess-analysis-link" href={`data:application/x-chess-pgn,${encodeURIComponent(pgn)}`}
      download={opening ? "tempo-opening.pgn" : "tempo-puzzle.pgn"}>Download full {opening ? "opening" : "puzzle"} PGN</a>
  </>;
}
