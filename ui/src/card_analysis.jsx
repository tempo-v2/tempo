import React, { useEffect, useLayoutEffect, useRef, useState } from "react";
import { readView, visibleRead } from "./api.js";
import { pendingCardAction } from "./answer-journal.js";
import { LichessAnalysis } from "./lichess_analysis.jsx";
import { AnalyzeLine } from "./edit_opening.jsx";
import { cardAction, cardActionRejected, deliverCardAction } from "./study_card_actions.js";

const historyKey = "tempo.study.lastAnalysis";
const same = (a, b) =>
  a && b && a.dataset === b.dataset && a.kind === b.kind && a.id === b.id && a.revision === b.revision;

// Only the issued identity survives navigation. The server checks disclosure on every open.
export function analysisState(card) {
  if (!card) return null;
  const { dataset, attempt, opening, puzzle, contrast } = card;
  switch (card.activity_mode) {
    case "opening_line":
      return {
        ref: { dataset, kind: "opening", id: opening.run, revision: opening.revision },
        blind: opening.phase === "prompt" && !["teach", "replay", "show"].includes(opening.role),
        available:
          opening.phase !== "changed" &&
          !(opening.phase === "prompt" && ["replay", "show"].includes(opening.role)),
        complete:
          opening.phase === "complete" ||
          (opening.phase === "accepted" &&
            (opening.feedback?.rating != null || opening.feedback?.correct === false)),
      };
    case "contrast":
      return {
        ref: { dataset, kind: "contrast", id: contrast.id },
        available: true,
        blind: contrast.phase === "prompt",
        complete: contrast.phase === "complete",
      };
    case "single_answer":
    case "full_line": {
      const result = puzzle?.result ?? card.result;
      return {
        ref: { dataset, kind: "tactic", id: attempt },
        available: true,
        blind: !result,
        complete: Boolean(result && !(puzzle?.correction ?? result.correction)?.guide),
      };
    }
    default:
      return null;
  }
}

function remembered(dataset) {
  try {
    const ref = JSON.parse(sessionStorage.getItem(historyKey));
    if (ref?.dataset === dataset && Number.isSafeInteger(ref.id)) return ref;
    if (dataset) sessionStorage.removeItem(historyKey);
  } catch {
    /* The mounted session also keeps the last address. */
  }
  return null;
}

export function useCardAnalysis(card, dataset, stale) {
  const state = analysisState(card);
  const [last, setLast] = useState(null);
  const [opened, setOpened] = useState(null);
  const awaiting = useRef(null);
  useLayoutEffect(() => {
    setOpened(null);
    awaiting.current = null;
    setLast(stale ? null : remembered(dataset));
  }, [dataset, stale]);
  useLayoutEffect(() => {
    if (!state || stale || state.ref.dataset !== dataset) return;
    if (state.complete) {
      setLast(state.ref);
      try {
        sessionStorage.setItem(historyKey, JSON.stringify(state.ref));
      } catch {}
    }
    const request = awaiting.current;
    if (!request) return;
    if (state.blind && same(request.active, state.ref)) return;
    const expected =
      request.active.kind === "opening"
        ? { ...request.active, revision: request.active.revision + 1 }
        : request.active;
    if (!same(expected, state.ref) || state.blind) {
      awaiting.current = null;
      return;
    }
    awaiting.current = null;
    if (state.available) setOpened({ ref: request.previous ?? state.ref });
  }, [card, dataset, stale]);

  function controls(reveal, disabled) {
    if (stale || !dataset) return null;
    const previous = last?.dataset === dataset && !same(last, state?.ref) ? last : null;
    function surrender(previous) {
      if (
        !window.confirm(
          "Give up and analyze? This counts as a miss. Play the correction when you return to Study.",
        )
      )
        return;
      awaiting.current = { active: state.ref, previous };
      setOpened(null);
      reveal();
    }
    return (
      <div className="controls study-analysis-actions">
        {state?.available && (
          <button
            disabled={disabled}
            onClick={() => (state.blind ? surrender(null) : setOpened({ ref: state.ref }))}
          >
            Analyze this card
          </button>
        )}
        {previous && (
          <button
            disabled={disabled}
            onClick={() =>
              setOpened({ ref: previous, surrender: state?.blind && reveal ? () => surrender(previous) : null })
            }
          >
            Analyze last card
          </button>
        )}
      </div>
    );
  }
  return {
    opened: !stale && opened?.ref.dataset === dataset ? opened : null,
    controls,
    close: () => setOpened(null),
  };
}

export function CardAnalysis({ opened, close, sounds, onEditCard, onAuthor, onRemoved, showLichess }) {
  const [view, setView] = useState(null);
  const [retry, setRetry] = useState(0);
  const [side, setSide] = useState(0);
  const [issue, setIssue] = useState(null);
  const [removal, setRemoval] = useState(null);
  const [saving, setSaving] = useState(false);
  const { dataset, kind, id, revision } = opened.ref;
  useLayoutEffect(() => {
    const hide = () => {
      if (document.hidden) setView(null);
    };
    document.addEventListener("visibilitychange", hide);
    return () => document.removeEventListener("visibilitychange", hide);
  }, []);
  useEffect(() => {
    if (removal) return;
    const query = new URLSearchParams({ dataset, kind, id });
    if (kind === "opening") query.set("revision", revision);
    return visibleRead(
      async (signal) => {
        setIssue(null);
        try {
          if (kind === "tactic") {
            const saved = await pendingCardAction(dataset, "manage").catch(() => null);
            if (signal.aborted || document.hidden) return;
            if (saved?.dataset === dataset && saved.action.kind === "remove_tactic" && same(saved.analysisRef, opened.ref)) {
              setRemoval(saved);
              setIssue(new Error("Retry to confirm the saved puzzle removal."));
              return;
            }
          }
          const result = await readView("study/card-analysis?" + query, signal);
          if (signal.aborted || document.hidden) return;
          if (result?.dataset !== dataset || (!result.withheld && !result.boards?.length))
            throw new Error("This exercise is unavailable.");
          setView(result);
        } catch (error) {
          if (!signal.aborted) setIssue(error);
        }
      },
      undefined,
      { refreshOnReturn: true },
    );
  }, [opened, retry, removal]);
  const board = view?.boards?.[side];
  const editor = board?.editor;
  async function remove() {
    if (
      !removal &&
      !window.confirm(editor.editable ? "Delete this personal puzzle?" : "Remove this puzzle from Study?")
    )
      return;
    const command = removal ?? {
      ...cardAction(dataset, { kind: "remove_tactic", target: { card: editor.card, version: editor.version } }),
      analysisRef: opened.ref,
    };
    setSaving(true);
    setRemoval(command);
    try {
      await deliverCardAction(command);
      onRemoved();
    } catch (error) {
      if (cardActionRejected(error, "remove_tactic")) setRemoval(null);
      setIssue(error);
    } finally {
      setSaving(false);
    }
  }
  if (!board || removal)
    return (
      <section aria-label="Card analysis">
        <button disabled={saving} onClick={close}>
          Back to Study
        </button>
        {view?.withheld ? (
          <p>
            This line would reveal a protected Study answer.{" "}
            {opened.surrender ? (
              <button onClick={opened.surrender}>Give up and analyze</button>
            ) : (
              "Finish the active exercise first."
            )}
          </p>
        ) : issue ? (
          <p role="alert">
            {issue.message}{" "}
            <button disabled={saving} onClick={removal ? remove : () => setRetry((n) => n + 1)}>
              Retry
            </button>
          </p>
        ) : (
          <p role="status">{saving ? "Removing puzzle…" : "Opening analysis…"}</p>
        )}
      </section>
    );
  const line = {
    ...board,
    dataset,
    id: JSON.stringify([kind, id, revision, side]),
    revision: revision ?? id,
    start_at: 0,
    name: editor?.title ?? "Study",
  };
  return (
    <section aria-label="Study card analysis">
      {issue && <p role="alert">{issue.message}</p>}
      {!editor && (
        <p role="status">
          This issued position is available for exploration. The original card is unavailable for editing.
        </p>
      )}
      <div className="controls">
        {view.boards.length > 1 &&
          view.boards.map((_, index) => (
            <button key={index} aria-pressed={index === side} onClick={() => setSide(index)}>
              Position {index === 0 ? "A" : "B"}
            </button>
          ))}
        {showLichess && <LichessAnalysis route={board.route} color={board.color} />}
        {editor?.editable && (
          <button onClick={() => onEditCard({ ...editor, dataset, fromAnalysis: true })}>Edit</button>
        )}
        {editor && (
          <button
            onClick={
              editor.kind === "opening"
                ? () => onEditCard({ ...editor, dataset, fromAnalysis: true, kind: "delete_opening" })
                : remove
            }
          >
            {editor.editable ? "Delete" : "Remove from Study"}
          </button>
        )}
      </div>
      <AnalyzeLine
        key={line.id}
        line={line}
        startPly={board.ply}
        sounds={sounds}
        backLabel="Back to Study"
        onBack={close}
        authored={Boolean(board.repertoire_id)}
        onAuthor={board.repertoire_id ? onAuthor : onAuthor && (route =>
          onAuthor({ ...route, dataset, color: board.color, source: "study" }))}
        allowEndExercise={false}
        onAuthorComparison={onAuthor}
      />
    </section>
  );
}
