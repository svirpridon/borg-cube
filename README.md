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
   └─ borg serve --restrict-to-repository /srv/borg/laptop.lan --append-only
      (or: ssh rsync.net borg14 serve …, for an offsite repo)
```

For each due host, the daemon opens an SSH master connection, checks the
client's borg, creates a private temp dir, forwards a socket into it and
feeds a bootstrap script to `sh -s` on stdin: the passphrase reaches borg
only through its environment. Afterwards it tears everything down on both
machines, runs the tamper check on the repo, then prunes by the vault's
retention. The space prune frees comes back after the next passing verify
(below), which compacts the repo in the same run: until then, anything a
client deleted or overwrote can still be rolled back.

Each repo also gets a `borg check` weekly (`check_schedule`) and a
`borg check --verify-data` monthly (`verify_schedule`), set per vault.
The monthly one decrypts every chunk, so it reads the whole repo (over
the WAN for an offsite vault), but it is the only check that finds data
damaged before it was written, e.g. by bad RAM on the server.

## Install

The image is `ghcr.io/svirpridon/borg-cube` (`latest` for releases, `edge`
for `main`), for amd64 and arm64. It contains borg 1.4.

1. **The server's SSH key** (one key for clients and offsite hosts):
   ```sh
   ssh-keygen -t ed25519 -N '' -C borg-cube -f ./id_ed25519
   podman secret create borg-cube-ssh-key ./id_ed25519 && shred -u ./id_ed25519
   ```
2. **A passphrase per backed-up host**, used for all of its repos (keep a
   copy somewhere safe, with each repo's key: see "Keys" below):
   ```sh
   head -c 32 /dev/urandom | base64 > laptop.pass
   podman secret create borg-cube-passphrase-laptop.lan ./laptop.pass
   ```
3. **The config**, in a directory (a single-file bind mount can keep
   showing the old file after an editor saves by rename): start from [examples/config.toml](examples/config.toml). For each
   client, `borg-cube keyscan <hostname>` prints its `host_key` line; check
   the fingerprint on the machine itself.
4. **Run it**: [examples/borg-cube.container](examples/borg-cube.container)
   (Quadlet) or [examples/compose.yaml](examples/compose.yaml). By hand
   (with `[vault.localhost] path = "/srv/borg"`):
   ```sh
   podman run -d --name borg-cube --hostname borg-cube --stop-timeout 60 \
     --restart unless-stopped -p 127.0.0.1:8484:8484 -e TZ=Europe/Berlin \
     -v ./etc:/etc/borg-cube:ro -v borg-cube-state:/var/lib/borg-cube \
     -v ./repos:/srv/borg --tmpfs /run/borg-cube:mode=0700 \
     --secret borg-cube-ssh-key,mode=0400 --secret borg-cube-passphrase-laptop.lan \
     ghcr.io/svirpridon/borg-cube:latest
   ```
   Keep the fixed `--hostname` and the 60 s stop timeout: running backups
   get time to save a checkpoint when the host shuts down.

   The local vault's `path` must not be empty for borg-cube to create
   local repos on its own (a mounted ext4 disk has `lost+found`; an empty
   directory looks like a disk that didn't mount). On a fresh, empty
   volume, create the first repo with `borg-cube msg init <host> localhost`.
5. **Log in to the web UI**: on first start the log shows
   `SETUP: open https://…/setup#<token>`. Open it and register a passkey;
   then log in. (`borg-cube msg setup-url` reprints the link.) Lost every
   passkey? `borg-cube msg reset-passkeys` removes them all, logs everyone
   out and prints a new setup link. The UI needs HTTPS or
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

Then pick a login mode (only `user` and `borg_command` differ):

| Mode | `user` | `borg_command` ends with | Backs up |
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
at `<home>/borg-cube/<vault>` (or the host's `mount_point`); the parent dir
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
3. Add it as a vault: `[vault."zh1234.rsync.net"]` with `user`,
   `borg_path` and `host_key`, and list it in a host's `vaults`.
   `borg_path` names the borg 1.x binary on the vault (rsync.net provides
   several, e.g. `borg14`). Each host's repo goes in a directory named
   after the host, in the account's home, or under `path` (relative to
   the home) if set.

The server's key can prune, so whoever controls the server can destroy the
offsite copy.

## Using it

Everything that talks to the daemon is `borg-cube msg <command>` (inside
the container: `podman exec borg-cube borg-cube msg …`); `--json` prints
the daemon's replies as JSON.

```sh
borg-cube msg status                         # hosts, targets, repos, mounts, frozen repos
borg-cube msg run laptop.lan --wait          # back up laptop.lan now (all its vaults)
borg-cube msg log <run> -f                   # follow a run's log
borg-cube msg archives laptop.lan zh1234.rsync.net   # the archives in one of its repos
borg-cube msg mount laptop.lan <archive>     # leave out the archive for all of them
borg-cube msg unmount laptop.lan
borg-cube msg restore laptop.lan <archive> /home/me/docs   # into ~/borg-cube-restore/…
borg-cube msg check laptop.lan zh1234.rsync.net --wait
borg-cube msg verify laptop.lan localhost    # check --verify-data: slow, reads everything
borg-cube msg event-stream                   # everything as it happens
```

A repo is a host's backups in one vault; its id is `<host>@<vault>`.
Commands take the host and, optionally, the vault (positional for
`run`, `archives`, `init`, `prune`, `compact`, `check`, `verify`, `repair`, `unfreeze`,
`break-lock`; `--vault` for `mount`, `unmount`, `extend`, `restore`).
Without one they use the host's first vault (`run`: all of them).

`borg-cube msg --help` lists them all. The config is read once at
startup: after editing it, check it with `borg-cube validate`, then
restart the container. A broken config stops the daemon from starting.

**New repos are created for you**: when the daemon starts, each repo gets
an `init` run that adopts it if it's
there and creates it if not. A local repo is only created if the local
vault's directory already holds something, so a disk that didn't mount
doesn't get a fresh empty repo; `msg init <host> localhost` creates one
regardless. A repo borg-cube has known is never re-created on its own: if
it goes missing (a disk swapped, a wrong remote path, a reset rsync.net
account), the init run fails and says so. Once you've checked,
`msg init <host> <vault>` starts a new, empty repo.

**Keys.** Repos use borg's repokey encryption: the key is stored in the
repo, protected by the host's passphrase, and the repo can't be read
without both. borg-cube keeps a copy of each repo's key in
`/var/lib/borg-cube/keys/<host>@<vault>.key` (on the state volume) and
checks after every client job that the repo still has it.
`borg-cube msg key-export <host> <vault>` prints that copy: keep it with
the passphrase, off the server. To put it back (after a client replaced
it, or if the repo's `config` file is damaged), run `borg key import
<repo> <file>` with the passphrase in `BORG_PASSPHRASE`.

**A frozen repo** means the tamper check found something a client may
have done through its tunnel: an archive vanished without borg-cube
pruning it, an archive appeared that no borg-cube backup reported making,
an archive is dated in the future (which would make prune delete the real
ones), or the repo's key changed. Prune, compact, check, verify and
reindex stop for that repo; backups go on. With append-only repos (the
default) a deletion can be rolled back: see borg's documentation on
append-only mode. Remove unexpected archives by hand, and put a changed
key back as above. Then `borg-cube msg unfreeze <host> <vault>` accepts the
repo as it is (its archives and its key). Unfreezing is CLI-only, not in
the web UI.

**A damaged repo** (a check or verify failed): find the cause first —
`memtest86+`, `smartctl`, `dmesg` — because a repair on faulty hardware
makes things worse. Then `borg-cube msg repair <host> <vault> --yes`
(add `--verify-data` if a verify failed) runs `borg check --repair`, updates
the archive index (repaired archives get new ids, which doesn't freeze the
repo when borg-cube did it), and checks the result. Files whose data was
lost are patched with zeros; if they still exist on the host, the next
backup stores them again and a second repair puts them back into the old
archives. It's a CLI command only, not in the web UI.

**A stale lock** on a remote repo (after a crash) makes jobs fail with a
lock timeout; `borg-cube msg break-lock <host> <vault>` clears it. Local repos'
stale locks are cleared at startup. Only one daemon may use a state volume
or a local vault: a second one refuses to start.

**A failed check or verify** holds prune and compact for that repo (backups
go on), so nothing is deleted or rewritten around the damage. Find the
cause first (memtest, smartctl, dmesg), then run the check again, or
`borg-cube msg repair <host> <vault> --yes` (`--verify-data` after a
failed verify).

## Monitoring (Uptime Kuma etc.)

These URLs need no login. Each answers `200 ok` when healthy, or `503`
with one word saying what's wrong (`failed`, `frozen`, `check-failed`,
`late`, or `unhealthy` for the daemon). They never show error text or
paths. Point an HTTP monitor at whichever you want:

```
https://backup.example.com/health                          # the daemon itself
https://backup.example.com/health/backups                  # every target
https://backup.example.com/health/backups/laptop.lan       # one host
https://backup.example.com/health/backups/laptop.lan/zh1234.rsync.net   # one target
```

"Late" means the schedule has fired twice since the last success, so an
hourly target that sleeps overnight goes late; give such monitors a
schedule-appropriate retry count, or watch the host's daily offsite target
instead.

## Development

```sh
mise install                      # rust, borg, socat (podman from your distro)
cargo test                        # unit tests, including the web UI with a software passkey
tests/integration/m1.sh           # tunnel, cancel, shutdown, secrets (podman)
tests/integration/m2.sh           # repo jobs, tamper freeze, locks, scheduler, recovery
tests/integration/m6.sh           # web UI: setup, passkey, login, actions, passkey reset
tests/integration/m7.sh           # client mounts in all three login modes
tests/integration/m8.sh           # the release image, run as above
tests/integration/m10.sh          # repo creation, per-target schedules, restore
```

The integration tests build the static binary in `rust:alpine` and run a
server, a client and an offsite container under rootless podman.
