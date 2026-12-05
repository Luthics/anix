#!/usr/bin/env bash
set -euo pipefail

image="${1:?Usage: bash packaging/docker/smoke.sh IMAGE}"
volume=$(docker volume create)
container=''

cleanup() {
    local status=$?
    if [[ -n "$container" ]]; then
        if (( status != 0 )); then
            docker logs "$container" >&2 || true
        fi
        docker rm -f "$container" >/dev/null || true
    fi
    docker volume rm "$volume" >/dev/null || true
}
trap cleanup EXIT

run=(docker run --network none --mount "type=volume,src=$volume,dst=/data")
"${run[@]}" --rm -i --entrypoint /bin/sh "$image" -s <<'SETUP'
set -eu
test "$(id -u)" -ne 0
test -x /usr/share/anix/examples/bash.agent
test -r /usr/share/anix/examples/config.toml
test -x "$HOME/.local/libexec/anix/anix-provider"
"$HOME/.local/libexec/anix/anix-provider" --version >/dev/null
test -x "$ANIX_HOOKS_DIR/pre-context.d/20-skills"
test -w "$HOME/.local/share"
test -w "$HOME/.local/state"
command -v pdftoppm >/dev/null
"$HOME/.local/libexec/anix/msh" -c ':'

cat >/data/smoke.agent <<'EOF'
Reply to the request.
EOF
cat >/data/config.toml <<'EOF'
[defaults]
provider = "mock"
model = "smoke"
shell = "msh"

[providers.mock]
bin = "/data/mock-provider"
mode = "coprocess"
EOF
cat >/data/mock-provider <<'EOF'
#!/bin/sh
while IFS= read -r request; do
    case "$request" in
        *'anix-smoke-stdin'*) reply=stdin-ok ;;
        *'anix-smoke-first'*'anix-smoke-resume'*) reply=wal-restored ;;
        *'anix-smoke-resume'*) reply=wal-missing ;;
        *'anix-smoke-first'*) reply=maildir-ok ;;
        *) reply=unexpected-input ;;
    esac
    printf '{"type":"text_delta","text":"%s"}\n' "$reply"
    printf '%s\n' '{"type":"done","finish_reason":"stop"}'
done
EOF
chmod 0755 /data/mock-provider
SETUP

reply=$(printf '%s\n' anix-smoke-stdin | "${run[@]}" --rm -i "$image" \
    --config /data/config.toml --shell none /data/smoke.agent)
[[ "$reply" == stdin-ok ]]

run_worker() {
    container=$("${run[@]}" -d "$image" --config /data/config.toml \
        --inbox /data/inbox --idle-timeout 0 -c /data/session.jsonl /data/smoke.agent)
}

stop_worker() {
    docker stop --time 10 "$container" >/dev/null
    local code
    code=$(docker wait "$container")
    if [[ "$code" != 143 ]]; then
        printf 'Expected exit 143 after SIGTERM, got %s\n' "$code" >&2
        return 1
    fi
    docker rm "$container" >/dev/null
    container=''
}

run_worker
reply=$(docker exec "$container" anix send /data/inbox --wait --timeout 15 anix-smoke-first)
[[ "$reply" == maildir-ok ]]
stop_worker

run_worker
reply=$(docker exec "$container" anix send /data/inbox --wait --timeout 15 anix-smoke-resume)
[[ "$reply" == wal-restored ]]
stop_worker

"${run[@]}" --rm "$image" fsck /data/session.jsonl
printf 'Anix runtime container smoke test passed\n'
