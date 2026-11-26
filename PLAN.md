# burrow — plan

Working name; rename freely. A small, config-file-driven borg backup system
where **borg runs on the machine being backed up, but the repository and all
repository credentials stay on the backup server.** The client is reached over
SSH and talks to the repo only through a reverse-forwarded unix socket that
exists for the length of one job.

## Goals

- One TOML file defines everything: hosts, sources, repos, schedules,
  retention. No configuration through the UI.
- Clients hold **no credentials**: no SSH keys, no repo URL they can reach
  later, nothing on disk. (The repo passphrase is in client memory during a
  run; that is unavoidable because borg encrypts where it runs.)
- Each host defines its own borg command prefix, e.g.
  `systemd-inhibit --what=sleep ... borg`, so machines that sleep stay awake
  for the run.
- Sleepy machines: back up "when due and reachable", not "at 02:00 or fail".
- A tiny web UI: status, logs, browse archives, download files. Browsing is
  served from a SQLite index, never by calling borg live.
- Backup and maintenance are split: create runs on the client; index, prune,
  compact and check run locally on the server.
- Borg 1.4 and borg 2 both supported, chosen per repo.
- Small container image and low idle memory.

## Non-goals (for v1)

- Configuring through the UI, multiple users, roles.
- Pull-over-sshfs, agents, or anything that needs a daemon on the client.
- Multiple sources from different hosts in one archive.
- Repos on a third machine (possible later: the server-side socket can be
  connected to `ssh repohost borg serve` instead of a local `borg serve`).

## Prior art (checked 2026-11)

- Borg's own docs, "Backing up in pull mode" (socat section): the upstream
  write-up of this tunnel. https://borgbackup.readthedocs.io/en/latest/deployment/pull-backup.html
- `u1735067/bbbs` (bash wrappers, last commit 2021) and
  `horazont/borg-pull-wrappers` (Go, 1 commit, 2019): unmaintained
  implementations of the same trick. Useful references for M0, not for reuse.
- BackupPC: a pull model with a web UI, built for laptops that come and go,
  but it uses rsync and isn't borg. Rejected because there's no client-side
  encryption or borg dedup, and its config is Perl.
- Borg web UIs (borg-ui, Borgitory, borgmatic UIs): none does pull through a
  tunnel; they browse archives through FUSE mounts, not an index.

## Architecture

```
 backup server (container)                            client (sleepy laptop)
 ┌──────────────────────────────────┐                 ┌──────────────────────────────┐
 │ burrow daemon (Rust)             │   ssh (server's │                              │
 │  ├ scheduler (due + reachable)   │   key → client) │  sshd                        │
 │  ├ runner ──────────── ControlMaster ─────────────▶│   │                          │
 │  │   └ job socket listener       │                 │   ├ -R  /tmp/burrow.X/s.sock │
 │  │       └ borg serve / borg2    │◀── forwarded ───│   │      ▲                   │
 │  │         serve (restricted)    │    unix socket  │   │      │ socat/python relay│
 │  │                               │                 │   │      │ (BORG_RSH)        │
 │  ├ maintenance (prune/compact/   │                 │   └ <borg_command> create    │
 │  │   check, local borg)          │                 │     e.g. systemd-inhibit ... │
 │  ├ indexer → SQLite              │                 │          borg create ...     │
 │  └ web UI (read-mostly)          │                 └──────────────────────────────┘
 │ /srv/borg/<host>  (repos)        │
 └──────────────────────────────────┘
```

### The tunnel, exactly

Per job:

1. **Open a master connection:**
   `ssh -M -S $RUNTIME/ctl-<job> -o ControlPersist=no -o ServerAliveInterval=15 -o ServerAliveCountMax=4 -o ExitOnForwardFailure=yes -o BatchMode=yes user@client`
   The tool owns this ssh config (known_hosts file, identity file); it does not
   use `~/.ssh/config`.
2. **Preflight over the master:** `uname`, `<borg_command> --version`, find a
   relay (`socat`, else `python3`, else `nc -U`), `mktemp -d /tmp/burrow.XXXXXX`
   (mode 0700). Refuse a client borg whose major version differs from the
   repo's `borg_version`.
3. **Server-side listener (in the daemon, no socat):** a unix socket at
   `$RUNTIME/job-<id>.sock` (mode 0600). On each accept, spawn the right
   server for the repo's version, restricted to that one repo, and splice the
   socket to its stdin/stdout:
   - borg 1: `borg serve --restrict-to-repository <path> [--append-only]`
   - borg 2: `borg2 serve --restrict-to-repository <path>`, plus whatever
     borg 2 offers in place of append-only (see "Borg 1 vs 2").

   Accept only while the job is running.
4. **Add the forward:**
   `ssh -S ctl -O forward -R <clientdir>/s.sock:$RUNTIME/job-<id>.sock user@client`
   (adding it after `mktemp` gets around the "-R needs the directory to exist
   first" ordering problem).
5. **Run the backup:** `ssh -S ctl user@client sh -s` with a bootstrap script
   fed on **stdin**, so nothing secret is on any command line:
   ```sh
   set -eu
   export BORG_PASSPHRASE='...'          # only in this process's env
   export BORG_RSH="sh -c 'exec socat - UNIX-CONNECT:<clientdir>/s.sock' relay"
   export BORG_REPO='ssh://burrow<repo_path>'
   exec <borg_command...> create <version-specific args> <sources> <excludes>
   ```
   `sh -c '…' relay` discards the `host borg serve …` arguments borg appends to
   `BORG_RSH`. The hostname in the URL is a dummy. The `create` arguments come
   from the backend for the repo's borg version (`--json --log-json
   --progress`, checkpointing, compression).
6. **Teardown (always, including on cancel):** cancel the forward, `rm -rf`
   the client dir, close the master, stop the listener, kill any `borg serve`
   that is left.

Notes:
- `/proc/<pid>/environ` is readable only by the same user and root, so an
  env var is acceptable; the command line is not (`ps` shows it to everyone).
- **If the prefix uses sudo**, sudo strips the environment. Use
  `sudo --preserve-env=BORG_PASSPHRASE,BORG_RSH,BORG_REPO`, and a sudoers rule
  limited to that command. Document this in the example config.
- The socket dir is 0700 and owned by the ssh user, so other local users can't
  reach the repo. Root on the client can, during the run; that's inherent.
- With borg 1, `--append-only` on the serve side means a compromised client
  can add archives but can't delete history. Server-local prune still works
  because it doesn't go through `borg serve`.

### Split-brain operations

| Operation | Runs on | How |
|---|---|---|
| `create` | client | through the tunnel |
| `init` / `repo-create` | server | local (repokey mode) |
| index archive | server | local, list the archive as JSON lines |
| prune / compact | server | local, after create, under the repo lock |
| check | server | local, on its own schedule |
| download file/dir | server | local `extract --stdout` / `export-tar` |
| migrate 1 → 2 | server | local `borg2 transfer`, when you choose to |
| restore to client (v2) | client | through the tunnel, `extract` |

- **One repo per host** (recommended default). Several clients writing to one
  repo force borg's chunk cache to resync every run and fight over the lock.
- **Per-repo mutex in the daemon:** create, prune, compact, check and index of
  a repo never overlap. Also pass `--lock-wait` to borg as a second line of
  defence.
- **SQLite is a cache; the repo is the truth.** After every create and prune,
  reconcile: list the repo's archives; index the new ones, and drop rows for
  archives that are gone. A `burrow reindex` command rebuilds everything.

### Borg 1 vs 2

All borg invocation goes through one trait, `BorgBackend`, with `V1` and `V2`
implementations. Nothing outside `src/borg/` builds borg arguments or parses
borg output.

| Concern | Borg 1.4 | Borg 2 (beta; re-check at M1) |
|---|---|---|
| Binary in the container | `borg` (from apk) | `borg2` (venv, see container) |
| Repo selection | `BORG_REPO` / `REPO::ARCHIVE` | `BORG_REPO` / `-r REPO`, no `::` |
| Create repo | `init -e repokey-blake2` | `repo-create -e repokey-blake2-chacha20-poly1305` (verify) |
| Archive identity | unique name | name is a series, archives identified by id: index by id |
| List archives / contents | `list --json` / `list --json-lines ::A` | `repo-list --json` / `list --json-lines A` (verify) |
| Append-only | `serve --append-only` | append-only was reworked: verify what 2.x offers (e.g. repo permissions) before M2 |
| Space reclaim | `prune` then `compact` | `prune`/`delete` only mark; `compact` frees space |

Rule: **don't use borg 2 for real data until it's final.** Ship the V2
backend behind the per-repo setting, tested in CI, so switching later is a
config change plus `borg2 transfer`.

## Configuration (example)

```toml
[server]
state_dir   = "/var/lib/burrow"            # sqlite, logs, runtime sockets
ssh_key     = "/etc/burrow/id_ed25519"     # server → clients
known_hosts = "/etc/burrow/known_hosts"

[server.web]
listen   = "127.0.0.1:8484"                # put behind Tailscale/reverse proxy
htpasswd = "/etc/burrow/htpasswd"

[defaults]
borg_command = ["borg"]
relay        = "auto"                      # auto | socat | python3 | nc
compression  = "zstd,6"
append_only  = true

[defaults.schedule]
every       = "24h"
window      = "00:00-23:59"
probe_every = "15m"

[defaults.retention]
daily   = 7
weekly  = 4
monthly = 12

[repos.laptop]
path            = "/srv/borg/laptop"
borg_version    = 1                         # 1 | 2
passphrase_file = "/etc/burrow/secrets/laptop"   # 0600, never inline

[hosts.laptop]
repo        = "laptop"
ssh         = { user = "backup", host = "laptop.lan", port = 22 }
wake_on_lan = { mac = "aa:bb:cc:dd:ee:ff", broadcast = "192.168.1.255" }  # optional
borg_command = [
  "systemd-inhibit",
  "--what=sleep:idle:handle-lid-switch",
  "--who=burrow",
  "--why=backup in progress",
  "--mode=block",
  "sudo", "--preserve-env=BORG_PASSPHRASE,BORG_RSH,BORG_REPO",
  "borg",
]
sources   = ["/home", "/etc"]
exclude   = ["/home/*/.cache", "*.tmp"]
pre_hook  = []                              # optional commands run on the client
post_hook = []

[hosts.laptop.schedule]                     # optional per-host override
every = "12h"
```

Validation is strict (`#[serde(deny_unknown_fields)]`): unknown keys are
errors, paths are absolute, every host's repo exists, durations parse.
Host tables inherit from `[defaults]`; a host's value replaces the default and
is not merged with it. `burrow check-config` prints the resolved config.

## Sleepy machines

- A host is **due** when `now - last_success >= every` and we're inside
  `window`.
- While due: every `probe_every`, optionally send WoL and wait, then
  `ssh -o ConnectTimeout=5 ... true`. On success, run. On failure, stay due.
- `systemd-inhibit --mode=block` stops logind-initiated sleep (idle, lid,
  suspend key). It does not stop a forced suspend or a battery-critical
  shutdown. Those just drop the connection: `ServerAliveInterval` notices it,
  the job is marked interrupted, and the next run resumes from borg's
  checkpoint.
- To verify on target distros: that the backup user may take a `sleep` block
  inhibitor over a non-graphical ssh session (polkit action
  `org.freedesktop.login1.inhibit-block-sleep`). If not, ship a polkit rule in
  the docs, or put `sudo` before `systemd-inhibit`.
- Possible later addition: the UI shows "overdue N days" per host, and a
  notification goes out when that crosses a threshold.

## SQLite index

```sql
archives(id, repo, borg_version, borg_id UNIQUE, name, start, end, hostname,
         nfiles, original_size, compressed_size, deduplicated_size, indexed_at)
names(id, name UNIQUE)                       -- interned path components
dirs(id, parent_id, name_id, UNIQUE(parent_id, name_id))
entries(archive_id, dir_id, name_id, type, mode, uid, gid, user, grp,
        size, mtime, PRIMARY KEY(archive_id, dir_id, name_id)) WITHOUT ROWID
runs(id, host, kind, started, ended, status, exit_code, log_path, stats_json)
host_state(host, last_attempt, last_success, last_error)
```

- Archives are keyed by borg's archive id, not name, so borg 2's name series
  work unchanged.
- Interning directories and names keeps a row at ~30–50 bytes. 1M files × 30
  archives comes to about 1–2 GB, which is fine; add a `index_keep = N` option
  to index only the newest N archives per repo if it isn't.
- Directory listing is one indexed query on `(archive_id, dir_id)`.
- Search: an optional FTS5 table over `names`, later.
- WAL mode; the indexer writes in one transaction per archive, so the UI never
  sees half an archive. Parse borg's JSON lines in a streaming way, never
  buffering a whole archive listing.

## Web UI (tiny)

Server-rendered HTML with htmx (vendored, embedded in the binary); no SPA, no
JS build step.

- **Dashboard:** hosts with last success, next due, current run and live log
  tail (server-sent events), plus a "run now" button.
- **Runs:** history and full logs.
- **Browse:** repo → archive → directory tree; file metadata; download a file
  (`extract --stdout`) or a directory as tar (`export-tar`), streamed.
- **Read-only apart from "run now" and "cancel".** It never edits config.
- It can download every backed-up file, so it binds to localhost by default
  and requires auth.

## Tech choices (decided)

- **Rust, stable toolchain, one binary** (`burrow`), with subcommands:
  `daemon`, `run <host>`, `prune <repo>`, `index`, `reindex`,
  `check-config`, `status`. The CLI subcommands talk to a running daemon over
  a local unix socket, or do the work directly when no daemon is running.
- **Crates:**
  - async and processes: `tokio`
  - web: `axum`, plus `tokio-stream` for server-sent events
  - templates: `minijinja` (templates embedded with `include_str!`)
  - SQLite: `rusqlite` with `bundled`
  - config: `serde` + `toml`
  - CLI: `clap`
  - logging: `tracing`
  - durations: `humantime`
  - unix permissions and signals: `nix`

  Keep this list short; justify any addition.
- **Build:** static musl binary (`x86_64-unknown-linux-musl`, and
  `aarch64` if wanted).
- **Config:** TOML (see above).

## Container

A multi-stage `Dockerfile`:

1. **`rust:alpine` build stage:** `cargo build --release` for musl, giving a
   static binary.
2. **`python:alpine`-matched build stage for borg 2:** create
   `/opt/borg2` as a venv on Alpine's system `python3` (it must be the same
   Python as the final image), and `pip install borgbackup==2.0.0bNN` from
   source (needs gcc, musl-dev, openssl-dev, lz4-dev, zstd-dev,
   xxhash-dev, acl-dev, pkgconf). Pin the exact beta.
3. **Final `alpine:3.xx` (pinned):**
   - packages: `borgbackup` (1.4.x, from apk), `openssh-client`, the borg 2
     runtime libs (openssl, lz4-libs, zstd-libs, xxhash, acl-libs)
   - copy in `/opt/borg2` and symlink `/usr/local/bin/borg2`
   - copy in `/usr/local/bin/burrow`
   - no socat needed on the server.

Borg's official standalone binaries are built for glibc and won't run on
Alpine, so borg 2 is built from source. Record the actual image size at M6
(estimate: ~110–130 MB, almost all borg + Python). A build argument
`WITH_BORG2=0` gives a smaller image with borg 1 only.

Volumes: `/etc/burrow` (config, keys, secrets; read-only), `/var/lib/burrow`
(state), `/srv/borg` (repos).

## Code layout

```
src/
  main.rs            CLI (clap) → subcommands
  config.rs          TOML model, defaults inheritance, validation
  borg/mod.rs        BorgBackend trait, version detection
  borg/v1.rs         borg 1.4 args + output parsing
  borg/v2.rs         borg 2 args + output parsing
  ssh.rs             ControlMaster session: open, exec, forward, close
  tunnel.rs          per-job unix listener, spawns + splices `serve`
  bootstrap.rs       client-side `sh -s` script builder (secret-safe)
  runner.rs          one backup job end to end, with guaranteed teardown
  maint.rs           prune / compact / check, local
  locks.rs           per-repo async mutex
  index/             streaming list parser → SQLite, reconcile
  db.rs              schema, migrations, queries
  sched.rs           due / window / probe / WoL
  web/               axum routes, templates, SSE log tail, downloads
tests/integration/   docker compose server + client(s)
```

## Milestones

| # | Deliverable | Done when |
|---|---|---|
| M0 | `spike/tunnel.sh`: bash proof of the tunnel with borg 1.4 | `borg create` from a client into a server repo works; the client has no key; the passphrase doesn't show in `ps` |
| M1 | Cargo project, config model + validation, `BorgBackend` V1, `burrow run <host>`: ControlMaster, preflight, listener, forward, create, teardown, logs to file | Backs up a real host; Ctrl-C cleans up on both ends |
| M2 | Repo ops: `init`, per-repo lock, prune + compact after create, `check` | Retention applied; no lock collisions under concurrent triggers |
| M3 | SQLite index + reconcile; `burrow index/reindex` | Index matches the repo after create and prune; indexes 1M entries in under a minute |
| M4 | Daemon scheduler: due/window/probe/WoL, retries, `host_state` | A sleeping host gets backed up within one probe interval of waking |
| M5 | Web UI | Browse and download work for an archive with more than 1M files without slowness |
| M6 | Container (Dockerfile above), compose example, install docs, client setup docs (authorized_keys with `restrict`, sudoers, polkit) | A fresh install from the README works; image size recorded |
| M7 | `BorgBackend` V2 + `borg2` in the container; `borg_version = 2` repos; `migrate` subcommand wrapping `borg2 transfer` | The integration suite passes on both versions |
| M8 (later) | Restore to client through the tunnel; notifications (webhook/ntfy) | — |

## Test strategy

- **Unit:** config validation and defaults inheritance; command and bootstrap
  building (assert that no secret is in any argv); due-ness logic; JSON-lines
  parser for both borg versions (fixture files); index reconcile.
- **Integration:** docker compose with `server` and `client` containers
  (client runs sshd + borg + socat; one client per borg version).
  - Full backup.
  - Interrupted backup: kill the ssh link, then resume.
  - Prune + reindex.
  - Append-only (borg 1): a client-initiated `borg delete` through the
    tunnel fails.
  - Another local user on the client can't connect to the socket.
  - The passphrase isn't visible in `ps` on either side.
  - Cleanup leaves no sockets or dirs behind.
- **Manual:** a real laptop with `systemd-inhibit`; check
  `systemd-inhibit --list` during a run.

## Decisions

Made:
1. Rust (over Python and Go).
2. TOML config.
3. Borg 1.4 for real data; borg 2 supported per repo, for testing until it's
   final.
4. Alpine container, pinned release.

Still open:
5. Do clients ssh in as root, or as a user plus sudo? (Recommended: a
   dedicated user, `authorized_keys` with `restrict,port-forwarding`, and a
   sudoers rule for borg.)
6. Append-only on by default? (Recommended: yes, for borg 1. For borg 2,
   decide once its equivalent is checked.)
7. Web UI auth: htpasswd basic auth, or rely on a reverse proxy / Tailscale.
