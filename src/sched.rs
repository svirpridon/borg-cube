//! The scheduler (PLAN.md "Sleepy machines"): cron fire times make
//! targets due; a due host is probed every `probe_every` (with an optional
//! Wake-on-LAN first) and backed up as soon as it answers. Repo checks are
//! due the same way on their own `check_schedule`, and verifies on
//! `verify_schedule`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use chrono::{Local, TimeZone};
use croner::Cron;
use tracing::{debug, info, warn};

use crate::config::{Host, Repo, WakeOnLan};
use crate::daemon::{Daemon, now};
use crate::db::{RepoState, TargetState};
use crate::ipc::RunKind;
use crate::maint::Op;
use crate::ssh::{self, Target};

/// The longest the scheduler sleeps, even with nothing coming up (a
/// backstop: everything that matters either has a time or wakes it).
const MAX_SLEEP: u64 = 3600;
/// After a Wake-on-LAN packet, how long to keep probing.
const WAKE_WAIT: Duration = Duration::from_secs(120);

fn parse(expr: &str) -> Option<Cron> {
    std::str::FromStr::from_str(expr).ok()
}

fn local(t: u64) -> Option<chrono::DateTime<Local>> {
    Local.timestamp_opt(i64::try_from(t).ok()?, 0).single()
}

/// The schedule's most recent fire time at or before `now`.
pub fn prev_fire(expr: &str, now: u64) -> Option<u64> {
    let c = parse(expr)?;
    let t = c.find_previous_occurrence(&local(now)?, true).ok()?;
    u64::try_from(t.timestamp()).ok()
}

/// The schedule's next fire time after `now`.
pub fn next_fire(expr: &str, now: u64) -> Option<u64> {
    let c = parse(expr)?;
    let t = c.find_next_occurrence(&local(now)?, false).ok()?;
    u64::try_from(t.timestamp()).ok()
}

/// `schedule = "manual"`: never due; backed up only on `msg run`.
pub const MANUAL: &str = "manual";

/// A target is due when its schedule has fired since its last success.
/// Several missed fire times still make it due only once.
pub fn target_due(schedule: &str, now: u64, last_success: Option<u64>) -> bool {
    if schedule == MANUAL {
        return false;
    }
    match last_success {
        None => true,
        Some(t) => prev_fire(schedule, now).is_some_and(|f| f > t),
    }
}

/// A target is late when its schedule has fired at least twice since its
/// last success (or it has never succeeded): one missed backup is normal
/// for a machine that sleeps, two are worth a look.
pub fn target_late(schedule: &str, now: u64, last_success: Option<u64>) -> bool {
    if schedule == MANUAL {
        return false;
    }
    let Some(last) = last_success else {
        return true;
    };
    prev_fire(schedule, now)
        .and_then(|p| prev_fire(schedule, p.saturating_sub(1)))
        .is_some_and(|f| f > last)
}

/// A check is due when its schedule has fired since the last check, or
/// (never checked) since borg-cube first saw the repo.
pub fn check_due(schedule: &str, now: u64, last_check: Option<u64>, first_seen: u64) -> bool {
    prev_fire(schedule, now).is_some_and(|f| f > last_check.unwrap_or(first_seen))
}

/// Which repo check is due, if any. A verify does everything a check does
/// (and records one), so when both are due only the verify runs.
pub fn repo_check_due(repo: &Repo, now: u64, st: &RepoState) -> Option<Op> {
    if check_due(&repo.verify_schedule, now, st.last_verify, st.first_seen) {
        Some(Op::Verify)
    } else if check_due(&repo.check_schedule, now, st.last_check, st.first_seen) {
        Some(Op::Check)
    } else {
        None
    }
}

/// The scheduler loop: start what's due, then sleep until the next thing
/// that will be (a cron fire, a probe), or until woken (a
/// probe or session ending). Returns at shutdown.
pub async fn run(d: Arc<Daemon>) {
    let mut shutdown = d.shutdown_signal();
    loop {
        let next = tick(&d);
        d.sched_next.store(next, Ordering::SeqCst);
        let sleep = Duration::from_secs(next.saturating_sub(now()).max(1));
        tokio::select! {
            _ = tokio::time::sleep(sleep) => {}
            _ = d.sched_wake.notified() => {}
            _ = shutdown.changed() => return,
        }
    }
}

/// The vaults whose repo of `host` is due (what `start_session` takes);
/// `at` gets the next fire time of each that isn't.
fn due_vaults(
    host: &Host,
    targets: &HashMap<(String, String), TargetState>,
    now: u64,
    at: &mut impl FnMut(Option<u64>),
) -> Vec<String> {
    let mut due = Vec::new();
    for (v, r) in host.vaults.iter().zip(&host.repos) {
        let last = (targets.get(&(host.name.clone(), r.clone()))).and_then(|t| t.last_success);
        if target_due(host.schedule_for(r), now, last) {
            due.push(v.clone());
        } else {
            at(next_fire(host.schedule_for(r), now));
        }
    }
    due
}

/// Start what's due; returns when something next will be.
fn tick(d: &Arc<Daemon>) -> u64 {
    let cfg = d.config();
    let now = now();
    let mut next = now + MAX_SLEEP;
    let mut at = |t: Option<u64>| {
        if let Some(t) = t.filter(|t| *t > now) {
            next = next.min(t);
        }
    };
    let targets = d.db.target_states().unwrap_or_default();
    for host in cfg.hosts.values() {
        let due = due_vaults(host, &targets, now, &mut at);
        if due.is_empty() {
            d.host_not_due(&host.name);
            continue;
        }
        if let Err(when) = d.claim_probe(&host.name, now) {
            at(when);
            continue;
        }
        debug!(host = %host.name, ?due, "due; probing");
        let dd = d.clone();
        let host = host.clone();
        d.spawn_task(async move {
            let d = dd;
            let reachable = probe_with_wake(&host).await;
            d.probe_done(&host.name, reachable.clone().err());
            match reachable {
                Ok(()) => {
                    if let Err(e) = d.start_session(&host.name, Some(due)) {
                        debug!(host = %host.name, "not started: {e}");
                    }
                }
                Err(e) => debug!(host = %host.name, "unreachable: {e}"),
            }
        });
    }

    for repo in cfg.repos.values() {
        let Ok(st) = d.db.repo_state(&repo.name) else {
            continue;
        };
        let Some(op) = repo_check_due(repo, now, &st) else {
            at(next_fire(&repo.check_schedule, now));
            at(next_fire(&repo.verify_schedule, now));
            continue;
        };
        if st.frozen.is_some()
            || d.has_live_job(RunKind::Check, &repo.name)
            || d.has_live_job(RunKind::Verify, &repo.name)
        {
            continue;
        }
        let what = op.kind();
        info!(repo = %repo.name, "{what} due");
        if let Err(e) = d.start_repo_op(&repo.name, op) {
            warn!(repo = %repo.name, "{what} not started: {e}");
        }
    }
    next
}

async fn probe_with_wake(host: &Host) -> Result<(), String> {
    let t = Target::host(host);
    let first = ssh::probe(&t).await;
    let Some(wol) = &host.wake_on_lan else {
        return first;
    };
    if first.is_ok() {
        return first;
    }
    if let Err(e) = wake(wol) {
        warn!(host = %host.name, "wake-on-lan: {e}");
        return first;
    }
    info!(host = %host.name, "sent wake-on-lan; waiting for it to answer");
    let deadline = tokio::time::Instant::now() + WAKE_WAIT;
    let mut last = first;
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(10)).await;
        last = ssh::probe(&t).await;
        if last.is_ok() {
            break;
        }
    }
    last
}

/// The Wake-on-LAN magic packet: 6 × 0xff, then the MAC 16 times.
pub fn magic_packet(mac: &str) -> Result<Vec<u8>, String> {
    let bytes: Vec<u8> = mac
        .split([':', '-'])
        .map(|h| u8::from_str_radix(h, 16))
        .collect::<Result<_, _>>()
        .map_err(|_| format!("bad MAC address {mac:?}"))?;
    if bytes.len() != 6 {
        return Err(format!("bad MAC address {mac:?}"));
    }
    let mut p = vec![0xff; 6];
    for _ in 0..16 {
        p.extend_from_slice(&bytes);
    }
    Ok(p)
}

fn wake(w: &WakeOnLan) -> Result<(), String> {
    let packet = magic_packet(&w.mac)?;
    let addr = if w.broadcast.contains(':') {
        w.broadcast.clone()
    } else {
        format!("{}:9", w.broadcast)
    };
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
    sock.set_broadcast(true).map_err(|e| e.to_string())?;
    sock.send_to(&packet, &addr)
        .map_err(|e| format!("{addr}: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleeps_until_the_next_fire() {
        let cfg = crate::config::parse(
            r#"
[web]
origin = "https://b.example.com"
[vault.localhost]
path = "/srv/borg"
check_schedule = "manual"
verify_schedule = "manual"
[backup.h]
vaults   = ["localhost"]
user     = "me"
host_key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKey"
sources  = ["/home"]
schedule = "0 3 * * *"
"#,
        )
        .unwrap();
        let d = Daemon::new(cfg, crate::db::Db::memory());
        let t = now();
        // Backed up just now: not due, so the next 03:00 is the next event.
        d.db.record_attempt("h", "h@localhost", t, true, None)
            .unwrap();
        let next = tick(&d);
        assert_eq!(
            Some(next),
            next_fire("0 3 * * *", t)
                .filter(|f| *f < t + MAX_SLEEP)
                .or(Some(t + MAX_SLEEP))
        );
    }

    #[test]
    fn due_targets_are_named_by_vault() {
        let cfg = crate::config::parse(
            r#"
[web]
origin = "https://b.example.com"
[vault.localhost]
path = "/srv/borg"
[vault.off]
user = "u"
host_key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKey"
[backup.h]
vaults    = ["localhost", "off"]
user      = "me"
host_key  = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKey"
sources   = ["/home"]
schedules = { off = "manual" }
"#,
        )
        .unwrap();
        let h = &cfg.hosts["h"];
        let mut next = Vec::new();
        let due = due_vaults(h, &HashMap::new(), T, &mut |t| next.push(t));
        assert_eq!(due, ["localhost"], "never backed up; off is manual");
        assert_eq!(next, [None], "manual never fires");
        let mut targets = HashMap::new();
        targets.insert(
            ("h".to_string(), "h@localhost".to_string()),
            TargetState {
                last_success: Some(T),
                ..Default::default()
            },
        );
        assert!(due_vaults(h, &targets, T, &mut |_| {}).is_empty());
    }

    // Tests run with TZ unset or whatever the machine has; use UTC
    // instants and schedules where the zone can't matter (every N minutes).
    const T: u64 = 1_796_000_000; // 2026-11-29T...

    #[test]
    fn prev_and_next() {
        let p = prev_fire("*/5 * * * *", T).unwrap();
        let n = next_fire("*/5 * * * *", T).unwrap();
        assert!(p <= T && T < n);
        assert_eq!(n - p, 300);
        assert_eq!(p % 300, 0);
    }

    #[test]
    fn missed_fire_times_make_one_due() {
        let hourly = "0 * * * *";
        let last = prev_fire(hourly, T).unwrap();
        // just succeeded after the last fire: not due
        assert!(!target_due(hourly, T, Some(last + 1)));
        // asleep for 3 fire times: due (once; a success clears it)
        assert!(target_due(hourly, T + 3 * 3600, Some(last + 1)));
        assert!(!target_due(hourly, T + 3 * 3600, Some(T + 3 * 3600)));
        // never succeeded: due
        assert!(target_due(hourly, T, None));
        // manual: never
        assert!(!target_due(MANUAL, T, None));
        assert_eq!(next_fire(MANUAL, T), None);
    }

    #[test]
    fn late_after_two_missed_fire_times() {
        let hourly = "0 * * * *";
        let last = prev_fire(hourly, T).unwrap();
        assert!(!target_late(hourly, T, Some(last + 1)));
        // one fire missed: due, not late
        assert!(target_due(hourly, T + 3600, Some(last + 1)));
        assert!(!target_late(hourly, T + 3600, Some(last + 1)));
        // two missed: late
        assert!(target_late(hourly, T + 2 * 3600, Some(last + 1)));
        assert!(target_late(hourly, T, None));
        assert!(!target_late(MANUAL, T, None));
    }

    #[test]
    fn check_waits_for_the_first_fire_after_first_seen() {
        let every5 = "*/5 * * * *";
        let p = prev_fire(every5, T).unwrap();
        assert!(!check_due(every5, T, None, p + 1));
        assert!(check_due(every5, T + 300, None, p + 1));
        assert!(!check_due(every5, T + 300, Some(T + 299), 0));
    }

    #[test]
    fn a_due_verify_replaces_the_check() {
        let cfg = crate::config::parse(
            r#"
[web]
origin = "https://b.example.com"
[vault.localhost]
path = "/srv/borg"
check_schedule  = "*/5 * * * *"
verify_schedule = "*/10 * * * *"
[backup.h]
vaults   = ["localhost"]
user     = "me"
host_key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKey"
sources  = ["/home"]
"#,
        )
        .unwrap();
        let r = &cfg.repos["h@localhost"];
        let p10 = prev_fire("*/10 * * * *", T).unwrap();
        let st = |check: u64, verify: Option<u64>| RepoState {
            first_seen: p10 - 1,
            last_check: Some(check),
            last_verify: verify,
            ..Default::default()
        };
        // never verified, both fired: only the verify runs
        assert_eq!(repo_check_due(r, T, &st(0, None)), Some(Op::Verify));
        // verified after the last fire of both: nothing
        assert_eq!(repo_check_due(r, T, &st(T, Some(T))), None);
        // verified at T; at T+5m only the check schedule has fired again
        let t5 = next_fire("*/5 * * * *", T).unwrap();
        if t5 != next_fire("*/10 * * * *", T).unwrap() {
            assert_eq!(repo_check_due(r, t5, &st(T, Some(T))), Some(Op::Check));
        }
        // manual verify: only checks
        let mut m = r.clone();
        m.verify_schedule = MANUAL.into();
        assert_eq!(repo_check_due(&m, T, &st(0, None)), Some(Op::Check));
    }

    #[test]
    fn wol_packet() {
        let p = magic_packet("aa:bb:cc:dd:ee:ff").unwrap();
        assert_eq!(p.len(), 102);
        assert_eq!(&p[..6], &[0xff; 6]);
        assert_eq!(&p[6..12], &[0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
        assert!(magic_packet("aa:bb").is_err());
    }
}
