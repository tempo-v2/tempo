import { api } from "./api.js";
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
      const { target, name, pgn } = command.action;
      const input = replacement ? { dataset: command.dataset, request: command.request, target, name, pgn } : command;
      receipt = await api(replacement ? "tactics/replace" : "study/card-action", input, undefined, { requireJson: true });
    } catch (error) {
      if (cardActionRejected(error, command.action.kind)) await acknowledgeCardAction(command).catch(() => {});
      throw error;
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
