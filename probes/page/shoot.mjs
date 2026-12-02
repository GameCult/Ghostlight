// Drives the page probe (api::tests::serve_the_page_for_a_browser_probe) in headless
// Chrome over CDP and writes screenshots at 360 px and desktop width.
// usage: node shoot.mjs <base-url> <out-dir> [chrome-path]
import { spawn } from "node:child_process";
import { writeFileSync, mkdirSync, mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const [base, out, chrome = "C:/Program Files/Google/Chrome/Application/chrome.exe"] = process.argv.slice(2);
mkdirSync(out, { recursive: true });
const port = 9333;
const proc = spawn(chrome, ["--headless=new", `--remote-debugging-port=${port}`, `--user-data-dir=${mkdtempSync(join(tmpdir(), "shoot-"))}`, "--no-first-run", "about:blank"], { stdio: "ignore" });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let targets;
for (let i = 0; i < 50; i++) { try { targets = await (await fetch(`http://127.0.0.1:${port}/json`)).json(); break; } catch { await sleep(200); } }
const ws = new WebSocket(targets.find((t) => t.type === "page").webSocketDebuggerUrl);
await new Promise((r) => (ws.onopen = r));
let id = 0; const pending = new Map();
ws.onmessage = (m) => { const d = JSON.parse(m.data); if (d.id && pending.has(d.id)) { pending.get(d.id)(d); pending.delete(d.id); } };
const cdp = (method, params = {}) => new Promise((r) => { const n = ++id; pending.set(n, r); ws.send(JSON.stringify({ id: n, method, params })); });
const js = async (expression) => (await cdp("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true })).result.result?.value;
const widths = { phone: [360, 740], desktop: [1100, 800] };
async function shot(name) {
  for (const [label, [w, h]] of Object.entries(widths)) {
    await cdp("Emulation.setDeviceMetricsOverride", { width: w, height: h, deviceScaleFactor: label === "phone" ? 2 : 1, mobile: label === "phone" });
    await sleep(350);
    await js("document.querySelector('#say') && window.scrollTo(0, document.documentElement.scrollHeight)"); await sleep(200);
    const overflow = await js("document.documentElement.scrollWidth > document.documentElement.clientWidth");
    const { result } = await cdp("Page.captureScreenshot", { format: "png" });
    writeFileSync(join(out, `${name}-${label}.png`), Buffer.from(result.data, "base64"));
    console.log(name, label, "horizontal-overflow:", overflow);
  }
}
const go = async (url) => { await cdp("Page.navigate", { url }); await sleep(900); };
const click = (sel) => js(`document.querySelector(${JSON.stringify(sel)}).click()`);
const fill = (sel, v) => js(`(()=>{const e=document.querySelector(${JSON.stringify(sel)});e.value=${JSON.stringify(v)};e.dispatchEvent(new Event('input',{bubbles:true}))})()`);
const clickText = (text) => js(`[...document.querySelectorAll('button')].find(b=>b.textContent.trim()===${JSON.stringify(text)}).click()`);
const waitFor = async (expr, ms = 20000) => { for (let t = 0; t < ms; t += 250) { if (await js(expr)) return true; await sleep(250); } return false; };
await cdp("Page.enable");

await go(base + "/"); await waitFor("!!document.querySelector('#invite')"); await shot("01-signin");
await go(base + "/#invite=abcdefgh1234"); await sleep(300);
await go(base + "/probe/login"); await waitFor("document.body.innerText.includes('Your worlds')"); await shot("02-worlds-empty");
await clickText("Begin a new world"); await waitFor("!!document.querySelector('#title')"); await shot("03-begin");
await fill("#title", "Ashfall"); await fill("#name", "Deru"); await clickText("Begin");
await waitFor("!!document.querySelector('#say')"); await shot("04-ready");
await fill("#say", "I walk up the ash road to the gate and nod to the woman at the toll hut."); await clickText("Send");
await waitFor("document.body.innerText.includes('You are late')"); await sleep(500); await shot("05-narration");
await fill("#say", "I ask what I am late for."); await clickText("Send");
await waitFor("document.body.innerText.includes('Which way')"); await sleep(500); await shot("06-question");
await fill("#say", "The lower road."); await clickText("Send");
await waitFor("document.body.innerText.includes('dogs do not bark')"); await sleep(500); await shot("07-answered-scrollback");
await fill("#say", "I draw my sword on the toll woman."); await clickText("Send");
await waitFor("document.body.innerText.includes('lost the thread')"); await sleep(500); await shot("08-fault-retry");
await clickText("Retry"); await waitFor("document.body.innerText.includes('lost the thread')"); await sleep(800); await shot("09-fault-after-retry");
// A refusal needs a dispatch the world refuses; the scripted model cannot make one cheaply, so the
// turn view the daemon would send is handed to the page's own renderer.
await js(`S.history.push({seq:999,turn_id:'probe-refusal',submission:1,text:'I reach for the toll woman.',narration:null,question:null,refusal:'The world refuses that: the toll woman is not within your reach.',fault:null,status:'refused',superseded_by:null}); render()`);
await sleep(300); await shot("10-refusal-line");
// Seeding and failed rows come from the daemon's timeline status; stub the list to see them rendered.
await js(`window.fetch=(u,o)=>String(u).endsWith('api/timelines')?Promise.resolve(new Response(JSON.stringify({timelines:[{timeline:'t1',status:'seeding',title:'Zyphos, a long first evening',current:true,createdAt:new Date().toISOString()},{timeline:'t2',status:'failed',reason:'the storyteller was unavailable',title:'Delvehold',createdAt:new Date().toISOString()},{timeline:'t3',status:'ready',parent:'t0',title:'Ashfall',createdAt:new Date().toISOString()}]}),{status:200})):Promise.reject(new Error('stub'));`);
await js("listView()"); await sleep(500); await shot("11-worlds-seeding-failed-ready");
await js("openTimeline('t1')"); await sleep(500); await shot("12-seeding-progress");
ws.close(); proc.kill();
