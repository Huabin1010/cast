# cast

[English](README.md) | **简体中文**

把一台 Ubuntu 桌面变成投屏接收端。一个后台服务提供 AirPlay、DLNA、Miracast 和模拟电视接收，并保证**同一时间只允许一路投屏**：谁来投屏，其余接收端就暂停接收，等这路投屏结束后再自动恢复。

- iPhone：控制中心 → 屏幕镜像 / App 内 AirPlay
- 腾讯视频等 App：播放页的 TV 投屏图标（DLNA）
- 小米 / 安卓：系统自带的「投屏」（Miracast / Wi-Fi Display，Wi-Fi 直连）
- 小米（同一局域网）：在「投屏中心」启用「模拟电视」，再用手机系统的「投屏」搜索电脑名称。
- 桌面控制面板：`cast-gui`（应用菜单里的「投屏中心」）

投屏开始时自动弹出窗口并全屏；`Esc` 退出全屏，`F11` 再切回全屏（Miracast 窗口用 `Alt+F` 切换）。

> **本项目不启用 ADB / scrcpy 投屏。** `cast-hub` 不会检测 USB 设备，也不会自动拉起 `scrcpy`；系统里已安装的 `adb` / `scrcpy` 保持原样，需要时请自行手动使用。

> **平台支持：仅 Linux（Ubuntu 桌面）。** 本项目没有 Windows / macOS 版本：接收端依赖 systemd 用户服务、`wpa_supplicant`、dnsmasq、X11 窗口控制、GStreamer 以及 Linux 专用的托盘库，所以发布包只提供 Linux 版本。

---

## 为什么要「独占」

启用的接收端可以同时等待连接，但同一块屏幕、同一对音箱只能播一路：

- 手机投屏列表里会同时出现多个设备，用户不知道该选哪个；
- 两路同时投过来会抢窗口、抢音频；
- Miracast 的空闲广播还会让手机误以为本机「可投」，实际上已被别的投屏占用。

所以 `cast-hub` 在任意一路开始投屏时，会暂停其他接收端，结束时再恢复。

---

## 架构

```
                        ┌──────────────────────────── cast-hub (用户级 systemd 服务) ────────────────────────────┐
  iPhone ── AirPlay ───►│ UxPlay            ── stdout: CAST_STATE airplay connections=N ──┐                    │
  视频App ── DLNA ─────►│ gmediarender      ── stdout: CAST_STATE dlna PLAYING/STOPPED ───┤  独占调度           │
  安卓/小米 ─ Miracast ►│ Miracast 接收端   ── RTSP 7236 + GStreamer 播放 ────────────────┤  (owner 只有一个)   │
                        └───────────────────────────────▲──────────────────────────────────┘                    │
                                                        │ unix socket /run/cast-p2pd/hub.sock                    │
                        ┌───────────────────────────────┴──────────── cast-p2pd (root 系统服务) ───────────────┐
                        │ 独占无线网卡 · 自建 wpa_supplicant · 广播 WFD 显示端 · Wi-Fi 直连组主 · dnsmasq 分配地址 │
                        └────────────────────────────────────────────────────────────────────────────────────────┘
```

### 代码结构

| 路径 | 角色 |
| --- | --- |
| `crates/cast-hub` | 总控：拉起 / 停掉 UxPlay、gmediarender，解析投屏状态，实现 Miracast 的 RTSP 会话，负责「同一时间只允许一路」的调度。 |
| `crates/cast-p2pd` | 以 root 运行，处理 Miracast 的 Wi-Fi 直连（P2P）：让手机的「投屏」列表里出现本机，手机连上后通过 dnsmasq 拿到地址，再把手机 IP / RTSP 端口告诉 `cast-hub`。 |
| `crates/cast-netmode` | 在「Wi-Fi 上网」和「Miracast 独占无线网卡」之间切换。 |
| `crates/cast-core` | 配置、IPC 行协议、日志环形缓冲、网络模式探测等共享代码。 |
| `gui/` | Rust + GPUI 桌面控制面板：查看状态、分协议启用 / 暂停、修改设备名与 DLNA 端口、查看日志、启动服务。 |
| `Cargo.toml` | Rust workspace；`cargo build` 一次编译全部组件。 |
| `install.sh` | 一键安装：装依赖、编译补丁版 UxPlay / gmediarender、编译并安装 Rust 程序、配置 systemd、放行防火墙端口。 |
| `patches/` | 对上游 UxPlay / gmediarender 的本地补丁。 |
| `packaging/` | deb 打包脚本与桌面入口。 |
| `tests/` | 不需要手机的自动测试，包含一个「假 Miracast 手机」和 X11 按键注入工具。 |

---

## 接收方式

### 模拟电视（LeLink 局域网镜像，实验性）

在「投屏中心」首页打开「模拟电视」，或运行 `cast-hub enable lelink`。电脑可用有线网络，手机用 Wi-Fi，只要两者在同一 IPv4 子网且能互相通信。手机上进入「设置 → 更多连接 → 投屏」，选择电脑设备名。不需要 Wi-Fi 直连、手机端 App、ADB 或 root。

在「设置 → 设备 → 模拟电视分辨率」可选 720p（1280×720）、1080p（1920×1080，默认）或 1440p（2560×1440）。切换档位后重新连接投屏才生效。档位是电脑向手机提供的目标尺寸，不是电脑放大画面；实际输出由手机系统和编码器决定。旧版协议没有已验证的手机原生分辨率选项，1440p 不保证达到原生分辨率。可开启「显示分辨率与帧率」，在画面左下角查看收到的分辨率。

默认关闭，仅建议在可信局域网启用：旧版协议不提供接收端配对验证。需要 Avahi 的 mDNS 发现和 TCP `52266`、`7100`；若网络隔离了客户端或拦截了这些流量，手机可能搜不到或连不上。

支持旧版 LeLink 的 H.264 画面和 44.1 kHz 双声道 AAC-ELD 音频。音频通过会话协商出的临时 UDP 端口传输，使用 GStreamer 的 `avdec_aac`（`gstreamer1.0-libav`）和 `pulsesink` 输出到桌面默认音频设备。如果有画面没声音，请检查手机是否正在播放可投屏的媒体、电脑默认输出设备，以及防火墙是否允许手机访问协商的 UDP 端口。音频和视频没有共同的播放时钟，网络波动时可能出现音画偏差。

为避免端口冲突，AirPlay 的视频 TCP 端口改为 `7002`，其余端口不变。如果你为 AirPlay 配置了逐端口的防火墙规则，请检查 `7002` 是否放行。

### AirPlay（UxPlay）

`cast-hub` 常驻运行 UxPlay，接收 iPhone 的屏幕镜像和 App 内 AirPlay 视频。本地补丁让 UxPlay 支持：

- `Esc` 退出全屏、`F11` 切回全屏；
- 左下角显示分辨率、右下角显示帧率（可调试开关关闭）；
- App 内 AirPlay 视频也能用 iPhone 音量键调音量；
- 媒体标题会导致窗口标题变成「标题 : 应用名」时，仍能找到正确的播放窗口；
- 输出 `CAST_STATE airplay connections=N`，让 `cast-hub` 知道当前有没有投屏。

### DLNA（gmediarender）

常驻运行 gmediarender，接收视频 App 的 TV 投屏。本地补丁让它支持：

- X11 视频窗口自动全屏、`Esc` / `F11` 切换；
- 左下角显示分辨率、右下角显示帧率（可调试开关关闭）；
- 视频窗口被关掉等致命错误时，主动报告 `STOPPED`，让 `cast-hub` 及时恢复其他接收端；
- 输出 `CAST_STATE dlna <状态>`，供 `cast-hub` 判断是否正在播放；
- 修复中文设备名启动失败的问题。

### Miracast（cast-p2pd + cast-hub）

这是最麻烦的一路，因为 Miracast 的 Wi-Fi 直连部分必须由 root 操作网卡，而 RTSP 协商和播放又需要在桌面用户下开窗口，所以拆成两个进程：

1. **cast-p2pd（root）**
   - 独占无线网卡，自己启动一个专用的 `wpa_supplicant`；
   - 通过 WFD 子元素把自己声明为「主显示器、可投屏 / 忙」，让手机的投屏列表里出现本机；
   - 处理小米等手机的配对 / 组主协商，让本机做 Wi-Fi 直连组主（GO），用 dnsmasq 给手机分配地址；
   - 只通过 `/run/cast-p2pd/hub.sock` 和 `cast-hub` 通信。

2. **cast-hub（桌面用户）**
   - 收到手机 IP 和 RTSP 端口后，作为 Miracast 显示端（sink）主动连接手机的 RTSP 服务；
   - 按 WFD 规范完成 M1~M7 协商，回答手机的能力查询（H.264 最高 1080p60、AAC / LPCM 音频）；
   - 用 GStreamer 接收 RTP/MPEG-TS，解码 H.264 视频和 AAC / LPCM 音频并全屏播放；
   - 左下角显示分辨率、右下角显示帧率（可调试开关关闭）；
   - 处理心跳、请求关键帧（IDR）、TEARDOWN 等。

`cast-hub` 与 `cast-p2pd` 之间的协议：

```
hub -> p2pd:  ENABLE <设备名>   空闲可投屏
              BUSY              本机正在 Miracast 投屏，显示忙
              DISABLE           别的方式在投屏，撤掉组主（手机搜不到）
              DISCONNECT        断开当前手机
p2pd -> hub:  PEER <ip> <rtsp端口> <mac> <名字> | GONE | PIN <pin> | LOG <文字>
```

---

## 环境要求

- Ubuntu 桌面版（X11 会话；依赖 `xvimagesink` / `wmctrl` 做全屏和窗口控制）
- Rust 1.90 或更新版本，GStreamer 1.x 开发包，X11 / xkbcommon 开发包（仅构建时需要）
- 有线网络或普通 Wi-Fi 用于上网
- 一块可用于 Miracast 的无线网卡（可选；没有无线网卡时 Miracast 不可用，AirPlay / DLNA 不受影响）
- 安装过程需要 sudo 权限

> **注意**：Miracast 需要由 `cast-p2pd` 独占无线网卡。默认安装后无线网卡会被从 NetworkManager 接管，因此 GNOME 设置里看不到 Wi-Fi，这块网卡也不能同时上网（有线网络不受影响）。需要上网时，可在「投屏中心」里切换到「Wi-Fi 上网」，或运行 `sudo cast-netmode wifi`；要回到 Miracast 时再切回来。详见文末「切换无线网卡」。

---

## 安装

### 方式一：一键脚本

```bash
bash install.sh
```

脚本会：

1. `apt` 安装编译工具、GStreamer / X11 / xkbcommon 开发包、avahi、dnsmasq、wpa_supplicant 等依赖，并在需要时安装 Rust 工具链；
2. 从源码编译 UxPlay 和 gmediarender，并应用 `patches/` 下的补丁，安装到 `/usr/local/bin`；
3. 用 `make build`（cargo）编译 Rust 程序，安装 `cast-hub`、`cast-gui`、`cast-netmode` 与 `cast-p2pd`；
4. 默认写入 NetworkManager 配置并将无线网卡切到 Miracast 模式（可用 `sudo cast-netmode wifi` 切回上网）；
5. 创建系统服务 `cast-p2pd.service`（root）和用户服务 `cast-hub.service`（登录桌面后自动启动）；
6. 安装桌面图标「投屏中心」；
7. 若启用了 ufw，放行局域网内的投屏端口。

可自定义：

```bash
CAST_NAME="客厅电视" LAN_CIDR="192.168.31.0/24" bash install.sh
```

| 环境变量 | 默认值 | 说明 |
| --- | --- | --- |
| `CAST_NAME` | `Ubuntu-投屏` | 手机上显示的设备名 |
| `LAN_CIDR` | `192.168.1.0/24` | 放行防火墙用的局域网网段 |
| `BUILD_DIR` | `~/.cache/cast-build` | 源码编译目录 |

### 方式二：deb 包

在 Ubuntu 26.04 LTS（amd64）上，从 [GitHub 发布页](https://github.com/Huabin1010/cast/releases)下载 `cast_2026.12.7_amd64.deb`，然后在下载目录运行：

```bash
sudo apt install ./cast_2026.12.7_amd64.deb
```

如需自行打包，运行 `bash packaging/build-deb.sh`，再安装 `dist/` 下生成的 `.deb` 与 `.deb.sha256`。版本号默认取 `Cargo.toml` 里的 workspace 版本，也可以用 `VERSION=2026.12.7` 覆盖。本机已安装 `/usr/local/bin/uxplay` 和 `gmediarender` 两个补丁版接收端时，构建脚本默认将它们一并打包；设 `BUNDLE_RECEIVERS=0` 可改为依赖软件源里的版本。

安装后：

```bash
systemctl --user enable --now cast-hub   # 桌面总控
sudo cast-netmode miracast               # 可选，Miracast 需要（会接管无线网卡）
sudo cast-netmode wifi                   # 需要 Wi-Fi 上网时切回
```

> deb 不会自动切换无线网卡模式。需要 Miracast 时运行 `sudo cast-netmode miracast`，需要 Wi-Fi 上网时运行 `sudo cast-netmode wifi`。

### 从源码构建

```bash
make build      # 生成 bin/cast-hub、bin/cast-p2pd、bin/cast-netmode、bin/cast-gui
make test       # Rust 单元测试
sudo make install
```

---

## 桌面控制面板

应用菜单里打开「投屏中心」，或直接运行：

```bash
cast-gui
```

要切换界面语言，打开「**设置 → 外观**」（英文界面中为 **Settings → Appearance**），选择「**简体中文**」或「**English**」。切换立即生效，下次打开投屏中心时仍会使用所选语言。

功能：

- 顶部状态条：当前是否有投屏、占用协议；
- 分别启用 / 暂停 AirPlay、DLNA、Miracast 和模拟电视，并保存开关状态；
- 无线网卡：显示当前是 Wi-Fi 上网还是 Miracast 独占，并可一键切换（切换会请求管理员授权）；
- 设置：修改设备名、DLNA 端口，开启/关闭投屏画面上的分辨率与帧率显示（默认开启）；
- 启动：设置登录后是否自动启动投屏中心，以及启动时是否静默最小化到系统托盘；
- 日志：实时查看 `cast-hub` 最近日志；
- 服务：服务未运行时可直接从面板启动，或打开配置目录；
- 关于：打开 GitHub 仓库，检查更新并直接升级到 GitHub Releases 上的新版本。

### 软件更新

投屏中心启动约 3 秒后会自动向 GitHub 查询一次最新 Release，发现新版本时弹出提示；也可以随时在「**设置 → 关于 → 软件更新**」手动检查。更新流程：

1. 从当前 Release 下载与架构匹配的 `.deb`（同时下载 `.sha256` 校验文件）；
2. 校验文件大小和 SHA-256，不匹配会删除下载并报错；
3. 用户目录安装（`~/.local/bin`）直接解包替换二进制，系统安装则用 `pkexec` 调起 `apt-get`，需要输入管理员密码；
4. 安装完成后重启 `cast-hub` 用户服务，点「立即重启」重启投屏中心即可生效。

自动检查可以用环境变量 `CAST_DISABLE_UPDATE_CHECK=1` 关闭。

配置文件：`~/.config/cast/config.json`（权限 `0600`）。也可以用命令行修改：

```bash
cast-hub set name 客厅电视
cast-hub set dlna-port 49494
cast-hub set overlay off
cast-hub set autostart on
cast-hub set silent-start on
cast-hub enable miracast
cast-hub disable airplay
```

开机启动是当前用户级别的设置：开启后会在 `~/.config/autostart/cast-gui.desktop` 写入自启动项，关闭时删除该文件，不需要 sudo。静默启动开启后，`cast-gui` 启动时窗口不会弹出，而是直接最小化到系统托盘，点击托盘图标即可恢复；投屏开始时播放窗口仍会照常自动弹出。

---

## 使用

### 手机端

| 设备 | 操作 |
| --- | --- |
| iPhone | 控制中心 → 屏幕镜像 → 选择设备名 |
| 视频 App | 播放页 → TV 投屏图标 → 选择设备名 |
| 小米 / 安卓 | 控制中心 → 投屏 → 选择设备名（需要无线网卡） |

设备名默认为 `Ubuntu-投屏`，由 `CAST_NAME` 或控制面板指定。同一时间只允许一路投屏，其他手机会连接失败或看到设备处于「忙」。

### 命令行

```bash
cast-hub status              # 查看当前 owner 和各接收端状态
cast-hub status json         # 机器可读状态
cast-hub logs 100            # 最近 100 行日志
cast-hub run                 # 由 systemd 用户服务调用，一般不用手动执行
cast-hub test-peer IP 端口   # 测试用：假装 Miracast 手机已连上
cast-gui                     # 打开桌面控制面板
```

### 服务管理

```bash
systemctl --user status cast-hub        # 投屏总控（桌面用户）
sudo systemctl status cast-p2pd         # Miracast Wi-Fi 直连（root）

sudo journalctl -u cast-p2pd -f         # 看 Miracast 直连日志
journalctl --user -u cast-hub -f        # 看投屏总控日志
```

### 快捷键

- `Esc`：退出全屏（变成窗口）
- `F11`：切换全屏 / 窗口

播放窗口支持这两个键；部分桌面环境也可以用 `Alt+F` 切换全屏。

---

## 测试

Rust 单元测试不需要图形环境：

```bash
make test
```

端到端测试不需要手机，但需要在已登录桌面、服务已安装并运行的环境中执行：

```bash
bash tests/run-tests.sh
```

测试会弹出几次全屏测试画面（彩色小球 + 提示音），全程约 1~2 分钟，覆盖：

1. 两个服务在运行，AirPlay / DLNA 在监听；
2. Miracast 广播的设备名、WFD 显示端信息、按键配对配置；
3. 用 `tests/fake-wfd-source.py` 模拟 Miracast 手机，验证 RTSP 协商、播放窗口自动全屏、`Esc` / `F11`、声音、心跳和 TEARDOWN；
4. 独占逻辑：Miracast / DLNA / AirPlay 任一路在投屏时，其他接收端必须关闭或拒绝，结束后恢复。

---

## 已知限制与坑

- **无线网卡独占**：这是 Miracast 能工作的前提。NetworkManager 管理着网卡时，会把不是它发起的 P2P 组在建立后立刻拆掉。
- **ath12k 网卡**：本机作为 Wi-Fi 直连客户端时扫描会被驱动中止，找不到手机热点，所以 `cast-p2pd` 坚持让本机当组主（GO）。
- **小米的组主协商**：小米第一次会以 `go_intent=15`（必须自己当组主）发起协商，双方都为 15 必然失败。`cast-p2pd` 通过短暂暂停监听让这次协商超时，小米约 8 秒后会降到 `8` 重试，此时由本机当组主。
- **`AUTONOMOUS_GO`**：默认关闭。开启后空闲时会一直开着一个 `DIRECT-xx` 热点等手机加入，但小米不会加入，而是坚持协商。
- 上游 apt 源里的 UxPlay / gmediarender 功能不全，所以本项目固定 commit 从源码编译并打补丁。
- Miracast 播放窗口依赖 X11（`xvimagesink` + `wmctrl`）。Wayland 会话下若无法全屏，可在登录界面选择「Ubuntu on Xorg」。
- **ADB / scrcpy 投屏未启用**：本项目不包含 USB 设备检测或 `scrcpy` 集成。

### 切换无线网卡：Wi-Fi 上网 / Miracast

无线网卡同一时间只能主要用于一种用途。用 `cast-netmode` 随时切换：

```bash
cast-netmode status          # 查看当前模式
sudo cast-netmode wifi       # 交还 NetworkManager，GNOME 设置里出现 Wi-Fi，Miracast 暂停
sudo cast-netmode miracast   # 交给 cast-p2pd 独占，手机可 Miracast 投屏，设置里看不到 Wi-Fi
```

也可以直接打开「投屏中心」，在「无线网卡」一栏点对应按钮。切换需要管理员授权，大约几秒钟，会中断当前正在进行的投屏；AirPlay / DLNA 不受影响。

> 如果 `cast-netmode wifi` 执行后 GNOME 设置仍未出现 Wi-Fi，注销并重新登录一次，或确认 `nmcli device status` 中无线网卡不再是 `unmanaged`。

---

## 相关调优环境变量

| 变量 | 作用 |
| --- | --- |
| `CAST_NAME` | 首次运行时的默认设备名 |
| `CAST_CONFIG` | 配置文件路径（默认 `~/.config/cast/config.json`） |
| `CAST_DLNA_PORT` | 首次运行时的 DLNA 端口，默认 `49494` |
| `CAST_WFD_RTP_PORT` | Miracast 接收 RTP 的 UDP 端口，默认 `1028` |
| `CAST_HUB_SOCK` | 测试用：覆盖 `cast-hub` 控制 socket 路径 |
| `CAST_P2PD_SOCK` | 测试用：覆盖 `cast-p2pd` 控制 socket 路径 |
| `CAST_WIFI_IF` | 指定用于 Miracast 的无线网卡，留空自动查找 |
| `CAST_P2P_DEBUG=1` | 打印 wpa_supplicant 详细调试日志 |
| `CAST_GO_FREQ` | 常驻组主使用的频段：`5` = 5180 MHz，`2.4` = 2437 MHz，也可直接写 MHz 数值；留空自动。仅 `AUTONOMOUS_GO=1` 时有效 |
| `CAST_AUTONOMOUS_GO=1` | 空闲时保持 Wi-Fi 直连组主（默认关闭） |
| `CAST_USER` | `cast-p2pd` 允许连接 hub socket 的用户 |
