//! Server-rendered pages (minijinja templates embedded in the binary).

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use minijinja::{Environment, Value, context};
use serde::Deserialize;

use super::{has_passkeys, logged_in};
use crate::config::LOCALHOST;
use crate::daemon::{Daemon, fmt_bytes, fmt_secs, fmt_time, now};
use crate::ipc::{Health, Request, Response as Reply, Status};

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
        // a duration rounded to its two largest units ("2days 9h")
        e.add_filter("short", |s: String| {
            s.split(' ').take(2).collect::<Vec<_>>().join(" ")
        });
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

/// The line above the hosts: how many targets are fine, and the newest
/// and oldest last success among them.
#[derive(serde::Serialize, Default)]
struct Summary {
    targets: usize,
    ok: usize,
    late: usize,
    failed: usize,
    running: usize,
    newest: Option<u64>,
    oldest: Option<u64>,
    /// Some target has never succeeded (so `oldest` isn't the whole story).
    never: bool,
}

fn summary(s: &Status) -> Summary {
    let mut m = Summary::default();
    for t in s.hosts.iter().flat_map(|h| &h.targets) {
        m.targets += 1;
        match t.health {
            Health::Ok => m.ok += 1,
            Health::Late => m.late += 1,
            Health::Failed => m.failed += 1,
        }
        if t.running.is_some() {
            m.running += 1;
        }
        match t.last_success {
            Some(at) => {
                m.newest = m.newest.max(Some(at));
                m.oldest = Some(m.oldest.map_or(at, |o| o.min(at)));
            }
            None => m.never = true,
        }
    }
    m
}

fn dashboard_ctx(s: &Status, f: Flash) -> Value {
    let frozen: Vec<_> = s.repos.iter().filter(|r| r.frozen.is_some()).collect();
    let repos: BTreeMap<_, _> = s.repos.iter().map(|r| (r.name.as_str(), r)).collect();
    context! {
        nav => true, msg => f.msg, err => f.err, s => v(s), frozen => v(&frozen),
        repos => v(&repos), sum => v(&summary(s)), local => LOCALHOST, back => "/", here => "dash",
    }
}

pub async fn dashboard(State(d): State<Arc<Daemon>>, Query(f): Query<Flash>) -> Response {
    render("dashboard.html", dashboard_ctx(&d.status(), f))
}

pub async fn runs(State(d): State<Arc<Daemon>>, Query(f): Query<Flash>) -> Response {
    match (d.db.runs(None, None, 200), d.db.protected_runs()) {
        (Ok(runs), Ok(keep)) => render(
            "runs.html",
            context! {
                nav => true, here => "runs", msg => f.msg, err => f.err, runs => v(&runs),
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
            nav => true, here => "runs", msg => f.msg, err => f.err, r => v(&info),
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
            nav => true, here => "dash", msg => f.msg, err => f.err, back => format!("/repos/{repo}"),
            repo => repo, host => r.host, vault => r.vault, status => v(&status),
            archives => v(&archives),
        },
    )
}

pub async fn passkey_new() -> Response {
    render("passkey.html", context! { nav => true, here => "passkeys" })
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
    use crate::ipc::{HostStatus, RepoStatus, Status, TargetStatus};

    fn target(vault: &str, health: Health, last_success: Option<u64>) -> TargetStatus {
        TargetStatus {
            repo: format!("h@{vault}"),
            vault: vault.into(),
            last_success,
            running: None,
            last_attempt: Some(1),
            last_error: (health == Health::Failed).then(|| "boom".into()),
            due: health != Health::Ok,
            next_due: None,
            health,
        }
    }

    fn status(targets: Vec<TargetStatus>) -> Status {
        let repos = (targets.iter())
            .map(|t| RepoStatus {
                name: t.repo.clone(),
                host: "h".into(),
                vault: t.vault.clone(),
                location: format!("/srv/borg/{}", t.vault),
                archives: 7,
                frozen: None,
                busy: None,
                last_check: None,
                last_check_ok: None,
                next_check: Some(now() + 3 * 86400),
                last_verify: None,
                last_verify_ok: None,
                next_verify: None,
            })
            .collect();
        Status {
            version: "0".into(),
            shutting_down: false,
            hosts: vec![HostStatus {
                name: "h".into(),
                targets,
                next_probe: None,
                unreachable: None,
            }],
            repos,
            running: vec![],
            mounts: vec![],
            setup_mode: false,
        }
    }

    fn render_dash(s: &Status) -> String {
        env()
            .get_template("dashboard.html")
            .and_then(|t| t.render(dashboard_ctx(s, Flash::default())))
            .unwrap()
    }

    #[test]
    fn failure_shows_until_the_next_attempt_runs() {
        let mut t = target("v", Health::Failed, None);
        assert!(render_dash(&status(vec![t.clone()])).contains("boom"));
        t.running = Some("r1".into());
        let running = render_dash(&status(vec![t]));
        assert!(running.contains("running"));
        assert!(!running.contains("boom"));
    }

    #[test]
    fn summary_counts_health() {
        let all_ok = status(vec![
            target("a", Health::Ok, Some(now() - 300)),
            target("b", Health::Ok, Some(now() - 1500)),
        ]);
        let html = render_dash(&all_ok);
        assert!(html.contains("All 2 targets healthy"), "{html}");
        assert!(html.contains("newest backup 5m ago"));
        assert!(html.contains("oldest 25m ago"));

        let mixed = status(vec![
            target("a", Health::Ok, Some(now() - 300)),
            target("b", Health::Late, None),
            target("c", Health::Failed, Some(now() - 900)),
        ]);
        let html = render_dash(&mixed);
        assert!(html.contains("1 of 3 targets healthy"), "{html}");
        assert!(html.contains("1 late") && html.contains("1 failed"));
        assert!(html.contains("some never backed up"));
        assert!(html.contains("dot bad"));
    }

    #[test]
    fn rows_carry_repo_details_and_short_mount() {
        let html = render_dash(&status(vec![target(LOCALHOST, Health::Ok, Some(now()))]));
        assert!(html.contains("server disk"));
        assert!(
            html.contains("srv&#x2f;borg&#x2f;localhost") || html.contains("/srv/borg/localhost")
        );
        assert!(html.contains(">Mount</button>"));
        assert!(!html.contains("Mount on"));
        assert!(html.contains("next in 3days"));
        // the separate Repos table is gone
        assert!(!html.contains("<h2>Repos</h2>"));
    }
}
