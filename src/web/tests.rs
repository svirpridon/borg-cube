//! The web UI end to end through the real router, with a software
//! authenticator instead of a browser (PLAN.md "Test strategy": auth).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use tower::ServiceExt;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use super::webauthn::soft::Authenticator;
use super::*;

fn b64(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}
use crate::config;
use crate::daemon::Daemon;
use crate::db::Db;

const ORIGIN: &str = "https://backup.example.com";
const RP: &str = "backup.example.com";

fn cfg_text() -> String {
    format!(
        r#"
[web]
origin = "{ORIGIN}"
[vault.localhost]
path = "/srv/borg"
[backup.laptop]
vaults   = ["localhost"]
user     = "me"
host     = "laptop.lan"
host_key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKey"
sources  = ["/home"]
"#
    )
}

fn daemon() -> Arc<Daemon> {
    Daemon::new(config::parse(&cfg_text()).unwrap(), Db::memory())
}

struct Resp {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: String,
}

async fn send(d: &Arc<Daemon>, req: Request<Body>) -> Resp {
    let r = router(d.clone()).oneshot(req).await.unwrap();
    let status = r.status();
    let headers = r.headers().clone();
    let body = axum::body::to_bytes(r.into_body(), usize::MAX)
        .await
        .unwrap();
    Resp {
        status,
        headers,
        body: String::from_utf8_lossy(&body).into(),
    }
}

fn get(path: &str, cookie: Option<&str>) -> Request<Body> {
    let mut b = Request::get(path);
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    b.body(Body::empty()).unwrap()
}

fn post_json(
    path: &str,
    origin: Option<&str>,
    cookie: Option<&str>,
    body: serde_json::Value,
) -> Request<Body> {
    let mut b = Request::post(path).header(header::CONTENT_TYPE, "application/json");
    if let Some(o) = origin {
        b = b.header(header::ORIGIN, o);
    }
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    b.body(Body::from(body.to_string())).unwrap()
}

fn post_form(path: &str, origin: &str, cookie: &str, form: &str) -> Request<Body> {
    Request::post(path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::ORIGIN, origin)
        .header(header::COOKIE, cookie)
        .body(Body::from(form.to_string()))
        .unwrap()
}

fn json(r: &Resp) -> serde_json::Value {
    serde_json::from_str(&r.body).unwrap_or_else(|_| panic!("not JSON: {}", r.body))
}

fn token(d: &Daemon) -> String {
    let url = d.web.setup_url(&d.db, &d.config()).unwrap();
    assert!(url.starts_with(&format!("{ORIGIN}/setup#")), "{url}");
    url.split_once('#').unwrap().1.to_string()
}

/// Register through /setup; the passkey goes into the database.
async fn register(d: &Arc<Daemon>, auth: &Authenticator) {
    let t = token(d);
    let r = send(
        d,
        post_json(
            "/setup/options",
            Some(ORIGIN),
            None,
            serde_json::json!({"token": t}),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let o = json(&r);
    assert_eq!(o["publicKey"]["rp"]["id"], RP);
    let (cd, att) = auth.create(RP, ORIGIN, o["publicKey"]["challenge"].as_str().unwrap());
    let credential = serde_json::json!({
        "id": b64(&auth.id), "rawId": b64(&auth.id), "type": "public-key",
        "response": {"clientDataJSON": b64(&cd), "attestationObject": b64(&att)},
    });
    let r = send(
        d,
        post_json(
            "/setup/verify",
            Some(ORIGIN),
            None,
            serde_json::json!({"token": t, "name": "yubikey <5c>", "ceremony": o["ceremony"], "credential": credential}),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let names: Vec<String> =
        d.db.passkeys()
            .unwrap()
            .into_iter()
            .map(|(n, _)| n)
            .collect();
    assert_eq!(names, ["yubikey 5c"]);
}

/// Log in; returns the session cookie ("bc_session=…").
async fn login(d: &Arc<Daemon>, auth: &mut Authenticator) -> Result<String, String> {
    let r = send(
        d,
        post_json("/login/options", Some(ORIGIN), None, serde_json::json!({})),
    )
    .await;
    if r.status != StatusCode::OK {
        return Err(r.body);
    }
    let o = json(&r);
    let (cd, ad, sig) = auth.get(RP, ORIGIN, o["publicKey"]["challenge"].as_str().unwrap());
    let body = serde_json::json!({
        "ceremony": o["ceremony"],
        "credential": {
            "id": b64(&auth.id), "rawId": b64(&auth.id), "type": "public-key",
            "response": {"clientDataJSON": b64(&cd), "authenticatorData": b64(&ad), "signature": b64(&sig)},
        },
    });
    let r = send(
        d,
        post_json("/login/verify", Some(ORIGIN), None, body.clone()),
    )
    .await;
    if r.status != StatusCode::OK {
        return Err(r.body);
    }
    // the same assertion again: the challenge is single-use
    let again = send(d, post_json("/login/verify", Some(ORIGIN), None, body)).await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST);
    let c = r.headers[header::SET_COOKIE].to_str().unwrap().to_string();
    assert!(
        c.contains("HttpOnly") && c.contains("SameSite=Strict") && c.contains("Secure"),
        "{c}"
    );
    Ok(c.split(';').next().unwrap().to_string())
}

#[tokio::test]
async fn setup_register_login_and_use() {
    let d = daemon();
    // setup mode: nothing but login and setup
    let r = send(&d, get("/", None)).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.headers[header::LOCATION], "/login");
    let r = send(&d, get("/login", None)).await;
    assert!(r.body.contains("No passkey is registered"));
    assert_eq!(send(&d, get("/setup", None)).await.status, StatusCode::OK);
    let r = send(&d, get("/static/app.js", None)).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(
        r.headers["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("script-src 'self'")
    );

    // a wrong token, a missing Origin and a foreign Origin are refused
    let r = send(
        &d,
        post_json(
            "/setup/options",
            Some(ORIGIN),
            None,
            serde_json::json!({"token": "nope"}),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let t = token(&d);
    let r = send(
        &d,
        post_json(
            "/setup/options",
            None,
            None,
            serde_json::json!({"token": t}),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = send(
        &d,
        post_json(
            "/setup/options",
            Some("https://evil.example.com"),
            None,
            serde_json::json!({"token": t}),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);

    let mut auth = Authenticator::new();
    register(&d, &auth).await;

    // setup mode is over
    assert!(d.web.setup_url(&d.db, &d.config()).is_err());
    assert_eq!(
        send(&d, get("/setup", None)).await.status,
        StatusCode::NOT_FOUND
    );
    let r = send(
        &d,
        post_json(
            "/setup/options",
            Some(ORIGIN),
            None,
            serde_json::json!({"token": t}),
        ),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::BAD_REQUEST,
        "the old setup token must be dead"
    );

    // log in and use the UI
    let cookie = login(&d, &mut auth).await.unwrap();
    let r = send(&d, get("/", Some(&cookie))).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("<h3>laptop</h3>"), "{}", r.body);
    assert!(!r.body.contains("verify failed"), "{}", r.body);
    d.db.record_verify("laptop@localhost", now(), false)
        .unwrap();
    let r = send(&d, get("/", Some(&cookie))).await;
    assert!(r.body.contains("verify failed"), "{}", r.body);
    let r = send(&d, get("/repos/laptop@localhost", Some(&cookie))).await;
    assert!(
        r.body.contains("verify: <span class=\"st bad\">failed"),
        "{}",
        r.body
    );
    // "Took" is the run's length, not time since the epoch
    d.db.save_run(&crate::ipc::RunInfo {
        id: "took-run".into(),
        host: "laptop".into(),
        repo: "laptop@localhost".into(),
        kind: crate::ipc::RunKind::Create,
        started: 1_000_000,
        ended: Some(1_000_090),
        status: crate::ipc::RunStatus::Succeeded,
        exit_code: Some(0),
        error: None,
        archive: None,
    })
    .unwrap();
    let r = send(&d, get("/runs", Some(&cookie))).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("<td>1m</td>"), "{}", r.body);
    assert!(!r.body.contains("years"), "{}", r.body);
    assert!(
        !r.body.contains("value=\"took-run\""),
        "the only run of its kind has no Delete button"
    );

    // deleting runs: an older one goes, the newest of its kind stays
    let newer = crate::ipc::RunInfo {
        id: "newer-run".into(),
        started: 2_000_000,
        ended: Some(2_000_010),
        ..d.db.run("took-run").unwrap().unwrap()
    };
    d.db.save_run(&newer).unwrap();
    let r = send(&d, get("/runs", Some(&cookie))).await;
    assert!(
        r.body.contains("data-confirm=\"Delete run took-run"),
        "{}",
        r.body
    );
    let r = send(
        &d,
        post_form(
            "/action",
            ORIGIN,
            &cookie,
            "action=delete-run&run=newer-run&back=/runs",
        ),
    )
    .await;
    let loc = r.headers[header::LOCATION].to_str().unwrap();
    assert!(loc.contains("err=") && loc.contains("is+kept"), "{loc}");
    let r = send(
        &d,
        post_form(
            "/action",
            ORIGIN,
            &cookie,
            "action=delete-run&run=took-run&back=/runs",
        ),
    )
    .await;
    let loc = r.headers[header::LOCATION].to_str().unwrap();
    assert!(loc.starts_with("/runs?msg="), "{loc}");
    assert!(d.db.run("took-run").unwrap().is_none());
    assert!(d.db.run("newer-run").unwrap().is_some());
    assert_eq!(
        send(&d, get("/repos/laptop@localhost", Some(&cookie)))
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        send(&d, get("/passkeys/new", Some(&cookie))).await.status,
        StatusCode::OK
    );
    let r = send(&d, get("/login", Some(&cookie))).await;
    assert_eq!(
        r.status,
        StatusCode::SEE_OTHER,
        "logged in: /login goes home"
    );

    // an action goes through the daemon (here: an error it reports)
    let r = send(
        &d,
        post_form("/action", ORIGIN, &cookie, "action=run&host=nosuch&back=/"),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let loc = r.headers[header::LOCATION].to_str().unwrap();
    assert!(loc.starts_with("/?err=no+host"), "{loc}");
    // …but not cross-origin, and not without a session
    let r = send(
        &d,
        post_form(
            "/action",
            "https://evil.example.com",
            &cookie,
            "action=run&host=laptop",
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = send(
        &d,
        post_form(
            "/action",
            ORIGIN,
            "bc_session=forged",
            "action=run&host=laptop",
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // an open redirect via `back` is not possible
    let r = send(
        &d,
        post_form(
            "/action",
            ORIGIN,
            &cookie,
            "action=bogus&back=//evil.example.com",
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    // Unfreeze accepts a deletion: CLI only, not for a stolen web session.
    let r = send(
        &d,
        post_form(
            "/action",
            ORIGIN,
            &cookie,
            "action=unfreeze&repo=laptop&back=/",
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = send(
        &d,
        post_form(
            "/action",
            ORIGIN,
            &cookie,
            "action=cancel&run=nope&back=//evil.example.com",
        ),
    )
    .await;
    assert!(
        r.headers[header::LOCATION]
            .to_str()
            .unwrap()
            .starts_with("/?")
    );
    // Browsers read `/\` as `//`.
    let r = send(
        &d,
        post_form(
            "/action",
            ORIGIN,
            &cookie,
            "action=cancel&run=nope&back=%2F%5Cevil.example.com",
        ),
    )
    .await;
    assert!(
        r.headers[header::LOCATION]
            .to_str()
            .unwrap()
            .starts_with("/?")
    );

    // logout ends the session
    let r = send(&d, post_form("/logout", ORIGIN, &cookie, "")).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        send(&d, get("/", Some(&cookie))).await.status,
        StatusCode::SEE_OTHER
    );

    // a passkey that isn't registered can't log in
    let mut stranger = Authenticator::new();
    let e = login(&d, &mut stranger).await.unwrap_err();
    assert!(e.contains("login refused"), "{e}");

    // nor can a clone of a known one (its counter doesn't grow)
    let mut clone = Authenticator {
        count: auth.count - 1,
        ..auth.clone()
    };
    let e = login(&d, &mut clone).await.unwrap_err();
    assert!(e.contains("counter went backwards"), "{e}");
    assert!(login(&d, &mut auth).await.is_ok());
}

#[tokio::test]
async fn setup_token_expires() {
    let d = daemon();
    let t = token(&d);
    d.web.expire_setup();
    let r = send(
        &d,
        post_json(
            "/setup/options",
            Some(ORIGIN),
            None,
            serde_json::json!({"token": t}),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.body.contains("msg setup-url"));
    // `msg setup-url` then issues a fresh one
    assert_ne!(token(&d), t);
}

#[tokio::test]
async fn reset_forgets_passkeys_and_sessions() {
    let d = daemon();
    let mut auth = Authenticator::new();
    register(&d, &auth).await;
    let cookie = login(&d, &mut auth).await.unwrap();
    assert_eq!(
        send(&d, get("/", Some(&cookie))).await.status,
        StatusCode::OK
    );

    let url = d.web.reset_passkeys(&d.db, &d.config()).unwrap();
    assert!(url.starts_with(&format!("{ORIGIN}/setup#")), "{url}");
    // logged out, the old passkey is gone, and setup mode is back
    assert_eq!(
        send(&d, get("/", Some(&cookie))).await.status,
        StatusCode::SEE_OTHER
    );
    assert!(
        login(&d, &mut auth)
            .await
            .unwrap_err()
            .contains("no passkey")
    );
    assert_eq!(send(&d, get("/setup", None)).await.status, StatusCode::OK);
    // and a new passkey can be registered with the new token
    register(&d, &Authenticator::new()).await;
}

#[tokio::test]
async fn monitor_urls_need_no_login_and_leak_nothing() {
    let d = daemon();
    let (ok, down) = (StatusCode::OK, StatusCode::SERVICE_UNAVAILABLE);
    let check = |path: &'static str, code: StatusCode, body: &'static str| {
        let d = d.clone();
        async move {
            let r = send(&d, get(path, None)).await;
            assert_eq!((r.status, r.body.trim()), (code, body), "{path}");
            assert!(r.headers.get(header::SET_COOKIE).is_none());
        }
    };
    check("/health", ok, "ok").await;
    // never backed up: late
    check("/health/backups", down, "late").await;
    check("/health/backups/laptop", down, "late").await;
    check("/health/backups/laptop/localhost", down, "late").await;
    check("/health/backups/nope", StatusCode::NOT_FOUND, "unknown").await;
    check(
        "/health/backups/laptop/nope",
        StatusCode::NOT_FOUND,
        "unknown",
    )
    .await;

    d.db.record_attempt("laptop", "laptop@localhost", now(), true, None)
        .unwrap();
    check("/health/backups", ok, "ok").await;
    check("/health/backups/laptop/localhost", ok, "ok").await;

    // a failed verify isn't cleared by a later check that passes
    d.db.record_verify("laptop@localhost", now(), false)
        .unwrap();
    d.db.record_check("laptop@localhost", now(), true).unwrap();
    check("/health/backups/laptop", down, "check-failed").await;
    d.db.record_verify("laptop@localhost", now(), true).unwrap();
    check("/health/backups/laptop", ok, "ok").await;

    // a failed check, then a frozen repo, then a failed backup: the worst wins
    d.db.record_check("laptop@localhost", now(), false).unwrap();
    check("/health/backups/laptop", down, "check-failed").await;
    d.db.freeze("laptop@localhost", now(), "archive vanished: /secret/path")
        .unwrap();
    check("/health/backups/laptop", down, "frozen").await;
    d.db.record_attempt(
        "laptop",
        "laptop@localhost",
        now() + 1,
        false,
        Some("ssh: /secret/path"),
    )
    .unwrap();
    check("/health/backups", down, "failed").await;

    // the rest of the UI still needs a login
    assert_eq!(
        send(&d, get("/healthz", None)).await.status,
        StatusCode::SEE_OTHER
    );
}

#[test]
fn a_ceremony_flood_evicts_the_oldest() {
    let mut m = HashMap::new();
    for i in 0..MAX_CEREMONIES {
        insert_capped(&mut m, format!("flood{i}"), (), 10, 100 + i as u64);
    }
    insert_capped(&mut m, "real".into(), (), 10, 2000);
    assert_eq!(m.len(), MAX_CEREMONIES);
    assert!(m.contains_key("real"), "a new ceremony is always held");
    assert!(!m.contains_key("flood0"), "the oldest went");
    // Expired ones go first.
    insert_capped(&mut m, "later".into(), (), 1500, 3000);
    assert_eq!(m.len(), 2);
}
