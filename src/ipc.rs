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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Response {
    Handled,
    Version { version: String },
    Status(Status),
    Runs(Vec<RunInfo>),
    Log { lines: Vec<String> },
    Started { runs: Vec<String> },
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
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Status {
    pub version: String,
    pub shutting_down: bool,
    pub config_error: Option<String>,
    pub hosts: Vec<HostStatus>,
    pub running: Vec<RunInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostStatus {
    pub name: String,
    pub targets: Vec<TargetStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetStatus {
    pub repo: String,
    /// Unix seconds.
    pub last_success: Option<u64>,
    pub running: Option<String>,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunInfo {
    pub id: String,
    pub host: String,
    pub repo: String,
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
}
