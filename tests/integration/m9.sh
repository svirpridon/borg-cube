#!/bin/bash
# M9 integration test: borg 2 repos.
#
# Checks PLAN.md M9: borg_version = 2 repos work end to end (local and
# remote: init, backup, prune, check, reindex, mount on the client), the
# server enforces append-only (`serve --rest --permissions no-delete`), and
# `msg migrate` copies a borg 1 repo into a borg 2 repo.
#
# Usage: tests/integration/m9.sh   (KEEP=1 leaves the containers running)
source "$(dirname "$0")/lib.sh"

build
step "borg 2 test image (built once, then cached)"
podman build -q -t localhost/borg-cube-test-borg2 -f tests/integration/Containerfile.borg2 . >/dev/null
img=localhost/borg-cube-test-borg2
ok "$(podman run --rm $img borg2 --version)"

machines old laptop2 off2 migrated
client_data 1
x bc-offsite sh -c 'install -d -o borg -g borg /home/borg/repos'

write_config() {
  cat > "$work/etc/config.toml.new" <<EOT
[web]
origin = "http://localhost:8484"

[repos.old]                       # borg 1, to migrate from
[repos.laptop2]
borg_version = 2
retention    = { hourly = 1 }
[repos.off2]
borg_version = 2
remote       = { user = "borg", host = "offsite", path = "/home/borg/repos/laptop2", borg_path = "borg2", host_key = "$offsite_key" }
retention    = { hourly = 1 }
[repos.migrated]
borg_version = 2
migrate_from = "old"

[hosts.old]
repos    = ["old"]
ssh      = { user = "me", host = "client", host_key = "$client_key" }
sources  = ["/home/me/data"]
schedule = "manual"

[hosts.laptop2]
repos        = ["laptop2", "off2"]
ssh          = { user = "me", host = "client", host_key = "$client_key" }
borg_command = ["borg2"]
sources      = ["/home/me/data"]
schedule     = "manual"
$1
EOT
  mv "$work/etc/config.toml.new" "$work/etc/config.toml"
}
write_config ""

start_server
json() { msg "$@" --json; }
count() { grep -o "$1" | wc -l; }
borg2_ids() { # repo -> archive ids, sorted (borg 2's --short prints ids)
  local r=$1 url env
  if [[ $r == off2 ]]; then
    env="BORG_RSH='ssh -F /dev/null -i /run/secrets/borg-cube-ssh-key -o IdentitiesOnly=yes -o UserKnownHostsFile=/run/borg-cube/known_hosts -o HostKeyAlias=borg-cube.repo.off2 -o BatchMode=yes' BORG_REMOTE_PATH=borg2"
    url=ssh://borg@offsite//home/borg/repos/laptop2
  else
    env=""; url=/srv/borg/$r
  fi
  x bc-server sh -c "export BORG_PASSPHRASE=\$(cat /run/secrets/borg-cube-passphrase-$r) BORG_BASE_DIR=/tmp/by-hand $env
    borg2 -r $url repo-list --short" | sort
}
index_ids() { json archives "$1" | grep -o '"id":"[^"]*' | cut -d'"' -f4 | sort; }
index_matches() { [[ "$(index_ids "$1")" == "$(borg2_ids "$1")" ]]; }

step "init (local and remote borg 2) and back up"
for r in old laptop2 off2; do
  check "init $r" sh -c "podman exec bc-server borg-cube msg init $r --wait >/dev/null"
done
check "borg 1 backup into old" sh -c 'podman exec bc-server borg-cube msg run old --wait >/dev/null 2>&1 || true; true'
for i in 1 2; do msg run laptop2 --wait >/dev/null 2>&1 || true; sleep 1; done
check "idle" wait_idle 180
r=$(json runs --host laptop2)
check "borg 2 creates succeeded (with warnings: an unreadable file), local and remote" \
  test "$(count '"kind":"create","started":[0-9]*,"ended":[0-9]*,"status":"SucceededWithWarnings"' <<<"$r")" = 4
check "prunes succeeded" test "$(count '"kind":"prune","started":[0-9]*,"ended":[0-9]*,"status":"Succeeded"' <<<"$r")" -ge 2
for repo in laptop2 off2; do
  n=$(borg2_ids $repo | wc -l)
  check "$repo: pruned to the retention (hourly = 1: $n archive)" test "$n" = 1
  check "$repo: index matches the repo" index_matches $repo
done
check "stats from create --json" grep -q '"stats":{"nfiles":[1-9]' <<<"$(json archives laptop2)"

step "server-enforced append-only: a compromised borg 2 client can't delete"
write_config '
[hosts.evil2]
repos        = ["laptop2", "off2"]
ssh          = { user = "me", host = "client", host_key = "'"$client_key"'" }
borg_command = ["evilborg2"]
sources      = ["/home/me/data/sub"]
schedule     = "manual"
'
wait_for 10 sh -c "podman exec bc-server borg-cube msg status --json | grep -q '\"name\":\"evil2\"'"
before=$(borg2_ids laptop2 | head -1)
msg run evil2 --wait >/dev/null 2>&1 || true
check "idle" wait_idle 120
check "the client's delete was refused (log)" sh -c "podman exec bc-server borg-cube msg runs --host evil2 --json | grep -o '\"id\":\"[0-9]*-[0-9]*' | head -4 | cut -d'\"' -f4 | while read i; do podman exec bc-server borg-cube msg log \$i; done | grep -q 'evilborg2: delete refused'"
check "the archive is still there" grep -q "$before" <<<"$(borg2_ids laptop2)"
check "no repo frozen (nothing vanished)" sh -c "! podman exec bc-server borg-cube msg status --json | grep -q '\"frozen\":{'"
write_config ""

step "check and reindex"
for r in laptop2 off2; do
  check "check $r" sh -c "podman exec bc-server borg-cube msg check $r --wait >/dev/null"
done
for r in laptop2 off2; do
  check "reindex $r" sh -c "podman exec bc-server borg-cube msg reindex $r --wait >/dev/null"
done
for r in laptop2 off2; do check "$r: index matches the repo after reindex" index_matches $r; done

step "mount one borg 2 archive on the client (by id)"
id=$(index_ids laptop2 | head -1)
out=$(json mount laptop2 --repo laptop2 "${id:0:12}")
path=$(grep -o '"client_path":"[^"]*' <<<"$out" | cut -d'"' -f4)
check "mounted at $path" test -n "$path"
check "files readable" sh -c "test \"\$(podman exec -u me bc-client sh -c 'cat $path/*/home/me/data/sub/hello.txt')\" = hello"
check "unmount" sh -c 'podman exec bc-server borg-cube msg unmount laptop2 --repo laptop2 >/dev/null'
check "idle" wait_idle 60
clean_both_ends "after the borg 2 mount"

step "restore a borg 2 archive on the client (by id)"
check "restore" sh -c "podman exec bc-server borg-cube msg restore laptop2 --repo laptop2 ${id:0:12} /home/me/data/sub --to /home/me/r2 --wait >/dev/null"
check "restored files" sh -c "test \"\$(podman exec bc-client cat /home/me/r2/home/me/data/sub/hello.txt)\" = hello"
check "idle" wait_idle 60

step "migrate borg 1 → borg 2"
init_run=$(json runs --repo migrated | grep -o '"id":"[^"]*","host":"","repo":"migrated","kind":"init"' | cut -d'"' -f4 | head -1)
check "migrated was created on start from old's key material ($init_run)" \
  sh -c "podman exec bc-server borg-cube msg log $init_run | grep -q 'from old.s key material (migrate_from)'"
check "migrate old → migrated" sh -c 'podman exec bc-server borg-cube msg migrate migrated --wait >/dev/null'
n_old=$(json archives old | count '"id":')
n_new=$(json archives migrated | count '"id":')
check "every archive came over ($n_old → $n_new)" test "$n_old" = "$n_new" -a "$n_new" -ge 1
check "the migrated index matches the repo" index_matches migrated
check "running it again is a no-op" sh -c 'podman exec bc-server borg-cube msg migrate migrated --wait >/dev/null'
check "still the same archives" test "$(json archives migrated | count '"id":')" = "$n_new"
check "a repo without migrate_from is refused" sh -c "podman exec bc-server borg-cube msg migrate laptop2 2>&1 | grep -q 'has no migrate_from'"

finish M9
