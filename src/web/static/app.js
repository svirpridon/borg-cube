// borg-cube web UI: passkey ceremonies and live updates. No build step.
"use strict";

const b64 = (buf) => btoa(String.fromCharCode(...new Uint8Array(buf)))
  .replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
const unb64 = (s) => Uint8Array.from(
  atob(s.replace(/-/g, "+").replace(/_/g, "/") + "===".slice((s.length + 3) % 4)),
  (c) => c.charCodeAt(0));

async function post(url, body) {
  const r = await fetch(url, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body || {}),
    credentials: "same-origin",
  });
  const j = await r.json().catch(() => ({ error: r.statusText }));
  if (!r.ok) throw new Error(j.error || r.statusText);
  return j;
}

function say(msg) {
  const s = document.getElementById("status");
  if (s) s.textContent = msg;
}

// webauthn-rs sends binary fields base64url-encoded; the browser API
// wants ArrayBuffers, and its answer goes back the same way.
function withBuffers(pk) {
  pk.challenge = unb64(pk.challenge);
  if (pk.user) pk.user.id = unb64(pk.user.id);
  for (const c of pk.excludeCredentials || []) c.id = unb64(c.id);
  for (const c of pk.allowCredentials || []) c.id = unb64(c.id);
  return pk;
}

function asJson(cred) {
  const r = cred.response;
  const response = { clientDataJSON: b64(r.clientDataJSON) };
  if (r.attestationObject) response.attestationObject = b64(r.attestationObject);
  if (r.authenticatorData) {
    response.authenticatorData = b64(r.authenticatorData);
    response.signature = b64(r.signature);
    response.userHandle = r.userHandle ? b64(r.userHandle) : null;
  }
  return { id: cred.id, rawId: b64(cred.rawId), type: cred.type, response,
           extensions: cred.getClientExtensionResults() };
}

async function login() {
  try {
    const o = await post("/login/options");
    const cred = await navigator.credentials.get({ publicKey: withBuffers(o.publicKey) });
    await post("/login/verify", { ceremony: o.ceremony, credential: asJson(cred) });
    location.href = "/";
  } catch (e) { say(e.message); }
}

async function register(prefix, token) {
  try {
    const name = document.getElementById("name").value;
    const o = await post(prefix + "/options", { token, name });
    const cred = await navigator.credentials.create({ publicKey: withBuffers(o.publicKey) });
    await post(prefix + "/verify",
               { token, name, ceremony: o.ceremony, credential: asJson(cred) });
    if (prefix === "/setup") { location.href = "/login"; return; }
    say("Registered.");
    document.getElementById("status").className = "";
  } catch (e) { say(e.message); }
}

// Live pages: re-render <main> when the daemon reports a change; on a run
// page, append its log lines as they come.
function live() {
  const page = document.body.dataset.page;
  const run = document.body.dataset.run;
  if (page !== "live" && page !== "run") return;
  let timer = null;
  const refresh = () => {
    clearTimeout(timer);
    timer = setTimeout(async () => {
      const r = await fetch(location.pathname, { credentials: "same-origin" });
      if (!r.ok) return;
      const doc = new DOMParser().parseFromString(await r.text(), "text/html");
      const fresh = doc.getElementById("main");
      if (fresh) document.getElementById("main").replaceChildren(...fresh.childNodes);
    }, 400);
  };
  let seen = Number(document.body.dataset.lines || 0);
  const es = new EventSource("/events");
  es.onmessage = (m) => {
    const ev = JSON.parse(m.data);
    if (ev.LogLine) {
      if (run && ev.LogLine.run === run && ev.LogLine.n > seen) {
        seen = ev.LogLine.n;
        const log = document.getElementById("log");
        if (log) log.textContent += ev.LogLine.text + "\n";
      }
      return;
    }
    if (ev.State) return;
    if (run && ev.RunFinished && ev.RunFinished.id !== run) return;
    if (run && ev.RunStarted && ev.RunStarted.id !== run) return;
    refresh();
  };
}

document.addEventListener("DOMContentLoaded", () => {
  const l = document.getElementById("login");
  if (l) l.addEventListener("click", login);
  const r = document.getElementById("register");
  if (r) {
    const page = document.body.dataset.page;
    const token = location.hash.slice(1);
    r.addEventListener("click", () => register(page === "setup" ? "/setup" : "/passkeys", token));
  }
  live();
});

// Forms with data-confirm (deleting a run) ask first. Delegated, so it
// also covers rows a live refresh puts in.
document.addEventListener("submit", (e) => {
  const msg = e.target.dataset && e.target.dataset.confirm;
  if (msg && !confirm(msg)) e.preventDefault();
});
