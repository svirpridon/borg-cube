//! Borg 1.4.

use serde::Deserialize;

use super::{BorgBackend, CreateSpec, LogLine};
use crate::ipc::{ArchiveStats, RunStatus};

pub struct V1;

impl BorgBackend for V1 {
    fn server_binary(&self) -> &'static str {
        "borg"
    }

    fn check_version(&self, line: &str) -> Result<(), String> {
        // "borg 1.4.3"
        let version = line.trim().strip_prefix("borg ").unwrap_or("");
        let major = version.split('.').next().unwrap_or("");
        if major == "1" {
            Ok(())
        } else if line.trim().is_empty() {
            Err("borg not found (no output from `--version`)".into())
        } else {
            Err(format!(
                "expected borg 1.x for this repo, found {:?}",
                line.trim()
            ))
        }
    }

    fn serve_args(&self, repo_path: &str, append_only: bool) -> Vec<String> {
        let mut a = argv!["serve", "--restrict-to-repository", repo_path];
        if append_only {
            a.push("--append-only".into());
        }
        a
    }

    fn client_repo_url(&self, repo_path: &str) -> String {
        if repo_path.starts_with('/') {
            format!("ssh://borg-cube{repo_path}")
        } else {
            // borg 1: "/./" means relative to the login's home.
            format!("ssh://borg-cube/./{repo_path}")
        }
    }

    fn non_interactive_env(&self) -> Vec<(&'static str, &'static str)> {
        vec![
            ("BORG_RELOCATED_REPO_ACCESS_IS_OK", "no"),
            ("BORG_UNKNOWN_UNENCRYPTED_REPO_ACCESS_IS_OK", "no"),
            ("BORG_CHECK_I_KNOW_WHAT_I_AM_DOING", "NO"),
            ("BORG_DELETE_I_KNOW_WHAT_I_AM_DOING", "NO"),
        ]
    }

    fn passphrase_env(&self) -> &'static str {
        "BORG_PASSPHRASE"
    }

    fn create_args(&self, spec: &CreateSpec) -> Vec<String> {
        let mut a = argv![
            "create",
            "--log-json",
            "--json",
            "--compression",
            spec.compression,
            "--checkpoint-interval",
            "300",
            "--exclude-caches",
        ];
        for x in spec.exclude {
            a.extend(argv!["--exclude", x]);
        }
        a.push(format!("::{}-{{now:%Y-%m-%dT%H:%M:%S}}", spec.host));
        a.extend(spec.sources.iter().cloned());
        a
    }

    fn parse_log_line(&self, line: &str) -> Option<LogLine> {
        let line = line.trim_end();
        if line.is_empty() {
            return None;
        }
        #[derive(Deserialize)]
        struct J {
            #[serde(rename = "type")]
            kind: String,
            levelname: Option<String>,
            message: Option<String>,
        }
        match serde_json::from_str::<J>(line) {
            Ok(j) if j.kind == "log_message" => Some(LogLine {
                level: j.levelname,
                message: j.message.unwrap_or_default(),
            }),
            // progress and file-status lines: not worth a log line
            Ok(_) => None,
            Err(_) => Some(LogLine {
                level: None,
                message: line.to_string(),
            }),
        }
    }

    fn parse_create_stats(&self, stdout: &str) -> Option<ArchiveStats> {
        #[derive(Deserialize)]
        struct Out {
            archive: Archive,
        }
        #[derive(Deserialize)]
        struct Archive {
            name: String,
            id: String,
            stats: Stats,
        }
        #[derive(Deserialize)]
        struct Stats {
            nfiles: u64,
            original_size: u64,
            compressed_size: u64,
            deduplicated_size: u64,
        }
        let start = stdout.find('{')?;
        let o: Out = serde_json::from_str(&stdout[start..]).ok()?;
        Some(ArchiveStats {
            name: o.archive.name,
            id: o.archive.id,
            nfiles: o.archive.stats.nfiles,
            original_size: o.archive.stats.original_size,
            compressed_size: o.archive.stats.compressed_size,
            deduplicated_size: o.archive.stats.deduplicated_size,
        })
    }

    fn outcome(&self, exit_code: Option<i32>) -> RunStatus {
        match exit_code {
            Some(0) => RunStatus::Succeeded,
            Some(1) => RunStatus::SucceededWithWarnings,
            // 128+N: killed by signal N (e.g. our SIGINT on cancel)
            Some(c) if c >= 128 => RunStatus::Interrupted,
            None => RunStatus::Interrupted,
            Some(_) => RunStatus::Failed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_check() {
        assert!(V1.check_version("borg 1.4.3\n").is_ok());
        assert!(
            V1.check_version("borg 2.0.0b14")
                .unwrap_err()
                .contains("expected borg 1.x")
        );
        assert!(V1.check_version("").unwrap_err().contains("not found"));
    }

    #[test]
    fn serve_is_restricted() {
        assert_eq!(
            V1.serve_args("/srv/borg/laptop", true),
            [
                "serve",
                "--restrict-to-repository",
                "/srv/borg/laptop",
                "--append-only"
            ]
        );
        assert!(
            !V1.serve_args("/x", false)
                .contains(&"--append-only".to_string())
        );
    }

    #[test]
    fn client_url() {
        assert_eq!(
            V1.client_repo_url("/srv/borg/laptop"),
            "ssh://borg-cube/srv/borg/laptop"
        );
        assert_eq!(
            V1.client_repo_url("borg/laptop"),
            "ssh://borg-cube/./borg/laptop"
        );
    }

    #[test]
    fn create_args() {
        let sources = argv!["/home", "/etc"];
        let exclude = argv!["*.tmp"];
        let a = V1.create_args(&CreateSpec {
            host: "laptop",
            sources: &sources,
            exclude: &exclude,
            compression: "zstd,6",
        });
        let s = a.join(" ");
        assert!(
            s.starts_with("create --log-json --json --compression zstd,6"),
            "{s}"
        );
        assert!(s.contains("--exclude *.tmp"));
        assert!(
            s.ends_with("::laptop-{now:%Y-%m-%dT%H:%M:%S} /home /etc"),
            "{s}"
        );
    }

    #[test]
    fn log_lines() {
        let l = V1
            .parse_log_line(r#"{"type": "log_message", "time": 1.0, "message": "/home/me/x: open: [Errno 13] Permission denied", "levelname": "WARNING", "name": "borg.archiver"}"#)
            .unwrap();
        assert_eq!(l.level.as_deref(), Some("WARNING"));
        assert!(l.message.contains("Permission denied"));
        assert_eq!(
            V1.parse_log_line(r#"{"type": "progress_percent", "finished": false}"#),
            None
        );
        assert_eq!(
            V1.parse_log_line("plain text").unwrap().message,
            "plain text"
        );
        assert_eq!(V1.parse_log_line("  "), None);
    }

    #[test]
    fn create_stats() {
        let out = r#"borg-cube-pid 211
{"archive": {"name": "laptop-2026-11-30T03:40:03", "id": "a16e", "start": "2026-11-30T03:40:04.000000",
 "stats": {"compressed_size": 300180, "deduplicated_size": 300180, "nfiles": 4, "original_size": 300010}},
 "repository": {"id": "x", "location": "ssh://borg-cube/srv/borg/laptop"}}"#;
        let s = V1.parse_create_stats(out).unwrap();
        assert_eq!(s.nfiles, 4);
        assert_eq!(s.original_size, 300010);
        assert_eq!(s.name, "laptop-2026-11-30T03:40:03");
    }

    #[test]
    fn outcomes() {
        assert_eq!(V1.outcome(Some(0)), RunStatus::Succeeded);
        assert_eq!(V1.outcome(Some(1)), RunStatus::SucceededWithWarnings);
        assert_eq!(V1.outcome(Some(2)), RunStatus::Failed);
        assert_eq!(V1.outcome(Some(130)), RunStatus::Interrupted);
        assert_eq!(V1.outcome(None), RunStatus::Interrupted);
    }
}
