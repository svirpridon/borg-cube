//! The messages between the CLI, the web UI and the daemon (PLAN.md
//! "Protocol"). One line of JSON in (a `Request`), one line of JSON out,
//! wrapped as `{"Ok": …}` or `{"Err": "…"}`. `EventStream` keeps the
//! connection open and sends one `Event` per line. The CLI and the daemon
//! are the same binary in one container, so there are no compatibility
//! rules.

use clap::Subcommand;
use serde::{Deserialize, Serialize};

/// A request to the daemon. It is also `borg-cube msg`'s command line
/// (clap parses straight into it), so the doc comments are the CLI help.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Subcommand)]
pub enum Request {
    /// Hosts, targets, repos, running jobs, mounts.
    Status,
    /// Run history, newest first.
    Runs {
        #[arg(long)]
        host: Option<String>,
        /// A repo id, `<host>@<vault>`.
        #[arg(long)]
        repo: Option<String>,
        /// How many (default 20).
        #[arg(short = 'n', long)]
        limit: Option<usize>,
    },
    /// A run's log (`-f` follows a running one).
    #[command(skip)]
    Log { run: String },
    /// Delete finished runs and their logs.
    ///
    /// The newest run, and the newest successful one, of each kind per host
    /// and repo are kept.
    DeleteRuns {
        #[arg(required = true)]
        runs: Vec<String>,
    },
    /// Start a backup session now, for all of the host's vaults or one.
    Run { host: String, vault: Option<String> },
    /// Cancel a running job, with full teardown.
    ///
    /// Cancelling a backup cancels the rest of its session.
    Cancel { run: String },
    /// A repo's archives, from the index.
    Archives {
        host: String,
        /// The vault (default: the host's first).
        vault: Option<String>,
    },
    /// Mounts on clients, and their time left.
    Mounts,
    /// Mount a repo (or one archive) on the client.
    ///
    /// Prints the client path.
    Mount {
        host: String,
        /// The vault (default: the host's first).
        #[arg(long)]
        vault: Option<String>,
        /// Archive name, id, or unique id prefix (default: all of them).
        archive: Option<String>,
        /// How long before it unmounts (default: the host's mount_max).
        #[serde(rename = "for")]
        #[arg(long = "for", value_name = "DURATION")]
        duration: Option<String>,
    },
    /// End a mount.
    Unmount {
        host: String,
        /// The vault (default: the host's first).
        #[arg(long)]
        vault: Option<String>,
    },
    /// Add time to a mount.
    ///
    /// By default, the mount then ends the host's mount_max from now.
    Extend {
        host: String,
        /// The vault (default: the host's first).
        #[arg(long)]
        vault: Option<String>,
        #[serde(rename = "for")]
        #[arg(long = "for", value_name = "DURATION")]
        duration: Option<String>,
    },
    /// Restore an archive (or some paths of it) onto the client.
    ///
    /// It goes into a new directory, by default
    /// `<home>/borg-cube-restore/<vault>-<time>`.
    Restore {
        host: String,
        /// The vault (default: the host's first).
        #[arg(long)]
        vault: Option<String>,
        /// Archive name, id, or unique id prefix.
        archive: String,
        /// Paths inside the archive (default: everything).
        paths: Vec<String>,
        /// Absolute directory on the client; must be empty or missing.
        #[arg(long)]
        to: Option<String>,
    },
    /// Create a repo, or adopt one that's already there.
    ///
    /// Runs server side: locally, or over SSH for a remote vault. The daemon
    /// does this for every repo when it starts, but creates a local one only
    /// if the localhost vault's directory isn't empty.
    Init {
        host: String,
        /// The vault (default: the host's first).
        vault: Option<String>,
    },
    /// Prune a repo by the vault's retention (the space is freed by the
    /// compact after the next passing verify).
    Prune {
        host: String,
        /// The vault (default: the host's first).
        vault: Option<String>,
    },
    /// Verify the repo, then free the space of deleted archives.
    ///
    /// The compact runs only straight after a passing verify (see `verify`),
    /// so this takes as long as a verify.
    Compact {
        host: String,
        /// The vault (default: the host's first).
        vault: Option<String>,
    },
    /// Check a repo's consistency (`borg check`).
    Check {
        host: String,
        /// The vault (default: the host's first).
        vault: Option<String>,
    },
    /// Check a repo and decrypt every chunk (`borg check --verify-data`).
    ///
    /// Slow: reads the whole repo (over the WAN for a remote vault). It
    /// finds data damaged before it was written, which `check` can't. If it
    /// passes, the repo is compacted in the same run: until then, anything
    /// deleted or overwritten can still be rolled back.
    Verify {
        host: String,
        /// The vault (default: the host's first).
        vault: Option<String>,
    },
    /// Repair a damaged repo (`borg check --repair`). CLI only.
    ///
    /// Can lose data. If a check found damage, find the cause first (RAM,
    /// disk): repairing on faulty hardware makes it worse. Archives that
    /// change get new ids; borg-cube updates its index without freezing.
    /// A check (or verify, with --verify-data) runs afterwards.
    Repair {
        host: String,
        /// The vault (default: the host's first).
        vault: Option<String>,
        /// Also decrypt every chunk, so damaged data is found and replaced
        /// (needed when a verify failed).
        #[arg(long)]
        verify_data: bool,
        /// Yes, repair it.
        #[arg(long)]
        yes: bool,
    },
    /// Rebuild the archive index from the repos.
    ///
    /// From all of them, all of a host's, or one.
    Reindex {
        host: Option<String>,
        vault: Option<String>,
    },
    /// Clear a tamper freeze, after a human has looked.
    ///
    /// The index then follows the repo as it is. CLI only.
    Unfreeze {
        host: String,
        /// The vault (default: the host's first).
        vault: Option<String>,
    },
    /// Clear a stale lock on a repo (`borg break-lock`).
    ///
    /// Refused while borg-cube itself is using the repo.
    BreakLock {
        host: String,
        /// The vault (default: the host's first).
        vault: Option<String>,
    },
    /// Print borg-cube's copy of a repo's key (`borg key export`). CLI only.
    ///
    /// With repokey encryption the key lives in the repo, protected by the
    /// passphrase: keep this copy and the passphrase off this server, since
    /// the repo can't be read without both. Restore it with `borg key
    /// import`.
    KeyExport {
        host: String,
        /// The vault (default: the host's first).
        vault: Option<String>,
    },
    /// Reprint the passkey setup URL (setup mode only).
    SetupUrl,
    /// Forget every web passkey and print a new setup URL.
    ///
    /// Logs everyone out. For when the passkeys are lost.
    ResetPasskeys,
    /// Liveness probe for the container healthcheck.
    ///
    /// Exits 0 when the daemon is healthy, 1 when not.
    Health,
    /// The daemon's version and build.
    Version,
    /// Stream events until interrupted.
    EventStream,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Response {
    Handled,
    Version { version: String },
    Status(Status),
    Runs(Vec<RunInfo>),
    Log { lines: Vec<String> },
    Started { runs: Vec<String> },
    Archives(Vec<ArchiveInfo>),
    Mounts(Vec<MountInfo>),
    Mounted(MountInfo),
    SetupUrl { url: String },
    Key { repo: String, key: String },
}

pub type Reply = Result<Response, String>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Event {
    /// Sent first on every event stream, and again after a stream lagged.
    State(Status),
    RunStarted(RunInfo),
    RunFinished(RunInfo),
    LogLine {
        run: String,
        n: u64,
        text: String,
    },
    ShuttingDown,
    RepoFrozen {
        repo: String,
        reason: String,
    },
    RepoUnfrozen {
        repo: String,
    },
    MountStarted(MountInfo),
    MountEnded(MountInfo),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Status {
    pub version: String,
    pub shutting_down: bool,
    pub hosts: Vec<HostStatus>,
    pub repos: Vec<RepoStatus>,
    pub running: Vec<RunInfo>,
    pub mounts: Vec<MountInfo>,
    /// True while no passkey is registered (the web UI is in setup mode).
    pub setup_mode: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostStatus {
    pub name: String,
    pub targets: Vec<TargetStatus>,
    /// Unix seconds of the next reachability probe while due.
    pub next_probe: Option<u64>,
    /// The last probe's error, while the host is unreachable.
    pub unreachable: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetStatus {
    /// `<host>@<vault>`.
    pub repo: String,
    pub vault: String,
    /// Unix seconds.
    pub last_success: Option<u64>,
    pub running: Option<String>,
    pub last_attempt: Option<u64>,
    pub last_error: Option<String>,
    /// True when the schedule has fired since the last success.
    pub due: bool,
    /// The schedule's next fire time.
    pub next_due: Option<u64>,
    #[serde(default)]
    pub health: Health,
}

/// A target at a glance: its last attempt failed, its schedule has fired
/// twice since its last success, or neither.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Health {
    #[default]
    Ok,
    Late,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoStatus {
    /// `<host>@<vault>`.
    pub name: String,
    pub host: String,
    pub vault: String,
    /// The local path, or `<user>@<host>:<path>` on a remote vault.
    pub location: String,
    pub archives: u64,
    pub frozen: Option<Frozen>,
    /// What holds borg-cube's lock on the repo right now.
    pub busy: Option<String>,
    pub last_check: Option<u64>,
    pub last_check_ok: Option<bool>,
    pub next_check: Option<u64>,
    pub last_verify: Option<u64>,
    pub last_verify_ok: Option<bool>,
    pub next_verify: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Frozen {
    /// Unix seconds.
    pub at: u64,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum RunStatus {
    Queued,
    Running,
    Succeeded,
    SucceededWithWarnings,
    Failed,
    Cancelled,
    /// The daemon shut down, or the link to the client dropped.
    Interrupted,
}

impl RunStatus {
    pub fn is_finished(self) -> bool {
        !matches!(self, RunStatus::Queued | RunStatus::Running)
    }

    pub fn is_success(self) -> bool {
        matches!(
            self,
            RunStatus::Succeeded | RunStatus::SucceededWithWarnings
        )
    }
}

/// What a run does: a job on a client (create, mount, restore) or on a
/// repo from the server (the rest).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunKind {
    Create,
    Mount,
    Restore,
    Init,
    Prune,
    Compact,
    Check,
    Verify,
    Repair,
    Reindex,
    Unfreeze,
    BreakLock,
}

impl std::fmt::Display for RunKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let v = serde_json::to_value(self).map_err(|_| std::fmt::Error)?;
        f.write_str(v.as_str().ok_or(std::fmt::Error)?)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunInfo {
    pub id: String,
    /// Empty for server-side repo jobs (prune, check, …) not tied to a host.
    pub host: String,
    pub repo: String,
    pub kind: RunKind,
    /// Unix seconds.
    pub started: u64,
    pub ended: Option<u64>,
    pub status: RunStatus,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub archive: Option<ArchiveStats>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ArchiveStats {
    pub name: String,
    pub id: String,
    pub nfiles: u64,
    pub original_size: u64,
    pub compressed_size: u64,
    pub deduplicated_size: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ArchiveSizes {
    pub nfiles: u64,
    pub original_size: u64,
    pub compressed_size: u64,
    pub deduplicated_size: u64,
}

/// One archive, as the index knows it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ArchiveInfo {
    pub id: String,
    pub name: String,
    pub start: Option<String>,
    pub end: Option<String>,
    pub hostname: Option<String>,
    /// None until `create --json` or `reindex` has filled it in.
    pub stats: Option<ArchiveSizes>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MountInfo {
    pub run: String,
    pub host: String,
    pub repo: String,
    pub archive: Option<String>,
    /// Where it is mounted on the client; None until it is.
    pub client_path: Option<String>,
    /// Unix seconds.
    pub started: u64,
    pub expires_at: u64,
    pub mounted: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_format() {
        let r = Request::Run {
            host: "laptop".into(),
            vault: None,
        };
        assert_eq!(
            serde_json::to_string(&r).unwrap(),
            r#"{"Run":{"host":"laptop","vault":null}}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::Status).unwrap(),
            r#""Status""#
        );
        let m = Request::Mount {
            host: "laptop".into(),
            vault: Some("localhost".into()),
            archive: None,
            duration: Some("2h".into()),
        };
        assert_eq!(
            serde_json::to_string(&m).unwrap(),
            r#"{"Mount":{"host":"laptop","vault":"localhost","archive":null,"for":"2h"}}"#
        );
        let ok: Reply = Ok(Response::Handled);
        assert_eq!(serde_json::to_string(&ok).unwrap(), r#"{"Ok":"Handled"}"#);
        let err: Reply = Err("nope".into());
        assert_eq!(serde_json::to_string(&err).unwrap(), r#"{"Err":"nope"}"#);
    }
}
