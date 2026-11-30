# borg-cube

Pull-style [borg](https://www.borgbackup.org/) backups. borg runs on the
machine being backed up, but the repositories and every credential stay on
the backup server. The server logs in to the client over SSH and lets the
client's borg reach one repo, for the length of one job, through a
reverse-forwarded unix socket. Clients never get a key, a passphrase on a
command line, or a repo address they could reach on their own. Repos can
live on the server or on a remote borg host (e.g. rsync.net) that only the
server can reach.

- **Sleepy machines:** cron schedules mean "becomes due"; a laptop that was
  asleep is backed up within one probe interval of waking (optionally
  woken with Wake-on-LAN), and `systemd-inhibit` keeps it awake meanwhile.
- **Append-only by default**, with a tamper check after every client job:
  an archive that disappears without borg-cube pruning it freezes the repo
  until a human looks.
- **Restore by mounting:** `borg mount` runs *on the client*, through the
  same tunnel, from the web UI or `borg-cube msg mount`.
- **One container**, configured by one TOML file and podman secrets; a
  small web UI with passkey login; a CLI modelled on `niri msg`.

See [PLAN.md](PLAN.md) for the design, the decisions and their reasons.

## How it works

```
 server (container)                         client
 borg-cube ── ssh (server's key) ─────────▶ sshd
   │  job socket ◀── reverse-forwarded ─── /tmp/borg-cube.X/s.sock ◀─ relay ◀─ borg create
   └─ borg serve --restrict-to-repository /srv/borg/laptop --append-only
      (or: ssh rsync.net borg14 serve …, for an offsite repo)
```

For each due host, the daemon opens an SSH master connection, checks the
client's borg, creates a private temp dir, forwards a socket into it and
feeds a bootstrap script to `sh -s` on stdin: the passphrase reaches borg
only through its environment. Afterwards it tears everything down on both
machines, checks the repo for vanished archives, then prunes and compacts
by the repo's retention.

## Install

The image is `ghcr.io/svirpridon/borg-cube` (`latest` for releases, `edge`
for `main`), for amd64 and arm64. It contains borg 1.4 and borg 2 (beta).

1. **The server's SSH key** (one key for clients and offsite hosts):
   ```sh
   ssh-keygen -t ed25519 -N '' -C borg-cube -f ./id_ed25519
   podman secret create borg-cube-ssh-key ./id_ed25519 && shred -u ./id_ed25519
   ```
2. **A passphrase per repo** (keep a copy somewhere safe: without it the
   repo can't be read):
   ```sh
   head -c 32 /dev/urandom | base64 > laptop.pass
   podman secret create borg-cube-passphrase-laptop ./laptop.pass
   ```
3. **The config**, in a directory (live reload needs the directory, not the
   file): start from [examples/config.toml](examples/config.toml). For each
   client, `borg-cube keyscan <hostname>` prints its `host_key` line; check
   the fingerprint on the machine itself.
4. **Run it**: [examples/borg-cube.container](examples/borg-cube.container)
   (Quadlet) or [examples/compose.yaml](examples/compose.yaml). By hand:
   ```sh
   podman run -d --name borg-cube --hostname borg-cube --stop-timeout 60 \
     --restart unless-stopped -p 127.0.0.1:8484:8484 -e TZ=Europe/Berlin \
     -v ./etc:/etc/borg-cube:ro -v borg-cube-state:/var/lib/borg-cube \
     -v ./repos:/srv/borg --tmpfs /run/borg-cube:mode=0700 \
     --secret borg-cube-ssh-key,mode=0400 --secret borg-cube-passphrase-laptop \
     ghcr.io/svirpridon/borg-cube:latest
   ```
   Keep the fixed `--hostname` and the 60 s stop timeout: running backups
   get time to save a checkpoint when the host shuts down.
5. **Log in to the web UI**: on first start the log shows
   `SETUP: open https://…/setup#<token>`. Open it, register a passkey,
   paste the `[[web.passkeys]]` snippet into the config and save; then log
   in. (`borg-cube msg setup-url` reprints the link.) The UI needs HTTPS or
   `localhost`: put it behind a TLS reverse proxy, or use
   `ssh -L 8484:localhost:8484 server` and `origin = "http://localhost:8484"`.

`podman exec borg-cube borg-cube validate` checks the config;
`borg-cube ssh-pubkey` prints the public key to install on clients.

## Client setup

Each client needs sshd, borg (same major version as the repo) and `socat`
(it connects borg to the tunnel's socket). In its `sshd_config`:

```
AllowTcpForwarding remote        # or yes: OpenSSH refuses -R unix sockets when it is "no"
AllowStreamLocalForwarding yes   # the default
```

Install the server's key with forwarding allowed and everything else off:

```
restrict,port-forwarding ssh-ed25519 AAAA… borg-cube
```

Then pick a login mode (only `ssh.user` and `borg_command` differ):

| Mode | `ssh.user` | `borg_command` ends with | Backs up |
|---|---|---|---|
| Root | `root` | `borg` | everything (`PermitRootLogin prohibit-password`) |
| User + sudo | `backup` | `sudo --preserve-env=BORG_PASSPHRASE,BORG_RSH,BORG_REPO borg` | everything |
| Plain user | you | `borg` | what that user can read (unreadable files are warnings) |

For **user + sudo**, a sudoers rule limited to borg:

```
backup ALL=(root) NOPASSWD:SETENV: /usr/bin/borg
```

**Keeping a laptop awake** during a backup: start `borg_command` with
`systemd-inhibit --what=sleep:idle:handle-lid-switch --mode=block …`. Over
a non-graphical SSH session logind may refuse the backup user a block
inhibitor; if so, allow it with a polkit rule, e.g.
`/etc/polkit-1/rules.d/50-borg-cube.rules`:

```js
polkit.addRule(function(action, subject) {
  if ((action.id == "org.freedesktop.login1.inhibit-block-sleep" ||
       action.id == "org.freedesktop.login1.inhibit-block-idle" ||
       action.id == "org.freedesktop.login1.inhibit-handle-lid-switch") &&
      subject.user == "backup") { return polkit.Result.YES; }
});
```

or put `sudo` before `systemd-inhibit`. A forced suspend or a battery
shutdown still drops the connection; the run is marked interrupted and the
next one resumes from borg's checkpoint.

**Mounting** (restore) needs FUSE on the client: `/dev/fuse`, `fusermount`
(or `fusermount3`), and borg built with llfuse or pyfuse3. Mounts appear
at `<home>/borg-cube/<repo>` (or the host's `mount_point`); the parent dir
is made 0700. Through sudo the mount belongs to root and is mounted with
`allow_other`, but file permissions still apply, so the login user sees
only what it could read anyway. borg's cache lives in the login user's
`~/.cache/borg` (root's with sudo); switching modes rebuilds it.

## Offsite repos (rsync.net)

1. Add the public key (`borg-cube ssh-pubkey`) to the account's
   `.ssh/authorized_keys`.
2. Get the host key with `borg-cube keyscan zh1234.rsync.net` and compare
   the fingerprint with
   [rsync.net's published fingerprints](https://www.rsync.net/resources/fingerprints.txt).
3. Configure the repo with `remote = { user, host, path, borg_path, host_key }`.
   `borg_path` names the borg binary on the repo host for the repo's
   major version (rsync.net provides several, e.g. `borg14`; borg-cube
   runs `<borg_path> --version` there first and refuses a mismatch);
   `path` is relative to the account's home.

The server's key can prune, so whoever controls the server can destroy the
offsite copy.

## Using it

Everything that talks to the daemon is `borg-cube msg <command>` (inside
the container: `podman exec borg-cube borg-cube msg …`); `--json` gives the
stable machine-readable output.

```sh
borg-cube msg status                   # hosts, targets, repos, mounts, frozen repos
borg-cube msg run laptop --wait        # back up host laptop now
borg-cube msg log <run> -f             # follow a run's log
borg-cube msg archives laptop-offsite  # a repo's archives
borg-cube msg mount laptop <archive>   # on host laptop; leave out the archive for all of them
borg-cube msg unmount laptop
borg-cube msg restore laptop <archive> /home/me/docs   # into ~/borg-cube-restore/…
borg-cube msg check laptop-offsite --wait
borg-cube msg event-stream             # everything as it happens
```

Commands that act on a host (`mount`, `unmount`, `extend`, `restore`) use
the host's first repo; `--repo laptop-offsite` picks another. Repo
commands (`archives`, `check`, `prune`, …) take the repo's name.

`borg-cube msg --help` lists them all. The daemon reloads the config when
the file is saved (or on `msg reload` / SIGHUP); an invalid config is
rejected and the previous one keeps running.

**New repos are created for you**: when the daemon starts or the config is
reloaded, each repo it hasn't seen before is created (an `init` run), or
adopted if a repo is already there. A repo borg-cube has used before that
goes missing (a disk that didn't mount, a changed path) is never created
again on its own: its backups fail with an error until it's back.
`msg init <repo>` makes a new, empty one on purpose.

**A frozen repo** means an archive vanished without borg-cube pruning it —
a client deleted it through its tunnel. Prune, compact and check stop for
that repo. With append-only repos (the default) the deletion can be rolled
back: see borg's documentation on append-only mode. Then
`borg-cube msg unfreeze <repo>` accepts the repo as it is.

**A stale lock** on a remote repo (after a crash) makes jobs fail with a
lock timeout; `borg-cube msg break-lock <repo>` clears it. Local repos'
stale locks are cleared at startup.

## Moving a repo to borg 2

Add the borg 2 repo with `migrate_from` naming the borg 1 one, **in the
same save that adds it**, so it's created from the old repo's key material:

```toml
[repos.laptop2]
borg_version = 2
migrate_from = "laptop"
```

Then `borg-cube msg migrate laptop2` copies the archives over (`borg2
transfer`; safe to run again, it copies only what's missing). Once you're
happy, point the host's `repos` at `laptop2` (and its `borg_command` at
the client's borg 2, if that isn't `borg`). The data is re-chunked (borg 2 has no BLAKE2 chunk ids), so the
archive ids change; migrated archives keep their borg 1 names and aren't
pruned by the host's retention, so remove them by hand when they're no
longer wanted. At most one of the two repos can be remote.

## Development

```sh
mise install                      # rust, borg, socat (podman from your distro)
cargo test                        # unit tests, including the web UI with a software passkey
tests/integration/m1.sh           # tunnel, cancel, shutdown, secrets (podman)
tests/integration/m2.sh           # repo jobs, tamper freeze, locks, scheduler, recovery
tests/integration/m6.sh           # web UI: setup, passkey, login, actions, live reload
tests/integration/m7.sh           # client mounts in all three login modes
tests/integration/m8.sh           # the release image, run as above
tests/integration/m9.sh           # borg 2 (builds a borg 2 test image once)
tests/integration/m10.sh          # per-target schedules, restore
```

The integration tests build the static binary in `rust:alpine` and run a
server, a client and an offsite container under rootless podman.
