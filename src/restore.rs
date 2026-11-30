//! Restore to the client (M10): `borg extract` on the client, through the
//! same tunnel as a create, into a fresh directory. Like a mount, it holds
//! the repo, and the tamper check runs afterwards.

use std::sync::Arc;

use crate::borg::{self, ArchiveRef};
use crate::config::{Host, Repo};
use crate::daemon::{Daemon, fmt_time, now};
use crate::ipc::ArchiveInfo;
use crate::job::{Finished, JobError, Stop};
use crate::shell::quote;
use crate::ssh::{Master, Target};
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
    let restore = Restore {
        host: h,
        repo: r,
        archive: a,
        paths,
        to,
    };
    d.clone().spawn_task(async move {
        let mut stop = Stop::new(cancel, dd.shutdown_signal());
        let f = restore.job(&dd, &id, &mut stop).await;
        dd.finish(&id, f);
    });
    Ok(run)
}

/// One restore, as asked for.
struct Restore {
    host: Host,
    repo: Repo,
    archive: ArchiveInfo,
    /// Paths inside the archive, without the leading slash (empty: all).
    paths: Vec<String>,
    /// The destination on the client (None: a new dir under the home).
    to: Option<String>,
}

impl Restore {
    async fn job(&self, d: &Arc<Daemon>, run: &str, stop: &mut Stop) -> Finished {
        let (host, repo) = (&self.host, &self.repo);
        let what = format!("restore {run} on {}", host.name);
        let _guard = match d.lock_repo(&repo.name, &what, run, stop).await {
            Ok(g) => g,
            Err(r) => return Finished::stopped(r),
        };
        d.mark_running(run);
        let ctl = paths::runtime_dir().join(format!("ctl-{}-restore-{}", host.name, repo.name));
        let m = match stop.run(Master::open(Target::host(host), ctl)).await {
            Ok(m) => m,
            Err(e) => return e.into(),
        };
        let mut undo = runner::Undo::default();
        let result = self.steps(d, &m, run, stop, &mut undo).await;
        let touched = undo.forward.is_some();
        runner::teardown(d, &m, run, undo).await;
        m.close().await;
        if touched
            && stop.now().is_none()
            && let Err(JobError::Failed(e)) =
                maint::reconcile(d, repo, Some(&what), run, stop).await
        {
            d.log(run, format!("tamper check: {e}"));
        }
        result
    }

    async fn steps(
        &self,
        d: &Arc<Daemon>,
        m: &Master,
        run: &str,
        stop: &mut Stop,
        undo: &mut runner::Undo,
    ) -> Finished {
        let (host, repo, archive, paths_in) = (&self.host, &self.repo, &self.archive, &self.paths);
        let backend = borg::backend(repo);
        let t = match runner::open_tunnel(d, m, host, &host.borg_command, repo, run, stop, undo)
            .await
        {
            Ok(t) => t,
            Err(e) => return e.into(),
        };
        let dest = match &self.to {
            Some(t) => t.clone(),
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
        let script = bootstrap::job_script(&bootstrap::Job {
            dir: &t.dir,
            passphrase: &passphrase,
            repo_url: &t.url,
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
        let job = match runner::spawn_job(d, m, run, repo, script).await {
            Ok(j) => j,
            Err(f) => return f,
        };
        let ended = runner::wait_job(d, m, run, job, stop).await;
        if let Some(f) = ended.cut_short() {
            return f;
        }
        let (code, last_error) = (ended.code, ended.last_error);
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
}
