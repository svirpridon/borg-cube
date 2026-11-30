//! Fixed container paths (PLAN.md "Container layout"). These are not
//! configurable; `BORG_CUBE_ROOT` re-roots all of them for tests and local
//! development only.

use std::path::PathBuf;

pub const SSH_KEY_SECRET: &str = "borg-cube-ssh-key";

fn under(path: &str) -> PathBuf {
    match std::env::var_os("BORG_CUBE_ROOT") {
        Some(root) => PathBuf::from(root).join(path.trim_start_matches('/')),
        None => PathBuf::from(path),
    }
}

pub fn config_file() -> PathBuf {
    under("/etc/borg-cube/config.toml")
}

pub fn secrets_dir() -> PathBuf {
    under("/run/secrets")
}

pub fn state_dir() -> PathBuf {
    under("/var/lib/borg-cube")
}

pub fn logs_dir() -> PathBuf {
    state_dir().join("logs")
}

/// tmpfs in the container: control socket, job sockets, ControlMaster
/// sockets, the copied SSH key and the generated known_hosts.
pub fn runtime_dir() -> PathBuf {
    under("/run/borg-cube")
}

pub fn repos_dir() -> PathBuf {
    under("/srv/borg")
}

pub fn control_socket() -> PathBuf {
    match std::env::var_os("BORG_CUBE_SOCKET") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => runtime_dir().join("control.sock"),
    }
}

pub fn ssh_key() -> PathBuf {
    runtime_dir().join("ssh-key")
}

pub fn known_hosts() -> PathBuf {
    runtime_dir().join("known_hosts")
}

pub fn passphrase_secret(repo: &str) -> String {
    format!("borg-cube-passphrase-{repo}")
}

/// The web UI's listen address (8484 in the container; `BORG_CUBE_WEB_ADDR`
/// overrides it for local development).
pub fn web_addr() -> String {
    match std::env::var("BORG_CUBE_WEB_ADDR") {
        Ok(a) if !a.is_empty() => a,
        _ => "0.0.0.0:8484".into(),
    }
}
