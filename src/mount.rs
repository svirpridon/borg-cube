//! Client mounts (PLAN.md "Mounting on the client"): `borg mount
//! --foreground` on the client, through the same tunnel as a create, held
//! for at most `mount_max`. A mount holds the repo, so creates and
//! maintenance of that repo wait for it.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;

use crate::borg::{self, ArchiveRef, MountSpec};
use crate::config::{Host, Repo};
use crate::daemon::{Daemon, now};
use crate::ipc::{ArchiveInfo, Event, MountInfo, RunStatus};
use crate::job::{Finished, Reason, Stop};
use crate::shell::quote;
use crate::ssh::Master;
use crate::{bootstrap, maint, paths, runner, secrets};

/// How long `msg mount` waits for the mount to appear before replying.
const MOUNT_WAIT: Duration = Duration::from_secs(90);

#[derive(Debug, Clone, PartialEq)]
enum Phase {
    Starting,
    Mounted,
    Ended,
}

struct Entry {
    info: MountInfo,
    phase: watch::Receiver<Phase>,
    unmount: Option<watch::Sender<bool>>,
    expires: Option<watch::Sender<u64>>,
}

#[derive(Default)]
pub struct Mounts {
    inner: Mutex<BTreeMap<(String, String), Entry>>,
}

impl Mounts {
    pub fn list(&self) -> Vec<MountInfo> {
        self.inner
            .lock()
            .expect("lock")
            .values()
            .map(|e| e.info.clone())
            .collect()
    }

    fn update(&self, host: &str, repo: &str, f: impl FnOnce(&mut MountInfo)) -> Option<MountInfo> {
        let mut m = self.inner.lock().expect("lock");
        let e = m.get_mut(&(host.to_string(), repo.to_string()))?;
        f(&mut e.info);
        Some(e.info.clone())
    }

    fn remove(&self, host: &str, repo: &str) -> Option<MountInfo> {
        self.inner
            .lock()
            .expect("lock")
            .remove(&(host.to_string(), repo.to_string()))
            .map(|e| e.info)
    }
}

/// An archive the user named: its full id, a unique id prefix (8+ hex
/// digits), or its name (unique within the repo).
pub(crate) fn resolve_archive(d: &Daemon, repo: &str, want: &str) -> Result<ArchiveInfo, String> {
    let all = d.db.archives(repo)?;
    if let Some(a) = all.iter().find(|a| a.id == want) {
        return Ok(a.clone());
    }
    let pick = |m: Vec<&ArchiveInfo>, what: &str| match m.len() {
        1 => Ok(Some(m[0].clone())),
        0 => Ok(None),
        n => Err(format!(
            "{n} archives match {what} {want:?}; use the archive id"
        )),
    };
    if let Some(a) = pick(all.iter().filter(|a| a.name == want).collect(), "the name")? {
        return Ok(a);
    }
    if want.len() >= 8
        && want.bytes().all(|b| b.is_ascii_hexdigit())
        && let Some(a) = pick(
            all.iter().filter(|a| a.id.starts_with(want)).collect(),
            "the id prefix",
        )?
    {
        return Ok(a);
    }
    Err(format!(
        "no archive {want:?} in {repo}'s index (see `borg-cube msg archives {repo}`)"
    ))
}

fn parse_for(duration: Option<&str>, default: Duration) -> Result<Duration, String> {
    let d = match duration {
        Some(s) => humantime::parse_duration(s).map_err(|e| format!("--for {s:?}: {e}"))?,
        None => default,
    };
    if d.is_zero() {
        return Err("the duration must be more than 0".into());
    }
    Ok(d)
}

/// `msg mount`: start a mount job and wait until it is mounted (or failed,
/// or still waiting for the repo after a while).
pub async fn start(
    d: &Arc<Daemon>,
    host: &str,
    repo: &str,
    archive: Option<String>,
    duration: Option<&str>,
) -> Result<MountInfo, String> {
    if d.is_shutting_down() {
        return Err("the daemon is shutting down".into());
    }
    let cfg = d.config();
    let h = cfg
        .hosts
        .get(host)
        .ok_or_else(|| format!("no host {host:?} in the config"))?
        .clone();
    if !h.repos.iter().any(|r| r == repo) {
        return Err(format!("host {host} has no repo {repo:?}"));
    }
    let r = cfg.repos.get(repo).expect("validated").clone();
    let dur = parse_for(duration, h.mount_max)?;
    let archive = match archive {
        Some(a) => Some(resolve_archive(d, repo, &a)?),
        None => None,
    };

    let key = (host.to_string(), repo.to_string());
    let (phase_tx, mut phase_rx) = watch::channel(Phase::Starting);
    let (unmount_tx, unmount_rx) = watch::channel(false);
    let (exp_tx, exp_rx) = watch::channel(now() + dur.as_secs());
    {
        // Reserve the slot first (the run is created without this lock).
        let mut m = d.mounts.inner.lock().expect("lock");
        if let Some(e) = m.get(&key) {
            return Err(format!(
                "{repo} is already mounted on {host} (run {}); unmount it first",
                e.info.run
            ));
        }
        m.insert(
            key.clone(),
            Entry {
                info: MountInfo {
                    run: String::new(),
                    host: host.into(),
                    repo: repo.into(),
                    archive: archive.as_ref().map(|a| a.name.clone()),
                    client_path: None,
                    started: now(),
                    expires_at: *exp_rx.borrow(),
                    mounted: false,
                },
                phase: phase_rx.clone(),
                unmount: Some(unmount_tx),
                expires: Some(exp_tx),
            },
        );
    }
    let (run, cancel) = match d.start_run(host, repo, "mount") {
        Ok(x) => x,
        Err(e) => {
            d.mounts.remove(host, repo);
            return Err(e);
        }
    };
    d.mounts.update(host, repo, |i| i.run = run.clone());

    let dd = d.clone();
    let runid = run.clone();
    d.clone().spawn_task(async move {
        let stop = Stop::new(cancel, dd.shutdown_signal());
        let job = Job {
            d: dd.clone(),
            host: h,
            repo: r,
            archive,
            run: runid.clone(),
            unmount: unmount_rx,
            expires: exp_rx,
            phase: phase_tx,
        };
        let f = job.run(stop).await;
        let info = dd.mounts.remove(&job.host.name, &job.repo.name);
        let _ = job.phase.send(Phase::Ended);
        dd.finish(&runid, f);
        if let Some(mut i) = info {
            i.mounted = false;
            dd.emit(Event::MountEnded(i));
        }
    });

    let _ = tokio::time::timeout(MOUNT_WAIT, phase_rx.wait_for(|p| *p != Phase::Starting)).await;
    let info = d
        .mounts
        .inner
        .lock()
        .expect("lock")
        .get(&key)
        .map(|e| e.info.clone());
    match info {
        Some(i) => Ok(i),
        // It already ended: report why.
        None => match d.db.run(&run)? {
            Some(r) => Err(format!(
                "mount failed: {}",
                r.error.unwrap_or_else(|| format!("{:?}", r.status))
            )),
            None => Err("mount failed".into()),
        },
    }
}

/// `msg unmount`: end the mount and wait until it is gone.
pub async fn unmount(d: &Arc<Daemon>, host: &str, repo: &str) -> Result<(), String> {
    let (tx, mut phase) = {
        let m = d.mounts.inner.lock().expect("lock");
        let e = m
            .get(&(host.to_string(), repo.to_string()))
            .ok_or_else(|| format!("{repo} is not mounted on {host}"))?;
        (e.unmount.clone(), e.phase.clone())
    };
    if let Some(tx) = tx {
        let _ = tx.send(true);
    }
    let _ = tokio::time::timeout(
        Duration::from_secs(60),
        phase.wait_for(|p| *p == Phase::Ended),
    )
    .await;
    Ok(())
}

/// `msg extend`: add time (default: the host's `mount_max`).
pub fn extend(
    d: &Arc<Daemon>,
    host: &str,
    repo: &str,
    duration: Option<&str>,
) -> Result<MountInfo, String> {
    let cfg = d.config();
    let max = cfg
        .hosts
        .get(host)
        .map(|h| h.mount_max)
        .unwrap_or(Duration::from_secs(4 * 3600));
    let add = parse_for(duration, max)?.as_secs();
    let m = d.mounts.inner.lock().expect("lock");
    let e = m
        .get(&(host.to_string(), repo.to_string()))
        .ok_or_else(|| format!("{repo} is not mounted on {host}"))?;
    let tx = e.expires.clone().ok_or("mount is ending")?;
    drop(m);
    let mut new = 0;
    tx.send_modify(|t| {
        *t = (*t).max(now()) + add;
        new = *t;
    });
    d.mounts
        .update(host, repo, |i| i.expires_at = new)
        .ok_or_else(|| "the mount just ended".into())
}

struct Job {
    d: Arc<Daemon>,
    host: Host,
    repo: Repo,
    archive: Option<ArchiveInfo>,
    run: String,
    unmount: watch::Receiver<bool>,
    expires: watch::Receiver<u64>,
    phase: watch::Sender<Phase>,
}

/// Why a mount ended, besides a stop.
enum End {
    Unmounted,
    Expired,
    Exited,
}

impl Job {
    async fn run(&self, mut stop: Stop) -> Finished {
        let d = &self.d;
        let run = self.run.as_str();
        let what = format!("mount {run} on {}", self.host.name);
        let mut unmount = self.unmount.clone();

        // The repo: a mount holds it like any job.
        let _guard = match d.locks.try_acquire(&self.repo.name, &what) {
            Ok(g) => g,
            Err(holder) => {
                d.log(
                    run,
                    format!("waiting for repo {} (busy: {holder})", self.repo.name),
                );
                tokio::select! {
                    g = d.locks.acquire(&self.repo.name, &what) => g,
                    r = stop.stopped() => return Finished::stopped(r),
                    _ = unmount.wait_for(|u| *u) => return Finished {
                        error: Some("unmounted before it was mounted".into()),
                        ..Finished::ok()
                    },
                }
            }
        };
        d.mark_running(run);

        let target = runner::target(&self.host);
        let ctl =
            paths::runtime_dir().join(format!("ctl-{}-mount-{}", self.host.name, self.repo.name));
        d.log(
            run,
            format!("connecting to {}@{}", target.user, target.host),
        );
        let master = match stop.or_stop(Master::open(target, ctl)).await {
            Ok(Ok(m)) => m,
            Ok(Err(e)) => return Finished::failed(e),
            Err(r) => return Finished::stopped(r),
        };
        let mut undo = runner::Undo::default();
        let mut mount_dir = None;
        let result = self
            .steps(&master, &mut stop, &mut undo, &mut mount_dir)
            .await;
        let lost =
            result.status == RunStatus::Interrupted && result.error.as_deref() == Some(LINK_LOST);
        if lost {
            // The link dropped: borg mount may still be running on the
            // client. Reconnect and clean up there.
            master.close().await;
            self.recover(mount_dir.as_deref(), undo.dir.as_deref())
                .await;
            if let Some(l) = undo.listener.take() {
                l.stop().await;
            }
        } else {
            if let Some(dir) = &mount_dir {
                let _ = tokio::time::timeout(
                    runner::TEARDOWN_STEP,
                    master.run_script(&format!("rmdir -- {} 2>/dev/null\n", quote(dir))),
                )
                .await;
            }
            runner::teardown(d, &master, run, undo).await;
            master.close().await;
        }

        // The client had the repo (append-only, but borg 1 can still queue
        // a delete): the tamper check, as after a create.
        if stop.now().is_none()
            && let Ok(b) = borg::backend(&self.repo)
        {
            match maint::reconcile(d, &self.repo, b.as_ref(), Some(&what), run, &mut stop).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => d.log(run, format!("tamper check: {e}")),
                Err(_) => {}
            }
        }
        result
    }

    async fn steps(
        &self,
        m: &Master,
        stop: &mut Stop,
        undo: &mut runner::Undo,
        mount_dir: &mut Option<String>,
    ) -> Finished {
        let d = &self.d;
        let run = self.run.as_str();
        let host = &self.host;
        let backend = match borg::backend(&self.repo) {
            Ok(b) => b,
            Err(e) => return Finished::failed(e),
        };
        let t = match runner::open_tunnel(
            d,
            m,
            host,
            &host.mount_command,
            &self.repo,
            backend.as_ref(),
            run,
            stop,
            undo,
        )
        .await
        {
            Ok(t) => t,
            Err(f) => return f,
        };
        if !t.preflight.fuse {
            return Finished::failed(format!(
                "{} has no /dev/fuse: mounting needs FUSE on the client",
                host.name
            ));
        }
        let base = host
            .mount_point
            .clone()
            .unwrap_or_else(|| format!("{}/borg-cube", t.preflight.home.trim_end_matches('/')));
        if !base.starts_with('/') {
            return Finished::failed("cannot tell the client's home directory");
        }
        let dir = format!("{base}/{}", self.repo.name);
        let fusermount = t.preflight.fusermount.clone();

        // A stale mount left by a job that died without teardown.
        let sweep = format!(
            "if grep -qs ' {dir} fuse' /proc/mounts; then {} 2>/dev/null; fi\n",
            unmount_cmd(fusermount.as_deref(), &dir, true),
            dir = dir
        );
        let _ = m.run_script(&sweep).await;

        let passphrase = match secrets::passphrase(&self.repo.name) {
            Ok(p) => p,
            Err(e) => return Finished::failed(e),
        };
        // Through sudo the mount belongs to root: let the login user in.
        let options: Vec<String> = if host
            .mount_command
            .iter()
            .any(|w| w == "sudo" || w.ends_with("/sudo"))
        {
            vec!["allow_other".into()]
        } else {
            Vec::new()
        };
        let mut argv = host.mount_command.clone();
        argv.extend(backend.mount_args(&MountSpec {
            archive: self.archive.as_ref().map(|a| ArchiveRef {
                name: &a.name,
                id: &a.id,
            }),
            mount_point: &dir,
            options: &options,
        }));
        let env = backend.non_interactive_env();
        // The parent is 0700, so other local users can't reach the mount.
        let pre = vec![
            format!("mkdir -p -- {}", quote(&base)),
            format!("chmod 700 -- {}", quote(&base)),
            format!("mkdir -p -- {}", quote(&dir)),
        ];
        let script = bootstrap::job_script(&bootstrap::Job {
            dir: &t.dir,
            relay: t.relay,
            passphrase_env: backend.passphrase_env(),
            passphrase: &passphrase,
            repo_url: &t.url,
            env: &env,
            pre: &pre,
            argv: &argv,
        });
        drop(passphrase);
        *mount_dir = Some(dir.clone());
        d.log(
            run,
            format!(
                "borg mount {}{} -> {}:{dir}",
                self.repo.name,
                self.archive
                    .as_ref()
                    .map(|a| format!("::{}", a.name))
                    .unwrap_or_default(),
                host.name
            ),
        );
        let mut job = match runner::spawn_job(d, m, run, &self.repo, script).await {
            Ok(j) => j,
            Err(f) => return f,
        };

        // Wait for it to show up in /proc/mounts.
        let probe = format!("grep -qs ' {dir} fuse' /proc/mounts\n");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let mounted = loop {
            if let Ok(Some(_)) = job.child.try_wait() {
                break false;
            }
            if m.run_script(&probe).await.is_ok_and(|o| o.status.success()) {
                break true;
            }
            if tokio::time::Instant::now() > deadline {
                break false;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                r = stop.stopped() => {
                    runner::interrupt(d, m, run, &mut job, r.text()).await;
                    let _ = job.finish().await;
                    return Finished::stopped(r);
                }
            }
        };
        if !mounted {
            if job.child.try_wait().ok().flatten().is_none() {
                runner::interrupt(d, m, run, &mut job, "not mounted after 60s").await;
            }
            let (code, _, last_error) = job.finish().await;
            return Finished {
                exit_code: code,
                ..Finished::failed(format!(
                    "borg mount did not mount{}",
                    last_error.map(|e| format!(": {e}")).unwrap_or_default()
                ))
            };
        }
        let info = d.mounts.update(&host.name, &self.repo.name, |i| {
            i.mounted = true;
            i.client_path = Some(dir.clone());
        });
        let _ = self.phase.send(Phase::Mounted);
        d.log(run, format!("mounted at {}:{dir}", host.name));
        if let Some(i) = info {
            d.emit(Event::MountStarted(i));
        }

        // Held until unmount, expiry, cancel/shutdown, or borg exiting.
        let mut unmount = self.unmount.clone();
        let mut expires = self.expires.clone();
        let end: Result<End, Reason> = loop {
            let at = *expires.borrow();
            let left = Duration::from_secs(at.saturating_sub(now()));
            tokio::select! {
                _ = job.child.wait() => break Ok(End::Exited),
                r = stop.stopped() => break Err(r),
                _ = unmount.wait_for(|u| *u) => break Ok(End::Unmounted),
                _ = tokio::time::sleep(left) => {
                    if now() >= *expires.borrow() { break Ok(End::Expired) }
                }
                _ = expires.changed() => {}
            }
        };
        let why = match &end {
            Ok(End::Unmounted) => "unmount".to_string(),
            Ok(End::Expired) => "mount_max reached".to_string(),
            Ok(End::Exited) => String::new(),
            Err(r) => r.text().to_string(),
        };
        if !matches!(end, Ok(End::Exited)) {
            runner::interrupt(d, m, run, &mut job, &why).await;
        }
        let (code, _, last_error) = job.finish().await;
        // ssh exits 255 (or dies by a signal) when the link drops.
        if matches!(end, Ok(End::Exited)) && (code == Some(255) || code.is_none()) {
            return Finished {
                status: RunStatus::Interrupted,
                exit_code: code,
                error: Some(LINK_LOST.into()),
                archive: None,
            };
        }
        // Still mounted (borg didn't unmount on SIGINT): force it.
        if m.run_script(&probe).await.is_ok_and(|o| o.status.success()) {
            d.log(run, "still mounted after borg exited: unmounting");
            let _ = m
                .run_script(&format!(
                    "{}\n",
                    unmount_cmd(fusermount.as_deref(), &dir, true)
                ))
                .await;
        }
        match end {
            Ok(End::Unmounted) | Ok(End::Expired) => Finished {
                exit_code: code,
                error: Some(why),
                ..Finished::ok()
            },
            Ok(End::Exited) => Finished {
                exit_code: code,
                ..Finished::failed(format!(
                    "borg mount exited (exit {}){}",
                    code.map(|c| c.to_string()).unwrap_or("signal".into()),
                    last_error.map(|e| format!(": {e}")).unwrap_or_default()
                ))
            },
            Err(r) => Finished {
                exit_code: code,
                ..Finished::stopped(r)
            },
        }
    }

    /// After a dropped link: a fresh connection to stop borg mount, unmount,
    /// and remove the mount dir and the job dir. Best effort; if the client
    /// is gone, the next mount's sweep cleans up.
    async fn recover(&self, mount_dir: Option<&str>, job_dir: Option<&str>) {
        let d = &self.d;
        let run = self.run.as_str();
        d.log(run, "link lost: reconnecting to clean up on the client");
        let ctl = paths::runtime_dir().join(format!(
            "ctl-{}-mount-{}-recover",
            self.host.name, self.repo.name
        ));
        let m = match tokio::time::timeout(
            Duration::from_secs(30),
            Master::open(runner::target(&self.host), ctl),
        )
        .await
        {
            Ok(Ok(m)) => m,
            Ok(Err(e)) => {
                d.log(run, format!("cleanup: {e}"));
                return;
            }
            Err(_) => {
                d.log(run, "cleanup: timed out connecting");
                return;
            }
        };
        let mut s = String::new();
        if let Some(dir) = mount_dir {
            // borg mount's own process: find it by its mount point.
            s.push_str(&format!(
                "for p in $(pgrep -f -- {pat}); do kill -INT \"$p\" 2>/dev/null; done\nsleep 2\n",
                pat = quote(&format!("mount --foreground.* {dir}$"))
            ));
            s.push_str(&format!(
                "if grep -qs ' {dir} fuse' /proc/mounts; then fusermount3 -u -z {q} 2>/dev/null || fusermount -u -z {q} 2>/dev/null; fi\nrmdir -- {q} 2>/dev/null\n",
                q = quote(dir)
            ));
        }
        if let Some(j) = job_dir {
            s.push_str(&format!("rm -rf -- {}\n", quote(j)));
        }
        match tokio::time::timeout(Duration::from_secs(60), m.run_script(&s)).await {
            Ok(Ok(_)) => d.log(run, "cleanup on the client done"),
            Ok(Err(e)) => d.log(run, format!("cleanup: {e}")),
            Err(_) => d.log(run, "cleanup: timed out"),
        }
        m.close().await;
    }
}

const LINK_LOST: &str = "connection to the client was lost";

fn unmount_cmd(fusermount: Option<&str>, dir: &str, lazy: bool) -> String {
    let z = if lazy { " -z" } else { "" };
    match fusermount {
        Some(f) => format!("{f} -u{z} -- {}", quote(dir)),
        None => format!("umount{} -- {}", if lazy { " -l" } else { "" }, quote(dir)),
    }
}
