import { createContext, useEffect, useState } from "react";

const key = "tempo-v2-piece-glide-ms";
const defaultDuration = 180;
export const pieceGlideRange = { min: 80, max: 500, step: 20 };
export const PieceGlideContext = createContext(defaultDuration);

function validDuration(value) {
  const { min, max, step } = pieceGlideRange;
  return Number.isInteger(value) && value >= min && value <= max && (value - min) % step === 0;
}

function savedDuration() {
  try {
    const saved = Number(localStorage.getItem(key));
    return validDuration(saved) ? saved : defaultDuration;
  } catch {
    return undefined;
  }
}

export function usePieceGlide() {
  const [duration, setDuration] = useState(() => savedDuration() ?? defaultDuration);
  useEffect(() => {
    function refresh(event) {
      if (event.storageArea !== localStorage || (event.key !== key && event.key !== null)) return;
      const saved = savedDuration();
      if (saved !== undefined) setDuration(saved);
    }
    window.addEventListener("storage", refresh);
    return () => window.removeEventListener("storage", refresh);
  }, []);

  return {
    duration,
    save(value) {
      if (!validDuration(value)) throw new Error("Choose a valid piece glide duration.");
      setDuration(value);
      try {
        localStorage.setItem(key, String(value));
      } catch {
        throw new Error("Piece glide applies in this tab. The browser couldn’t save it.");
      }
    },
  };
}
