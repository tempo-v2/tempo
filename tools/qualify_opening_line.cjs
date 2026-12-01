// Usage: TEMPO_QUALIFY_CHROME=/path/to/chromium node tools/qualify_opening_line.cjs CANDIDATE [--case NAME]
// The server, authored content, Learning fixtures and Queue reservations are disposable.
const assert = require("node:assert/strict");
const { spawn, execFileSync } = require("node:child_process");
const { once } = require("node:events");
const fs = require("node:fs");
const { createServer, request } = require("node:http");
const net = require("node:net");
const os = require("node:os");
const path = require("node:path");
const { chromium } = require("playwright-core");
const { Chess } = require("../ui/node_modules/chess.js");

const [candidateInput, option, selectedCase] = process.argv.slice(2);
assert.ok(candidateInput && (!option || option === "--case" && selectedCase), "Expected CANDIDATE [--case NAME]");
const candidate = path.resolve(candidateInput);
const pause = ms => new Promise(resolve => setTimeout(resolve, ms));
const button = (page, name) => page.getByRole("button", { name, exact: true });
const piano = ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "f8c5", "c2c3", "g8f6", "d2d4", "e5d4", "c3d4"];
const knights = ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "g8f6", "d2d3", "f8c5", "e1g1", "d7d6", "b1c3"];
const fantasy = ["e2e4", "c7c6", "d2d4", "d7d5", "f2f3", "e7e6", "b1c3", "g8f6", "c1e3"];
const exercisePath = "**/api/study/opening-line";
const cases = ["italian", "screenshot-context", "unknown-prefix", "recall-miss", "recovery", "recovery-isolation", "drill"];
if (selectedCase) assert.ok(cases.includes(selectedCase), "Unknown --case");

function position(moves, count = moves.length) {
  const game = new Chess();
  for (const move of moves.slice(0, count)) game.move({ from: move.slice(0, 2), to: move.slice(2, 4), promotion: move[4] });
  return game;
}
const positionKey = fen => fen.split(" ").slice(0, 4).join(" ");
function sqlite(database, script, values = {}) {
  return JSON.parse(execFileSync("python3", ["-c", `import sqlite3,json,sys,time
con=sqlite3.connect(sys.argv[1],timeout=10)
con.execute('PRAGMA foreign_keys=ON')
v=json.loads(sys.argv[2])
${script}
con.commit()
`, database, JSON.stringify(values)], { encoding: "utf8" }));
}
const snapshot = db => sqlite(db, `print(json.dumps({
 'learning':con.execute('SELECT card_id,stability,difficulty,last_at,due_at FROM learning ORDER BY card_id').fetchall(),
 'grades':con.execute('SELECT count(*) FROM attempts WHERE result IS NOT NULL').fetchone()[0],
 'receipts':con.execute('SELECT count(*) FROM opening_session_receipt').fetchone()[0],
 'coverage':con.execute('SELECT count(*) FROM opening_session_coverage').fetchone()[0]
}))`);

async function port() {
  const server = net.createServer().listen(0, "127.0.0.1");
  await once(server, "listening");
  const found = server.address().port;
  await new Promise(resolve => server.close(resolve));
  return found;
}
async function privateProxy() {
  const host = "lean.example.ts.net:10000";
  const server = createServer((req, res) => {
    const headers = { ...req.headers, host, "x-forwarded-host": host,
      "x-forwarded-proto": "https", "tailscale-user-login": "owner@example.com" };
    if (req.headers.origin === "http://" + req.headers.host) headers.origin = "https://" + host;
    const relay = request("http://127.0.0.1:41824" + req.url, { method: req.method, headers }, reply => {
      res.writeHead(reply.statusCode, reply.headers);
      reply.pipe(res);
    });
    relay.on("error", error => res.destroy(error));
    req.pipe(relay);
  }).listen(0, "127.0.0.1");
  await once(server, "listening");
  return { server, origin: "http://127.0.0.1:" + server.address().port };
}
async function fixture(name, mobile, run) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), "tempo-opening-"));
  const database = path.join(directory, "fixture.sqlite3");
  const origin = "http://127.0.0.1:" + await port();
  const env = { ...process.env };
  delete env.TEMPO_LEAN_WEB_ORIGIN;
  delete env.TEMPO_LEAN_WEB_TAILSCALE_LOGIN;
  if (mobile) Object.assign(env, {
    TEMPO_LEAN_WEB_ORIGIN: "https://lean.example.ts.net:10000",
    TEMPO_LEAN_WEB_TAILSCALE_LOGIN: "owner@example.com",
  });
  const service = spawn(candidate, ["serve", database, new URL(origin).port, "--no-worker"],
    { env, stdio: ["ignore", "ignore", "pipe"] });
  let log = "";
  service.stderr.on("data", bytes => { log = (log + bytes).slice(-20000); });
  const api = async (endpoint, body) => {
    const response = await fetch(origin + "/api/" + endpoint, body === undefined ? {} : {
      method: "POST", headers: { "Content-Type": "application/json", Origin: origin }, body: JSON.stringify(body),
    });
    if (!response.ok) throw new Error(`${endpoint}: ${response.status} ${await response.text()}`);
    return response.json();
  };
  let proxy;
  let startupError;
  try {
    for (let n = 0; ; n++) {
      if (await api("health").then(() => true).catch(error => { startupError = error; return false; })) break;
      if (n === 500 || service.exitCode !== null) throw new Error("Fixture server did not start\n" + startupError + "\n" + log);
      await pause(20);
    }
    await api("settings/new-openings", { paused: false, ordering: "standard", opening_limit: 0, tactic_limit: 0 });
    const route = name === "screenshot-context" ? fantasy : piano;
    const saved = await api("openings", { name: "Context qualification", color: "white", route: { fen: "", moves: route } });
    if (name === "italian") await api("openings", {
      name: "Two Knights qualification", color: "white", route: { fen: "", moves: knights }, source_opening: saved.id,
    });
    const routes = name === "italian" ? [piano, knights] : [route];
    const targets = routes.map(moves => positionKey(position(moves, 6).fen()));
    const learned = [...new Set(routes.flatMap(moves => [0, 2, 4, 6].map(ply => positionKey(position(moves, ply).fen()))))];
    const seed = sqlite(database, `now=int(time.time())
assert con.execute('SELECT count(*) FROM attempts').fetchone()[0]==0
assert con.execute('SELECT count(*) FROM games').fetchone()[0]==0
con.execute("UPDATE daily_day SET opening_limit=0,tactic_limit=0")
rows=con.execute("SELECT id,fen FROM active_cards WHERE kind='opening'").fetchall()
by_position={' '.join(fen.split(' ')[:4]):card for card,fen in rows}
for key in v['learned']:
 if key!=v['unknown']:
  con.execute('INSERT INTO learning VALUES(?,3,5,?,?)',(by_position[key],now-172800,now-86400 if key in v['targets'] else now+86400))
# Simulate a day opened after the fixture Learning facts were created.
con.execute('UPDATE daily_day SET high_water=(SELECT sequence FROM daily_clock),due_head=NULL')
first=by_position[v['targets'][0]]
con.execute("INSERT INTO queue_pending SELECT card_id,kind,availability_version,0,0,NULL FROM prepared_queue WHERE card_id=?",(first,))
print(json.dumps({'targets':[by_position[key] for key in v['targets']],'prefix':[by_position[key] for key in v['learned'] if key not in v['targets']]}))`,
      { learned, targets, unknown: name === "unknown-prefix" ? learned[0] : null });
    for (let n = 0; ; n++) {
      if ((await api("study/counts"))?.preparing === false) break;
      if (n === 600) throw new Error("Fixture queue did not prepare\n" + log);
      await pause(50);
    }
    if (mobile) proxy = await privateProxy();
    await run({ origin: proxy?.origin ?? origin, api, database, route, seed, initial: snapshot(database) });
  } catch (error) {
    error.message += "\nServer log:\n" + log;
    throw error;
  } finally {
    if (proxy) await new Promise(resolve => proxy.server.close(resolve));
    if (service.exitCode === null && service.signalCode === null) {
      service.kill();
      await once(service, "exit");
    }
    fs.rmSync(directory, { recursive: true, force: true });
  }
}

const openingResponse = (page, kind, matches = () => true) => page.waitForResponse(async response => {
  if (!response.url().endsWith("/api/study/opening-line") || !response.ok() ||
      response.request().postDataJSON().action.kind !== kind) return false;
  return matches(await response.json());
});
async function ready(page, label) {
  await page.getByText(label, { exact: true }).waitFor();
  await page.waitForFunction(() => [...document.querySelectorAll("button")]
    .some(button => button.textContent === "Reveal answer" && !button.disabled));
}
async function move(page, movement, mobile, black = false) {
  const board = page.locator("cg-board");
  await board.scrollIntoViewIfNeeded();
  const box = await board.boundingBox();
  for (const square of [movement.slice(0, 2), movement.slice(2, 4)]) {
    const file = square.charCodeAt(0) - 97;
    const rank = Number(square[1]) - 1;
    const x = box.x + ((black ? 7 - file : file) + .5) * box.width / 8;
    const y = box.y + ((black ? rank : 7 - rank) + .5) * box.height / 8;
    if (mobile) await page.touchscreen.tap(x, y);
    else await page.mouse.click(x, y);
  }
}
async function playPrefix(page, movement, mobile) {
  await ready(page, "Your move");
  const accepted = openingResponse(page, "play");
  const advanced = openingResponse(page, "advance");
  await move(page, movement, mobile);
  const view = (await (await accepted).json()).view;
  assert.equal(view.opening.phase, "accepted");
  assert.equal(view.opening.feedback.rating, null);
  assert.equal(view.opening.assessment, null);
  await advanced;
}
async function finishTarget(page, movement, mobile) {
  await ready(page, "Your move");
  const response = openingResponse(page, "play");
  await move(page, movement, mobile);
  const view = (await (await response).json()).view;
  assert.equal(view.opening.phase, "complete");
  assert.equal(view.opening.index, 3);
  assert.equal(view.opening.prompts, 4);
  assert.equal(view.opening.feedback.rating, "Good");
  assert.equal(view.opening.feedback.moves.length, 1, "The exercise stops at its selected target");
  return view;
}
async function sameBoard(page, game) {
  const names = { p: "pawn", n: "knight", b: "bishop", r: "rook", q: "queen", k: "king" };
  const expected = game.board().flat().filter(Boolean).map(piece =>
    [piece.square, `${piece.color === "w" ? "white" : "black"} ${names[piece.type]}`]).sort();
  await page.waitForFunction(expected => JSON.stringify([...document.querySelectorAll("cg-board piece:not(.fading)")]
    .map(piece => [piece.cgKey, piece.cgPiece]).sort()) === JSON.stringify(expected), expected);
}
async function cleanControls(page) {
  for (const label of ["Review move", "Review after answer", "Review after line", "View source game",
    "Skip to your move", "Show solution", "Back to result", "Repeat this line", "Next move"]) {
    assert.equal(await button(page, label).count(), 0, label);
  }
  assert.equal(await page.getByText(/Repeat after \d+ cards|reviews? remaining in this line/).count(), 0);
}

async function journey(browser, name, mobile) {
  await fixture(name, mobile, async ({ origin, database, route, seed, initial, api }) => {
    const context = await browser.newContext(mobile
      ? { viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true }
      : { viewport: { width: 1280, height: 900 } });
    const page = await context.newPage();
    page.setDefaultTimeout(8000);
    await page.addInitScript(() => localStorage.setItem("tempo-v2-board-sounds", "false"));
    const commands = [], forbidden = [], faults = [], wrongViews = [];
    page.on("pageerror", error => faults.push(error.message));
    page.on("request", request => {
      const endpoint = new URL(request.url()).pathname;
      if (endpoint === "/api/study/opening-line") commands.push(request.postDataJSON());
      if (/^\/api\/study\/\d+\//.test(endpoint) || /^\/api\/(openings|repertoires)(\/|$)/.test(endpoint) ||
          endpoint.startsWith("/api/games")) forbidden.push(endpoint);
    });
    page.on("response", async response => {
      if (!/\/api\/study(?:\/next)?$/.test(response.url()) || !response.ok()) return;
      const view = await response.json().catch(() => null);
      if (view?.kind === "opening" && view.activity_mode !== "opening_line") wrongViews.push(view);
    });
    try {
      if (name === "recovery-isolation") {
        const issued = await api("study/next", { after: null });
        const foreign = "another-dataset";
        const pending = [
          { version: 1, dataset: foreign, attempt: 990000, action: { kind: "reveal" } },
          { version: 1, dataset: issued.dataset, attempt: 990001, action: { kind: "reveal" } },
        ];
        const journal = intents => page.evaluate(intents => new Promise((resolve, reject) => {
          const request = indexedDB.open("tempo-study-answer-journal", 1);
          request.onupgradeneeded = () => {
            request.result.createObjectStore("pending");
            request.result.createObjectStore("metadata");
          };
          request.onerror = () => reject(request.error);
          request.onsuccess = () => {
            const db = request.result;
            const tx = db.transaction("pending", intents ? "readwrite" : "readonly");
            const store = tx.objectStore("pending");
            const read = intents ? null : store.getAll();
            for (const intent of intents ?? []) store.put(intent, [intent.dataset, intent.attempt, "reveal"]);
            tx.oncomplete = () => { db.close(); resolve(read?.result); };
            tx.onabort = () => reject(tx.error);
          };
        }), intents);
        await page.route("**/journal-fixture", intercepted => intercepted.fulfill({ body: "<html>Fixture</html>", contentType: "text/html" }));
        await page.goto(origin + "/journal-fixture");
        await journal(pending);
        const delivered = [];
        let releaseFailure, observedDelivery;
        const held = new Promise(resolve => { releaseFailure = resolve; });
        const starting = new Promise(resolve => { observedDelivery = resolve; });
        await page.route("**/api/study/answer", async intercepted => {
          delivered.push(intercepted.request().postDataJSON());
          observedDelivery();
          if (delivered.length === 1) {
            await held;
            return intercepted.fulfill({ status: 503, json: { error: "Test delivery unavailable" } });
          }
          return intercepted.continue();
        });
        try {
          await page.goto(origin);
          const startDeadline = AbortSignal.timeout(5000);
          await Promise.race([starting, new Promise((_, reject) => {
            startDeadline.addEventListener("abort", () => reject(new Error("Scoped background recovery did not start")));
          })]);
          await ready(page, "Your move");
          await playPrefix(page, route[0], mobile);
          await ready(page, "Your move");
          await sameBoard(page, position(route, 2));
          assert.deepEqual(delivered, [{ dataset: issued.dataset, attempt: 990001, played: null }]);
          assert.equal(snapshot(database).grades, initial.grades);
          assert.equal(snapshot(database).coverage, initial.coverage + 1);
        } finally {
          releaseFailure();
        }
        await button(page, "Retry saved command").waitFor();
        assert.deepEqual((await journal()).sort((a, b) => a.attempt - b.attempt), pending);
        await sameBoard(page, position(route, 2));
        const terminal = page.waitForResponse(response => response.url().endsWith("/api/study/answer") && response.status() === 409);
        await button(page, "Retry saved command").click();
        await terminal;
        await button(page, "Retry saved command").waitFor({ state: "hidden" });
        assert.deepEqual(await journal(), [pending[0]]);
        assert.deepEqual(delivered, Array(2).fill({ dataset: issued.dataset, attempt: 990001, played: null }));
        assert.equal(snapshot(database).grades, initial.grades);
        assert.deepEqual(forbidden, []);
        assert.deepEqual(faults, []);
        return;
      }
      await page.goto(origin);
      await page.getByRole("heading", { name: "Context qualification · White", exact: true }).waitFor();
      if (name === "drill") {
        await button(page, "Drill").click();
        await page.getByRole("button", {name: /Context qualification.*white/}).click();
        await page.getByText("Your move.", { exact: true }).waitFor();
        const before = snapshot(database);
        await move(page, "d2d4", false);
        await page.getByText("Try again.", { exact: true }).waitFor();
        await sameBoard(page, new Chess());
        await button(page, "Show move").click();
        await page.getByText("Play e4", { exact: true }).waitFor();
        let lost;
        await page.route("**/api/drill/move", async intercepted => {
          const accepted = await intercepted.fetch();
          assert.equal(accepted.status(), 200);
          lost = { command: intercepted.request().postDataJSON(), view: await accepted.json() };
          await intercepted.abort();
        }, { times: 1 });
        await move(page, route[0], false);
        await button(page, "Retry").waitFor();
        const replayed = page.waitForResponse(response => response.url().endsWith("/api/drill/move"));
        await button(page, "Retry").click();
        const recovered = await replayed;
        assert.deepEqual(recovered.request().postDataJSON(), lost.command);
        assert.deepEqual(await recovered.json(), lost.view);
        for (const ply of [2, 4, 6]) {
          await sameBoard(page, position(route, ply));
          await move(page, route[ply], false);
        }
        await page.getByText("Line complete", { exact: true }).waitFor();
        await sameBoard(page, new Chess());
        assert.deepEqual(snapshot(database), before);
        // A queued but unintroduced root cuts off even introduced descendants.
        sqlite(database, "con.execute('DELETE FROM learning WHERE card_id=?',(v[0],))\nprint('null')", [seed.prefix[0]]);
        await button(page, "Restart line").click();
        await page.getByText("Introduce an opening move in Study to start drilling this repertoire.").waitFor();
        const black = await api("openings", { name: "Black drill", color: "black", route: { fen: "", moves: ["e2e4","c7c5"] } });
        await api("openings", { name: "Queen pawn", color: "black", source_opening: black.id, route: { fen: "", moves: ["d2d4","d7d5"] } });
        sqlite(database, "con.execute(\"INSERT INTO learning SELECT id,1,1,1,2 FROM cards WHERE color='black' AND kind='opening'\")\nprint('null')");
        await button(page, "Stop").click();
        const blackStart = page.waitForResponse(r => r.url().endsWith("/api/drill/start"));
        await page.getByRole("button", {name: /\(black\)/}).click();
        const blackView = await (await blackStart).json();
        assert.equal(blackView.color, "black");
        assert.ok(["d2d4","e2e4"].includes(blackView.last_move));
        await sameBoard(page, position([blackView.last_move]));
        await move(page, blackView.last_move === "d2d4" ? "d7d5" : "c7c5", false, true);
        await page.getByText("Line complete", { exact: true }).waitFor();
        await button(page, "Stop").click();
        await page.getByRole("button", {name: /Context qualification.*white/}).waitFor();
        // Leave while the server has started a session but its view is in transit.
        let releaseStart, receivedStart;
        const release = new Promise(resolve => { releaseStart = resolve; });
        const received = new Promise(resolve => { receivedStart = resolve; });
        await page.route("**/api/drill/start", async intercepted => {
          const response = await intercepted.fetch();
          receivedStart(await response.json());
          await release;
          await intercepted.fulfill({ response });
        }, { times: 1 });
        await page.getByRole("button", {name: /Context qualification.*white/}).click();
        const delayed = await received;
        const closed = page.waitForResponse(response => response.url().endsWith("/api/drill/stop")
          && response.request().postDataJSON().session_id === delayed.session_id);
        await button(page, "Stop").click();
        releaseStart();
        const closeResponse = await closed;
        assert.equal(closeResponse.status(), 200);
        assert.deepEqual(closeResponse.request().postDataJSON(), {
          session_id: delayed.session_id, incarnation: delayed.incarnation, revision: delayed.revision,
        });
        assert.deepEqual(faults, []);
        return;
      }
      await cleanControls(page);
      if (name === "unknown-prefix") {
        await ready(page, "Your move");
        assert.deepEqual(commands.map(command => command.action.kind), ["replay", "advance"]);
        assert.equal(snapshot(database).coverage, 0, "Showing unknown context never marks recall coverage");
        await sameBoard(page, position(route, 2));
      } else if (name === "recall-miss") {
        await ready(page, "Your move");
        // A delayed optional read must not hold the correction command or paint
        // the following blind prompt, even when its old answer is usable.
        let oldRead;
        const pendingCue = new Promise(resolve => { oldRead = resolve; });
        await page.route("**/api/study/game-departure?**", route => {
          if (route.request().url().includes("revision=1")) oldRead(route);
          else return route.fulfill({ status: 503, json: { error: "Unavailable" } });
        });
        const missed = openingResponse(page, "reveal");
        await button(page, "Reveal answer").click();
        const view = (await (await missed).json()).view;
        assert.equal(view.opening.phase, "correction");
        assert.equal(view.opening.feedback.rating, "Again");
        assert.equal(view.opening.guide, "e2e4");
        await page.getByText("Play e4", { exact: true }).waitFor();
        await page.locator('svg.cg-shapes line[stroke="#4f8a59"]').waitFor({ state: "attached" });
        await sameBoard(page, new Chess());
        const stale = await pendingCue;
        const beforeCorrection = snapshot(database);
        assert.equal(beforeCorrection.grades, initial.grades + 1);
        const advanced = openingResponse(page, "advance");
        await button(page, "Play shown move").click();
        await advanced;
        await ready(page, "Your move");
        await stale.fulfill({ json: { day: "2026-11-24", movement: "d2d4" } });
        assert.equal(await page.getByText(/you played d4 here/).count(), 0);
        assert.equal(snapshot(database).grades, beforeCorrection.grades, "Guided correction cannot grade again");
      } else if (name === "recovery") {
        await ready(page, "Your move");
        let lost, intent;
        await page.route(exercisePath, async intercepted => {
          intent = intercepted.request().postDataJSON();
          const response = await intercepted.fetch();
          assert.equal(response.status(), 200);
          lost = await response.json();
          await intercepted.abort();
        }, { times: 1 });
        await move(page, "e2e4", mobile);
        await button(page, "Retry").waitFor();
        const afterLost = snapshot(database);
        const replayed = openingResponse(page, "play");
        const advanced = openingResponse(page, "advance");
        await page.reload();
        const replay = await replayed;
        assert.deepEqual(replay.request().postDataJSON(), intent);
        assert.deepEqual(await replay.json(), lost);
        await advanced;
        const recovered = snapshot(database);
        assert.equal(recovered.grades, afterLost.grades);
        assert.equal(recovered.coverage, afterLost.coverage);
        assert.equal(recovered.receipts, afterLost.receipts + 1, "Only Advance adds a receipt after exact replay");
      } else {
        await sameBoard(page, new Chess());
        await playPrefix(page, route[0], mobile);
      }
      for (const ply of [2, 4]) await playPrefix(page, route[ply], mobile);
      await ready(page, "Your move");
      await sameBoard(page, position(route, 6));
      const completed = await finishTarget(page, route[6], mobile);
      assert.equal(positionKey(completed.fen), positionKey(position(route, 7).fen()));
      if (name === "italian") {
        await ready(page, "Your move");
        await page.getByRole("heading", { name: "Context qualification · White", exact: true }).waitFor();
        await sameBoard(page, position(knights, 6));
        const second = await finishTarget(page, knights[6], mobile);
        assert.equal(positionKey(second.fen), positionKey(position(knights, 7).fen()));
        assert.deepEqual(commands.filter(command => command.action.kind === "play").map(command => command.action.movement),
          ["e2e4", "g1f3", "f1c4", "c2c3", "d2d3"]);
        assert.equal(commands.filter(command => command.action.kind === "replay").length, 3,
          "Two Knights replays the three shared learner moves already recalled in Giuoco Piano");
      }
      const final = snapshot(database);
      assert.equal(final.grades, initial.grades + (name === "italian" ? 2 : name === "recall-miss" ? 2 : 1));
      if (name !== "recall-miss") {
        const rows = state => state.learning.filter(row => seed.prefix.includes(row[0]));
        assert.deepEqual(rows(final), rows(initial), "Successful contextual recall cannot update Learning");
      }
      await cleanControls(page);
      assert.deepEqual(forbidden, [], "Study must perform zero optional/source/authoring reads");
      assert.deepEqual(wrongViews, [], "Every selection source must issue the contextual opening controller");
      assert.deepEqual(faults, []);
    } catch (error) {
      throw new Error(`${error.message}\nVisible UI: ${await page.locator("body").innerText()}\nCommands: ${JSON.stringify(commands)}\nState: ${JSON.stringify(snapshot(database))}`, { cause: error });
    } finally {
      await context.close();
    }
  });
}

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.TEMPO_QUALIFY_CHROME });
  let passed = 0;
  try {
    for (const mobile of [false, true]) for (const name of cases.filter(name => !selectedCase || name === selectedCase)) {
      if (name === "drill" && mobile) continue;
      await journey(browser, name, mobile);
      passed++;
      console.log(`PASS ${mobile ? "private-mobile" : "desktop"}: ${name}`);
    }
  } finally {
    await browser.close();
  }
  console.log(`${passed} real-server contextual opening journeys passed.`);
})().catch(error => { console.error(error); process.exitCode = 1; });
