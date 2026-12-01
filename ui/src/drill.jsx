import React, { useCallback, useEffect, useRef, useState } from "react";
import { Chess } from "chess.js";
import { api } from "./api.js";
import { ChessBoard } from "./board.jsx";
import { ExerciseFeedback, moveShapes } from "./exercise_feedback.jsx";
import { ExerciseLayout } from "./exercise_layout.jsx";
import { repertoireKey, useRepertoirePages } from "./repertoire_pages.js";

export function Drill({ overlayOpen }) {
  const [choice, choose] = useState(null);
  return choice ? <Session repertoire={choice} stop={() => choose(null)} overlayOpen={overlayOpen} />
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

function Session({ repertoire, stop, overlayOpen }) {
  const [view, show] = useState(null);
  const [busy, setBusy] = useState(true);
  const [failure, fail] = useState(null);
  const active = useRef(null);
  const latest = useRef(null);
  const mounted = useRef(true);
  const [sessionId, setSessionId] = useState(() => crypto.randomUUID().replaceAll("-", ""));
  const send = useCallback(async (operation, body) => {
    if (active.current) return;
    const delivery = api("drill/" + operation, body, AbortSignal.timeout(2000), { requireJson: true });
    active.current = delivery;
    setBusy(true);
    fail(null);
    try {
      const result = await delivery;
      latest.current = result;
      if (mounted.current) show(result);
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
  useEffect(() => {
    if (!["complete", "preparing"].includes(view?.status) || busy || failure || overlayOpen) return;
    let timer;
    const schedule = () => {
      clearTimeout(timer);
      if (!document.hidden) {
        const preparing = view.status === "preparing";
        timer = setTimeout(() => command(preparing ? "continue" : "restart"), preparing ? 0 : 1100);
      }
    };
    schedule();
    document.addEventListener("visibilitychange", schedule);
    return () => {
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", schedule);
    };
  }, [view, command, busy, failure, overlayOpen]);
  const playing = view && !["complete", "empty", "preparing"].includes(view.status);
  const locked = busy || !!failure || overlayOpen || !playing;
  const board = view?.fen && <ChessBoard identity={view.session_id + "/" + view.revision}
    game={new Chess(view.fen)} orientation={view.color} legal={view.legal_moves ?? []}
    shapes={moveShapes(view.revealed_uci)} locked={locked}
    lastMove={view.last_move && [view.last_move.slice(0, 2), view.last_move.slice(2, 4)]}
    onMove={locked ? undefined : uci => command("move", { uci })} />;
  function retry() {
    if (failure.code === "drill_session_expired") {
      latest.current = null;
      setSessionId(crypto.randomUUID().replaceAll("-", ""));
    } else {
      send(failure.operation, failure.body);
    }
  }
  return <ExerciseLayout label="Repertoire drill" board={board}>
    <h1>Drill</h1><p>{repertoire.example_line} ({repertoire.color})</p>
    {failure && <div role="alert">{failure.message} <button onClick={retry}>Retry</button></div>}
    {view?.revealed_uci ? <ExerciseFeedback fen={view.fen} answers={[view.revealed_uci]} guide rating="Shown move" />
      : <p role="status">{{ preparing: "Finding introduced lines…", complete: "Line complete", empty: "Introduce an opening move in Study to start drilling this repertoire.",
        wrong: "Try again.", reset: "Repertoire changed. Starting again.", playing: "Your move." }[view?.status] ?? "Starting drill…"}</p>}
    <div className="controls">
      {playing && <button disabled={locked || !!view.revealed_uci} onClick={() => command("reveal")}>Show move</button>}
      {view && <button disabled={busy || !!failure} onClick={() => command("restart")}>Restart line</button>}
      <button onClick={stop}>Stop</button>
    </div>
  </ExerciseLayout>;
}
