//! Host keys from the TOML (PLAN.md "Host keys"): the generated
//! known_hosts file, the aliases ssh checks them under, and `keyscan`.

use std::fmt::Write as _;
use std::process::Stdio;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::config::{Config, RepoLocation};

pub fn host_alias(host: &str) -> String {
    format!("borg-cube.host.{host}")
}

pub fn repo_alias(repo: &str) -> String {
    format!("borg-cube.repo.{repo}")
}

/// One line per key, under the alias of the host or repo it belongs to, so
/// a changed DNS name, IP or port doesn't matter, and one machine's key
/// can't vouch for another.
pub fn known_hosts(cfg: &Config) -> String {
    let mut s = String::new();
    for h in cfg.hosts.values() {
        for k in &h.ssh.host_keys {
            let _ = writeln!(s, "{} {k}", host_alias(&h.name));
        }
    }
    for r in cfg.repos.values() {
        if let RepoLocation::Remote(rem) = &r.location {
            for k in &rem.host_keys {
                let _ = writeln!(s, "{} {k}", repo_alias(&r.name));
            }
        }
    }
    s
}

/// `borg-cube keyscan`: fetch a machine's host keys and print them as a
/// `host_key = …` line, with fingerprints to check before pasting.
pub async fn keyscan(hostname: &str, port: u16) -> Result<String, String> {
    let out = Command::new("ssh-keyscan")
        .args(["-T", "10", "-p", &port.to_string(), "--", hostname])
        .stderr(Stdio::null())
        .output()
        .await
        .map_err(|e| format!("ssh-keyscan: {e}"))?;
    let mut keys: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let (_host, kind, blob) = (w.next()?, w.next()?, w.next()?);
            Some(format!("{kind} {blob}"))
        })
        .collect();
    keys.sort_by_key(|k| !k.starts_with("ssh-ed25519"));
    keys.dedup();
    if keys.is_empty() {
        return Err(format!("no host keys from {hostname} port {port}"));
    }

    let mut fp = Command::new("ssh-keygen")
        .args(["-l", "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("ssh-keygen: {e}"))?;
    let input: String = keys.iter().map(|k| format!("{hostname} {k}\n")).collect();
    let mut stdin = fp.stdin.take().expect("piped");
    stdin
        .write_all(input.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    drop(stdin);
    let fps = fp.wait_with_output().await.map_err(|e| e.to_string())?;

    let mut s = String::new();
    let _ = writeln!(
        s,
        "# Check these against the machine before pasting, e.g. on it run:"
    );
    let _ = writeln!(s, "#   ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub");
    for line in String::from_utf8_lossy(&fps.stdout).lines() {
        let _ = writeln!(s, "#   {line}");
    }
    if keys.len() == 1 {
        let _ = writeln!(s, "host_key = \"{}\"", keys[0]);
    } else {
        let _ = writeln!(s, "host_key = [");
        for k in &keys {
            let _ = writeln!(s, "  \"{k}\",");
        }
        let _ = writeln!(s, "]");
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_hosts_uses_aliases() {
        let k1 = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOne";
        let k2 = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITwo";
        let k3 = "ecdsa-sha2-nistp256 AAAAE2VjZHNhThree";
        let cfg = crate::config::parse(&format!(
            r#"
[web]
origin = "https://b.example.com"
[repos.l]
[repos.off]
remote = {{ user = "u", host = "rsync.example.net", path = "borg/l", host_key = "{k3}" }}
[hosts.laptop]
repos = ["l", "off"]
ssh = {{ user = "me", host = "laptop.lan", host_key = ["{k1}", "{k2}"] }}
sources = ["/home"]
"#
        ))
        .unwrap();
        assert_eq!(
            known_hosts(&cfg),
            format!(
                "borg-cube.host.laptop {k1}\nborg-cube.host.laptop {k2}\nborg-cube.repo.off {k3}\n"
            )
        );
    }
}
