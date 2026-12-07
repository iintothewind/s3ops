#!/usr/bin/env bash
# Installs s3ops for the current user: binary to ~/.local/bin, desktop entry and icons to
# ~/.local/share. Run from the unpacked release archive.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
install -Dm755 "$here/s3ops" "$HOME/.local/bin/s3ops"
install -Dm644 "$here/s3ops.desktop" "$data/applications/s3ops.desktop"
for png in "$here"/icons/*.png; do
    size="$(basename "$png" .png)"
    install -Dm644 "$png" "$data/icons/hicolor/${size}x${size}/apps/s3ops.png"
done
# GTK trusts an existing icon-theme.cache and does not rescan the directory, so a stale cache
# (left by another app) hides the new icon. Rebuild it, and refresh the menu database.
if command -v gtk-update-icon-cache >/dev/null; then
    gtk-update-icon-cache -f -t -q "$data/icons/hicolor" || true
fi
if command -v update-desktop-database >/dev/null; then
    update-desktop-database -q "$data/applications" || true
fi
echo "Installed s3ops to $HOME/.local/bin (make sure it is on PATH)."
