// Presentation only. The daemon owns every command and every fact; this page
// shows what the API returns and sends what the player types. The only state it
// keeps on the device is the unsent draft, the text size and the theme. The
// scrollback is the server's turn log, loaded on open and paged on scroll-up,
// so a reload or another device shows the same story.
"use strict";

const $view = document.getElementById("view");
const LS = {
  get(k) { try { return localStorage.getItem(k); } catch { return null; } },
  set(k, v) { try { if (v === null || v === "") localStorage.removeItem(k); else localStorage.setItem(k, v); } catch { /* storage may be blocked */ } },
};
const uuid = () => (crypto.randomUUID ? crypto.randomUUID()
  : "10000000-1000-4000-8000-100000000000".replace(/[018]/g, (c) => (c ^ crypto.getRandomValues(new Uint8Array(1))[0] & 15 >> c / 4).toString(16)));

function el(tag, attrs, ...kids) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (k === "class") node.className = v;
    else if (k.startsWith("on")) node.addEventListener(k.slice(2), v);
    else if (v === true) node.setAttribute(k, "");
    else if (v !== false && v != null) node.setAttribute(k, v);
  }
  for (const kid of kids.flat()) if (kid != null) node.append(kid);
  return node;
}

async function api(path, options) {
  let response;
  try {
    response = await fetch("api/" + path, { credentials: "same-origin", ...options,
      headers: options && options.body ? { "content-type": "application/json" } : undefined });
  } catch {
    return { status: 0, body: { error: "The server could not be reached." } };
  }
  let body = null;
  try { body = await response.json(); } catch { body = null; }
  return { status: response.status, body: body || {} };
}
const post = (path, body) => api(path, { method: "POST", body: JSON.stringify(body) });

// ---- text size and theme -------------------------------------------------
const root = document.documentElement;
function applySize(rem) { root.style.setProperty("--fs", rem + "rem"); LS.set("fs", String(rem)); }
const savedSize = parseFloat(LS.get("fs"));
if (savedSize >= 0.9 && savedSize <= 1.9) root.style.setProperty("--fs", savedSize + "rem");
function currentSize() { return parseFloat(getComputedStyle(root).getPropertyValue("--fs")) || 1.125; }
document.getElementById("smaller").onclick = () => applySize(Math.max(0.9, +(currentSize() - 0.1).toFixed(2)));
document.getElementById("larger").onclick = () => applySize(Math.min(1.9, +(currentSize() + 0.1).toFixed(2)));
function applyTheme(name) {
  if (name === "light" || name === "dark") root.dataset.theme = name; else delete root.dataset.theme;
}
applyTheme(LS.get("theme"));
document.getElementById("theme").onclick = () => {
  const next = root.dataset.theme === "light" ? "dark" : "light";
  applyTheme(next); LS.set("theme", next);
};

// ---- state ---------------------------------------------------------------
const S = { me: null, timeline: null, history: [], older: null, live: null, echo: null, keyed: null, tailTried: null, stream: null, poll: null, signIn: null };

function stopLive() {
  if (S.stream) { S.stream.close(); S.stream = null; }
  if (S.poll) { clearTimeout(S.poll); S.poll = null; }
}
function show(...nodes) { document.querySelector(".compose")?.remove(); $view.replaceChildren(...nodes.flat()); window.scrollTo(0, 0); }
function inviteFromHash() {
  const m = /(?:^#|&)invite=([A-Za-z0-9_\-]{8,200})/.exec(location.hash);
  return m ? m[1] : "";
}

async function boot() {
  stopLive();
  const { status, body } = await api("me");
  if (status !== 200) return show(el("h1", {}, "Ghostlight"), errorLine(body.error || "The server answered with an error (" + status + ")."), retryButton(boot));
  S.me = body;
  document.getElementById("signout").hidden = !body.signedIn;
  if (!body.signedIn) return signInView();
  if (body.currentTimeline) return openTimeline(body.currentTimeline);
  return listView();
}
function errorLine(text) { return el("p", { class: "line", role: "alert" }, text); }
function retryButton(fn) { return el("button", { class: "btn", type: "button", onclick: fn }, "Try again"); }

// ---- sign in -------------------------------------------------------------
function signInView(message) {
  stopLive();
  const providers = (S.me && S.me.providers) || [];
  const invite = el("input", { type: "text", id: "invite", autocomplete: "off", autocapitalize: "off", spellcheck: "false", value: inviteFromHash() });
  const out = el("div", {});
  if (message) out.append(errorLine(message));
  const buttons = providers.map((name) => el("button", { class: "btn wide gap", type: "button", onclick: () => beginSignIn(name, invite.value.trim(), out) },
    "Sign in with " + name[0].toUpperCase() + name.slice(1)));
  show(el("h1", {}, "Sign in"),
    el("p", { class: "note" }, "Only people on the allowlist can play. A first sign-in needs the invite you were given; after that, signing in is enough."),
    el("div", { class: "card" },
      el("label", { for: "invite" }, "Invite (first time only)"), invite,
      el("p", { class: "small" }, "A link that ends in #invite=… fills this in."),
      providers.length ? buttons : el("p", { class: "line" }, "This server offers no sign-in provider.")),
    out);
  if (S.signIn && S.signIn.until > Date.now()) resumeSignIn(out, invite);
}

async function beginSignIn(provider, invite, out) {
  out.replaceChildren(el("p", { class: "note pulse" }, "Asking " + provider + " for a sign-in"));
  const { status, body } = await post("auth/begin", invite ? { key: uuid(), provider, invite } : { key: uuid(), provider });
  if (status !== 200) return out.replaceChildren(errorLine(body.error || "Sign-in could not begin (" + status + ")."));
  let target = null;
  try {
    const url = new URL(body.url, location.href);
    if ((body.allowedOrigins || []).includes(url.origin) && url.protocol === "https:") target = url.href;
  } catch { target = null; }
  if (!target) return out.replaceChildren(errorLine("The sign-in address was not one this page will open."));
  S.signIn = { handle: body.handle, target, until: Date.now() + 9 * 60 * 1000 };
  window.open(target, "_blank", "noopener");
  resumeSignIn(out);
}

async function resumeSignIn(out) {
  const attempt = S.signIn;
  out.replaceChildren(
    el("p", { class: "note pulse" }, "Waiting for you to finish signing in on the other tab."),
    el("p", {}, el("a", { href: attempt.target, target: "_blank", rel: "noopener noreferrer" }, "Open the sign-in page again")));
  while (S.signIn === attempt && Date.now() < attempt.until) {
    await new Promise((r) => setTimeout(r, 2500));
    if (S.signIn !== attempt) return;
    const { status, body } = await post("auth/complete", { handle: attempt.handle, key: uuid() });
    if (status === 202) continue;
    S.signIn = null;
    if (status === 200 && body.status === "authenticated") { history.replaceState(null, "", location.pathname); return boot(); }
    if (status === 429) return out.replaceChildren(errorLine(body.error || "Too many attempts; wait a minute."));
    return out.replaceChildren(errorLine(body.error || "Sign-in was refused (" + status + ")."));
  }
  if (S.signIn === attempt) { S.signIn = null; out.replaceChildren(errorLine("The sign-in expired. Start again.")); }
}

document.getElementById("signout").onclick = async () => {
  stopLive();
  const { status, body } = await post("auth/logout", {});
  if (status !== 200) return show(errorLine(body.error || "Sign-out was not confirmed."), retryButton(boot));
  S.history = []; S.timeline = null;
  boot();
};
document.getElementById("home").onclick = () => { if (S.me && S.me.signedIn) listView(); };

// ---- timelines -----------------------------------------------------------
async function listView() {
  stopLive();
  S.timeline = null;
  const { status, body } = await api("timelines");
  if (status === 401) return boot();
  if (status !== 200) return show(el("h1", {}, "Your worlds"), errorLine(body.error || "Could not list your worlds."), retryButton(listView));
  const rows = body.timelines || [];
  const seeding = rows.some((r) => r.status === "seeding");
  show(el("h1", {}, "Your worlds"),
    el("button", { class: "btn wide", type: "button", onclick: beginView }, "Begin a new world"),
    rows.length ? rows.map(timelineRow) : el("p", { class: "note" }, "No worlds yet."),
    el("p", { class: "small" }, "Each fork of a world is its own timeline. Older timelines stay."));
  if (seeding) S.poll = setTimeout(listView, 4000);
}
function timelineRow(row) {
  const when = row.createdAt ? new Date(row.createdAt).toLocaleString() : "";
  return el("button", { class: "tl" + (row.current ? " current" : ""), type: "button", onclick: () => openTimeline(row.timeline) },
    el("span", { class: "t" }, row.title || "Untitled"),
    el("span", { class: "chip " + row.status }, row.status), " ",
    row.parent ? el("span", { class: "small" }, " fork") : "",
    el("span", { class: "small blk" }, (row.current ? "Current. " : "") + when),
    row.status === "failed" ? el("span", { class: "small blk bad" }, row.reason || "Seeding failed.") : "");
}

// ---- begin ---------------------------------------------------------------
let beginKey = null;
async function beginView() {
  stopLive();
  beginKey = beginKey || uuid();
  const { status, body } = await api("vaults");
  if (status === 401) return boot();
  const vaults = status === 200 ? body.vaults || [] : [];
  const msg = el("div", {});
  if (status !== 200) msg.append(errorLine(body.error || "The lore list could not be read."));
  const lenses = status === 200 ? body.lenses || [] : [];
  let vault = vaults.length ? vaults[0].name : "";
  let era = null;
  // The era picker follows the vault choice; a vault with one era offers none.
  const eraBox = el("div", {});
  const drawEras = () => {
    const chosen = vaults.find((v) => v.name === vault);
    era = chosen ? chosen.default_era : null;
    eraBox.replaceChildren(...(chosen && chosen.eras.length > 1 ? [el("label", {}, "Era"),
      ...chosen.eras.map((e) => el("label", { class: "choice" },
        el("input", { type: "radio", name: "era", value: e.id, checked: e.id === era, onchange: () => { era = e.id; } }),
        el("span", {}, e.label, el("span", { class: "small blk" }, e.description))))] : []));
  };
  const choices = vaults.map((v, i) => el("label", { class: "choice" },
    el("input", { type: "radio", name: "vault", value: v.name, checked: i === 0, onchange: () => { vault = v.name; drawEras(); } }), v.name));
  drawEras();
  // Each lens weighs what the world reaches for: 0 never, 5 most.
  const weights = Object.fromEntries(lenses.map((l) => [l.id, 1]));
  const lensRows = lenses.map((l) => {
    const shown = el("span", { class: "n", "aria-live": "polite" }, "1");
    const step = (by) => { weights[l.id] = Math.max(0, Math.min(5, weights[l.id] + by)); shown.textContent = String(weights[l.id]); };
    return el("div", { class: "lens" },
      el("span", { class: "what" }, el("b", {}, l.name), el("span", { class: "small blk" }, l.reaches_for)),
      el("button", { class: "step", type: "button", "aria-label": "Less " + l.name, onclick: () => step(-1) }, "−"), shown,
      el("button", { class: "step", type: "button", "aria-label": "More " + l.name, onclick: () => step(1) }, "+"));
  });
  const title = el("input", { type: "text", id: "title", autocomplete: "off", value: LS.get("begin-title") || "" });
  const name = el("input", { type: "text", id: "name", autocomplete: "off", value: LS.get("begin-name") || "" });
  const brief = el("textarea", { id: "brief", rows: "3" });
  const go = el("button", { class: "btn wide gap", type: "button" }, "Begin");
  go.onclick = async () => {
    if (!title.value.trim() || !name.value.trim()) return msg.replaceChildren(errorLine("A world needs a title and your name in it."));
    go.disabled = true; msg.replaceChildren(el("p", { class: "note pulse" }, "Starting the world"));
    const { status: s, body: b } = await post("begin", { key: beginKey, title: title.value.trim(), name: name.value.trim(), brief: brief.value.trim() || null, vault: vault || null, era: vault ? era : null, lenses: lenses.length ? weights : null });
    go.disabled = false;
    if (s === 200) { beginKey = null; LS.set("begin-title", title.value.trim()); LS.set("begin-name", name.value.trim()); return openTimeline(b.timeline); }
    const unknown = b.outcome === "unknown" || s === 0;
    msg.replaceChildren(errorLine((b.error || "The world could not begin (" + s + ").") + (b.step ? " (step: " + b.step + ")" : "")
      + (unknown ? " The outcome is unknown: check Your worlds before beginning again. Pressing Begin again is safe; it carries the same request key." : "")));
  };
  show(el("h1", {}, "Begin a world"),
    el("label", {}, "1. Lore"),
    vaults.length ? choices : el("p", { class: "line info" }, "No vault has been imported on this server, so a world would start with no lore. Ask the host to import one."),
    eraBox,
    el("label", { for: "title" }, "2. Name the world"), title,
    el("label", { for: "name" }, "3. What you are called in it"), name,
    el("label", { for: "brief" }, "4. Anything the storyteller should know (optional)"), brief,
    lenses.length ? [el("label", {}, "5. What the world reaches for"), ...lensRows] : "",
    go, msg,
    el("p", { class: "small" }, "A world seeded from lore takes a few minutes. You can leave this page; it carries on."));
}

// ---- play ----------------------------------------------------------------
// The scrollback is the server's turn log: S.history holds the entries fetched
// so far (oldest first), S.live the open turn's view from the stream. Nothing
// here is kept on the device but the unsent draft.
async function openTimeline(id) {
  stopLive();
  S.timeline = id; S.history = []; S.older = null; S.live = null; S.echo = null; S.keyed = null; S.tailTried = null;
  const { status, body } = await api("timelines");
  if (status !== 200) return show(errorLine(body.error || "Could not open that world."), retryButton(() => openTimeline(id)));
  const row = (body.timelines || []).find((r) => r.timeline === id);
  if (!row) return listView();
  if (row.status === "seeding") {
    show(el("h1", {}, row.title), el("p", { class: "status pulse" }, "Seeding the world from the lore"),
      el("div", { class: "bar2" }, el("i", {})),
      el("p", { class: "note" }, "Elaborators are writing the people and places. You can leave and come back; this updates by itself."));
    S.poll = setTimeout(() => openTimeline(id), 4000);
    return;
  }
  if (row.status === "failed") {
    return show(el("h1", {}, row.title), errorLine("Seeding failed: " + (row.reason || "no reason was recorded.")),
      el("button", { class: "btn", type: "button", onclick: beginView }, "Begin another world"));
  }
  playView(row);
}

let $log, $status, $text, $send, $retryRow, $older;
async function playView(row) {
  const id = S.timeline;
  $older = el("div", { class: "older small" });
  $log = el("div", { id: "log" });
  $status = el("p", { class: "status", role: "status" });
  $retryRow = el("div", { class: "row" });
  show(el("h1", {}, row.title), $older, $log, $status, $retryRow);
  $text = el("textarea", { id: "say", rows: "2", "aria-label": "What do you do?", placeholder: "What do you do? (Empty Send carries on an unfinished turn.)" });
  $text.value = LS.get("draft:" + id) || "";
  $text.addEventListener("input", () => LS.set("draft:" + id, $text.value));
  $send = el("button", { class: "btn", type: "button", onclick: () => send($text.value) }, "Send");
  document.body.append(el("div", { class: "compose" }, el("div", { class: "in" }, $text, el("div", { class: "row" }, $send,
    el("button", { class: "btn alt", type: "button", title: "Carry on an unfinished turn", onclick: () => send("") }, "Continue"))
  )));
  const ok = await loadHistory(null);
  if (S.timeline !== id) return;
  if (ok) window.scrollTo(0, document.documentElement.scrollHeight);
  connect();
}

// Reads one page of the log. `before` null reads the newest page and merges it
// into what is held; a number reads the page older than that entry.
async function loadHistory(before) {
  const id = S.timeline;
  const { status, body } = await api("history/" + encodeURIComponent(id) + (before ? "?before=" + before : ""));
  if (S.timeline !== id) return false;
  if (status !== 200) {
    $older.replaceChildren(errorLine(body.error || "The earlier turns could not be loaded."), retryButton(() => loadHistory(before)));
    return false;
  }
  const first = !S.history.length;
  const have = new Map(S.history.map((e) => [e.seq, e]));
  for (const entry of body.entries || []) have.set(entry.seq, entry);
  S.history = [...have.values()].sort((a, b) => a.seq - b.seq);
  // Only a read at the old edge moves the edge; a refresh of the newest page leaves it.
  if (before || first) S.older = body.older;
  render();
  return true;
}

let loadingOlder = false;
window.addEventListener("scroll", async () => {
  if (!S.timeline || !$log || !S.older || loadingOlder || window.scrollY > 160) return;
  loadingOlder = true;
  const height = document.documentElement.scrollHeight;
  if (await loadHistory(S.older)) window.scrollTo(0, window.scrollY + document.documentElement.scrollHeight - height);
  loadingOlder = false;
}, { passive: true });

function connect() {
  const id = S.timeline;
  if (S.stream) S.stream.close();
  const stream = new EventSource("api/turn/" + encodeURIComponent(id) + "/stream");
  S.stream = stream;
  stream.addEventListener("turn", (event) => { if (S.timeline === id) { try { onTurn(JSON.parse(event.data)); } catch { /* ignore a torn event */ } } });
  stream.onerror = () => { if (S.timeline === id && $status) $status.textContent = "Reconnecting…"; };
}
document.addEventListener("visibilitychange", async () => {
  if (document.hidden || !S.timeline || !$log) return;
  const { status, body } = await api("turn/" + encodeURIComponent(S.timeline));
  if (status === 200 && body.timeline === S.timeline) onTurn(body);
  if (S.stream && S.stream.readyState === 2) connect();
});

// Whether the log already holds what the open turn shows.
function logged(turn) {
  return S.history.some((e) => e.turn_id === turn.id &&
    (turn.state === "awaiting_player" ? e.status === "asked" && turn.question && e.question === turn.question.text : e.status !== "asked"));
}

async function onTurn(view) {
  const turn = view.turn;
  S.live = turn;
  if (S.echo && (!turn || turn.revision !== S.echo.revision)) S.echo = null;
  render();
  if (turn && turn.state !== "running" && !logged(turn)) {
    const mark = turn.id + ":" + turn.revision;
    if (S.tailTried !== mark) { S.tailTried = mark; await loadHistory(null); }
  }
}

function render() {
  const nearBottom = window.innerHeight + window.scrollY >= document.documentElement.scrollHeight - 240;
  const turn = S.live;
  $older.replaceChildren(S.older ? el("button", { class: "btn alt", type: "button", onclick: () => loadHistory(S.older) }, "Load earlier turns") : "");
  const nodes = S.history.map(entryNode);
  const running = turn && turn.state === "running";
  if (running || S.echo) {
    const text = running ? turn.text : S.echo.text;
    nodes.push(el("section", { class: "turn" }, text ? el("p", { class: "you" }, text) : ""));
  }
  if (!nodes.length) nodes.push(el("p", { class: "note" }, "The world is ready. Say what you do."));
  $log.replaceChildren(...nodes);
  $retryRow.replaceChildren();
  $status.className = "status";
  $status.textContent = "";
  if (running) {
    if (turn.resolving) { $status.className = "status pulse"; $status.textContent = "The storyteller is resolving your turn"; }
    else $status.textContent = turn.continue_hint || "This turn is unfinished.";
  } else if (S.echo) {
    $status.className = "status pulse"; $status.textContent = "Sent";
  } else if (turn && turn.state === "awaiting_player") {
    $status.textContent = "The storyteller is waiting for your answer.";
  }
  const last = S.history[S.history.length - 1];
  if (last && !running && !S.echo && turn && logged(turn)) {
    if (last.status === "faulted" && !last.superseded_by) {
      $retryRow.append(
        el("button", { class: "btn", type: "button", onclick: () => send(last.text, last.seq) }, "Retry"),
        el("button", { class: "btn alt", type: "button", onclick: () => editAgain(last.text) }, "Edit and resend"));
    } else if (last.status === "refused") {
      $retryRow.append(el("button", { class: "btn alt", type: "button", onclick: () => editAgain(last.text) }, "Edit and resend"));
    }
  }
  if (nearBottom) window.scrollTo(0, document.documentElement.scrollHeight);
}

function entryNode(entry) {
  const parts = [];
  if (entry.text) parts.push(el("p", { class: "you" }, entry.text));
  if (entry.narration) parts.push(el("p", { class: "story" }, entry.narration));
  if (entry.refusal) parts.push(el("p", { class: "line", role: "alert" }, entry.refusal));
  if (entry.fault) parts.push(el("p", { class: "line", role: "alert" }, entry.fault));
  if (entry.superseded_by) parts.push(el("p", { class: "small" }, "Sent again below."));
  if (entry.question) parts.push(el("div", { class: "ask" }, el("strong", {}, "The storyteller asks"), el("p", { class: "story" }, entry.question)));
  return el("section", { class: "turn" }, parts);
}

function editAgain(text) { $text.value = text; LS.set("draft:" + S.timeline, text); $text.focus(); }

async function send(text, retryOf) {
  if (!S.timeline) return;
  const turn = S.live;
  const answers = turn && turn.state === "awaiting_player" && turn.question ? turn.question.token : null;
  // The same text resent after a lost reply reuses its key, so it cannot play twice.
  if (!S.keyed || S.keyed.text !== text || retryOf) S.keyed = { text, key: uuid() };
  $send.disabled = true;
  // The echo is placed before the request: the stream can deliver the new turn before the reply returns.
  if (text) { S.echo = { text, revision: turn ? turn.revision : null }; render(); }
  const { status, body } = await post("play", { timeline: S.timeline, key: S.keyed.key, text, answers, retry_of: retryOf || null });
  $send.disabled = false;
  if (status === 202 || status === 200) {
    S.keyed = null;
    $text.value = ""; LS.set("draft:" + S.timeline, "");
    if (!text) { $status.className = "status pulse"; $status.textContent = "Sent"; }
    return;
  }
  S.echo = null; render();
  $retryRow.replaceChildren(errorLine(status === 0 ? "The server could not be reached. Your text is kept; Send resends it safely." : (body.error || "The turn was refused (" + status + ").")));
}

boot();
