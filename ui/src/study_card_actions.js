import { commandAttempt } from "./api.js";
import { acknowledgeCardAction, cardActionScope, pendingCardAction, saveCardAction } from "./answer-journal.js";

const deliveries = new Map();
const accepted = new Map();

async function clearAccepted(key, entry) {
  await acknowledgeCardAction(entry.command);
  if (accepted.get(key) === entry) accepted.delete(key);
}

export function activityAddress(card) {
  if (card.opening) return { kind: "opening", run: card.opening.run, revision: card.opening.revision };
  return {
    kind: "tactic", attempt: card.attempt, play: card.puzzle?.play ?? null,
    step: card.puzzle?.step ?? null, answered: Boolean(card.puzzle?.result ?? card.result),
  };
}

export function cardAction(dataset, action) {
  return { request: crypto.randomUUID(), dataset, action };
}

export function cardActionRejected(error, kind) {
  const needsAuthorization = ["replace_tactic", "remove_tactic"].includes(kind)
    && error.code === "card_answer_hidden";
  return [400, 404, 409, 413, 422].includes(error.status)
    && !needsAuthorization;
}

function calendarDay(value) {
  if (typeof value !== "string" || !/^\d{4}-\d{2}-\d{2}$/.test(value)) return NaN;
  // Compare the two calendar dates on the wire without consulting the local clock or time zone.
  const date = new Date(`${value}T00:00:00Z`);
  const time = date.getTime();
  return Number.isFinite(time) && date.toISOString().slice(0, 10) === value ? time : NaN;
}

function validTarget(target) {
  return typeof target?.card === "string" && target.card.length > 0
    && typeof target.version === "string" && target.version.length > 0;
}

function confirmsCardAction(action, receipt) {
  const kind = receipt?.kind;
  switch (action.kind) {
    case "bury":
      return kind === "buried" && calendarDay(receipt.until) - calendarDay(action.day) === 86_400_000;
    case "mark": return kind === "marked";
    case "edit":
      return kind === "editor" && ["opening", "tactic"].includes(receipt.card_kind)
        && receipt.card_kind === action.activity?.kind && validTarget(receipt.target);
    case "review":
    case "open_authoring": return kind === "review";
    case "done": return kind === "done";
    case "annotate":
      return kind === "annotated" && Number.isSafeInteger(receipt.revision) && receipt.revision >= 0
        && receipt.revision === action.revision + 1;
    case "remove_tactic": return kind === "removed";
    case "replace_tactic":
      if (kind === "renamed" && validTarget(receipt.target)) {
        return receipt.target.card === action.target.card && receipt.target.version === action.target.version;
      }
      return kind === "replaced" && validTarget(receipt.target) && receipt.target.card !== action.target.card;
    default: return false;
  }
}

export function deliverCardAction(command) {
  if (deliveries.has(command.request)) return deliveries.get(command.request);
  const delivery = (async () => {
    const key = JSON.stringify([command.dataset, cardActionScope(command)]);
    const known = accepted.get(key);
    if (known?.command.request === command.request) {
      void clearAccepted(key, known).catch(() => {});
      return known.receipt;
    }
    if (known) await clearAccepted(key, known);
    await saveCardAction(command);
    const replacement = command.action.kind === "replace_tactic";
    let receipt;
    try {
      // Keep local recovery metadata out of the server command.
      const { dataset, request, action } = command;
      const { target, name, pgn } = action;
      const input = replacement ? { dataset, request, target, name, pgn } : { dataset, request, action };
      receipt = await commandAttempt(replacement ? "tactics/replace" : "study/card-action", input);
    } catch (error) {
      if (cardActionRejected(error, command.action.kind)) await acknowledgeCardAction(command).catch(() => {});
      throw error;
    }
    if (!confirmsCardAction(command.action, receipt)) {
      throw new Error("Tempo could not confirm the card change. Retry the saved request.");
    }
    const entry = { command, receipt };
    accepted.set(key, entry);
    void clearAccepted(key, entry).catch(() => {});
    return receipt;
  })();
  deliveries.set(command.request, delivery);
  void delivery.finally(() => deliveries.delete(command.request)).catch(() => {});
  return delivery;
}

export async function authorizeCardEditor({ dataset, card, version }, { activity, authorization }) {
  const action = { kind: "open_authoring", target: { card, version }, activity, authorization };
  const saved = await pendingCardAction(dataset, "editor-disclosure");
  if (saved) {
    const receipt = await deliverCardAction(saved);
    if (JSON.stringify(saved.action) === JSON.stringify(action)) return receipt;
  }
  return deliverCardAction(cardAction(dataset, action));
}
