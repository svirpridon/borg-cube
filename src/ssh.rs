//! ssh: the ControlMaster session to a client, commands over it, and
//! forwards (PLAN.md "The tunnel, exactly", steps 1, 4, 6). borg-cube owns
//! the whole ssh config: no ~/.ssh/config, no agent, host keys only from
//! the generated known_hosts.

use crate::config::{Host, Remote, Repo};
use crate::hostkeys;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};

use crate::paths;

#[derive(Debug, Clone)]
pub struct Target {
    pub user: String,
    pub host: String,
    pub port: u16,
    /// The known_hosts alias this machine's key is filed under.
    pub alias: String,
}

impl Target {
    /// A client, under its host's known_hosts alias.
    pub fn host(h: &Host) -> Target {
        Target {
            user: h.ssh.user.clone(),
            host: h.ssh.host.clone(),
            port: h.ssh.port,
            alias: hostkeys::host_alias(&h.name),
        }
    }

    /// A remote repo's host, under the repo's known_hosts alias.
    pub fn repo(repo: &Repo, r: &Remote) -> Target {
        Target {
            user: r.user.clone(),
            host: r.host.clone(),
            port: r.port,
            alias: hostkeys::repo_alias(&repo.name),
        }
    }

    pub fn destination(&self) -> String {
        format!("{}@{}", self.user, self.host)
    }
}

/// Options every ssh borg-cube runs gets, before the destination.
pub fn base_args(t: &Target) -> Vec<String> {
    let mut a = base_args_without_port(t);
    a.push("-p".into());
    a.push(t.port.to_string());
    a
}

/// For `BORG_RSH`, where borg adds `-p` from the repo URL itself.
pub fn base_args_without_port(t: &Target) -> Vec<String> {
    let o = |s: &str| ["-o".to_string(), s.to_string()];
    let mut a = vec!["-F".to_string(), "/dev/null".into(), "-i".into()];
    a.push(paths::ssh_key().display().to_string());
    for opt in [
        "IdentitiesOnly=yes".to_string(),
        "IdentityAgent=none".into(),
        format!("UserKnownHostsFile={}", paths::known_hosts().display()),
        "GlobalKnownHostsFile=/dev/null".into(),
        "StrictHostKeyChecking=yes".into(),
        "UpdateHostKeys=no".into(),
        "BatchMode=yes".into(),
        format!("HostKeyAlias={}", t.alias),
        "ConnectTimeout=10".into(),
        "ServerAliveInterval=15".into(),
        "ServerAliveCountMax=4".into(),
        "LogLevel=ERROR".into(),
    ] {
        a.extend(o(&opt));
    }
    a
}

/// Turn ssh's stderr into an error a person can act on.
pub fn explain(stderr: &str, t: &Target) -> String {
    let s = stderr.trim();
    if s.contains("REMOTE HOST IDENTIFICATION HAS CHANGED")
        || s.contains("Host key verification failed")
        || s.contains("No ED25519 host key is known")
        || s.contains("host key is known for")
    {
        return format!(
            "host key mismatch for {} ({}): the key it presented is not in host_key. \
             If the machine was really reinstalled, run `borg-cube keyscan {}` and update the config",
            t.alias, t.host, t.host
        );
    }
    if s.contains("remote port forwarding failed for listen path") {
        return format!(
            "{}'s sshd refused the reverse-forwarded socket: set `AllowTcpForwarding remote` \
             (or yes) and keep `AllowStreamLocalForwarding yes` in its sshd_config, and allow \
             port-forwarding for borg-cube's key in authorized_keys",
            t.host
        );
    }
    if s.contains("Permission denied") {
        return format!(
            "{} refused borg-cube's key for user {} (is `borg-cube ssh-pubkey` in its authorized_keys?)",
            t.host, t.user
        );
    }
    let last = s.lines().last().unwrap_or("ssh failed");
    format!("ssh to {}: {last}", t.host)
}

/// Is the machine up and does it accept the key? (`ssh … true`, with a
/// short connect timeout; ssh uses the first value given for an option.)
pub async fn probe(t: &Target) -> Result<(), String> {
    let out = Command::new("ssh")
        .args(["-o", "ConnectTimeout=5"])
        .args(base_args(t))
        .arg(t.destination())
        .arg("true")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(Duration::from_secs(30), out).await {
        Ok(Ok(o)) if o.status.success() => Ok(()),
        Ok(Ok(o)) => Err(explain(&String::from_utf8_lossy(&o.stderr), t)),
        Ok(Err(e)) => Err(format!("cannot run ssh: {e}")),
        Err(_) => Err(format!("ssh to {}: timed out", t.host)),
    }
}

pub struct Master {
    target: Target,
    ctl: PathBuf,
    child: Child,
}

impl Master {
    /// Open the master connection (step 1).
    pub async fn open(target: Target, ctl: PathBuf) -> Result<Master, String> {
        let _ = std::fs::remove_file(&ctl);
        let mut child = Command::new("ssh")
            .args(base_args(&target))
            .arg("-M")
            .arg("-S")
            .arg(&ctl)
            .args([
                "-o",
                "ControlPersist=no",
                "-o",
                "ExitOnForwardFailure=yes",
                "-N",
            ])
            .arg(target.destination())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("cannot run ssh: {e}"))?;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(_status) = child.try_wait().map_err(|e| e.to_string())? {
                let mut err = String::new();
                if let Some(mut e) = child.stderr.take() {
                    use tokio::io::AsyncReadExt;
                    let _ = e.read_to_string(&mut err).await;
                }
                return Err(explain(&err, &target));
            }
            if ctl.exists() && check(&target, &ctl).await {
                return Ok(Master { target, ctl, child });
            }
            if tokio::time::Instant::now() > deadline {
                let _ = child.kill().await;
                return Err(format!("ssh to {}: timed out connecting", target.host));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn mux(&self) -> Command {
        let mut c = Command::new("ssh");
        c.args(base_args(&self.target)).arg("-S").arg(&self.ctl);
        c
    }

    /// A command to run on the client over the master: `ssh … dest sh -s`,
    /// with the script fed on stdin by the caller.
    pub fn shell(&self) -> Command {
        let mut c = self.mux();
        c.arg(self.target.destination()).args(["sh", "-s"]);
        c.kill_on_drop(true);
        c
    }

    /// Run a script on the client and collect its output.
    pub async fn run_script(&self, script: &str) -> Result<Output, String> {
        let mut child = self
            .shell()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run ssh: {e}"))?;
        let mut stdin = child.stdin.take().expect("piped");
        stdin
            .write_all(script.as_bytes())
            .await
            .map_err(|e| format!("writing to ssh: {e}"))?;
        drop(stdin);
        child
            .wait_with_output()
            .await
            .map_err(|e| format!("ssh: {e}"))
    }

    async fn control(&self, args: &[&str]) -> Result<(), String> {
        let out = self
            .mux()
            .args(args)
            .arg(self.target.destination())
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|e| format!("cannot run ssh: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(explain(&String::from_utf8_lossy(&out.stderr), &self.target))
        }
    }

    /// Step 4: `-R client_socket:server_socket`.
    pub async fn forward(&self, remote: &str, local: &Path) -> Result<(), String> {
        let spec = format!("{remote}:{}", local.display());
        self.control(&["-O", "forward", "-R", &spec]).await
    }

    pub async fn cancel_forward(&self, remote: &str, local: &Path) -> Result<(), String> {
        let spec = format!("{remote}:{}", local.display());
        self.control(&["-O", "cancel", "-R", &spec]).await
    }

    /// Close the master: ask it to exit, then make sure it has.
    pub async fn close(mut self) {
        let _ = self.control(&["-O", "exit"]).await;
        if tokio::time::timeout(Duration::from_secs(5), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
        let _ = std::fs::remove_file(&self.ctl);
    }
}

async fn check(t: &Target, ctl: &Path) -> bool {
    Command::new("ssh")
        .args(base_args(t))
        .arg("-S")
        .arg(ctl)
        .args(["-O", "check"])
        .arg(t.destination())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t() -> Target {
        Target {
            user: "me".into(),
            host: "laptop.lan".into(),
            port: 2222,
            alias: "borg-cube.host.laptop".into(),
        }
    }

    #[test]
    fn base_args_pin_everything() {
        let a = base_args(&t()).join(" ");
        for want in [
            "-F /dev/null",
            "-o IdentitiesOnly=yes",
            "-o IdentityAgent=none",
            "-o GlobalKnownHostsFile=/dev/null",
            "-o StrictHostKeyChecking=yes",
            "-o BatchMode=yes",
            "-o HostKeyAlias=borg-cube.host.laptop",
            "-p 2222",
        ] {
            assert!(a.contains(want), "missing {want} in {a}");
        }
    }

    #[test]
    fn explains_common_failures() {
        assert!(explain("@@@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @@@\nHost key verification failed.", &t())
            .starts_with("host key mismatch for borg-cube.host.laptop"));
        assert!(explain("mux_client_forward: forwarding request failed: remote port forwarding failed for listen path /tmp/x", &t())
            .contains("AllowTcpForwarding remote"));
        assert!(
            explain("me@laptop.lan: Permission denied (publickey).", &t()).contains("ssh-pubkey")
        );
    }
}
