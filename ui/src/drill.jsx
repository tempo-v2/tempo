import React, { useCallback, useEffect, useRef, useState } from "react";
import { api } from "./api.js";
import { ChessBoard, useBoardPlayback } from "./board.jsx";
import { ExerciseFeedback, moveShapes } from "./exercise_feedback.jsx";
import { ExerciseLayout, useDesktopBoard } from "./exercise_layout.jsx";
import { repertoireKey, useRepertoirePages } from "./repertoire_pages.js";
import { openingPause } from "./opening_playback.js";

export function Drill({ overlayOpen, playbackDelayMs }) {
  const [choice, choose] = useState(null);
  return choice ? <Session repertoire={choice} stop={() => choose(null)} overlayOpen={overlayOpen} playbackDelayMs={playbackDelayMs} />
    : <Picker start={choose} />;
}

function Picker({ start }) {
  const { rows, loaded, more, busy, error, load } = useRepertoirePages();
  return <section><h1>Drill</h1><p>Choose a repertoire to practise its introduced lines.</p>
    {rows.map(row => <button key={repertoireKey(row)} onClick={() => start(row)}>
      {row.example_line} ({row.color})</button>)}
    {loaded && !rows.length && <p>No saved repertoires.</p>}
    {error && <p role="alert">{error.message}</p>}
    {(more || error) && <button disabled={busy} onClick={() => load(error?.append ?? true)}>
      {error ? "Retry" : "Load more repertoires"}</button>}
  </section>;
}

function cursor(view) {
  return { session_id: view.session_id, incarnation: view.incarnation, revision: view.revision };
}

function drillPlayback(view, operation, body, issued) {
  const playback = view?.playback;
  if (!playback || view.session_id !== body.session_id || typeof playback.before !== "string" ||
      !Array.isArray(playback.moves) || playback.moves.at(-1) !== view.last_move) return null;
  if (operation !== "start" && (view.incarnation !== body.incarnation ||
      view.revision !== body.revision + 1)) return null;
  if (playback.reset === true) {
    return playback.moves.length <= 1 &&
      (["start", "continue", "restart"].includes(operation) || view.status === "reset") ? playback : null;
  }
  return playback.reset === false && operation === "move" && playback.before === issued?.fen &&
    playback.moves[0] === body.uci && playback.moves.length <= 2 ? playback : null;
}

function Session({ repertoire, stop, overlayOpen, playbackDelayMs }) {
  const desktop = useDesktopBoard();
  const [promotionTarget, setPromotionTarget] = useState(null);
  const [response, show] = useState(null);
  const view = response?.view;
  const [busy, setBusy] = useState(true);
  const [failure, fail] = useState(null);
  const active = useRef(null);
  const latest = useRef(null);
  const mounted = useRef(true);
  const [sessionId, setSessionId] = useState(() => crypto.randomUUID().replaceAll("-", ""));
  const send = useCallback(async (operation, body) => {
    if (active.current) return;
    const issued = latest.current;
    const delivery = api("drill/" + operation, body, AbortSignal.timeout(2000), { requireJson: true });
    active.current = delivery;
    setBusy(true);
    fail(null);
    try {
      const result = await delivery;
      latest.current = result;
      if (mounted.current) show({ view: result, playback: drillPlayback(result, operation, body, issued) });
    } catch (e) {
      if (mounted.current) fail({ message: e.message, operation, body, code: e.code });
    } finally {
      if (active.current === delivery) { active.current = null; if (mounted.current) setBusy(false); }
    }
  }, []);
  const start = useCallback(() => send("start", { session_id: sessionId, repertoire_id: repertoire.id, color: repertoire.color }), [send, repertoire, sessionId]);
  useEffect(() => {
    mounted.current = true;
    latest.current = null;
    show(null);
    start();
    return () => {
      mounted.current = false;
      const previous = latest.current;
      // An accepted move or start may still be in flight. Stop its returned
      // incarnation/revision even when the board has already unmounted.
      const finalView = active.current ?? Promise.resolve(previous);
      void finalView.catch(() => previous).then(view => {
        if (!view || view.session_id !== sessionId) return;
        return api("drill/stop", cursor(view), AbortSignal.timeout(2000));
      }).catch(() => {});
    };
  }, [start, sessionId]);
  const command = useCallback((op, extra) => send(op, {
    ...cursor(view), ...extra,
  }), [view, send]);
  const playing = view && !["complete", "empty", "preparing"].includes(view.status);
  const motion = useBoardPlayback(view && {
    source: view, identity: `drill/${view.session_id}/${view.incarnation}`, revision: view.revision,
    fen: view.fen, playback: response.playback, restore: view.status === "wrong", instant: true,
    lastMove: view.last_move && [view.last_move.slice(0, 2), view.last_move.slice(2, 4)],
  }, { pauseMs: playbackDelayMs ?? openingPause.min, overlay: overlayOpen, blocked: busy || !!failure });
  const locked = busy || !!failure || motion.held || motion.moving || motion.previewed || !playing;
  useEffect(() => {
    if (!["complete", "preparing"].includes(view?.status) || busy || failure || motion.held || motion.moving) return;
    const preparing = view.status === "preparing";
    const timer = setTimeout(() => {
      if (!document.hidden) command(preparing ? "continue" : "restart");
    }, preparing ? 0 : 1100);
    return () => clearTimeout(timer);
  }, [view, command, busy, failure, motion.held, motion.moving]);
  let board;
  if (motion.boardProps) {
    const { key, ...boardProps } = motion.boardProps;
    board = <ChessBoard key={key} {...boardProps} orientation={view.color} legal={view.legal_moves}
      promotionTarget={desktop ? promotionTarget : null}
      shapes={motion.moving || motion.previewed ? undefined : moveShapes(view.revealed_uci)} locked={locked}
      onMove={locked ? undefined : uci => {
        if (!active.current && motion.preview(uci)) command("move", { uci });
      }} />;
  }
  function retry() {
    if (failure.code === "drill_session_expired") {
      latest.current = null;
      setSessionId(crypto.randomUUID().replaceAll("-", ""));
    } else {
      send(failure.operation, failure.body);
    }
  }
  return <ExerciseLayout label="Repertoire drill" board={board}>
    {desktop && <div ref={setPromotionTarget} />}
    <h1>Drill</h1><p>{repertoire.example_line} ({repertoire.color})</p>
    {failure && <div role="alert">{failure.message} <button onClick={retry}>Retry</button></div>}
    {motion.moving || motion.previewed && !failure ? <p role="status">Playing the line</p>
      : view?.revealed_uci && !motion.previewed ? <ExerciseFeedback fen={view.fen} answers={[view.revealed_uci]} guide rating="Shown move" />
      : <p role="status">{{ preparing: "Finding introduced lines…", complete: "Line complete", empty: "Introduce an opening move in Study to start drilling this repertoire.",
        wrong: "Try again.", reset: "Repertoire changed. Starting again.", playing: "Your move." }[view?.status] ?? "Starting drill…"}</p>}
    <div className="controls">
      {playing && <button disabled={locked || !!view.revealed_uci} onClick={() => command("reveal")}>Show move</button>}
      {view && <button disabled={busy || !!failure || motion.held || motion.moving} onClick={() => command("restart")}>Restart line</button>}
      <button onClick={stop}>Stop</button>
    </div>
  </ExerciseLayout>;
}
