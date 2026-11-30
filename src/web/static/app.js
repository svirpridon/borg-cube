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

async function login() {
  try {
    const o = await post("/login/options");
    const cred = await navigator.credentials.get({ publicKey: {
      challenge: unb64(o.challenge),
      rpId: o.rpId,
      allowCredentials: o.allow.map((id) => ({ type: "public-key", id: unb64(id) })),
      userVerification: "preferred",
      timeout: 120000,
    }});
    await post("/login/verify", {
      id: cred.id,
      clientDataJSON: b64(cred.response.clientDataJSON),
      authenticatorData: b64(cred.response.authenticatorData),
      signature: b64(cred.response.signature),
    });
    location.href = "/";
  } catch (e) { say(e.message); }
}

async function register(prefix, token) {
  try {
    const name = document.getElementById("name").value;
    const o = await post(prefix + "/options", { token });
    const cred = await navigator.credentials.create({ publicKey: {
      challenge: unb64(o.challenge),
      rp: { id: o.rpId, name: "borg-cube" },
      user: { id: unb64(o.userId), name: "borg-cube: " + name, displayName: "borg-cube: " + name },
      pubKeyCredParams: [{ type: "public-key", alg: -7 }, { type: "public-key", alg: -8 }],
      excludeCredentials: o.exclude.map((id) => ({ type: "public-key", id: unb64(id) })),
      authenticatorSelection: { residentKey: "preferred", userVerification: "preferred" },
      attestation: "none",
      timeout: 120000,
    }});
    const r = await post(prefix + "/verify", {
      token, name,
      clientDataJSON: b64(cred.response.clientDataJSON),
      attestationObject: b64(cred.response.attestationObject),
    });
    const pre = document.getElementById("snippet");
    pre.textContent = r.snippet;
    pre.hidden = false;
    say("Registered. Add this to the config file:");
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
