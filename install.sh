#!/usr/bin/env bash
# 一个服务(cast-hub)搞定所有投屏，同一时间只允许一个投屏:
#   iPhone   控制中心「屏幕镜像」/ App 内 AirPlay        -> UxPlay
#   腾讯视频等 App 的 TV 投屏图标(DLNA)                   -> gmediarender
#   小米/安卓 系统自带「投屏」(Miracast,Wi-Fi 直连)       -> cast-p2pd(root) + cast-hub
# 控制面板: cast-gui(Rust + GPUI 桌面界面)
# 测试(不需要手机): bash tests/run-tests.sh
# 投屏开始时自动打开窗口并全屏;Esc 退出全屏变成窗口,F11 再切回全屏(安卓用 Alt+F)。
# 用法: bash install.sh   (中途会要求输入 sudo 密码)
#
# 本项目的 cast-hub / cast-p2pd / cast-netmode / cast-gui 全部用 Rust 编写，安装时自动编译。
# 桌面控制面板使用 gpui-kit(GPUI) 实现。
# Ubuntu 软件源里的 uxplay / gmediarender 不支持 Esc 退出全屏,
# gmediarender 0.3 还会因中文设备名启动失败，所以这里从源码编译打过补丁的版本，装到 /usr/local/bin。
# 补丁在 patches/ 目录。
#
# 本脚本不启用 ADB / scrcpy 投屏:不会检测 USB 设备,也不会自动拉起 scrcpy。
set -euo pipefail

if [ "$(id -u)" -eq 0 ]; then
  echo "请用普通用户运行(不要加 sudo),脚本会在需要时自行调用 sudo。" >&2
  exit 1
fi

HERE="$(cd "$(dirname "$0")" && pwd)"
CAST_NAME="${CAST_NAME:-Ubuntu-投屏}"
LAN_CIDR="${LAN_CIDR:-192.168.1.0/24}"
BUILD_DIR="${BUILD_DIR:-$HOME/.cache/cast-build}"
UXPLAY_REV=dcbeb072d537521037d9a3f99e9ce00cf0a93b71
GMRENDER_REV=8a99c64f5e7f29ca4107f4cf283251c1cfcec0d1

echo "==> 安装依赖"
sudo apt-get update
sudo apt-get install -y \
  git cmake build-essential pkg-config autoconf automake libtool curl ca-certificates \
  libssl-dev libplist-dev libavahi-compat-libdnssd-dev libupnp-dev libx11-dev \
  libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev libgstreamer-plugins-bad1.0-dev \
  gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
  gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly \
  gstreamer1.0-libav gstreamer1.0-x avahi-daemon \
  libxkbcommon-dev libxkbcommon-x11-dev libxcb1-dev libxcb-xkb-dev \
  libfontconfig1-dev libfreetype-dev python3 \
  libnotify-bin wmctrl dnsmasq-base dhcpcd-base wpasupplicant iw

gst-inspect-1.0 xvimagesink >/dev/null

# Rust 1.90+ 才能编译 edition 2024 与当前 GPUI 依赖。系统源里的 cargo 往往太旧。
rust_ok() {
  command -v cargo >/dev/null 2>&1 || return 1
  command -v rustc >/dev/null 2>&1 || return 1
  local ver
  ver="$(rustc --version | awk '{print $2}')"
  [ "$(printf '%s\n%s\n' 1.90 "$ver" | sort -V | head -1)" = "1.90" ]
}
if ! rust_ok; then
  echo "==> 安装 Rust 工具链(rustup stable)"
  if command -v rustup >/dev/null 2>&1; then
    rustup toolchain install stable --profile minimal
    rustup default stable
  else
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
      | sh -s -- -y --profile minimal --default-toolchain stable
  fi
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
fi
if ! rust_ok; then
  echo "Rust 版本仍然过低，需要 1.90 或更新版本(https://rustup.rs/)。" >&2
  exit 1
fi
echo "Rust: $(rustc --version)"

fetch() {  # $1 url, $2 dir, $3 commit
  local i
  for i in 1 2 3; do
    rm -rf "$BUILD_DIR/$2"
    if git clone -q "$1" "$BUILD_DIR/$2"; then
      git -C "$BUILD_DIR/$2" checkout -q "$3"
      return 0
    fi
    echo "克隆失败,${i}/3,5 秒后重试..." >&2
    sleep 5
  done
  return 1
}
mkdir -p "$BUILD_DIR"

echo "==> 编译 UxPlay (AirPlay)"
fetch https://github.com/FDH2/UxPlay.git UxPlay "$UXPLAY_REV"
git -C "$BUILD_DIR/UxPlay" apply "$HERE/patches/uxplay-local.patch"
cmake -S "$BUILD_DIR/UxPlay" -B "$BUILD_DIR/UxPlay/build" -DCMAKE_BUILD_TYPE=Release >/dev/null
make -C "$BUILD_DIR/UxPlay/build" -j"$(nproc)" >/dev/null
sudo make -C "$BUILD_DIR/UxPlay/build" install >/dev/null

echo "==> 编译 gmediarender (DLNA)"
fetch https://github.com/hzeller/gmrender-resurrect.git gmrender-resurrect "$GMRENDER_REV"
cd "$BUILD_DIR/gmrender-resurrect"
git apply "$HERE/patches/gmrender-local.patch"
./autogen.sh >/dev/null 2>&1
./configure --prefix=/usr/local \
  CPPFLAGS="-DHAVE_X11_FULLSCREEN $(pkg-config --cflags gstreamer-video-1.0 x11)" \
  LIBS="$(pkg-config --libs gstreamer-video-1.0 x11)" >/dev/null
make -j"$(nproc)" >/dev/null
sudo make install >/dev/null
cd "$HERE"

echo "==> 编译 Rust 程序: cast-hub / cast-p2pd / cast-netmode / cast-gui"
cd "$HERE"
make build
sudo make install

echo "==> 安装 cast-p2pd(Miracast 的 Wi-Fi 直连，系统服务)"
# 无线网卡交给 cast-p2pd 独占做 Miracast:NetworkManager 管着时，会把不是它发起的 Wi-Fi 直连组立刻拆掉。
# 代价：这块网卡不再用于连路由器上网(有线网不受影响)。
# 之后可以在「投屏中心」里，或运行 sudo cast-netmode wifi / miracast 随时切换。
WIFI_IF="$(iw dev | awk '/Interface/{i=$2} /type managed/{if (i !~ /^p2p-/) {print i; exit}}')"
TMP="$(mktemp -d)"
cat > "$TMP/cast-p2pd.service" <<EOF
[Unit]
Description=Miracast Wi-Fi Direct helper for cast-hub
After=wpa_supplicant.service NetworkManager.service
Wants=wpa_supplicant.service

[Service]
Environment=CAST_USER=$(id -un)
ExecStart=/usr/local/sbin/cast-p2pd
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
EOF
sudo install -m 644 "$TMP/cast-p2pd.service" /etc/systemd/system/cast-p2pd.service
rm -rf "$TMP"
sudo systemctl daemon-reload
if [ -n "$WIFI_IF" ]; then
  echo "==> 默认使用 Miracast 模式: 无线网卡 $WIFI_IF 由 cast-p2pd 独占"
  sudo /usr/local/bin/cast-netmode miracast
else
  echo "没有找到无线网卡,Miracast 不可用(其他投屏方式不受影响)"
  printf '[keyfile]\nunmanaged-devices+=interface-name:p2p-dev-*;interface-name:p2p-wl*\n' \
    | sudo tee /etc/NetworkManager/conf.d/99-zz-cast-p2p.conf >/dev/null
  sudo nmcli general reload conf || true
  sudo systemctl enable cast-p2pd.service
  sudo systemctl restart cast-p2pd.service
fi

# apt 装 gmediarender 时会启用一个系统级服务，它没有桌面显示，会在投屏列表里多出一个没画面的设备。
if systemctl list-unit-files gmediarender.service >/dev/null 2>&1; then
  sudo systemctl disable --now gmediarender.service || true
fi

echo "==> 放行局域网内的投屏端口 (ufw 启用时)"
if sudo ufw status | grep -qiE "active|激活"; then
  sudo ufw allow from "$LAN_CIDR" to any port 7000:7100 proto tcp comment 'cast airplay'
  sudo ufw allow from "$LAN_CIDR" to any port 6000:7100 proto udp comment 'cast airplay'
  sudo ufw allow from "$LAN_CIDR" to any port 49494 proto tcp comment 'cast dlna'
  sudo ufw allow from "$LAN_CIDR" to any port 1900 proto udp comment 'cast ssdp'
  sudo ufw allow from "$LAN_CIDR" to any port 5353 proto udp comment 'cast mdns'
fi

echo "==> 安装用户级服务 cast-hub(登录桌面后自动启动)"
UNIT_DIR="$HOME/.config/systemd/user"
mkdir -p "$UNIT_DIR"
# 旧版本的两个独立服务并入 cast-hub
for old in cast-airplay cast-dlna; do
  systemctl --user disable --now "$old.service" 2>/dev/null || true
  rm -f "$UNIT_DIR/$old.service"
done

cat > "$UNIT_DIR/cast-hub.service" <<EOF
[Unit]
Description=Cast hub: AirPlay + DLNA + Miracast, one cast at a time
After=graphical-session.target avahi-daemon.service
PartOf=graphical-session.target

[Service]
Environment=CAST_NAME=$CAST_NAME
ExecStart=/usr/local/bin/cast-hub run
Restart=always
RestartSec=3

[Install]
WantedBy=graphical-session.target
EOF

# ADB / scrcpy 投屏不在此项目中启用:cast-hub 不会检测 USB 设备，也不会自动拉起 scrcpy。
# 系统里已安装的 adb / scrcpy 保持原样，仅由用户在其他场景手动使用。

# 桌面图标(应用菜单与 Ubuntu Dock/任务栏里的「投屏中心」)
ICON_ROOT="$HOME/.local/share/icons/hicolor"
mkdir -p "$HOME/.local/share/applications" "$ICON_ROOT/scalable/apps"
install -m 644 "$HERE/packaging/cast-gui.desktop" "$HOME/.local/share/applications/cast-gui.desktop"
install -m 644 "$HERE/assets/cast.svg" "$ICON_ROOT/scalable/apps/cast.svg"
if [ ! -e "$ICON_ROOT/index.theme" ] && [ -f /usr/share/icons/hicolor/index.theme ]; then
  install -m 644 /usr/share/icons/hicolor/index.theme "$ICON_ROOT/index.theme"
fi
if command -v gtk4-update-icon-cache >/dev/null 2>&1; then
  gtk4-update-icon-cache -f -t "$ICON_ROOT" >/dev/null 2>&1 || true
elif command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t "$ICON_ROOT" >/dev/null 2>&1 || true
fi
update-desktop-database "$HOME/.local/share/applications" 2>/dev/null || true

systemctl --user daemon-reload
systemctl --user enable cast-hub.service
systemctl --user restart cast-hub.service
sleep 3

echo
systemctl --user --no-pager status cast-hub.service | grep -E '●|Active:' || true
echo
echo "完成。设备名: $CAST_NAME(同一时间只允许一个投屏)"
echo "控制面板: 应用菜单里的「投屏中心」,或运行 cast-gui"
echo "iPhone:    控制中心 -> 屏幕镜像 -> 选 $CAST_NAME"
echo "腾讯视频:  播放页 TV 投屏图标 -> 选 $CAST_NAME"
echo "小米/安卓: 控制中心「投屏」-> 选 $CAST_NAME(Miracast,需要无线网卡)"
echo "测试:      bash $HERE/tests/run-tests.sh"
echo "全屏: Esc 退出全屏,F11 切回(安卓窗口用 Alt+F)"
