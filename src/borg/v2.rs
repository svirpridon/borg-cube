//! Borg 2 (2.0.0b25). Differences from borg 1 that matter here: archive
//! names are a series (archives are told apart by id), `serve --rest
//! --permissions no-delete` enforces append-only on the server, URLs mark
//! an absolute path with `//`, and exit codes 100–127 are warnings.

use serde::Deserialize;

use super::{BorgBackend, CreateSpec, LOCK_WAIT_SECS, LogLine, MountSpec, parse_log_json};
use crate::config::Retention;
use crate::ipc::{ArchiveInfo, ArchiveSizes, ArchiveStats, RunStatus};

pub struct V2;

fn lock_wait() -> Vec<String> {
    argv!["--lock-wait", LOCK_WAIT_SECS]
}

#[derive(Deserialize)]
struct JsonArchive {
    id: String,
    name: String,
    start: Option<String>,
    /// repo-list has `time` instead of `start`
    time: Option<String>,
    end: Option<String>,
    hostname: Option<String>,
    stats: Option<JsonStats>,
}

#[derive(Deserialize, Default)]
struct JsonStats {
    #[serde(default)]
    nfiles: u64,
    #[serde(default)]
    original_size: u64,
    #[serde(default)]
    compressed_size: u64,
    #[serde(default)]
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
            start: a.start.or(a.time),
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

/// `ssh://host/rel/path` is relative to the login's home; an absolute path
/// gets a second slash: `ssh://host//abs/path`.
fn url_path(path: &str) -> String {
    format!("/{path}")
}

impl BorgBackend for V2 {
    fn server_binary(&self) -> &'static str {
        "borg2"
    }

    fn check_version(&self, line: &str) -> Result<(), String> {
        let version = super::version_of(line).unwrap_or("");
        if version.split('.').next() == Some("2") {
            Ok(())
        } else if line.trim().is_empty() {
            Err("borg not found (no output from `--version`)".into())
        } else {
            Err(format!(
                "expected borg 2.x for this repo, found {:?}",
                line.trim()
            ))
        }
    }

    fn serve_args(&self, repo_path: &str, append_only: bool) -> Vec<String> {
        argv![
            "serve",
            "--rest",
            "--backend",
            format!("FILE:{repo_path}"),
            "--restrict-to-repository",
            repo_path,
            "--permissions",
            if append_only { "no-delete" } else { "all" },
        ]
    }

    fn serve_env(&self, _append_only: bool) -> Vec<(&'static str, &'static str)> {
        Vec::new()
    }

    fn client_repo_url(&self, repo_path: &str) -> String {
        format!("ssh://borg-cube{}", url_path(repo_path))
    }

    fn ssh_repo_url(&self, user: &str, host: &str, port: u16, path: &str) -> String {
        format!("ssh://{user}@{host}:{port}{}", url_path(path))
    }

    fn rsh_includes_port(&self) -> bool {
        // borg 2 uses a custom BORG_RSH verbatim, without adding -p.
        true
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
            "--exclude-caches",
        ];
        a.extend(lock_wait());
        for x in spec.exclude {
            a.extend(argv!["--exclude", x]);
        }
        // The archive name is the series: one per host.
        a.push(spec.host.into());
        a.extend(spec.sources.iter().cloned());
        a
    }

    fn mount_args(&self, spec: &MountSpec) -> Vec<String> {
        let mut a = argv!["mount", "--foreground"];
        if !spec.options.is_empty() {
            a.extend(argv!["-o", spec.options.join(",")]);
        }
        if let Some(r) = &spec.archive {
            a.extend(argv!["--match-archives", format!("aid:{}", r.id)]);
        }
        a.push(spec.mount_point.into());
        a
    }

    fn extract_args(&self, archive: &super::ArchiveRef, paths: &[String]) -> Vec<String> {
        let mut a = argv!["extract", "--log-json"];
        a.extend(lock_wait());
        // names are a series: pick the archive by id
        a.push(format!("aid:{}", archive.id));
        a.extend(paths.iter().cloned());
        a
    }

    fn init_args(&self) -> Vec<String> {
        argv!["repo-create", "--encryption", "chacha20-poly1305"]
    }

    fn prune_args(&self, host: &str, keep: &Retention) -> Vec<String> {
        let mut a = argv!["prune", "--log-json", "--list"];
        a.extend(lock_wait());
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
        // The host's series.
        a.push(host.into());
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
        let mut a = argv!["repo-list", "--json", "--log-json"];
        a.extend(lock_wait());
        a
    }

    fn info_args(&self) -> Vec<String> {
        let mut a = argv!["info", "--json", "--log-json"];
        a.extend(lock_wait());
        a.extend(argv!["--match-archives", "sh:*"]);
        a
    }

    fn break_lock_args(&self) -> Vec<String> {
        argv!["break-lock"]
    }

    fn migrate_args(&self, other_repo: &str, create: bool) -> Option<Vec<String>> {
        Some(if create {
            argv![
                "repo-create",
                "--encryption",
                "chacha20-poly1305",
                "--other-repo",
                other_repo,
                "--from-borg1",
            ]
        } else {
            let mut a = argv![
                "transfer",
                "--log-json",
                "--other-repo",
                other_repo,
                "--from-borg1",
                "--recompress",
                "never",
                // borg 1 repos hash chunk ids with BLAKE2, which borg 2
                // doesn't offer, so the data is re-chunked (with borg 1's
                // default parameters, as borg-cube's borg 1 repos use).
                "--chunker-params",
                "buzhash,19,23,21,4095",
            ];
            a.extend(lock_wait());
            a
        })
    }

    fn parse_list(&self, stdout: &str) -> Result<Vec<ArchiveInfo>, String> {
        parse_archives(stdout)
    }

    fn parse_info(&self, stdout: &str) -> Result<Vec<ArchiveInfo>, String> {
        parse_archives(stdout)
    }

    fn is_checkpoint(&self, _name: &str) -> bool {
        false // borg 2 has no checkpoint archives
    }

    fn is_missing_repo_error(&self, message: &str) -> bool {
        message.contains("does not exist")
    }

    fn parse_log_line(&self, line: &str) -> Option<LogLine> {
        parse_log_json(line)
    }

    fn parse_create_stats(&self, stdout: &str) -> Option<ArchiveStats> {
        #[derive(Deserialize)]
        struct Out {
            archive: JsonArchive,
        }
        let start = stdout.find('{')?;
        let o: Out = serde_json::from_str(&stdout[start..]).ok()?;
        let s = o.archive.stats.unwrap_or_default();
        Some(ArchiveStats {
            name: o.archive.name,
            id: o.archive.id,
            nfiles: s.nfiles,
            original_size: s.original_size,
            compressed_size: s.compressed_size,
            deduplicated_size: s.deduplicated_size,
        })
    }

    fn outcome(&self, exit_code: Option<i32>) -> RunStatus {
        match exit_code {
            Some(0) => RunStatus::Succeeded,
            // 1: generic warning; 100–127: specific warnings ("modern" codes)
            Some(1) | Some(100..=127) => RunStatus::SucceededWithWarnings,
            Some(c) if c >= 128 => RunStatus::Interrupted,
            None => RunStatus::Interrupted,
            Some(_) => RunStatus::Failed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::ArchiveRef;
    use super::*;

    #[test]
    fn version_check() {
        assert!(V2.check_version("borg 2.0.0b25").is_ok());
        assert!(V2.check_version("borg2 2.0.0b25").is_ok());
        assert!(
            V2.check_version("borg 1.4.5")
                .unwrap_err()
                .contains("expected borg 2.x")
        );
    }

    #[test]
    fn serve_is_restricted_and_no_delete() {
        let a = V2.serve_args("/srv/borg/l", true).join(" ");
        assert_eq!(
            a,
            "serve --rest --backend FILE:/srv/borg/l --restrict-to-repository /srv/borg/l --permissions no-delete"
        );
        assert!(
            V2.serve_args("/x", false)
                .join(" ")
                .ends_with("--permissions all")
        );
    }

    #[test]
    fn urls() {
        assert_eq!(
            V2.client_repo_url("/srv/borg/l"),
            "ssh://borg-cube//srv/borg/l"
        );
        assert_eq!(V2.client_repo_url("borg/l"), "ssh://borg-cube/borg/l");
        assert_eq!(
            V2.ssh_repo_url("u", "h", 22, "/abs/r"),
            "ssh://u@h:22//abs/r"
        );
        assert_eq!(
            V2.ssh_repo_url("u", "h", 2222, "rel/r"),
            "ssh://u@h:2222/rel/r"
        );
    }

    #[test]
    fn create_names_the_series_after_the_host() {
        let a = V2.create_args(&CreateSpec {
            host: "laptop",
            sources: &["/home".into()],
            exclude: &["*.tmp".into()],
            compression: "zstd,6",
        });
        assert!(
            a.join(" ").ends_with("--exclude *.tmp laptop /home"),
            "{a:?}"
        );
    }

    #[test]
    fn prune_and_mount() {
        let p = V2
            .prune_args(
                "laptop",
                &Retention {
                    hourly: 2,
                    daily: 0,
                    weekly: 0,
                    monthly: 0,
                    yearly: 0,
                },
            )
            .join(" ");
        assert!(p.ends_with("--keep-hourly 2 laptop"), "{p}");
        let m = V2.mount_args(&MountSpec {
            archive: Some(ArchiveRef {
                name: "laptop",
                id: "fa67b0fe",
            }),
            mount_point: "/mnt",
            options: &[],
        });
        assert_eq!(
            m.join(" "),
            "mount --foreground --match-archives aid:fa67b0fe /mnt"
        );
    }

    #[test]
    fn parses_repo_list_and_create() {
        let list = r#"{"archives": [{"archive": "laptop", "comment": "", "hostname": "h",
            "id": "fa67", "name": "laptop", "tags": "", "time": "2026-11-30T15:08:28.400262+00:00",
            "username": "root"}], "encryption": {"mode": "chacha20-poly1305"}}"#;
        let a = V2.parse_list(list).unwrap();
        assert_eq!(
            a[0].start.as_deref(),
            Some("2026-11-30T15:08:28.400262+00:00")
        );
        let create = r#"{"archive": {"id": "fa67", "name": "laptop", "start": "s", "end": "e",
            "stats": {"deduplicated_size": 437, "nfiles": 1, "original_size": 38, "files_stats": {}}}}"#;
        let s = V2.parse_create_stats(create).unwrap();
        assert_eq!(
            (s.nfiles, s.original_size, s.deduplicated_size),
            (1, 38, 437)
        );
    }

    #[test]
    fn modern_exit_codes() {
        assert_eq!(V2.outcome(Some(0)), RunStatus::Succeeded);
        assert_eq!(V2.outcome(Some(107)), RunStatus::SucceededWithWarnings);
        assert_eq!(V2.outcome(Some(13)), RunStatus::Failed);
        assert_eq!(V2.outcome(Some(2)), RunStatus::Failed);
        assert_eq!(V2.outcome(Some(130)), RunStatus::Interrupted);
    }
}
