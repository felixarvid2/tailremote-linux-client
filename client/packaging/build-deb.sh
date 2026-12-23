#!/usr/bin/env bash
# Packages target/release/tailremote-viewer for Debian and Ubuntu. Run it through `make deb`.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

NAME=tailremote-viewer
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)"
ARCH="$(dpkg --print-architecture)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
PKG="$WORK/pkg"
DOC="$PKG/usr/share/doc/$NAME"

make --no-print-directory install DESTDIR="$PKG" PREFIX=/usr >/dev/null
install -d "$DOC" "$PKG/DEBIAN" "$WORK/debian"
rm -r "$PKG/usr/share/licenses"
{
    cat <<'END'
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: tailremote-viewer
Source: https://github.com/felixarvid2/tailremote-linux-client

Files: *
Copyright: 2025-2026 Lewis Orton and contributors
License: AGPL-3.0-only
 This program is free software: you can redistribute it and/or modify
 it under the terms of the GNU Affero General Public License version 3
 as published by the Free Software Foundation.
 .
 See https://www.gnu.org/licenses/agpl-3.0.en.html for the full license text.

Files: client/assets/*.otf
Copyright: 2016 The Inter Project Authors
License: OFL-1.1
END
    sed 's/^$/./; s/^/ /' assets/OFL.txt
} > "$DOC/copyright"
chmod 644 "$DOC/copyright"

# Libraries the binary links to. The rest are loaded when it runs, so they are listed by hand.
printf 'Source: %s\n\nPackage: %s\nArchitecture: %s\n' "$NAME" "$NAME" "$ARCH" > "$WORK/debian/control"
LINKED="$(cd "$WORK" && dpkg-shlibdeps -O "$PKG/usr/bin/$NAME" | sed -n 's/^shlibs:Depends=//p')"
[[ -n "$LINKED" ]] || { echo "Error: could not determine the linked libraries." >&2; exit 1; }

cat > "$PKG/DEBIAN/control" <<END
Package: $NAME
Version: $VERSION
Section: net
Priority: optional
Architecture: $ARCH
Maintainer: felixarvid2 <felixarvid2@users.noreply.github.com>
Homepage: https://github.com/felixarvid2/tailremote-linux-client
Installed-Size: $(du -sk --apparent-size "$PKG/usr" | cut -f1)
Depends: $LINKED, libavcodec62 | libavcodec61 | libavcodec60 | libavcodec59, libegl1, libgles2, libwayland-client0, libwayland-egl1, libx11-6, libx11-xcb1, libxcb1, libxcursor1, libxi6, libxkbcommon0, libxkbcommon-x11-0, libxrender1
Recommends: libgl1-mesa-dri, libpulse0, libva2, libva-drm2, va-driver-all
Suggests: tailscale
Description: Small native viewer for TailRemote hosts
 View and control computers that run TailRemote, over Tailscale or the
 local network. With video, sound, shared text clipboard and support for
 both Wayland and X11.
END

mkdir -p target/deb
DEB="target/deb/${NAME}_${VERSION}_${ARCH}.deb"
dpkg-deb --build --root-owner-group -Zxz -z9 -Sextreme "$PKG" "$DEB"
ls -l "$DEB"
