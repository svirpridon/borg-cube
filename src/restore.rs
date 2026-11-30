//! Restore to the client (M10): `borg extract` on the client, through the
//! same tunnel as a create, into a fresh directory. Like a mount, it holds
//! the repo, and the tamper check runs afterwards.

use std::sync::Arc;

use crate::borg::{self, ArchiveRef};
use crate::config::{Host, Repo};
use crate::daemon::{Daemon, fmt_time, now};
use crate::ipc::{ArchiveInfo, RunStatus};
use crate::job::{Finished, Stop};
use crate::shell::quote;
use crate::ssh::Master;
use crate::{bootstrap, maint, mount, paths, runner, secrets};

/// Validate and queue a restore; returns the run id.
pub fn start(
    d: &Arc<Daemon>,
    host: &str,
    repo: &str,
    archive: &str,
    paths: Vec<String>,
    to: Option<String>,
) -> Result<String, String> {
    if d.is_shutting_down() {
        return Err("the daemon is shutting down".into());
    }
    let cfg = d.config();
    let h = cfg
        .hosts
        .get(host)
        .ok_or_else(|| format!("no host {host:?} in the config"))?
        .clone();
    if !h.repos.iter().any(|r| r == repo) {
        return Err(format!("host {host} has no repo {repo:?}"));
    }
    let r = cfg.repos.get(repo).expect("validated").clone();
    let a = mount::resolve_archive(d, repo, archive)?;
    if let Some(t) = &to
        && (!t.starts_with('/') || t.split('/').any(|c| c == ".."))
    {
        return Err(format!("--to {t:?}: must be an absolute path without `..`"));
    }
    // borg stores paths without the leading slash
    let paths: Vec<String> = paths
        .iter()
        .map(|p| p.trim_start_matches('/').to_string())
        .filter(|p| !p.is_empty())
        .collect();
    let (run, cancel) = d.start_run(host, repo, "restore")?;
    let dd = d.clone();
    let id = run.clone();
    d.clone().spawn_task(async move {
        let mut stop = Stop::new(cancel, dd.shutdown_signal());
        let f = job(&dd, &h, &r, &a, &paths, to, &id, &mut stop).await;
        dd.finish(&id, f);
    });
    Ok(run)
}

#[allow(clippy::too_many_arguments)]
async fn job(
    d: &Arc<Daemon>,
    host: &Host,
    repo: &Repo,
    archive: &ArchiveInfo,
    paths_in: &[String],
    to: Option<String>,
    run: &str,
    stop: &mut Stop,
) -> Finished {
    let what = format!("restore {run} on {}", host.name);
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
    let ctl = paths::runtime_dir().join(format!("ctl-{}-restore-{}", host.name, repo.name));
    let m = match stop.or_stop(Master::open(runner::target(host), ctl)).await {
        Ok(Ok(m)) => m,
        Ok(Err(e)) => return Finished::failed(e),
        Err(r) => return Finished::stopped(r),
    };
    let mut undo = runner::Undo::default();
    let result = steps(
        d, &m, host, repo, archive, paths_in, to, run, stop, &mut undo,
    )
    .await;
    let touched = undo.forward.is_some();
    runner::teardown(d, &m, run, undo).await;
    m.close().await;
    if touched
        && stop.now().is_none()
        && let Ok(b) = borg::backend(repo)
        && let Ok(Err(e)) = maint::reconcile(d, repo, b.as_ref(), Some(&what), run, stop).await
    {
        d.log(run, format!("tamper check: {e}"));
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn steps(
    d: &Arc<Daemon>,
    m: &Master,
    host: &Host,
    repo: &Repo,
    archive: &ArchiveInfo,
    paths_in: &[String],
    to: Option<String>,
    run: &str,
    stop: &mut Stop,
    undo: &mut runner::Undo,
) -> Finished {
    let backend = match borg::backend(repo) {
        Ok(b) => b,
        Err(e) => return Finished::failed(e),
    };
    let t = match runner::open_tunnel(
        d,
        m,
        host,
        &host.borg_command,
        repo,
        backend.as_ref(),
        run,
        stop,
        undo,
    )
    .await
    {
        Ok(t) => t,
        Err(f) => return f,
    };
    let dest = match to {
        Some(t) => t,
        None => format!(
            "{}/borg-cube-restore/{}-{}",
            t.preflight.home.trim_end_matches('/'),
            repo.name,
            fmt_time(now()).replace(':', "-")
        ),
    };
    if !dest.starts_with('/') {
        return Finished::failed("cannot tell the client's home directory; give --to");
    }
    let passphrase = match secrets::passphrase(&repo.name) {
        Ok(p) => p,
        Err(e) => return Finished::failed(e),
    };
    let mut argv = host.borg_command.clone();
    argv.extend(backend.extract_args(
        &ArchiveRef {
            name: &archive.name,
            id: &archive.id,
        },
        paths_in,
    ));
    let q = quote(&dest);
    // Never overwrite: the destination must be new or empty.
    let pre = vec![
        format!(
            "if [ -e {q} ] && [ -n \"$(ls -A {q} 2>/dev/null)\" ]; then echo \"borg-cube: {} is not empty\" >&2; exit 3; fi",
            dest.replace('"', "")
        ),
        format!("mkdir -p -- {q}"),
        format!("cd -- {q}"),
    ];
    let env = backend.non_interactive_env();
    let script = bootstrap::job_script(&bootstrap::Job {
        dir: &t.dir,
        relay: t.relay,
        passphrase_env: backend.passphrase_env(),
        passphrase: &passphrase,
        repo_url: &t.url,
        env: &env,
        pre: &pre,
        argv: &argv,
    });
    drop(passphrase);
    d.log(
        run,
        format!(
            "borg extract {}::{}{} -> {}:{dest}",
            repo.name,
            archive.name,
            if paths_in.is_empty() {
                String::new()
            } else {
                format!(" {}", paths_in.join(" "))
            },
            host.name
        ),
    );
    let mut job = match runner::spawn_job(d, m, run, repo, script).await {
        Ok(j) => j,
        Err(f) => return f,
    };
    let reason = tokio::select! {
        _ = job.child.wait() => None,
        r = stop.stopped() => Some(r),
    };
    if let Some(r) = reason {
        runner::interrupt(d, m, run, &mut job, r.text()).await;
    }
    let (code, _, last_error) = job.finish().await;
    if let Some(r) = reason {
        return Finished {
            exit_code: code,
            ..Finished::stopped(r)
        };
    }
    if code == Some(255) || code.is_none() {
        return Finished {
            status: RunStatus::Interrupted,
            exit_code: code,
            error: Some("connection to the client was lost".into()),
            archive: None,
        };
    }
    if code == Some(3) {
        return Finished {
            exit_code: code,
            ..Finished::failed(format!("{dest} on {} is not empty", host.name))
        };
    }
    let status = backend.outcome(code);
    if status.is_success() {
        d.log(run, format!("restored into {}:{dest}", host.name));
        Finished {
            status,
            exit_code: code,
            error: None,
            archive: None,
        }
    } else {
        Finished {
            exit_code: code,
            ..Finished::failed(format!(
                "borg extract failed (exit {}){}",
                code.map(|c| c.to_string()).unwrap_or("signal".into()),
                last_error.map(|e| format!(": {e}")).unwrap_or_default()
            ))
        }
    }
}
