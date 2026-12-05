#!/usr/bin/env bash
# cast-hub 自动测试(不需要手机)。在登录了桌面的用户下运行: bash tests/run-tests.sh
# 会弹出几次全屏测试画面(彩色小球 + 提示音),每次十几秒，全程约 1~2 分钟。
#
# 覆盖:
#   1. 服务: cast-hub / cast-p2pd 在运行，AirPlay、DLNA 在监听
#   2. Miracast 广播: Wi-Fi 直连设备名、WFD 显示端信息
#   3. Miracast 投屏(假手机 tests/fake-wfd-source.py):RTSP 协商、播放窗口全屏、Esc/F11、声音、心跳、TEARDOWN
#   4. 独占: Miracast / DLNA / AirPlay 任何一个在投时，其他的都关闭或拒绝;结束后恢复
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
export DISPLAY="${DISPLAY:-:0}"
NAME="${CAST_NAME:-Ubuntu-投屏}"
dlna_addr() { ss -ltn | grep -oP '\b(\d+\.){3}\d+:49494\b' | head -1; }
pass=0; fail=0

ok()   { echo "PASS  $*"; pass=$((pass+1)); }
bad()  { echo "FAIL  $*"; fail=$((fail+1)); }
chk()  { local name="$1"; shift; if "$@" >/dev/null 2>&1; then ok "$name"; else bad "$name"; fi; }
port_open() { ss -ltn | grep -qE ":$1\b"; }
owner() { cast-hub status | sed -n 's/^owner: //p'; }
WPA=/run/cast-p2pd/wpa
wpa() { sudo wpa_cli -p $WPA -i "$(sudo ls $WPA | grep '^p2p-dev-' | head -1)" "$@"; }
go_up() { local g; g="$(ls /sys/class/net | grep '^p2p-wl' | head -1)"; [ -n "$g" ] && iw dev "$g" info | grep -q 'type P2P-GO' && iw dev "$g" info | grep -q channel; }
go_down() { ! go_up; }
wfd_state() { wpa wfd_subelem_get 0 | tr -d '\n'; }
wait_for() { local t=$1; shift; for _ in $(seq $((t*2))); do "$@" >/dev/null 2>&1 && return 0; sleep 0.5; done; return 1; }
is_owner() { [ "$(owner)" = "$1" ]; }
wfd_is() { [ "$(wfd_state)" = "$1" ]; }
has_window() { [ -n "$(gst_window)" ]; }
port_closed() { ! port_open "$1"; }
hub_p2p_ok() { cast-hub status | grep -q "miracast: waiting (p2pd-ok)"; }
gst_window() { xdotool search --class GStreamer 2>/dev/null | tail -1; }
is_fullscreen() { xprop -id "$1" _NET_WM_STATE 2>/dev/null | grep -q FULLSCREEN; }
soap() {
  curl -s -m 5 "http://$(dlna_addr)/upnp/control/rendertransport1" -H 'Content-Type: text/xml; charset="utf-8"' \
    -H "SOAPAction: \"urn:schemas-upnp-org:service:AVTransport:1#$1\"" \
    --data "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><u:$1 xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\"><InstanceID>0</InstanceID>$2</u:$1></s:Body></s:Envelope>" \
    -o /dev/null -w '%{http_code}'
}

sudo -v || { echo "需要 sudo(读取 Wi-Fi 直连状态)"; exit 1; }
WORK="$(mktemp -d)"
trap 'pkill -f "http.server 8765" 2>/dev/null; rm -rf "$WORK"' EXIT

echo "== 1. 服务"
chk "cast-hub 用户服务运行中"   systemctl --user is-active cast-hub
chk "cast-p2pd 系统服务运行中"  systemctl is-active cast-p2pd
chk "AirPlay 监听 7000"         wait_for 10 port_open 7000
chk "DLNA 监听 49494"           wait_for 10 port_open 49494
chk "hub 已连上 cast-p2pd"      wait_for 10 hub_p2p_ok

echo "== 2. Miracast 广播"
dn="$(wpa get device_name)"
[ "$dn" = "$NAME" ] && ok "Wi-Fi 直连设备名 = $NAME" || bad "Wi-Fi 直连设备名 = '$dn'"
[ "$(wpa get wifi_display)" = "1" ] && ok "Wi-Fi Display 已开启" || bad "Wi-Fi Display 未开启"
[ "$(wfd_state)" = "000600111c44012c" ] && ok "WFD: 主显示器、可投屏、RTSP 7236" || bad "WFD 子元素 $(wfd_state)"
wait_for 10 go_down && ok "空闲时没有残留的 Wi-Fi 直连组(在监听等手机)" || bad "空闲时有残留的 Wi-Fi 直连组"
[ "$(wpa get config_methods)" = "virtual_push_button" ] && ok "只用按键配对(手机不会要 PIN)" || bad "config_methods=$(wpa get config_methods)"

echo "== 3. Miracast 投屏(假手机)"
python3 "$HERE/fake-wfd-source.py" --duration 12 > "$WORK/wfd.log" 2>&1 &
FAKE=$!
sleep 1
chk "hub 接受测试连接" cast-hub test-peer 127.0.0.1 7236
if wait_for 15 is_owner miracast; then ok "hub 记录 Miracast 正在投屏"; else bad "hub 没进入 Miracast 投屏"; fi
W=""; wait_for 10 has_window && W="$(gst_window)"
if [ -n "$W" ]; then
  ok "弹出播放窗口 $W"
  wait_for 5 is_fullscreen "$W" && ok "窗口自动全屏" || bad "窗口没有全屏"
  python3 "$HERE/xkey.py" "$W" Escape; sleep 1
  is_fullscreen "$W" && bad "Esc 没有退出全屏" || ok "Esc 退出全屏"
  python3 "$HERE/xkey.py" "$W" F11; sleep 1
  is_fullscreen "$W" && ok "F11 回到全屏" || bad "F11 没有回到全屏"
else
  bad "没有弹出播放窗口"
fi
LANG=C pactl list sink-inputs 2>/dev/null | grep -q "application.name = \"$NAME\"" && ok "有声音输出(PipeWire 里有 $NAME)" || bad "没有声音输出"
wait_for 5 port_closed 7000 && ok "投屏中 AirPlay 已关闭" || bad "投屏中 AirPlay 仍在监听"
wait_for 5 port_closed 49494 && ok "投屏中 DLNA 已关闭" || bad "投屏中 DLNA 仍在监听"
[ "$(wfd_state)" = "000600011c44012c" ] && ok "投屏中 Wi-Fi 直连显示为忙" || bad "投屏中 WFD 子元素 $(wfd_state)"
r="$(cast-hub test-peer 127.0.0.1 7999)"; [ "$r" = BUSY ] && ok "第二个 Miracast 被拒绝" || bad "第二个 Miracast 返回 $r"
wait "$FAKE"; fake_rc=$?
sed 's/^/      /' "$WORK/wfd.log"
[ $fake_rc -eq 0 ] && ok "RTSP 协商/心跳/TEARDOWN 全部通过" || bad "假手机检查有失败项(见上)"
wait_for 10 is_owner "-" && ok "投屏结束，hub 空闲" || bad "投屏结束后 hub 仍占用"
wait_for 10 port_open 7000  && ok "结束后 AirPlay 恢复" || bad "结束后 AirPlay 未恢复"
wait_for 10 port_open 49494 && ok "结束后 DLNA 恢复"    || bad "结束后 DLNA 未恢复"
wait_for 10 wfd_is 000600111c44012c \
  && ok "结束后 Wi-Fi 直连恢复可投屏" || bad "结束后 WFD 子元素 $(wfd_state)"

echo "== 4. DLNA 投屏时独占"
gst-launch-1.0 -q videotestsrc num-buffers=450 pattern=ball ! "video/x-raw,width=1280,height=720,framerate=30/1" \
  ! x264enc speed-preset=ultrafast ! mp4mux ! filesink location="$WORK/test.mp4" >/dev/null 2>&1
python3 -m http.server 8765 --bind 127.0.0.1 --directory "$WORK" >/dev/null 2>&1 &
sleep 1
[ "$(soap SetAVTransportURI "<CurrentURI>http://127.0.0.1:8765/test.mp4</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>")" = 200 ] \
  && [ "$(soap Play '<Speed>1</Speed>')" = 200 ] && ok "DLNA 开始播放" || bad "DLNA 播放指令失败"
wait_for 10 is_owner dlna && ok "hub 记录 DLNA 正在投屏" || bad "hub 没进入 DLNA 投屏"
W=""; wait_for 10 has_window && W="$(gst_window)"
[ -n "$W" ] && wait_for 5 is_fullscreen "$W" && ok "DLNA 窗口自动全屏" || bad "DLNA 窗口没有全屏"
wait_for 5 port_closed 7000 && ok "DLNA 投屏中 AirPlay 已关闭" || bad "DLNA 投屏中 AirPlay 仍在监听"
wait_for 5 wfd_is 000600011c44012c \
  && ok "DLNA 投屏中 Miracast 显示为忙" || bad "DLNA 投屏中 WFD 子元素 $(wfd_state)"
r="$(cast-hub test-peer 127.0.0.1 7999)"; [ "$r" = BUSY ] && ok "DLNA 投屏中 Miracast 被拒绝" || bad "DLNA 投屏中 Miracast 返回 $r"
soap Stop "" >/dev/null
wait_for 10 is_owner "-" && ok "DLNA 停止后 hub 空闲" || bad "DLNA 停止后 hub 仍占用"
wait_for 10 port_open 7000 && ok "DLNA 停止后 AirPlay 恢复" || bad "DLNA 停止后 AirPlay 未恢复"
wait_for 10 wfd_is 000600111c44012c && ok "DLNA 停止后 Miracast 恢复可投屏" || bad "DLNA 停止后 WFD 子元素 $(wfd_state)"

echo "== 5. AirPlay 连接时独占"
( exec 3<>/dev/tcp/127.0.0.1/7000; sleep 6; exec 3>&- ) &
AP=$!
wait_for 5 is_owner airplay && ok "hub 记录 AirPlay 正在投屏" || bad "hub 没进入 AirPlay 投屏"
wait_for 5 port_closed 49494 && ok "AirPlay 投屏中 DLNA 已关闭" || bad "AirPlay 投屏中 DLNA 仍在监听"
r="$(cast-hub test-peer 127.0.0.1 7999)"; [ "$r" = BUSY ] && ok "AirPlay 投屏中 Miracast 被拒绝" || bad "AirPlay 投屏中 Miracast 返回 $r"
wait "$AP"
wait_for 10 port_open 49494 && ok "AirPlay 断开后 DLNA 恢复" || bad "AirPlay 断开后 DLNA 未恢复"

echo
echo "通过 $pass 项，失败 $fail 项"
[ $fail -eq 0 ]
