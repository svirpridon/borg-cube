# borg-cube — plan

A small, config-file-driven borg backup system
where **borg runs on the machine being backed up, but the repositories and
all repository credentials stay on the backup server.** The client is reached
over SSH and talks to a repo only through a reverse-forwarded unix socket that
exists for the length of one job. Repos can be local to the server or on a
remote borg host (e.g. rsync.net) that only the server can reach.

Naming: the project, crate, binary, CLI and container image are all
`borg-cube`. The GitHub repo will be renamed from `cube` to `borg-cube`;
build as if that has already happened. The crate name `borg-cube` is free on
crates.io; publishing it is undecided, but nothing should stop it.

## Goals

- One TOML file defines everything: hosts, sources, repos, schedules,
  retention. No configuration through the UI.
- **Built for its container.** Paths (state, repos, keys, config) are fixed
  by the image, not configured; secrets (SSH keys, repo passphrases) arrive
  as podman secrets. The config file only holds what really varies.
- Clients hold **no credentials**: no SSH keys, no repo URL they can reach
  later, nothing on disk. (The repo passphrase is in client memory during a
  run or a mount; that is unavoidable because borg encrypts where it runs.)
- **Several repos per host, local or remote.** A host can back up to a repo
  on the borg-cube server and to an offsite repo (rsync.net) in the same
  session. Each repo gets its own independent `create`. Where repos live is
  a **vault** (`[vault.localhost]`, `[vault."zh1234.rsync.net"]`); a repo
  is one backup host's directory in one vault.
- Each host defines its own borg command prefix, e.g.
  `systemd-inhibit --what=sleep ... borg`, so machines that sleep stay awake
  for the run.
- Sleepy machines: back up "when due and reachable", not "at 02:00 or fail".
- A tiny web UI: status, logs, archive lists, run now, mount. Archive lists
  come from a small SQLite index, never from calling borg live.
- **Every UI action is also a `borg-cube` command**, so everything can be
  done from a shell (`podman exec`) or a script.
- **Mount on the client, from the UI or the CLI:** runs `borg mount` on the
  machine being backed up, through the tunnel, so the user can browse and
  restore with their own file manager. This is the only way to get files
  back; the web UI doesn't download files.
- Shuts down cleanly when the container stops or the server reboots, and
  reports its health to podman.
- Backup and maintenance are split: create (and mount) run on the client;
  archive listing, prune, compact and check run on the server, against local repos
  directly and against remote repos over the server's own SSH.
- Borg 1.4. Borg 2 is left for later (see "Borg").
- Small container image and low idle memory, published to
  `ghcr.io/<owner>/borg-cube` by GitHub Actions.

## Non-goals (for v1)

- Configuring through the UI, multiple users, roles.
- Pull-over-sshfs, agents, or anything that needs a daemon on the client.
- Multiple sources from different hosts in one archive.
- Replicating one repo to another (rsync of a repo dir, `borg2 transfer`
  as sync). Offsite copies are separate repos with their own creates.
- Mounting archives on the borg-cube server; mounts happen on the client.
- Downloading files from the web UI, browsing file trees in it, or indexing
  archive contents. The client mount covers browsing and restore.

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
  tunnel; they browse archives through FUSE mounts on the server, not an
  index.

## Architecture

```
 backup server (container)                            client (sleepy laptop)
 ┌──────────────────────────────────┐                 ┌────────────────────────────────┐
 │ borg-cube daemon (Rust)          │   ssh (server's │                                │
 │  ├ scheduler (due + reachable)   │   key → client) │  sshd                          │
 │  ├ runner ──────────── ControlMaster ─────────────▶│   │                            │
 │  │   └ job socket listener       │                 │   ├ -R /tmp/borg-cube.X/s.sock │
 │  │       ├ borg serve (local     │◀── forwarded ───│   │      ▲                     │
 │  │       │   repo, restricted)   │    unix socket  │   │      │ socat relay         │
 │  │       └ ssh → offsite         │                 │   │      │ (BORG_RSH)          │
 │  │           borg serve ─────────┼──┐              │   ├ <borg_command> create      │
 │  ├ maintenance (prune/compact/   │  │              │   │  e.g. systemd-inhibit ...  │
 │  │   check; local or over ssh)   │  │              │   │       borg create ...      │
 │  ├ archive list → SQLite         │  │              │   └ <mount_command> mount      │
 │  └ web UI + CLI control socket   │  │              │       (on demand: UI or CLI)   │
 │ <vault path>/<host> (local repos)│  │              │                                │
 └──────────────────────────────────┘  │              └────────────────────────────────┘
                                       │  ssh (same server key)
                                       ▼
                           ┌────────────────────────┐
                           │ offsite (rsync.net)    │
                           │ borg14 serve           │
                           │ ~/<host>  (repos)      │
                           └────────────────────────┘
```

### The tunnel, exactly

A **job** is one (host, repo) target: a create, or a mount. A host session
opens one master connection and runs its due creates one after another over
it (see "Several repos per host").

1. **Open a master connection:**
   `ssh -M -S $RUNTIME/ctl-<session> -o ControlPersist=no -o ServerAliveInterval=15 -o ServerAliveCountMax=4 -o ExitOnForwardFailure=yes -o BatchMode=yes user@client`
   The tool owns this ssh config; it does not use `~/.ssh/config`. Host
   keys come from the TOML (see "Host keys"), so the command also carries
   `-o HostKeyAlias=borg-cube.backup.<name> -o UserKnownHostsFile=$RUNTIME/known_hosts
   -o GlobalKnownHostsFile=/dev/null -o StrictHostKeyChecking=yes`.
2. **Preflight over the master:** `uname`, `<borg_command> --version`, check
   that `socat` (the relay) is installed, `mktemp -d
   /tmp/borg-cube.XXXXXX` (mode 0700). Refuse a client borg that isn't
   1.x. **Sweep leftovers** from
   an earlier job that died without teardown: `/tmp/borg-cube.*` dirs owned
   by this user, and a stale FUSE mount at the host's `mount_point`.
3. **Server-side listener (in the daemon, no socat):** a unix socket at
   `$RUNTIME/job-<id>.sock` (mode 0600). On each accept, spawn the right
   server for the repo, restricted to that one repo, and splice the socket
   to its stdin/stdout:
   - local repo: `borg serve --restrict-to-repository <path> [--append-only]`
   - **remote repo:** `ssh -i /run/secrets/borg-cube-ssh-key -o UserKnownHostsFile=$RUNTIME/known_hosts
     -o HostKeyAlias=borg-cube.vault.<name> -o StrictHostKeyChecking=yes -o BatchMode=yes -o ServerAliveInterval=15 user@repohost <borg_path> serve
     --restrict-to-repository <path> [--append-only]`. The daemon builds this
     command, so the client can't change the restriction or drop
     append-only.

   Accept only while the job is running.
4. **Add the forward:**
   `ssh -S ctl -O forward -R <clientdir>/s.sock:$RUNTIME/job-<id>.sock user@client`
   (adding it after `mktemp` gets around the "-R needs the directory to exist
   first" ordering problem).
5. **Run the job:** `ssh -S ctl user@client sh -s` with a bootstrap script
   fed on **stdin**, so nothing secret is on any command line:
   ```sh
   set -eu
   umask 077
   cat > <clientdir>/relay <<'EOF'        # borg calls $BORG_RSH host borg serve …;
   #!/bin/sh                              # the relay ignores those words
   exec socat - UNIX-CONNECT:<clientdir>/s.sock
   EOF
   chmod 700 <clientdir>/relay
   export BORG_PASSPHRASE='...'          # only in this process's env
   export BORG_RSH=<clientdir>/relay
   export BORG_REPO='ssh://borg-cube/<repo path as the serve side sees it>'
   export BORG_RELOCATED_REPO_ACCESS_IS_OK=no BORG_UNKNOWN_UNENCRYPTED_REPO_ACCESS_IS_OK=no …
   echo "borg-cube-pid $$"               # lets the daemon signal borg at shutdown
   exec <borg_command...> create <args> <sources> <excludes> </dev/null
   ```
   borg must never prompt: its stdin would otherwise be the rest of the
   script, so every `BORG_*_IS_OK` is set to `no` and stdin is `/dev/null`.
   The dummy URL must be the same on every run for a given repo, because
   borg remembers each repo's location on the client and treats a change
   as a relocation.
   The relay discards the `host borg serve …` arguments borg appends to
   `BORG_RSH`. The hostname in the URL is a dummy; the path must match what
   the serve side's `--restrict-to-repository` allows (for rsync.net, a path
   relative to the account's home: verify at M3). The `create` arguments
   come from `src/borg.rs` (`--json --log-json`, checkpointing,
   compression). A mount job runs `mount`
   instead (see "Mounting on the client").
6. **Teardown (always, including on cancel):** cancel the forward, `rm -rf`
   the client dir, close the master (after the session's last job), stop the
   listener, kill any `borg serve` or remote `ssh` that is left.

Notes:
- `/proc/<pid>/environ` is readable only by the same user, or by root with
  ptrace rights, so an env var is acceptable; the command line is not (`ps`
  shows it to everyone). M0 confirmed it: inside a podman container even
  root couldn't read the client borg's environment.
- The client learns the repo's *path* on the repo host (it is in
  `BORG_REPO`, because `--restrict-to-repository` must match it), but not
  the host, user or key.
- **If the prefix uses sudo**, sudo strips the environment. Use
  `sudo --preserve-env=BORG_PASSPHRASE,BORG_RSH,BORG_REPO`, and a sudoers rule
  limited to that command. Document this in the example config.
- The socket dir is 0700 and owned by the ssh user, so other local users can't
  reach the repo. Root on the client can, during the run; that's inherent.
- With borg 1, `--append-only` on the serve side means a compromised client
  can add archives but can't delete history. Server-side prune still works
  because it doesn't go through the job's `borg serve`. **Append-only is on
  by default**; a repo can set `append_only = false`.

### Vaults: local and remote repos (rsync.net)

- Repos live in **vaults**. `[vault.localhost]` is the server's own disk
  (`path` = a directory in the container); any other `[vault."<dns name>"]`
  is a machine reached over ssh (`user`, `host` (default: the key), `port`,
  `path`, `borg_path`, `host_key`). Each backup host that lists a vault gets
  its own repo there, in a directory named after the host:
  `<path>/<host>` (on a remote vault, `path` is relative to the login's
  home and defaults to the home itself). No `[vault.localhost]` means no
  local repos. Remote repos are reached only by the
  server, with the same `borg-cube-ssh-key` it uses to log in to clients.
  Clients never see the private key or the remote hostname. (A second key
  was considered and dropped: both would live in the same container and
  process, so splitting them contains nothing.)
- Everything the server does to a local repo it also does to a remote one,
  over SSH: `init`, the tamper check, prune, compact, check and archive
  listing. The backend passes `BORG_RSH` (key + known_hosts) and
  `--remote-path <borg_path>`, and this lives in `src/borg.rs` like all
  other borg arguments.
- There is no separate version check on the repo host (decision 49): a
  wrong `borg_path` fails the job with borg's own error ("Connection
  closed by remote host. Is borg working on the server?").
- rsync.net ships several borg binaries; `borg_path` picks one (e.g.
  `borg14`, verify the name at M3). Check that its `serve` supports
  `--restrict-to-repository` and `--append-only` as expected.
- `check` reads the whole repo over the WAN; remote repos still default to
  weekly, like local ones. A vault can change `check_schedule`. The same
  goes for the monthly `verify_schedule` (decision 54).
- Threat note: the server's SSH key can prune, so whoever owns the
  borg-cube server can destroy the offsite copy. If rsync.net allows it,
  restrict the key's entry there (e.g. `command=`/`restrict`) as far as
  borg's needs permit.

### Several repos per host

- A host lists its vaults: `vaults = ["localhost", "zh1234.rsync.net"]`.
  Each (host, vault) is a repo, with the id `<host>@<vault>`, and a
  **target** with its own `last_success`, so a failed offsite run doesn't
  hide a good local one, and the other way round.
- When any target is due and the host is reachable, the session runs every
  due target **in the listed order** over one master connection, with a new
  listener and forward per target. A failure in one target doesn't skip the
  next.
- The client reads its files once per repo. Borg keeps a separate chunk cache
  per repo id, so the two don't fight.
- Prune and the archive-list update for each repo run **after the client session
  closes**, so a laptop can go back to sleep as soon as its creates are done.
  Compact runs only straight after a passing verify (decision 60).
- Schedule is per host, and a host's `schedules = { <vault> = "<cron>" }`
  overrides it per target (e.g. offsite daily, local hourly; or
  `"manual"`). A session runs only the targets that are due.

### Mounting on the client

- **Mount** is in the UI per (host, repo) and per archive, and in the CLI
  as `borg-cube msg mount <host> [<archive>] [--vault V]`. Either starts a
  long-lived mount job: same master connection,
  listener and forward as a create; the bootstrap runs
  `exec <mount_command...> mount --foreground <version-specific args> <repo or archive> <mount_point>`.
- `mount_point` is per host and absolute (default
  `<home of user>/borg-cube`); the bootstrap creates `<mount_point>/<vault>`
  and removes it if empty after unmount. `mount_command` defaults to
  `borg_command`, so the sleep inhibitor also holds while mounted; a host can
  override it.
- `--foreground` ties the mount's lifetime to the SSH session: if the link
  drops, the daemon stops or the laptop sleeps, borg exits and the FUSE mount
  goes away. Teardown also runs `fusermount -u` (or `fusermount3`), and the
  next preflight sweeps anything left behind. Verify at M7 that borg
  unmounts cleanly when its repo connection dies.
- A mount ends on **Unmount**, on cancel, at daemon shutdown, or after
  `mount_max` (default `4h`; `borg-cube msg extend` or the UI adds time; shown as
  a countdown).
- **Locking:** a mount holds the daemon's per-repo mutex, so scheduled
  creates and maintenance for that repo wait (and show "waiting: mounted").
  Verify whether borg itself holds the repo lock while mounted; either way
  the mutex keeps the daemon from colliding with it.
- **Security:** the passphrase stays in client memory for the whole mount,
  which is longer than a create. Borg 1's `serve` has no read-only mode, so
  the mount's tunnel is append-only like a create's, and the tamper check
  runs after a mount job too.
- **Client requirements** (checked in preflight): `/dev/fuse` usable by the
  login user, borg built with FUSE support (llfuse/pyfuse3), `fusermount` or
  `fusermount3`. In user + sudo mode the mount is owned by root: pass
  `-o allow_other` and document `user_allow_other` in `/etc/fuse.conf`, or
  `-o uid=<user>`.

### Client login modes

Not prescribed: each host picks what fits, and the tool works the same way in
all three cases. Only `user` and `borg_command` differ.

| Mode | `user` | `borg_command` ends with | Backs up |
|---|---|---|---|
| Root | `root` | `borg` | everything |
| User + sudo | `backup` (or anyone) | `sudo --preserve-env=BORG_PASSPHRASE,BORG_RSH,BORG_REPO borg` | everything the sudoers rule allows |
| Plain user | you | `borg` | only files that user can read (e.g. your home on your desktop) |

- **Client sshd must allow remote forwarding:** `AllowTcpForwarding remote`
  (or `yes`) and `AllowStreamLocalForwarding yes` (the default). Found in
  M0: OpenSSH 10 refuses `-R` unix-socket forwards when
  `AllowTcpForwarding no`, even though no TCP port is involved. `remote`
  permits only `-R`. Preflight should turn the bare "request was denied"
  into an error that names this setting.
- In every mode, the server's key in `authorized_keys` should use
  `restrict,port-forwarding` (or at least `no-pty,no-agent-forwarding,no-X11-forwarding`).
  A forced command isn't possible, because the server sends a different
  bootstrap script each run.
- In plain-user mode, unreadable files are normal. Borg reports them as
  warnings (exit code 1). Record the run as "succeeded with warnings", show
  the count, and don't fail it.
- Borg's cache lives in the login user's `~/.cache/borg` (or root's, with sudo
  unless `-H` is set). The docs should say so, because moving between modes
  rebuilds the cache.

### Split-brain operations

| Operation | Runs on | How |
|---|---|---|
| `create` | client | through the tunnel |
| `mount` | client | through the tunnel, on demand (UI or CLI) |
| `init` | server | automatically for repos new to the config (or `msg init`); local, or over the server's SSH for remote repos (repokey mode) |
| list archives | server | `list --json` into SQLite |
| prune | server | after the client session, under the repo lock |
| compact | server | in the verify's job, only if the verify passed (decision 60) |
| check | server | on its own schedule |
| verify (`check --verify-data`) | server | on its own schedule, monthly by default |
| restore to client | client | through the tunnel, `extract`, into a new dir |

"Server" means the server's own borg, against the local path or over SSH to
the remote repo host.

- **One repo per host per location** (recommended default). Several clients
  writing to one repo force borg's chunk cache to resync every run and fight
  over the lock.
- **Per-repo mutex in the daemon:** create, mount, prune, compact, check, verify and
  archive listing of a repo never overlap. Also pass `--lock-wait` to borg as a second
  line of defence.
- **SQLite is a cache; the repo is the truth.** After every create and prune,
  reconcile: list the repo's archives; add rows for new ones, and drop rows
  for archives that are gone. A `borg-cube msg reindex` command rebuilds everything.
- **Tamper check (append-only repos, local and remote).** In borg 1, a
  client's delete in an append-only repo is held back rather than refused,
  and a later server-side prune or compact makes it permanent. So after every
  client job (create, mount, restore), and before borg-cube deletes
  anything itself or rebuilds the index (prune, compact, repair, reindex),
  check the repo. **Freeze it** if:
  - an archive in the index is missing that borg-cube didn't prune itself;
  - a new archive appeared that no borg-cube create reported making (the
    create's `--json` archive id, kept with its run): a create makes one
    archive, a mount or restore none (decision 56);
  - an archive is dated more than an hour in the future: server-side
    prune keeps the newest archives, so forged future-dated ones would make
    it delete the real history (decision 56);
  - the repo's key is not the copy borg-cube kept (decision 57).

  A frozen repo gets no prune, compact, check, verify or reindex; the UI
  shows a red banner with the reason and the job; the daemon logs loudly.
  The step that found it fails, whether or not the freeze could be
  recorded. `borg-cube msg unfreeze <host> <vault>` clears it, after a
  human has looked (the borg docs explain how to roll back the repo's
  transaction log), and accepts the repo's archives and key as they are.

### Borg

Borg 1.4 only. All borg invocation and output parsing is in `src/borg.rs`;
nothing else builds borg arguments or parses borg output.

Borg 2 was supported per repo for a while (M9, with a `migrate` command);
it was taken out again (decision 43) because borg 2 is still in beta and
not for real data, and carrying two backends cost more than it gave.
When borg 2 is final, add it back, probably as the only version rather
than alongside borg 1. The M9 notes below record what borg 2 (b25) needed.

## Configuration

The config file is `/etc/borg-cube/config.toml`. It holds only what varies
between installs. Everything else is either fixed by the container (see
"Container layout") or has a built-in default.

### Example

```toml
# Applied to every host, in addition to the host's own `exclude`.
# (Top-level keys must come before the first [table] in TOML.)
exclude = [
  "/home/*/.cache",
  "/var/cache",
  "/var/tmp",
  "*.tmp",
]

[web]
origin = "https://backup.example.com"       # required: what the browser sees; sets the RP ID

[vault.localhost]                           # the server's disk; leave it out for no local repos
path = "/srv/borg"                          # repos at /srv/borg/<backup name>

[vault."zh1234.rsync.net"]                  # remote, reached only by the server; key = ssh host
user      = "zh1234"
borg_path = "borg14"
host_key  = "ssh-ed25519 AAAAC3Nza…"        # check against rsync.net's published fingerprints
# path: root relative to the home (default: the home) → ~/laptop.lan

[backup."desktop.lan"]                      # plain-user mode: my own files, no root
vaults       = ["localhost"]                # passphrase: secret borg-cube-passphrase-desktop.lan
user         = "me"
host_key     = "ssh-ed25519 AAAAC3Nza…"
borg_command = ["systemd-inhibit", "--what=sleep:idle", "--who=borg-cube", "--why=backup", "borg"]
sources      = ["/home/me"]

[backup."laptop.lan"]                       # user + sudo mode, local + offsite
vaults   = ["localhost", "zh1234.rsync.net"]   # run in this order
user     = "backup"
host_key = "ssh-ed25519 AAAAC3Nza…"
schedule = "0 */2 * * *"                    # every 2 hours instead of hourly
borg_command = [
  "systemd-inhibit",
  "--what=sleep:idle:handle-lid-switch",
  "--who=borg-cube",
  "--why=backup in progress",
  "--mode=block",
  "sudo", "--preserve-env=BORG_PASSPHRASE,BORG_RSH,BORG_REPO",
  "borg",
]
sources     = ["/home", "/etc"]
exclude     = ["/home/*/Downloads"]         # added to the global list
mount_point = "/home/me/borg-cube"          # needs -o allow_other via sudo (see mounting)
```

### Optional keys and their defaults

A `[defaults]` table can override any of the per-backup or per-vault
defaults below for all backups or vaults. A table's own value then replaces
the default (it is not merged), **except `exclude`**: the top-level list
always applies, and a host's list is added to it. Repo settings
(`append_only`, `compression`, `retention`, `check_schedule`,
`verify_schedule`) are set on the vault and apply to every repo in it.

| Where | Key | Default |
|---|---|---|
| top | `keep_runs` | none: runs are kept forever (e.g. `"90d"`: delete finished runs and their logs that long after they end, checked hourly) |
| backup | `schedule` | `"0 * * * *"` (hourly; cron, see "Sleepy machines"); `"manual"` = only `msg run` |
| backup | `probe_every` | `"15m"` |
| backup | `borg_command` | `["borg"]` |
| backup | `mount_command` | same as `borg_command` |
| backup | `mount_point` | `<home of user>/borg-cube` |
| backup | `mount_max` | `"4h"` |
| backup | `exclude`, `pre_hook`, `post_hook` | `[]` (hooks: an argv run on the client before / after the session's creates) |
| backup | `host` | the table's key |
| backup | `port` | `22` |
| backup | `wake_on_lan` | none (`{ mac, broadcast }`) |
| vault | `append_only` | `true` |
| vault | `compression` | `"zstd,6"` |
| vault | `retention` | `{ hourly = 24, daily = 7, weekly = 4, monthly = 12, yearly = 5 }` |
| vault | `check_schedule` | `"0 3 * * 0"` (weekly), local and remote |
| vault | `verify_schedule` | `"0 3 1 * *"` (monthly), local and remote; `check --verify-data` |
| vault (remote) | `host` | the table's key |
| vault (remote) | `port` | `22` |
| vault (remote) | `path` | the login's home |
| vault (remote) | `borg_path` | `"borg"` |

Retention and compression are per vault, so an offsite repo can keep more
or less than the local one. Retention maps straight to `prune --keep-hourly …
--keep-yearly`.

### Validation

Strict (`#[serde(deny_unknown_fields)]`):
- unknown keys are errors;
- sources, `mount_point`, and excludes with a leading `/` are absolute;
- every vault a backup lists exists, once;
- every backup and every remote vault has a `user` and a `host_key` (one
  OpenSSH public key line, or a list of them); a missing key is an error
  that suggests `borg-cube keyscan <hostname>`;
- `[vault.localhost]` has an absolute `path` and no ssh keys;
- cron expressions and durations parse;
- backup and vault names are DNS-like (lowercase letters, digits, `-`,
  `.`; no leading `-`/`.`, no `..`), because they name secrets,
  directories and repo ids;
- a retention keeps something (not all zeros);
- `wake_on_lan.broadcast` is an IP address, optionally with `:port`.

At startup the daemon also checks that every secret it needs exists: one
passphrase per backup host, and the SSH key. For a missing one it prints the
`podman secret create` command that makes it. `borg-cube validate --print` prints the resolved config.

### Secrets

Secrets are podman secrets, mounted as files (podman's default
`type=mount`; docker compose and Kubernetes secrets work the same way):

| Secret | Contents | Needed |
|---|---|---|
| `borg-cube-ssh-key` | private key the server uses for clients and remote repo hosts | always |
| `borg-cube-passphrase-<backup>` | passphrase of the host's repos (all its vaults) | one per backup host |

```sh
podman secret create borg-cube-passphrase-laptop.lan ./laptop.pass
podman run --secret borg-cube-passphrase-laptop.lan --secret borg-cube-ssh-key,mode=0400 …
```

- **Used where they are mounted, never copied.** The SSH key needs
  `mode=0400` (podman mounts secrets 0444 by default, and ssh refuses a
  private key others can read); the daemon refuses to start with a
  readable one and says how to mount it.

- **Files, not env vars.** An env var on the daemon is inherited by every
  process it starts (`ssh`, `borg serve`, hooks) unless each spawn scrubs
  it, and it shows in `/proc/1/environ`. A file is read only when needed and
  handed to borg only in the one process that uses it.
- The daemon reads secrets from `/run/secrets/<name>`. Passphrases are
  read into memory at job time, not copied.
- The public half (`borg-cube ssh-pubkey`, also shown in the UI) goes into
  clients' `authorized_keys` and into rsync.net.
- Secrets are never logged and never in argv; tests assert both.

### Host keys

The server verifies every machine it connects to (clients and remote repo
hosts) against keys in the TOML. There is no trust-on-first-use.

- Each `[backup.…]` and each remote `[vault.…]` has
  `host_key`: an OpenSSH public key line (`ssh-ed25519 AAAA…`), or a list of
  them if the machine has several key types or a key is being rotated.
- At startup, the daemon writes `$RUNTIME/known_hosts` with
  one entry per name, under an alias: `borg-cube.backup.<name>` or
  `borg-cube.vault.<name>`. ssh is run with `HostKeyAlias` set to that alias,
  so a changed DNS name, IP or port doesn't matter, and one machine's key
  can't vouch for another.
- A mismatch fails the job with "host key changed for <name>" and the
  target shows red. Nothing is learned or updated automatically.
- `borg-cube keyscan <hostname> [--port N]` runs `ssh-keyscan` and prints
  the `host_key = …` line with its fingerprints, to check against the
  machine (`ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub`) or against
  rsync.net's published fingerprints before pasting.

## Sleepy machines

- Schedules are **cron expressions** (5 fields, in the container's `TZ`,
  default UTC). A cron time is the time a backup *becomes due*, not a time it
  must run at: a target is **due** when its most recent fire time is later
  than its `last_success`. So a laptop asleep at 02:00 is due from 02:00
  until a backup succeeds, and several missed fire times give one backup,
  not a burst of them. A host is due when any of its targets is.
- Cron fields limit when a target *becomes* due, not when it may run:
  with `"0 9-18 * * 1-5"`, a laptop that sleeps from 17:30 is still due at
  18:00 and backs up when it wakes at 22:00. A separate "only run between"
  window is not in v1; add it if that turns out to matter.
- `check_schedule` works the same way for each repo's `borg check`, and
  `verify_schedule` for `borg check --verify-data`. When both are due only
  the verify runs; it also records a check.
- While due: every `probe_every`, optionally send WoL and wait, then
  `ssh -o ConnectTimeout=5 ... true`. On success, run the due targets. On
  failure, stay due.
- `systemd-inhibit --mode=block` stops logind-initiated sleep (idle, lid,
  suspend key). It does not stop a forced suspend or a battery-critical
  shutdown. Those just drop the connection: `ServerAliveInterval` notices it,
  the job is marked interrupted, and the next run resumes from borg's
  checkpoint.
- To verify on target distros: that the backup user may take a `sleep` block
  inhibitor over a non-graphical ssh session (polkit action
  `org.freedesktop.login1.inhibit-block-sleep`). If not, ship a polkit rule in
  the docs, or put `sudo` before `systemd-inhibit`.
- Possible later addition: a notification when a target is overdue (see
  "Notifications").

## Notifications

Not built. The web UI and `msg status` show each target's last success
and last error; `msg event-stream` is there for anyone who wants to hook
alerts on. A built-in `[notify]` (ntfy / webhook for failures, recoveries,
frozen repos and overdue targets) is left out of v1. If it's added, it
should send through `curl -K -` so no URL or token ends up on a command
line.

## Monitoring

For an outside monitor such as Uptime Kuma (HTTP monitor, "up" on 2xx).
No login and no token (decided 2026-12-04): each URL answers 200 or 503
with one word, never error text, paths, archive names or logs. Anyone who
can reach the port learns whether a named host or vault is healthy, and can
probe host names by guessing (unknown → 404).

| URL | 200 when | 503 body |
|---|---|---|
| `/health` | the daemon is healthy (as `msg health`) | `unhealthy` |
| `/health/backups` | every target is ok | the worst below |
| `/health/backups/<host>` | the host's targets are ok | the worst below |
| `/health/backups/<host>/<vault>` | that target is ok | the worst below |

From worst: `failed` (the last attempt failed), `frozen`, `check-failed`
(the last `borg check` failed, or the last verify did: a later plain check
passing doesn't clear a failed verify), `late` (the schedule fired twice since the
last success, or never backed up); else `ok`. A running backup doesn't
change the answer until it ends. `<host>` is the `[backup.X]` key.

## SQLite

```sql
archives(repo, borg_id, name, start, end, hostname, nfiles,
         original_size, compressed_size, deduplicated_size,
         PRIMARY KEY(repo, borg_id))
runs(id PRIMARY KEY, host, repo, kind, started, ended, status, exit_code, error, stats_json)
     -- kind: create | mount | restore | init | prune | compact | check | verify | repair | reindex | unfreeze | break-lock
     -- logs are files: /var/lib/borg-cube/logs/<id>.log
target_state(host, repo, last_attempt, last_success, last_error,
             PRIMARY KEY(host, repo))
repo_state(repo PRIMARY KEY, first_seen, frozen_at, frozen_reason, last_check, last_check_ok,
           last_verify, last_verify_ok)
passkeys(credential_id PRIMARY KEY, name, passkey, sign_count, created)
web_sessions(id_hash PRIMARY KEY, created, last_seen)
```

- One row per archive; no file-level index. Browsing files is what the
  client mount is for.
- Archives are keyed by `(repo, borg_id)`, not name (borg 2's names are a
  series, so this stays right when borg 2 comes back).
- Mounts are kept in memory only: a mount doesn't survive the daemon.
- Stats for a new archive come from `create --json`; `reindex` fills them
  with `info --json` for archives it didn't create.
- Old runs: `keep_runs` deletes them automatically, `msg delete-runs` and
  the web UI's Delete by hand; both remove the row and the log file. Never
  deleted: unfinished runs, and for each (host, repo, kind) the newest run
  and the newest successful one, so every target keeps its latest result.
  `target_state` (last success, for scheduling) doesn't depend on runs.
- WAL mode. The database is small (thousands of rows), so no size options
  are needed.
- Schema changes are numbered migrations (`PRAGMA user_version`). Nothing
  is released yet, so the schema is one migration; add new ones after a
  release.

## Web UI (tiny)

Server-rendered HTML (minijinja templates embedded in the binary) and one
small vanilla JS file for the passkey ceremonies and live updates; no SPA,
no htmx, no JS build step. Every button is a plain HTML form POST.

- **Dashboard:** a one-line summary (how many targets are healthy, newest
  and oldest last success), then hosts, each with its targets (local /
  offsite): a health dot (ok; late = the schedule fired twice since the
  last success, or never backed up; failed = the last attempt failed), last
  success, next due, archive count, last/next check, current run and live
  updates (server-sent events), plus "run now". The target rows carry the
  repo details, so there is no separate repo table. Active mounts with
  their countdown. `msg status` prints LATE for a late target.
- **Runs:** history and full logs; "Delete" on runs that may be deleted.
- **Archives:** repo → archive list (time, size, file count), from SQLite.
- **Mount:** "Mount on <host>" per (host, repo) and per archive; "Unmount"
  and "Extend" on an active mount. Shows the client path to open.
- **Read-only apart from "run now", "cancel", "mount", "unmount", "extend"
  and deleting a run.** It never edits config. Unfreeze is CLI-only
  (decision 61): the frozen banner shows the command.
- Each of these is a call to the same daemon API the CLI uses (see "CLI");
  the web layer adds auth and HTML, nothing else.

### Auth: passkeys only, no passwords

The UI can mount any archive on a client and shows run logs (file names),
so every page except the login and setup pages and the monitoring URLs
(see "Monitoring") requires a session. A reverse proxy is assumed for TLS, **not**
for auth.

- **Passkeys are in SQLite** (`passkeys`): a name, `webauthn-rs`'s
  serialized `Passkey` (credential ID and public key) and the sign
  counter. Registering one stores it at once; no config edit. Synced
  passkeys always report a counter of 0, and that is accepted.
- **Setup mode** (no passkey registered):
  - At startup, generate a 256-bit random setup token and log it to the
    console as a full URL: `SETUP: open https://backup.example.com/setup#<token>`.
    Putting the token after `#` keeps it out of proxy access logs; the page
    script posts it.
  - The token only allows registering a passkey. It is not a login. It's
    valid until a passkey is registered, at most 60 minutes, and a restart
    issues a new one (`msg setup-url` also issues a fresh one if it
    expired).
  - Registering the first passkey ends setup mode; then log in with it.
    While at least one passkey is registered, `/setup` doesn't exist.
- **Adding more passkeys later:** a logged-in session can register another
  (a backup key, another device).
- **Recovery:** `borg-cube msg reset-passkeys` deletes every passkey and
  every web session and starts setup mode with a fresh token (printed,
  and logged). Whoever can run it can `podman exec` into the container,
  so it needs no other check. There is no removing a single passkey: reset
  and register the ones to keep.
- **Origin:** `web.origin` is required and explicit (it sets the RP
  ID). Don't derive it from `Host` / `X-Forwarded-*` headers. WebAuthn needs
  HTTPS or `localhost`; for plain-HTTP access on a LAN, document the
  `ssh -L 8484:localhost:8484` route.
- **Sessions:** a random session ID in a cookie (`HttpOnly; Secure;
  SameSite=Strict`), stored server-side in SQLite, with idle and absolute
  expiry. State-changing actions are POST-only, and the server checks that
  `Origin` equals the configured origin.
- **Library:** `webauthn-rs` (0.6 is pure Rust, on RustCrypto, so the
  static musl build needs no OpenSSL). It does the ceremonies and every
  check (challenge, origin, RP ID, user verification, signatures; ES256
  and RS256). borg-cube's `src/web/webauthn.rs` is glue: the ceremony
  state lives in memory, single use, for 5 minutes, and the sign counter
  is checked against its own column (`webauthn-rs` would compare it with
  the stored passkey's copy, which isn't updated).

## CLI

Modelled on niri (`niri msg`, `niri validate`) and noctalia (`noctalia msg
<command>`): a few top-level commands that work on their own, and
**everything that talks to the running daemon under `borg-cube msg`**.
Inside the container: `podman exec borg-cube borg-cube msg status`.

### Top-level commands (no daemon needed)

| Command | Does |
|---|---|
| `borg-cube daemon` | the container's main process |
| `borg-cube validate [--print]` | parse and validate the config, print errors; `--print` shows the resolved config |
| `borg-cube keyscan <hostname> [--port N]` | print a `host_key = …` line with fingerprints |
| `borg-cube ssh-pubkey` | the public key to install on clients and rsync.net |
| `borg-cube msg …` | talk to the running daemon (below) |

### `borg-cube msg <command>`

Flat, kebab-case commands, as in noctalia; `borg-cube msg --help` lists
them all.

| Command | Does |
|---|---|
| `status` | hosts, targets, last success, next due, running jobs, mounts, frozen repos |
| `runs [--host H] [--repo <host>@<vault>] [-n N]` | run history |
| `log <run> [-f]` | a run's log; `-f` follows a running one |
| `archives <host> [<vault>]` | the repo's archives, from SQLite |
| `mounts` | active mounts and time left |
| `run <host> [<vault>]` | start a session now, for all of the host's vaults or one |
| `cancel <run>` | cancel a running job, with full teardown |
| `delete-runs <run>…` | delete finished runs and their logs; all or none, refused for the newest (and newest successful) run of a kind per target |
| `mount <host> [<archive>] [--vault V] [--for 2h]` | mount on the client (vault: the host's first, unless `--vault`); returns once mounted and prints the client path |
| `unmount <host> [--vault V]` | end a mount |
| `restore <host> <archive> [<path>…] [--vault V] [--to DIR]` | extract onto the client into a new or empty dir (default `<home>/borg-cube-restore/<vault>-<time>`) |
| `extend <host> [--vault V] [--for 1h]` | add time to a mount |
| `init <host> [<vault>]` | create the repo, or adopt it if it's there; unlike the automatic init, creates a local repo even in an empty local vault |
| `prune`, `compact`, `check`, `verify` `<host> [<vault>]` | maintenance now (`verify` = `check --verify-data`, then a compact if it passed; `compact` = the same) |
| `repair <host> [<vault>] --yes [--verify-data]` | `borg check --repair`, then reindex and check (decision 55); not in the UI |
| `reindex [<host>] [<vault>]` | rebuild archive rows from the repos (all, a host's, or one) |
| `unfreeze <host> [<vault>]` | clear a tamper freeze, after a human has looked |
| `break-lock <host> [<vault>]` | `borg break-lock`; refused while borg-cube itself holds the repo |
| `key-export <host> [<vault>]` | print borg-cube's copy of the repo's key, to keep off the server with the passphrase (decision 57); not in the UI |
| `setup-url` | reprint the passkey setup URL (setup mode only) |
| `reset-passkeys` | forget every web passkey and session; back to setup mode, prints the new setup URL |
| `health` | liveness probe; exit 0 or 1 (the container `HEALTHCHECK`) |
| `version` | the daemon's version and build (git commit) |
| `event-stream` | stream events until interrupted (see below) |

Global flag: `--json` prints the daemon's reply as JSON, for scripts and
the integration tests. No compatibility promise beyond that (see
"Protocol").

Exit codes: 0 ok, 1 the request failed, 2 usage error, 3 daemon not
running.

### Protocol

- Unix socket at `/run/borg-cube/control.sock`, mode `0600`. When the socket is missing,
  the CLI says so plainly ("borg-cube daemon is not running at …") and
  exits 3.
- One line of JSON in, one line of JSON out, wrapped as `{"Ok": …}` or
  `{"Err": "…"}`. Requests are an enum, e.g. `{"Mount":{"host":"laptop",
  "repo":"laptop","archive":null,"for":"2h"}}`.
- **`event-stream`** keeps the connection open. It sends the full current
  state first, then events as they happen (run started, log line, run
  finished, mount started or ended, repo frozen or unfrozen, shutting
  down). A client never needs to poll. `log -f` and the web UI's
  server-sent events are both built on it.
- The request, reply and event types live in one module (`src/ipc.rs`).
  **No compatibility rules:** the CLI only runs in the daemon's own
  container (`podman exec`), so it is the same binary. Fields and
  variants change freely; scripts that read `--json` follow the release
  notes.
- No auth on the socket: whoever can `podman exec` into the container
  already controls it.
- **Everything goes through the daemon.** There is no "do it directly"
  mode: the daemon owns the per-repo mutexes, the SSH sessions and the
  mounts, and a second process doing borg work would bypass them.
- The only UI action with no `msg` equivalent is registering a passkey,
  which needs a browser.

### Config changes

The daemon reads the config once, at startup. To change it: edit the
file, check it with `borg-cube validate`, and restart the container (as
Authelia does). There is no reload, no SIGHUP handling and no file
watching (decision 44).
- A config that fails to parse or validate stops the daemon from
  starting, with the errors in its log; `validate` shows them first.
- A restart is a graceful shutdown (see "Shutdown, restart and health"):
  running jobs are interrupted and resume on their next run.
- Bind-mount the `/etc/borg-cube` directory, not the single file: editors
  save by writing a new file and renaming it, and a single-file bind mount
  can keep showing the old one.

## Tech choices (decided)

- **Rust, stable toolchain, one crate and binary, both `borg-cube`**, with
  the subcommands listed under "CLI".
- **Crates:**
  - async and processes: `tokio`
  - JSON (IPC protocol, borg's `--json` / `--log-json`): `serde_json`
  - log output: `tracing-subscriber` (fmt only, no env-filter)
  - web: `axum` (with `futures-util`, already in its tree, for the SSE
    stream)
  - templates: `minijinja` (templates embedded with `include_str!`)
  - SQLite: `rusqlite` with `bundled`
  - config: `serde` + `toml`
  - CLI: `clap`
  - logging: `tracing`
  - durations: `humantime` (`probe_every`, `mount_max`)
  - cron: `croner` (parses `schedule` / `check_schedule` and gives the
    previous and next fire time; brings in `chrono`, whose `Local` follows
    the container's `TZ`)
  - signals to process groups: `libc` (kill(2); already in the tree via
    tokio)
  - passkeys: `webauthn-rs` (pure Rust; see "Auth"); `sha2` for session
    hashes
  - small helpers come from crates already in the tree rather than our
    own code: `shlex` (shell quoting), `base64`, `getrandom`, `subtle`
    (constant-time compare), `form_urlencoded`, and `url` via
    `webauthn-rs`

  Keep this list short; justify any addition. In use after M5: tokio,
  serde, serde_json, toml (1.x), clap, tracing, tracing-subscriber,
  humantime, croner (5.x), chrono (croner's time type, already in the
  tree; `Local` follows `TZ`), rusqlite (`bundled`, `fallible_uint`),
  libc (kill(2) with SIGTERM to a server-side borg's process group;
  already in the tree via tokio).
- **Build:** static musl binary (`x86_64-unknown-linux-musl` and
  `aarch64-unknown-linux-musl`), built in `rust:alpine`: the bundled SQLite
  needs a musl C compiler, which Alpine's gcc is. The integration tests
  build the same way, so no cross toolchain is needed on the host.
- **Config:** TOML (see above).

## Container

A multi-stage `Dockerfile`:

1. **`rust:alpine` build stage:** `cargo build --release` for musl, giving a
   static binary.
2. **Final `alpine:3.xx` (pinned):**
   - packages: `borgbackup` (1.4.x, from apk), `openssh-client` (ssh,
     ssh-keyscan), `tzdata`, `tini`
   - copy in `/usr/local/bin/borg-cube`
   - `ENTRYPOINT ["/sbin/tini", "--", "borg-cube"]`, `CMD ["daemon"]`,
     `STOPSIGNAL SIGTERM`, and the `HEALTHCHECK` below.
   - no socat and no FUSE needed on the server (mounts happen on clients).

The image was 155 MB with borg 2 in it (M8); without it, it should be
much smaller (re-measure at the next image build).

### Container layout (fixed; not in the config)

| Path / port | What | Provided by |
|---|---|---|
| `/etc/borg-cube/` | `config.toml` | directory bind mount, read-only (a directory: editors save by rename) |
| `/run/secrets/borg-cube-*` | SSH keys, passphrases (see "Secrets") | podman secrets |
| `/var/lib/borg-cube` | SQLite, run logs, copies of the repos' keys (`keys/<repo>.key`) | volume |
| `/run/borg-cube` | runtime: control socket, job and ControlMaster sockets, copied key, generated known_hosts | tmpfs |
| `/srv/borg` (suggested) | local repos, if `[vault.localhost] path` points here | volume |
| `8484/tcp` | web UI (plain HTTP, behind a TLS reverse proxy) | `-p` |
| `TZ` env | timezone for cron schedules | `-e TZ=…`, default UTC |
| hostname `borg-cube` | fixed, so borg can recognise its own stale locks after a crash | `--hostname borg-cube` |

These are constants in `src/paths.rs`. One env var, `BORG_CUBE_ROOT`,
re-roots all of them for tests and local development; it is not a user
setting.

### Shutdown, restart and health

**PID 1.** `tini` runs as PID 1 and starts `borg-cube daemon`. It forwards
signals and reaps orphans: `borg serve`, `ssh` and borg's own children can
outlive their parent, and a Rust daemon as PID 1 would leave them as
zombies. This works the same with or without `podman run --init`.

**SIGTERM or SIGINT** (`podman stop`, or the host rebooting and systemd
stopping the container) starts a graceful shutdown:
1. Stop the scheduler and refuse new jobs; the CLI and UI get "shutting
   down".
2. Running creates: send SIGINT to the client's borg (its pid is the one the
   bootstrap printed before `exec`), so it can save a checkpoint (verify the
   1.4 behaviour at M1). Wait up to 20 s.
3. Mounts: `fusermount -u` on the client, then let `borg mount` exit.
4. Server-side prune, compact and check: SIGTERM. Borg's repo transactions
   roll back an unfinished commit. Don't start new ones.
5. Run every job's normal teardown: forward, client dir, master, listener,
   `borg serve`, remote `ssh`. Record the runs as "interrupted: shutdown".
6. Close the control socket and web server, checkpoint the SQLite WAL, and
   exit 0.

The whole sequence is capped at 45 s; after that, exit anyway. podman's
default stop timeout of 10 s is too short, so the examples set it to 60 s:
`--stop-timeout 60` with `podman run`, `stop_grace_period: 60s` in compose,
and in a Quadlet `.container` unit `PodmanArgs=--stop-timeout=60` plus
`TimeoutStopSec=70` in `[Service]`. The examples also set a restart policy
(`Restart=always` / `--restart unless-stopped`).

**SIGHUP** is not handled: a changed config takes a restart.

**After a hard kill** (SIGKILL, power loss), on the next start:
- runs still marked running become "interrupted";
- the runtime tmpfs is empty, so there are no stale sockets;
- client leftovers are swept by the next preflight on each client;
- stale borg locks in local repos: the fixed hostname lets borg recognise
  its own lock and check whether its pid is alive (verify at M2 that pid
  reuse after a container restart can't make a stale lock look live);
- a lock borg can't clear (e.g. on rsync.net) makes `--lock-wait` time out:
  the run fails with "repo locked", `status` and the UI show it, and
  `borg-cube msg break-lock <host> <vault>` clears it after a human checks.

**Healthcheck.**
`HEALTHCHECK --interval=60s --timeout=10s --start-period=60s --retries=3 CMD ["borg-cube", "msg", "health"]`
- `msg health` asks the daemon over the control socket (no curl in the
  image, and it works in setup mode). Healthy means the daemon answers,
  the scheduler isn't more than 2 minutes late for the wake-up it
  planned, and SQLite accepts a write. (A web listener that can't bind stops the daemon at startup.)
- It checks liveness only. An unreachable host, a failed backup or a frozen
  repo don't make the container unhealthy, because restarting it wouldn't
  fix them; they show in `status` and the UI.
- `podman build` in OCI format drops `HEALTHCHECK`. CI builds with buildx;
  check at M8 that `podman inspect` of the published image shows it. The
  Quadlet example also sets `HealthCmd=borg-cube msg health` and
  `HealthOnFailure=kill`, so it doesn't depend on the image format.

## CI and publishing (GitHub Actions)

- **`.github/workflows/ci.yml`**, on pull requests and pushes to `main` and
  `v*` tags: `cargo fmt --check`, `cargo clippy --all-targets -- -D
  warnings`, `cargo test`; the compose integration suite once it exists; and
  an image build without pushing. On pushes, a final `publish` job calls
  `image.yml` once every other job has passed.
- **`.github/workflows/image.yml`**, a reusable workflow called by `ci.yml`
  on pushes to `main` and `v*` tags:
  - Build `linux/amd64` and `linux/arm64` on **native runners**
    (`ubuntu-24.04`, `ubuntu-24.04-arm`), push each by digest, then merge
    them into one manifest list. This avoids QEMU, which would make the Rust
    and borg 2 source builds very slow.
  - Image: `ghcr.io/<owner>/borg-cube`. The name is written out, not taken
    from `github.repository`, so it is the same before and after the repo
    rename.
  - Auth: the workflow's `GITHUB_TOKEN` with `permissions: packages: write`
    (plus `id-token: write` and `attestations: write` for provenance). No
    other secrets.
  - Tags (via `docker/metadata-action`): `v1.2.3` → `1.2.3`, `1.2`, `latest`;
    `main` → `edge` and `sha-<short>`. Pull requests never push.
  - OCI labels: `org.opencontainers.image.source` (links the package to the
    repo), version, revision. Build provenance attestation.
  - Build cache: `cache-to/cache-from type=gha`, per arch.
- Third-party actions pinned by commit SHA; Dependabot for `github-actions`,
  `cargo` and the Dockerfile's base images.
- One-time manual step (document it): a new GHCR package starts private; set
  it to public in the package settings after the first push if wanted.
- crates.io: not published for now. `Cargo.toml` uses `name = "borg-cube"`
  and complete metadata, so publishing later is just `cargo publish`.

## Code layout

```
Cargo.toml           name = "borg-cube"
src/
  main.rs            CLI (clap) → subcommands
  config.rs          TOML model, defaults inheritance, validation
  borg.rs            borg 1.4: every argument list (serve, on the repo host too),
                     URL, env and parser
  ssh.rs             ControlMaster session: open, exec, forward, close;
                     known_hosts generated from the TOML host keys
  tunnel.rs          per-job unix listener: runs `borg::serve_argv` per
                     connection and splices it to the socket
  bootstrap.rs       client-side `sh -s` script builder (secret-safe)
  client.rs          what every client job shares: connect, preflight,
                     listener, forward, bootstrap, wait, teardown, tamper check
  runner.rs          one host session: its due creates
  mount.rs           client mount jobs: start, extend, unmount, timeout
  job.rs             what every job shares: stop (cancel/shutdown), result
  restore.rs         restore to the client: `extract` through the tunnel
  maint.rs           prune / compact / check / verify / repair, local or remote
  locks.rs           per-repo async mutex
  index.rs           archive list → SQLite, reconcile
  db.rs              schema, migrations, queries
  sched.rs           cron due-ness / probe / WoL
  paths.rs           fixed container paths (re-rooted by BORG_CUBE_ROOT in tests)
  secrets.rs         reads /run/secrets (used where mounted, never copied)
  ipc.rs             request / reply / event types: the only CLI–web–daemon
                     contract; `Request` is also the `msg` command line (clap)
  control.rs         control socket server, event-stream fan-out
  daemon.rs          startup recovery, signals, graceful shutdown, health
  web/mod.rs         axum routes, auth guard, actions, SSE
  web/pages.rs       pages (templates in web/templates, JS + CSS in web/static)
  web/webauthn.rs    glue around webauthn-rs (passkeys and counters in SQLite)
tests/integration/   podman scripts (lib.sh, m1/m2/m6/m7/m8/m10.sh): server, client, offsite
.github/workflows/   ci.yml, image.yml
.github/dependabot.yml
```

## Milestones

M0 is done (2026-11-29): a throwaway bash experiment with server, client
and offsite podman containers passed every M0 check. It isn't kept;
`tests/integration/m1.sh` checks the same things against the real daemon.
Findings are folded into "The tunnel, exactly" and "Client login modes".

M1 is done (2026-11-29): `tests/integration/m1.sh` runs the real daemon
under tini in a server container and checks a local + offsite backup,
excludes, a wrong host key, `msg cancel` and SIGTERM mid-run (both clean
up on both machines), and no passphrase in any command line. Notes from
building it:
- Run history and `last_success` are in memory until M4 adds SQLite; run
  logs are files under `/var/lib/borg-cube/logs/`.
- `msg cancel <run>` cancels the run's whole host session (the remaining
  targets are marked cancelled too).
- ssh exits 255 when the connection drops; such a run is "interrupted",
  not "failed".
- The preflight sweep only removes `/tmp/borg-cube.*` dirs older than 24 h,
  because two host entries can log in as the same user and run at once.
- `pre_hook` / `post_hook` are parsed and validated but not run yet; a run
  logs a warning if they are set (do this in M5).
- `borg_version = 2` passes validation, but a job for it fails with
  "not supported yet (M9)".

M2–M5 are done (2026-11-30): `tests/integration/m2.sh` checks init (local
and remote), the scheduler backing up a never-backed-up host without
`msg run`, pre/post hooks, prune to the retention after each session, the
index matching both repos after create, prune, unfreeze and reindex, an
evil client deleting archives through its tunnel (both repos freeze;
prune, compact and check are refused; the archive stays in the index),
unfreeze, a check waiting for a create of the same repo, break-lock,
remote check and reindex, a stopped offsite not affecting the local
target, the health check failing when the scheduler stalls, and SIGKILL
mid-create followed by a restart (run marked interrupted, history kept,
stale lock cleared, next backup works). Notes from building them:
- **The tamper check runs right after each create**, while the session
  still holds the repo, so a vanished archive is blamed on the right
  client job and no other job can slip in between. It is a server-side
  `borg list`, so it costs the client only the few seconds it takes.
  Prune and compact still run after the session, and each starts with
  another tamper check.
- After a create that was cancelled or interrupted the tamper check is
  skipped (the job is stopping); the next job on that repo runs it.
- **Stale locks after a hard kill:** at startup the daemon runs
  `borg break-lock` on every local repo that has a lock, because nothing of
  borg-cube's can be using one then. That makes the pid-reuse question
  moot for local repos. Remote repos keep `--lock-wait` + `msg
  break-lock`.
- Checkpoint archives (`.checkpoint`, `.checkpoint.N`) never enter the
  index; borg removes them itself.
- A repo job's run has an empty `host` unless it is the prune that follows
  one host's session. Run kinds: create, mount, init, prune (includes
  compact and an index update), compact, check, reindex, unfreeze,
  break-lock.
- `unfreeze` accepts the repo as it is: the index drops what vanished. If
  the archives were restored by rolling back borg's transaction log
  first, they are simply still there.
- `reindex` is refused while the repo is frozen, because it would erase
  the evidence.
- The server's borg keeps its cache and security dir in
  `/var/lib/borg-cube/borg` (`BORG_BASE_DIR`), so they survive restarts.
- Hooks: `pre_hook` runs over the master before the session's creates; if
  it fails, no target runs (each is marked failed). `post_hook` runs after
  them; its failure is only logged.
- A failed target is retried after `probe_every`, not at once.
- The scheduler has no fixed tick: it sleeps until the next cron fire or
  due probe (at most an hour), and a config reload or the end of a probe
  or session wakes it early.
- `schedule = "manual"` means never due; the host is backed up only by
  `msg run`. The integration tests use it to keep the scheduler out of
  their way.
- Live reload (planned for M6) came early, since it was a few lines: the
  daemon checked the file's mtime every 2 s. (Removed later: decision 44.)
- The scheduler-stall half of the health check is a unit test; the daemon
  has no test-only signal hooks.
- Status shows per target: due, next fire, last attempt and error; per
  host: unreachable and next probe; per repo: location, archive count,
  frozen, busy (what holds the lock), last check.

M7 is done (2026-11-30): `tests/integration/m7.sh` backs up and mounts in
all three login modes (plain user, root, user + sudo), reads files at the
client path, and checks that unmount, `mount_max`, a dropped link (the
server's ssh killed) and daemon shutdown each leave no mount, dir, borg,
relay or socket behind, and that a create waits while the repo is
mounted. Notes from building it:
- Each mount has its own master connection (`ctl-<run>`),
  so a mount doesn't block backups of the host's other repos.
- `msg mount` returns once `/proc/mounts` on the client shows the mount
  (or after 90 s, still "mounting" if it waits for the repo).
- Unmount, expiry, cancel and shutdown all send SIGINT to borg's process
  group; `borg mount --foreground` unmounts and exits on it. If it is
  still mounted after that, `fusermount -u -z`.
- **A dropped link doesn't end `borg mount` by itself** (it has no
  terminal, so no SIGHUP): the daemon reconnects with a fresh master, stops
  borg by its mount point, unmounts and removes the dirs. If the client is
  unreachable then, the next mount's sweep removes a stale mount.
- **borg 1.4's `mount` holds no borg repo lock** (checked in the test), so
  the daemon's per-repo mutex is what keeps creates and maintenance out.
- Through sudo the mount belongs to root and gets `-o allow_other`, but
  borg mounts with `default_permissions`, so the login user still only
  reads what file permissions allow; root on the client reads everything.
  `user_allow_other` in `/etc/fuse.conf` is not needed in any mode.
- The mount point's parent (`<home>/borg-cube`) is made 0700, so other
  local users can't reach the mount.
- The tamper check runs after a mount, as after a create.
- `msg extend` adds time to the current expiry (`--for`, default
  `mount_max`).

M6 is done (2026-11-30): `src/web/tests.rs` drives the real router with a
software authenticator (setup → register → reload → login → use →
logout; wrong Origin, forged cookie, replayed assertion, expired and
used-up setup tokens, open redirects), and `tests/integration/m6.sh`
does it over HTTP against the daemon under podman, with a Python software
passkey: token in the log, `msg setup-url`, register, paste the snippet
(live reload ended setup mode; since decision 45 registering ends it),
log in, "Back up now" starts a run through
the daemon, SSE carries it, a broken config is rejected and reported.
Notes from building it:
- Sessions: idle expiry 24 h, absolute 7 days; the cookie is
  `HttpOnly; SameSite=Strict` (+ `Secure` for an https origin), and only
  its SHA-256 is stored.
- Every response carries a strict CSP (`script-src 'self'`, no inline
  script), `X-Frame-Options: DENY`, `no-store`.
- `msg setup-url` issues a fresh token if the old one expired (only in
  setup mode; whoever can run it controls the container anyway).
- The web UI listens on `0.0.0.0:8484`.
- Live pages re-render `<main>` on any daemon event (debounced); a run
  page appends its log lines from the SSE stream.

M9 was done (2026-11-30) and then **removed the same day** (decision 43);
the notes stay for when borg 2 comes back, and the code is in git history.
`tests/integration/m9.sh` ran borg 2.0.0b25 on
server, client and offsite: init (local and remote), backups to both in
one session, prune to the retention, the index matching both repos,
check, reindex, mounting one archive on the client by id, a compromised
borg 2 client whose delete the server refuses, and `msg migrate` from a
borg 1 repo (again: a no-op). What borg 2 (b25) turned out to need:
- **serve:** `borg2 serve --rest --backend FILE:<path>
  --restrict-to-repository <path> --permissions no-delete` (HTTP over
  stdio). **`no-delete` is append-only enforced by the server:** a
  client's `delete`/`prune` through the tunnel fails (exit 2) and nothing
  vanishes, so nothing freezes. The tamper check still runs.
- `repo-create --encryption chacha20-poly1305`; archive names are a series
  (borg-cube uses the host name), archives are told apart by id: prune
  takes the series name, mount takes `--match-archives aid:<id>`, and
  `msg mount` accepts an archive name, id or unique id prefix.
- URLs: `ssh://host/rel/path` is relative to the login's home,
  `ssh://host//abs/path` is absolute. A custom `BORG_RSH` is used
  verbatim, so it carries `-p <port>` itself (borg 1 adds it).
- `--version` prints the name it was run as (`borg2 2.0.0b25`); exit codes
  are "modern": 100–127 are warnings, 13 is "repo does not exist".
- `info --json` stats have no compressed size (shown as 0).
- Prune with only `hourly` set keeps the oldest archive under a
  `yearly[oldest]` rule; set the retention you mean.
- Client mounts need llfuse, pyfuse3 or mfusepy in borg 2's environment.
- **migrate:** the borg 2 repo names its source with `migrate_from`
  (decision 38), and is created with `repo-create --other-repo <old>
  --from-borg1`, then
  `transfer --other-repo <old> --from-borg1 --recompress never
  --chunker-params buzhash,19,23,21,4095`. borg 1's `repokey-blake2` hashes
  chunk ids with BLAKE2, which borg 2 doesn't offer, so the data is
  re-chunked; archive ids change. Transfer copies only what's missing, so
  it can run again. Migrated archives keep their borg 1 names, so each is
  its own series and the per-host prune leaves them alone: remove them
  by hand when they're no longer wanted. At most one of the two repos may
  be remote (borg 2 gets one `BORG_RSH`).
- A host's repos must all use one borg version (one `borg_command`).

M8 is done (2026-11-30), apart from the first publish, which needs a `v*`
tag pushed: `tests/integration/m8.sh` builds the release image from the
`Dockerfile` and runs it as the README says (podman secrets, config dir,
tmpfs runtime dir): podman reports it healthy, a backup works, `podman
stop` during a create and during a mount leaves both ends clean, and a
restart keeps the history. Notes:
- Image size: 155 MB (amd64; estimated 110–130): alpine 3.24, borg 1.4.5,
  borg 2.0.0b25 in a venv on the system Python 3.14 (which needs
  `python3-extra` for `compression.zstd`). `--build-arg WITH_BORG2=0`
  leaves borg 2 out.
- `podman build --format docker` keeps the `HEALTHCHECK` (OCI format
  drops it); `image.yml` builds with buildx, which keeps it.
- `image.yml`: amd64 and arm64 on native runners, pushed by digest and
  merged into one manifest list with `docker buildx imagetools create`,
  then a provenance attestation. Action SHAs were looked up with `git
  ls-remote` on 2026-11-30; Dependabot keeps them, the crates and the base
  images current.
- `examples/` has a commented `config.toml`, a Quadlet unit and a compose
  file; the README covers install, the three client login modes
  (authorized_keys options, sudoers, polkit, FUSE), rsync.net and
  recovery.
- To verify on a real account: rsync.net's borg binary names
  (`borg_path`). (The remote version preflight was removed: decision 49.)

M10 is done (2026-11-30): `tests/integration/m10.sh` checks a per-target
`manual` schedule (the scheduler backs up the host's other target only)
and restores (a whole archive into a fresh dir, some
paths with `--to`, a non-empty destination refused); `m9.sh` restores a
borg 2 archive by id. Notes:
- **Restore never overwrites**: the destination must be missing or empty.
  It holds the repo like a mount and runs the tamper check afterwards. In
  user + sudo mode the files are written as root, with their owners from
  the archive. The web UI's "Restore on <host>" extracts the whole
  archive; picking files is what the mount is for.

Simplification (2026-11-30), after a review for complexity (decisions
43–47): borg 2 and `migrate` are gone (`src/borg.rs` is plain borg 1.4,
no trait); passkeys are in SQLite with `msg reset-passkeys` for recovery;
no config reload of any kind (restart instead); the automatic init
refuses an empty `/srv/borg` instead of tracking when each repo was first
seen; no request build check and no `--print-request`; one DB migration.
Then a refactor for duplication: `client.rs` holds what create, mount
and restore share (one connect / tunnel / teardown / tamper-check path),
the daemon has one `spawn_run` and one host/repo lookup for host
commands, prune and compact share their guard, and `Request` doubles as
the CLI (decision 48). The integration servers get a `lost+found` in
`/srv/borg` like a mounted disk; `m10.sh` checks the empty case, `m6.sh` the passkey reset, and
`m2.sh` adds a host by restarting.

| # | Deliverable | Done when |
|---|---|---|
| M0 ✅ | A throwaway bash proof of the tunnel with borg 1.4, to a local repo and to a remote one (`ssh repohost borg serve` behind the socket) | `borg create` from a client into both repos works; the client has no key and never learns the remote host; the passphrase doesn't show in `ps` |
| M1 ✅ | Cargo project (`borg-cube`), `ci.yml`, config model + validation, host keys + `keyscan`, `BorgBackend` V1, a minimal daemon (no scheduler) with the control socket, `validate`, and `msg run` / `cancel` / `log -f` / `status` / `version` / `event-stream`, to a local repo: ControlMaster, preflight, listener, forward, create, teardown, logs to file; SIGTERM/SIGINT graceful shutdown | Backs up a real host; `cancel` and SIGTERM mid-run clean up on both ends; a wrong host key refuses to connect; CI runs fmt, clippy and tests on PRs |
| M2 ✅ | Repo ops: `init`, per-repo lock, prune + compact after the session, `check`; tamper check + freeze/unfreeze | Retention applied; no lock collisions under concurrent triggers; a client-side delete freezes the repo |
| M3 ✅ | Remote repos + several repos per host: `remote = {…}`, remote preflight, all repo ops over SSH, targets run in order in one session | One session backs a host up to a local repo and to rsync.net; prune, check and the tamper check work on the remote repo; a failing offsite target doesn't affect the local one |
| M4 ✅ | Archive list in SQLite + reconcile; `archives`, `reindex` | The archive rows match the repo after create and prune, for local and remote repos |
| M5 ✅ | Daemon scheduler: per-target cron due-ness, probe, WoL, retries, `target_state` | A sleeping host gets backed up within one probe interval of waking |
| M6 ✅ | Web UI on top of `event-stream` and the same requests, passkey auth, setup mode, config live reload (later removed), `msg setup-url` | Every UI action goes through the same control API as its CLI command; first start under podman → token in the log → passkey registered → login works |
| M7 ✅ | Client mounts: `mount.rs`, `msg mount` / `unmount` / `extend` / `mounts`, UI buttons, `mount_max`, preflight FUSE checks, stale-mount sweep | Mount from the UI shows the archive on the client in all three login modes; unmount, timeout, a dropped link and daemon shutdown each leave no mount, socket or dir behind; a create waits while the repo is mounted |
| M8 ✅ | Container (Dockerfile above, tini, healthcheck), `image.yml` publishing to GHCR (amd64 + arm64), Dependabot, compose and Quadlet examples (stop timeout, restart, health), install docs, client setup docs for all three login modes (authorized_keys options, sudoers, polkit, FUSE), rsync.net setup docs | A `v0.1.0` tag publishes a multi-arch image to `ghcr.io/<owner>/borg-cube`; a fresh install from the README using that image works; `podman stop` and a host reboot during a create and during a mount leave both ends clean; podman shows the container healthy; image size recorded |
| M9 ↩️ (removed, decision 43) | `BorgBackend` V2 + `borg2` in the container; `borg_version = 2` repos; `migrate` subcommand wrapping `borg2 transfer` | The integration suite passes on both versions |
| M10 ✅ | Restore to client through the tunnel; per-target schedules | A restore puts the archive's files on the client and never overwrites; a target with its own schedule runs on it |

## Test strategy

- **Unit:** config validation and defaults inheritance (local vs remote
  repos, `repos` lists, global + host excludes added together, retention
  defaults); command and bootstrap building (assert that no secret is in
  any argv or log line, and that no remote host or private key appears in
  anything sent to a client); cron due-ness per target (missed fire times
  while asleep give one run, `TZ` and DST changes); missing-secret errors;
  known_hosts generation (aliases, key lists); archive-list parser for both
  borg versions (fixture files); reconcile; CLI argument parsing and exit
  codes.
- **Integration:** podman scripts with `server`, `client` and `offsite`
  containers (client runs sshd + borg + socat + FUSE; offsite runs sshd +
  borg and stands in for rsync.net; one client per borg version). CI runs the
  client with `--device /dev/fuse --cap-add SYS_ADMIN`.
  - Full backup, to a local repo and to the offsite repo in one session.
  - The offsite target failing (offsite container stopped) still records the
    local target as successful.
  - Interrupted backup: kill the ssh link, then resume.
  - Prune + reindex, local and remote.
  - Host keys: a wrong or missing `host_key` refuses the connection, for a
    client and for the offsite host.
  - Shutdown: SIGTERM during a create and during a mount cleans up both
    ends and marks the runs interrupted; SIGKILL, then restart, recovers
    (runs marked interrupted, stale lock handled, next run succeeds).
  - `borg-cube msg health` passes on a running daemon and fails when the
    scheduler is stalled (test hook).
  - The integration suite drives everything through `borg-cube msg --json`.
  - Repo creation: an empty `/srv/borg` refuses the automatic init; with
    something in it (`lost+found`), new repos are created on start.
  - Passkeys: register, log in, `msg reset-passkeys` logs everyone out
    and starts setup mode again.
  - Append-only (borg 1), local and remote: a client-initiated `borg delete`
    through the tunnel doesn't remove the archive, the tamper check freezes
    the repo, and a later prune refuses to run.
  - All three login modes: root, user + sudo, plain user (where unreadable
    files give "succeeded with warnings").
  - Mount: files are readable at the mount point; unmount, `mount_max`, a
    killed ssh link and daemon shutdown all clean up; a scheduled create
    waits for the mount to end.
  - Auth: every route except login/setup needs a session; the setup token
    stops working once a passkey is configured, and after it expires; a POST
    with the wrong `Origin` is rejected. Use a software authenticator (e.g.
    `webauthn-rs`'s test authenticator) so CI needs no browser.
  - Another local user on the client can't connect to the socket or read
    the mount.
  - The passphrase isn't visible in `ps` on any of the three machines.
  - Cleanup leaves no sockets, dirs or mounts behind.
- **Manual:** a real laptop with `systemd-inhibit`; check
  `systemd-inhibit --list` during a run and during a mount. A real rsync.net
  account for M3.

## Decisions

Made:
1. Rust (over Python and Go).
2. TOML config.
3. Borg 1.4 only, for now; see 43. *(Changed 2026-11-30.)*
4. Alpine container, pinned release.
5. Client login: not prescribed. Root, user + sudo, and plain user are all
   supported and documented (see "Client login modes").
6. Append-only on by default, with the tamper check.
7. Web UI auth: passkeys only, stored in SQLite (see 45), a one-time setup
   token in the console log; no passwords. A reverse proxy is assumed for
   TLS, not for auth.
8. Remote repos (rsync.net) are in v1. The server's listener connects to
   `ssh repohost borg serve`; clients never learn the remote host or key.
9. Offsite copies are independent repos: the client runs one `create` per
   repo in the same session. No repo-to-repo replication.
10. `borg mount` from the UI runs **on the client** through the tunnel, tied
    to the SSH session, with a maximum duration. No FUSE on the server.
11. Name: `borg-cube` for the crate, binary, CLI, paths and image.
12. GitHub Actions publish `ghcr.io/<owner>/borg-cube` for amd64 + arm64:
    `edge` from `main`, semver tags and `latest` from `v*` tags. PRs build
    only.
13. The binary is built for its container: paths are fixed, not
    configured. The config holds `web.origin`, repos, hosts, `[defaults]`
    and the global exclude list.
14. Schedules are cron expressions, meaning "becomes due at", so missed
    times are caught up once when the host is reachable. Default hourly.
15. A global `exclude` list applies to every host; host excludes add to it.
16. Default retention per repo: 24 hourly, 7 daily, 4 weekly, 12 monthly,
    5 yearly.
17. Secrets (the SSH key, one passphrase per repo) are podman secrets
    mounted as files under `/run/secrets`, not env vars.
18. One SSH key for clients and remote repo hosts. A separate repo key
    would share the container, process and secret store with the client
    key, so it adds setup without containing a compromise.
19. No file downloads, file-tree browsing or content index. SQLite keeps one
    row per archive; restore is through the client mount.
20. Every UI action is also a CLI command. The CLI always goes through the
    daemon's control socket; there is no direct mode.
21. Host keys for clients and remote repo hosts are in the TOML (`host_key`),
    enforced with `HostKeyAlias` and `StrictHostKeyChecking=yes`. No
    trust-on-first-use.
22. `check` is weekly by default for local and remote repos.
23. Graceful shutdown on SIGTERM/SIGINT within 45 s, `tini` as PID 1, a
    60 s stop timeout in the examples, and a fixed container hostname.
24. Container healthcheck: `borg-cube msg health`, liveness only.
25. CLI modelled on niri and noctalia: top-level `daemon`, `validate`,
    `keyscan`, `ssh-pubkey`; everything that talks to the daemon under
    `borg-cube msg <kebab-case-command>`. One-line JSON over a unix socket,
    `--json` for scripts, and an `event-stream` that the web UI also uses.
    No `--print-request`. *(Changed 2026-11-30.)*
26. The config is read once at startup; a change takes a container
    restart (see 44). *(Changed 2026-11-30.)*

27. `schedule = "manual"` for hosts backed up only on demand.
28. The tamper check runs right after each create, under the same repo
    lock; prune and compact still wait until the client is released.
29. On startup, stale locks in local repos are broken (nothing else can be
    using them), instead of relying on borg's pid check. The daemon holds
    a lock file on its state volume and each local vault root, so no second
    daemon can be using them either (decision 66).
30. The binary is built in `rust:alpine` (local tests, CI and the image), so
    the bundled SQLite compiles against musl without a cross toolchain.

31. Passkeys are verified by `webauthn-rs` (pure Rust since 0.6, so no
    OpenSSL in the static build); borg-cube keeps only the glue, the
    stored passkeys and their sign counters. No htmx: plain forms and a little vanilla JS.

32. *(Withdrawn with borg 2, see 43.)* borg 2 repos used `serve --rest
    --permissions no-delete`, so the server refused a client's deletes
    outright; `migrate` re-chunked (borg 2 has no BLAKE2 id hash).
33. *(Withdrawn with borg 2, see 43.)* A host's repos shared one borg major
    version.

34. No built-in notifications (see "Notifications"); the UI, `msg status`
    and `msg event-stream` cover it for now.
35. Restore extracts into a new or empty directory only.
36. Repos are created automatically: on start, every repo gets an `init`
    run, which adopts a repo that's already there and creates one that
    isn't. A local repo is created only if `/srv/borg` already holds
    something (a mounted ext4 has `lost+found`): an empty directory is most
    likely a disk that didn't mount. `msg init` creates one regardless.
    (Replaces tracking when each repo was first seen to exist.) *(Changed 2026-11-30.)*
    A repo borg-cube has known (archives in its index, or a saved key) is
    never re-created on start: a lost disk, a wrong remote path or a reset
    rsync.net account fails the init run instead. *(Decision 64.)*
37. Host commands (`mount`, `unmount`, `extend`, `restore`) take the repo
    as `--repo`, defaulting to the host's first repo, so the common case
    is `msg mount laptop` rather than `msg mount laptop laptop`.
    *(Now `--vault`, see 53.)*
38. *(Withdrawn with borg 2, see 43.)* A borg 2 repo named its borg 1
    source with `migrate_from`, and `msg migrate` copied the archives.
39. The client relay is `socat`, required next to borg; the `relay`
    setting and the python3 / `nc -U` fallbacks are gone (one tested path;
    `nc -U` differs between nc implementations). The server needs no
    relay: the daemon is the listener.
40. No IPC compatibility rules: the CLI and the daemon are the same binary
    in one container, so requests carry no build check and `--json` makes
    no stability promise. *(Changed 2026-11-30.)*
41. Secrets are used where podman mounts them; the SSH key is mounted with
    `mode=0400` instead of being copied to a private file.
42. Small helpers (shell quoting, base64url, randomness, constant-time
    compare, URL parsing and escaping) use crates, preferring ones already
    in the dependency tree, instead of hand-written code.

Made 2026-11-30, after a review for complexity:
43. Borg 2 is dropped for now: the V2 backend, `borg_version`,
    `migrate_from` / `msg migrate`, and borg 2 in the image. It's beta and
    not for real data, and two backends cost more than they gave. When it's
    final, it comes back, likely as the only version rather than next to
    borg 1. The borg module is one concrete borg 1.4 implementation, no
    trait.
44. No config reload: no file watching, no `msg reload`, no SIGHUP. A
    changed config takes a container restart (like Authelia), which also
    removes the "rejected config, old one still running" state.
45. Passkeys live in SQLite, not the TOML: registering stores one at once,
    and the first ends setup mode. `msg reset-passkeys` deletes them all
    and every session and starts setup mode again (the recovery path).
46. The database schema is a single migration until the first release.
47. Kept after the review: `[defaults]`, Wake-on-LAN, the build shown by
    `msg version`.
48. One shape per thing: `ipc::Request` is both the protocol and the
    `msg` command line (clap derives on it; only `log -f` and the global
    `--json` / `--wait` are the CLI's own). Run kinds are an enum
    (`RunKind`). The web UI keeps its own short list of form actions,
    because that list is what limits what a browser can ask for.
49. No version check on remote repo hosts: borg reports a wrong
    `borg_path` itself, and with borg 1 only there's no version mix left to
    catch; it saved an ssh login per job. The client's borg version is
    still checked, from the preflight output it already prints.
50. Run logs record every command borg-cube runs for the job (`server$`
    / `client$` lines, with the repo URL) and every exit code, so a pasted
    log is enough to debug from. Command lines never hold a secret; the
    passphrase is only in an environment or an `export` that isn't logged
    (`m1.sh` checks the logs).
51. Old runs can be deleted: automatically after `keep_runs` (top level,
    off by default, so nothing disappears unless asked), and by hand from
    the CLI and the web UI. The newest run and the newest successful run of
    each (host, repo, kind) are always kept, as are unfinished runs.
52. A mount that someone unmounts on the client (`umount`, `fusermount -u`)
    ends the run as Succeeded ("unmounted outside borg-cube"): `borg mount
    --foreground` exits 0 then. Any other exit is still a failure.
53. The config is organised around machines, not repos (2026-12-02):
    `[backup."<dns name>"]` for each machine backed up (ssh keys flat in
    the table: `user`, `host` (default: the key), `port`, `host_key`) and
    `[vault."<dns name>"]` for each place repos live; `[vault.localhost]`
    is the server's own disk at `path`, and leaving it out means no local
    repos. Repos aren't declared: a backup's `vaults = [...]` gives one
    repo per vault at `<vault path>/<backup name>` (a remote vault's path
    defaults to the login's home), with the id `<backup>@<vault>`. "Vault",
    not "archive", because borg's archives are the backups inside a repo.
    One passphrase per backup host (`borg-cube-passphrase-<backup>`) for
    all its repos; each repo still has its own repokey. Repo settings
    (`append_only`, `compression`, `retention`, `check_schedule`) are set
    per vault. Commands take `<host> [<vault>]` (`--vault` where a
    positional archive follows), defaulting to the host's first vault.
    ssh control sockets are named after the run (`ctl-<run>`), so long
    host names can't overflow the socket path. A repo has exactly one
    backup host, so prune works on that host's archives only.
54. Each repo gets `borg check --verify-data` on its own `verify_schedule`
    (per vault, default monthly `"0 3 1 * *"`, local and remote), and
    `msg verify <host> [<vault>]` runs one now (2026-12-14). Why: bad RAM
    on the server damaged a local repo in 2026-12. A plain `check` only
    tests segment CRCs, which `borg serve` computes over the bytes it was
    handed, so a chunk damaged before the write (in the server's memory,
    in the tunnel to a remote vault, during compact) passes it; only
    `--verify-data` authenticates every chunk. A verify records a check
    too, and when both are due only the verify runs. A failed verify
    counts as `check-failed` until a verify passes. It is refused on a
    frozen repo, like check. Existing repos are verified at the first
    tick after upgrading (they were first seen before the last fire time),
    like any newly configured schedule. Schema migration 2 adds
    `last_verify` / `last_verify_ok` (the schema is past its first
    release, so decision 46 no longer applies).
55. `msg repair <host> [<vault>] --yes [--verify-data]` runs `borg check
    --repair` (2026-12-14). CLI only, never automatic, never on a failed
    check by itself: in 2026-12 a repair on bad RAM damaged more data, so
    a person must find the cause first, and the refusal and the failed
    check's log both say so. Without `--yes` the daemon refuses; after a
    failed verify it also refuses without `--verify-data`, since a plain
    repair can't see that damage. Borg's confirmation variable is `YES`
    only for an argv containing `--repair` (`borg::server_env`). Order:
    the tamper check (a client's deletion freezes the repo before ids
    change), the repair, the index update without the tamper check
    (borg-cube rewrote those archives itself, so their new ids don't
    freeze it), then a check, or a verify with `--verify-data`. Not
    built: an automatic second repair after the next backup to heal
    zeroed chunks, and retiring a repo for a fresh one; both stay manual.

Made 2026-12-15, after a review for data integrity and security
(`REVIEW-PLAN.md` has the findings; two were reproduced against borg 1.4.5
through an append-only `serve`):
56. The tamper check also freezes a repo on **unexpected** archives (new,
    but no borg-cube create reported making them) and **future-dated**
    archives (more than an hour ahead). Why: a client can add archives
    with `create --timestamp` in the future, named like borg-cube's;
    server-side prune keeps the newest, so it deleted every real archive,
    and the deletions were borg-cube's own, so the old check saw nothing.
    Unexpected archives stay out of the index. A create whose link dropped
    after borg committed (so its id never arrived) can freeze the repo
    falsely; unfreeze after looking.
57. borg-cube keeps a copy of each repo's key (`borg key export`, which
    needs no passphrase) in `/var/lib/borg-cube/keys/<repo>.key`, saved
    when `init` creates or first adopts the repo, compared at every later
    `init` (daemon start), after every client job and before prune,
    compact, repair and reindex; a different key freezes the repo. Why: a
    client with the passphrase can rewrite the stored key through its
    append-only tunnel (`key change-passphrase`, or `key import` of other
    key material under a forged header) and lock the server out for good.
    The data stays encrypted under the original master key, so `borg key
    import` of the copy restores access. `msg key-export` prints the copy
    (CLI only); `unfreeze` keeps the repo's current key as the copy (the
    old copy is renamed, never deleted). Repokey needs the key *and* the
    passphrase, so the docs say to keep both off the server.
58. `reindex` runs the tamper check first: after a cancel or shutdown
    skipped one, a reindex would otherwise erase the evidence.
59. A tamper-check freeze fails the step that found it, so a prune or
    compact never depends on reading the freeze back from SQLite.
60. Compact runs only in the same job as a passing verify, under the one
    repo lock, so no client can write between them: every scheduled
    `verify` compacts when it passes, and `msg compact` verifies first. The
    prune after a session no longer compacts. Why: borg 1's append-only
    protection lasts only until a compact, and borg-cube compacted hourly.
    Tested (2026-12-16): a client with the passphrase can `put` new
    contents under an existing chunk id through `serve --append-only`; the
    original stays in its old segment until a compact deletes it, a plain
    `check` passes, and only `--verify-data` (or a restore) sees it. A
    separate compact schedule would leave a gap after the verify. Space
    that prune frees comes back at the next verify (monthly by default);
    with `verify_schedule = "manual"` nothing is compacted on its own.
    (Replaces the planned `compact_schedule`.)
61. `unfreeze` is CLI-only, like `repair`: it
    accepts a deletion that the next prune and compact make permanent, and
    a stolen web session shouldn't be enough for that.
62. No `serve --storage-quota` for now.
63. The version a binary reports is the git tag it was built from: on a
    `v*` tag push `image.yml` passes it as the `VERSION` build arg
    (`BORG_CUBE_VERSION`, "v" dropped). Other builds report Cargo.toml's
    version. A release is just a tag; Cargo.toml needn't be bumped.
64. The daemon's own init (on start) doesn't re-create a repo it has known:
    archives in the index, or a saved key. It fails, naming the path and
    `msg init`, which still creates a new repo on purpose, logs how many
    archives it drops from the index and sets the old key copy aside.
65. Prune and compact wait while the repo's last check or verify failed
    (compact would rewrite segments around the damage); backups go on. A
    passing check clears a failed check; a failed verify takes a passing
    verify (as `check-failed` health). Repair is the remedy, so it doesn't
    wait.
66. At start the daemon takes an exclusive lock (`flock`) on
    `/var/lib/borg-cube/daemon.lock` and on `.borg-cube.lock` in each local
    vault root, and refuses to start if one is held: a second daemon on the
    same volumes would break the first one's live borg locks. A lock file
    it can't create is only a warning, and doesn't make an empty vault
    look mounted. Needs Rust 1.89 (`File::try_lock`), now the MSRV.

Still open: none.
