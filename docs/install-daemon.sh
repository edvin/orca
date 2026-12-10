#!/bin/sh
set -eu

# Orca Daemon Installer for Linux
# Usage: curl -fsSL https://orca-desktop.com/install-daemon.sh | sudo sh

echo "=== Orca Daemon Installer ==="
echo ""

# Check root
if [ "$(id -u)" -ne 0 ]; then
    echo "Error: This script must be run as root (use sudo)"
    exit 1
fi

# Detect OS
if [ ! -f /etc/os-release ]; then
    echo "Error: Cannot detect OS (missing /etc/os-release)"
    exit 1
fi
. /etc/os-release

# Check for Docker
if ! command -v docker >/dev/null 2>&1; then
    echo "Warning: Docker is not installed."
    echo "Install Docker first: curl -fsSL https://get.docker.com | sh"
    echo ""
fi

# Install via Cloudsmith apt repo
echo "Adding Orca repository..."
if ! command -v curl >/dev/null 2>&1; then
    apt-get update -qq && apt-get install -y -qq curl
fi

# The repository moved to edvin/orca-apt in December 2026: drop the old one,
# whose index no longer loads and would make apt-get fail.
rm -f /etc/apt/sources.list.d/edvin-orca.list
setup=$(curl -1sLf 'https://dl.cloudsmith.io/public/edvin/orca-apt/setup.deb.sh')
printf '%s\n' "$setup" | bash

echo "Installing orca-daemon..."
apt-get install -y orca-daemon

# Print connection info
echo ""
echo "=== Orca Daemon Installed ==="
echo ""
echo "Status:   systemctl status orca-daemon"
echo "Logs:     journalctl -u orca-daemon -f"
echo "Token:    /etc/orca/config.json"
echo "Settings: /etc/default/orca-daemon"
echo ""

if [ -f /etc/orca/config.json ]; then
    TOKEN=$(grep -o '"api_token"[[:space:]]*:[[:space:]]*"[^"]*"' /etc/orca/config.json | cut -d'"' -f4)
    BIND=$(sed -n 's/^[[:space:]]*ORCA_BIND=["'\'']\{0,1\}\([^"'\'' ]*\).*/\1/p' /etc/default/orca-daemon 2>/dev/null | tail -n 1)
    PORT=$(sed -n 's/^[[:space:]]*ORCA_PORT=["'\'']\{0,1\}\([^"'\'' ]*\).*/\1/p' /etc/default/orca-daemon 2>/dev/null | tail -n 1)
    BIND=${BIND:-127.0.0.1}
    PORT=${PORT:-9477}
    echo "=== Connection Details ==="
    echo ""
    echo "Token:   $TOKEN"
    echo ""
    case "$BIND" in
        127.*|localhost|::1|"[::1]")
            echo "The daemon listens on $BIND:$PORT, on this machine only."
            echo "Connect from your computer through an SSH tunnel:"
            echo ""
            echo "  ssh -N -L 19477:127.0.0.1:$PORT YOU@$(hostname)"
            echo ""
            echo "then add the host in Orca Desktop (Settings > Remote hosts > Add host)"
            echo "as http://localhost:19477 with the token above."
            echo ""
            echo "Or put a TLS reverse proxy (Caddy, nginx) in front of it and connect"
            echo "over https://."
            ;;
        *)
            IP=$(hostname -I 2>/dev/null | awk '{print $1}')
            echo "URL:     http://${IP:-YOUR_IP}:$PORT/api/v1"
            echo ""
            echo "WARNING: this connection isn't encrypted. The token and everything"
            echo "you do travel in plain text. Use an SSH tunnel or a TLS reverse proxy,"
            echo "then set ORCA_BIND=127.0.0.1 in /etc/default/orca-daemon and run"
            echo "  sudo systemctl restart orca-daemon"
            ;;
    esac
    echo ""
    echo "See: https://orca-desktop.com/docs/remote-hosts/"
fi
