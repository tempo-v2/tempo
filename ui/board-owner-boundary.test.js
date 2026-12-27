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

test('two-finger marks never play a selected destination or report an illegal move', async () => {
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
  const ref = React.createRef();
  const moves = [];
  const touch = (target, type, x, y, id) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    const point = { clientX: x, clientY: y, identifier: id, target };
    const ending = type === 'touchend' || type === 'touchcancel';
    Object.assign(event, { isTrusted: true, touches: ending ? [] : [point], targetTouches: ending ? [] : [point], changedTouches: [point] });
    target.dispatchEvent(event);
  };
  const changes = [], rejected = [];
  const frame = () => new Promise(resolve => setTimeout(resolve, 25));
  try {
    const mount = (extra = {}) => React.act(async () => root.render(React.createElement(Board, {
      ref, fen: 'start', orientation: 'white', turn: 'white', check: false, mode: 'legal',
      positionIdentity: 'play', positionRevision: 0, destinations: new Map([['e2', ['e4']]]),
      onMove: move => moves.push(move), onRejectedMove: move => rejected.push(move),
      onDrawingChange: event => changes.push(event.shapes.map(s => [s.orig, s.dest])), ...extra })));
    await mount();
    const surface = document.querySelector('cg-board');
    const tap = y => { touch(surface, 'touchstart', 225, y, 0); touch(surface, 'touchend', 225, y, 0); };
    const mark = async y => React.act(async () => {
      const hold = { clientX: 225, clientY: y, identifier: 0, target: surface };
      const pen = { clientX: 25, clientY: 375, identifier: 1, target: surface };
      const fire = (type, point, touches) => {
        const e = new window.Event(type, { bubbles: true, cancelable: true });
        Object.assign(e, { isTrusted: true, changedTouches: [point], touches, targetTouches: touches });
        surface.dispatchEvent(e);
      };
      fire('touchstart', hold, [hold]);
      fire('touchstart', pen, [hold, pen]);
      fire('touchend', { ...pen, clientY: 275 }, [hold]);
      fire('touchend', hold, []);
      await frame();
    });
    await React.act(async () => { tap(325); await frame(); });
    await React.act(async () => {
      touch(surface, 'touchstart', 225, 225, 0);
      touch(surface, 'touchmove', 225, 175, 0);
      touch(surface, 'touchend', 225, 175, 0);
      await frame();
    });
    assert.deepEqual(moves, [], 'sliding off a legal destination cancels the tap');
    await React.act(async () => {
      touch(surface, 'touchstart', 225, 225, 0);
      touch(surface, 'touchend', 225, 175, 0);
      await frame();
    });
    assert.deepEqual(moves, [], 'a coalesced slide also cancels the tap');
    let top = 0;
    surface.getBoundingClientRect = () => ({ x: 0, y: top, left: 0, top, right: 400, bottom: top + 400, width: 400, height: 400 });
    await React.act(async () => {
      touch(surface, 'touchstart', 225, 175, 0); // e5
      top = -50; // e4 moves under the stationary finger
      touch(surface, 'touchend', 225, 175, 0);
      await frame();
    });
    assert.deepEqual(moves, [], 'a pending tap cannot retarget a legal destination');
    await React.act(async () => {
      top = 0;
      touch(surface, 'touchstart', 225, 275, 0); // e3
      top = -50; // e2 moves under the press before drag initiation
      touch(surface, 'touchmove', 225, 175, 0);
      touch(surface, 'touchend', 225, 175, 0);
      await frame();
      top = 0;
    });
    assert.deepEqual(moves, [], 'a pending press cannot pick up a newly translated piece');
    assert.deepEqual(rejected, []);
    await mark(225);
    await mark(175);
    assert.deepEqual(moves, []);
    assert.deepEqual(rejected, []);
    assert.deepEqual(changes, [[['a1', 'a3']], []]);
    await React.act(async () => { tap(225); await frame(); });
    assert.equal(moves.length, 1, 'the original selection still accepts a single-finger tap');
    await mount({ readOnly: true });
    await mark(325);
    assert.deepEqual(changes.at(-1), [['a1', 'a3']]);
    await mount({ readOnly: true, drawingEnabled: false });
    await mark(325);
    assert.equal(changes.length, 3);
    assert.equal(moves.length, 1);
  } finally {
    await React.act(async () => root.unmount());
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

test('document releases affect only the active Board input session', async () => {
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
  const ref = React.createRef();
  const moves = [];
  const touch = (target, type, x, y, id) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    const point = { clientX: x, clientY: y, identifier: id, target };
    const ending = type === 'touchend' || type === 'touchcancel';
    Object.assign(event, { isTrusted: true, touches: ending ? [] : [point], targetTouches: ending ? [] : [point], changedTouches: [point] });
    target.dispatchEvent(event);
  };
  const mouse = (target, type, x, y) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    Object.assign(event, { isTrusted: true, clientX: x, clientY: y, button: 0, buttons: type === 'mouseup' ? 0 : 1 });
    target.dispatchEvent(event);
  };
  const frame = () => new Promise(resolve => setTimeout(resolve, 30));
  try {
    await React.act(async () => root.render(React.createElement(Board, { ref, fen: 'start', orientation: 'white', turn: 'white',
      check: false, mode: 'legal', positionIdentity: 'gesture', positionRevision: 0,
      destinations: new Map([['e2', ['e4']]]), onMove: move => moves.push(move) })));
    const surface = document.querySelector('cg-board');
    await React.act(async () => { touch(surface, 'touchstart', 225, 325, 17); touch(surface, 'touchmove', 225, 225, 17); await frame(); });
    assert.equal(ref.current.readInputSnapshot()?.started, true);
    await React.act(async () => { touch(document, 'touchend', 20, 20, 18); mouse(surface, 'mouseup', 225, 225); await frame(); });
    assert.equal(ref.current.readInputSnapshot()?.started, true, 'unrelated touch and wrong-modality mouse release keep the held touch');
    assert.deepEqual(moves, []);
    await React.act(async () => { touch(surface, 'touchend', 225, 225, 17); await frame(); });
    assert.deepEqual(moves, [{ from: 'e2', to: 'e4', positionIdentity: 'gesture', positionRevision: 0 }], 'matching touch release succeeds');
  } finally {
    await React.act(async () => root.unmount());
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

test('stale touch release cannot complete a later mouse gesture', async () => {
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
  const ref = React.createRef();
  const moves = [];
  const touch = (target, type, x, y, id) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    const point = { clientX: x, clientY: y, identifier: id, target };
    const ending = type === 'touchend' || type === 'touchcancel';
    Object.assign(event, { isTrusted: true, touches: ending ? [] : [point], targetTouches: ending ? [] : [point], changedTouches: [point] });
    target.dispatchEvent(event);
  };
  const mouse = (target, type, x, y) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    Object.assign(event, { isTrusted: true, clientX: x, clientY: y, button: 0, buttons: type === 'mouseup' ? 0 : 1 });
    target.dispatchEvent(event);
  };
  const frame = () => new Promise(resolve => setTimeout(resolve, 30));
  try {
    await React.act(async () => root.render(React.createElement(Board, { ref, fen: 'start', orientation: 'white', turn: 'white',
      check: false, mode: 'legal', positionIdentity: 'gesture', positionRevision: 0,
      destinations: new Map([['e2', ['e4']]]), onMove: move => moves.push(move) })));
    const surface = document.querySelector('cg-board');
    await React.act(async () => { touch(surface, 'touchstart', 225, 325, 17); ref.current.clearInput();
      mouse(surface, 'mousedown', 225, 325); mouse(surface, 'mousemove', 225, 225); await frame(); });
    assert.equal(ref.current.readInputSnapshot()?.started, true);
    await React.act(async () => { touch(surface, 'touchend', 225, 225, 17); await frame(); });
    assert.equal(moves.length, 0, 'stale touch release accepts no move');
    assert.equal(ref.current.readInputSnapshot()?.started, true, 'a stale touch release does not consume the later mouse gesture');
    await React.act(async () => { mouse(surface, 'mouseup', 225, 225); await frame(); });
    assert.equal(moves.length, 1, 'matching mouse release succeeds');
  } finally {
    await React.act(async () => root.unmount());
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

test('co-mounted boards route mouse and touch to their own held inputs', async () => {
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
  const refs = [React.createRef(), React.createRef()], moves = [[], []];
  const touch = (target, type, x, y, id) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    const point = { clientX: x, clientY: y, identifier: id, target }, end = type === 'touchend';
    Object.assign(event, { isTrusted: true, touches: end ? [] : [point], targetTouches: end ? [] : [point], changedTouches: [point] });
    target.dispatchEvent(event);
  };
  const mouse = (target, type, x, y) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    Object.assign(event, { isTrusted: true, clientX: x, clientY: y, button: 0, buttons: type === 'mouseup' ? 0 : 1 });
    target.dispatchEvent(event);
  };
  const frame = () => new Promise(resolve => setTimeout(resolve, 30));
  try {
    await React.act(async () => root.render(React.createElement('div', null, refs.map((ref, index) =>
      React.createElement(Board, { key: index, ref, fen: 'start', orientation: 'white', turn: 'white', check: false, mode: 'legal',
        positionIdentity: `board-${index}`, positionRevision: 0, destinations: new Map([['e2', ['e4']]]), onMove: move => moves[index].push(move) })) )));
    const surfaces = [...document.querySelectorAll('cg-board')];
    await React.act(async () => {
      touch(surfaces[0], 'touchstart', 225, 325, 17); mouse(surfaces[1], 'mousedown', 225, 325);
      touch(surfaces[0], 'touchmove', 225, 225, 17); mouse(surfaces[1], 'mousemove', 225, 225); await frame();
    });
    assert.equal(refs[0].current.readInputSnapshot()?.started, true);
    assert.equal(refs[1].current.readInputSnapshot()?.started, true);
    await React.act(async () => { touch(surfaces[0], 'touchend', 225, 225, 17); await frame(); });
    assert.equal(moves[0].length, 1);
    assert.equal(moves[1].length, 0);
    assert.equal(refs[1].current.readInputSnapshot()?.started, true, 'other board keeps its own active mouse drag');
    await React.act(async () => { mouse(surfaces[1], 'mouseup', 225, 225); await frame(); });
    assert.equal(moves[1].length, 1);
  } finally {
    await React.act(async () => root.unmount());
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

test('drawing waits for the matching gesture release', async () => {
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
  const root = createRoot(document.querySelector('main')), changes = [];
  const touch = (target, type, x, y, id) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    const point = { clientX: x, clientY: y, identifier: id, target }, end = type === 'touchend';
    Object.assign(event, { isTrusted: true, shiftKey: true, touches: end ? [] : [point],
      targetTouches: end ? [] : [point], changedTouches: [point] });
    target.dispatchEvent(event);
  };
  const frame = () => new Promise(resolve => setTimeout(resolve, 30));
  try {
    await React.act(async () => root.render(React.createElement(Board, { fen: 'start', orientation: 'white', turn: 'white',
      check: false, mode: 'legal', positionIdentity: 'draw', positionRevision: 0, drawingEnabled: true, drawnShapes: [],
      onDrawingChange: change => changes.push(change) })));
    const surface = document.querySelector('cg-board');
    await React.act(async () => { touch(surface, 'touchstart', 225, 325, 27); touch(surface, 'touchmove', 225, 225, 27); await frame(); });
    await React.act(async () => {
      const mouseup = new window.Event('mouseup', { bubbles: true, cancelable: true });
      Object.assign(mouseup, { isTrusted: true, clientX: 225, clientY: 225, button: 0, buttons: 0 });
      surface.dispatchEvent(mouseup);
      touch(surface, 'touchend', 225, 225, 28); await frame();
    });
    assert.deepEqual(changes, [], 'wrong mouse and touch releases cannot finish the drawing');
    await React.act(async () => { touch(surface, 'touchend', 225, 225, 27); await frame(); });
    assert.equal(changes.length, 1, 'the originating touch can finish the drawing');
    assert.equal(changes[0].shapes[0].orig, 'e2');
    assert.equal(changes[0].shapes[0].dest, 'e4');
  } finally {
    await React.act(async () => root.unmount());
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

test('stale touch movement cannot steer a later mouse gesture', async () => {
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
  const ref = React.createRef();
  const moves = [];
  const touch = (target, type, x, y, id) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    const point = { clientX: x, clientY: y, identifier: id, target };
    const ending = type === 'touchend' || type === 'touchcancel';
    Object.assign(event, { isTrusted: true, touches: ending ? [] : [point], targetTouches: ending ? [] : [point], changedTouches: [point] });
    target.dispatchEvent(event);
  };
  const mouse = (target, type, x, y) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    Object.assign(event, { isTrusted: true, clientX: x, clientY: y, button: 0, buttons: type === 'mouseup' ? 0 : 1 });
    target.dispatchEvent(event);
  };
  const frame = () => new Promise(resolve => setTimeout(resolve, 30));
  try {
    await React.act(async () => root.render(React.createElement(Board, { ref, fen: 'start', orientation: 'white', turn: 'white',
      check: false, mode: 'legal', positionIdentity: 'gesture', positionRevision: 0,
      destinations: new Map([['e2', ['e4']]]), onMove: move => moves.push(move) })));
    const surface = document.querySelector('cg-board');
    await React.act(async () => { touch(surface, 'touchstart', 225, 325, 17); ref.current.clearInput();
      mouse(surface, 'mousedown', 225, 325); touch(surface, 'touchmove', 225, 225, 17); await frame(); });
    assert.deepEqual(ref.current.readInputSnapshot()?.piecePosition, [200, 300], 'a stale touch move cannot steer a later mouse drag');
    await React.act(async () => { mouse(surface, 'mousemove', 225, 225); await frame(); });
    assert.equal(ref.current.readInputSnapshot()?.started, true, 'the active mouse can move its own piece');
    await React.act(async () => { mouse(surface, 'mouseup', 225, 225); await frame(); });
    assert.equal(moves.length, 1, 'matching mouse release succeeds');
  } finally {
    await React.act(async () => root.unmount());
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});


test('unrelated touch cannot steer the active touch gesture', async () => {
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
  const ref = React.createRef();
  const moves = [];
  const touch = (target, type, x, y, id) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    const point = { clientX: x, clientY: y, identifier: id, target };
    const ending = type === 'touchend' || type === 'touchcancel';
    Object.assign(event, { isTrusted: true, touches: ending ? [] : [point], targetTouches: ending ? [] : [point], changedTouches: [point] });
    target.dispatchEvent(event);
  };
  const mouse = (target, type, x, y) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    Object.assign(event, { isTrusted: true, clientX: x, clientY: y, button: 0, buttons: type === 'mouseup' ? 0 : 1 });
    target.dispatchEvent(event);
  };
  const frame = () => new Promise(resolve => setTimeout(resolve, 30));
  try {
    await React.act(async () => root.render(React.createElement(Board, { ref, fen: 'start', orientation: 'white', turn: 'white',
      check: false, mode: 'legal', positionIdentity: 'gesture', positionRevision: 0,
      destinations: new Map([['e2', ['e4']]]), onMove: move => moves.push(move) })));
    const surface = document.querySelector('cg-board');
    await React.act(async () => { touch(surface, 'touchstart', 225, 325, 17); touch(surface, 'touchmove', 225, 225, 18); await frame(); });
    assert.equal(ref.current.readInputSnapshot(), null, 'another touch cannot turn a pending press into a drag');
    await React.act(async () => { touch(surface, 'touchmove', 225, 225, 17); await frame(); });
    assert.equal(ref.current.readInputSnapshot()?.started, true);
    await React.act(async () => { touch(document, 'touchend', 20, 20, 18); mouse(surface, 'mouseup', 225, 225); await frame(); });
    assert.equal(ref.current.readInputSnapshot()?.started, true, 'unrelated touch and wrong-modality mouse release keep the held touch');
    assert.deepEqual(moves, []);
    await React.act(async () => { touch(surface, 'touchend', 225, 225, 17); await frame(); });
    assert.deepEqual(moves, [{ from: 'e2', to: 'e4', positionIdentity: 'gesture', positionRevision: 0 }], 'matching touch release succeeds');
  } finally {
    await React.act(async () => root.unmount());
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

for (const interruption of ['other mouse button', 'touch']) test(`ignored ${interruption} cannot break a held right-button drawing`, async () => {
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
  const root = createRoot(document.querySelector('main')), changes = [];
  const mouse = (target, type, x, y, button, buttons) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    Object.assign(event, { isTrusted: true, clientX: x, clientY: y, button, buttons });
    target.dispatchEvent(event);
  };
  const frame = () => new Promise(resolve => setTimeout(resolve, 30));
  try {
    await React.act(async () => root.render(React.createElement(Board, { fen: 'start', orientation: 'white', turn: 'white',
      check: false, mode: 'legal', positionIdentity: 'draw', positionRevision: 0, readOnly: true, drawingEnabled: true,
      drawingWhileLocked: true, lockedDrawingBrush: 'blue', drawnShapes: [], onDrawingChange: change => changes.push(change) })));
    const surface = document.querySelector('cg-board');
    await React.act(async () => { mouse(surface, 'mousedown', 225, 325, 2, 2); mouse(surface, 'mousemove', 225, 225, 0, 2); await frame(); });
    await React.act(async () => {
      if (interruption === 'other mouse button') {
        mouse(surface, 'mousedown', 225, 225, 0, 3); mouse(surface, 'mouseup', 225, 225, 0, 2);
      } else {
        const p = { clientX: 225, clientY: 225, identifier: 18, target: surface };
        for (const type of ['touchstart', 'touchend']) {
          const event = new window.Event(type, { bubbles: true, cancelable: true });
          Object.assign(event, { isTrusted: true, touches: type === 'touchend' ? [] : [p],
            targetTouches: type === 'touchend' ? [] : [p], changedTouches: [p] });
          surface.dispatchEvent(event);
        }
      }
      await frame();
    });
    assert.deepEqual(changes, [], 'an ignored start or unrelated release cannot commit the held drawing');
    await React.act(async () => { mouse(surface, 'mouseup', 225, 225, 2, 0); await frame(); });
    assert.equal(changes.length, 1, 'the initiating right button still completes the drawing');
    assert.equal(changes[0].shapes[0].brush, 'blue');
    assert.equal(changes[0].shapes[0].orig, 'e2');
    assert.equal(changes[0].shapes[0].dest, 'e4');
  } finally {
    await React.act(async () => root.unmount());
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

test('realistic overlapping touches cancel ambiguity without accepting a stale move', async () => {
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
  const root = createRoot(document.querySelector('main')), refs = [React.createRef(), React.createRef()], moves = [[], []];
  const frame = () => new Promise(resolve => setTimeout(resolve, 30));
  const emit = (target, type, changed, touches, targetTouches) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    Object.assign(event, { isTrusted: true, changedTouches: changed, touches, targetTouches });
    target.dispatchEvent(event);
  };
  try {
    await React.act(async () => root.render(React.createElement('div', null, refs.map((ref, index) =>
      React.createElement(Board, { key: index, ref, fen: 'start', orientation: 'white', turn: 'white', check: false, mode: 'legal',
        positionIdentity: `board-${index}`, positionRevision: 0, destinations: new Map([['e2', ['e3', 'e4']]]), onMove: move => moves[index].push(move) })) )));
    const surfaces = [...document.querySelectorAll('cg-board')];
    const a = { clientX: 225, clientY: 325, identifier: 17, target: surfaces[0] };
    const b = { clientX: 225, clientY: 325, identifier: 18, target: surfaces[1] };
    await React.act(async () => { emit(surfaces[0], 'touchstart', [a], [a], [a]); a.clientY = 275;
      emit(surfaces[0], 'touchmove', [a], [a], [a]); await frame(); });
    assert.equal(refs[0].current.readInputSnapshot()?.started, true);
    await React.act(async () => {
      emit(surfaces[1], 'touchstart', [b], [a, b], [b]);
      a.clientY = 225; emit(surfaces[0], 'touchmove', [a], [a, b], [a]); await frame();
      emit(surfaces[0], 'touchend', [a], [b], []); await frame();
      emit(surfaces[1], 'touchend', [b], [], []); await frame();
    });
    assert.deepEqual(moves, [[], []], 'ambiguous overlapping touches cannot submit stale moves');
    assert.equal(refs[0].current.readInputSnapshot(), null);
    assert.equal(refs[1].current.readInputSnapshot(), null);
    const fresh = { clientX: 225, clientY: 325, identifier: 19, target: surfaces[1] };
    await React.act(async () => { emit(surfaces[1], 'touchstart', [fresh], [fresh], [fresh]); fresh.clientY = 225;
      emit(surfaces[1], 'touchmove', [fresh], [fresh], [fresh]); await frame();
      emit(surfaces[1], 'touchend', [fresh], [], []); await frame(); });
    assert.equal(moves[1].length, 1, 'a fresh single-touch gesture works after cancellation');
    assert.equal(moves[1][0].to, 'e4');
  } finally {
    await React.act(async () => root.unmount());
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

test('window blur abandons held input before another board is used', async () => {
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
  const blurListeners = new Set();
  const add = window.addEventListener.bind(window), remove = window.removeEventListener.bind(window);
  window.addEventListener = (type, listener, options) => { if (type === 'blur') blurListeners.add(listener); return add(type, listener, options); };
  window.removeEventListener = (type, listener, options) => { if (type === 'blur') blurListeners.delete(listener); return remove(type, listener, options); };
  const root = createRoot(document.querySelector('main')), refs = [React.createRef(), React.createRef()], moves = [[], []];
  const frame = () => new Promise(resolve => setTimeout(resolve, 30));
  const mouse = (target, type, x, y, button = 0, buttons = type === 'mouseup' ? 0 : 1) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    Object.assign(event, { isTrusted: true, clientX: x, clientY: y, button, buttons });
    target.dispatchEvent(event);
  };
  try {
    await React.act(async () => root.render(React.createElement('div', null, refs.map((ref, index) =>
      React.createElement(Board, { key: index, ref, fen: 'start', orientation: 'white', turn: 'white', check: false, mode: 'legal',
        positionIdentity: `blur-${index}`, positionRevision: 0, destinations: new Map([['e2', ['e4']]]), onMove: move => moves[index].push(move) })) )));
    const surfaces = [...document.querySelectorAll('cg-board')];
    await React.act(async () => { mouse(surfaces[0], 'mousedown', 225, 325); mouse(surfaces[0], 'mousemove', 225, 225); await frame(); });
    assert.equal(refs[0].current.readInputSnapshot()?.started, true);
    await React.act(async () => { window.dispatchEvent(new window.Event('blur')); await frame(); });
    assert.equal(refs[0].current.readInputSnapshot(), null, 'blur cancels the held piece');
    await React.act(async () => { mouse(surfaces[1], 'mousedown', 225, 325); mouse(surfaces[1], 'mousemove', 225, 225); await frame();
      mouse(surfaces[1], 'mouseup', 225, 225); await frame(); });
    assert.equal(moves[0].length, 0, 'the stale board cannot accept the later release');
    assert.equal(moves[1].length, 1, 'the newly focused board works normally');
    assert.equal(blurListeners.size, 2, 'each Board owns one blur listener');
  } finally {
    await React.act(async () => root.unmount());
    assert.equal(blurListeners.size, 0, 'unmount removes both blur listeners');
    window.addEventListener = add; window.removeEventListener = remove;
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

test('window blur abandons a held drawing', async () => {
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
  const root = createRoot(document.querySelector('main')), changes = [];
  const frame = () => new Promise(resolve => setTimeout(resolve, 30));
  const mouse = (target, type, x, y, button, buttons) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    Object.assign(event, { isTrusted: true, clientX: x, clientY: y, button, buttons }); target.dispatchEvent(event);
  };
  try {
    await React.act(async () => root.render(React.createElement(Board, { fen: 'start', orientation: 'white', turn: 'white',
      check: false, mode: 'legal', positionIdentity: 'draw', positionRevision: 0, readOnly: true, drawingEnabled: true,
      drawingWhileLocked: true, lockedDrawingBrush: 'blue', drawnShapes: [], onDrawingChange: change => changes.push(change) })));
    const surface = document.querySelector('cg-board');
    await React.act(async () => { mouse(surface, 'mousedown', 225, 325, 2, 2); mouse(surface, 'mousemove', 225, 225, 0, 2); await frame();
      window.dispatchEvent(new window.Event('blur')); mouse(surface, 'mouseup', 225, 225, 2, 0); await frame(); });
    assert.deepEqual(changes, [], 'blurred drawing cannot be committed by a later release');
  } finally {
    await React.act(async () => root.unmount());
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

for (const scenario of ['legal', 'rejected', 'drawing']) test(`touch release uses final changedTouch for ${scenario} endpoint`, async () => {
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
  const accepted = [], rejected = [], drawings = [];
  const frame = () => new Promise(resolve => setTimeout(resolve, 30));
  const touch = (target, type, x, y) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    const point = { clientX: x, clientY: y, identifier: 7, target }, ending = type === 'touchend';
    Object.assign(event, { isTrusted: true, shiftKey: scenario === 'drawing',
      touches: ending ? [] : [point], targetTouches: ending ? [] : [point], changedTouches: [point] });
    target.dispatchEvent(event);
  };
  try {
    await React.act(async () => root.render(React.createElement(Board, { fen: 'start', orientation: 'white', turn: 'white',
      check: false, mode: 'legal', positionIdentity: scenario, positionRevision: 1,
      destinations: new Map([['e2', scenario === 'rejected' ? ['e3'] : ['e3', 'e4']]]),
      drawingEnabled: true, drawnShapes: [], onDrawingChange: event => drawings.push(event),
      onMove: event => accepted.push(event), onRejectedMove: event => rejected.push(event) })));
    const surface = document.querySelector('cg-board');
    await React.act(async () => { touch(surface, 'touchstart', 225, 325); touch(surface, 'touchmove', 225, 275); await frame();
      touch(surface, 'touchend', 225, 225); await frame(); });
    if (scenario === 'legal') {
      assert.deepEqual(accepted, [{ from: 'e2', to: 'e4', positionIdentity: 'legal', positionRevision: 1 }]);
      assert.deepEqual(rejected, []);
    } else if (scenario === 'rejected') {
      assert.deepEqual(accepted, [], 'last move position cannot submit a stale legal move');
      assert.deepEqual(rejected, [{ from: 'e2', to: 'e4', positionIdentity: 'rejected', positionRevision: 1 }]);
    } else {
      assert.equal(drawings.length, 1);
      assert.equal(drawings[0].shapes[0].orig, 'e2');
      assert.equal(drawings[0].shapes[0].dest, 'e4', 'drawing uses the final touch position');
    }
  } finally {
    await React.act(async () => root.unmount());
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

test('stopped mouseup propagation cannot leave a piece drag armed', async () => {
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
  // LinkeDOM has no capture phase. Model document capture before target dispatch.
  const captures = new Set(), add = document.addEventListener.bind(document), remove = document.removeEventListener.bind(document);
  document.addEventListener = (type, listener, options) => { if (type === 'mouseup' && options === true) captures.add(listener); else add(type, listener, options); };
  document.removeEventListener = (type, listener, options) => { if (type === 'mouseup' && options === true) captures.delete(listener); else remove(type, listener, options); };
  const root = createRoot(document.querySelector('main')), ref = React.createRef(), accepted = [];
  const mouse = (target, type, x, y, buttons) => { const event = new window.Event(type, { bubbles: true, cancelable: true });
    Object.assign(event, { isTrusted: true, clientX: x, clientY: y, button: 0, buttons });
    if (type === 'mouseup') { event.target = target; for (const listener of captures) listener(event); }
    target.dispatchEvent(event); };
  const frame = () => new Promise(resolve => setTimeout(resolve, 30));
  try {
    await React.act(async () => root.render(React.createElement(Board, { ref, fen: 'start', orientation: 'white', turn: 'white',
      check: false, mode: 'legal', positionIdentity: 'stop', positionRevision: 1,
      destinations: new Map([['e2', ['e4']]]), onMove: event => accepted.push(event) })));
    const surface = document.querySelector('cg-board');
    const stop = event => event.stopPropagation();
    await React.act(async () => { mouse(surface, 'mousedown', 225, 325, 1); mouse(surface, 'mousemove', 225, 275, 1); await frame(); });
    assert.equal(ref.current.readInputSnapshot()?.started, true);
    surface.addEventListener('mouseup', stop);
    await React.act(async () => { mouse(surface, 'mouseup', 225, 275, 0); await frame(); });
    surface.removeEventListener('mouseup', stop);
    assert.equal(ref.current.readInputSnapshot(), null, 'capture completes a release even when target stops propagation');
    await React.act(async () => { mouse(surface, 'mousemove', 225, 225, 0); mouse(surface, 'mousedown', 225, 225, 1);
      mouse(surface, 'mouseup', 225, 225, 0); await frame(); });
    assert.deepEqual(accepted, [], 'later hover and click cannot complete an old drag');
  } finally {
    await React.act(async () => root.unmount());
    document.addEventListener = add; document.removeEventListener = remove;
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

test('stopped mouseup propagation cannot orphan a drawing', async () => {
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
  // LinkeDOM has no capture phase. Model document capture before target dispatch.
  const captures = new Set(), add = document.addEventListener.bind(document), remove = document.removeEventListener.bind(document);
  document.addEventListener = (type, listener, options) => { if (type === 'mouseup' && options === true) captures.add(listener); else add(type, listener, options); };
  document.removeEventListener = (type, listener, options) => { if (type === 'mouseup' && options === true) captures.delete(listener); else remove(type, listener, options); };
  const root = createRoot(document.querySelector('main')), drawings = [];
  const mouse = (target, type, x, y, buttons, shiftKey = false) => { const event = new window.Event(type, { bubbles: true, cancelable: true });
    Object.assign(event, { isTrusted: true, clientX: x, clientY: y, button: 0, buttons, shiftKey });
    if (type === 'mouseup') { event.target = target; for (const listener of captures) listener(event); }
    target.dispatchEvent(event); };
  const frame = () => new Promise(resolve => setTimeout(resolve, 30));
  try {
    await React.act(async () => root.render(React.createElement(Board, { fen: 'start', orientation: 'white', turn: 'white',
      check: false, mode: 'legal', positionIdentity: 'draw-stop', positionRevision: 1,
      drawingEnabled: true, drawnShapes: [], onDrawingChange: event => drawings.push(event) })));
    const surface = document.querySelector('cg-board'), stop = event => event.stopPropagation();
    await React.act(async () => { mouse(surface, 'mousedown', 225, 325, 1, true); mouse(surface, 'mousemove', 225, 275, 1, true); await frame(); });
    surface.addEventListener('mouseup', stop);
    await React.act(async () => { mouse(surface, 'mouseup', 225, 275, 0, true); await frame(); });
    surface.removeEventListener('mouseup', stop);
    assert.equal(drawings.length, 1, 'drawing completes at the matched release despite propagation being stopped');
    assert.equal(drawings[0].shapes[0].dest, 'e3');
    await React.act(async () => { mouse(surface, 'mousemove', 225, 225, 0); mouse(surface, 'mouseup', 225, 225, 0); await frame(); });
    assert.equal(drawings.length, 1, 'later mouseup cannot complete the drawing again');
  } finally {
    await React.act(async () => root.unmount());
    document.addEventListener = add; document.removeEventListener = remove;
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

for (const scenario of ['legal', 'rejected', 'drawing', 'touch']) test(`matched release refreshes translated board bounds for ${scenario} endpoint`, async () => {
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
  const accepted = [], rejected = [], drawings = [];
  const frame = () => new Promise(resolve => setTimeout(resolve, 30));
  const mouse = (target, type, x, y, buttons) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    Object.assign(event, { isTrusted: true, clientX: x, clientY: y, button: 0, buttons, shiftKey: scenario === 'drawing' });
    target.dispatchEvent(event);
  };
  const touch = (target, type, x, y) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    const point = { clientX: x, clientY: y, identifier: 7, target }, ending = type === 'touchend';
    Object.assign(event, { isTrusted: true, touches: ending ? [] : [point],
      targetTouches: ending ? [] : [point], changedTouches: [point] }); target.dispatchEvent(event);
  };
  try {
    await React.act(async () => root.render(React.createElement(Board, { fen: 'start', orientation: 'white', turn: 'white',
      check: false, mode: 'legal', positionIdentity: scenario, positionRevision: 1,
      destinations: new Map([['e2', scenario === 'rejected' ? ['e3'] : ['e3', 'e4']]]),
      drawingEnabled: true, drawnShapes: [], onDrawingChange: event => drawings.push(event),
      onMove: event => accepted.push(event), onRejectedMove: event => rejected.push(event) })));
    const surface = document.querySelector('cg-board');
    let top = 0;
    surface.getBoundingClientRect = () => ({ x: 0, y: top, left: 0, top, right: 400, bottom: top + 400, width: 400, height: 400 });
    await React.act(async () => {
      if (scenario === 'touch') { touch(surface, 'touchstart', 225, 325); touch(surface, 'touchmove', 225, 275); }
      else { mouse(surface, 'mousedown', 225, 325, 1); mouse(surface, 'mousemove', 225, 275, 1); }
      await frame(); top = 50;
      if (scenario === 'touch') touch(surface, 'touchend', 225, 275); else mouse(surface, 'mouseup', 225, 275, 0);
      await frame();
    });
    if (scenario === 'legal' || scenario === 'touch') {
      assert.deepEqual(accepted, [{ from: 'e2', to: 'e4', positionIdentity: scenario, positionRevision: 1 }]);
      assert.deepEqual(rejected, []);
    } else if (scenario === 'rejected') {
      assert.deepEqual(accepted, [], 'old bounds cannot accept the stale legal move');
      assert.deepEqual(rejected, [{ from: 'e2', to: 'e4', positionIdentity: 'rejected', positionRevision: 1 }]);
    } else {
      assert.equal(drawings.length, 1);
      assert.equal(drawings[0].shapes[0].orig, 'e2');
      assert.equal(drawings[0].shapes[0].dest, 'e4', 'drawing uses translated board bounds');
    }
  } finally {
    await React.act(async () => root.unmount());
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

for (const mode of ['piece', 'drawing']) for (const signal of ['unpressed movement', 'renewed same-button down']) test(`abandoned ${mode} does not complete after ${signal}`, async () => {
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
  const root = createRoot(document.querySelector('main')), ref = React.createRef(), accepted = [], drawings = [];
  const frame = () => new Promise(resolve => setTimeout(resolve, 30));
  const mouse = (target, type, x, y, button, buttons) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    Object.assign(event, { isTrusted: true, clientX: x, clientY: y, button, buttons }); target.dispatchEvent(event);
  };
  try {
    await React.act(async () => root.render(React.createElement(Board, { ref, fen: 'start', orientation: 'white', turn: 'white',
      check: false, mode: 'legal', positionIdentity: mode, positionRevision: 0,
      destinations: new Map([['e2', ['e3', 'e4']]]), onMove: move => accepted.push(move),
      readOnly: mode === 'drawing', drawingEnabled: true, drawingWhileLocked: true,
      lockedDrawingBrush: 'blue', drawnShapes: [], onDrawingChange: change => drawings.push(change) })));
    const surface = document.querySelector('cg-board'), button = mode === 'piece' ? 0 : 2, held = mode === 'piece' ? 1 : 2;
    await React.act(async () => { mouse(surface, 'mousedown', 225, 325, button, held); mouse(surface, 'mousemove', 225, 275, 0, held); await frame(); });
    if (mode === 'piece') assert.equal(ref.current.readInputSnapshot()?.started, true);
    await React.act(async () => {
      if (signal === 'unpressed movement') mouse(surface, 'mousemove', 225, 225, 0, 0);
      mouse(surface, 'mousedown', 225, 225, button, held); mouse(surface, 'mouseup', 225, 225, button, 0); await frame();
    });
    assert.deepEqual(accepted, [], 'a later click cannot submit the abandoned piece');
    assert.ok(drawings.every(change => change.shapes.every(shape => shape.orig !== 'e2')),
      'a later right click cannot submit the abandoned drawing');
  } finally {
    await React.act(async () => root.unmount());
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

for (const location of ['same board', 'another board', 'outside']) for (const releaseFirst of [0, 2]) for (const destination of [225, 275]) test(`right-click cancels a piece drag: ${location}, release ${releaseFirst}, destination ${destination}`,  async () => {
  const [{ parseHTML }, React, { createRoot }, { Board }, { installBoardGeometry }] = await Promise.all([
    import('linkedom'), import('react'), import('react-dom/client'), import('@tempo-v2/core-components'), import('./board-fixture.js'),
  ]);
  const { window, document } = parseHTML('<html><body><main></main><aside></aside></body></html>');
  const restoreGeometry = installBoardGeometry(window);
  window.matchMedia = () => ({ matches: true });
  const globals = { window, document, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: cb => setTimeout(cb, 0), cancelAnimationFrame: clearTimeout };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
  const root = createRoot(document.querySelector('main')), ref = React.createRef(), accepted = [], drawings = [], rejected = [];
  const frame = () => new Promise(resolve => setTimeout(resolve, 30));
  const mouse = (target, type, x, y, button, buttons) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    Object.assign(event, { isTrusted: true, clientX: x, clientY: y, button, buttons });
    // Linkedom does not implement document capture ahead of a target that stops
    // propagation (Chessground drawing start). Deliver that capture explicitly.
    if (type === 'mousedown' && button === 2 && target === document.querySelectorAll('cg-board')[1]) document.dispatchEvent(event);
    target.dispatchEvent(event);
  };
  try {
    await React.act(async () => root.render(React.createElement('div', null,
      React.createElement(Board, { ref, fen: 'start', orientation: 'white', turn: 'white', check: false, mode: 'legal',
        positionIdentity: 'piece', positionRevision: 0, destinations: new Map([['e2', ['e4']]]), onMove: move => accepted.push(move), onRejectedMove: move => rejected.push(move) }),
      React.createElement(Board, { fen: 'start', orientation: 'white', turn: 'white', check: false, mode: 'legal',
        positionIdentity: 'draw', positionRevision: 0, readOnly: true, drawingEnabled: true, drawingWhileLocked: true,
        lockedDrawingBrush: 'blue', drawnShapes: [], onDrawingChange: change => drawings.push(change) }))));
    const surfaces = [...document.querySelectorAll('cg-board')];
    const target = location === 'same board' ? surfaces[0] : location === 'another board' ? surfaces[1] : document.querySelector('aside');
    await React.act(async () => {
      mouse(surfaces[0], 'mousedown', 225, 325, 0, 1);
      mouse(surfaces[0], 'mousemove', 225, destination, 0, 1);
      await frame();
    });
    assert.equal(ref.current.readInputSnapshot()?.started, true);
    await React.act(async () => { mouse(target, 'mousedown', 225, destination, 2, 3); await frame(); });
    assert.equal(ref.current.readInputSnapshot(), null, 'right down cancels the held piece immediately');
    const context = new window.Event('contextmenu', { bubbles: true, cancelable: true });
    Object.assign(context, { button: 2 });
    target.dispatchEvent(context);
    assert.equal(context.defaultPrevented, true, 'the canceling right click opens no native menu');
    await React.act(async () => {
      mouse(target, 'mouseup', 225, destination, releaseFirst, releaseFirst === 0 ? 2 : 1);
      mouse(target, 'mouseup', 225, destination, releaseFirst === 0 ? 2 : 0, 0);
      await frame();
    });
    assert.deepEqual(accepted, []);
    assert.deepEqual(rejected, []);
    assert.deepEqual(drawings, []);
    // No left mouseup is delivered. Right-only buttons prove that left is up.
    await React.act(async () => {
      mouse(surfaces[0], 'mousedown', 225, 325, 0, 1);
      mouse(surfaces[0], 'mousemove', 225, 225, 0, 1);
      await frame();
      mouse(surfaces[1], 'mousedown', 275, 325, 2, 2);
      mouse(surfaces[1], 'mousemove', 275, 225, 0, 2);
      mouse(surfaces[1], 'mouseup', 275, 225, 2, 0);
      await frame();
    });
    assert.equal(ref.current.readInputSnapshot(), null, 'right-only down retires a stale left drag');
    assert.deepEqual(accepted, []);
    assert.equal(drawings.length, 1, 'right-only down still begins an independent drawing');
    drawings.length = 0;
    await React.act(async () => {
      mouse(surfaces[0], 'mousedown', 225, 325, 0, 1);
      mouse(surfaces[0], 'mousemove', 225, 225, 0, 1);
      mouse(surfaces[0], 'mouseup', 225, 225, 0, 0);
      await frame();
    });
    assert.equal(accepted.length, 1, 'a fresh drag completes normally');
    await React.act(async () => {
      mouse(surfaces[1], 'mousedown', 225, 325, 2, 2);
      mouse(surfaces[1], 'mousemove', 225, 225, 0, 2);
      mouse(surfaces[1], 'mouseup', 225, 225, 2, 0);
      await frame();
    });
    assert.equal(drawings.length, 1, 'ordinary right drawing still completes');
    assert.ok(drawings[0].shapes.some(shape => shape.orig === 'e2' && shape.dest === 'e4'));
    await React.act(async () => {
      mouse(document.querySelector('aside'), 'mousedown', 10, 10, 0, 1);
      mouse(surfaces[1], 'mousedown', 175, 325, 2, 3);
      mouse(surfaces[1], 'mousemove', 175, 225, 0, 3);
      mouse(surfaces[1], 'mouseup', 175, 225, 2, 1);
      mouse(document.querySelector('aside'), 'mouseup', 10, 10, 0, 0);
      await frame();
    });
    assert.equal(drawings.length, 2, 'left held outside a board does not disable right drawing');
  } finally {
    await React.act(async () => root.unmount());
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

for (const mode of ['piece', 'drawing']) for (const location of ['another board', 'outside boards', 'outside stops propagation']) test(`renewed ${mode} button ${location} abandons its old gesture`, async () => {
  const [{ parseHTML }, React, { createRoot }, { Board }, { installBoardGeometry }] = await Promise.all([
    import('linkedom'), import('react'), import('react-dom/client'), import('@tempo-v2/core-components'), import('./board-fixture.js'),
  ]);
  const { window, document } = parseHTML('<html><body><main></main><aside></aside></body></html>');
  const restoreGeometry = installBoardGeometry(window);
  window.matchMedia = () => ({ matches: true });
  const globals = { window, document, IS_REACT_ACT_ENVIRONMENT: true,
    requestAnimationFrame: cb => setTimeout(cb, 0), cancelAnimationFrame: clearTimeout };
  const previous = Object.fromEntries(Object.keys(globals).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  for (const [key, value] of Object.entries(globals)) Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
  // LinkeDOM omits capture; deliver the document phase before target handlers.
  const captures = new Set(), add = document.addEventListener.bind(document), remove = document.removeEventListener.bind(document);
  document.addEventListener = (type, listener, options) => { if (type === 'mousedown' && options === true) captures.add(listener); else add(type, listener, options); };
  document.removeEventListener = (type, listener, options) => { if (type === 'mousedown' && options === true) captures.delete(listener); else remove(type, listener, options); };
  const root = createRoot(document.querySelector('main')), ref = React.createRef(), accepted = [], drawings = [];
  const frame = () => new Promise(resolve => setTimeout(resolve, 30));
  const mouse = (target, type, x, y, button, buttons) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    Object.assign(event, { isTrusted: true, clientX: x, clientY: y, button, buttons });
    if (type === 'mousedown') { event.target = target; for (const listener of captures) listener(event); }
    target.dispatchEvent(event);
  };
  try {
    await React.act(async () => root.render(React.createElement('div', null,
      React.createElement(Board, { ref, fen: 'start', orientation: 'white', turn: 'white', check: false, mode: 'legal',
        positionIdentity: mode, positionRevision: 0, destinations: new Map([['e2', ['e3', 'e4']]]), onMove: move => accepted.push(move),
        readOnly: mode === 'drawing', drawingEnabled: true, drawingWhileLocked: true, lockedDrawingBrush: 'blue',
        drawnShapes: [], onDrawingChange: change => drawings.push(change) }),
      React.createElement(Board, { fen: 'start', orientation: 'white', turn: 'white', check: false, mode: 'legal',
        positionIdentity: 'other', positionRevision: 0 }))));
    const surfaces = [...document.querySelectorAll('cg-board')], button = mode === 'piece' ? 0 : 2, held = mode === 'piece' ? 1 : 2;
    const nextTarget = location === 'another board' ? surfaces[1] : document.querySelector('aside');
    if (location === 'outside stops propagation') nextTarget.addEventListener('mousedown', event => event.stopPropagation());
    await React.act(async () => { mouse(surfaces[0], 'mousedown', 225, 325, button, held);
      mouse(surfaces[0], 'mousemove', 225, 275, 0, held); await frame(); });
    if (mode === 'piece') assert.equal(ref.current.readInputSnapshot()?.started, true);
    await React.act(async () => { mouse(nextTarget, 'mousedown', 225, 225, button, held);
      mouse(nextTarget, 'mouseup', 225, 225, button, 0); await frame(); });
    if (mode === 'piece') assert.equal(ref.current.readInputSnapshot(), null, 'renewed global button retires old piece input');
    assert.deepEqual(accepted, [], 'a different location cannot complete the abandoned piece');
    assert.ok(drawings.every(change => change.shapes.every(shape => shape.orig !== 'e2')),
      'a different location cannot complete the abandoned drawing');
  } finally {
    await React.act(async () => root.unmount());
    document.addEventListener = add; document.removeEventListener = remove;
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

for (const mode of ['piece', 'drawing']) test(`stopped mousemove propagation still abandons ${mode} with no held button`, async () => {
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
  // LinkeDOM omits capture; deliver document capture before target handlers.
  const captures = new Set(), add = document.addEventListener.bind(document), remove = document.removeEventListener.bind(document);
  document.addEventListener = (type, listener, options) => { if (type === 'mousemove' && options === true) captures.add(listener); else add(type, listener, options); };
  document.removeEventListener = (type, listener, options) => { if (type === 'mousemove' && options === true) captures.delete(listener); else remove(type, listener, options); };
  const root = createRoot(document.querySelector('main')), ref = React.createRef(), accepted = [], drawings = [];
  const frame = () => new Promise(resolve => setTimeout(resolve, 30));
  const mouse = (target, type, x, y, button, buttons) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    Object.assign(event, { isTrusted: true, clientX: x, clientY: y, button, buttons });
    if (type === 'mousemove') { event.target = target; for (const listener of captures) listener(event); }
    target.dispatchEvent(event);
  };
  try {
    await React.act(async () => root.render(React.createElement(Board, { ref, fen: 'start', orientation: 'white', turn: 'white',
      check: false, mode: 'legal', positionIdentity: mode, positionRevision: 0,
      destinations: new Map([['e2', ['e3', 'e4']]]), onMove: move => accepted.push(move),
      readOnly: mode === 'drawing', drawingEnabled: true, drawingWhileLocked: true, lockedDrawingBrush: 'blue',
      drawnShapes: [], onDrawingChange: change => drawings.push(change) })));
    const surface = document.querySelector('cg-board'), button = mode === 'piece' ? 0 : 2, held = mode === 'piece' ? 1 : 2;
    surface.addEventListener('mousemove', event => event.stopPropagation());
    await React.act(async () => { mouse(surface, 'mousedown', 225, 325, button, held); mouse(surface, 'mousemove', 225, 275, 0, held); await frame(); });
    if (mode === 'piece') assert.equal(ref.current.readInputSnapshot()?.started, true);
    await React.act(async () => { mouse(surface, 'mousemove', 225, 225, 0, 0); mouse(surface, 'mouseup', 225, 225, button, 0); await frame(); });
    assert.equal(ref.current.readInputSnapshot(), null, 'buttonless movement cancels held input even when target stops propagation');
    assert.deepEqual(accepted, []);
    assert.deepEqual(drawings, []);
  } finally {
    await React.act(async () => root.unmount());
    document.addEventListener = add; document.removeEventListener = remove;
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});

for (const mode of ['piece', 'drawing']) test(`same-board stopped renewed down abandons old ${mode} input`, async () => {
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
  // LinkeDOM omits capture: deliver document capture before target handlers.
  const captures = new Set(), add = document.addEventListener.bind(document), remove = document.removeEventListener.bind(document);
  document.addEventListener = (type, listener, options) => { if (type === 'mousedown' && options === true) captures.add(listener); else add(type, listener, options); };
  document.removeEventListener = (type, listener, options) => { if (type === 'mousedown' && options === true) captures.delete(listener); else remove(type, listener, options); };
  const root = createRoot(document.querySelector('main')), ref = React.createRef(), accepted = [], drawings = [];
  const frame = () => new Promise(resolve => setTimeout(resolve, 30));
  const mouse = (target, type, x, y, button, buttons) => {
    const event = new window.Event(type, { bubbles: true, cancelable: true });
    Object.assign(event, { isTrusted: true, clientX: x, clientY: y, button, buttons });
    if (type === 'mousedown') { event.target = target; for (const listener of captures) listener(event); }
    target.dispatchEvent(event);
  };
  try {
    await React.act(async () => root.render(React.createElement(Board, { ref, fen: 'start', orientation: 'white', turn: 'white',
      check: false, mode: 'legal', positionIdentity: mode, positionRevision: 0,
      destinations: new Map([['e2', ['e3', 'e4']]]), onMove: move => accepted.push(move),
      readOnly: mode === 'drawing', drawingEnabled: true, drawingWhileLocked: true, lockedDrawingBrush: 'blue',
      drawnShapes: [], onDrawingChange: change => drawings.push(change) })));
    const surface = document.querySelector('cg-board'), button = mode === 'piece' ? 0 : 2, held = mode === 'piece' ? 1 : 2;
    await React.act(async () => { mouse(surface, 'mousedown', 225, 325, button, held); mouse(surface, 'mousemove', 225, 275, 0, held); await frame(); });
    if (mode === 'piece') assert.equal(ref.current.readInputSnapshot()?.started, true, 'the original start remains active');
    const child = document.createElement('span'); surface.appendChild(child);
    child.addEventListener('mousedown', event => event.stopPropagation());
    await React.act(async () => { mouse(child, 'mousedown', 225, 225, button, held);
      mouse(surface, 'mouseup', 225, 225, button, 0); await frame(); });
    if (mode === 'piece') assert.equal(ref.current.readInputSnapshot(), null);
    assert.deepEqual(accepted, [], 'a stopped renewed down cannot submit the abandoned piece');
    assert.deepEqual(drawings, [], 'a stopped renewed down cannot submit the abandoned drawing');
  } finally {
    await React.act(async () => root.unmount());
    document.addEventListener = add; document.removeEventListener = remove;
    restoreGeometry();
    for (const [key, descriptor] of Object.entries(previous)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor); else delete globalThis[key];
    }
  }
});
