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

/// Where log lines from `serve`'s stderr go.
pub type LogFn = std::sync::Arc<dyn Fn(String) + Send + Sync>;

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
    let code = child.wait().await.ok().and_then(|s| s.code());
    log(format!("serve: {}", crate::job::exit_text(code)));
}

#[cfg(test)]
mod tests {
    use super::*;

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
