//! The per-job unix listener on the server (PLAN.md "The tunnel, exactly",
//! step 3). Each connection from the client's relay gets its own `borg
//! serve` (local) or `ssh repohost borg serve` (remote), restricted to one
//! repo, with the socket spliced to its stdin/stdout. Stopping the listener
//! kills every serve it started.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Stdio;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;
use tokio::task::{JoinHandle, JoinSet};

use crate::config::{Repo, RepoLocation};
use crate::hostkeys;
use crate::shell;
use crate::ssh;

/// Where log lines from `serve`'s stderr go.
pub type LogFn = std::sync::Arc<dyn Fn(String) + Send + Sync>;

/// The argv the listener runs per connection. Built only from the config,
/// so the client cannot change the restriction or drop append-only.
pub fn serve_argv(repo: &Repo, backend: &dyn crate::borg::BorgBackend) -> Vec<String> {
    let args = backend.serve_args(&repo.serve_path(), repo.append_only);
    // Environment the serve needs (borg 2's permissions). Passed with
    // `env`, which also works on the far side of ssh.
    let env: Vec<String> = backend
        .serve_env(repo.append_only)
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    match &repo.location {
        RepoLocation::Local { .. } => {
            let mut v = Vec::new();
            if !env.is_empty() {
                v.push("env".to_string());
                v.extend(env);
            }
            v.push(backend.server_binary().to_string());
            v.extend(args);
            v
        }
        RepoLocation::Remote(r) => {
            let t = ssh::Target {
                user: r.user.clone(),
                host: r.host.clone(),
                port: r.port,
                alias: hostkeys::repo_alias(&repo.name),
            };
            let mut v = vec!["ssh".to_string()];
            v.extend(ssh::base_args(&t));
            v.push(t.destination());
            // ssh joins remote words into one string for the remote shell.
            let mut remote = Vec::new();
            if !env.is_empty() {
                remote.push("env".to_string());
                remote.extend(env);
            }
            remote.push(r.borg_path.clone());
            remote.extend(args);
            v.push(shell::join(&remote));
            v
        }
    }
}

pub struct Listener {
    path: PathBuf,
    task: JoinHandle<()>,
}

impl Listener {
    pub fn start(path: PathBuf, argv: Vec<String>, log: LogFn) -> std::io::Result<Listener> {
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        let task = tokio::spawn(accept_loop(listener, argv, log));
        Ok(Listener { path, task })
    }

    /// Stop accepting and kill every `serve` this listener started.
    pub async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
        let _ = std::fs::remove_file(&self.path);
    }
}

async fn accept_loop(listener: UnixListener, argv: Vec<String>, log: LogFn) {
    // Dropping the JoinSet (when this task is aborted) aborts every
    // connection task, and each one's child is kill_on_drop.
    let mut conns = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    conns.spawn(serve_one(stream, argv.clone(), log.clone()));
                }
                Err(e) => {
                    log(format!("listener: accept failed: {e}"));
                    return;
                }
            },
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }
}

async fn serve_one(stream: UnixStream, argv: Vec<String>, log: LogFn) {
    let mut child = match Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            log(format!("cannot start {}: {e}", argv[0]));
            return;
        }
    };
    let mut cin = child.stdin.take().expect("piped");
    let mut cout = child.stdout.take().expect("piped");
    let cerr = child.stderr.take().expect("piped");
    let (mut rd, mut wr) = stream.into_split();

    let errlog = log.clone();
    let stderr = async move {
        let mut lines = BufReader::new(cerr).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            if !l.trim().is_empty() {
                errlog(format!("serve: {l}"));
            }
        }
    };
    let up = async move {
        let _ = tokio::io::copy(&mut rd, &mut cin).await;
        drop(cin); // EOF to serve: the client closed its side
    };
    let down = async move {
        let _ = tokio::io::copy(&mut cout, &mut wr).await;
        let _ = wr.shutdown().await;
    };
    tokio::join!(up, down, stderr);
    let _ = child.wait().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::borg::V1;

    fn cfg() -> crate::config::Config {
        crate::config::parse(
            r#"
[web]
origin = "https://b.example.com"
[repos.laptop]
[repos.off]
remote = { user = "zh1", host = "zh1.rsync.net", path = "borg/laptop", borg_path = "borg14", host_key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKey" }
"#,
        )
        .unwrap()
    }

    #[test]
    fn local_serve_is_restricted_and_append_only() {
        let c = cfg();
        let a = serve_argv(&c.repos["laptop"], &V1);
        assert_eq!(a[0], "borg");
        assert_eq!(
            a[1..3],
            ["serve".to_string(), "--restrict-to-repository".into()]
        );
        assert!(a[3].ends_with("/srv/borg/laptop"));
        assert_eq!(a[4], "--append-only");
    }

    #[test]
    fn remote_serve_goes_through_server_ssh() {
        let c = cfg();
        let a = serve_argv(&c.repos["off"], &V1);
        let s = a.join(" ");
        assert_eq!(a[0], "ssh");
        assert!(s.contains("HostKeyAlias=borg-cube.repo.off"), "{s}");
        assert!(s.contains("StrictHostKeyChecking=yes"));
        assert!(
            s.ends_with(
                "zh1@zh1.rsync.net borg14 serve --restrict-to-repository borg/laptop --append-only"
            ),
            "{s}"
        );
    }

    #[tokio::test]
    async fn splices_socket_to_child_and_cleans_up() {
        let dir = std::env::temp_dir().join(format!("bc-tunnel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("job.sock");
        let log: LogFn = std::sync::Arc::new(|_| {});
        // "serve" that upper-cases what it reads
        let l = Listener::start(
            sock.clone(),
            vec!["tr".into(), "a-z".into(), "A-Z".into()],
            log,
        )
        .unwrap();
        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let mut s = UnixStream::connect(&sock).await.unwrap();
        s.write_all(b"hello borg\n").await.unwrap();
        s.shutdown().await.unwrap();
        let mut out = String::new();
        use tokio::io::AsyncReadExt;
        s.read_to_string(&mut out).await.unwrap();
        assert_eq!(out, "HELLO BORG\n");

        l.stop().await;
        assert!(!sock.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
