#!/bin/bash
# M6 integration test: the web UI under podman.
#
# Checks PLAN.md M6 "done when": first start → the setup token is in the
# log → a passkey is registered → login works; every UI action goes
# through the daemon's control API; `msg reset-passkeys` starts over.
#
# Usage: tests/integration/m6.sh   (KEEP=1 leaves the containers running)
source "$(dirname "$0")/lib.sh"

build
machines laptop
client_data 1

origin=http://localhost:8484
write_config() {
  cat > "$work/etc/config.toml.new" <<EOT
[web]
origin = "$origin"

[vault.localhost]
path = "/srv/borg"

[backup.laptop]
vaults   = ["localhost"]
user     = "me"
host     = "client"
host_key = "$client_key"
sources  = ["/home/me/data"]
schedule = "manual"
EOT
  mv "$work/etc/config.toml.new" "$work/etc/config.toml"
}
write_config

start_server
web() { x bc-server curl -s -o /dev/null -w '%{http_code}' "$@"; }
json() { msg "$@" --json; }

step "setup mode"
check "health ok" sh -c 'podman exec bc-server borg-cube msg health >/dev/null'
logged=$(podman logs bc-server 2>&1 | grep -o "SETUP: open $origin/setup#[A-Za-z0-9_-]*" | head -1)
check "the setup URL is in the log" test -n "$logged"
token=${logged##*#}
url=$(msg setup-url)
check "msg setup-url prints the same URL" test "$url" = "$origin/setup#$token"
check "status says setup mode" grep -q '"setup_mode":true' <<<"$(json status)"
check "/ redirects to /login" test "$(web $origin/)" = 303
check "/setup is served" test "$(web $origin/setup)" = 200
check "a POST without the right Origin is refused" \
  test "$(web -X POST -H 'content-type: application/json' -H 'origin: http://evil.example' -d "{\"token\":\"$token\"}" $origin/setup/options)" = 403
check "a wrong setup token is refused" \
  test "$(web -X POST -H 'content-type: application/json' -H "origin: $origin" -d '{"token":"nope"}' $origin/setup/options)" = 400

step "register a passkey (software authenticator over HTTP)"
check "registered" sh -c "podman exec bc-server webauthn.py /tmp/pk.json register $origin $origin '$token' 'test key' | grep -q '^registered'"
check "setup mode ends" grep -q '"setup_mode":false' <<<"$(json status)"
check "/setup is gone" test "$(web $origin/setup)" = 404
check "the setup token no longer works" \
  test "$(web -X POST -H 'content-type: application/json' -H "origin: $origin" -d "{\"token\":\"$token\"}" $origin/setup/options)" = 400

step "log in and use the UI"
cookie=$(x bc-server webauthn.py /tmp/pk.json login $origin $origin)
check "login sets a session cookie" grep -q '^bc_session=' <<<"$cookie"
check "the dashboard needs the session" test "$(web $origin/)" = 303
check "the dashboard renders with it" sh -c "podman exec bc-server curl -s -H 'cookie: $cookie' $origin/ | grep -q '<h3>laptop</h3>'"
x bc-server sh -c "curl -s -N -H 'cookie: $cookie' $origin/events > /tmp/events.txt 2>&1 &"
sleep 1
loc=$(x bc-server curl -s -o /dev/null -w '%{redirect_url}' -X POST -H "origin: $origin" -H "cookie: $cookie" \
  -d 'action=run&host=laptop&back=/' $origin/action)
check "'Back up now' starts a run through the daemon ($loc)" grep -q 'msg=run%3A+started' <<<"$loc"
check "msg runs shows it" grep -q '"host":"laptop","repo":"laptop@localhost","kind":"create"' <<<"$(json runs)"
check "a forged cookie can't act" \
  test "$(web -X POST -H "origin: $origin" -H 'cookie: bc_session=forged' -d 'action=run&host=laptop' $origin/action)" = 401
check "a second login works (counter grows)" sh -c "podman exec bc-server webauthn.py /tmp/pk.json login $origin $origin | grep -q bc_session="
wait_idle 60 || true
check "server-sent events carried the run" x bc-server grep -q 'RunFinished' /tmp/events.txt
rid=$(json runs | grep -o '"id":"[^"]*","host":"laptop","repo":"[^"]*","kind":"create"' | head -1 | cut -d'"' -f4)
for p in /runs "/runs/$rid" /repos/laptop@localhost /passkeys/new; do
  check "$p renders" test "$(web -H "cookie: $cookie" $origin$p)" = 200
done
check "the run page shows its log" sh -c "podman exec bc-server curl -s -H 'cookie: $cookie' $origin/runs/$rid | grep -q 'connecting to me@client'"

step "lost passkeys: msg reset-passkeys"
new=$(msg reset-passkeys)
check "prints a new setup URL" grep -q "^$origin/setup#" <<<"$new"
check "setup mode again" grep -q '"setup_mode":true' <<<"$(json status)"
check "the session is gone" test "$(web -H "cookie: $cookie" $origin/)" = 303
check "the old passkey can't log in" sh -c "! podman exec bc-server webauthn.py /tmp/pk.json login $origin $origin >/dev/null 2>&1"
check "a new passkey can be registered" sh -c "podman exec bc-server webauthn.py /tmp/pk2.json register $origin $origin '${new##*#}' 'new key' | grep -q '^registered'"
check "and log in" sh -c "podman exec bc-server webauthn.py /tmp/pk2.json login $origin $origin | grep -q bc_session="

finish M6
