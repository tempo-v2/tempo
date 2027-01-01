import { discardBody, fetchResponse } from "./view_lifetime.js";

const preferenceKey = "tempo-v2-board-sounds";
const cueNames = ["move-self", "move-opponent", "capture", "check", "castle", "promote", "illegal"];
const maxCueDelayMs = 100;
const maxVoices = 2;

export function moveCue(move, board, ordinary = "move-self") {
  if (board.isCheck()) return "check";
  if (move.isPromotion()) return "promote";
  if (move.isKingsideCastle() || move.isQueensideCastle()) return "castle";
  if (move.isCapture() || move.isEnPassant()) return "capture";
  return ordinary;
}

function savedPreference() {
  try { return localStorage.getItem(preferenceKey) !== "false"; }
  catch { return undefined; }
}

export function createBoardSounds() {
  let enabled = savedPreference() ?? true;
  const listeners = new Set();
  let context;
  let resuming;
  let generation = 0;
  const playing = new Set();
  const clips = new Map();

  function preload() {
    if (!enabled) return;
    for (const cue of cueNames) {
      if (clips.has(cue)) continue;
      const recording = fetchResponse(`/assets/${cue}.mp3`, {
        signal: AbortSignal.timeout(5000),
      }).then(async response => {
        if (!response.ok) {
          await discardBody(response);
          throw new Error("Audio is unavailable");
        }
        return response.arrayBuffer();
      });
      clips.set(cue, { recording });
      void recording.catch(() => clips.delete(cue));
    }
  }

  function unlock() {
    if (!enabled) return;
    try {
      context ??= new AudioContext();
      if (context.state !== "running") resuming = context.resume().catch(() => {});
      preload();
      for (const [cue, clip] of clips) {
        if (clip.decoding) continue;
        clip.decoding = clip.recording.then((bytes) => context.decodeAudioData(bytes)).then((buffer) => {
          clip.buffer = buffer;
          return buffer;
        });
        void clip.decoding.catch(() => {
          if (clips.get(cue) === clip) clips.delete(cue);
        });
      }
    } catch { /* Sound is optional. */ }
  }

  function stop(player) {
    playing.delete(player);
    try { player.stop(); } catch { /* Sound must never block a transition. */ }
  }

  function cancel() {
    generation++;
    for (const player of playing) stop(player);
  }

  function start(buffer) {
    try {
      // An immediate reply can share the player's attack. Never queue a clip.
      if (playing.size >= maxVoices) stop(playing.values().next().value);
      const player = context.createBufferSource();
      player.buffer = buffer;
      const volume = context.createGain();
      volume.gain.value = 0.72;
      player.connect(volume).connect(context.destination);
      player.onended = () => {
        player.disconnect();
        volume.disconnect();
        playing.delete(player);
      };
      player.start();
      playing.add(player);
    } catch { /* Sound is optional. */ }
  }

  function play(cue) {
    if (!enabled || !context) return;
    const playback = ++generation;
    const clip = clips.get(cue);
    if (clip?.buffer && context.state === "running") {
      start(clip.buffer);
      return;
    }
    if (!clip?.decoding) return;
    const began = performance.now();
    void Promise.all([clip.decoding, context.state === "running" ? undefined : resuming]).then(([decoded]) => {
      if (playback === generation && context.state === "running" &&
          performance.now() - began <= maxCueDelayMs) start(decoded);
    }).catch(() => {});
  }

  function updateEnabled(value) {
    if (value === enabled) return;
    enabled = value;
    if (!enabled) cancel();
    for (const listener of listeners) listener();
  }

  return {
    getEnabled: () => enabled,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    watchSavedPreference() {
      function refresh() {
        const saved = savedPreference();
        if (saved !== undefined) updateEnabled(saved);
      }
      function onStorage(event) {
        if (event.storageArea !== localStorage) return;
        if (event.key === preferenceKey || event.key === null) refresh();
      }
      window.addEventListener("storage", onStorage);
      refresh();
      return () => window.removeEventListener("storage", onStorage);
    },
    setEnabled(value) {
      try { localStorage.setItem(preferenceKey, String(value)); }
      catch { /* Apply the preference in this tab. */ }
      updateEnabled(value);
      if (enabled) unlock();
    },
    preload,
    unlock,
    play,
    cancel,
  };
}
