import { disposableAttempt } from "./api.js";

// Only a published route id crosses into the existing Recall / Learn commands.
// A ranking page is disposable, never an assessment or proof of practice.
export async function selectStudyRoute(selection, mode, previous, signal) {
  const { dataset, repertoire, color, revision, moves } = selection;
  const key = JSON.stringify([dataset, repertoire, color, revision, moves, mode]);
  let exclude = previous?.key === key ? previous.lines : [];
  const deadline = AbortSignal.any([signal, AbortSignal.timeout(30000)]);
  for (;;) {
    let best = null;
    let after;
    do {
      if (document.hidden) throw new DOMException("Position selection hidden", "AbortError");
      const page = await disposableAttempt("drill/position",
        { dataset, repertoire, color, revision, moves, mode, exclude, after }, deadline, 5000);
      deadline.throwIfAborted();
      if (page?.kind === "withheld") throw new Error("Finish the active opening exercise before choosing a line.");
      if (page?.kind !== "page") throw new Error("Reopen the repertoire to refresh its saved moves.");
      const candidate = page.best;
      if (candidate && (!best || (candidate.exact !== best.exact ? candidate.exact : candidate.score > best.score)))
        best = candidate;
      after = page.after;
    } while (after);
    if (best) return { line: best.line, key, lines: [...exclude.slice(-127), best.line] };
    if (!exclude.length) throw new Error(mode === "review" ? "No learned moves to review here." : "No new moves to learn here.");
    exclude = [];
  }
}
