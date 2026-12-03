# Shared setup for the integration tests: a server container running the
# real daemon under tini, a client (sshd + borg + socat) and an offsite
# repo host standing in for rsync.net. Source it, then call the functions.
set -euo pipefail
repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$repo_root"

img=localhost/borg-cube-test
net=bc-test
names=(bc-server bc-client bc-offsite)
# Fixed addresses in /etc/hosts instead of podman's DNS: aardvark-dns
# (podman 4.9 on the CI runner) stops answering for several seconds when a
# container on the network stops or starts, and the tests stop bc-offsite.
subnet=10.89.250.0/24
client_ip=10.89.250.10
offsite_ip=10.89.250.11
hosts=(--add-host "client:$client_ip" --add-host "offsite:$offsite_ip")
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
bad()  { printf '  FAIL  %s\n' "$*"; fail=1; dump_runs || true; }

# After a failed check, what the daemon saw: the latest runs with the end
# of each one's log, and the end of the server log. (CI keeps nothing else.)
dump_runs() {
  local out ids id
  out=$(msg runs -n 4 2>&1) || { printf '      (msg runs: %s)\n' "$out"; return 0; }
  sed 's/^/      /' <<<"$out"
  ids=$(msg runs -n 4 --json 2>/dev/null | grep -o '"id":"[0-9]*-[0-9]*"' | cut -d'"' -f4)
  for id in $ids; do
    printf '      -- log %s\n' "$id"
    msg log "$id" 2>&1 | tail -n 25 | sed 's/^/        /'
  done
  printf '      -- server log\n'
  podman logs --tail 15 bc-server 2>&1 | sed 's/^/        /'
}
check() { local what=$1; shift; if "$@"; then ok "$what"; else bad "$what"; fi; }
x()    { podman exec "$@"; }
msg()  { podman exec bc-server borg-cube msg "$@"; }

# Run ids from a `{"Ok":{"Started":{"runs":[…]}}}` reply.
run_ids() { grep -o '"runs":\[[^]]*' | grep -o '[0-9]*-[0-9]*'; }

# Wait (up to $2 s, default 120) until the daemon has nothing running.
wait_idle() {
  local t=${1:-120}
  for _ in $(seq $((t * 5))); do
    msg status --json 2>/dev/null | grep -q '"running":\[\]' && return 0
    sleep 0.2
  done
  return 1
}

# Wait until a condition (a command) holds, up to $1 seconds.
wait_for() {
  local t=$1; shift
  for _ in $(seq $((t * 5))); do "$@" && return 0; sleep 0.2; done
  return 1
}

# The static binary is built in rust:alpine (musl-native gcc for the
# bundled SQLite), the same way the release image builds it. Crates and
# build output are cached in target/alpine.
rust_image=docker.io/library/rust:1.100-alpine3.24
build() {
  step "build"
  mkdir -p target/alpine/cargo-home
  podman run --rm -v "$repo_root:/src:Z" -w /src \
    -e CARGO_HOME=/src/target/alpine/cargo-home -e CARGO_TARGET_DIR=/src/target/alpine \
    "$rust_image" sh -c 'apk add -q --no-cache musl-dev && cargo build -q --release --locked' >&2
  bin=$repo_root/target/alpine/release/borg-cube
  podman build -q -t "$img" -f tests/integration/Containerfile . >/dev/null
  ok "binary $(du -h "$bin" | cut -f1), image $img"
}

# Start client and offsite; set up keys, the server's secrets for the
# given backup hosts (one passphrase each), and $client_key / $offsite_key
# for the config.
machines() { # backup names…
  step "client and offsite"
  podman rm -f -t 0 "${names[@]}" >/dev/null 2>&1 || true
  podman network rm "$net" >/dev/null 2>&1 || true
  podman network create --disable-dns --subnet "$subnet" "$net" >/dev/null
  # The client gets FUSE for mounts (PLAN.md "Test strategy").
  podman run -d --name bc-client --hostname client --network "$net" --ip "$client_ip" \
    --device /dev/fuse --cap-add SYS_ADMIN "$img" >/dev/null
  podman run -d --name bc-offsite --hostname offsite --network "$net" --ip "$offsite_ip" "$img" >/dev/null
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
  for r in "$@"; do
    (umask 077; head -c 32 /dev/urandom | base64 | tr -d '/+=' > "$work/secrets/borg-cube-passphrase-$r")
  done
  pub=$(cut -d' ' -f1,2 "$work/secrets/borg-cube-ssh-key.pub")
  rm "$work/secrets/borg-cube-ssh-key.pub"

  # Three login modes: plain user (me), user + sudo (backup), root.
  for u in me backup root; do
    h=/home/$u; [[ $u == root ]] && h=/root
    x bc-client sh -c "install -d -o $u -g $u -m 700 $h/.ssh &&
      echo 'restrict,port-forwarding $pub' > $h/.ssh/authorized_keys &&
      chown $u:$u $h/.ssh/authorized_keys && chmod 600 $h/.ssh/authorized_keys"
  done
  x bc-offsite sh -c "install -d -o borg -g borg -m 700 /home/borg/.ssh /home/borg/repos &&
    echo 'restrict $pub' > /home/borg/.ssh/authorized_keys &&
    chown borg:borg /home/borg/.ssh/authorized_keys && chmod 600 /home/borg/.ssh/authorized_keys"
  ok "done"
}

client_data() { # MB per file (3 files)
  x bc-client sh -c "mkdir -p /home/me/data/sub &&
    for i in 1 2 3; do head -c $(($1 * 1000000)) /dev/urandom > /home/me/data/file\$i; done &&
    echo hello > /home/me/data/sub/hello.txt && echo junk > /home/me/data/junk.skip &&
    echo cache > /home/me/data/sub/x.tmp && chown -R me:me /home/me/data &&
    echo secret > /home/me/data/root-only && chmod 600 /home/me/data/root-only"
}

# /srv/borg gets a lost+found, like a mounted ext4 volume, so the daemon
# creates new repos on its own; EMPTY_REPOS_VOLUME=1 leaves it empty.
start_server() {
  step "server: borg-cube daemon under tini"
  local prep="mkdir -p /srv/borg/lost+found"
  [[ ${EMPTY_REPOS_VOLUME:-} == 1 ]] && prep=true
  podman run -d --name bc-server --hostname borg-cube --network "$net" "${hosts[@]}" \
    -v "$bin:/usr/local/bin/borg-cube:ro" \
    -v "$work/etc:/etc/borg-cube:ro" \
    -v "$work/secrets:/run/secrets:ro" \
    "$img" sh -c "$prep && exec /sbin/tini -- borg-cube daemon" >/dev/null
  wait_server
}

# A changed config takes a restart (the daemon reads it once).
restart_server() {
  podman restart -t 60 bc-server >/dev/null
  wait_server
}

wait_server() {
  for _ in $(seq 100); do msg version >/dev/null 2>&1 && break; sleep 0.1; done
  check "daemon answers (msg version)" sh -c 'podman exec bc-server borg-cube msg version >/dev/null'
}

# borg on the server, by hand, against a repo (for checking results). The
# suites' vaults: localhost at /srv/borg, offsite at /home/borg/repos.
server_borg() { # repo id (<host>@<vault>), borg args…
  local h=${1%@*} v=${1#*@}; shift
  if [[ $v == offsite ]]; then
    x bc-server sh -c "export BORG_PASSPHRASE=\$(cat /run/secrets/borg-cube-passphrase-$h)
      export BORG_RSH='ssh -F /dev/null -i /run/secrets/borg-cube-ssh-key -o IdentitiesOnly=yes -o UserKnownHostsFile=/run/borg-cube/known_hosts -o HostKeyAlias=borg-cube.vault.offsite -o BatchMode=yes'
      export BORG_BASE_DIR=/tmp/borg-by-hand BORG_REPO=ssh://borg@offsite/home/borg/repos/$h
      borg $*"
  else
    x bc-server sh -c "export BORG_PASSPHRASE=\$(cat /run/secrets/borg-cube-passphrase-$h)
      export BORG_BASE_DIR=/tmp/borg-by-hand BORG_REPO=/srv/borg/$h
      borg $*"
  fi
}

clean_both_ends() {
  local label=$1 left procs
  left=$(x bc-client sh -c 'ls -d /tmp/borg-cube.* 2>/dev/null' || true)
  check "$label: client has no /tmp/borg-cube.* dirs" test -z "$left"
  procs=$(x bc-client sh -c 'ps -o args | grep -E "[b]org (create|mount)|[s]ocat " || true')
  check "$label: no FUSE mount left on the client" sh -c "! podman exec bc-client grep -q ' fuse' /proc/mounts"
  check "$label: no borg or relay left on the client" test -z "$procs"
  if [[ ${2-} != server-stopped ]]; then
    procs=$(x bc-server sh -c 'ps -o args | grep -E "[b]org serve|[s]sh .*-S|[s]sh .*-M" || true')
    check "$label: no borg serve or ssh left on the server" test -z "$procs"
    left=$(x bc-server sh -c 'cd /run/borg-cube && ls | grep -v -x -e control.sock -e known_hosts' || true)
    check "$label: server runtime dir has only control.sock, known_hosts" test -z "$left"
  fi
}

wait_for_create() { # run id
  for _ in $(seq 100); do
    grep -q 'borg create ->' <<<"$(msg log "$1" 2>/dev/null)" && return 0
    sleep 0.1
  done
  return 1
}

finish() { # name
  echo
  if [[ $fail == 0 ]]; then echo "$1 integration: all checks passed"; else echo "$1 integration: FAILED"; fi
  exit $fail
}
