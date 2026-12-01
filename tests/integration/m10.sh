#!/bin/bash
# M10 integration test: automatic repo creation, per-target schedules and
# restore to the client.
#
# Usage: tests/integration/m10.sh   (KEEP=1 leaves the containers running)
source "$(dirname "$0")/lib.sh"

build
machines a b
client_data 1

cat > "$work/etc/config.toml" <<EOT
[web]
origin = "http://localhost:8484"

[repos.a]
[repos.b]

[hosts.h]
repos       = ["a", "b"]
ssh         = { user = "me", host = "client", host_key = "$client_key" }
sources     = ["/home/me/data"]
schedule    = "0 0 1 1 *"         # due now (never backed up)…
schedules   = { b = "manual" }    # …but b only on request
probe_every = "5s"
EOT

EMPTY_REPOS_VOLUME=1 start_server
json() { msg "$@" --json; }

step "an empty repos volume (a disk that didn't mount) gets no new repos"
check "the inits refuse" wait_for 60 sh -c "podman exec bc-server borg-cube msg runs --json | grep -q '\"repo\":\"a\",\"kind\":\"init\"[^}]*may not be mounted'"
check "nothing was created" sh -c "! podman exec bc-server test -e /srv/borg/a"

step "new repos are created automatically"
x bc-server mkdir -p /srv/borg/lost+found
restart_server
check "after a restart, a and b are created, without msg init" \
  wait_for 60 sh -c "podman exec bc-server sh -c 'test -f /srv/borg/a/config && test -f /srv/borg/b/config'"
check "as init runs" sh -c "podman exec bc-server borg-cube msg runs --json | grep -q '\"repo\":\"b\",\"kind\":\"init\"'"

step "per-target schedules"
check "the scheduler backs up h → a" \
  wait_for 90 sh -c "podman exec bc-server borg-cube msg status --json | grep -q '\"repo\":\"a\",\"last_success\":[0-9]'"
check "idle" wait_idle 60
check "but not h → b (manual)" sh -c "! podman exec bc-server borg-cube msg runs --json | grep -q '\"host\":\"h\",\"repo\":\"b\"'"
check "status: b is not due" grep -q '"repo":"b","last_success":null,"running":null,"last_attempt":null,"last_error":null,"due":false' <<<"$(json status)"
check "msg run h b still works" sh -c 'podman exec bc-server borg-cube msg run h b --wait >/dev/null 2>&1; true'

step "a repo that goes missing"
check "idle" wait_idle 60
x bc-server rm -rf /srv/borg/b
msg run h b --wait >/dev/null 2>&1 || true
check "its backup fails, saying why" sh -c "podman exec bc-server borg-cube msg runs --json | grep -q 'run .borg-cube msg init b.'"
check "msg init makes a new one on purpose" \
  sh -c "podman exec bc-server borg-cube msg init b --wait >/dev/null && podman exec bc-server test -f /srv/borg/b/config"

step "restore to the client"
msg run h a --wait >/dev/null 2>&1 || true
wait_idle 60
arch=$(json archives a | grep -o '"name":"[^"]*' | tail -1 | cut -d'"' -f4)
rid=$(json restore h "$arch" | run_ids)   # no --repo: h's first repo, a
check "restore started ($rid)" test -n "$rid"
check "restore succeeded" wait_for 60 sh -c "podman exec bc-server borg-cube msg runs --json | grep -q '\"id\":\"$rid\"[^}]*\"status\":\"Succeeded'"
dest=$(msg log "$rid" | grep -o 'restored into h:[^ ]*' | cut -d: -f2-)
check "from h's first repo, into a fresh dir under ~/borg-cube-restore ($dest)" grep -q '^/home/me/borg-cube-restore/a-' <<<"$dest"
check "the files are there" sh -c "test \"\$(podman exec bc-client cat $dest/home/me/data/sub/hello.txt)\" = hello"
check "restore some paths with --to" sh -c "podman exec bc-server borg-cube msg restore h --repo a $arch /home/me/data/sub --to /home/me/only-sub --wait >/dev/null"
check "only those paths" sh -c "podman exec bc-client test -f /home/me/only-sub/home/me/data/sub/hello.txt && ! podman exec bc-client test -e /home/me/only-sub/home/me/data/file1"
if msg restore h --repo a "$arch" --to /home/me/only-sub --wait >/dev/null 2>&1; then bad "restored into a non-empty dir"; else ok "a non-empty destination is refused"; fi
check "--to must be absolute" sh -c "! podman exec bc-server borg-cube msg restore h --repo a $arch --to relative >/dev/null 2>&1"
check "idle" wait_idle 60
clean_both_ends "after restores"

finish M10
