const maxBytes = 64 * 1024;
const castlingUci = new Map([
  ["e1h1", "e1g1"], ["e1a1", "e1c1"], ["e8h8", "e8g8"], ["e8a8", "e8c8"],
]);

export function explorerLink(fen, color) {
  const position = fen.split(" ").map(encodeURIComponent).join("_");
  return `https://lichess.org/analysis/standard/${position}?color=${color}#explorer`;
}

export async function mastersResults(fen, legal, signal) {
  const url = new URL("https://explorer.lichess.org/masters");
  url.search = new URLSearchParams({ fen, moves: legal.size, topGames: 0 });
  const response = await fetch(url, { signal, credentials: "omit", referrerPolicy: "no-referrer", redirect: "error" });
  if (!response.ok) {
    await response.body?.cancel().catch(() => {});
    throw new Error("Masters results unavailable.");
  }
  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let bytes = 0;
  let text = "";
  try {
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      bytes += value.length;
      if (bytes > maxBytes) throw new Error("Masters response was too large.");
      text += decoder.decode(value, { stream: true });
    }
  } finally {
    if (bytes > maxBytes) await reader.cancel();
    reader.releaseLock();
  }
  const { moves } = JSON.parse(text + decoder.decode());
  if (!Array.isArray(moves) || moves.length > legal.size) throw new Error("Incomplete Masters results.");
  const results = new Map();
  for (const { uci: providerUci, white, draws, black } of moves) {
    let uci = providerUci;
    if (!legal.has(uci)) {
      const castle = castlingUci.get(uci);
      const san = legal.get(castle);
      if (san && /^O-O(?:-O)?[+#]?$/.test(san)) uci = castle;
    }
    if (!legal.has(uci) || results.has(uci) ||
        ![white, draws, black, white + draws + black].every(n => Number.isSafeInteger(n) && n >= 0)) {
      throw new Error("Invalid Masters results.");
    }
    results.set(uci, { white, draws, black });
  }
  return results;
}
