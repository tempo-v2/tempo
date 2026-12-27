import React, { createContext, useCallback, useContext, useId, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";

const ActionTargets = createContext(null);

function ActionGroup({ name, setTarget }) {
  const ref = useCallback(node => setTarget(name, node), [name, setTarget]);
  return <div className="floating-action-group" ref={ref} />;
}

export function FloatingActionMenu({ enabled, label, groups, identity, covered, open, onOpenChange, attention, side, children }) {
  const id = useId();
  const trigger = useRef(null);
  const dialog = useRef(null);
  const closeButton = useRef(null);
  const [targets, setTargets] = useState({});
  const setTarget = useCallback((name, node) => {
    setTargets(previous => previous[name] === node ? previous : { ...previous, [name]: node });
  }, []);

  const close = useCallback(() => {
    if (dialog.current?.open) {
      dialog.current.close();
      trigger.current?.focus({ preventScroll: true });
    }
    onOpenChange(false);
  }, [onOpenChange]);

  useLayoutEffect(() => close(), [close, covered, enabled, identity]);

  function show() {
    if (covered || dialog.current.open) return;
    // WebKit touch activation doesn't always focus the pressed button.
    trigger.current.focus({ preventScroll: true });
    dialog.current.showModal();
    closeButton.current.focus({ preventScroll: true });
    onOpenChange(true);
  }

  return <ActionTargets.Provider value={enabled ? { targets, close } : null}>
    {children}
    {enabled && <div className="floating-actions" data-side={side}>
      <button type="button" className="floating-action-trigger" ref={trigger}
        aria-label={label} aria-haspopup="dialog" aria-controls={id} aria-expanded={open}
        aria-describedby={attention ? `${id}-attention` : undefined}
        disabled={covered} onClick={show}>
        <span aria-hidden="true">Actions</span>
      </button>
      <span id={`${id}-attention`} className="floating-action-attention" role="status">{attention}</span>
      <dialog ref={dialog} id={id} className="floating-action-dialog" aria-label={label}
        onCancel={event => { event.preventDefault(); close(); }}
        onClick={event => { if (event.target === event.currentTarget) close(); }}>
        <div className="floating-action-panel">
          <div className="floating-action-heading">
            <h2>{label}</h2>
            <button type="button" ref={closeButton} aria-label="Close actions" onClick={close}>×</button>
          </div>
          {groups.map(name => <ActionGroup key={name} name={name} setTarget={setTarget} />)}
        </div>
      </dialog>
    </div>}
  </ActionTargets.Provider>;
}

export function ActionMenuSlot({ group, children, keepOpen = false }) {
  const menu = useContext(ActionTargets);
  if (!menu) return children;
  const target = menu.targets[group];
  return target ? createPortal(<div className="floating-action-slot" onClickCapture={event => {
    if (!keepOpen && event.target.closest("button:enabled, a[href]")) menu.close();
  }}>{children}</div>, target) : null;
}

const symbols = {
  reveal: "M2 12s3.6-6 10-6 10 6 10 6-3.6 6-10 6-10-6-10-6Z M15 12a3 3 0 1 1-6 0 3 3 0 0 1 6 0Z",
  mark: "M6 4h12v16l-6-4-6 4Z",
  edit: "m5 16-1 4 4-1L20 7l-3-3Z M14 7l3 3",
  add: "M12 5v14 M5 12h14",
  note: "M5 3h14v13l-5 5H5Z M14 21v-5h5 M8 8h8 M8 12h6",
};

export function ActionMenuButton({ group, icon, children, ...props }) {
  return <ActionMenuSlot group={group}>
    <button type="button" {...props}>
      {icon && <svg className="floating-action-icon" aria-hidden="true" viewBox="0 0 24 24"
        fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round">
        <path d={symbols[icon]} />
      </svg>}
      {children}
    </button>
  </ActionMenuSlot>;
}
