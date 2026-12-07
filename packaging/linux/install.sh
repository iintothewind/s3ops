#!/usr/bin/env bash
# Installs s3ops for the current user: binary to ~/.local/bin, desktop entry and icon to
# ~/.local/share. Run from the unpacked release archive.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
install -Dm755 "$here/s3ops" "$HOME/.local/bin/s3ops"
install -Dm644 "$here/s3ops.desktop" "$HOME/.local/share/applications/s3ops.desktop"
install -Dm644 "$here/s3ops.png" "$HOME/.local/share/icons/hicolor/512x512/apps/s3ops.png"
echo "Installed s3ops to $HOME/.local/bin (make sure it is on PATH)."
