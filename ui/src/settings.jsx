import React, { useEffect, useState, useSyncExternalStore } from "react";
import { api, readView, visibleRead } from "./api.js";
import { pieceGlideRange } from "./piece_glide.js";
import { openingPause } from "./opening_playback.js";
import { useNotifications } from "./notifications.jsx";

const labels = { chesscom: "Chess.com", lichess: "Lichess" };

export function Settings({ sounds, pieceGlide, openingPlayback, openExplorer, onBackToOpenings }) {
  const soundEnabled = useSyncExternalStore(sounds.subscribe, sounds.getEnabled);
  return <section className="settings-page"><h1>Settings</h1>
    {onBackToOpenings && <button type="button" onClick={onBackToOpenings}>Back to opening analysis</button>}
    <label className="settings-toggle">
      <input type="checkbox" checked={soundEnabled} onChange={(event) => sounds.setEnabled(event.target.checked)} />
      Board sounds
    </label>
    <TimingSetting label="Piece glide duration" description="Applies in this browser."
      range={pieceGlideRange} value={pieceGlide.duration} save={pieceGlide.save} />
    <ExplorerSettings focus={openExplorer} />
    <InstallationSettings openingPlayback={openingPlayback} />
  </section>;
}

function ExplorerSettings({ focus }) {
  const [status, setStatus] = useState(null);
  const [token, setToken] = useState("");
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState("");
  const [error, setError] = useState("");
  const [attempt, setAttempt] = useState(0);
  useEffect(() => visibleRead(async signal => {
    try {
      const value = await readView("settings/lichess-explorer", signal);
      if (signal.aborted) return;
      if (typeof value?.profile !== "string" || !value.profile) {
        throw new Error("Lichess connection status is unavailable.");
      }
      setStatus(value);
    } catch (problem) {
      if (!signal.aborted) setError(problem.message);
    }
  }), [attempt]);
  async function save(change) {
    if (!status || busy) return;
    setBusy(true);
    setError("");
    setMessage("");
    try {
      const value = await api("settings/lichess-explorer", { profile: status.profile, change },
        undefined, { requireJson: true });
      setStatus(value);
      if (change.kind === "save") setToken(draft => draft === change.token ? "" : draft);
      setMessage(value.configured ? "Lichess token saved." : "Lichess token removed.");
    } catch (failure) {
      if (failure.code === "explorer_profile_changed") setStatus(null);
      setError(failure.message);
    }
    finally { setBusy(false); }
  }
  return <section aria-labelledby="lichess-explorer-settings">
    <h2 id="lichess-explorer-settings">Lichess Explorer</h2>
    <p>{status?.configured ? "An API token is saved." : "Add a personal API token to see rated Lichess games in Openings."}</p>
    <ol>
      <li><a href="https://lichess.org/account/oauth/token/create" target="_blank" rel="noreferrer">Create a Lichess API token</a> after signing in. Leave permissions unchecked.</li>
      <li>Copy the token into the field below and save it.</li>
    </ol>
    <form onSubmit={event => { event.preventDefault(); void save({ kind: "save", token }); }}>
      <label>Lichess API token<input type="password" autoComplete="off" spellCheck={false}
        autoFocus={focus} maxLength={256} value={token} onInput={event => setToken(event.target.value)} /></label>
      <div className="controls">
        <button type="submit" disabled={!status || busy || !token.trim()}>{status?.configured ? "Replace token" : "Save token"}</button>
        {status?.configured && <button type="button" disabled={busy}
          onClick={() => save({ kind: "remove" })}>Remove token</button>}
      </div>
    </form>
    {message && <p role="status">{message}</p>}
    {error && <p role="alert">{error}{" "}{!status && <button type="button"
      onClick={() => { setError(""); setAttempt(n => n + 1); }}>Retry connection status</button>}</p>}
  </section>;
}

function InstallationSettings({ openingPlayback }) {
  const { notify } = useNotifications();
  const [names, setNames] = useState({ chesscom: "", lichess: "" });
  const [error, setError] = useState("");
  const [ready, setReady] = useState(false);
  const [readAttempt, retryRead] = useState(0);
  useEffect(() => visibleRead(async (signal) => {
    try {
      const values = await readView("settings", signal);
      if (signal.aborted) return;
      setNames((n) => ({ ...n, ...values }));
      setReady(true);
      setReadError("");
    } catch (failure) {
      if (!signal.aborted) setReadError(failure.message);
    }
  }), [readAttempt]);
  const [readError, setReadError] = useState("");
  return <>
    <TimingSetting label="Opening move pause" description="Wait before each automatic opening move in Study and Drill."
      range={openingPause} value={openingPlayback.delay} save={openingPlayback.save}
      saving={openingPlayback.saving} readError={openingPlayback.readError} reload={openingPlayback.reload} />
    <DailyQueueSettings />
    <BookMissSettings />
    <section aria-labelledby="game-account-settings">
      <h2 id="game-account-settings">Game accounts</h2>
      <form onSubmit={async (e) => {
        e.preventDefault();
        setError("");
        try { await api("settings", names); notify("Saved."); }
        catch (error) { setError(error.message); }
      }}>
        {["chesscom", "lichess"].map((provider) => <label key={provider}>{labels[provider]} username
          <input value={names[provider]} onChange={(e) => setNames({ ...names, [provider]: e.target.value })} autoComplete="off" />
        </label>)}
        <button className="primary" disabled={!ready}>Save settings</button>
      </form>
      {readError && <p className="error" role="alert">{readError}{" "}
        <button onClick={() => retryRead((n) => n + 1)}>Retry usernames</button></p>}
      {error && <p className="error" role="alert">{error}</p>}
      <GameSyncSettings />
    </section>
  </>;
}

function TimingSetting({ label, description, range, value, save, saving = false, readError, reload }) {
  const { notify } = useNotifications();
  const id = React.useId();
  const [draft, setDraft] = useState(null);
  const [error, setError] = useState("");
  const selected = draft ?? value;
  const canSave = value !== null && !saving && (selected !== value || Boolean(error));

  async function submit(event) {
    event.preventDefault();
    if (!canSave) return;
    setError("");
    try {
      await save(selected);
      setDraft(null);
      notify("Saved.");
    } catch (failure) {
      setError(failure.message);
    }
  }

  return <section>
    <form onSubmit={submit}>
      <label htmlFor={id}>{label}</label>
      <small id={id + "-description"}>{description}</small>
      <div className="timing-range">
        <input id={id} type="range" {...range} value={selected ?? range.min}
          aria-describedby={id + "-description"}
          aria-valuetext={selected === null ? "Loading" : selected + " milliseconds"}
          disabled={value === null || saving} onChange={(event) => {
            setDraft(event.target.valueAsNumber);
            setError("");
          }} />
        <output htmlFor={id}>{selected === null ? "Loading…" : selected + " ms"}</output>
      </div>
      <button className="primary" disabled={!canSave}>Save {label.toLowerCase()}</button>
    </form>
    {readError && <p className="error" role="alert">{readError}{" "}
      <button onClick={reload}>Reload {label.toLowerCase()}</button></p>}
    {error && <p className="error" role="alert">{error}</p>}
  </section>;
}

function GameSyncSettings() {
  const [settings, setSettings] = useState(null);
  const [error, setError] = useState("");
  const [saving, setSaving] = useState(false);
  const [attempt, retry] = useState(0);
  useEffect(() => visibleRead(async (signal) => {
    try {
      const values = await readView("settings/game-sync", signal);
      if (!signal.aborted) {
        setSettings(values);
        setError("");
      }
    } catch (failure) {
      if (!signal.aborted) setError(failure.message);
    }
  }), [attempt]);
  return <>
    <label className="settings-toggle">
      <input type="checkbox" checked={settings?.enabled ?? false} disabled={!settings || saving}
        aria-describedby="daily-game-sync-time" onChange={async (event) => {
          const enabled = event.target.checked;
          setSaving(true);
          setError("");
          try {
            setSettings(await api("settings/game-sync", { enabled }));
          } catch (failure) {
            setError(failure.message);
          } finally {
            setSaving(false);
          }
        }} />
      Sync games daily
    </label>
    <small id="daily-game-sync-time">Starts at 11:45 p.m. local time for saved game accounts.</small>
    {error && <p className="error" role="alert">{error}{" "}
      <button onClick={() => retry((n) => n + 1)}>Reload sync setting</button></p>}
  </>;
}

function BookMissSettings() {
  const [settings, setSettings] = useState(null);
  const [attempt, retry] = useState(0);
  const [error, setError] = useState("");
  const [saving, setSaving] = useState(false);

  useEffect(() => visibleRead(async (signal) => {
    try {
      const saved = await readView("settings/book-misses", signal);
      if (!signal.aborted) {
        setSettings(saved);
        setError("");
      }
    } catch (failure) {
      if (!signal.aborted) setError(failure.message);
    }
  }), [attempt]);

  return <section aria-labelledby="book-miss-settings">
    <h2 id="book-miss-settings">Opening misses from games</h2>
    <label className="settings-toggle">
      <input type="checkbox" checked={settings?.enabled ?? false}
        disabled={!settings?.can_enable || saving} onChange={async (event) => {
          const enabled = event.target.checked;
          setSaving(true);
          setError("");
          try {
            setSettings(await api("settings/book-misses", { dataset: settings.dataset, enabled }));
          } catch (failure) {
            setError(failure.message);
            retry((n) => n + 1);
          } finally {
            setSaving(false);
          }
        }} />
      Automatic opening-miss recovery
    </label>
    {settings && !settings.can_enable && <p>Start the 30-day backfill before enabling this setting.</p>}
    {error && <p role="alert">{error} <button onClick={() => retry((n) => n + 1)}>Reload setting</button></p>}
  </section>;
}

function DailyQueueSettings() {
  const { notify } = useNotifications();
  const [settings, setSettings] = useState(null);
  const [error, setError] = useState("");
  const [saving, setSaving] = useState(false);

  const [readAttempt, retryRead] = useState(0);
  const [readError, setReadError] = useState("");
  useEffect(() => visibleRead(async (signal) => {
    try {
      const values = await readView("settings/new-openings", signal);
      if (signal.aborted) return;
      setSettings(values);
      setReadError("");
    } catch (failure) {
      if (!signal.aborted) setReadError(failure.message);
    }
  }), [readAttempt]);

  async function save(event) {
    event.preventDefault();
    setSaving(true);
    setError("");
    try {
      setSettings(await api("settings/new-openings", settings));
      notify("Daily queue settings saved.");
    } catch (error) {
      setError(error.message);
    } finally {
      setSaving(false);
    }
  }

  return <section aria-labelledby="daily-queue-settings">
    <h2 id="daily-queue-settings">Daily queue</h2>
    {settings && <form onSubmit={save}>
      <label>New openings per day
        <input type="number" min="0" max="20" step="1" required value={settings.opening_limit} disabled={saving}
          onChange={(event) => setSettings({ ...settings, opening_limit: event.target.value === "" ? "" : event.target.valueAsNumber })} />
      </label>
      <label>New tactics per day
        <input type="number" min="0" max="20" step="1" required value={settings.tactic_limit} disabled={saving}
          onChange={(event) => setSettings({ ...settings, tactic_limit: event.target.value === "" ? "" : event.target.valueAsNumber })} />
      </label>
      <label className="settings-toggle">
        <input type="checkbox" checked={settings.paused} disabled={saving}
          onChange={(event) => setSettings({ ...settings, paused: event.target.checked })} />
        Pause adding new openings to the queue
      </label>
      <label>New opening order
        <select value={settings.ordering} disabled={saving}
          onChange={(event) => setSettings({ ...settings, ordering: event.target.value })}>
          <option value="maia">Maia · likelihood of seeing the opening in a game</option>
          <option value="standard">Standard · Tempo’s built-in order</option>
        </select>
      </label>
      <small>Limits and order apply to the next study day. Pausing takes effect immediately for uncommitted new openings.</small>
      <button className="primary" disabled={saving}>Save daily queue settings</button>
    </form>}
    {readError && <p className="error" role="alert">{readError}{" "}
      <button onClick={() => retryRead((n) => n + 1)}>Retry daily queue settings</button></p>}
    {error && <p className="error" role="alert">{error}</p>}
  </section>;
}
