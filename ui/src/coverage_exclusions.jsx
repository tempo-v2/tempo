import React, { useId, useLayoutEffect, useRef, useState } from "react";
import { readViewWithRetry, visibleRead } from "./api.js";
import { play, position } from "./board.jsx";

export const exclusionEndpoint = "coverage/exclusions";

function MarkWarning({ message, trigger, onCancel, onConfirm }) {
  const title = useId();
  const description = useId();
  const dialog = useRef(null);
  const cancel = useRef(null);
  useLayoutEffect(() => {
    const element = dialog.current;
    element.showModal();
    cancel.current.focus();
    return () => {
      element.close();
      trigger.current?.focus({ preventScroll: true });
    };
  }, [trigger]);
  return <dialog className="coverage-mark-warning" ref={dialog} aria-labelledby={title} aria-describedby={description}
    onCancel={event => { event.preventDefault(); onCancel(); }}>
    <h3 id={title}>Confirm outside-repertoire mark</h3>
    <p id={description}>{message}</p>
    <div className="controls">
      <button type="button" ref={cancel} onClick={onCancel}>Cancel</button>
      <button type="button" onClick={onConfirm}>Mark outside anyway</button>
    </div>
  </dialog>;
}

function MarkForm({ route, owner, targets, handoff, color, revision, disabled, onMark, onCancel }) {
  const [choice, setChoice] = useState(owner);
  const [confirmation, setConfirmation] = useState(null);
  const trigger = useRef(null);
  const selected = choice === "" || targets.some(target => target.id === choice) ? choice : null;
  const label = handoff.label ?? handoff.san;
  const responses = handoff.responses;
  const replies = responses?.status === "ready" ? responses.replies : [];
  const remaining = replies.filter(reply => !reply.outside &&
    (!reply.affected || selected !== "" && reply.target !== selected));
  const names = new Map(targets.map(target => [target.id, target.name]));
  const side = color === "white" ? "White" : "Black";
  const noReply = responses?.complete && !replies.length ? `No saved reply is available for ${label} in any ${side} repertoire.` : "";
  const incomplete = !responses?.complete;
  const opponent = position(route).turn() !== color[0];
  const scope = selected ? `Exclude ${label} from Priority gaps for ${names.get(selected)} only. Other ${side} repertoires can still cover it.` : "";
  const warning = selected == null ? "" : [
    noReply || (!remaining.length && (incomplete ? "Tempo could not verify that a saved reply would remain in coverage."
      : "No saved reply would remain in coverage at this position.")),
    selected === "" && `${label} will be outside coverage for all ${side} repertoires.`,
  ].filter(Boolean).join(" ");
  const message = [scope, warning].filter(Boolean).join(" ");
  const confirmationKey = warning && !disabled ? JSON.stringify([selected, revision, message]) : null;
  useLayoutEffect(() => {
    if (choice != null && selected == null) setChoice(null);
  }, [choice, selected]);
  useLayoutEffect(() => {
    if (confirmation !== confirmationKey) setConfirmation(null);
  }, [confirmation, confirmationKey]);
  return <fieldset>
    <legend>Mark {label} outside repertoire</legend>
    <label>Apply to <select value={selected ?? "__choose"} onChange={event => setChoice(event.target.value)}
      disabled={disabled}>
      <option value="__choose" disabled>Choose a repertoire</option>
      {targets.map(target => <option key={target.id} value={target.id}>{target.name}</option>)}
      <option value="">All {side} repertoires</option>
    </select></label>
    {scope && <p>{scope}</p>}
    {selected !== "" && opponent && <p>{route.moves.length
      ? "If no reply is saved, Priority gaps skips this branch once every repertoire that played your last move excludes it."
      : "Other repertoires can still be asked for a reply to this first move."} Individual scans still show the full forecast.</p>}
    {!!remaining.length && <div>
      <p>{selected == null ? "Saved replies at this position" : "Saved replies remaining at this position"}</p>
      <ul>{remaining.map(reply => <li key={reply.target}>{names.get(reply.target)} · {reply.san}</li>)}</ul>
    </div>}
    {noReply && <p>{noReply}</p>}
    {responses?.status === "withheld" ? <p>Saved replies are hidden during your active Study exercise.</p>
      : incomplete && <p>Some saved replies could not be checked.</p>}
    <div className="controls">
      <button type="button" ref={trigger} disabled={disabled || selected == null} aria-haspopup={warning ? "dialog" : undefined} onClick={() => {
        if (warning) setConfirmation(confirmationKey);
        else onMark(selected);
      }}>
        {warning ? "Continue to confirmation" : "Mark outside selected repertoire"}
      </button>
      <button type="button" onClick={onCancel}>Cancel</button>
    </div>
    {confirmation && confirmation === confirmationKey && <MarkWarning message={message} trigger={trigger}
      onCancel={() => setConfirmation(null)} onConfirm={() => { setConfirmation(null); onMark(selected); }} />}
  </fieldset>;
}

function useOutsidePage(dataset, offset, refresh, start, enabled) {
  const [view, setView] = useState(null);
  const handoff = start && JSON.stringify({
    color: start.color, target: start.target ?? "", movement: start.movement, route: start.route,
  });
  useLayoutEffect(() => {
    setView(null);
    if (!enabled) return;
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
        setView({ ...page, handoffRequest: handoff, offset });
      } catch (error) {
        if (!signal.aborted) setView({ error: error.message });
      }
    }, 1800, { refreshOnReturn: true });
    return () => {
      stop();
      document.removeEventListener("visibilitychange", hide);
    };
  }, [dataset, offset, handoff, refresh, enabled]);
  return view?.error || view?.dataset === dataset && view.offset === offset && view.handoffRequest === handoff ? view : null;
}

function OutsideForm({ start, view, busy, onMark, onCancel }) {
  const handoff = view?.handoff;
  if (!view || view.error || handoff?.status !== "ready") {
    const message = view?.error ?? (handoff?.status === "withheld" ? "Finish the active Study exercise to mark this move."
      : view ? "This move is unavailable for marking." : "Checking coverage for this move…");
    return <div><p role={view?.error ? "alert" : "status"}>{message}</p><button type="button" onClick={onCancel}>Cancel</button></div>;
  }
  const hasStartTarget = handoff.target_available;
  const targets = handoff.targets.filter(target => hasStartTarget || target.id !== start.target);
  if (hasStartTarget && start.target && !targets.some(target => target.id === start.target)) {
    targets.unshift({ id: start.target, name: start.name ?? "Selected repertoire" });
  }
  const owner = hasStartTarget ? start.target ?? (targets.length === 1 ? targets[0].id : null) : null;
  return <MarkForm route={start.route} owner={owner} targets={targets} handoff={handoff}
    color={start.color} revision={view.revision} disabled={busy} onCancel={onCancel}
    onMark={target => onMark({ color: start.color, route: start.route, movement: start.movement, target }, view.revision)} />;
}

export function OutsideMove({ dataset, start, label, disabled, refresh, onMark }) {
  const [open, setOpen] = useState(false);
  const view = useOutsidePage(dataset, 0, refresh, start, open);
  return open ? <OutsideForm start={start} view={view} busy={disabled} onMark={onMark} onCancel={() => setOpen(false)} />
    : <button type="button" disabled={disabled || !label} onClick={() => setOpen(true)}>
      {label ? `Review marking ${label} outside repertoire` : "Outside repertoire"}
    </button>;
}

export function OutsideMoves({ dataset, refresh, busy, start, returnToScan, onMark, onRestore, onCancelMark, onClose }) {
  const [offset, setOffset] = useState(0);
  const view = useOutsidePage(dataset, offset, refresh, start, true);
  return <section aria-label="Outside repertoire moves">
    <button type="button" onClick={onClose}>{returnToScan ? "Back to repertoire scan" : "Back to priority gaps"}</button>
    <h3>Outside repertoire</h3>
    {!start && <p>To mark a move, play it in Browse with a repertoire selected.</p>}
    {start && <OutsideForm start={start} view={view} busy={busy} onMark={onMark} onCancel={onCancelMark} />}
    {!start && !view && <p role="status">Reading marked moves…</p>}
    {!start && view?.error && <p role="alert">{view.error}</p>}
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
