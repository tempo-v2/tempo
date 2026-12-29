import React, { useEffect, useLayoutEffect, useRef, useState } from "react";
import { readView, visibleRead } from "./api.js";
import { useWorkspaceDisclosure } from "./analysis_source.js";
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

export function CardAnalysis(props) {
  const { dataset, kind, id, revision } = props.opened.ref;
  return <IssuedAnalysis key={JSON.stringify([dataset, kind, id, revision])} {...props} />;
}

function IssuedAnalysis({ opened, close, sounds, onEditCard, onAuthor, onRemoved, showLichess }) {
  const [view, setView] = useState(null);
  const [retry, setRetry] = useState(0);
  const [side, setSide] = useState(0);
  const [issue, setIssue] = useState(null);
  const [removal, setRemoval] = useState(null);
  const [saving, setSaving] = useState(false);
  const { dataset, kind, id, revision } = opened.ref;
  const disclosure = useWorkspaceDisclosure(!removal);
  // Hints retire the visible result immediately. Coalesce behind the bounded
  // card read because aborting a client delivery does not stop server work.
  const delivery = useRef(null);
  useLayoutEffect(() => {
    const abort = () => delivery.current?.controller.abort();
    const hide = () => { if (document.hidden) abort(); };
    document.addEventListener("visibilitychange", hide);
    return () => {
      document.removeEventListener("visibilitychange", hide);
      abort();
    };
  }, []);
  const [checked, setChecked] = useState(kind !== "tactic");
  // Recovery of a pending removal does not depend on a disclosure observation.
  useEffect(() => {
    if (checked) return;
    return visibleRead(async signal => {
      const saved = await pendingCardAction(dataset, "manage").catch(() => null);
      if (signal.aborted || document.hidden) return;
      if (saved?.dataset === dataset && saved.action.kind === "remove_tactic" && same(saved.analysisRef, opened.ref)) {
        setRemoval(saved);
        setIssue(new Error("Retry to confirm the saved puzzle removal."));
      }
      setChecked(true);
    });
  }, [checked, opened]);
  useEffect(() => {
    if (!checked || removal || disclosure === null) return;
    const query = new URLSearchParams({ dataset, kind, id });
    if (kind === "opening") query.set("revision", revision);
    return visibleRead(async signal => {
      setIssue(null);
      try {
        while (delivery.current) {
          await delivery.current.settled;
          if (signal.aborted || document.hidden) return;
        }
        const controller = new AbortController();
        const request = readView("study/card-analysis?" + query, controller.signal);
        delivery.current = { controller, settled: request.then(() => {}, () => {}) };
        const result = await request.finally(() => { delivery.current = null; });
        if (signal.aborted || document.hidden) return;
        if (result?.dataset !== dataset || (!result.withheld && (!result.boards?.length || !result.boards.every(board => board?.route?.moves))))
          throw new Error("This exercise is unavailable.");
        if (!result.withheld) setSide(index => result.boards[index] ? index : 0);
        // Keep the suspended workspace mounted. Only a fresh addressed response
        // can expose it, and only the same issued route can reuse its draft.
        setView(previous => ({
          disclosure,
          withheld: result.withheld,
          positions: result.withheld ? previous?.positions : result.boards.map((board, index) => {
            const key = JSON.stringify([index, board.route.fen, board.route.moves, board.color, board.ply, board.repertoire_id]);
            const prior = previous?.positions?.[index];
            return { key, board: prior?.key === key ? { ...board, route: prior.board.route } : board };
          }),
        }));
      } catch (error) {
        if (!signal.aborted && !document.hidden) setIssue(error);
      }
    });
  }, [checked, dataset, kind, id, revision, retry, removal, disclosure]);
  const current = !document.hidden && !removal && view?.disclosure === disclosure ? view : null;
  const position = view?.positions?.[side];
  const board = position?.board;
  const authorized = Boolean(current && !current.withheld && board);
  const editor = authorized && board.editor;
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
  const status = !authorized && (
    <section aria-label="Card analysis">
      <button disabled={saving} onClick={close}>
        Back to Study
      </button>
      {current?.withheld ? (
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
  if (!board) return status;
  const line = {
    ...board,
    dataset,
    id: JSON.stringify([kind, id, revision, side]),
    revision: revision ?? id,
    start_at: 0,
    name: editor?.title ?? "Study",
  };
  return (
    <section aria-label={authorized ? "Study card analysis" : undefined}>
      {status}
      {authorized && <>
        {issue && <p role="alert">{issue.message}</p>}
        {!editor && (
          <p role="status">
            This issued position is available for exploration. The original card is unavailable for editing.
          </p>
        )}
        <div className="controls">
          {current.positions.length > 1 &&
            current.positions.map((_, index) => (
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
      </>}
      <AnalyzeLine
        key={position.key}
        authorized={authorized}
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
