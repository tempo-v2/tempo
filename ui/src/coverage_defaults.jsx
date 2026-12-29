import React, { useEffect, useRef, useState } from "react";
import { Chess, DEFAULT_POSITION } from "chess.js";
import { commandAttempt, readView, visibleRead } from "./api.js";
import { repertoireKey, useRepertoirePages } from "./repertoire_pages.js";
import { useVariantChoices } from "./opening_variants.jsx";

const endpoint = "settings/coverage-defaults";
const sameLine = (a, b) => a.color === b.color && a.moves.join(" ") === b.moves.join(" ");
const standard = route => !route.fen || route.fen === DEFAULT_POSITION;

function notation(moves) {
  const game = new Chess();
  return moves.map((move, i) => (i % 2 ? "" : (1 + i / 2) + ".") + game.move(move).san).join(" ");
}

function parseLine(text) {
  const game = new Chess();
  const tokens = text.replace(/\d+\.(?:\.\.)?/g, " ").trim().split(/\s+/);
  if (!tokens[0] || tokens.length > 32) throw new Error("Enter between 1 and 32 half-moves.");
  return tokens.map(token => {
    try { return game.move(token).lan; }
    catch { throw new Error("Check the move “" + token + "”. Enter one legal line from the starting position."); }
  });
}

export function suggestedDestination(row, owners, rules) {
  const match = owners.find(item => item.id === row.destination);
  if (match) return { id: match.id, reason: "Existing repertoire match" };
  let best;
  if (standard(row.route)) {
    for (const rule of rules) {
      if (rule.color !== row.color || rule.moves.length <= (best?.moves.length ?? 0) ||
          !rule.moves.every((move, i) => row.route.moves[i] === move)) continue;
      if (owners.some(item => item.id === (rule.variant ?? rule.target) &&
          !!item.variant === !!rule.variant && (!rule.variant || item.base === rule.target))) best = rule;
    }
  }
  if (best) return { id: best.variant ?? best.target, reason: "Default for " + notation(best.moves) };
  return owners.length === 1 ? { id: owners[0].id, reason: "Only available repertoire" } : { id: "", reason: "" };
}

function validate(value, dataset) {
  if (!value?.dataset || (dataset && value.dataset !== dataset) || !Number.isSafeInteger(value.revision) ||
      !Array.isArray(value.rules) || value.rules.length > 32) throw new Error("Coverage defaults unavailable.");
  for (const rule of value.rules) {
    if (!Array.isArray(rule.moves) || !rule.moves.length || rule.moves.length > 32 ||
        !["white", "black"].includes(rule.color) || !rule.target) throw new Error("Invalid coverage default.");
    notation(rule.moves);
  }
  return value;
}

export function useCoverageDefaults(dataset) {
  const [saved, setSaved] = useState(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [attempt, setAttempt] = useState(0);
  const writing = useRef(false);
  const writeEpoch = useRef(0);
  useEffect(() => visibleRead(async signal => {
    if (writing.current) return;
    const epoch = writeEpoch.current;
    const superseded = () => signal.aborted || epoch !== writeEpoch.current;
    try {
      const scope = dataset ?? (await readView("context", signal)).dataset;
      if (!scope) throw new Error("Coverage defaults require a current dataset.");
      if (superseded()) return;
      const value = validate(await readView(endpoint, signal), scope);
      if (superseded()) return;
      setSaved(old => old?.dataset === value.dataset && old.revision > value.revision ? old : value);
      setError("");
    } catch (failure) {
      if (!superseded()) {
        setSaved(null);
        setError(failure.message);
      }
    }
  }, undefined, { refreshOnReturn: true }), [dataset, attempt]);

  async function save(index, rule) {
    if (!saved || writing.current) return false;
    writing.current = true;
    writeEpoch.current++;
    setBusy(true);
    setError("");
    try {
      const result = validate(await commandAttempt(endpoint, {
        dataset: saved.dataset, revision: saved.revision, index, rule,
      }), saved.dataset);
      if (result.revision !== saved.revision + 1) throw new Error("Reload to confirm this change.");
      setSaved(result);
      return true;
    } catch (failure) {
      setError(failure.message);
      return false;
    } finally {
      writing.current = false;
      setBusy(false);
    }
  }
  return { saved, error, busy, save, reload: () => setAttempt(n => n + 1) };
}

function Problem({ defaults }) {
  return defaults.error && <span role="alert">{defaults.error} <button type="button"
    disabled={defaults.busy} onClick={defaults.reload}>Reload defaults</button></span>;
}

export function DefaultShortcut({ defaults, row, target, disabled }) {
  const [length, setLength] = useState(0);
  const [notice, setNotice] = useState("");
  if (!defaults.saved) return <Problem defaults={defaults} />;
  if (!target || !standard(row.route) || !row.route.moves.length) return null;
  const moves = row.route.moves.slice(0, 32);
  const rule = { moves: moves.slice(0, length), color: row.color,
    target: target.variant ? target.base : target.id, variant: target.variant ? target.id : null };
  const index = defaults.saved.rules.findIndex(item => sameLine(item, rule));
  const locked = disabled || defaults.busy;
  return <div className="coverage-default-shortcut">
    {!length ? <button type="button" disabled={locked} onClick={() => {
      setNotice(""); setLength(moves.length);
    }}>Make default for this line</button> : <>
      <label>After <select value={length} disabled={locked} onChange={event => setLength(Number(event.target.value))}>
        {moves.map((_, i) => <option key={i} value={i + 1}>{notation(moves.slice(0, i + 1))}</option>)}
      </select></label>
      <button type="button" disabled={locked} onClick={async () => {
        if (await defaults.save(index < 0 ? null : index, rule)) {
          setLength(0);
          setNotice("Saved default for " + notation(rule.moves));
        }
      }}>{index < 0 ? "Save default" : "Replace default"} · {target.name}</button>
      <button type="button" disabled={locked} onClick={() => setLength(0)}>Cancel</button>
    </>}
    {notice && <small role="status">{notice}</small>}
    <Problem defaults={defaults} />
  </div>;
}

export function CoverageDefaults() {
  const [show, setShow] = useState(false);
  return <section aria-labelledby="coverage-defaults"><h2 id="coverage-defaults">Coverage defaults</h2>
    <p>Priority gaps use a unique repertoire match first. Otherwise the longest matching opening line wins. You can always change the destination before saving.</p>
    <button type="button" aria-expanded={show} onClick={() => setShow(!show)}>{show ? "Hide defaults" : "Manage defaults"}</button>
    {show && <DefaultsPanel />}
  </section>;
}

function DefaultsPanel() {
  // Retire the editor before a returning tab can display a different dataset.
  const [visible, setVisible] = useState(!document.hidden);
  useEffect(() => {
    function update() { setVisible(!document.hidden); }
    document.addEventListener("visibilitychange", update);
    return () => document.removeEventListener("visibilitychange", update);
  }, []);
  return visible && <VisibleDefaults />;
}

function VisibleDefaults() {
  const defaults = useCoverageDefaults();
  return <><Problem defaults={defaults} />
    {defaults.saved && <Editor key={defaults.saved.dataset + "/" + defaults.saved.revision} defaults={defaults} />}
  </>;
}

function destinationLabel(rule, books, selected, variants) {
  const target = books.rows.find(b => b.id === rule.target && b.color === rule.color);
  let label = target?.example_line || rule.target;
  if (!target) {
    if (books.busy) label += " (loading repertoires)";
    else if (books.error) label += " (retry loading repertoires)";
    else if (books.more) label += " (choose More repertoires)";
    else if (books.loaded) label = "Repertoire unavailable · " + rule.target;
  }
  if (!rule.variant) return label;
  const name = target && target === selected && variants.rows.find(v => v.id === rule.variant)?.name;
  return label + " · " + (name || "Variant") + " (" + rule.variant + ")";
}

function Editor({ defaults }) {
  const { saved, busy } = defaults;
  const [index, setIndex] = useState(null);
  const [line, setLine] = useState("");
  const [key, setKey] = useState("");
  const [variant, setVariant] = useState("");
  const [error, setError] = useState("");
  const books = useRepertoirePages(0, true, undefined, saved.dataset);
  const book = books.rows.find(item => repertoireKey(item) === key);
  const variants = useVariantChoices(book, saved.dataset);
  function edit(i) {
    const rule = saved.rules[i];
    setIndex(i);
    setLine(rule ? notation(rule.moves) : "");
    setKey(rule ? repertoireKey({ id: rule.target, color: rule.color }) : "");
    setVariant(rule?.variant ?? "");
    setError("");
  }
  function submit(event) {
    event.preventDefault();
    setError("");
    try {
      const rule = { color: book.color, target: book.id, variant: variant || null, moves: parseLine(line) };
      if (saved.rules.some((r, i) => i !== index && sameLine(r, rule))) throw new Error("Edit the existing default for this line.");
      void defaults.save(index, rule);
    } catch (failure) { setError(failure.message); }
  }
  return <div className="coverage-defaults">
    {saved.rules.map((rule, i) => {
      return <div className="coverage-default-row" key={i}>
        <span>{rule.color === "white" ? "White" : "Black"} · {notation(rule.moves)} → {destinationLabel(rule, books, book, variants)}</span>
        <button type="button" disabled={busy} onClick={() => edit(i)}>Edit</button>
        <button type="button" disabled={busy} onClick={() => defaults.save(i, null)}>Remove</button>
      </div>;
    })}
    <form onSubmit={submit}>
      <label>Opening moves<input value={line} disabled={busy} placeholder="1.e4 or 1.e4 c5 2.Nf3 d6 3.d4"
        maxLength={512} onInput={event => setLine(event.target.value)} /></label>
      <label>Default repertoire<select value={book ? key : ""} disabled={busy}
        onChange={event => { setKey(event.target.value); setVariant(""); }}>
        <option value="" disabled>Choose repertoire</option>
        {books.rows.map(b => <option key={repertoireKey(b)} value={repertoireKey(b)}>{b.example_line} · {b.color}</option>)}
      </select></label>
      {books.more && <button type="button" disabled={books.busy} onClick={() => books.load(true)}>More repertoires</button>}
      {books.error && <p role="alert">{books.error.message} <button type="button" onClick={() => books.load(books.error.append)}>Retry</button></p>}
      {book && (!!variant || variants.rows.length > 0) && <label>Variant<select value={variant} disabled={busy}
        onChange={event => setVariant(event.target.value)}>
        <option value="">Base repertoire</option>
        {variant && !variants.rows.some(v => v.id === variant) && <option value={variant} disabled>
          {variants.confirmed && !variants.error ? "Variant unavailable" : "Variant"} · {variant}
        </option>}
        {variants.rows.map(v => <option key={v.id} value={v.id}>{v.name}</option>)}
      </select></label>}
      {variants.error && <p role="alert">{variants.error} <button type="button" onClick={variants.refresh}>Retry variants</button></p>}
      {error && <p role="alert">{error}</p>}
      <div><button type="submit" disabled={busy || !book || !line.trim()}>{index === null ? "Add default" : "Save changes"}</button>
        {index !== null && <button type="button" disabled={busy} onClick={() => edit(null)}>Cancel</button>}</div>
    </form>
  </div>;
}
