#!/usr/bin/env bash
# End-to-end release-install, upgrade, and resilience verification harness for Timbre.
# Packages freshly built release binaries into local tarballs + SHA256SUMS.txt
# (for both an "old" baseline and a "new" upgraded release), runs the real
# `install-full.sh` installer into a blank isolated HOME/XDG sandbox, and
# verifies:
# - Fresh install via `install-full.sh` (server + desktop + plugins + init)
# - Upgrade via `install-full.sh` (old -> new plugin bytes, SHA pin sync,
#   comment/layout preservation, disabled plugin preservation)
# - Duplicate/stray `provider-ytm-old` & `provider-ytm_bak` resilience
# - Explicit `--config <missing_path>` refusal (no silent DB creation)
# - Broken-config diagnostics in `doctor`, `doctor --json`, and `bugreport`
# - Live self-signed HTTPS serve, health/status, API auth/RBAC, logs
# - Strictly redacted `bugreport` privacy assertions (queries, usernames, IPs,
#   `$HOME`, `/mnt/...`, custom library roots) and `0600` file permissions

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
TIMBRE_REPO="${TIMBRE_REPO:-$(cd "$SCRIPT_DIR/.." && pwd)}"
PROVIDERS_REPO="${PROVIDERS_REPO:-$(cd "$TIMBRE_REPO/../timbre-providers" && pwd)}"
CLIENT_REPO="${CLIENT_REPO:-$(cd "$TIMBRE_REPO/../timbre-client" && pwd)}"

VERSION=$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$TIMBRE_REPO/Cargo.toml" | head -n 1)
TAG="v${VERSION}"
OLD_TAG="v0.1.12"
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

step "2. Package OLD (${OLD_TAG}) and NEW (${TAG}) release tarballs + SHA256SUMS.txt"
DIST="$SANDBOX/dist"
mkdir -p "$DIST/old/server" "$DIST/old/client" "$DIST/old/providers" \
         "$DIST/new/server" "$DIST/new/client" "$DIST/new/providers"

STAGE="$SANDBOX/stage"
mkdir -p "$STAGE/old/server" "$STAGE/old/client" "$STAGE/old/providers" \
         "$STAGE/new/server" "$STAGE/new/client" "$STAGE/new/providers"

# OLD release packages (with modified plugin bytes to force real SHA-256 changes on upgrade).
cp "$SERVER_BIN" "$STAGE/old/server/timbre"
tar -C "$STAGE/old/server" -czf "$DIST/old/server/timbre-${OLD_TAG}-${TARGET}.tar.gz" timbre
(cd "$DIST/old/server" && sha256sum "timbre-${OLD_TAG}-${TARGET}.tar.gz" > SHA256SUMS.txt)

cp "$DESKTOP_BIN" "$STAGE/old/client/timbre-desktop"
tar -C "$STAGE/old/client" -czf "$DIST/old/client/timbre-desktop-${OLD_TAG}-${TARGET}.tar.gz" timbre-desktop
(cd "$DIST/old/client" && sha256sum "timbre-desktop-${OLD_TAG}-${TARGET}.tar.gz" > SHA256SUMS.txt)

for b in "${PLUGIN_BINS[@]}"; do
    dst="$STAGE/old/providers/$(basename "$b")"
    cp "$b" "$dst"
    printf 'old-release-padding' >> "$dst"
    chmod 755 "$dst"
done
(cd "$STAGE/old/providers" && tar -czf "$DIST/old/providers/timbre-providers-${OLD_TAG}-${TARGET}.tar.gz" provider-*)
(cd "$DIST/old/providers" && sha256sum "timbre-providers-${OLD_TAG}-${TARGET}.tar.gz" > SHA256SUMS.txt)

# NEW release packages (real unmodified binaries).
cp "$SERVER_BIN" "$STAGE/new/server/timbre"
tar -C "$STAGE/new/server" -czf "$DIST/new/server/timbre-${TAG}-${TARGET}.tar.gz" timbre
(cd "$DIST/new/server" && sha256sum "timbre-${TAG}-${TARGET}.tar.gz" > SHA256SUMS.txt)

cp "$DESKTOP_BIN" "$STAGE/new/client/timbre-desktop"
tar -C "$STAGE/new/client" -czf "$DIST/new/client/timbre-desktop-${TAG}-${TARGET}.tar.gz" timbre-desktop
(cd "$DIST/new/client" && sha256sum "timbre-desktop-${TAG}-${TARGET}.tar.gz" > SHA256SUMS.txt)

for b in "${PLUGIN_BINS[@]}"; do
    cp "$b" "$STAGE/new/providers/$(basename "$b")"
done
(cd "$STAGE/new/providers" && tar -czf "$DIST/new/providers/timbre-providers-${TAG}-${TARGET}.tar.gz" provider-*)
(cd "$DIST/new/providers" && sha256sum "timbre-providers-${TAG}-${TARGET}.tar.gz" > SHA256SUMS.txt)

DIST_PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')
python3 -m http.server "$DIST_PORT" --bind 127.0.0.1 --directory "$DIST" >/dev/null 2>&1 &
HTTP_PID=$!
sleep 0.3

step "3. Run install-full.sh FRESH INSTALL (${OLD_TAG}) into blank isolated HOME/XDG"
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

PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')

fresh_out=$(TIMBRE_VERSION="$OLD_TAG" \
    TIMBRE_CLIENT_VERSION="$OLD_TAG" \
    TIMBRE_PROVIDERS_VERSION="$OLD_TAG" \
    TIMBRE_BASE_URL="http://127.0.0.1:${DIST_PORT}/old/server" \
    TIMBRE_CLIENT_BASE_URL="http://127.0.0.1:${DIST_PORT}/old/client" \
    TIMBRE_PROVIDERS_BASE_URL="http://127.0.0.1:${DIST_PORT}/old/providers" \
    TIMBRE_NO_SHORTCUT=1 \
    sh "$TIMBRE_REPO/install-full.sh" --client --listen "127.0.0.1:${PORT}" --music "$ISO_HOME/music")

INSTALLED_TIMBRE="$ISO_HOME/.local/bin/timbre"
INSTALLED_DESKTOP="$ISO_HOME/.local/bin/timbre-desktop"
FULL_CONFIG="$XDG_DATA_HOME/timbre/timbre.toml"
PLUGINS_DIR="$XDG_DATA_HOME/timbre/plugins"
[ -x "$INSTALLED_TIMBRE" ] || fail "timbre not installed by install-full.sh"
[ -x "$INSTALLED_DESKTOP" ] || fail "timbre-desktop not installed by install-full.sh"
[ -f "$FULL_CONFIG" ] || fail "install-full.sh did not create $FULL_CONFIG"

ADMIN_KEY=$(printf '%s\n' "$fresh_out" | sed -n 's/.*with the device key \([A-Za-z0-9_-]\{20,\}\).*/\1/p' | tail -n 1)
[ -n "$ADMIN_KEY" ] || fail "install-full.sh did not print initial admin device key"

"$INSTALLED_TIMBRE" --config "$FULL_CONFIG" plugin verify >/dev/null

# Add custom comments, a second music root for privacy tests, and disable one plugin before upgrade.
FIRST_PLUGIN_ID=$(basename "${PLUGIN_BINS[0]}")
FIRST_PLUGIN_ID="${FIRST_PLUGIN_ID#provider-}"
{
    printf '# Custom operator top comment must survive upgrade\n'
    cat "$FULL_CONFIG"
} > "$FULL_CONFIG.commented"
mv "$FULL_CONFIG.commented" "$FULL_CONFIG"
"$INSTALLED_TIMBRE" --config "$FULL_CONFIG" plugin disable "$FIRST_PLUGIN_ID" >/dev/null

step "4. Run install-full.sh UPGRADE (${OLD_TAG} -> ${TAG}) and verify comments + SHA pins + disabled flag"
upgrade_out=$(TIMBRE_VERSION="$TAG" \
    TIMBRE_CLIENT_VERSION="$TAG" \
    TIMBRE_PROVIDERS_VERSION="$TAG" \
    TIMBRE_BASE_URL="http://127.0.0.1:${DIST_PORT}/new/server" \
    TIMBRE_CLIENT_BASE_URL="http://127.0.0.1:${DIST_PORT}/new/client" \
    TIMBRE_PROVIDERS_BASE_URL="http://127.0.0.1:${DIST_PORT}/new/providers" \
    TIMBRE_NO_SHORTCUT=1 \
    sh "$TIMBRE_REPO/install-full.sh" --client)

assert_contains "$upgrade_out" "Updated plugin SHA-256 pins" "install-full.sh upgrade synced pins"
upgraded_toml=$(cat "$FULL_CONFIG")
assert_contains "$upgraded_toml" "# Custom operator top comment must survive upgrade" "upgrade preserved TOML comments"
assert_contains "$upgraded_toml" "enabled = false" "upgrade preserved disabled plugin state"
"$INSTALLED_TIMBRE" --config "$FULL_CONFIG" plugin verify >/dev/null
"$INSTALLED_TIMBRE" --config "$FULL_CONFIG" plugin list --json | python3 -c 'import json,sys; d=json.load(sys.stdin); assert len(d["plugins"]) > 0 and all(p["status"]=="ok" for p in d["plugins"]), d'
"$INSTALLED_TIMBRE" --config "$FULL_CONFIG" plugin enable "$FIRST_PLUGIN_ID" >/dev/null

step "5. Verify duplicate/backup plugin resilience (provider-ytm-old, provider-ytm_bak)"
cp "$PLUGINS_DIR/provider-${FIRST_PLUGIN_ID}" "$PLUGINS_DIR/provider-ytm-old"
cp "$PLUGINS_DIR/provider-${FIRST_PLUGIN_ID}" "$PLUGINS_DIR/provider-ytm_bak"
chmod 755 "$PLUGINS_DIR/provider-ytm-old" "$PLUGINS_DIR/provider-ytm_bak"

dup_sync=$("$INSTALLED_TIMBRE" --config "$FULL_CONFIG" plugin sync --dir "$PLUGINS_DIR")
assert_contains "$dup_sync" "skipped  provider-ytm-old" "plugin sync skips provider-ytm-old"
assert_contains "$dup_sync" "skipped  provider-ytm_bak" "plugin sync skips provider-ytm_bak"
assert_not_contains "$(cat "$FULL_CONFIG")" "ytm-old" "ytm-old never written to timbre.toml"
assert_not_contains "$(cat "$FULL_CONFIG")" "ytm_bak" "ytm_bak never written to timbre.toml"
"$INSTALLED_TIMBRE" --config "$FULL_CONFIG" plugin verify >/dev/null
doc_json=$("$INSTALLED_TIMBRE" --config "$FULL_CONFIG" doctor --json)
printf '%s' "$doc_json" | python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["ok"] is True, d'

step "6. Verify CLI flags, typo --config refusal, and broken-config diagnostics"
ver_out=$("$INSTALLED_TIMBRE" --version)
assert_contains "$ver_out" "timbre ${VERSION}" "timbre --version"
help_out=$("$INSTALLED_TIMBRE" --help)
assert_contains "$help_out" "doctor" "timbre --help lists doctor"
assert_not_contains "$help_out" "hello" "prod help must not list hello"
desk_ver=$("$INSTALLED_DESKTOP" --version)
assert_contains "$desk_ver" "timbre-desktop" "timbre-desktop --version exits 0"
desk_help=$("$INSTALLED_DESKTOP" --help)
assert_contains "$desk_help" "Usage: timbre-desktop" "timbre-desktop --help exits 0 headless"

# Explicit typo --config must fail loudly and NEVER create ./data/timbre.db.
(
    cd "$ISO_HOME/empty-cwd"
    typo_out=$("$INSTALLED_TIMBRE" --config ./timbre-typo.toml serve 2>&1 || true)
    assert_contains "$typo_out" "config file not found" "typo --config error message"
    if "$INSTALLED_TIMBRE" --config ./timbre-typo.toml status >/dev/null 2>&1; then
        fail "timbre --config ./timbre-typo.toml status must exit non-zero"
    fi
)
[ ! -e "$ISO_HOME/empty-cwd/data" ] || fail "typo --config created stray ./data directory"

# Broken TOML: doctor & bugreport must still run and surface exact file + line!
BROKEN_CFG="$SANDBOX/broken.toml"
printf '[server]\nbad_syntax = =\n' > "$BROKEN_CFG"
broken_doc=$("$INSTALLED_TIMBRE" --config "$BROKEN_CFG" doctor 2>&1 || true)
assert_contains "$broken_doc" "[fail] config" "doctor marks broken config as fail"
assert_contains "$broken_doc" "broken.toml:2:" "doctor prints broken config path and line"
broken_doc_json=$("$INSTALLED_TIMBRE" --config "$BROKEN_CFG" doctor --json 2>&1 || true)
assert_contains "$broken_doc_json" "broken.toml:2:" "doctor --json includes broken config path and line"
BROKEN_REPORT="$SANDBOX/broken-bugreport.txt"
"$INSTALLED_TIMBRE" --config "$BROKEN_CFG" bugreport --output "$BROKEN_REPORT" >/dev/null
assert_contains "$(cat "$BROKEN_REPORT")" "broken.toml:2:" "bugreport includes broken config path and line"

step "7. Boot live HTTPS server, issue search requests, and verify RBAC"
"$INSTALLED_TIMBRE" --config "$FULL_CONFIG" user add e2e_listener >/dev/null
LISTENER_KEY=$("$INSTALLED_TIMBRE" --config "$FULL_CONFIG" device issue e2e_listener phone | grep -E '^[A-Za-z0-9_-]{20,}$' | tail -n 1)
[ -n "$LISTENER_KEY" ] || fail "could not issue regular listener device key"

# Add a distinctive /mnt music root to config to verify privacy scrubbing.
python3 - "$FULL_CONFIG" <<'PY'
import sys
p = sys.argv[1]
txt = open(p, encoding="utf-8").read()
txt = txt.replace('roots = [', 'roots = ["/mnt/secret_nas/flac_vault", ')
open(p, "w", encoding="utf-8").write(txt)
PY

(
    cd "$ISO_HOME/empty-cwd"
    exec "$INSTALLED_TIMBRE" --config "$FULL_CONFIG" serve
) >"$SANDBOX/serve.stdout" 2>&1 &
SERVER_PID=$!

READY=0
for _ in $(seq 1 40); do
    if "$INSTALLED_TIMBRE" --config "$FULL_CONFIG" health >/dev/null 2>&1; then
        READY=1
        break
    fi
    sleep 0.25
done
[ "$READY" = 1 ] || fail "server did not become healthy in time:\n$(cat "$SANDBOX/serve.stdout")"

caps=$(curl -sk "https://127.0.0.1:${PORT}/api/v1/capabilities")
assert_contains "$caps" "\"server_version\":\"${VERSION}\"" "capabilities server_version"
ping_json=$(curl -sk "https://127.0.0.1:${PORT}/rest/ping.view?f=json&v=1.16.1&c=e2e")
assert_contains "$ping_json" "\"serverVersion\":\"${VERSION}\"" "subsonic ping serverVersion"

diag_unauth=$(curl -sk -o /dev/null -w '%{http_code}' "https://127.0.0.1:${PORT}/api/v1/diagnostics/bundle")
[ "$diag_unauth" = "401" ] || fail "unauthenticated diagnostics bundle returned $diag_unauth (expected 401)"
diag_user=$(curl -sk -o /dev/null -w '%{http_code}' -H "X-Timbre-Key: ${LISTENER_KEY}" "https://127.0.0.1:${PORT}/api/v1/diagnostics/bundle")
[ "$diag_user" = "403" ] || fail "non-admin diagnostics bundle returned $diag_user (expected 403)"
diag_admin=$(curl -sk -o /dev/null -w '%{http_code}' -H "X-Timbre-Key: ${ADMIN_KEY}" "https://127.0.0.1:${PORT}/api/v1/diagnostics/bundle")
[ "$diag_admin" = "200" ] || fail "admin diagnostics bundle returned $diag_admin (expected 200)"

# Trigger search requests with sensitive query terms so they land in server.log.
curl -sk -o /dev/null -H "X-Timbre-Key: ${ADMIN_KEY}" \
    "https://127.0.0.1:${PORT}/api/v1/search?q=PrivateSearchTerm888"
curl -sk -o /dev/null \
    "https://127.0.0.1:${PORT}/rest/search3.view?query=SuperSecretQuery999&u=e2e_listener&f=json&v=1.16.1&c=e2e"
sleep 0.2

step "8. Verify bugreport privacy scrub (queries, users, IPs, paths) and 0600 mode"
REPORT_PATH="$SANDBOX/bugreport.txt"
# Pre-create with overly broad 0644 permissions to prove bugreport tightens to 0600.
touch "$REPORT_PATH"
chmod 644 "$REPORT_PATH"
"$INSTALLED_TIMBRE" --config "$FULL_CONFIG" bugreport --output "$REPORT_PATH" >/dev/null
[ -f "$REPORT_PATH" ] || fail "bugreport file not created"
mode=$(stat -c '%a' "$REPORT_PATH")
[ "$mode" = "600" ] || fail "bugreport permissions should be 600, got $mode"

report_body=$(cat "$REPORT_PATH")
assert_contains "$report_body" "# Timbre Redacted Bug Report" "bugreport header"
assert_contains "$report_body" "## Doctor" "bugreport doctor section"
assert_contains "$report_body" "## Redacted Configuration" "bugreport config section"
for secret in \
    "$ADMIN_KEY" \
    "$LISTENER_KEY" \
    "$ISO_HOME" \
    "PrivateSearchTerm888" \
    "SuperSecretQuery999" \
    "e2e_listener" \
    "127.0.0.1" \
    "/mnt/secret_nas" \
    "flac_vault"
do
    assert_not_contains "$report_body" "$secret" "privacy leak check ($secret)"
done

step "9. Verify changelogs and PowerShell installer syntax/parity"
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

printf '\nALL E2E COLD-START + UPGRADE + PRIVACY CHECKS PASSED (v%s)!\n' "$VERSION"
