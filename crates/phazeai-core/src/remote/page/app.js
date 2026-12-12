// Phaze Remote: the phone side of `phazeai remote`.
// Everything the agent sends is put on the page with textContent, never as
// HTML, so its output can't run code here.
"use strict";

const TOKEN_KEY = "phaze-remote-token";
const $ = (id) => document.getElementById(id);

let token = null;
try { token = localStorage.getItem(TOKEN_KEY); } catch (_) { /* private mode */ }
let since = 0;
let busy = false;
let agentBubble = null; // the reply being streamed into
let polling = false;

function setStatus(kind, text) {
  const el = $("status");
  el.className = "status " + kind;
  el.textContent = text;
}

function showPair(message) {
  $("session").hidden = true;
  $("pair").hidden = false;
  $("pair-error").textContent = message || "";
  setStatus("offline", "Not paired");
  $("pair-code").focus();
}

function showSession() {
  $("pair").hidden = true;
  $("session").hidden = false;
}

function saveToken(t) {
  token = t;
  try {
    if (t) localStorage.setItem(TOKEN_KEY, t); else localStorage.removeItem(TOKEN_KEY);
  } catch (_) { /* private mode: paired until the page closes */ }
}

async function api(method, path, body) {
  const opts = { method, headers: {}, cache: "no-store" };
  if (token) opts.headers["Authorization"] = "Bearer " + token;
  if (body !== undefined) {
    opts.headers["Content-Type"] = "application/json";
    opts.body = JSON.stringify(body);
  }
  const res = await fetch(path, opts);
  let data = {};
  try { data = await res.json(); } catch (_) { /* empty body */ }
  if (res.status === 401) {
    saveToken(null);
    showPair("This phone needs pairing again.");
    throw new Error("unpaired");
  }
  return { status: res.status, data };
}

function scrollDown() {
  const log = $("log");
  log.scrollTop = log.scrollHeight;
}

function add(cls, text) {
  const el = document.createElement("div");
  el.className = cls;
  el.textContent = text;
  $("log").appendChild(el);
  scrollDown();
  return el;
}

function setBusy(value) {
  busy = value;
  $("stop").disabled = !busy;
  $("send").disabled = busy;
  setStatus(busy ? "busy" : "idle", busy ? "Working…" : "Ready");
}

function approvalCard(ev) {
  const card = document.createElement("div");
  card.className = "approval";
  card.dataset.id = String(ev.id);
  const risk = document.createElement("div");
  risk.className = "risk";
  risk.textContent = ev.risk || "asks first";
  const call = document.createElement("div");
  call.className = "call";
  call.textContent = ev.call || ev.tool;
  const row = document.createElement("div");
  row.className = "row";
  const deny = document.createElement("button");
  deny.className = "deny";
  deny.textContent = "Deny";
  const allow = document.createElement("button");
  allow.textContent = "Allow";
  const answer = async (yes) => {
    allow.disabled = deny.disabled = true;
    try { await api("POST", "/api/approve", { id: ev.id, allow: yes }); } catch (_) { /* shown by poll */ }
  };
  deny.addEventListener("click", () => answer(false));
  allow.addEventListener("click", () => answer(true));
  row.append(deny, allow);
  card.append(risk, call, row);
  $("approvals").appendChild(card);
  if (navigator.vibrate) navigator.vibrate(120);
}

function closeApproval(id, allowed, call) {
  const card = document.querySelector('.approval[data-id="' + Number(id) + '"]');
  const text = card ? card.querySelector(".call").textContent : call;
  if (card) card.remove();
  add("tool" + (allowed ? "" : " fail"), (allowed ? "✓ allowed " : "✗ denied ") + (text || ""));
}

function handle(ev) {
  switch (ev.type) {
    case "prompt":
      agentBubble = null;
      add("msg user", ev.text);
      break;
    case "text":
      if (!agentBubble) agentBubble = add("msg agent", "");
      agentBubble.textContent += ev.text;
      scrollDown();
      break;
    case "tool_start":
      agentBubble = null;
      add("tool", "▸ " + ev.name);
      break;
    case "tool_result":
      add("tool" + (ev.ok ? "" : " fail"), (ev.ok ? "  ✓ " : "  ✗ ") + ev.name + (ev.summary ? ": " + ev.summary : ""));
      break;
    case "approval":
      approvalCard(ev);
      break;
    case "approval_done":
      closeApproval(ev.id, ev.allowed);
      break;
    case "note":
      add("note", ev.text);
      break;
    case "error":
      add("note bad", ev.message);
      break;
    case "stopping":
      add("note", "Stopping…");
      break;
    case "pair_failed":
      add("note bad", "Someone typed a wrong pairing code (" + ev.left + " tries left).");
      break;
    case "done":
      agentBubble = null;
      if (ev.stopped) add("note", "Stopped.");
      else if (!ev.ok) add("note bad", ev.error || "The request stopped with the error above.");
      else add("note", "Done · " + (ev.input_tokens || 0).toLocaleString() + " in, " + (ev.output_tokens || 0).toLocaleString() + " out");
      break;
    case "state":
      setBusy(!!ev.busy);
      break;
  }
}

async function poll() {
  if (polling) return;
  polling = true;
  let failures = 0;
  while (token) {
    try {
      const { status, data } = await api("GET", "/api/events?since=" + since);
      if (status !== 200) throw new Error("status " + status);
      failures = 0;
      if (data.next < since) {
        // The computer restarted the session: start the page over.
        $("log").textContent = "";
        $("approvals").textContent = "";
        since = 0;
        continue;
      }
      if (data.gap) add("note", "Some earlier messages were too old to show.");
      for (const ev of data.events) handle(ev);
      since = data.next;
      setBusy(!!data.busy);
    } catch (e) {
      if (e.message === "unpaired") break;
      failures += 1;
      setStatus("offline", "Can't reach the computer");
      await new Promise((r) => setTimeout(r, Math.min(15000, 1000 * failures)));
    }
  }
  polling = false;
}

$("pair-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const code = $("pair-code").value;
  try {
    const { status, data } = await api("POST", "/api/pair", { code });
    if (status === 200 && data.token) {
      saveToken(data.token);
      $("pair-code").value = "";
      start();
    } else {
      $("pair-error").textContent = data.error + (data.left !== undefined ? " " + data.left + " tries left." : "");
    }
  } catch (_) {
    $("pair-error").textContent = "Can't reach the computer.";
  }
});

$("prompt-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const text = $("prompt").value.trim();
  if (!text || busy) return;
  $("send").disabled = true;
  try {
    const { status, data } = await api("POST", "/api/prompt", { text });
    if (status === 202) $("prompt").value = "";
    else add("note bad", data.error || "Couldn't send that.");
  } catch (_) {
    add("note bad", "Can't reach the computer.");
  } finally {
    $("send").disabled = busy;
  }
});

$("prompt").addEventListener("keydown", (e) => {
  if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
    e.preventDefault();
    $("prompt-form").requestSubmit();
  }
});

$("stop").addEventListener("click", async () => {
  $("stop").disabled = true;
  try { await api("POST", "/api/stop", {}); } catch (_) { /* shown by poll */ }
});

function start() {
  showSession();
  setStatus("idle", "Connecting…");
  poll();
}

if (token) start(); else showPair();
