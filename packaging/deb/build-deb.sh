#!/bin/sh
# Build a .deb from locally built release binaries. Usage:
#   cargo build --release && packaging/deb/build-deb.sh [version]
set -eu
VERSION="${1:-0.2.0}"
ARCH="$(dpkg --print-architecture)"
ROOT="$(mktemp -d)"; trap 'rm -rf "$ROOT"' EXIT
chmod 755 "$ROOT"; umask 022; mkdir -p "$ROOT/DEBIAN" "$ROOT/usr/bin" "$ROOT/usr/share/man/man1"
for b in mcp-keepalive; do
  install -m755 "target/release/$b" "$ROOT/usr/bin/$b"
  [ -f "man/$b.1" ] && install -m644 "man/$b.1" "$ROOT/usr/share/man/man1/$b.1" || true
done
cat > "$ROOT/DEBIAN/control" <<EOF
Package: mcp-keepalive
Version: $VERSION
Section: utils
Priority: optional
Architecture: $ARCH
Maintainer: Raghav Khandal <raghavkhandal72@gmail.com>
Description: Keep MCP servers alive: crash restart, handshake replay, request replay
EOF
dpkg-deb --build --root-owner-group "$ROOT" "mcp-keepalive_${VERSION}_${ARCH}.deb"
echo "built mcp-keepalive_${VERSION}_${ARCH}.deb"
