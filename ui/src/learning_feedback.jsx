import React, { useLayoutEffect, useState, useRef } from "react";

import { Chess } from "chess.js";
import { commandAttempt } from "./api.js";

export const feedbackHoldMs = 500;
export const feedbackFadeMs = 200;

// The owning controller supplies a settled decision and its visibility.
export function useLearningFeedback(identity, kind, held) {
  const [shown, setShown] = useState(null);
  const [finished, setFinished] = useState(null);
  useLayoutEffect(() => {
    if (!identity || !kind || held || finished === identity) return;
    let timer;
    function schedule() {
      clearTimeout(timer);
      if (document.hidden) { setShown(null); return; }
      setShown(identity);
      timer = setTimeout(() => {
        setFinished(identity);
        setShown(null);
      }, feedbackHoldMs + feedbackFadeMs);
    }
    schedule();
    document.addEventListener("visibilitychange", schedule);
    return () => {
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", schedule);
      setShown(null);
    };
  }, [identity, kind, held, finished]);
  return {
    waiting: Boolean(identity && kind && finished !== identity),
    overlay: shown === identity && !held && kind ? <span key={identity}
      className={`learning-feedback learning-feedback-${kind}`} role="status"
      aria-label={kind === "wrong" ? "Incorrect" : kind === "corrected" ? "Correction complete" : "Correct"}>
      {kind === "wrong" ? "✕" : "✓"}
    </span> : null,
  };
}


export function useCorrectionMove({ dataset, activity, correction, endpoint, onView, onWithheld }) {
  const [delivery, setDelivery] = useState(null);
  const active = useRef(null);
  const identity = JSON.stringify([dataset, activity, correction?.step]);
  const latest = useRef(identity);
  latest.current = identity;
  const mounted = useRef(false);
  useLayoutEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);
  const current = delivery?.identity === identity ? delivery : null;
  async function move(played) {
    if (!correction?.guide || played !== correction.guide || active.current === identity) return;
    active.current = identity;
    setDelivery({ identity, played, error: null });
    try {
      const result = await commandAttempt(endpoint, { dataset, activity, step: correction.step, played });
      if (result?.accepted === true) {
        if (!onWithheld || !["opening_answer_withheld", "view_unavailable"].includes(result.code) ||
            result.dataset !== dataset || result.activity !== activity || result.step !== correction.step) {
          throw new Error("The correction reply was incomplete. Retry.");
        }
        if (mounted.current && latest.current === identity) onWithheld();
        return;
      }
      const board = new Chess(correction.fen);
      if (!result || !Number.isSafeInteger(result.step) || result.step <= correction.step || result.step > correction.step + 2 ||
          !Array.isArray(result.playback?.moves) || result.playback.moves[0] !== played ||
          result.playback.moves.length !== result.step - correction.step || result.playback.before !== correction.fen) {
        throw new Error("The correction reply was incomplete. Retry.");
      }
      for (const movement of result.playback.moves) board.move({ from: movement.slice(0,2), to: movement.slice(2,4), promotion: movement[4] });
      if (board.fen() !== result.fen || (result.guide !== null && !board.moves({verbose:true}).some(move => move.lan === result.guide))) {
        throw new Error("The correction reply was incomplete. Retry.");
      }
      if (mounted.current && latest.current === identity) await onView(result);
    } catch (error) {
      if (mounted.current && latest.current === identity) setDelivery({ identity, played, error: error.message });
    } finally {
      if (active.current === identity) active.current = null;
      if (mounted.current) setDelivery(state => state?.identity === identity && !state.error ? null : state);
    }
  }
  return { move, pending: Boolean(current && !current.error),
    error: current?.error && <p role="alert">{current.error} <button onClick={() => move(current.played)}>Retry correction</button></p> };
}
