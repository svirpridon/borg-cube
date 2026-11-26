# burrow — plan

Working name; rename freely. A small, config-file-driven borg backup system
where **borg runs on the machine being backed up, but the repository and all
repository credentials stay on the backup server.** The client is reached over
SSH and talks to the repo only through a reverse-forwarded unix socket that
exists for the length of one job.

## Goals

- One YAML file defines everything: hosts, sources, repos, schedules,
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
 backup server                                        client (sleepy laptop)
 ┌──────────────────────────────────┐                 ┌──────────────────────────────┐
 │ burrowd                          │   ssh (server's │                              │
 │  ├ scheduler (due + reachable)   │   key → client) │  sshd                        │
 │  ├ runner ──────────── ControlMaster ─────────────▶│   │                          │
 │  │   └ job socket listener       │                 │   ├ -R  /tmp/burrow.X/s.sock │
 │  │       └ borg serve            │◀── forwarded ───│   │      ▲                   │
 │  │         --restrict-to-repo    │    unix socket  │   │      │ socat/python relay│
 │  │         [--append-only]       │                 │   │      │ (BORG_RSH)        │
 │  │            │                  │                 │   └ <borg_command> create    │
 │  ├ maintenance (prune/compact/   │                 │     e.g. systemd-inhibit ... │
 │  │   check, local borg)          │                 │          borg create ...     │
 │  ├ indexer → SQLite              │                 └──────────────────────────────┘
 │  └ web UI (read-mostly)          │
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
   (mode 0700). Refuse a borg major version different from the server's.
3. **Server-side listener:** start a unix socket in `$RUNTIME/job-<id>.sock`
   (mode 0600). On each accept, spawn
   `borg serve --restrict-to-repository <repo_path> [--append-only]` and splice
   the socket to its stdin/stdout. Accept only while the job is running.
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
   exec <borg_command...> create --json --log-json --progress \
        --checkpoint-interval 600 ::'{hostname}-{now:%Y-%m-%dT%H:%M:%S}' <sources> <excludes>
   ```
   `sh -c '…' relay` discards the `host borg serve …` arguments borg appends to
   `BORG_RSH`. The hostname in the URL is a dummy.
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
- `--append-only` on the serve side means a compromised client can add
  archives but can't delete history. Server-local prune still works because it
  doesn't go through `borg serve`.

### Split-brain operations

| Operation | Runs on | How |
|---|---|---|
| `create` | client | through the tunnel |
| `init` | server | local `borg init` (repokey mode) |
| index archive | server | local `borg list --json-lines ::archive` |
| prune / compact | server | local, after create, under the repo lock |
| check | server | local, on its own schedule |
| download file/dir | server | local `borg extract --stdout` / `borg export-tar` |
| restore to client (v2) | client | through the tunnel, `borg extract` |

- **One repo per host** (recommended default). Several clients writing to one
  repo force borg's chunk cache to resync every run and fight over the lock.
- **Per-repo mutex in burrowd:** create, prune, compact, check and index of a
  repo never overlap. Also pass `--lock-wait` to borg as a second line of
  defence.
- **SQLite is a cache; the repo is the truth.** After every create and prune,
  reconcile: `borg list --json` gives the archive set; index the new archives,
  and drop rows for archives that are gone. A `burrow reindex` command rebuilds
  everything.

## Configuration (example)

```yaml
server:
  state_dir: /var/lib/burrow          # sqlite, logs, runtime sockets
  ssh_key: /etc/burrow/id_ed25519     # server → clients
  known_hosts: /etc/burrow/known_hosts
  web:
    listen: 127.0.0.1:8484            # put behind Tailscale/reverse proxy
    auth: { basic_htpasswd: /etc/burrow/htpasswd }

defaults:
  borg_command: [borg]
  relay: auto                         # auto | socat | python3 | nc
  schedule: { every: 24h, window: "00:00-23:59", probe_every: 15m }
  retention: { daily: 7, weekly: 4, monthly: 12 }
  compression: zstd,6
  append_only: true

repos:
  laptop:
    path: /srv/borg/laptop
    passphrase_file: /etc/burrow/secrets/laptop   # 0600, never in YAML

hosts:
  laptop:
    ssh: { user: backup, host: laptop.lan, port: 22 }
    repo: laptop
    wake_on_lan: { mac: "aa:bb:cc:dd:ee:ff", broadcast: 192.168.1.255 }  # optional
    borg_command:
      - systemd-inhibit
      - --what=sleep:idle:handle-lid-switch
      - --who=burrow
      - --why=backup in progress
      - --mode=block
      - sudo
      - --preserve-env=BORG_PASSPHRASE,BORG_RSH,BORG_REPO
      - borg
    sources: [/home, /etc]
    exclude: ["/home/*/.cache", "*.tmp"]
    pre_hook: []                       # optional commands run on the client
    post_hook: []
```

Validation is strict: unknown keys are errors, paths are absolute, every host's
repo exists. `burrow check-config` prints the resolved config.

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
archives(id, repo, name, borg_id, start, end, hostname, nfiles,
         original_size, compressed_size, deduplicated_size, indexed_at)
names(id, name UNIQUE)                       -- interned path components
dirs(id, parent_id, name_id, UNIQUE(parent_id, name_id))
entries(archive_id, dir_id, name_id, type, mode, uid, gid, user, grp,
        size, mtime, PRIMARY KEY(archive_id, dir_id, name_id)) WITHOUT ROWID
runs(id, host, kind, started, ended, status, exit_code, log_path, stats_json)
host_state(host, last_attempt, last_success, last_error)
```

- Interning directories and names keeps a row at ~30–50 bytes. 1M files × 30
  archives comes to about 1–2 GB, which is fine; add a `index_keep: N` option
  to index only the newest N archives per repo if it isn't.
- Directory listing is one indexed query on `(archive_id, dir_id)`.
- Search: an optional FTS5 table over `names`, later.
- WAL mode; the indexer writes in one transaction per archive, so the UI never
  sees half an archive.

## Web UI (tiny)

Server-rendered HTML with htmx; no SPA, no build step.

- **Dashboard:** hosts with last success, next due, current run and live log
  tail, plus a "run now" button.
- **Runs:** history and full logs.
- **Browse:** repo → archive → directory tree; file metadata; download a file
  (`borg extract --stdout`) or a directory as tar (`borg export-tar`).
- **Read-only apart from "run now" and "cancel".** It never edits config.
- It can download every backed-up file, so it binds to localhost by default
  and requires auth.

## Tech choices (recommended; change before M1 if you disagree)

- **Python 3.12, `uv`.** Borg's JSON output and asyncio subprocess handling
  make this natural. Dependencies: `pydantic` (config), `pyyaml`, `starlette` +
  `jinja2` + `uvicorn`, stdlib `sqlite3`. The alternative is Go, for a single
  static binary.
- **Borg 1.4.x** on server and clients. Borg 2 has a different CLI and repo
  format; keep the borg-invocation layer in one module so switching later is
  contained.
- **systemd unit** for `burrowd`. A CLI (`burrow run|prune|index|reindex|check-config|status`)
  talks to the same code, and through a local socket to the daemon when it's
  running.

## Milestones

| # | Deliverable | Done when |
|---|---|---|
| M0 | `spike/tunnel.sh`: bash proof of the tunnel | `borg create` from a client into a server repo works; the client has no key; the passphrase doesn't show in `ps` |
| M1 | Config model + validation; `burrow run <host>`: ControlMaster, preflight, listener, forward, create, teardown, logs to file | Backs up a real host; Ctrl-C cleans up on both ends |
| M2 | Repo ops: `init`, per-repo lock, prune + compact after create, `check` | Retention applied; no lock collisions under concurrent triggers |
| M3 | SQLite index + reconcile; `burrow index/reindex` | Index matches `borg list` after create and prune |
| M4 | `burrowd` scheduler: due/window/probe/WoL, retries, `host_state` | A sleeping host gets backed up within one probe interval of waking |
| M5 | Web UI | Browse and download work for an archive with more than 1M files without slowness |
| M6 | Packaging: systemd unit, install docs, client setup docs (authorized_keys with `restrict`, sudoers, polkit) | A fresh install from the README works |
| M7 (v2) | Restore to client through the tunnel; notifications (webhook/ntfy) | — |

## Test strategy

- **Unit:** config validation, command/bootstrap building (assert that no
  secret is in argv), due-ness logic, index reconcile.
- **Integration:** docker compose with `server` and `client` containers
  (client runs sshd + borg + socat).
  - Full backup.
  - Interrupted backup: kill the ssh link, then resume.
  - Prune + reindex.
  - Append-only: a client-initiated `borg delete` through the tunnel fails.
  - Another local user on the client can't connect to the socket.
  - The passphrase isn't visible in `ps` on either side.
  - Cleanup leaves no sockets or dirs behind.
- **Manual:** a real laptop with `systemd-inhibit`; check
  `systemd-inhibit --list` during a run.

## Open decisions

1. Python vs Go.
2. Borg 1.4 vs 2.x.
3. Do clients ssh in as root, or as a user plus sudo? (Recommended: a
   dedicated user, `authorized_keys` with `restrict,port-forwarding`, and a
   sudoers rule for borg.)
4. Append-only on by default? (Recommended: yes.)
5. Web UI auth: htpasswd basic auth, or rely on a reverse proxy / Tailscale.
