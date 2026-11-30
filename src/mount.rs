//! Client mounts (PLAN.md "Mounting on the client"): `borg mount
//! --foreground` on the client, through the same tunnel as a create, held
//! for at most `mount_max`. A mount holds the repo, so creates and
//! maintenance of that repo wait for it.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;

use crate::bootstrap::Preflight;
use crate::borg::{self, ArchiveRef, MountSpec};
use crate::config::{Host, Repo};
use crate::daemon::{Daemon, now};
use crate::ipc::{ArchiveInfo, Event, MountInfo, RunStatus};
use crate::job::{self, Finished, JobError, Reason, Stop};
use crate::runner::{JobProc, Tunnel};
use crate::shell::quote;
use crate::ssh::{Master, Target};
use crate::{maint, paths, runner};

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
    unmount: watch::Sender<bool>,
    expires: watch::Sender<u64>,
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

    fn get(&self, host: &str, repo: &str) -> Option<MountInfo> {
        self.inner
            .lock()
            .expect("lock")
            .get(&(host.to_string(), repo.to_string()))
            .map(|e| e.info.clone())
    }

    /// Claim (host, repo) for a new mount: the table entry, and the job's
    /// ends of its channels. Refused while another mount has it.
    fn reserve(&self, info: MountInfo) -> Result<(Channels, watch::Receiver<Phase>), String> {
        let key = (info.host.clone(), info.repo.clone());
        let mut m = self.inner.lock().expect("lock");
        if let Some(e) = m.get(&key) {
            return Err(format!(
                "{} is already mounted on {} (run {}); unmount it first",
                key.1, key.0, e.info.run
            ));
        }
        let (phase_tx, phase_rx) = watch::channel(Phase::Starting);
        let (unmount_tx, unmount_rx) = watch::channel(false);
        let (expires_tx, expires_rx) = watch::channel(info.expires_at);
        m.insert(
            key,
            Entry {
                info,
                phase: phase_rx.clone(),
                unmount: unmount_tx,
                expires: expires_tx,
            },
        );
        let ch = Channels {
            phase: phase_tx,
            unmount: unmount_rx,
            expires: expires_rx,
        };
        Ok((ch, phase_rx))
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

    // Reserve the slot first (the run is created without its lock).
    let (ch, mut phase) = d.mounts.reserve(MountInfo {
        run: String::new(),
        host: host.into(),
        repo: repo.into(),
        archive: archive.as_ref().map(|a| a.name.clone()),
        client_path: None,
        started: now(),
        expires_at: now() + dur.as_secs(),
        mounted: false,
    })?;
    let (run, cancel) = d
        .start_run(host, repo, "mount")
        .inspect_err(|_| drop(d.mounts.remove(host, repo)))?;
    d.mounts.update(host, repo, |i| i.run = run.clone());

    let job = Job {
        d: d.clone(),
        host: h,
        repo: r,
        archive,
        run: run.clone(),
        ch,
    };
    d.clone().spawn_task(async move {
        let stop = Stop::new(cancel, job.d.shutdown_signal());
        let f = job.run(stop).await;
        let d = &job.d;
        let info = d.mounts.remove(&job.host.name, &job.repo.name);
        let _ = job.ch.phase.send(Phase::Ended);
        d.finish(&job.run, f);
        if let Some(mut i) = info {
            i.mounted = false;
            d.emit(Event::MountEnded(i));
        }
    });

    let _ = tokio::time::timeout(MOUNT_WAIT, phase.wait_for(|p| *p != Phase::Starting)).await;
    if let Some(i) = d.mounts.get(host, repo) {
        return Ok(i);
    }
    // It already ended: report why.
    Err(match d.db.run(&run)? {
        Some(r) => format!(
            "mount failed: {}",
            r.error.unwrap_or_else(|| format!("{:?}", r.status))
        ),
        None => "mount failed".into(),
    })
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
    let _ = tx.send(true);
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
    let max = d
        .config()
        .hosts
        .get(host)
        .ok_or_else(|| format!("no host {host:?} in the config"))?
        .mount_max;
    let add = parse_for(duration, max)?.as_secs();
    let tx = d
        .mounts
        .inner
        .lock()
        .expect("lock")
        .get(&(host.to_string(), repo.to_string()))
        .ok_or_else(|| format!("{repo} is not mounted on {host}"))?
        .expires
        .clone();
    let mut new = 0;
    tx.send_modify(|t| {
        *t = (*t).max(now()) + add;
        new = *t;
    });
    d.mounts
        .update(host, repo, |i| i.expires_at = new)
        .ok_or_else(|| "the mount just ended".into())
}

/// The job's ends of a mount's channels (the table entry has the others).
struct Channels {
    phase: watch::Sender<Phase>,
    unmount: watch::Receiver<bool>,
    expires: watch::Receiver<u64>,
}

struct Job {
    d: Arc<Daemon>,
    host: Host,
    repo: Repo,
    archive: Option<ArchiveInfo>,
    run: String,
    ch: Channels,
}

/// Where the mount goes on the client.
struct Place {
    /// `mount_point`: made 0700, so other local users can't reach the mount.
    base: String,
    dir: String,
    /// `fusermount3` or `fusermount`, else `umount`.
    fusermount: Option<String>,
}

impl Place {
    /// A shell test: is it mounted?
    fn mounted(&self) -> String {
        format!("grep -qs ' {} fuse' /proc/mounts", self.dir)
    }

    /// A lazy unmount: it goes even while something still uses the mount.
    fn unmount(&self) -> String {
        let q = quote(&self.dir);
        match &self.fusermount {
            Some(f) => format!("{f} -u -z -- {q}"),
            None => format!("umount -l -- {q}"),
        }
    }
}

async fn is_mounted(m: &Master, place: &Place) -> bool {
    (m.run_script(&format!("{}\n", place.mounted())).await).is_ok_and(|o| o.status.success())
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
        let mut unmount = self.ch.unmount.clone();

        // The repo: a mount holds it like any job.
        let _guard = tokio::select! {
            g = d.lock_repo(&self.repo.name, &what, run, &mut stop) => match g {
                Ok(g) => g,
                Err(r) => return Finished::stopped(r),
            },
            _ = unmount.wait_for(|u| *u) => return Finished {
                error: Some("unmounted before it was mounted".into()),
                ..Finished::ok()
            },
        };
        d.mark_running(run);

        let target = Target::host(&self.host);
        let ctl =
            paths::runtime_dir().join(format!("ctl-{}-mount-{}", self.host.name, self.repo.name));
        d.log(
            run,
            format!("connecting to {}@{}", target.user, target.host),
        );
        let master = match stop.run(Master::open(target, ctl)).await {
            Ok(m) => m,
            Err(e) => return e.into(),
        };
        let mut undo = runner::Undo::default();
        let mut mount_dir = None;
        let result = (self
            .steps(&master, &mut stop, &mut undo, &mut mount_dir)
            .await)
            .unwrap_or_else(Finished::from);
        let lost = result.status == RunStatus::Interrupted
            && result.error.as_deref() == Some(runner::LINK_LOST);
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
            && let Err(JobError::Failed(e)) =
                maint::reconcile(d, &self.repo, Some(&what), run, &mut stop).await
        {
            d.log(run, format!("tamper check: {e}"));
        }
        result
    }

    async fn steps(
        &self,
        m: &Master,
        stop: &mut Stop,
        undo: &mut runner::Undo,
        mount_dir: &mut Option<String>,
    ) -> Result<Finished, JobError> {
        let (d, run, host) = (&self.d, self.run.as_str(), &self.host);
        let t = runner::open_tunnel(d, m, host, &host.mount_command, &self.repo, run, stop, undo)
            .await?;
        let place = self.place(m, &t.preflight).await?;
        *mount_dir = Some(place.dir.clone());
        let job = self.launch(m, &t, &place).await?;
        let mut job = match self.wait_until_mounted(m, job, &place, stop).await {
            Ok(j) => j,
            Err(f) => return Ok(f),
        };
        let info = d.mounts.update(&host.name, &self.repo.name, |i| {
            i.mounted = true;
            i.client_path = Some(place.dir.clone());
        });
        let _ = self.ch.phase.send(Phase::Mounted);
        d.log(run, format!("mounted at {}:{}", host.name, place.dir));
        if let Some(i) = info {
            d.emit(Event::MountStarted(i));
        }
        let end = self.hold(&mut job, stop).await;
        Ok(self.end(m, job, end, &place).await)
    }

    /// Where to mount, after checking the client can, and clearing a stale
    /// mount left there by a job that died without teardown.
    async fn place(&self, m: &Master, p: &Preflight) -> Result<Place, String> {
        if !p.fuse {
            return Err(format!(
                "{} has no /dev/fuse: mounting needs FUSE on the client",
                self.host.name
            ));
        }
        let base = (self.host.mount_point.clone())
            .unwrap_or_else(|| format!("{}/borg-cube", p.home.trim_end_matches('/')));
        if !base.starts_with('/') {
            return Err("cannot tell the client's home directory".into());
        }
        let place = Place {
            dir: format!("{base}/{}", self.repo.name),
            base,
            fusermount: p.fusermount.clone(),
        };
        let sweep = format!(
            "if {}; then {} 2>/dev/null; fi\n",
            place.mounted(),
            place.unmount()
        );
        let _ = m.run_script(&sweep).await;
        Ok(place)
    }

    /// Start `borg mount --foreground` on the client.
    async fn launch(&self, m: &Master, t: &Tunnel, place: &Place) -> Result<JobProc, JobError> {
        let host = &self.host;
        // Through sudo the mount belongs to root: let the login user in.
        let sudo = (host.mount_command.iter()).any(|w| w == "sudo" || w.ends_with("/sudo"));
        let options = if sudo {
            vec!["allow_other".to_string()]
        } else {
            Vec::new()
        };
        let mut argv = host.mount_command.clone();
        argv.extend(borg::backend(&self.repo).mount_args(&MountSpec {
            archive: (self.archive.as_ref()).map(|a| ArchiveRef {
                name: &a.name,
                id: &a.id,
            }),
            mount_point: &place.dir,
            options: &options,
        }));
        let pre = [
            format!("mkdir -p -- {}", quote(&place.base)),
            format!("chmod 700 -- {}", quote(&place.base)),
            format!("mkdir -p -- {}", quote(&place.dir)),
        ];
        let what = match &self.archive {
            Some(a) => format!("{}::{}", self.repo.name, a.name),
            None => self.repo.name.clone(),
        };
        let (d, run) = (&self.d, self.run.as_str());
        d.log(
            run,
            format!("borg mount {what} -> {}:{}", host.name, place.dir),
        );
        runner::launch(d, m, &self.repo, t, &argv, &pre, run).await
    }

    /// Wait (up to 60 s) for the mount to show up in /proc/mounts. On
    /// failure or a stop, borg is stopped and the run's result returned.
    async fn wait_until_mounted(
        &self,
        m: &Master,
        mut job: JobProc,
        place: &Place,
        stop: &mut Stop,
    ) -> Result<JobProc, Finished> {
        let (d, run) = (&self.d, self.run.as_str());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(Some(_)) = job.child.try_wait() {
                break;
            }
            if is_mounted(m, place).await {
                return Ok(job);
            }
            if tokio::time::Instant::now() > deadline {
                runner::interrupt(d, m, run, &mut job, "not mounted after 60s").await;
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                r = stop.stopped() => {
                    runner::interrupt(d, m, run, &mut job, r.text()).await;
                    let _ = job.finish().await;
                    return Err(Finished::stopped(r));
                }
            }
        }
        let (code, _, last_error) = job.finish().await;
        Err(Finished {
            exit_code: code,
            ..Finished::failed(format!(
                "borg mount did not mount{}",
                last_error.map(|e| format!(": {e}")).unwrap_or_default()
            ))
        })
    }

    /// Hold the mount until unmount, expiry, a stop, or borg exiting.
    async fn hold(&self, job: &mut JobProc, stop: &mut Stop) -> Result<End, Reason> {
        let mut unmount = self.ch.unmount.clone();
        let mut expires = self.ch.expires.clone();
        loop {
            let left = Duration::from_secs(expires.borrow().saturating_sub(now()));
            tokio::select! {
                _ = job.child.wait() => return Ok(End::Exited),
                r = stop.stopped() => return Err(r),
                _ = unmount.wait_for(|u| *u) => return Ok(End::Unmounted),
                _ = tokio::time::sleep(left) => {
                    if now() >= *expires.borrow() { return Ok(End::Expired) }
                }
                _ = expires.changed() => {}
            }
        }
    }

    /// Stop borg mount if it still runs, make sure nothing stays mounted,
    /// and say how the run ended.
    async fn end(
        &self,
        m: &Master,
        mut job: JobProc,
        end: Result<End, Reason>,
        place: &Place,
    ) -> Finished {
        let (d, run) = (&self.d, self.run.as_str());
        let why = match &end {
            Ok(End::Unmounted) => "unmount",
            Ok(End::Expired) => "mount_max reached",
            Ok(End::Exited) => "",
            Err(r) => r.text(),
        };
        let exited = matches!(end, Ok(End::Exited));
        if !exited {
            runner::interrupt(d, m, run, &mut job, why).await;
        }
        let (code, _, last_error) = job.finish().await;
        // ssh exits 255 (or dies by a signal) when the link drops.
        if exited && (code == Some(255) || code.is_none()) {
            return Finished {
                status: RunStatus::Interrupted,
                exit_code: code,
                error: Some(runner::LINK_LOST.into()),
                archive: None,
            };
        }
        // Still mounted (borg didn't unmount on SIGINT): force it.
        if is_mounted(m, place).await {
            d.log(run, "still mounted after borg exited: unmounting");
            let _ = m.run_script(&format!("{}\n", place.unmount())).await;
        }
        let f = match end {
            Ok(End::Unmounted | End::Expired) => Finished {
                error: Some(why.into()),
                ..Finished::ok()
            },
            Ok(End::Exited) => {
                Finished::failed(job::exit_error("borg mount", code, last_error.as_deref()))
            }
            Err(r) => Finished::stopped(r),
        };
        Finished {
            exit_code: code,
            ..f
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
            Master::open(Target::host(&self.host), ctl),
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
