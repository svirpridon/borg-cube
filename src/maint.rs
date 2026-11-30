//! Server-side repo jobs (PLAN.md "Split-brain operations"): init, prune,
//! compact, check, the archive index and the tamper check. The server's
//! own borg runs against the local path, or over the server's SSH to the
//! remote repo host; the passphrase is only in that borg's environment.

use std::process::Stdio;
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tracing::{info, warn};

use crate::borg::{self, BorgBackend};
use crate::config::{Config, Repo, RepoLocation};
use crate::daemon::{Daemon, now};
use crate::index;
use crate::ipc::RunStatus;
use crate::job::{self, Finished, Reason, STOP_GRACE, Stop};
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
    backend: &dyn BorgBackend,
    args: Vec<String>,
    run: &str,
    stop: &mut Stop,
) -> Result<Result<BorgRun, String>, Reason> {
    server_borg_with(d, repo, backend, args, Vec::new(), run, stop).await
}

/// `server_borg` with extra environment, which replaces variables of the
/// same name (migrate: the other repo's passphrase and ssh).
#[allow(clippy::too_many_arguments)]
async fn server_borg_with(
    d: &Arc<Daemon>,
    repo: &Repo,
    backend: &dyn BorgBackend,
    args: Vec<String>,
    extra: Vec<(String, String)>,
    run: &str,
    stop: &mut Stop,
) -> Result<Result<BorgRun, String>, Reason> {
    let passphrase = match secrets::passphrase(&repo.name) {
        Ok(p) => p,
        Err(e) => return Ok(Err(e)),
    };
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
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Ok(Err(format!("cannot run {}: {e}", backend.server_binary()))),
    };
    let pid = child.id();
    let mut out = child.stdout.take().expect("piped");
    let stdout = tokio::spawn(async move {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s).await;
        s
    });
    let err = child.stderr.take().expect("piped");
    let stderr = {
        let d = d.clone();
        let run = run.to_string();
        let b = borg::backend_for(repo.borg_version).expect("checked by the caller");
        tokio::spawn(async move {
            let mut last_error = None;
            let mut lines = BufReader::new(err).lines();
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
    };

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
        return Err(r);
    }
    let code = child.wait().await.ok().and_then(|s| s.code());
    Ok(Ok(BorgRun {
        code,
        stdout: stdout.await.unwrap_or_default(),
        last_error: stderr.await.unwrap_or_default(),
    }))
}

/// Remote preflight (PLAN.md "Remote repos"): the repo host's
/// `<borg_path> --version` must match the repo's borg major version.
pub async fn check_remote_version(repo: &Repo, b: &dyn BorgBackend) -> Result<(), String> {
    let RepoLocation::Remote(r) = &repo.location else {
        return Ok(());
    };
    let t = crate::ssh::Target {
        user: r.user.clone(),
        host: r.host.clone(),
        port: r.port,
        alias: crate::hostkeys::repo_alias(&repo.name),
    };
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
    b.check_version(line)
        .map_err(|e| format!("repo host {} ({}): {e}", r.host, r.borg_path))
}

macro_rules! step {
    ($e:expr) => {
        match $e {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return Finished::failed(e),
            Err(r) => return Finished::stopped(r),
        }
    };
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
    let Some(repo) = cfg.repos.get(repo_name) else {
        return Finished::failed(format!("no repo {repo_name:?} in the config"));
    };
    let backend = match borg::backend(repo) {
        Ok(b) => b,
        Err(e) => return Finished::failed(e),
    };
    let what = format!("{} {run}", op.kind());
    let _guard = match d.locks.try_acquire(&repo.name, &what) {
        Ok(g) => g,
        Err(holder) => {
            d.log(
                run,
                format!("waiting for repo {} (busy: {holder})", repo.name),
            );
            match stop.or_stop(d.locks.acquire(&repo.name, &what)).await {
                Ok(g) => g,
                Err(r) => return Finished::stopped(r),
            }
        }
    };
    d.mark_running(run);
    let b = backend.as_ref();
    match op {
        Op::Init | Op::AutoInit => {
            let src = match &repo.migrate_from {
                Some(from) => match cfg.repos.get(from) {
                    Some(s) => Some(s),
                    None => return Finished::failed(format!("no repo {from:?} in the config")),
                },
                None => None,
            };
            init(d, repo, src, b, op == Op::AutoInit, run, stop).await
        }
        Op::Prune { hosts } => prune(d, repo, b, &hosts, run, stop).await,
        Op::Compact => compact(d, repo, b, run, stop).await,
        Op::Check => check(d, repo, b, run, stop).await,
        Op::Reindex => reindex(d, repo, b, run, stop).await,
        Op::Unfreeze => unfreeze(d, repo, b, run, stop).await,
        Op::Migrate { from } => {
            let Some(src) = cfg.repos.get(&from) else {
                return Finished::failed(format!("no repo {from:?} in the config"));
            };
            let what = format!("migrate {run} to {}", repo.name);
            let _src_guard = match d.locks.try_acquire(&src.name, &what) {
                Ok(g) => g,
                Err(holder) => {
                    d.log(
                        run,
                        format!("waiting for repo {} (busy: {holder})", src.name),
                    );
                    match stop.or_stop(d.locks.acquire(&src.name, &what)).await {
                        Ok(g) => g,
                        Err(r) => return Finished::stopped(r),
                    }
                }
            };
            migrate(d, repo, src, b, run, stop).await
        }
        Op::BreakLock => {
            let r = step!(server_borg(d, repo, b, b.break_lock_args(), run, stop).await);
            if r.ok() {
                Finished::ok()
            } else {
                Finished::failed(r.error("break-lock"))
            }
        }
    }
}

/// Create the repo, or adopt it if it's there. With `src` (the repo's
/// `migrate_from`), it's created from that borg 1 repo's key material so
/// `msg migrate` can fill it.
async fn init(
    d: &Arc<Daemon>,
    repo: &Repo,
    src: Option<&Repo>,
    b: &dyn BorgBackend,
    auto: bool,
    run: &str,
    stop: &mut Stop,
) -> Finished {
    if let Err(e) = check_remote_version(repo, b).await {
        return Finished::failed(e);
    }
    let url = borg::server_repo_url(repo);
    let listed = step!(server_borg(d, repo, b, b.list_args(), run, stop).await);
    if listed.ok() {
        d.log(run, format!("repo {} already exists at {url}", repo.name));
        return match d.db.mark_exists(&repo.name, now()) {
            Ok(()) => {
                d.auto_init();
                Finished::ok()
            }
            Err(e) => Finished::failed(e),
        };
    }
    if !listed
        .last_error
        .as_deref()
        .is_some_and(|e| b.is_missing_repo_error(e))
    {
        return Finished::failed(listed.error("looking for the repo"));
    }
    if auto {
        match d.db.repo_state(&repo.name, now()) {
            Ok(s) if s.exists_since.is_some() => return Finished::failed(missing_known_repo(repo)),
            Ok(_) => {}
            Err(e) => return Finished::failed(e),
        }
    }
    // borg 1's init makes parent dirs itself; borg 2's repo-create doesn't.
    if let RepoLocation::Local { path } = &repo.location
        && let Some(parent) = path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        return Finished::failed(format!("{}: {e}", parent.display()));
    }
    let r = match src {
        None => {
            d.log(run, format!("creating repo at {url}"));
            step!(server_borg(d, repo, b, b.init_args(), run, stop).await)
        }
        Some(src) => {
            let (create, _, extra) = match migrate_commands(repo, src, b) {
                Ok(c) => c,
                Err(e) => return Finished::failed(e),
            };
            d.log(
                run,
                format!(
                    "creating repo at {url} from {}'s key material (migrate_from)",
                    src.name
                ),
            );
            step!(server_borg_with(d, repo, b, create, extra, run, stop).await)
        }
    };
    if !r.ok() {
        return Finished::failed(r.error("init"));
    }
    // A new repo: whatever the index held under this name is stale.
    if let Err(e) =
        d.db.clear_archives(&repo.name)
            .and_then(|_| d.db.mark_exists(&repo.name, now()))
    {
        return Finished::failed(e);
    }
    d.log(
        run,
        "repo created (repokey: the key is in the repo, protected by the passphrase; \
         keep a copy of the passphrase outside this server)",
    );
    // A repo waiting on this one (its migrate_from) can be created now.
    d.auto_init();
    Finished::ok()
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
    b: &dyn BorgBackend,
    tamper_after: Option<&str>,
    run: &str,
    stop: &mut Stop,
) -> Result<Result<(), String>, Reason> {
    let r = match server_borg(d, repo, b, b.list_args(), run, stop).await? {
        Ok(r) => r,
        Err(e) => return Ok(Err(e)),
    };
    if !r.ok() {
        return Ok(Err(r.error("listing archives")));
    }
    let listed = match b.parse_list(&r.stdout) {
        Ok(l) => l,
        Err(e) => return Ok(Err(format!("listing archives: {e}"))),
    };
    let indexed = match d.db.archives(&repo.name) {
        Ok(a) => a,
        Err(e) => return Ok(Err(e)),
    };
    let diff = index::diff(&indexed, &listed, |n| b.is_checkpoint(n));
    let drop: Vec<String> = match tamper_after {
        Some(_) => Vec::new(),
        None => diff.missing.iter().map(|a| a.id.clone()).collect(),
    };
    if let Err(e) = d.db.apply_archives(&repo.name, &diff.new, &drop) {
        return Ok(Err(e));
    }
    d.log(
        run,
        format!(
            "index: {} archive(s) in the repo, {} new, {} gone",
            listed.iter().filter(|a| !b.is_checkpoint(&a.name)).count(),
            diff.new.len(),
            diff.missing.len()
        ),
    );
    if let Err(e) = d.db.mark_exists(&repo.name, now()) {
        return Ok(Err(e));
    }
    if let (Some(after), false) = (tamper_after, diff.missing.is_empty()) {
        let reason = index::freeze_reason(&diff.missing, after);
        d.freeze(&repo.name, &reason);
        d.log(run, format!("REPO FROZEN: {reason}"));
    }
    Ok(Ok(()))
}

async fn prune(
    d: &Arc<Daemon>,
    repo: &Repo,
    b: &dyn BorgBackend,
    hosts: &[String],
    run: &str,
    stop: &mut Stop,
) -> Finished {
    if let Err(e) = refuse_if_frozen(d, repo, "prune") {
        return Finished::failed(e);
    }
    // Make sure nothing vanished before borg-cube deletes anything itself.
    step!(reconcile(d, repo, b, Some(&format!("prune {run}")), run, stop).await);
    if let Err(e) = refuse_if_frozen(d, repo, "prune") {
        return Finished::failed(e);
    }
    let mut status = RunStatus::Succeeded;
    for host in hosts {
        d.log(
            run,
            format!(
                "prune {host}'s archives: keep {}",
                retention_text(&repo.retention)
            ),
        );
        let r =
            step!(server_borg(d, repo, b, b.prune_args(host, &repo.retention), run, stop).await);
        if r.code == Some(1) {
            status = RunStatus::SucceededWithWarnings;
        } else if !r.ok() {
            return Finished::failed(r.error(&format!("prune of {host}'s archives")));
        }
    }
    let r = step!(server_borg(d, repo, b, b.compact_args(), run, stop).await);
    if !r.ok() {
        return Finished::failed(r.error("compact"));
    }
    step!(reconcile(d, repo, b, None, run, stop).await);
    Finished {
        status,
        ..Finished::ok()
    }
}

async fn compact(
    d: &Arc<Daemon>,
    repo: &Repo,
    b: &dyn BorgBackend,
    run: &str,
    stop: &mut Stop,
) -> Finished {
    if let Err(e) = refuse_if_frozen(d, repo, "compact") {
        return Finished::failed(e);
    }
    step!(reconcile(d, repo, b, Some(&format!("compact {run}")), run, stop).await);
    if let Err(e) = refuse_if_frozen(d, repo, "compact") {
        return Finished::failed(e);
    }
    let r = step!(server_borg(d, repo, b, b.compact_args(), run, stop).await);
    if r.ok() {
        Finished::ok()
    } else {
        Finished::failed(r.error("compact"))
    }
}

async fn check(
    d: &Arc<Daemon>,
    repo: &Repo,
    b: &dyn BorgBackend,
    run: &str,
    stop: &mut Stop,
) -> Finished {
    if let Err(e) = refuse_if_frozen(d, repo, "check") {
        return Finished::failed(e);
    }
    let r = step!(server_borg(d, repo, b, b.check_args(), run, stop).await);
    let ok = r.code == Some(0);
    if let Err(e) = d.db.record_check(&repo.name, now(), ok) {
        warn!("{e}");
    }
    if ok {
        Finished::ok()
    } else {
        Finished::failed(r.error("check"))
    }
}

async fn reindex(
    d: &Arc<Daemon>,
    repo: &Repo,
    b: &dyn BorgBackend,
    run: &str,
    stop: &mut Stop,
) -> Finished {
    if let Err(e) = refuse_if_frozen(d, repo, "reindex (it would erase the evidence)") {
        return Finished::failed(e);
    }
    d.log(run, "reading every archive's stats (this can take a while)");
    let r = step!(server_borg(d, repo, b, b.info_args(), run, stop).await);
    if !r.ok() {
        return Finished::failed(r.error("info"));
    }
    let all = match b.parse_info(&r.stdout) {
        Ok(a) => a,
        Err(e) => return Finished::failed(format!("info: {e}")),
    };
    let keep: Vec<_> = all
        .into_iter()
        .filter(|a| !b.is_checkpoint(&a.name))
        .collect();
    let res =
        d.db.clear_archives(&repo.name)
            .and_then(|_| d.db.apply_archives(&repo.name, &keep, &[]));
    if let Err(e) = res {
        return Finished::failed(e);
    }
    d.log(run, format!("index rebuilt: {} archive(s)", keep.len()));
    Finished::ok()
}

/// Accept the repo as it is now: the index follows the repo, and the
/// freeze is lifted.
async fn unfreeze(
    d: &Arc<Daemon>,
    repo: &Repo,
    b: &dyn BorgBackend,
    run: &str,
    stop: &mut Stop,
) -> Finished {
    step!(reconcile(d, repo, b, None, run, stop).await);
    d.unfreeze(&repo.name);
    d.log(run, "repo unfrozen; the index now matches the repo");
    Finished::ok()
}

/// Copy a borg 1 repo's archives into this borg 2 repo: create it from the
/// old repo's key material if it doesn't exist, then `transfer` (which
/// only copies what is missing, so it can be run again).
type Env = Vec<(String, String)>;

/// The `repo-create` and `transfer` arguments for filling `repo` (borg 2)
/// from `src` (borg 1), and the environment both need to read `src`.
fn migrate_commands(
    repo: &Repo,
    src: &Repo,
    b: &dyn BorgBackend,
) -> Result<(Vec<String>, Vec<String>, Env), String> {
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

async fn migrate(
    d: &Arc<Daemon>,
    repo: &Repo,
    src: &Repo,
    b: &dyn BorgBackend,
    run: &str,
    stop: &mut Stop,
) -> Finished {
    if let Err(e) = check_remote_version(repo, b).await {
        return Finished::failed(e);
    }
    let (create, transfer, extra) = match migrate_commands(repo, src, b) {
        Ok(c) => c,
        Err(e) => return Finished::failed(e),
    };

    if let RepoLocation::Local { path } = &repo.location
        && let Some(parent) = path.parent()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let listed = step!(server_borg(d, repo, b, b.list_args(), run, stop).await);
    if !listed.ok() {
        if listed
            .last_error
            .as_deref()
            .is_some_and(|e| b.is_missing_repo_error(e))
        {
            d.log(
                run,
                format!("creating {} from {}'s key material", repo.name, src.name),
            );
            let r = step!(server_borg_with(d, repo, b, create, extra.clone(), run, stop).await);
            if !r.ok() {
                return Finished::failed(r.error("repo-create"));
            }
        } else {
            return Finished::failed(listed.error("listing the target"));
        }
    }
    d.log(
        run,
        format!(
            "transferring archives from {} (borg 1) to {}",
            src.name, repo.name
        ),
    );
    let r = step!(server_borg_with(d, repo, b, transfer, extra, run, stop).await);
    if !r.ok() {
        return Finished::failed(r.error("transfer"));
    }
    step!(reconcile(d, repo, b, None, run, stop).await);
    Finished::ok()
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
        let Ok(b) = borg::backend(repo) else { continue };
        if !has_lock(path) {
            continue;
        }
        let mut stop = d.stop_for_shutdown();
        match server_borg(d, repo, b.as_ref(), b.break_lock_args(), "", &mut stop).await {
            Ok(Ok(r)) if r.ok() => info!(repo = %repo.name, "cleared a stale borg lock"),
            Ok(Ok(r)) => warn!(repo = %repo.name, "{}", r.error("break-lock")),
            Ok(Err(e)) => warn!(repo = %repo.name, "break-lock: {e}"),
            Err(_) => return,
        }
    }
}

fn has_lock(repo: &std::path::Path) -> bool {
    repo.join("lock.exclusive").exists() || repo.join("lock.roster").exists()
}
