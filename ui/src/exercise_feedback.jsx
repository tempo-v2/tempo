import { arrowBrush } from "./arrow_presentation.js";
import React from "react";
import { Chess } from "chess.js";
import { play } from "./board.jsx";

export function moveShapes(movement, brush = arrowBrush.correction) {
  if (!movement) return [];
  const orig = movement.slice(0, 2);
  const dest = movement.slice(2, 4);
  return [{ orig, dest, brush }, { orig: dest, brush }];
}

// Presentation uses the validated, issued answer. It neither changes a receipt
// nor submits the demonstrated move as another assessment.
export function answerPresentation(fen, answers, displayMove = answers[0]) {
  if (!answers.length || !answers.includes(displayMove)) {
    throw new Error("The exercise answer is incomplete.");
  }
  const game = new Chess(fen);
  const movement = play(game, displayMove);
  return {
    game,
    lastMove: [movement.from, movement.to],
    shapes: moveShapes(displayMove),
  };
}

export function ExerciseFeedback({ fen, answers, rating, guide = false, showAnswer = true, children }) {
  const answer = answers.map(movement => play(new Chess(fen), movement).san).join(" or ");
  return <>
    <div className="controls">
      <strong role="status">{rating}</strong>
      {children}
    </div>
    {showAnswer && <div className="feedback">
      <p>{guide ? "Play " : "Answer: "}{answer}</p>
    </div>}
  </>;
}
