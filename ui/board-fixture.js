import assert from "node:assert/strict";

const boardSize = 400;
const boardRect = {
  x: 0, y: 0, left: 0, top: 0, right: boardSize, bottom: boardSize, width: boardSize, height: boardSize,
};

export function installBoardGeometry(window) {
  const viewport = { innerWidth: 1024, innerHeight: 768, devicePixelRatio: 1 };
  const previous = Object.fromEntries(Object.keys(viewport).map(key => [key, window[key]]));
  const previousStyle = window.getComputedStyle;
  Object.assign(window, viewport);
  window.getComputedStyle = element => ({
    overflowX: element.style.overflowX || element.style.overflow || "visible",
    overflowY: element.style.overflowY || element.style.overflow || "visible",
    visibility: element.style.visibility || "visible",
    getPropertyValue: key => element.style.getPropertyValue(key),
  });
  const prototype = window.Element.prototype;
  const original = prototype.getBoundingClientRect;
  prototype.getBoundingClientRect = function () {
    return this.matches("cg-board, .cg-wrap, .tempo-board, .board-shell") ? boardRect : original.call(this);
  };
  return () => {
    prototype.getBoundingClientRect = original;
    Object.assign(window, previous);
    window.getComputedStyle = previousStyle;
  };
}

export function pressBoardKey(window, target, key, options = {}) {
  const event = new window.Event("keydown", { bubbles: true, cancelable: true });
  Object.assign(event, { key, ...options });
  target.dispatchEvent(event);
  return event;
}

export function playBoardMove(window, board, move) {
  const surface = board.querySelector("cg-board");
  const flipped = board.dataset.orientation === "black";
  for (const square of [move.slice(0, 2), move.slice(2, 4)]) {
    const file = square.charCodeAt(0) - 97;
    const rank = Number(square[1]) - 1;
    const clientX = ((flipped ? 7 - file : file) + 0.5) * boardSize / 8;
    const clientY = ((flipped ? rank : 7 - rank) + 0.5) * boardSize / 8;
    for (const type of ["mousedown", "mouseup"]) {
      const event = new window.Event(type, { bubbles: true, cancelable: true });
      Object.assign(event, { isTrusted: true, clientX, clientY, button: 0, buttons: type === "mousedown" ? 1 : 0 });
      surface.dispatchEvent(event);
    }
  }
}

// Read the actual rounded shaft from the rendered SVG silhouette.
export function arrowGeometry(path) {
  const tokens = path.getAttribute("d").split(" ");
  const [, startX, startY, , , , , radius] = tokens;
  // The final shaft segment ends at the opposite side of the origin cap.
  const start = tokens.indexOf("L", tokens.indexOf("A"));
  return {
    color: path.getAttribute("fill"),
    width: 2 * Number(radius),
    file: (Number(startX) + Number(tokens[start + 1])) / 2,
    rank: (Number(startY) + Number(tokens[start + 2])) / 2,
  };
}

// Check the painted shaft origin and arrowhead against the displayed squares.
export function assertOpponentArrow(board, movement) {
  const paths = [...board.querySelectorAll('.cg-shapes g path[filter][fill="#b45f50"]')];
  if (!movement) {
    assert.equal(paths.length, 0, "no opponent move arrow");
    return;
  }
  const squareCenter = square => {
    const factor = board.dataset.orientation === "black" ? -1 : 1;
    return [(square.charCodeAt(0) - 97 - 3.5) * factor, (4.5 - Number(square[1])) * factor];
  };
  const [fromX, fromY] = squareCenter(movement.slice(0, 2));
  const [toX, toY] = squareCenter(movement.slice(2, 4));
  assert.ok(paths.some(path => {
    const { file, rank } = arrowGeometry(path);
    const tokens = path.getAttribute("d").split(" ");
    const head = tokens.lastIndexOf("M");
    const tipX = Number(tokens[head + 4]);
    const tipY = Number(tokens[head + 5]);
    return Math.hypot(file - fromX, rank - fromY) < 0.001 &&
      Math.hypot(tipX - toX, tipY - toY) < 0.5;
  }), `painted opponent arrow ${movement} on ${board.dataset.orientation} board: ${paths.map(path => path.getAttribute("d")).join("; ")}`);
}

function mistakeTouches(window) {
  const board = window.document.querySelector('[aria-label="Mistake note"] cg-board');
  const hold = { identifier: 0, clientX: 25, clientY: 25 };
  const pen = { identifier: 1, clientX: 225, clientY: 325 };
  const end = { ...pen, clientY: 225 };
  function fire(type, changed, ...touches) {
    const event = new window.Event("touch" + type, { bubbles: true, cancelable: true });
    Object.assign(event, { touches, changedTouches: [changed], targetTouches: touches });
    board.dispatchEvent(event);
  }
  return { board, hold, pen, end, fire };
}

export function annotateMistake(window) {
  const { board, hold, pen, end, fire } = mistakeTouches(window);
  fire("start", hold, hold);
  fire("start", pen, hold, pen);
  fire("move", end, end, hold);
  fire("end", end, hold);
  fire("start", pen, pen, hold);
  fire("end", pen, hold);
  fire("end", hold);
  return board.closest(".tempo-board").dataset.orientation === "black"
    ? [["d7", "d5"], ["d7", null]] : [["e2", "e4"], ["e2", null]];
}

export async function exerciseMarkingLimit(window, act) {
  const { hold, fire } = mistakeTouches(window);
  const tap = n => act(async () => {
    const point = { identifier: 1, clientX: (n % 8 + .5) * 50, clientY: (Math.floor(n / 8) + .5) * 50 };
    fire("start", point, hold, point);
    fire("end", point, hold);
  });
  // Keep the initial circle and arrow, filling 30 other squares in one hold.
  fire("start", hold, hold);
  for (let n = 1; n <= 30; n++) await tap(n);
  const note = window.document.querySelector('[aria-label="Mistake note"]');
  assert.match(note.textContent, /32 markings/);
  await tap(31);
  assert.match(note.textContent, /32 markings/);
  await tap(1);
  assert.doesNotMatch(note.textContent, /32 markings/, "a rejected mark preserves the modifier for removal");
  for (let n = 2; n <= 30; n++) await tap(n);
  fire("end", hold);
}
