import React, { useEffect, useState } from "react";
import { Chess } from "chess.js";
import { play } from "./board.jsx";
import { AnnotationBoard } from "./marked_cards.jsx";
import { commandAttempt, readView } from "./api.js";

export function MistakeNote({ dataset, run, revision, color, browse, reply }) {
  const [saved, setSaved] = useState(null);
  const [draft, setDraft] = useState(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const step = browse ? undefined : { dataset, run, revision };
  useEffect(() => {
    const controller = new AbortController();
    readView((browse ? "openings/mistake?" : "study/mistake?") + new URLSearchParams(browse ?? step), controller.signal)
      .then(setSaved).catch(() => {
        if (!controller.signal.aborted) setError("Mistake note unavailable");
      });
    return () => controller.abort();
  }, [dataset, run, revision]);
  if (!saved) return error && <p role="status">{error}</p>;
  const { movement, fen, note } = saved;
  const san = play(new Chess(fen), movement).san;
  const shown = draft ?? note;
  const hasNote = Boolean(note.text || note.shapes.length);
  const board = <AnnotationBoard route={{ fen, moves: [movement] }} color={color}
    ply={1} onPly={() => {}} shapes={shown.shapes.map(([orig, dest]) => ({ orig, dest, ply: 1 }))}
    editing={Boolean(draft)} onDrawingChange={draft && !busy ? shapes => {
      if (shapes.length <= 32) setDraft({ ...draft, shapes: shapes.map(({ orig, dest }) => [orig, dest ?? null]) });
    } : undefined} />;
  async function save(next) {
    setBusy(true);
    setError("");
    try {
      const result = await commandAttempt("study/mistake", { step, browse, expected: saved.revision, note: next });
      setSaved({ ...saved, note: next, revision: result.revision });
      setDraft(null);
    } catch {
      setError("Couldn’t confirm save. Retry or reload to check the saved note.");
    } finally {
      setBusy(false);
    }
  }
  return <section aria-label="Mistake note">
    {hasNote && !draft && <><strong>Why {san} is wrong</strong><p style={{ whiteSpace: "pre-wrap" }}>{note.text}</p>
      {note.shapes.length > 0 && <details><summary>Show arrows</summary>{board}</details>}</>}
    {draft ? <fieldset disabled={busy}>
      <label>Why is {san} wrong?<textarea value={draft.text} onChange={event => setDraft({ ...draft, text: event.target.value })} /></label>
      {board}
      <button disabled={new TextEncoder().encode(draft.text).length > 4096} onClick={() => save(draft)}>Save</button>
      <button onClick={() => setDraft(null)}>Cancel</button>
      {hasNote && <button onClick={() => save({ text: "", shapes: [] })}>Delete</button>}
    </fieldset> : <button onClick={() => setDraft(note)}>{hasNote ? "Edit note" : "Add note for " + san}</button>}
    {browse && !draft && <Transfer saved={saved} reply={reply} onImport={setDraft} />}
    {error && <p role="alert">{error}</p>}
  </section>;
}

function Transfer({ saved, reply, onImport }) {
  const [error, setError] = useState(false);
  const { fen, movement, note } = saved;
  const game = new Chess(fen);
  play(game, reply);
  const arrows = note.shapes.filter(([,to]) => to).map(([from,to]) => "R" + from + to);
  const circles = note.shapes.filter(([,to]) => !to).map(([from]) => "R" + from);
  const text = note.text.replaceAll("%", "%25").replaceAll("{", "%7B").replaceAll("}", "%7D")
    .replaceAll("[", "%5B").replaceAll("\n", "%0A");
  game.setComment(`[%tempo_mistake ${movement}] ${text || "%00"}` +
    (arrows.length ? ` [%cal ${arrows}]` : "") + (circles.length ? ` [%csl ${circles}]` : ""));
  function importNote(value) {
    try {
      const parsed = new Chess();
      parsed.loadPgn(value);
      const move = parsed.history({ verbose: true }).at(-1);
      const comment = parsed.getComment();
      const match = comment.match(/^\[%tempo_mistake (\w+)\] (.*?)(?: \[%cal ([^\]]+)\])?(?: \[%csl ([^\]]+)\])?$/);
      if (match[1] !== movement || new Chess(move.before).fen().split(" ").slice(0,4).join(" ") !== new Chess(fen).fen().split(" ").slice(0,4).join(" ")) throw Error();
      const shapes = [];
      for (const arrow of match[3]?.split(",") ?? []) {
        if (!/^R([a-h][1-8]){2}$/.test(arrow)) throw Error();
        shapes.push([arrow.slice(1,3),arrow.slice(3)]);
      }
      for (const square of match[4]?.split(",") ?? []) {
        if (!/^R[a-h][1-8]$/.test(square)) throw Error();
        shapes.push([square.slice(1),null]);
      }
      if (shapes.length > 32) throw Error();
      onImport({ text: match[2] === "%00" ? "" : decodeURIComponent(match[2]), shapes });
      setError(false);
    } catch {
      setError(true);
    }
  }
  return <details><summary>Transfer note as PGN</summary>
    {(note.text || note.shapes.length > 0) && <a download="mistake.pgn" href={"data:application/x-chess-pgn;charset=utf-8," + encodeURIComponent(game.pgn())}>Download annotated position</a>}
    <label>Paste PGN to preview<textarea maxLength={16384} onChange={event => importNote(event.target.value)} /></label>
    {error && <p role="alert">Expected an annotated PGN for this position and move.</p>}
  </details>;
}
