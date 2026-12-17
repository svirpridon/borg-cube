//! The daemon: config, runs and their logs, events, repo jobs, startup
//! recovery, signals and graceful shutdown (PLAN.md
//! "Shutdown, restart and health").

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Notify, broadcast, watch};
use tokio::task::JoinSet;
use tracing::{error, info, warn};

use crate::config::{self, Config, Host, Repo, RepoLocation};
use crate::db::{Db, TargetState};
use crate::hostkeys;
use crate::ipc::{
    Event, Health, HostStatus, Reply, RepoStatus, Request, Response, RunInfo, RunKind, RunStatus,
    Status, TargetStatus,
};
use crate::job::{Finished, Reason, Stop};
use crate::locks::{Locks, RepoGuard};
use crate::maint::{self, Op};
use crate::{control, mount, paths, runner, sched, secrets, web};

/// The release version: the git tag the image was built from
/// (`BORG_CUBE_VERSION` at build time, leading "v" dropped; the image build
/// sets it on tag pushes), else Cargo.toml's.
pub const VERSION: &str = match option_env!("BORG_CUBE_VERSION") {
    Some(s) if !s.is_empty() => without_v(s),
    _ => env!("CARGO_PKG_VERSION"),
};

const fn without_v(tag: &str) -> &str {
    match tag.as_bytes() {
        [b'v', _, ..] => tag.split_at(1).1,
        _ => tag,
    }
}
/// The git commit the binary was built from (`BORG_CUBE_GIT_SHA` at build
/// time; the image build sets it), else "dev". Shown by `msg version`.
pub const BUILD: &str = match option_env!("BORG_CUBE_GIT_SHA") {
    Some(s) if !s.is_empty() => s,
    _ => "dev",
};

/// The run id for work that belongs to no run (startup housekeeping): its
/// log lines go to the daemon log.
pub const NO_RUN: &str = "";

/// How long a graceful shutdown may take before the daemon exits anyway.
pub const SHUTDOWN_BUDGET: Duration = Duration::from_secs(45);
/// The health check fails when the scheduler is this late for the wake-up
/// it planned.
const HEALTH_LATE: u64 = 120;

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn fmt_time(secs: u64) -> String {
    humantime::format_rfc3339_seconds(UNIX_EPOCH + Duration::from_secs(secs)).to_string()
}

/// A duration for people: seconds under a minute, else whole minutes up.
pub fn fmt_secs(secs: u64) -> String {
    if secs < 60 {
        return format!("{secs}s");
    }
    humantime::format_duration(Duration::from_secs(secs - secs % 60)).to_string()
}

/// A size for people, in decimal units.
pub fn fmt_bytes(n: u64) -> String {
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

struct RunLog {
    file: File,
    lines: u64,
}

/// A run that hasn't finished yet.
struct Live {
    info: RunInfo,
    log: Arc<Mutex<RunLog>>,
    cancel: Arc<watch::Sender<bool>>,
}

/// The scheduler's view of one host.
#[derive(Default)]
struct HostSched {
    next_probe: u64,
    probing: bool,
    unreachable: Option<String>,
}

#[derive(Default)]
struct State {
    live: BTreeMap<String, Live>,
    /// Hosts with a backup session running.
    sessions: HashSet<String>,
    seq: u64,
    hosts: HashMap<String, HostSched>,
}

pub struct Daemon {
    /// Read once at startup; a changed config takes a restart.
    cfg: Arc<Config>,
    pub db: Db,
    pub locks: Locks,
    pub mounts: mount::Mounts,
    state: Mutex<State>,
    events: broadcast::Sender<Event>,
    shutdown: watch::Sender<bool>,
    tasks: Mutex<JoinSet<()>>,
    /// When the scheduler will look at what's due next, at the latest
    /// (the health check watches it).
    pub sched_next: AtomicU64,
    /// Wakes the scheduler early (a probe or session ended).
    pub sched_wake: Notify,
    pub web: web::WebState,
}

impl Daemon {
    pub(crate) fn new(cfg: Config, db: Db) -> Arc<Daemon> {
        let seq = db.run_count().unwrap_or(0);
        for repo in cfg.repos.keys() {
            if let Err(e) = db.add_repo(repo, now()) {
                warn!("{e}");
            }
        }
        Arc::new(Daemon {
            web: web::WebState::new(&db),
            cfg: Arc::new(cfg),
            db,
            locks: Locks::default(),
            mounts: mount::Mounts::default(),
            state: Mutex::new(State {
                seq,
                ..State::default()
            }),
            events: broadcast::channel(4096).0,
            shutdown: watch::channel(false).0,
            tasks: Mutex::new(JoinSet::new()),
            sched_next: AtomicU64::new(now()),
            sched_wake: Notify::new(),
        })
    }

    pub fn config(&self) -> Arc<Config> {
        self.cfg.clone()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    pub fn shutdown_signal(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    pub fn is_shutting_down(&self) -> bool {
        *self.shutdown.borrow()
    }

    pub fn emit(&self, e: Event) {
        let _ = self.events.send(e);
    }

    /// Run a task that daemon shutdown waits for.
    pub fn spawn_task(&self, f: impl std::future::Future<Output = ()> + Send + 'static) {
        self.tasks.lock().expect("lock").spawn(f);
    }

    pub fn status(&self) -> Status {
        let cfg = self.config();
        let now = now();
        let targets = self.db.target_states().unwrap_or_default();
        let st = self.state.lock().expect("lock");
        let running: Vec<RunInfo> = st.live.values().map(|l| l.info.clone()).collect();
        let hosts = cfg
            .hosts
            .values()
            .map(|h| {
                let hs = st.hosts.get(&h.name);
                HostStatus {
                    name: h.name.clone(),
                    next_probe: hs.map(|s| s.next_probe).filter(|t| *t > 0),
                    unreachable: hs.and_then(|s| s.unreachable.clone()),
                    targets: (h.repos.iter())
                        .map(|repo| target_status(h, repo, &targets, &running, now))
                        .collect(),
                }
            })
            .collect();
        drop(st);
        let repos = cfg
            .repos
            .values()
            .map(|r| {
                let rs = self.db.repo_state(&r.name).unwrap_or_default();
                RepoStatus {
                    name: r.name.clone(),
                    host: r.host.clone(),
                    vault: r.vault.clone(),
                    location: match &r.location {
                        RepoLocation::Local { path } => path.display().to_string(),
                        RepoLocation::Remote(x) => {
                            format!("{}@{}:{}", x.user, x.host, x.path)
                        }
                    },
                    archives: self.db.archive_count(&r.name).unwrap_or(0),
                    frozen: rs.frozen,
                    busy: self.locks.holder(&r.name),
                    last_check: rs.last_check,
                    last_check_ok: rs.last_check_ok,
                    next_check: sched::next_fire(&r.check_schedule, now),
                    last_verify: rs.last_verify,
                    last_verify_ok: rs.last_verify_ok,
                    next_verify: sched::next_fire(&r.verify_schedule, now),
                }
            })
            .collect();
        Status {
            version: VERSION.into(),
            shutting_down: self.is_shutting_down(),
            hosts,
            repos,
            running,
            mounts: self.mounts.list(),
            setup_mode: !web::has_passkeys(&self.db),
        }
    }

    // ------------------------------------------------------------ runs

    fn new_run(
        &self,
        st: &mut State,
        host: &str,
        repo: &str,
        kind: RunKind,
        cancel: Arc<watch::Sender<bool>>,
    ) -> Result<RunInfo, String> {
        if self.is_shutting_down() {
            return Err("the daemon is shutting down".into());
        }
        st.seq += 1;
        let started = now();
        let id = format!("{started}-{:03}", st.seq % 1000);
        let path = paths::logs_dir().join(format!("{id}.log"));
        let file = File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let run = RunInfo {
            id: id.clone(),
            host: host.into(),
            repo: repo.into(),
            kind,
            started,
            ended: None,
            status: RunStatus::Queued,
            exit_code: None,
            error: None,
            archive: None,
        };
        self.db.save_run(&run)?;
        st.live.insert(
            id,
            Live {
                info: run.clone(),
                log: Arc::new(Mutex::new(RunLog { file, lines: 0 })),
                cancel,
            },
        );
        Ok(run)
    }

    /// Append a line to a run's log file and send it as an event.
    /// `NO_RUN` (startup housekeeping) logs to the daemon log instead.
    pub fn log(&self, run: &str, text: impl Into<String>) {
        let text = text.into();
        if run == NO_RUN {
            info!("{text}");
            return;
        }
        let log = self
            .state
            .lock()
            .expect("lock")
            .live
            .get(run)
            .map(|l| l.log.clone());
        let Some(log) = log else { return };
        let n = {
            let mut log = log.lock().expect("lock");
            let _ = writeln!(log.file, "{} {text}", fmt_time(now()));
            log.lines += 1;
            log.lines
        };
        self.emit(Event::LogLine {
            run: run.into(),
            n,
            text,
        });
    }

    fn mark_running(&self, run: &str) {
        let info = {
            let mut st = self.state.lock().expect("lock");
            let Some(l) = st.live.get_mut(run) else {
                return;
            };
            l.info.status = RunStatus::Running;
            l.info.started = now();
            l.info.clone()
        };
        let _ = self.db.save_run(&info);
        self.emit(Event::RunStarted(info));
    }

    pub fn finish(&self, run: &str, f: Finished) {
        self.log(
            run,
            match &f.error {
                Some(e) => format!("finished: {:?}: {e}", f.status),
                None => format!("finished: {:?}", f.status),
            },
        );
        let Some(live) = self.state.lock().expect("lock").live.remove(run) else {
            return;
        };
        let mut info = live.info;
        info.status = f.status;
        info.ended = Some(now());
        info.exit_code = f.exit_code;
        info.error = f.error;
        info.archive = f.archive;
        if let Err(e) = self.db.save_run(&info) {
            error!("{e}");
        }
        if info.kind == RunKind::Create {
            let at = info.ended.unwrap_or(0);
            if let Err(e) = self.db.record_attempt(
                &info.host,
                &info.repo,
                at,
                info.status.is_success(),
                info.error.as_deref(),
            ) {
                error!("{e}");
            }
        }
        info!(run, host = %info.host, repo = %info.repo, kind = %info.kind, status = ?info.status, "run finished");
        self.emit(Event::RunFinished(info));
    }

    /// Take the repo for a job, saying in the run's log if it has to wait;
    /// the run is running from then on.
    pub async fn lock_repo(
        &self,
        repo: &str,
        what: &str,
        run: &str,
        stop: &mut Stop,
    ) -> Result<RepoGuard, Reason> {
        let g = match self.locks.try_acquire(repo, what) {
            Ok(g) => g,
            Err(holder) => {
                self.log(run, format!("waiting for repo {repo} (busy: {holder})"));
                stop.or_stop(self.locks.acquire(repo, what)).await?
            }
        };
        self.mark_running(run);
        Ok(g)
    }

    /// Delete finished runs and their logs, all or none: refused if any is
    /// unknown or protected (see `Db::protected_runs`).
    pub fn delete_runs(&self, ids: &[String]) -> Result<(), String> {
        if ids.is_empty() {
            return Err("no runs given".into());
        }
        let protected = self.db.protected_runs()?;
        for id in ids {
            let Some(r) = self.db.run(id)? else {
                return Err(format!("no run {id}"));
            };
            if !r.status.is_finished() || self.state.lock().expect("lock").live.contains_key(id) {
                return Err(format!("run {id} has not finished"));
            }
            if protected.contains(id) {
                let target = [r.host.as_str(), r.repo.as_str()]
                    .iter()
                    .filter(|s| !s.is_empty())
                    .copied()
                    .collect::<Vec<_>>()
                    .join(" → ");
                return Err(format!(
                    "run {id} is kept: the newest (or newest successful) {} run of {target}",
                    r.kind
                ));
            }
        }
        self.db.delete_runs(ids)?;
        for id in ids {
            let path = paths::logs_dir().join(format!("{id}.log"));
            if let Err(e) = std::fs::remove_file(&path)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                warn!("{}: {e}", path.display());
            }
        }
        info!(runs = ?ids, "runs deleted");
        Ok(())
    }

    /// Delete the runs that ended more than `keep_runs` ago, except the
    /// protected ones.
    pub fn delete_old_runs(&self) {
        let Some(keep) = self.config().keep_runs else {
            return;
        };
        let cutoff = now().saturating_sub(keep.as_secs());
        let old = match (self.db.runs_ended_before(cutoff), self.db.protected_runs()) {
            (Ok(old), Ok(protected)) => old
                .into_iter()
                .filter(|id| !protected.contains(id))
                .collect::<Vec<_>>(),
            (Err(e), _) | (_, Err(e)) => {
                warn!("deleting old runs: {e}");
                return;
            }
        };
        if !old.is_empty()
            && let Err(e) = self.delete_runs(&old)
        {
            warn!("deleting old runs: {e}");
        }
    }

    pub fn has_live_job(&self, kind: RunKind, repo: &str) -> bool {
        self.state
            .lock()
            .expect("lock")
            .live
            .values()
            .any(|l| l.info.kind == kind && l.info.repo == repo)
    }

    pub fn freeze(&self, repo: &str, reason: &str) {
        error!(repo, "REPO FROZEN: {reason}");
        if let Err(e) = self.db.freeze(repo, now(), reason) {
            error!("{e}");
        }
        self.emit(Event::RepoFrozen {
            repo: repo.into(),
            reason: reason.into(),
        });
    }

    pub fn unfreeze(&self, repo: &str) {
        info!(repo, "repo unfrozen");
        if let Err(e) = self.db.unfreeze(repo) {
            error!("{e}");
        }
        self.emit(Event::RepoUnfrozen { repo: repo.into() });
    }

    // ------------------------------------------------------------ scheduler

    /// The scheduler wants to probe `host`. Ok if it may; else when it may
    /// next (None: a probe or session is running, and its end wakes the
    /// scheduler).
    pub fn claim_probe(&self, host: &str, now: u64) -> Result<(), Option<u64>> {
        if self.is_shutting_down() {
            return Err(None);
        }
        let mut st = self.state.lock().expect("lock");
        if st.sessions.contains(host) {
            return Err(None);
        }
        let hs = st.hosts.entry(host.to_string()).or_default();
        if hs.probing {
            return Err(None);
        }
        if now < hs.next_probe {
            return Err(Some(hs.next_probe));
        }
        hs.probing = true;
        Ok(())
    }

    pub fn probe_done(&self, host: &str, error: Option<String>) {
        let every = self
            .config()
            .hosts
            .get(host)
            .map(|h| h.probe_every.as_secs())
            .unwrap_or(900);
        let mut st = self.state.lock().expect("lock");
        let hs = st.hosts.entry(host.to_string()).or_default();
        hs.probing = false;
        hs.next_probe = now() + every;
        hs.unreachable = error;
        drop(st);
        self.sched_wake.notify_one();
    }

    pub fn host_not_due(&self, host: &str) {
        if let Some(hs) = self.state.lock().expect("lock").hosts.get_mut(host)
            && !hs.probing
        {
            *hs = HostSched::default();
        }
    }

    pub fn health(&self) -> Result<(), String> {
        let mut problems = Vec::new();
        let late = now().saturating_sub(self.sched_next.load(Ordering::SeqCst));
        if late > HEALTH_LATE {
            problems.push(format!("the scheduler is {late}s late"));
        }
        if let Err(e) = self.db.ping() {
            problems.push(format!("database not writable: {e}"));
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        }
    }

    // ------------------------------------------------------------ requests

    pub async fn handle(self: &Arc<Self>, req: Request) -> Reply {
        match req {
            Request::Version => Ok(Response::Version {
                version: format!("{VERSION} ({BUILD})"),
            }),
            Request::Status => Ok(Response::Status(self.status())),
            Request::Health => self.health().map(|_| Response::Handled),
            Request::Runs { host, repo, limit } => self
                .db
                .runs(host.as_deref(), repo.as_deref(), limit.unwrap_or(20))
                .map(Response::Runs),
            Request::Log { run } => {
                if self.db.run(&run)?.is_none() {
                    return Err(format!("no run {run}"));
                }
                let path = paths::logs_dir().join(format!("{run}.log"));
                let f = File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                let lines = BufReader::new(f).lines().map_while(Result::ok).collect();
                Ok(Response::Log { lines })
            }
            Request::DeleteRuns { runs } => self.delete_runs(&runs).map(|_| Response::Handled),
            Request::Run { host, vault } => self
                .start_session(&host, vault.map(|v| vec![v]))
                .map(|runs| Response::Started { runs }),
            Request::Cancel { run } => {
                let st = self.state.lock().expect("lock");
                match st.live.get(&run) {
                    Some(l) => {
                        let _ = l.cancel.send(true);
                        Ok(Response::Handled)
                    }
                    None => match self.db.run(&run)? {
                        Some(r) => Err(format!("run {run} already finished ({:?})", r.status)),
                        None => Err(format!("no run {run}")),
                    },
                }
            }
            Request::EventStream => Err("EventStream is handled by the connection".into()),
            Request::Archives { host, vault } => {
                let (_, r) = self.target(&host, vault.as_deref())?;
                self.db.archives(&r.name).map(Response::Archives)
            }
            Request::Init { host, vault } => self.target_op(&host, vault, Op::Init),
            Request::Prune { host, vault } => self.target_op(&host, vault, Op::Prune),
            Request::Compact { host, vault } => self.target_op(&host, vault, Op::Compact),
            Request::Check { host, vault } => self.target_op(&host, vault, Op::Check),
            Request::Verify { host, vault } => self.target_op(&host, vault, Op::Verify),
            Request::Repair {
                host,
                vault,
                verify_data,
                yes,
            } => {
                let (_, r) = self.target(&host, vault.as_deref())?;
                let st = self.db.repo_state(&r.name)?;
                if let Some(e) = maint::repair_refusal(&r, yes, verify_data, &st) {
                    return Err(e);
                }
                self.repo_op(&r.name, Op::Repair { verify_data })
            }
            Request::Reindex { host, vault } => {
                let cfg = self.config();
                let repos: Vec<String> = match (host, vault) {
                    (Some(h), Some(v)) => vec![self.target(&h, Some(&v))?.1.name],
                    (Some(h), None) => (cfg
                        .hosts
                        .get(&h)
                        .ok_or_else(|| format!("no [backup.{h}] in the config"))?)
                    .repos
                    .clone(),
                    (None, Some(v)) => {
                        if !cfg.vaults.contains_key(&v) {
                            return Err(format!("no [vault.{v}] in the config"));
                        }
                        (cfg.repos.values())
                            .filter(|r| r.vault == v)
                            .map(|r| r.name.clone())
                            .collect()
                    }
                    (None, None) => cfg.repos.keys().cloned().collect(),
                };
                let mut runs = Vec::new();
                for r in repos {
                    runs.push(self.start_repo_op(&r, Op::Reindex)?);
                }
                Ok(Response::Started { runs })
            }
            Request::Unfreeze { host, vault } => {
                let (_, r) = self.target(&host, vault.as_deref())?;
                if self.db.repo_state(&r.name)?.frozen.is_none() {
                    return Err(format!("repo {} is not frozen", r.name));
                }
                self.repo_op(&r.name, Op::Unfreeze)
            }
            Request::BreakLock { host, vault } => {
                let (_, r) = self.target(&host, vault.as_deref())?;
                if let Some(h) = self.locks.holder(&r.name) {
                    return Err(format!(
                        "borg-cube itself is using repo {} ({h}); not breaking its lock",
                        r.name
                    ));
                }
                self.repo_op(&r.name, Op::BreakLock)
            }
            Request::Mounts => Ok(Response::Mounts(self.mounts.list())),
            Request::Mount {
                host,
                vault,
                archive,
                duration,
            } => {
                let (h, r) = self.target(&host, vault.as_deref())?;
                mount::start(self, h, r, archive, duration.as_deref())
                    .await
                    .map(Response::Mounted)
            }
            Request::Unmount { host, vault } => {
                let (h, r) = self.target(&host, vault.as_deref())?;
                mount::unmount(self, &h.name, &r.name)
                    .await
                    .map(|_| Response::Handled)
            }
            Request::Extend {
                host,
                vault,
                duration,
            } => {
                let (h, r) = self.target(&host, vault.as_deref())?;
                mount::extend(self, &h.name, &r.name, duration.as_deref()).map(Response::Mounted)
            }
            Request::Restore {
                host,
                vault,
                archive,
                paths,
                to,
            } => {
                let (h, r) = self.target(&host, vault.as_deref())?;
                crate::restore::start(self, h, r, &archive, paths, to)
                    .map(|run| Response::Started { runs: vec![run] })
            }
            Request::KeyExport { host, vault } => {
                let (_, r) = self.target(&host, vault.as_deref())?;
                match maint::saved_key(&r.name)? {
                    Some(key) => Ok(Response::Key { repo: r.name, key }),
                    None => Err(format!(
                        "no copy of {}'s key yet: it is kept when the daemon checks the repo at \
                         start (or `borg-cube msg init {} {}`)",
                        r.name, r.host, r.vault
                    )),
                }
            }
            Request::SetupUrl => self
                .web
                .setup_url(&self.db, &self.config())
                .map(|url| Response::SetupUrl { url }),
            Request::ResetPasskeys => self
                .web
                .reset_passkeys(&self.db, &self.config())
                .map(|url| Response::SetupUrl { url }),
        }
    }

    /// Record a new run (queued) and start its job, as a task shutdown
    /// waits for; the job's result finishes the run. Returns the run id.
    pub fn spawn_run<F, Fut>(
        self: &Arc<Self>,
        host: &str,
        repo: &str,
        kind: RunKind,
        job: F,
    ) -> Result<String, String>
    where
        F: FnOnce(Arc<Daemon>, String, Stop) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Finished> + Send + 'static,
    {
        let (tx, rx) = watch::channel(false);
        let id = {
            let mut st = self.state.lock().expect("lock");
            self.new_run(&mut st, host, repo, kind, Arc::new(tx))?.id
        };
        let (d, run) = (self.clone(), id.clone());
        self.spawn_task(async move {
            let stop = Stop::new(rx, d.shutdown_signal());
            let f = job(d.clone(), run.clone(), stop).await;
            d.finish(&run, f);
        });
        Ok(id)
    }

    /// A host command's host and repo: the repo in the vault given (it
    /// must be one of the host's), or in the host's first (its main one;
    /// usually local).
    pub fn target(&self, host: &str, vault: Option<&str>) -> Result<(Host, Repo), String> {
        let cfg = self.config();
        let h = (cfg.hosts.get(host)).ok_or_else(|| format!("no [backup.{host}] in the config"))?;
        let vault = match vault {
            Some(v) if h.vaults.iter().any(|x| x == v) => v,
            Some(v) => return Err(format!("{host} doesn't back up to vault {v:?}")),
            None => h
                .vaults
                .first()
                .ok_or_else(|| format!("{host} has no repos"))?,
        };
        let r = cfg
            .repos
            .get(&config::repo_id(host, vault))
            .expect("built for each of a host's vaults");
        Ok((h.clone(), r.clone()))
    }

    fn target_op(self: &Arc<Self>, host: &str, vault: Option<String>, op: Op) -> Reply {
        let (_, r) = self.target(host, vault.as_deref())?;
        self.repo_op(&r.name, op)
    }

    fn repo_op(self: &Arc<Self>, repo: &str, op: Op) -> Reply {
        self.start_repo_op(repo, op)
            .map(|run| Response::Started { runs: vec![run] })
    }

    /// Queue a server-side repo job; it runs once the repo is free.
    pub fn start_repo_op(self: &Arc<Self>, repo: &str, op: Op) -> Result<String, String> {
        let cfg = self.config();
        let Some(r) = cfg.repos.get(repo).cloned() else {
            return Err(format!("no repo {repo:?} in the config"));
        };
        let host = r.host.clone();
        self.spawn_run(&host, repo, op.kind(), async move |d, run, mut stop| {
            maint::execute(&d, &r, op, &run, &mut stop).await
        })
    }

    /// Start a backup session for `host`: all its repos, or those in the
    /// given vaults, in the host's order.
    pub fn start_session(
        self: &Arc<Self>,
        host: &str,
        only: Option<Vec<String>>,
    ) -> Result<Vec<String>, String> {
        let cfg = self.config();
        let h = cfg
            .hosts
            .get(host)
            .ok_or_else(|| format!("no host {host:?} in the config"))?
            .clone();
        let repos: Vec<String> = match only {
            Some(want) => {
                if let Some(v) = want.iter().find(|v| !h.vaults.contains(v)) {
                    return Err(format!("{host} doesn't back up to vault {v:?}"));
                }
                (h.vaults.iter())
                    .filter(|v| want.contains(v))
                    .map(|v| config::repo_id(host, v))
                    .collect()
            }
            None => h.repos.clone(),
        };

        let (tx, rx) = watch::channel(false);
        let tx = Arc::new(tx);
        let runs = {
            let mut st = self.state.lock().expect("lock");
            if st.sessions.contains(host) {
                return Err(format!("host {host} already has a session running"));
            }
            let mut runs = Vec::new();
            for r in &repos {
                runs.push(self.new_run(&mut st, host, r, RunKind::Create, tx.clone())?);
            }
            st.sessions.insert(host.into());
            runs
        };
        let ids: Vec<String> = runs.iter().map(|r| r.id.clone()).collect();
        info!(host, runs = ?ids, "session started");

        let d = self.clone();
        let pairs: Vec<(String, String)> = runs.into_iter().map(|r| (r.repo, r.id)).collect();
        let host_name = host.to_string();
        self.spawn_task(async move {
            let stop = Stop::new(rx, d.shutdown_signal());
            let succeeded = runner::session(d.clone(), cfg, h, pairs, stop).await;
            d.state.lock().expect("lock").sessions.remove(&host_name);
            // a failed target is retried after probe_every, not at once
            d.probe_done(&host_name, None);
            // Maintenance after the client is released (PLAN.md "Several
            // repos per host"): prune + compact each repo that got a backup.
            for repo in succeeded {
                if let Err(e) = d.start_repo_op(&repo, Op::Prune) {
                    warn!(repo, "prune not started: {e}");
                }
            }
        });
        Ok(ids)
    }

    /// At startup, queue an init for every repo: it adopts a repo that's
    /// already there; see `maint::Op::AutoInit` for when it won't create
    /// one.
    pub fn auto_init(self: &Arc<Self>) {
        for name in self.config().repos.keys() {
            match self.start_repo_op(name, maint::Op::AutoInit) {
                Ok(run) => {
                    info!(repo = %name, %run, "checking the repo exists (creating it if new)")
                }
                Err(e) => warn!(repo = %name, "cannot queue its init: {e}"),
            }
        }
    }

    async fn shutdown(&self) {
        info!("shutting down: stopping jobs");
        let _ = self.shutdown.send(true);
        self.emit(Event::ShuttingDown);
        let all = async {
            loop {
                // Tasks can spawn tasks (a session queues its prunes), so
                // drain until nothing is left.
                let mut tasks = std::mem::take(&mut *self.tasks.lock().expect("lock"));
                if tasks.is_empty() {
                    return;
                }
                while tasks.join_next().await.is_some() {}
            }
        };
        if tokio::time::timeout(SHUTDOWN_BUDGET, all).await.is_err() {
            warn!("jobs did not stop within {SHUTDOWN_BUDGET:?}; exiting anyway");
        }
        // Anything that didn't finish in time is recorded as interrupted.
        let left: Vec<String> = self
            .state
            .lock()
            .expect("lock")
            .live
            .keys()
            .cloned()
            .collect();
        for run in left {
            self.finish(&run, Finished::stopped(Reason::Shutdown));
        }
        self.db.checkpoint();
    }
}

/// One (host, repo) target's line in `status`.
fn target_status(
    h: &Host,
    repo: &str,
    targets: &HashMap<(String, String), TargetState>,
    running: &[RunInfo],
    now: u64,
) -> TargetStatus {
    let ts = (targets.get(&(h.name.clone(), repo.to_string())))
        .cloned()
        .unwrap_or_default();
    let schedule = h.schedule_for(repo);
    let health = if ts.last_error.is_some()
        && (ts.last_success.is_none() || ts.last_attempt > ts.last_success)
    {
        Health::Failed
    } else if sched::target_late(schedule, now, ts.last_success) {
        Health::Late
    } else {
        Health::Ok
    };
    TargetStatus {
        health,
        repo: repo.into(),
        vault: repo.rsplit_once('@').map_or(repo, |(_, v)| v).into(),
        due: sched::target_due(schedule, now, ts.last_success),
        next_due: sched::next_fire(schedule, now),
        last_success: ts.last_success,
        last_attempt: ts.last_attempt,
        last_error: ts.last_error,
        running: (running.iter())
            .find(|r| {
                r.host == h.name
                    && r.repo == repo
                    && r.kind == RunKind::Create
                    && r.status == RunStatus::Running
            })
            .map(|r| r.id.clone()),
    }
}

fn write_known_hosts(cfg: &Config) -> Result<(), String> {
    let p = paths::known_hosts();
    std::fs::write(&p, hostkeys::known_hosts(cfg)).map_err(|e| format!("{}: {e}", p.display()))
}

/// The lock a daemon holds on its state volume, and on each local vault
/// root (`maint::VAULT_LOCK`).
const STATE_LOCK: &str = "daemon.lock";

/// One daemon per state volume and per local vault: a second one (another
/// container on the same volumes, or a restart that overlaps the old one)
/// would mark the first one's runs interrupted and break its live borg
/// locks at startup. The locks are held while the returned files are open.
fn lock_volumes(cfg: &Config) -> Result<Vec<File>, String> {
    let mut locks = vec![paths::state_dir().join(STATE_LOCK)];
    for r in cfg.repos.values() {
        if let RepoLocation::Local { path } = &r.location
            && let Some(root) = path.parent()
            && root.is_dir()
        {
            let p = root.join(maint::VAULT_LOCK);
            if !locks.contains(&p) {
                locks.push(p);
            }
        }
    }
    let mut held = Vec::new();
    for p in locks {
        let opened = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&p);
        let f = match opened {
            Ok(f) => f,
            Err(e) => {
                warn!("{}: {e}; not locked against a second daemon", p.display());
                continue;
            }
        };
        match f.try_lock() {
            Ok(()) => held.push(f),
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(format!(
                    "another borg-cube daemon holds {}: two daemons on the same volume would \
                     break each other's borg locks. Stop the other one first",
                    p.display()
                ));
            }
            Err(std::fs::TryLockError::Error(e)) => {
                warn!("{}: {e}; not locked against a second daemon", p.display());
            }
        }
    }
    Ok(held)
}

/// Before the daemon starts: the runtime dir, known_hosts, the volume
/// locks, the database (marking runs a crash left behind) and the control
/// socket.
fn prepare(cfg: &Config) -> Result<(UnixListener, Db, Vec<File>), String> {
    secrets::ensure_private_dir(&paths::runtime_dir())?;
    write_known_hosts(cfg)?;
    for dir in [paths::logs_dir(), paths::state_dir().join("borg")] {
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    // Before anything that assumes it's the only daemon.
    let locks = lock_volumes(cfg)?;
    let db = Db::open(&paths::state_dir().join("borg-cube.db"))?;
    let n = db.interrupt_unfinished(now())?;
    if n > 0 {
        warn!("{n} run(s) were still running when the daemon last stopped: marked interrupted");
    }
    let sock = paths::control_socket();
    if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
        return Err(format!(
            "another daemon is already listening on {}",
            sock.display()
        ));
    }
    let _ = std::fs::remove_file(&sock);
    let l = UnixListener::bind(&sock).map_err(|e| format!("{}: {e}", sock.display()))?;
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{}: {e}", sock.display()))?;
    Ok((l, db, locks))
}

/// `borg-cube daemon`. Returns the process exit code.
/// `keep_runs`: at startup, then hourly.
async fn delete_old_runs(d: Arc<Daemon>) {
    let mut shutdown = d.shutdown_signal();
    loop {
        d.delete_old_runs();
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(3600)) => {}
            _ = shutdown.changed() => return,
        }
    }
}

pub async fn run() -> i32 {
    let cfg = match config::load(&paths::config_file()) {
        Ok(c) => c,
        Err(e) => {
            error!("config {}:\n{e}", paths::config_file().display());
            return 2;
        }
    };
    let missing = secrets::missing(&cfg);
    if !missing.is_empty() {
        error!("{}", missing.join("\n"));
        return 2;
    }

    // `_locks` stays open until the daemon exits.
    let (listener, db, _locks) = match prepare(&cfg) {
        Ok(l) => l,
        Err(e) => {
            error!("{e}");
            return 1;
        }
    };

    let d = Daemon::new(cfg, db);
    maint::break_stale_local_locks(&d, &d.config()).await;
    let control = tokio::spawn(control::serve(d.clone(), listener));
    let web = match web::start(d.clone()).await {
        Ok(h) => h,
        Err(e) => {
            error!("{e}");
            return 1;
        }
    };
    d.auto_init();
    let sched = tokio::spawn(sched::run(d.clone()));
    let cleanup = tokio::spawn(delete_old_runs(d.clone()));
    info!(
        version = VERSION,
        build = BUILD,
        socket = %paths::control_socket().display(),
        hosts = d.config().hosts.len(),
        repos = d.config().repos.len(),
        "borg-cube daemon started"
    );
    d.web.announce_setup(&d.config());

    let (Ok(mut term), Ok(mut int)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        error!("cannot install signal handlers");
        return 1;
    };
    tokio::select! {
        _ = term.recv() => info!("SIGTERM"),
        _ = int.recv() => info!("SIGINT"),
    }

    d.shutdown().await;
    sched.abort();
    cleanup.abort();
    web.abort();
    control.abort();
    let _ = std::fs::remove_file(paths::control_socket());
    info!("shutdown complete");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_versions() {
        assert_eq!(without_v("v0.1.4"), "0.1.4");
        assert_eq!(without_v("0.1.4"), "0.1.4");
        assert_eq!(without_v("v"), "v");
    }

    #[test]
    fn health_fails_when_the_scheduler_stalls() {
        let cfg = config::parse("[web]\norigin = \"https://b.example.com\"\n").unwrap();
        let d = Daemon::new(cfg, Db::memory());
        assert!(d.health().is_ok());
        d.sched_next
            .store(now() - HEALTH_LATE - 5, Ordering::SeqCst);
        assert!(d.health().unwrap_err().contains("scheduler is"));
    }
}
