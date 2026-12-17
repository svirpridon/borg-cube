#!/bin/bash
# M10 integration test: automatic repo creation, per-target schedules and
# restore to the client.
#
# Usage: tests/integration/m10.sh   (KEEP=1 leaves the containers running)
source "$(dirname "$0")/lib.sh"

build
machines h
client_data 1

cat > "$work/etc/config.toml" <<EOT
[web]
origin = "http://localhost:8484"

[vault.localhost]
path = "/srv/borg"
[vault.offsite]
user     = "borg"
path     = "/home/borg/repos"
host_key = "$offsite_key"

[backup.h]
vaults      = ["localhost", "offsite"]
user        = "me"
host        = "client"
host_key    = "$client_key"
sources     = ["/home/me/data"]
schedule    = "0 0 1 1 *"               # due now (never backed up)…
schedules   = { offsite = "manual" }    # …but offsite only on request
probe_every = "5s"
EOT

EMPTY_REPOS_VOLUME=1 start_server
json() { msg "$@" --json; }

step "an empty local vault (a disk that didn't mount) gets no new repos"
check "the local init refuses" wait_for 60 sh -c "podman exec bc-server borg-cube msg runs --json | grep -q '\"repo\":\"h@localhost\",\"kind\":\"init\"[^}]*may not be mounted'"
check "and says how to create it anyway" sh -c "podman exec bc-server borg-cube msg runs --json | grep -q 'run .borg-cube msg init h localhost.'"
check "nothing was created" sh -c "! podman exec bc-server test -e /srv/borg/h"
check "the remote one is created all the same" wait_for 60 x bc-offsite test -f /home/borg/repos/h/config

step "new repos are created automatically"
x bc-server mkdir -p /srv/borg/lost+found
restart_server
check "after a restart, it is created at <path>/<backup name>, without msg init" \
  wait_for 60 x bc-server test -f /srv/borg/h/config
check "as init runs" wait_for 30 sh -c "podman exec bc-server borg-cube msg runs --json | grep -q '\"repo\":\"h@localhost\",\"kind\":\"init\"[^}]*\"status\":\"Succeeded\"'"

step "one daemon per volume"
out=$(podman exec bc-server timeout 10 borg-cube daemon 2>&1) || true
check "a second daemon on the same state volume won't start" grep -q 'another borg-cube daemon holds /var/lib/borg-cube/daemon.lock' <<<"$out"
x bc-server sh -c 'mkdir -p /tmp/second/etc/borg-cube /tmp/second/run && cp /etc/borg-cube/config.toml /tmp/second/etc/borg-cube/ && cp -r /run/secrets /tmp/second/run/'
out=$(podman exec -e BORG_CUBE_ROOT=/tmp/second bc-server timeout 10 borg-cube daemon 2>&1) || true
check "nor one with its own state on the same local vault" grep -q 'another borg-cube daemon holds /srv/borg/.borg-cube.lock' <<<"$out"
check "the first one is still fine" sh -c 'podman exec bc-server borg-cube msg health >/dev/null'

step "per-target schedules"
check "the scheduler backs up h → localhost" \
  wait_for 90 sh -c "podman exec bc-server borg-cube msg status --json | grep -q '\"repo\":\"h@localhost\",\"vault\":\"localhost\",\"last_success\":[0-9]'"
check "idle" wait_idle 60
check "but not h → offsite (manual)" sh -c "! podman exec bc-server borg-cube msg runs --json | grep -q '\"host\":\"h\",\"repo\":\"h@offsite\",\"kind\":\"create\"'"
check "status: offsite is not due" grep -q '"repo":"h@offsite","vault":"offsite","last_success":null,"running":null,"last_attempt":null,"last_error":null,"due":false' <<<"$(json status)"
check "msg run h offsite still works" sh -c 'podman exec bc-server borg-cube msg run h offsite --wait >/dev/null'

step "a repo that goes missing"
check "idle" wait_idle 60
x bc-offsite rm -rf /home/borg/repos/h
msg run h offsite --wait >/dev/null 2>&1 || true
check "its backup fails, saying why" sh -c "podman exec bc-server borg-cube msg runs --json | grep -q 'run .borg-cube msg init h offsite.'"
restart_server
check "after a restart, the daemon doesn't make a new one" wait_for 60 sh -c "podman exec bc-server borg-cube msg runs --json | grep -q '\"repo\":\"h@offsite\",\"kind\":\"init\"[^}]*is gone from'"
check "nothing was created" sh -c "! podman exec bc-offsite test -e /home/borg/repos/h"
check "the index still has its archives" sh -c "podman exec bc-server borg-cube msg archives h offsite --json | grep -q '\"name\"'"
check "msg init makes a new one on purpose" \
  sh -c "podman exec bc-server borg-cube msg init h offsite --wait >/dev/null && podman exec bc-offsite test -f /home/borg/repos/h/config"
check "and drops the old repo's archives from the index" sh -c "podman exec bc-server borg-cube msg log \$(podman exec bc-server borg-cube msg runs --repo h@offsite -n 1 --json | grep -o '\"id\":\"[^\"]*\"' | head -1 | cut -d'\"' -f4) | grep -q 'dropped the [0-9]* archive'"
check "keeping the old key's copy aside" sh -c "podman exec bc-server sh -c 'ls /var/lib/borg-cube/keys/h@offsite.key.*' >/dev/null"

step "restore to the client"
msg run h localhost --wait >/dev/null 2>&1 || true
wait_idle 60
arch=$(json archives h localhost | grep -o '"name":"[^"]*' | tail -1 | cut -d'"' -f4)
rid=$(json restore h "$arch" | run_ids)   # no --vault: h's first, localhost
check "restore started ($rid)" test -n "$rid"
check "restore succeeded" wait_for 60 sh -c "podman exec bc-server borg-cube msg runs --json | grep -q '\"id\":\"$rid\"[^}]*\"status\":\"Succeeded'"
dest=$(msg log "$rid" | grep -o 'restored into h:[^ ]*' | cut -d: -f2-)
check "from h's first vault, into a fresh dir under ~/borg-cube-restore ($dest)" grep -q '^/home/me/borg-cube-restore/localhost-' <<<"$dest"
check "the files are there" sh -c "test \"\$(podman exec bc-client cat $dest/home/me/data/sub/hello.txt)\" = hello"
check "restore some paths with --to" sh -c "podman exec bc-server borg-cube msg restore h --vault localhost $arch /home/me/data/sub --to /home/me/only-sub --wait >/dev/null"
check "only those paths" sh -c "podman exec bc-client test -f /home/me/only-sub/home/me/data/sub/hello.txt && ! podman exec bc-client test -e /home/me/only-sub/home/me/data/file1"
if msg restore h --vault localhost "$arch" --to /home/me/only-sub --wait >/dev/null 2>&1; then bad "restored into a non-empty dir"; else ok "a non-empty destination is refused"; fi
check "--to must be absolute" sh -c "! podman exec bc-server borg-cube msg restore h --vault localhost $arch --to relative >/dev/null 2>&1"
check "idle" wait_idle 60
clean_both_ends "after restores"

finish M10
