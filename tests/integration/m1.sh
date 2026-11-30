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
set -euo pipefail
repo_root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$repo_root"

img=localhost/borg-cube-test
net=bc-test
names=(bc-server bc-client bc-offsite)
work=$(mktemp -d)
fail=0

cleanup() {
  if [[ ${KEEP-} != 1 ]]; then
    podman rm -f -t 0 "${names[@]}" >/dev/null 2>&1 || true
    podman network rm "$net" >/dev/null 2>&1 || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT

step() { printf '\n== %s\n' "$*"; }
ok()   { printf '  ok    %s\n' "$*"; }
bad()  { printf '  FAIL  %s\n' "$*"; fail=1; }
check() { local what=$1; shift; if "$@"; then ok "$what"; else bad "$what"; fi; }
x()    { podman exec "$@"; }
msg()  { podman exec bc-server borg-cube msg "$@"; }

step "build"
cargo=(cargo); command -v mise >/dev/null && cargo=(mise exec -- cargo)
"${cargo[@]}" build -q --release --target x86_64-unknown-linux-musl
bin=$repo_root/target/x86_64-unknown-linux-musl/release/borg-cube
podman build -q -t "$img" -f tests/integration/Containerfile . >/dev/null
ok "binary $(du -h "$bin" | cut -f1), image $img"

step "client and offsite"
podman rm -f -t 0 "${names[@]}" >/dev/null 2>&1 || true
podman network rm "$net" >/dev/null 2>&1 || true
podman network create "$net" >/dev/null
for role in client offsite; do
  podman run -d --name "bc-$role" --hostname "$role" --network "$net" --network-alias "$role" "$img" >/dev/null
done
for _ in $(seq 50); do
  x bc-client test -f /etc/ssh/ssh_host_ed25519_key.pub 2>/dev/null &&
    x bc-offsite test -f /etc/ssh/ssh_host_ed25519_key.pub 2>/dev/null && break
  sleep 0.1
done
client_key=$(x bc-client cut -d' ' -f1,2 /etc/ssh/ssh_host_ed25519_key.pub)
offsite_key=$(x bc-offsite cut -d' ' -f1,2 /etc/ssh/ssh_host_ed25519_key.pub)

# Server-side secrets and config, bind-mounted like podman secrets would be.
mkdir -p "$work/etc" "$work/secrets"
ssh-keygen -q -t ed25519 -N '' -C test -f "$work/secrets/borg-cube-ssh-key"
for r in laptop laptop-offsite slow; do
  (umask 077; head -c 32 /dev/urandom | base64 | tr -d '/+=' > "$work/secrets/borg-cube-passphrase-$r")
done
pub=$(cut -d' ' -f1,2 "$work/secrets/borg-cube-ssh-key.pub")
rm "$work/secrets/borg-cube-ssh-key.pub"

x bc-client sh -c "install -d -o me -g me -m 700 /home/me/.ssh &&
  echo 'restrict,port-forwarding $pub' > /home/me/.ssh/authorized_keys &&
  chown me:me /home/me/.ssh/authorized_keys && chmod 600 /home/me/.ssh/authorized_keys"
x bc-offsite sh -c "install -d -o borg -g borg -m 700 /home/borg/.ssh /home/borg/repos &&
  echo 'restrict $pub' > /home/borg/.ssh/authorized_keys &&
  chown borg:borg /home/borg/.ssh/authorized_keys && chmod 600 /home/borg/.ssh/authorized_keys"
x bc-client sh -c 'mkdir -p /home/me/data/sub &&
  for i in 1 2 3; do head -c 64000000 /dev/urandom > /home/me/data/file$i; done &&
  echo hello > /home/me/data/sub/hello.txt && echo junk > /home/me/data/junk.skip &&
  echo cache > /home/me/data/sub/x.tmp && chown -R me:me /home/me/data &&
  echo secret > /home/me/data/root-only && chmod 600 /home/me/data/root-only'

cat > "$work/etc/config.toml" <<EOF
exclude = ["*.skip"]

[web]
origin = "http://localhost:8484"

[repos.laptop]
[repos.laptop-offsite]
remote = { user = "borg", host = "offsite", path = "/home/borg/repos/laptop", host_key = "$offsite_key" }
[repos.slow]

[hosts.laptop]
repos   = ["laptop", "laptop-offsite"]
ssh     = { user = "me", host = "client", host_key = "$client_key" }
sources = ["/home/me/data"]
exclude = ["*.tmp"]

[hosts.slow]
repos        = ["slow"]
ssh          = { user = "me", host = "client", host_key = "$client_key" }
borg_command = ["slowborg"]
sources      = ["/home/me/data"]

[hosts.badkey]                    # the offsite machine's key: must be refused
repos   = ["slow"]
ssh     = { user = "me", host = "client", host_key = "$offsite_key" }
sources = ["/home/me/data"]
EOF
ok "done"

step "server: borg-cube daemon under tini"
podman run -d --name bc-server --hostname borg-cube --network "$net" \
  -v "$bin:/usr/local/bin/borg-cube:ro" \
  -v "$work/etc:/etc/borg-cube:ro" \
  -v "$work/secrets:/run/secrets:ro" \
  "$img" /sbin/tini -- borg-cube daemon >/dev/null
for _ in $(seq 50); do msg version >/dev/null 2>&1 && break; sleep 0.1; done
check "daemon answers (msg version)" sh -c 'podman exec bc-server borg-cube msg version >/dev/null'
v=$(msg version --json)
check "version --json has cli and daemon" grep -q '"daemon":"0.1.0"' <<<"$v"
check "validate --print shows resolved defaults" sh -c "podman exec bc-server borg-cube validate --print | grep -q 'probe_every = \"15m\"'"

step "init repos (server-side borg; M2 makes this a command)"
rsh='ssh -F /dev/null -i /run/borg-cube/ssh-key -o IdentitiesOnly=yes -o UserKnownHostsFile=/run/borg-cube/known_hosts -o HostKeyAlias=borg-cube.repo.laptop-offsite -o BatchMode=yes'
x bc-server sh -c 'mkdir -p /srv/borg && for r in laptop slow; do
  BORG_PASSPHRASE=$(cat /run/secrets/borg-cube-passphrase-$r) borg init -e repokey-blake2 /srv/borg/$r; done' >/dev/null
x bc-server sh -c "BORG_PASSPHRASE=\$(cat /run/secrets/borg-cube-passphrase-laptop-offsite) BORG_RSH='$rsh' \
  borg init -e repokey-blake2 ssh://borg@offsite/home/borg/repos/laptop" >/dev/null
ok "local laptop, local slow, offsite laptop"

step "start process watchers"
for n in "${names[@]}"; do podman exec -d "$n" sh /test/watch.sh /watch >/dev/null; done
podman exec -d -u me bc-client sh /test/watch.sh /home/me/.watch --environ >/dev/null
ok "sampling /proc on all three"

step "backup: msg run laptop --wait (local + offsite in one session)"
if out=$(msg run laptop --wait 2>&1); then ok "run exited 0"; else bad "run exited non-zero"; fi
sed 's/^/    /' <<<"$out" | grep -v '^\s*$' | tail -12
runs=$(msg runs --host laptop --json)
check "two runs, both succeeded with warnings (unreadable file)" \
  test "$(grep -o '"status":"SucceededWithWarnings"' <<<"$runs" | wc -l)" = 2
files=$(x bc-server sh -c 'export BORG_PASSPHRASE=$(cat /run/secrets/borg-cube-passphrase-laptop);
  borg list --short /srv/borg/laptop::$(borg list --short --last 1 /srv/borg/laptop)')
check "local archive has the client's files" grep -q 'sub/hello.txt' <<<"$files"
check "global exclude applied (*.skip)" bash -c "! grep -q junk.skip <<<'$files'"
check "host exclude applied (*.tmp)" bash -c "! grep -q x.tmp <<<'$files'"
check "archive is named after the host" bash -c "x() { :; }; podman exec bc-server sh -c 'BORG_PASSPHRASE=\$(cat /run/secrets/borg-cube-passphrase-laptop) borg list --short /srv/borg/laptop' | grep -q '^laptop-'"
n2=$(x bc-server sh -c "BORG_PASSPHRASE=\$(cat /run/secrets/borg-cube-passphrase-laptop-offsite) BORG_RSH='$rsh' \
  borg list --short ssh://borg@offsite/home/borg/repos/laptop" | wc -l)
check "offsite repo has an archive" test "$n2" -ge 1
check "status shows last success for both targets" \
  test "$(msg status --json | grep -o '"last_success":[0-9]' | wc -l)" = 2

step "wrong host key"
if msg run badkey --wait >/dev/null 2>&1; then bad "run with a wrong host key succeeded"; else ok "run failed"; fi
check "error names the host key mismatch" sh -c "podman exec bc-server borg-cube msg runs --host badkey --json | grep -q 'host key mismatch for borg-cube.host.badkey'"

clean_both_ends() {
  local label=$1
  left=$(x bc-client sh -c 'ls -d /tmp/borg-cube.* 2>/dev/null' || true)
  check "$label: client has no /tmp/borg-cube.* dirs" test -z "$left"
  procs=$(x bc-client sh -c 'ps -o args | grep -E "[b]org create|[s]ocat " || true')
  check "$label: no borg or relay left on the client" test -z "$procs"
  if [[ ${2-} != server-stopped ]]; then
    procs=$(x bc-server sh -c 'ps -o args | grep -E "[b]org serve|[s]sh .*-S|[s]sh .*-M" || true')
    check "$label: no borg serve or ssh left on the server" test -z "$procs"
    left=$(x bc-server sh -c 'cd /run/borg-cube && ls | grep -v -x -e control.sock -e ssh-key -e known_hosts' || true)
    check "$label: server runtime dir has only control.sock, ssh-key, known_hosts" test -z "$left"
  fi
}

wait_for_create() { # run id
  for _ in $(seq 100); do
    msg log "$1" 2>/dev/null | grep -q 'borg create ->' && return 0
    sleep 0.1
  done
  return 1
}

step "cancel mid-run"
id=$(msg run slow --json | grep -o '"runs":\["[^"]*' | cut -d'"' -f4)
check "slow run started ($id)" test -n "$id"
check "create is running" wait_for_create "$id"
sleep 3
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
check "watcher saw BORG_PASSPHRASE in the client borg's env" grep -q '^BORG_PASSPHRASE=' "$work/client.environ"
check "client never saw the offsite hostname" bash -c "! grep -qi offsite '$work/client.environ' '$work/bc-client.cmdline'"
check "no private key on the client" bash -c "test -z \"\$(podman exec bc-client sh -c 'grep -rl \"PRIVATE KEY\" /home /root /tmp 2>/dev/null')\""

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

echo
if [[ $fail == 0 ]]; then echo "M1 integration: all checks passed"; else echo "M1 integration: FAILED"; fi
exit $fail
