//! The TOML config (PLAN.md "Configuration"): parsing, defaults
//! inheritance and strict validation. Only what varies between installs is
//! here; paths are fixed (see `paths`).

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize, Serializer};

use crate::paths;

// ---------------------------------------------------------------- raw TOML

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    exclude: Vec<String>,
    web: Option<RawWeb>,
    #[serde(default)]
    defaults: RawDefaults,
    #[serde(default)]
    repos: BTreeMap<String, RawRepo>,
    #[serde(default)]
    hosts: BTreeMap<String, RawHost>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWeb {
    origin: String,
    #[serde(default)]
    passkeys: Vec<Passkey>,
}

/// Every key that `[defaults]` may set, for hosts and for repos.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDefaults {
    // host keys
    schedule: Option<String>,
    probe_every: Option<String>,
    borg_command: Option<Vec<String>>,
    mount_command: Option<Vec<String>>,
    relay: Option<Relay>,
    mount_max: Option<String>,
    pre_hook: Option<Vec<String>>,
    post_hook: Option<Vec<String>>,
    // repo keys
    borg_version: Option<u8>,
    append_only: Option<bool>,
    compression: Option<String>,
    retention: Option<Retention>,
    check_schedule: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRepo {
    remote: Option<RawRemote>,
    borg_version: Option<u8>,
    append_only: Option<bool>,
    compression: Option<String>,
    retention: Option<Retention>,
    check_schedule: Option<String>,
    migrate_from: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRemote {
    user: String,
    host: String,
    port: Option<u16>,
    path: String,
    borg_path: Option<String>,
    host_key: Option<HostKeys>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHost {
    #[serde(default)]
    repos: Vec<String>,
    ssh: RawSsh,
    #[serde(default)]
    sources: Vec<String>,
    exclude: Option<Vec<String>>,
    schedule: Option<String>,
    probe_every: Option<String>,
    borg_command: Option<Vec<String>>,
    mount_command: Option<Vec<String>>,
    relay: Option<Relay>,
    mount_point: Option<String>,
    mount_max: Option<String>,
    pre_hook: Option<Vec<String>>,
    post_hook: Option<Vec<String>>,
    wake_on_lan: Option<WakeOnLan>,
    #[serde(default)]
    schedules: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSsh {
    user: String,
    host: String,
    port: Option<u16>,
    host_key: Option<HostKeys>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum HostKeys {
    One(String),
    Many(Vec<String>),
}

// ---------------------------------------------------------------- resolved

#[derive(Debug, Clone, Serialize)]
pub struct Config {
    pub exclude: Vec<String>,
    pub web: Web,
    pub repos: BTreeMap<String, Repo>,
    pub hosts: BTreeMap<String, Host>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Web {
    pub origin: String,
    pub passkeys: Vec<Passkey>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Passkey {
    pub name: String,
    pub credential_id: String,
    pub public_key: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Repo {
    pub name: String,
    pub location: RepoLocation,
    pub borg_version: u8,
    pub append_only: bool,
    pub compression: String,
    pub retention: Retention,
    pub check_schedule: String,
    /// A borg 2 repo that takes a borg 1 repo's archives (`msg migrate`):
    /// it's created from that repo's key material, never as a fresh repo.
    pub migrate_from: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RepoLocation {
    Local { path: PathBuf },
    Remote(Remote),
}

#[derive(Debug, Clone, Serialize)]
pub struct Remote {
    pub user: String,
    pub host: String,
    pub port: u16,
    /// As the repo host sees it; relative paths are relative to the home.
    pub path: String,
    pub borg_path: String,
    pub host_keys: Vec<String>,
}

impl Repo {
    /// The path `borg serve --restrict-to-repository` gets, on whichever
    /// machine serves the repo.
    pub fn serve_path(&self) -> String {
        match &self.location {
            RepoLocation::Local { path } => path.display().to_string(),
            RepoLocation::Remote(r) => r.path.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retention {
    #[serde(default)]
    pub hourly: u32,
    #[serde(default)]
    pub daily: u32,
    #[serde(default)]
    pub weekly: u32,
    #[serde(default)]
    pub monthly: u32,
    #[serde(default)]
    pub yearly: u32,
}

impl Default for Retention {
    fn default() -> Self {
        Retention {
            hourly: 24,
            daily: 7,
            weekly: 4,
            monthly: 12,
            yearly: 5,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Relay {
    #[default]
    Auto,
    Socat,
    Python3,
    Nc,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WakeOnLan {
    pub mac: String,
    pub broadcast: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Host {
    pub name: String,
    pub repos: Vec<String>,
    pub ssh: Ssh,
    pub sources: Vec<String>,
    /// The global list followed by the host's own.
    pub exclude: Vec<String>,
    pub schedule: String,
    #[serde(serialize_with = "ser_duration")]
    pub probe_every: Duration,
    pub borg_command: Vec<String>,
    pub mount_command: Vec<String>,
    pub relay: Relay,
    /// None means `<home of ssh.user>/borg-cube`, resolved on the client.
    pub mount_point: Option<String>,
    #[serde(serialize_with = "ser_duration")]
    pub mount_max: Duration,
    pub pre_hook: Vec<String>,
    pub post_hook: Vec<String>,
    pub wake_on_lan: Option<WakeOnLan>,
    /// Per-target schedules: repo -> cron, overriding `schedule`.
    pub schedules: BTreeMap<String, String>,
}

impl Host {
    /// The schedule of one target (host, repo).
    pub fn schedule_for(&self, repo: &str) -> &str {
        self.schedules.get(repo).unwrap_or(&self.schedule)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Ssh {
    pub user: String,
    pub host: String,
    pub port: u16,
    pub host_keys: Vec<String>,
}

fn ser_duration<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&humantime::format_duration(*d).to_string())
}

// ---------------------------------------------------------------- errors

/// All problems found in a config, one per line, each prefixed with the
/// key it is about.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigError(pub Vec<String>);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, e) in self.0.iter().enumerate() {
            if i > 0 {
                writeln!(f)?;
            }
            write!(f, "{e}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ConfigError {}

// ---------------------------------------------------------------- loading

pub fn load(path: &Path) -> Result<Config, ConfigError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| ConfigError(vec![format!("{}: {e}", path.display())]))?;
    parse(&text)
}

pub fn parse(text: &str) -> Result<Config, ConfigError> {
    let raw: RawConfig = toml::from_str(text).map_err(|e| ConfigError(vec![e.to_string()]))?;
    resolve(raw)
}

const DEFAULT_SCHEDULE: &str = "0 * * * *";
const DEFAULT_CHECK_SCHEDULE: &str = "0 3 * * 0";
const DEFAULT_COMPRESSION: &str = "zstd,6";

struct Errors(Vec<String>);

impl Errors {
    fn add(&mut self, key: impl fmt::Display, msg: impl fmt::Display) {
        self.0.push(format!("{key}: {msg}"));
    }
}

fn resolve(raw: RawConfig) -> Result<Config, ConfigError> {
    let mut err = Errors(Vec::new());
    let d = &raw.defaults;

    let web = match raw.web {
        None => {
            err.add("web.origin", "required (the URL the browser uses)");
            Web {
                origin: String::new(),
                passkeys: Vec::new(),
            }
        }
        Some(w) => {
            check_origin(&mut err, &w.origin);
            for (i, p) in w.passkeys.iter().enumerate() {
                for (k, v) in [
                    ("name", &p.name),
                    ("credential_id", &p.credential_id),
                    ("public_key", &p.public_key),
                ] {
                    if v.trim().is_empty() {
                        err.add(format!("web.passkeys[{i}].{k}"), "must not be empty");
                    }
                }
                if crate::web::webauthn::unb64(&p.credential_id).is_err() {
                    err.add(format!("web.passkeys[{i}].credential_id"), "not base64url");
                }
                if let Err(e) = crate::web::webauthn::unb64(&p.public_key)
                    .and_then(|k| crate::web::webauthn::cose_key(&k))
                {
                    err.add(format!("web.passkeys[{i}].public_key"), e);
                }
            }
            Web {
                origin: w.origin,
                passkeys: w.passkeys,
            }
        }
    };

    for (i, x) in raw.exclude.iter().enumerate() {
        check_exclude(&mut err, format!("exclude[{i}]"), x);
    }

    if let Some(s) = &d.schedule {
        check_cron(&mut err, "defaults.schedule", s);
    }
    if let Some(s) = &d.check_schedule {
        check_cron(&mut err, "defaults.check_schedule", s);
    }
    if let Some(c) = &d.borg_command {
        check_command(&mut err, "defaults.borg_command", c);
    }

    let mut repos = BTreeMap::new();
    for (name, r) in raw.repos {
        let key = format!("repos.{name}");
        check_name(&mut err, &key, &name);
        let location = match r.remote {
            None => RepoLocation::Local {
                path: paths::repos_dir().join(&name),
            },
            Some(rem) => {
                let k = format!("{key}.remote");
                if rem.user.trim().is_empty() {
                    err.add(format!("{k}.user"), "must not be empty");
                }
                if rem.host.trim().is_empty() {
                    err.add(format!("{k}.host"), "must not be empty");
                }
                if rem.path.trim().is_empty() {
                    err.add(format!("{k}.path"), "must not be empty");
                }
                let host_keys =
                    host_keys(&mut err, &format!("{k}.host_key"), rem.host_key, &rem.host);
                RepoLocation::Remote(Remote {
                    user: rem.user,
                    host: rem.host,
                    port: rem.port.unwrap_or(22),
                    path: rem.path,
                    borg_path: rem.borg_path.unwrap_or_else(|| "borg".into()),
                    host_keys,
                })
            }
        };
        let borg_version = r.borg_version.or(d.borg_version).unwrap_or(1);
        if borg_version != 1 && borg_version != 2 {
            err.add(format!("{key}.borg_version"), "must be 1 or 2");
        }
        let compression = r
            .compression
            .or_else(|| d.compression.clone())
            .unwrap_or_else(|| DEFAULT_COMPRESSION.into());
        if compression.trim().is_empty() {
            err.add(format!("{key}.compression"), "must not be empty");
        }
        let check_schedule = match r.check_schedule {
            Some(s) => {
                check_cron(&mut err, format!("{key}.check_schedule"), &s);
                s
            }
            None => d
                .check_schedule
                .clone()
                .unwrap_or_else(|| DEFAULT_CHECK_SCHEDULE.into()),
        };
        let retention = r.retention.or(d.retention).unwrap_or_default();
        if retention
            == (Retention {
                hourly: 0,
                daily: 0,
                weekly: 0,
                monthly: 0,
                yearly: 0,
            })
        {
            err.add(
                format!("{key}.retention"),
                "keeps nothing: set at least one of hourly, daily, weekly, monthly, yearly",
            );
        }
        repos.insert(
            name.clone(),
            Repo {
                name,
                location,
                borg_version,
                append_only: r.append_only.or(d.append_only).unwrap_or(true),
                compression,
                retention,
                check_schedule,
                migrate_from: r.migrate_from,
            },
        );
    }
    for (name, r) in &repos {
        let Some(from) = &r.migrate_from else {
            continue;
        };
        let key = format!("repos.{name}.migrate_from");
        if r.borg_version != 2 {
            err.add(&key, "only a borg 2 repo can be migrated into");
        }
        match repos.get(from) {
            None => err.add(&key, format!("{from:?} is not a repo in the config")),
            Some(f) if f.borg_version != 1 => {
                err.add(&key, format!("{from} must be a borg 1 repo"))
            }
            Some(f) => {
                if matches!(f.location, RepoLocation::Remote(_))
                    && matches!(r.location, RepoLocation::Remote(_))
                {
                    err.add(&key, "at most one of the two repos can be remote");
                }
            }
        }
    }

    let mut hosts = BTreeMap::new();
    for (name, h) in raw.hosts {
        let key = format!("hosts.{name}");
        check_name(&mut err, &key, &name);

        if h.repos.is_empty() {
            err.add(format!("{key}.repos"), "must list at least one repo");
        }
        for (i, r) in h.repos.iter().enumerate() {
            if !repos.contains_key(r) {
                err.add(format!("{key}.repos[{i}]"), format!("no repo named {r:?}"));
            }
            if h.repos[..i].contains(r) {
                err.add(
                    format!("{key}.repos[{i}]"),
                    format!("{r:?} is listed twice"),
                );
            }
        }
        // One borg_command per host, so one borg major version per host.
        let mut versions: Vec<u8> = h
            .repos
            .iter()
            .filter_map(|r| repos.get(r).map(|r| r.borg_version))
            .collect();
        versions.sort();
        versions.dedup();
        if versions.len() > 1 {
            err.add(
                format!("{key}.repos"),
                "mixes borg 1 and borg 2 repos; a host runs one borg_command, so split it into two hosts",
            );
        }

        if h.ssh.user.trim().is_empty() {
            err.add(format!("{key}.ssh.user"), "must not be empty");
        }
        if h.ssh.host.trim().is_empty() {
            err.add(format!("{key}.ssh.host"), "must not be empty");
        }
        let host_keys = host_keys(
            &mut err,
            &format!("{key}.ssh.host_key"),
            h.ssh.host_key,
            &h.ssh.host,
        );

        if h.sources.is_empty() {
            err.add(format!("{key}.sources"), "must list at least one path");
        }
        for (i, s) in h.sources.iter().enumerate() {
            if !s.starts_with('/') {
                err.add(format!("{key}.sources[{i}]"), "must be an absolute path");
            }
        }
        let own_exclude = h.exclude.unwrap_or_default();
        for (i, x) in own_exclude.iter().enumerate() {
            check_exclude(&mut err, format!("{key}.exclude[{i}]"), x);
        }
        let exclude = raw
            .exclude
            .iter()
            .chain(own_exclude.iter())
            .cloned()
            .collect();

        let schedule = match h.schedule {
            Some(s) => {
                check_cron(&mut err, format!("{key}.schedule"), &s);
                s
            }
            None => d
                .schedule
                .clone()
                .unwrap_or_else(|| DEFAULT_SCHEDULE.into()),
        };
        for (repo, cron) in &h.schedules {
            if !h.repos.contains(repo) {
                err.add(
                    format!("{key}.schedules.{repo}"),
                    "is not one of the host's repos",
                );
            }
            check_cron(&mut err, format!("{key}.schedules.{repo}"), cron);
        }
        let probe_every = duration(
            &mut err,
            format!("{key}.probe_every"),
            h.probe_every.or_else(|| d.probe_every.clone()),
            "15m",
        );
        let mount_max = duration(
            &mut err,
            format!("{key}.mount_max"),
            h.mount_max.or_else(|| d.mount_max.clone()),
            "4h",
        );

        let borg_command = match h.borg_command {
            Some(c) => {
                check_command(&mut err, format!("{key}.borg_command"), &c);
                c
            }
            None => d
                .borg_command
                .clone()
                .unwrap_or_else(|| vec!["borg".into()]),
        };
        let mount_command = match h.mount_command.or_else(|| d.mount_command.clone()) {
            Some(c) => {
                check_command(&mut err, format!("{key}.mount_command"), &c);
                c
            }
            None => borg_command.clone(),
        };

        if let Some(mp) = &h.mount_point
            && !mp.starts_with('/')
        {
            err.add(format!("{key}.mount_point"), "must be an absolute path");
        }
        if let Some(w) = &h.wake_on_lan {
            if !is_mac(&w.mac) {
                err.add(
                    format!("{key}.wake_on_lan.mac"),
                    "must look like aa:bb:cc:dd:ee:ff",
                );
            }
            let ok = w.broadcast.parse::<std::net::IpAddr>().is_ok()
                || w.broadcast.parse::<std::net::SocketAddr>().is_ok();
            if !ok {
                err.add(
                    format!("{key}.wake_on_lan.broadcast"),
                    "must be an IP address (e.g. 192.168.1.255), optionally with :port",
                );
            }
        }

        hosts.insert(
            name.clone(),
            Host {
                name,
                repos: h.repos,
                ssh: Ssh {
                    user: h.ssh.user,
                    host: h.ssh.host,
                    port: h.ssh.port.unwrap_or(22),
                    host_keys,
                },
                sources: h.sources,
                exclude,
                schedule,
                probe_every,
                borg_command,
                mount_command,
                relay: h.relay.or(d.relay).unwrap_or_default(),
                mount_point: h.mount_point,
                mount_max,
                pre_hook: h
                    .pre_hook
                    .or_else(|| d.pre_hook.clone())
                    .unwrap_or_default(),
                post_hook: h
                    .post_hook
                    .or_else(|| d.post_hook.clone())
                    .unwrap_or_default(),
                wake_on_lan: h.wake_on_lan,
                schedules: h.schedules,
            },
        );
    }

    if err.0.is_empty() {
        Ok(Config {
            exclude: raw.exclude,
            web,
            repos,
            hosts,
        })
    } else {
        Err(ConfigError(err.0))
    }
}

// ---------------------------------------------------------------- checks

/// Host and repo names end up in secret names, file names and ssh aliases.
fn check_name(err: &mut Errors, key: &str, name: &str) {
    let ok = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-');
    if !ok {
        err.add(
            key,
            "name must match [a-z0-9-]+ (it names secrets and files)",
        );
    }
}

fn check_origin(err: &mut Errors, origin: &str) {
    let rest = if let Some(r) = origin.strip_prefix("https://") {
        r
    } else if let Some(r) = origin.strip_prefix("http://") {
        let host = r.split([':', '/']).next().unwrap_or("");
        if host != "localhost" && host != "127.0.0.1" {
            err.add(
                "web.origin",
                "must be https:// (WebAuthn needs it), or http://localhost",
            );
        }
        r
    } else {
        err.add("web.origin", "must start with https://");
        return;
    };
    if rest.is_empty() || rest.contains('/') {
        err.add("web.origin", "must be scheme://host[:port] with no path");
    }
}

fn check_cron(err: &mut Errors, key: impl fmt::Display, expr: &str) {
    if expr == crate::sched::MANUAL {
        return;
    }
    if expr.split_whitespace().count() != 5 {
        err.add(
            key,
            format!("{expr:?}: needs 5 fields (minute hour day month weekday)"),
        );
        return;
    }
    if let Err(e) = croner::Cron::from_str(expr) {
        err.add(key, format!("{expr:?}: {e}"));
    }
}

fn check_command(err: &mut Errors, key: impl fmt::Display, cmd: &[String]) {
    if cmd.is_empty() || cmd[0].trim().is_empty() {
        err.add(key, "must not be empty");
    }
}

fn check_exclude(err: &mut Errors, key: impl fmt::Display, pattern: &str) {
    if pattern.trim().is_empty() {
        err.add(key, "must not be empty");
    }
}

fn duration(err: &mut Errors, key: String, value: Option<String>, default: &str) -> Duration {
    let text = value.unwrap_or_else(|| default.into());
    match humantime::parse_duration(&text) {
        Ok(d) if !d.is_zero() => d,
        Ok(_) => {
            err.add(key, "must be longer than zero");
            Duration::ZERO
        }
        Err(e) => {
            err.add(key, format!("{text:?}: {e}"));
            Duration::ZERO
        }
    }
}

fn is_mac(s: &str) -> bool {
    let parts: Vec<&str> = s.split([':', '-']).collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

const KEY_TYPES: &[&str] = &[
    "ssh-ed25519",
    "ssh-rsa",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];

/// Normalise `host_key` to "type base64" lines (comments dropped).
fn host_keys(err: &mut Errors, key: &str, value: Option<HostKeys>, hostname: &str) -> Vec<String> {
    let lines = match value {
        None => {
            err.add(
                key,
                format!(
                    "required; get it with `borg-cube keyscan {hostname}` and check the fingerprint"
                ),
            );
            return Vec::new();
        }
        Some(HostKeys::One(s)) => vec![s],
        Some(HostKeys::Many(v)) => v,
    };
    if lines.is_empty() {
        err.add(key, "must list at least one key");
    }
    let mut out = Vec::new();
    for line in lines {
        let mut words = line.split_whitespace();
        let (Some(kind), Some(blob)) = (words.next(), words.next()) else {
            err.add(key, format!("{line:?}: expected \"<type> <base64>\""));
            continue;
        };
        if !KEY_TYPES.contains(&kind) {
            err.add(key, format!("unknown key type {kind:?}"));
            continue;
        }
        if !blob
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
        {
            err.add(key, format!("key for {kind} is not base64"));
            continue;
        }
        out.push(format!("{kind} {blob}"));
    }
    out
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFakeKeyFakeKeyFakeKeyFakeKeyFakeKeyFake";

    fn minimal() -> String {
        format!(
            r#"
exclude = ["/home/*/.cache", "*.tmp"]

[web]
origin = "https://backup.example.com"

[repos.laptop]

[repos.laptop-offsite]
remote = {{ user = "zh1234", host = "zh1234.rsync.net", path = "borg/laptop", borg_path = "borg14", host_key = "{KEY}" }}

[hosts.laptop]
repos   = ["laptop", "laptop-offsite"]
ssh     = {{ user = "backup", host = "laptop.lan", host_key = "{KEY} comment@here" }}
sources = ["/home"]
exclude = ["/home/*/Downloads"]
"#
        )
    }

    fn errors(text: &str) -> Vec<String> {
        parse(text).unwrap_err().0
    }

    #[test]
    fn minimal_config_resolves_with_defaults() {
        let c = parse(&minimal()).unwrap();
        let h = &c.hosts["laptop"];
        assert_eq!(h.schedule, "0 * * * *");
        assert_eq!(h.probe_every, Duration::from_secs(15 * 60));
        assert_eq!(h.mount_max, Duration::from_secs(4 * 3600));
        assert_eq!(h.borg_command, vec!["borg"]);
        assert_eq!(h.mount_command, h.borg_command);
        assert_eq!(h.ssh.port, 22);
        assert_eq!(h.ssh.host_keys, vec![KEY.to_string()], "comment dropped");
        assert_eq!(h.relay, Relay::Auto);

        let r = &c.repos["laptop"];
        assert!(r.append_only);
        assert_eq!(r.borg_version, 1);
        assert_eq!(r.compression, "zstd,6");
        assert_eq!(r.check_schedule, "0 3 * * 0");
        assert_eq!(
            r.retention,
            Retention {
                hourly: 24,
                daily: 7,
                weekly: 4,
                monthly: 12,
                yearly: 5
            }
        );
        assert!(
            matches!(&r.location, RepoLocation::Local { path } if path.ends_with("srv/borg/laptop"))
        );

        let off = &c.repos["laptop-offsite"];
        let RepoLocation::Remote(rem) = &off.location else {
            panic!()
        };
        assert_eq!(rem.borg_path, "borg14");
        assert_eq!(
            off.check_schedule, "0 3 * * 0",
            "remote repos also check weekly"
        );
        assert_eq!(off.serve_path(), "borg/laptop");
    }

    #[test]
    fn global_and_host_excludes_are_added_together() {
        let c = parse(&minimal()).unwrap();
        assert_eq!(
            c.hosts["laptop"].exclude,
            vec!["/home/*/.cache", "*.tmp", "/home/*/Downloads"]
        );
    }

    #[test]
    fn defaults_replace_rather_than_merge() {
        let text = minimal().replace(
            "[web]",
            "[defaults]\nretention = { daily = 30 }\nborg_command = [\"nice\", \"borg\"]\nschedule = \"0 */6 * * *\"\n\n[web]",
        );
        let c = parse(&text).unwrap();
        assert_eq!(
            c.repos["laptop"].retention,
            Retention {
                hourly: 0,
                daily: 30,
                weekly: 0,
                monthly: 0,
                yearly: 0
            }
        );
        assert_eq!(c.hosts["laptop"].borg_command, vec!["nice", "borg"]);
        assert_eq!(c.hosts["laptop"].schedule, "0 */6 * * *");
    }

    #[test]
    fn a_host_uses_one_borg_version() {
        let e = parse(
            r#"
[web]
origin = "https://b.example.com"
[repos.a]
[repos.b]
borg_version = 2
[hosts.h]
repos   = ["a", "b"]
ssh     = { user = "me", host = "h", host_key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKey" }
sources = ["/home"]
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("mixes borg 1 and borg 2"), "{e}");
    }

    #[test]
    fn migrate_from() {
        let base = r#"
[web]
origin = "https://b.example.com"
[repos.old]
[repos.new]
borg_version = 2
migrate_from = "old"
"#;
        let c = parse(base).unwrap();
        assert_eq!(c.repos["new"].migrate_from.as_deref(), Some("old"));
        assert_eq!(c.repos["old"].migrate_from, None);

        let e = parse(&base.replace("migrate_from = \"old\"", "migrate_from = \"nope\""))
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("repos.new.migrate_from: \"nope\" is not a repo"),
            "{e}"
        );

        let e = parse(&base.replace("[repos.old]", "[repos.old]\nborg_version = 2"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("old must be a borg 1 repo"), "{e}");

        let e = parse(&base.replace("borg_version = 2\n", ""))
            .unwrap_err()
            .to_string();
        assert!(e.contains("only a borg 2 repo can be migrated into"), "{e}");
    }

    #[test]
    fn per_target_schedules() {
        let c = parse(
            r#"
[web]
origin = "https://b.example.com"
[repos.a]
[repos.b]
[hosts.h]
repos     = ["a", "b"]
ssh       = { user = "me", host = "h", host_key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKey" }
sources   = ["/home"]
schedules = { b = "0 3 * * *" }
"#,
        )
        .unwrap();
        let h = &c.hosts["h"];
        assert_eq!(h.schedule_for("a"), "0 * * * *");
        assert_eq!(h.schedule_for("b"), "0 3 * * *");

        let e = parse(
            r#"
[web]
origin = "https://b.example.com"
[repos.a]
[hosts.h]
repos     = ["a"]
ssh       = { user = "me", host = "h", host_key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKey" }
sources   = ["/home"]
schedules = { z = "bad" }
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("hosts.h.schedules.z: is not one of the host's repos"),
            "{e}"
        );
    }

    #[test]
    fn retention_must_keep_something() {
        let e = parse(
            "[web]\norigin = \"https://b.example.com\"\n[repos.r]\nretention = { daily = 0 }\n",
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("repos.r.retention: keeps nothing"), "{e}");
    }

    #[test]
    fn unknown_keys_are_errors() {
        let e = errors(&minimal().replace(
            "sources = [\"/home\"]",
            "sources = [\"/home\"]\nsorces = []",
        ));
        assert!(e[0].contains("sorces"), "{e:?}");
    }

    #[test]
    fn missing_host_key_suggests_keyscan() {
        let text = minimal().replace(&format!(", host_key = \"{KEY} comment@here\""), "");
        let e = errors(&text);
        assert_eq!(e.len(), 1, "{e:?}");
        assert!(e[0].starts_with("hosts.laptop.ssh.host_key: required"));
        assert!(e[0].contains("borg-cube keyscan laptop.lan"));
    }

    #[test]
    fn bad_values_are_all_reported() {
        let text = minimal()
            .replace(
                "sources = [\"/home\"]",
                "sources = [\"home\"]\nschedule = \"every hour\"\nmount_max = \"soon\"",
            )
            .replace(
                "repos   = [\"laptop\", \"laptop-offsite\"]",
                "repos = [\"laptop\", \"nope\"]",
            )
            .replace("[repos.laptop]", "[repos.laptop]\nborg_version = 3");
        let e = errors(&text);
        let joined = e.join("\n");
        for want in [
            "hosts.laptop.sources[0]: must be an absolute path",
            "hosts.laptop.schedule:",
            "hosts.laptop.mount_max:",
            "hosts.laptop.repos[1]: no repo named \"nope\"",
            "repos.laptop.borg_version: must be 1 or 2",
        ] {
            assert!(joined.contains(want), "missing {want:?} in:\n{joined}");
        }
    }

    #[test]
    fn names_must_be_safe() {
        let e = errors(&minimal().replace("[repos.laptop]", "[repos.Laptop]"));
        assert!(
            e.iter()
                .any(|x| x.starts_with("repos.Laptop: name must match")),
            "{e:?}"
        );
    }

    #[test]
    fn origin_rules() {
        assert!(
            errors(&minimal().replace("https://backup.example.com", "http://backup.lan"))[0]
                .contains("https")
        );
        assert!(
            parse(&minimal().replace("https://backup.example.com", "http://localhost:8484"))
                .is_ok()
        );
        assert!(
            errors(&minimal().replace("https://backup.example.com", "https://x.com/ui"))[0]
                .contains("no path")
        );
        assert!(
            errors(&minimal().replace("[web]\norigin = \"https://backup.example.com\"", ""))[0]
                .starts_with("web.origin: required")
        );
    }

    #[test]
    fn cron_needs_five_fields() {
        let e = errors(&minimal().replace(
            "sources = [\"/home\"]",
            "sources = [\"/home\"]\nschedule = \"0 0 * * * *\"",
        ));
        assert!(e[0].contains("needs 5 fields"), "{e:?}");
    }

    #[test]
    fn host_key_list_and_bad_type() {
        let text = minimal().replace(
            &format!("host_key = \"{KEY} comment@here\""),
            &format!("host_key = [\"{KEY}\", \"ssh-dss AAAA\"]"),
        );
        let e = errors(&text);
        assert!(e[0].contains("unknown key type \"ssh-dss\""), "{e:?}");
    }

    #[test]
    fn resolved_config_prints_as_toml() {
        let c = parse(&minimal()).unwrap();
        let out = toml::to_string(&c).unwrap();
        assert!(out.contains("probe_every = \"15m\""), "{out}");
    }
}
