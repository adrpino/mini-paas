#!/usr/bin/env bash
# Deploys every app in examples/ to the running server, with a temporary API key.
# Usage: PAAS_SERVER_URL=http://localhost:18080 scripts/demo.sh <paas-binary>
set -euo pipefail

cli=$(realpath "$1")
examples=$(realpath "$(dirname "$0")/../examples")
server=${PAAS_SERVER_URL:-http://localhost:8080}
email=${ADMIN_EMAIL:-admin@example.com}
password=${ADMIN_PASSWORD:-admin}
key_name="demo-$$"
work=$(mktemp -d)

panel() { curl -sS --max-time 10 -b "$work/cookies" -c "$work/cookies" "$@"; }

cleanup() {
    # The delete button next to our key
    local id
    id=$(panel "$server/panel/api-keys" 2>/dev/null | grep -A 15 ">$key_name<" \
        | grep -om1 'api-keys/[0-9a-f-]*/delete') || true
    if [ -n "$id" ]; then panel -o /dev/null -X POST "$server/panel/$id" || true; fi
    panel -o /dev/null -X POST "$server/panel/logout" 2>/dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT

if ! curl -s --max-time 5 -o /dev/null "$server/panel/login"; then
    echo "No server at $server. Start it in another terminal with: make dev" >&2
    exit 1
fi

status=$(printf '%s' "$password" | panel -o /dev/null -w '%{http_code}' \
    --data-urlencode "email=$email" --data-urlencode 'password@-' "$server/panel/login")
if [ "$status" != 303 ]; then
    echo "Could not log in as $email. Set ADMIN_EMAIL and ADMIN_PASSWORD to the server's." >&2
    exit 1
fi

PAAS_API_KEY=$(panel -d "name=$key_name" "$server/panel/api-keys" | grep -om1 'mp_[A-Za-z0-9]*')
export PAAS_API_KEY PAAS_SERVER_URL=$server

for example in "$examples"/*/; do
    name=$(basename "$example")
    echo "=== $name"
    cp -r "$example" "$work/$name"
    echo "{\"subdomain\": \"$name.localhost\"}" > "$work/$name/mini-paas.json"
    (cd "$work/$name" && "$cli" deploy)
done
echo "Done. See $server/panel"
