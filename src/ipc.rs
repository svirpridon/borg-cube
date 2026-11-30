//! The only contract between the CLI, the web UI and the daemon
//! (PLAN.md "Protocol"). One line of JSON in, one line of JSON out, wrapped
//! as `{"Ok": …}` or `{"Err": "…"}`. `EventStream` keeps the connection
//! open and sends one `Event` per line.
//!
//! Compatibility rules: never rename fields or variants, never remove
//! non-optional fields; new optional fields may appear, so clients must
//! ignore unknown fields (serde's default).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Request {
    Version,
    Status,
    Runs {
        host: Option<String>,
        repo: Option<String>,
        limit: Option<usize>,
    },
    Log {
        run: String,
    },
    Run {
        host: String,
        repo: Option<String>,
    },
    Cancel {
        run: String,
    },
    Reload,
    EventStream,
    Archives {
        repo: String,
    },
    Init {
        repo: String,
    },
    Prune {
        repo: String,
    },
    Compact {
        repo: String,
    },
    Check {
        repo: String,
    },
    Reindex {
        repo: Option<String>,
    },
    Unfreeze {
        repo: String,
    },
    BreakLock {
        repo: String,
    },
    Health,
    Mounts,
    Mount {
        host: String,
        /// None: the host's first repo.
        #[serde(default)]
        repo: Option<String>,
        archive: Option<String>,
        /// A duration like "2h"; None means the host's `mount_max`.
        #[serde(rename = "for")]
        duration: Option<String>,
    },
    Unmount {
        host: String,
        /// None: the host's first repo.
        #[serde(default)]
        repo: Option<String>,
    },
    Extend {
        host: String,
        /// None: the host's first repo.
        #[serde(default)]
        repo: Option<String>,
        #[serde(rename = "for")]
        duration: Option<String>,
    },
    SetupUrl,
    /// Extract an archive (or some paths of it) on the client, into `to`
    /// (absolute; default `<home>/borg-cube-restore/<repo>-<time>`).
    Restore {
        host: String,
        /// None: the host's first repo.
        #[serde(default)]
        repo: Option<String>,
        archive: String,
        #[serde(default)]
        paths: Vec<String>,
        #[serde(default)]
        to: Option<String>,
    },
    /// Copy the borg 1 repo named by this borg 2 repo's `migrate_from`
    /// into it.
    Migrate {
        repo: String,
    },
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
    ConfigReloaded,
    ConfigRejected {
        error: String,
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
    pub config_error: Option<String>,
    pub hosts: Vec<HostStatus>,
    #[serde(default)]
    pub repos: Vec<RepoStatus>,
    pub running: Vec<RunInfo>,
    #[serde(default)]
    pub mounts: Vec<MountInfo>,
    /// True while no passkey is configured (the web UI is in setup mode).
    #[serde(default)]
    pub setup_mode: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostStatus {
    pub name: String,
    pub targets: Vec<TargetStatus>,
    /// Unix seconds of the next reachability probe while due.
    #[serde(default)]
    pub next_probe: Option<u64>,
    /// The last probe's error, while the host is unreachable.
    #[serde(default)]
    pub unreachable: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetStatus {
    pub repo: String,
    /// Unix seconds.
    pub last_success: Option<u64>,
    pub running: Option<String>,
    #[serde(default)]
    pub last_attempt: Option<u64>,
    #[serde(default)]
    pub last_error: Option<String>,
    /// True when the schedule has fired since the last success.
    #[serde(default)]
    pub due: bool,
    /// The schedule's next fire time.
    #[serde(default)]
    pub next_due: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoStatus {
    pub name: String,
    /// "local" or "remote <user>@<host>".
    pub location: String,
    pub borg_version: u8,
    pub archives: u64,
    pub frozen: Option<Frozen>,
    /// What holds borg-cube's lock on the repo right now.
    pub busy: Option<String>,
    pub last_check: Option<u64>,
    pub last_check_ok: Option<bool>,
    pub next_check: Option<u64>,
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

    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Queued => "Queued",
            RunStatus::Running => "Running",
            RunStatus::Succeeded => "Succeeded",
            RunStatus::SucceededWithWarnings => "SucceededWithWarnings",
            RunStatus::Failed => "Failed",
            RunStatus::Cancelled => "Cancelled",
            RunStatus::Interrupted => "Interrupted",
        }
    }

    pub fn parse(s: &str) -> RunStatus {
        match s {
            "Queued" => RunStatus::Queued,
            "Running" => RunStatus::Running,
            "Succeeded" => RunStatus::Succeeded,
            "SucceededWithWarnings" => RunStatus::SucceededWithWarnings,
            "Cancelled" => RunStatus::Cancelled,
            "Interrupted" => RunStatus::Interrupted,
            _ => RunStatus::Failed,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunInfo {
    pub id: String,
    /// Empty for server-side repo jobs (prune, check, …) not tied to a host.
    pub host: String,
    pub repo: String,
    /// create | mount | init | prune | compact | check | reindex | break-lock
    pub kind: String,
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
            repo: None,
        };
        assert_eq!(
            serde_json::to_string(&r).unwrap(),
            r#"{"Run":{"host":"laptop","repo":null}}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::Status).unwrap(),
            r#""Status""#
        );
        let m = Request::Mount {
            host: "laptop".into(),
            repo: Some("laptop".into()),
            archive: None,
            duration: Some("2h".into()),
        };
        assert_eq!(
            serde_json::to_string(&m).unwrap(),
            r#"{"Mount":{"host":"laptop","repo":"laptop","archive":null,"for":"2h"}}"#
        );
        let ok: Reply = Ok(Response::Handled);
        assert_eq!(serde_json::to_string(&ok).unwrap(), r#"{"Ok":"Handled"}"#);
        let err: Reply = Err("nope".into());
        assert_eq!(serde_json::to_string(&err).unwrap(), r#"{"Err":"nope"}"#);
    }

    #[test]
    fn unknown_fields_are_ignored() {
        // A newer daemon may add fields; an older CLI must still parse.
        let line = r#"{"Ok":{"Version":{"version":"9.9.9","build":"x"}}}"#;
        let reply: Reply = serde_json::from_str(line).unwrap();
        assert!(matches!(reply, Ok(Response::Version { .. })));
    }

    #[test]
    fn status_from_an_older_daemon_parses() {
        // M1's Status had no repos, mounts or setup_mode.
        let line = r#"{"version":"0.1.0","shutting_down":false,"config_error":null,
            "hosts":[{"name":"h","targets":[{"repo":"r","last_success":null,"running":null}]}],
            "running":[]}"#;
        let s: Status = serde_json::from_str(line).unwrap();
        assert!(s.repos.is_empty() && !s.hosts[0].targets[0].due);
    }

    #[test]
    fn run_status_round_trips() {
        for s in [
            RunStatus::Queued,
            RunStatus::Running,
            RunStatus::Succeeded,
            RunStatus::SucceededWithWarnings,
            RunStatus::Failed,
            RunStatus::Cancelled,
            RunStatus::Interrupted,
        ] {
            assert_eq!(RunStatus::parse(s.as_str()), s);
        }
    }
}
