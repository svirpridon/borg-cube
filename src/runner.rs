//! One host session: open the master, run each due target's `create` in
//! order, and always tear down on both machines (PLAN.md "The tunnel,
//! exactly" and "Several repos per host").

use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::bootstrap;
use crate::borg::{self, CreateSpec};
use crate::config::{Config, Host, Repo};
use crate::daemon::Daemon;
use crate::ipc::{ArchiveInfo, ArchiveSizes, RunStatus};
use crate::job::{Finished, JobError, Reason, STOP_GRACE, Stop};
use crate::maint;
use crate::paths;
use crate::secrets;
use crate::shell::{join, quote};
use crate::ssh::{Master, Target};
use crate::tunnel::{self, Listener, LogFn};

/// The error of a job whose ssh connection dropped (ssh exits 255).
pub const LINK_LOST: &str = "connection to the client was lost";

/// Each teardown step on the client.
pub const TEARDOWN_STEP: Duration = Duration::from_secs(15);

/// Run a hook on the client over the master. Its output goes to the log.
async fn hook(
    d: &Arc<Daemon>,
    m: &Master,
    run: &str,
    name: &str,
    argv: &[String],
) -> Result<(), String> {
    d.log(run, format!("{name}: {}", join(argv)));
    let out = m
        .run_script(&format!("exec {} </dev/null 2>&1\n", join(argv)))
        .await?;
    for l in String::from_utf8_lossy(&out.stdout).lines() {
        d.log(run, format!("{name}: {l}"));
    }
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{name} failed (exit {})",
            out.status
                .code()
                .map(|c| c.to_string())
                .unwrap_or("signal".into())
        ))
    }
}

/// One host session. Returns the repos that got a successful backup, for
/// the maintenance that follows once the client is released.
pub async fn session(
    d: Arc<Daemon>,
    cfg: Arc<Config>,
    host: Host,
    runs: Vec<(String, String)>,
    mut stop: Stop,
) -> Vec<String> {
    let target = Target::host(&host);
    let first = runs[0].1.clone();
    d.log(
        &first,
        format!(
            "connecting to {}@{}:{}",
            target.user, target.host, target.port
        ),
    );
    let ctl = paths::runtime_dir().join(format!("ctl-{}", host.name));

    let master = match stop.run(Master::open(target, ctl)).await {
        Ok(m) => m,
        Err(e) => {
            for (_, run) in &runs {
                d.log(run, e.to_string());
                d.finish(run, e.clone().into());
            }
            return Vec::new();
        }
    };

    let mut succeeded = Vec::new();
    let pre = if host.pre_hook.is_empty() {
        Ok(())
    } else {
        stop.run(hook(&d, &master, &first, "pre_hook", &host.pre_hook))
            .await
    };
    if let Err(e) = pre {
        for (_, run) in &runs {
            d.finish(
                run,
                Finished::failed(format!("{e}; no backup this session")),
            );
        }
    } else {
        for (repo_name, run) in &runs {
            if let Some(r) = stop.now() {
                d.finish(run, Finished::stopped(r));
                continue;
            }
            let Some(repo) = cfg.repos.get(repo_name) else {
                d.finish(run, Finished::failed(format!("no repo {repo_name}")));
                continue;
            };
            let result = locked_create(&d, &master, &host, repo, run, &mut stop).await;
            if result.status.is_success() {
                succeeded.push(repo_name.clone());
            }
            d.finish(run, result);
        }
        if !host.post_hook.is_empty() {
            let last = &runs[runs.len() - 1].1;
            let r = tokio::time::timeout(
                Duration::from_secs(300),
                hook(&d, &master, last, "post_hook", &host.post_hook),
            )
            .await;
            match r {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::warn!(host = %host.name, "{e}"),
                Err(_) => tracing::warn!(host = %host.name, "post_hook timed out"),
            }
        }
    }
    master.close().await;
    succeeded
}

/// One target: wait for the repo, create, then (still holding the repo)
/// compare the repo's archive list with the index.
async fn locked_create(
    d: &Arc<Daemon>,
    m: &Master,
    host: &Host,
    repo: &Repo,
    run: &str,
    stop: &mut Stop,
) -> Finished {
    let what = format!("create {run} from {}", host.name);
    let _guard = match d.lock_repo(&repo.name, &what, run, stop).await {
        Ok(g) => g,
        Err(r) => return Finished::stopped(r),
    };
    d.mark_running(run);
    let mut undo = Undo::default();
    let result = create_steps(d, m, host, repo, run, stop, &mut undo).await;
    let touched = undo.forward.is_some();
    teardown(d, m, run, undo).await;

    // The tamper check (PLAN.md "Split-brain operations"): did anything
    // disappear while the client had the repo?
    if touched && stop.now().is_none() {
        match maint::reconcile(d, repo, Some(&what), run, stop).await {
            Ok(()) => {}
            Err(JobError::Failed(e)) => d.log(run, format!("tamper check: {e}")),
            Err(JobError::Stopped(_)) => d.log(run, "tamper check skipped: stopping"),
        }
        if let Some(a) = &result.archive {
            let info = ArchiveInfo {
                id: a.id.clone(),
                name: a.name.clone(),
                stats: Some(ArchiveSizes {
                    nfiles: a.nfiles,
                    original_size: a.original_size,
                    compressed_size: a.compressed_size,
                    deduplicated_size: a.deduplicated_size,
                }),
                ..Default::default()
            };
            // Only fill in stats for an archive the list already showed.
            if d.db
                .archives(&repo.name)
                .is_ok_and(|v| v.iter().any(|x| x.id == a.id))
            {
                let _ = d.db.apply_archives(&repo.name, &[info], &[]);
            }
        }
    }
    result
}

/// What teardown has to undo. Filled in as each step succeeds.
#[derive(Default)]
pub struct Undo {
    pub dir: Option<String>,
    pub forward: Option<(String, std::path::PathBuf)>,
    pub listener: Option<Listener>,
}

/// What a job's bootstrap needs once the tunnel is up.
pub struct Tunnel {
    pub dir: String,
    pub url: String,
    pub preflight: bootstrap::Preflight,
}

/// Steps 2–4 for one job: preflight, the listener and the forward. Each
/// piece is recorded in `undo` as soon as it exists.
#[allow(clippy::too_many_arguments)]
pub async fn open_tunnel(
    d: &Arc<Daemon>,
    m: &Master,
    host: &Host,
    borg_command: &[String],
    repo: &Repo,
    run: &str,
    stop: &mut Stop,
    undo: &mut Undo,
) -> Result<Tunnel, JobError> {
    let backend = borg::backend(repo);
    stop.run(maint::check_remote_version(repo)).await?;

    // 2. Preflight.
    let out = stop
        .run(m.run_script(&bootstrap::preflight_script(borg_command)))
        .await?;
    let p = bootstrap::parse_preflight(&String::from_utf8_lossy(&out.stdout));
    undo.dir = p.dir.clone();
    d.log(
        run,
        format!(
            "preflight: {} on {}{}",
            p.borg_version,
            p.uname,
            if p.socat { "" } else { ", no socat" }
        ),
    );
    let Some(dir) = p.dir.clone() else {
        return Err(JobError::Failed(format!(
            "preflight on {} failed: {}",
            host.ssh.host,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    };
    if let Err(e) = backend.check_version(&p.borg_version) {
        return Err(JobError::Failed(format!("{}: {e}", host.name)));
    }
    if !p.socat {
        return Err(JobError::Failed(format!(
            "{}: socat isn't installed on the client (borg-cube needs it next to borg)",
            host.name
        )));
    }

    // 3. Listener.
    let sock = paths::runtime_dir().join(format!("job-{run}.sock"));
    let argv = tunnel::serve_argv(repo, backend);
    let dd = d.clone();
    let runid = run.to_string();
    let log: LogFn = Arc::new(move |l| dd.log(&runid, l));
    match Listener::start(sock.clone(), argv, log) {
        Ok(l) => undo.listener = Some(l),
        Err(e) => {
            return Err(JobError::Failed(format!(
                "listener {}: {e}",
                sock.display()
            )));
        }
    }

    // 4. Forward.
    let remote_sock = format!("{dir}/s.sock");
    m.forward(&remote_sock, &sock).await?;
    undo.forward = Some((remote_sock, sock));

    Ok(Tunnel {
        dir,
        url: backend.client_repo_url(&repo.serve_path()),
        preflight: p,
    })
}

/// A bootstrap running on the client: borg's pid (for signals), and the
/// tasks collecting its stdout and logging its stderr.
pub struct JobProc {
    pub child: tokio::process::Child,
    pub pid: Arc<Mutex<Option<u32>>>,
    stdout: tokio::task::JoinHandle<String>,
    stderr: tokio::task::JoinHandle<Option<String>>,
}

impl JobProc {
    /// Wait for the end; returns (exit code, stdout, last error line).
    pub async fn finish(mut self) -> (Option<i32>, String, Option<String>) {
        let code = self.child.wait().await.ok().and_then(|s| s.code());
        (
            code,
            self.stdout.await.unwrap_or_default(),
            self.stderr.await.unwrap_or_default(),
        )
    }
}

/// Step 5: run the bootstrap script over the master.
pub async fn spawn_job(
    d: &Arc<Daemon>,
    m: &Master,
    run: &str,
    repo: &Repo,
    script: String,
) -> Result<JobProc, Finished> {
    let mut child = m
        .shell()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Finished::failed(format!("cannot run ssh: {e}")))?;
    let mut stdin = child.stdin.take().expect("piped");
    let write = stdin.write_all(script.as_bytes()).await;
    drop(stdin);
    drop(script);
    write.map_err(|e| Finished::failed(format!("sending the bootstrap: {e}")))?;

    let pid: Arc<Mutex<Option<u32>>> = Arc::default();
    let stdout = {
        let pid = pid.clone();
        let out = child.stdout.take().expect("piped");
        tokio::spawn(async move {
            let mut rest = String::new();
            let mut lines = BufReader::new(out).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                if let Some(n) = l.strip_prefix("borg-cube-pid ") {
                    *pid.lock().expect("lock") = n.trim().parse().ok();
                } else {
                    rest.push_str(&l);
                    rest.push('\n');
                }
            }
            rest
        })
    };
    let stderr = maint::log_borg_stderr(
        d,
        run,
        borg::backend(repo),
        child.stderr.take().expect("piped"),
    );
    Ok(JobProc {
        child,
        pid,
        stdout,
        stderr,
    })
}

/// Ask the client's borg to stop: SIGINT to its process group, so
/// wrappers like sudo or systemd-inhibit pass it on. It gets STOP_GRACE to
/// checkpoint (create) or unmount (mount) before the session is closed.
pub async fn interrupt(d: &Arc<Daemon>, m: &Master, run: &str, job: &mut JobProc, why: &str) {
    let p = *job.pid.lock().expect("lock");
    d.log(run, format!("{why}: sending SIGINT to borg on the client"));
    if let Some(p) = p {
        let _ = tokio::time::timeout(
            TEARDOWN_STEP,
            m.run_script(&format!(
                "kill -INT -- -{p} 2>/dev/null || kill -INT {p} 2>/dev/null\n"
            )),
        )
        .await;
    }
    if tokio::time::timeout(STOP_GRACE, job.child.wait())
        .await
        .is_err()
    {
        d.log(run, "borg did not stop in time; closing the session");
        let _ = job.child.kill().await;
    }
}

/// How a client job ended.
pub struct Ended {
    /// Set when it was stopped (cancel or shutdown) rather than finishing.
    pub reason: Option<Reason>,
    pub code: Option<i32>,
    pub stdout: String,
    pub last_error: Option<String>,
}

impl Ended {
    /// The run's result when borg didn't get to finish: stopped, or the
    /// ssh link dropped (ssh exits 255, or dies by a signal).
    pub fn cut_short(&self) -> Option<Finished> {
        let f = match self.reason {
            Some(r) => Finished::stopped(r),
            None if self.code == Some(255) || self.code.is_none() => Finished {
                status: RunStatus::Interrupted,
                error: Some(LINK_LOST.into()),
                ..Finished::ok()
            },
            None => return None,
        };
        Some(Finished {
            exit_code: self.code,
            ..f
        })
    }
}

/// Wait for a client job; on a stop, interrupt it first.
pub async fn wait_job(
    d: &Arc<Daemon>,
    m: &Master,
    run: &str,
    mut job: JobProc,
    stop: &mut Stop,
) -> Ended {
    let reason = tokio::select! {
        _ = job.child.wait() => None,
        r = stop.stopped() => Some(r),
    };
    if let Some(r) = reason {
        interrupt(d, m, run, &mut job, r.text()).await;
    }
    let (code, stdout, last_error) = job.finish().await;
    Ended {
        reason,
        code,
        stdout,
        last_error,
    }
}

async fn create_steps(
    d: &Arc<Daemon>,
    m: &Master,
    host: &Host,
    repo: &Repo,
    run: &str,
    stop: &mut Stop,
    undo: &mut Undo,
) -> Finished {
    let backend = borg::backend(repo);
    let t = match open_tunnel(d, m, host, &host.borg_command, repo, run, stop, undo).await {
        Ok(t) => t,
        Err(e) => return e.into(),
    };
    let passphrase = match secrets::passphrase(&repo.name) {
        Ok(p) => p,
        Err(e) => return Finished::failed(e),
    };

    // 5. Bootstrap + create.
    let mut argv = host.borg_command.clone();
    argv.extend(backend.create_args(&CreateSpec {
        host: &host.name,
        sources: &host.sources,
        exclude: &host.exclude,
        compression: &repo.compression,
    }));
    let script = bootstrap::job_script(&bootstrap::Job {
        dir: &t.dir,
        passphrase: &passphrase,
        repo_url: &t.url,
        pre: &[],
        argv: &argv,
    });
    drop(passphrase);
    d.log(run, format!("borg create -> {} ({})", repo.name, t.url));

    let job = match spawn_job(d, m, run, repo, script).await {
        Ok(j) => j,
        Err(f) => return f,
    };
    let ended = wait_job(d, m, run, job, stop).await;
    // A checkpoint may have been saved even when it was cut short.
    let archive = backend.parse_create_stats(&ended.stdout);
    if let Some(f) = ended.cut_short() {
        return Finished { archive, ..f };
    }
    let Ended {
        code, last_error, ..
    } = ended;
    let status = backend.outcome(code);
    let error = match status {
        RunStatus::Failed => Some(format!(
            "borg create failed (exit {}){}{}",
            code.unwrap_or(-1),
            last_error
                .as_ref()
                .map(|e| format!(": {e}"))
                .unwrap_or_default(),
            if last_error
                .as_deref()
                .is_some_and(|e| backend.is_missing_repo_error(e))
            {
                match d.db.repo_state(&repo.name, crate::daemon::now()) {
                    Ok(s) if s.exists_since.is_some() => {
                        format!(" ({})", crate::maint::missing_known_repo(repo))
                    }
                    _ => format!(
                        " (borg-cube creates new repos when the config loads: see that \
                         init run's log, or run `borg-cube msg init {}`)",
                        repo.name
                    ),
                }
            } else {
                String::new()
            }
        )),
        RunStatus::Interrupted => Some(format!("borg was killed (exit {})", code.unwrap_or(-1))),
        _ => None,
    };
    if let Some(a) = &archive {
        d.log(
            run,
            format!(
                "archive {}: {} files, {} original, {} deduplicated",
                a.name, a.nfiles, a.original_size, a.deduplicated_size
            ),
        );
    }
    Finished {
        status,
        exit_code: code,
        error,
        archive,
    }
}

/// Step 6: undo whatever was set up, in reverse. Runs on every exit path.
pub async fn teardown(d: &Arc<Daemon>, m: &Master, run: &str, undo: Undo) {
    if let Some((remote, local)) = &undo.forward
        && let Err(e) = tokio::time::timeout(TEARDOWN_STEP, m.cancel_forward(remote, local))
            .await
            .unwrap_or_else(|_| Err("timed out".into()))
    {
        d.log(run, format!("teardown: cancel forward: {e}"));
    }
    if let Some(dir) = &undo.dir {
        let r = tokio::time::timeout(
            TEARDOWN_STEP,
            m.run_script(&format!("rm -rf -- {}\n", quote(dir))),
        )
        .await;
        match r {
            Ok(Ok(o)) if o.status.success() => {}
            Ok(Ok(o)) => d.log(
                run,
                format!(
                    "teardown: rm {dir}: {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                ),
            ),
            Ok(Err(e)) => d.log(run, format!("teardown: rm {dir}: {e}")),
            Err(_) => d.log(run, format!("teardown: rm {dir}: timed out")),
        }
    }
    if let Some(l) = undo.listener {
        l.stop().await;
    }
    d.log(run, "teardown done");
}
