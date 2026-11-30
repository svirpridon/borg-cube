//! The daemon: state, run records and logs, events, startup, signals and
//! graceful shutdown (PLAN.md "Shutdown, restart and health").

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinSet;
use tracing::{error, info, warn};

use crate::config::{self, Config};
use crate::hostkeys;
use crate::ipc::{
    ArchiveStats, Event, HostStatus, Reply, Request, Response, RunInfo, RunStatus, Status,
    TargetStatus,
};
use crate::{control, paths, runner, secrets};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long a graceful shutdown may take before the daemon exits anyway.
pub const SHUTDOWN_BUDGET: Duration = Duration::from_secs(45);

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

#[derive(Default)]
struct State {
    runs: BTreeMap<String, RunInfo>,
    logs: HashMap<String, Arc<RunLog>>,
    /// host -> cancel switch of its running session
    sessions: HashMap<String, watch::Sender<bool>>,
    last_success: HashMap<(String, String), u64>,
    seq: u64,
    config_error: Option<String>,
}

pub struct Daemon {
    cfg: RwLock<Arc<Config>>,
    state: Mutex<State>,
    events: broadcast::Sender<Event>,
    shutdown: watch::Sender<bool>,
    tasks: Mutex<JoinSet<()>>,
}

/// The result of one job, as the runner reports it.
pub struct Finished {
    pub status: RunStatus,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub archive: Option<ArchiveStats>,
}

impl Daemon {
    fn new(cfg: Config) -> Arc<Daemon> {
        Arc::new(Daemon {
            cfg: RwLock::new(Arc::new(cfg)),
            state: Mutex::new(State::default()),
            events: broadcast::channel(4096).0,
            shutdown: watch::channel(false).0,
            tasks: Mutex::new(JoinSet::new()),
        })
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

    fn emit(&self, e: Event) {
        let _ = self.events.send(e);
    }

    pub fn status(&self) -> Status {
        let cfg = self.config();
        let st = self.state.lock().expect("lock");
        let running: Vec<RunInfo> = st
            .runs
            .values()
            .filter(|r| !r.status.is_finished())
            .cloned()
            .collect();
        let hosts = cfg
            .hosts
            .values()
            .map(|h| HostStatus {
                name: h.name.clone(),
                targets: h
                    .repos
                    .iter()
                    .map(|repo| TargetStatus {
                        repo: repo.clone(),
                        last_success: st
                            .last_success
                            .get(&(h.name.clone(), repo.clone()))
                            .copied(),
                        running: running
                            .iter()
                            .find(|r| {
                                r.host == h.name
                                    && &r.repo == repo
                                    && r.status == RunStatus::Running
                            })
                            .map(|r| r.id.clone()),
                    })
                    .collect(),
            })
            .collect();
        Status {
            version: VERSION.into(),
            shutting_down: *self.shutdown.borrow(),
            config_error: st.config_error.clone(),
            hosts,
            running,
        }
    }

    // ------------------------------------------------------------ runs

    fn new_run(&self, st: &mut State, host: &str, repo: &str) -> Result<RunInfo, String> {
        st.seq += 1;
        let started = now();
        let id = format!("{started}-{:03}", st.seq % 1000);
        let path = paths::logs_dir().join(format!("{id}.log"));
        let file = File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        st.logs.insert(
            id.clone(),
            Arc::new(RunLog {
                file: Mutex::new(file),
                lines: AtomicU64::new(0),
            }),
        );
        let run = RunInfo {
            id: id.clone(),
            host: host.into(),
            repo: repo.into(),
            kind: "create".into(),
            started,
            ended: None,
            status: RunStatus::Queued,
            exit_code: None,
            error: None,
            archive: None,
        };
        st.runs.insert(id, run.clone());
        Ok(run)
    }

    /// Append a line to a run's log file and send it as an event.
    pub fn log(&self, run: &str, text: impl Into<String>) {
        let text = text.into();
        let log = self.state.lock().expect("lock").logs.get(run).cloned();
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
            let Some(r) = st.runs.get_mut(run) else {
                return;
            };
            r.status = RunStatus::Running;
            r.started = now();
            r.clone()
        };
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
        let info = {
            let mut st = self.state.lock().expect("lock");
            let Some(r) = st.runs.get_mut(run) else {
                return;
            };
            r.status = f.status;
            r.ended = Some(now());
            r.exit_code = f.exit_code;
            r.error = f.error;
            r.archive = f.archive;
            let info = r.clone();
            if info.status.is_success() {
                st.last_success.insert(
                    (info.host.clone(), info.repo.clone()),
                    info.ended.unwrap_or(0),
                );
            }
            st.logs.remove(run);
            info
        };
        info!(run, host = %info.host, repo = %info.repo, status = ?info.status, "run finished");
        self.emit(Event::RunFinished(info));
    }

    // ------------------------------------------------------------ requests

    pub async fn handle(self: &Arc<Self>, req: Request) -> Reply {
        match req {
            Request::Version => Ok(Response::Version {
                version: VERSION.into(),
            }),
            Request::Status => Ok(Response::Status(self.status())),
            Request::Runs { host, repo, limit } => {
                let st = self.state.lock().expect("lock");
                let runs = st
                    .runs
                    .values()
                    .rev()
                    .filter(|r| host.as_ref().is_none_or(|h| &r.host == h))
                    .filter(|r| repo.as_ref().is_none_or(|x| &r.repo == x))
                    .take(limit.unwrap_or(50))
                    .cloned()
                    .collect();
                Ok(Response::Runs(runs))
            }
            Request::Log { run } => {
                if !self.state.lock().expect("lock").runs.contains_key(&run) {
                    return Err(format!("no run {run}"));
                }
                let path = paths::logs_dir().join(format!("{run}.log"));
                let f = File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                let lines = BufReader::new(f).lines().map_while(Result::ok).collect();
                Ok(Response::Log { lines })
            }
            Request::Run { host, repo } => self.start_session(&host, repo.as_deref()),
            Request::Cancel { run } => {
                let st = self.state.lock().expect("lock");
                let r = st.runs.get(&run).ok_or_else(|| format!("no run {run}"))?;
                if r.status.is_finished() {
                    return Err(format!("run {run} already finished ({:?})", r.status));
                }
                match st.sessions.get(&r.host) {
                    Some(cancel) => {
                        let _ = cancel.send(true);
                        Ok(Response::Handled)
                    }
                    None => Err(format!("run {run} has no session")),
                }
            }
            Request::Reload => self.reload().map(|_| Response::Handled),
            Request::EventStream => Err("EventStream is handled by the connection".into()),
        }
    }

    fn start_session(self: &Arc<Self>, host: &str, repo: Option<&str>) -> Reply {
        if *self.shutdown.borrow() {
            return Err("the daemon is shutting down".into());
        }
        let cfg = self.config();
        let h = cfg
            .hosts
            .get(host)
            .ok_or_else(|| format!("no host {host:?} in the config"))?
            .clone();
        let repos: Vec<String> = match repo {
            Some(r) if h.repos.iter().any(|x| x == r) => vec![r.into()],
            Some(r) => return Err(format!("host {host} has no repo {r:?}")),
            None => h.repos.clone(),
        };

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let runs = {
            let mut st = self.state.lock().expect("lock");
            if st.sessions.contains_key(host) {
                return Err(format!("host {host} already has a session running"));
            }
            let mut runs = Vec::new();
            for r in &repos {
                runs.push(self.new_run(&mut st, host, r)?);
            }
            st.sessions.insert(host.into(), cancel_tx);
            runs
        };
        let ids: Vec<String> = runs.iter().map(|r| r.id.clone()).collect();
        info!(host, runs = ?ids, "session started");

        let d = self.clone();
        let pairs: Vec<(String, String)> = runs.into_iter().map(|r| (r.repo, r.id)).collect();
        let host_name = host.to_string();
        self.tasks.lock().expect("lock").spawn(async move {
            runner::session(d.clone(), cfg, h, pairs, cancel_rx).await;
            d.state.lock().expect("lock").sessions.remove(&host_name);
        });
        Ok(Response::Started { runs: ids })
    }

    /// Re-read the config. An invalid one is rejected and the running
    /// config stays in effect.
    pub fn reload(&self) -> Result<(), String> {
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
                *self.cfg.write().expect("lock") = Arc::new(cfg);
                self.state.lock().expect("lock").config_error = None;
                info!("config reloaded");
                self.emit(Event::ConfigReloaded);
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
        let mut tasks = std::mem::take(&mut *self.tasks.lock().expect("lock"));
        let all = async { while tasks.join_next().await.is_some() {} };
        if tokio::time::timeout(SHUTDOWN_BUDGET, all).await.is_err() {
            warn!("jobs did not stop within {SHUTDOWN_BUDGET:?}; exiting anyway");
        }
    }
}

fn write_known_hosts(cfg: &Config) -> Result<(), String> {
    let p = paths::known_hosts();
    std::fs::write(&p, hostkeys::known_hosts(cfg)).map_err(|e| format!("{}: {e}", p.display()))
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

    let setup = (|| -> Result<UnixListener, String> {
        secrets::ensure_private_dir(&paths::runtime_dir())?;
        secrets::install_ssh_key(&paths::ssh_key())?;
        write_known_hosts(&cfg)?;
        std::fs::create_dir_all(paths::logs_dir())
            .map_err(|e| format!("{}: {e}", paths::logs_dir().display()))?;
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
        Ok(l)
    })();
    let listener = match setup {
        Ok(l) => l,
        Err(e) => {
            error!("{e}");
            return 1;
        }
    };

    let d = Daemon::new(cfg);
    let control = tokio::spawn(control::serve(d.clone(), listener));
    info!(
        version = VERSION,
        socket = %paths::control_socket().display(),
        hosts = d.config().hosts.len(),
        repos = d.config().repos.len(),
        "borg-cube daemon started"
    );

    let (Ok(mut term), Ok(mut int), Ok(mut hup)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
        signal(SignalKind::hangup()),
    ) else {
        error!("cannot install signal handlers");
        return 1;
    };
    loop {
        tokio::select! {
            _ = term.recv() => { info!("SIGTERM"); break }
            _ = int.recv() => { info!("SIGINT"); break }
            _ = hup.recv() => { info!("SIGHUP: reloading config"); let _ = d.reload(); }
        }
    }

    d.shutdown().await;
    control.abort();
    let _ = std::fs::remove_file(paths::control_socket());
    info!("shutdown complete");
    0
}
