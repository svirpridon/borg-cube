//! Restore to the client (M10): `borg extract` on the client, through the
//! same tunnel as a create, into a fresh directory. Like a mount, it holds
//! the repo, and the tamper check runs afterwards.

use std::sync::Arc;

use crate::borg;
use crate::client::{self, Undo};
use crate::config::{Host, Repo};
use crate::daemon::{Daemon, fmt_time, now};
use crate::ipc::{ArchiveInfo, RunKind};
use crate::job::{self, Finished, JobError, Stop};
use crate::mount;
use crate::shell::quote;
use crate::ssh::Master;

/// Validate and queue a restore; returns the run id.
pub fn start(
    d: &Arc<Daemon>,
    host: Host,
    repo: Repo,
    archive: &str,
    paths: Vec<String>,
    to: Option<String>,
) -> Result<String, String> {
    let archive = mount::resolve_archive(d, &repo.name, archive)?;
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
    let (h, r) = (host.name.clone(), repo.name.clone());
    let restore = Restore {
        host,
        repo,
        archive,
        paths,
        to,
    };
    d.spawn_run(&h, &r, RunKind::Restore, async move |d, run, mut stop| {
        restore.job(&d, &run, &mut stop).await
    })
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
        let m = match client::connect(d, host, run, stop).await {
            Ok(m) => m,
            Err(e) => return e.into(),
        };
        let result = client::in_tunnel(d, &m, repo, run, &what, stop, async |stop, undo| {
            self.steps(d, &m, run, stop, undo).await
        })
        .await;
        m.close().await;
        result
    }

    async fn steps(
        &self,
        d: &Arc<Daemon>,
        m: &Master,
        run: &str,
        stop: &mut Stop,
        undo: &mut Undo,
    ) -> Result<Finished, JobError> {
        let (host, repo, archive) = (&self.host, &self.repo, &self.archive);
        let t = client::open_tunnel(d, m, host, &host.borg_command, repo, run, stop, undo).await?;
        let dest = match &self.to {
            Some(t) => t.clone(),
            None => format!(
                "{}/borg-cube-restore/{}-{}",
                t.preflight.home.trim_end_matches('/'),
                repo.vault,
                fmt_time(now()).replace(':', "-")
            ),
        };
        if !dest.starts_with('/') {
            return Err("cannot tell the client's home directory; give --to"
                .to_string()
                .into());
        }
        let mut argv = host.borg_command.clone();
        argv.extend(borg::extract_args(&archive.name, &self.paths));
        let mut what = format!("{}::{}", repo.name, archive.name);
        for p in &self.paths {
            what.push(' ');
            what.push_str(p);
        }
        d.log(run, format!("borg extract {what} -> {}:{dest}", host.name));
        let job = client::launch(d, m, repo, &t, &argv, &into_new_dir(&dest), run).await?;
        let ended = client::wait_job(d, m, run, job, stop).await;
        if let Some(f) = ended.cut_short() {
            return Ok(f);
        }
        let code = ended.code;
        let failed = |e: String| Finished {
            exit_code: code,
            ..Finished::failed(e)
        };
        if code == Some(NOT_EMPTY) {
            return Ok(failed(format!("{dest} on {} is not empty", host.name)));
        }
        let status = borg::outcome(code);
        if !status.is_success() {
            let e = job::exit_error("borg extract", code, ended.last_error.as_deref());
            return Ok(failed(e));
        }
        d.log(run, format!("restored into {}:{dest}", host.name));
        Ok(Finished {
            status,
            exit_code: code,
            ..Finished::ok()
        })
    }
}

/// The exit code of the prelude when the destination isn't empty.
const NOT_EMPTY: i32 = 3;

/// Shell lines that make `dest` and step into it, refusing a non-empty
/// one: a restore never overwrites.
fn into_new_dir(dest: &str) -> Vec<String> {
    let q = quote(dest);
    let msg = quote(&format!("borg-cube: {dest} is not empty"));
    vec![
        format!(
            "if [ -e {q} ] && [ -n \"$(ls -A {q} 2>/dev/null)\" ]; then printf '%s\\n' {msg} >&2; exit {NOT_EMPTY}; fi"
        ),
        format!("mkdir -p -- {q}"),
        format!("cd -- {q}"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hostile_destination_stays_text() {
        let base = std::env::temp_dir().join(format!("bc-restore-{}", std::process::id()));
        let marker = base.join("pwned");
        let dest = format!(
            "{}/x$(touch {m})`touch {m}`\"; touch {m}; \"",
            base.display(),
            m = marker.display()
        );
        std::fs::create_dir_all(format!("{dest}/full")).unwrap();
        let out = std::process::Command::new("sh")
            .args(["-c", &into_new_dir(&dest).join("\n")])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(NOT_EMPTY));
        let err = String::from_utf8(out.stderr).unwrap();
        assert_eq!(err, format!("borg-cube: {dest} is not empty\n"));
        assert!(!marker.exists(), "nothing in the path ran");
        std::fs::remove_dir_all(&base).unwrap();
    }
}
