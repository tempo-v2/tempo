import { commandAttempt } from "./api.js";

function clearOpeningStart(journal) {
  sessionStorage.removeItem(journal);
  sessionStorage.removeItem(journal + ":position");
}

export async function settleOpeningStart(journal, saved, intent) {
  let receipt;
  try {
    receipt = await commandAttempt("study/opening-focus", intent, 3000);
  } catch (error) {
    // A dataset change cannot resolve what happened in the original dataset.
    if (error.code === "stale_dataset" || ![400, 409, 422].includes(error.status)) throw error;
    if (sessionStorage.getItem(journal) === saved) clearOpeningStart(journal);
    return { rejection: error };
  }
  if (receipt?.request !== intent.request || typeof receipt.active !== "boolean") {
    throw new Error("Could not confirm focused study.");
  }
  if (sessionStorage.getItem(journal) === saved) clearOpeningStart(journal);
  return { receipt };
}
