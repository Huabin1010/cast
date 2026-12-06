# cast

**English** | [简体中文](README.zh-CN.md)

Turn an Ubuntu desktop into an AirPlay, DLNA, Miracast, or LeLink receiver. A single background service ensures that **only one cast runs at a time**: the other receivers are paused and then restored when the cast ends.

- iPhone: Control Center → Screen Mirroring, or in-app AirPlay
- Apps such as Tencent Video: the TV button on the player page (DLNA)
- Xiaomi / Android: the built-in "Cast" entry (Miracast / Wi-Fi Display over Wi-Fi Direct)
- Xiaomi on the local network: enable the experimental TV receiver (模拟电视) and select the computer in the phone's built-in Cast settings.
- Desktop control panel: `cast-gui` ("Cast Center" in the application menu)

A player window pops up and goes fullscreen automatically when a cast starts. `Esc` leaves fullscreen, `F11` returns to it (Miracast windows also accept `Alt+F`).

> **ADB / scrcpy casting is not enabled.** `cast-hub` never scans for USB devices and never launches `scrcpy`. Any `adb` / `scrcpy` already installed on the system is left untouched — use it manually if you need it.

> **Platform support: Linux only (Ubuntu desktop).** There is no Windows or macOS port. The receiver depends on systemd user services, `wpa_supplicant`, `dnsmasq`, X11 window control, GStreamer and Linux-only tray libraries, so release builds are published for Linux only.

---

## Why exclusivity

Enabled receivers can listen concurrently, but one screen and one pair of speakers can only play one stream:

- phones see several devices in the cast list and the user does not know which one to pick;
- two simultaneous casts fight over the window and the audio device;
- Miracast's idle advertisement makes phones believe the machine is "available" even though another protocol already owns it.

Whenever a cast starts, `cast-hub` pauses the other receivers and brings them back when the cast ends.

---

## Architecture

```
                        ┌──────────────────────────── cast-hub (systemd user service) ───────────────────────────┐
  iPhone ── AirPlay ───►│ UxPlay            ── stdout: CAST_STATE airplay connections=N ──┐                    │
  Video app ── DLNA ───►│ gmediarender      ── stdout: CAST_STATE dlna PLAYING/STOPPED ───┤  exclusive          │
  Android / Xiaomi ────►│ Miracast receiver ── RTSP 7236 + GStreamer playback ────────────┤  scheduling         │
                        │                 (Miracast / Wi-Fi Display)                       │  (single owner)     │
                        └───────────────────────────────▲──────────────────────────────────┘                    │
                                                        │ unix socket /run/cast-p2pd/hub.sock                    │
                        ┌───────────────────────────────┴──────────── cast-p2pd (root system service) ──────────────┐
                        │ exclusive wireless card · own wpa_supplicant · advertise WFD sink · Wi-Fi Direct group    │
                        │ owner · dnsmasq address assignment                                                        │
                        └───────────────────────────────────────────────────────────────────────────────────────────┘
```

### Repository layout

| Path | Role |
| --- | --- |
| `crates/cast-hub` | Orchestrator: starts / stops UxPlay and gmediarender, parses cast state, implements the Miracast RTSP session, and enforces "one cast at a time". |
| `crates/cast-p2pd` | Runs as root and handles Miracast Wi-Fi Direct (P2P): makes the machine show up in the phone's cast list, lets the phone obtain an address via dnsmasq, then reports the phone IP / RTSP port to `cast-hub`. |
| `crates/cast-netmode` | Switches the wireless card between "Wi-Fi for internet" and "exclusive for Miracast". |
| `crates/cast-core` | Shared code: configuration, line-based IPC protocol, ring-buffer logging, network-mode probing. |
| `gui/` | Rust + GPUI desktop control panel: view status, enable / pause each protocol, change device name and DLNA port, view logs, start the service. |
| `Cargo.toml` | Rust workspace; `cargo build` compiles everything at once. |
| `install.sh` | One-shot installer: dependencies, patched UxPlay / gmediarender build, Rust build and install, systemd units, firewall ports. |
| `patches/` | Local patches against upstream UxPlay / gmediarender. |
| `packaging/` | deb packaging script and desktop entry. |
| `tests/` | Tests that do not need a phone, including a "fake Miracast phone" and an X11 key-injection tool. |

---

## How each receiver works

### Experimental TV receiver (LeLink LAN mirroring)

Enable 模拟电视 in Cast Center or run `cast-hub enable lelink`. With the phone and desktop on the same IPv4 subnet, use Xiaomi's built-in Cast settings to select the desktop name. The desktop may use Ethernet; no Wi-Fi Direct, phone app, ADB, or root is needed.

In Settings → Device → 模拟电视分辨率, choose 720p (1280×720), 1080p (1920×1080, default), or 1440p (2560×1440), then reconnect. These are target sizes advertised to the phone, not desktop upscaling. The phone and its encoder choose the actual output. Legacy LeLink has no verified native-resolution setting, and 1440p does not guarantee a match with the phone display. Enable the resolution and FPS overlay to see the received resolution in the lower-left corner.

Use only on a trusted LAN: the legacy protocol has no pairing verification. It is off by default and uses Avahi mDNS discovery and TCP ports `52266` and `7100`.

Legacy LeLink supports H.264 video and 44.1 kHz stereo AAC-ELD audio. Audio uses a UDP port negotiated per session and plays through the desktop's default output using GStreamer's `avdec_aac` (`gstreamer1.0-libav`) and `pulsesink`. If video works but audio does not, check whether the phone is playing media that can be cast, whether the desktop output is correct, and whether the firewall allows the phone to reach the negotiated UDP port. Audio and video do not share a playback clock, so network jitter can affect lip sync.

AirPlay now uses TCP `7002` instead of `7100` for mirroring to avoid a port conflict. Its other ports are unchanged. Check `7002` if your firewall allows AirPlay by individual port.

### AirPlay (UxPlay)

`cast-hub` keeps UxPlay running to receive iPhone screen mirroring and in-app AirPlay video. Local patches add:

- `Esc` leaves fullscreen, `F11` returns to it;
- resolution in the bottom-left corner and frame rate in the bottom-right (the overlay can be disabled);
- the iPhone volume buttons also control the volume of in-app AirPlay video;
- the playback window is still found correctly when the media title turns the window title into "title : app name";
- a `CAST_STATE airplay connections=N` line on stdout so `cast-hub` knows whether a cast is active.

### DLNA (gmediarender)

gmediarender runs permanently to receive "cast to TV" from video apps. Local patches add:

- automatic fullscreen for the X11 video window, `Esc` / `F11` toggling;
- resolution in the bottom-left corner and frame rate in the bottom-right (the overlay can be disabled);
- fatal errors such as a closed video window are reported as `STOPPED` so `cast-hub` can restore the other receivers immediately;
- a `CAST_STATE dlna <state>` line on stdout so `cast-hub` can tell whether playback is running;
- a fix for startup failures with non-ASCII (e.g. Chinese) device names.

### Miracast (cast-p2pd + cast-hub)

This is the hard one. The Wi-Fi Direct part of Miracast has to control the wireless card as root, while RTSP negotiation and playback have to open a window as the desktop user — so it is split into two processes:

1. **cast-p2pd (root)**
   - takes exclusive ownership of the wireless card and starts its own dedicated `wpa_supplicant`;
   - advertises itself through WFD subelements as a "primary display, available / busy" sink so phones list it;
   - handles pairing / group-owner negotiation (including Xiaomi phones) so this machine becomes the Wi-Fi Direct group owner (GO), and hands out addresses with dnsmasq;
   - talks to `cast-hub` only through `/run/cast-p2pd/hub.sock`.

2. **cast-hub (desktop user)**
   - after receiving the phone IP and RTSP port, connects to the phone's RTSP server as a Miracast sink;
   - performs the M1–M7 WFD negotiation and answers capability queries (H.264 up to 1080p60, AAC / LPCM audio);
   - receives RTP/MPEG-TS with GStreamer and plays H.264 video plus AAC / LPCM audio fullscreen;
   - shows resolution in the bottom-left corner and frame rate in the bottom-right (the overlay can be disabled);
   - handles heartbeats, keyframe (IDR) requests and TEARDOWN.

Protocol between `cast-hub` and `cast-p2pd`:

```
hub -> p2pd:  ENABLE <device name>   idle, ready to receive
              BUSY                   a Miracast cast is running here, advertise busy
              DISABLE                another protocol is casting, withdraw the group owner (phone cannot find us)
              DISCONNECT             drop the current phone
p2pd -> hub:  PEER <ip> <rtsp port> <mac> <name> | GONE | PIN <pin> | LOG <text>
```

---

## Requirements

- Ubuntu desktop (X11 session; `xvimagesink` / `wmctrl` are used for fullscreen and window control)
- Rust 1.90 or newer, GStreamer 1.x development packages, X11 / xkbcommon development packages (build time only)
- Wired network or regular Wi-Fi for internet access
- A wireless card usable for Miracast (optional; without one Miracast is unavailable, AirPlay / DLNA are unaffected)
- `sudo` for installation

> **Note:** Miracast requires `cast-p2pd` to take over the wireless card exclusively. After a default install the card is taken away from NetworkManager, so GNOME Settings no longer shows Wi-Fi and that card cannot be used for internet at the same time (wired networking is unaffected). When you need Wi-Fi, switch to "Wi-Fi internet" in the control panel or run `sudo cast-netmode wifi`, and switch back when you want Miracast. See "Switching the wireless card" below.

---

## Installation

### Option 1: one-shot script

```bash
bash install.sh
```

The script will:

1. install build tools, GStreamer / X11 / xkbcommon development packages, avahi, dnsmasq, wpa_supplicant, etc. via `apt`, and the Rust toolchain if needed;
2. build UxPlay and gmediarender from source with the patches under `patches/`, installing them to `/usr/local/bin`;
3. build the Rust programs with `make build` (cargo) and install `cast-hub`, `cast-gui`, `cast-netmode` and `cast-p2pd`;
4. write the NetworkManager configuration and switch the wireless card to Miracast mode by default (use `sudo cast-netmode wifi` to go back to internet mode);
5. create the system service `cast-p2pd.service` (root) and the user service `cast-hub.service` (starts with the desktop session);
6. install the "Cast Center" desktop icon;
7. open the casting ports in the local network if ufw is enabled.

Customisation:

```bash
CAST_NAME="Living Room TV" LAN_CIDR="192.168.31.0/24" bash install.sh
```

| Variable | Default | Meaning |
| --- | --- | --- |
| `CAST_NAME` | `Ubuntu-投屏` | Device name shown on phones |
| `LAN_CIDR` | `192.168.1.0/24` | LAN subnet used for firewall rules |
| `BUILD_DIR` | `~/.cache/cast-build` | Directory for source builds |

### Option 2: deb package

On Ubuntu 26.04 LTS (amd64), download `cast_2026.12.7_amd64.deb` from [GitHub Releases](https://github.com/Huabin1010/cast/releases). In the download directory, run:

```bash
sudo apt install ./cast_2026.12.7_amd64.deb
```

To build the package yourself, run `bash packaging/build-deb.sh` and install the resulting `.deb` (plus its `.deb.sha256` checksum) from `dist/`. The version defaults to the workspace version in `Cargo.toml` and can be overridden with `VERSION=2026.12.7`. The packaging script bundles the locally built (patched) `/usr/local/bin/uxplay` and `gmediarender` by default when both are available; set `BUNDLE_RECEIVERS=0` to depend on the distribution packages instead.

After installing:

```bash
systemctl --user enable --now cast-hub   # desktop orchestrator
sudo cast-netmode miracast               # optional, required by Miracast (takes over the wireless card)
sudo cast-netmode wifi                   # switch back when you need Wi-Fi internet
```

> The deb package does not switch the wireless card automatically. Run `sudo cast-netmode miracast` when you need Miracast and `sudo cast-netmode wifi` when you need Wi-Fi internet.

### Building from source

```bash
make build      # produces bin/cast-hub, bin/cast-p2pd, bin/cast-netmode, bin/cast-gui
make test       # Rust unit tests
sudo make install
```

---

## Desktop control panel

Open "Cast Center" from the application menu, or run:

```bash
cast-gui
```

To change the interface language, open **Settings → Appearance** (**设置 → 外观** in Chinese) and choose **English** or **简体中文**. The change takes effect immediately, and Cast Center remembers your choice the next time it opens.

Features:

- status bar at the top: whether a cast is active and which protocol owns it;
- enable or pause AirPlay, DLNA, Miracast, and LeLink independently (the switches are persisted);
- wireless card: shows whether Wi-Fi internet or Miracast exclusivity is active, with one-click switching (asks for administrator authorisation);
- settings: device name, DLNA port, and the resolution / frame-rate overlay on cast windows (enabled by default);
- startup: whether to launch Cast Center after login, and whether to start silently minimised to the system tray;
- logs: live view of recent `cast-hub` logs;
- service: start the service from the panel when it is not running, or open the configuration directory;
- about: open the GitHub repository, check for updates, and upgrade straight from GitHub Releases.

### Software updates

About 3 seconds after launch, Cast Center queries GitHub for the latest release and shows a toast when a newer version exists. You can also check manually at **Settings → About → Software update**. The update flow:

1. download the `.deb` matching the current architecture from that release, together with its `.sha256` checksum;
2. verify the file size and SHA-256; on mismatch the download is deleted and an error is shown;
3. user-directory installs (`~/.local/bin`) are replaced in place, while system installs go through `pkexec` and `apt-get` and ask for administrator approval;
4. restart the `cast-hub` user service after installing, then press "Restart now" to apply the new version.

Set `CAST_DISABLE_UPDATE_CHECK=1` to turn the automatic check off.

Configuration file: `~/.config/cast/config.json` (mode `0600`). It can also be edited from the command line:

```bash
cast-hub set name "Living Room TV"
cast-hub set dlna-port 49494
cast-hub set overlay off
cast-hub set autostart on
cast-hub set silent-start on
cast-hub enable miracast
cast-hub disable airplay
```

Autostart is per user: enabling it writes `~/.config/autostart/cast-gui.desktop` and disabling it removes that file, so no sudo is required. With silent start enabled, `cast-gui` minimises itself to the system tray instead of showing its window; click the tray icon to bring it back. The player window still pops up automatically when a cast starts.

---

## Usage

### On the phone

| Device | Steps |
| --- | --- |
| iPhone | Control Center → Screen Mirroring → pick the device name |
| Video apps | Player page → TV button → pick the device name |
| Xiaomi / Android | Control Center → Cast → pick the device name (requires the wireless card) |

The default device name is `Ubuntu-投屏` and can be changed with `CAST_NAME` or the control panel. Only one cast is allowed at a time; other phones either fail to connect or see the device as "busy".

### Command line

```bash
cast-hub status              # current owner and per-receiver state
cast-hub status json         # machine-readable state
cast-hub logs 100            # last 100 log lines
cast-hub run                 # invoked by the systemd user service, normally not run by hand
cast-hub test-peer IP PORT   # testing aid: pretend a Miracast phone has connected
cast-gui                     # open the desktop control panel
```

### Service management

```bash
systemctl --user status cast-hub        # cast orchestrator (desktop user)
sudo systemctl status cast-p2pd         # Miracast Wi-Fi Direct (root)

sudo journalctl -u cast-p2pd -f         # Miracast P2P logs
journalctl --user -u cast-hub -f        # orchestrator logs
```

### Keyboard shortcuts

- `Esc`: leave fullscreen (become a window)
- `F11`: toggle fullscreen / window

Player windows support these keys; on some desktops `Alt+F` also toggles fullscreen.

---

## Testing

The Rust unit tests need no graphical environment:

```bash
make test
```

The end-to-end tests need no phone, but require a logged-in desktop with the services installed and running:

```bash
bash tests/run-tests.sh
```

They pop up a few fullscreen test patterns (coloured ball plus a tone) and take about 1–2 minutes, covering:

1. both services are running and AirPlay / DLNA are listening;
2. the advertised Miracast device name, WFD sink information and pairing configuration;
3. `tests/fake-wfd-source.py` simulates a Miracast phone to verify RTSP negotiation, automatic fullscreen, `Esc` / `F11`, audio, heartbeats and TEARDOWN;
4. exclusivity: while any of Miracast / DLNA / AirPlay is casting, the other receivers must be shut down or refuse, and must come back afterwards.

---

## Known limitations and pitfalls

- **Exclusive wireless card**: this is what makes Miracast work. While NetworkManager owns the card it tears down any P2P group it did not create, almost immediately.
- **ath12k cards**: when this machine acts as a Wi-Fi Direct client, scanning is aborted by the driver and it cannot find the phone's hotspot, so `cast-p2pd` insists on being the group owner (GO).
- **Xiaomi group-owner negotiation**: the first attempt uses `go_intent=15` (it insists on being the GO) and two 15s can never succeed. `cast-p2pd` briefly pauses listening so that attempt times out; about 8 seconds later Xiaomi retries with `8` and this machine becomes the GO.
- **`AUTONOMOUS_GO`**: off by default. When enabled, an idle `DIRECT-xx` hotspot is kept open for phones to join, but Xiaomi does not join it and insists on negotiating instead.
- The UxPlay / gmediarender packages in the distribution repositories are feature-incomplete, so this project builds pinned commits from source and patches them.
- Miracast playback windows rely on X11 (`xvimagesink` + `wmctrl`). If fullscreen does not work in a Wayland session, choose "Ubuntu on Xorg" on the login screen.
- **ADB / scrcpy casting is not enabled**: this project contains no USB device detection and no `scrcpy` integration.

### Switching the wireless card: Wi-Fi internet / Miracast

The wireless card can only serve one primary purpose at a time. Use `cast-netmode` to switch at any time:

```bash
cast-netmode status          # show the current mode
sudo cast-netmode wifi       # hand it back to NetworkManager: Wi-Fi appears in GNOME Settings, Miracast pauses
sudo cast-netmode miracast   # hand it to cast-p2pd exclusively: phones can cast via Miracast, no Wi-Fi in Settings
```

You can also open the control panel and click the corresponding button under "Wireless card". Switching requires administrator authorisation, takes a few seconds, and interrupts any Miracast cast in progress; AirPlay / DLNA are unaffected.

> If Wi-Fi still does not appear in GNOME Settings after `cast-netmode wifi`, log out and back in, or check that `nmcli device status` no longer lists the wireless card as `unmanaged`.

---

## Tuning environment variables

| Variable | Purpose |
| --- | --- |
| `CAST_NAME` | Default device name on first run |
| `CAST_CONFIG` | Configuration file path (default `~/.config/cast/config.json`) |
| `CAST_DLNA_PORT` | DLNA port on first run, default `49494` |
| `CAST_WFD_RTP_PORT` | UDP port for Miracast RTP, default `1028` |
| `CAST_HUB_SOCK` | Testing: override the `cast-hub` control socket path |
| `CAST_P2PD_SOCK` | Testing: override the `cast-p2pd` control socket path |
| `CAST_WIFI_IF` | Wireless card to use for Miracast; auto-detected when empty |
| `CAST_P2P_DEBUG=1` | Print verbose wpa_supplicant debug logs |
| `CAST_GO_FREQ` | Band used by the persistent group owner: `5` = 5180 MHz, `2.4` = 2437 MHz, or an explicit MHz value; auto when empty. Only effective with `AUTONOMOUS_GO=1` |
| `CAST_AUTONOMOUS_GO=1` | Keep the Wi-Fi Direct group owner alive while idle (off by default) |
| `CAST_USER` | The user allowed to connect to the `cast-p2pd` hub socket |

---

## Credits

This project would not exist without [UxPlay](https://github.com/FDH2/UxPlay) (AirPlay) and
[gmediarender](https://github.com/hbiyik/gmediarender) (DLNA), which are built from pinned
commits and patched under `patches/`.

## License

MIT
