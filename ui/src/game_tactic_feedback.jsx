import { arrowBrush } from "./arrow_presentation.js";
import { MoveGlyphs } from "./move_glyphs.jsx";
import React, { useEffect, useState } from "react";
import { Chess } from "chess.js";
import { readView, visibleOpeningReport } from "./api.js";
import { isMove } from "./answer-journal.js";
import { play } from "./board.jsx";

function validScore(score) {
  return score?.kind === "centipawns" ? Number.isSafeInteger(score.white) :
    score?.kind === "mate" && ["white", "black"].includes(score.winner) &&
    Number.isSafeInteger(score.moves) && score.moves > 0;
}

export function decodeTacticFeedback(value, fen, answer) {
  if (!value || !isMove(answer) || !isMove(value.best) || ![10, 14].includes(value.depth) ||
      !validScore(value.best_score) || !Array.isArray(value.arrows) ||
      value.arrows.length > 2) return null;
  try {
    const board = new Chess(fen);
    const color = board.turn();
    const best = play(board, value.best);
    const square = value => typeof value === "string" && /^[a-h][1-8]$/.test(value);
    for (const arrow of value.arrows) {
      if (!Array.isArray(arrow) || arrow.length !== 2) return null;
      const [orig, dest] = arrow;
      if (!square(orig) || !square(dest) || board.get(dest)?.color !== board.turn() ||
          !board.attackers(dest, color).includes(orig)) return null;
    }
    if (value.arrows.length === 2 && value.arrows[0].join("") === value.arrows[1].join("")) return null;
    const move = (root) => {
      if (!isMove(root?.first_move) || !validScore(root.score)) {
        throw new Error("Invalid tactic comparison");
      }
      return { san: play(new Chess(fen), root.first_move).san, score: root.score };
    };
    const game = move(value.game);
    const tried = value.tried ? move(value.tried) : null;
    if (value.tried?.first_move === value.game.first_move) return null;
    return { color, depth: value.depth, best: { san: best.san, score: value.best_score }, game, tried,
      submittedGlyphs: tried ? value.tried_glyphs : value.submitted_is_game === true ? value.game_glyphs : [],
      playedBest: value.game.first_move === value.best,
      differentBest: value.best !== answer,
      glyphs: { best: value.best_glyphs, game: value.game_glyphs, tried: value.tried_glyphs },
      shapes: value.best === answer ? value.arrows.map(([orig, dest]) => ({ orig, dest, brush: arrowBrush.tacticalTarget })) : [] };
  } catch {
    return null;
  }
}

// Only the visibly rendered comparison for this submitted root can cover glyphs.
export function remainingSubmittedGlyphs(annotations, rootComparison) {
  const covered = !rootComparison?.differentBest && Array.isArray(rootComparison?.submittedGlyphs)
    ? rootComparison.submittedGlyphs : [];
  return annotations?.played.filter(glyph => !covered.includes(glyph)) ?? [];
}

export function useGameTacticFeedback(card, visible) {
  const [saved, setSaved] = useState(null);
  const puzzle = card?.puzzle;
  const settled = puzzle ? puzzle.result : card?.activity_mode === "single_answer" && card.result;
  const attempt = settled && visible ? card.attempt : null;
  const dataset = attempt ? card.dataset : null;
  const fen = attempt ? (puzzle?.solution.fen ?? card.fen) : null;
  const answer = attempt ? (puzzle?.solution.moves[0] ?? card.result?.display_move) : null;
  useEffect(() => {
    if (!attempt) { setSaved(null); return; }
    return visibleOpeningReport(async signal => {
      try {
        const result = await readView(`study/tactic-feedback/${attempt}?dataset=${encodeURIComponent(dataset)}`,
          signal);
        const feedback = decodeTacticFeedback(result, fen, answer);
        if (!signal.aborted) setSaved({ dataset, attempt, fen, answer, feedback });
      } catch {
        if (!signal.aborted) setSaved(null);
      }
    }, 5000, () => setSaved(null)).stop;
  }, [dataset, attempt, fen, answer]);
  return saved?.dataset === dataset && saved.attempt === attempt && saved.fen === fen &&
    saved.answer === answer ? saved.feedback : null;
}

function learnerScore(score, color) {
  return color === "w" ? score.white : -score.white;
}

function scoreText(score, color) {
  if (score.kind === "mate") {
    const wins = score.winner[0] === color;
    return `${wins ? "You give" : "Opponent gives"} mate in ${score.moves}`;
  }
  const cp = learnerScore(score, color);
  return `${cp > 0 ? "+" : ""}${(cp / 100).toFixed(2)}`;
}

function comparisonText(score, best, color) {
  const value = scoreText(score, color);
  if (score.kind !== "centipawns" || best.kind !== "centipawns") return value;
  const loss = learnerScore(best, color) - learnerScore(score, color);
  return `${value} (${(loss / 100).toFixed(2)} pawns worse)`;
}

export function GameTacticComparison({ feedback, multipleAnswers = false }) {
  if (!feedback) return null;
  const { best, game, tried, color, depth, glyphs } = feedback;
  return <div className="feedback">
    <p>Stockfish · depth {depth}</p>
    <p>{multipleAnswers || feedback.differentBest ? "Engine preference" : "Best move"} · {best.san}<MoveGlyphs glyphs={glyphs?.best} /> · {scoreText(best.score, color)}</p>
    {feedback.playedBest ? <p>You played the engine’s best move in your game.</p> :
      <p>Played in your game · {game.san}<MoveGlyphs glyphs={glyphs?.game} /> · {comparisonText(game.score, best.score, color)}</p>}
    {tried && <p>Tried in Study · {tried.san}<MoveGlyphs glyphs={glyphs?.tried} /> · {comparisonText(tried.score, best.score, color)}</p>}
  </div>;
}
