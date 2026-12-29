import { useEffectEvent, useLayoutEffect, useRef } from "react";

export const successPauseMs = 1500;

// A visible result gets a fresh feedback interval whenever a temporary hold ends.
export function useSuccessContinuation(identity, held, advance) {
  const advanced = useRef(null);
  const continueExercise = useEffectEvent(() => {
    if (held || document.hidden || identity === null || advanced.current === identity) return;
    advanced.current = identity;
    advance();
  });
  useLayoutEffect(() => {
    if (held || identity === null || advanced.current === identity) return;
    let timer;
    function schedule() {
      clearTimeout(timer);
      if (!document.hidden) timer = setTimeout(continueExercise, successPauseMs);
    }
    document.addEventListener("visibilitychange", schedule);
    schedule();
    return () => {
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", schedule);
    };
  }, [identity, held]);
}
