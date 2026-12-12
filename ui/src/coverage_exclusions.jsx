import React, { useLayoutEffect, useState } from "react";
import { readViewWithRetry, visibleRead } from "./api.js";
import { play, position } from "./board.jsx";

export const exclusionEndpoint = "coverage/exclusions";

export function OutsideMove({ targets, owner, san, disabled, onMark, initiallyOpen = false }) {
  const [open, setOpen] = useState(initiallyOpen);
  const [choice, setChoice] = useState(initiallyOpen ? owner : owner || (targets.length === 1 ? targets[0].id : null));
  const selected = choice === "" || targets.some(target => target.id === choice) ? choice : null;
  useLayoutEffect(() => {
    if (choice != null && selected == null) setChoice(null);
  }, [choice, selected]);
  return open ? <fieldset>
    <legend>Mark {san} outside repertoire</legend>
    <label>Apply to <select value={selected ?? "__choose"} onChange={event => setChoice(event.target.value)}
      disabled={disabled}>
      <option value="__choose" disabled>Choose a repertoire</option>
      {targets.map(target => <option key={target.id} value={target.id}>{target.name}</option>)}
      <option value="">All repertoires for this color</option>
    </select></label>
    <p>Saved lines stay in Study. You can restore this move from the Outside repertoire list.</p>
    <button type="button" disabled={disabled || selected == null} onClick={() => { if (selected != null) onMark(selected); }}>
      {selected === "" ? "Mark outside all repertoires" : "Mark outside selected repertoire"}
    </button>
    <button type="button" onClick={() => setOpen(false)}>Cancel</button>
  </fieldset> : <button type="button" disabled={disabled || !san} onClick={() => setOpen(true)}>Outside repertoire</button>;
}

export function OutsideMoves({ dataset, refresh, busy, start, onMark, onRestore, onClose }) {
  const [offset, setOffset] = useState(0);
  const [view, setView] = useState(null);
  const handoff = start && JSON.stringify({
    color: start.color, target: start.target, movement: start.movement, route: start.route,
  });
  useLayoutEffect(() => {
    setView(null);
    const query = new URLSearchParams({ dataset, offset });
    if (handoff) query.set("handoff", handoff);
    function hide() {
      if (document.hidden) setView(null);
    }
    document.addEventListener("visibilitychange", hide);
    const stop = visibleRead(async signal => {
      try {
        const page = await readViewWithRetry(exclusionEndpoint + "?" + query, signal);
        if (signal.aborted) return;
        if (page.dataset !== dataset) throw new Error("The Tempo profile changed.");
        setView({ ...page, handoffRequest: handoff });
      } catch (error) {
        if (!signal.aborted) setView({ error: error.message });
      }
    }, 1800, { refreshOnReturn: true });
    return () => {
      stop();
      document.removeEventListener("visibilitychange", hide);
    };
  }, [dataset, offset, handoff, refresh]);
  const ready = start && view?.handoffRequest === handoff && view.handoff?.status === "ready";
  const hasStartTarget = ready && view.handoff.target_available;
  const targets = ready ? (view.handoff.targets ?? []).filter(target => hasStartTarget || target.id !== start.target) : [];
  if (hasStartTarget && start.target && !targets.some(target => target.id === start.target)) {
    targets.unshift({ id: start.target, name: start.name ?? "Selected repertoire" });
  }
  return <section aria-label="Outside repertoire moves">
    <button type="button" onClick={onClose}>Back to priority gaps</button>
    <h3>Outside repertoire</h3>
    {ready && <OutsideMove initiallyOpen owner={hasStartTarget ? start.target : null} san={view.handoff.san}
      targets={targets}
      disabled={busy} onMark={target => onMark({ color: start.color, route: start.route, movement: start.movement, target }, view.revision)} />}
    {start && view?.handoff?.status === "withheld" && <p role="status">Finish the active Study exercise to mark this move.</p>}
    {start && view?.handoff?.status === "unavailable" && <p role="status">This move is unavailable for marking.</p>}

    {!view && <p role="status">Reading marked moves…</p>}
    {view?.error && <p role="alert">{view.error}</p>}
    {view?.marks?.length === 0 && <p>No moves marked outside repertoire.</p>}
    <ul>{view?.marks?.map((mark, index) => {
      if (!mark) return <li key={index}>Hidden during Study</li>;
      const game = position(mark.route);
      play(game, mark.movement);
      const { color, movement, target, route, target_name } = mark;
      return <li key={index}>
        {game.history().join(" ")} · {color} · {target_name ?? (target ? "Saved repertoire" : "All repertoires")}
        {" "}<button type="button" disabled={busy} onClick={() =>
          onRestore({ color, movement, target, route }, view.revision)}>Restore to coverage</button>
      </li>;
    })}</ul>
    {offset > 0 && <button type="button" onClick={() => setOffset(value => value - 30)}>Previous marked moves</button>}
    {view?.more && <button type="button" onClick={() => setOffset(value => value + 30)}>More marked moves</button>}
  </section>;
}
