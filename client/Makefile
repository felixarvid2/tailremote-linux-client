PREFIX ?= /usr/local
DESTDIR ?=
BIN = target/release/tailremote-viewer
share = $(DESTDIR)$(PREFIX)/share

build:
	cargo build --release --locked

# Does not build, so that it can run as root without cargo.
install:
	@test -x $(BIN) || { echo "Run 'make' first."; exit 1; }
	install -Dm755 $(BIN) $(DESTDIR)$(PREFIX)/bin/tailremote-viewer
	install -Dm644 packaging/tailremote-viewer.desktop $(share)/applications/tailremote-viewer.desktop
	install -Dm644 ../web/icon.svg $(share)/icons/hicolor/scalable/apps/tailremote-viewer.svg
	install -Dm644 assets/OFL.txt $(share)/licenses/tailremote-viewer/Inter-OFL.txt

deb: build
	packaging/build-deb.sh

uninstall:
	rm -f $(DESTDIR)$(PREFIX)/bin/tailremote-viewer
	rm -f $(share)/applications/tailremote-viewer.desktop
	rm -f $(share)/icons/hicolor/scalable/apps/tailremote-viewer.svg
	rm -rf $(share)/licenses/tailremote-viewer

.PHONY: build install deb uninstall
