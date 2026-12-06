import React, { useEffect, useMemo, useRef, useState } from "react";
import { api, readView, visibleRead } from "./api.js";
import { position } from "./board.jsx";
import { TempoDataTable } from "./tempo_data_table.jsx";

const pollInterval = 2000;
const stateLabels = {
  queued: "Comparison queued.",
  running: "Comparing game…",
  failed: "Comparison failed.",
};
const unassessedLabels = {
  no_reply: "No move was prepared for you here.",
  conflict: "The repertoire has an unresolved reply at this position.",
  unusable: "The saved repertoire reply is unusable at this position.",
};
const outcomeLabels = {
  followed: "Followed repertoire",
  differed: "Different from repertoire",
};
const filters = [
  ["differed", "Mismatches"],
  ["assessed", "All assessed"],
  ["unassessed", "Unassessed"],
];
const feedbackError = "The repertoire feedback reply was incomplete.";

function basisText(status, report) {
  if (status.current) return "Compared with your current repertoire.";
  if (status.revision !== report.repertoire_revision) return "Compared with an earlier version of your repertoire.";
  return "Compared with your current repertoire using an earlier comparison version.";
}

function gamePath(game) {
  return "games/archive/" + encodeURIComponent(game.id);
}

export function GameFeedback(props) {
  const { game } = props;
  return <section className="game-feedback" aria-label="Repertoire feedback">
    <h2>Repertoire feedback</h2>
    <FeedbackForGame key={JSON.stringify([game.dataset, game.id])} {...props} />
  </section>;
}

function FeedbackForGame({ game, ply, onPly, retained, onSelect, onAddLine, onAnalyze }) {
  const initialSelection = useRef(retained?.color === game.learner_color ? retained.id : undefined);
  const [selected, setSelected] = useState(null);
  const [query, setQuery] = useState({ after: "" });
  const [choices, setChoices] = useState([]);
  const [more, setMore] = useState(false);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState(null);
  const [datasetChanged, setDatasetChanged] = useState(false);
  const scoped = typeof game.dataset === "string" && Boolean(game.dataset);

  useEffect(() => scoped && !datasetChanged ? visibleRead(async (signal) => {
    setLoading(true);
    const params = new URLSearchParams({ dataset: game.dataset, after: query.after });
    if (!query.after && initialSelection.current) params.set("selected", initialSelection.current);
    try {
      const page = await readView(gamePath(game) + "/repertoires?" + params, signal);
      if (signal.aborted) return;
      const eligible = (choice) => choice?.color === game.learner_color &&
        typeof choice.id === "string" && typeof choice.example_line === "string";
      if (page?.game !== game.id || page.learner_color !== game.learner_color ||
          !Array.isArray(page.choices) || !page.choices.every(eligible) ||
          (page.selected != null && (!eligible(page.selected) || page.selected.id !== initialSelection.current)) ||
          typeof page.more !== "boolean") {
        throw new Error(feedbackError);
      }
      setChoices(prior => query.after ? [...prior, ...page.choices] : page.choices);
      setMore(page.more);
      setError(null);
      if (!query.after) {
        const choice = page.selected ?? (!page.more && page.choices.length === 1 ? page.choices[0] : null);
        setSelected(choice);
        if (choice) onSelect(choice);
      }
    } catch (failure) {
      if (signal.aborted) return;
      if (failure.code === "stale_dataset") setDatasetChanged(true);
      else setError(failure.message);
    } finally {
      if (!signal.aborted) setLoading(false);
    }
  }) : undefined, [game, query, onSelect, scoped, datasetChanged]);

  if (!scoped || datasetChanged) return <p role="status">{datasetChanged
    ? "The Tempo profile changed. Reopen the game to see repertoire feedback."
    : "Repertoire feedback is unavailable for this game."}</p>;

  const available = selected && !choices.some(choice => choice.id === selected.id)
    ? [...choices, selected] : choices;
  return <>
    {available.length > 0 && <label>Repertoire
      <select value={selected?.id ?? ""} onChange={event => {
        const choice = available.find(entry => entry.id === event.target.value);
        setSelected(choice);
        onSelect(choice);
      }}>
        <option value="" disabled>Choose a repertoire</option>
        {available.map(entry => <option key={entry.id} value={entry.id}>{entry.example_line}</option>)}
      </select>
    </label>}
    {more && <button disabled={loading} onClick={() => setQuery({ after: choices.at(-1).id })}>More repertoires</button>}
    {error && <p className="error" role="alert">{error}{" "}
      <button onClick={() => setQuery({ ...query })}>Retry repertoires</button></p>}
    {!available.length && !error && <p>{loading ? "Loading repertoires…" : "No repertoire for this side."}</p>}
    {available.length > 0 && !selected && <p>Choose a repertoire to see where the game first departed from it.</p>}
    {selected && <React.Fragment key={selected.id}>
      <OpeningReview game={game} repertoire={selected} ply={ply} onPly={onPly} onAddLine={onAddLine}
        onAnalyze={onAnalyze} onDatasetChanged={setDatasetChanged} />
      <PositionComparison game={game} repertoire={selected.id} ply={ply} onPly={onPly}
        onDatasetChanged={setDatasetChanged} />
    </React.Fragment>}
  </>;
}

function PositionComparison(props) {
  const [open, setOpen] = useState(false);
  return <details className="game-comparison" onToggle={event => setOpen(event.currentTarget.open)}>
    <summary>Your move comparison</summary>
    {open && <FeedbackResult {...props} />}
  </details>;
}

function OpeningReview({ game, repertoire, ply, onPly, onAddLine, onAnalyze, onDatasetChanged }) {
  const [view, setView] = useState(null);
  const [error, setError] = useState(false);
  const [retry, setRetry] = useState(0);

  useEffect(() => {
    let basis;
    const path = gamePath(game) + "/opening-review/" + encodeURIComponent(repertoire.id);
    return visibleRead(async (signal) => {
      try {
        const query = new URLSearchParams({ dataset: game.dataset });
        if (basis) query.set("known_basis", basis);
        const reply = await readView(path + "?" + query, signal);
        if (signal.aborted) return;
        if (reply?.game !== game.id || reply.repertoire !== repertoire.id ||
            typeof reply.basis !== "string" || !/^[a-f0-9]{64}$/.test(reply.basis)) {
          throw new Error(feedbackError);
        }
        if (reply.outcome === "unchanged" && reply.basis === basis) {
          setError(false);
          return;
        }
        if (!["no_matching_line", "followed", "departure"].includes(reply.outcome) ||
            (reply.outcome === "departure" && (
              !Number.isInteger(reply.ply) || reply.ply < 0 || reply.ply >= game.route.moves.length ||
              !Number.isInteger(reply.move_number) || reply.move_number < 1 ||
              !["white", "black"].includes(reply.color) || typeof reply.played !== "string" ||
              !Array.isArray(reply.prepared) || !reply.prepared.length ||
              !reply.prepared.every(move => typeof move === "string")
            ))) throw new Error(feedbackError);
        basis = reply.basis;
        setView(reply);
        setError(false);
      } catch (failure) {
        if (signal.aborted) return;
        if (failure.code === "stale_dataset") onDatasetChanged(true);
        else setError(true);
      }
    }, 5000);
  }, [game, repertoire, retry, onDatasetChanged]);

  const continuation = useMemo(() => {
    if (view?.outcome !== "departure" || view.color === game.learner_color) return null;
    try {
      return position(game.route, view.ply + 1).moves().length > 0;
    } catch {
      return null;
    }
  }, [game, view]);

  if (error) return <p role="status">Opening review unavailable.{" "}
    <button onClick={() => setRetry(value => value + 1)}>Retry opening review</button></p>;
  if (!view) return <p role="status">Checking the opening…</p>;
  if (view.outcome === "no_matching_line") return <p>No saved line starts from this game's initial position.</p>;
  if (view.outcome === "followed") return <p>Played the repertoire through the saved line or end of the game.</p>;

  const learner = view.color === game.learner_color;
  const played = moveNumber(view, view.color) + " " + view.played;
  const target = learner ? view.ply : view.ply + 1;
  return <div className="opening-game-review" aria-live="polite">
    <h3>{learner ? "You missed a repertoire move" : "Opponent played an uncovered reply"}</h3>
    <p>{learner ? "You played " : "Opponent played "}<strong>{played}</strong>.
      {" "}{learner ? "Prepared" : "Covered replies"}: {view.prepared.join(", ")}.</p>
    {!learner && view.ply > 0 && <p>Your moves followed the repertoire up to this reply.</p>}
    <div className="controls">
      <button className="primary" onClick={() => onPly(target)}>
        {learner ? "Review missed move" : "Review uncovered reply"}
      </button>
      {onAnalyze && target < game.route.moves.length && <button type="button" onClick={() => onAnalyze(target)}>
        Analyze your move with Stockfish
      </button>}
      {continuation === true && <button onClick={() => onAddLine(target, repertoire, played)}>
        Add line for {view.played}
      </button>}
    </div>
    {continuation === false && <p>No legal reply from this position.</p>}
    {ply === target && <p className="game-review-position">
      {learner ? "Board before your move." : "Board after the opponent’s reply."}
    </p>}
  </div>;
}

function readReport(reply, game, repertoire, cached) {
  if (reply?.game !== game.id || reply.repertoire !== repertoire ||
      reply.learner_color !== game.learner_color || !Number.isSafeInteger(reply.revision) ||
      !["not_compared", "queued", "running", "failed", "complete"].includes(reply.state) ||
      typeof reply.current !== "boolean") throw new Error(feedbackError);
  if (reply.completed == null) {
    if (reply.current || reply.state === "complete") throw new Error(feedbackError);
    return null;
  }

  const { generation, repertoire_revision, comparator_version } = reply.completed;
  if (!Number.isSafeInteger(generation) || generation <= 0) throw new Error(feedbackError);
  if (reply.report == null && cached?.status.completed?.generation === generation) return cached.report;
  const report = reply.report;
  if (report?.game !== game.id || report.repertoire !== repertoire ||
      report.learner_color !== game.learner_color || report.repertoire_revision !== repertoire_revision ||
      report.comparator_version !== comparator_version || !Array.isArray(report.decisions)) {
    throw new Error(feedbackError);
  }
  const counts = { followed: 0, differed: 0, unassessed: 0 };
  let prior = -1;
  for (const row of report.decisions) {
    const assessed = Object.hasOwn(outcomeLabels, row?.outcome);
    if (!Number.isInteger(row?.ply) || row.ply <= prior || row.ply >= game.route.moves.length ||
        !Number.isInteger(row.move_number) || row.move_number < 1 ||
        row.played?.uci !== game.route.moves[row.ply] || typeof row.played.san !== "string" ||
        (assessed ? typeof row.expected?.san !== "string" :
          row.outcome !== "unassessed" || !Object.hasOwn(unassessedLabels, row.reason))) {
      throw new Error(feedbackError);
    }
    prior = row.ply;
    counts[row.outcome]++;
  }
  if (Object.keys(counts).some(outcome => counts[outcome] !== report[outcome])) throw new Error(feedbackError);
  return report;
}

function FeedbackResult({ game, repertoire, ply, onPly, onDatasetChanged }) {
  const path = gamePath(game) + "/feedback/" + encodeURIComponent(repertoire);
  const [view, setView] = useState(null);
  const [filter, setFilter] = useState("differed");
  const [readError, setReadError] = useState(null);
  const [commandError, setCommandError] = useState(null);
  const [sending, setSending] = useState(false);
  const controller = useRef(null);

  useEffect(() => {
    let active = true;
    let pending;
    let timer;
    let refresh = false;
    let cache;
    async function poll() {
      clearTimeout(timer);
      if (!active || document.hidden || pending) return;
      refresh = false;
      const request = new AbortController();
      pending = request;
      try {
        const generation = cache?.status.completed?.generation;
        const query = new URLSearchParams({ dataset: game.dataset });
        if (generation != null) query.set("known_result", generation);
        const reply = await readView(path + "?" + query, request.signal);
        if (!active || request.signal.aborted || refresh) return;
        cache = { status: reply, report: readReport(reply, game, repertoire, cache) };
        setView(cache);
        setReadError(null);
      } catch (failure) {
        if (!active || request.signal.aborted) return;
        if (failure.code === "stale_dataset") {
          active = false;
          onDatasetChanged(true);
        } else if (!refresh && (!cache || failure.code !== "view_unavailable")) setReadError(failure.message);
      } finally {
        pending = null;
        if (active && !document.hidden) timer = setTimeout(poll, refresh ? 0 : pollInterval);
      }
    }
    function invalidate() {
      refresh = true;
      void poll();
    }
    function visibilityChanged() {
      if (document.hidden) {
        clearTimeout(timer);
        pending?.abort();
      } else {
        invalidate();
      }
    }
    const current = { invalidate };
    controller.current = current;
    document.addEventListener("visibilitychange", visibilityChanged);
    void poll();
    return () => {
      active = false;
      controller.current = null;
      clearTimeout(timer);
      pending?.abort();
      document.removeEventListener("visibilitychange", visibilityChanged);
    };
  }, [game, path, repertoire, onDatasetChanged]);

  async function compare() {
    const expected = controller.current;
    if (!expected || !view || sending) return;
    const { revision, generation } = view.status;
    setSending(true);
    setCommandError(null);
    try {
      const reply = await api(path, { dataset: game.dataset, revision, generation },
        AbortSignal.timeout(6000), { requireJson: true });
      if (reply?.game !== game.id || reply.repertoire !== repertoire ||
          reply.learner_color !== game.learner_color) throw new Error(feedbackError);
    } catch (failure) {
      if (controller.current !== expected) return;
      if (failure.code === "stale_dataset") {
        onDatasetChanged(true);
        return;
      }
      setCommandError({ revision, generation, message: failure.message });
    }
    if (controller.current === expected) {
      setSending(false);
      expected.invalidate();
    }
  }

  const status = view?.status;
  const report = view?.report;
  const assessed = report ? report.followed + report.differed : 0;
  const first = report?.decisions.find(row => row.outcome === "differed");
  const position = report?.decisions.find(row => row.ply === ply);
  const rows = report?.decisions.filter(row => filter === "assessed"
    ? row.outcome !== "unassessed" : row.outcome === filter);
  const action = status?.state === "failed" ? "Retry comparison" :
    status?.state === "not_compared" ? "Compare game" :
    status?.state === "complete" && !status.current ? "Refresh comparison" : null;
  const error = commandError && commandError.generation === status?.generation &&
    commandError.revision === status?.revision ? commandError.message : readError;

  return <>
    {!status && !error && <p>Loading comparison…</p>}
    {status?.state === "not_compared" && <p>{status.legacy_only ?
      "Earlier mismatch findings are incomplete." : "No saved comparison."}</p>}
    {Object.hasOwn(stateLabels, status?.state) && <p role="status">{stateLabels[status.state]}</p>}
    {status?.state === "failed" && status.error && <p className="error">{status.error}</p>}
    {error && <p className="error" role="alert">{error}</p>}
    {action && <button disabled={sending} onClick={compare}>{sending ? "Requesting comparison…" : action}</button>}
    {report && <>
      <p><strong>{assessed ? `${report.followed} of ${assessed} repertoire decisions followed` :
        "No comparable repertoire decisions."}{assessed > 0 && ` — ${(100 * report.followed / assessed).toFixed(1)}%`}</strong></p>
      <p>{report.differed} {report.differed === 1 ? "mismatch" : "mismatches"}.{" "}
        {report.unassessed} unassessed {report.unassessed === 1 ? "learner move" : "learner moves"}.</p>
      <p>{basisText(status, report)}</p>
      {position && <p className="feedback-position"><strong>Your move from this position</strong>{" "}
        <DecisionLabel row={position} color={game.learner_color} /></p>}
      <div className="controls feedback-controls">
        {first && <button onClick={() => onPly(first.ply)}>First repertoire mismatch</button>}
        {filters.map(([value, label]) => <button key={value} aria-pressed={filter === value}
          onClick={() => setFilter(value)}>{label}</button>)}
      </div>
      {rows.length === 0 && filter === "differed" && assessed > 0 && <p>None of your assessed moves differed from the repertoire.</p>}
      <TempoDataTable label="Repertoire decisions" rows={rows} rowKey={row => row.ply}
        columnOrder={["move", "played", "prepared", "outcome"]} maxRows={20} sortable
        columns={{
          move: { label: "Move", compare: (a, b) => a.ply - b.ply,
            render: row => <button type="button" aria-label={`View position at ${moveNumber(row, game.learner_color)} ${row.played.san}`}
              aria-pressed={row.ply === ply} onClick={() => onPly(row.ply)}>
              {moveNumber(row, game.learner_color)}
            </button> },
          played: { label: "Played", compare: (a, b) => a.played.san.localeCompare(b.played.san), render: row => row.played.san },
          prepared: { label: "Prepared", render: row => row.expected?.san ?? "—" },
          outcome: { label: "Outcome", compare: (a, b) => a.outcome.localeCompare(b.outcome),
            render: row => row.outcome === "unassessed" ? unassessedLabels[row.reason] : outcomeLabels[row.outcome] },
        }} />
    </>}
  </>;
}

function moveNumber(row, color) {
  return row.move_number + (color === "black" ? "..." : ".");
}

function DecisionLabel({ row, color }) {
  return <span><strong>{moveNumber(row, color)}</strong>{" "}Played {row.played.san}
    {row.outcome === "unassessed" ? ` · ${unassessedLabels[row.reason]}` :
      ` · Repertoire ${row.expected.san} · ${outcomeLabels[row.outcome]}`}
  </span>;
}
