import { retryView } from "./api.js";
import { readSource } from "./view_lifetime.js";

const PAGE_SIZE = 50;
const POLL_MS = 5000;

export const emptyArchive = { rows: [], more: false, busy: false, error: null };

async function readArchive({ after, basis, signal }) {
  const query = new URLSearchParams();
  if (after) query.set("after", after);
  else if (basis) query.set("known_basis", basis);
  const path = query.size ? "/api/games?" + query : "/api/games";
  return readSource("games/archive", signal, 1000, active => readPage(path, active, basis, after));
}

async function readPage(path, signal, basis, after) {
  const response = await fetch(path, { cache: "no-store", signal });
  signal.throwIfAborted();
  if (!response.ok) {
    const body = await response.json().catch(() => null);
    throw Object.assign(new Error(body?.error ?? `Could not load games (${response.status}).`), {
      status: response.status, code: body?.code,
    });
  }
  const nextBasis = response.headers.get("x-tempo-archive-basis");
  if (response.status === 204 && !after && basis && nextBasis === basis) return null;
  const rows = await response.json();
  if (!nextBasis || !Array.isArray(rows) || rows.length > PAGE_SIZE ||
      rows.some(row => typeof row?.id !== "string" || !row.id)) {
    throw new Error("The game archive reply was incomplete.");
  }
  return { basis: nextBasis, rows };
}

export function observeGameArchive(publish) {
  let active = true;
  let timer;
  let request;
  let basis;
  let model = emptyArchive;

  function update(patch) {
    model = { ...model, ...patch };
    publish(model);
  }

  async function load(append = false, poll = false) {
    if (!active || document.hidden || request || (append && !model.more)) return;
    clearTimeout(timer);
    const after = append ? model.rows.at(-1).id : undefined;
    const controller = new AbortController();
    request = controller;
    let refresh = false;
    update({ busy: true });
    try {
      const signal = controller.signal;
      const page = await retryView(() => readArchive({ after, basis, signal }), signal);
      if (controller.signal.aborted) return;
      if (!page) {
        if (!model.error?.append) update({ error: null });
      } else if (append && page.basis !== basis) {
        // A page from another archive state cannot extend the displayed order.
        refresh = true;
      } else {
        basis = page.basis;
        update({
          rows: append ? [...model.rows, ...page.rows] : page.rows,
          more: page.rows.length === PAGE_SIZE,
          error: null,
        });
      }
    } catch (error) {
      if (!controller.signal.aborted && (!poll || !basis)) {
        update({ error: { message: error.message, append } });
      }
    } finally {
      request = null;
      if (active) {
        update({ busy: false });
        if (!document.hidden) {
          if (refresh || controller.signal.aborted) void load();
          else timer = setTimeout(() => { void load(false, true); }, POLL_MS);
        }
      }
    }
  }

  function visibilityChanged() {
    if (document.hidden) {
      clearTimeout(timer);
      request?.abort();
    } else {
      void load(false, true);
    }
  }
  document.addEventListener("visibilitychange", visibilityChanged);
  void load();
  return {
    load,
    close() {
      active = false;
      clearTimeout(timer);
      request?.abort();
      document.removeEventListener("visibilitychange", visibilityChanged);
    },
  };
}
