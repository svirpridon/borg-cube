//! Scripts fed to the client's `sh -s` on stdin (PLAN.md "The tunnel,
//! exactly", steps 2 and 5). Nothing secret is ever put on a command line:
//! the passphrase only appears inside the script text, in an `export`
//! (a shell builtin), and reaches borg through its environment.

use crate::config::Relay;
use crate::shell::{join, quote};

/// Client-side dirs older than this are leftovers from a job that died
/// without teardown. (Younger ones may belong to a job still running for
/// another host entry that logs in as the same user.)
const STALE_MINUTES: u32 = 24 * 60;

pub fn preflight_script(borg_command: &[String]) -> String {
    format!(
        r#"set -u
echo "uname=$(uname -sm)"
echo "borg=$({borg} --version </dev/null 2>&1 | head -n 1)"
for r in socat python3 nc; do
  command -v "$r" >/dev/null 2>&1 && echo "relay=$r"
done
echo "home=$HOME"
[ -c /dev/fuse ] && echo "fuse=yes"
for f in fusermount3 fusermount; do
  command -v "$f" >/dev/null 2>&1 && echo "fusermount=$f" && break
done
find /tmp -maxdepth 1 -name 'borg-cube.*' -user "$(id -u)" -mmin +{STALE_MINUTES} -exec rm -rf {{}} + 2>/dev/null
d=$(mktemp -d /tmp/borg-cube.XXXXXX) && echo "dir=$d"
"#,
        borg = join(borg_command),
    )
}

#[derive(Debug, Default, PartialEq)]
pub struct Preflight {
    pub uname: String,
    pub borg_version: String,
    pub relays: Vec<String>,
    pub dir: Option<String>,
    pub home: String,
    /// /dev/fuse exists (mounts need it).
    pub fuse: bool,
    /// `fusermount3` or `fusermount`, if installed.
    pub fusermount: Option<String>,
}

pub fn parse_preflight(stdout: &str) -> Preflight {
    let mut p = Preflight::default();
    for line in stdout.lines() {
        match line.split_once('=') {
            Some(("uname", v)) => p.uname = v.into(),
            Some(("borg", v)) => p.borg_version = v.into(),
            Some(("relay", v)) => p.relays.push(v.into()),
            Some(("home", v)) => p.home = v.into(),
            Some(("fuse", "yes")) => p.fuse = true,
            Some(("fusermount", v)) => p.fusermount = Some(v.into()),
            Some(("dir", v)) if v.starts_with("/tmp/borg-cube.") => p.dir = Some(v.into()),
            _ => {}
        }
    }
    p
}

/// Pick the relay to use, given the host's setting and what preflight found.
pub fn choose_relay(want: Relay, found: &[String]) -> Result<Relay, String> {
    let has = |n: &str| found.iter().any(|f| f == n);
    let pick = match want {
        Relay::Auto => [Relay::Socat, Relay::Python3, Relay::Nc]
            .into_iter()
            .find(|r| has(relay_name(*r))),
        r => has(relay_name(r)).then_some(r),
    };
    pick.ok_or_else(|| match want {
        Relay::Auto => "no relay on the client: install socat (or python3, or nc with -U)".into(),
        r => format!("relay {} not found on the client", relay_name(r)),
    })
}

fn relay_name(r: Relay) -> &'static str {
    match r {
        Relay::Auto => "auto",
        Relay::Socat => "socat",
        Relay::Python3 => "python3",
        Relay::Nc => "nc",
    }
}

const PY_RELAY: &str = r#"import os, socket, sys, threading
s = socket.socket(socket.AF_UNIX)
s.connect(sys.argv[1])
def up():
    while True:
        d = os.read(0, 65536)
        if not d:
            s.shutdown(socket.SHUT_WR)
            return
        s.sendall(d)
threading.Thread(target=up, daemon=True).start()
while True:
    d = s.recv(65536)
    if not d:
        break
    os.write(1, d)
"#;

fn relay_body(relay: Relay, sock: &str) -> String {
    match relay {
        Relay::Socat | Relay::Auto => {
            format!("exec socat - {}", quote(&format!("UNIX-CONNECT:{sock}")))
        }
        Relay::Python3 => format!("exec python3 -c {} {}", quote(PY_RELAY), quote(sock)),
        Relay::Nc => format!("exec nc -U {}", quote(sock)),
    }
}

pub struct Job<'a> {
    /// The private dir from preflight (`/tmp/borg-cube.XXXXXX`).
    pub dir: &'a str,
    pub relay: Relay,
    pub passphrase_env: &'a str,
    pub passphrase: &'a str,
    pub repo_url: &'a str,
    pub env: &'a [(&'a str, &'a str)],
    /// Shell lines run before borg (built by borg-cube, already quoted).
    pub pre: &'a [String],
    /// Full argv: `borg_command` followed by the borg arguments.
    pub argv: &'a [String],
}

/// The bootstrap script. It writes the relay into the private dir (borg
/// calls `$BORG_RSH host borg serve …`; the relay ignores those words),
/// exports the environment, prints its pid (so the daemon can signal the
/// job's process group on cancel), and execs borg with stdin closed.
pub fn job_script(j: &Job) -> String {
    let sock = format!("{}/s.sock", j.dir);
    let relay = format!("{}/relay", j.dir);
    let mut s = String::new();
    s.push_str("set -eu\numask 077\n");
    s.push_str(&format!(
        "cat > {} <<'BORG_CUBE_RELAY'\n#!/bin/sh\n",
        quote(&relay)
    ));
    s.push_str(&relay_body(j.relay, &sock));
    s.push_str("\nBORG_CUBE_RELAY\n");
    s.push_str(&format!("chmod 700 {}\n", quote(&relay)));
    s.push_str(&format!(
        "export {}={}\n",
        j.passphrase_env,
        quote(j.passphrase)
    ));
    s.push_str(&format!("export BORG_RSH={}\n", quote(&relay)));
    s.push_str(&format!("export BORG_REPO={}\n", quote(j.repo_url)));
    for (k, v) in j.env {
        s.push_str(&format!("export {k}={}\n", quote(v)));
    }
    for l in j.pre {
        s.push_str(l);
        s.push('\n');
    }
    s.push_str("echo \"borg-cube-pid $$\"\n");
    s.push_str(&format!("exec {} </dev/null\n", join(j.argv)));
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASS: &str = "s3cr3t-'pass' phrase";

    fn job(argv: &[String]) -> String {
        job_script(&Job {
            dir: "/tmp/borg-cube.AbC123",
            relay: Relay::Socat,
            passphrase_env: "BORG_PASSPHRASE",
            passphrase: PASS,
            repo_url: "ssh://borg-cube/srv/borg/laptop",
            env: &[("BORG_RELOCATED_REPO_ACCESS_IS_OK", "no")],
            pre: &[],
            argv,
        })
    }

    #[test]
    fn passphrase_only_in_an_export() {
        let argv: Vec<String> = [
            "sudo",
            "--preserve-env=BORG_PASSPHRASE,BORG_RSH,BORG_REPO",
            "borg",
            "create",
            "::x",
            "/home",
        ]
        .map(String::from)
        .to_vec();
        let s = job(&argv);
        let quoted = quote(PASS);
        let lines: Vec<&str> = s
            .lines()
            .filter(|l| l.contains(&quoted) || l.contains("s3cr3t"))
            .collect();
        assert_eq!(lines, vec![format!("export BORG_PASSPHRASE={quoted}")]);
        // the exec'd argv never carries it
        let exec = s.lines().rev().find(|l| l.starts_with("exec ")).unwrap();
        assert!(exec.starts_with("exec sudo "), "{exec}");
        assert!(!exec.contains("s3cr3t"));
        assert!(exec.ends_with("</dev/null"));
    }

    #[test]
    fn script_runs_in_sh() {
        // Run the script for real with a fake "borg" that dumps its env and argv.
        let dir = std::env::temp_dir().join(format!("bc-bootstrap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.display().to_string();
        let argv: Vec<String> = vec![
            "sh".into(),
            "-c".into(),
            "echo \"pass=$BORG_PASSPHRASE\"; echo \"repo=$BORG_REPO\"; echo \"args=$*\"".into(),
            "x".into(),
            "create".into(),
        ];
        let s = job_script(&Job {
            dir: &d,
            relay: Relay::Nc,
            passphrase_env: "BORG_PASSPHRASE",
            passphrase: PASS,
            repo_url: "ssh://borg-cube/./borg/laptop",
            env: &[],
            pre: &["echo pre-ran".into()],
            argv: &argv,
        });
        let out = std::process::Command::new("sh")
            .arg("-s")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                use std::io::Write;
                c.stdin.take().unwrap().write_all(s.as_bytes())?;
                c.wait_with_output()
            })
            .unwrap();
        let out = String::from_utf8(out.stdout).unwrap();
        assert!(out.starts_with("pre-ran\nborg-cube-pid "), "{out}");
        assert!(out.contains(&format!("pass={PASS}\n")), "{out}");
        assert!(out.contains("repo=ssh://borg-cube/./borg/laptop\n"));
        assert!(out.contains("args=create\n"));
        let relay = std::fs::read_to_string(dir.join("relay")).unwrap();
        assert!(relay.contains(&format!("exec nc -U {d}/s.sock")), "{relay}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn preflight_parsing() {
        let p = parse_preflight(
            "uname=Linux x86_64\nborg=borg 1.4.3\nrelay=socat\nrelay=python3\nhome=/home/me\nfuse=yes\nfusermount=fusermount3\ndir=/tmp/borg-cube.Ab12Cd\n",
        );
        assert_eq!(p.home, "/home/me");
        assert!(p.fuse);
        assert_eq!(p.fusermount.as_deref(), Some("fusermount3"));
        assert_eq!(p.borg_version, "borg 1.4.3");
        assert_eq!(p.relays, vec!["socat", "python3"]);
        assert_eq!(p.dir.as_deref(), Some("/tmp/borg-cube.Ab12Cd"));
        assert_eq!(
            parse_preflight("dir=/etc\n").dir,
            None,
            "only accept our own dirs"
        );
    }

    #[test]
    fn relay_choice() {
        let found = vec!["python3".to_string(), "nc".to_string()];
        assert_eq!(choose_relay(Relay::Auto, &found), Ok(Relay::Python3));
        assert_eq!(choose_relay(Relay::Nc, &found), Ok(Relay::Nc));
        assert!(choose_relay(Relay::Socat, &found).is_err());
        assert!(
            choose_relay(Relay::Auto, &[])
                .unwrap_err()
                .contains("install socat")
        );
    }

    #[test]
    fn preflight_quotes_the_command() {
        let s = preflight_script(&[
            "systemd-inhibit".into(),
            "--why=backup in progress".into(),
            "borg".into(),
        ]);
        assert!(
            s.contains("systemd-inhibit '--why=backup in progress' borg --version"),
            "{s}"
        );
    }
}
