//! Borg 1.4.

use serde::Deserialize;

use super::{BorgBackend, CreateSpec, LOCK_WAIT_SECS, LogLine, MountSpec, host_archive_glob};
use crate::config::Retention;
use crate::ipc::{ArchiveInfo, ArchiveSizes, ArchiveStats, RunStatus};

fn lock_wait() -> Vec<String> {
    argv!["--lock-wait", LOCK_WAIT_SECS]
}

#[derive(Deserialize)]
struct JsonArchive {
    id: String,
    name: String,
    start: Option<String>,
    end: Option<String>,
    hostname: Option<String>,
    stats: Option<JsonStats>,
}

#[derive(Deserialize)]
struct JsonStats {
    nfiles: u64,
    original_size: u64,
    compressed_size: u64,
    deduplicated_size: u64,
}

#[derive(Deserialize)]
struct JsonArchives {
    archives: Vec<JsonArchive>,
}

fn parse_archives(stdout: &str) -> Result<Vec<ArchiveInfo>, String> {
    let start = stdout.find('{').ok_or("no JSON in borg's output")?;
    let a: JsonArchives =
        serde_json::from_str(&stdout[start..]).map_err(|e| format!("borg's JSON: {e}"))?;
    Ok(a.archives
        .into_iter()
        .map(|a| ArchiveInfo {
            id: a.id,
            name: a.name,
            start: a.start,
            end: a.end,
            hostname: a.hostname,
            stats: a.stats.map(|s| ArchiveSizes {
                nfiles: s.nfiles,
                original_size: s.original_size,
                compressed_size: s.compressed_size,
                deduplicated_size: s.deduplicated_size,
            }),
        })
        .collect())
}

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

    fn serve_env(&self, _append_only: bool) -> Vec<(&'static str, &'static str)> {
        Vec::new()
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
        a.extend(lock_wait());
        for x in spec.exclude {
            a.extend(argv!["--exclude", x]);
        }
        a.push(format!("::{}-{{now:%Y-%m-%dT%H:%M:%S}}", spec.host));
        a.extend(spec.sources.iter().cloned());
        a
    }

    fn mount_args(&self, spec: &MountSpec) -> Vec<String> {
        let mut a = argv!["mount", "--foreground"];
        if !spec.options.is_empty() {
            a.extend(argv!["-o", spec.options.join(",")]);
        }
        a.push(match spec.archive {
            Some(name) => format!("::{name}"),
            None => "::".into(),
        });
        a.push(spec.mount_point.into());
        a
    }

    fn init_args(&self) -> Vec<String> {
        argv![
            "init",
            "--encryption",
            "repokey-blake2",
            "--make-parent-dirs",
        ]
    }

    fn prune_args(&self, host: &str, keep: &Retention) -> Vec<String> {
        let mut a = argv!["prune", "--log-json", "--list"];
        a.extend(lock_wait());
        a.extend(argv!["--glob-archives", host_archive_glob(host)]);
        for (flag, n) in [
            ("--keep-hourly", keep.hourly),
            ("--keep-daily", keep.daily),
            ("--keep-weekly", keep.weekly),
            ("--keep-monthly", keep.monthly),
            ("--keep-yearly", keep.yearly),
        ] {
            if n > 0 {
                a.extend(argv![flag, n]);
            }
        }
        a
    }

    fn compact_args(&self) -> Vec<String> {
        let mut a = argv!["compact", "--log-json"];
        a.extend(lock_wait());
        a
    }

    fn check_args(&self) -> Vec<String> {
        let mut a = argv!["check", "--log-json"];
        a.extend(lock_wait());
        a
    }

    fn list_args(&self) -> Vec<String> {
        let mut a = argv!["list", "--json", "--log-json"];
        a.extend(lock_wait());
        a
    }

    fn info_args(&self) -> Vec<String> {
        let mut a = argv!["info", "--json", "--log-json"];
        a.extend(lock_wait());
        a.extend(argv!["--glob-archives", "*"]);
        a
    }

    fn break_lock_args(&self) -> Vec<String> {
        argv!["break-lock"]
    }

    fn parse_list(&self, stdout: &str) -> Result<Vec<ArchiveInfo>, String> {
        parse_archives(stdout)
    }

    fn parse_info(&self, stdout: &str) -> Result<Vec<ArchiveInfo>, String> {
        parse_archives(stdout)
    }

    fn is_checkpoint(&self, name: &str) -> bool {
        // "x.checkpoint" or "x.checkpoint.3"
        match name.rsplit_once(".checkpoint") {
            Some((_, rest)) => {
                rest.is_empty()
                    || rest
                        .strip_prefix('.')
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            }
            None => false,
        }
    }

    fn is_missing_repo_error(&self, message: &str) -> bool {
        message.contains("does not exist") || message.contains("is not a valid repository")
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
    fn prune_args() {
        let a = V1
            .prune_args(
                "laptop",
                &Retention {
                    hourly: 24,
                    daily: 7,
                    weekly: 0,
                    monthly: 12,
                    yearly: 5,
                },
            )
            .join(" ");
        assert!(
            a.contains("--glob-archives laptop-????-??-??T??:??:??"),
            "{a}"
        );
        assert!(a.contains("--keep-hourly 24 --keep-daily 7 --keep-monthly 12 --keep-yearly 5"));
        assert!(!a.contains("weekly"));
        assert!(a.contains("--lock-wait 120"));
    }

    #[test]
    fn archive_lists() {
        let list = r#"{"archives": [{"archive": "h-1", "barchive": "h-1", "id": "0ab6", "name": "h-1",
            "start": "2026-11-30T08:20:16.000000", "time": "2026-11-30T08:20:16.000000"}],
            "encryption": {"mode": "repokey-blake2"}, "repository": {"id": "r"}}"#;
        let a = V1.parse_list(list).unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].id, "0ab6");
        assert!(a[0].stats.is_none());
        let info = r#"{"archives": [{"id": "0ab6", "name": "h-1", "start": "s", "end": "e",
            "hostname": "laptop", "stats": {"compressed_size": 46, "deduplicated_size": 0,
            "nfiles": 1, "original_size": 3}, "command_line": ["borg"]}]}"#;
        let a = V1.parse_info(info).unwrap();
        assert_eq!(a[0].stats.as_ref().unwrap().nfiles, 1);
        assert_eq!(a[0].hostname.as_deref(), Some("laptop"));
        assert!(V1.parse_list("nope").is_err());
    }

    #[test]
    fn checkpoints() {
        assert!(V1.is_checkpoint("laptop-2026-11-30T01:00:00.checkpoint"));
        assert!(V1.is_checkpoint("laptop-2026-11-30T01:00:00.checkpoint.2"));
        assert!(!V1.is_checkpoint("laptop-2026-11-30T01:00:00"));
        assert!(!V1.is_checkpoint("x.checkpoint.y"));
    }

    #[test]
    fn mount_args() {
        let a = V1.mount_args(&MountSpec {
            archive: Some("laptop-1"),
            mount_point: "/home/me/borg-cube/laptop",
            options: &["allow_other".into()],
        });
        assert_eq!(
            a,
            [
                "mount",
                "--foreground",
                "-o",
                "allow_other",
                "::laptop-1",
                "/home/me/borg-cube/laptop"
            ]
        );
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
