// Byte offsets keep the original Blob (including comments) available without
// retaining a second, decoded copy of every game. Chess still interprets SAN.
export async function* gameRanges(blob, signal, progress, block = 256 * 1024) {
  let start = 0, moves = false, ended = false, comment = false, line = false;
  let tag = false, quoted = false, escaped = false, depth = 0, token = "", column = 0;
  function boundary() {
    if (!depth && /^(?:1-0|0-1|1\/2-1\/2|\*)$/.test(token)) ended = true;
    token = "";
  }
  for (let offset = 0; offset < blob.size; offset += block) {
    signal?.throwIfAborted();
    const bytes = new Uint8Array(await blob.slice(offset, offset + block).arrayBuffer());
    for (let i = 0; i < bytes.length; i++) {
      const c = bytes[i], first = column === 0;
      column = c === 10 || c === 13 ? 0 : column + 1;
      if (line) { if (!column) line = false; continue; }
      if (comment) { if (c === 125) comment = false; continue; }
      if (tag) {
        if (escaped) escaped = false;
        else if (quoted && c === 92) escaped = true;
        else if (c === 34) quoted = !quoted;
        else if (!quoted && c === 93) tag = false;
        continue;
      }
      if (c <= 32) { boundary(); continue; }
      if (c === 123 || c === 59 || first && c === 37) {
        boundary();
        comment = c === 123;
        line = !comment;
        continue;
      }
      if (c === 91) boundary();
      if (ended || (c === 91 && moves && !depth)) {
        yield { start, end: offset + i };
        start = offset + i;
        moves = ended = false;
      }
      if (c === 91) { tag = true; continue; }
      // UTF-8 BOM before the first header.
      if (offset + i < 3 && c >= 128) continue;
      moves = true;
      if (c === 40 || c === 41) {
        boundary();
        depth += c === 40 ? 1 : -1;
        if (depth < 0) throw new Error("Unmatched PGN variation close.");
      } else if (token.length < 8) token += String.fromCharCode(c);
    }
    progress?.(Math.min(blob.size, offset + block), blob.size);
  }
  if (tag || comment || depth) throw new Error("Incomplete PGN header, comment or variation.");
  if (moves) yield { start, end: blob.size };
  else throw new Error("No moves found in the PGN.");
}

// Move editors need tags, SAN and variations. Skip annotations while reading,
// including comments spanning many chunks. Notes and archive imports use raw bytes.
export async function moveText(blob, signal) {
  const decoder = new TextDecoder("utf-8", { fatal: true });
  let out = [], comment = false, line = false, quoted = false, escaped = false, first = true;
  for (let i = 0; i < blob.size; i += 262144) {
    signal?.throwIfAborted();
    const text = decoder.decode(await blob.slice(i, i + 262144).arrayBuffer(), { stream: true });
    let from = 0;
    for (let j = 0; j < text.length; j++) {
      const c = text[j], start = first;
      first = c === "\n" || c === "\r";
      if (comment || line) {
        if (comment ? c === "}" : first) { comment = line = false; from = j + 1; }
        continue;
      }
      if (escaped) escaped = false;
      else if (quoted && c === "\\") escaped = true;
      else if (c === '"') quoted = !quoted;
      else if (!quoted && (c === "{" || c === ";" || start && c === "%")) {
        out.push(text.slice(from, j), " ");
        comment = c === "{";
        line = !comment;
      }
    }
    if (!comment && !line) out.push(text.slice(from));
  }
  if (comment) throw new Error("Unclosed PGN comment.");
  out.push(decoder.decode());
  return out.join("").trim();
}

export async function* pgnBatches(blob, signal, progress, target = 4194304) {
  let start = 0, end = 0;
  for await (const game of gameRanges(blob, signal, progress)) {
    if (end > start && game.end - start > target) {
      yield { start, end };
      start = game.start;
    }
    end = game.end;
  }
  if (end > start) yield { start, end };
}
