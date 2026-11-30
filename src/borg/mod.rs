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

use crate::config::Repo;
use crate::ipc::{ArchiveStats, RunStatus};

pub use v1::V1;

/// What a `create` needs, independent of borg version.
pub struct CreateSpec<'a> {
    pub host: &'a str,
    pub sources: &'a [String],
    pub exclude: &'a [String],
    pub compression: &'a str,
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

    /// The repo URL the client uses. The host part is a dummy (the relay
    /// ignores it); the path must match `serve --restrict-to-repository`,
    /// and must be the same on every run, or borg sees a relocated repo.
    fn client_repo_url(&self, repo_path: &str) -> String;

    /// Environment that keeps borg from ever prompting on the client
    /// (its stdin would be the rest of the bootstrap script).
    fn non_interactive_env(&self) -> Vec<(&'static str, &'static str)>;

    /// Name of the passphrase variable.
    fn passphrase_env(&self) -> &'static str;

    /// Arguments after `borg_command` for a `create`.
    fn create_args(&self, spec: &CreateSpec) -> Vec<String>;

    fn parse_log_line(&self, line: &str) -> Option<LogLine>;

    /// Stats from `create --json` stdout.
    fn parse_create_stats(&self, stdout: &str) -> Option<ArchiveStats>;

    /// Map borg's exit code (None = killed by a signal).
    fn outcome(&self, exit_code: Option<i32>) -> RunStatus;
}

pub fn backend(repo: &Repo) -> Result<Box<dyn BorgBackend>, String> {
    match repo.borg_version {
        1 => Ok(Box::new(V1)),
        2 => Err(format!(
            "repo {}: borg 2 repos are not supported yet (planned for M9)",
            repo.name
        )),
        v => Err(format!("repo {}: unknown borg version {v}", repo.name)),
    }
}
