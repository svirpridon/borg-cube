//! borg-cube: pull-style borg backups. borg runs on the machine being
//! backed up; repos and every credential stay on the server. See PLAN.md.

mod bootstrap;
mod borg;
mod cli;
mod client;
mod config;
mod control;
mod daemon;
mod db;
mod hostkeys;
mod index;
mod ipc;
mod job;
mod locks;
mod maint;
mod mount;
mod paths;
mod restore;
mod runner;
mod sched;
mod secrets;
mod shell;
mod ssh;
mod tunnel;
mod web;

use std::io::IsTerminal;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
    name = "borg-cube",
    version = daemon::VERSION,
    about = "Pull-style borg backups with server-held repos and keys"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Run the daemon (the container's main process).
    Daemon,
    /// Parse and validate the config; print every error.
    Validate {
        /// Print the resolved config (defaults filled in).
        #[arg(long)]
        print: bool,
    },
    /// Print a machine's host keys as a `host_key = …` line, with fingerprints.
    Keyscan {
        hostname: String,
        #[arg(short, long, default_value_t = 22)]
        port: u16,
    },
    /// Print the public key to install on clients and remote repo hosts.
    SshPubkey,
    /// Talk to the running daemon.
    Msg(cli::MsgArgs),
}

fn init_logging() {
    let level = match std::env::var("BORG_CUBE_LOG").as_deref() {
        Ok("debug") => tracing::Level::DEBUG,
        Ok("trace") => tracing::Level::TRACE,
        Ok("warn") => tracing::Level::WARN,
        Ok("error") => tracing::Level::ERROR,
        _ => tracing::Level::INFO,
    };
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .with_target(false)
        .init();
}

fn exit(code: i32) -> ExitCode {
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if !matches!(cli.cmd, Cmd::Daemon) {
        // Rust ignores SIGPIPE, so `borg-cube msg status | head` would panic
        // in println!. Client commands die quietly instead, like other tools.
        // SAFETY: called before any threads start.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("cannot start the async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match cli.cmd {
        Cmd::Daemon => {
            init_logging();
            exit(rt.block_on(daemon::run()))
        }
        Cmd::Validate { print } => match config::load(&paths::config_file()) {
            Ok(cfg) => {
                if print {
                    match toml::to_string(&cfg) {
                        Ok(s) => print!("{s}"),
                        Err(e) => eprintln!("cannot print the config: {e}"),
                    }
                } else {
                    println!(
                        "{}: ok ({} hosts, {} repos)",
                        paths::config_file().display(),
                        cfg.hosts.len(),
                        cfg.repos.len()
                    );
                }
                for m in secrets::missing(&cfg) {
                    eprintln!("warning: {m}");
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{}:\n{e}", paths::config_file().display());
                exit(2)
            }
        },
        Cmd::Keyscan { hostname, port } => match rt.block_on(hostkeys::keyscan(&hostname, port)) {
            Ok(s) => {
                print!("{s}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        },
        Cmd::SshPubkey => match secrets::public_key() {
            Ok(k) => {
                println!("{k}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        },
        Cmd::Msg(args) => exit(rt.block_on(cli::main(args))),
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    #[test]
    fn msg_help_lists_commands_by_name() {
        let mut cli = super::Cli::command();
        let help = cli
            .find_subcommand_mut("msg")
            .unwrap()
            .render_help()
            .to_string();
        let names: Vec<&str> = (help.lines())
            .skip_while(|l| !l.starts_with("Commands:"))
            .skip(1)
            .take_while(|l| l.starts_with("  "))
            .filter_map(|l| l.split_whitespace().next())
            .collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert!(names.len() > 20, "{help}");
        assert_eq!(names, sorted);
    }
}
