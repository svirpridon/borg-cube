//! Scripts fed to the client's `sh -s` on stdin (PLAN.md "The tunnel,
//! exactly", steps 2 and 5). Nothing secret is ever put on a command line:
//! the passphrase only appears inside the script text, in an `export`
//! (a shell builtin), and reaches borg through its environment.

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
command -v socat >/dev/null 2>&1 && echo "socat=yes"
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
    /// The relay between borg's ssh and the job socket.
    pub socat: bool,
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
            Some(("socat", "yes")) => p.socat = true,
            Some(("home", v)) => p.home = v.into(),
            Some(("fuse", "yes")) => p.fuse = true,
            Some(("fusermount", v)) => p.fusermount = Some(v.into()),
            Some(("dir", v)) if v.starts_with("/tmp/borg-cube.") => p.dir = Some(v.into()),
            _ => {}
        }
    }
    p
}

/// The relay borg runs as its ssh: it connects borg to the job socket.
fn relay_body(sock: &str) -> String {
    format!("exec socat - {}", quote(&format!("UNIX-CONNECT:{sock}")))
}

pub struct Job<'a> {
    /// The private dir from preflight (`/tmp/borg-cube.XXXXXX`).
    pub dir: &'a str,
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
    s.push_str(&relay_body(&sock));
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
        assert!(
            relay.contains(&format!("exec socat - UNIX-CONNECT:{d}/s.sock")),
            "{relay}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn preflight_parsing() {
        let p = parse_preflight(
            "uname=Linux x86_64\nborg=borg 1.4.3\nsocat=yes\nhome=/home/me\nfuse=yes\nfusermount=fusermount3\ndir=/tmp/borg-cube.Ab12Cd\n",
        );
        assert_eq!(p.home, "/home/me");
        assert!(p.fuse);
        assert_eq!(p.fusermount.as_deref(), Some("fusermount3"));
        assert_eq!(p.borg_version, "borg 1.4.3");
        assert!(p.socat);
        assert_eq!(p.dir.as_deref(), Some("/tmp/borg-cube.Ab12Cd"));
        assert_eq!(
            parse_preflight("dir=/etc\n").dir,
            None,
            "only accept our own dirs"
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
