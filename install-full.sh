#!/bin/sh
# Install the whole Timbre stack on Linux or macOS: the server, the desktop
# client and every prebuilt source plugin, then write a starter config:
#
#   curl -fsSL https://raw.githubusercontent.com/gettimbre/timbre/main/install-full.sh | sh
#
# Options (after `sh -s --` when piped):
#   --no-client     skip the desktop client (skipped on its own on Linux
#                   without DISPLAY or WAYLAND_DISPLAY; --client forces it)
#   --no-plugins    skip the source plugins
#   --no-init       never run `timbre init`, only print the plugin blocks
#   --no-shortcut   skip the Linux launcher entry of the client
#   --music DIR     music root for a new config
#   --listen ADDR   listen address for a new config (default 127.0.0.1:4533)
#
# TIMBRE_VERSION, TIMBRE_CLIENT_VERSION, TIMBRE_PROVIDERS_VERSION
#                    release tags to install (default: each repository's latest)
# TIMBRE_INSTALL_DIR where the binaries go (default: $HOME/.local/bin)
# TIMBRE_DATA_DIR    holds timbre.toml and the data directory
#                    (default: $XDG_DATA_HOME/timbre, i.e. ~/.local/share/timbre)
# TIMBRE_PLUGINS_DIR where the plugins go (default: $TIMBRE_DATA_DIR/plugins)
# TIMBRE_MUSIC_DIR, TIMBRE_LISTEN
#                    same as --music and --listen
# TIMBRE_NO_CLIENT, TIMBRE_NO_PLUGINS, TIMBRE_NO_INIT, TIMBRE_NO_SHORTCUT
#                    set to 1 for the matching --no-* option
# GITHUB_TOKEN, GH_TOKEN
#                    optional; sent only to api.github.com against its rate limit
#
# A new config gets self-signed TLS, an admin user `admin` and a device key
# `desktop`; an existing timbre.toml is never changed.

set -eu

fail() {
    printf 'timbre install: %s\n' "$*" >&2
    exit 1
}

is_set() {
    case "${1:-}" in 1 | true | yes) return 0 ;; *) return 1 ;; esac
}

client=auto
is_set "${TIMBRE_NO_CLIENT:-}" && client=no
plugins=yes
is_set "${TIMBRE_NO_PLUGINS:-}" && plugins=no
init=yes
is_set "${TIMBRE_NO_INIT:-}" && init=no
shortcut=yes
is_set "${TIMBRE_NO_SHORTCUT:-}" && shortcut=no
music=${TIMBRE_MUSIC_DIR:-}
listen=${TIMBRE_LISTEN:-}

while [ $# -gt 0 ]; do
    case "$1" in
        --no-client) client=no ;;
        --client) client=yes ;;
        --no-plugins) plugins=no ;;
        --no-init) init=no ;;
        --no-shortcut) shortcut=no ;;
        --music)
            [ $# -ge 2 ] || fail "--music needs a directory"
            music=$2
            shift
            ;;
        --listen)
            [ $# -ge 2 ] || fail "--listen needs an address"
            listen=$2
            shift
            ;;
        *) fail "unknown option $1" ;;
    esac
    shift
done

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
    *) fail "no prebuilt binaries for $os $arch; build from source: https://github.com/gettimbre/timbre#build-from-source" ;;
esac
# The client and the plugins ship for fewer targets than the server.
case "$target" in
    aarch64-unknown-linux-gnu) extras=no ;;
    *) extras=yes ;;
esac

if [ "$client" = auto ]; then
    if [ "$extras" = no ]; then
        client=no
        printf 'No prebuilt desktop client for %s; skipping it\n' "$target"
    elif [ "$os" = Linux ] && [ -z "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ]; then
        client=no
        printf 'No DISPLAY or WAYLAND_DISPLAY; skipping the desktop client (--client installs it anyway)\n'
    else
        client=yes
    fi
fi
if [ "$plugins" = yes ] && [ "$extras" = no ]; then
    plugins=no
    printf 'No prebuilt plugins for %s; skipping them\n' "$target"
fi

token=${GITHUB_TOKEN:-${GH_TOKEN:-}}
case "$token" in
    *[!A-Za-z0-9_]*) fail "GITHUB_TOKEN or GH_TOKEN holds characters a GitHub token never has" ;;
esac
# The token goes through a config file or stdin, never argv, where any local
# user could read it from the process list.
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
    fail "sha256sum or shasum is required to verify the downloads"
fi

tmp=$(mktemp -d 2>/dev/null || mktemp -d -t timbre)
trap 'rm -rf "$tmp"' EXIT INT TERM

# download REPO VERSION PREFIX [BASE_URL]: fetch PREFIX-<tag>-<target>.tar.gz
# of REPO, check it against SHA256SUMS.txt and unpack it into $unpacked.
download() {
    repo=$1
    version=$2
    prefix=$3
    override_base=${4:-}
    case "$version" in "" | v*) ;; *) version=v$version ;; esac
    work="$tmp/$prefix"
    mkdir "$work"
    if [ -z "$version" ]; then
        if fetch_api "https://api.github.com/repos/$repo/releases/latest" "$work/latest.json"; then
            version=$(tr ',' '\n' <"$work/latest.json" | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1)
        fi
        if [ -z "$version" ]; then
            version=$(resolve_latest_redirect "$repo")
        fi
        [ -n "$version" ] || fail "could not look up the latest release of $repo"
    fi
    archive="$prefix-$version-$target.tar.gz"
    base=${override_base:-https://github.com/$repo/releases/download/$version}
    printf 'Downloading %s\n' "$archive"
    fetch "$base/$archive" "$work/$archive" || fail "could not download $base/$archive"
    fetch "$base/SHA256SUMS.txt" "$work/SHA256SUMS.txt" || fail "could not download $base/SHA256SUMS.txt"
    expected=$(awk -v name="$archive" '$2 == name || $2 == "*" name { print $1 }' "$work/SHA256SUMS.txt")
    [ -n "$expected" ] || fail "$archive is not listed in SHA256SUMS.txt"
    actual=$(sha256 "$work/$archive")
    [ "$actual" = "$expected" ] || fail "SHA-256 mismatch for $archive: expected $expected, got $actual"
    printf 'SHA-256 verified\n'
    unpacked="$work/unpacked"
    mkdir "$unpacked"
    tar -xzf "$work/$archive" -C "$unpacked"
}

# place SRC DEST: copy next to DEST, then rename, so a running copy keeps its
# old inode.
place() {
    dest_dir=$(dirname "$2")
    dest_name=$(basename "$2")
    cp "$1" "$dest_dir/.$dest_name.new"
    chmod 755 "$dest_dir/.$dest_name.new"
    mv -f "$dest_dir/.$dest_name.new" "$2"
}

toml_string() {
    printf '"%s"' "$(printf '%s' "$1" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g')"
}

dir=${TIMBRE_INSTALL_DIR:-$HOME/.local/bin}
data=${TIMBRE_DATA_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/timbre}
plugins_dir=${TIMBRE_PLUGINS_DIR:-$data/plugins}
config="$data/timbre.toml"
# A newline in these paths would end a string in the plugin blocks or the
# launcher entry and start a line of its own there.
for path in "$dir" "$plugins_dir"; do
    case "$path" in
        *[[:cntrl:]]*) fail "control characters are not allowed in a path: $path" ;;
    esac
done
mkdir -p "$dir"

download gettimbre/timbre "${TIMBRE_VERSION:-}" timbre "${TIMBRE_BASE_URL:-}"
[ -f "$unpacked/timbre" ] || fail "the server archive holds no timbre binary"
server="$dir/timbre"
place "$unpacked/timbre" "$server"
printf 'Installed %s\n' "$server"

if [ "$client" = yes ]; then
    download gettimbre/timbre-client "${TIMBRE_CLIENT_VERSION:-}" timbre-desktop "${TIMBRE_CLIENT_BASE_URL:-}"
    [ -f "$unpacked/timbre-desktop" ] || fail "the client archive holds no timbre-desktop binary"
    place "$unpacked/timbre-desktop" "$dir/timbre-desktop"
    printf 'Installed %s\n' "$dir/timbre-desktop"
    if [ "$os" = Linux ] && [ "$shortcut" = yes ]; then
        share=${XDG_DATA_HOME:-$HOME/.local/share}
        if [ -f "$unpacked/timbre.png" ]; then
            mkdir -p "$share/icons/hicolor/256x256/apps"
            cp "$unpacked/timbre.png" "$share/icons/hicolor/256x256/apps/timbre.png"
            chmod 644 "$share/icons/hicolor/256x256/apps/timbre.png"
            # Icon theme caches notice a new icon by the theme directory's mtime.
            touch "$share/icons/hicolor" 2>/dev/null || true
        fi
        exec_arg=$(printf '%s' "$dir/timbre-desktop" | sed -e 's/\\/\\\\/g' -e 's/["`$]/\\&/g' -e 's/%/%%/g')
        mkdir -p "$share/applications"
        cat >"$share/applications/.timbre.desktop.new" <<ENTRY
[Desktop Entry]
Type=Application
Name=Timbre
GenericName=Music Player
Comment=Desktop client for a Timbre music server
Exec="$exec_arg"
Icon=timbre
Terminal=false
Categories=AudioVideo;Audio;Player;
Keywords=music;player;audio;
StartupWMClass=app.timbre.desktop
ENTRY
        mv -f "$share/applications/.timbre.desktop.new" "$share/applications/timbre.desktop"
        if command -v update-desktop-database >/dev/null 2>&1; then
            update-desktop-database "$share/applications" >/dev/null 2>&1 || true
        fi
        printf 'Added the launcher entry %s\n' "$share/applications/timbre.desktop"
    fi
fi

blocks="$tmp/plugins.toml"
: >"$blocks"
if [ "$plugins" = yes ]; then
    download gettimbre/timbre-providers "${TIMBRE_PROVIDERS_VERSION:-}" timbre-providers "${TIMBRE_PROVIDERS_BASE_URL:-}"
    mkdir -p "$plugins_dir"
    # Plugin ids come from the binaries the release ships: provider-<id>.
    find "$unpacked" -type f -name 'provider-*' | sort >"$tmp/plugins.list"
    while IFS= read -r binary; do
        id=${binary##*/}
        id=${id#provider-}
        case "$id" in
            [a-z]*) ;;
            *) id= ;;
        esac
        case "$id" in
            *[!a-z0-9_]*) id= ;;
        esac
        if [ -z "$id" ]; then
            printf 'Skipped %s: not a valid plugin id\n' "${binary##*/}"
            continue
        fi
        dest="$plugins_dir/provider-$id"
        place "$binary" "$dest"
        printf '\n[providers.plugins.%s]\nbinary = %s\nsha256 = "%s"\n' "$id" "$(toml_string "$dest")" "$(sha256 "$dest")" >>"$blocks"
        printf 'Installed %s\n' "$dest"
    done <"$tmp/plugins.list"
    [ -s "$blocks" ] || fail "the plugin archive holds no provider-* binaries"
fi

key=
if [ -f "$config" ]; then
    if [ -s "$blocks" ]; then
        if "$server" --config "$config" plugin sync --dir "$plugins_dir" >/dev/null 2>&1; then
            "$server" --config "$config" plugin verify >/dev/null 2>&1 ||
                fail "updated plugin pins in $config failed verification"
            printf 'Updated plugin SHA-256 pins in %s (comments and existing settings preserved)\n' "$config"
        else
            printf '\n%s exists. Run the following command to refresh plugin pins and restart the server:\n' "$config"
            printf '  "%s" --config "%s" plugin sync --dir "%s"\n\n' "$server" "$config" "$plugins_dir"
        fi
    fi
elif [ "$init" = no ]; then
    if [ -s "$blocks" ]; then
        printf '\nNo config was written. Add these blocks to your timbre.toml:\n'
        cat "$blocks"
        printf '\n'
    fi
else
    mkdir -p "$data"
    set -- init --output "$config" --data-dir "$data/data" --tls self-signed --admin admin --device desktop
    [ -z "$listen" ] || set -- "$@" --listen "$listen"
    [ -z "$music" ] || set -- "$@" --music "$music"
    "$server" "$@" </dev/null >"$tmp/init.out" 2>"$tmp/init.err" || {
        cat "$tmp/init.err" "$tmp/init.out" >&2
        fail "timbre init failed"
    }
    # `device issue` prints the key on its own line before init's summary.
    key=$(sed -n -e '/^Wrote /q' -e '/^[A-Za-z0-9_-]\{20,\}$/p' "$tmp/init.out" | tail -n 1)
    sed -n '/^Wrote /p' "$tmp/init.out"
    if [ -s "$blocks" ]; then
        if "$server" --config "$config" plugin sync --dir "$plugins_dir" >/dev/null 2>&1; then
            "$server" --config "$config" plugin verify >/dev/null 2>&1 || {
                [ -z "$key" ] || printf 'Device key (save this): %s\n' "$key" >&2
                fail "generated plugin configuration failed verification"
            }
            printf 'Synced %s plugin(s) into %s\n' "$(grep -c '^\[providers\.plugins\.' "$blocks")" "$config"
        else
            cat "$blocks" >>"$config"
            printf 'Added %s plugin blocks to %s\n' "$(grep -c '^\[providers\.plugins\.' "$blocks")" "$config"
        fi
    fi
fi

case ":$PATH:" in
    *":$dir:"*) ;;
    *) printf "%s is not on PATH; add it, e.g.:\n  export PATH=\"%s:\$PATH\"\n" "$dir" "$dir" ;;
esac

if [ ! -f "$config" ]; then
    printf '\nStart the server: %s init, then %s --config <path> serve\n' "$server" "$server"
    printf 'Connect timbre-desktop with the address and device key init prints\n'
    exit 0
fi

address=$(sed -n 's/^listen *= *\[ *"\([^"]*\)".*/\1/p' "$config" | head -n 1)
case "$address" in
    0.0.0.0:*) address="127.0.0.1:${address#0.0.0.0:}" ;;
    "[::]:"*) address="[::1]:${address#\[::\]:}" ;;
esac
scheme=$(awk '/^\[/ { tls = ($0 ~ /^\[tls\]/) } tls && /^enabled *= *true/ { print "https"; exit }' "$config")
[ -n "$scheme" ] || scheme=http
printf '\nStart the server: "%s" --config "%s" serve\n' "$server" "$config"
if [ -n "$key" ]; then
    printf 'Connect timbre-desktop to %s://%s with the device key %s\n' "$scheme" "$address" "$key"
else
    printf 'Connect timbre-desktop to %s://%s with a device key from: "%s" --config "%s" device issue <user> desktop\n' "$scheme" "$address" "$server" "$config"
fi
