import React, { useEffect, useLayoutEffect, useState } from "react";
import { readView, visibleRead } from "./api.js";
import { play, position } from "./board.jsx";
import { TempoDataTable } from "./tempo_data_table.jsx";

function captureChoices(game, reply) {
  const rows = reply?.moves;
  if (reply?.game !== game.id || reply?.dataset !== game.dataset ||
      !Array.isArray(rows) || rows.length > 512) {
    throw new Error("Better captures are unavailable.");
  }
  if (!rows.length) return [];

  const choices = [];
  const board = position(game.route, 0);
  let nextPly = 0;
  for (const { ply, movement } of rows) {
    if (!Number.isInteger(ply) || ply < nextPly || ply >= game.route.moves.length ||
        typeof movement !== "string" || !/^[a-h][1-8][a-h][1-8][qrbn]?$/.test(movement) ||
        movement === game.route.moves[ply]) {
      throw new Error("Better captures are unavailable.");
    }
    while (nextPly < ply) play(board, game.route.moves[nextPly++]);
    const number = board.moveNumber();
    const capture = play(board, movement);
    if (!capture.captured) throw new Error("Better captures are unavailable.");
    board.undo();
    const played = play(board, game.route.moves[nextPly++]);
    if (played.color !== game.learner_color[0]) throw new Error("Better captures are unavailable.");
    choices.push({ ply, movement, number, color: played.color, played: played.san, better: capture.san });
  }
  return choices;
}

const moveNumber = row => row.number + (row.color === "w" ? "." : "…");

export function BetterCaptures({ game, variation, onReview, onShow, onReset }) {
  const [open, setOpen] = useState(false);
  const [selected, setSelected] = useState(null);
  const [view, setView] = useState(null);
  const [retry, setRetry] = useState(0);

  useEffect(() => {
    if (!open) return;
    return visibleRead(async signal => {
      try {
        const context = await readView("context", signal);
        if (!game.dataset || context?.dataset !== game.dataset) {
          throw new Error("The game archive changed. Reopen this game to review better captures.");
        }
        const path = "games/archive/" + encodeURIComponent(game.id) + "/better-captures?";
        const reply = await readView(path + new URLSearchParams({ dataset: context.dataset }), signal);
        if (!signal.aborted) setView({ choices: captureChoices(game, reply) });
      } catch (error) {
        if (signal.aborted) return;
        onReset();
        setSelected(null);
        setView({ error: error.code === "game_dataset_changed"
          ? "The game archive changed. Reopen this game to review better captures."
          : error.message });
      }
    }, 5000);
  }, [game, onReset, open, retry]);

  const choice = view?.choices?.find(row => row.ply === selected);
  useLayoutEffect(() => {
    if (variation?.kind === "capture" && (choice?.ply !== variation.ply || choice.movement !== variation.movement)) {
      onReset();
    }
  }, [choice, onReset, variation]);
  return <details onToggle={event => {
    setOpen(event.currentTarget.open);
    if (!event.currentTarget.open) {
      onReset();
      setSelected(null);
      setView(null);
    }
  }}>
    <summary>Better captures</summary>
    {open && <section aria-label="Better captures">
      {!view && <p role="status">Loading better captures…</p>}
      {view?.error && <p role="status">{view.error}{" "}<button onClick={() => {
        setView(null);
        setRetry(count => count + 1);
      }}>Retry better captures</button></p>}
      {view?.choices?.length === 0 && <p>No better captures found in completed fork checks.</p>}
      {view?.choices?.length > 0 && <TempoDataTable label="Better captures" rows={view.choices}
        rowKey={row => row.ply} columnOrder={["move", "played", "better"]} maxRows={20} sortable
        columns={{
          move: { label: "Move", compare: (a, b) => a.ply - b.ply,
            render: row => <button type="button" aria-pressed={choice === row}
              aria-label={`Review ${moveNumber(row)} ${row.played} → ${row.better}`}
              onClick={() => { setSelected(row.ply); onReview(row.ply); }}>{moveNumber(row)}</button> },
          played: { label: "Played", compare: (a, b) => a.played.localeCompare(b.played), render: row => row.played },
          better: { label: "Better capture", compare: (a, b) => a.better.localeCompare(b.better), render: row => row.better },
        }} />}
      {choice && <div className="controls">
        <button onClick={() => onReview(choice.ply)}>Before your move</button>
        <button onClick={() => onReview(choice.ply + 1)}>Played continuation · {choice.played}</button>
        <button aria-pressed={variation?.kind === "capture"} onClick={() => onShow(choice.ply, choice.movement)}>
          Better capture · {choice.better}
        </button>
      </div>}
    </section>}
  </details>;
}
