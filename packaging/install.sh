#!/bin/sh
# Install Guestwright for the current user (no sudo needed).
set -e
here="$(cd "$(dirname "$0")" && pwd)"
bin="$HOME/.local/bin"
apps="$HOME/.local/share/applications"
icons="$HOME/.local/share/icons/hicolor/scalable/apps"
mkdir -p "$bin" "$apps" "$icons"
install -m 755 "$here/guestwright" "$bin/guestwright"
install -m 755 "$here/guestwright-manager" "$bin/guestwright-manager"
install -m 644 "$here/guestwright.svg" "$icons/guestwright.svg"
sed "s|^Exec=.*|Exec=$bin/guestwright-manager|" "$here/guestwright-manager.desktop" > "$apps/guestwright-manager.desktop"
command -v update-desktop-database >/dev/null && update-desktop-database "$apps" 2>/dev/null || true
echo "Installed to $bin. Look for 'Guestwright Manager' in your app launcher,"
echo "or run: guestwright-manager"
case ":$PATH:" in *":$bin:"*) ;; *) echo "Note: $bin isn't on your PATH yet; log out and back in, or add it.";; esac
