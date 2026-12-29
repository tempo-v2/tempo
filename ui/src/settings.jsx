import { CoverageDefaults } from "./coverage_defaults.jsx";
import React, { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { commandAttempt, readViewWithRetry, visibleRead } from "./api.js";
import { pieceGlideRange } from "./piece_glide.js";
import { openingPause } from "./opening_playback.js";
import { useNotifications } from "./notifications.jsx";
import { QueueRebuild } from "./queue_rebuild.jsx";
import { arrowLimitMax, saveArrowLimit, useArrowLimit } from "./arrow_limit.js";

import { saveShuffle, useShuffle } from "./practice_look.js";

function ShuffleSetting() {
  const enabled = useShuffle();
  const [error, setError] = useState("");
  return <>
    <label className="settings-toggle">
      <input type="checkbox" checked={enabled} onChange={event => {
        try { saveShuffle(event.target.checked); setError(""); }
        catch { setError("This browser couldn’t save the shuffle preference."); }
      }} />
      Shuffle boards and pieces
    </label>
    <p>Each new puzzle or opening exercise pairs one of 12 boards with one of 10 piece sets. Boards include wood grain and marble.</p>
    {error && <p role="alert">{error}</p>}
  </>;
}

const labels = { chesscom: "Chess.com", lichess: "Lichess" };

export function Settings({ appearance, sounds, pieceGlide, openingPlayback, openExplorer, onBackToOpenings }) {
  const soundEnabled = useSyncExternalStore(sounds.subscribe, sounds.getEnabled);
  return <section className="settings-page"><h1>Settings</h1>
    {onBackToOpenings && <button type="button" onClick={onBackToOpenings}>Back to opening analysis</button>}
    <h2>Board and playback</h2><p>Dark mode, arrows and sounds change immediately in this browser. Save each timing change separately.</p>
    <AppearanceSetting appearance={appearance} />
    <ShuffleSetting />
    <ArrowLimitSetting />
    <label className="settings-toggle">
      <input type="checkbox" checked={soundEnabled} onChange={(event) => sounds.setEnabled(event.target.checked)} />
      Board sounds
    </label>
    <TimingSetting label="Piece glide duration" description="Applies in this browser."
      range={pieceGlideRange} value={pieceGlide.duration} save={pieceGlide.save} />
    <TimingSetting label="Opening move pause" description="Wait before each automatic opening move in Study and Drill."
      range={openingPause} value={openingPlayback.delay} save={openingPlayback.save}
      saving={openingPlayback.saving} readError={openingPlayback.readError} reload={openingPlayback.reload} />
    <CoverageDefaults />
    <InstallationSettings />
    <ExplorerSettings focus={openExplorer} />
  </section>;
}

function ArrowLimitSetting() {
  const limit = useArrowLimit();
  const [error, setError] = useState("");
  return <div>
    <label>Maximum analysis move arrows{" "}
      <select value={limit} onChange={event => {
        try { saveArrowLimit(Number(event.target.value)); setError(""); }
        catch (failure) { setError(failure.message); }
      }}>
        {Array.from({ length: arrowLimitMax }, (_, index) => index + 1).map(value =>
          <option key={value} value={value}>{value}</option>)}
      </select>
    </label>
    <small>Applies in this browser. The highest-ranked moves are shown.</small>
    {error && <p className="error" role="alert">{error}</p>}
  </div>;
}

function AppearanceSetting({ appearance }) {
  const theme = useSyncExternalStore(appearance.subscribe, appearance.get);
  const [error, setError] = useState("");
  const errorId = React.useId();
  return <>
    <label className="settings-toggle">
      <input type="checkbox" checked={theme === "dark"} aria-describedby={error ? errorId : undefined}
        onChange={event => {
          try {
            appearance.save(event.target.checked ? "dark" : "light");
            setError("");
          } catch (failure) {
            setError(failure.message);
          }
        }} />
      Dark mode
    </label>
    {error && <p id={errorId} className="error" role="alert">{error}</p>}
  </>;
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
      const value = await readViewWithRetry("settings/lichess-explorer", signal);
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
      const value = await commandAttempt("settings/lichess-explorer", { profile: status.profile, change });
      if (!value || value.profile !== status.profile || typeof value.configured !== "boolean") {
        throw new Error("The connection save outcome is unknown. Reload the status.");
      }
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

function InstallationSettings() {
  const { notify } = useNotifications();
  const [names, setNames] = useState({ chesscom: "", lichess: "" });
  const dirtyNames = useRef(new Set());
  const namesVersion = useRef(0);
  const [error, setError] = useState("");
  const [ready, setReady] = useState(false);
  const [savingNames, setSavingNames] = useState(false);
  const [readAttempt, retryRead] = useState(0);
  useEffect(() => visibleRead(async (signal) => {
    const version = namesVersion.current;
    try {
      const values = await readViewWithRetry("settings", signal);
      if (signal.aborted) return;
      setNames((n) => {
        if (version !== namesVersion.current) return n;
        return Object.fromEntries(["chesscom", "lichess"].map(key => [key, dirtyNames.current.has(key) ? n[key] : (values[key] ?? "")]));
      });
      setReady(true);
      setReadError("");
    } catch (failure) {
      if (!signal.aborted) setReadError(failure.message);
    }
  }), [readAttempt]);
  const [readError, setReadError] = useState("");
  return <>
    <LearningSettings />
    <DailyQueueSettings />
    <BookMissSettings />
    <section aria-labelledby="game-account-settings">
      <h2 id="game-account-settings">Game accounts</h2>
      <form onSubmit={async (e) => {
        e.preventDefault();
        setError("");
        setSavingNames(true);
        try {
          const changes = Object.fromEntries([...dirtyNames.current].map(key => [key, names[key]]));
          const saved = await commandAttempt("settings", changes);
          if (!saved || typeof saved !== "object" || ["chesscom", "lichess"].some(key => key in saved && typeof saved[key] !== "string")) {
            throw new Error("The save outcome is unknown. Reload the usernames.");
          }
          namesVersion.current++;
          dirtyNames.current.clear();
          setNames({ chesscom: saved.chesscom ?? "", lichess: saved.lichess ?? "" });
          notify("Saved.");
        }
        catch (error) { setError(error.message); }
        finally { setSavingNames(false); }
      }}>
        {["chesscom", "lichess"].map((provider) => <label key={provider}>{labels[provider]} username
          <input value={names[provider]} disabled={savingNames} onInput={(e) => { dirtyNames.current.add(provider); setNames({ ...names, [provider]: e.target.value }); }} autoComplete="off" />
        </label>)}
        <button className="primary" disabled={!ready || savingNames}>Save game accounts</button>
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
      const values = await readViewWithRetry("settings/game-sync", signal);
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
            const saved = await commandAttempt("settings/game-sync", { enabled });
            if (typeof saved?.enabled !== "boolean") throw new Error("The save outcome is unknown. Reload the setting.");
            setSettings(saved);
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
      const saved = await readViewWithRetry("settings/book-misses", signal);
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
            const saved = await commandAttempt("settings/book-misses", { dataset: settings.dataset, enabled });
            if (saved?.dataset !== settings.dataset || typeof saved.enabled !== "boolean" || typeof saved.can_enable !== "boolean") {
              throw new Error("The save outcome is unknown. Reload the setting.");
            }
            setSettings(saved);
          } catch (failure) {
            setError(failure.message);
            retry((n) => n + 1);
          } finally {
            setSaving(false);
          }
        }} />
      Automatic opening-miss recovery
    </label>
    {settings && !settings.can_enable && <p>Start the 30-day backfill before enabling this setting. It checks recent games for opening moves you missed.</p>}
    {error && <p role="alert">{error} <button onClick={() => retry((n) => n + 1)}>Reload setting</button></p>}
  </section>;
}

function parseDailyTarget(value) {
  if (value === "" || /[^0-9]/.test(value)) return null;
  const target = Number(value);
  return Number.isSafeInteger(target) ? target : null;
}

function LearningSettings() {
  const { notify } = useNotifications();
  const [settings, setSettings] = useState(null);
  const [draft, setDraft] = useState("");
  const [error, setError] = useState("");
  const [saving, setSaving] = useState(false);
  const [attempt, reload] = useState(0);
  const dirty = useRef(false);
  const version = useRef(0);
  useEffect(() => visibleRead(async signal => {
    const observed = version.current;
    try {
      const value = await readViewWithRetry("settings/learning", signal);
      if (signal.aborted) return;
      if (!value?.dataset || !Number.isSafeInteger(value.revision) || !Number.isInteger(value.retention_percent)) {
        throw new Error("Invalid retention setting response.");
      }
      if (dirty.current || observed !== version.current) return;
      setSettings(value);
      setDraft(String(value.retention_percent));
      setError("");
    } catch (failure) {
      if (!signal.aborted) setError(failure.message);
    }
  }), [attempt]);
  async function save(event) {
    event.preventDefault();
    const percent = Number(draft);
    if (!Number.isInteger(percent) || percent < 70 || percent > 99) {
      setError("Enter a whole percentage from 70 to 99.");
      return;
    }
    version.current++;
    setSaving(true);
    setError("");
    try {
      const saved = await commandAttempt("settings/learning", {...settings, retention_percent: percent});
      if (saved?.dataset !== settings.dataset || saved.retention_percent !== percent || !Number.isSafeInteger(saved.revision)) {
        throw new Error("Save outcome unknown. Reload the setting before saving again.");
      }
      version.current++;
      dirty.current = false;
      setSettings(saved);
      setDraft(String(saved.retention_percent));
      notify("Retention saved; existing reviews rescheduled.");
    } catch (failure) { setError(failure.message); }
    finally { setSaving(false); }
  }
  return <section aria-labelledby="learning-settings">
    <h2 id="learning-settings">Review scheduling</h2>
    {settings && <form onSubmit={save}>
      <label>Target retention (%)
        <input type="number" min="70" max="99" step="1" required value={draft} disabled={saving}
          onInput={event => { dirty.current = true; setDraft(event.target.value); }} />
      </label>
      <small>Applies to openings and tactics. Saving recalculates existing review dates without resetting progress.</small>
      <button className="primary" disabled={saving || Number(draft) === settings.retention_percent}>Save retention</button>
    </form>}
    {error && <p role="alert">{error} <button onClick={() => { dirty.current = false; version.current++; setDraft(""); reload(n => n + 1); }}>Reload setting</button></p>}
  </section>;
}

function DailyQueueSettings() {
  const { notify } = useNotifications();
  const [settings, setSettings] = useState(null);
  const [error, setError] = useState("");
  const [saving, setSaving] = useState(false);
  const [conflict, setConflict] = useState(null);
  const accepted = useRef(null);
  const dirty = useRef(false);
  const version = useRef(0);
  const edit = (values) => { dirty.current = true; setSettings(values); };

  const [readAttempt, retryRead] = useState(0);
  const [readError, setReadError] = useState("");
  useEffect(() => visibleRead(async (signal) => {
    const observed = version.current;
    try {
      const values = await readViewWithRetry("settings/new-openings", signal);
      if (signal.aborted) return;
      if (!dirty.current && observed === version.current) {
        accepted.current = values;
        setSettings(values);
      }
      setReadError("");
    } catch (failure) {
      if (!signal.aborted) setReadError(failure.message);
    }
  }), [readAttempt]);

  async function save(event) {
    event.preventDefault();
    const openingLimit = parseDailyTarget(settings.opening_limit);
    const tacticLimit = parseDailyTarget(settings.tactic_limit);
    if (openingLimit === null || tacticLimit === null) {
      setError("Enter a non-negative whole number for each daily target.");
      return;
    }
    setSaving(true);
    setError("");
    try {
      const saved = await commandAttempt("settings/new-openings", {
        ...settings, opening_limit: openingLimit, tactic_limit: tacticLimit,
      });
      if (!saved || saved.dataset !== settings.dataset || !Number.isSafeInteger(saved.revision)) {
        throw new Error("The save outcome is unknown. Retry or reload the current settings.");
      }
      version.current++;
      dirty.current = false;
      setConflict(null);
      accepted.current = saved;
      setSettings(saved);
      notify("Daily queue settings saved.");
    } catch (error) {
      if (error.code === "daily_queue_settings_conflict") {
        accepted.current = error.current;
        setConflict(error.current);
      }
      setError(error.message);
    } finally {
      setSaving(false);
    }
  }

  return <section aria-labelledby="daily-queue-settings">
    <h2 id="daily-queue-settings">Daily queue</h2>
    {settings && <form onSubmit={save}>
      <div className="daily-queue-targets">
        {[
          ["opening_limit", "paused", "openings"],
          ["tactic_limit", "tactics_paused", "tactics"],
        ].map(([limit, pause, kind]) => (
          <div className="daily-queue-target" key={limit}>
            <label className={settings[pause] ? "daily-queue-target-paused" : undefined}>
              New {kind} per day
              <input type="number" min="0" step="1" required value={settings[limit]} disabled={saving || settings[pause]}
                onInput={(event) => edit({ ...settings, [limit]: event.target.value })} />
            </label>
            <label className="settings-toggle daily-queue-pause">
              <input type="checkbox" role="switch" checked={Boolean(settings[pause])} disabled={saving}
                onChange={(event) => {
                  const paused = event.target.checked;
                  const value = settings[limit];
                  edit({ ...settings, [pause]: paused,
                    [limit]: paused && parseDailyTarget(value) === null ? accepted.current[limit] : value });
                }} />
              Pause new {kind}
            </label>
          </div>
        ))}
      </div>
      <label>New opening order
        <select value={settings.ordering} disabled={saving}
          onChange={(event) => edit({ ...settings, ordering: event.target.value })}>
          <option value="maia">Personalized · recent games first, Maia for ties and unseen positions</option>
          <option value="standard">Standard · Tempo’s built-in order</option>
        </select>
      </label>
      <small>Personalized counts positions you reached on your turn, even if you played a different move. Games carry half as much weight every 14 days. Daily targets and opening order apply to the next study day. When saved, pausing stops daily introductions of that type immediately while reviews continue.</small>
      <button className="primary" disabled={saving}>Save daily queue settings</button>
    </form>}
    <QueueRebuild />
    {readError && <p className="error" role="alert">{readError}{" "}
      <button onClick={() => retryRead((n) => n + 1)}>Retry daily queue settings</button></p>}
    {error && <p className="error" role="alert">{error}</p>}
    {conflict && <div><p>Current settings: openings {conflict.opening_limit}, tactics {conflict.tactic_limit},
      openings {conflict.paused ? "paused" : "active"}, tactics {conflict.tactics_paused ? "paused" : "active"},
      order {conflict.ordering === "maia" ? "Personalized" : "Standard"}.</p>
      {conflict.dataset === settings?.dataset && <button type="button" onClick={() => {
        setSettings(draft => ({ ...draft, revision: conflict.revision })); setConflict(null); setError("");
      }}>Keep my draft and review before saving</button>}
      {conflict.dataset !== settings?.dataset && <button type="button" onClick={() => {
        setSettings(draft => ({ ...draft, dataset: conflict.dataset, revision: conflict.revision }));
        setConflict(null); setError("");
      }}>Review my draft for the current dataset</button>}</div>}
  </section>;
}
