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

use crate::borg;
use crate::config::{Config, Repo, RepoLocation};
use crate::daemon::{Daemon, NO_RUN, now};
use crate::db::RepoState;
use crate::index;
use crate::ipc::{RunKind, RunStatus};
use crate::job::{self, Finished, JobError, STOP_GRACE, Stop};
use crate::secrets;
use crate::shell::join;

/// A repo job, as queued by the CLI, the UI, a session or the scheduler.
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    /// `msg init`: create the repo, or adopt it if it's already there.
    Init,
    /// Queued by the daemon for each repo in the config: like `Init`, but
    /// a local repo is only created if the repos volume already holds
    /// something (ext4's `lost+found`, other repos), so an unmounted disk
    /// doesn't get a fresh empty repo.
    AutoInit,
    /// Prune the host's archives, then compact.
    Prune,
    Compact,
    Check,
    /// `check --verify-data`.
    Verify,
    /// `check --repair`, then a check (or verify).
    Repair {
        verify_data: bool,
    },
    Reindex,
    Unfreeze,
    BreakLock,
}

impl Op {
    pub fn kind(&self) -> RunKind {
        match self {
            Op::Init | Op::AutoInit => RunKind::Init,
            Op::Prune => RunKind::Prune,
            Op::Compact => RunKind::Compact,
            Op::Check => RunKind::Check,
            Op::Verify => RunKind::Verify,
            Op::Repair { .. } => RunKind::Repair,
            Op::Reindex => RunKind::Reindex,
            Op::Unfreeze => RunKind::Unfreeze,
            Op::BreakLock => RunKind::BreakLock,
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
        job::exit_error(what, self.code, self.last_error.as_deref())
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
    let env = borg::server_env(repo, &secrets::passphrase(&repo.host)?, &args);
    // The command line holds no secret (the passphrase is in the env).
    d.log(
        run,
        format!(
            "server$ {} {}   [repo {}]",
            borg::BINARY,
            join(&args),
            borg::server_repo_url(repo)
        ),
    );
    let mut cmd = Command::new(borg::BINARY);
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
        .map_err(|e| format!("cannot run {}: {e}", borg::BINARY))?;
    let pid = child.id();
    let mut out = child.stdout.take().expect("piped");
    let stdout = tokio::spawn(async move {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s).await;
        s
    });
    let stderr = log_borg_stderr(d, run, child.stderr.take().expect("piped"));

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
    d.log(run, format!("server borg: {}", job::exit_text(code)));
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
    stderr: impl AsyncRead + Unpin + Send + 'static,
) -> JoinHandle<Option<String>> {
    let d = d.clone();
    let run = run.to_string();
    tokio::spawn(async move {
        let mut last_error = None;
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            if let Some(ll) = borg::parse_log_line(&l) {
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

/// Run a repo job: wait for the repo, then do it.
pub async fn execute(d: &Arc<Daemon>, repo: &Repo, op: Op, run: &str, stop: &mut Stop) -> Finished {
    match op_steps(d, repo, op, run, stop).await {
        Ok(status) => Finished {
            status,
            ..Finished::ok()
        },
        Err(e) => e.into(),
    }
}

async fn op_steps(
    d: &Arc<Daemon>,
    repo: &Repo,
    op: Op,
    run: &str,
    stop: &mut Stop,
) -> Result<RunStatus, JobError> {
    let what = format!("{} {run}", op.kind());
    let _guard = d.lock_repo(&repo.name, &what, run, stop).await?;
    match op {
        Op::Init | Op::AutoInit => init(d, repo, op == Op::AutoInit, run, stop).await?,
        Op::Prune => return prune(d, repo, run, stop).await,
        Op::Compact => compact(d, repo, run, stop).await?,
        Op::Check => check(d, repo, false, run, stop).await?,
        Op::Verify => check(d, repo, true, run, stop).await?,
        Op::Repair { verify_data } => repair(d, repo, verify_data, run, stop).await?,
        Op::Reindex => reindex(d, repo, run, stop).await?,
        Op::Unfreeze => {
            reconcile(d, repo, None, run, stop).await?;
            d.unfreeze(&repo.name);
            d.log(run, "repo unfrozen; the index now matches the repo");
        }
        Op::BreakLock => {
            server_borg(d, repo, borg::break_lock_args(), run, stop)
                .await?
                .require("break-lock")?;
        }
    }
    Ok(RunStatus::Succeeded)
}

/// Create the repo, or adopt it if it's there. `auto` (the daemon's own
/// init) refuses to create a local repo on an empty repos volume.
async fn init(
    d: &Arc<Daemon>,
    repo: &Repo,
    auto: bool,
    run: &str,
    stop: &mut Stop,
) -> Result<(), JobError> {
    let url = borg::server_repo_url(repo);
    let listed = server_borg(d, repo, borg::list_args(), run, stop).await?;
    if listed.ok() {
        d.log(run, format!("repo {} already exists at {url}", repo.name));
        return Ok(());
    }
    if !listed
        .last_error
        .as_deref()
        .is_some_and(borg::is_missing_repo_error)
    {
        return Err(listed.error("looking for the repo").into());
    }
    if auto
        && let RepoLocation::Local { path } = &repo.location
        && let Some(root) = path.parent()
    {
        refuse_empty_volume(root, &repo.host, &repo.vault)?;
    }
    d.log(run, format!("creating repo at {url}"));
    server_borg(d, repo, borg::init_args(), run, stop)
        .await?
        .require("init")?;
    // A new repo: whatever the index held under this name is stale.
    d.db.clear_archives(&repo.name)?;
    d.log(
        run,
        "repo created (repokey: the key is in the repo, protected by the passphrase; \
         keep a copy of the passphrase outside this server)",
    );
    Ok(())
}

/// An empty repos volume is most likely a disk that didn't mount (a
/// mounted ext4 has `lost+found`): don't create a fresh repo in it.
fn refuse_empty_volume(dir: &std::path::Path, host: &str, vault: &str) -> Result<(), String> {
    let empty = std::fs::read_dir(dir).map_or(true, |mut e| e.next().is_none());
    if empty {
        return Err(format!(
            "not creating repo {}: {} is empty or missing, so its disk may not be mounted. \
             If it really is a new, empty volume, run `borg-cube msg init {host} {vault}`",
            crate::config::repo_id(host, vault),
            dir.display(),
        ));
    }
    Ok(())
}

fn refuse_if_frozen(d: &Daemon, repo: &Repo, what: &str) -> Result<(), String> {
    match d.db.repo_state(&repo.name)?.frozen {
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
    let r = server_borg(d, repo, borg::list_args(), run, stop)
        .await?
        .require("listing archives")?;
    let listed = borg::parse_archives(&r.stdout).map_err(|e| format!("listing archives: {e}"))?;
    let indexed = d.db.archives(&repo.name)?;
    let diff = index::diff(&indexed, &listed, borg::is_checkpoint);
    let drop: Vec<String> = match tamper_after {
        Some(_) => Vec::new(),
        None => diff.missing.iter().map(|a| a.id.clone()).collect(),
    };
    d.db.apply_archives(&repo.name, &diff.new, &drop)?;
    d.log(
        run,
        format!(
            "index: {} archive(s) in the repo, {} new, {} gone",
            listed
                .iter()
                .filter(|a| !borg::is_checkpoint(&a.name))
                .count(),
            diff.new.len(),
            diff.missing.len()
        ),
    );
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
    run: &str,
    stop: &mut Stop,
) -> Result<RunStatus, JobError> {
    before_deleting(d, repo, "prune", run, stop).await?;
    let mut status = RunStatus::Succeeded;
    let host = &repo.host;
    d.log(
        run,
        format!(
            "prune {host}'s archives: keep {}",
            retention_text(&repo.retention)
        ),
    );
    let r = server_borg(d, repo, borg::prune_args(host, &repo.retention), run, stop).await?;
    if r.code == Some(1) {
        status = RunStatus::SucceededWithWarnings;
    } else {
        r.require(&format!("prune of {host}'s archives"))?;
    }
    server_borg(d, repo, borg::compact_args(), run, stop)
        .await?
        .require("compact")?;
    reconcile(d, repo, None, run, stop).await?;
    Ok(status)
}

/// Before borg-cube deletes anything itself: refuse a frozen repo, and make
/// sure nothing vanished since the index was last brought up to date (that
/// freezes it too).
async fn before_deleting(
    d: &Arc<Daemon>,
    repo: &Repo,
    what: &str,
    run: &str,
    stop: &mut Stop,
) -> Result<(), JobError> {
    refuse_if_frozen(d, repo, what)?;
    reconcile(d, repo, Some(&format!("{what} {run}")), run, stop).await?;
    refuse_if_frozen(d, repo, what)?;
    Ok(())
}

async fn compact(d: &Arc<Daemon>, repo: &Repo, run: &str, stop: &mut Stop) -> Result<(), JobError> {
    before_deleting(d, repo, "compact", run, stop).await?;
    server_borg(d, repo, borg::compact_args(), run, stop)
        .await?
        .require("compact")?;
    Ok(())
}

/// `borg check`, or with `verify` also `--verify-data`.
async fn check(
    d: &Arc<Daemon>,
    repo: &Repo,
    verify: bool,
    run: &str,
    stop: &mut Stop,
) -> Result<(), JobError> {
    let what = if verify { "verify" } else { "check" };
    refuse_if_frozen(d, repo, what)?;
    let args = if verify {
        d.log(
            run,
            "decrypting every chunk in the repo (this can take hours)",
        );
        borg::verify_args()
    } else {
        borg::check_args()
    };
    let r = server_borg(d, repo, args, run, stop).await?;
    // A warning from check is not a pass.
    let ok = r.code == Some(0);
    let at = now();
    let recorded = if verify {
        d.db.record_verify(&repo.name, at, ok)
    } else {
        d.db.record_check(&repo.name, at, ok)
    };
    if let Err(e) = recorded {
        warn!("{e}");
    }
    if !ok {
        d.log(
            run,
            format!(
                "if the repo is damaged, find the cause before repairing (memtest, smartctl, \
                 dmesg): a repair on faulty hardware makes it worse. Then: \
                 `borg-cube msg repair {} {} --yes{}`",
                repo.host,
                repo.vault,
                if verify { " --verify-data" } else { "" }
            ),
        );
        return Err(r.error(what).into());
    }
    Ok(())
}

/// Why `msg repair` won't start, if it won't.
pub fn repair_refusal(repo: &Repo, yes: bool, verify_data: bool, st: &RepoState) -> Option<String> {
    let again = format!(
        "borg-cube msg repair {} {} --yes --verify-data",
        repo.host, repo.vault
    );
    if !yes {
        return Some(format!(
            "a repair rewrites the repo and can lose data. If a check found damage, find the \
             cause first (memtest, smartctl, dmesg): repairing on faulty hardware makes it \
             worse. Then run `{}`",
            if verify_data || st.last_verify_ok == Some(false) {
                again
            } else {
                again.replace(" --verify-data", "")
            }
        ));
    }
    if !verify_data && st.last_verify_ok == Some(false) {
        return Some(format!(
            "the last verify of {} failed, and a repair without --verify-data can't find \
             what it found: run `{again}`",
            repo.name
        ));
    }
    None
}

/// `check --repair` after the tamper check, then bring the index up to
/// date (repaired archives get new ids) and check the result.
async fn repair(
    d: &Arc<Daemon>,
    repo: &Repo,
    verify_data: bool,
    run: &str,
    stop: &mut Stop,
) -> Result<(), JobError> {
    // Anything a client deleted must freeze the repo before the repair
    // changes archive ids, or it would vanish into the reindex below.
    before_deleting(d, repo, "repair", run, stop).await?;
    server_borg(d, repo, borg::repair_args(verify_data), run, stop)
        .await?
        .require("repair")?;
    // borg-cube rewrote these archives itself: no tamper check.
    reconcile(d, repo, None, run, stop).await?;
    d.log(run, "repair done; checking the result");
    check(d, repo, verify_data, run, stop).await
}

async fn reindex(d: &Arc<Daemon>, repo: &Repo, run: &str, stop: &mut Stop) -> Result<(), JobError> {
    refuse_if_frozen(d, repo, "reindex (it would erase the evidence)")?;
    d.log(run, "reading every archive's stats (this can take a while)");
    let r = server_borg(d, repo, borg::info_args(), run, stop)
        .await?
        .require("info")?;
    let keep: Vec<_> = borg::parse_archives(&r.stdout)
        .map_err(|e| format!("info: {e}"))?
        .into_iter()
        .filter(|a| !borg::is_checkpoint(&a.name))
        .collect();
    d.db.clear_archives(&repo.name)?;
    d.db.apply_archives(&repo.name, &keep, &[])?;
    d.log(run, format!("index rebuilt: {} archive(s)", keep.len()));
    Ok(())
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
        match server_borg(d, repo, borg::break_lock_args(), NO_RUN, &mut stop)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_needs_yes_and_verify_data_after_a_failed_verify() {
        let c = crate::config::parse(
            r#"
[web]
origin = "https://b.example.com"
[vault.localhost]
path = "/srv/borg"
[backup.h]
vaults   = ["localhost"]
user     = "me"
host_key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKey"
sources  = ["/home"]
"#,
        )
        .unwrap();
        let r = &c.repos["h@localhost"];
        let fine = RepoState::default();
        let bad_verify = RepoState {
            last_verify_ok: Some(false),
            ..Default::default()
        };
        let e = repair_refusal(r, false, false, &fine).unwrap();
        assert!(e.contains("can lose data"), "{e}");
        assert!(
            e.ends_with("`borg-cube msg repair h localhost --yes`"),
            "{e}"
        );
        let e = repair_refusal(r, false, false, &bad_verify).unwrap();
        assert!(e.contains("--yes --verify-data"), "{e}");
        let e = repair_refusal(r, true, false, &bad_verify).unwrap();
        assert!(e.contains("last verify of h@localhost failed"), "{e}");
        assert_eq!(repair_refusal(r, true, false, &fine), None);
        assert_eq!(repair_refusal(r, true, true, &bad_verify), None);
    }

    #[test]
    fn an_empty_volume_is_not_trusted() {
        let dir = std::env::temp_dir().join(format!("bc-vol-{}", std::process::id()));
        assert!(
            refuse_empty_volume(&dir, "h", "localhost")
                .unwrap_err()
                .contains("may not be mounted")
        );
        std::fs::create_dir_all(&dir).unwrap();
        assert!(refuse_empty_volume(&dir, "h", "localhost").is_err());
        std::fs::create_dir(dir.join("lost+found")).unwrap();
        assert!(refuse_empty_volume(&dir, "h", "localhost").is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
