#!/bin/sh
# Install a prebuilt Timbre binary on Linux x86_64 or arm64, or macOS arm64:
#
#   curl -fsSL https://raw.githubusercontent.com/gettimbre/timbre/main/install.sh | sh
#
# TIMBRE_VERSION     release tag to install (default: the latest release)
# TIMBRE_INSTALL_DIR where the binary goes (default: $HOME/.local/bin)
# TIMBRE_BASE_URL    a directory holding the archives and SHA256SUMS.txt, used
#                    instead of the release downloads; for testing this script
#                    against a local copy

set -eu

repo=gettimbre/timbre

fail() {
    printf 'timbre install: %s\n' "$*" >&2
    exit 1
}

os=$(uname -s)
arch=$(uname -m)
# A shell under Rosetta reports x86_64 on an arm64 Mac.
if [ "$os" = Darwin ] && [ "$arch" = x86_64 ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = 1 ]; then
    arch=arm64
fi
case "$os/$arch" in
    Linux/x86_64 | Linux/amd64) target=x86_64-unknown-linux-gnu ;;
    Linux/aarch64 | Linux/arm64) target=aarch64-unknown-linux-gnu ;;
    Darwin/arm64 | Darwin/aarch64) target=aarch64-apple-darwin ;;
    *) fail "no prebuilt binary for $os $arch; build from source: https://github.com/$repo#build-from-source" ;;
esac

token=${GITHUB_TOKEN:-${GH_TOKEN:-}}
case "$token" in
    *[!A-Za-z0-9_]*) fail "GITHUB_TOKEN or GH_TOKEN holds characters a GitHub token never has" ;;
esac

if command -v curl >/dev/null 2>&1; then
    fetch() { curl -fsSL -o "$2" "$1"; }
    fetch_api() {
        if [ -n "$token" ]; then
            printf 'header = "Authorization: Bearer %s"\n' "$token" | curl -fsSL -K - -o "$2" "$1"
        else
            curl -fsSL -o "$2" "$1"
        fi
    }
    resolve_latest_redirect() {
        url=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$1/releases/latest" 2>/dev/null || true)
        case "$url" in
            */releases/tag/*) printf '%s\n' "${url##*/releases/tag/}" ;;
        esac
    }
elif command -v wget >/dev/null 2>&1; then
    fetch() { wget -q -O "$2" "$1"; }
    fetch_api() {
        if [ -n "$token" ]; then
            (
                umask 077
                printf 'header = Authorization: Bearer %s\n' "$token" >"$tmp/wgetrc"
            )
            WGETRC="$tmp/wgetrc" wget -q -O "$2" "$1"
        else
            wget -q -O "$2" "$1"
        fi
    }
    resolve_latest_redirect() {
        url=$(wget --max-redirect=5 --spider -S "https://github.com/$1/releases/latest" 2>&1 |
            awk 'tolower($1) == "location:" { gsub(/\r/, "", $2); loc = $2 } END { print loc }')
        case "$url" in
            */releases/tag/*) printf '%s\n' "${url##*/releases/tag/}" ;;
        esac
    }
else
    fail "curl or wget is required"
fi

if command -v sha256sum >/dev/null 2>&1; then
    sha256() { sha256sum "$1" | cut -d ' ' -f 1; }
elif command -v shasum >/dev/null 2>&1; then
    sha256() { shasum -a 256 "$1" | cut -d ' ' -f 1; }
else
    fail "sha256sum or shasum is required to verify the download"
fi

tmp=$(mktemp -d 2>/dev/null || mktemp -d -t timbre)
trap 'rm -rf "$tmp"' EXIT INT TERM

version=${TIMBRE_VERSION:-}
case "$version" in "" | v*) ;; *) version=v$version ;; esac
if [ -z "$version" ]; then
    if fetch_api "https://api.github.com/repos/$repo/releases/latest" "$tmp/latest.json"; then
        version=$(sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' "$tmp/latest.json" | head -n 1)
    fi
    if [ -z "$version" ]; then
        version=$(resolve_latest_redirect "$repo")
    fi
    [ -n "$version" ] || fail "could not look up the latest release; set TIMBRE_VERSION=vX.Y.Z"
fi

archive="timbre-$version-$target.tar.gz"
base=${TIMBRE_BASE_URL:-https://github.com/$repo/releases/download/$version}
printf 'Downloading %s\n' "$archive"
fetch "$base/$archive" "$tmp/$archive" || fail "could not download $base/$archive"
fetch "$base/SHA256SUMS.txt" "$tmp/SHA256SUMS.txt" || fail "could not download $base/SHA256SUMS.txt"

expected=$(awk -v name="$archive" '$2 == name || $2 == "*" name { print $1 }' "$tmp/SHA256SUMS.txt")
[ -n "$expected" ] || fail "$archive is not listed in SHA256SUMS.txt"
actual=$(sha256 "$tmp/$archive")
[ "$actual" = "$expected" ] || fail "SHA-256 mismatch for $archive: expected $expected, got $actual"
printf 'SHA-256 verified\n'

mkdir "$tmp/unpacked"
tar -xzf "$tmp/$archive" -C "$tmp/unpacked"
[ -f "$tmp/unpacked/timbre" ] || fail "the archive holds no timbre binary"

dir=${TIMBRE_INSTALL_DIR:-$HOME/.local/bin}
mkdir -p "$dir"
# Copy next to the target, then rename: a running timbre keeps its old inode.
cp "$tmp/unpacked/timbre" "$dir/.timbre.new"
chmod 755 "$dir/.timbre.new"
mv -f "$dir/.timbre.new" "$dir/timbre"
printf 'Installed %s\n' "$dir/timbre"

case ":$PATH:" in
    *":$dir:"*) ;;
    *) printf "%s is not on PATH; add it, e.g.:\n  export PATH=\"%s:\$PATH\"\n" "$dir" "$dir" ;;
esac

"$dir/timbre" --version
