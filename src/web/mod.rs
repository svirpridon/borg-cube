//! The web UI (PLAN.md "Web UI"): server-rendered pages, a little
//! vanilla JS, live updates over server-sent events, passkey login. Every
//! action is a `Request` handled by the daemon, exactly as the CLI sends it.

pub mod webauthn;

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::{Form, Json, Request as HttpRequest, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::config::Config;
use crate::daemon::{Daemon, now};
use crate::ipc::{self, Request};
use crate::paths;

mod pages;

/// The setup token is valid this long (and only until a passkey is
/// configured).
const SETUP_TTL: u64 = 3600;
const CHALLENGE_TTL: u64 = 300;
const SESSION_IDLE: u64 = 24 * 3600;
const SESSION_MAX: u64 = 7 * 24 * 3600;
const COOKIE: &str = "bc_session";

struct Setup {
    token: String,
    issued: u64,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Ceremony {
    Register,
    Login,
}

pub struct WebState {
    setup: Mutex<Option<Setup>>,
    challenges: Mutex<HashMap<String, (Ceremony, u64)>>,
}

fn new_setup() -> Setup {
    Setup {
        token: webauthn::b64(&webauthn::random::<32>()),
        issued: now(),
    }
}

/// The RP ID: the origin's host, without scheme or port.
pub fn rp_id(origin: &str) -> String {
    let rest = origin.split_once("://").map(|(_, r)| r).unwrap_or(origin);
    let host = rest.split('/').next().unwrap_or("");
    match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or("").to_string(),
        None => host.split(':').next().unwrap_or("").to_string(),
    }
}

/// Compare without an early exit on the first differing byte.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

impl WebState {
    pub fn new(cfg: &Config) -> WebState {
        WebState {
            setup: Mutex::new(cfg.web.passkeys.is_empty().then(new_setup)),
            challenges: Mutex::default(),
        }
    }

    fn setup_link(cfg: &Config, s: &Setup) -> String {
        format!("{}/setup#{}", cfg.web.origin.trim_end_matches('/'), s.token)
    }

    pub fn announce_setup(&self, cfg: &Config) {
        if let Some(s) = &*self.setup.lock().expect("lock") {
            info!(
                "SETUP: open {} to register a passkey (valid for {} minutes, or until a passkey is in the config)",
                Self::setup_link(cfg, s),
                SETUP_TTL / 60
            );
        }
    }

    /// After a reload: a configured passkey ends setup mode; removing all
    /// of them starts it again with a fresh token.
    pub fn config_changed(&self, cfg: &Config) {
        let mut s = self.setup.lock().expect("lock");
        if !cfg.web.passkeys.is_empty() {
            if s.take().is_some() {
                info!("a passkey is configured: setup mode ends");
            }
        } else if s.is_none() {
            *s = Some(new_setup());
            drop(s);
            self.announce_setup(cfg);
        }
    }

    /// `msg setup-url`: the current link, or a fresh one if it expired.
    pub fn setup_url(&self, cfg: &Config) -> Result<String, String> {
        if !cfg.web.passkeys.is_empty() {
            return Err(
                "not in setup mode: a passkey is configured (log in, then add more under Passkeys)"
                    .into(),
            );
        }
        let mut s = self.setup.lock().expect("lock");
        if s.as_ref().is_none_or(|s| now() > s.issued + SETUP_TTL) {
            *s = Some(new_setup());
        }
        Ok(Self::setup_link(cfg, s.as_ref().expect("set")))
    }

    fn setup_token_ok(&self, cfg: &Config, token: &str) -> bool {
        cfg.web.passkeys.is_empty()
            && self
                .setup
                .lock()
                .expect("lock")
                .as_ref()
                .is_some_and(|s| now() <= s.issued + SETUP_TTL && same(&s.token, token))
    }

    fn challenge(&self, c: Ceremony) -> String {
        let ch = webauthn::b64(&webauthn::random::<32>());
        let mut m = self.challenges.lock().expect("lock");
        let t = now();
        m.retain(|_, (_, exp)| *exp > t);
        if m.len() < 1000 {
            m.insert(ch.clone(), (c, t + CHALLENGE_TTL));
        }
        ch
    }

    /// Single use: a challenge is gone once checked.
    fn take_challenge(&self, ch: &str, c: Ceremony) -> bool {
        matches!(
            self.challenges.lock().expect("lock").remove(ch),
            Some((kind, exp)) if kind == c && exp >= now()
        )
    }

    #[cfg(test)]
    fn expire_setup(&self) {
        if let Some(s) = &mut *self.setup.lock().expect("lock") {
            s.issued = 0;
        }
    }
}

// ---------------------------------------------------------------- server

pub async fn start(d: Arc<Daemon>) -> Result<JoinHandle<()>, String> {
    let addr = paths::web_addr();
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("web listener {addr}: {e}"))?;
    d.web_bound.store(true, Ordering::SeqCst);
    info!(%addr, origin = %d.config().web.origin, "web UI listening");
    let app = router(d);
    Ok(tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            warn!("web server: {e}");
        }
    }))
}

pub fn router(d: Arc<Daemon>) -> Router {
    Router::new()
        .route("/", get(pages::dashboard))
        .route("/runs", get(pages::runs))
        .route("/runs/{id}", get(pages::run))
        .route("/repos/{repo}", get(pages::repo))
        .route("/passkeys/new", get(pages::passkey_new))
        .route("/login", get(pages::login))
        .route("/setup", get(pages::setup))
        .route("/events", get(events))
        .route("/action", post(action))
        .route("/logout", post(logout))
        .route("/login/options", post(login_options))
        .route("/login/verify", post(login_verify))
        .route("/setup/options", post(setup_options))
        .route("/setup/verify", post(setup_verify))
        .route("/passkeys/options", post(passkey_options))
        .route("/passkeys/verify", post(passkey_verify))
        .route("/static/app.js", get(pages::app_js))
        .route("/static/style.css", get(pages::style_css))
        .layer(middleware::from_fn_with_state(d.clone(), guard))
        .with_state(d)
}

fn is_public(path: &str) -> bool {
    path == "/login"
        || path.starts_with("/login/")
        || path == "/setup"
        || path.starts_with("/setup/")
        || path.starts_with("/static/")
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_string())
}

fn session_hash(token: &str) -> String {
    webauthn::b64(&webauthn::sha256(token.as_bytes()))
}

pub(crate) fn logged_in(d: &Daemon, headers: &HeaderMap) -> bool {
    cookie(headers, COOKIE).is_some_and(|t| {
        d.db.session_check(&session_hash(&t), now(), SESSION_IDLE, SESSION_MAX)
            .unwrap_or(false)
    })
}

/// Every request: POSTs must come from the configured origin; everything
/// but login, setup and static files needs a session; security headers.
async fn guard(State(d): State<Arc<Daemon>>, req: HttpRequest, next: Next) -> Response {
    let cfg = d.config();
    let path = req.uri().path().to_string();
    if req.method() == Method::POST {
        let origin = req
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok());
        if origin != Some(cfg.web.origin.trim_end_matches('/')) {
            return (StatusCode::FORBIDDEN, "cross-origin request refused").into_response();
        }
    }
    if !is_public(&path) && !logged_in(&d, req.headers()) {
        return if req.method() == Method::GET {
            Redirect::to("/login").into_response()
        } else {
            (StatusCode::UNAUTHORIZED, "log in first").into_response()
        };
    }
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    for (k, v) in [
        ("cache-control", "no-store"),
        ("x-frame-options", "DENY"),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "same-origin"),
        (
            "content-security-policy",
            "default-src 'self'; script-src 'self'; style-src 'self'; frame-ancestors 'none'; form-action 'self'; base-uri 'none'",
        ),
    ] {
        h.insert(k, HeaderValue::from_static(v));
    }
    resp
}

// ---------------------------------------------------------------- passkeys

#[derive(Serialize)]
struct CreateOptions {
    challenge: String,
    #[serde(rename = "rpId")]
    rp_id: String,
    #[serde(rename = "userId")]
    user_id: String,
    exclude: Vec<String>,
}

#[derive(Serialize)]
struct GetOptions {
    challenge: String,
    #[serde(rename = "rpId")]
    rp_id: String,
    allow: Vec<String>,
}

#[derive(Deserialize)]
struct TokenBody {
    #[serde(default)]
    token: String,
}

#[derive(Deserialize)]
struct RegisterBody {
    #[serde(default)]
    token: String,
    #[serde(default)]
    name: String,
    #[serde(rename = "clientDataJSON")]
    client_data_json: String,
    #[serde(rename = "attestationObject")]
    attestation_object: String,
}

#[derive(Deserialize)]
struct LoginBody {
    id: String,
    #[serde(rename = "clientDataJSON")]
    client_data_json: String,
    #[serde(rename = "authenticatorData")]
    authenticator_data: String,
    signature: String,
}

fn bad(msg: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({"error": msg.into()})),
    )
        .into_response()
}

fn create_options(d: &Daemon) -> Json<CreateOptions> {
    let cfg = d.config();
    Json(CreateOptions {
        challenge: d.web.challenge(Ceremony::Register),
        rp_id: rp_id(&cfg.web.origin),
        user_id: webauthn::b64(&webauthn::random::<16>()),
        exclude: cfg
            .web
            .passkeys
            .iter()
            .map(|p| p.credential_id.clone())
            .collect(),
    })
}

/// A passkey name for the TOML: letters, digits and a little punctuation.
fn clean_name(n: &str) -> String {
    let s: String = n
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || " ._-".contains(*c))
        .take(40)
        .collect();
    let s = s.trim().to_string();
    if s.is_empty() { "passkey".into() } else { s }
}

fn finish_register(d: &Daemon, b: &RegisterBody) -> Response {
    let cfg = d.config();
    let origin = cfg.web.origin.trim_end_matches('/');
    let rp = rp_id(origin);
    let e = webauthn::Expect {
        kind: "webauthn.create",
        origin,
        rp_id: &rp,
    };
    let result = (|| {
        let cd = webauthn::unb64(&b.client_data_json)?;
        let ch = webauthn::client_data(&cd, &e)?;
        if !d.web.take_challenge(&ch, Ceremony::Register) {
            return Err("unknown or expired challenge; reload and try again".to_string());
        }
        webauthn::register(&webauthn::unb64(&b.attestation_object)?, &e)
    })();
    match result {
        Ok(r) => {
            let snippet = format!(
                "[[web.passkeys]]\nname          = \"{}\"\ncredential_id = \"{}\"\npublic_key    = \"{}\"\n",
                clean_name(&b.name),
                r.credential_id,
                r.public_key
            );
            info!(name = %clean_name(&b.name), "passkey registered; waiting for it to be added to the config");
            Json(serde_json::json!({ "snippet": snippet })).into_response()
        }
        Err(e) => bad(e),
    }
}

async fn setup_options(State(d): State<Arc<Daemon>>, Json(b): Json<TokenBody>) -> Response {
    if !d.web.setup_token_ok(&d.config(), &b.token) {
        return bad(
            "the setup link is invalid or expired (run `borg-cube msg setup-url` for a new one)",
        );
    }
    create_options(&d).into_response()
}

async fn setup_verify(State(d): State<Arc<Daemon>>, Json(b): Json<RegisterBody>) -> Response {
    if !d.web.setup_token_ok(&d.config(), &b.token) {
        return bad(
            "the setup link is invalid or expired (run `borg-cube msg setup-url` for a new one)",
        );
    }
    finish_register(&d, &b)
}

async fn passkey_options(State(d): State<Arc<Daemon>>) -> Response {
    create_options(&d).into_response()
}

async fn passkey_verify(State(d): State<Arc<Daemon>>, Json(b): Json<RegisterBody>) -> Response {
    finish_register(&d, &b)
}

async fn login_options(State(d): State<Arc<Daemon>>) -> Response {
    let cfg = d.config();
    if cfg.web.passkeys.is_empty() {
        return bad(
            "no passkey is configured yet: use the setup link from the log (or `borg-cube msg setup-url`)",
        );
    }
    Json(GetOptions {
        challenge: d.web.challenge(Ceremony::Login),
        rp_id: rp_id(&cfg.web.origin),
        allow: cfg
            .web
            .passkeys
            .iter()
            .map(|p| p.credential_id.clone())
            .collect(),
    })
    .into_response()
}

async fn login_verify(State(d): State<Arc<Daemon>>, Json(b): Json<LoginBody>) -> Response {
    let cfg = d.config();
    let origin = cfg.web.origin.trim_end_matches('/');
    let rp = rp_id(origin);
    let e = webauthn::Expect {
        kind: "webauthn.get",
        origin,
        rp_id: &rp,
    };
    let Some(pk) = cfg.web.passkeys.iter().find(|p| p.credential_id == b.id) else {
        return bad("unknown passkey");
    };
    let result = (|| {
        let cd = webauthn::unb64(&b.client_data_json)?;
        let ch = webauthn::client_data(&cd, &e)?;
        if !d.web.take_challenge(&ch, Ceremony::Login) {
            return Err("unknown or expired challenge; reload and try again".to_string());
        }
        let stored = d.db.passkey_counter(&pk.credential_id)?;
        webauthn::assert(
            &pk.public_key,
            &webauthn::unb64(&b.authenticator_data)?,
            &cd,
            &webauthn::unb64(&b.signature)?,
            stored,
            &e,
        )
    })();
    match result {
        Ok(count) => {
            if let Err(e) = d.db.set_passkey_counter(&pk.credential_id, count) {
                warn!("{e}");
            }
            let token = webauthn::b64(&webauthn::random::<32>());
            if let Err(e) = d.db.session_create(&session_hash(&token), now()) {
                return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response();
            }
            info!(passkey = %pk.name, "web login");
            let secure = if cfg.web.origin.starts_with("https://") {
                "; Secure"
            } else {
                ""
            };
            let c = format!(
                "{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={SESSION_MAX}{secure}"
            );
            (
                [(header::SET_COOKIE, c)],
                Json(serde_json::json!({ "ok": true })),
            )
                .into_response()
        }
        Err(e) => {
            warn!(passkey = %pk.name, "web login refused: {e}");
            bad(e)
        }
    }
}

async fn logout(State(d): State<Arc<Daemon>>, headers: HeaderMap) -> Response {
    if let Some(t) = cookie(&headers, COOKIE) {
        let _ = d.db.session_delete(&session_hash(&t));
    }
    (
        [(
            header::SET_COOKIE,
            format!("{COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"),
        )],
        Redirect::to("/login"),
    )
        .into_response()
}

// ---------------------------------------------------------------- actions

#[derive(Deserialize)]
struct ActionForm {
    action: String,
    #[serde(default)]
    host: String,
    #[serde(default)]
    repo: String,
    #[serde(default)]
    run: String,
    #[serde(default)]
    archive: String,
    #[serde(default, rename = "for")]
    duration: String,
    #[serde(default)]
    back: String,
}

fn opt(s: &str) -> Option<String> {
    (!s.trim().is_empty()).then(|| s.trim().to_string())
}

pub(crate) fn percent(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// A UI button: the same `Request` the CLI would send.
async fn action(State(d): State<Arc<Daemon>>, Form(f): Form<ActionForm>) -> Response {
    let req = match f.action.as_str() {
        "run" => Request::Run {
            host: f.host.clone(),
            repo: opt(&f.repo),
        },
        "cancel" => Request::Cancel { run: f.run.clone() },
        "mount" => Request::Mount {
            host: f.host.clone(),
            repo: Some(f.repo.clone()),
            archive: opt(&f.archive),
            duration: opt(&f.duration),
        },
        "unmount" => Request::Unmount {
            host: f.host.clone(),
            repo: Some(f.repo.clone()),
        },
        "extend" => Request::Extend {
            host: f.host.clone(),
            repo: Some(f.repo.clone()),
            duration: opt(&f.duration),
        },
        "unfreeze" => Request::Unfreeze {
            repo: f.repo.clone(),
        },
        "restore" => Request::Restore {
            host: f.host.clone(),
            repo: Some(f.repo.clone()),
            archive: f.archive.clone(),
            paths: Vec::new(),
            to: None,
        },
        other => return bad(format!("unknown action {other:?}")),
    };
    let back = if f.back.starts_with('/') && !f.back.starts_with("//") {
        f.back.split('?').next().unwrap_or("/").to_string()
    } else {
        "/".to_string()
    };
    let note = match d.handle(req).await {
        Ok(r) => format!("msg={}", percent(&describe(&f.action, &r))),
        Err(e) => format!("err={}", percent(&e)),
    };
    Redirect::to(&format!("{back}?{note}")).into_response()
}

fn describe(action: &str, r: &ipc::Response) -> String {
    match r {
        ipc::Response::Started { runs } => format!("{action}: started {}", runs.join(", ")),
        ipc::Response::Mounted(m) if m.mounted => format!(
            "mounted at {}:{}",
            m.host,
            m.client_path.clone().unwrap_or_default()
        ),
        ipc::Response::Mounted(m) => format!("mount {} is waiting for the repo", m.run),
        _ => format!("{action}: ok"),
    }
}

// ---------------------------------------------------------------- events

/// Server-sent events: the daemon's event stream, as JSON, for live pages.
async fn events(
    State(d): State<Arc<Daemon>>,
) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
    let rx = d.subscribe();
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    let data = serde_json::to_string(&ev).expect("serializable");
                    return Some((Ok(SseEvent::default().data(data)), rx));
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

pub(crate) fn html(body: String) -> Response {
    Html(body).into_response()
}

pub(crate) fn text(status: StatusCode, s: impl Into<String>) -> Response {
    (status, s.into()).into_response()
}

pub(crate) fn asset(ctype: &'static str, body: &'static str) -> Response {
    ([(header::CONTENT_TYPE, ctype)], Body::from(body)).into_response()
}

#[cfg(test)]
mod tests;
