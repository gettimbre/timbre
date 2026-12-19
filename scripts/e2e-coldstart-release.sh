#!/usr/bin/env bash
# End-to-end release-install-to-working-app verification harness for Timbre.
# Packages freshly built release binaries into local tarballs + SHA256SUMS.txt,
# runs the real installer scripts into a blank isolated HOME/XDG sandbox, and
# verifies CLI flags, XDG config discovery, plugin sync/verify, doctor, live
# self-signed HTTPS serve, health/status/API auth/RBAC, logs, and redacted
# bugreport generation.

set -euo pipefail

TIMBRE_REPO="${TIMBRE_REPO:-/home/lunateque/timbre}"
PROVIDERS_REPO="${PROVIDERS_REPO:-/home/lunateque/timbre-providers}"
CLIENT_REPO="${CLIENT_REPO:-/home/lunateque/timbre-client}"

VERSION=$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$TIMBRE_REPO/Cargo.toml" | head -n 1)
TAG="v${VERSION}"
TARGET="x86_64-unknown-linux-gnu"

SANDBOX=$(mktemp -d /tmp/timbre-release-e2e-XXXXXX)
SERVER_PID=""
HTTP_PID=""

cleanup() {
    if [ -n "$SERVER_PID" ] && kill -0 "$SERVER_PID" 2>/dev/null; then
        kill -TERM "$SERVER_PID" 2>/dev/null || true
        wait "$SERVER_PID" 2>/dev/null || true
    fi
    if [ -n "$HTTP_PID" ] && kill -0 "$HTTP_PID" 2>/dev/null; then
        kill -TERM "$HTTP_PID" 2>/dev/null || true
        wait "$HTTP_PID" 2>/dev/null || true
    fi
    rm -rf "$SANDBOX"
}
trap cleanup EXIT INT TERM

step() {
    printf '\n==> %s\n' "$*"
}

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    exit 1
}

assert_contains() {
    local haystack="$1" needle="$2" label="$3"
    if ! printf '%s' "$haystack" | grep -Fq "$needle"; then
        fail "$label: expected to find '$needle' in:\n$haystack"
    fi
}

assert_not_contains() {
    local haystack="$1" needle="$2" label="$3"
    if printf '%s' "$haystack" | grep -Fq "$needle"; then
        fail "$label: secret/forbidden string '$needle' leaked!"
    fi
}

step "1. Verify release binaries exist (v${VERSION})"
SERVER_BIN="$TIMBRE_REPO/target/release/timbre"
DESKTOP_BIN="$CLIENT_REPO/target/release/timbre-desktop"
[ -x "$SERVER_BIN" ] || fail "missing release server binary: $SERVER_BIN"
[ -x "$DESKTOP_BIN" ] || fail "missing release desktop binary: $DESKTOP_BIN"

PLUGIN_BINS=()
for b in "$PROVIDERS_REPO"/target/release/provider-*; do
    if [ -f "$b" ] && [ -x "$b" ] && [[ "$b" != *.d ]]; then
        PLUGIN_BINS+=("$b")
    fi
done
[ "${#PLUGIN_BINS[@]}" -gt 0 ] || fail "no release provider-* binaries found in $PROVIDERS_REPO/target/release"
printf 'Found server, desktop, and %d provider plugin binaries.\n' "${#PLUGIN_BINS[@]}"

step "2. Package release tarballs + SHA256SUMS.txt"
DIST="$SANDBOX/dist"
mkdir -p "$DIST/server" "$DIST/client" "$DIST/providers"

STAGE="$SANDBOX/stage"
mkdir -p "$STAGE/server" "$STAGE/client" "$STAGE/providers"
cp "$SERVER_BIN" "$STAGE/server/timbre"
tar -C "$STAGE/server" -czf "$DIST/server/timbre-${TAG}-${TARGET}.tar.gz" timbre
(cd "$DIST/server" && sha256sum "timbre-${TAG}-${TARGET}.tar.gz" > SHA256SUMS.txt)

cp "$DESKTOP_BIN" "$STAGE/client/timbre-desktop"
tar -C "$STAGE/client" -czf "$DIST/client/timbre-desktop-${TAG}-${TARGET}.tar.gz" timbre-desktop
(cd "$DIST/client" && sha256sum "timbre-desktop-${TAG}-${TARGET}.tar.gz" > SHA256SUMS.txt)

for b in "${PLUGIN_BINS[@]}"; do
    cp "$b" "$STAGE/providers/$(basename "$b")"
done
(cd "$STAGE/providers" && tar -czf "$DIST/providers/timbre-providers-${TAG}-${TARGET}.tar.gz" provider-*)
(cd "$DIST/providers" && sha256sum "timbre-providers-${TAG}-${TARGET}.tar.gz" > SHA256SUMS.txt)

DIST_PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')
python3 -m http.server "$DIST_PORT" --bind 127.0.0.1 --directory "$DIST" >/dev/null 2>&1 &
HTTP_PID=$!
sleep 0.3

step "3. Run real installers into completely blank isolated HOME/XDG"
ISO_HOME="$SANDBOX/home"
mkdir -p "$ISO_HOME" "$ISO_HOME/music" "$ISO_HOME/run" "$ISO_HOME/empty-cwd"
chmod 700 "$ISO_HOME/run"

export HOME="$ISO_HOME"
export XDG_CONFIG_HOME="$ISO_HOME/.config"
export XDG_DATA_HOME="$ISO_HOME/.local/share"
export XDG_CACHE_HOME="$ISO_HOME/.cache"
export XDG_RUNTIME_DIR="$ISO_HOME/run"
export PATH="$ISO_HOME/.local/bin:$PATH"
unset WAYLAND_DISPLAY DISPLAY TIMBRE_CONFIG TIMBRE_SERVER__DATA_DIR TIMBRE_HTTP__LISTEN || true

TIMBRE_VERSION="$TAG" TIMBRE_BASE_URL="http://127.0.0.1:${DIST_PORT}/server" \
    sh "$TIMBRE_REPO/install.sh"
TIMBRE_VERSION="$TAG" TIMBRE_BASE_URL="http://127.0.0.1:${DIST_PORT}/client" TIMBRE_NO_SHORTCUT=1 \
    sh "$CLIENT_REPO/install.sh"
TIMBRE_PROVIDERS_VERSION="$TAG" TIMBRE_PROVIDERS_BASE_URL="http://127.0.0.1:${DIST_PORT}/providers" \
    sh "$PROVIDERS_REPO/install.sh"

INSTALLED_TIMBRE="$ISO_HOME/.local/bin/timbre"
INSTALLED_DESKTOP="$ISO_HOME/.local/bin/timbre-desktop"
[ -x "$INSTALLED_TIMBRE" ] || fail "timbre not installed"
[ -x "$INSTALLED_DESKTOP" ] || fail "timbre-desktop not installed"

step "4. Verify CLI --version / --help exit codes without Wayland or config"
ver_out=$("$INSTALLED_TIMBRE" --version)
assert_contains "$ver_out" "timbre ${VERSION}" "timbre --version"

help_out=$("$INSTALLED_TIMBRE" --help)
assert_contains "$help_out" "doctor" "timbre --help lists doctor"
assert_contains "$help_out" "plugin" "timbre --help lists plugin"
assert_contains "$help_out" "bugreport" "timbre --help lists bugreport"
assert_not_contains "$help_out" "hello" "prod help must not list sample hello module"

init_help=$("$INSTALLED_TIMBRE" init --help)
assert_contains "$init_help" "usage: timbre init" "timbre init --help exits 0"

desk_ver=$("$INSTALLED_DESKTOP" --version)
assert_contains "$desk_ver" "timbre-desktop" "timbre-desktop --version exits 0"
desk_help=$("$INSTALLED_DESKTOP" --help)
assert_contains "$desk_help" "Usage: timbre-desktop" "timbre-desktop --help exits 0 headless"
[ ! -d "$XDG_DATA_HOME/timbre/crashes" ] || fail "timbre-desktop --help must not write crash files"

step "5. Verify timbre db check never silently creates ./data/timbre.db without config"
(
    cd "$ISO_HOME/empty-cwd"
    if "$INSTALLED_TIMBRE" db check >/dev/null 2>&1; then
        fail "timbre db check without config should exit non-zero"
    fi
)
[ ! -e "$ISO_HOME/empty-cwd/data" ] || fail "timbre db check created stray ./data directory"

step "6. Run timbre init (XDG defaults) -> timbre plugin sync -> timbre doctor --json"
PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')

init_out=$("$INSTALLED_TIMBRE" init \
    --music "$ISO_HOME/music" \
    --listen "127.0.0.1:${PORT}" \
    --tls self-signed \
    --admin e2e_admin \
    --device laptop </dev/null)
ADMIN_KEY=$(printf '%s\n' "$init_out" | sed -n -e '/^Wrote /q' -e '/^[A-Za-z0-9_-]\{20,\}$/p' | tail -n 1)
[ -n "$ADMIN_KEY" ] || fail "timbre init did not emit an admin device key"
[ -f "$XDG_CONFIG_HOME/timbre/timbre.toml" ] || fail "timbre init did not write XDG config"

# Also add a regular non-admin user to test RBAC on /api/v1/diagnostics/bundle.
"$INSTALLED_TIMBRE" user add e2e_listener >/dev/null
LISTENER_KEY=$("$INSTALLED_TIMBRE" device issue e2e_listener phone | grep -E '^[A-Za-z0-9_-]{20,}$' | tail -n 1)
[ -n "$LISTENER_KEY" ] || fail "could not issue regular listener device key"

sync_out=$("$INSTALLED_TIMBRE" plugin sync)
assert_contains "$sync_out" "Synced" "timbre plugin sync"
"$INSTALLED_TIMBRE" plugin verify >/dev/null
"$INSTALLED_TIMBRE" plugin list --json | python3 -c 'import json,sys; d=json.load(sys.stdin); assert len(d["plugins"]) > 0 and all(p["status"]=="ok" for p in d["plugins"])'

doc_json=$("$INSTALLED_TIMBRE" doctor --json)
printf '%s' "$doc_json" | python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["ok"] is True, d'

step "7. Boot installed timbre serve via XDG auto-discovery (no --config) and verify live HTTPS"
(
    cd "$ISO_HOME/empty-cwd"
    exec "$INSTALLED_TIMBRE" serve
) >"$SANDBOX/serve.stdout" 2>&1 &
SERVER_PID=$!

READY=0
for _ in $(seq 1 40); do
    if "$INSTALLED_TIMBRE" health >/dev/null 2>&1; then
        READY=1
        break
    fi
    sleep 0.25
done
[ "$READY" = 1 ] || fail "server did not become healthy in time:\n$(cat "$SANDBOX/serve.stdout")"

health_human=$("$INSTALLED_TIMBRE" health)
assert_contains "$health_human" "ok https://127.0.0.1:${PORT}" "timbre health human output"
health_json=$("$INSTALLED_TIMBRE" health --json)
printf '%s' "$health_json" | python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["ok"] is True and d["status"] < 500, d'

status_human=$("$INSTALLED_TIMBRE" status)
assert_contains "$status_human" "running at https://127.0.0.1:${PORT}" "timbre status human output"
status_json=$("$INSTALLED_TIMBRE" status --json)
printf '%s' "$status_json" | python3 -c "import json,sys; d=json.load(sys.stdin); assert d['server']['running'] is True and d['server']['server_version']=='${VERSION}', d"

step "8. Verify API auth, admin-gated diagnostics bundle, and disabled hello module"
caps=$(curl -sk "https://127.0.0.1:${PORT}/api/v1/capabilities")
assert_contains "$caps" "\"server_version\":\"${VERSION}\"" "capabilities server_version"
ping_json=$(curl -sk "https://127.0.0.1:${PORT}/rest/ping.view?f=json&v=1.16.1&c=e2e")
assert_contains "$ping_json" "\"serverVersion\":\"${VERSION}\"" "subsonic ping serverVersion"

me_code=$(curl -sk -o /dev/null -w '%{http_code}' -H "X-Timbre-Key: ${ADMIN_KEY}" "https://127.0.0.1:${PORT}/api/v1/auth/me")
[ "$me_code" = "200" ] || fail "/api/v1/auth/me returned $me_code"

diag_unauth=$(curl -sk -o /dev/null -w '%{http_code}' "https://127.0.0.1:${PORT}/api/v1/diagnostics/bundle")
[ "$diag_unauth" = "401" ] || fail "unauthenticated diagnostics bundle returned $diag_unauth (expected 401)"

diag_user=$(curl -sk -o /dev/null -w '%{http_code}' -H "X-Timbre-Key: ${LISTENER_KEY}" "https://127.0.0.1:${PORT}/api/v1/diagnostics/bundle")
[ "$diag_user" = "403" ] || fail "non-admin diagnostics bundle returned $diag_user (expected 403)"

diag_admin=$(curl -sk -o /dev/null -w '%{http_code}' -H "X-Timbre-Key: ${ADMIN_KEY}" "https://127.0.0.1:${PORT}/api/v1/diagnostics/bundle")
[ "$diag_admin" = "200" ] || fail "admin diagnostics bundle returned $diag_admin (expected 200)"

hello_code=$(curl -sk -o /dev/null -w '%{http_code}' "https://127.0.0.1:${PORT}/hello")
[ "$hello_code" = "404" ] || fail "/hello returned $hello_code (expected 404 in prod build)"

step "9. Verify rolling server.log, timbre logs, and strictly redacted timbre bugreport"
LOG_PATH=$("$INSTALLED_TIMBRE" logs --path)
[ -f "$LOG_PATH" ] || fail "expected log file at $LOG_PATH"
assert_contains "$LOG_PATH" "/logs/server.log" "log file uses logs/server.log"
tail_out=$("$INSTALLED_TIMBRE" logs --tail 20)
assert_contains "$tail_out" "http.request" "timbre logs --tail 20 shows live requests"
tail_boot=$("$INSTALLED_TIMBRE" logs --tail 200)
assert_contains "$tail_boot" "timbre.started" "timbre logs shows timbre.started"

REPORT_PATH="$SANDBOX/bugreport.txt"
"$INSTALLED_TIMBRE" bugreport --output "$REPORT_PATH" >/dev/null
[ -f "$REPORT_PATH" ] || fail "bugreport file not created"
report_body=$(cat "$REPORT_PATH")
assert_contains "$report_body" "# Timbre Redacted Bug Report" "bugreport header"
assert_contains "$report_body" "## Doctor" "bugreport doctor section"
assert_contains "$report_body" "## Redacted Configuration" "bugreport config section"
assert_not_contains "$report_body" "$ADMIN_KEY" "admin device key in bugreport"
assert_not_contains "$report_body" "$LISTENER_KEY" "listener device key in bugreport"
assert_not_contains "$report_body" "$ISO_HOME" "raw HOME path in bugreport"

step "10. Verify changelogs and PowerShell installer syntax/parity"
for repo in "$TIMBRE_REPO" "$PROVIDERS_REPO" "$CLIENT_REPO"; do
    [ -f "$repo/CHANGELOG.md" ] || fail "missing CHANGELOG.md in $repo"
    grep -Fq "## ${TAG}" "$repo/CHANGELOG.md" || fail "$repo/CHANGELOG.md missing section ## ${TAG}"
done

for ps1 in "$TIMBRE_REPO/install.ps1" "$TIMBRE_REPO/install-full.ps1" "$PROVIDERS_REPO/install.ps1" "$CLIENT_REPO/install.ps1"; do
    [ -f "$ps1" ] || fail "missing $ps1"
    grep -Fq "SHA256SUMS.txt" "$ps1" || fail "$ps1 missing SHA256SUMS.txt check"
    grep -Fq ".old" "$ps1" || fail "$ps1 missing atomic .old rename-aside swap"
    grep -Fq "releases/latest" "$ps1" || fail "$ps1 missing /releases/latest fallback"
    python3 -c '
import sys
text = open(sys.argv[1], encoding="utf-8").read()
assert text.count("{") == text.count("}"), f"unbalanced braces in {sys.argv[1]}"
assert text.count("(") == text.count(")"), f"unbalanced parens in {sys.argv[1]}"
' "$ps1"
done

printf '\nALL E2E COLD-START RELEASE CHECKS PASSED (v%s)!\n' "$VERSION"
