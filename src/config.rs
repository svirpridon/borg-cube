//! The TOML config (PLAN.md "Configuration"). The file deserializes
//! straight into these types: `[defaults]` is merged into each host and
//! repo table first, fallbacks are `#[serde(default)]`, and each value is
//! checked as it is read (`de`). What spans several values (names, repo
//! references, borg versions, …) is checked afterwards, reporting every
//! problem at once. Only what varies between installs is here; paths are
//! fixed (see `paths`).

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize, Serializer};

use crate::paths;

// ---------------------------------------------------------------- types

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Global excludes; also prepended to each host's (see `finish`).
    #[serde(default, deserialize_with = "de::patterns")]
    pub exclude: Vec<String>,
    pub web: Web,
    #[serde(default)]
    pub repos: BTreeMap<String, Repo>,
    #[serde(default)]
    pub hosts: BTreeMap<String, Host>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Web {
    #[serde(deserialize_with = "de::origin")]
    pub origin: String,
    #[serde(default)]
    pub passkeys: Vec<Passkey>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Passkey {
    #[serde(deserialize_with = "de::non_empty")]
    pub name: String,
    /// `webauthn-rs`'s serialized passkey, base64url (the setup page prints
    /// it).
    #[serde(deserialize_with = "de::passkey")]
    pub passkey: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repo {
    /// The table's key (set by `finish`).
    #[serde(skip_deserializing)]
    pub name: String,
    /// Local (`/srv/borg/<name>`, set by `finish`) unless the TOML has
    /// `remote = {…}`.
    #[serde(
        rename(deserialize = "remote"),
        default = "RepoLocation::local",
        deserialize_with = "de::remote"
    )]
    pub location: RepoLocation,
    #[serde(default = "one", deserialize_with = "de::borg_version")]
    pub borg_version: u8,
    #[serde(default = "yes")]
    pub append_only: bool,
    #[serde(default = "compression", deserialize_with = "de::non_empty")]
    pub compression: String,
    #[serde(default)]
    pub retention: Retention,
    #[serde(default = "check_schedule", deserialize_with = "de::cron")]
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

impl RepoLocation {
    fn local() -> RepoLocation {
        RepoLocation::Local {
            path: PathBuf::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remote {
    #[serde(deserialize_with = "de::non_empty")]
    pub user: String,
    #[serde(deserialize_with = "de::non_empty")]
    pub host: String,
    #[serde(default = "ssh_port")]
    pub port: u16,
    /// As the repo host sees it; relative paths are relative to the home.
    #[serde(deserialize_with = "de::non_empty")]
    pub path: String,
    #[serde(default = "borg")]
    pub borg_path: String,
    #[serde(
        rename(deserialize = "host_key"),
        default,
        deserialize_with = "de::host_keys"
    )]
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

/// A retention given in the TOML replaces the default as a whole: keys it
/// leaves out keep nothing.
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WakeOnLan {
    #[serde(deserialize_with = "de::mac")]
    pub mac: String,
    #[serde(deserialize_with = "de::broadcast")]
    pub broadcast: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Host {
    /// The table's key (set by `finish`).
    #[serde(skip_deserializing)]
    pub name: String,
    #[serde(default)]
    pub repos: Vec<String>,
    pub ssh: Ssh,
    #[serde(default, deserialize_with = "de::abs_paths")]
    pub sources: Vec<String>,
    /// The global list followed by the host's own (see `finish`).
    #[serde(default, deserialize_with = "de::patterns")]
    pub exclude: Vec<String>,
    #[serde(default = "schedule", deserialize_with = "de::cron")]
    pub schedule: String,
    #[serde(
        default = "probe_every",
        deserialize_with = "de::duration",
        serialize_with = "ser_duration"
    )]
    pub probe_every: Duration,
    #[serde(default = "borg_command", deserialize_with = "de::command")]
    pub borg_command: Vec<String>,
    /// Empty in the TOML means the same as `borg_command` (see `finish`).
    #[serde(default, deserialize_with = "de::command")]
    pub mount_command: Vec<String>,
    /// None means `<home of ssh.user>/borg-cube`, resolved on the client.
    #[serde(default, deserialize_with = "de::abs_path")]
    pub mount_point: Option<String>,
    #[serde(
        default = "mount_max",
        deserialize_with = "de::duration",
        serialize_with = "ser_duration"
    )]
    pub mount_max: Duration,
    #[serde(default)]
    pub pre_hook: Vec<String>,
    #[serde(default)]
    pub post_hook: Vec<String>,
    pub wake_on_lan: Option<WakeOnLan>,
    /// Per-target schedules: repo -> cron, overriding `schedule`.
    #[serde(default, deserialize_with = "de::cron_map")]
    pub schedules: BTreeMap<String, String>,
}

impl Host {
    /// The schedule of one target (host, repo).
    pub fn schedule_for(&self, repo: &str) -> &str {
        self.schedules.get(repo).unwrap_or(&self.schedule)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ssh {
    #[serde(deserialize_with = "de::non_empty")]
    pub user: String,
    #[serde(deserialize_with = "de::non_empty")]
    pub host: String,
    #[serde(default = "ssh_port")]
    pub port: u16,
    #[serde(
        rename(deserialize = "host_key"),
        default,
        deserialize_with = "de::host_keys"
    )]
    pub host_keys: Vec<String>,
}

// Fallbacks for keys the TOML leaves out.
fn one() -> u8 {
    1
}
fn yes() -> bool {
    true
}
fn ssh_port() -> u16 {
    22
}
fn borg() -> String {
    "borg".into()
}
fn borg_command() -> Vec<String> {
    vec![borg()]
}
fn compression() -> String {
    "zstd,6".into()
}
fn schedule() -> String {
    "0 * * * *".into()
}
fn check_schedule() -> String {
    "0 3 * * 0".into()
}
fn probe_every() -> Duration {
    Duration::from_secs(15 * 60)
}
fn mount_max() -> Duration {
    Duration::from_secs(4 * 3600)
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
        f.write_str(&self.0.join("\n"))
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
    let one = |e: String| ConfigError(vec![e]);
    let mut table: toml::Table = toml::from_str(text).map_err(|e| one(e.to_string()))?;
    let inherited = apply_defaults(&mut table).map_err(one)?;
    let mut cfg: Config = table
        .try_into()
        .map_err(|e: toml::de::Error| one(located(&e.to_string(), &inherited)))?;
    cfg.finish();
    let problems = cfg.check();
    if problems.is_empty() {
        Ok(cfg)
    } else {
        Err(ConfigError(problems))
    }
}

/// The keys `[defaults]` may set, for hosts and for repos.
const HOST_DEFAULTS: &[&str] = &[
    "schedule",
    "probe_every",
    "borg_command",
    "mount_command",
    "mount_max",
    "pre_hook",
    "post_hook",
];
const REPO_DEFAULTS: &[&str] = &[
    "borg_version",
    "append_only",
    "compression",
    "retention",
    "check_schedule",
];

/// Copy each `[defaults]` key into every host or repo table that doesn't
/// set it (a table value replaces the default as a whole). Returns the
/// copied keys' paths, so an error in one can name `[defaults]`.
fn apply_defaults(table: &mut toml::Table) -> Result<HashSet<String>, String> {
    let mut inherited = HashSet::new();
    let Some(defaults) = table.remove("defaults") else {
        return Ok(inherited);
    };
    let toml::Value::Table(defaults) = defaults else {
        return Err("defaults: must be a table".into());
    };
    for (key, value) in &defaults {
        let section = if HOST_DEFAULTS.contains(&key.as_str()) {
            "hosts"
        } else if REPO_DEFAULTS.contains(&key.as_str()) {
            "repos"
        } else {
            return Err(format!(
                "defaults.{key}: not a setting [defaults] can hold (it takes: {}, {})",
                HOST_DEFAULTS.join(", "),
                REPO_DEFAULTS.join(", ")
            ));
        };
        let Some(toml::Value::Table(items)) = table.get_mut(section) else {
            continue;
        };
        for (name, item) in items.iter_mut() {
            if let toml::Value::Table(t) = item
                && !t.contains_key(key)
            {
                t.insert(key.clone(), value.clone());
                inherited.insert(format!("{section}.{name}.{key}"));
            }
        }
    }
    Ok(inherited)
}

/// toml reports "message\nin `a.b.c`"; borg-cube says "a.b.c: message",
/// naming `[defaults]` for a value that came from there.
fn located(e: &str, inherited: &HashSet<String>) -> String {
    let Some((msg, path)) = e
        .trim_end()
        .rsplit_once("\nin `")
        .and_then(|(m, p)| Some((m, p.strip_suffix('`')?)))
    else {
        return e.trim_end().to_string();
    };
    // A bad element of a list or map is reported at the list or map.
    let key = path.split('[').next().unwrap_or(path);
    if inherited.contains(key) {
        let (table, field) = key.rsplit_once('.').unwrap_or(("", key));
        format!("defaults.{field} (used by {table}): {msg}")
    } else {
        format!("{path}: {msg}")
    }
}

impl Config {
    /// The hosts that back up into `repo`.
    pub fn hosts_using(&self, repo: &str) -> Vec<String> {
        (self.hosts.values())
            .filter(|h| h.repos.iter().any(|r| r == repo))
            .map(|h| h.name.clone())
            .collect()
    }

    /// What depends on the table keys or on other values.
    fn finish(&mut self) {
        for (name, r) in &mut self.repos {
            r.name = name.clone();
            if let RepoLocation::Local { path } = &mut r.location {
                *path = paths::repos_dir().join(name);
            }
        }
        for (name, h) in &mut self.hosts {
            h.name = name.clone();
            h.exclude = self.exclude.iter().chain(&h.exclude).cloned().collect();
            if h.mount_command.is_empty() {
                h.mount_command = h.borg_command.clone();
            }
        }
    }

    /// What spans several values; every problem, each as "key: message".
    fn check(&self) -> Vec<String> {
        let mut err = Vec::new();
        let mut add = |key: String, msg: String| err.push(format!("{key}: {msg}"));

        for (name, r) in &self.repos {
            let key = format!("repos.{name}");
            if let Some(e) = check_name(name) {
                add(key.clone(), e);
            }
            if let RepoLocation::Remote(rem) = &r.location
                && rem.host_keys.is_empty()
            {
                add(format!("{key}.remote.host_key"), keyscan_hint(&rem.host));
            }
            if r.retention.hourly
                + r.retention.daily
                + r.retention.weekly
                + r.retention.monthly
                + r.retention.yearly
                == 0
            {
                add(
                    format!("{key}.retention"),
                    "keeps nothing: set at least one of hourly, daily, weekly, monthly, yearly"
                        .into(),
                );
            }
            if let Some(from) = &r.migrate_from {
                let key = format!("{key}.migrate_from");
                if r.borg_version != 2 {
                    add(
                        key.clone(),
                        "only a borg 2 repo can be migrated into".into(),
                    );
                }
                match self.repos.get(from) {
                    None => add(key, format!("{from:?} is not a repo in the config")),
                    Some(f) if f.borg_version != 1 => {
                        add(key, format!("{from} must be a borg 1 repo"))
                    }
                    Some(f) => {
                        if matches!(f.location, RepoLocation::Remote(_))
                            && matches!(r.location, RepoLocation::Remote(_))
                        {
                            add(key, "at most one of the two repos can be remote".into());
                        }
                    }
                }
            }
        }

        for (name, h) in &self.hosts {
            let key = format!("hosts.{name}");
            if let Some(e) = check_name(name) {
                add(key.clone(), e);
            }
            if h.repos.is_empty() {
                add(format!("{key}.repos"), "must list at least one repo".into());
            }
            for (i, r) in h.repos.iter().enumerate() {
                if !self.repos.contains_key(r) {
                    add(format!("{key}.repos[{i}]"), format!("no repo named {r:?}"));
                }
                if h.repos[..i].contains(r) {
                    add(
                        format!("{key}.repos[{i}]"),
                        format!("{r:?} is listed twice"),
                    );
                }
            }
            // One borg_command per host, so one borg major version per host.
            let versions: HashSet<u8> = h
                .repos
                .iter()
                .filter_map(|r| self.repos.get(r).map(|r| r.borg_version))
                .collect();
            if versions.len() > 1 {
                add(
                    format!("{key}.repos"),
                    "mixes borg 1 and borg 2 repos; a host runs one borg_command, so split it \
                     into two hosts"
                        .into(),
                );
            }
            if h.ssh.host_keys.is_empty() {
                add(format!("{key}.ssh.host_key"), keyscan_hint(&h.ssh.host));
            }
            if h.sources.is_empty() {
                add(
                    format!("{key}.sources"),
                    "must list at least one path".into(),
                );
            }
            for repo in h.schedules.keys() {
                if !h.repos.contains(repo) {
                    add(
                        format!("{key}.schedules.{repo}"),
                        "is not one of the host's repos".into(),
                    );
                }
            }
        }
        err
    }
}

/// Host and repo names end up in secret names, file names and ssh aliases.
fn check_name(name: &str) -> Option<String> {
    let ok = !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    (!ok).then(|| "name must match [a-z0-9-]+ (it names secrets and files)".into())
}

fn keyscan_hint(hostname: &str) -> String {
    format!("required; get it with `borg-cube keyscan {hostname}` and check the fingerprint")
}

// ---------------------------------------------------------------- values

/// `deserialize_with` helpers: read a value, then check it. A failed check
/// becomes a deserialization error at that key.
mod de {
    use std::collections::BTreeMap;
    use std::str::FromStr;
    use std::time::Duration;

    use serde::de::{Deserialize, Deserializer, Error};

    use super::{Remote, RepoLocation};

    fn read<'de, D, T, U>(d: D, check: impl FnOnce(T) -> Result<U, String>) -> Result<U, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        check(T::deserialize(d)?).map_err(D::Error::custom)
    }

    fn require(ok: bool, msg: &str) -> Result<(), String> {
        if ok { Ok(()) } else { Err(msg.into()) }
    }

    pub fn non_empty<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        read(d, |s: String| {
            require(!s.trim().is_empty(), "must not be empty")?;
            Ok(s)
        })
    }

    pub fn cron<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        read(d, |s: String| check_cron(&s).map(|()| s))
    }

    pub fn cron_map<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<String, String>, D::Error> {
        read(d, |m: BTreeMap<String, String>| {
            for (k, v) in &m {
                check_cron(v).map_err(|e| format!("{k}: {e}"))?;
            }
            Ok(m)
        })
    }

    fn check_cron(expr: &str) -> Result<(), String> {
        if expr == crate::sched::MANUAL {
            return Ok(());
        }
        if expr.split_whitespace().count() != 5 {
            return Err(format!(
                "{expr:?}: needs 5 fields (minute hour day month weekday)"
            ));
        }
        croner::Cron::from_str(expr)
            .map(|_| ())
            .map_err(|e| format!("{expr:?}: {e}"))
    }

    pub fn duration<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        read(d, |s: String| match humantime::parse_duration(&s) {
            Ok(d) if !d.is_zero() => Ok(d),
            Ok(_) => Err("must be longer than zero".into()),
            Err(e) => Err(format!("{s:?}: {e}")),
        })
    }

    pub fn command<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
        read(d, |c: Vec<String>| {
            require(
                c.first().is_some_and(|p| !p.trim().is_empty()),
                "must not be empty",
            )?;
            Ok(c)
        })
    }

    pub fn patterns<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
        read(d, |v: Vec<String>| {
            require(
                v.iter().all(|p| !p.trim().is_empty()),
                "patterns must not be empty",
            )?;
            Ok(v)
        })
    }

    pub fn abs_paths<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
        read(d, |v: Vec<String>| {
            match v.iter().find(|p| !p.starts_with('/')) {
                Some(p) => Err(format!("{p:?}: must be an absolute path")),
                None => Ok(v),
            }
        })
    }

    pub fn abs_path<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        read(d, |p: String| {
            require(p.starts_with('/'), "must be an absolute path")?;
            Ok(Some(p))
        })
    }

    pub fn borg_version<'de, D: Deserializer<'de>>(d: D) -> Result<u8, D::Error> {
        read(d, |v: u8| {
            require(v == 1 || v == 2, "must be 1 or 2")?;
            Ok(v)
        })
    }

    pub fn remote<'de, D: Deserializer<'de>>(d: D) -> Result<RepoLocation, D::Error> {
        Remote::deserialize(d).map(RepoLocation::Remote)
    }

    pub fn origin<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        read(d, |o: String| {
            let rest = if let Some(r) = o.strip_prefix("https://") {
                r
            } else if let Some(r) = o.strip_prefix("http://") {
                require(
                    r.split([':', '/']).next() == Some("localhost"),
                    "must be https:// (WebAuthn needs it), or http://localhost",
                )?;
                r
            } else {
                return Err("must start with https://".into());
            };
            require(
                !rest.is_empty() && !rest.contains('/'),
                "must be scheme://host[:port] with no path",
            )?;
            crate::web::webauthn::relying_party(&o, &crate::web::rp_id(&o))?;
            Ok(o)
        })
    }

    pub fn passkey<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        read(d, |p: String| {
            crate::web::webauthn::decode_passkey(&p)?;
            Ok(p)
        })
    }

    pub fn mac<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        read(d, |s: String| {
            let parts: Vec<&str> = s.split([':', '-']).collect();
            require(
                parts.len() == 6
                    && parts
                        .iter()
                        .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit())),
                "must look like aa:bb:cc:dd:ee:ff",
            )?;
            Ok(s)
        })
    }

    pub fn broadcast<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        read(d, |s: String| {
            require(
                s.parse::<std::net::IpAddr>().is_ok() || s.parse::<std::net::SocketAddr>().is_ok(),
                "must be an IP address (e.g. 192.168.1.255), optionally with :port",
            )?;
            Ok(s)
        })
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

    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }

    /// One key line or a list, normalised to "type base64" (comments
    /// dropped). Missing is reported by `Config::check`, with a hint.
    pub fn host_keys<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
        read(d, |v: OneOrMany| {
            let lines = match v {
                OneOrMany::One(s) => vec![s],
                OneOrMany::Many(v) => v,
            };
            lines
                .iter()
                .map(|line| {
                    let mut words = line.split_whitespace();
                    let (Some(kind), Some(blob)) = (words.next(), words.next()) else {
                        return Err(format!("{line:?}: expected \"<type> <base64>\""));
                    };
                    require(
                        KEY_TYPES.contains(&kind),
                        &format!("unknown key type {kind:?}"),
                    )?;
                    require(
                        blob.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b)),
                        &format!("key for {kind} is not base64"),
                    )?;
                    Ok(format!("{kind} {blob}"))
                })
                .collect()
        })
    }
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
schedules = { z = "0 3 * * *" }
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
    fn problems_across_values_are_all_reported() {
        let text = minimal()
            .replace(
                "repos   = [\"laptop\", \"laptop-offsite\"]",
                "repos = [\"laptop\", \"nope\", \"laptop\"]\nschedules = { other = \"0 3 * * *\" }",
            )
            .replace(
                "[repos.laptop]",
                "[repos.laptop]\nretention = { daily = 0 }",
            );
        let joined = errors(&text).join("\n");
        for want in [
            "hosts.laptop.repos[1]: no repo named \"nope\"",
            "hosts.laptop.repos[2]: \"laptop\" is listed twice",
            "hosts.laptop.schedules.other: is not one of the host's repos",
            "repos.laptop.retention: keeps nothing",
        ] {
            assert!(joined.contains(want), "missing {want:?} in:\n{joined}");
        }
    }

    #[test]
    fn a_bad_value_names_its_key() {
        let bad = |from: &str, to: &str| errors(&minimal().replace(from, to)).join("\n");
        let e = bad("sources = [\"/home\"]", "sources = [\"home\"]");
        assert!(
            e.starts_with("hosts.laptop.sources: \"home\": must be an absolute path"),
            "{e}"
        );
        let e = bad(
            "sources = [\"/home\"]",
            "sources = [\"/home\"]\nmount_max = \"soon\"",
        );
        assert!(e.starts_with("hosts.laptop.mount_max: \"soon\""), "{e}");
        let e = bad("[repos.laptop]", "[repos.laptop]\nborg_version = 3");
        assert_eq!(e, "repos.laptop.borg_version: must be 1 or 2");
    }

    #[test]
    fn a_bad_default_names_defaults() {
        let e = errors(&minimal().replace("[web]", "[defaults]\nschedule = \"hourly\"\n\n[web]"));
        assert!(
            e[0].starts_with(
                "defaults.schedule (used by hosts.laptop): \"hourly\": needs 5 fields"
            ),
            "{e:?}"
        );
        let e = errors(&minimal().replace("[web]", "[defaults]\nsources = []\n\n[web]"));
        assert!(e[0].starts_with("defaults.sources: not a setting"), "{e:?}");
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
                .contains("missing field `web`")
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
