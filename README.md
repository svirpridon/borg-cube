# borg-cube

Pull-style [borg](https://www.borgbackup.org/) backups. borg runs on the
machine being backed up, but the repositories and every credential stay on
the backup server: the client is reached over SSH and talks to a repo only
through a reverse-forwarded unix socket that exists for the length of one
job. Repos can live on the server or on a remote borg host (e.g. rsync.net)
that only the server can reach.

Status: early development. See [PLAN.md](PLAN.md) for the design and the
milestone list. M0 (tunnel proof) and M1 (daemon, `borg-cube msg run`,
teardown, graceful shutdown) are done.

## Development

```sh
mise install                      # rust, borg, socat (podman from your distro)
cargo test                        # unit tests
tests/integration/m1.sh           # server, client and offsite in podman
```

The client's sshd needs `AllowTcpForwarding remote` (or `yes`): OpenSSH
refuses reverse-forwarded unix sockets when it is `no`.
