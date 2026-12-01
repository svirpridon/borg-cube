//! What every job shares: how it learns it must stop (cancel or daemon
//! shutdown), and how it reports its result.

use tokio::sync::watch;

use crate::ipc::{ArchiveStats, RunStatus};

/// How long a cancelled or interrupted borg gets to save a checkpoint or
/// roll back before it is killed.
pub const STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reason {
    Cancelled,
    Shutdown,
}

impl Reason {
    pub fn status(self) -> RunStatus {
        match self {
            Reason::Cancelled => RunStatus::Cancelled,
            Reason::Shutdown => RunStatus::Interrupted,
        }
    }
    pub fn text(self) -> &'static str {
        match self {
            Reason::Cancelled => "cancelled",
            Reason::Shutdown => "interrupted: daemon shutting down",
        }
    }
}

/// Fires on a cancel of this job or on daemon shutdown.
pub struct Stop {
    cancel: watch::Receiver<bool>,
    shutdown: watch::Receiver<bool>,
    cancel_open: bool,
    shutdown_open: bool,
}

impl Stop {
    pub fn new(cancel: watch::Receiver<bool>, shutdown: watch::Receiver<bool>) -> Stop {
        Stop {
            cancel,
            shutdown,
            cancel_open: true,
            shutdown_open: true,
        }
    }

    pub fn now(&self) -> Option<Reason> {
        if *self.shutdown.borrow() {
            Some(Reason::Shutdown)
        } else if *self.cancel.borrow() {
            Some(Reason::Cancelled)
        } else {
            None
        }
    }

    pub async fn stopped(&mut self) -> Reason {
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

    pub async fn or_stop<T>(
        &mut self,
        fut: impl std::future::Future<Output = T>,
    ) -> Result<T, Reason> {
        tokio::select! {
            v = fut => Ok(v),
            r = self.stopped() => Err(r),
        }
    }

    /// `or_stop` for a step that can fail.
    pub async fn run<T>(
        &mut self,
        fut: impl std::future::Future<Output = Result<T, String>>,
    ) -> Result<T, JobError> {
        Ok(self.or_stop(fut).await??)
    }
}

/// Why a step of a job didn't produce its result: it failed, or the job
/// was told to stop. `?` converts both, and a job's result is made from it.
#[derive(Debug, Clone, PartialEq)]
pub enum JobError {
    Failed(String),
    Stopped(Reason),
}

impl From<String> for JobError {
    fn from(e: String) -> Self {
        JobError::Failed(e)
    }
}

impl From<Reason> for JobError {
    fn from(r: Reason) -> Self {
        JobError::Stopped(r)
    }
}

impl From<JobError> for Finished {
    fn from(e: JobError) -> Self {
        match e {
            JobError::Failed(e) => Finished::failed(e),
            JobError::Stopped(r) => Finished::stopped(r),
        }
    }
}

impl std::fmt::Display for JobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JobError::Failed(e) => f.write_str(e),
            JobError::Stopped(r) => f.write_str(r.text()),
        }
    }
}

/// The result of one job.
#[derive(Debug)]
pub struct Finished {
    pub status: RunStatus,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub archive: Option<ArchiveStats>,
}

impl Finished {
    pub fn ok() -> Finished {
        Finished {
            status: RunStatus::Succeeded,
            exit_code: Some(0),
            error: None,
            archive: None,
        }
    }

    pub fn failed(e: impl Into<String>) -> Finished {
        Finished {
            status: RunStatus::Failed,
            exit_code: None,
            error: Some(e.into()),
            archive: None,
        }
    }

    pub fn stopped(r: Reason) -> Finished {
        Finished {
            status: r.status(),
            exit_code: None,
            error: Some(r.text().into()),
            archive: None,
        }
    }
}

/// `fut` with a time limit, as one `Result`: its own error, or "timed out".
/// (`tokio::time::timeout` alone nests the two.)
pub async fn within<T, E: std::fmt::Display>(
    limit: std::time::Duration,
    fut: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, String> {
    match tokio::time::timeout(limit, fut).await {
        Ok(r) => r.map_err(|e| e.to_string()),
        Err(_) => Err("timed out".into()),
    }
}

/// "exit N", or "killed by a signal".
pub fn exit_text(code: Option<i32>) -> String {
    match code {
        Some(c) => format!("exit {c}"),
        None => "killed by a signal".into(),
    }
}

/// "<what> failed (exit N): <borg's last error>".
pub fn exit_error(what: &str, code: Option<i32>, last_error: Option<&str>) -> String {
    format!(
        "{what} failed ({}){}",
        exit_text(code),
        last_error.map(|e| format!(": {e}")).unwrap_or_default()
    )
}

/// Send a signal to a local child's whole process group (the child was
/// started with `process_group(0)`; tokio's `kill` only sends SIGKILL).
pub fn signal_group(pid: Option<u32>, sig: libc::c_int) {
    if let Some(pid) = pid.and_then(|p| i32::try_from(p).ok()).filter(|p| *p > 1) {
        // SAFETY: kill(2) has no memory-safety preconditions.
        unsafe {
            libc::kill(-pid, sig);
        }
    }
}
