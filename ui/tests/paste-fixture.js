import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { Chess } from "chess.js";
import { build } from "esbuild";
import { parseHTML } from "linkedom";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { installBoardGeometry } from "../board-fixture.js";

async function reviewComponent() {
  const { outputFiles: [bundle] } = await build({
    absWorkingDir: fileURLToPath(new URL("../", import.meta.url)),
    entryPoints: ["src/games.jsx"],
    bundle: true,
    platform: "node",
    format: "cjs",
    external: ["react", "react-dom"],
    loader: { ".svg": "dataurl" },
    write: false,
  });
  const module = { exports: {} };
  const load = new Function("require", "module", "exports", bundle.text);
  load(createRequire(import.meta.url), module, module.exports);
  return module.exports.Games;
}

export async function mountGames(t) {
  const { document, window } = parseHTML("<html><body><main></main></body></html>");
  t.after(installBoardGeometry(window));
  window.matchMedia = () => ({matches:true});
  Object.assign(globalThis,{document,window,IS_REACT_ACT_ENVIRONMENT:true});
  globalThis.requestAnimationFrame = callback => setTimeout(callback,0);
  globalThis.cancelAnimationFrame = clearTimeout;
  const root = createRoot(document.querySelector("main"));
  t.after(async()=>{await act(async()=>root.unmount());});
  const Component = await reviewComponent();
  const storage = new Map();
  Object.defineProperty(navigator, "locks", {configurable:true, value:{request:async (name, options, task) => task()}});
  t.after(() => { delete navigator.locks; });
  Object.defineProperty(window, "localStorage", { configurable:true, value:{
    getItem:key=>storage.get(key), setItem:(key,value)=>storage.set(key,value), removeItem:key=>storage.delete(key)
  }});
  return { Component, root, document, window, storage };
}

export async function submitPreview(t, headers, serve, custom, preview) {
  const {Component, root, document, window, storage} = await mountGames(t);
  const route = custom ?? {fen:new Chess().fen(), moves:["e2e4","e7e5","g1f3","b8c6","f1b5"]};
  t.mock.method(globalThis, "fetch", async (path, options) => {
    if (path === "/api/context") return Response.json({dataset:"demo"});
    if (path === "/api/games/jobs" || path === "/api/games") return Response.json([]);
    if (path === "/api/games/preview-pgn") return Response.json({route, ...headers});
    if (path === "/api/games/preview") return preview?.(JSON.parse(options.body), options.signal) ?? Response.json({kind:"miss", ply:0, revision:"v1", answers:[]});
    return serve(path, options);
  });
  await act(async () => root.render(createElement(Component,{dataset:"demo",sounds:{play(){},cancel(){}}})));
  const tap = label => act(async () => [...document.querySelectorAll("button")].find(b => b.textContent.trim() === label).click());
  await tap("Review a game");
  await act(async () => {
    const field = document.querySelector("textarea");
    field.value = "1. e4 e5 2. Nf3 Nc6 3. Bb5 *";
    field.dispatchEvent(new window.Event("input",{bubbles:true}));
  });
  await act(async () => document.querySelector("form").dispatchEvent(new window.Event("submit",{bubbles:true})));
  return {tap, Component, document, window, storage, text: () => document.body.textContent};
}

export function jobServer(observe) {
  let current;
  return (path, options) => {
    assert.match(path, /^\/api\/games\/review\/(start|status|pause|resume|clear)$/);
    const action = path.split("/").pop(), body = JSON.parse(options.body);
    if (action === "start") current = { ...body, state:"complete", records:[{done:true},{done:true}], expires:Date.now()+86400000 };
    else {
      assert.equal(body.browser, current.browser);
      assert.equal(body.review, current.review);
      if (action === "status") assert.deepEqual(Object.keys(body).sort(),["browser","dataset","review"]);
      else {
        if (action !== "clear" && current.command !== body.command) assert.equal(body.expected, current.command);
        current.command = body.command;
        current.state = action === "clear" ? "cleared" : action === "pause" ? "paused" : "running";
      }
    }
    return observe?.(action,body,current,options) ?? Response.json(current);
  };
}
