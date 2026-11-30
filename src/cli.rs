//! `borg-cube msg …`: the client side of the control socket (PLAN.md
//! "CLI"). `--json` output is the stable interface; the human-readable
//! output may change.

use std::collections::HashSet;
use std::time::Duration;

use clap::{Args, Subcommand};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::UnixStream;
use tokio::net::unix::OwnedReadHalf;

use crate::daemon::{VERSION, fmt_time, now};
use crate::ipc::{Event, MountInfo, Reply, Request, Response, RunInfo, RunStatus, Status};
use crate::paths;

pub const EXIT_FAILED: i32 = 1;
pub const EXIT_NOT_RUNNING: i32 = 3;

#[derive(Args, Debug)]
pub struct MsgArgs {
    /// Print the daemon's replies as JSON (the stable interface).
    #[arg(long, global = true)]
    json: bool,
    /// Print the JSON request instead of sending it.
    #[arg(long, global = true)]
    print_request: bool,
    #[command(subcommand)]
    cmd: MsgCmd,
}

#[derive(Subcommand, Debug)]
enum MsgCmd {
    /// Hosts, targets, repos, running jobs, mounts.
    Status,
    /// Run history, newest first.
    Runs {
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        repo: Option<String>,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// A run's log.
    Log {
        run: String,
        /// Keep printing until the run finishes.
        #[arg(short, long)]
        follow: bool,
    },
    /// Start a backup session now, for all of the host's repos or one.
    Run {
        host: String,
        repo: Option<String>,
        #[command(flatten)]
        wait: Wait,
    },
    /// Cancel a running job (a backup cancels the rest of its session), with full teardown.
    Cancel { run: String },
    /// A repo's archives, from the index.
    Archives { repo: String },
    /// Mounts on clients, and their time left.
    Mounts,
    /// Mount a repo (or one archive) on the client; prints the client path.
    Mount {
        host: String,
        /// The repo (default: the host's first).
        #[arg(long)]
        repo: Option<String>,
        archive: Option<String>,
        /// How long before it unmounts (default: the host's mount_max).
        #[arg(long = "for", value_name = "DURATION")]
        duration: Option<String>,
    },
    /// End a mount.
    Unmount {
        host: String,
        /// The repo (default: the host's first).
        #[arg(long)]
        repo: Option<String>,
    },
    /// Add time to a mount (default: the host's mount_max from now).
    Extend {
        host: String,
        /// The repo (default: the host's first).
        #[arg(long)]
        repo: Option<String>,
        #[arg(long = "for", value_name = "DURATION")]
        duration: Option<String>,
    },
    /// Create a repo, or adopt one that's already there (server side; local,
    /// or over SSH for a remote one). New repos in the config get this
    /// automatically.
    Init {
        repo: String,
        #[command(flatten)]
        wait: Wait,
    },
    /// Prune every host's archives in the repo by its retention, then compact.
    Prune {
        repo: String,
        #[command(flatten)]
        wait: Wait,
    },
    /// Free the space of deleted archives.
    Compact {
        repo: String,
        #[command(flatten)]
        wait: Wait,
    },
    /// Verify the repo (`borg check`).
    Check {
        repo: String,
        #[command(flatten)]
        wait: Wait,
    },
    /// Rebuild the archive index from the repo (all repos if none given).
    Reindex {
        repo: Option<String>,
        #[command(flatten)]
        wait: Wait,
    },
    /// Clear a tamper freeze, after a human has looked; the index then follows the repo.
    Unfreeze {
        repo: String,
        #[command(flatten)]
        wait: Wait,
    },
    /// `borg break-lock`; refused while borg-cube itself is using the repo.
    BreakLock {
        repo: String,
        #[command(flatten)]
        wait: Wait,
    },
    /// Restore an archive (or some paths of it) onto the client, into a new
    /// directory (default `<home>/borg-cube-restore/<repo>-<time>`).
    Restore {
        host: String,
        /// The repo (default: the host's first).
        #[arg(long)]
        repo: Option<String>,
        /// Archive name, id, or unique id prefix.
        archive: String,
        /// Paths inside the archive (default: everything).
        paths: Vec<String>,
        /// Absolute directory on the client; must be empty or missing.
        #[arg(long)]
        to: Option<String>,
        #[command(flatten)]
        wait: Wait,
    },
    /// Copy a borg 1 repo's archives into this borg 2 repo (`borg2
    /// transfer`); the repo's `migrate_from` names the borg 1 repo. Safe to
    /// run again: only what's missing is copied.
    Migrate {
        repo: String,
        #[command(flatten)]
        wait: Wait,
    },
    /// Re-read the config now.
    Reload,
    /// Reprint the passkey setup URL (setup mode only).
    SetupUrl,
    /// Liveness probe for the container healthcheck; exit 0 or 1.
    Health,
    /// CLI and daemon versions.
    Version,
    /// Stream events until interrupted.
    EventStream,
}

#[derive(Args, Debug, Clone, Copy)]
struct Wait {
    /// Wait for the run(s) to finish; exit 1 if any failed.
    #[arg(short, long)]
    wait: bool,
}

enum ClientError {
    NotRunning(String),
    Other(String),
}

struct Conn {
    lines: Lines<BufReader<OwnedReadHalf>>,
    _wr: tokio::net::unix::OwnedWriteHalf,
}

async fn connect(req: &Request) -> Result<(Conn, Reply), ClientError> {
    let sock = paths::control_socket();
    let stream = UnixStream::connect(&sock).await.map_err(|e| {
        ClientError::NotRunning(format!(
            "borg-cube daemon is not running at {} ({e})",
            sock.display()
        ))
    })?;
    let (rd, mut wr) = stream.into_split();
    let mut line = serde_json::to_string(req).expect("serializable");
    line.push('\n');
    wr.write_all(line.as_bytes())
        .await
        .map_err(|e| ClientError::Other(format!("sending request: {e}")))?;
    let mut lines = BufReader::new(rd).lines();
    let reply = match lines.next_line().await {
        Ok(Some(l)) => serde_json::from_str::<Reply>(&l)
            .map_err(|e| ClientError::Other(format!("bad reply from daemon: {e}: {l}")))?,
        Ok(None) => return Err(ClientError::Other("daemon closed the connection".into())),
        Err(e) => return Err(ClientError::Other(format!("reading reply: {e}"))),
    };
    Ok((Conn { lines, _wr: wr }, reply))
}

async fn request(req: &Request) -> Result<Response, ClientError> {
    let (_, reply) = connect(req).await?;
    reply.map_err(ClientError::Other)
}

async fn events(conn: &mut Conn) -> Option<Event> {
    loop {
        match conn.lines.next_line().await {
            Ok(Some(l)) => match serde_json::from_str::<Event>(&l) {
                Ok(e) => return Some(e),
                Err(_) => continue, // a newer daemon's event we don't know
            },
            _ => return None,
        }
    }
}

fn to_request(cmd: &MsgCmd) -> (Request, bool) {
    let r = |repo: &String| repo.clone();
    match cmd {
        MsgCmd::Status => (Request::Status, false),
        MsgCmd::Runs { host, repo, limit } => (
            Request::Runs {
                host: host.clone(),
                repo: repo.clone(),
                limit: Some(*limit),
            },
            false,
        ),
        MsgCmd::Log { run, .. } => (Request::Log { run: run.clone() }, false),
        MsgCmd::Run { host, repo, wait } => (
            Request::Run {
                host: host.clone(),
                repo: repo.clone(),
            },
            wait.wait,
        ),
        MsgCmd::Cancel { run } => (Request::Cancel { run: run.clone() }, false),
        MsgCmd::Archives { repo } => (Request::Archives { repo: r(repo) }, false),
        MsgCmd::Mounts => (Request::Mounts, false),
        MsgCmd::Mount {
            host,
            repo,
            archive,
            duration,
        } => (
            Request::Mount {
                host: host.clone(),
                repo: repo.clone(),
                archive: archive.clone(),
                duration: duration.clone(),
            },
            false,
        ),
        MsgCmd::Unmount { host, repo } => (
            Request::Unmount {
                host: host.clone(),
                repo: repo.clone(),
            },
            false,
        ),
        MsgCmd::Extend {
            host,
            repo,
            duration,
        } => (
            Request::Extend {
                host: host.clone(),
                repo: repo.clone(),
                duration: duration.clone(),
            },
            false,
        ),
        MsgCmd::Init { repo, wait } => (Request::Init { repo: r(repo) }, wait.wait),
        MsgCmd::Prune { repo, wait } => (Request::Prune { repo: r(repo) }, wait.wait),
        MsgCmd::Compact { repo, wait } => (Request::Compact { repo: r(repo) }, wait.wait),
        MsgCmd::Check { repo, wait } => (Request::Check { repo: r(repo) }, wait.wait),
        MsgCmd::Reindex { repo, wait } => (Request::Reindex { repo: repo.clone() }, wait.wait),
        MsgCmd::Unfreeze { repo, wait } => (Request::Unfreeze { repo: r(repo) }, wait.wait),
        MsgCmd::BreakLock { repo, wait } => (Request::BreakLock { repo: r(repo) }, wait.wait),
        MsgCmd::Restore {
            host,
            repo,
            archive,
            paths,
            to,
            wait,
        } => (
            Request::Restore {
                host: host.clone(),
                repo: repo.clone(),
                archive: archive.clone(),
                paths: paths.clone(),
                to: to.clone(),
            },
            wait.wait,
        ),
        MsgCmd::Migrate { repo, wait } => (Request::Migrate { repo: r(repo) }, wait.wait),
        MsgCmd::Reload => (Request::Reload, false),
        MsgCmd::SetupUrl => (Request::SetupUrl, false),
        MsgCmd::Health => (Request::Health, false),
        MsgCmd::Version => (Request::Version, false),
        MsgCmd::EventStream => (Request::EventStream, false),
    }
}

pub async fn main(args: MsgArgs) -> i32 {
    let (req, wait) = to_request(&args.cmd);
    if args.print_request {
        println!("{}", serde_json::to_string(&req).expect("serializable"));
        return 0;
    }
    let result = match args.cmd {
        MsgCmd::EventStream => event_stream(args.json).await,
        MsgCmd::Log { run, follow: true } => follow_log(&run, args.json).await,
        MsgCmd::Version => version(args.json).await,
        MsgCmd::Health => match request(&req).await {
            Ok(_) => {
                if !args.json {
                    println!("healthy");
                }
                Ok(0)
            }
            Err(ClientError::Other(e)) => {
                eprintln!("unhealthy: {e}");
                Ok(EXIT_FAILED)
            }
            Err(e) => Err(e),
        },
        _ if wait => run_and_wait(&req, args.json).await,
        _ => match request(&req).await {
            Ok(resp) => {
                if args.json {
                    let ok: Reply = Ok(resp);
                    println!("{}", serde_json::to_string(&ok).expect("serializable"));
                } else {
                    print_human(&resp);
                }
                Ok(0)
            }
            Err(e) => Err(e),
        },
    };
    match result {
        Ok(code) => code,
        Err(ClientError::NotRunning(e)) => {
            eprintln!("{e}");
            EXIT_NOT_RUNNING
        }
        Err(ClientError::Other(e)) => {
            if args.json {
                let err: Reply = Err(e);
                println!("{}", serde_json::to_string(&err).expect("serializable"));
            } else {
                eprintln!("error: {e}");
            }
            EXIT_FAILED
        }
    }
}

async fn version(json: bool) -> Result<i32, ClientError> {
    let Response::Version { version } = request(&Request::Version).await? else {
        return Err(ClientError::Other("unexpected reply".into()));
    };
    if json {
        println!("{}", serde_json::json!({"cli": VERSION, "daemon": version}));
    } else {
        println!("cli:    {VERSION}\ndaemon: {version}");
        if version != VERSION {
            eprintln!("warning: the CLI and the daemon differ; restart the daemon after upgrading");
        }
    }
    Ok(0)
}

async fn event_stream(json: bool) -> Result<i32, ClientError> {
    let (mut conn, reply) = connect(&Request::EventStream).await?;
    reply.map_err(ClientError::Other)?;
    while let Some(ev) = events(&mut conn).await {
        if json {
            println!("{}", serde_json::to_string(&ev).expect("serializable"));
        } else {
            println!("{}", describe(&ev));
        }
    }
    Ok(0)
}

async fn follow_log(run: &str, json: bool) -> Result<i32, ClientError> {
    // Subscribe first, then fetch what's there, then print only newer lines.
    let (mut conn, reply) = connect(&Request::EventStream).await?;
    reply.map_err(ClientError::Other)?;
    let Response::Log { lines } = request(&Request::Log { run: run.into() }).await? else {
        return Err(ClientError::Other("unexpected reply".into()));
    };
    for l in &lines {
        print_log_line(run, None, l, json);
    }
    let seen = lines.len() as u64;
    let finished = match request(&Request::Runs {
        host: None,
        repo: None,
        limit: Some(10_000),
    })
    .await?
    {
        Response::Runs(runs) => runs
            .iter()
            .find(|r| r.id == run)
            .is_none_or(|r| r.status.is_finished()),
        _ => true,
    };
    if finished {
        return Ok(0);
    }
    while let Some(ev) = events(&mut conn).await {
        match ev {
            Event::LogLine { run: r, n, text } if r == run && n > seen => {
                print_log_line(run, Some(n), &text, json)
            }
            Event::RunFinished(info) if info.id == run => {
                return Ok(if info.status.is_success() {
                    0
                } else {
                    EXIT_FAILED
                });
            }
            Event::ShuttingDown => {}
            _ => {}
        }
    }
    Ok(0)
}

fn print_log_line(run: &str, n: Option<u64>, text: &str, json: bool) {
    if json {
        println!("{}", serde_json::json!({"run": run, "n": n, "text": text}));
    } else {
        println!("{text}");
    }
}

async fn run_and_wait(req: &Request, json: bool) -> Result<i32, ClientError> {
    let (mut conn, reply) = connect(&Request::EventStream).await?;
    reply.map_err(ClientError::Other)?;
    let Response::Started { runs } = request(req).await? else {
        return Err(ClientError::Other("unexpected reply".into()));
    };
    if !json {
        println!("started {}", runs.join(", "));
    }
    let mut pending: HashSet<String> = runs.into_iter().collect();
    let mut all_ok = true;
    while !pending.is_empty() {
        let Some(ev) = events(&mut conn).await else {
            return Err(ClientError::Other(
                "lost the connection to the daemon".into(),
            ));
        };
        match ev {
            Event::RunFinished(info) if pending.remove(&info.id) => {
                all_ok &= info.status.is_success();
                if json {
                    println!("{}", serde_json::to_string(&info).expect("serializable"));
                } else {
                    println!("{}", run_line(&info));
                }
            }
            Event::LogLine { run, text, .. } if pending.contains(&run) && !json => {
                println!("  {run}: {text}");
            }
            _ => {}
        }
    }
    Ok(if all_ok { 0 } else { EXIT_FAILED })
}

fn status_word(s: RunStatus) -> &'static str {
    match s {
        RunStatus::Queued => "queued",
        RunStatus::Running => "running",
        RunStatus::Succeeded => "succeeded",
        RunStatus::SucceededWithWarnings => "succeeded with warnings",
        RunStatus::Failed => "FAILED",
        RunStatus::Cancelled => "cancelled",
        RunStatus::Interrupted => "interrupted",
    }
}

fn ago(t: u64) -> String {
    let d = now().saturating_sub(t);
    humantime::format_duration(Duration::from_secs(d - d % 60)).to_string()
}

fn run_line(r: &RunInfo) -> String {
    let what = if r.kind == "create" {
        format!("{}/{}", r.host, r.repo)
    } else {
        format!("{} {}", r.kind, r.repo)
    };
    let mut s = format!(
        "{}  {}  {}  started {}",
        r.id,
        what,
        status_word(r.status),
        fmt_time(r.started)
    );
    if let Some(a) = &r.archive {
        s.push_str(&format!("  [{}: {} files]", a.name, a.nfiles));
    }
    if let Some(e) = &r.error {
        s.push_str(&format!("  ({e})"));
    }
    s
}

fn describe(ev: &Event) -> String {
    match ev {
        Event::State(s) => format!(
            "state: {} host(s), {} running",
            s.hosts.len(),
            s.running.len()
        ),
        Event::RunStarted(r) => format!("started  {}", run_line(r)),
        Event::RunFinished(r) => format!("finished {}", run_line(r)),
        Event::LogLine { run, text, .. } => format!("{run}: {text}"),
        Event::ConfigReloaded => "config reloaded".into(),
        Event::ConfigRejected { error } => format!("config rejected:\n{error}"),
        Event::ShuttingDown => "daemon shutting down".into(),
        Event::RepoFrozen { repo, reason } => format!("REPO FROZEN {repo}: {reason}"),
        Event::RepoUnfrozen { repo } => format!("repo unfrozen {repo}"),
        Event::MountStarted(m) => format!("mount started  {}", mount_line(m)),
        Event::MountEnded(m) => format!("mount ended    {}", mount_line(m)),
    }
}

fn bytes(n: u64) -> String {
    let units = ["B", "kB", "MB", "GB", "TB", "PB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1000.0 && i < units.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", units[i])
    }
}

fn mount_line(m: &MountInfo) -> String {
    let what = match &m.archive {
        Some(a) => format!("{}::{a}", m.repo),
        None => m.repo.clone(),
    };
    let left = m.expires_at.saturating_sub(now());
    format!(
        "{} on {}: {}  {}  ({} left, run {})",
        what,
        m.host,
        m.client_path.as_deref().unwrap_or("-"),
        if m.mounted { "mounted" } else { "mounting" },
        humantime::format_duration(Duration::from_secs(left - left % 60)),
        m.run
    )
}

fn print_status(s: &Status) {
    println!(
        "borg-cube daemon {}{}",
        s.version,
        if s.shutting_down {
            " (shutting down)"
        } else {
            ""
        }
    );
    if let Some(e) = &s.config_error {
        println!("\nCONFIG REJECTED (running the previous config):\n{e}");
    }
    if s.setup_mode {
        println!("\nweb UI in setup mode: `borg-cube msg setup-url` prints the URL");
    }
    for r in &s.repos {
        if let Some(f) = &r.frozen {
            println!(
                "\nREPO {} FROZEN since {}: {}\n  after checking, run `borg-cube msg unfreeze {}`",
                r.name,
                fmt_time(f.at),
                f.reason,
                r.name
            );
        }
    }
    for h in &s.hosts {
        let mut head = h.name.clone();
        if let Some(e) = &h.unreachable {
            head.push_str(&format!("  (unreachable: {e})"));
        }
        if let Some(t) = h.next_probe {
            head.push_str(&format!("  next probe {}", fmt_time(t)));
        }
        println!("\n{head}");
        for t in &h.targets {
            let last = match t.last_success {
                Some(ts) => format!("last success {} ago", ago(ts)),
                None => "never backed up".into(),
            };
            let mut extra = String::new();
            if let Some(r) = &t.running {
                extra.push_str(&format!("  running {r}"));
            } else if t.due {
                extra.push_str("  DUE");
            } else if let Some(n) = t.next_due {
                extra.push_str(&format!("  next {}", fmt_time(n)));
            }
            if let (Some(e), false) = (&t.last_error, t.running.is_some())
                && t.last_attempt > t.last_success
            {
                extra.push_str(&format!("  last attempt failed: {e}"));
            }
            println!("  {:<20} {last}{extra}", t.repo);
        }
    }
    if !s.repos.is_empty() {
        println!("\nrepos:");
        for r in &s.repos {
            let check = match (r.last_check, r.last_check_ok) {
                (Some(t), Some(true)) => format!("checked ok {} ago", ago(t)),
                (Some(t), _) => format!("CHECK FAILED {} ago", ago(t)),
                (None, _) => "never checked".into(),
            };
            let busy = r
                .busy
                .as_ref()
                .map(|b| format!("  busy: {b}"))
                .unwrap_or_default();
            println!(
                "  {:<20} {:<28} {:>5} archives  {check}{}{busy}",
                r.name,
                r.location,
                r.archives,
                if r.frozen.is_some() { "  FROZEN" } else { "" }
            );
        }
    }
    if !s.mounts.is_empty() {
        println!("\nmounts:");
        for m in &s.mounts {
            println!("  {}", mount_line(m));
        }
    }
    if !s.running.is_empty() {
        println!("\nrunning:");
        for r in &s.running {
            println!("  {}", run_line(r));
        }
    }
}

fn print_human(resp: &Response) {
    match resp {
        Response::Handled => println!("ok"),
        Response::Version { version } => println!("{version}"),
        Response::Status(s) => print_status(s),
        Response::Runs(runs) => {
            for r in runs {
                println!("{}", run_line(r));
            }
        }
        Response::Log { lines } => {
            for l in lines {
                println!("{l}");
            }
        }
        Response::Started { runs } => println!("started {}", runs.join(", ")),
        Response::Archives(list) => {
            for a in list {
                let size = a
                    .stats
                    .as_ref()
                    .map(|s| {
                        format!(
                            "{:>8} files {:>12} original {:>12} deduplicated",
                            s.nfiles,
                            bytes(s.original_size),
                            bytes(s.deduplicated_size)
                        )
                    })
                    .unwrap_or_default();
                println!(
                    "{:<40} {:<26} {size}",
                    a.name,
                    a.start.as_deref().unwrap_or("")
                );
            }
        }
        Response::Mounts(list) => {
            if list.is_empty() {
                println!("no mounts");
            }
            for m in list {
                println!("{}", mount_line(m));
            }
        }
        Response::Mounted(m) => println!("{}", mount_line(m)),
        Response::SetupUrl { url } => println!("{url}"),
    }
}
