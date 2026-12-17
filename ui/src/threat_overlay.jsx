import React, { createContext, useContext, useState, useSyncExternalStore } from "react";
import { analysisRead, useAnalysisSource } from "./analysis_source.js";

export const ThreatVisibility = createContext(true);

function subscribeVisibility(listener) {
  document.addEventListener("visibilitychange", listener);
  return () => document.removeEventListener("visibilitychange", listener);
}

function visibleDocument() {
  return !document.hidden;
}

function validScore(score) {
  if (score?.kind === "centipawns") return Number.isSafeInteger(score.white);
  return score?.kind === "mate" && ["white", "black"].includes(score.winner) &&
    Number.isSafeInteger(score.moves) && score.moves > 0;
}

function threatResult(reply) {
  if (["busy", "unavailable", "terminal", "in_check"].includes(reply?.status)) {
    return { kind: reply.status };
  }
  if (reply?.status === "evaluated" && Array.isArray(reply.steps) &&
      reply.steps.length > 0 && reply.steps.length <= 5 &&
      ["decisive", "in_check", "terminal", "limit", "busy", "unavailable"].includes(reply.stop) &&
      reply.steps.every(step => /^[a-h][1-8][a-h][1-8][qrbn]?$/.test(step?.uci) &&
        typeof step.san === "string" && step.san.length > 0 && step.san.length <= 12 &&
        validScore(step.before) && validScore(step.after))) {
    return { ...reply, kind: "ready" };
  }
  return { kind: "unavailable" };
}

function threatWidth(before, after, opponent) {
  const mateOrder = score => score.kind === "centipawns" ? 0 : score.winner === opponent ? 1 : -1;
  const beforeMate = mateOrder(before);
  const afterMate = mateOrder(after);
  let gain;
  if (afterMate !== beforeMate) gain = afterMate > beforeMate ? 300 : 0;
  else if (afterMate) gain = 100 * afterMate * (before.moves - after.moves);
  else gain = (opponent === "white" ? 1 : -1) * (after.white - before.white);
  return 8 + Math.round(12 * Math.min(300, Math.max(0, gain)) / 300);
}

// All displayed evaluations use the conventional White perspective.
function formatScore(score) {
  if (score.kind === "mate") return `${score.winner === "white" ? "+" : "−"}M${score.moves}`;
  return formatCp(score.white);
}

function formatCp(cp) {
  return `${cp > 0 ? "+" : cp < 0 ? "−" : ""}${(Math.abs(cp) / 100).toFixed(2)}`;
}

const stopMessages = {
  decisive: "Decisive advantage or mate",
  in_check: "Check — no further pass",
  terminal: "Game ended",
  limit: "Five-move limit",
  busy: "Stockfish busy — partial sequence",
  unavailable: "Analysis budget or availability limit — partial sequence",
};

// The board's surface overlay uses its real orientation. Group labels if a
// path revisits a destination square; do not obscure or mutate the pieces.
export function ThreatNumbers({ numbers, orientation }) {
  const bySquare = new Map();
  numbers.forEach(({ square, number }) => {
    bySquare.set(square, [...(bySquare.get(square) ?? []), number]);
  });
  const black = orientation === "black";
  return [...bySquare].map(([square, order]) => {
    const file = square.charCodeAt(0) - 97;
    const rank = Number(square[1]) - 1;
    return <span key={square} className="threat-number" data-threat-square={square}
      style={{ left: `${(black ? 7 - file : file) * 12.5 + 8.5}%`,
        top: `${(black ? rank : 7 - rank) * 12.5 + 8.5}%` }}
      aria-hidden="true">{order.join(",")}</span>;
  });
}

const messages = {
  loading: "Checking threat…",
  busy: "Stockfish is busy.",
  unavailable: "Threat analysis is unavailable.",
  terminal: "This position has ended.",
  in_check: "The side to move is in check.",
};

export function useThreatOverlay({ fen, turn, scope, active, stockfishPending, shortcutScope }) {
  const shown = useContext(ThreatVisibility) && active;
  const documentVisible = useSyncExternalStore(subscribeVisibility, visibleDocument);
  const [toggle, setToggle] = useState({ scope, enabled: false });
  const [readyPosition, setReadyPosition] = useState(null);
  if (toggle.scope !== scope) setToggle({ scope, enabled: false });

  const enabled = shown && toggle.scope === scope && toggle.enabled;
  const key = JSON.stringify([scope, fen]);
  const visible = enabled && documentVisible;
  // Keep readiness across ordinary engine retries for this visit.
  const canRead = visible && (!stockfishPending || readyPosition === key);
  const nextReadyPosition = canRead ? key : null;
  if (readyPosition !== nextReadyPosition) setReadyPosition(nextReadyPosition);
  const { value, retry } = useAnalysisSource(key, canRead, async signal =>
    threatResult(await analysisRead("analysis/threat", { fen }, 5500, signal)));

  function flipToggle() {
    setToggle({ scope, enabled: !enabled });
  }

  const opponent = turn === "w" ? "black" : "white";
  const ready = visible && value.kind === "ready";
  const side = opponent === "white" ? "White" : "Black";
  const status = ready ? `${side} threat · ${value.steps.map(step => step.san).join(" → ")}`
    : messages[visible && !canRead ? "loading" : value.kind];
  const shapes = ready ? value.steps.map(step => ({
    orig: step.uci.slice(0, 2), dest: step.uci.slice(2, 4), brush: "red",
    modifiers: { lineWidth: threatWidth(step.before, step.after, opponent), hilite: "#f7c873" },
  })) : [];
  const numbers = ready ? shapes.map((shape, index) => ({
    square: shape.dest, number: index + 1,
  })) : [];
  const control = shown && <div className="controls threat-controls" data-board-shortcuts={shortcutScope}>
    <button type="button" aria-keyshortcuts="X" aria-pressed={enabled} data-threat-toggle
      onClick={flipToggle}>Threat (X)</button>
    {visible && status && <span role="status">{status}</span>}
    {ready && <div className="threat-evaluations">
      <div>White evaluation · hypothetical passes</div>
      <ol>{value.steps.map((step, index) => <li key={index}>
        <strong>{step.san}</strong> · {formatScore(step.before)} → {formatScore(step.after)}
        {step.before.kind === "centipawns" && step.after.kind === "centipawns" &&
          <> (change {formatCp(step.after.white - step.before.white)})</>}
      </li>)}</ol>
      <small>{stopMessages[value.stop]}</small>
    </div>}
    {visible && (["busy", "unavailable"].includes(value.kind) ||
      ready && ["busy", "unavailable"].includes(value.stop)) &&
      <button type="button" onClick={retry}>Retry threat</button>}
  </div>;
  return { shapes, numbers, control, toggle: shown ? flipToggle : undefined };
}
