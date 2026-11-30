//! One host session: open the master, run each due target's `create` in
//! order, and always tear down on both machines (PLAN.md "The tunnel,
//! exactly" and "Several repos per host").

use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::watch;

use crate::bootstrap;
use crate::borg::{self, CreateSpec};
use crate::config::{Config, Host, Repo};
use crate::daemon::{Daemon, Finished};
use crate::hostkeys;
use crate::ipc::RunStatus;
use crate::paths;
use crate::secrets;
use crate::shell::quote;
use crate::ssh::{Master, Target};
use crate::tunnel::{self, Listener, LogFn};

/// How long a cancelled or interrupted borg gets to save a checkpoint.
const STOP_GRACE: Duration = Duration::from_secs(20);
/// Each teardown step on the client.
const TEARDOWN_STEP: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Reason {
    Cancelled,
    Shutdown,
}

impl Reason {
    fn status(self) -> RunStatus {
        match self {
            Reason::Cancelled => RunStatus::Cancelled,
            Reason::Shutdown => RunStatus::Interrupted,
        }
    }
    fn text(self) -> &'static str {
        match self {
            Reason::Cancelled => "cancelled",
            Reason::Shutdown => "interrupted: daemon shutting down",
        }
    }
}

/// Fires on a session cancel or on daemon shutdown.
struct Stop {
    cancel: watch::Receiver<bool>,
    shutdown: watch::Receiver<bool>,
    cancel_open: bool,
    shutdown_open: bool,
}

impl Stop {
    fn now(&self) -> Option<Reason> {
        if *self.shutdown.borrow() {
            Some(Reason::Shutdown)
        } else if *self.cancel.borrow() {
            Some(Reason::Cancelled)
        } else {
            None
        }
    }

    async fn stopped(&mut self) -> Reason {
        loop {
            if let Some(r) = self.now() {
                return r;
            }
            tokio::select! {
                r = self.cancel.changed(), if self.cancel_open => {
                    if r.is_err() { self.cancel_open = false }
                }
                r = self.shutdown.changed(), if self.shutdown_open => {
                    if r.is_err() { self.shutdown_open = false }
                }
                else => std::future::pending::<()>().await,
            }
        }
    }

    async fn or_stop<T>(&mut self, fut: impl std::future::Future<Output = T>) -> Result<T, Reason> {
        tokio::select! {
            v = fut => Ok(v),
            r = self.stopped() => Err(r),
        }
    }
}

fn failed(e: impl Into<String>) -> Finished {
    Finished {
        status: RunStatus::Failed,
        exit_code: None,
        error: Some(e.into()),
        archive: None,
    }
}

fn stopped(r: Reason) -> Finished {
    Finished {
        status: r.status(),
        exit_code: None,
        error: Some(r.text().into()),
        archive: None,
    }
}

pub async fn session(
    d: Arc<Daemon>,
    cfg: Arc<Config>,
    host: Host,
    runs: Vec<(String, String)>,
    cancel: watch::Receiver<bool>,
) {
    let mut stop = Stop {
        cancel,
        shutdown: d.shutdown_signal(),
        cancel_open: true,
        shutdown_open: true,
    };
    let target = Target {
        user: host.ssh.user.clone(),
        host: host.ssh.host.clone(),
        port: host.ssh.port,
        alias: hostkeys::host_alias(&host.name),
    };
    let first = runs[0].1.clone();
    d.log(
        &first,
        format!(
            "connecting to {}@{}:{}",
            target.user, target.host, target.port
        ),
    );
    let ctl = paths::runtime_dir().join(format!("ctl-{}", host.name));

    let master = match stop.or_stop(Master::open(target, ctl)).await {
        Ok(Ok(m)) => m,
        Ok(Err(e)) => {
            for (_, run) in &runs {
                d.log(run, &e);
                d.finish(run, failed(e.clone()));
            }
            return;
        }
        Err(r) => {
            for (_, run) in &runs {
                d.finish(run, stopped(r));
            }
            return;
        }
    };

    for (repo_name, run) in &runs {
        if let Some(r) = stop.now() {
            d.finish(run, stopped(r));
            continue;
        }
        d.mark_running(run);
        let Some(repo) = cfg.repos.get(repo_name) else {
            d.finish(run, failed(format!("no repo {repo_name}")));
            continue;
        };
        let result = create(&d, &master, &host, repo, run, &mut stop).await;
        d.finish(run, result);
    }
    master.close().await;
}

/// What teardown has to undo. Filled in as each step succeeds.
#[derive(Default)]
struct Undo {
    dir: Option<String>,
    forward: Option<(String, std::path::PathBuf)>,
    listener: Option<Listener>,
}

async fn create(
    d: &Arc<Daemon>,
    m: &Master,
    host: &Host,
    repo: &Repo,
    run: &str,
    stop: &mut Stop,
) -> Finished {
    let mut undo = Undo::default();
    let result = create_steps(d, m, host, repo, run, stop, &mut undo).await;
    teardown(d, m, run, undo).await;
    result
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
    let backend = match borg::backend(repo) {
        Ok(b) => b,
        Err(e) => return failed(e),
    };
    let passphrase = match secrets::passphrase(&repo.name) {
        Ok(p) => p,
        Err(e) => return failed(e),
    };
    if !host.pre_hook.is_empty() || !host.post_hook.is_empty() {
        d.log(
            run,
            "warning: pre_hook/post_hook are not run yet (planned for M5)",
        );
    }

    // 2. Preflight.
    let out = match stop
        .or_stop(m.run_script(&bootstrap::preflight_script(&host.borg_command)))
        .await
    {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return failed(e),
        Err(r) => return stopped(r),
    };
    let p = bootstrap::parse_preflight(&String::from_utf8_lossy(&out.stdout));
    undo.dir = p.dir.clone();
    d.log(
        run,
        format!(
            "preflight: {} on {}, relays {:?}",
            p.borg_version, p.uname, p.relays
        ),
    );
    let Some(dir) = p.dir.clone() else {
        return failed(format!(
            "preflight on {} failed: {}",
            host.ssh.host,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    };
    if let Err(e) = backend.check_version(&p.borg_version) {
        return failed(format!("{}: {e}", host.name));
    }
    let relay = match bootstrap::choose_relay(host.relay, &p.relays) {
        Ok(r) => r,
        Err(e) => return failed(e),
    };

    // 3. Listener.
    let sock = paths::runtime_dir().join(format!("job-{run}.sock"));
    let argv = tunnel::serve_argv(repo, backend.as_ref());
    let dd = d.clone();
    let runid = run.to_string();
    let log: LogFn = Arc::new(move |l| dd.log(&runid, l));
    match Listener::start(sock.clone(), argv, log) {
        Ok(l) => undo.listener = Some(l),
        Err(e) => return failed(format!("listener {}: {e}", sock.display())),
    }

    // 4. Forward.
    let remote_sock = format!("{dir}/s.sock");
    if let Err(e) = m.forward(&remote_sock, &sock).await {
        return failed(e);
    }
    undo.forward = Some((remote_sock, sock));

    // 5. Bootstrap + create.
    let mut argv = host.borg_command.clone();
    argv.extend(backend.create_args(&CreateSpec {
        host: &host.name,
        sources: &host.sources,
        exclude: &host.exclude,
        compression: &repo.compression,
    }));
    let url = backend.client_repo_url(&repo.serve_path());
    let env = backend.non_interactive_env();
    let script = bootstrap::job_script(&bootstrap::Job {
        dir: &dir,
        relay,
        passphrase_env: backend.passphrase_env(),
        passphrase: &passphrase,
        repo_url: &url,
        env: &env,
        argv: &argv,
    });
    drop(passphrase);
    d.log(run, format!("borg create -> {} ({})", repo.name, url));

    let mut child = match m
        .shell()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return failed(format!("cannot run ssh: {e}")),
    };
    let mut stdin = child.stdin.take().expect("piped");
    let write = stdin.write_all(script.as_bytes()).await;
    drop(stdin);
    drop(script);
    if let Err(e) = write {
        return failed(format!("sending the bootstrap: {e}"));
    }

    let pid: Arc<Mutex<Option<u32>>> = Arc::default();
    let stdout_task = {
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
    let stderr_task = {
        let dd = d.clone();
        let runid = run.to_string();
        let err = child.stderr.take().expect("piped");
        let b = borg::backend(repo).expect("checked above");
        tokio::spawn(async move {
            let mut last_error = None;
            let mut lines = BufReader::new(err).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                if let Some(ll) = b.parse_log_line(&l) {
                    let text = match &ll.level {
                        Some(lv) => format!("[{lv}] {}", ll.message),
                        None => ll.message.clone(),
                    };
                    if matches!(ll.level.as_deref(), Some("ERROR" | "CRITICAL")) {
                        last_error = Some(ll.message);
                    }
                    dd.log(&runid, text);
                }
            }
            last_error
        })
    };

    let waited = tokio::select! {
        s = child.wait() => Ok(s),
        r = stop.stopped() => Err(r),
    };
    let reason = match waited {
        Ok(_) => None,
        Err(r) => {
            // Ask borg to stop (its process group, so wrappers like sudo or
            // systemd-inhibit pass it on), give it time to checkpoint.
            let p = *pid.lock().expect("lock");
            d.log(
                run,
                format!("{}: sending SIGINT to borg on the client", r.text()),
            );
            if let Some(p) = p {
                let _ = tokio::time::timeout(
                    TEARDOWN_STEP,
                    m.run_script(&format!(
                        "kill -INT -- -{p} 2>/dev/null || kill -INT {p} 2>/dev/null\n"
                    )),
                )
                .await;
            }
            if tokio::time::timeout(STOP_GRACE, child.wait())
                .await
                .is_err()
            {
                d.log(run, "borg did not stop in time; closing the session");
                let _ = child.kill().await;
            }
            Some(r)
        }
    };
    let status = child.wait().await.ok();
    let stdout = stdout_task.await.unwrap_or_default();
    let last_error = stderr_task.await.unwrap_or_default();
    let code = status.and_then(|s| s.code());
    let archive = backend.parse_create_stats(&stdout);

    if let Some(r) = reason {
        return Finished {
            status: r.status(),
            exit_code: code,
            error: Some(r.text().into()),
            archive,
        };
    }
    // ssh exits 255 when the connection drops (or the remote was killed).
    if code == Some(255) || code.is_none() {
        return Finished {
            status: RunStatus::Interrupted,
            exit_code: code,
            error: Some("connection to the client was lost".into()),
            archive,
        };
    }
    let status = backend.outcome(code);
    let error = match status {
        RunStatus::Failed => Some(format!(
            "borg create failed (exit {}){}",
            code.unwrap_or(-1),
            last_error.map(|e| format!(": {e}")).unwrap_or_default()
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
async fn teardown(d: &Arc<Daemon>, m: &Master, run: &str, undo: Undo) {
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
