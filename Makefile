SHELL := /bin/bash
PREFIX ?= /usr/local
DESTDIR ?=
CARGO ?= cargo
CARGO_TARGET_DIR ?= target

BIN := bin
RELEASE_DIR := $(CARGO_TARGET_DIR)/release
HUB := $(BIN)/cast-hub
P2PD := $(BIN)/cast-p2pd
GUI := $(BIN)/cast-gui
NETMODE := $(BIN)/cast-netmode

.PHONY: all build test fmt clippy clean install uninstall

all: build

build:
	$(CARGO) build --release --workspace
	@mkdir -p $(BIN)
	install -m 755 $(RELEASE_DIR)/cast-hub $(HUB)
	install -m 755 $(RELEASE_DIR)/cast-p2pd $(P2PD)
	install -m 755 $(RELEASE_DIR)/cast-gui $(GUI)
	install -m 755 $(RELEASE_DIR)/cast-netmode $(NETMODE)

test:
	$(CARGO) test --workspace -- --test-threads=1

fmt:
	$(CARGO) fmt --all

clippy:
	$(CARGO) clippy --workspace --all-targets -- -D warnings

install:
	@test -x $(HUB) -a -x $(P2PD) -a -x $(GUI) -a -x $(NETMODE) || { echo "缺少 bin/ 下的二进制,请先 make build" >&2; exit 1; }
	install -d $(DESTDIR)$(PREFIX)/bin $(DESTDIR)$(PREFIX)/sbin
	install -m 755 $(HUB) $(DESTDIR)$(PREFIX)/bin/cast-hub
	install -m 755 $(GUI) $(DESTDIR)$(PREFIX)/bin/cast-gui
	install -m 755 $(NETMODE) $(DESTDIR)$(PREFIX)/bin/cast-netmode
	install -m 755 $(P2PD) $(DESTDIR)$(PREFIX)/sbin/cast-p2pd
	install -d $(DESTDIR)$(PREFIX)/share/applications \
		$(DESTDIR)$(PREFIX)/share/icons/hicolor/scalable/apps \
		$(DESTDIR)$(PREFIX)/share/pixmaps
	install -m 644 packaging/cast-gui.desktop $(DESTDIR)$(PREFIX)/share/applications/cast-gui.desktop
	install -m 644 assets/cast.svg $(DESTDIR)$(PREFIX)/share/icons/hicolor/scalable/apps/cast.svg
	install -m 644 assets/cast.svg $(DESTDIR)$(PREFIX)/share/pixmaps/cast.svg
	-update-desktop-database $(DESTDIR)$(PREFIX)/share/applications 2>/dev/null || true
	-gtk-update-icon-cache -f -t $(DESTDIR)$(PREFIX)/share/icons/hicolor 2>/dev/null || true

uninstall:
	rm -f $(DESTDIR)$(PREFIX)/bin/cast-hub $(DESTDIR)$(PREFIX)/bin/cast-gui \
		$(DESTDIR)$(PREFIX)/bin/cast-netmode \
		$(DESTDIR)$(PREFIX)/sbin/cast-p2pd \
		$(DESTDIR)$(PREFIX)/share/applications/cast-gui.desktop \
		$(DESTDIR)$(PREFIX)/share/icons/hicolor/scalable/apps/cast.svg \
		$(DESTDIR)$(PREFIX)/share/pixmaps/cast.svg

clean:
	$(CARGO) clean
	rm -rf $(BIN)
