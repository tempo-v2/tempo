import { useEffect, useRef, useState } from "react";
import { readView, retryView } from "./api.js";

const addressMatches = (reply, dataset) =>
  reply?.dataset === dataset && /^\d{4}-\d{2}-\d{2}$/.test(reply.day);
const countIsValid = (value, minimum) => Number.isSafeInteger(value) && value >= minimum;

export function useOpeningCorrectionCount(dataset, studyDay, enabled) {
  const [read, setRead] = useState(null);
  const invalidate = useRef(null);
  useEffect(() => {
    setRead(null);
    if (!enabled || !dataset) return;
    let active = true;
    let pending = null;
    let dirty = false;
    const updating = () => setRead(previous => ({
      dataset, day: previous?.day, confirmed: previous?.confirmed, state: "updating",
    }));
    async function refresh() {
      if (!active || pending || document.hidden) return;
      const request = new AbortController();
      pending = request;
      dirty = false;
      try {
        const reply = await retryView(async () => {
          try {
            return await readView("study/opening-corrections", request.signal);
          } catch (error) {
            if (active && !dirty) updating();
            throw error;
          }
        }, request.signal);
        if (!active || dirty) return;
        if (!addressMatches(reply, dataset) ||
            !(reply.state === "exact" && countIsValid(reply.count, 0) ||
              reply.state === "limited" && countIsValid(reply.at_least, 1) ||
              ["updating", "unavailable"].includes(reply.state))) {
          throw new Error("Opening corrections were unavailable.");
        }
        setRead(previous => ({
          ...reply,
          confirmed: reply.state === "exact" ? reply.count
            : previous?.day === reply.day ? previous.confirmed : undefined,
        }));
      } catch {
        if (active && !dirty) setRead({ dataset, state: "unavailable" });
      } finally {
        pending = null;
        if (dirty) void refresh();
      }
    }
    invalidate.current = () => {
      updating();
      dirty = true;
      void refresh();
    };
    function onVisibility() {
      if (document.hidden) {
        dirty = true;
        pending?.abort();
        updating();
      } else {
        void refresh();
      }
    }
    void refresh();
    const timer = setInterval(refresh, 15_000);
    window.addEventListener("focus", refresh);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      active = false;
      invalidate.current = null;
      pending?.abort();
      clearInterval(timer);
      window.removeEventListener("focus", refresh);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [dataset, enabled]);
  const current = enabled && read?.dataset === dataset &&
    (!studyDay || !read.day || read.day >= studyDay) ? read : null;
  return [current ?? { state: "updating" }, invalidate];
}

export function openingCorrectionLabel(read) {
  if (read.state === "unavailable") return "Opening corrections from games unavailable";
  if (read.state === "limited") return `${read.at_least}+ opening corrections from games`;
  if (read.confirmed === undefined) return "— opening corrections from games";
  return `${read.confirmed} opening ${read.confirmed === 1 ? "correction" : "corrections"} from games`;
}
