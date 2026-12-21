#!/bin/sh
# Installs or updates hue-mcp as a systemd service, from a GitHub release.
#
#   sudo sh install.sh            latest release
#   sudo sh install.sh 0.2.0      a given version
#   sudo sh install.sh --from DIR files of a release already downloaded to DIR
#
# The first installation writes /etc/hue-mcp/hue-mcp.env from the template and
# leaves the service stopped until it is filled in. Later runs keep that file
# and restart the service on the new version.
set -eu

REPO=jcsirot/mcp-hue
BINARY=/usr/local/bin/hue-mcp
UNIT=/etc/systemd/system/hue-mcp.service
CONFIG_DIR=/etc/hue-mcp
CONFIG=$CONFIG_DIR/hue-mcp.env

fail() {
    echo "install.sh: $*" >&2
    exit 1
}

[ "$(id -u)" -eq 0 ] || fail "run it as root, e.g. with sudo"
for tool in sha256sum systemctl install; do
    command -v "$tool" >/dev/null || fail "$tool is missing"
done

case "$(uname -m)" in
    aarch64 | arm64) target=aarch64-unknown-linux-musl ;;
    x86_64 | amd64) target=x86_64-unknown-linux-musl ;;
    *) fail "no build for the $(uname -m) architecture" ;;
esac
files="hue-mcp-$target hue-mcp.service hue-mcp.env.example SHA256SUMS"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

if [ "${1:-}" = "--from" ]; then
    [ -n "${2:-}" ] || fail "--from needs a directory"
    for file in $files; do
        cp "$2/$file" "$work/" || fail "$2 has no $file"
    done
else
    command -v curl >/dev/null || fail "curl is missing (apt install curl)"
    case "${1:-latest}" in
        latest) url=https://github.com/$REPO/releases/latest/download ;;
        v*) url=https://github.com/$REPO/releases/download/$1 ;;
        *) url=https://github.com/$REPO/releases/download/v$1 ;;
    esac
    for file in $files; do
        curl -fsSL --proto '=https' -o "$work/$file" "$url/$file" ||
            fail "cannot download $url/$file"
    done
fi

# Only the files used here are checked: SHA256SUMS also lists the other builds.
(
    cd "$work"
    for file in $files; do
        [ "$file" = SHA256SUMS ] && continue
        grep "  $file\$" SHA256SUMS | sha256sum -c --quiet - ||
            fail "$file does not match SHA256SUMS"
    done
)

install -m 0755 "$work/hue-mcp-$target" "$BINARY"
install -m 0644 "$work/hue-mcp.service" "$UNIT"
systemctl daemon-reload
echo "Installed $("$BINARY" --version)."

if [ ! -e "$CONFIG" ]; then
    install -d -m 0755 "$CONFIG_DIR"
    install -m 0600 "$work/hue-mcp.env.example" "$CONFIG"
    echo "Wrote $CONFIG: fill it in (see the README), then start the service with"
    echo "  sudo systemctl enable --now hue-mcp"
    exit 0
fi

chmod 0600 "$CONFIG"
if systemctl is-enabled --quiet hue-mcp; then
    systemctl restart hue-mcp
    echo "Restarted hue-mcp. Logs: journalctl -u hue-mcp -f"
else
    echo "$CONFIG is kept. Start the service with: sudo systemctl enable --now hue-mcp"
fi
