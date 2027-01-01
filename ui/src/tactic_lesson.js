// A lesson describes one disclosed branch. Replay it to bind each observation
// to a board, never to rediscover tactics or adjudicate the submitted move.
import { Chess } from "chess.js";
import { arrowBrush } from "./arrow_presentation.js";

const pieces = { k: "king", q: "queen", r: "rook", b: "bishop", n: "knight", p: "pawn" };
const tips = {
  count_escapes: "Count the king’s exits, then check for captures and blocks.",
  test_defender: "Check which defenders can legally recapture.",
  look_through_target: "Look behind the first piece on a file, rank or diagonal.",
  find_double_attack: "Look for a square that attacks two targets at once.",
  uncover_line: "Look behind a piece before you move it. Which line will open?",
  count_trades: "Count what comes off the board for both sides, including the last recapture.",
};
const { teaching, tacticalTarget, opponent } = arrowBrush;
const signed = n => n > 0 ? "+" + n : String(n);
const check = ok => { if (!ok) throw new Error("Invalid tactical evidence"); };
const square = s => typeof s === "string" && /^[a-h][1-8]$/.test(s);
const list = items => items.length > 1 ? items.slice(0, -1).join(", ") + " and " + items.at(-1) : items[0];
function piece(board, at) {
  check(square(at) && board.get(at));
  return pieces[board.get(at).type] + " on " + at;
}
function captureSquare(move) {
  return move.isEnPassant() ? move.to[0] + move.from[1] : move.to;
}
function captureName(move) {
  return pieces[move.captured] + " on " + captureSquare(move) + (move.isEnPassant() ? " en passant" : "");
}
function apply(board, uci) {
  check(typeof uci === "string" && /^[a-h][1-8][a-h][1-8][qrbn]?$/.test(uci));
  const move = board.move({ from: uci.slice(0,2), to: uci.slice(2,4), promotion: uci[4] });
  check(move.lan === uci);
  return move;
}
function variation(fen, sequence) {
  check(Array.isArray(sequence) && sequence.length > 0 && sequence.length <= 12);
  const board = new Chess(fen);
  return sequence.map(m => apply(board, m).san).join(" ");
}

function contrast(fen, trial) {
  if (!trial) return null;
  const board = new Chess(fen);
  const attempt = apply(board, trial.tried).san;
  if (trial.kind === "stalemate") return attempt + " leaves the opponent stalemated.";
  if (trial.kind === "cheaper_exchange") {
    check(trial.sequence[0] === trial.tried && Number.isInteger(trial.gain));
    return "In " + variation(fen, trial.sequence) + ", the material change is " + signed(trial.gain) + ".";
  }
  const reply = apply(board, trial.defense).san;
  switch (trial.kind) {
    case "escapes_mate": return trial.distance === 1
      ? attempt + " allows " + reply + ", so it isn’t mate."
      : "After " + attempt + " " + reply + ", you have no mate in one.";
    case "allows_mate": return attempt + " allows immediate mate with " + reply + ".";
    case "recapture": return "After " + attempt + ", the opponent can recapture with " + reply + ".";
    default: return null;
  }
}

// Keep only the longest visible arrow on each ray. A king's own blocker
// immediately beyond a covered exit makes the end of the line explicit.
function guardArrows(position, net, color) {
  // Chess proves exit coverage with the defending king off its starting
  // square. Keep every other blocker and leave the replay position intact.
  const board = new Chess(position.fen());
  const king = board.get(net.king);
  check(king?.type === "k" && king.color !== color);
  board.remove(net.king);
  const rays = new Map();
  for (const [orig, exit] of net.covered) {
    if (!board.attackers(exit, color).includes(orig)) continue;
    const type = board.get(orig).type;
    if (!["b", "r", "q"].includes(type)) {
      rays.set(orig + exit, { orig, dest: exit, brush: tacticalTarget });
      continue;
    }
    const dx = exit.charCodeAt(0) - orig.charCodeAt(0);
    const dy = exit[1] - orig[1];
    const stepX = Math.sign(dx), stepY = Math.sign(dy);
    const beyond = String.fromCharCode(exit.charCodeAt(0) + stepX) + (Number(exit[1]) + stepY);
    const dest = net.blocked.includes(beyond) && board.attackers(beyond, color).includes(orig)
      ? beyond : exit;
    const key = [orig, stepX, stepY].join(",");
    const previous = rays.get(key);
    if (!previous || boardDistance(orig, dest) > boardDistance(orig, previous.dest))
      rays.set(key, { orig, dest, brush: tacticalTarget });
  }
  return [...rays.values()];
}

function boardDistance(a, b) {
  return Math.max(Math.abs(a.charCodeAt(0) - b.charCodeAt(0)), Math.abs(a[1] - b[1]));
}

// Replay optional examples on private boards. An incomplete delivery must
// never turn a subset of defenses into an assertion that a move is forced.
function checkReplies(after, facts) {
  if (!facts || !after.inCheck()) return [];
  try {
    const moves = after.moves({verbose:true});
    check(Array.isArray(facts) && facts.length === moves.length);
    const remaining = new Map(moves.map(m => [m.lan, m]));
    return facts.map(({reply, capture, forced, extra_target: target}) => {
      const defense = remaining.get(reply);
      check(defense && remaining.delete(reply));
      const action = defense.piece === "k" ? "moves the king" :
        defense.captured ? "captures the checker" : "blocks the check";
      if (!capture) return defense.san + " " + action + ".";
      const board = new Chess(defense.after);
      const take = apply(board, capture);
      check(take.captured);
      let text = "After " + defense.san + ", " + take.san;
      if (forced) {
        check(board.inCheck() && board.moves().length === 1);
        text += " forces " + apply(board, forced).san;
      } else if (board.inCheck()) text += " gives check again";
      else text += " takes the " + captureName(take);
      if (target) {
        const position = new Chess(take.after);
        check(position.inCheck() && ["q","r"].includes(position.get(target)?.type));
        text += ". Whatever the reply, you can take the " + piece(position, target);
      }
      return text + ".";
    });
  } catch { return []; }
}

function describe(pattern, before, after, move) {
  const shapes = [], extra = [], details = [];
  const ring = (orig, brush = tacticalTarget) => {
    check(square(orig));
    shapes.push({ orig, brush });
  };
  const arrow = (orig, dest, brush = teaching) => {
    check(square(orig) && square(dest) && orig !== dest);
    shapes.push({ orig, dest, brush });
  };
  const { kind, slider, front, rear, target } = pattern;
  const { san, to } = move;
  let title, text;
  switch (kind) {
    case "continuation":
      title = "Calculate the continuation";
      text = "Follow " + san + " through the last trade.";
      break;
    case "check":
      check(after.inCheck());
      title = "Check";
      text = san + " puts the king in check.";
      break;
    case "mate": {
      const { king, flights, blocked, covered, other_replies: other, checkers } = pattern.net;
      check([1, 2].includes(pattern.distance) && after.get(king)?.type === "k" &&
        [flights, blocked, covered, checkers].every(a => Array.isArray(a) && a.length <= 8) &&
        Number.isSafeInteger(other) && other >= 0 && [...flights, ...blocked, ...checkers].every(square));
      ring(king, teaching);
      for (const at of flights) ring(at, opponent);
      const guards = new Map();
      for (const [from, dest] of covered) {
        check(square(from) && square(dest));
        const group = guards.get(from) ?? [];
        group.push(dest);
        guards.set(from, group);
        if (!flights.length) ring(dest);
      }
      title = "Mate in " + pattern.distance;
      const exits = flights.length ? "the king can move only to " + list(flights) : "the king has no escape square";
      text = "After " + san + ", " + exits + ". ";
      if (pattern.distance === 1) text += "The check can’t be blocked or the checking piece taken.";
      else text += (other ? "There " + (other === 1 ? "is one other reply" : "are " + other + " other replies") + ". " : "") +
        "Every reply allows mate on the next move.";
      let guardsShown = false;
      for (const [from, squares] of guards) {
        const fact = "Your " + piece(after, from) + " covers " + list(squares) + ".";
        if (!guardsShown && squares.length >= 2) { text += " " + fact; guardsShown = true; }
        else details.push(fact);
      }
      if (blocked.length) details.push("The king’s own pieces occupy " + list(blocked) + ".");
      for (const from of checkers) arrow(from, king);
      break;
    }
    case "pin":
    case "skewer": {
      const attacker = piece(after, slider), victim = piece(after, front), behind = piece(after, rear);
      ring(front, teaching);
      ring(rear);
      arrow(slider, front, tacticalTarget);
      extra.push({ orig: slider, dest: rear, brush: teaching });
      details.push("Follow the line from " + slider + " through " + front + " to " + rear + ".");
      if (kind === "skewer") {
        title = "Skewer";
        text = san + " attacks the " + victim + " with your " + attacker + ". Moving it off the line exposes the " + behind + ".";
      } else {
        const absolute = after.get(rear).type === "k";
        title = absolute ? "Absolute pin" : "Relative pin";
        text = "After " + san + ", your " + attacker + " pins the " + victim + " to the " + behind + ". ";
        if (pattern.denied_retake) {
          text += "The " + victim + " can’t recapture on " + to + " because that would expose its king.";
          ring(to);
        } else text += absolute ? "It can’t leave this line without exposing its king."
          : "Moving it off the line leaves the more valuable piece behind it exposed.";
      }
      break;
    }
    case "discovered_check":
    case "discovered_attack": {
      const checking = kind === "discovered_check";
      title = checking ? "Discovered check" : "Discovered attack";
      text = san + " clears " + pattern.through + ", opening the line from your " +
        piece(after, slider) + " to the " + piece(after, target) + ".";
      if (checking) {
        text += " The opponent must answer the check.";
        check(Array.isArray(pattern.material));
        if (pattern.material.length === 1) {
          const at = pattern.material[0];
          text += " That leaves the " + piece(after, at) + " available to take.";
          ring(at);
        } else if (pattern.material.length > 1) {
          text += " Depending on the reply, you can win material on " + list(pattern.material) + ".";
          for (const at of pattern.material) ring(at);
        }
      }
      if (move.captured) text += " You also take the " + captureName(move) + ".";
      ring(pattern.through, teaching);
      ring(target);
      arrow(slider, target, tacticalTarget);
      break;
    }
    case "fork": {
      check(pattern.targets.length === 2 && pattern.targets[0] !== pattern.targets[1]);
      title = "Fork";
      const targets = pattern.targets.map(at => {
        ring(at);
        check(after.attackers(at, move.color).includes(to));
        arrow(to, at, tacticalTarget);
        return "the " + piece(after, at);
      });
      text = "From " + to + ", your " + pieces[after.get(to).type] + " attacks " + list(targets) + " at once.";
      if (pattern.targets.some(at => after.get(at).type === "k")) text += " The check has to be answered first.";
      break;
    }
    case "hanging_piece":
      check(target === to && move.captured);
      title = "Hanging piece";
      text = san + " takes the " + piece(before, target) + ". Your opponent can’t recapture on " + target + " immediately.";
      ring(target, teaching);
      break;
    case "winning_exchange":
      check(target === to && Number.isInteger(pattern.gain) && pattern.gain > 0 && pattern.sequence[0] === move.lan);
      title = "Winning exchange";
      check(move.captured && pattern.victim === captureSquare(move));
      if (pattern.sequence.length === 1) {
        text = san + " takes the " + captureName(move) + ". ";
        text += "The capture gains ";
      } else {
        text = "In the exchange on " + target + ", " + variation(before.fen(), pattern.sequence) + " gains ";
      }
      text += pattern.gain + (pattern.gain === 1 ? " point" : " points") + " of material.";
      if (!move.isEnPassant()) ring(pattern.victim, teaching);
      break;
    default: throw new Error("Unknown motif");
  }
  // During correction the green guide supplies the landing square for
  // blue attacks by that piece. Stationary sliders still need an open ray.
  const initial = shapes.filter(s => !s.dest ||
    (s.orig === to && ["fork", "skewer", "pin"].includes(kind)) ||
    (before.get(s.orig) && before.get(s.orig)?.type === after.get(s.orig)?.type &&
      before.get(s.orig)?.color === after.get(s.orig)?.color && before.attackers(s.dest, move.color).includes(s.orig)));
  if (kind === "mate") {
    initial.push(...guardArrows(before, pattern.net, move.color));
    shapes.push(...guardArrows(after, pattern.net, move.color));
  }
  if (move.isEnPassant()) {
    const victim = captureSquare(move);
    if (!initial.some(s => !s.dest && s.orig === victim)) initial.push({ orig: victim, brush: teaching });
    if (!shapes.some(s => !s.dest && s.orig === to)) ring(to, teaching);
  }
  return { title, text, shapes, initial, extra, details, king: pattern.net?.king };
}

// Replay on private boards. A malformed optional example cannot invalidate
// the issued correction or provide moves to its controller.
function outcomes(fen, root, examples) {
  if (!Array.isArray(examples) || examples.length > 4) return [];
  const result = [];
  for (const example of examples) {
    try {
      const { moves, engine, mate, gain } = example;
      check(Array.isArray(moves) && moves.length >= 2 && moves.length <= 12 && moves[0] === root);
      check(typeof engine === "boolean" && typeof mate === "boolean");
      const board = new Chess(fen), side = board.turn();
      const won = [], lost = [];
      const values = { p:1, n:3, b:3, r:5, q:9 };
      let balance = 0, promoted = false;
      const steps = moves.map(token => {
        check(!board.isGameOver());
        const move = apply(board, token);
        const own = move.color === side;
        if (move.captured) (own ? won : lost).push(move.captured);
        promoted ||= Boolean(move.promotion);
        balance += (own ? 1 : -1) * ((values[move.captured] || 0) + (move.promotion ? values[move.promotion] - 1 : 0));
        return { move, balance, game: new Chess(board.fen()), lastMove: [move.from, move.to] };
      });
      check(balance === gain && (mate ? board.isCheckmate() && board.turn() !== side :
        gain > 0 && !board.inCheck() && !board.isGameOver()));
      const surplus = [...won], cost = [...lost];
      for (const role of won) {
        const i = cost.indexOf(role);
        if (i >= 0) { cost.splice(i, 1); surplus.splice(surplus.indexOf(role), 1); }
      }
      const exchange = !promoted && surplus.join("") === "r" && cost.length === 1 && ["b","n"].includes(cost[0]);
      const title = mate ? "Checkmate" : exchange ? "Rook for " + pieces[cost[0]] : promoted ? "Promotion" : "Material gain";
      const summary = title + (mate ? "" : " (" + signed(gain) + ")");
      const ledger = (won.length ? "You take " + list(won.map(r => "a " + pieces[r])) + ". " : "") +
        (lost.length ? "You give up " + list(lost.map(r => "a " + pieces[r])) + "." : "");
      const [first, reply, take] = steps.map(s => s.move);
      const clue = reply.captured && take?.captured && take.to === reply.to && reply.to === first.to
        ? "The " + pieces[take.piece] + " on " + take.from + " guards " + take.to +
          ". " + take.san + (reply.san.endsWith("+") ? " answers the check and" : "") + " takes the " + pieces[reply.piece] + "."
        : mate ? "Follow the checks to the mating position." : tips.count_trades;
      result.push({ summary, ledger, steps, clue, engine, mate, exchange });
    } catch { /* omit an invalid optional line */ }
  }
  return result;
}

export function decodeLesson(reply, key) {
  try {
    const [dataset, kind, activity, missPly, fen, moves] = JSON.parse(key);
    if (!reply || reply.version !== 1 || reply.dataset !== dataset || reply.kind !== kind ||
        reply.activity !== activity || reply.miss_ply !== missPly) return null;
    const lesson = reply.lesson;
    check(moves.length && moves.length <= 12 && JSON.stringify(moves) === JSON.stringify(lesson.moves));
    check(Array.isArray(lesson.frames) && lesson.frames.length === moves.length + 1 &&
      Object.hasOwn(tips, lesson.recognition));
    const board = new Chess(fen);
    const line = [];
    for (let i = 0; i <= moves.length; i++) {
      const frame = lesson.frames[i];
      check(frame.relative_ply === i && frame.fen === board.fen() && Number.isSafeInteger(frame.balance));
      if (i < moves.length) line.push(apply(board, moves[i]));
    }
    const start = new Chess(fen), after = new Chess(line[0].after);
    const idea = describe(lesson.pattern, start, after, line[0]);
    const finish = line.at(-1);
    const finalNet = finish.san.endsWith("#") && finish.color === line[0].color &&
      lesson.pattern.kind === "mate" && line.length > 1
      ? describe({ kind: "mate", distance: 1, net: lesson.frames.at(-1).net },
        new Chess(finish.before), board, finish) : null;
    return { ...idea, outcomes: outcomes(fen, moves[0], lesson.frames[0].outcomes), replies: checkReplies(after, lesson.frames[1].replies), frames: lesson.frames, line, tip: tips[lesson.recognition], finalNet,
      contrast: contrast(fen, lesson.contrast), exchange: lesson.pattern.kind === "winning_exchange" };
  } catch { return null; }
}

export function presentLessonFrame(lesson, ply, displayedFen, details) {
  if (!lesson || !Number.isInteger(ply) || ply < 0 || ply > lesson.line.length) return null;
  const frame = lesson.frames[ply];
  if (!frame || frame.fen !== displayedFen) return null;
  const { line, initial, shapes, extra } = lesson;
  const last = line[ply - 1], next = line[ply];
  const cues = ply === 0 ? [...initial] : ply === 1 ? [...shapes] : [];
  if (details && ply === 1) cues.push(...extra);
  if (ply === line.length && lesson.finalNet) {
    const mate = lesson.finalNet;
    return { replies: [], shapes: details ? [...mate.shapes, ...mate.extra] : mate.shapes, text: mate.text,
      details: mate.details, extra: mate.extra, progress: "Checkmate." };
  }
  const mark = (orig, brush) => {
    if (!cues.some(s => !s.dest && s.orig === orig)) cues.push({ orig, brush });
  };
  if (next?.isEnPassant()) mark(captureSquare(next), tacticalTarget);
  if (last?.isEnPassant()) mark(last.to, teaching);
  let progress = "";
  if (ply > 1) {
    const actor = last.color === line[0].color ? "You played " : "Your opponent played ";
    progress = actor + last.san + ". ";
    if (last.san.endsWith("#")) progress += "Checkmate.";
    else if (next && next.color === line[0].color) {
      if (next.captured) {
        mark(captureSquare(next), tacticalTarget);
        progress += next.san + " takes the " + captureName(next) + ".";
      } else if (next.san.endsWith("#") && lesson.finalNet) {
        progress += next.san + " delivers mate. The king has no escape.";
        cues.push({ orig: lesson.finalNet.king, brush: teaching });
      } else progress += next.san + " continues the line.";
    } else if (last.captured) progress += "The " + pieces[last.captured] + " comes off the board.";
  }
  if (lesson.exchange && ply) progress += " Material change so far " + signed(frame.balance) + ".";
  return { shapes: cues, replies: ply <= 1 ? lesson.replies : [], progress,
    text: ply <= 1 ? lesson.text : null, details: ply <= 1 ? lesson.details : [],
    extra: ply === 1 ? extra : [] };
}
