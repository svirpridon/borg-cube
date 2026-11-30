//! The scheduler (PLAN.md "Sleepy machines"): cron fire times make
//! targets due; a due host is probed every `probe_every` (with an optional
//! Wake-on-LAN first) and backed up as soon as it answers. Repo checks are
//! due the same way on their own `check_schedule`.

use std::sync::Arc;
use std::time::Duration;

use chrono::{Local, TimeZone};
use croner::Cron;
use tracing::{debug, info, warn};

use crate::config::{Host, WakeOnLan};
use crate::daemon::{Daemon, now};
use crate::hostkeys;
use crate::maint::Op;
use crate::ssh::{self, Target};

/// How often the scheduler looks at what's due.
pub const TICK: Duration = Duration::from_secs(15);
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

/// A check is due when its schedule has fired since the last check, or
/// (never checked) since borg-cube first saw the repo.
pub fn check_due(schedule: &str, now: u64, last_check: Option<u64>, first_seen: u64) -> bool {
    prev_fire(schedule, now).is_some_and(|f| f > last_check.unwrap_or(first_seen))
}

/// The scheduler loop; returns at shutdown.
pub async fn run(d: Arc<Daemon>) {
    let mut shutdown = d.shutdown_signal();
    loop {
        d.sched_ticked();
        tick(&d);
        tokio::select! {
            _ = tokio::time::sleep(TICK) => {}
            _ = d.sched_wakeup() => {}
            _ = shutdown.changed() => return,
        }
        if *shutdown.borrow() {
            return;
        }
    }
}

fn tick(d: &Arc<Daemon>) {
    let cfg = d.config();
    let now = now();
    let targets = d.target_states();
    for host in cfg.hosts.values() {
        let due: Vec<String> = host
            .repos
            .iter()
            .filter(|r| {
                let last = targets
                    .get(&(host.name.clone(), (*r).clone()))
                    .and_then(|t| t.last_success);
                target_due(host.schedule_for(r), now, last)
            })
            .cloned()
            .collect();
        if due.is_empty() {
            d.host_not_due(&host.name);
            continue;
        }
        if !d.claim_probe(&host.name, now) {
            continue;
        }
        debug!(host = %host.name, ?due, "due; probing");
        let d = d.clone();
        let host = host.clone();
        d.clone().spawn_task(async move {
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
        let Ok(st) = d.db.repo_state(&repo.name, now) else {
            continue;
        };
        if st.frozen.is_some()
            || !check_due(&repo.check_schedule, now, st.last_check, st.first_seen)
            || d.has_live_job("check", &repo.name)
        {
            continue;
        }
        info!(repo = %repo.name, "check due");
        if let Err(e) = d.start_repo_op(&repo.name, Op::Check) {
            warn!(repo = %repo.name, "check not started: {e}");
        }
    }
}

async fn probe_with_wake(host: &Host) -> Result<(), String> {
    let t = Target {
        user: host.ssh.user.clone(),
        host: host.ssh.host.clone(),
        port: host.ssh.port,
        alias: hostkeys::host_alias(&host.name),
    };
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
    fn check_waits_for_the_first_fire_after_first_seen() {
        let every5 = "*/5 * * * *";
        let p = prev_fire(every5, T).unwrap();
        assert!(!check_due(every5, T, None, p + 1));
        assert!(check_due(every5, T + 300, None, p + 1));
        assert!(!check_due(every5, T + 300, Some(T + 299), 0));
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
