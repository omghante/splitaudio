#!/usr/bin/env bash
set -euo pipefail

BIN_PATH="${HOME}/.local/bin/splitaudio"
SERVICE_PATH="${HOME}/.config/systemd/user/splitaudio.service"
CONFIG_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/splitaudio"
RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp/splitaudio-${USER:-user}}/splitaudio"

if [ -x "$BIN_PATH" ]; then
    "$BIN_PATH" stop >/dev/null 2>&1 || true
elif command -v splitaudio >/dev/null 2>&1; then
    splitaudio stop >/dev/null 2>&1 || true
fi

if command -v systemctl >/dev/null 2>&1; then
    systemctl --user stop splitaudio.service >/dev/null 2>&1 || true
    systemctl --user disable splitaudio.service >/dev/null 2>&1 || true
    if [ -f "$SERVICE_PATH" ]; then
        rm -f "$SERVICE_PATH"
        systemctl --user daemon-reload >/dev/null 2>&1 || true
    fi
fi

pkill -u "$(id -u)" -f "splitaudio daemon" >/dev/null 2>&1 || true

rm -f "$BIN_PATH"
rm -rf "$RUNTIME_DIR" "$CONFIG_DIR"

echo "splitaudio uninstalled successfully."
