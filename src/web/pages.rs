//! Server-rendered pages (minijinja templates embedded in the binary).

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use minijinja::{Environment, Value, context};
use serde::Deserialize;

use super::{asset, html, logged_in, text};
use crate::daemon::{Daemon, fmt_time, now};
use crate::ipc::{Request, Response as Reply};

const TEMPLATES: &[(&str, &str)] = &[
    ("base.html", include_str!("templates/base.html")),
    ("macros.html", include_str!("templates/macros.html")),
    ("dashboard.html", include_str!("templates/dashboard.html")),
    ("runs.html", include_str!("templates/runs.html")),
    ("run.html", include_str!("templates/run.html")),
    ("repo.html", include_str!("templates/repo.html")),
    ("login.html", include_str!("templates/login.html")),
    ("setup.html", include_str!("templates/setup.html")),
    ("passkey.html", include_str!("templates/passkey.html")),
];

fn env() -> &'static Environment<'static> {
    static ENV: OnceLock<Environment<'static>> = OnceLock::new();
    ENV.get_or_init(|| {
        let mut e = Environment::new();
        for (name, src) in TEMPLATES {
            e.add_template(name, src).expect("template parses");
        }
        e.add_filter("time", |t: u64| fmt_time(t));
        e.add_filter("ago", |t: u64| ago(now().saturating_sub(t)));
        e.add_filter("until", |t: u64| ago(t.saturating_sub(now())));
        e.add_filter("bytes", bytes);
        e
    })
}

fn ago(secs: u64) -> String {
    if secs < 60 {
        return format!("{secs}s");
    }
    humantime::format_duration(Duration::from_secs(secs - secs % 60)).to_string()
}

fn bytes(n: u64) -> String {
    let units = ["B", "kB", "MB", "GB", "TB", "PB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1000.0 && i < units.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", units[i])
    }
}

fn v<T: serde::Serialize>(x: &T) -> Value {
    Value::from(minijinja::value::Serde(x))
}

fn render(name: &str, ctx: Value) -> Response {
    match env().get_template(name).and_then(|t| t.render(ctx)) {
        Ok(s) => html(s),
        Err(e) => text(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("template {name}: {e}"),
        ),
    }
}

#[derive(Deserialize, Default)]
pub struct Flash {
    msg: Option<String>,
    err: Option<String>,
}

pub async fn dashboard(State(d): State<Arc<Daemon>>, Query(f): Query<Flash>) -> Response {
    let s = d.status();
    let frozen: Vec<_> = s.repos.iter().filter(|r| r.frozen.is_some()).collect();
    render(
        "dashboard.html",
        context! { nav => true, msg => f.msg, err => f.err, s => v(&s), frozen => v(&frozen), back => "/" },
    )
}

pub async fn runs(State(d): State<Arc<Daemon>>, Query(f): Query<Flash>) -> Response {
    match d.db.runs(None, None, 200) {
        Ok(runs) => render(
            "runs.html",
            context! { nav => true, msg => f.msg, err => f.err, runs => v(&runs), back => "/runs" },
        ),
        Err(e) => text(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

pub async fn run(
    State(d): State<Arc<Daemon>>,
    Path(id): Path<String>,
    Query(f): Query<Flash>,
) -> Response {
    let info = match d.db.run(&id) {
        Ok(Some(r)) => r,
        Ok(None) => return text(StatusCode::NOT_FOUND, format!("no run {id}")),
        Err(e) => return text(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let lines = match d.handle(Request::Log { run: id.clone() }).await {
        Ok(Reply::Log { lines }) => lines,
        _ => Vec::new(),
    };
    render(
        "run.html",
        context! {
            nav => true, msg => f.msg, err => f.err, r => v(&info),
            lines => lines, back => format!("/runs/{id}"),
        },
    )
}

pub async fn repo(
    State(d): State<Arc<Daemon>>,
    Path(repo): Path<String>,
    Query(f): Query<Flash>,
) -> Response {
    let archives = match d.handle(Request::Archives { repo: repo.clone() }).await {
        Ok(Reply::Archives(a)) => a,
        Ok(_) => Vec::new(),
        Err(e) => return text(StatusCode::NOT_FOUND, e),
    };
    let cfg = d.config();
    let hosts: Vec<String> = cfg
        .hosts
        .values()
        .filter(|h| h.repos.contains(&repo))
        .map(|h| h.name.clone())
        .collect();
    let status = d.status().repos.into_iter().find(|r| r.name == repo);
    let mut archives = archives;
    archives.reverse(); // newest first
    render(
        "repo.html",
        context! {
            nav => true, msg => f.msg, err => f.err, back => format!("/repos/{repo}"),
            repo => repo, status => v(&status), archives => v(&archives), hosts => hosts,
        },
    )
}

pub async fn passkey_new() -> Response {
    render("passkey.html", context! { nav => true })
}

pub async fn login(State(d): State<Arc<Daemon>>, headers: HeaderMap) -> Response {
    if logged_in(&d, &headers) {
        return Redirect::to("/").into_response();
    }
    let setup_mode = d.config().web.passkeys.is_empty();
    render(
        "login.html",
        context! { nav => false, setup_mode => setup_mode },
    )
}

pub async fn setup(State(d): State<Arc<Daemon>>) -> Response {
    // While a passkey is configured, /setup doesn't exist.
    if !d.config().web.passkeys.is_empty() {
        return text(StatusCode::NOT_FOUND, "not found");
    }
    render("setup.html", context! { nav => false })
}

pub async fn app_js() -> Response {
    asset(
        "text/javascript; charset=utf-8",
        include_str!("static/app.js"),
    )
}

pub async fn style_css() -> Response {
    asset("text/css; charset=utf-8", include_str!("static/style.css"))
}
