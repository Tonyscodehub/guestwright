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

rm -f "$OUT/guestwright-$V-linux-x86_64.zip"
(cd /tmp/pkg && zip -qr "$OUT/guestwright-$V-linux-x86_64.zip" "guestwright-$V")
echo "$OUT/guestwright-$V-linux-x86_64.zip"
