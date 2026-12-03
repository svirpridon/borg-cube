//! Secrets arrive as podman secrets, mounted as files under /run/secrets
//! (PLAN.md "Secrets"). They are read when needed, never logged, and never
//! put on a command line.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::paths;

fn secret_path(name: &str) -> PathBuf {
    paths::secrets_dir().join(name)
}

fn read(name: &str) -> Result<String, String> {
    let p = secret_path(name);
    let s = std::fs::read_to_string(&p).map_err(|e| format!("secret {name}: {e}"))?;
    let s = s.trim_end_matches(['\n', '\r']).to_string();
    if s.is_empty() {
        return Err(format!("secret {name} is empty"));
    }
    Ok(s)
}

/// The passphrase of a backup host's repos (one for all its vaults).
pub fn passphrase(host: &str) -> Result<String, String> {
    read(&paths::passphrase_secret(host))
}

/// Secrets the config needs that aren't there (or, for the SSH key, that
/// ssh won't use), each with what to do about it.
pub fn missing(cfg: &Config) -> Vec<String> {
    let mut names = vec![paths::SSH_KEY_SECRET.to_string()];
    names.extend(cfg.hosts.keys().map(|h| paths::passphrase_secret(h)));
    let mut problems: Vec<String> = names
        .into_iter()
        .filter(|n| !secret_path(n).is_file())
        .map(|n| {
            let hint = if n == paths::SSH_KEY_SECRET {
                "ssh-keygen -t ed25519 -N '' -C borg-cube -f ./id && podman secret create borg-cube-ssh-key ./id".to_string()
            } else {
                format!("podman secret create {n} ./passphrase-file")
            };
            format!("missing secret {n}: create it with `{hint}`")
        })
        .collect();
    if let Err(e) = ssh_key_private() {
        problems.push(e);
    }
    problems
}

/// ssh refuses a private key that others can read, and podman mounts
/// secrets 0444 unless told otherwise. The key is used where it is
/// mounted, never copied.
fn ssh_key_private() -> Result<(), String> {
    let Ok(meta) = std::fs::metadata(paths::ssh_key()) else {
        return Ok(()); // missing: reported as such
    };
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 == 0 {
        return Ok(());
    }
    Err(format!(
        "secret {} is readable by others (mode {mode:04o}), so ssh won't use it: mount it \
         with mode 0400 (`--secret {0},mode=0400`; Quadlet: `Secret={0},mode=0400`; compose \
         with a file secret: `chmod 600` the file)",
        paths::SSH_KEY_SECRET
    ))
}

pub fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{}: {e}", dir.display()))
}

/// `borg-cube ssh-pubkey`: the public half, to install on clients and on
/// rsync.net.
pub fn public_key() -> Result<String, String> {
    ssh_key_private()?;
    let out = std::process::Command::new("ssh-keygen")
        .args(["-y", "-f"])
        .arg(paths::ssh_key())
        .output()
        .map_err(|e| format!("ssh-keygen: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ssh-keygen -y: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let pubkey = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // Replace whatever comment the key had with a recognisable one.
    let mut words = pubkey.split_whitespace();
    match (words.next(), words.next()) {
        (Some(kind), Some(blob)) => Ok(format!("{kind} {blob} borg-cube")),
        _ => Err("ssh-keygen -y printed no key".into()),
    }
}
