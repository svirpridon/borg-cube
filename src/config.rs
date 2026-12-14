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

// ---------------------------------------------------------------- types

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Global excludes; also prepended to each host's (see `finish`).
    #[serde(default, deserialize_with = "de::patterns")]
    pub exclude: Vec<String>,
    /// Delete finished runs (and their logs) this long after they end;
    /// None keeps them forever. The newest runs of each kind are kept.
    #[serde(
        default,
        deserialize_with = "de::opt_duration",
        serialize_with = "ser_opt_duration",
        skip_serializing_if = "Option::is_none"
    )]
    pub keep_runs: Option<Duration>,
    pub web: Web,
    /// `[vault.<name>]`: where repos live. `localhost` is the server's own
    /// disk; any other name is a machine reached over ssh.
    #[serde(default, rename = "vault")]
    pub vaults: BTreeMap<String, Vault>,
    /// `[backup.<name>]`: the machines backed up.
    #[serde(default, rename = "backup")]
    pub hosts: BTreeMap<String, Host>,
    /// One repo per (backup, vault) pair, keyed `<backup>@<vault>` (built
    /// by `finish`).
    #[serde(skip)]
    pub repos: BTreeMap<String, Repo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Web {
    #[serde(deserialize_with = "de::origin")]
    pub origin: String,
}

/// The vault name for the server's own disk.
pub const LOCALHOST: &str = "localhost";

/// The id of the repo for backup `host` in `vault`.
pub fn repo_id(host: &str, vault: &str) -> String {
    format!("{host}@{vault}")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Vault {
    /// The table's key (set by `finish`).
    #[serde(skip)]
    pub name: String,
    /// The root the repos go in, one directory per backup host. Required
    /// for `localhost` (a path in the container); for a remote vault, as
    /// the vault's ssh login sees it (relative: to its home; default: the
    /// home itself).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    // ssh, for remote vaults only
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Default: the table's key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub borg_path: Option<String>,
    #[serde(
        rename = "host_key",
        default,
        deserialize_with = "de::host_keys",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub host_keys: Vec<String>,
    // settings of every repo in the vault
    #[serde(default = "yes")]
    pub append_only: bool,
    #[serde(default = "compression", deserialize_with = "de::non_empty")]
    pub compression: String,
    #[serde(default)]
    pub retention: Retention,
    #[serde(default = "check_schedule", deserialize_with = "de::cron")]
    pub check_schedule: String,
    /// `borg check --verify-data`: decrypts every chunk, so it also finds
    /// data that was damaged before borg wrote it (see PLAN.md decision 54).
    #[serde(default = "verify_schedule", deserialize_with = "de::cron")]
    pub verify_schedule: String,
}

impl Vault {
    pub fn is_local(&self) -> bool {
        self.name == LOCALHOST
    }
}

/// One backup host's repo in one vault (derived, not in the TOML).
#[derive(Debug, Clone, Serialize)]
pub struct Repo {
    /// `<host>@<vault>`.
    pub name: String,
    pub host: String,
    pub vault: String,
    pub location: RepoLocation,
    pub append_only: bool,
    pub compression: String,
    pub retention: Retention,
    pub check_schedule: String,
    pub verify_schedule: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RepoLocation {
    Local { path: PathBuf },
    Remote(Remote),
}

/// A remote vault's ssh login, and the repo's path there.
#[derive(Debug, Clone, Serialize)]
pub struct Remote {
    pub user: String,
    pub host: String,
    pub port: u16,
    /// As the vault's login sees it; relative paths are relative to the home.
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
    #[serde(skip)]
    pub name: String,
    #[serde(deserialize_with = "de::non_empty")]
    pub user: String,
    /// Default: the table's key.
    #[serde(default)]
    pub host: String,
    #[serde(default = "ssh_port")]
    pub port: u16,
    #[serde(rename = "host_key", default, deserialize_with = "de::host_keys")]
    pub host_keys: Vec<String>,
    /// The vaults it backs up to, in order.
    #[serde(default)]
    pub vaults: Vec<String>,
    /// The ids of its repos, one per vault, in the same order (set by
    /// `finish`).
    #[serde(skip)]
    pub repos: Vec<String>,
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
    /// None means `<home of user>/borg-cube`, resolved on the client.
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
    /// Per-target schedules: vault -> cron, overriding `schedule`.
    #[serde(default, deserialize_with = "de::cron_map")]
    pub schedules: BTreeMap<String, String>,
}

impl Host {
    /// The schedule of one of the host's repos (by repo id).
    pub fn schedule_for(&self, repo: &str) -> &str {
        let vault = repo.rsplit_once('@').map_or(repo, |(_, v)| v);
        self.schedules.get(vault).unwrap_or(&self.schedule)
    }
}

// Fallbacks for keys the TOML leaves out.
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
fn verify_schedule() -> String {
    "0 3 1 * *".into()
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

fn ser_opt_duration<S: Serializer>(d: &Option<Duration>, s: S) -> Result<S::Ok, S::Error> {
    match d {
        Some(d) => ser_duration(d, s),
        None => s.serialize_none(),
    }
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

/// The keys `[defaults]` may set, for backups and for vaults.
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
    "append_only",
    "compression",
    "retention",
    "check_schedule",
    "verify_schedule",
];

/// Copy each `[defaults]` key into every backup or vault table that doesn't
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
            "backup"
        } else if REPO_DEFAULTS.contains(&key.as_str()) {
            "vault"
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
    /// What depends on the table keys or on other values.
    fn finish(&mut self) {
        for (name, v) in &mut self.vaults {
            v.name = name.clone();
        }
        for (name, h) in &mut self.hosts {
            h.name = name.clone();
            if h.host.is_empty() {
                h.host = name.clone();
            }
            h.exclude = self.exclude.iter().chain(&h.exclude).cloned().collect();
            if h.mount_command.is_empty() {
                h.mount_command = h.borg_command.clone();
            }
            h.repos = h.vaults.iter().map(|v| repo_id(name, v)).collect();
            for v in h.vaults.iter().filter_map(|v| self.vaults.get(v)) {
                let r = Repo {
                    name: repo_id(name, &v.name),
                    host: name.clone(),
                    vault: v.name.clone(),
                    location: location(v, name),
                    append_only: v.append_only,
                    compression: v.compression.clone(),
                    retention: v.retention,
                    check_schedule: v.check_schedule.clone(),
                    verify_schedule: v.verify_schedule.clone(),
                };
                self.repos.insert(r.name.clone(), r);
            }
        }
    }

    /// What spans several values; every problem, each as "key: message".
    fn check(&self) -> Vec<String> {
        let mut err = Vec::new();
        for (name, v) in &self.vaults {
            check_vault(&mut err, name, v);
        }
        for (name, h) in &self.hosts {
            self.check_host(&mut err, name, h);
        }
        err
    }

    fn check_host(&self, err: &mut Vec<String>, name: &str, h: &Host) {
        let mut add = |key: String, msg: String| err.push(format!("{key}: {msg}"));
        let key = format!("backup.{}", toml_key(name));
        if let Some(e) = check_name(name) {
            add(key.clone(), e);
        }
        if h.vaults.is_empty() {
            add(
                format!("{key}.vaults"),
                "must list at least one vault".into(),
            );
        }
        for (i, v) in h.vaults.iter().enumerate() {
            if !self.vaults.contains_key(v) {
                add(
                    format!("{key}.vaults[{i}]"),
                    format!("no [vault.{}]", toml_key(v)),
                );
            }
            if h.vaults[..i].contains(v) {
                add(
                    format!("{key}.vaults[{i}]"),
                    format!("{v:?} is listed twice"),
                );
            }
        }
        if h.host_keys.is_empty() {
            add(format!("{key}.host_key"), keyscan_hint(&h.host));
        }
        if h.sources.is_empty() {
            add(
                format!("{key}.sources"),
                "must list at least one path".into(),
            );
        }
        for vault in h.schedules.keys() {
            if !h.vaults.contains(vault) {
                add(
                    format!("{key}.schedules.{}", toml_key(vault)),
                    "is not one of the host's repos".into(),
                );
            }
        }
    }
}

/// Where the repo of backup `host` lives in vault `v`: a directory named
/// after the host under the vault's root.
fn location(v: &Vault, host: &str) -> RepoLocation {
    let root = v.path.clone().unwrap_or_default();
    if v.is_local() {
        return RepoLocation::Local {
            path: PathBuf::from(root).join(host),
        };
    }
    let root = root.trim_end_matches('/');
    RepoLocation::Remote(Remote {
        user: v.user.clone().unwrap_or_default(),
        host: v.host.clone().unwrap_or_else(|| v.name.clone()),
        port: v.port.unwrap_or_else(ssh_port),
        path: if root.is_empty() {
            host.to_string()
        } else {
            format!("{root}/{host}")
        },
        borg_path: v.borg_path.clone().unwrap_or_else(borg),
        host_keys: v.host_keys.clone(),
    })
}

fn check_vault(err: &mut Vec<String>, name: &str, v: &Vault) {
    let mut add = |key: String, msg: String| err.push(format!("{key}: {msg}"));
    let key = format!("vault.{}", toml_key(name));
    if let Some(e) = check_name(name) {
        add(key.clone(), e);
    }
    if v.is_local() {
        match &v.path {
            None => add(
                format!("{key}.path"),
                "required: the directory (in the container) the local repos go in".into(),
            ),
            Some(p) if !p.starts_with('/') => {
                add(format!("{key}.path"), "must be an absolute path".into())
            }
            _ => {}
        }
        let ssh_keys = [
            ("user", v.user.is_some()),
            ("host", v.host.is_some()),
            ("port", v.port.is_some()),
            ("borg_path", v.borg_path.is_some()),
            ("host_key", !v.host_keys.is_empty()),
        ];
        for (k, set) in ssh_keys {
            if set {
                add(
                    format!("{key}.{k}"),
                    "not used: localhost is the server's own disk, not reached over ssh".into(),
                );
            }
        }
    } else {
        if v.user.as_deref().is_none_or(|u| u.trim().is_empty()) {
            add(format!("{key}.user"), "required: the ssh login".into());
        }
        if v.host.as_deref().is_some_and(|h| h.trim().is_empty()) {
            add(format!("{key}.host"), "must not be empty".into());
        }
        if v.path.as_deref().is_some_and(|p| p.trim().is_empty()) {
            add(
                format!("{key}.path"),
                "must not be empty (leave it out for the home directory)".into(),
            );
        }
        if v.host_keys.is_empty() {
            add(
                format!("{key}.host_key"),
                keyscan_hint(v.host.as_deref().unwrap_or(name)),
            );
        }
    }
    let k = v.retention;
    if k.hourly + k.daily + k.weekly + k.monthly + k.yearly == 0 {
        add(
            format!("{key}.retention"),
            "keeps nothing: set at least one of hourly, daily, weekly, monthly, yearly".into(),
        );
    }
}

/// A table key as TOML writes it in a dotted path: quoted if it has a dot.
fn toml_key(name: &str) -> String {
    if name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        name.to_string()
    } else {
        format!("{name:?}")
    }
}

/// Backup and vault names are DNS-like; they end up in secret names,
/// directory names, repo ids (`<backup>@<vault>`) and ssh aliases.
fn check_name(name: &str) -> Option<String> {
    let ok = !name.is_empty()
        && !name.starts_with(['-', '.'])
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.');
    (!ok).then(|| {
        "name must be lowercase letters, digits, '-' and '.' (it names secrets and directories)"
            .into()
    })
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
    use webauthn_rs::prelude::Url;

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

    pub fn opt_duration<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Duration>, D::Error> {
        duration(d).map(Some)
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

    pub fn origin<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        read(d, |o: String| {
            let url = Url::parse(&o).map_err(|e| format!("{o:?}: {e}"))?;
            match (url.scheme(), url.host_str()) {
                ("https", _) | ("http", Some("localhost")) => {}
                ("http", _) => {
                    return Err("must be https:// (WebAuthn needs it), or http://localhost".into());
                }
                _ => return Err("must start with https://".into()),
            }
            require(
                url.path() == "/" && url.query().is_none() && url.fragment().is_none(),
                "must be scheme://host[:port] with no path",
            )?;
            crate::web::webauthn::relying_party(o.trim_end_matches('/'))?;
            Ok(o)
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

[vault.localhost]
path = "/srv/borg"

[vault."zh1234.rsync.net"]
user      = "zh1234"
borg_path = "borg14"
host_key  = "{KEY}"

[backup."laptop.lan"]
vaults   = ["localhost", "zh1234.rsync.net"]
user     = "backup"
host_key = "{KEY} comment@here"
sources  = ["/home"]
exclude  = ["/home/*/Downloads"]
"#
        )
    }

    const LAPTOP: &str = "[backup.\"laptop.lan\"]";

    fn errors(text: &str) -> Vec<String> {
        parse(text).unwrap_err().0
    }

    #[test]
    fn minimal_config_resolves_with_defaults() {
        let c = parse(&minimal()).unwrap();
        let h = &c.hosts["laptop.lan"];
        assert_eq!(h.host, "laptop.lan", "ssh host defaults to the key");
        assert_eq!(h.port, 22);
        assert_eq!(h.host_keys, vec![KEY.to_string()], "comment dropped");
        assert_eq!(h.schedule, "0 * * * *");
        assert_eq!(h.probe_every, Duration::from_secs(15 * 60));
        assert_eq!(h.mount_max, Duration::from_secs(4 * 3600));
        assert_eq!(h.borg_command, vec!["borg"]);
        assert_eq!(h.mount_command, h.borg_command);
        assert_eq!(
            h.repos,
            ["laptop.lan@localhost", "laptop.lan@zh1234.rsync.net"]
        );

        let r = &c.repos["laptop.lan@localhost"];
        assert_eq!(
            (r.host.as_str(), r.vault.as_str()),
            ("laptop.lan", "localhost")
        );
        assert!(r.append_only);
        assert_eq!(r.compression, "zstd,6");
        assert_eq!(r.check_schedule, "0 3 * * 0");
        assert_eq!(r.verify_schedule, "0 3 1 * *");
        assert_eq!(r.retention, Retention::default());
        assert_eq!(r.serve_path(), "/srv/borg/laptop.lan");
        assert!(matches!(&r.location, RepoLocation::Local { .. }));

        let off = &c.repos["laptop.lan@zh1234.rsync.net"];
        let RepoLocation::Remote(rem) = &off.location else {
            panic!()
        };
        assert_eq!(rem.host, "zh1234.rsync.net", "ssh host defaults to the key");
        assert_eq!(rem.user, "zh1234");
        assert_eq!(rem.port, 22);
        assert_eq!(rem.borg_path, "borg14");
        assert_eq!(
            off.serve_path(),
            "laptop.lan",
            "no path: the login's home, one directory per backup"
        );
        assert_eq!(
            off.check_schedule, "0 3 * * 0",
            "remote vaults also check weekly"
        );
        assert_eq!(off.verify_schedule, "0 3 1 * *", "and verify monthly");
        assert_eq!(c.repos.len(), 2);
    }

    #[test]
    fn repo_paths_are_the_vault_root_plus_the_backup_name() {
        let c = parse(&minimal().replace(
            "borg_path = \"borg14\"",
            "borg_path = \"borg14\"\npath = \"borg/\"\nhost = \"10.0.0.9\"\nport = 2222",
        ))
        .unwrap();
        let off = &c.repos["laptop.lan@zh1234.rsync.net"];
        assert_eq!(off.serve_path(), "borg/laptop.lan");
        let RepoLocation::Remote(rem) = &off.location else {
            panic!()
        };
        assert_eq!((rem.host.as_str(), rem.port), ("10.0.0.9", 2222));
    }

    #[test]
    fn no_local_vault_means_no_local_backups() {
        let c = parse(
            &minimal()
                .replace("[vault.localhost]\npath = \"/srv/borg\"\n", "")
                .replace("[\"localhost\", ", "["),
        )
        .unwrap();
        assert_eq!(
            c.repos.keys().collect::<Vec<_>>(),
            ["laptop.lan@zh1234.rsync.net"]
        );
        let e = errors(&minimal().replace("[vault.localhost]\npath = \"/srv/borg\"\n", ""));
        assert!(
            e.iter()
                .any(|x| x == "backup.\"laptop.lan\".vaults[0]: no [vault.localhost]"),
            "{e:?}"
        );
    }

    #[test]
    fn local_vault_rules() {
        let e = errors(&minimal().replace("path = \"/srv/borg\"", ""));
        assert!(e[0].starts_with("vault.localhost.path: required"), "{e:?}");
        let e = errors(&minimal().replace("path = \"/srv/borg\"", "path = \"srv/borg\""));
        assert!(
            e[0].starts_with("vault.localhost.path: must be an absolute path"),
            "{e:?}"
        );
        let e = errors(&minimal().replace(
            "path = \"/srv/borg\"",
            "path = \"/srv/borg\"\nuser = \"x\"\nborg_path = \"b\"",
        ));
        assert!(
            e.iter()
                .any(|x| x.starts_with("vault.localhost.user: not used")),
            "{e:?}"
        );
        assert!(
            e.iter()
                .any(|x| x.starts_with("vault.localhost.borg_path: not used")),
            "{e:?}"
        );
    }

    #[test]
    fn remote_vault_needs_a_user_and_a_host_key() {
        let e = errors(
            &minimal()
                .replace("user      = \"zh1234\"\n", "")
                .replace(&format!("host_key  = \"{KEY}\"\n"), ""),
        );
        assert!(
            e.contains(&"vault.\"zh1234.rsync.net\".user: required: the ssh login".to_string()),
            "{e:?}"
        );
        assert!(
            e.iter().any(
                |x| x.starts_with("vault.\"zh1234.rsync.net\".host_key: required")
                    && x.contains("borg-cube keyscan zh1234.rsync.net")
            ),
            "{e:?}"
        );
    }

    #[test]
    fn global_and_host_excludes_are_added_together() {
        let c = parse(&minimal()).unwrap();
        assert_eq!(
            c.hosts["laptop.lan"].exclude,
            vec!["/home/*/.cache", "*.tmp", "/home/*/Downloads"]
        );
    }

    #[test]
    fn repo_settings_come_from_the_vault() {
        let c = parse(&minimal().replace(
            "borg_path = \"borg14\"",
            "borg_path = \"borg14\"\nretention = { daily = 30 }\nappend_only = false",
        ))
        .unwrap();
        let off = &c.repos["laptop.lan@zh1234.rsync.net"];
        assert_eq!(off.retention.daily, 30);
        assert_eq!(off.retention.hourly, 0);
        assert!(!off.append_only);
        assert!(c.repos["laptop.lan@localhost"].append_only);
    }

    #[test]
    fn defaults_replace_rather_than_merge() {
        let text = minimal().replace(
            "[web]",
            "[defaults]\nretention = { daily = 30 }\nborg_command = [\"nice\", \"borg\"]\nschedule = \"0 */6 * * *\"\n\n[web]",
        );
        let c = parse(&text).unwrap();
        assert_eq!(
            c.repos["laptop.lan@localhost"].retention,
            Retention {
                hourly: 0,
                daily: 30,
                weekly: 0,
                monthly: 0,
                yearly: 0
            }
        );
        assert_eq!(c.hosts["laptop.lan"].borg_command, vec!["nice", "borg"]);
        assert_eq!(c.hosts["laptop.lan"].schedule, "0 */6 * * *");
    }

    #[test]
    fn verify_schedule_from_defaults_and_vault() {
        let text = minimal()
            .replace("[web]", "[defaults]\nverify_schedule = \"manual\"\n\n[web]")
            .replace(
                "borg_path = \"borg14\"",
                "borg_path = \"borg14\"\nverify_schedule = \"0 4 15 * *\"",
            );
        let c = parse(&text).unwrap();
        assert_eq!(c.repos["laptop.lan@localhost"].verify_schedule, "manual");
        assert_eq!(
            c.repos["laptop.lan@zh1234.rsync.net"].verify_schedule,
            "0 4 15 * *"
        );
        let e = errors(&minimal().replace(
            "[vault.localhost]\n",
            "[vault.localhost]\nverify_schedule = \"monthly\"\n",
        ));
        assert!(e[0].contains("verify_schedule"), "{e:?}");
    }

    #[test]
    fn per_target_schedules() {
        let text = minimal().replace(
            "sources  = [\"/home\"]",
            "sources  = [\"/home\"]\nschedules = { \"zh1234.rsync.net\" = \"0 3 * * *\" }",
        );
        let c = parse(&text).unwrap();
        let h = &c.hosts["laptop.lan"];
        assert_eq!(h.schedule_for("laptop.lan@localhost"), "0 * * * *");
        assert_eq!(h.schedule_for("laptop.lan@zh1234.rsync.net"), "0 3 * * *");

        let e = errors(&minimal().replace(
            "sources  = [\"/home\"]",
            "sources  = [\"/home\"]\nschedules = { z = \"0 3 * * *\" }",
        ));
        assert!(
            e.contains(&"backup.\"laptop.lan\".schedules.z: is not one of the host's repos".into()),
            "{e:?}"
        );
    }

    #[test]
    fn retention_must_keep_something() {
        let e = errors(&minimal().replace(
            "path = \"/srv/borg\"",
            "path = \"/srv/borg\"\nretention = { daily = 0 }",
        ));
        assert!(
            e[0].starts_with("vault.localhost.retention: keeps nothing"),
            "{e:?}"
        );
    }

    #[test]
    fn unknown_keys_are_errors() {
        let e = errors(&minimal().replace(
            "sources  = [\"/home\"]",
            "sources  = [\"/home\"]\nsorces = []",
        ));
        assert!(e[0].contains("sorces"), "{e:?}");
        // the old layout says what's wrong
        let e = errors(&minimal().replace("[backup.", "[hosts."));
        assert!(e[0].contains("unknown field `hosts`"), "{e:?}");
    }

    #[test]
    fn missing_host_key_suggests_keyscan() {
        let text = minimal().replace(&format!("host_key = \"{KEY} comment@here\""), "");
        let e = errors(&text);
        assert_eq!(e.len(), 1, "{e:?}");
        assert!(
            e[0].starts_with("backup.\"laptop.lan\".host_key: required"),
            "{e:?}"
        );
        assert!(e[0].contains("borg-cube keyscan laptop.lan"));
    }

    #[test]
    fn problems_across_values_are_all_reported() {
        let text = minimal()
            .replace(
                "vaults   = [\"localhost\", \"zh1234.rsync.net\"]",
                "vaults = [\"localhost\", \"nope\", \"localhost\"]\nschedules = { other = \"0 3 * * *\" }",
            )
            .replace(
                "path = \"/srv/borg\"",
                "path = \"/srv/borg\"\nretention = { daily = 0 }",
            );
        let joined = errors(&text).join("\n");
        for want in [
            "backup.\"laptop.lan\".vaults[1]: no [vault.nope]",
            "backup.\"laptop.lan\".vaults[2]: \"localhost\" is listed twice",
            "backup.\"laptop.lan\".schedules.other: is not one of the host's repos",
            "vault.localhost.retention: keeps nothing",
        ] {
            assert!(joined.contains(want), "missing {want:?} in:\n{joined}");
        }
    }

    #[test]
    fn a_bad_value_names_its_key() {
        let bad = |from: &str, to: &str| errors(&minimal().replace(from, to)).join("\n");
        let e = bad("sources  = [\"/home\"]", "sources = [\"home\"]");
        assert!(
            e.contains("sources: \"home\": must be an absolute path"),
            "{e}"
        );
        assert!(e.starts_with("backup."), "{e}");
        let e = bad(
            "sources  = [\"/home\"]",
            "sources = [\"/home\"]\nmount_max = \"soon\"",
        );
        assert!(e.contains("mount_max: \"soon\""), "{e}");
    }

    #[test]
    fn a_bad_default_names_defaults() {
        let e = errors(&minimal().replace("[web]", "[defaults]\nschedule = \"hourly\"\n\n[web]"));
        assert!(
            e[0].starts_with("defaults.schedule (used by backup."),
            "{e:?}"
        );
        assert!(e[0].contains("\"hourly\": needs 5 fields"), "{e:?}");
        let e = errors(&minimal().replace("[web]", "[defaults]\nsources = []\n\n[web]"));
        assert!(e[0].starts_with("defaults.sources: not a setting"), "{e:?}");
    }

    #[test]
    fn names_must_be_safe() {
        for bad in [
            "Laptop", ".laptop", "-laptop", "lap..top", "lap@top", "lap top",
        ] {
            let e = errors(&minimal().replace(LAPTOP, &format!("[backup.\"{bad}\"]")));
            assert!(
                e.iter().any(|x| x.contains("name must be lowercase")),
                "{bad}: {e:?}"
            );
        }
        assert!(check_name("pc.localdomain").is_none());
        assert!(check_name("zh1234.rsync.net").is_none());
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
            "sources  = [\"/home\"]",
            "sources  = [\"/home\"]\nschedule = \"0 0 * * * *\"",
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
    fn keep_runs() {
        assert_eq!(parse(&minimal()).unwrap().keep_runs, None);
        let c = parse(&format!("keep_runs = \"90d\"\n{}", minimal())).unwrap();
        assert_eq!(c.keep_runs, Some(Duration::from_secs(90 * 86400)));
        let out = toml::to_string(&c).unwrap();
        let line = out.lines().find(|l| l.starts_with("keep_runs = ")).unwrap();
        let again = parse(&format!("{line}\n{}", minimal())).unwrap();
        assert_eq!(again.keep_runs, c.keep_runs, "{line} reads back");
        let e = errors(&format!("keep_runs = \"0s\"\n{}", minimal()));
        assert!(e[0].contains("keep_runs"), "{e:?}");
    }

    #[test]
    fn the_example_config_is_valid() {
        let text = include_str!("../examples/config.toml").replace("AAAAC3Nza…", "AAAAC3Nza");
        let c = parse(&text).unwrap();
        assert_eq!(
            c.repos.keys().collect::<Vec<_>>(),
            [
                "desktop.lan@localhost",
                "laptop.lan@localhost",
                "laptop.lan@zh1234.rsync.net"
            ]
        );
    }

    #[test]
    fn resolved_config_prints_as_toml() {
        let c = parse(&minimal()).unwrap();
        let out = toml::to_string(&c).unwrap();
        assert!(out.contains("probe_every = \"15m\""), "{out}");
    }
}
