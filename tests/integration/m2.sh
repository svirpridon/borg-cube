#!/bin/bash
# M2–M5 integration test: repo jobs, the archive index, the tamper freeze,
# locks, remote repos, the scheduler, hooks, a restart with a new host, health, and
# recovery after a hard kill.
#
# Checks PLAN.md "done when" for:
#   M2  retention applied; no lock collisions under concurrent triggers;
#       a client-side delete freezes the repo
#   M3  one session backs up to a local and an offsite repo; prune, check,
#       verify and the tamper check work on the remote repo; a failing offsite
#       target doesn't affect the local one
#   M4  the archive rows match the repo after create and prune
#   M5  a due host is backed up as soon as it answers, without `msg run`
#
# Usage: tests/integration/m2.sh   (KEEP=1 leaves the containers running)
source "$(dirname "$0")/lib.sh"

build
machines laptop slow
client_data 2

# laptop's borg_command is $LAPTOP_BORG (default borg).
write_config() { # extra TOML appended
  cat > "$work/etc/config.toml.new" <<EOF
exclude = ["*.skip"]

[web]
origin = "http://localhost:8484"

[vault.localhost]
path      = "/srv/borg"
retention = { hourly = 2 }
[vault.offsite]
user      = "borg"
path      = "/home/borg/repos"
host_key  = "$offsite_key"
retention = { hourly = 2 }

[backup.laptop]
vaults       = ["localhost", "offsite"]
user         = "me"
host         = "client"
host_key     = "$client_key"
borg_command = ["${LAPTOP_BORG:-borg}"]
sources      = ["/home/me/data"]
schedule    = "0 0 1 1 *"           # yearly: due now only because it never succeeded
probe_every = "5s"
pre_hook    = ["sh", "-c", "date > /tmp/pre-hook-ran"]
post_hook   = ["sh", "-c", "date > /tmp/post-hook-ran"]
$1
EOF
  mv "$work/etc/config.toml.new" "$work/etc/config.toml"
}
write_config ""

start_server
check "health ok" sh -c 'podman exec bc-server borg-cube msg health >/dev/null'

json() { msg "$@" --json; }
status() { json status; }
count() { grep -o "$1" | wc -l; }

step "init: new repos are created on start"
check "laptop@localhost and laptop@offsite (remote, over the server's ssh) are created" \
  wait_for 60 sh -c "podman exec bc-server borg-cube msg runs --json | grep -o '\"repo\":\"[^\"]*\",\"kind\":\"init\"[^}]*\"status\":\"Succeeded' | grep -c . | grep -qx 2"
check "msg init on an existing repo adopts it" \
  sh -c "podman exec bc-server borg-cube msg init laptop --wait >/dev/null && podman exec bc-server borg-cube msg log \$(podman exec bc-server borg-cube msg runs --json | grep -o '\"id\":\"[^\"]*\",\"host\":\"laptop\",\"repo\":\"laptop@localhost\",\"kind\":\"init\"' | head -1 | cut -d'\"' -f4) | grep -q 'already exists'"

step "scheduler retries after probe_every and backs up both targets"
check "both targets succeed without msg run" \
  wait_for 60 sh -c "test \"\$(podman exec bc-server borg-cube msg status --json | grep -o '\"last_success\":[0-9]' | wc -l)\" = 2"
check "pre_hook ran on the client" x bc-client test -f /tmp/pre-hook-ran
check "post_hook ran on the client" x bc-client test -f /tmp/post-hook-ran
check "idle after the session's prunes" wait_idle 120
runs=$(json runs --host laptop)
check "a prune ran for each repo and succeeded" \
  test "$(count '"kind":"prune","started":[0-9]*,"ended":[0-9]*,"status":"Succeeded"' <<<"$runs")" = 2

index_matches() { # repo id
  local n_index n_repo
  n_index=$(json archives "${1%@*}" "${1#*@}" | count '"id":')
  n_repo=$(server_borg "$1" list --short | grep -vc '\.checkpoint' || true)
  [[ $n_index == "$n_repo" ]]
}

step "archive index"
a=$(json archives laptop)
check "index has the archive with stats from create --json" grep -q '"stats":{"nfiles":[1-9]' <<<"$a"
check "index matches the local repo" index_matches laptop@localhost
check "index matches the remote repo" index_matches laptop@offsite

step "retention: three more backups, pruned to hourly = 2"
for _ in 1 2 3; do msg run laptop --wait >/dev/null 2>&1 || true; sleep 1; done
check "idle" wait_idle 120
for r in laptop@localhost laptop@offsite; do
  n=$(server_borg $r list --short | wc -l)
  check "$r: pruned to at most 2 archives (has $n)" test "$n" -le 2
  check "$r: index matches the repo after prune" index_matches $r
done

step "the client is compromised (evilborg deletes an archive through the tunnel)"
LAPTOP_BORG=evilborg write_config ""
restart_server
msg run laptop --wait >/dev/null 2>&1 || true
check "both repos frozen by the tamper check" \
  wait_for 90 sh -c "test \"\$(podman exec bc-server borg-cube msg status --json | grep -o '\"frozen\":{' | wc -l)\" = 2"
check "idle" wait_idle 120
st=$(status)
check "freeze reason names the archive and the client job" grep -q 'disappeared without borg-cube pruning them, found after create' <<<"$st"
runs=$(json runs --host laptop -n 4)
check "the session's prune was refused (frozen)" grep -q '"kind":"prune".*is frozen' <<<"$runs"
for op in prune compact check; do
  if msg $op laptop --wait >/dev/null 2>&1; then bad "$op ran on a frozen repo"; else ok "$op refused on a frozen repo"; fi
done
n_index=$(json archives laptop | count '"id":')
n_repo=$(server_borg laptop@localhost list --short | wc -l)
check "the deleted archive stays in the index as evidence ($n_index vs $n_repo)" test "$n_index" -gt "$n_repo"
check "msg status shows FROZEN" grep -q 'FROZEN' <<<"$(msg status)"

write_config ""   # the client is clean again
restart_server
for r in laptop@localhost laptop@offsite; do
  check "unfreeze $r" sh -c "podman exec bc-server borg-cube msg unfreeze ${r%@*} ${r#*@} --wait >/dev/null"
  check "$r: index matches the repo after unfreeze" index_matches $r
done
check "prune works again" sh -c 'podman exec bc-server borg-cube msg prune laptop --wait >/dev/null'

quiet() { "$@" >/dev/null 2>&1; }
frozen() { # repo id
  sh -c "podman exec bc-server borg-cube msg status --json | grep -q '\"name\":\"$1\"[^{}]*\"frozen\":{'"
}
both_frozen() {
  wait_for 90 sh -c "test \"\$(podman exec bc-server borg-cube msg status --json | grep -o '\"frozen\":{' | wc -l)\" = 2"
}

step "the client is compromised (forgeborg adds a future-dated archive)"
LAPTOP_BORG=forgeborg write_config ""
restart_server
n_real=$(server_borg laptop@localhost list --short | grep -vc 2031 || true)
msg run laptop --wait >/dev/null 2>&1 || true
check "both repos frozen by the tamper check" both_frozen
check "idle" wait_idle 120
st=$(status)
check "freeze reason: an archive no backup reported" grep -q 'appeared that no borg-cube backup reported making' <<<"$st"
check "freeze reason: an archive dated in the future" grep -q 'are dated in the future' <<<"$st"
if msg prune laptop --wait >/dev/null 2>&1; then bad "prune ran with a forged archive"; else ok "prune refused"; fi
check "the real archives are all still there" \
  test "$(server_borg laptop@localhost list --short | grep -vc 2031 || true)" -ge "$n_real"
check "the forged archive is not in the index" sh -c "! podman exec bc-server borg-cube msg archives laptop | grep -q 2031"
write_config ""
restart_server
for r in laptop@localhost laptop@offsite; do
  check "$r: delete the forged archive by hand" quiet server_borg $r delete ::laptop-2031-01-01T00:00:00
  check "unfreeze $r" sh -c "podman exec bc-server borg-cube msg unfreeze ${r%@*} ${r#*@} --wait >/dev/null"
done

step "the client is compromised (rekeyborg changes the key's passphrase)"
for r in laptop@localhost laptop@offsite; do
  check "$r: borg-cube kept a copy of the key" x bc-server test -s "/var/lib/borg-cube/keys/$r.key"
  check "$r: msg key-export prints it" sh -c "test \"\$(podman exec bc-server borg-cube msg key-export ${r%@*} ${r#*@})\" = \"\$(podman exec bc-server cat /var/lib/borg-cube/keys/$r.key)\""
done
check "the kept keys are private" sh -c "test \"\$(podman exec bc-server stat -c %a /var/lib/borg-cube/keys /var/lib/borg-cube/keys/laptop@localhost.key | tr '\n' ' ')\" = '700 600 '"
LAPTOP_BORG=rekeyborg write_config ""
restart_server
msg run laptop --wait >/dev/null 2>&1 || true
check "both repos frozen by the key check" both_frozen
check "idle" wait_idle 120
check "freeze reason: the key changed" grep -q "the repo's key changed" <<<"$(status)"
if server_borg laptop@localhost list >/dev/null 2>&1; then bad "the repo still opens with the server's passphrase"; else ok "the server is locked out of the repo"; fi
write_config ""
restart_server
for r in laptop@localhost laptop@offsite; do
  check "$r: borg key import puts the kept key back" quiet server_borg $r key import '$BORG_REPO' "/var/lib/borg-cube/keys/$r.key"
  check "$r: the repo opens again" quiet server_borg $r list
  check "unfreeze $r" sh -c "podman exec bc-server borg-cube msg unfreeze ${r%@*} ${r#*@} --wait >/dev/null"
done
check "backups work again" sh -c 'podman exec bc-server borg-cube msg run laptop --wait >/dev/null'

step "reindex after a tamper check that a cancel skipped"
LAPTOP_BORG=slowevilborg write_config ""
restart_server
x bc-client sh -c 'head -c 20000000 /dev/urandom > /home/me/data/big && chown me:me /home/me/data/big'
cid=$(json run laptop localhost | run_ids)
check "slowevilborg create running ($cid)" wait_for_create "$cid"
sleep 4
msg cancel "$cid" >/dev/null
check "idle" wait_idle 120
check "the cancel skipped the tamper check" sh -c "podman exec bc-server borg-cube msg log $cid | grep -q 'tamper check skipped'"
if frozen laptop@localhost; then bad "frozen before the reindex"; else ok "not frozen yet"; fi
write_config ""
restart_server
x bc-client rm -f /home/me/data/big
if msg reindex laptop localhost --wait >/dev/null 2>&1; then bad "reindex ran over the deletion"; else ok "reindex refused"; fi
check "reindex froze the repo" frozen laptop@localhost
check "freeze reason names the reindex" grep -q 'disappeared without borg-cube pruning them, found after reindex' <<<"$(status)"
n_index=$(json archives laptop | count '"id":')
n_repo=$(server_borg laptop@localhost list --short | grep -vc '\.checkpoint' || true)
check "the deleted archive stays in the index ($n_index vs $n_repo)" test "$n_index" -gt "$n_repo"
check "unfreeze laptop@localhost" sh -c 'podman exec bc-server borg-cube msg unfreeze laptop localhost --wait >/dev/null'

step "locks: a check waits for a running create of the same repo"
write_config '
[backup.slow]
vaults       = ["localhost"]
user         = "me"
host         = "client"
host_key     = "'"$client_key"'"
borg_command = ["slowborg"]
sources      = ["/home/me/slowdata"]
schedule     = "manual"
'
restart_server
check "slow is configured" sh -c "podman exec bc-server borg-cube msg status --json | grep -q '\"name\":\"slow\"'"
check "slow's repo is created on start" wait_for 60 x bc-server test -f /srv/borg/slow/config
x bc-client sh -c 'mkdir -p /home/me/slowdata && head -c 12000000 /dev/urandom > /home/me/slowdata/a && chown -R me:me /home/me/slowdata'
cid=$(json run slow | run_ids)
check "slow create running ($cid)" wait_for_create "$cid"
kid=$(json check slow | run_ids)
if msg break-lock slow >/dev/null 2>&1; then bad "break-lock allowed while busy"; else ok "break-lock refused while borg-cube uses the repo"; fi
check "check logs that it waits for the create" wait_for 10 sh -c "podman exec bc-server borg-cube msg log $kid | grep -q 'waiting for repo slow@localhost (busy: create $cid'"
check "idle" wait_idle 180
c_end=$(json runs | grep -o "\"id\":\"$cid\"[^}]*\"ended\":[0-9]*" | grep -o '[0-9]*$')
k_start=$(json runs | grep -o "\"id\":\"$kid\"[^}]*\"started\":[0-9]*" | grep -o '[0-9]*$')
check "check started ($k_start) after the create ended ($c_end)" test "$k_start" -ge "$c_end"
check "both succeeded" sh -c "test \"\$(podman exec bc-server borg-cube msg runs -n 6 --json | grep -E -o '\"id\":\"($cid|$kid)\"[^}]*\"status\":\"Succeeded(WithWarnings)?\"' | wc -l)\" = 2"
check "break-lock works when idle" sh -c 'podman exec bc-server borg-cube msg break-lock slow --wait >/dev/null'
clean_both_ends "after locks"

step "check, verify and reindex"
check "check laptop offsite" sh -c 'podman exec bc-server borg-cube msg check laptop offsite --wait >/dev/null'
check "status shows the check passed" sh -c "podman exec bc-server borg-cube msg status --json | grep -q '\"name\":\"laptop@offsite\"[^}]*\"last_check_ok\":true'"
pid=$(json runs --repo laptop@localhost | grep -o '"id":"[^"]*",[^}]*"kind":"prune"[^}]*"status":"Succeeded"' | head -1 | cut -d'"' -f4)
check "a session's prune ($pid) doesn't compact" sh -c "podman exec bc-server borg-cube msg log $pid | grep -q 'borg prune' && ! podman exec bc-server borg-cube msg log $pid | grep -q 'borg compact'"
for v in localhost offsite; do
  vid=$(json verify laptop $v | run_ids)
  check "verify laptop $v ($vid)" wait_idle 120
  check "$v: the verify succeeded" sh -c "podman exec bc-server borg-cube msg runs -n 3 --json | grep -q '\"id\":\"$vid\",[^}]*\"kind\":\"verify\"[^}]*\"status\":\"Succeeded\"'"
  check "$v: it ran check --verify-data" sh -c "podman exec bc-server borg-cube msg log $vid | grep -q 'borg check --verify-data'"
  check "$v: and compacted after it passed" sh -c "podman exec bc-server borg-cube msg log $vid | grep -A1000 'verify passed: compacting' | grep -q 'borg compact'"
  check "$v: status shows the verify passed" sh -c "podman exec bc-server borg-cube msg status --json | grep -q '\"name\":\"laptop@$v\"[^}]*\"last_verify_ok\":true'"
done

step "repair a damaged local repo"
ids_before=$(json archives laptop localhost | grep -o '"id":"[0-9a-f]*"' | sort)
# flip one bit in the middle of the biggest segment: its CRC no longer matches
x bc-server python3 -c '
import glob, os
f = max(glob.glob("/srv/borg/laptop/data/*/*"), key=os.path.getsize)
n = os.path.getsize(f) // 2
with open(f, "r+b") as h:
    h.seek(n); b = h.read(1); h.seek(n); h.write(bytes([b[0] ^ 1]))
'
if msg check laptop localhost --wait >/dev/null 2>&1; then bad "check passed a damaged repo"; else ok "check finds the damage"; fi
check "the failed check suggests a repair" sh -c "podman exec bc-server borg-cube msg log \$(podman exec bc-server borg-cube msg runs --repo laptop@localhost -n 1 --json | grep -o '\"id\":\"[^\"]*\"' | head -1 | cut -d'\"' -f4) | grep -q 'msg repair laptop localhost --yes'"
if msg prune laptop localhost --wait >/dev/null 2>&1; then bad "pruned a repo that failed its check"; else ok "prune waits for a passing check"; fi
check "and says why" sh -c "podman exec bc-server borg-cube msg runs --repo laptop@localhost -n 1 --json | grep -q 'failed its last check, so no prune'"
check "repair without --yes is refused" sh -c "podman exec bc-server borg-cube msg repair laptop localhost 2>&1 | grep -q 'can lose data'"
check "repair --yes" sh -c 'podman exec bc-server borg-cube msg repair laptop localhost --yes --wait >/dev/null'
st=$(status)
check "the repair's check passed" grep -q '"name":"laptop@localhost"[^}]*"last_check_ok":true' <<<"$st"
if grep -q '"name":"laptop@localhost"[^{}]*"frozen":{' <<<"$st"; then bad "the repair froze the repo"; else ok "not frozen by the repair"; fi
check "index matches the repo after repair" index_matches laptop@localhost
ids_after=$(json archives laptop localhost | grep -o '"id":"[0-9a-f]*"' | sort)
if [[ $ids_before != "$ids_after" ]]; then ok "the index took the repaired archives' new ids"; else ok "no archive needed rewriting"; fi
check "a check after the repair passes" sh -c 'podman exec bc-server borg-cube msg check laptop localhost --wait >/dev/null'
check "reindex all" sh -c 'podman exec bc-server borg-cube msg reindex --wait >/dev/null'
check "reindex filled in hostnames" grep -q '"hostname":"client"' <<<"$(json archives laptop offsite)"
for r in laptop@localhost laptop@offsite; do check "$r: index matches the repo after reindex" index_matches $r; done

step "a failing offsite target doesn't affect the local one"
podman stop -t 0 bc-offsite >/dev/null
if msg run laptop --wait >/dev/null 2>&1; then bad "run succeeded with the offsite down"; else ok "run reports a failure"; fi
r=$(json runs --host laptop -n 4)
check "local target succeeded" grep -q '"repo":"laptop@localhost","kind":"create","started":[0-9]*,"ended":[0-9]*,"status":"Succeeded' <<<"$r"
check "offsite target failed" grep -q '"repo":"laptop@offsite","kind":"create","started":[0-9]*,"ended":[0-9]*,"status":"Failed' <<<"$r"
podman start bc-offsite >/dev/null
wait_idle 120 || true

step "SIGKILL mid-create, then restart"
x bc-client sh -c 'head -c 12000000 /dev/urandom > /home/me/slowdata/b && chown me:me /home/me/slowdata/b'
kid=$(json run slow | run_ids)
check "slow create running ($kid)" wait_for_create "$kid"
sleep 2
check "a borg lock is held in the local repo" x bc-server test -e /srv/borg/slow/lock.exclusive
nruns=$(json runs -n 1000 | count '"id":')
podman kill -s KILL bc-server >/dev/null
podman wait bc-server >/dev/null 2>&1 || true
podman start bc-server >/dev/null
wait_server
check "the killed run is marked Interrupted" sh -c "podman exec bc-server borg-cube msg runs --json | grep -q '\"id\":\"$kid\"[^}]*\"status\":\"Interrupted\"'"
check "run history survived the restart" test "$(json runs -n 1000 | count '"id":')" -ge "$nruns"
check "the stale borg lock was cleared at startup" sh -c "podman logs bc-server 2>&1 | grep -q 'cleared a stale borg lock'"
check "the next backup succeeds" sh -c 'podman exec bc-server borg-cube msg run slow localhost --wait >/dev/null'

finish "M2-M5"
