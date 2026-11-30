//! All borg invocation and output parsing lives here, behind
//! `BorgBackend` (PLAN.md "Borg 1 vs 2"). Nothing else builds borg
//! arguments.

/// Builds a borg argument list, turning each item into an owned `String`
/// (`&str`, `String` and numbers all work).
macro_rules! argv {
    ($($a:expr),* $(,)?) => {
        vec![$(::std::string::ToString::to_string(&$a)),*]
    };
}

mod v1;

use crate::config::{Repo, RepoLocation, Retention};
use crate::ipc::{ArchiveInfo, ArchiveStats, RunStatus};
use crate::paths;
use crate::ssh;

pub use v1::V1;

/// How long borg waits for a repo lock held by someone else. borg-cube's
/// own per-repo mutex means this only matters for a stale lock, or for
/// something outside borg-cube using the repo.
pub const LOCK_WAIT_SECS: u32 = 120;

/// What a `create` needs, independent of borg version.
pub struct CreateSpec<'a> {
    pub host: &'a str,
    pub sources: &'a [String],
    pub exclude: &'a [String],
    pub compression: &'a str,
}

/// What a client-side `mount` needs.
pub struct MountSpec<'a> {
    /// None mounts the whole repo (one dir per archive).
    pub archive: Option<&'a str>,
    pub mount_point: &'a str,
    /// Extra FUSE options, e.g. `allow_other`.
    pub options: &'a [String],
}

/// One line of borg's stderr, as something to put in a run log.
#[derive(Debug, PartialEq)]
pub struct LogLine {
    pub level: Option<String>,
    pub message: String,
}

pub trait BorgBackend: Send + Sync {
    /// The server-side binary (`borg` or `borg2`).
    fn server_binary(&self) -> &'static str;

    /// Check the first line of `<borg_command> --version` from a client
    /// or repo host.
    fn check_version(&self, version_line: &str) -> Result<(), String>;

    /// Arguments after the binary for `serve`, restricted to one repo.
    fn serve_args(&self, repo_path: &str, append_only: bool) -> Vec<String>;

    /// Extra environment for the serve process (borg 2 takes its
    /// permissions from the environment).
    fn serve_env(&self, append_only: bool) -> Vec<(&'static str, &'static str)>;

    /// The repo URL the client uses. The host part is a dummy (the relay
    /// ignores it); the path must match `serve --restrict-to-repository`,
    /// and must be the same on every run, or borg sees a relocated repo.
    fn client_repo_url(&self, repo_path: &str) -> String;

    /// Environment that keeps borg from ever prompting (on the client its
    /// stdin would be the rest of the bootstrap script).
    fn non_interactive_env(&self) -> Vec<(&'static str, &'static str)>;

    /// Name of the passphrase variable.
    fn passphrase_env(&self) -> &'static str;

    /// Arguments after `borg_command` for a `create`.
    fn create_args(&self, spec: &CreateSpec) -> Vec<String>;

    /// Arguments after `mount_command` for a foreground `mount`.
    fn mount_args(&self, spec: &MountSpec) -> Vec<String>;

    // ---- server side: the repo comes from BORG_REPO (see `server_env`)

    fn init_args(&self) -> Vec<String>;
    /// Prune one host's archives.
    fn prune_args(&self, host: &str, keep: &Retention) -> Vec<String>;
    fn compact_args(&self) -> Vec<String>;
    fn check_args(&self) -> Vec<String>;
    /// Cheap archive list: ids, names, times.
    fn list_args(&self) -> Vec<String>;
    /// Archive list with stats (slow: reads every archive's metadata).
    fn info_args(&self) -> Vec<String>;
    fn break_lock_args(&self) -> Vec<String>;

    fn parse_list(&self, stdout: &str) -> Result<Vec<ArchiveInfo>, String>;
    fn parse_info(&self, stdout: &str) -> Result<Vec<ArchiveInfo>, String>;

    /// Partial archives left by an interrupted create. They are not
    /// backups, borg removes them itself, and the index ignores them.
    fn is_checkpoint(&self, name: &str) -> bool;

    /// True if borg's stderr says the repo doesn't exist yet.
    fn is_missing_repo_error(&self, message: &str) -> bool;

    fn parse_log_line(&self, line: &str) -> Option<LogLine>;

    /// Stats from `create --json` stdout.
    fn parse_create_stats(&self, stdout: &str) -> Option<ArchiveStats>;

    /// Map borg's exit code (None = killed by a signal).
    fn outcome(&self, exit_code: Option<i32>) -> RunStatus;
}

pub fn backend(repo: &Repo) -> Result<Box<dyn BorgBackend>, String> {
    backend_for(repo.borg_version).map_err(|e| format!("repo {}: {e}", repo.name))
}

pub fn backend_for(version: u8) -> Result<Box<dyn BorgBackend>, String> {
    match version {
        1 => Ok(Box::new(V1)),
        2 => Err("borg 2 repos are not supported yet (planned for M9)".into()),
        v => Err(format!("unknown borg version {v}")),
    }
}

/// The repo URL the *server's* borg uses: the local path, or ssh to the
/// repo host (absolute path, or `/./` for relative to the login's home).
pub fn server_repo_url(repo: &Repo) -> String {
    match &repo.location {
        RepoLocation::Local { path } => path.display().to_string(),
        RepoLocation::Remote(r) => {
            let path = if r.path.starts_with('/') {
                r.path.clone()
            } else {
                format!("/./{}", r.path)
            };
            format!("ssh://{}@{}:{}{}", r.user, r.host, r.port, path)
        }
    }
}

/// Environment for a server-side borg against `repo`. The passphrase is
/// only ever in this environment, never in argv.
pub fn server_env(
    backend: &dyn BorgBackend,
    repo: &Repo,
    passphrase: &str,
) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = vec![
        ("BORG_REPO".into(), server_repo_url(repo)),
        (backend.passphrase_env().into(), passphrase.into()),
        // borg's cache, security dir (nonces, known repo locations) and
        // config live on the state volume, so they survive restarts.
        (
            "BORG_BASE_DIR".into(),
            paths::state_dir().join("borg").display().to_string(),
        ),
    ];
    for (k, v) in backend.non_interactive_env() {
        env.push((k.into(), v.into()));
    }
    if let RepoLocation::Remote(r) = &repo.location {
        let t = ssh::Target {
            user: r.user.clone(),
            host: r.host.clone(),
            port: r.port,
            alias: crate::hostkeys::repo_alias(&repo.name),
        };
        let mut rsh = vec!["ssh".to_string()];
        rsh.extend(ssh::base_args_without_port(&t));
        env.push(("BORG_RSH".into(), crate::shell::join(&rsh)));
        env.push(("BORG_REMOTE_PATH".into(), r.borg_path.clone()));
    }
    env
}

/// Archive names borg-cube creates for a host: `<host>-<timestamp>`. The
/// timestamp part is matched exactly, so host `laptop` doesn't match
/// `laptop-2`'s archives.
pub fn host_archive_glob(host: &str) -> String {
    format!("{host}-????-??-??T??:??:??")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> crate::config::Config {
        crate::config::parse(
            r#"
[web]
origin = "https://b.example.com"
[repos.laptop]
[repos.off]
remote = { user = "zh1", host = "zh1.rsync.net", path = "borg/laptop", borg_path = "borg14", host_key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKey" }
"#,
        )
        .unwrap()
    }

    #[test]
    fn server_urls() {
        let c = cfg();
        assert!(server_repo_url(&c.repos["laptop"]).ends_with("/srv/borg/laptop"));
        assert_eq!(
            server_repo_url(&c.repos["off"]),
            "ssh://zh1@zh1.rsync.net:22/./borg/laptop"
        );
    }

    #[test]
    fn server_env_for_remote() {
        let c = cfg();
        let env = server_env(&V1, &c.repos["off"], "pw");
        let get = |k: &str| env.iter().find(|(a, _)| a == k).map(|(_, v)| v.clone());
        assert_eq!(get("BORG_PASSPHRASE").as_deref(), Some("pw"));
        assert_eq!(get("BORG_REMOTE_PATH").as_deref(), Some("borg14"));
        let rsh = get("BORG_RSH").unwrap();
        assert!(rsh.starts_with("ssh -F /dev/null"), "{rsh}");
        assert!(rsh.contains("HostKeyAlias=borg-cube.repo.off"), "{rsh}");
        assert!(!rsh.contains("-p 22"), "borg adds the port itself: {rsh}");
        // local repos need no ssh
        let env = server_env(&V1, &c.repos["laptop"], "pw");
        assert!(!env.iter().any(|(k, _)| k == "BORG_RSH"));
    }

    #[test]
    fn host_glob_is_exact() {
        assert_eq!(host_archive_glob("laptop"), "laptop-????-??-??T??:??:??");
    }
}
