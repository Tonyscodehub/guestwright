#!/bin/sh
# Install Guestwright for the current user (no sudo needed).
set -e
here="$(cd "$(dirname "$0")" && pwd)"
bin="$HOME/.local/bin"
apps="$HOME/.local/share/applications"
icons="$HOME/.local/share/icons/hicolor/scalable/apps"
autostart="${XDG_CONFIG_HOME:-$HOME/.config}/autostart"
mkdir -p "$bin" "$apps" "$icons" "$autostart"
# A running background service (from an older version) steps aside first.
if [ -x "$bin/guestwright-manager" ]; then
    rt="${XDG_RUNTIME_DIR:-/tmp}"
    if [ -S "$rt/guestwright-session.sock" ] && command -v python3 >/dev/null; then
        python3 -c "import socket,sys; s=socket.socket(socket.AF_UNIX); s.connect(sys.argv[1]); s.send(b'quit\\n')" "$rt/guestwright-session.sock" 2>/dev/null || true
        sleep 1
    fi
    # Still there (no python3, or too old to listen): stop it outright. A
    # newer one also restarts itself when its program is replaced.
    pkill -f "guestwright-manager --session" 2>/dev/null || true
fi
install -m 755 "$here/guestwright" "$bin/guestwright"
install -m 755 "$here/guestwright-manager" "$bin/guestwright-manager"
install -m 644 "$here/guestwright.svg" "$icons/guestwright.svg"
# Guest Tools disc (the Windows guest agent), attached to Windows VMs.
if [ -f "$here/guest-tools.iso" ]; then
    mkdir -p "$HOME/.local/share/guestwright"
    install -m 644 "$here/guest-tools.iso" "$HOME/.local/share/guestwright/guest-tools.iso"
fi
sed "s|^Exec=.*|Exec=$bin/guestwright-manager|" "$here/guestwright-manager.desktop" > "$apps/guestwright-manager.desktop"
command -v update-desktop-database >/dev/null && update-desktop-database "$apps" 2>/dev/null || true
# The background service: starts at login (VMs set to, launches, seamless
# app windows, the tray icon). Start it now too.
sed "s|^Exec=.*|Exec=$bin/guestwright-manager --session|" "$here/guestwright-session.desktop" > "$autostart/guestwright-session.desktop"
setsid "$bin/guestwright-manager" --session >/dev/null 2>&1 < /dev/null &
echo "Installed to $bin. Look for 'Guestwright Manager' in your app launcher,"
echo "or run: guestwright-manager"
case ":$PATH:" in *":$bin:"*) ;; *) echo "Note: $bin isn't on your PATH yet; log out and back in, or add it.";; esac
