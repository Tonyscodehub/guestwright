#!/bin/sh
# Build a release zip: Linux binaries, the Guest Tools disc, and source.
# Usage: packaging/build.sh [output-dir]   (run from the repository root)
set -eu
OUT=${1:-/mnt/user-data/outputs}
V=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
D=/tmp/pkg/guestwright-$V
GT=/tmp/pkg/guest-tools-$V

cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.31 -p guestwright -p guestwright-manager
cargo build --release --target x86_64-pc-windows-gnu -p gw-agent

rm -rf "$D" "$GT"
mkdir -p "$D" "$GT"
cp target/x86_64-pc-windows-gnu/release/gw-agent.exe "$GT/Install Guestwright Tools.exe"
sed "s/@VERSION@/$V/" packaging/guest-tools/README.txt > "$GT/README.txt"
xorriso -as mkisofs -J -joliet-long -R -V GW_TOOLS -o "$D/guest-tools.iso" "$GT" 2>/dev/null

cp target/x86_64-unknown-linux-gnu/release/guestwright target/x86_64-unknown-linux-gnu/release/guestwright-manager \
   packaging/install.sh packaging/guestwright.svg packaging/guestwright-manager.desktop packaging/guestwright-session.desktop README.md ARCHITECTURE.md "$D/"
tar --exclude=target --exclude=.git -czf "$D/guestwright-src.tar.gz" -C "$(dirname "$PWD")" "$(basename "$PWD")"

# The .deb: installs system-wide, and apt brings in what it needs.
DEB=/tmp/pkg/deb
L=target/x86_64-unknown-linux-gnu/release
rm -rf "$DEB"
install -D -m 755 "$L/guestwright" "$DEB/usr/bin/guestwright"
install -D -m 755 "$L/guestwright-manager" "$DEB/usr/bin/guestwright-manager"
install -D -m 644 "$D/guest-tools.iso" "$DEB/usr/share/guestwright/guest-tools.iso"
install -D -m 644 packaging/guestwright.svg "$DEB/usr/share/icons/hicolor/scalable/apps/guestwright.svg"
install -D -m 644 packaging/guestwright-manager.desktop "$DEB/usr/share/applications/guestwright-manager.desktop"
install -D -m 644 packaging/guestwright-session.desktop "$DEB/etc/xdg/autostart/guestwright-session.desktop"
install -D -m 644 README.md "$DEB/usr/share/doc/guestwright/README.md"
install -D -m 644 ARCHITECTURE.md "$DEB/usr/share/doc/guestwright/ARCHITECTURE.md"
printf 'Guestwright\nCopyright Tony Johncock\nLicence: MIT or Apache-2.0, at your option.\n' > "$DEB/usr/share/doc/guestwright/copyright"
mkdir -p "$DEB/DEBIAN"
SIZE=$(du -sk --exclude=DEBIAN "$DEB" | cut -f1)
sed -e "s/@VERSION@/$V/" -e "s/@SIZE@/$SIZE/" packaging/deb/control > "$DEB/DEBIAN/control"
install -m 755 packaging/deb/postinst "$DEB/DEBIAN/postinst"
echo /etc/xdg/autostart/guestwright-session.desktop > "$DEB/DEBIAN/conffiles"
dpkg-deb --root-owner-group -Zxz --build "$DEB" "$OUT/guestwright_${V}_amd64.deb" >/dev/null
echo "$OUT/guestwright_${V}_amd64.deb"

rm -f "$OUT/guestwright-$V-linux-x86_64.zip"
(cd /tmp/pkg && zip -qr "$OUT/guestwright-$V-linux-x86_64.zip" "guestwright-$V")
echo "$OUT/guestwright-$V-linux-x86_64.zip"
