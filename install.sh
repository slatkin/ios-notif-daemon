#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PREFIX="${PREFIX:-/usr/local}"
BINDIR="$PREFIX/bin"
SYSUNIT=/etc/systemd/system
USRUNIT="$HOME/.config/systemd/user"

install_daemon() {
    sudo install -Dm755 "$SCRIPT_DIR/iosd" "$BINDIR/iosd"
    sed "s/RUNAS/$(whoami)/" "$SCRIPT_DIR/iosd.service" \
        | sudo tee "$SYSUNIT/iosd.service" > /dev/null
    sudo chmod 644 "$SYSUNIT/iosd.service"
    sudo systemctl daemon-reload
    echo "daemon installed — to start: sudo systemctl enable --now iosd"
}

install_client() {
    install -Dm755 "$SCRIPT_DIR/ios-client" "$BINDIR/ios-client"
    mkdir -p "$USRUNIT"
    install -Dm644 "$SCRIPT_DIR/ios-client.service" "$USRUNIT/ios-client.service"
    systemctl --user daemon-reload
    echo "client installed — to start: systemctl --user enable --now ios-client"
}

case "${1:-daemon}" in
    daemon) install_daemon ;;
    client) install_client ;;
    all)    install_daemon; install_client ;;
    *)      echo "usage: $0 [daemon|client|all]"; exit 1 ;;
esac
