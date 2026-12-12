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
  if (reply?.status === "evaluated" && /^[a-h][1-8][a-h][1-8][qrbn]?$/.test(reply.uci) &&
      typeof reply.san === "string" && reply.san.length > 0 && reply.san.length <= 12 &&
      validScore(reply.before) && validScore(reply.after)) {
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

const messages = {
  loading: "Checking threat…",
  busy: "Stockfish is busy.",
  unavailable: "Threat analysis is unavailable.",
  terminal: "This position has ended.",
  in_check: "The side to move is in check.",
};

export function useThreatOverlay({ fen, turn, scope, active, stockfishPending }) {
  const shown = useContext(ThreatVisibility) && active;
  const documentVisible = useSyncExternalStore(subscribeVisibility, visibleDocument);
  const [toggle, setToggle] = useState({ scope, enabled: false });
  const [readyPosition, setReadyPosition] = useState(null);
  if (toggle.scope !== scope) setToggle({ scope, enabled: false });

  const enabled = shown && toggle.scope === scope && toggle.enabled;
  const key = JSON.stringify([scope, fen]);
  const visible = enabled && documentVisible;
  // Once this position can dispatch, a later retry of ordinary engine
  // evidence has no effect on its threat.
  const canRead = visible && (!stockfishPending || readyPosition === key);
  if (canRead && readyPosition !== key) setReadyPosition(key);
  else if (!visible && readyPosition !== null) setReadyPosition(null);
  const { value, retry } = useAnalysisSource(key, canRead, async signal =>
    threatResult(await analysisRead("analysis/threat", { fen }, 5500, signal)));

  function flipToggle() {
    setToggle({ scope, enabled: !enabled });
  }

  function onKeyDown(event) {
    if (!shown || event.defaultPrevented || event.repeat || event.isComposing || event.nativeEvent?.isComposing ||
        event.ctrlKey || event.altKey || event.metaKey || event.shiftKey || event.key?.toLowerCase() !== "x") return;
    const target = event.target;
    if (!target?.closest?.(".board-shell, [data-board-navigation], [data-threat-toggle]") ||
        target.closest("input, textarea, select, [contenteditable], [role=dialog], .promotion") ||
        event.currentTarget.querySelector(".promotion")) return;
    event.preventDefault();
    event.stopPropagation();
    flipToggle();
  }

  const opponent = turn === "w" ? "black" : "white";
  const ready = visible && value.kind === "ready";
  const status = ready ? `${opponent === "white" ? "White" : "Black"} threat · ${value.san}`
    : messages[visible && !canRead ? "loading" : value.kind];
  const shape = ready ? {
    orig: value.uci.slice(0, 2), dest: value.uci.slice(2, 4), brush: "red",
    modifiers: { lineWidth: threatWidth(value.before, value.after, opponent), hilite: "#f7c873" },
  } : null;
  const control = shown && <div className="controls threat-controls">
    <button type="button" aria-keyshortcuts="X" aria-pressed={enabled} data-threat-toggle
      onClick={flipToggle}>Threat (X)</button>
    {visible && status && <span role="status">{status}</span>}
    {visible && ["busy", "unavailable"].includes(value.kind) &&
      <button type="button" onClick={retry}>Retry threat</button>}
  </div>;
  return { shape, control, onKeyDown };
}
