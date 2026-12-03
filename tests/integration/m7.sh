#!/bin/bash
# M7 integration test: client mounts in all three login modes.
#
# Checks PLAN.md M7 "done when": a mount shows the archive on the client
# in all three login modes; unmount, timeout, a dropped link and daemon
# shutdown each leave no mount, socket or dir behind; a create waits
# while the repo is mounted.
#
# Usage: tests/integration/m7.sh   (KEEP=1 leaves the containers running)
source "$(dirname "$0")/lib.sh"

build
machines laptop rootbox sudobox
client_data 1

sudo_borg='["sudo", "--preserve-env=BORG_PASSPHRASE,BORG_RSH,BORG_REPO", "borg"]'
cat > "$work/etc/config.toml" <<EOT
[web]
origin = "http://localhost:8484"

[vault.localhost]
path = "/srv/borg"

[backup.laptop]                   # plain user
vaults   = ["localhost"]
user     = "me"
host     = "client"
host_key = "$client_key"
sources  = ["/home/me/data"]
schedule = "manual"

[backup.rootbox]                  # root
vaults   = ["localhost"]
user     = "root"
host     = "client"
host_key = "$client_key"
sources  = ["/home/me/data"]
schedule = "manual"

[backup.sudobox]                  # user + sudo
vaults       = ["localhost"]
user         = "backup"
host         = "client"
host_key     = "$client_key"
borg_command = $sudo_borg
sources      = ["/home/me/data"]
schedule     = "manual"
EOT

start_server
json() { msg "$@" --json; }

step "init and back up in all three login modes"
for h in laptop rootbox sudobox; do
  check "init $h" sh -c "podman exec bc-server borg-cube msg init $h --wait >/dev/null"
done
msg run laptop --wait >/dev/null 2>&1 || true
check "plain user: succeeded with warnings (an unreadable file)" \
  sh -c "podman exec bc-server borg-cube msg runs --host laptop --json | grep -q '\"kind\":\"create\"[^}]*\"status\":\"SucceededWithWarnings\"'"
for h in rootbox sudobox; do
  check "$h: backup succeeded with no warnings (reads everything)" sh -c "podman exec bc-server borg-cube msg run $h --wait >/dev/null"
done
check "idle" wait_idle 120

archive_of() { json archives "$1" | grep -o '"name":"[^"]*' | head -1 | cut -d'"' -f4; }

step "plain user: mount the repo; a create waits for it"
out=$(json mount laptop)
path=$(grep -o '"client_path":"[^"]*' <<<"$out" | cut -d'"' -f4)
check "mount returns the client path ($path)" test "$path" = /home/me/borg-cube/localhost
a=$(archive_of laptop)
check "files readable at the mount point" \
  sh -c "test \"\$(podman exec -u me bc-client cat $path/$a/home/me/data/sub/hello.txt)\" = hello"
check "another local user can't read the mount" sh -c "! podman exec -u other bc-client ls $path >/dev/null 2>&1"
check "msg mounts lists it" grep -q '"mounted":true' <<<"$(json mounts)"
check "borg's own repo lock while mounted: $(x bc-server sh -c 'test -e /srv/borg/laptop/lock.exclusive && echo held || echo none')" true
cid=$(json run laptop | run_ids)
check "a create waits while the repo is mounted" \
  wait_for 20 sh -c "podman exec bc-server borg-cube msg log $cid | grep -q 'waiting for repo laptop@localhost (busy: mount'"
check "unmount" sh -c 'podman exec bc-server borg-cube msg unmount laptop >/dev/null'
check "no mounts left" grep -q '"Mounts":\[\]' <<<"$(json mounts)"
check "mount dir removed" sh -c "! podman exec bc-client test -e $path"
check "the waiting create then succeeds" wait_for 60 sh -c "podman exec bc-server borg-cube msg runs --json | grep -q '\"id\":\"$cid\"[^}]*\"status\":\"Succeeded'"
check "idle" wait_idle 120
clean_both_ends "after unmount"

step "user + sudo: mount one archive, extend, unmount"
a=$(archive_of sudobox)
out=$(json mount sudobox "$a")
path=$(grep -o '"client_path":"[^"]*' <<<"$out" | cut -d'"' -f4)
check "mounted at $path" test "$path" = /home/backup/borg-cube/localhost
check "the login user reads the root-owned mount (allow_other)" \
  sh -c "test \"\$(podman exec -u backup bc-client cat $path/home/me/data/sub/hello.txt)\" = hello"
check "file permissions still apply inside it (default_permissions)" \
  sh -c "! podman exec -u backup bc-client cat $path/home/me/data/root-only >/dev/null 2>&1"
check "root on the client reads everything" \
  sh -c "test \"\$(podman exec bc-client cat $path/home/me/data/root-only)\" = secret"
check "another local user can't reach the mount" sh -c "! podman exec -u other bc-client ls $path >/dev/null 2>&1"
e1=$(json mounts | grep -o '"expires_at":[0-9]*' | cut -d: -f2)
json extend sudobox --for 1h >/dev/null
e2=$(json mounts | grep -o '"expires_at":[0-9]*' | cut -d: -f2)
check "extend adds an hour ($e1 -> $e2)" test "$((e2 - e1))" = 3600
check "unmount" sh -c 'podman exec bc-server borg-cube msg unmount sudobox >/dev/null'
check "idle" wait_idle 60
clean_both_ends "after sudo unmount"

step "root: mount_max reached"
out=$(json mount rootbox --for 4s)
path=$(grep -o '"client_path":"[^"]*' <<<"$out" | cut -d'"' -f4)
check "mounted at $path" test "$path" = /root/borg-cube/localhost
check "unmounted after 4s" wait_for 40 sh -c "podman exec bc-server borg-cube msg mounts --json | grep -q '\"Mounts\":\[\]'"
check "idle" wait_idle 60
check "run says mount_max reached" sh -c "podman exec bc-server borg-cube msg runs --host rootbox --json | grep -q '\"kind\":\"mount\"[^}]*\"status\":\"Succeeded\"[^}]*mount_max reached'"
check "mount dir removed" sh -c "! podman exec bc-client test -e $path"
clean_both_ends "after timeout"

step "dropped link"
out=$(json mount laptop)
check "mounted" grep -q '"mounted":true' <<<"$out"
mrun=$(grep -o '"run":"[^"]*' <<<"$out" | cut -d'"' -f4)
x bc-server pkill -KILL -f "ctl-$mrun( |\$)"
check "mount ends" wait_for 60 sh -c "podman exec bc-server borg-cube msg mounts --json | grep -q '\"Mounts\":\[\]'"
check "idle" wait_idle 60
check "run marked Interrupted (link lost)" sh -c "podman exec bc-server borg-cube msg runs --host laptop -n 1 --json | grep -q '\"status\":\"Interrupted\".*connection to the client was lost'"
check "mount dir removed" sh -c "! podman exec bc-client test -e /home/me/borg-cube/localhost"
clean_both_ends "after a dropped link"

step "unmounted outside borg-cube"
out=$(json mount laptop)
check "mounted" grep -q '"mounted":true' <<<"$out"
x bc-client umount /home/me/borg-cube/localhost
check "mount ends" wait_for 60 sh -c "podman exec bc-server borg-cube msg mounts --json | grep -q '\"Mounts\":\[\]'"
check "idle" wait_idle 60
check "run Succeeded, not failed" sh -c "podman exec bc-server borg-cube msg runs --host laptop -n 1 --json | grep -q '\"kind\":\"mount\"[^}]*\"status\":\"Succeeded\"[^}]*unmounted outside borg-cube'"
check "mount dir removed" sh -c "! podman exec bc-client test -e /home/me/borg-cube/localhost"
clean_both_ends "after an outside unmount"

step "daemon shutdown while mounted"
out=$(json mount laptop)
check "mounted" grep -q '"mounted":true' <<<"$out"
podman stop -t 60 bc-server >/dev/null
check "daemon exited 0" test "$(podman inspect bc-server --format '{{.State.ExitCode}}')" = 0
check "mount run marked Interrupted" sh -c "podman logs bc-server 2>&1 | grep -q 'kind=mount status=Interrupted'"
check "mount dir removed" sh -c "! podman exec bc-client test -e /home/me/borg-cube/localhost"
clean_both_ends "after shutdown" server-stopped

finish M7
