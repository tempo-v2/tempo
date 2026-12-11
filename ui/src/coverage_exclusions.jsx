import React, { useLayoutEffect, useState } from "react";
import { readViewWithRetry, visibleRead } from "./api.js";
import { play, position } from "./board.jsx";

export const exclusionEndpoint = "coverage/exclusions";

export function OutsideMove({ targets, owner, san, disabled, onMark, initiallyOpen = false }) {
  const [open, setOpen] = useState(initiallyOpen);
  const [choice, setChoice] = useState(owner || (targets.length === 1 ? targets[0].id : null));
  return open ? <fieldset>
    <legend>Mark {san} outside repertoire</legend>
    <label>Apply to <select value={choice ?? "__choose"} onChange={event => setChoice(event.target.value)}
      disabled={disabled}>
      <option value="__choose" disabled>Choose a repertoire</option>
      {targets.map(target => <option key={target.id} value={target.id}>{target.name}</option>)}
      <option value="">All repertoires for this color</option>
    </select></label>
    <p>Saved lines stay in Study. You can restore this move from the Outside repertoire list.</p>
    <button type="button" disabled={disabled || choice == null || choice === "__choose"} onClick={() => onMark(choice)}>
      {choice === "" ? "Mark outside all repertoires" : "Mark outside selected repertoire"}
    </button>
    <button type="button" onClick={() => setOpen(false)}>Cancel</button>
  </fieldset> : <button type="button" disabled={disabled || !san} onClick={() => setOpen(true)}>Outside repertoire</button>;
}

export function OutsideMoves({ dataset, revision, refresh, targets, busy, start, onMark, onRestore, onClose }) {
  const [offset, setOffset] = useState(0);
  const [view, setView] = useState(null);
  const names = new Map(targets.map(target => [target.id, target.name]));
  useLayoutEffect(() => visibleRead(async signal => {
    setView(null);
    const query = new URLSearchParams({ dataset, offset });
    try {
      const page = await readViewWithRetry(exclusionEndpoint + "?" + query, signal);
      if (!signal.aborted && page.dataset === dataset) setView(page);
    } catch (error) {
      if (!signal.aborted) setView({ error: error.message });
    }
  }, undefined, { refreshOnReturn: true }), [dataset, offset, revision, refresh]);
  return <section aria-label="Outside repertoire moves">
    <button type="button" onClick={onClose}>Back to priority gaps</button>
    <h3>Outside repertoire</h3>
    {start && view?.revision != null && <OutsideMove initiallyOpen owner={start.target} san={start.san}
      targets={targets.some(target => target.id === start.target) ? targets
        : [{ id: start.target, name: start.name }, ...targets]}
      disabled={busy} onMark={target => onMark({ color: start.color, route: start.route, movement: start.movement, target }, view.revision)} />}

    {!view && <p role="status">Reading marked moves…</p>}
    {view?.error && <p role="alert">{view.error}</p>}
    {view?.marks?.length === 0 && <p>No moves marked outside repertoire.</p>}
    <ul>{view?.marks?.map((mark, index) => {
      if (!mark) return <li key={index}>Hidden during Study</li>;
      const game = position(mark.route);
      play(game, mark.movement);
      const { position: _position, ...address } = mark;
      return <li key={index}>
        {game.history().join(" ")} · {mark.color} · {names.get(mark.target) ?? (mark.target ? "Saved repertoire" : "All repertoires")}
        {" "}<button type="button" disabled={busy} onClick={() => onRestore(address, view.revision)}>Restore to coverage</button>
      </li>;
    })}</ul>
    {offset > 0 && <button type="button" onClick={() => setOffset(value => value - 30)}>Previous marked moves</button>}
    {view?.more && <button type="button" onClick={() => setOffset(value => value + 30)}>More marked moves</button>}
  </section>;
}
