//! Secrets arrive as podman secrets, mounted as files under /run/secrets
//! (PLAN.md "Secrets"). They are read when needed, never logged, and never
//! put on a command line.

use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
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

pub fn passphrase(repo: &str) -> Result<String, String> {
    read(&paths::passphrase_secret(repo))
}

/// Secrets the config needs that aren't there, each with the command that
/// creates it.
pub fn missing(cfg: &Config) -> Vec<String> {
    let mut names = vec![paths::SSH_KEY_SECRET.to_string()];
    names.extend(cfg.repos.keys().map(|r| paths::passphrase_secret(r)));
    names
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
        .collect()
}

/// ssh refuses a key file others can read, and secret mounts are often
/// 0444, so copy the key into the runtime dir with mode 0600.
pub fn install_ssh_key(dest: &Path) -> Result<(), String> {
    let src = secret_path(paths::SSH_KEY_SECRET);
    let key = std::fs::read(&src).map_err(|e| format!("secret {}: {e}", paths::SSH_KEY_SECRET))?;
    if let Some(dir) = dest.parent() {
        ensure_private_dir(dir)?;
    }
    let _ = std::fs::remove_file(dest);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dest)
        .map_err(|e| format!("{}: {e}", dest.display()))?;
    f.write_all(&key)
        .map_err(|e| format!("{}: {e}", dest.display()))?;
    Ok(())
}

pub fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{}: {e}", dir.display()))
}

/// `borg-cube ssh-pubkey`: the public half, to install on clients and on
/// rsync.net.
pub fn public_key() -> Result<String, String> {
    let tmp = std::env::temp_dir().join(format!("borg-cube-pubkey-{}", std::process::id()));
    install_ssh_key(&tmp.join("key"))?;
    let out = std::process::Command::new("ssh-keygen")
        .args(["-y", "-f"])
        .arg(tmp.join("key"))
        .output();
    let _ = std::fs::remove_dir_all(&tmp);
    let out = out.map_err(|e| format!("ssh-keygen: {e}"))?;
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
