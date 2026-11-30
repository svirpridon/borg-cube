//! Server-side repo jobs (PLAN.md "Split-brain operations"): init, prune,
//! compact, check, the archive index and the tamper check. The server's
//! own borg runs against the local path, or over the server's SSH to the
//! remote repo host; the passphrase is only in that borg's environment.

use std::process::Stdio;
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::borg::{self, BorgBackend};
use crate::config::{Config, Repo, RepoLocation};
use crate::daemon::{Daemon, now};
use crate::index;
use crate::ipc::RunStatus;
use crate::job::{self, Finished, JobError, STOP_GRACE, Stop};
use crate::secrets;

/// A repo job, as queued by the CLI, the UI, a session or the scheduler.
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    /// `msg init`: create the repo, or adopt it if it's already there.
    Init,
    /// Queued by the daemon for a repo it has never seen exist: like
    /// `Init`, but a repo that existed before and is missing now is an
    /// error (a disk that didn't mount, a wrong path), not a new repo.
    AutoInit,
    /// Prune these hosts' archives (all hosts that use the repo when run
    /// from the CLI), then compact.
    Prune {
        hosts: Vec<String>,
    },
    Compact,
    Check,
    Reindex,
    Unfreeze,
    BreakLock,
    /// Copy this (borg 2) repo's archives from a borg 1 repo.
    Migrate {
        from: String,
    },
}

impl Op {
    pub fn kind(&self) -> &'static str {
        match self {
            Op::Init | Op::AutoInit => "init",
            Op::Prune { .. } => "prune",
            Op::Compact => "compact",
            Op::Check => "check",
            Op::Reindex => "reindex",
            Op::Unfreeze => "unfreeze",
            Op::BreakLock => "break-lock",
            Op::Migrate { .. } => "migrate",
        }
    }
}

/// What a server-side borg left behind.
pub struct BorgRun {
    pub code: Option<i32>,
    pub stdout: String,
    pub last_error: Option<String>,
}

impl BorgRun {
    pub fn ok(&self) -> bool {
        matches!(self.code, Some(0 | 1))
    }

    /// The run, if borg succeeded; else a failure naming `what`.
    fn require(self, what: &str) -> Result<BorgRun, JobError> {
        if self.ok() {
            Ok(self)
        } else {
            Err(self.error(what).into())
        }
    }

    fn error(&self, what: &str) -> String {
        format!(
            "{what} failed (exit {}){}",
            self.code.map(|c| c.to_string()).unwrap_or("signal".into()),
            self.last_error
                .as_ref()
                .map(|e| format!(": {e}"))
                .unwrap_or_default()
        )
    }
}

/// Run the server's borg with `args` against `repo`. stderr goes to the
/// run's log; on stop, borg gets SIGTERM (it rolls back an unfinished
/// transaction) and then SIGKILL after the grace period.
pub async fn server_borg(
    d: &Arc<Daemon>,
    repo: &Repo,
    args: Vec<String>,
    run: &str,
    stop: &mut Stop,
) -> Result<BorgRun, JobError> {
    server_borg_with(d, repo, args, Vec::new(), run, stop).await
}

/// `server_borg` with extra environment, which replaces variables of the
/// same name (migrate: the other repo's passphrase and ssh).
async fn server_borg_with(
    d: &Arc<Daemon>,
    repo: &Repo,
    args: Vec<String>,
    extra: Vec<(String, String)>,
    run: &str,
    stop: &mut Stop,
) -> Result<BorgRun, JobError> {
    let passphrase = secrets::passphrase(&repo.name)?;
    let backend = borg::backend(repo);
    let mut env = borg::server_env(backend, repo, &passphrase);
    drop(passphrase);
    for (k, v) in extra {
        env.retain(|(x, _)| *x != k);
        env.push((k, v));
    }
    let mut cmd = Command::new(backend.server_binary());
    cmd.args(&args)
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own process group, so a stop reaches borg and the ssh it
        // started for a remote repo, and the console's ^C doesn't.
        .process_group(0)
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", backend.server_binary()))?;
    let pid = child.id();
    let mut out = child.stdout.take().expect("piped");
    let stdout = tokio::spawn(async move {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s).await;
        s
    });
    let stderr = log_borg_stderr(d, run, backend, child.stderr.take().expect("piped"));

    let stopped = tokio::select! {
        _ = child.wait() => None,
        r = stop.stopped() => Some(r),
    };
    if let Some(r) = stopped {
        d.log(run, format!("{}: sending SIGTERM to borg", r.text()));
        job::signal_group(pid, libc::SIGTERM);
        if tokio::time::timeout(STOP_GRACE, child.wait())
            .await
            .is_err()
        {
            let _ = child.kill().await;
        }
        let _ = stdout.await;
        let _ = stderr.await;
        return Err(r.into());
    }
    let code = child.wait().await.ok().and_then(|s| s.code());
    Ok(BorgRun {
        code,
        stdout: stdout.await.unwrap_or_default(),
        last_error: stderr.await.unwrap_or_default(),
    })
}

/// Log borg's `--log-json` stderr to the run; the task returns the last
/// error message, for the run's error.
pub fn log_borg_stderr(
    d: &Arc<Daemon>,
    run: &str,
    b: &'static dyn BorgBackend,
    stderr: impl AsyncRead + Unpin + Send + 'static,
) -> JoinHandle<Option<String>> {
    let d = d.clone();
    let run = run.to_string();
    tokio::spawn(async move {
        let mut last_error = None;
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            if let Some(ll) = b.parse_log_line(&l) {
                if matches!(ll.level.as_deref(), Some("ERROR" | "CRITICAL")) {
                    last_error = Some(ll.message.clone());
                }
                let text = match &ll.level {
                    Some(lv) => format!("[{lv}] {}", ll.message),
                    None => ll.message,
                };
                d.log(&run, text);
            }
        }
        last_error
    })
}

/// Remote preflight (PLAN.md "Remote repos"): the repo host's
/// `<borg_path> --version` must match the repo's borg major version.
pub async fn check_remote_version(repo: &Repo) -> Result<(), String> {
    let RepoLocation::Remote(r) = &repo.location else {
        return Ok(());
    };
    let t = crate::ssh::Target::repo(repo, r);
    let out = Command::new("ssh")
        .args(crate::ssh::base_args(&t))
        .arg(t.destination())
        .arg(crate::shell::join(&[
            r.borg_path.clone(),
            "--version".into(),
        ]))
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(std::time::Duration::from_secs(60), out).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(format!("cannot run ssh: {e}")),
        Err(_) => return Err(format!("ssh to {}: timed out", r.host)),
    };
    if !out.status.success() && out.status.code() == Some(255) {
        return Err(crate::ssh::explain(
            &String::from_utf8_lossy(&out.stderr),
            &t,
        ));
    }
    let line = String::from_utf8_lossy(&out.stdout);
    let line = line.lines().next().unwrap_or("");
    borg::backend(repo)
        .check_version(line)
        .map_err(|e| format!("repo host {} ({}): {e}", r.host, r.borg_path))
}

/// Run a repo job: wait for the repo, then do it.
pub async fn execute(
    d: &Arc<Daemon>,
    cfg: &Config,
    repo_name: &str,
    op: Op,
    run: &str,
    stop: &mut Stop,
) -> Finished {
    match op_steps(d, cfg, repo_name, op, run, stop).await {
        Ok(status) => Finished {
            status,
            ..Finished::ok()
        },
        Err(e) => e.into(),
    }
}

async fn op_steps(
    d: &Arc<Daemon>,
    cfg: &Config,
    repo_name: &str,
    op: Op,
    run: &str,
    stop: &mut Stop,
) -> Result<RunStatus, JobError> {
    let repo = repo_in(cfg, repo_name)?;
    let what = format!("{} {run}", op.kind());
    let _guard = d.lock_repo(&repo.name, &what, run, stop).await?;
    d.mark_running(run);
    match op {
        Op::Init | Op::AutoInit => {
            let src = match &repo.migrate_from {
                Some(from) => Some(repo_in(cfg, from)?),
                None => None,
            };
            init(d, repo, src, op == Op::AutoInit, run, stop).await?
        }
        Op::Prune { hosts } => return prune(d, repo, &hosts, run, stop).await,
        Op::Compact => compact(d, repo, run, stop).await?,
        Op::Check => check(d, repo, run, stop).await?,
        Op::Reindex => reindex(d, repo, run, stop).await?,
        Op::Unfreeze => {
            reconcile(d, repo, None, run, stop).await?;
            d.unfreeze(&repo.name);
            d.log(run, "repo unfrozen; the index now matches the repo");
        }
        Op::Migrate { from } => {
            let src = repo_in(cfg, &from)?;
            let what = format!("migrate {run} to {}", repo.name);
            let _src_guard = d.lock_repo(&src.name, &what, run, stop).await?;
            migrate(d, repo, src, run, stop).await?
        }
        Op::BreakLock => {
            let args = borg::backend(repo).break_lock_args();
            server_borg(d, repo, args, run, stop)
                .await?
                .require("break-lock")?;
        }
    }
    Ok(RunStatus::Succeeded)
}

fn repo_in<'a>(cfg: &'a Config, name: &str) -> Result<&'a Repo, String> {
    cfg.repos
        .get(name)
        .ok_or_else(|| format!("no repo {name:?} in the config"))
}

/// Create the repo, or adopt it if it's there. With `src` (the repo's
/// `migrate_from`), it's created from that borg 1 repo's key material so
/// `msg migrate` can fill it.
async fn init(
    d: &Arc<Daemon>,
    repo: &Repo,
    src: Option<&Repo>,
    auto: bool,
    run: &str,
    stop: &mut Stop,
) -> Result<(), JobError> {
    let b = borg::backend(repo);
    check_remote_version(repo).await?;
    let url = borg::server_repo_url(repo);
    let listed = server_borg(d, repo, b.list_args(), run, stop).await?;
    if listed.ok() {
        d.log(run, format!("repo {} already exists at {url}", repo.name));
        d.db.mark_exists(&repo.name, now())?;
        d.auto_init();
        return Ok(());
    }
    if !listed
        .last_error
        .as_deref()
        .is_some_and(|e| b.is_missing_repo_error(e))
    {
        return Err(listed.error("looking for the repo").into());
    }
    if auto && d.db.repo_state(&repo.name, now())?.exists_since.is_some() {
        return Err(missing_known_repo(repo).into());
    }
    // borg 1's init makes parent dirs itself; borg 2's repo-create doesn't.
    if let RepoLocation::Local { path } = &repo.location
        && let Some(parent) = path.parent()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let created = match src {
        None => {
            d.log(run, format!("creating repo at {url}"));
            server_borg(d, repo, b.init_args(), run, stop).await?
        }
        Some(src) => {
            let (create, _, extra) = migrate_commands(repo, src)?;
            d.log(
                run,
                format!(
                    "creating repo at {url} from {}'s key material (migrate_from)",
                    src.name
                ),
            );
            server_borg_with(d, repo, create, extra, run, stop).await?
        }
    };
    created.require("init")?;
    // A new repo: whatever the index held under this name is stale.
    d.db.clear_archives(&repo.name)?;
    d.db.mark_exists(&repo.name, now())?;
    d.log(
        run,
        "repo created (repokey: the key is in the repo, protected by the passphrase; \
         keep a copy of the passphrase outside this server)",
    );
    // A repo waiting on this one (its migrate_from) can be created now.
    d.auto_init();
    Ok(())
}

/// The error for a repo borg-cube has used before that isn't there now.
pub fn missing_known_repo(repo: &Repo) -> String {
    format!(
        "repo {} existed before but is missing at {}: is its disk mounted and the path \
         right? borg-cube doesn't create it again on its own; `borg-cube msg init {}` \
         makes a new, empty repo there",
        repo.name,
        borg::server_repo_url(repo),
        repo.name
    )
}

fn refuse_if_frozen(d: &Daemon, repo: &Repo, what: &str) -> Result<(), String> {
    match d.db.repo_state(&repo.name, now())?.frozen {
        Some(f) => Err(format!(
            "repo {} is frozen, so no {what}: {}. After a human has looked, run \
             `borg-cube msg unfreeze {}`",
            repo.name, f.reason, repo.name
        )),
        None => Ok(()),
    }
}

/// List the repo and update the index. With `tamper_after`, archives that
/// vanished freeze the repo (they stay in the index as evidence); without
/// it, they are dropped (borg-cube just pruned them itself).
pub async fn reconcile(
    d: &Arc<Daemon>,
    repo: &Repo,
    tamper_after: Option<&str>,
    run: &str,
    stop: &mut Stop,
) -> Result<(), JobError> {
    let b = borg::backend(repo);
    let r = server_borg(d, repo, b.list_args(), run, stop)
        .await?
        .require("listing archives")?;
    let listed = b
        .parse_list(&r.stdout)
        .map_err(|e| format!("listing archives: {e}"))?;
    let indexed = d.db.archives(&repo.name)?;
    let diff = index::diff(&indexed, &listed, |n| b.is_checkpoint(n));
    let drop: Vec<String> = match tamper_after {
        Some(_) => Vec::new(),
        None => diff.missing.iter().map(|a| a.id.clone()).collect(),
    };
    d.db.apply_archives(&repo.name, &diff.new, &drop)?;
    d.log(
        run,
        format!(
            "index: {} archive(s) in the repo, {} new, {} gone",
            listed.iter().filter(|a| !b.is_checkpoint(&a.name)).count(),
            diff.new.len(),
            diff.missing.len()
        ),
    );
    d.db.mark_exists(&repo.name, now())?;
    if let (Some(after), false) = (tamper_after, diff.missing.is_empty()) {
        let reason = index::freeze_reason(&diff.missing, after);
        d.freeze(&repo.name, &reason);
        d.log(run, format!("REPO FROZEN: {reason}"));
    }
    Ok(())
}

async fn prune(
    d: &Arc<Daemon>,
    repo: &Repo,
    hosts: &[String],
    run: &str,
    stop: &mut Stop,
) -> Result<RunStatus, JobError> {
    let b = borg::backend(repo);
    refuse_if_frozen(d, repo, "prune")?;
    // Make sure nothing vanished before borg-cube deletes anything itself.
    reconcile(d, repo, Some(&format!("prune {run}")), run, stop).await?;
    refuse_if_frozen(d, repo, "prune")?;
    let mut status = RunStatus::Succeeded;
    for host in hosts {
        d.log(
            run,
            format!(
                "prune {host}'s archives: keep {}",
                retention_text(&repo.retention)
            ),
        );
        let r = server_borg(d, repo, b.prune_args(host, &repo.retention), run, stop).await?;
        if r.code == Some(1) {
            status = RunStatus::SucceededWithWarnings;
        } else {
            r.require(&format!("prune of {host}'s archives"))?;
        }
    }
    server_borg(d, repo, b.compact_args(), run, stop)
        .await?
        .require("compact")?;
    reconcile(d, repo, None, run, stop).await?;
    Ok(status)
}

async fn compact(d: &Arc<Daemon>, repo: &Repo, run: &str, stop: &mut Stop) -> Result<(), JobError> {
    refuse_if_frozen(d, repo, "compact")?;
    reconcile(d, repo, Some(&format!("compact {run}")), run, stop).await?;
    refuse_if_frozen(d, repo, "compact")?;
    let args = borg::backend(repo).compact_args();
    server_borg(d, repo, args, run, stop)
        .await?
        .require("compact")?;
    Ok(())
}

async fn check(d: &Arc<Daemon>, repo: &Repo, run: &str, stop: &mut Stop) -> Result<(), JobError> {
    refuse_if_frozen(d, repo, "check")?;
    let args = borg::backend(repo).check_args();
    let r = server_borg(d, repo, args, run, stop).await?;
    // A warning from check is not a pass.
    let ok = r.code == Some(0);
    if let Err(e) = d.db.record_check(&repo.name, now(), ok) {
        warn!("{e}");
    }
    if !ok {
        return Err(r.error("check").into());
    }
    Ok(())
}

async fn reindex(d: &Arc<Daemon>, repo: &Repo, run: &str, stop: &mut Stop) -> Result<(), JobError> {
    let b = borg::backend(repo);
    refuse_if_frozen(d, repo, "reindex (it would erase the evidence)")?;
    d.log(run, "reading every archive's stats (this can take a while)");
    let r = server_borg(d, repo, b.info_args(), run, stop)
        .await?
        .require("info")?;
    let keep: Vec<_> = b
        .parse_info(&r.stdout)
        .map_err(|e| format!("info: {e}"))?
        .into_iter()
        .filter(|a| !b.is_checkpoint(&a.name))
        .collect();
    d.db.clear_archives(&repo.name)?;
    d.db.apply_archives(&repo.name, &keep, &[])?;
    d.log(run, format!("index rebuilt: {} archive(s)", keep.len()));
    Ok(())
}

/// The `repo-create` and `transfer` arguments for filling `repo` (borg 2)
/// from `src` (borg 1), and the environment both need to read `src`.
#[allow(clippy::type_complexity)]
fn migrate_commands(
    repo: &Repo,
    src: &Repo,
) -> Result<(Vec<String>, Vec<String>, Vec<(String, String)>), String> {
    let b = borg::backend(repo);
    let src_pass = secrets::passphrase(&src.name)?;
    // borg 2 reads the old repo too, so its URL is in borg 2's syntax.
    let other = borg::url_for(b, src);
    let mut extra = vec![("BORG_OTHER_PASSPHRASE".to_string(), src_pass)];
    if let RepoLocation::Remote(_) = &src.location {
        // The old repo is the remote one: borg 2 reaches it with its ssh
        // settings and starts its legacy `serve`.
        for (k, v) in borg::server_env(b, src, "") {
            if k == "BORG_RSH" || k == "BORG_REMOTE_PATH" {
                extra.push((k, v));
            }
        }
    }
    let (Some(create), Some(transfer)) =
        (b.migrate_args(&other, true), b.migrate_args(&other, false))
    else {
        return Err(format!("repo {} can't be a migration target", repo.name));
    };
    Ok((create, transfer, extra))
}

/// Copy a borg 1 repo's archives into this borg 2 repo (created from the
/// old repo's key material if it isn't there yet). `transfer` only copies
/// what is missing, so this can run again.
async fn migrate(
    d: &Arc<Daemon>,
    repo: &Repo,
    src: &Repo,
    run: &str,
    stop: &mut Stop,
) -> Result<(), JobError> {
    init(d, repo, Some(src), true, run, stop).await?;
    let (_, transfer, extra) = migrate_commands(repo, src)?;
    d.log(
        run,
        format!(
            "transferring archives from {} (borg 1) to {}",
            src.name, repo.name
        ),
    );
    server_borg_with(d, repo, transfer, extra, run, stop)
        .await?
        .require("transfer")?;
    reconcile(d, repo, None, run, stop).await
}

fn retention_text(r: &crate::config::Retention) -> String {
    let parts: Vec<String> = [
        ("hourly", r.hourly),
        ("daily", r.daily),
        ("weekly", r.weekly),
        ("monthly", r.monthly),
        ("yearly", r.yearly),
    ]
    .iter()
    .filter(|(_, n)| *n > 0)
    .map(|(k, n)| format!("{n} {k}"))
    .collect();
    parts.join(", ")
}

/// At startup nothing of borg-cube's can be using a local repo, so any
/// lock in one is stale (left by a hard kill). Clearing it here means a
/// reused pid can never make a stale lock look live.
pub async fn break_stale_local_locks(d: &Arc<Daemon>, cfg: &Config) {
    for repo in cfg.repos.values() {
        let RepoLocation::Local { path } = &repo.location else {
            continue;
        };
        if !path.join("config").is_file() {
            continue;
        }
        if !has_lock(path) {
            continue;
        }
        let mut stop = Stop::new(tokio::sync::watch::channel(false).1, d.shutdown_signal());
        let args = borg::backend(repo).break_lock_args();
        match server_borg(d, repo, args, "", &mut stop)
            .await
            .and_then(|r| r.require("break-lock"))
        {
            Ok(_) => info!(repo = %repo.name, "cleared a stale borg lock"),
            Err(JobError::Stopped(_)) => return,
            Err(e) => warn!(repo = %repo.name, "{e}"),
        }
    }
}

fn has_lock(repo: &std::path::Path) -> bool {
    repo.join("lock.exclusive").exists() || repo.join("lock.roster").exists()
}
