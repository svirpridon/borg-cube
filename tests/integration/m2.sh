#!/bin/bash
# M2–M5 integration test: repo jobs, the archive index, the tamper freeze,
# locks, remote repos, the scheduler, hooks, live reload, health, and
# recovery after a hard kill.
#
# Checks PLAN.md "done when" for:
#   M2  retention applied; no lock collisions under concurrent triggers;
#       a client-side delete freezes the repo
#   M3  one session backs up to a local and an offsite repo; prune, check
#       and the tamper check work on the remote repo; a failing offsite
#       target doesn't affect the local one
#   M4  the archive rows match the repo after create and prune
#   M5  a due host is backed up as soon as it answers, without `msg run`
#
# Usage: tests/integration/m2.sh   (KEEP=1 leaves the containers running)
source "$(dirname "$0")/lib.sh"

build
machines laptop laptop-offsite
client_data 2

write_config() { # extra TOML appended
  cat > "$work/etc/config.toml.new" <<EOF
exclude = ["*.skip"]

[web]
origin = "http://localhost:8484"

[repos.laptop]
retention = { hourly = 2 }
[repos.laptop-offsite]
remote    = { user = "borg", host = "offsite", path = "/home/borg/repos/laptop", host_key = "$offsite_key" }
retention = { hourly = 2 }

[hosts.laptop]
repos       = ["laptop", "laptop-offsite"]
ssh         = { user = "me", host = "client", host_key = "$client_key" }
sources     = ["/home/me/data"]
schedule    = "0 0 1 1 *"           # yearly: due now only because it never succeeded
probe_every = "5s"
pre_hook    = ["sh", "-c", "date > /tmp/pre-hook-ran"]
post_hook   = ["sh", "-c", "date > /tmp/post-hook-ran"]
$1
EOF
  # editors save by rename; so do we (the daemon watches the directory's file)
  mv "$work/etc/config.toml.new" "$work/etc/config.toml"
}
write_config ""

start_server
check "health ok" sh -c 'podman exec bc-server borg-cube msg health >/dev/null'

json() { msg "$@" --json; }
status() { json status; }
count() { grep -o "$1" | wc -l; }

step "scheduler: a never-backed-up host is due at once; repos don't exist yet"
wait_for 30 sh -c "podman exec bc-server borg-cube msg runs --host laptop --json | grep -q '\"status\":\"Failed\"'"
runs=$(json runs --host laptop)
check "the first scheduled run failed with a hint to run msg init" \
  grep -q 'create it with `borg-cube msg init laptop`' <<<"$runs"

step "init"
check "init laptop" sh -c 'podman exec bc-server borg-cube msg init laptop --wait >/dev/null'
check "init laptop-offsite (remote, over the server's ssh)" sh -c 'podman exec bc-server borg-cube msg init laptop-offsite --wait >/dev/null'
if msg init laptop --wait >/dev/null 2>&1; then bad "a second init succeeded"; else ok "a second init fails"; fi

step "scheduler retries after probe_every and backs up both targets"
check "both targets succeed without msg run" \
  wait_for 60 sh -c "test \"\$(podman exec bc-server borg-cube msg status --json | grep -o '\"last_success\":[0-9]' | wc -l)\" = 2"
check "pre_hook ran on the client" x bc-client test -f /tmp/pre-hook-ran
check "post_hook ran on the client" x bc-client test -f /tmp/post-hook-ran
check "idle after the session's prunes" wait_idle 120
runs=$(json runs --host laptop)
check "a prune ran for each repo and succeeded" \
  test "$(count '"kind":"prune","started":[0-9]*,"ended":[0-9]*,"status":"Succeeded"' <<<"$runs")" = 2

index_matches() { # repo
  local n_index n_repo
  n_index=$(json archives "$1" | count '"id":')
  n_repo=$(server_borg "$1" list --short | grep -vc '\.checkpoint' || true)
  [[ $n_index == "$n_repo" ]]
}

step "archive index"
a=$(json archives laptop)
check "index has the archive with stats from create --json" grep -q '"stats":{"nfiles":[1-9]' <<<"$a"
check "index matches the local repo" index_matches laptop
check "index matches the remote repo" index_matches laptop-offsite

step "retention: three more backups, pruned to hourly = 2"
for _ in 1 2 3; do msg run laptop --wait >/dev/null 2>&1 || true; sleep 1; done
check "idle" wait_idle 120
for r in laptop laptop-offsite; do
  n=$(server_borg $r list --short | wc -l)
  check "$r: pruned to at most 2 archives (has $n)" test "$n" -le 2
  check "$r: index matches the repo after prune" index_matches $r
done

step "live reload: a compromised client (evilborg) joins"
write_config '
[hosts.evil]
repos        = ["laptop", "laptop-offsite"]
ssh          = { user = "me", host = "client", host_key = "'"$client_key"'" }
borg_command = ["evilborg"]
sources      = ["/home/me/data/sub"]
schedule     = "0 0 1 1 *"
'
check "config reloaded on save" wait_for 10 sh -c "podman logs bc-server 2>&1 | grep -q 'config reloaded'"
check "both repos frozen by the tamper check" \
  wait_for 90 sh -c "test \"\$(podman exec bc-server borg-cube msg status --json | grep -o '\"frozen\":{' | wc -l)\" = 2"
check "idle" wait_idle 120
st=$(status)
check "freeze reason names the archive and the client job" grep -q 'disappeared without borg-cube pruning them, found after create' <<<"$st"
runs=$(json runs --host evil)
check "evil's own prune was refused (frozen)" grep -q '"kind":"prune".*is frozen' <<<"$runs"
for op in prune compact check; do
  if msg $op laptop --wait >/dev/null 2>&1; then bad "$op ran on a frozen repo"; else ok "$op refused on a frozen repo"; fi
done
n_index=$(json archives laptop | count '"id":')
n_repo=$(server_borg laptop list --short | wc -l)
check "the deleted archive stays in the index as evidence ($n_index vs $n_repo)" test "$n_index" -gt "$n_repo"
msg status | grep -q 'FROZEN' && ok "msg status shows FROZEN" || bad "msg status shows FROZEN"

write_config ""
for r in laptop laptop-offsite; do
  check "unfreeze $r" sh -c "podman exec bc-server borg-cube msg unfreeze $r --wait >/dev/null"
  check "$r: index matches the repo after unfreeze" index_matches $r
done
check "prune works again" sh -c 'podman exec bc-server borg-cube msg prune laptop --wait >/dev/null'

step "locks: a check waits for a running create of the same repo"
write_config '
[hosts.slow]
repos        = ["laptop"]
ssh          = { user = "me", host = "client", host_key = "'"$client_key"'" }
borg_command = ["slowborg"]
sources      = ["/home/me/slowdata"]
schedule     = "manual"
'
wait_for 10 sh -c "podman exec bc-server borg-cube msg status --json | grep -q '\"name\":\"slow\"'"
x bc-client sh -c 'mkdir -p /home/me/slowdata && head -c 12000000 /dev/urandom > /home/me/slowdata/a && chown -R me:me /home/me/slowdata'
cid=$(json run slow | run_ids)
check "slow create running ($cid)" wait_for_create "$cid"
kid=$(json check laptop | run_ids)
if msg break-lock laptop >/dev/null 2>&1; then bad "break-lock allowed while busy"; else ok "break-lock refused while borg-cube uses the repo"; fi
check "check logs that it waits for the create" wait_for 10 sh -c "podman exec bc-server borg-cube msg log $kid | grep -q 'waiting for repo laptop (busy: create $cid'"
check "idle" wait_idle 180
c_end=$(json runs | grep -o "\"id\":\"$cid\"[^}]*\"ended\":[0-9]*" | grep -o '[0-9]*$')
k_start=$(json runs | grep -o "\"id\":\"$kid\"[^}]*\"started\":[0-9]*" | grep -o '[0-9]*$')
check "check started ($k_start) after the create ended ($c_end)" test "$k_start" -ge "$c_end"
check "both succeeded" sh -c "test \"\$(podman exec bc-server borg-cube msg runs -n 6 --json | grep -E -o '\"id\":\"($cid|$kid)\"[^}]*\"status\":\"Succeeded(WithWarnings)?\"' | wc -l)\" = 2"
check "break-lock works when idle" sh -c 'podman exec bc-server borg-cube msg break-lock laptop --wait >/dev/null'
clean_both_ends "after locks"

step "remote repo: check and reindex"
check "check laptop-offsite" sh -c 'podman exec bc-server borg-cube msg check laptop-offsite --wait >/dev/null'
check "status shows the check passed" sh -c "podman exec bc-server borg-cube msg status --json | grep -q '\"name\":\"laptop-offsite\"[^}]*\"last_check_ok\":true'"
check "reindex all" sh -c 'podman exec bc-server borg-cube msg reindex --wait >/dev/null'
check "reindex filled in hostnames" grep -q '"hostname":"client"' <<<"$(json archives laptop-offsite)"
for r in laptop laptop-offsite; do check "$r: index matches the repo after reindex" index_matches $r; done

step "a failing offsite target doesn't affect the local one"
podman stop -t 0 bc-offsite >/dev/null
if msg run laptop --wait >/dev/null 2>&1; then bad "run succeeded with the offsite down"; else ok "run reports a failure"; fi
r=$(json runs --host laptop -n 4)
check "local target succeeded" grep -q '"repo":"laptop","kind":"create","started":[0-9]*,"ended":[0-9]*,"status":"Succeeded' <<<"$r"
check "offsite target failed" grep -q '"repo":"laptop-offsite","kind":"create","started":[0-9]*,"ended":[0-9]*,"status":"Failed' <<<"$r"
podman start bc-offsite >/dev/null
wait_idle 120 || true

step "health"
x bc-server pkill -USR1 -x borg-cube
if msg health >/dev/null 2>&1; then bad "health passed with the scheduler stalled"; else ok "health fails with the scheduler stalled"; fi
x bc-server pkill -USR2 -x borg-cube
check "health passes again" sh -c 'podman exec bc-server borg-cube msg health >/dev/null'

step "SIGKILL mid-create, then restart"
x bc-client sh -c 'head -c 12000000 /dev/urandom > /home/me/slowdata/b && chown me:me /home/me/slowdata/b'
kid=$(json run slow | run_ids)
check "slow create running ($kid)" wait_for_create "$kid"
sleep 2
check "a borg lock is held in the local repo" x bc-server test -e /srv/borg/laptop/lock.exclusive
nruns=$(json runs -n 1000 | count '"id":')
podman kill -s KILL bc-server >/dev/null
podman wait bc-server >/dev/null 2>&1 || true
podman start bc-server >/dev/null
wait_server
check "the killed run is marked Interrupted" sh -c "podman exec bc-server borg-cube msg runs --json | grep -q '\"id\":\"$kid\"[^}]*\"status\":\"Interrupted\"'"
check "run history survived the restart" test "$(json runs -n 1000 | count '"id":')" -ge "$nruns"
check "the stale borg lock was cleared at startup" sh -c "podman logs bc-server 2>&1 | grep -q 'cleared a stale borg lock'"
check "the next backup succeeds" sh -c 'podman exec bc-server borg-cube msg run laptop laptop --wait >/dev/null'

finish "M2-M5"
