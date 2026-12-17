//! The web UI (PLAN.md "Web UI"): server-rendered pages, a little
//! vanilla JS, live updates over server-sent events, passkey login. Every
//! action is a `Request` handled by the daemon, exactly as the CLI sends it.

pub mod webauthn;

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Form, Json, Request as HttpRequest, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use webauthn_rs::prelude::{
    Passkey, PasskeyAuthentication, PasskeyRegistration, PublicKeyCredential,
    RegisterPublicKeyCredential, Uuid, Webauthn,
};

use crate::config::Config;
use crate::daemon::{Daemon, now};
use crate::db::Db;
use crate::ipc::{self, Request};
use crate::paths;

mod monitor;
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

/// A passkey ceremony between its options and its verify request.
enum Pending {
    Register(PasskeyRegistration),
    Login(PasskeyAuthentication),
}

pub struct WebState {
    setup: Mutex<Option<Setup>>,
    ceremonies: Mutex<HashMap<String, (Pending, u64)>>,
}

fn new_setup() -> Setup {
    Setup {
        token: URL_SAFE_NO_PAD.encode(webauthn::random::<32>()),
        issued: now(),
    }
}

impl WebState {
    /// Setup mode (a fresh token) when no passkey is registered.
    pub fn new(d: &Db) -> WebState {
        WebState {
            setup: Mutex::new((!has_passkeys(d)).then(new_setup)),
            ceremonies: Mutex::default(),
        }
    }

    fn setup_link(cfg: &Config, s: &Setup) -> String {
        format!("{}/setup#{}", cfg.web.origin.trim_end_matches('/'), s.token)
    }

    pub fn announce_setup(&self, cfg: &Config) {
        if let Some(s) = &*self.setup.lock().expect("lock") {
            info!(
                "SETUP: open {} to register a passkey (valid for {} minutes, or until one is registered)",
                Self::setup_link(cfg, s),
                SETUP_TTL / 60
            );
        }
    }

    /// `msg setup-url`: the current link, or a fresh one if it expired.
    pub fn setup_url(&self, d: &Db, cfg: &Config) -> Result<String, String> {
        if has_passkeys(d) {
            return Err(
                "not in setup mode: a passkey is registered (log in to add more, or \
                 `borg-cube msg reset-passkeys` if they are all lost)"
                    .into(),
            );
        }
        let mut s = self.setup.lock().expect("lock");
        if s.as_ref().is_none_or(|s| now() > s.issued + SETUP_TTL) {
            *s = Some(new_setup());
        }
        Ok(Self::setup_link(cfg, s.as_ref().expect("set")))
    }

    /// `msg reset-passkeys`: forget every passkey, end every session, and
    /// start setup mode with a fresh token.
    pub fn reset_passkeys(&self, d: &Db, cfg: &Config) -> Result<String, String> {
        d.reset_passkeys()?;
        *self.setup.lock().expect("lock") = Some(new_setup());
        warn!("all passkeys removed: back in setup mode");
        self.announce_setup(cfg);
        self.setup_url(d, cfg)
    }

    fn setup_token_ok(&self, d: &Db, token: &str) -> bool {
        !has_passkeys(d)
            && self.setup.lock().expect("lock").as_ref().is_some_and(|s| {
                // Constant time: a timing leak mustn't reveal the token.
                now() <= s.issued + SETUP_TTL
                    && bool::from(s.token.as_bytes().ct_eq(token.as_bytes()))
            })
    }

    /// Hold a ceremony's state (the challenge) for its verify request.
    fn begin(&self, p: Pending) -> String {
        let id = URL_SAFE_NO_PAD.encode(webauthn::random::<16>());
        let t = now();
        let mut m = self.ceremonies.lock().expect("lock");
        insert_capped(&mut m, id.clone(), p, t, t + CHALLENGE_TTL);
        id
    }

    /// Single use: a ceremony is gone once its verify request comes.
    fn take(&self, id: &str) -> Option<Pending> {
        match self.ceremonies.lock().expect("lock").remove(id) {
            Some((p, exp)) if exp >= now() => Some(p),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn expire_setup(&self) {
        if let Some(s) = &mut *self.setup.lock().expect("lock") {
            s.issued = 0;
        }
    }
}

/// The most ceremonies held at once.
const MAX_CEREMONIES: usize = 1000;

/// Hold `v` until `exp`, dropping expired entries; when full, the oldest
/// goes. `/login/options` is public, so a flood must not lock out a real
/// login (which then only needs to finish before 1000 newer ones start).
fn insert_capped<V>(m: &mut HashMap<String, (V, u64)>, id: String, v: V, now: u64, exp: u64) {
    m.retain(|_, (_, e)| *e > now);
    while m.len() >= MAX_CEREMONIES {
        let oldest = m
            .iter()
            .min_by_key(|(_, (_, e))| *e)
            .map(|(k, _)| k.clone())
            .expect("not empty");
        m.remove(&oldest);
    }
    m.insert(id, (v, exp));
}

// ---------------------------------------------------------------- server

pub async fn start(d: Arc<Daemon>) -> Result<JoinHandle<()>, String> {
    let addr = paths::WEB_ADDR;
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("web listener {addr}: {e}"))?;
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
        .route("/health", get(monitor::daemon))
        .route("/health/backups", get(monitor::all))
        .route("/health/backups/{host}", get(monitor::host))
        .route("/health/backups/{host}/{vault}", get(monitor::target))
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
        || path == "/health"
        || path.starts_with("/health/")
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
    URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))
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

#[derive(Deserialize)]
struct OptionsBody {
    #[serde(default)]
    token: String,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct RegisterBody {
    #[serde(default)]
    token: String,
    #[serde(default)]
    name: String,
    ceremony: String,
    credential: RegisterPublicKeyCredential,
}

#[derive(Deserialize)]
struct LoginBody {
    ceremony: String,
    credential: PublicKeyCredential,
}

const EXPIRED: &str = "unknown or expired challenge; reload and try again";

fn bad(msg: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({"error": msg.into()})),
    )
        .into_response()
}

fn relying_party(cfg: &Config) -> Result<Webauthn, String> {
    webauthn::relying_party(cfg.web.origin.trim_end_matches('/'))
}

/// True when at least one passkey is registered (else: setup mode). A
/// database error counts as registered, so it never opens setup mode.
pub fn has_passkeys(d: &Db) -> bool {
    d.has_passkeys().unwrap_or(true)
}

/// The registered passkeys, by name.
fn passkeys(d: &Db) -> Result<Vec<(String, Passkey)>, String> {
    Ok(d.passkeys()?
        .into_iter()
        .filter_map(|(name, p)| Some((name, webauthn::decode_passkey(&p).ok()?)))
        .collect())
}

/// The browser's options, plus the id its verify request sends back.
fn with_ceremony(id: String, options: impl Serialize) -> Response {
    let mut v = serde_json::to_value(options).expect("serializable");
    v["ceremony"] = id.into();
    Json(v).into_response()
}

fn create_options(d: &Daemon, name: &str) -> Response {
    let cfg = d.config();
    let rp = match relying_party(&cfg) {
        Ok(rp) => rp,
        Err(e) => return bad(e),
    };
    let exclude = match passkeys(&d.db) {
        Ok(p) => p,
        Err(e) => return bad(e),
    }
    .into_iter()
    .map(|(_, p)| p.cred_id().clone())
    .collect();
    // A fresh user handle per passkey: nothing to link them by.
    let user = Uuid::from_bytes(webauthn::random::<16>());
    let label = format!("borg-cube: {}", clean_name(name));
    match rp.start_passkey_registration(user, &label, &label, Some(exclude)) {
        Ok((options, state)) => with_ceremony(d.web.begin(Pending::Register(state)), options),
        Err(e) => bad(e.to_string()),
    }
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

/// Verify a new passkey and store it. The first one ends setup mode.
fn finish_register(d: &Daemon, b: &RegisterBody) -> Response {
    let cfg = d.config();
    let Some(Pending::Register(state)) = d.web.take(&b.ceremony) else {
        return bad(EXPIRED);
    };
    let result = relying_party(&cfg)
        .and_then(|rp| {
            rp.finish_passkey_registration(&b.credential, &state)
                .map_err(|e| format!("registration refused: {e}"))
        })
        .and_then(|pk| {
            let name = clean_name(&b.name);
            let id = URL_SAFE_NO_PAD.encode(pk.cred_id());
            d.db.add_passkey(&id, &name, &webauthn::encode_passkey(&pk), now())?;
            Ok(name)
        });
    match result {
        Ok(name) => {
            if d.web.setup.lock().expect("lock").take().is_some() {
                info!("a passkey is registered: setup mode ends");
            }
            info!(%name, "passkey registered");
            Json(serde_json::json!({ "ok": true })).into_response()
        }
        Err(e) => bad(e),
    }
}

async fn setup_options(State(d): State<Arc<Daemon>>, Json(b): Json<OptionsBody>) -> Response {
    if !d.web.setup_token_ok(&d.db, &b.token) {
        return bad(
            "the setup link is invalid or expired (run `borg-cube msg setup-url` for a new one)",
        );
    }
    create_options(&d, &b.name)
}

async fn setup_verify(State(d): State<Arc<Daemon>>, Json(b): Json<RegisterBody>) -> Response {
    if !d.web.setup_token_ok(&d.db, &b.token) {
        return bad(
            "the setup link is invalid or expired (run `borg-cube msg setup-url` for a new one)",
        );
    }
    finish_register(&d, &b)
}

async fn passkey_options(State(d): State<Arc<Daemon>>, Json(b): Json<OptionsBody>) -> Response {
    create_options(&d, &b.name)
}

async fn passkey_verify(State(d): State<Arc<Daemon>>, Json(b): Json<RegisterBody>) -> Response {
    finish_register(&d, &b)
}

async fn login_options(State(d): State<Arc<Daemon>>) -> Response {
    let cfg = d.config();
    let keys: Vec<Passkey> = match passkeys(&d.db) {
        Ok(p) => p.into_iter().map(|(_, p)| p).collect(),
        Err(e) => return bad(e),
    };
    if keys.is_empty() {
        return bad(
            "no passkey is registered yet: use the setup link from the log (or `borg-cube msg setup-url`)",
        );
    }
    let started = relying_party(&cfg).and_then(|rp| {
        rp.start_passkey_authentication(&keys)
            .map_err(|e| e.to_string())
    });
    match started {
        Ok((options, state)) => with_ceremony(d.web.begin(Pending::Login(state)), options),
        Err(e) => bad(e),
    }
}

async fn login_verify(State(d): State<Arc<Daemon>>, Json(b): Json<LoginBody>) -> Response {
    let cfg = d.config();
    let Some(Pending::Login(state)) = d.web.take(&b.ceremony) else {
        return bad(EXPIRED);
    };
    let result = (|| {
        let r = relying_party(&cfg)?
            .finish_passkey_authentication(&b.credential, &state)
            .map_err(|e| format!("login refused: {e}"))?;
        let name = passkeys(&d.db)?
            .into_iter()
            .find(|(_, p)| p.cred_id() == r.cred_id())
            .map(|(n, _)| n)
            .ok_or("unknown passkey")?;
        // webauthn-rs checks the counter against the stored passkey's copy,
        // which isn't updated; the one that counts is its own column.
        let id = URL_SAFE_NO_PAD.encode(r.cred_id());
        webauthn::check_counter(d.db.passkey_counter(&id)?, r.counter())?;
        d.db.set_passkey_counter(&id, r.counter())?;
        Ok::<_, String>(name)
    })();
    match result {
        Ok(name) => {
            let token = URL_SAFE_NO_PAD.encode(webauthn::random::<32>());
            if let Err(e) = d.db.session_create(&session_hash(&token), now()) {
                return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response();
            }
            info!(passkey = %name, "web login");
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
            warn!("web login refused: {e}");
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

/// Escape for a query string.
pub(crate) fn percent(s: &str) -> String {
    form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// A UI button: the same `Request` the CLI would send.
async fn action(State(d): State<Arc<Daemon>>, Form(f): Form<ActionForm>) -> Response {
    // Forms name a repo by its id, `<host>@<vault>`; `host` may be left out.
    let (repo_host, vault) = match f.repo.trim().rsplit_once('@') {
        Some((h, v)) => (h.to_string(), Some(v.to_string())),
        None => (String::new(), opt(&f.repo)),
    };
    let host = if f.host.trim().is_empty() {
        repo_host
    } else {
        f.host.trim().to_string()
    };
    let req = match f.action.as_str() {
        "run" => Request::Run { host, vault },
        "cancel" => Request::Cancel { run: f.run.clone() },
        "delete-run" => Request::DeleteRuns {
            runs: vec![f.run.clone()],
        },
        "mount" => Request::Mount {
            host,
            vault,
            archive: opt(&f.archive),
            duration: opt(&f.duration),
        },
        "unmount" => Request::Unmount { host, vault },
        "extend" => Request::Extend {
            host,
            vault,
            duration: opt(&f.duration),
        },
        "restore" => Request::Restore {
            host,
            vault,
            archive: f.archive.clone(),
            paths: Vec::new(),
            to: None,
        },
        other => return bad(format!("unknown action {other:?}")),
    };
    // Browsers read `/\` as `//`, so a backslash anywhere is refused too.
    let back = if f.back.starts_with('/') && !f.back.starts_with("//") && !f.back.contains('\\') {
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

#[cfg(test)]
mod tests;
