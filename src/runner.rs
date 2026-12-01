//! One host session: open the master, run each due target's `create` in
//! order, and always tear down on both machines (PLAN.md "The tunnel,
//! exactly" and "Several repos per host").

use std::sync::Arc;
use std::time::Duration;

use crate::borg::{self, CreateSpec};
use crate::client::{self, Undo, launch, open_tunnel, wait_job};
use crate::config::{Config, Host, Repo};
use crate::daemon::Daemon;
use crate::ipc::{ArchiveInfo, ArchiveSizes, RunStatus};
use crate::job::{self, Finished, JobError, Stop};
use crate::shell::join;
use crate::ssh::Master;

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
        Err(job::exit_error(name, out.status.code(), None))
    }
}

/// One host session. `runs` are (repo, run id) in the host's order.
/// Returns the repos that got a successful backup, for the maintenance
/// that follows once the client is released.
pub async fn session(
    d: Arc<Daemon>,
    cfg: Arc<Config>,
    host: Host,
    runs: Vec<(String, String)>,
    mut stop: Stop,
) -> Vec<String> {
    let first = runs[0].1.clone();
    let master = match client::connect(&d, &host, &host.name, &first, &mut stop).await {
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
/// the tamper check, and the new archive's stats into the index.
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
    let result = client::in_tunnel(d, m, repo, run, &what, stop, async |stop, undo| {
        create_steps(d, m, host, repo, run, stop, undo).await
    })
    .await;
    // Only fill in stats for an archive the tamper check's listing showed.
    if let Some(a) = &result.archive
        && stop.now().is_none()
        && (d.db.archives(&repo.name)).is_ok_and(|v| v.iter().any(|x| x.id == a.id))
    {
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
        let _ = d.db.apply_archives(&repo.name, &[info], &[]);
    }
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
) -> Result<Finished, JobError> {
    let t = open_tunnel(d, m, host, &host.borg_command, repo, run, stop, undo).await?;
    let mut argv = host.borg_command.clone();
    argv.extend(borg::create_args(&CreateSpec {
        host: &host.name,
        sources: &host.sources,
        exclude: &host.exclude,
        compression: &repo.compression,
    }));
    d.log(run, format!("borg create -> {} ({})", repo.name, t.url));
    let job = launch(d, m, repo, &t, &argv, &[], run).await?;
    let ended = wait_job(d, m, run, job, stop).await;
    // A checkpoint may have been saved even when it was cut short.
    let archive = borg::parse_create_stats(&ended.stdout);
    if let Some(f) = ended.cut_short() {
        return Ok(Finished { archive, ..f });
    }
    if let Some(a) = &archive {
        d.log(
            run,
            format!(
                "archive {}: {} files, {} original, {} deduplicated",
                a.name, a.nfiles, a.original_size, a.deduplicated_size
            ),
        );
    }
    let status = borg::outcome(ended.code);
    Ok(Finished {
        status,
        exit_code: ended.code,
        error: create_error(repo, status, ended.code, ended.last_error.as_deref()),
        archive,
    })
}

/// A failed create's error, with a hint when the repo isn't there.
fn create_error(
    repo: &Repo,
    status: RunStatus,
    code: Option<i32>,
    last_error: Option<&str>,
) -> Option<String> {
    match status {
        RunStatus::Failed => {}
        RunStatus::Interrupted => {
            return Some(format!("borg was killed (exit {})", code.unwrap_or(-1)));
        }
        _ => return None,
    }
    let mut e = job::exit_error("borg create", code, last_error);
    if last_error.is_some_and(borg::is_missing_repo_error) {
        e.push_str(&format!(
            " (borg-cube creates repos when it starts: see that init run's log, \
             or run `borg-cube msg init {}`)",
            repo.name
        ));
    }
    Some(e)
}
