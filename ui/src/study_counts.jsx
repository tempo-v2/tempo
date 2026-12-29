import React, { useEffect, useRef, useState } from "react";
import { readView, retryView } from "./api.js";

function validStudyCount(value) {
  return (Number.isSafeInteger(value) && value >= 0) ||
    (Number.isSafeInteger(value?.at_least) && value.at_least >= 0);
}

const studyCountFields = ["new", "reviews", "captured", "games"];
const isPartialStudyCount = value => typeof value !== "number" && value.at_least < 10_000;

function formatStudyCount(value) {
  if (value == null) return "—";
  return typeof value === "number" ? String(value) : `${value.at_least.toLocaleString("en-US")}+`;
}

export function useStudyCounts(dataset, enabled) {
  const [snapshot, setSnapshot] = useState(null);
  const [readState, setReadState] = useState("updating");
  const invalidate = useRef(null);
  useEffect(() => {
    if (!enabled) {
      setSnapshot(null);
      setReadState("updating");
      return;
    }
    let active = true;
    let pending = null;
    let dirty = false;
    async function refresh() {
      if (!active || pending || document.hidden) return;
      const request = new AbortController();
      pending = request;
      dirty = false;
      try {
        const totals = await retryView(async () => {
          try {
            return await readView("study/counts", request.signal);
          } catch (error) {
            if (active && !dirty) {
              markUnconfirmed();
              setReadState("updating");
            }
            throw error;
          }
        }, request.signal);
        if (active && !dirty && totals === null) {
          // Queue has no row for the current Study day yet.
          setSnapshot(null);
          setReadState("empty");
          return;
        }
        const valid = [...studyCountFields, "immediate"].every(field => validStudyCount(totals?.[field])) &&
          typeof totals.dataset === "string" && Boolean(totals.dataset) &&
          typeof totals.preparing === "boolean" && typeof totals.day === "string" &&
          /^\d{4}-\d{2}-\d{2}$/.test(totals.day) &&
          (totals.order_has_work == null || typeof totals.order_has_work === "boolean");
        if (active && !dirty && valid) {
          setReadState("ready");
          setSnapshot(previous => {
            const sameDay = previous?.latest.dataset === totals.dataset &&
              previous.latest.day === totals.day;
            const confirmed = sameDay ? { ...previous.confirmed } : {};
            for (const field of studyCountFields) {
              if (!isPartialStudyCount(totals[field])) confirmed[field] = totals[field];
            }
            return { latest: totals, confirmed, fresh: true };
          });
        } else if (active && !dirty) {
          markUnconfirmed();
          setReadState("unavailable");
        }
      } catch {
        if (active && !dirty) {
          markUnconfirmed();
          setReadState("unavailable");
        }
      } finally {
        pending = null;
        if (dirty) refresh();
      }
    }
    function markUnconfirmed() {
      setSnapshot(previous => previous?.fresh ? { ...previous, fresh: false } : previous);
    }
    invalidate.current = () => {
      setReadState("updating");
      markUnconfirmed();
      dirty = true;
      refresh();
    };
    function onVisibility() {
      if (document.hidden) {
        dirty = true;
        markUnconfirmed();
        pending?.abort();
      } else {
        refresh();
      }
    }
    refresh();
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
  }, [enabled]);
  const counts = enabled && snapshot?.latest.dataset === dataset ? snapshot : null;
  const partial = counts && studyCountFields.some(field => isPartialStudyCount(counts.latest[field]));
  const displayCounts = counts && Object.fromEntries(studyCountFields.map(field => {
    const current = counts.latest[field];
    if (!isPartialStudyCount(current)) return [field, current];
    return [field, counts.confirmed[field] ?? (current.at_least > 0 ? current : null)];
  }));
  // Last confirmed numbers can fill the display. Only a fresh snapshot can signal work.
  return {
    latest: counts?.latest,
    fresh: counts?.fresh ? counts.latest : null,
    display: displayCounts,
    updating: readState === "updating" || (readState === "ready" && (!counts?.fresh || partial)),
    unavailable: readState === "unavailable",
    invalidate,
  };
}

export function StudyTotals({ counts }) {
  return <div className="study-totals">
    <span><strong>{formatStudyCount(counts.new)}</strong> new</span>
    <span className="count-separator" aria-hidden="true"> · </span>
    <span><strong>{formatStudyCount(counts.reviews)}</strong> {counts.reviews === 1 ? "review" : "reviews"}</span>
    <span className="count-separator" aria-hidden="true"> · </span>
    <span><strong>{formatStudyCount(counts.captured)}</strong> captured {counts.captured === 1 ? "puzzle" : "puzzles"}</span>
    <span className="count-separator" aria-hidden="true"> · </span>
    <span><strong>{formatStudyCount(counts.games)}</strong> game {counts.games === 1 ? "puzzle" : "puzzles"}</span>
  </div>;
}
