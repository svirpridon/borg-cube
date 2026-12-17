//! All borg invocation and output parsing lives here (borg 1.4; PLAN.md
//! "Borg"). Nothing else builds borg arguments.

use serde::Deserialize;

use crate::config::{Remote, Repo, RepoLocation, Retention};
use crate::ipc::{ArchiveInfo, ArchiveSizes, ArchiveStats, RunStatus};
use crate::paths;
use crate::ssh;

/// Builds a borg argument list, turning each item into an owned `String`
/// (`&str`, `String` and numbers all work).
macro_rules! argv {
    ($($a:expr),* $(,)?) => {
        vec![$(::std::string::ToString::to_string(&$a)),*]
    };
}

/// The server's borg binary.
pub const BINARY: &str = "borg";

/// How long borg waits for a repo lock held by someone else. borg-cube's
/// own per-repo mutex means this only matters for a stale lock, or for
/// something outside borg-cube using the repo.
pub const LOCK_WAIT_SECS: u32 = 120;

fn lock_wait() -> Vec<String> {
    argv!["--lock-wait", LOCK_WAIT_SECS]
}

/// The passphrase variable.
pub const PASSPHRASE_ENV: &str = "BORG_PASSPHRASE";

/// Environment that keeps borg from ever prompting (on the client its
/// stdin would be the rest of the bootstrap script).
pub const NON_INTERACTIVE_ENV: &[(&str, &str)] = &[
    ("BORG_RELOCATED_REPO_ACCESS_IS_OK", "no"),
    ("BORG_UNKNOWN_UNENCRYPTED_REPO_ACCESS_IS_OK", "no"),
    ("BORG_CHECK_I_KNOW_WHAT_I_AM_DOING", "NO"),
    ("BORG_DELETE_I_KNOW_WHAT_I_AM_DOING", "NO"),
];

/// What a `create` needs.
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

// ---------------------------------------------------------------- versions

/// The version from a `--version` line: "borg 1.4.3".
pub fn version_of(line: &str) -> Option<&str> {
    let mut w = line.split_whitespace();
    match (w.next(), w.next()) {
        (Some(prog), Some(v)) if prog.starts_with("borg") => Some(v),
        _ => None,
    }
}

/// Check the first line of `<borg_command> --version` from a client or
/// repo host: it must be borg 1.x.
pub fn check_version(line: &str) -> Result<(), String> {
    let major = version_of(line).and_then(|v| v.split('.').next());
    if major == Some("1") {
        Ok(())
    } else if line.trim().is_empty() {
        Err("borg not found (no output from `--version`)".into())
    } else {
        Err(format!("expected borg 1.x, found {:?}", line.trim()))
    }
}

// ---------------------------------------------------------------- client side

/// Arguments after the binary for `serve`, restricted to one repo.
pub fn serve_args(repo_path: &str, append_only: bool) -> Vec<String> {
    let mut a = argv!["serve", "--restrict-to-repository", repo_path];
    if append_only {
        a.push("--append-only".into());
    }
    a
}

/// "/./" in an ssh URL means relative to the login's home.
fn url_path(path: &str) -> String {
    if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/./{path}")
    }
}

/// The repo URL the client uses. The host part is a dummy (the relay
/// ignores it); the path must match `serve --restrict-to-repository`, and
/// must be the same on every run, or borg sees a relocated repo.
pub fn client_repo_url(repo_path: &str) -> String {
    format!("ssh://borg-cube{}", url_path(repo_path))
}

/// Arguments after `borg_command` for a `create`.
pub fn create_args(spec: &CreateSpec) -> Vec<String> {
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

/// Arguments after `mount_command` for a foreground `mount` of the whole
/// repo (one dir per archive) or one archive, with extra FUSE options.
pub fn mount_args(archive: Option<&str>, mount_point: &str, options: &[String]) -> Vec<String> {
    let mut a = argv!["mount", "--foreground"];
    if !options.is_empty() {
        a.extend(argv!["-o", options.join(",")]);
    }
    a.push(format!("::{}", archive.unwrap_or("")));
    a.push(mount_point.into());
    a
}

/// Arguments after `borg_command` to extract an archive (or some of its
/// paths, as stored: without a leading `/`) into the current directory.
pub fn extract_args(archive: &str, paths: &[String]) -> Vec<String> {
    let mut a = argv!["extract", "--log-json"];
    a.extend(lock_wait());
    a.push(format!("::{archive}"));
    a.extend(paths.iter().cloned());
    a
}

// ---------------------------------------------------------------- server side
// The repo comes from BORG_REPO (see `server_env`).

pub fn init_args() -> Vec<String> {
    argv![
        "init",
        "--encryption",
        "repokey-blake2",
        "--make-parent-dirs",
    ]
}

/// Prune one host's archives.
pub fn prune_args(host: &str, keep: &Retention) -> Vec<String> {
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

pub fn compact_args() -> Vec<String> {
    let mut a = argv!["compact", "--log-json"];
    a.extend(lock_wait());
    a
}

pub fn check_args() -> Vec<String> {
    let mut a = argv!["check", "--log-json"];
    a.extend(lock_wait());
    a
}

/// `check --repair`, optionally with `--verify-data` (without it, repair
/// can't see a chunk whose segment CRC is fine but whose data is not).
/// Only `msg repair --yes` runs it; `server_env` answers borg's prompt.
pub fn repair_args(verify_data: bool) -> Vec<String> {
    let mut a = argv!["check", "--repair"];
    if verify_data {
        a.push("--verify-data".into());
    }
    a.push("--log-json".into());
    a.extend(lock_wait());
    a
}

/// A check that also decrypts and authenticates every data chunk. Plain
/// `check` only tests the segment CRCs, which the repo side computes over
/// whatever bytes it was handed, so it can't see a chunk damaged before
/// the write (in the server's memory, in the tunnel, during compact).
pub fn verify_args() -> Vec<String> {
    let mut a = argv!["check", "--verify-data", "--log-json"];
    a.extend(lock_wait());
    a
}

/// Cheap archive list: ids, names, times.
pub fn list_args() -> Vec<String> {
    let mut a = argv!["list", "--json", "--log-json"];
    a.extend(lock_wait());
    a
}

/// Archive list with stats (slow: reads every archive's metadata).
pub fn info_args() -> Vec<String> {
    let mut a = argv!["info", "--json", "--log-json"];
    a.extend(lock_wait());
    a.extend(argv!["--glob-archives", "*"]);
    a
}

pub fn break_lock_args() -> Vec<String> {
    argv!["break-lock"]
}

/// The repo's key (repokey: stored in the repo's `config`), printed to
/// stdout. It is still protected by the passphrase, and exporting it
/// doesn't need the passphrase. A client can rewrite the stored key
/// through its append-only tunnel (`key change-passphrase`, or `key
/// import` of other key material), so the server keeps a copy and
/// compares it after every client job.
pub fn key_export_args() -> Vec<String> {
    argv!["key", "export"]
}

/// The repo URL the *server's* borg uses: the local path, or ssh to the
/// repo host.
pub fn server_repo_url(repo: &Repo) -> String {
    match &repo.location {
        RepoLocation::Local { path } => path.display().to_string(),
        RepoLocation::Remote(r) => {
            format!(
                "ssh://{}@{}:{}{}",
                r.user,
                r.host,
                r.port,
                url_path(&r.path)
            )
        }
    }
}

/// `borg <args>` on the repo host, over the server's ssh: the argv to run
/// on the server.
pub fn on_repo_host(repo: &Repo, r: &Remote, args: Vec<String>) -> Vec<String> {
    let t = ssh::Target::repo(repo, r);
    let mut v = vec!["ssh".to_string()];
    v.extend(ssh::base_args(&t));
    v.push(t.destination());
    // ssh joins remote words into one string for the remote shell.
    let mut remote = vec![r.borg_path.clone()];
    remote.extend(args);
    v.push(crate::shell::join(&remote));
    v
}

/// The argv the job listener runs per connection: `borg serve`, restricted
/// to the repo, locally or on the repo host. Built only from the config,
/// so the client cannot change the restriction or drop append-only.
pub fn serve_argv(repo: &Repo) -> Vec<String> {
    let args = serve_args(&repo.serve_path(), repo.append_only);
    match &repo.location {
        RepoLocation::Local { .. } => {
            let mut v = vec![BINARY.to_string()];
            v.extend(args);
            v
        }
        RepoLocation::Remote(r) => on_repo_host(repo, r, args),
    }
}

/// Environment for a server-side borg running `args` against `repo`. The
/// passphrase is only ever in this environment, never in argv. Borg's
/// "are you sure" for `check --repair` is answered yes only for a repair.
pub fn server_env(repo: &Repo, passphrase: &str, args: &[String]) -> Vec<(String, String)> {
    let repair = args.iter().any(|a| a == "--repair");
    let mut env: Vec<(String, String)> = vec![
        ("BORG_REPO".into(), server_repo_url(repo)),
        (PASSPHRASE_ENV.into(), passphrase.into()),
        // borg's cache, security dir (nonces, known repo locations) and
        // config live on the state volume, so they survive restarts.
        (
            "BORG_BASE_DIR".into(),
            paths::state_dir().join("borg").display().to_string(),
        ),
    ];
    for (k, v) in NON_INTERACTIVE_ENV {
        let v = if repair && *k == "BORG_CHECK_I_KNOW_WHAT_I_AM_DOING" {
            "YES"
        } else {
            v
        };
        env.push((k.to_string(), v.to_string()));
    }
    if let RepoLocation::Remote(r) = &repo.location {
        // borg adds `-p` from the repo URL itself.
        let mut rsh = vec!["ssh".to_string()];
        rsh.extend(ssh::base_args_without_port(&ssh::Target::repo(repo, r)));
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

// ---------------------------------------------------------------- output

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

fn json_after_noise<'a, T: Deserialize<'a>>(stdout: &'a str) -> Result<T, String> {
    let start = stdout.find('{').ok_or("no JSON in borg's output")?;
    serde_json::from_str(&stdout[start..]).map_err(|e| format!("borg's JSON: {e}"))
}

/// The archives from `list --json` or `info --json`.
pub fn parse_archives(stdout: &str) -> Result<Vec<ArchiveInfo>, String> {
    #[derive(Deserialize)]
    struct JsonArchives {
        archives: Vec<JsonArchive>,
    }
    let a: JsonArchives = json_after_noise(stdout)?;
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

/// Stats from `create --json` stdout.
pub fn parse_create_stats(stdout: &str) -> Option<ArchiveStats> {
    #[derive(Deserialize)]
    struct Out {
        archive: JsonArchive,
    }
    let o: Out = json_after_noise(stdout).ok()?;
    let s = o.archive.stats?;
    Some(ArchiveStats {
        name: o.archive.name,
        id: o.archive.id,
        nfiles: s.nfiles,
        original_size: s.original_size,
        compressed_size: s.compressed_size,
        deduplicated_size: s.deduplicated_size,
    })
}

/// Partial archives left by an interrupted create ("x.checkpoint",
/// "x.checkpoint.3"). They are not backups, borg removes them itself, and
/// the index ignores them.
pub fn is_checkpoint(name: &str) -> bool {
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

/// True if borg's stderr says the repo doesn't exist yet.
pub fn is_missing_repo_error(message: &str) -> bool {
    message.contains("does not exist") || message.contains("is not a valid repository")
}

/// True if borg's stderr says the passphrase doesn't open the repo's key.
pub fn is_wrong_passphrase_error(message: &str) -> bool {
    message.starts_with("Passphrase supplied") && message.contains("is incorrect")
}

/// The output of `key export`, if it looks like a borg key ("BORG_KEY
/// <repo id>" and the key's base64), with line endings normalised.
pub fn parse_key_export(stdout: &str) -> Option<String> {
    let lines: Vec<&str> = stdout.lines().map(str::trim_end).collect();
    let first = lines.iter().position(|l| l.starts_with("BORG_KEY "))?;
    let key: Vec<&str> = lines[first..]
        .iter()
        .copied()
        .take_while(|l| !l.is_empty())
        .collect();
    (key.len() > 1).then(|| key.join("\n") + "\n")
}

/// An archive's `start` from `list --json` as unix seconds. borg 1.4
/// prints it in the server's local time, without a zone.
pub fn start_unix(start: &str) -> Option<i64> {
    let t = chrono::NaiveDateTime::parse_from_str(start, "%Y-%m-%dT%H:%M:%S%.f").ok()?;
    let t = t.and_local_timezone(chrono::Local).earliest()?;
    Some(t.timestamp())
}

/// One line of `--log-json` stderr.
pub fn parse_log_line(line: &str) -> Option<LogLine> {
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

/// Map borg's exit code (None = killed by a signal).
pub fn outcome(exit_code: Option<i32>) -> RunStatus {
    match exit_code {
        Some(0) => RunStatus::Succeeded,
        Some(1) => RunStatus::SucceededWithWarnings,
        // 128+N: killed by signal N (e.g. our SIGINT on cancel)
        Some(c) if c >= 128 => RunStatus::Interrupted,
        None => RunStatus::Interrupted,
        Some(_) => RunStatus::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> crate::config::Config {
        crate::config::parse(
            r#"
[web]
origin = "https://b.example.com"
[vault.localhost]
path = "/srv/borg"
[vault.off]
user = "zh1"
host = "zh1.rsync.net"
path = "borg"
borg_path = "borg14"
host_key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKey"
[backup.laptop]
vaults = ["localhost", "off"]
user = "me"
host_key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKey"
sources = ["/home"]
"#,
        )
        .unwrap()
    }

    #[test]
    fn server_urls() {
        let c = cfg();
        assert_eq!(
            server_repo_url(&c.repos["laptop@localhost"]),
            "/srv/borg/laptop"
        );
        assert_eq!(
            server_repo_url(&c.repos["laptop@off"]),
            "ssh://zh1@zh1.rsync.net:22/./borg/laptop"
        );
    }

    #[test]
    fn server_env_for_remote() {
        let c = cfg();
        let env = server_env(&c.repos["laptop@off"], "pw", &check_args());
        let get = |k: &str| env.iter().find(|(a, _)| a == k).map(|(_, v)| v.clone());
        assert_eq!(get("BORG_PASSPHRASE").as_deref(), Some("pw"));
        assert_eq!(get("BORG_REMOTE_PATH").as_deref(), Some("borg14"));
        let rsh = get("BORG_RSH").unwrap();
        assert!(rsh.starts_with("ssh -F /dev/null"), "{rsh}");
        assert!(rsh.contains("HostKeyAlias=borg-cube.vault.off"), "{rsh}");
        assert!(!rsh.contains("-p 22"), "borg adds the port itself: {rsh}");
        // local repos need no ssh
        let env = server_env(&c.repos["laptop@localhost"], "pw", &check_args());
        assert!(!env.iter().any(|(k, _)| k == "BORG_RSH"));
    }

    #[test]
    fn only_a_repair_says_yes_to_borg() {
        let c = cfg();
        let r = &c.repos["laptop@localhost"];
        let ack = |args: &[String]| {
            let env = server_env(r, "pw", args);
            let v: Vec<_> = (env.iter())
                .filter(|(k, _)| k == "BORG_CHECK_I_KNOW_WHAT_I_AM_DOING")
                .map(|(_, v)| v.as_str())
                .collect();
            assert_eq!(v.len(), 1, "set exactly once");
            v[0].to_string()
        };
        for args in [
            check_args(),
            verify_args(),
            prune_args("laptop", &r.retention),
        ] {
            assert_eq!(ack(&args), "NO", "{args:?}");
        }
        assert_eq!(ack(&repair_args(false)), "YES");
        assert_eq!(ack(&repair_args(true)), "YES");
        assert!(
            repair_args(true)
                .join(" ")
                .starts_with("check --repair --verify-data")
        );
        assert!(!repair_args(false).contains(&"--verify-data".to_string()));
        // the client's environment never says yes
        assert!(NON_INTERACTIVE_ENV.iter().all(|(_, v)| *v != "YES"));
    }

    #[test]
    fn versions() {
        assert_eq!(version_of("borg 1.4.3\n"), Some("1.4.3"));
        assert_eq!(version_of("sh: borg: not found"), None);
        assert!(check_version("borg 1.4.3\n").is_ok());
        assert!(
            check_version("borg 2.0.0b14")
                .unwrap_err()
                .contains("expected borg 1.x")
        );
        assert!(check_version("").unwrap_err().contains("not found"));
    }

    #[test]
    fn local_serve_is_restricted_and_append_only() {
        let c = cfg();
        let a = serve_argv(&c.repos["laptop@localhost"]);
        assert_eq!(a[0], "borg");
        assert_eq!(
            a[1..3],
            ["serve".to_string(), "--restrict-to-repository".into()]
        );
        assert_eq!(a[3], "/srv/borg/laptop");
        assert_eq!(a[4], "--append-only");
    }

    #[test]
    fn remote_serve_goes_through_server_ssh() {
        let c = cfg();
        let a = serve_argv(&c.repos["laptop@off"]);
        let s = a.join(" ");
        assert_eq!(a[0], "ssh");
        assert!(s.contains("HostKeyAlias=borg-cube.vault.off"), "{s}");
        assert!(s.contains("StrictHostKeyChecking=yes"));
        assert!(
            s.ends_with(
                "zh1@zh1.rsync.net borg14 serve --restrict-to-repository borg/laptop --append-only"
            ),
            "{s}"
        );
    }

    #[test]
    fn host_glob_is_exact() {
        assert_eq!(host_archive_glob("laptop"), "laptop-????-??-??T??:??:??");
    }

    #[test]
    fn serve_is_restricted() {
        assert_eq!(
            serve_args("/srv/borg/laptop", true),
            [
                "serve",
                "--restrict-to-repository",
                "/srv/borg/laptop",
                "--append-only"
            ]
        );
        assert!(!serve_args("/x", false).contains(&"--append-only".to_string()));
    }

    #[test]
    fn client_url() {
        assert_eq!(
            client_repo_url("/srv/borg/laptop"),
            "ssh://borg-cube/srv/borg/laptop"
        );
        assert_eq!(
            client_repo_url("borg/laptop"),
            "ssh://borg-cube/./borg/laptop"
        );
    }

    #[test]
    fn create() {
        let sources = argv!["/home", "/etc"];
        let exclude = argv!["*.tmp"];
        let a = create_args(&CreateSpec {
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
        let l = parse_log_line(r#"{"type": "log_message", "time": 1.0, "message": "/home/me/x: open: [Errno 13] Permission denied", "levelname": "WARNING", "name": "borg.archiver"}"#)
            .unwrap();
        assert_eq!(l.level.as_deref(), Some("WARNING"));
        assert!(l.message.contains("Permission denied"));
        assert_eq!(
            parse_log_line(r#"{"type": "progress_percent", "finished": false}"#),
            None
        );
        assert_eq!(parse_log_line("plain text").unwrap().message, "plain text");
        assert_eq!(parse_log_line("  "), None);
    }

    #[test]
    fn create_stats() {
        let out = r#"borg-cube-pid 211
{"archive": {"name": "laptop-2026-11-30T03:40:03", "id": "a16e", "start": "2026-11-30T03:40:04.000000",
 "stats": {"compressed_size": 300180, "deduplicated_size": 300180, "nfiles": 4, "original_size": 300010}},
 "repository": {"id": "x", "location": "ssh://borg-cube/srv/borg/laptop"}}"#;
        let s = parse_create_stats(out).unwrap();
        assert_eq!(s.nfiles, 4);
        assert_eq!(s.original_size, 300010);
        assert_eq!(s.name, "laptop-2026-11-30T03:40:03");
    }

    #[test]
    fn prune() {
        let a = prune_args(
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
    fn check_and_verify() {
        let c = check_args().join(" ");
        let v = verify_args().join(" ");
        assert!(
            !c.contains("--verify-data") && !c.contains("--repair"),
            "{c}"
        );
        assert!(v.starts_with("check --verify-data"), "{v}");
        assert!(!v.contains("--repair"), "{v}");
        assert!(c.contains("--lock-wait 120") && v.contains("--lock-wait 120"));
    }

    #[test]
    fn archive_lists() {
        let list = r#"{"archives": [{"archive": "h-1", "barchive": "h-1", "id": "0ab6", "name": "h-1",
            "start": "2026-11-30T08:20:16.000000", "time": "2026-11-30T08:20:16.000000"}],
            "encryption": {"mode": "repokey-blake2"}, "repository": {"id": "r"}}"#;
        let a = parse_archives(list).unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].id, "0ab6");
        assert!(a[0].stats.is_none());
        let info = r#"{"archives": [{"id": "0ab6", "name": "h-1", "start": "s", "end": "e",
            "hostname": "laptop", "stats": {"compressed_size": 46, "deduplicated_size": 0,
            "nfiles": 1, "original_size": 3}, "command_line": ["borg"]}]}"#;
        let a = parse_archives(info).unwrap();
        assert_eq!(a[0].stats.as_ref().unwrap().nfiles, 1);
        assert_eq!(a[0].hostname.as_deref(), Some("laptop"));
        assert!(parse_archives("nope").is_err());
    }

    #[test]
    fn key_exports() {
        assert_eq!(key_export_args(), ["key", "export"]);
        let out = "BORG_KEY 7d0a61\r\nhqlhbGdv\nrbnbzmq8\n\n";
        assert_eq!(
            parse_key_export(out).as_deref(),
            Some("BORG_KEY 7d0a61\nhqlhbGdv\nrbnbzmq8\n")
        );
        assert_eq!(
            parse_key_export("borg-cube-pid 3\nBORG_KEY 7d\nabc\n").as_deref(),
            Some("BORG_KEY 7d\nabc\n")
        );
        assert_eq!(parse_key_export("BORG_KEY 7d\n"), None, "no key data");
        assert_eq!(parse_key_export("nope"), None);
        assert!(is_wrong_passphrase_error(
            "Passphrase supplied in BORG_PASSPHRASE, by BORG_PASSCOMMAND, or via BORG_PASSPHRASE_FD is incorrect."
        ));
        assert!(!is_wrong_passphrase_error("Repository x does not exist."));
    }

    #[test]
    fn archive_start_times() {
        let t = start_unix("2026-11-30T08:20:16.000000").unwrap();
        let back = chrono::DateTime::from_timestamp(t, 0)
            .unwrap()
            .with_timezone(&chrono::Local)
            .naive_local();
        assert_eq!(back.to_string(), "2026-11-30 08:20:16");
        assert!(start_unix("2026-11-30T08:20:16").is_some());
        assert_eq!(start_unix("s"), None);
    }

    #[test]
    fn checkpoints() {
        assert!(is_checkpoint("laptop-2026-11-30T01:00:00.checkpoint"));
        assert!(is_checkpoint("laptop-2026-11-30T01:00:00.checkpoint.2"));
        assert!(!is_checkpoint("laptop-2026-11-30T01:00:00"));
        assert!(!is_checkpoint("x.checkpoint.y"));
    }

    #[test]
    fn mount() {
        assert_eq!(
            mount_args(
                Some("laptop-1"),
                "/home/me/borg-cube/laptop",
                &["allow_other".into()]
            ),
            [
                "mount",
                "--foreground",
                "-o",
                "allow_other",
                "::laptop-1",
                "/home/me/borg-cube/laptop"
            ]
        );
        assert_eq!(
            mount_args(None, "/m", &[]),
            ["mount", "--foreground", "::", "/m"]
        );
    }

    #[test]
    fn outcomes() {
        assert_eq!(outcome(Some(0)), RunStatus::Succeeded);
        assert_eq!(outcome(Some(1)), RunStatus::SucceededWithWarnings);
        assert_eq!(outcome(Some(2)), RunStatus::Failed);
        assert_eq!(outcome(Some(130)), RunStatus::Interrupted);
        assert_eq!(outcome(None), RunStatus::Interrupted);
    }
}
