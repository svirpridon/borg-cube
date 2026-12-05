//! Server-rendered pages (minijinja templates embedded in the binary).

use std::sync::{Arc, OnceLock};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use minijinja::{Environment, Value, context};
use serde::Deserialize;

use super::{has_passkeys, logged_in};
use crate::daemon::{Daemon, fmt_bytes, fmt_secs, fmt_time, now};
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
        e.add_filter("ago", |t: u64| fmt_secs(now().saturating_sub(t)));
        e.add_filter("secs", |d: u64| fmt_secs(d));
        e.add_filter("until", |t: u64| fmt_secs(t.saturating_sub(now())));
        e.add_filter("bytes", fmt_bytes);
        // the vault part of a repo id, `<host>@<vault>`
        e.add_filter("vault", |r: String| {
            r.rsplit_once('@').map_or(r.clone(), |(_, v)| v.to_string())
        });
        e
    })
}

fn v<T: serde::Serialize>(x: &T) -> Value {
    Value::from(minijinja::value::Serde(x))
}

fn render(name: &str, ctx: Value) -> Response {
    match env().get_template(name).and_then(|t| t.render(ctx)) {
        Ok(s) => Html(s).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("template {name}: {e}"),
        )
            .into_response(),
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
    match (d.db.runs(None, None, 200), d.db.protected_runs()) {
        (Ok(runs), Ok(keep)) => render(
            "runs.html",
            context! {
                nav => true, msg => f.msg, err => f.err, runs => v(&runs),
                keep => v(&keep), back => "/runs",
            },
        ),
        (Err(e), _) | (_, Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

pub async fn run(
    State(d): State<Arc<Daemon>>,
    Path(id): Path<String>,
    Query(f): Query<Flash>,
) -> Response {
    let info = match d.db.run(&id) {
        Ok(Some(r)) => r,
        Ok(None) => return (StatusCode::NOT_FOUND, format!("no run {id}")).into_response(),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    let lines = match d.handle(Request::Log { run: id.clone() }).await {
        Ok(Reply::Log { lines }) => lines,
        _ => Vec::new(),
    };
    let deletable =
        info.status.is_finished() && d.db.protected_runs().is_ok_and(|p| !p.contains(&id));
    render(
        "run.html",
        context! {
            nav => true, msg => f.msg, err => f.err, r => v(&info),
            lines => lines, back => format!("/runs/{id}"), deletable => deletable,
        },
    )
}

pub async fn repo(
    State(d): State<Arc<Daemon>>,
    Path(repo): Path<String>,
    Query(f): Query<Flash>,
) -> Response {
    let Some(r) = d.config().repos.get(&repo).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            format!("no repo {repo:?} in the config"),
        )
            .into_response();
    };
    let req = Request::Archives {
        host: r.host.clone(),
        vault: Some(r.vault.clone()),
    };
    let mut archives = match d.handle(req).await {
        Ok(Reply::Archives(a)) => a,
        Ok(_) => Vec::new(),
        Err(e) => return (StatusCode::NOT_FOUND, e).into_response(),
    };
    let status = d.status().repos.into_iter().find(|s| s.name == repo);
    archives.reverse(); // newest first
    render(
        "repo.html",
        context! {
            nav => true, msg => f.msg, err => f.err, back => format!("/repos/{repo}"),
            repo => repo, host => r.host, vault => r.vault, status => v(&status),
            archives => v(&archives),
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
    let setup_mode = !has_passkeys(&d.db);
    render(
        "login.html",
        context! { nav => false, setup_mode => setup_mode },
    )
}

pub async fn setup(State(d): State<Arc<Daemon>>) -> Response {
    // While a passkey is registered, /setup doesn't exist.
    if has_passkeys(&d.db) {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    render("setup.html", context! { nav => false })
}

pub async fn app_js() -> Response {
    let js = include_str!("static/app.js");
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        js,
    )
        .into_response()
}

pub async fn style_css() -> Response {
    let css = include_str!("static/style.css");
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], css).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{HostStatus, Status, TargetStatus};

    fn dashboard_with(running: Option<&str>) -> String {
        let s = Status {
            version: "0".into(),
            shutting_down: false,
            hosts: vec![HostStatus {
                name: "h".into(),
                targets: vec![TargetStatus {
                    repo: "h@v".into(),
                    vault: "v".into(),
                    last_success: None,
                    running: running.map(Into::into),
                    last_attempt: Some(1),
                    last_error: Some("boom".into()),
                    due: true,
                    next_due: None,
                }],
                next_probe: None,
                unreachable: None,
            }],
            repos: vec![],
            running: vec![],
            mounts: vec![],
            setup_mode: false,
        };
        let frozen: Vec<()> = vec![];
        env()
            .get_template("dashboard.html")
            .and_then(|t| t.render(context! { s => v(&s), frozen => v(&frozen), back => "/" }))
            .unwrap()
    }

    #[test]
    fn failure_shows_until_the_next_attempt_runs() {
        assert!(dashboard_with(None).contains("boom"));
        let running = dashboard_with(Some("r1"));
        assert!(running.contains("running"));
        assert!(!running.contains("boom"));
    }
}
