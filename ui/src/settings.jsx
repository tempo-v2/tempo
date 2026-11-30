import React, { useEffect, useState, useSyncExternalStore } from "react";
import { api, readView, visibleRead } from "./api.js";
import { openingPlaybackSpeeds } from "./opening_playback.js";

const labels = { chesscom: "Chess.com", lichess: "Lichess" };

export function Settings({ sounds, openingPlayback, privateAccess }) {
  const soundEnabled = useSyncExternalStore(sounds.subscribe, sounds.getEnabled);
  return <section className="settings-page"><h1>Settings</h1>
    <label className="settings-toggle">
      <input type="checkbox" checked={soundEnabled} onChange={(event) => sounds.setEnabled(event.target.checked)} />
      Board sounds
    </label>
    {!privateAccess && <InstallationSettings openingPlayback={openingPlayback} />}
  </section>;
}

function InstallationSettings({ openingPlayback }) {
  const [names, setNames] = useState({ chesscom: "", lichess: "" });
  const [message, setMessage] = useState("");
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
    <OpeningPlaybackSettings preference={openingPlayback} />
    <DailyQueueSettings />
    <BookMissSettings />
    <section aria-labelledby="game-account-settings">
      <h2 id="game-account-settings">Game accounts</h2>
      <form onSubmit={async (e) => {
        e.preventDefault();
        setMessage(""); setError("");
        try { await api("settings", names); setMessage("Saved."); }
        catch (error) { setError(error.message); }
      }}>
        {["chesscom", "lichess"].map((provider) => <label key={provider}>{labels[provider]} username
          <input value={names[provider]} onChange={(e) => setNames({ ...names, [provider]: e.target.value })} autoComplete="off" />
        </label>)}
        <button className="primary" disabled={!ready}>Save settings</button>
      </form>
      {message && <p role="status">{message}</p>}
      {readError && <p className="error" role="alert">{readError}{" "}
        <button onClick={() => retryRead((n) => n + 1)}>Retry usernames</button></p>}
      {error && <p className="error" role="alert">{error}</p>}
      <GameSyncSettings />
    </section>
  </>;
}

function OpeningPlaybackSettings({ preference }) {
  const { speed, readError, reload, save, saving } = preference;
  const [draft, setDraft] = useState(null);
  const [message, setMessage] = useState("");
  const [error, setError] = useState("");
  const selected = draft ?? speed;

  async function submit(event) {
    event.preventDefault();
    if (selected === null || selected === speed || saving) return;
    setMessage("");
    setError("");
    try {
      await save(selected);
      setDraft(null);
      setMessage("Opening playback speed saved.");
    } catch (failure) {
      setError(failure.message);
    }
  }

  return <section>
    <form onSubmit={submit}>
      <label>Opening playback speed
        <select value={selected ?? ""} disabled={speed === null || saving} onChange={(event) => {
          setDraft(event.target.value);
          setMessage("");
          setError("");
        }}>
          {speed === null && <option value="">Loading…</option>}
          {Object.entries(openingPlaybackSpeeds).map(([value, { label }]) =>
            <option key={value} value={value}>{label}</option>)}
        </select>
      </label>
      <button className="primary" disabled={speed === null || saving || selected === speed}>Save playback speed</button>
    </form>
    {message && <p role="status">{message}</p>}
    {readError && <p className="error" role="alert">{readError}{" "}
      <button onClick={reload}>Reload playback speed</button></p>}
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
  const [settings, setSettings] = useState(null);
  const [message, setMessage] = useState("");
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
    setMessage("");
    setError("");
    try {
      setSettings(await api("settings/new-openings", settings));
      setMessage("Daily queue settings saved.");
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
          <option value="standard">Standard</option>
        </select>
      </label>
      <small>Limits and order apply to the next study day. Pausing takes effect immediately for uncommitted new openings.</small>
      <button className="primary" disabled={saving}>Save daily queue settings</button>
    </form>}
    {message && <p role="status">{message}</p>}
    {readError && <p className="error" role="alert">{readError}{" "}
      <button onClick={() => retryRead((n) => n + 1)}>Retry daily queue settings</button></p>}
    {error && <p className="error" role="alert">{error}</p>}
  </section>;
}
