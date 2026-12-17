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
use crate::daemon::{Daemon, NO_RUN, fmt_time, now};
use crate::db::RepoState;
use crate::index;
use crate::ipc::{RunKind, RunStatus};
use crate::job::{self, Finished, JobError, STOP_GRACE, Stop};
use crate::paths;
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
    /// Prune the host's archives (no compact: see `Verify`).
    Prune,
    /// A verify, then the compact (`msg compact`).
    Compact,
    Check,
    /// `check --verify-data`; if it passes, a compact in the same job.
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
        Op::Compact => {
            d.log(
                run,
                "a compact runs only straight after a passing verify, so verifying first",
            );
            verify_and_compact(d, repo, run, stop).await?
        }
        Op::Check => check(d, repo, false, run, stop).await?,
        Op::Verify => verify_and_compact(d, repo, run, stop).await?,
        Op::Repair { verify_data } => repair(d, repo, verify_data, run, stop).await?,
        Op::Reindex => reindex(d, repo, run, stop).await?,
        Op::Unfreeze => {
            // Accept the repo as it is: its archives, and its key (if it
            // opens with the passphrase, which the listing just showed).
            reconcile(d, repo, None, run, stop).await?;
            if let Some(key) = export_key(d, repo, run, stop).await? {
                save_key(d, repo, &key, run)?;
            }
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
    let wrong_passphrase =
        (listed.last_error.as_deref()).is_some_and(borg::is_wrong_passphrase_error);
    if listed.ok() || wrong_passphrase {
        d.log(run, format!("repo {} already exists at {url}", repo.name));
        // Before any client gets to it: keep a copy of its key, or check
        // that it still has the one borg-cube kept.
        match saved_key(&repo.name)? {
            Some(_) => check_key(d, repo, &format!("init {run}"), run, stop).await?,
            None => match export_key(d, repo, run, stop).await? {
                Some(key) => save_key(d, repo, &key, run)?,
                None => d.log(
                    run,
                    "the repo has no key to keep a copy of (not encrypted, or a keyfile repo)",
                ),
            },
        }
        let listed = listed.require("opening the repo")?;
        // Adopting a repo borg-cube has no index of yet: what's there now
        // is where the tamper check starts from.
        if d.db.archive_count(&repo.name)? == 0 {
            let keep: Vec<_> = borg::parse_archives(&listed.stdout)
                .map_err(|e| format!("listing archives: {e}"))?
                .into_iter()
                .filter(|a| !borg::is_checkpoint(&a.name))
                .collect();
            if !keep.is_empty() {
                d.db.apply_archives(&repo.name, &keep, &[])?;
                d.log(
                    run,
                    format!("index: adopted the repo's {} archive(s)", keep.len()),
                );
            }
        }
        return Ok(());
    }
    if !listed
        .last_error
        .as_deref()
        .is_some_and(borg::is_missing_repo_error)
    {
        return Err(listed.error("looking for the repo").into());
    }
    let archives = d.db.archive_count(&repo.name)?;
    let key = saved_key(&repo.name)?.is_some();
    if auto {
        // A repo borg-cube has known doesn't come back as a fresh, empty
        // one on its own: a lost disk, a wrong remote path or a reset
        // account needs a human.
        if archives > 0 || key {
            return Err(format!(
                "repo {} is gone from {url}, but borg-cube knew it ({archives} archive(s) in \
                 the index{}). Check the disk or the vault's path. To start a new, empty repo \
                 instead, run `borg-cube msg init {} {}`",
                repo.name,
                if key { ", a saved key" } else { "" },
                repo.host,
                repo.vault
            )
            .into());
        }
        if let RepoLocation::Local { path } = &repo.location
            && let Some(root) = path.parent()
        {
            refuse_empty_volume(root, &repo.host, &repo.vault)?;
        }
    }
    d.log(run, format!("creating repo at {url}"));
    server_borg(d, repo, borg::init_args(), run, stop)
        .await?
        .require("init")?;
    // A new repo: whatever the index held under this name is stale.
    if archives > 0 {
        d.log(
            run,
            format!("index: dropped the {archives} archive(s) of the repo that was here"),
        );
    }
    d.db.clear_archives(&repo.name)?;
    match export_key(d, repo, run, stop).await? {
        Some(key) => save_key(d, repo, &key, run)?,
        None => return Err("init: the new repo has no key to export".to_string().into()),
    }
    d.log(
        run,
        format!(
            "repo created (repokey: the key is in the repo, protected by the passphrase). \
             Keep the key and the passphrase outside this server: the repo can't be read \
             without both (`borg-cube msg key-export {} {}`)",
            repo.host, repo.vault
        ),
    );
    Ok(())
}

/// The daemon's lock file in a local vault root (see `daemon::lock_volumes`).
pub const VAULT_LOCK: &str = ".borg-cube.lock";

/// An empty repos volume is most likely a disk that didn't mount (a
/// mounted ext4 has `lost+found`): don't create a fresh repo in it. The
/// daemon's own lock file doesn't count.
fn refuse_empty_volume(dir: &std::path::Path, host: &str, vault: &str) -> Result<(), String> {
    let empty = std::fs::read_dir(dir).map_or(true, |mut e| {
        e.all(|f| f.is_ok_and(|f| f.file_name() == VAULT_LOCK))
    });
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

/// Why prune and compact must wait, if the last check or verify failed:
/// compact rewrites segments around the damage. A passing check clears a
/// failed check; a failed verify takes a passing verify.
fn damage_refusal(repo: &Repo, what: &str, st: &RepoState) -> Option<String> {
    let (failed, again) = if st.last_verify_ok == Some(false) {
        ("verify", format!("msg verify {} {}", repo.host, repo.vault))
    } else if st.last_check_ok == Some(false) {
        ("check", format!("msg check {} {}", repo.host, repo.vault))
    } else {
        return None;
    };
    Some(format!(
        "repo {} failed its last {failed}, so no {what} (backups still run). Find the cause \
         first (memtest, smartctl, dmesg), then run `borg-cube {again}`, or repair it: \
         `borg-cube msg repair {} {} --yes{}`",
        repo.name,
        repo.host,
        repo.vault,
        if failed == "verify" {
            " --verify-data"
        } else {
            ""
        }
    ))
}

fn refuse_if_damaged(d: &Daemon, repo: &Repo, what: &str) -> Result<(), String> {
    match damage_refusal(repo, what, &d.db.repo_state(&repo.name)?) {
        Some(e) => Err(e),
        None => Ok(()),
    }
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

/// What the tamper check vets: a client job that had the repo, or the
/// state of the repo before borg-cube deletes anything itself.
pub struct Tamper<'a> {
    /// The job, for the freeze reason ("create 5-001 from laptop").
    pub after: &'a str,
    /// The archive the job's create reported making (not yet recorded
    /// with its run).
    pub made: Option<&'a str>,
}

/// List the repo and update the index. With `tamper`, the tamper check:
/// archives that vanished, new archives no borg-cube create reported, and
/// archives dated in the future freeze the repo and fail the step (the
/// vanished ones stay in the index as evidence; the unexpected ones stay
/// out of it). Without it, the index follows the repo (borg-cube just
/// pruned or repaired it itself, or a human unfroze it).
pub async fn reconcile(
    d: &Arc<Daemon>,
    repo: &Repo,
    tamper: Option<Tamper<'_>>,
    run: &str,
    stop: &mut Stop,
) -> Result<(), JobError> {
    let r = server_borg(d, repo, borg::list_args(), run, stop).await?;
    // With a kept key, `check_key` has already told a replaced key from a
    // wrong passphrase secret; without one, assume the worst.
    if let Some(t) = &tamper
        && (r.last_error.as_deref()).is_some_and(borg::is_wrong_passphrase_error)
        && saved_key(&repo.name)?.is_none()
    {
        let reason = format!(
            "the repo no longer opens with its passphrase, found after {}: a client may have \
             replaced its key. {}",
            t.after,
            key_restore_hint(repo)
        );
        return Err(freeze(d, repo, run, reason));
    }
    let r = r.require("listing archives")?;
    let listed = borg::parse_archives(&r.stdout).map_err(|e| format!("listing archives: {e}"))?;
    let indexed = d.db.archives(&repo.name)?;
    let diff = index::diff(&indexed, &listed, borg::is_checkpoint);
    let in_repo = (listed.iter())
        .filter(|a| !borg::is_checkpoint(&a.name))
        .count();
    let Some(t) = tamper else {
        let drop: Vec<String> = diff.missing.iter().map(|a| a.id.clone()).collect();
        d.db.apply_archives(&repo.name, &diff.new, &drop)?;
        d.log(
            run,
            format!(
                "index: {in_repo} archive(s) in the repo, {} new, {} gone",
                diff.new.len(),
                drop.len()
            ),
        );
        return Ok(());
    };
    let mut made = d.db.reported_archives(&repo.name)?;
    made.extend(t.made.map(String::from));
    let unexpected = index::unexpected(&diff.new, &made);
    let accepted: Vec<_> = (diff.new.into_iter())
        .filter(|a| !unexpected.contains(a))
        .collect();
    d.db.apply_archives(&repo.name, &accepted, &[])?;
    let found = index::Tampering {
        missing: diff.missing,
        unexpected,
        future: index::future(&listed, now() as i64, borg::start_unix),
    };
    d.log(
        run,
        format!(
            "index: {in_repo} archive(s) in the repo, {} new, {} gone, {} unexpected, {} future-dated",
            accepted.len(),
            found.missing.len(),
            found.unexpected.len(),
            found.future.len()
        ),
    );
    if found.is_empty() {
        return Ok(());
    }
    Err(freeze(d, repo, run, index::freeze_reason(&found, t.after)))
}

/// Freeze the repo; the error stops whatever step found the reason, even
/// if the freeze couldn't be recorded.
fn freeze(d: &Daemon, repo: &Repo, run: &str, reason: String) -> JobError {
    d.freeze(&repo.name, &reason);
    d.log(run, format!("REPO FROZEN: {reason}"));
    JobError::Failed(format!("repo {} is frozen: {reason}", repo.name))
}

// ---------------------------------------------------------------- keys

/// Where borg-cube keeps its copy of a repo's key.
pub fn key_file(repo: &str) -> std::path::PathBuf {
    paths::keys_dir().join(format!("{repo}.key"))
}

/// borg-cube's copy of the repo's key, if it has one.
pub fn saved_key(repo: &str) -> Result<Option<String>, String> {
    let p = key_file(repo);
    match std::fs::read_to_string(&p) {
        Ok(k) => Ok(Some(k)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", p.display())),
    }
}

/// Keep `key` as the repo's key. A different one kept before is renamed
/// (`<repo>.key.<time>`), never deleted.
fn save_key(d: &Daemon, repo: &Repo, key: &str, run: &str) -> Result<(), String> {
    let p = key_file(&repo.name);
    let io = |e: std::io::Error| format!("{}: {e}", p.display());
    secrets::ensure_private_dir(&paths::keys_dir())?;
    match saved_key(&repo.name)? {
        Some(old) if old == key => return Ok(()),
        Some(_) => {
            let aside = p.with_extension(format!("key.{}", fmt_time(now()).replace(':', "-")));
            std::fs::rename(&p, &aside).map_err(io)?;
            d.log(
                run,
                format!("kept the previous copy of the key as {}", aside.display()),
            );
        }
        None => {}
    }
    let tmp = p.with_extension("key.new");
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(io)?;
        f.write_all(key.as_bytes()).map_err(io)?;
        f.sync_all().map_err(io)?;
    }
    std::fs::rename(&tmp, &p).map_err(io)?;
    d.log(
        run,
        format!("saved a copy of the repo key: {}", p.display()),
    );
    Ok(())
}

/// The repo's key as `key export` prints it; None if the repo has none
/// (not encrypted, or a keyfile repo).
async fn export_key(
    d: &Arc<Daemon>,
    repo: &Repo,
    run: &str,
    stop: &mut Stop,
) -> Result<Option<String>, JobError> {
    let r = server_borg(d, repo, borg::key_export_args(), run, stop).await?;
    if !r.ok() {
        d.log(run, r.error("key export"));
        return Ok(None);
    }
    Ok(borg::parse_key_export(&r.stdout))
}

fn key_restore_hint(repo: &Repo) -> String {
    format!(
        "borg-cube's copy of the key is {}; after looking at the client, put it back with \
         `borg key import` (README, \"Recovery\"), then `borg-cube msg unfreeze {} {}`",
        key_file(&repo.name).display(),
        repo.host,
        repo.vault
    )
}

/// Does the repo still have the key borg-cube kept? A client with the
/// passphrase can rewrite it through its tunnel (append-only doesn't stop
/// that); a different key freezes the repo.
pub async fn check_key(
    d: &Arc<Daemon>,
    repo: &Repo,
    after: &str,
    run: &str,
    stop: &mut Stop,
) -> Result<(), JobError> {
    let Some(saved) = saved_key(&repo.name)? else {
        d.log(
            run,
            "no copy of the repo key to compare with (it is kept when the daemon checks the \
             repo at start)",
        );
        return Ok(());
    };
    let now = export_key(d, repo, run, stop).await?;
    if now.as_deref() == Some(saved.as_str()) {
        return Ok(());
    }
    let reason = format!(
        "the repo's key changed, found after {after}: it is not the copy borg-cube kept, so a \
         client may have replaced it. {}",
        key_restore_hint(repo)
    );
    Err(freeze(d, repo, run, reason))
}

async fn prune(
    d: &Arc<Daemon>,
    repo: &Repo,
    run: &str,
    stop: &mut Stop,
) -> Result<RunStatus, JobError> {
    refuse_if_damaged(d, repo, "prune")?;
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
    // No compact: until one, anything deleted (by prune, or by a client
    // that got past the tamper check) can still be rolled back.
    reconcile(d, repo, None, run, stop).await?;
    Ok(status)
}

/// Before borg-cube deletes anything itself (or rebuilds the index): refuse
/// a frozen repo, and run the tamper check, so nothing a client did since
/// the last one is made permanent or forgotten.
async fn before_deleting(
    d: &Arc<Daemon>,
    repo: &Repo,
    what: &str,
    run: &str,
    stop: &mut Stop,
) -> Result<(), JobError> {
    refuse_if_frozen(d, repo, what)?;
    let after = format!("{what} {run}");
    check_key(d, repo, &after, run, stop).await?;
    let t = Tamper {
        after: &after,
        made: None,
    };
    reconcile(d, repo, Some(t), run, stop).await
}

/// A verify, and if it passes, a compact, under the one repo lock. borg 1's
/// append-only mode keeps what a client deleted or overwrote (a client
/// with the passphrase can put new contents under an existing chunk id,
/// which only `--verify-data` sees) until a compact. Compacting straight
/// after a passing verify, with no client in between, never makes damage
/// permanent.
async fn verify_and_compact(
    d: &Arc<Daemon>,
    repo: &Repo,
    run: &str,
    stop: &mut Stop,
) -> Result<(), JobError> {
    check(d, repo, true, run, stop).await?;
    refuse_if_damaged(d, repo, "compact")?;
    before_deleting(d, repo, "compact", run, stop).await?;
    d.log(
        run,
        "verify passed: compacting (frees the space prune released)",
    );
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
    // A tamper check skipped by a cancel or shutdown would otherwise have
    // its evidence wiped here.
    before_deleting(d, repo, "reindex", run, stop).await?;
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

/// At startup nothing of borg-cube's can be using a local repo (the daemon
/// holds the vault's lock file, so no other daemon is running on it), so
/// any lock in one is stale (left by a hard kill). Clearing it here means a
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
    fn a_failed_check_holds_prune_and_compact() {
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
        let st = |check, verify| RepoState {
            last_check_ok: check,
            last_verify_ok: verify,
            ..Default::default()
        };
        assert_eq!(damage_refusal(r, "prune", &st(None, None)), None);
        assert_eq!(
            damage_refusal(r, "prune", &st(Some(true), Some(true))),
            None
        );
        let e = damage_refusal(r, "prune", &st(Some(false), None)).unwrap();
        assert!(e.contains("failed its last check, so no prune"), "{e}");
        assert!(e.contains("`borg-cube msg check h localhost`"), "{e}");
        assert!(e.ends_with("--yes`"), "{e}");
        // A passing check doesn't clear a failed verify.
        let e = damage_refusal(r, "compact", &st(Some(true), Some(false))).unwrap();
        assert!(e.contains("failed its last verify, so no compact"), "{e}");
        assert!(e.ends_with("--yes --verify-data`"), "{e}");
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
        std::fs::write(dir.join(VAULT_LOCK), "").unwrap();
        assert!(
            refuse_empty_volume(&dir, "h", "localhost").is_err(),
            "the lock file doesn't count"
        );
        std::fs::create_dir(dir.join("lost+found")).unwrap();
        assert!(refuse_empty_volume(&dir, "h", "localhost").is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
