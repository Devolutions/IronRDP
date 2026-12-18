#!/usr/bin/env bash
# Builds the macOS RDP server on this Mac and runs it in a Parallels macOS guest.
#
# Usage: parallels-vm.sh <package|deploy|start|stop|status|logs|permissions|profile|run> [VM NAME]
#
# Files go over `prlctl exec` standard input, so the guest needs neither shared folders nor SSH.
# The server runs as the guest's console user in its logged-in session, launched through LaunchServices so that macOS
# attributes privacy permissions to the app bundle.
# Development state (signing keychain, TLS identity, credentials) lives under target/macos-server-dev and never in the
# repository.
#
# Environment:
#   IRONRDP_VM               Parallels VM name (default: macOS)
#   IRONRDP_MODE             remoteapp (default) or desktop (shares and controls the entire main display)
#   IRONRDP_ALIAS            published alias for the RemoteApp profile (default: textedit)
#   IRONRDP_NATIVE_PIXELS    1 for desktop backing pixels (default: 0)
#   IRONRDP_SHOW_CURSOR      1 for a captured desktop cursor (default: 0)
#   IRONRDP_CLIPBOARD_TEXT   1 to share text with the console pasteboard (default: 0)
#   IRONRDP_CLIPBOARD_RICH   1 to share text, rich text and images (default: 0)
#   IRONRDP_CLIPBOARD_FILES  1 to share files and folders (default: 0)
#   IRONRDP_WINDOWS_SHORTCUTS 1 to map Windows editing shortcuts in RemoteApp (default: 0)
#   IRONRDP_CLIENT_KEYBOARD_LAYOUT 1 to type with the client's layout in RemoteApp (default: 0)
#   IRONRDP_PUBLISH          space-separated ALIAS=BUNDLE_ID publications (default: textedit=com.apple.TextEdit)
#   IRONRDP_PUBLISH_LAUNCHER 1 to let clients open any Mac app through ||launcher (default: 0)
#   IRONRDP_PUBLISH_RUNNING  1 to share running macOS Dock apps automatically in RemoteApp (default: 0)
#   IRONRDP_PORT             listener port in the guest (default: 3389)
#   CARGO_PROFILE            cargo profile (default: dev)
#   IRONRDP_LOG              server log filter (default: info)

set -euo pipefail

command=${1:-}
VM=${2:-${IRONRDP_VM:-macOS}}
PORT=${IRONRDP_PORT:-3389}
PROFILE=${CARGO_PROFILE:-dev}

repo=$(cd "$(dirname "$0")/../../.." && pwd)
dev="$repo/target/macos-server-dev"
app_name=IronRDPMacServer.app
bundle_id=com.devolutions.ironrdp.macos-server
signing_name="IronRDP macOS Server Development"
keychain="$dev/signing.keychain-db"
guest_dir=ironrdp-macos-server

fail() {
    echo "error: $*" >&2
    exit 1
}

guest_user() {
    local user="" attempt
    # `prlctl exec` occasionally fails transiently right after another guest command.
    for attempt in 1 2 3; do
        user=$(prlctl exec "$VM" 'stat -f %Su /dev/console' </dev/null 2>/dev/null) && [ -n "$user" ] && break
        sleep "$attempt"
    done
    [ -n "$user" ] && [ "$user" != root ] || fail "nobody is logged in to the guest desktop"
    printf '%s' "$user"
}

# Runs a shell script from stdin as the console user inside the guest's GUI session.
as_guest_user() {
    local user uid
    user=$(guest_user)
    uid=$(prlctl exec "$VM" "id -u $user" </dev/null)
    prlctl exec "$VM" "launchctl asuser $uid sudo -H -u $user /bin/sh -s"
}

guest_ip() {
    prlctl list -i "$VM" | sed -n 's/^ *IP Addresses: //p' | tr ',' '\n' | grep '^10\.211\.55\.' | head -n 1
}

ensure_signing_identity() {
    mkdir -p "$dev"
    chmod 700 "$dev"
    local password_file="$dev/keychain-password"
    if [ ! -f "$keychain" ]; then
        umask 077
        openssl rand -hex 24 > "$password_file"
        local work
        work=$(mktemp -d)
        openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -subj "/CN=$signing_name" \
            -addext "keyUsage=critical,digitalSignature" -addext "extendedKeyUsage=critical,codeSigning" \
            -keyout "$work/key.pem" -out "$work/cert.pem" 2>/dev/null
        # macOS imports only the legacy PKCS#12 encryption, the default of LibreSSL and `-legacy` of OpenSSL 3.
        local legacy=""
        openssl version | grep -q '^OpenSSL 3' && legacy=-legacy
        openssl pkcs12 -export $legacy -inkey "$work/key.pem" -in "$work/cert.pem" -passout pass:ironrdp \
            -out "$work/identity.p12"
        # A dedicated keychain file keeps the identity out of the login keychain and its search list.
        security create-keychain -p "$(cat "$password_file")" "$keychain"
        security set-keychain-settings "$keychain"
        security import "$work/identity.p12" -k "$keychain" -P ironrdp -T /usr/bin/codesign >/dev/null
        security set-key-partition-list -S apple-tool:,apple: -s -k "$(cat "$password_file")" "$keychain" >/dev/null
        rm -rf "$work"
    fi
    security unlock-keychain -p "$(cat "$password_file")" "$keychain"
}

ensure_dev_secrets() {
    mkdir -p "$dev"
    chmod 700 "$dev"
    umask 077
    if [ ! -f "$dev/tls-key.pem" ]; then
        # rustls accepts only X.509 v3, which LibreSSL emits only when extensions are present.
        local ip
        ip=$(guest_ip)
        openssl req -x509 -newkey rsa:2048 -nodes -days 825 -subj "/CN=ironrdp-macos-server" \
            -addext "basicConstraints=critical,CA:FALSE" -addext "subjectAltName=DNS:ironrdp-macos-server,IP:${ip:-127.0.0.1}" \
            -addext "extendedKeyUsage=serverAuth" -keyout "$dev/tls-key.pem" -out "$dev/tls-cert.pem" 2>/dev/null
    fi
    if [ ! -f "$dev/credentials" ]; then
        printf 'ironrdp\n%s\n' "$(openssl rand -base64 18 | tr -d '/+=')" > "$dev/credentials"
    fi
}

package() {
    local profile_dir=debug
    [ "$PROFILE" = dev ] || profile_dir=$PROFILE
    cargo build --locked --profile "$PROFILE" -p ironrdp-macos-server --manifest-path "$repo/Cargo.toml"
    ensure_signing_identity
    local app="$dev/$app_name"
    rm -rf "$app"
    mkdir -p "$app/Contents/MacOS"
    cp "$repo/server/macos/packaging/Info.plist" "$app/Contents/Info.plist"
    cp "$repo/target/$profile_dir/ironrdp-macos-server" "$app/Contents/MacOS/ironrdp-macos-server"
    local launcher="$app/Contents/Helpers/Mac Apps.app"
    mkdir -p "$launcher/Contents/MacOS"
    cp "$repo/server/macos/launcher/Info.plist" "$launcher/Contents/Info.plist"
    swiftc -O -target "$(uname -m)-apple-macosx14.2" "$repo/server/macos/launcher/main.swift" \
        -o "$launcher/Contents/MacOS/Mac Apps"
    codesign --force --keychain "$keychain" --sign "$signing_name" "$launcher"
    # A stable certificate gives every build the same designated requirement, so privacy grants survive redeploys.
    codesign --force --keychain "$keychain" --sign "$signing_name" --identifier "$bundle_id" "$app" 2>&1 \
        | grep -v 'replacing existing signature' || true
    codesign --verify --deep "$app"
    codesign -d -r- "$app" 2>&1 | sed -n 's/^designated => /designated requirement: /p'
}

guest_server_helpers() {
    cat <<GUEST
set -eu
dir="\$HOME/$guest_dir"
binary="\$dir/$app_name/Contents/MacOS/ironrdp-macos-server"
GUEST
    cat <<'GUEST'
owned_server_pid() {
    local processes candidates
    processes=$(ps -U "$(id -u)" -o pid= -o comm=) || {
        echo "could not inspect guest processes" >&2
        return 1
    }
    candidates=$(printf '%s\n' "$processes" | while read -r pid executable; do
        if [ "$executable" = "$binary" ]; then
            printf '%s\n' "$pid"
        fi
    done)
    set -- $candidates
    if [ "$#" -gt 1 ]; then
        echo "multiple processes use the managed server executable; refusing to choose one" >&2
        return 1
    fi
    if [ "$#" -eq 1 ]; then
        printf '%s\n' "$1"
    fi
}

stop_owned_server() {
    local pid executable status
    pid=$(owned_server_pid) || return 1
    if [ -z "$pid" ]; then
        rm -f "$dir/server.pid"
        return 0
    fi
    executable=$(ps -p "$pid" -o comm=) || {
        echo "could not verify server PID $pid before stopping it" >&2
        return 1
    }
    [ "$executable" = "$binary" ] || {
        echo "server PID $pid changed identity; refusing to stop it" >&2
        return 1
    }
    kill "$pid"
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        if executable=$(ps -p "$pid" -o comm=); then
            if [ "$executable" != "$binary" ]; then
                rm -f "$dir/server.pid"
                return 0
            fi
        else
            status=$?
            [ "$status" -eq 1 ] || {
                echo "could not inspect server PID $pid after stopping it" >&2
                return 1
            }
            rm -f "$dir/server.pid"
            return 0
        fi
        sleep 0.5
    done
    echo "server PID $pid did not stop" >&2
    return 1
}
GUEST
}

stop_server() {
    {
        guest_server_helpers
        echo stop_owned_server
    } | as_guest_user
}

deploy() {
    package
    ensure_dev_secrets
    local stage
    stage=$(mktemp -d)
    mkdir -p "$stage/payload/tls"
    cp -R "$dev/$app_name" "$stage/payload/"
    cp "$dev/tls-cert.pem" "$stage/payload/tls/cert.pem"
    cp "$dev/tls-key.pem" "$stage/payload/tls/key.pem"
    cp "$dev/credentials" "$stage/payload/credentials"
    local host_sha
    host_sha=$(shasum -a 256 "$dev/$app_name/Contents/MacOS/ironrdp-macos-server" | cut -d ' ' -f 1)
    stop_server
    COPYFILE_DISABLE=1 tar -C "$stage/payload" -cf - . | as_guest_user_with_stdin_payload
    rm -rf "$stage"
    local guest_sha
    guest_sha=$(echo 'shasum -a 256 "$HOME/'"$guest_dir"'/'"$app_name"'/Contents/MacOS/ironrdp-macos-server"' | as_guest_user | cut -d ' ' -f 1)
    [ "$host_sha" = "$guest_sha" ] || fail "checksum mismatch after deployment: $host_sha != $guest_sha"
    echo "deployed $host_sha"
}

# Extracts a tar stream from stdin into the guest install directory, replacing only the files it contains.
as_guest_user_with_stdin_payload() {
    local user uid
    user=$(guest_user)
    uid=$(prlctl exec "$VM" "id -u $user" </dev/null)
    prlctl exec "$VM" "launchctl asuser $uid sudo -H -u $user /bin/sh -c '
set -eu
umask 077
dir=\$HOME/$guest_dir
mkdir -p \"\$dir\"
staging=\$(mktemp -d \"\$dir/.staging.XXXXXX\")
tar -xf - -C \"\$staging\"
rm -rf \"\$dir/$app_name\" \"\$dir/tls\"
mv \"\$staging/$app_name\" \"\$staging/tls\" \"\$staging/credentials\" \"\$dir/\"
rmdir \"\$staging\"
chmod 600 \"\$dir/credentials\" \"\$dir/tls/key.pem\"
'"
}

select_mode() {
    local launcher=${IRONRDP_PUBLISH_LAUNCHER:-0} running=${IRONRDP_PUBLISH_RUNNING:-0}
    local publication pixels=${IRONRDP_NATIVE_PIXELS:-0} cursor=${IRONRDP_SHOW_CURSOR:-0}
    local shortcuts=${IRONRDP_WINDOWS_SHORTCUTS:-0} layout=${IRONRDP_CLIENT_KEYBOARD_LAYOUT:-0}
    local text=${IRONRDP_CLIPBOARD_TEXT:-0} rich=${IRONRDP_CLIPBOARD_RICH:-0} files=${IRONRDP_CLIPBOARD_FILES:-0}
    [[ "$PORT" =~ ^[1-9][0-9]{0,4}$ ]] && [ "$PORT" -le 65535 ] || fail "invalid IRONRDP_PORT"
    [[ "$launcher$running" =~ ^[01]{2}$ ]] || fail "IRONRDP_PUBLISH_LAUNCHER and IRONRDP_PUBLISH_RUNNING must be 0 or 1"
    [[ "$pixels$cursor" =~ ^[01][01]$ ]] || fail "IRONRDP_NATIVE_PIXELS and IRONRDP_SHOW_CURSOR must be 0 or 1"
    [[ "$shortcuts$layout" =~ ^[01]{2}$ ]] || fail "IRONRDP_WINDOWS_SHORTCUTS and IRONRDP_CLIENT_KEYBOARD_LAYOUT must be 0 or 1"
    [[ "$text$rich$files" =~ ^[01]{3}$ ]] || fail "IRONRDP_CLIPBOARD_TEXT, IRONRDP_CLIPBOARD_RICH and IRONRDP_CLIPBOARD_FILES must be 0 or 1"
    case "${IRONRDP_MODE:-remoteapp}" in
        remoteapp)
            [ "$pixels$cursor" = 00 ] || fail "IRONRDP_NATIVE_PIXELS and IRONRDP_SHOW_CURSOR require desktop mode"
            mode_args=--publish-test-pattern
            [ "$launcher" = 0 ] || mode_args="$mode_args --publish-launcher"
            [ "$running" = 0 ] || mode_args="$mode_args --publish-running"
            [ "$shortcuts" = 0 ] || mode_args="$mode_args --windows-shortcuts"
            [ "$layout" = 0 ] || mode_args="$mode_args --client-keyboard-layout"
            ready='Serving RemoteApp'
            for publication in ${IRONRDP_PUBLISH:-textedit=com.apple.TextEdit}; do
                [[ "$publication" =~ ^[a-zA-Z0-9_.-]+=[a-zA-Z0-9_.-]+$ ]] || fail "invalid IRONRDP_PUBLISH entry"
                mode_args="$mode_args --publish $publication"
            done
            ;;
        desktop)
            [ "$launcher$running" = 00 ] || fail "IRONRDP_PUBLISH_LAUNCHER and IRONRDP_PUBLISH_RUNNING require RemoteApp mode"
            [ "$shortcuts$layout" = 00 ] || fail "keyboard options require RemoteApp mode"
            [ -z "${IRONRDP_PUBLISH:-}" ] || fail "unset IRONRDP_PUBLISH for desktop mode"
            mode_args=--desktop
            [ "$pixels" = 0 ] || mode_args="$mode_args --native-pixels"
            [ "$cursor" = 0 ] || mode_args="$mode_args --show-cursor"
            ready='Serving desktop'
            ;;
        *) fail "IRONRDP_MODE must be remoteapp or desktop" ;;
    esac
    redirect_clipboard=0
    [ "$text$rich$files" = 000 ] || redirect_clipboard=1
    [ "$text" = 0 ] || mode_args="$mode_args --clipboard-text"
    [ "$rich" = 0 ] || mode_args="$mode_args --clipboard-rich"
    [ "$files" = 0 ] || mode_args="$mode_args --clipboard-files"
}

profile() {
    local ip alias=${IRONRDP_ALIAS:-textedit}
    ip=$(guest_ip)
    [[ "$ip" =~ ^10\.211\.55\.[0-9]{1,3}$ ]] || fail "invalid guest address"
    if [ "${IRONRDP_MODE:-remoteapp}" = remoteapp ]; then
        [[ "$alias" =~ ^[a-zA-Z0-9_.-]+$ ]] || fail "invalid IRONRDP_ALIAS"
    fi
    printf '%s\r\n' "full address:s:$ip:$PORT" 'username:s:ironrdp' 'enablecredsspsupport:i:1' \
        "redirectclipboard:i:$redirect_clipboard" 'redirectprinters:i:0' 'redirectsmartcards:i:0' 'drivestoredirect:s:' 'audiomode:i:2'
    if [ "${IRONRDP_MODE:-remoteapp}" = remoteapp ]; then
        printf '%s\r\n' 'remoteapplicationmode:i:1' "remoteapplicationprogram:s:||$alias" \
            "remoteapplicationname:s:$alias" 'alternate shell:s:rdpinit.exe'
    else
        printf '%s\r\n' 'remoteapplicationmode:i:0'
    fi
}

start_server() {
    local ip
    ip=$(guest_ip)
    [ -n "$ip" ] || fail "the guest has no Parallels shared-network address"
    local script attempt
    # A retry stops only the managed app bundle's process, never another installation with the same name.
    script=$(
        guest_server_helpers
        cat <<GUEST
stop_owned_server
: > "\$dir/server.log"
/usr/bin/open -n -g --env "IRONRDP_LOG=${IRONRDP_LOG:-info}" --stdout "\$dir/server.log" --stderr "\$dir/server.log" "\$dir/$app_name" --args \
    --bind $ip:$PORT --cert "\$dir/tls/cert.pem" --key "\$dir/tls/key.pem" --credentials-file "\$dir/credentials" \
    $mode_args
for _ in \$(seq 1 40); do
    pid=\$(owned_server_pid)
    if [ -n "\$pid" ] && grep -q '$ready' "\$dir/server.log"; then
        printf '%s\n' "\$pid" > "\$dir/server.pid"
        echo "$ready on $ip:$PORT"
        exit 0
    fi
    if grep -qi 'error' "\$dir/server.log"; then
        cat "\$dir/server.log" >&2
        exit 1
    fi
    sleep 0.25
done
echo "server did not become ready" >&2
cat "\$dir/server.log" >&2
exit 1
GUEST
)
    # `prlctl exec` occasionally fails transiently with PrlJob errors.
    for attempt in 1 2 3; do
        as_guest_user <<<"$script" && return 0
        echo "retrying start (attempt $attempt failed)" >&2
        sleep "$attempt"
    done
    fail "the server did not start"
}

status() {
    echo "guest console user: $(guest_user)"
    echo "guest address: $(guest_ip)"
    {
        guest_server_helpers
        cat <<'GUEST'
pid=$(owned_server_pid)
if [ -n "$pid" ]; then
    printf '%s %s\n' "$pid" "$binary"
else
    echo "server: not running"
fi
GUEST
    } | as_guest_user
}

permissions() {
    # Launched through LaunchServices so that macOS reports the app bundle's own grants.
    as_guest_user <<GUEST
set -eu
out=\$(mktemp)
/usr/bin/open -n -W --stdout "\$out" "\$HOME/$guest_dir/$app_name" --args --check-permissions
cat "\$out"
rm -f "\$out"
GUEST
}

case "$command" in
    package) package ;;
    deploy) deploy ;;
    start) select_mode; start_server ;;
    stop) stop_server ;;
    status) status ;;
    logs) echo 'cat "$HOME/'"$guest_dir"'/server.log"' | as_guest_user ;;
    permissions) permissions ;;
    profile) select_mode; profile ;;
    run)
        select_mode
        deploy
        start_server
        ;;
    *)
        sed -n '2,22p' "$0"
        exit 2
        ;;
esac
