import { Chess } from "chess.js";
import { commandAttempt } from "./api.js";
import { answerPayload, isMove, resolveAnswer } from "./answer-journal.js";
import { decodeContrast } from "./contrast.jsx";
import { decodeOpeningLine } from "./opening_line.jsx";
import { decodePuzzle } from "./puzzle_play.jsx";

function playableMoves(fen, incompleteReply) {
  try {
    return new Set(new Chess(fen).moves({ verbose: true }).map((move) => move.lan));
  } catch {
    throw new Error(incompleteReply);
  }
}

function decodeResult(body, incompleteReply, playable) {
  if (!["Good", "Again"].includes(body?.rating) ||
      !Array.isArray(body.answers) || !body.answers.length || !body.answers.every(isMove) ||
      !body.answers.includes(body.display_move) ||
      (playable && body.answers.some((move) => !playable.has(move)))) {
    throw new Error(incompleteReply);
  }
  if (body.correction && (body.rating !== "Again" || ![0,1].includes(body.correction.step) ||
      body.correction.guide !== (body.correction.step === 0 ? body.display_move : null) ||
      typeof body.correction.fen !== "string")) throw new Error(incompleteReply);
  return body;
}

export function decodeStudyReply(body, dataset) {
  if (body === null) return null;
  if (body?.activity_mode === "contrast") return decodeContrast(body, dataset);
  if (body?.activity_mode === "opening_line") return decodeOpeningLine(body, dataset);
  const incomplete = "The Study reply was incomplete. Retry.";
  if (!Number.isSafeInteger(body?.attempt) || body.attempt <= 0 ||
      typeof body.dataset !== "string" || !body.dataset || (dataset && body.dataset !== dataset) ||
      body.kind !== "tactic" || !["white", "black"].includes(body.color) ||
      !["single_answer", "full_line"].includes(body.activity_mode) ||
      typeof body.fen !== "string" || !body.fen ||
      !Array.isArray(body.legal) || !body.legal.every(isMove)) {
    throw new Error(incomplete);
  }
  // The server supplies the allowed moves. Verify that the board can render
  // those moves and the feedback from this position before replacing the card.
  const playable = playableMoves(body.fen, incomplete);
  const fullLine = body.activity_mode === "full_line";
  if (fullLine ? body.result !== null : body.puzzle !== undefined) throw new Error(incomplete);
  const puzzle = fullLine ? decodePuzzle(body.puzzle, "study", { dataset: body.dataset }) : null;
  const result = body.result === null ? null : decodeResult(body.result, incomplete, playable);
  if (body.legal.some((move) => !playable.has(move)) || (result === null && body.legal.length === 0)) {
    throw new Error(incomplete);
  }
  return {
    ...body,
    puzzle,
    result,
  };
}

// A typed terminal reply ends this exact intent. Transport failure keeps it pending.
export async function deliverAnswer(intent, fen, onStaleDataset, send = commandAttempt) {
  let result;
  try {
    const body = await send("study/answer", answerPayload(intent));
    const incomplete = "The Answer reply was incomplete. Retry.";
    if (body?.accepted === true) {
      if (!["opening_answer_withheld", "view_unavailable"].includes(body.code) ||
          body.dataset !== intent.dataset || body.attempt !== intent.attempt) throw new Error(incomplete);
      await resolveAnswer(intent).catch(() => {});
      return { accepted: true };
    }
    // A mounted answer renders here. Startup replay renders from Current instead.
    const playable = fen === undefined ? undefined : playableMoves(fen, incomplete);
    result = decodeResult(body, incomplete, playable);
  } catch (error) {
    if (error.code === "refresh_required") {
      // The server rejected this exact legacy action before grading.
      await resolveAnswer(intent);
      return null;
    }
    if (error.code === "stale_dataset") {
      onStaleDataset?.(intent.dataset);
      return null;
    }
    if (!["stale_attempt", "answer_conflict"].includes(error.code)) throw error;
  }
  // A failed journal cleanup can cause an exact replay. Acceptance stays authoritative.
  void resolveAnswer(intent).catch(() => {});
  return result;
}
