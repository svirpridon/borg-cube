//! The daemon: config, runs and their logs, events, repo jobs, startup
//! recovery, signals, live reload and graceful shutdown (PLAN.md
//! "Shutdown, restart and health").

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Notify, broadcast, watch};
use tokio::task::JoinSet;
use tracing::{error, info, warn};

use crate::config::{self, Config, RepoLocation};
use crate::db::{Db, TargetState};
use crate::hostkeys;
use crate::ipc::{
    Event, HostStatus, Reply, RepoStatus, Request, Response, RunInfo, RunStatus, Status,
    TargetStatus,
};
use crate::job::{Finished, Stop};
use crate::locks::Locks;
use crate::maint::{self, Op};
use crate::{control, mount, paths, runner, sched, secrets, web};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long a graceful shutdown may take before the daemon exits anyway.
pub const SHUTDOWN_BUDGET: Duration = Duration::from_secs(45);
/// The health check fails if the scheduler hasn't ticked for this long.
const HEALTH_STALL: u64 = 120;

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn fmt_time(secs: u64) -> String {
    humantime::format_rfc3339_seconds(UNIX_EPOCH + Duration::from_secs(secs)).to_string()
}

struct RunLog {
    file: Mutex<File>,
    lines: AtomicU64,
}

/// A run that hasn't finished yet.
struct Live {
    info: RunInfo,
    log: Arc<RunLog>,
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
    config_error: Option<String>,
    hosts: HashMap<String, HostSched>,
}

pub struct Daemon {
    cfg: RwLock<Arc<Config>>,
    pub db: Db,
    pub locks: Locks,
    pub mounts: mount::Mounts,
    state: Mutex<State>,
    events: broadcast::Sender<Event>,
    shutdown: watch::Sender<bool>,
    tasks: Mutex<JoinSet<()>>,
    sched_tick: AtomicU64,
    sched_wake: Notify,
    /// Stalls the scheduler, for the health check's integration test.
    pub sched_paused: AtomicBool,
    pub web_bound: AtomicBool,
    pub web: web::WebState,
}

impl Daemon {
    pub(crate) fn new(cfg: Config, db: Db) -> Arc<Daemon> {
        let seq = db.run_count().unwrap_or(0);
        Arc::new(Daemon {
            web: web::WebState::new(&cfg),
            cfg: RwLock::new(Arc::new(cfg)),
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
            sched_tick: AtomicU64::new(now()),
            sched_wake: Notify::new(),
            sched_paused: AtomicBool::new(false),
            web_bound: AtomicBool::new(false),
        })
    }

    #[cfg(test)]
    pub(crate) fn set_config(&self, cfg: Config) {
        self.web.config_changed(&cfg);
        *self.cfg.write().expect("lock") = Arc::new(cfg);
    }

    pub fn config(&self) -> Arc<Config> {
        self.cfg.read().expect("lock").clone()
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

    /// A `Stop` that only fires on shutdown.
    pub fn stop_for_shutdown(&self) -> Stop {
        Stop::new(watch::channel(false).1, self.shutdown_signal())
    }

    pub fn emit(&self, e: Event) {
        let _ = self.events.send(e);
    }

    /// Run a task that daemon shutdown waits for.
    pub fn spawn_task(self: Arc<Self>, f: impl std::future::Future<Output = ()> + Send + 'static) {
        self.tasks.lock().expect("lock").spawn(f);
    }

    pub fn target_states(&self) -> HashMap<(String, String), TargetState> {
        self.db
            .target_states()
            .map(|v| v.into_iter().collect())
            .unwrap_or_default()
    }

    pub fn status(&self) -> Status {
        let cfg = self.config();
        let now = now();
        let targets = self.target_states();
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
                    targets: h
                        .repos
                        .iter()
                        .map(|repo| {
                            let ts = targets
                                .get(&(h.name.clone(), repo.clone()))
                                .cloned()
                                .unwrap_or_default();
                            TargetStatus {
                                repo: repo.clone(),
                                due: sched::target_due(h.schedule_for(repo), now, ts.last_success),
                                next_due: sched::next_fire(h.schedule_for(repo), now),
                                last_success: ts.last_success,
                                last_attempt: ts.last_attempt,
                                last_error: ts.last_error,
                                running: running
                                    .iter()
                                    .find(|r| {
                                        r.host == h.name
                                            && &r.repo == repo
                                            && r.kind == "create"
                                            && r.status == RunStatus::Running
                                    })
                                    .map(|r| r.id.clone()),
                            }
                        })
                        .collect(),
                }
            })
            .collect();
        drop(st);
        let repos = cfg
            .repos
            .values()
            .map(|r| {
                let rs = self.db.repo_state(&r.name, now).unwrap_or_default();
                RepoStatus {
                    name: r.name.clone(),
                    location: match &r.location {
                        RepoLocation::Local { .. } => "local".into(),
                        RepoLocation::Remote(x) => format!("remote {}@{}", x.user, x.host),
                    },
                    borg_version: r.borg_version,
                    archives: self.db.archive_count(&r.name).unwrap_or(0),
                    frozen: rs.frozen,
                    busy: self.locks.holder(&r.name),
                    last_check: rs.last_check,
                    last_check_ok: rs.last_check_ok,
                    next_check: sched::next_fire(&r.check_schedule, now),
                }
            })
            .collect();
        let st = self.state.lock().expect("lock");
        Status {
            version: VERSION.into(),
            shutting_down: self.is_shutting_down(),
            config_error: st.config_error.clone(),
            hosts,
            repos,
            running,
            mounts: self.mounts.list(),
            setup_mode: cfg.web.passkeys.is_empty(),
        }
    }

    // ------------------------------------------------------------ runs

    fn new_run(
        &self,
        st: &mut State,
        host: &str,
        repo: &str,
        kind: &str,
        cancel: Arc<watch::Sender<bool>>,
    ) -> Result<RunInfo, String> {
        st.seq += 1;
        let started = now();
        let id = format!("{started}-{:03}", st.seq % 1000);
        let path = paths::logs_dir().join(format!("{id}.log"));
        let file = File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let run = RunInfo {
            id: id.clone(),
            host: host.into(),
            repo: repo.into(),
            kind: kind.into(),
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
                log: Arc::new(RunLog {
                    file: Mutex::new(file),
                    lines: AtomicU64::new(0),
                }),
                cancel,
            },
        );
        Ok(run)
    }

    /// Append a line to a run's log file and send it as an event. An empty
    /// run id (startup housekeeping) logs to the daemon log instead.
    pub fn log(&self, run: &str, text: impl Into<String>) {
        let text = text.into();
        if run.is_empty() {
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
            let mut f = log.file.lock().expect("lock");
            let _ = writeln!(f, "{} {text}", fmt_time(now()));
            log.lines.fetch_add(1, Ordering::SeqCst) + 1
        };
        self.emit(Event::LogLine {
            run: run.into(),
            n,
            text,
        });
    }

    pub fn mark_running(&self, run: &str) {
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
        if info.kind == "create" {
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

    pub fn has_live_job(&self, kind: &str, repo: &str) -> bool {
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

    pub fn sched_ticked(&self) {
        if !self.sched_paused.load(Ordering::SeqCst) {
            self.sched_tick.store(now(), Ordering::SeqCst);
        }
    }

    pub async fn sched_wakeup(&self) {
        self.sched_wake.notified().await
    }

    pub fn wake_scheduler(&self) {
        self.sched_wake.notify_one();
    }

    /// The scheduler wants to probe `host`: true if it may (not probing,
    /// no session, probe interval passed).
    pub fn claim_probe(&self, host: &str, now: u64) -> bool {
        if self.is_shutting_down() || self.sched_paused.load(Ordering::SeqCst) {
            return false;
        }
        let mut st = self.state.lock().expect("lock");
        if st.sessions.contains(host) {
            return false;
        }
        let hs = st.hosts.entry(host.to_string()).or_default();
        if hs.probing || now < hs.next_probe {
            return false;
        }
        hs.probing = true;
        true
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
        let age = now().saturating_sub(self.sched_tick.load(Ordering::SeqCst));
        if age > HEALTH_STALL {
            problems.push(format!("the scheduler hasn't run for {age}s"));
        }
        if let Err(e) = self.db.ping() {
            problems.push(format!("database not writable: {e}"));
        }
        if !self.web_bound.load(Ordering::SeqCst) {
            problems.push("the web listener isn't bound".into());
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
                version: VERSION.into(),
            }),
            Request::Status => Ok(Response::Status(self.status())),
            Request::Health => self.health().map(|_| Response::Handled),
            Request::Runs { host, repo, limit } => self
                .db
                .runs(host.as_deref(), repo.as_deref(), limit.unwrap_or(50))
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
            Request::Run { host, repo } => self
                .start_session(&host, repo.map(|r| vec![r]))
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
            Request::Reload => self.reload().map(|_| Response::Handled),
            Request::EventStream => Err("EventStream is handled by the connection".into()),
            Request::Archives { repo } => {
                if !self.config().repos.contains_key(&repo) {
                    return Err(format!("no repo {repo:?} in the config"));
                }
                self.db.archives(&repo).map(Response::Archives)
            }
            Request::Init { repo } => self.repo_op(&repo, Op::Init),
            Request::Prune { repo } => {
                let hosts = self.hosts_using(&repo);
                self.repo_op(&repo, Op::Prune { hosts })
            }
            Request::Compact { repo } => self.repo_op(&repo, Op::Compact),
            Request::Check { repo } => self.repo_op(&repo, Op::Check),
            Request::Reindex { repo } => {
                let repos: Vec<String> = match repo {
                    Some(r) => vec![r],
                    None => self.config().repos.keys().cloned().collect(),
                };
                let mut runs = Vec::new();
                for r in repos {
                    runs.push(self.start_repo_op(&r, Op::Reindex)?);
                }
                Ok(Response::Started { runs })
            }
            Request::Unfreeze { repo } => {
                if self.db.repo_state(&repo, now())?.frozen.is_none() {
                    return Err(format!("repo {repo} is not frozen"));
                }
                self.repo_op(&repo, Op::Unfreeze)
            }
            Request::BreakLock { repo } => {
                if let Some(h) = self.locks.holder(&repo) {
                    return Err(format!(
                        "borg-cube itself is using repo {repo} ({h}); not breaking its lock"
                    ));
                }
                self.repo_op(&repo, Op::BreakLock)
            }
            Request::Mounts => Ok(Response::Mounts(self.mounts.list())),
            Request::Mount {
                host,
                repo,
                archive,
                duration,
            } => {
                let repo = self.host_repo(&host, repo)?;
                mount::start(self, &host, &repo, archive, duration.as_deref())
                    .await
                    .map(Response::Mounted)
            }
            Request::Unmount { host, repo } => {
                let repo = self.host_repo(&host, repo)?;
                mount::unmount(self, &host, &repo)
                    .await
                    .map(|_| Response::Handled)
            }
            Request::Extend {
                host,
                repo,
                duration,
            } => {
                let repo = self.host_repo(&host, repo)?;
                mount::extend(self, &host, &repo, duration.as_deref()).map(Response::Mounted)
            }
            Request::Restore {
                host,
                repo,
                archive,
                paths,
                to,
            } => {
                let repo = self.host_repo(&host, repo)?;
                crate::restore::start(self, &host, &repo, &archive, paths, to)
                    .map(|run| Response::Started { runs: vec![run] })
            }
            Request::Migrate { repo } => {
                let cfg = self.config();
                let Some(t) = cfg.repos.get(&repo) else {
                    return Err(format!("no repo {repo:?} in the config"));
                };
                // The config validation checked the pair (borg 1 into
                // borg 2, at most one remote).
                let Some(from) = t.migrate_from.clone() else {
                    return Err(format!(
                        "repo {repo} has no migrate_from: add `migrate_from = \"<borg 1 repo>\"` \
                         to [repos.{repo}] (before the repo is created, so it's made from that \
                         repo's key material)"
                    ));
                };
                self.repo_op(&repo, Op::Migrate { from })
            }
            Request::SetupUrl => self
                .web
                .setup_url(&self.config())
                .map(|url| Response::SetupUrl { url }),
        }
    }

    /// Record a new run (queued) and return its id and cancel switch.
    pub fn start_run(
        &self,
        host: &str,
        repo: &str,
        kind: &str,
    ) -> Result<(String, watch::Receiver<bool>), String> {
        let (tx, rx) = watch::channel(false);
        let mut st = self.state.lock().expect("lock");
        let run = self.new_run(&mut st, host, repo, kind, Arc::new(tx))?;
        Ok((run.id, rx))
    }

    /// The repo a host command means: the one given, or the host's first
    /// (its main one; usually the local repo).
    fn host_repo(&self, host: &str, repo: Option<String>) -> Result<String, String> {
        if let Some(r) = repo {
            return Ok(r);
        }
        let cfg = self.config();
        let h = cfg
            .hosts
            .get(host)
            .ok_or_else(|| format!("no host {host:?} in the config"))?;
        h.repos
            .first()
            .cloned()
            .ok_or_else(|| format!("{host} has no repos"))
    }

    fn hosts_using(&self, repo: &str) -> Vec<String> {
        self.config()
            .hosts
            .values()
            .filter(|h| h.repos.iter().any(|r| r == repo))
            .map(|h| h.name.clone())
            .collect()
    }

    fn repo_op(self: &Arc<Self>, repo: &str, op: Op) -> Reply {
        self.start_repo_op(repo, op)
            .map(|run| Response::Started { runs: vec![run] })
    }

    /// Queue a server-side repo job; it runs once the repo is free.
    pub fn start_repo_op(self: &Arc<Self>, repo: &str, op: Op) -> Result<String, String> {
        if self.is_shutting_down() {
            return Err("the daemon is shutting down".into());
        }
        let cfg = self.config();
        if !cfg.repos.contains_key(repo) {
            return Err(format!("no repo {repo:?} in the config"));
        }
        let (tx, rx) = watch::channel(false);
        let host = match &op {
            Op::Prune { hosts } if hosts.len() == 1 => hosts[0].clone(),
            _ => String::new(),
        };
        let run = {
            let mut st = self.state.lock().expect("lock");
            self.new_run(&mut st, &host, repo, op.kind(), Arc::new(tx))?
        };
        let d = self.clone();
        let id = run.id.clone();
        let repo = repo.to_string();
        self.clone().spawn_task(async move {
            let mut stop = Stop::new(rx, d.shutdown_signal());
            let f = maint::execute(&d, &cfg, &repo, op, &id, &mut stop).await;
            d.finish(&id, f);
        });
        Ok(run.id)
    }

    /// Start a backup session for `host`: all its repos, or the given ones,
    /// in the host's order.
    pub fn start_session(
        self: &Arc<Self>,
        host: &str,
        only: Option<Vec<String>>,
    ) -> Result<Vec<String>, String> {
        if self.is_shutting_down() {
            return Err("the daemon is shutting down".into());
        }
        let cfg = self.config();
        let h = cfg
            .hosts
            .get(host)
            .ok_or_else(|| format!("no host {host:?} in the config"))?
            .clone();
        let repos: Vec<String> = match only {
            Some(want) => {
                if let Some(r) = want.iter().find(|r| !h.repos.contains(r)) {
                    return Err(format!("host {host} has no repo {r:?}"));
                }
                h.repos
                    .iter()
                    .filter(|r| want.contains(r))
                    .cloned()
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
                runs.push(self.new_run(&mut st, host, r, "create", tx.clone())?);
            }
            st.sessions.insert(host.into());
            runs
        };
        let ids: Vec<String> = runs.iter().map(|r| r.id.clone()).collect();
        info!(host, runs = ?ids, "session started");

        let d = self.clone();
        let pairs: Vec<(String, String)> = runs.into_iter().map(|r| (r.repo, r.id)).collect();
        let host_name = host.to_string();
        self.clone().spawn_task(async move {
            let stop = Stop::new(rx, d.shutdown_signal());
            let succeeded = runner::session(d.clone(), cfg, h, pairs, stop).await;
            {
                let mut st = d.state.lock().expect("lock");
                st.sessions.remove(&host_name);
                // a failed target is retried after probe_every, not at once
                let every = d
                    .config()
                    .hosts
                    .get(&host_name)
                    .map(|h| h.probe_every.as_secs())
                    .unwrap_or(900);
                let hs = st.hosts.entry(host_name.clone()).or_default();
                hs.next_probe = now() + every;
            }
            // Maintenance after the client is released (PLAN.md "Several
            // repos per host"): prune + compact each repo that got a backup.
            for repo in succeeded {
                if let Err(e) = d.start_repo_op(
                    &repo,
                    Op::Prune {
                        hosts: vec![host_name.clone()],
                    },
                ) {
                    warn!(repo, "prune not started: {e}");
                }
            }
        });
        Ok(ids)
    }

    /// Create the repos borg-cube has never seen exist (new config
    /// entries); an `init` adopts a repo that's already there. A repo that
    /// existed before and is missing now is not created again (see
    /// `maint::Op::AutoInit`).
    pub fn auto_init(self: &Arc<Self>) {
        let cfg = self.config();
        let exists = |name: &str| match self.db.repo_state(name, now()) {
            Ok(s) => Some(s.exists_since.is_some()),
            Err(e) => {
                warn!("{e}");
                None
            }
        };
        for (name, repo) in &cfg.repos {
            if exists(name) != Some(false) {
                continue;
            }
            // Made from its borg 1 repo's key material, so that one comes
            // first; a successful init runs this again.
            if let Some(from) = &repo.migrate_from
                && exists(from) != Some(true)
            {
                continue;
            }
            let queued = self
                .state
                .lock()
                .expect("lock")
                .live
                .values()
                .any(|l| l.info.repo == *name && l.info.kind == "init");
            if queued {
                continue;
            }
            match self.start_repo_op(name, maint::Op::AutoInit) {
                Ok(run) => info!(repo = %name, %run, "new repo in the config: creating it"),
                Err(e) => warn!(repo = %name, "cannot queue its init: {e}"),
            }
        }
    }

    /// Re-read the config. An invalid one is rejected and the running
    /// config stays in effect.
    pub fn reload(self: &Arc<Self>) -> Result<(), String> {
        let result = config::load(&paths::config_file())
            .map_err(|e| e.to_string())
            .and_then(|cfg| {
                let missing = secrets::missing(&cfg);
                if missing.is_empty() {
                    Ok(cfg)
                } else {
                    Err(missing.join("\n"))
                }
            })
            .and_then(|cfg| write_known_hosts(&cfg).map(|_| cfg));
        match result {
            Ok(cfg) => {
                self.web.config_changed(&cfg);
                *self.cfg.write().expect("lock") = Arc::new(cfg);
                self.state.lock().expect("lock").config_error = None;
                info!("config reloaded");
                self.emit(Event::ConfigReloaded);
                self.auto_init();
                self.wake_scheduler();
                Ok(())
            }
            Err(e) => {
                error!("config rejected, keeping the running config:\n{e}");
                self.state.lock().expect("lock").config_error = Some(e.clone());
                self.emit(Event::ConfigRejected { error: e.clone() });
                Err(format!(
                    "config rejected (the running config stays in effect):\n{e}"
                ))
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
            self.finish(&run, Finished::stopped(crate::job::Reason::Shutdown));
        }
        self.db.checkpoint();
    }
}

fn write_known_hosts(cfg: &Config) -> Result<(), String> {
    let p = paths::known_hosts();
    std::fs::write(&p, hostkeys::known_hosts(cfg)).map_err(|e| format!("{}: {e}", p.display()))
}

fn config_mtime() -> Option<SystemTime> {
    std::fs::metadata(paths::config_file())
        .and_then(|m| m.modified())
        .ok()
}

/// Reload when the config file is saved (PLAN.md "Config live reload").
async fn watch_config(d: Arc<Daemon>) {
    let mut last = config_mtime();
    let mut shutdown = d.shutdown_signal();
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            _ = shutdown.changed() => return,
        }
        let m = config_mtime();
        if m.is_some() && m != last {
            last = m;
            info!("config file changed: reloading");
            let _ = d.reload();
        }
    }
}

/// `borg-cube daemon`. Returns the process exit code.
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

    let setup = (|| -> Result<(UnixListener, Db), String> {
        secrets::ensure_private_dir(&paths::runtime_dir())?;
        secrets::install_ssh_key(&paths::ssh_key())?;
        write_known_hosts(&cfg)?;
        for dir in [paths::logs_dir(), paths::state_dir().join("borg")] {
            std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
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
        Ok((l, db))
    })();
    let (listener, db) = match setup {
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
    let watcher = tokio::spawn(watch_config(d.clone()));
    info!(
        version = VERSION,
        socket = %paths::control_socket().display(),
        hosts = d.config().hosts.len(),
        repos = d.config().repos.len(),
        "borg-cube daemon started"
    );
    d.web.announce_setup(&d.config());

    let (Ok(mut term), Ok(mut int), Ok(mut hup), Ok(mut usr1), Ok(mut usr2)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
        signal(SignalKind::hangup()),
        signal(SignalKind::user_defined1()),
        signal(SignalKind::user_defined2()),
    ) else {
        error!("cannot install signal handlers");
        return 1;
    };
    loop {
        tokio::select! {
            _ = term.recv() => { info!("SIGTERM"); break }
            _ = int.recv() => { info!("SIGINT"); break }
            _ = hup.recv() => { info!("SIGHUP: reloading config"); let _ = d.reload(); }
            // Test hooks for the health check: SIGUSR1 stalls the
            // scheduler, SIGUSR2 resumes it.
            _ = usr1.recv() => {
                warn!("SIGUSR1: scheduler paused (health check test hook)");
                d.sched_paused.store(true, Ordering::SeqCst);
                d.sched_tick.store(0, Ordering::SeqCst);
            }
            _ = usr2.recv() => { warn!("SIGUSR2: scheduler resumed"); d.sched_paused.store(false, Ordering::SeqCst); d.sched_ticked(); }
        }
    }

    d.shutdown().await;
    sched.abort();
    watcher.abort();
    web.abort();
    control.abort();
    let _ = std::fs::remove_file(paths::control_socket());
    info!("shutdown complete");
    0
}
