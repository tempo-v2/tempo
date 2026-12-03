import { api } from "./api.js";
import { acknowledgeCardAction, saveCardAction } from "./answer-journal.js";

const deliveries = new Map();
const accepted = new Map();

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

export function deliverCardAction(command) {
  if (deliveries.has(command.request)) return deliveries.get(command.request);
  const delivery = (async () => {
    await saveCardAction(command);
    let receipt = accepted.get(command.request);
    if (!receipt) {
      try {
        const replacement = command.action.kind === "replace_tactic";
        const { target, name, pgn } = command.action;
        const input = replacement ? { dataset: command.dataset, request: command.request, target, name, pgn } : command;
        receipt = await api(replacement ? "tactics/replace" : "study/card-action", input, undefined, { requireJson: true });
        accepted.set(command.request, receipt);
      } catch (error) {
        if ([400, 404, 409, 422].includes(error.status)) await acknowledgeCardAction(command);
        throw error;
      }
    }
    await acknowledgeCardAction(command);
    accepted.delete(command.request);
    return receipt;
  })();
  deliveries.set(command.request, delivery);
  void delivery.finally(() => deliveries.delete(command.request)).catch(() => {});
  return delivery;
}
