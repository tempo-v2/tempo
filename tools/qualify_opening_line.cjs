// Run through opening_line::tests::mounted_desktop_and_private_opening_lines.
const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const { statSync } = require("node:fs");
const { join } = require("node:path");
const { once } = require("node:events");
const { createServer, request } = require("node:http");
const { chromium, webkit } = require("playwright-core");
const { Chess } = require("../ui/node_modules/chess.js");

const [upstream, database, mode] = process.argv.slice(2);
const phone = mode === "private";
const button = (page, name) => page.getByRole("button", { name, exact: true });
const path = "**/api/study/opening-line";
const assessed = () => Number(execFileSync("sqlite3", [
  "-readonly", database, "SELECT count(*) FROM opening_line_assessment",
], { encoding: "utf8" }));

async function proxy() {
  const host = "lean.example.ts.net:10000";
  const server = createServer((req, res) => {
    const headers = { ...req.headers, host, "x-forwarded-host": host,
      "x-forwarded-proto": "https", "tailscale-user-login": "owner@example.com" };
    if (req.headers.origin === "http://" + req.headers.host) headers.origin = "https://" + host;
    const relay = request(upstream + req.url, { method: req.method, headers }, reply => {
      res.writeHead(reply.statusCode, reply.headers);
      reply.pipe(res);
    });
    relay.on("error", error => res.destroy(error));
    req.pipe(relay);
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return { server, url: "http://127.0.0.1:" + server.address().port };
}

async function move(page, uci) {
  const board = page.locator("cg-board");
  await board.scrollIntoViewIfNeeded();
  const box = await board.boundingBox();
  for (const square of [uci.slice(0, 2), uci.slice(2, 4)]) {
    const x = box.x + (square.charCodeAt(0) - 97 + .5) * box.width / 8;
    const y = box.y + (8.5 - Number(square[1])) * box.height / 8;
    if (phone) await page.touchscreen.tap(x, y);
    else await page.mouse.click(x, y);
  }
}

async function journey(base) {
  const browser = await (phone ? webkit : chromium).launch(phone ? {} : {
    executablePath: process.env.TEMPO_QUALIFY_CHROME,
  });
  try {
    const page = await browser.newPage({ viewport: phone ? {width:390,height:844} : {width:1200,height:900},
      hasTouch: phone, isMobile: phone });
    const errors = [];
    page.on("pageerror", error => errors.push(error.message));
    if (!phone) {
      const sizes = Object.fromEntries(["move-self", "move-opponent"].map(cue => [
        statSync(join(__dirname, "../ui/dist/assets/", cue + ".mp3")).size, cue,
      ]));
      await page.addInitScript(sizes => {
        const events = [];
        window.openingCueTrace = events;
        window.AudioContext = class {
          state = "running";
          destination = {};
          decodeAudioData(bytes) { return Promise.resolve({ cue: sizes[bytes.byteLength] }); }
          createGain() { return { gain: {}, connect() {}, disconnect() {} }; }
          createBufferSource() {
            const voice = {
              connect(node) { return node; },
              disconnect() {},
              stop() {},
              start() { events.push(voice.buffer.cue); },
            };
            return voice;
          }
        };
        const fetch = window.fetch.bind(window);
        window.fetch = (url, options) => {
          if (String(url).includes("/api/study/opening-line") && options?.body &&
              JSON.parse(options.body).action?.kind === "advance") events.push("advance");
          return fetch(url, options);
        };
      }, sizes);
    }
    const onMove = index => page.getByText(new RegExp("Move " + index + " of 6")).waitFor();
    const playable = () => page.waitForFunction(() => Array.from(document.querySelectorAll("button"))
      .some(button => button.textContent === "Reveal move" && !button.disabled));
    const action = request => request.postDataJSON().action.kind;
    const waitForAction = kind => page.waitForResponse(response =>
      response.url().endsWith("/api/study/opening-line") && action(response.request()) === kind);
    const press = locator => phone ? locator.tap() : locator.click();
    const retry = button(page, "Retry");
    await page.goto(base);
    try { await onMove(1); }
    catch (error) { console.error(mode, await page.locator("body").innerText(), errors); throw error; }
    await playable();
    assert.equal(await button(page, "Review after line").count(), 0);
    const originalBoard = await page.locator("cg-board").elementHandle();
    let dropped;
    let lostAdvance;
    let corruptAdvance;
    await page.route(path, async route => {
      if (action(route.request()) === "play" && !dropped) {
        dropped = route.request().postDataJSON();
        if (!phone) assert.equal((await route.fetch()).status(), 200);
        return route.abort();
      }
      if (action(route.request()) === "advance" && !lostAdvance) {
        lostAdvance = route.request().postDataJSON();
        return route.abort();
      }
      if (action(route.request()) === "advance" && !phone && !corruptAdvance) {
        corruptAdvance = route.request().postDataJSON();
        const result = await route.fetch();
        const corrupted = await result.json();
        const start = new Chess();
        corrupted.view.fen = start.fen();
        corrupted.view.legal = start.moves({verbose:true}).map(movement => movement.lan);
        return route.fulfill({response:result, json:corrupted});
      }
      await route.continue();
    });
    await move(page, "e2e4");
    await retry.waitFor();
    const delivery = waitForAction("play");
    await press(retry);
    assert.deepEqual((await delivery).request().postDataJSON(), dropped);
    await retry.waitFor();
    await page.getByText(/Move accepted · Loading next move/).waitFor();
    const progression = waitForAction("advance");
    await press(retry);
    assert.deepEqual((await progression).request().postDataJSON(), lostAdvance);
    if (!phone) {
      await retry.waitFor();
      const exact = waitForAction("advance");
      await press(retry);
      assert.deepEqual((await exact).request().postDataJSON(), corruptAdvance);
    }
    await onMove(2);
    await playable();
    if (!phone) {
      const trace = await page.evaluate(() => window.openingCueTrace);
      assert.ok(trace.indexOf("move-opponent") >= 0 && trace.indexOf("move-opponent") < trace.indexOf("advance"),
        JSON.stringify(trace));
    }

    for (const [index, move_] of ["g1f3", "f1b5", "b5a4", "e1g1", "f1e1"].entries()) {
      if (index === 0 && !phone) {
        await press(button(page, "Review after line"));
        let committed;
        await page.route(path, async route => {
          const result = await route.fetch();
          const corrupted = await result.json();
          committed = route.request().postDataJSON();
          corrupted.view.opening.assessment = null;
          corrupted.view.opening.feedback.rating = null;
          corrupted.view.opening.feedback.repeat = null;
          corrupted.view.opening.feedback.review_move = null;
          await route.fulfill({ response: result, json: corrupted });
        }, { times: 1 });
        await move(page, move_);
        await retry.waitFor();
        assert.equal(assessed(), 1);
        await page.route(path, async route => {
          const result = await route.fetch();
          const corrupted = await result.json();
          const line = corrupted.view.opening;
          line.phase = "complete";
          line.prompts = line.index + 1;
          line.feedback.review_move = "a2a3";
          await route.fulfill({ response: result, json: corrupted });
        }, { times: 1 });
        let exact = waitForAction("play");
        await press(retry);
        assert.deepEqual((await exact).request().postDataJSON(), committed);
        await retry.waitFor();
        await page.route(path, async route => {
          const result = await route.fetch();
          const corrupted = await result.json();
          corrupted.view.opening.reviews_remaining += 1;
          await route.fulfill({ response: result, json: corrupted });
        }, { times: 1 });
        exact = waitForAction("play");
        await press(retry);
        assert.deepEqual((await exact).request().postDataJSON(), committed);
        await retry.waitFor();
        exact = waitForAction("play");
        await press(retry);
        assert.deepEqual((await exact).request().postDataJSON(), committed);
        assert.equal(assessed(), 1);
        await onMove(3);
        await playable();
        continue;
      }
      if (index === 2 && !phone) {
        let committed;
        await page.route(path, async route => {
          const result = await route.fetch();
          const corrupted = await result.json();
          committed = route.request().postDataJSON();
          assert.equal(corrupted.view.opening.feedback.rating, "Again");
          delete corrupted.view.opening.feedback.repeat;
          await route.fulfill({ response: result, json: corrupted });
        }, { times: 1 });
        await move(page, "b5c4");
        await retry.waitFor();
        assert.equal(assessed(), 2);
        const exact = waitForAction("play");
        await press(retry);
        assert.deepEqual((await exact).request().postDataJSON(), committed);
        await page.getByText("Play Ba4", { exact: true }).waitFor();
        await move(page, "b5a4");
        await onMove(5);
        await playable();
        continue;
      }
      const response = waitForAction("play");
      await move(page, move_);
      const accepted = (await (await response).json()).view.opening;
      assert.equal(accepted.feedback.rating, index % 2 === 0 ? "Good" : null);
      if (index < 4) {
        await onMove(index + 3);
        await playable();
      }
    }
    await page.getByText("Line complete", { exact: true }).waitFor();
    assert.equal(assessed(), 3);
    assert.ok(await page.evaluate(board => board === document.querySelector("cg-board"), originalBoard));
    if (!phone) {
      await press(button(page, "Review marked move"));
      await page.getByText("Saved reply Nf3", { exact: true }).waitFor();
      await press(button(page, "Close review"));
    }
    if (phone) {
      const box = await page.locator("cg-board").boundingBox();
      assert.ok(box.x + box.width <= 390);
      assert.equal(await button(page, "Review move").count(), 0);
    }
    await press(button(page, "Repeat this line"));
    await page.getByText("Practice · ungraded", { exact: true }).waitFor();
    let response = waitForAction("play");
    await move(page, "d2d4");
    assert.equal((await (await response).json()).view.opening.phase, "correction");
    await page.getByText("Play e4", { exact: true }).waitFor();
    await page.reload();
    await page.getByText("Play e4", { exact: true }).waitFor();
    let correction;
    await page.route(path, async route => {
      const result = await route.fetch();
      const corrupted = await result.json();
      correction = route.request().postDataJSON();
      corrupted.view.opening.phase = "complete";
      await route.fulfill({ response: result, json: corrupted });
    }, { times: 1 });
    await move(page, "e2e4");
    await retry.waitFor();
    const exactCorrection = waitForAction("play");
    await press(retry);
    assert.deepEqual((await exactCorrection).request().postDataJSON(), correction);
    await onMove(2);
    await press(button(page, "Leave line"));
    await button(page, phone ? "Check deck" : "Reveal answer").waitFor();
    assert.equal(assessed(), 3);
    assert.deepEqual(errors, []);
    console.log(`${mode}: continuous board, ${phone ? "undelivered" : "accepted"} answer replay, advance-only retry, 3 grades, ungraded replay and correction reload${phone ? "" : ", malformed Good/Again/continuation recovery and marked move review"}`);
  } finally {
    await browser.close();
  }
}

(async () => {
  const relay = phone ? await proxy() : null;
  try { await journey(relay?.url ?? upstream); }
  finally { relay?.server.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
