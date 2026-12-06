#!/usr/bin/env bash
# 构建 cast 的 deb 包。
#
#   bash packaging/build-deb.sh
#
# 产物: dist/cast_<版本>_<架构>.deb
#
# 默认会把本机的 /usr/local/bin/uxplay、/usr/local/bin/gmediarender 一起打包
# (它们是 install.sh 编译的补丁版,支持 Esc/F11 全屏与中文设备名)。
# 没有这两个文件时,deb 会改为依赖软件源里的 uxplay / gmediarender。
#
# 可用环境变量:
#   VERSION=1.0.0        指定版本（默认取 Cargo.toml 的 workspace 版本）
#   BUNDLE_RECEIVERS=0   不打包本机的 UxPlay / gmediarender,改为写进依赖
#   UXPLAY_BIN=...       指定 UxPlay 路径
#   GMRENDER_BIN=...     指定 gmediarender 路径
set -euo pipefail

HERE="$(cd "$(dirname "$0")/.." && pwd)"
cd "$HERE"

WORKSPACE_VERSION="$(awk '
  /^\[workspace\.package\]/ { in_section = 1; next }
  /^\[/ { in_section = 0 }
  in_section && $1 == "version" {
    gsub(/"/, "", $3)
    print $3
    exit
  }
' Cargo.toml)"
VERSION="${VERSION:-$WORKSPACE_VERSION}"
VERSION="${VERSION#v}"
if [ -z "$VERSION" ]; then
  echo "错误: 无法从 Cargo.toml 读取版本号，请用 VERSION=... 指定" >&2
  exit 1
fi
ARCH="$(dpkg --print-architecture)"
PKG="cast"
NAME="${PKG}_${VERSION}_${ARCH}"
DIST="$HERE/dist"
ROOT="$DIST/$NAME"

UXPLAY_BIN="${UXPLAY_BIN:-/usr/local/bin/uxplay}"
GMRENDER_BIN="${GMRENDER_BIN:-/usr/local/bin/gmediarender}"
BUNDLE_RECEIVERS="${BUNDLE_RECEIVERS:-1}"

echo "==> 编译 Rust 程序"
make build

if [ "$BUNDLE_RECEIVERS" = "1" ] && { [ ! -x "$UXPLAY_BIN" ] || [ ! -x "$GMRENDER_BIN" ]; }; then
  echo "提示: 未找到 $UXPLAY_BIN 或 $GMRENDER_BIN,本次不打包接收端,改为依赖软件源版本。"
  echo "      想要补丁版(全屏/Esc/中文设备名),先运行 bash install.sh。"
  BUNDLE_RECEIVERS=0
fi

echo "==> 准备目录"
rm -rf "$ROOT"
mkdir -p "$ROOT/DEBIAN" \
  "$ROOT/usr/bin" "$ROOT/usr/sbin" \
  "$ROOT/usr/share/applications" \
  "$ROOT/usr/share/icons/hicolor/scalable/apps" \
  "$ROOT/usr/share/pixmaps" \
  "$ROOT/usr/lib/systemd/user" \
  "$ROOT/lib/systemd/system" \
  "$ROOT/usr/share/doc/$PKG"

install -m 755 bin/cast-hub "$ROOT/usr/bin/cast-hub"
install -m 755 bin/cast-gui "$ROOT/usr/bin/cast-gui"
install -m 755 bin/cast-netmode "$ROOT/usr/bin/cast-netmode"
install -m 755 bin/cast-p2pd "$ROOT/usr/sbin/cast-p2pd"
if [ "$BUNDLE_RECEIVERS" = "1" ]; then
  install -m 755 "$UXPLAY_BIN" "$ROOT/usr/bin/uxplay"
  install -m 755 "$GMRENDER_BIN" "$ROOT/usr/bin/gmediarender"
fi
if command -v desktop-file-validate >/dev/null 2>&1; then
  desktop-file-validate packaging/cast-gui.desktop
fi
install -m 644 packaging/cast-gui.desktop "$ROOT/usr/share/applications/cast-gui.desktop"
install -m 644 assets/cast.svg "$ROOT/usr/share/icons/hicolor/scalable/apps/cast.svg"
install -m 644 assets/cast.svg "$ROOT/usr/share/pixmaps/cast.svg"

cat > "$ROOT/lib/systemd/system/cast-p2pd.service" <<'EOF'
[Unit]
Description=Miracast Wi-Fi Direct helper for cast-hub
After=wpa_supplicant.service NetworkManager.service
Wants=wpa_supplicant.service

[Service]
EnvironmentFile=-/etc/default/cast
ExecStart=/usr/sbin/cast-p2pd
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
EOF

cat > "$ROOT/usr/lib/systemd/user/cast-hub.service" <<'EOF'
[Unit]
Description=Cast hub: AirPlay, DLNA, Miracast and LeLink, one cast at a time
After=graphical-session.target avahi-daemon.service
PartOf=graphical-session.target

[Service]
ExecStart=/usr/bin/cast-hub run
Restart=always
RestartSec=3

[Install]
WantedBy=graphical-session.target
EOF

install -m 644 README.md "$ROOT/usr/share/doc/$PKG/README.md"
install -m 644 README.zh-CN.md "$ROOT/usr/share/doc/$PKG/README.zh-CN.md"
install -m 644 LICENSE "$ROOT/usr/share/doc/$PKG/LICENSE"

echo "==> 计算运行时依赖"
mkdir -p "$DIST/.shlibdeps/debian"
cat > "$DIST/.shlibdeps/debian/control" <<EOF
Source: cast
Section: video
Priority: optional
Maintainer: cast <cast@localhost>
Standards-Version: 4.6.2

Package: cast
Architecture: any
Depends: \${shlibs:Depends}, \${misc:Depends}
Description: AirPlay, DLNA, Miracast and LeLink casting receiver
EOF
BINS=("$ROOT/usr/bin/cast-hub" "$ROOT/usr/bin/cast-gui" "$ROOT/usr/bin/cast-netmode" "$ROOT/usr/sbin/cast-p2pd")
if [ "$BUNDLE_RECEIVERS" = "1" ]; then
  BINS+=("$ROOT/usr/bin/uxplay" "$ROOT/usr/bin/gmediarender")
fi
SHLIBS="$(cd "$DIST/.shlibdeps" && dpkg-shlibdeps -O "${BINS[@]}" 2>/dev/null | sed -n 's/^shlibs:Depends=//p')"
if [ -z "$SHLIBS" ]; then
  SHLIBS="libc6"
fi
rm -rf "$DIST/.shlibdeps"

EXTRA="curl, ca-certificates, gstreamer1.0-plugins-base, gstreamer1.0-plugins-good, gstreamer1.0-plugins-bad, gstreamer1.0-plugins-ugly, gstreamer1.0-libav, gstreamer1.0-x, avahi-daemon, wmctrl, libnotify-bin, dnsmasq-base, dhcpcd-base, wpasupplicant, iw"
if [ "$BUNDLE_RECEIVERS" = "0" ]; then
  EXTRA="$EXTRA, uxplay, gmediarender"
fi

cat > "$ROOT/DEBIAN/control" <<EOF
Package: $PKG
Version: $VERSION
Section: video
Priority: optional
Architecture: $ARCH
Maintainer: cast <cast@localhost>
Installed-Size: $(du -sk "$ROOT" | cut -f1)
Depends: $SHLIBS, $EXTRA
Recommends: network-manager
Description: AirPlay, DLNA, Miracast and LeLink casting receiver
 One background service accepts AirPlay (UxPlay), DLNA (gmediarender),
 Miracast (Wi-Fi Direct) and experimental LeLink (LAN mirroring),
 allowing only one cast at a time. The package includes the Cast Center
 desktop control panel (cast-gui).
 .
 ADB and scrcpy casting are not included or enabled.
EOF

cat > "$ROOT/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if [ ! -e /etc/default/cast ]; then
  U="${SUDO_USER:-}"
  if [ -z "$U" ] || [ "$U" = "root" ]; then
    U="$(getent passwd | awk -F: '$3 >= 1000 && $3 < 60000 && $7 !~ /(nologin|false)/ {print $1; exit}')"
  fi
  if [ -n "$U" ]; then
    printf 'CAST_USER=%s\n' "$U" > /etc/default/cast
    chmod 644 /etc/default/cast
  fi
fi
# 旧版 install.sh 把程序放在 /usr/local；存在时用新包覆盖，避免图形界面
# 或自启动项仍然启动旧二进制。
for bin in cast-gui cast-hub cast-netmode; do
  if [ -e "/usr/local/bin/$bin" ]; then
    cp -f "/usr/bin/$bin" "/usr/local/bin/$bin" || true
  fi
done
if [ -e /usr/local/sbin/cast-p2pd ]; then
  cp -f /usr/sbin/cast-p2pd /usr/local/sbin/cast-p2pd || true
fi
if [ -d /run/systemd/system ]; then
  systemctl daemon-reload || true
fi
if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database -q /usr/share/applications || true
fi
if command -v gtk4-update-icon-cache >/dev/null 2>&1; then
  gtk4-update-icon-cache -q -t /usr/share/icons/hicolor || true
elif command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -q -t /usr/share/icons/hicolor || true
fi
cat <<'NOTE'
Cast is installed. To get started:
  Desktop controls:  Open Cast Center (cast-gui) from the applications menu.
  User service:      systemctl --user enable --now cast-hub
  Miracast:          sudo systemctl enable --now cast-p2pd
                     Follow the README to exclude your Wi-Fi adapter from NetworkManager.
  Wi-Fi mode:        cast-netmode status
                     sudo cast-netmode wifi / sudo cast-netmode miracast
This package does not enable ADB or scrcpy casting.
NOTE
exit 0
EOF
cat > "$ROOT/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -e
if [ -d /run/systemd/system ]; then
  systemctl stop cast-p2pd.service 2>/dev/null || true
fi
exit 0
EOF
chmod 755 "$ROOT/DEBIAN/postinst" "$ROOT/DEBIAN/prerm"
chmod 644 "$ROOT/lib/systemd/system/cast-p2pd.service" \
  "$ROOT/usr/lib/systemd/user/cast-hub.service" \
  "$ROOT/usr/share/doc/$PKG/README.md" \
  "$ROOT/usr/share/doc/$PKG/README.zh-CN.md" \
  "$ROOT/usr/share/doc/$PKG/LICENSE"
find "$ROOT" -type d -exec chmod 755 {} +

echo "==> 打包"
fakeroot dpkg-deb --build --root-owner-group "$ROOT" "$DIST/$NAME.deb" >/dev/null
SHA="$(sha256sum "$DIST/$NAME.deb" | cut -d' ' -f1)"
printf '%s  %s\n' "$SHA" "$NAME.deb" > "$DIST/$NAME.deb.sha256"
echo
echo "完成: $DIST/$NAME.deb"
echo "校验: $DIST/$NAME.deb.sha256"
dpkg-deb -I "$DIST/$NAME.deb" | sed -n '1,20p'
