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

/// borg-cube's copies of the repos' keys (`borg key export`), one file
/// per repo: `<host>@<vault>.key`.
pub fn keys_dir() -> PathBuf {
    state_dir().join("keys")
}

/// tmpfs in the container: control socket, job sockets, ControlMaster
/// sockets and the generated known_hosts.
pub fn runtime_dir() -> PathBuf {
    under("/run/borg-cube")
}

pub fn control_socket() -> PathBuf {
    runtime_dir().join("control.sock")
}

/// The SSH key, used where podman mounts it.
pub fn ssh_key() -> PathBuf {
    secrets_dir().join(SSH_KEY_SECRET)
}

pub fn known_hosts() -> PathBuf {
    runtime_dir().join("known_hosts")
}

/// The passphrase of a backup host's repos.
pub fn passphrase_secret(host: &str) -> String {
    format!("borg-cube-passphrase-{host}")
}

/// The web UI's listen address.
pub const WEB_ADDR: &str = "0.0.0.0:8484";
