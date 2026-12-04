import React from "react";
import { position } from "./board.jsx";

const analysis = "https://lichess.org/analysis";

export function LichessAnalysis({ route, color }) {
  const pgn = position(route).pgn();
  // Lichess treats plus signs in the path as spaces and clips PGN at 5,000 characters.
  const inline = encodeURIComponent(pgn.replaceAll("+", ""));
  if (inline.length <= 5000) {
    return <a className="lichess-analysis-link" href={`${analysis}/pgn/${inline}?color=${color}`}
      target="_blank" rel="noopener noreferrer">Analyze on Lichess</a>;
  }
  return <>
    <a className="lichess-analysis-link" href={`${analysis}/standard/${encodeURIComponent(route.fen)}?color=${color}`}
      target="_blank" rel="noopener noreferrer">Analyze starting position on Lichess</a>
    <a className="lichess-analysis-link" href={`data:application/x-chess-pgn,${encodeURIComponent(pgn)}`}
      download="tempo-puzzle.pgn">Download full puzzle PGN</a>
  </>;
}
