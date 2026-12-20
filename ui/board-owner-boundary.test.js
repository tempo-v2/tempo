import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';

test('the real Board consumer keeps rejected moves current across callbacks and locks', async () => {
  const [{ parseHTML }, React, { createRoot }, { Board }, { installBoardGeometry }] = await Promise.all([
    import('linkedom'), import('react'), import('react-dom/client'), import('@tempo-v2/core-components'), import('./board-fixture.js'),
  ]);
  const { window, document } = parseHTML('<html><body><main></main></body></html>');
  const restoreGeometry = installBoardGeometry(window);
  window.matchMedia = () => ({ matches: true });
  const globals = { window, document, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: cb => setTimeout(cb, 0), cancelAnimationFrame: clearTimeout };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
  const root = createRoot(document.querySelector('main'));
  const board = React.createRef();
  const first = [], second = [];
  const props = { fen: 'start', orientation: 'white', turn: 'white', check: false, mode: 'legal',
    positionIdentity: 'test', positionRevision: 1, destinations: new Map([['e2', ['e4']]]), onRejectedMove: event => first.push(event) };
  const render = updates => React.act(async () => { root.render(React.createElement(Board, { ...props, ...updates, ref: board })); });
  const reject = () => React.act(async () => { board.current.selectSquare('e2'); board.current.selectSquare('e3'); });
  try {
    await render({});
    await reject();
    assert.deepEqual(first, [{ from: 'e2', to: 'e3', positionIdentity: 'test', positionRevision: 1 }]);
    await render({ onRejectedMove: event => second.push(event) });
    await reject();
    assert.equal(first.length, 1, 'callback-only update retires old handler');
    assert.deepEqual(second, [{ from: 'e2', to: 'e3', positionIdentity: 'test', positionRevision: 1 }]);
    await render({ locked: true, onRejectedMove: event => second.push(event) });
    await reject();
    assert.equal(second.length, 1, 'locked input emits no rejection');
    await render({ positionIdentity: 'new', positionRevision: 2, onRejectedMove: event => second.push(event) });
    await reject();
    assert.deepEqual(second[1], { from: 'e2', to: 'e3', positionIdentity: 'new', positionRevision: 2 });
    const accepted = [];
    await render({ positionIdentity: 'before', positionRevision: 3, onMove: event => accepted.push(event) });
    React.act(() => { board.current.selectSquare('e2'); board.current.selectSquare('e4'); });
    await render({ positionIdentity: 'after', positionRevision: 4, onMove: event => accepted.push(event) });
    await React.act(() => new Promise(resolve => setTimeout(resolve, 30)));
    assert.deepEqual(accepted, [], 'a delayed move from an invalidated position is fenced');
    React.act(() => { board.current.selectSquare('e2'); board.current.selectSquare('e4'); });
    await React.act(() => new Promise(resolve => setTimeout(resolve, 30)));
    assert.deepEqual(accepted, [{ from: 'e2', to: 'e4', positionIdentity: 'after', positionRevision: 4 }]);
  } finally {
    await React.act(async () => root.unmount());
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

test('Board controller receives only renderer-owned addressed operations', async () => {
  const root = new URL('./node_modules/@tempo-v2/core-components/board/src/', import.meta.url);
  const [controller, renderer, board] = await Promise.all(['controller.ts', 'renderer.ts', 'Board.tsx'].map(name => readFile(new URL(name, root), 'utf8')));
  const permitted = new Set(['setInputPolicy', 'cancelMove', 'cancelDrawing', 'setAnimation',
    'setWithoutAnimation', 'set', 'redrawAll', 'setAutoShapes', 'setShapes', 'inputSnapshot',
    'previewPromotion', 'clearInputBounds', 'describeSquare', 'selectInputSquare', 'destroy']);
  for (const match of controller.matchAll(/\bthis\.api\??\.(\w+)/g)) {
    assert.ok(permitted.has(match[1]), `controller has only addressed renderer capability, found ${match[1]}`);
  }
  assert.doesNotMatch(controller, /\b(?:this\.)?api\??\.state\b/, 'controller must not access renderer-private state');
  assert.doesNotMatch(renderer, /from\s+["']\.\/controller/, 'renderer must not import its caller');
  assert.doesNotMatch(board, /controller\.(?:reportRejectedMove|lockedDrawingBrush)/, 'renderer must not receive controller methods');
});

test('touch cancellation ends held piece input without accepting a move', async () => {
  const [{ parseHTML }, React, { createRoot }, { Board }, { installBoardGeometry }] = await Promise.all([
    import('linkedom'), import('react'), import('react-dom/client'), import('@tempo-v2/core-components'), import('./board-fixture.js'),
  ]);
  const { window, document } = parseHTML('<html><body><main></main></body></html>');
  const restoreGeometry = installBoardGeometry(window);
  window.matchMedia = () => ({ matches: true });
  const globals = { window, document, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: cb => setTimeout(cb, 0), cancelAnimationFrame: clearTimeout };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
  const touchCancelListeners = new Set();
  const originalAdd = document.addEventListener.bind(document);
  const originalRemove = document.removeEventListener.bind(document);
  document.addEventListener = (type, listener, options) => {
    if (type === 'touchcancel' && options === true) touchCancelListeners.add(listener);
    return originalAdd(type, listener, options);
  };
  document.removeEventListener = (type, listener, options) => {
    if (type === 'touchcancel' && options === true) touchCancelListeners.delete(listener);
    return originalRemove(type, listener, options);
  };
  const root = createRoot(document.querySelector('main'));
  const ref = React.createRef();
  const moves = [];
  const emit = (target, type, x, y, id = 17) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    const touch = { clientX: x, clientY: y, identifier: id, target };
    Object.assign(event, { isTrusted: true, touches: type === 'touchend' || type === 'touchcancel' ? [] : [touch],
      targetTouches: type === 'touchend' || type === 'touchcancel' ? [] : [touch], changedTouches: [touch] });
    target.dispatchEvent(event);
  };
  try {
    await React.act(async () => root.render(React.createElement(Board, { ref, fen: 'start', orientation: 'white', turn: 'white',
      check: false, mode: 'legal', positionIdentity: 'touch', positionRevision: 0,
      destinations: new Map([['e2', ['e4']]]), onMove: move => moves.push(move) })));
    const surface = document.querySelector('cg-board');
    await React.act(async () => {
      emit(surface, 'touchstart', 225, 325);
      emit(surface, 'touchmove', 225, 225);
      await new Promise(resolve => setTimeout(resolve, 30));
    });
    assert.equal(ref.current.readInputSnapshot()?.started, true, 'piece is held before cancellation');
    await React.act(async () => {
      emit(surface, 'touchcancel', 225, 225, 18);
      await new Promise(resolve => setTimeout(resolve, 30));
    });
    assert.equal(ref.current.readInputSnapshot()?.started, true, 'another touch cannot cancel the held piece');
    await React.act(async () => {
      emit(surface, 'touchcancel', 225, 225);
      await new Promise(resolve => setTimeout(resolve, 30));
    });
    assert.equal(ref.current.readInputSnapshot(), null, 'cancellation releases the held piece');
    await React.act(async () => {
      emit(surface, 'touchend', 225, 225);
      await new Promise(resolve => setTimeout(resolve, 30));
    });
    assert.deepEqual(moves, [], 'a late release cannot accept the canceled move');
    await React.act(async () => {
      emit(surface, 'touchstart', 225, 325);
      ref.current.clearInput();
      const down = new window.Event('mousedown', { bubbles: true, cancelable: true });
      Object.assign(down, { isTrusted: true, clientX: 225, clientY: 325, button: 0, buttons: 1 });
      surface.dispatchEvent(down);
      const move = new window.Event('mousemove', { bubbles: true, cancelable: true });
      Object.assign(move, { isTrusted: true, clientX: 225, clientY: 225, button: 0, buttons: 1 });
      document.dispatchEvent(move);
      await new Promise(resolve => setTimeout(resolve, 30));
      emit(surface, 'touchcancel', 225, 225);
      await new Promise(resolve => setTimeout(resolve, 30));
    });
    assert.equal(ref.current.readInputSnapshot()?.started, true, 'stale touch cancellation does not interrupt a later mouse drag');
    await React.act(async () => ref.current.clearInput());
    assert.equal(touchCancelListeners.size, 1, 'the mounted Board owns one touchcancel listener');
  } finally {
    await React.act(async () => root.unmount());
    assert.equal(touchCancelListeners.size, 0, 'unmount removes the touchcancel listener');
    document.addEventListener = originalAdd;
    document.removeEventListener = originalRemove;
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

test('touch cancellation discards an in-progress drawing', async () => {
  const [{ parseHTML }, React, { createRoot }, { Board }, { installBoardGeometry }] = await Promise.all([
    import('linkedom'), import('react'), import('react-dom/client'), import('@tempo-v2/core-components'), import('./board-fixture.js'),
  ]);
  const { window, document } = parseHTML('<html><body><main></main></body></html>');
  const restoreGeometry = installBoardGeometry(window);
  window.matchMedia = () => ({ matches: true });
  const globals = { window, document, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: cb => setTimeout(cb, 0), cancelAnimationFrame: clearTimeout };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
  const root = createRoot(document.querySelector('main'));
  const changes = [];
  const emit = (target, type, x, y) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    const touch = { clientX: x, clientY: y, identifier: 27, target };
    Object.assign(event, { isTrusted: true, shiftKey: true,
      touches: type === 'touchend' || type === 'touchcancel' ? [] : [touch],
      targetTouches: type === 'touchend' || type === 'touchcancel' ? [] : [touch], changedTouches: [touch] });
    target.dispatchEvent(event);
  };
  try {
    await React.act(async () => root.render(React.createElement(Board, { fen: 'start', orientation: 'white', turn: 'white',
      check: false, mode: 'legal', positionIdentity: 'draw', positionRevision: 0, drawingEnabled: true,
      drawnShapes: [], onDrawingChange: change => changes.push(change) })));
    const surface = document.querySelector('cg-board');
    await React.act(async () => {
      emit(surface, 'touchstart', 225, 325);
      emit(surface, 'touchmove', 225, 225);
      await new Promise(resolve => setTimeout(resolve, 30));
      emit(surface, 'touchcancel', 225, 225);
      emit(surface, 'touchend', 225, 225);
      await new Promise(resolve => setTimeout(resolve, 30));
    });
    assert.deepEqual(changes, [], 'a canceled drawing cannot be emitted by a late release');
  } finally {
    await React.act(async () => root.unmount());
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});
