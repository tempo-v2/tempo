import React, { useEffect, useState } from "react";
import { visibleOpeningReport, readWorkspaceView } from "./api.js";

const artwork = new Map([
  ["checkmate", ["checkmate", "Checkmate"]],
  ["blunder", ["blunder", "Blunder"]],
  ["sacrifice", ["sacrifice", "Sound sacrifice"]],
  ["only_move", ["only-move", "Only move"]],
  ["white_slight", ["white-slight", "White is slightly better"]],
  ["black_slight", ["black-slight", "Black is slightly better"]],
  ["white_better", ["white-better", "White is better"]],
  ["black_better", ["black-better", "Black is better"]],
  ["white_winning", ["white-winning", "White is winning"]],
  ["black_winning", ["black-winning", "Black is winning"]],
]);

export function MoveGlyphs({ glyphs }) {
  const shown = new Set(Array.isArray(glyphs) ? glyphs : []);
  return [...artwork].filter(([id]) => shown.has(id)).map(([id, [src, label]]) =>
    <img key={id} className="move-glyph" src={`/assets/glyph-${src}.svg`} alt={label} title={label} />);
}

export function boardGlyphs(move, game, saved = []) {
  if (!move) return null;
  return { square: move[1], glyphs: game.isCheckmate()
    ? ["checkmate", ...saved.filter(id => id === "only_move" || id === "sacrifice")]
    : saved };
}

export function BoardGlyphs({ square, glyphs, orientation }) {
  if (!glyphs.length || !/^[a-h][1-8]$/.test(square)) return null;
  const file = square.charCodeAt(0) - 97;
  const rank = Number(square[1]) - 1;
  const black = orientation === "black";
  return <div className="board-move-glyphs" style={{
    left: `${(black ? 7 - file : file) * 12.5}%`,
    top: `${(black ? rank : 7 - rank) * 12.5}%`,
  }}><MoveGlyphs glyphs={glyphs} /></div>;
}

export function useMoveGlyphs(kind, dataset, id, step, visible) {
  const path = visible ? `move-glyphs/${kind}/${id}?` + new URLSearchParams({ dataset, step }) : null;
  const [saved, setSaved] = useState(null);
  useEffect(() => {
    setSaved(null);
    if (!path) return;
    return visibleOpeningReport(async signal => {
      try {
        const result = await readWorkspaceView(path, signal, { key: "move-glyphs" });
        if (!signal.aborted && Array.isArray(result?.move) && Array.isArray(result?.played) &&
            result.move.length <= 4 && result.played.length <= 4) {
          setSaved({ path, move: result.move, played: result.played });
        } else if (!signal.aborted) setSaved(null);
      } catch {
        if (!signal.aborted) setSaved(null);
      }
    }, 5000, () => setSaved(null)).stop;
  }, [path]);
  return path && saved?.path === path ? saved : null;
}
