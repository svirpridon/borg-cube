#!/bin/bash
# M8 integration test: the release image, installed like the README says.
#
# Checks PLAN.md M8 "done when" (except publishing, which needs a tag):
# the image runs from podman secrets, a config dir and a tmpfs; podman
# shows it healthy; `podman stop` during a create and during a mount leaves
# both ends clean; a restart picks up where it left off; image size.
#
# Usage: tests/integration/m8.sh   (KEEP=1 leaves the containers running)
#        Builds the image from ./Dockerfile unless IMAGE=… is given.
source "$(dirname "$0")/lib.sh"

prod=${IMAGE:-localhost/borg-cube}
secrets=(bc-test-ssh-key bc-test-passphrase-laptop)
cleanup_secrets() { podman secret rm "${secrets[@]}" >/dev/null 2>&1 || true; }
trap 'cleanup; cleanup_secrets; [[ ${KEEP-} == 1 ]] || podman volume rm -f bc-test-state >/dev/null 2>&1 || true' EXIT

build
if [[ -z ${IMAGE-} ]]; then
  step "release image"
  podman build -q --format docker --build-arg VERSION=v9.9.9 -t "$prod" . >/dev/null
  check "the binary reports the tag it was built from" sh -c "podman run --rm $prod --version | grep -qx 'borg-cube 9.9.9'"
fi
size=$(podman image inspect "$prod" --format '{{.Size}}')
ok "$prod: $((size / 1000000)) MB"
check "the image has a HEALTHCHECK" sh -c "podman image inspect $prod --format '{{json .Config.Healthcheck}}' | grep -q 'msg\",\"health'"
check "borg 1.4 in the image" sh -c "podman run --rm --entrypoint borg $prod --version | grep -q '^borg 1\.4'"

machines laptop
client_data 1

# podman secrets under test names, mounted at the names borg-cube expects.
cleanup_secrets
podman secret create bc-test-ssh-key "$work/secrets/borg-cube-ssh-key" >/dev/null
podman secret create bc-test-passphrase-laptop "$work/secrets/borg-cube-passphrase-laptop" >/dev/null

cat > "$work/etc/config.toml" <<EOT
[web]
origin = "http://localhost:8484"

[vault.localhost]
path = "/srv/borg"

[backup.laptop]
vaults       = ["localhost"]
user         = "me"
host         = "client"
host_key     = "$client_key"
borg_command = ["slowborg"]            # uploads slowly, so a stop catches a create
mount_command = ["borg"]
sources      = ["/home/me/data", "/home/me/slowdata"]
schedule     = "manual"
EOT

step "run the release image (as in the README)"
podman volume rm -f bc-test-state >/dev/null 2>&1 || true
podman run -d --name bc-server --hostname borg-cube --network "$net" "${hosts[@]}" \
  -v "$work/etc:/etc/borg-cube:ro" -v bc-test-state:/var/lib/borg-cube \
  --tmpfs /run/borg-cube:mode=0700 \
  --secret bc-test-ssh-key,target=borg-cube-ssh-key,mode=0400 \
  --secret bc-test-passphrase-laptop,target=borg-cube-passphrase-laptop \
  "$prod" >/dev/null
wait_server
check "podman says healthy" wait_for 60 sh -c "podman healthcheck run bc-server >/dev/null 2>&1"
check "ssh-pubkey prints the key" sh -c "podman exec bc-server borg-cube ssh-pubkey | grep -q '^ssh-ed25519 .* borg-cube$'"
check "init" sh -c 'podman exec bc-server borg-cube msg init laptop --wait >/dev/null'
msg run laptop --wait >/dev/null 2>&1 || true
check "a backup works" sh -c "podman exec bc-server borg-cube msg runs --json | grep -q '\"kind\":\"create\"[^}]*\"status\":\"Succeeded'"
check "idle" wait_idle 120

step "podman stop during a create"
x bc-client sh -c 'mkdir -p /home/me/slowdata && head -c 20000000 /dev/urandom > /home/me/slowdata/a && chown -R me:me /home/me/slowdata'
id=$(msg run laptop --json | run_ids)
check "create running ($id)" wait_for_create "$id"
sleep 2
podman stop -t 60 bc-server >/dev/null
check "exit 0" test "$(podman inspect bc-server --format '{{.State.ExitCode}}')" = 0
check "run interrupted" sh -c "podman logs bc-server 2>&1 | grep -q 'run=\"$id\".*status=Interrupted'"
clean_both_ends "after stop during a create" server-stopped

step "restart"
podman start bc-server >/dev/null
wait_server
check "history kept" sh -c "podman exec bc-server borg-cube msg runs --json | grep -q '\"id\":\"$id\"'"
check "healthy again" wait_for 60 sh -c "podman healthcheck run bc-server >/dev/null 2>&1"

step "podman stop during a mount"
out=$(msg mount laptop --json)
check "mounted" grep -q '"mounted":true' <<<"$out"
podman stop -t 60 bc-server >/dev/null
check "exit 0" test "$(podman inspect bc-server --format '{{.State.ExitCode}}')" = 0
check "mount dir removed" sh -c "! podman exec bc-client test -e /home/me/borg-cube/localhost"
clean_both_ends "after stop during a mount" server-stopped

finish M8
