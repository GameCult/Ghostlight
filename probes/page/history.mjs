// Drives the history probe: api::tests::serve_the_page_for_a_browser_probe with
// GHOSTLIGHT_PROBE_MODE=long (forty scripted closed turns). Plays turns in one
// browser profile, reloads, scrolls up, then signs the same account in from a
// second, separate profile and compares what both show. 360 px phone width.
// usage: node history.mjs <base-url> <out-dir> [chrome-path]
import { spawn } from "node:child_process";
import { writeFileSync, mkdirSync, mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const [base, out, chrome = "C:/Program Files/Google/Chrome/Application/chrome.exe"] = process.argv.slice(2);
mkdirSync(out, { recursive: true });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function launch(port) {
  const proc = spawn(chrome, ["--headless=new", `--remote-debugging-port=${port}`, `--user-data-dir=${mkdtempSync(join(tmpdir(), "hist-"))}`, "--no-first-run", "about:blank"], { stdio: "ignore" });
  let targets;
  for (let i = 0; i < 50; i++) { try { targets = await (await fetch(`http://127.0.0.1:${port}/json`)).json(); break; } catch { await sleep(200); } }
  const ws = new WebSocket(targets.find((t) => t.type === "page").webSocketDebuggerUrl);
  await new Promise((r) => (ws.onopen = r));
  let id = 0; const pending = new Map();
  ws.onmessage = (m) => { const d = JSON.parse(m.data); if (d.id && pending.has(d.id)) { pending.get(d.id)(d); pending.delete(d.id); } };
  const cdp = (method, params = {}) => new Promise((r) => { const n = ++id; pending.set(n, r); ws.send(JSON.stringify({ id: n, method, params })); });
  const js = async (expression) => (await cdp("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true })).result.result?.value;
  await cdp("Page.enable");
  await cdp("Emulation.setDeviceMetricsOverride", { width: 360, height: 740, deviceScaleFactor: 2, mobile: true });
  const b = {
    js,
    go: async (url) => { await cdp("Page.navigate", { url }); await sleep(900); },
    reload: async () => { await cdp("Page.reload"); await sleep(900); },
    waitFor: async (expr, ms = 20000) => { for (let t = 0; t < ms; t += 200) { if (await js(expr)) return true; await sleep(200); } throw new Error("timed out: " + expr); },
    fill: (sel, v) => js(`(()=>{const e=document.querySelector(${JSON.stringify(sel)});e.value=${JSON.stringify(v)};e.dispatchEvent(new Event('input',{bubbles:true}))})()`),
    clickText: (text) => js(`[...document.querySelectorAll('button')].find(x=>x.textContent.trim()===${JSON.stringify(text)}).click()`),
    shot: async (name) => {
      await sleep(300);
      const overflow = await js("document.documentElement.scrollWidth > document.documentElement.clientWidth");
      const { result } = await cdp("Page.captureScreenshot", { format: "png" });
      writeFileSync(join(out, `${name}.png`), Buffer.from(result.data, "base64"));
      console.log(name, "horizontal-overflow:", overflow);
    },
    turns: () => js("document.querySelectorAll('#log .turn').length"),
    logText: () => js("document.getElementById('log').innerText"),
    toBottom: () => js("window.scrollTo(0, document.documentElement.scrollHeight)"),
    close: () => { ws.close(); proc.kill(); },
  };
  return b;
}

const A = await launch(9334);
await A.go(base + "/probe/login"); await A.waitFor("document.body.innerText.includes('Your worlds')");
await A.clickText("Begin a new world"); await A.waitFor("!!document.querySelector('#title')");
await A.fill("#title", "Ashfall"); await A.fill("#name", "Deru"); await A.clickText("Begin");
await A.waitFor("!!document.querySelector('#say')");
const N = 34;
for (let n = 0; n < N; n++) {
  await A.fill("#say", `I walk on, step ${n}.`); await A.clickText("Send");
  await A.waitFor(`document.getElementById('log').innerText.includes('Narration ${n}:')`);
  await sleep(150);
}
await A.toBottom(); await A.shot("13-history-live-360");
await A.reload(); await A.waitFor("document.querySelectorAll('#log .turn').length > 0"); await sleep(400);
await A.toBottom();
const afterReload = await A.turns();
const newestA = await A.logText();
console.log("after reload: turns on screen", afterReload, "(first page)");
await A.shot("14-history-after-reload-360");
await A.js("window.scrollTo(0, 0)"); await A.waitFor(`document.querySelectorAll('#log .turn').length === ${N}`);
await sleep(300);
console.log("after scroll-up: turns on screen", await A.turns());
await A.shot("15-history-older-loaded-360");
const fullA = await A.logText();

const B = await launch(9335);
await B.go(base + "/probe/login"); await B.waitFor("document.querySelectorAll('#log .turn').length > 0"); await sleep(400);
await B.toBottom();
const newestB = await B.logText();
console.log("second context newest page identical to first context's after reload:", newestA === newestB);
await B.shot("16-second-context-360");
await B.js("window.scrollTo(0, 0)"); await B.waitFor(`document.querySelectorAll('#log .turn').length === ${N}`);
await sleep(300);
await B.shot("17-second-context-older-loaded-360");
const fullB = await B.logText();
console.log("full scrollback identical across contexts:", fullA === fullB, "turns:", N);
A.close(); B.close();
