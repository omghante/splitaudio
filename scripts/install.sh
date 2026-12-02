#!/usr/bin/env bash
set -euo pipefail

BIN_DIR="${HOME}/.local/bin"
SYSTEMD_USER_DIR="${HOME}/.config/systemd/user"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"

for cmd in cargo rustc; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        echo "Missing dependency: $cmd (install rust & cargo)" >&2
        exit 1
    fi
done

for cmd in pw-dump pw-link pw-play; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        echo "Missing dependency: $cmd (install pipewire-utils)" >&2
        exit 1
    fi
done

cd "$REPO_DIR"
cargo build --release --quiet

mkdir -p "$BIN_DIR"
install -m 755 "${REPO_DIR}/target/release/splitaudio" "${BIN_DIR}/splitaudio"

if command -v systemctl >/dev/null 2>&1 && systemctl --user status >/dev/null 2>&1; then
    mkdir -p "$SYSTEMD_USER_DIR"
    install -m 644 "${REPO_DIR}/systemd/splitaudio.service" "${SYSTEMD_USER_DIR}/splitaudio.service"
    systemctl --user daemon-reload >/dev/null 2>&1 || true
    systemctl --user enable splitaudio.service >/dev/null 2>&1 || true
fi

if [[ ":${PATH}:" != *":${BIN_DIR}:"* ]]; then
    echo "splitaudio installed to ${BIN_DIR}/splitaudio (add ${BIN_DIR} to PATH)."
else
    echo "splitaudio installed successfully."
fi
