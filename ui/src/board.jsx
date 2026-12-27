import { arrowBrush } from "./arrow_presentation.js";
import { BoardGlyphs } from "./move_glyphs.jsx";
import React, { useContext, useEffect, useEffectEvent, useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Board } from "@tempo-v2/core-components";
import { createPortal } from "react-dom";
import { Chess } from "chess.js";
import { PieceGlideContext } from "./piece_glide.js";
import { moveCue } from "./sounds.js";
import { useBoardShortcuts } from "./board_shortcuts.js";
import { ThreatNumbers, useThreatOverlay } from "./threat_overlay.jsx";

const promotions = {
  q: { role: "queen", label: "Queen" },
  r: { role: "rook", label: "Rook" },
  b: { role: "bishop", label: "Bishop" },
  n: { role: "knight", label: "Knight" },
};

export function play(game, move) {
  return game.move({ from: move.slice(0, 2), to: move.slice(2, 4), promotion: move[4] });
}

export function moveSquares(move) {
  return move ? [move.slice(0, 2), move.slice(2, 4)] : undefined;
}

export function position(route, ply = route.moves.length) {
  const game = new Chess(route.fen || undefined);
  for (const move of route.moves.slice(0, ply)) play(game, move);
  return game;
}

// The board owns staging and settlement. Features provide accepted position
// facts and decide what their own commands may do when the board is ready.
function boardSteps(playback, endFen) {
  if (typeof playback?.before !== "string" ||
      !Array.isArray(playback.moves) || playback.moves.length > 2) return null;
  try {
    const game = new Chess(playback.before);
    const before = game.fen();
    const steps = playback.moves.map(uci => {
      if (typeof uci !== "string" || !/^[a-h][1-8][a-h][1-8][qrbn]?$/.test(uci)) throw new Error("Invalid move");
      return boardStep(game, uci);
    });
    return game.fen() === endFen ? { before, steps } : null;
  } catch {
    return null;
  }
}

function boardStep(game, uci) {
  const move = play(game, uci);
  return { fen: game.fen(), lastMove: [move.from, move.to], move };
}

function presentBoard(view, previous) {
  if (!view?.fen) return { view, fen: null, steps: [], glide: null, previewed: false };
  const fen = new Chess(view.fen).fen();
  const playback = boardSteps(view.playback, fen);
  const lastMove = view.lastMove ?? playback?.steps.at(-1)?.lastMove;
  const sameBoard = previous?.fen && previous.view.identity === view.identity;
  const contiguous = sameBoard && view.revision === previous.view.revision + 1;
  if (!sameBoard || view.playback?.reset && contiguous) {
    const arrival = view.playback?.reset ? playback : null;
    return {
      view, fen: arrival?.before ?? fen, steps: arrival?.steps ?? [],
      key: JSON.stringify([view.identity, view.revision]),
      lastMove: arrival?.steps.length ? null : lastMove, glide: null, previewed: false,
    };
  }
  let steps = [];
  if (contiguous && playback && !view.playback.reset) {
    if (playback.before === previous.fen) steps = playback.steps;
    else if (playback.steps[0]?.fen === previous.fen) steps = playback.steps.slice(1);
  }
  if (!steps.length && previous.fen !== fen) {
    // Drill can adopt a newer position without inventing moves when the
    // response lacks valid playback. A confirmed wrong move restores locally.
    if (!view.restore && view.instant) {
      return { view, fen, key: JSON.stringify([view.identity, view.revision]),
        lastMove, steps, glide: null, previewed: false };
    }
    steps.push({ fen, lastMove: lastMove ?? null });
  }
  return { ...previous, view, steps, previewed: false };
}

function sameBoardView(a, b) {
  return a?.identity === b?.identity && a?.revision === b?.revision &&
    a?.version === b?.version && a?.fen === b?.fen;
}

export function useBoardPlayback(view, { pauseMs, overlay, blocked, canStage = true, onStep }) {
  const [cursor, setCursor] = useState(() => presentBoard(view));
  const [visible, setVisible] = useState(() => !document.hidden);
  const pieceGlideMs = useContext(PieceGlideContext);
  const held = !visible || overlay;
  const { glide } = cursor;
  const animating = glide !== null;
  const moving = animating || cursor.steps.length > 0;
  const glideDeadline = useRef(null);
  const notify = useEffectEvent(step => onStep?.(step));

  useEffect(() => {
    const update = () => setVisible(!document.hidden);
    document.addEventListener("visibilitychange", update);
    return () => document.removeEventListener("visibilitychange", update);
  }, []);

  useLayoutEffect(() => {
    if (!glide) {
      glideDeadline.current = null;
      return;
    }
    // Core applies the position in its child layout effect. A receipt can
    // replace the cursor while keeping that same displayed move and glide.
    if (glideDeadline.current?.glide !== glide) {
      glideDeadline.current = { glide, at: performance.now() + glide.duration };
    }
    if (held) return;
    let frame;
    const settle = () => {
      frame = requestAnimationFrame(() => {
        if (!document.hidden) setCursor(current => current.glide === glide ? { ...current, glide: null } : current);
      });
    };
    const remaining = glideDeadline.current.at - performance.now();
    let timer;
    if (remaining > 0) timer = setTimeout(settle, remaining);
    else settle();
    return () => { cancelAnimationFrame(frame); clearTimeout(timer); };
  }, [glide, held]);

  useLayoutEffect(() => {
    if (held || animating || !canStage || blocked || !cursor.steps.length) return;
    const timer = setTimeout(() => {
      if (document.hidden) return;
      const [step, ...steps] = cursor.steps;
      notify(step);
      setCursor(current => current === cursor
        ? { ...current, ...step, steps, glide: { duration: pieceGlideMs } } : current);
    }, pauseMs);
    return () => clearTimeout(timer);
  }, [animating, blocked, canStage, cursor, held, pauseMs, pieceGlideMs]);

  // React rerenders before committing children. The reply's final FEN never
  // reaches Core ahead of the staged position.
  if (!sameBoardView(cursor.view, view) || cursor.previewed && cursor.view.source !== view?.source) {
    setCursor(presentBoard(view, cursor));
  }

  function preview(uci) {
    if (held || blocked || moving || cursor.previewed || document.hidden || !cursor.fen) return false;
    const step = boardStep(new Chess(cursor.fen), uci);
    onStep?.(step);
    setCursor({ ...cursor, ...step, glide: { duration: pieceGlideMs }, previewed: true });
    return true;
  }

  return {
    held, moving, animating, queued: cursor.steps.length > 0, preview, previewed: cursor.previewed, fen: cursor.fen,
    boardProps: cursor.fen && {
      key: cursor.key, identity: cursor.view.identity, game: new Chess(cursor.fen),
      lastMove: cursor.lastMove, animationDurationMs: glide?.duration ?? pieceGlideMs,
    },
  };
}

export function ChessBoard({ game, legal = [], orientation, learnerColor, identity, onMove, onRejectedMove, lastMove, shapes,
  drawnShapes, onDrawingChange, locked = false, retainMoveOnLock = false, animationDurationMs, badges, threatNumbers,
  feedbackOverlay, annotationOverlay, boardKey, flipIdentity = identity, onFlip, onToggleThreat, timeline, shortcutScope, shortcutsBlocked = false, maxBoardSize = 570 }) {
  const pieceGlideMs = useContext(PieceGlideContext);
  const [promotion, setPromotion] = useState(null);
  const [flippedBoard, setFlippedBoard] = useState(null);
  const internalScope = useId();
  const shell = useRef(null);
  const ref = useRef(null);
  const firstPromotion = useRef(null);
  const fen = game.fen();
  const destinations = useMemo(() => {
    const result = new Map();
    for (const move of legal) {
      const from = move.slice(0, 2);
      const to = move.slice(2, 4);
      if (!result.has(from)) result.set(from, []);
      if (!result.get(from).includes(to)) result.get(from).push(to);
    }
    return result;
  }, [legal]);
  const key = JSON.stringify([identity, boardKey, fen]);
  const choices = !locked && onMove && promotion?.key === key ? promotion.choices : null;
  const defaultPromotion = choices?.find(move => move[4] === "q") ?? choices?.[0];
  const promotionSpaceTarget = useRef(null);
  if (promotion && !choices) setPromotion(null);
  if (flippedBoard !== null && flippedBoard.identity !== flipIdentity) setFlippedBoard(null);
  const flipped = flippedBoard !== null && flippedBoard.identity === flipIdentity;
  const displayOrientation = flipped ? (orientation === "white" ? "black" : "white") : orientation;
  useBoardShortcuts(shortcutScope ?? internalScope, shell, {
    timeline,
    flip: onFlip ?? (() => setFlippedBoard(value => value ? null : { identity: flipIdentity })),
    threat: onToggleThreat,
    blocked: shortcutsBlocked || Boolean(choices) || retainMoveOnLock,
  });
  useLayoutEffect(() => {
    promotionSpaceTarget.current = null;
    if (choices) firstPromotion.current?.focus();
  }, [choices]);
  const turn = game.turn() === "w" ? "white" : "black";
  // An actual previous move belongs to the opponent when it is now the
  // learner's turn. Presentation orientation never changes that identity.
  const opponentArrow = lastMove && turn === learnerColor && {
    orig: lastMove[0], dest: lastMove[1], brush: arrowBrush.opponent,
  };
  const visibleShapes = opponentArrow && !shapes?.some(shape =>
    shape.orig === opponentArrow.orig && shape.dest === opponentArrow.dest && shape.brush === arrowBrush.opponent)
    ? [opponentArrow, ...(shapes ?? [])] : shapes;
  function cancelPromotion() {
    setPromotion(null);
    ref.current?.clearInput();
    ref.current?.focus();
  }
  const promotionControls = choices && <div className="promotion" role="group" aria-label="Piece to promote to"
    onKeyDown={event => {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        cancelPromotion();
        return;
      }
      if (event.key !== "Enter" && event.key !== " ") return;
      // The board can open these controls and move focus during keydown.
      if (event.repeat) event.preventDefault();
      else if (event.key === " ") promotionSpaceTarget.current = event.target;
    }}
    onKeyUp={event => {
      if (event.key !== " ") return;
      if (promotionSpaceTarget.current !== event.target) event.preventDefault();
      promotionSpaceTarget.current = null;
    }}>
    <div className="promotion-pieces">
      {choices.map((move) => {
        const piece = promotions[move[4]];
        return <button key={move} type="button" aria-label={piece.label}
          ref={move === defaultPromotion ? firstPromotion : undefined} onClick={() => {
            ref.current?.previewPromotion(move.slice(2, 4), piece.role);
            setPromotion(null);
            onMove(move);
          }}><span className="promotion-icon" data-piece={`${turn}-${piece.role}`} aria-hidden="true" /></button>;
      })}
    </div>
    <button type="button" onClick={cancelPromotion}>Cancel</button>
  </div>;
  return <div className="board-shell" ref={shell} data-board-shortcuts={shortcutScope ?? internalScope}
    data-board-playable={onMove && !locked && !choices ? "" : undefined}>
    <Board key={boardKey} ref={ref} className="board-display" animationDurationMs={animationDurationMs ?? pieceGlideMs}
      ariaDescribedBy={internalScope} positionIdentity={key} positionRevision={0} fen={fen}
      surfaceOverlay={annotationOverlay || badges?.glyphs.length || threatNumbers?.length ? <>
        {annotationOverlay?.(displayOrientation)}
        {badges?.glyphs.length > 0 && <BoardGlyphs {...badges} orientation={displayOrientation} />}
        {threatNumbers?.length > 0 && <ThreatNumbers numbers={threatNumbers} orientation={displayOrientation} />}
      </> : undefined}
      orientation={displayOrientation} turn={turn} check={game.isCheck() ? turn : false} lastMove={lastMove} shapes={visibleShapes}
      drawnShapes={drawnShapes} lockedDrawingBrush={onDrawingChange ? arrowBrush.annotation : undefined}
      drawingEnabled={drawnShapes ? Boolean(onDrawingChange) : undefined}
      drawingWhileLocked={Boolean(onDrawingChange)}
      onDrawingChange={onDrawingChange ? event => {
        if (event.positionIdentity === key && onDrawingChange(event.shapes) === false)
          ref.current?.clearInput();
      } : undefined}
      mode="legal" readOnly={!onMove} locked={locked || Boolean(choices)}
      retainMoveOnLock={Boolean(choices) || retainMoveOnLock} coordinates="inset" maxSize={maxBoardSize}
      destinations={destinations}
      onRejectedMove={onRejectedMove}
      onMove={onMove ? ({ from, to, positionIdentity }) => {
        if (positionIdentity !== key || locked || choices) return;
        const matching = legal.filter(move => move.startsWith(from + to));
        if (matching.length === 1) onMove(matching[0]);
        if (matching.length > 1) setPromotion({ key, choices: matching });
      } : undefined} />
    <span id={internalScope} hidden>F flips the board. {timeline?.end > 0 &&
      "Left and Right step through moves. Shift plus Left or Right, Home, or End jumps to the first or last position."}
      {onToggleThreat && " X shows or hides the opposing threat."}</span>
    {feedbackOverlay}
    {promotionControls}
  </div>;
}

export function AnalysisBoard({ children, className, shortcutScope, threatScope, threatActive = true, ...board }) {
  const internalScope = useId();
  const scope = shortcutScope ?? internalScope;
  const threat = useThreatOverlay({
    fen: board.game.fen(), turn: board.game.turn(), scope: threatScope ?? board.identity,
    active: threatActive, shortcutScope: scope,
  });
  const shapes = threat.shapes.length ? [...(board.shapes ?? []), ...threat.shapes] : board.shapes;
  const content = <>
    <ChessBoard {...board} shapes={shapes} threatNumbers={threat.numbers} shortcutScope={scope} onToggleThreat={threat.toggle} />
    {threat.control}
    {children}
  </>;
  return className ? <div className={className}>{content}</div> : content;
}

export function MoveSteps({ ply, end, seek, shortcutScope }) {
  return <div className="controls" role="group" aria-label="Move navigation" data-board-shortcuts={shortcutScope}>
    <button type="button" disabled={ply === 0} onClick={() => seek(0)} aria-label="First position"
      title="First position (Shift+← or Home)" aria-keyshortcuts="Shift+ArrowLeft Home">⏮</button>
    <button type="button" disabled={ply === 0} onClick={() => seek(ply - 1)} aria-label="Previous move"
      title="Previous move (←)" aria-keyshortcuts="ArrowLeft">◀</button>
    <button type="button" disabled={ply === end} onClick={() => seek(ply + 1)} aria-label="Next move"
      title="Next move (→)" aria-keyshortcuts="ArrowRight">▶</button>
    <button type="button" disabled={ply === end} onClick={() => seek(end)} aria-label="Last position"
      title="Last position (Shift+→ or End)" aria-keyshortcuts="Shift+ArrowRight End">⏭</button>
  </div>;
}

export function Replay({ route, color, ply, onPly, sounds, controlsTarget, renderPositionControls, children, threatScope }) {
  const shortcutScope = useId();
  const forward = useRef(null);
  useLayoutEffect(() => sounds.cancel, [sounds]);
  useLayoutEffect(() => {
    const requested = forward.current;
    forward.current = null;
    // List and feedback controls can replace the displayed ply directly.
    if (requested?.route === route && requested.color === color && requested.ply === ply) {
      sounds.play(requested.cue);
    } else {
      sounds.cancel();
    }
  }, [sounds, route, color, ply]);
  const timeline = useMemo(() => position(route).history({ verbose: true }), [route]);
  const last = timeline[Math.min(ply, timeline.length) - 1];
  const game = new Chess(last?.after || route.fen || undefined);
  function seek(next) {
    if (next > ply) {
      const move = timeline[next - 1];
      const board = new Chess(move.after);
      const player = color === "white" ? "w" : "b";
      forward.current = { route, color, ply: next,
        cue: moveCue(move, board, move.color === player ? "move-self" : "move-opponent") };
    } else {
      forward.current = null;
    }
    onPly(next);
  }
  const controls = <>
    <MoveSteps ply={ply} end={timeline.length} seek={seek} shortcutScope={shortcutScope} />
    <span>Position {ply} of {route.moves.length}</span>
    <div className="moves" aria-label="Game moves" data-board-shortcuts={shortcutScope}>
      {timeline.map(({ san }, index) => <button className={index + 1 === ply ? "selected" : ""} key={index}
        onClick={() => seek(index + 1)}>{san}</button>)}
    </div>
    {children}
    {renderPositionControls?.(game)}
  </>;
  return <AnalysisBoard game={game} orientation={color} learnerColor={color} identity="replay" threatScope={threatScope}
    flipIdentity={route} shortcutScope={shortcutScope} lastMove={last && [last.from, last.to]}
    timeline={{ seek, ply, end: timeline.length }}>
    {controlsTarget ? createPortal(controls, controlsTarget) : controls}
  </AnalysisBoard>;
}
