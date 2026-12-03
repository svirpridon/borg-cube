#!/bin/bash
# M1 integration test: the real borg-cube daemon in a server container,
# backing up a client container into a local repo and an offsite repo.
#
# Checks PLAN.md M1 "done when":
#   - a backup works (local + offsite, one session), plain-user warnings
#   - `msg cancel` mid-run cleans up on both ends
#   - SIGTERM (podman stop) mid-run cleans up on both ends, exit 0
#   - a wrong host key refuses to connect
#   - no passphrase in any command line on any machine
#
# Usage: tests/integration/m1.sh   (builds the musl binary first)
#        KEEP=1 to leave containers running.
source "$(dirname "$0")/lib.sh"

build
machines laptop slow badkey
client_data 64

cat > "$work/etc/config.toml" <<EOF
exclude = ["*.skip"]

[web]
origin = "http://localhost:8484"

[vault.localhost]
path = "/srv/borg"
[vault.offsite]
user     = "borg"
path     = "/home/borg/repos"
host_key = "$offsite_key"

[backup.laptop]
vaults   = ["localhost", "offsite"]
user     = "me"
host     = "client"
host_key = "$client_key"
sources  = ["/home/me/data"]
exclude  = ["*.tmp"]
schedule = "manual"

[backup.slow]
vaults       = ["localhost"]
user         = "me"
host         = "client"
host_key     = "$client_key"
borg_command = ["slowborg"]
sources      = ["/home/me/data"]
schedule     = "manual"

[backup.badkey]                   # the offsite machine's key: must be refused
vaults   = ["localhost"]
user     = "me"
host     = "client"
host_key = "$offsite_key"
sources  = ["/home/me/data"]
schedule = "manual"
EOF

start_server
v=$(msg version --json)
ver=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
check "version --json has the daemon's version ($ver) and build" grep -q "\"version\":\"$ver (dev)\"" <<<"$v"
check "the socket speaks one line of JSON" sh -c \
  "printf '%s\n' '\"Status\"' | podman exec -i bc-server socat - UNIX-CONNECT:/run/borg-cube/control.sock | grep -q '^{\"Ok\":{\"Status\"'"
check "validate --print shows resolved defaults" sh -c "podman exec bc-server borg-cube validate --print | grep -q 'probe_every = \"15m\"'"

step "init repos (msg init)"
for r in "laptop localhost" "slow localhost" "laptop offsite"; do
  check "init $r" sh -c "podman exec bc-server borg-cube msg init $r --wait >/dev/null"
done

step "start process watchers"
for n in "${names[@]}"; do podman exec -d "$n" sh /test/watch.sh /watch >/dev/null; done
podman exec -d -u me bc-client sh /test/watch.sh /home/me/.watch --environ >/dev/null
ok "sampling /proc on all three"

step "backup: msg run laptop --wait (local + offsite in one session)"
if out=$(msg run laptop --wait 2>&1); then ok "run exited 0"; else bad "run exited non-zero"; fi
sed 's/^/    /' <<<"$out" | grep -v '^\s*$' | tail -12
wait_idle
runs=$(msg runs --host laptop --json)
check "two creates, both succeeded with warnings (unreadable file)" \
  test "$(grep -o '"kind":"create","started":[0-9]*,"ended":[0-9]*,"status":"SucceededWithWarnings"' <<<"$runs" | wc -l)" = 2
files=$(server_borg laptop@localhost 'list --short ::$(borg list --short --last 1)')
check "local archive has the client's files" grep -q 'sub/hello.txt' <<<"$files"
check "global exclude applied (*.skip)" bash -c "! grep -q junk.skip <<<'$files'"
check "host exclude applied (*.tmp)" bash -c "! grep -q x.tmp <<<'$files'"
check "archive is named after the host" grep -q '^laptop-' <<<"$(server_borg laptop@localhost list --short)"
n2=$(server_borg laptop@offsite list --short | wc -l)
check "offsite repo has an archive" test "$n2" -ge 1
check "status shows last success for both targets" \
  test "$(msg status --json | grep -o '"last_success":[0-9]' | wc -l)" = 2

step "wrong host key"
if msg run badkey --wait >/dev/null 2>&1; then bad "run with a wrong host key succeeded"; else ok "run failed"; fi
check "error names the host key mismatch" sh -c "podman exec bc-server borg-cube msg runs --host badkey --json | grep -q 'host key mismatch for borg-cube.backup.badkey'"

step "cancel mid-run"
id=$(msg run slow --json | grep -o '"runs":\["[^"]*' | cut -d'"' -f4)
check "slow run started ($id)" test -n "$id"
check "create is running" wait_for_create "$id"
sleep 3
d=$(x bc-client sh -c 'ls -d /tmp/borg-cube.* | head -1')
check "the job dir is private (0700)" test "$(x bc-client stat -c %a "$d")" = 700
check "another local user can't reach the socket" sh -c "! podman exec -u other bc-client socat - UNIX-CONNECT:$d/s.sock </dev/null >/dev/null 2>&1"
check "cancel accepted" sh -c "podman exec bc-server borg-cube msg cancel $id >/dev/null"
msg log "$id" -f >/dev/null 2>&1 || true
info=$(msg runs --host slow --json)
check "run marked Cancelled" grep -q '"status":"Cancelled"' <<<"$info"
check "log shows SIGINT sent to borg" sh -c "podman exec bc-server borg-cube msg log $id | grep -q 'sending SIGINT'"
check "log shows teardown" sh -c "podman exec bc-server borg-cube msg log $id | grep -q 'teardown done'"
clean_both_ends "after cancel"

step "no passphrase in any command line; client env as expected"
for n in "${names[@]}"; do x "$n" touch /watch/stop; done
x -u me bc-client touch /home/me/.watch/stop
sleep 0.5
for n in "${names[@]}"; do podman cp "$n:/watch/cmdline" "$work/$n.cmdline"; done
podman cp bc-client:/home/me/.watch/environ "$work/client.environ"
x bc-client rm -rf /home/me/.watch
for f in "$work"/secrets/borg-cube-passphrase-*; do cat "$f"; echo; done | grep . > "$work/passes"
for n in "${names[@]}"; do
  check "$n: no passphrase in argv ($(wc -l < "$work/$n.cmdline") samples)" bash -c "! grep -qF -f '$work/passes' '$work/$n.cmdline'"
done
podman exec bc-server sh -c 'cat /var/lib/borg-cube/logs/*.log' > "$work/runlogs"
check "run logs show the commands run" grep -q 'client\$ borg create' "$work/runlogs"
check "no passphrase in any run log" bash -c "! grep -qF -f '$work/passes' '$work/runlogs'"
check "watcher saw BORG_PASSPHRASE in the client borg's env" grep -q '^BORG_PASSPHRASE=' "$work/client.environ"
check "client never saw the offsite hostname" bash -c "! grep -qi offsite '$work/client.environ' '$work/bc-client.cmdline'"
check "no private key on the client" bash -c "test -z \"\$(podman exec bc-client sh -c 'grep -rl \"PRIVATE KEY\" /home /root /tmp 2>/dev/null')\""

step "delete runs (msg delete-runs)"
if msg run laptop --wait >/dev/null 2>&1; then ok "second backup of laptop"; else bad "second backup of laptop failed"; fi
ids=$(msg runs --host laptop --repo laptop@localhost --json | grep -o '"id":"[^"]*","host":"laptop","repo":"laptop@localhost","kind":"create"' | cut -d'"' -f4)
newest=$(head -1 <<<"$ids"); older=$(sed -n 2p <<<"$ids")
check "two laptop → laptop creates ($older, $newest)" test -n "$older"
check "the newest is kept" sh -c "! podman exec bc-server borg-cube msg delete-runs $newest 2>&1 >/dev/null"
check "an older one is deleted" sh -c "podman exec bc-server borg-cube msg delete-runs $older >/dev/null"
check "gone from the run list" sh -c "! podman exec bc-server borg-cube msg runs -n 100 --json | grep -q '\"id\":\"$older\"'"
check "its log is gone" sh -c "! podman exec bc-server test -e /var/lib/borg-cube/logs/$older.log"
check "the newest run's log is still there" podman exec bc-server test -e "/var/lib/borg-cube/logs/$newest.log"

step "SIGTERM (podman stop) mid-run"
id=$(msg run slow --json | grep -o '"runs":\["[^"]*' | cut -d'"' -f4)
check "create is running ($id)" wait_for_create "$id"
sleep 3
t0=$(date +%s)
podman stop -t 60 bc-server >/dev/null
t1=$(date +%s)
code=$(podman inspect bc-server --format '{{.State.ExitCode}}')
check "daemon exited 0 (took $((t1 - t0))s)" test "$code" = 0
logs=$(podman logs bc-server 2>&1)
check "daemon logged shutdown complete" grep -q 'shutdown complete' <<<"$logs"
check "run marked Interrupted" grep -q "run=\"$id\".*status=Interrupted" <<<"$logs"
clean_both_ends "after SIGTERM" server-stopped

finish M1
