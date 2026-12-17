//! `borg-cube msg …`: the client side of the control socket (PLAN.md
//! "CLI"). `--json` prints the daemon's replies for scripts.

use std::collections::HashSet;

use clap::{Args, Subcommand};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::UnixStream;
use tokio::net::unix::OwnedReadHalf;

use crate::daemon::{fmt_bytes, fmt_secs, fmt_time, now};
use crate::ipc::{
    Event, Health, MountInfo, Reply, Request, Response, RunInfo, RunKind, RunStatus, Status,
};
use crate::paths;

pub const EXIT_FAILED: i32 = 1;
pub const EXIT_NOT_RUNNING: i32 = 3;

#[derive(Args, Debug)]
// Commands sorted by name in --help: the variants follow the protocol's
// order (`Request` in ipc.rs), which means nothing to a reader.
#[command(next_display_order = None)]
pub struct MsgArgs {
    /// Print the daemon's replies as JSON.
    #[arg(long, global = true)]
    json: bool,
    /// For commands that start runs: wait for them to finish; exit 1 if
    /// any failed.
    #[arg(short, long, global = true)]
    wait: bool,
    #[command(subcommand)]
    cmd: MsgCmd,
}

/// `msg`'s commands: the daemon's requests, plus `log`, whose `-f` is the
/// CLI's own.
#[derive(Subcommand, Debug)]
enum MsgCmd {
    /// A run's log.
    Log {
        run: String,
        /// Keep printing until the run finishes.
        #[arg(short, long)]
        follow: bool,
    },
    #[command(flatten)]
    Request(Request),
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
    let line = conn.lines.next_line().await.ok()??;
    serde_json::from_str(&line).ok()
}

pub async fn main(args: MsgArgs) -> i32 {
    let req = match args.cmd {
        MsgCmd::Log { run, follow: true } => {
            return finish(follow_log(&run, args.json).await, args.json);
        }
        MsgCmd::Log { run, follow: false } => Request::Log { run },
        MsgCmd::Request(r) => r,
    };
    let result = match req {
        Request::EventStream => event_stream(args.json).await,
        Request::Version => version(args.json).await,
        Request::Health => match request(&req).await {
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
        _ if args.wait => run_and_wait(&req, args.json).await,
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
    finish(result, args.json)
}

/// The exit code, after printing an error.
fn finish(result: Result<i32, ClientError>, json: bool) -> i32 {
    match result {
        Ok(code) => code,
        Err(ClientError::NotRunning(e)) => {
            eprintln!("{e}");
            EXIT_NOT_RUNNING
        }
        Err(ClientError::Other(e)) => {
            if json {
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
        println!("{}", serde_json::json!({ "version": version }));
    } else {
        println!("{version}");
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

/// The vault part of a repo id (`<host>@<vault>`).
fn vault_of(repo: &str) -> &str {
    repo.rsplit_once('@').map_or(repo, |(_, v)| v)
}

fn ago(t: u64) -> String {
    fmt_secs(now().saturating_sub(t))
}

fn run_line(r: &RunInfo) -> String {
    let what = if r.kind == RunKind::Create {
        format!("{} -> {}", r.host, vault_of(&r.repo))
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
        Event::ShuttingDown => "daemon shutting down".into(),
        Event::RepoFrozen { repo, reason } => format!("REPO FROZEN {repo}: {reason}"),
        Event::RepoUnfrozen { repo } => format!("repo unfrozen {repo}"),
        Event::MountStarted(m) => format!("mount started  {}", mount_line(m)),
        Event::MountEnded(m) => format!("mount ended    {}", mount_line(m)),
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
        fmt_secs(left),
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
    if s.setup_mode {
        println!("\nweb UI in setup mode: `borg-cube msg setup-url` prints the URL");
    }
    for r in &s.repos {
        if let Some(f) = &r.frozen {
            println!(
                "\nREPO {} FROZEN since {}: {}\n  after checking, run `borg-cube msg unfreeze {} {}`",
                r.name,
                fmt_time(f.at),
                f.reason,
                r.host,
                r.vault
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
                extra.push_str(if t.health == Health::Late {
                    "  LATE"
                } else {
                    "  DUE"
                });
            } else if let Some(n) = t.next_due {
                extra.push_str(&format!("  next {}", fmt_time(n)));
            }
            if let (Some(e), false) = (&t.last_error, t.running.is_some())
                && t.last_attempt > t.last_success
            {
                extra.push_str(&format!("  last attempt failed: {e}"));
            }
            println!("  -> {:<20} {last}{extra}", t.vault);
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
            let verify = match (r.last_verify, r.last_verify_ok) {
                (Some(t), Some(true)) => format!("verified ok {} ago", ago(t)),
                (Some(t), _) => format!("VERIFY FAILED {} ago", ago(t)),
                (None, _) => "never verified".into(),
            };
            let busy = r
                .busy
                .as_ref()
                .map(|b| format!("  busy: {b}"))
                .unwrap_or_default();
            println!(
                "  {:<32} {:<40} {:>5} archives  {check}, {verify}{}{busy}",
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
                            fmt_bytes(s.original_size),
                            fmt_bytes(s.deduplicated_size)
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
        Response::Key { key, .. } => print!("{key}"),
    }
}
