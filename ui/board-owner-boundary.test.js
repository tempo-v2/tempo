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
