import { useLayoutEffect, useRef } from "react";

const boardsByDocument = new WeakMap();
const boardScope = "[data-board-shortcuts]";
const dialogScope = 'dialog[open], [role="dialog"][aria-modal="true"]';
const ownKeys = 'input, textarea, select, [contenteditable]:not([contenteditable="false"]), ' +
  '[role="textbox"], [role="combobox"], [role="listbox"], [role="slider"], .promotion';
const clips = /^(auto|scroll|hidden|clip|overlay)$/;

function visible(board, dialog) {
  const window = board.ownerDocument.defaultView;
  if (!board.isConnected || board.closest("[hidden], [inert], [aria-hidden=true]") ||
      board.closest(dialogScope) !== dialog ||
      board.checkVisibility?.({ visibilityProperty: true, opacityProperty: true }) === false ||
      window.getComputedStyle(board).visibility === "hidden") return false;
  let { left, right, top, bottom } = board.getBoundingClientRect();
  left = Math.max(left, 0);
  right = Math.min(right, window.innerWidth);
  top = Math.max(top, 0);
  bottom = Math.min(bottom, window.innerHeight);
  for (let parent = board.parentElement; parent && left < right && top < bottom; parent = parent.parentElement) {
    const { overflowX, overflowY } = window.getComputedStyle(parent);
    const clipsX = clips.test(overflowX);
    const clipsY = clips.test(overflowY);
    const rect = clipsX || clipsY ? parent.getBoundingClientRect() : null;
    if (clipsX) {
      const start = rect.left + parent.clientLeft;
      left = Math.max(left, start);
      right = Math.min(right, start + parent.clientWidth);
    }
    if (clipsY) {
      const start = rect.top + parent.clientTop;
      top = Math.max(top, start);
      bottom = Math.min(bottom, start + parent.clientHeight);
    }
    if (parent === dialog) break;
  }
  return left < right && top < bottom;
}

function targetBoard(document, boards, target, scope) {
  if (document.hidden) return;
  const dialog = target.closest?.(dialogScope) ?? null;
  if (!dialog && document.querySelector(dialogScope)) return;
  if (scope) {
    const board = boards.get(scope.dataset.boardShortcuts);
    return board && visible(board.element, dialog) ? board : undefined;
  }
  let selected;
  for (const board of boards.values()) {
    if (!visible(board.element, dialog)) continue;
    if (selected) return;
    selected = board;
  }
  return selected;
}

function handleKey(document, boards, event) {
  if (event.defaultPrevented || event.isComposing || event.altKey || event.ctrlKey || event.metaKey) return;
  const { key, shiftKey, target } = event;
  const direction = key === "ArrowLeft" ? -1 : key === "ArrowRight" ? 1 : 0;
  const endpoint = key === "Home" ? -1 : key === "End" ? 1 : 0;
  const flip = !shiftKey && (key === "f" || key === "F");
  const threat = !shiftKey && (key === "x" || key === "X");
  if ((!direction && !flip && !threat && (!endpoint || shiftKey)) || target.closest?.(ownKeys)) return;
  const scope = target.closest?.(boardScope);
  const background = target === document.body || target === document.documentElement || target.matches?.(dialogScope);
  if (!scope && (endpoint || threat || !background)) return;
  const commands = targetBoard(document, boards, target, scope)?.commands.current;
  if (!commands || commands.blocked) return;
  if (flip) {
    event.preventDefault();
    if (!event.repeat) commands.flip();
    return;
  }
  if (threat) {
    if (!commands.threat) return;
    event.preventDefault();
    if (!event.repeat) commands.threat();
    return;
  }
  const { timeline } = commands;
  if (!timeline || timeline.end === 0) return;
  const { ply, end, seek } = timeline;
  const jump = endpoint || (shiftKey ? direction : 0);
  const next = jump < 0 ? 0 : jump > 0 ? end : Math.min(end, Math.max(0, ply + direction));
  event.preventDefault();
  if (next !== ply) seek(next);
}

export function useBoardShortcuts(scope, ref, commands) {
  const current = useRef(commands);
  useLayoutEffect(() => { current.current = commands; }, [commands]);
  useLayoutEffect(() => {
    const element = ref.current;
    const document = element.ownerDocument;
    let registration = boardsByDocument.get(document);
    if (!registration) {
      const boards = new Map();
      const keydown = event => handleKey(document, boards, event);
      document.addEventListener("keydown", keydown);
      registration = { boards, keydown };
      boardsByDocument.set(document, registration);
    }
    registration.boards.set(scope, { element, commands: current });
    return () => {
      registration.boards.delete(scope);
      if (registration.boards.size) return;
      document.removeEventListener("keydown", registration.keydown);
      boardsByDocument.delete(document);
    };
  }, [scope, ref]);
}
