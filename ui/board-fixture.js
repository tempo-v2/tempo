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
