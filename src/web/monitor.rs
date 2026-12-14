//! Status URLs for an outside monitor such as Uptime Kuma (PLAN.md
//! "Monitoring"). No login: they answer 200 or 503 with one word, and never
//! include error text, paths, archive names or logs.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};

use crate::daemon::Daemon;
use crate::ipc::{Health, RepoStatus, Status, TargetStatus};

/// A target's state for a monitor, least to most serious.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Verdict {
    Ok,
    Late,
    CheckFailed,
    Frozen,
    Failed,
}

impl Verdict {
    fn word(self) -> &'static str {
        match self {
            Verdict::Ok => "ok",
            Verdict::Late => "late",
            Verdict::CheckFailed => "check-failed",
            Verdict::Frozen => "frozen",
            Verdict::Failed => "failed",
        }
    }
}

fn verdict(t: &TargetStatus, r: Option<&RepoStatus>) -> Verdict {
    let mut v = match t.health {
        Health::Ok => Verdict::Ok,
        Health::Late => Verdict::Late,
        Health::Failed => Verdict::Failed,
    };
    if let Some(r) = r {
        // A failed verify stays failed until a verify passes: a later
        // plain check can't see the damage it found.
        if r.last_check_ok == Some(false) || r.last_verify_ok == Some(false) {
            v = v.max(Verdict::CheckFailed);
        }
        if r.frozen.is_some() {
            v = v.max(Verdict::Frozen);
        }
    }
    v
}

/// The worst verdict among the targets `pick` selects; None when it
/// selects none (an unknown host or vault).
fn worst(s: &Status, pick: impl Fn(&str, &TargetStatus) -> bool) -> Option<Verdict> {
    let mut found = false;
    let mut v = Verdict::Ok;
    for h in &s.hosts {
        for t in h.targets.iter().filter(|t| pick(&h.name, t)) {
            found = true;
            let r = s.repos.iter().find(|r| r.name == t.repo);
            v = v.max(verdict(t, r));
        }
    }
    found.then_some(v)
}

fn text(code: StatusCode, body: &'static str) -> Response {
    (
        code,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        format!("{body}\n"),
    )
        .into_response()
}

fn reply(v: Option<Verdict>) -> Response {
    match v {
        None => text(StatusCode::NOT_FOUND, "unknown"),
        Some(Verdict::Ok) => text(StatusCode::OK, "ok"),
        Some(v) => text(StatusCode::SERVICE_UNAVAILABLE, v.word()),
    }
}

/// `/health`: the daemon itself (the same check as `msg health`).
pub async fn daemon(State(d): State<Arc<Daemon>>) -> Response {
    match d.health() {
        Ok(()) => text(StatusCode::OK, "ok"),
        Err(_) => text(StatusCode::SERVICE_UNAVAILABLE, "unhealthy"),
    }
}

/// `/health/backups`: every target.
pub async fn all(State(d): State<Arc<Daemon>>) -> Response {
    let v = worst(&d.status(), |_, _| true).or(Some(Verdict::Ok));
    reply(v)
}

/// `/health/backups/{host}`: one host's targets.
pub async fn host(State(d): State<Arc<Daemon>>, Path(host): Path<String>) -> Response {
    reply(worst(&d.status(), |h, _| h == host))
}

/// `/health/backups/{host}/{vault}`: one target.
pub async fn target(
    State(d): State<Arc<Daemon>>,
    Path((host, vault)): Path<(String, String)>,
) -> Response {
    reply(worst(&d.status(), |h, t| h == host && t.vault == vault))
}
