//! A job that runs borg on the client through the tunnel (PLAN.md "The
//! tunnel, exactly", steps 2–6): what create, mount and restore share.

use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::bootstrap;
use crate::borg;
use crate::config::{Host, Repo};
use crate::daemon::Daemon;
use crate::ipc::RunStatus;
use crate::job::{self, Finished, JobError, Reason, STOP_GRACE, Stop, within};
use crate::maint;
use crate::paths;
use crate::secrets;
use crate::shell::{join, quote};
use crate::ssh::{Master, Target};
use crate::tunnel::{Listener, LogFn};

/// The error of a job whose ssh connection dropped (ssh exits 255).
pub const LINK_LOST: &str = "connection to the client was lost";

/// Each teardown step on the client.
pub const TEARDOWN_STEP: Duration = Duration::from_secs(15);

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
            host.host,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    };
    if let Err(e) = borg::check_version(&p.borg_version) {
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
    let argv = borg::serve_argv(repo);
    d.log(
        run,
        format!("listener runs per connection: {}", join(&argv)),
    );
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
        url: borg::client_repo_url(&repo.serve_path()),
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
    /// For logging the exit.
    d: Arc<Daemon>,
    run: String,
}

impl JobProc {
    /// Wait for the end; returns (exit code, stdout, last error line).
    pub async fn finish(mut self) -> (Option<i32>, String, Option<String>) {
        let code = self.child.wait().await.ok().and_then(|s| s.code());
        // ssh passes on borg's exit code; 255 is ssh's own (link lost).
        self.d
            .log(&self.run, format!("client borg: {}", job::exit_text(code)));
        (
            code,
            self.stdout.await.unwrap_or_default(),
            self.stderr.await.unwrap_or_default(),
        )
    }
}

/// Step 5: the bootstrap for `argv` (after the `pre` shell lines), with
/// the repo's passphrase, run over the master.
pub async fn launch(
    d: &Arc<Daemon>,
    m: &Master,
    repo: &Repo,
    t: &Tunnel,
    argv: &[String],
    pre: &[String],
    run: &str,
) -> Result<JobProc, JobError> {
    let script = bootstrap::job_script(&bootstrap::Job {
        dir: &t.dir,
        passphrase: &secrets::passphrase(&repo.host)?,
        repo_url: &t.url,
        pre,
        argv,
    });
    // The pre lines and argv hold no secret; the passphrase is only in an
    // `export` the log leaves out.
    for l in pre {
        d.log(run, format!("client$ {l}"));
    }
    d.log(run, format!("client$ {}   [repo {}]", join(argv), t.url));
    let mut child = m
        .shell()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run ssh: {e}"))?;
    let mut stdin = child.stdin.take().expect("piped");
    let write = stdin.write_all(script.as_bytes()).await;
    drop(stdin); // EOF: sh runs the script
    write.map_err(|e| format!("sending the bootstrap: {e}"))?;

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
    let stderr = maint::log_borg_stderr(d, run, child.stderr.take().expect("piped"));
    Ok(JobProc {
        child,
        pid,
        stdout,
        stderr,
        d: d.clone(),
        run: run.to_string(),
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
    /// ssh link dropped.
    pub fn cut_short(&self) -> Option<Finished> {
        match self.reason {
            Some(r) => Some(Finished {
                exit_code: self.code,
                ..Finished::stopped(r)
            }),
            None => link_lost(self.code),
        }
    }
}

/// The result of a client job whose ssh exited 255 or died by a signal:
/// the connection dropped, so it's interrupted rather than failed.
pub fn link_lost(code: Option<i32>) -> Option<Finished> {
    (code == Some(255) || code.is_none()).then(|| Finished {
        status: RunStatus::Interrupted,
        exit_code: code,
        error: Some(LINK_LOST.into()),
        archive: None,
    })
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

/// Step 6: undo whatever was set up, in reverse. Runs on every exit path.
pub async fn teardown(d: &Arc<Daemon>, m: &Master, run: &str, undo: Undo) {
    if let Some((remote, local)) = &undo.forward
        && let Err(e) = within(TEARDOWN_STEP, m.cancel_forward(remote, local)).await
    {
        d.log(run, format!("teardown: cancel forward: {e}"));
    }
    if let Some(dir) = &undo.dir {
        let rm = within(
            TEARDOWN_STEP,
            m.run_script(&format!("rm -rf -- {}\n", quote(dir))),
        )
        .await;
        match rm {
            Ok(o) if o.status.success() => {}
            Ok(o) => d.log(
                run,
                format!(
                    "teardown: rm {dir}: {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                ),
            ),
            Err(e) => d.log(run, format!("teardown: rm {dir}: {e}")),
        }
    }
    if let Some(l) = undo.listener {
        l.stop().await;
    }
    d.log(run, "teardown done");
}

/// Open a connection of the job's own to the host (a mount or restore; a
/// backup session shares one master between its creates). The control
/// socket is named after the run (the session's first), which keeps it
/// unique and short whatever the host's name.
pub async fn connect(
    d: &Arc<Daemon>,
    host: &Host,
    run: &str,
    stop: &mut Stop,
) -> Result<Master, JobError> {
    let t = Target::host(host);
    d.log(
        run,
        format!("connecting to {}@{}:{}", t.user, t.host, t.port),
    );
    let ctl = paths::runtime_dir().join(format!("ctl-{run}"));
    stop.run(Master::open(t, ctl)).await
}

/// Run a job's `steps` (which open the tunnel, recording it in `undo`),
/// then tear down on every path, then run the tamper check if the client
/// got to the repo.
pub async fn in_tunnel(
    d: &Arc<Daemon>,
    m: &Master,
    repo: &Repo,
    run: &str,
    what: &str,
    stop: &mut Stop,
    steps: impl AsyncFnOnce(&mut Stop, &mut Undo) -> Result<Finished, JobError>,
) -> Finished {
    let mut undo = Undo::default();
    let result = steps(stop, &mut undo).await.unwrap_or_else(Finished::from);
    let touched = undo.forward.is_some();
    teardown(d, m, run, undo).await;
    if touched {
        let made = result.archive.as_ref().map(|a| a.id.as_str());
        tamper_check(d, repo, what, made, run, stop).await;
    }
    result
}

/// The tamper check (PLAN.md "Split-brain operations") after a client had
/// the repo: is its key still the one borg-cube kept, did anything
/// disappear, did anything appear besides the archive the job reported
/// making (`made`), is anything dated in the future? `what` names the job,
/// for the freeze reason. Skipped when the job is stopping; the next
/// client job, prune, compact, repair or reindex of the repo runs it.
pub async fn tamper_check(
    d: &Arc<Daemon>,
    repo: &Repo,
    what: &str,
    made: Option<&str>,
    run: &str,
    stop: &mut Stop,
) {
    let r = match stop.now() {
        Some(r) => Err(JobError::Stopped(r)),
        None => match maint::check_key(d, repo, what, run, stop).await {
            Ok(()) => {
                let t = maint::Tamper { after: what, made };
                maint::reconcile(d, repo, Some(t), run, stop).await
            }
            Err(e) => Err(e),
        },
    };
    match r {
        Ok(()) => {}
        Err(JobError::Failed(e)) => d.log(run, format!("tamper check: {e}")),
        Err(JobError::Stopped(_)) => d.log(run, "tamper check skipped: stopping"),
    }
}
