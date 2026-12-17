# Data-integrity and security review: fix plan

2026-12-15, against `66b4dd4` (v0.1.3). I read all of `src/` and PLAN.md. I
reproduced findings 1 and 2 against borg 1.4.5 in a scratch directory, with
a `borg serve --append-only --restrict-to-repository` behind `BORG_RSH`,
which is how the job tunnel serves a repo.

**Threat model.** Most of the serious findings need a *compromised client*:
root, or the backup login, on a machine being backed up. Append-only and the
tamper check exist for that case. A compromised client already has the
passphrase. What it must not be able to do is destroy or hide the history
already on the server.

## Summary

| # | Finding | Severity | Status |
|---|---|---|---|
| 1 | A client can change the repo key's passphrase through the append-only tunnel. The server is then locked out for good, and nothing freezes | **Critical** | reproduced |
| 2 | A client can add future-dated archives, so the server's own prune deletes the real history. The tamper check can't see it | **Critical** | reproduced |
| 3 | `msg reindex` erases tamper evidence when a post-job tamper check was skipped | High | from the code |
| 4 | Auto-init quietly creates a new repo where a known repo vanished, and wipes its index | High | from the code |
| 5 | Compacting after every prune ends the append-only rollback window within the hour | High (decision) | from the design |
| 6 | A failed check or verify doesn't stop prune and compact on a damaged repo | Medium | from the code |
| 7 | A freeze only holds if its DB write succeeded | Medium | from the code |
| 8 | Breaking stale locks at startup assumes no other borg-cube shares the volumes | Medium | from the code |
| 9 | The web UI can unfreeze, so a stolen session can turn a held-back delete into a permanent one | Low–Med (decision) | from the code |
| 10 | Shell injection in restore's "not empty" message; unescaped regex in mount recovery | Low | from the code |
| 11 | Unauthenticated requests can fill the login-ceremony table, blocking logins | Low | from the code |
| 12 | The `back` redirect check misses `/\host` | Low | from the code |
| 13 | No storage quota, so one client can fill a vault's disk for every host | Low (decision) | from the design |

---

## 1. A client can lock the server out of its repos (critical)

**What I saw.** Through `serve --append-only`, `BORG_NEW_PASSPHRASE=x borg
key change-passphrase` exits 0 and rewrites the repo's `config`. No
`config.old` is kept. After that, the server's borg fails with "passphrase
… is incorrect". With repokey, the key exists only in that file, so the
history is gone unless someone knows the attacker's passphrase. The
attacker can do this to every vault the host backs up to, offsite
included.

**Replacing the key itself (checked after review).** A client can also
overwrite the stored key with entirely different key material: `key
import` through the same tunnel writes whatever it is given. The stock CLI
refuses a key whose header names another repo, but that header is plain
text, so a forged one gets through; I tested this. borg 1.4.5 has no
`change-location` or `change-algorithm` subcommand. In every case the
existing data stays encrypted under the original master key, so importing
the server's saved export restores access; I tested that too. A real
re-key, re-encrypting existing data, would mean rewriting every chunk.
That is the chunk-overwrite question in finding 5, and before compaction a
transaction rollback undoes it.

**What borg-cube does today.** The post-job tamper check fails to list the
repo and only logs `tamper check: listing archives: …`. Nothing freezes.
The next prune fails, and the next create fails. Nothing tells you that the
key was changed.

**Fix.**
- `borg.rs`: add `key_export_args()` (`borg key export` to stdout; it
  doesn't need the passphrase).
- After every successful init or adopt, store the export at
  `/var/lib/borg-cube/keys/<repo>.key` (mode 0600, new `paths::keys_dir()`).
  The export is still protected by the passphrase, so the server keeps
  nothing it doesn't already have.
- The tamper check, after each client job, exports the key again and
  compares it with the stored one. If they differ, freeze the repo with
  "repo key changed during <job>". Never overwrite the stored copy at that
  point. Also, a listing that fails with "passphrase incorrect" after a
  client job freezes the repo instead of only being logged.
- Docs and the init log message. Today they say "keep a copy of the
  passphrase". That isn't enough for repokey: you need the key *and* the
  passphrase. Document backing up `/var/lib/borg-cube/keys` and recovery
  with `borg key import`. This also covers a `config` file damaged by bad
  RAM or disk.

**Tests.**
- Unit tests for the args and for the comparison.
- `m2.sh`: an evil client runs `key change-passphrase` through its tunnel.
  The repo freezes with the key reason. `borg key import` of the stored
  export restores access, and `unfreeze` then works.
- Assert that the stored key file is never sent to a client and never
  appears in argv.

## 2. Future-dated archives poison the server's prune (critical)

**What I saw.** Three real daily archives, then three archives from the
"client" with `--timestamp 2031-01-0N` and names that match borg-cube's
glob. `prune --keep-daily 3` keeps the three fakes and deletes all three
real ones. The tamper check sees only *new* archives, which it accepts, and
the deletions are borg-cube's own. So nothing freezes, and the next compact
makes the loss permanent. With the default retention, a client needs fewer
than 60 fake archives to push every real archive out.

**Fix**, as two checks added to the tamper-mode `reconcile`, written as
pure functions in `index.rs` so they can be unit-tested:
- **R1, every new archive is accounted for.** Each new non-checkpoint
  archive must be the archive that some borg-cube create run of this repo
  reported (`runs.stats_json` has its id), and that archive must not be
  indexed yet. Anything else freezes the repo with "unexpected archive(s)
  <names>". After a mount or a restore, any new archive freezes it.
  - Edge case: a create whose link dropped after borg committed has no
    reported id. Allow one unreported archive per such run, with a start
    time inside the run's window.
- **R2, no archive is from the future.** If any archive's `start` is later
  than now plus 1 h, freeze the repo. This also runs in `before_deleting`,
  so it catches archives that slipped in while a tamper check was skipped.
  A client with a badly wrong clock would freeze too, which is right: its
  archives would distort prune in the same way.

**Tests.**
- Unit tests for R1 and R2 with fixtures.
- `m2.sh`: an evil client adds a `--timestamp 2031-…` archive through its
  tunnel → the repo freezes, prune is refused, and the real archives
  survive.

## 3. Reindex erases tamper evidence (high)

`Op::Reindex` checks only `refuse_if_frozen`, then runs `clear_archives`.
A post-job tamper check is skipped when the job is cancelled or the daemon
shuts down. If that happened and a client had deleted archives, `msg
reindex` drops them from the index without a freeze. The next prune and
compact then make the delete permanent.

**Fix.** Reindex first runs `before_deleting` (the tamper-mode reconcile,
with R1 and R2), then rebuilds the index.

**Test.** An evil delete, cancel before the tamper check, then `msg
reindex` → the repo freezes and the index rows stay.

## 4. Auto-init replaces a vanished repo (high)

`init` treats "does not exist" as a new repo. It creates one and runs
`clear_archives`. The empty-volume guard covers only an empty local vault
root, and does nothing for remote vaults. So any of these quietly starts a
fresh, empty repo and erases the index that showed history existed:
- a deleted or moved repo dir, when the volume still has `lost+found` or
  other repos in it;
- a wrong remote `path`;
- a reset rsync.net account.

**Fix.** `AutoInit` refuses to *create* a repo that borg-cube has known: it
has index rows, or `target_state.last_success`. The run fails with
"<repo> had N archives and is gone: check the disk or vault; `msg init
<host> <vault>` starts a new repo". An explicit `msg init` still creates
the repo, and its log names how many archives were dropped from the index.

**Test.** Delete a local repo dir while `lost+found` is present, then
restart → the init run fails, the index is intact, and no new repo is
created.

## 5. Compaction ends the rollback window (high, needs your decision)

Borg 1 append-only works because a client's changes stay recoverable
(transaction rollback) **until a compact**. borg-cube compacts after every
session's prune, which for most hosts means hourly. Anything the tamper
check misses becomes permanent within the hour. Findings 1–2 were such
gaps, and there may be more.
- To check: whether a modified client can overwrite an existing chunk id
  through an append-only serve. That would corrupt old archives in a way
  only `--verify-data` sees. Testing it needs borg's Python API, from a
  venv in the scratchpad.

Compaction also rewrites segments, which is risky on faulty hardware (the
2026-12 RAM fault).

Options:
- **A (recommended):** split compact out of the session's prune. Prune
  still runs after each session. Compact gets its own per-vault
  `compact_schedule` (default monthly, the day after `verify_schedule`). A
  scheduled compact runs only if the last verify passed and nothing is
  frozen. This costs disk space for up to a month of deleted chunks.
- **B:** keep compacting after each prune, and accept the short window.

## 6. A failed check doesn't hold destructive work (medium)

When `check` or `verify` fails, the result is recorded and shown, but the
next session's prune and compact still run on the damaged repo. Compact
rewrites segments around the damage.

**Fix.** `before_deleting` also refuses while `last_check_ok == false` or
`last_verify_ok == false` ("repo failed its last check/verify; fix the
cause, then check again, or `msg repair`"). Backups continue. A passing
check clears a failed check. A failed verify is cleared only by a passing
verify, the same rule `check-failed` health already uses. Repair skips this
refusal, because it is the remedy, but keeps the tamper part.

## 7. A freeze depends on an unchecked DB write (medium)

`Daemon::freeze` only logs a DB error. `before_deleting` then re-reads the
state, so if the write failed, prune goes ahead. Fix: a tamper-mode
`reconcile` that freezes also returns `Err("repo frozen: …")`, so callers
stop whatever the DB says.

## 8. Two daemons on the same volumes (medium)

Startup runs `borg break-lock` on every local repo that has a lock, on the
grounds that "nothing of borg-cube's can be using it". The control-socket
check guards only one runtime tmpfs. A second container on the same
`/srv/borg`, a restart overlap, or a hand-run borg via `podman exec` would
have its live lock broken, and that can corrupt the repo.

**Fix.** At startup, take an exclusive `File::try_lock` (std, Rust 1.89+;
no new crate) on `/var/lib/borg-cube/daemon.lock`, and for a local vault
also on `<vault path>/.borg-cube.lock`. If either is held, refuse to start.
Keep the lock open for the daemon's lifetime.

## 9. Unfreeze from the web UI (low–medium, needs your decision)

Unfreeze accepts the deletion, and the next prune and compact make it
permanent. One stolen 7-day session cookie is enough to do it. Repair is
CLI-only for a similar reason (decision 55).

Options:
- **A (recommended):** make unfreeze CLI-only. The UI shows the banner and
  the command to run.
- **B:** keep it in the UI, but require a fresh passkey assertion.
- **C:** leave it as it is.

## 10. Shell quoting slips (low)

- `restore::into_new_dir` puts `dest` inside `echo "…"` with only `"`
  stripped. A `$(…)` or a backtick in `--to`, or in the client's `$HOME`,
  runs on the client. Only the CLI user or the client itself controls
  these values, and the command runs as the login user, so the impact is
  low. Fix: `printf '%s\n' <quoted>`, plus a unit test that runs the
  prelude in `sh` with a hostile path.
- `mount::recover`'s `pgrep -f` pattern puts the mount dir in a regex
  unescaped. Fix: escape regex metacharacters, or match with `pgrep -f -x`
  on the exact argv tail.

## 11. Login ceremony table DoS (low)

`/login/options` is public, and the Origin header is easy to forge outside
a browser. Each call adds a ceremony. At 1000 the table stops storing new
ones for 5 minutes, so real logins fail. Fix: when the table is full, evict
the oldest ceremony instead of refusing.

## 12. Open redirect via `back` (low)

`back` is accepted when it starts with `/` and not `//`, but browsers read
`/\evil.com` as `//evil.com`. Fix: also reject `\`, and add it to the
open-redirect test. (The route already needs a session and a matching
Origin.)

## 13. No storage quota (low, needs your decision)

A client can fill the vault disk, through its tunnel or by accident. That
stops every host's backups to that vault, and for a local vault it can fill
the disk the state DB is on. `borg serve --storage-quota` limits this. It
would be an optional per-vault `storage_quota = "500G"`, passed to
`serve_args`. Add it now, or leave it?

---

## Checked and fine

- **Secrets:**
  - never in argv: the client gets an `export` in the script on stdin, and
    the server's borg gets its environment;
  - not in run logs;
  - the SSH key is used where it is mounted, after a mode check.
- **SSH:**
  - `-F /dev/null`, `IdentitiesOnly`, no agent;
  - pinned `known_hosts` with per-name `HostKeyAlias` and
    `StrictHostKeyChecking=yes`;
  - the client never sees the remote vault's host or user.
- **The serve restriction:** append-only and the repo restriction are built
  only from the config (`serve_argv`); the client can't change them.
- **Sockets:** the job and control sockets are 0600 in a 0700 runtime dir,
  and the client dir is 0700.
- **Web:**
  - no XSS: minijinja autoescapes, and the JS uses `textContent`;
  - no CSRF: the server checks Origin, and the cookie is
    `SameSite=Strict`;
  - sessions are stored hashed;
  - the setup token is compared in constant time;
  - a log path is looked up by run id in the DB, so no path traversal;
  - archive names are shell-quoted everywhere.
- **Repair:** gated as decision 55 says.

## Progress

- **Step 1 (findings 7, 2, 3, 1): built and committed** (70236bf). Recorded as
  PLAN.md decisions 56–59. Unit tests cover the new checks. `m2.sh` adds
  three cases: `forgeborg` (a future-dated archive), `rekeyborg` (a changed
  key passphrase, recovered with `borg key import` of the saved copy), and
  a reindex after a cancelled `slowevilborg` create. All of m2 passes.
- **Step 2 (findings 4, 6, 8): built.** PLAN.md decisions 64–66. "Known"
  for finding 4 is archives in the index or a saved key (the key copy from
  step 1 covers repos with no archives yet). m2 adds prune and compact
  refused after a failed check; m10 adds the vanished remote repo across
  a restart and a second daemon on the same state volume and vault.
- **Step 2: committed** (fb5e7b7), tagged v0.1.5.
- **Step 3 (findings 5, 9): built.** Experiment (2026-12-16): a client
  with the passphrase *can* overwrite a chunk through `serve
  --append-only` (`Repository.put` supersedes the old PUT); the original
  stays in its old segment until compact; plain `check` passes and only
  `--verify-data` or a restore notices. So the compact runs in the same
  job as a passing verify, under the repo lock, instead of on its own
  schedule a day later (PLAN.md decision 60, which replaces
  `compact_schedule`). Unfreeze is gone from the web actions; the banner
  shows the command.
- **Step 4 (findings 10, 11, 12): built.** Restore's "not empty" message
  is printed with `printf '%s\n'` of a quoted string (unit test runs it in
  `sh` with a `$(…)`/backtick path); mount recovery escapes the mount dir
  for `pgrep`'s regex (`shell::ere_literal`, checked against `grep -E`);
  a full ceremony table evicts the oldest; `back` with a `\` goes to `/`.

## Order of work

Each step ends with `cargo fmt`, `cargo clippy -- -D warnings`, `cargo
test` and the affected integration scripts, and a PLAN.md update (new
decisions 56+, the "Tamper check" text, the README's recovery section).

1. **Tamper check hardening:** 7, then 2 (R1/R2), 3, 1 (key export and
   compare). These share `reconcile` and `before_deleting`. Add the
   evil-client cases to `m2.sh`.
2. **Repo lifecycle:** 4, 6, 8.
3. **Your decisions:** 5, 9, 13. For 5, I run the chunk-overwrite
   experiment first and report the result.
4. **Small fixes:** 10, 11, 12.

## Decisions (2026-12-15)

These go into PLAN.md as decisions 56+ when implementation starts.

1. **Compaction (5): A.** Compact gets its own per-vault `compact_schedule`
   (default monthly, after the verify). It runs only if the last verify
   passed and the repo isn't frozen. The session's prune no longer
   compacts.
2. **Unfreeze (9): A.** CLI-only. The UI shows the banner and the command.
3. **Storage quota (13):** not now.
4. **Key exports (1):** stored at `/var/lib/borg-cube/keys/<repo>.key`,
   **and** a new `msg key-export <host> [<vault>]` that prints the saved
   copy, for off-server safekeeping. It prints the saved copy rather than
   exporting again, because a fresh export could pick up a key a client
   has swapped in.
