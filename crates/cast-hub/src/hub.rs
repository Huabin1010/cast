use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use cast_core::autostart;
use cast_core::config::{
    AIRPLAY, Config, DLNA, LELINK, LelinkQuality, MIRACAST, TAGS, WindowMode, is_tag,
};
use cast_core::ipc::{ReceiverStatus, Status, hub_socket_path};
use cast_core::logbus::LogBus;

use crate::lelink::Lelink;
use crate::miracast::Miracast;
use crate::process::{Daemon, Event, EventKind};

const SET_USAGE: &str = "ERR usage: set name <name> | set dlna-port <port> | set window-default fullscreen|window | set window <tag> follow|fullscreen|window | set overlay on|off | set lelink-quality 720p|1080p|1440p | set autostart on|off | set silent-start on|off";

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

pub struct Hub {
    log: Arc<LogBus>,
    cfg: Config,
    cfg_path: PathBuf,
    owner: String,
    pending_overlay_airplay: bool,
    pending_overlay_dlna: bool,
    airplay: Daemon,
    dlna: Daemon,
    miracast: Miracast,
    lelink: Lelink,
    sock: PathBuf,
}

enum Command {
    Line {
        line: String,
        reply: mpsc::Sender<String>,
    },
}

impl Hub {
    pub fn new(
        log: Arc<LogBus>,
        cfg: Config,
        event_tx: mpsc::Sender<Event>,
    ) -> Result<Self, String> {
        Self::with_config_path(log, cfg, cast_core::config::path(), event_tx)
    }

    pub fn with_config_path(
        log: Arc<LogBus>,
        cfg: Config,
        cfg_path: PathBuf,
        tx: mpsc::Sender<Event>,
    ) -> Result<Self, String> {
        let airplay = Daemon::new(AIRPLAY, uxplay_cmd(&cfg), tx.clone(), log.clone());
        let dlna = Daemon::new(DLNA, gmrender_cmd(&cfg), tx.clone(), log.clone());
        let miracast = Miracast::new(
            log.clone(),
            &cfg.name,
            cfg.enabled(MIRACAST),
            cfg.fullscreen_for(MIRACAST),
            cfg.debug_overlay,
            tx,
        );
        let lelink = Lelink::new(
            log.clone(),
            &cfg.name,
            cfg.enabled(LELINK),
            cfg.fullscreen_for(LELINK),
            cfg.debug_overlay,
            cfg.lelink_quality,
        );
        let mut hub = Self {
            log,
            cfg,
            cfg_path,
            owner: String::new(),
            pending_overlay_airplay: false,
            pending_overlay_dlna: false,
            airplay,
            dlna,
            miracast,
            lelink,
            sock: hub_socket_path(),
        };
        hub.airplay.enabled = hub.cfg.enabled(AIRPLAY);
        hub.airplay.suspended = !hub.airplay.enabled;
        hub.dlna.enabled = hub.cfg.enabled(DLNA);
        hub.dlna.suspended = !hub.dlna.enabled;
        hub.sync_debug_env();
        Ok(hub)
    }

    #[allow(dead_code)]
    pub fn socket_path(&self) -> &Path {
        &self.sock
    }

    pub fn run(mut self, event_rx: mpsc::Receiver<Event>) -> anyhow::Result<()> {
        self.log.log(
            "hub",
            &format!("设备名 {};同一时间只允许一个投屏", self.cfg.name),
        );
        self.miracast.start();
        if let Err(err) = autostart::sync(self.cfg.autostart) {
            self.log.log("hub", &format!("同步开机启动项失败: {err}"));
        }
        let listener = self.listen()?;
        let (cmd_tx, cmd_rx) = mpsc::channel::<Command>();

        let listener_for_thread = listener.try_clone()?;
        let cmd_for_thread = cmd_tx.clone();
        std::thread::Builder::new()
            .name("hub-accept".into())
            .spawn(move || serve_control(listener_for_thread, cmd_for_thread))
            .ok();

        unsafe {
            libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        }

        let mut next_tick = Instant::now();
        loop {
            while let Ok(ev) = event_rx.try_recv() {
                self.handle_event(ev);
            }
            while let Ok(Command::Line { line, reply }) = cmd_rx.try_recv() {
                let text = self.dispatch(&line);
                let _ = reply.send(text);
            }
            if SHUTDOWN.swap(false, Ordering::SeqCst) {
                break;
            }
            let now = Instant::now();
            self.sync_lelink_owner();
            if now >= next_tick {
                self.airplay.supervise(now);
                self.dlna.supervise(now);
                self.lelink.supervise(now);
                next_tick = now + Duration::from_secs(1);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        self.shutdown();
        self.log.log("hub", "exit");
        drop(listener);
        let _ = std::fs::remove_file(&self.sock);
        Ok(())
    }

    fn listen(&self) -> anyhow::Result<UnixListener> {
        if UnixStream::connect(&self.sock).is_ok() {
            anyhow::bail!(
                "已有 cast-hub 在运行(控制 socket {} 可连接)",
                self.sock.display()
            );
        }
        let _ = std::fs::remove_file(&self.sock);
        if let Some(dir) = self.sock.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let listener = UnixListener::bind(&self.sock)
            .map_err(|err| anyhow::anyhow!("监听 {}: {err}", self.sock.display()))?;
        std::fs::set_permissions(&self.sock, std::fs::Permissions::from_mode(0o600))?;
        Ok(listener)
    }

    pub fn handle_event(&mut self, mut ev: Event) {
        if ev.tag == MIRACAST {
            self.handle_event_locked(ev);
            return;
        }
        let daemon = match ev.tag.as_str() {
            AIRPLAY => &self.airplay,
            DLNA => &self.dlna,
            _ => return,
        };
        if ev.kind == EventKind::Exit {
            if ev.generation != daemon.child.generation() {
                return;
            }
            ev.kind = EventKind::Idle;
        }
        self.handle_event_locked(ev);
    }

    fn handle_event_locked(&mut self, ev: Event) {
        if ev.kind == EventKind::Active {
            if self.owner.is_empty() {
                self.owner = ev.tag.clone();
                self.log
                    .log("hub", &format!("{} 开始投屏，暂停其他接收端", ev.tag));
                self.suspend_others(&ev.tag);
                return;
            }
            if self.owner != ev.tag {
                self.log.log(
                    "hub",
                    &format!("{} 想投屏，但 {} 正在投屏，拒绝", ev.tag, self.owner),
                );
                self.kick(&ev.tag);
            }
            return;
        }
        if ev.kind == EventKind::Idle && self.owner == ev.tag {
            let tag = ev.tag.clone();
            self.owner.clear();
            self.log
                .log("hub", &format!("{tag} 投屏结束，恢复其他接收端"));
            self.resume_others(&tag);
            self.apply_pending_overlay(&tag);
        }
    }

    fn sync_lelink_owner(&mut self) {
        let active = self.lelink.active();
        if active && self.owner.is_empty() || !active && self.owner == LELINK {
            self.handle_event_locked(Event {
                tag: LELINK.into(),
                kind: if active {
                    EventKind::Active
                } else {
                    EventKind::Idle
                },
                generation: 0,
            });
        }
    }

    fn suspend_others(&mut self, tag: &str) {
        if tag != AIRPLAY {
            self.airplay.suspend();
        }
        if tag != DLNA {
            self.dlna.suspend();
        }
        if tag != MIRACAST {
            self.miracast.suspend();
        }
        if tag != LELINK {
            self.lelink.set_suspended(true);
        }
    }

    fn resume_others(&mut self, tag: &str) {
        if tag != AIRPLAY {
            self.airplay.suspend_resume();
        }
        if tag != DLNA {
            self.dlna.suspend_resume();
        }
        if tag != MIRACAST {
            self.miracast.suspend_resume();
        }
        if tag != LELINK {
            self.lelink.set_suspended(false);
        }
    }

    fn kick(&mut self, tag: &str) {
        match tag {
            AIRPLAY => self.airplay.kick(),
            DLNA => self.dlna.kick(),
            MIRACAST => self.miracast.kick(),
            _ => {}
        }
    }

    pub fn dispatch(&mut self, line: &str) -> String {
        let line = line.trim();
        let parts: Vec<&str> = line.split_whitespace().collect();
        let Some(first) = parts.first() else {
            return "ERR unknown command".into();
        };
        match *first {
            "status" => {
                if parts.get(1) == Some(&"json") {
                    match serde_json::to_string(&self.snapshot()) {
                        Ok(data) => data,
                        Err(err) => format!("ERR {err}"),
                    }
                } else {
                    self.status_text()
                }
            }
            "logs" => {
                let n = parts
                    .get(1)
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(200);
                self.log.lines(n).join("\n")
            }
            "config" => match serde_json::to_string(&self.cfg) {
                Ok(data) => data,
                Err(err) => format!("ERR {err}"),
            },
            "test-peer" => {
                if parts.len() != 3 {
                    return "ERR usage: test-peer IP PORT".into();
                }
                let Ok(port) = parts[2].parse::<u16>() else {
                    return "ERR invalid port".into();
                };
                if self.miracast.on_peer(parts[1], port, "测试源") {
                    "OK".into()
                } else {
                    "BUSY".into()
                }
            }
            "enable" | "disable" => {
                if parts.len() != 2 || !is_tag(parts[1]) {
                    return "ERR usage: enable|disable airplay|dlna|miracast|lelink".into();
                }
                match self.set_enabled(parts[1], *first == "enable") {
                    Ok(()) => "OK".into(),
                    Err(err) => format!("ERR {err}"),
                }
            }
            "set" => {
                if parts.len() < 3 {
                    return SET_USAGE.into();
                }
                match parts[1] {
                    "window-default" => {
                        let on = match parts[2] {
                            "fullscreen" => true,
                            "window" => false,
                            _ => return "ERR usage: set window-default fullscreen|window".into(),
                        };
                        match self.set_default_fullscreen(on) {
                            Ok(()) => "OK".into(),
                            Err(err) => format!("ERR {err}"),
                        }
                    }
                    "window" => {
                        if parts.len() != 4 || !is_tag(parts[2]) {
                            return "ERR usage: set window <tag> follow|fullscreen|window".into();
                        }
                        let Some(mode) = WindowMode::parse(parts[3]) else {
                            return "ERR usage: set window <tag> follow|fullscreen|window".into();
                        };
                        match self.set_window_mode(parts[2], mode) {
                            Ok(()) => "OK".into(),
                            Err(err) => format!("ERR {err}"),
                        }
                    }
                    "name" => {
                        let name = line
                            .strip_prefix("set name")
                            .unwrap_or_default()
                            .trim()
                            .to_string();
                        if name.is_empty() {
                            return "ERR 设备名不能为空".into();
                        }
                        match self.set_name(&name) {
                            Ok(()) => "OK".into(),
                            Err(err) => format!("ERR {err}"),
                        }
                    }
                    "dlna-port" => {
                        let Ok(port) = parts[2].parse::<u16>() else {
                            return "ERR 端口无效".into();
                        };
                        match self.set_dlna_port(port) {
                            Ok(()) => "OK".into(),
                            Err(err) => format!("ERR {err}"),
                        }
                    }
                    "overlay" => {
                        if parts.len() != 3 {
                            return "ERR usage: set overlay on|off".into();
                        }
                        let on = match parts[2] {
                            "on" => true,
                            "off" => false,
                            _ => return "ERR usage: set overlay on|off".into(),
                        };
                        match self.set_debug_overlay(on) {
                            Ok(()) => "OK".into(),
                            Err(err) => format!("ERR {err}"),
                        }
                    }
                    "lelink-quality" => {
                        let [_, _, quality] = parts.as_slice() else {
                            return "ERR usage: set lelink-quality 720p|1080p|1440p".into();
                        };
                        let Some(quality) = LelinkQuality::parse(quality) else {
                            return "ERR usage: set lelink-quality 720p|1080p|1440p".into();
                        };
                        match self.set_lelink_quality(quality) {
                            Ok(()) => "OK".into(),
                            Err(err) => format!("ERR {err}"),
                        }
                    }
                    "autostart" | "silent-start" => {
                        if parts.len() != 3 {
                            return format!("ERR usage: set {} on|off", parts[1]);
                        }
                        let on = match parts[2] {
                            "on" => true,
                            "off" => false,
                            _ => return format!("ERR usage: set {} on|off", parts[1]),
                        };
                        let result = if parts[1] == "autostart" {
                            self.set_autostart(on)
                        } else {
                            self.set_silent_start(on)
                        };
                        match result {
                            Ok(()) => "OK".into(),
                            Err(err) => format!("ERR {err}"),
                        }
                    }
                    _ => "ERR unknown set command".into(),
                }
            }
            "version" => format!("cast-hub {VERSION}"),
            "restart" | "reload" => "OK".into(),
            _ => "ERR unknown command".into(),
        }
    }

    pub fn snapshot(&self) -> Status {
        let mut receivers = BTreeMap::new();
        for tag in TAGS {
            let (state, enabled) = match tag {
                AIRPLAY => (self.airplay.status(), self.airplay.enabled),
                DLNA => (self.dlna.status(), self.dlna.enabled),
                MIRACAST => self.miracast.status(),
                LELINK => self.lelink.status(),
                _ => unreachable!(),
            };
            receivers.insert(
                tag.to_string(),
                ReceiverStatus {
                    enabled,
                    state,
                    owner: self.owner == tag,
                },
            );
        }
        Status {
            owner: self.owner.clone(),
            receivers,
            config: self.cfg.clone(),
            p2p_connected: self.miracast.p2p_connected(),
        }
    }

    pub fn status_text(&self) -> String {
        let owner = if self.owner.is_empty() {
            "-"
        } else {
            &self.owner
        };
        format!(
            "owner: {owner}\nairplay: {}\ndlna: {}\nmiracast: {}\nlelink: {}",
            self.airplay.status(),
            self.dlna.status(),
            self.miracast.status_with_transport(),
            self.lelink.status().0,
        )
    }

    pub fn set_enabled(&mut self, tag: &str, on: bool) -> Result<(), String> {
        self.cfg.set_enabled(tag, on);
        let cfg = self.cfg.clone();
        let was_owner = self.owner == tag && !on;
        if was_owner {
            self.owner.clear();
        }
        cfg.save_to(&self.cfg_path).map_err(|err| err.to_string())?;
        match tag {
            AIRPLAY => self.airplay.set_enabled(on),
            DLNA => self.dlna.set_enabled(on),
            MIRACAST => self.miracast.set_enabled(on),
            LELINK => self.lelink.set_enabled(on),
            _ => return Err(format!("未知接收端 {tag}")),
        }
        self.log.log(
            "hub",
            &format!("{} {tag}", if on { "启用" } else { "禁用" }),
        );
        if was_owner {
            self.log.log(
                "hub",
                &format!("{tag} 被禁用，结束当前投屏并恢复其他接收端"),
            );
            self.resume_others(tag);
        }
        Ok(())
    }

    pub fn set_name(&mut self, name: &str) -> Result<(), String> {
        let old = self.cfg.name.clone();
        self.cfg.name = name.to_string();
        self.cfg.validate().map_err(|err| err.to_string())?;
        self.cfg
            .clone()
            .save_to(&self.cfg_path)
            .map_err(|err| err.to_string())?;
        self.log.log(
            "hub",
            &format!("设备名 {old} -> {name},重启 AirPlay / DLNA 接收端"),
        );
        self.airplay.set_command(uxplay_cmd(&self.cfg));
        self.dlna.set_command(gmrender_cmd(&self.cfg));
        self.miracast.set_name(name);
        self.lelink.set_name(name);
        Ok(())
    }

    pub fn set_dlna_port(&mut self, port: u16) -> Result<(), String> {
        if port == 0 {
            return Err(format!("端口无效: {port}"));
        }
        let old = self.cfg.dlna_port;
        self.cfg.dlna_port = port;
        self.cfg
            .clone()
            .save_to(&self.cfg_path)
            .map_err(|err| err.to_string())?;
        self.log.log(
            "hub",
            &format!("DLNA 端口 {old} -> {port},重启 DLNA 接收端(如启用了 ufw 需要放行新端口)"),
        );
        self.dlna.set_command(gmrender_cmd(&self.cfg));
        Ok(())
    }

    pub fn set_default_fullscreen(&mut self, on: bool) -> Result<(), String> {
        if self.cfg.default_fullscreen == on {
            return Ok(());
        }
        let before: Vec<(&str, bool)> = TAGS
            .iter()
            .map(|tag| (*tag, self.cfg.fullscreen_for(tag)))
            .collect();
        self.cfg.default_fullscreen = on;
        self.cfg
            .clone()
            .save_to(&self.cfg_path)
            .map_err(|err| err.to_string())?;
        for (tag, old) in before {
            if old != self.cfg.fullscreen_for(tag) {
                self.apply_window_mode(tag);
            }
        }
        self.log.log(
            "hub",
            &format!(
                "默认投屏窗口模式: {},跟随全局的接收端已应用",
                if on { "全屏" } else { "窗口" }
            ),
        );
        Ok(())
    }

    pub fn set_window_mode(&mut self, tag: &str, mode: WindowMode) -> Result<(), String> {
        if !is_tag(tag) {
            return Err(format!("未知接收端 {tag}"));
        }
        let old = self.cfg.fullscreen_for(tag);
        self.cfg.set_window_mode(tag, mode);
        self.cfg
            .clone()
            .save_to(&self.cfg_path)
            .map_err(|err| err.to_string())?;
        if old != self.cfg.fullscreen_for(tag) {
            self.apply_window_mode(tag);
        }
        self.log.log(
            "hub",
            &format!("{} 投屏窗口模式: {}", tag, window_mode_label(mode)),
        );
        Ok(())
    }

    fn set_lelink_quality(&mut self, quality: LelinkQuality) -> Result<(), String> {
        if self.cfg.lelink_quality != quality {
            let mut config = self.cfg.clone();
            config.lelink_quality = quality;
            config
                .save_to(&self.cfg_path)
                .map_err(|err| err.to_string())?;
            self.cfg = config;
            self.lelink.set_quality(quality);
        }
        Ok(())
    }

    pub fn set_debug_overlay(&mut self, on: bool) -> Result<(), String> {
        if self.cfg.debug_overlay == on {
            return Ok(());
        }
        self.cfg.debug_overlay = on;
        self.cfg
            .clone()
            .save_to(&self.cfg_path)
            .map_err(|err| err.to_string())?;
        self.sync_debug_env();
        self.miracast.set_debug_overlay(on);
        self.lelink.set_debug_overlay(on);
        for tag in [AIRPLAY, DLNA] {
            if self.owner == tag {
                self.mark_overlay_pending(tag);
            } else {
                self.apply_overlay_restart(tag);
            }
        }
        self.log.log(
            "hub",
            &format!(
                "画面调试信息: {}(AirPlay / DLNA 正在投屏时在本次结束后生效)",
                if on { "开启" } else { "关闭" }
            ),
        );
        Ok(())
    }

    pub fn set_autostart(&mut self, on: bool) -> Result<(), String> {
        if self.cfg.autostart == on {
            return Ok(());
        }
        autostart::sync(on).map_err(|err| format!("写入开机启动项失败: {err}"))?;
        self.cfg.autostart = on;
        if let Err(err) = self.cfg.clone().save_to(&self.cfg_path) {
            self.cfg.autostart = !on;
            let _ = autostart::sync(!on);
            return Err(err.to_string());
        }
        self.log.log(
            "hub",
            &format!("开机自动启动: {}", if on { "开启" } else { "关闭" }),
        );
        Ok(())
    }

    pub fn set_silent_start(&mut self, on: bool) -> Result<(), String> {
        if self.cfg.silent_start == on {
            return Ok(());
        }
        let previous = self.cfg.silent_start;
        self.cfg.silent_start = on;
        if let Err(err) = self.cfg.clone().save_to(&self.cfg_path) {
            self.cfg.silent_start = previous;
            return Err(err.to_string());
        }
        self.log.log(
            "hub",
            &format!("静默启动: {}", if on { "开启" } else { "关闭" }),
        );
        Ok(())
    }

    fn sync_debug_env(&self) {
        let value = if self.cfg.debug_overlay { "1" } else { "0" };
        self.airplay.child.set_env("CAST_OSD", value);
        self.dlna.child.set_env("CAST_OSD", value);
    }

    fn mark_overlay_pending(&mut self, tag: &str) {
        match tag {
            AIRPLAY => self.pending_overlay_airplay = true,
            DLNA => self.pending_overlay_dlna = true,
            _ => {}
        }
    }

    fn apply_pending_overlay(&mut self, tag: &str) {
        let pending = match tag {
            AIRPLAY => std::mem::take(&mut self.pending_overlay_airplay),
            DLNA => std::mem::take(&mut self.pending_overlay_dlna),
            _ => false,
        };
        if pending {
            self.apply_overlay_restart(tag);
            self.log
                .log("hub", "本次投屏已结束，画面调试信息设置已应用");
        }
    }

    fn apply_overlay_restart(&mut self, tag: &str) {
        match tag {
            AIRPLAY => self.airplay.set_command(uxplay_cmd(&self.cfg)),
            DLNA => self.dlna.set_command(gmrender_cmd(&self.cfg)),
            _ => {}
        }
    }

    fn apply_window_mode(&mut self, tag: &str) {
        match tag {
            AIRPLAY => self.airplay.set_command(uxplay_cmd(&self.cfg)),
            DLNA => self.dlna.set_command(gmrender_cmd(&self.cfg)),
            MIRACAST => self
                .miracast
                .set_fullscreen(self.cfg.fullscreen_for(MIRACAST)),
            LELINK => self.lelink.set_fullscreen(self.cfg.fullscreen_for(LELINK)),
            _ => {}
        }
    }

    fn shutdown(&mut self) {
        self.airplay.set_enabled(false);
        self.dlna.set_enabled(false);
        self.miracast.shutdown();
        self.lelink.shutdown();
    }
}

pub fn uxplay_cmd(cfg: &Config) -> Vec<String> {
    let mut cmd = vec![
        "/usr/bin/stdbuf".into(),
        "-oL".into(),
        "/usr/local/bin/uxplay".into(),
        "-n".into(),
        cfg.name.clone(),
        "-nh".into(),
    ];
    if cfg.fullscreen_for(AIRPLAY) {
        cmd.push("-fs".into());
    }
    cmd.extend(
        [
            "-hls",
            "-avdec",
            "-vs",
            "ximagesink",
            "-fps",
            "60",
            "-taper",
            // UxPlay's legacy mirror port (7100) is used by LeLink.
            "-p",
            "tcp",
            "7002,7000,7001",
            "-p",
            "udp",
            "7011,6001,6000",
        ]
        .iter()
        .map(|arg| (*arg).to_string()),
    );
    cmd
}

pub fn gmrender_cmd(cfg: &Config) -> Vec<String> {
    let mut cmd = vec![
        "/usr/local/bin/gmediarender".into(),
        "-f".into(),
        cfg.name.clone(),
        "-p".into(),
        cfg.dlna_port.to_string(),
        "--gstout-videosink".into(),
        "xvimagesink".into(),
    ];
    if cfg.fullscreen_for(DLNA) {
        cmd.push("--gstout-fullscreen".into());
    }
    cmd.extend(["--logfile", "stdout"].iter().map(|arg| (*arg).to_string()));
    cmd
}

fn window_mode_label(mode: WindowMode) -> &'static str {
    match mode {
        WindowMode::Follow => "跟随全局",
        WindowMode::Fullscreen => "全屏",
        WindowMode::Window => "窗口",
    }
}

fn serve_control(listener: UnixListener, cmd_tx: mpsc::Sender<Command>) {
    for conn in listener.incoming() {
        let Ok(conn) = conn else {
            return;
        };
        let cmd_tx = cmd_tx.clone();
        std::thread::spawn(move || handle_control(conn, cmd_tx));
    }
}

fn handle_control(mut conn: UnixStream, cmd_tx: mpsc::Sender<Command>) {
    let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = conn.set_write_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(match conn.try_clone() {
        Ok(conn) => conn,
        Err(_) => return,
    });
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() && line.is_empty() {
        return;
    }
    let (reply_tx, reply_rx) = mpsc::channel();
    if cmd_tx
        .send(Command::Line {
            line: line.trim().to_string(),
            reply: reply_tx,
        })
        .is_err()
    {
        return;
    }
    let reply = reply_rx
        .recv_timeout(Duration::from_secs(10))
        .unwrap_or_else(|_| "ERR timeout".into());
    let reply = if reply.is_empty() { "\n" } else { &reply };
    let _ = conn.write_all(format!("{reply}\n").as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_config() -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("cast-hub-test-{}-{n}.json", std::process::id()))
    }

    fn test_hub() -> Hub {
        let log = Arc::new(LogBus::new(200, None));
        let cfg = Config {
            name: "测试设备".into(),
            ..Default::default()
        };
        let (tx, _rx) = mpsc::channel();
        Hub::with_config_path(log, cfg, temp_config(), tx).unwrap()
    }

    fn ev(tag: &str, kind: EventKind, generation: u64) -> Event {
        Event {
            tag: tag.into(),
            kind,
            generation,
        }
    }

    #[test]
    fn owner_arbitration_suspends_and_resumes_other_receivers() {
        let mut h = test_hub();
        h.handle_event(ev(AIRPLAY, EventKind::Active, 0));
        assert_eq!(h.owner, AIRPLAY);
        assert_eq!(h.dlna.status(), "suspended");
        assert_eq!(h.airplay.status(), "starting");
        assert_eq!(h.miracast.status().0, "suspended");

        h.handle_event(ev(DLNA, EventKind::Active, 0));
        assert_eq!(h.owner, AIRPLAY);

        h.handle_event(ev(AIRPLAY, EventKind::Idle, 0));
        assert_eq!(h.owner, "");
        assert_eq!(h.dlna.status(), "starting");
        assert_eq!(h.miracast.status().0, "waiting");
    }

    #[test]
    fn stale_exit_generation_does_not_release_owner() {
        let mut h = test_hub();
        h.handle_event(ev(AIRPLAY, EventKind::Active, 0));
        h.handle_event(ev(AIRPLAY, EventKind::Exit, 99));
        assert_eq!(h.owner, AIRPLAY);
        let generation = h.airplay.child.generation();
        h.handle_event(ev(AIRPLAY, EventKind::Exit, generation));
        assert_eq!(h.owner, "");
    }

    #[test]
    fn disabling_owner_releases_and_resumes_others() {
        let mut h = test_hub();
        h.handle_event(ev(AIRPLAY, EventKind::Active, 0));
        assert_eq!(h.dlna.status(), "suspended");
        h.set_enabled(AIRPLAY, false).unwrap();
        assert_eq!(h.owner, "");
        assert_eq!(h.airplay.status(), "disabled");
        assert_eq!(h.dlna.status(), "starting");
        assert_eq!(h.miracast.status().0, "waiting");
        let saved = Config::load_from(&h.cfg_path).unwrap();
        assert!(!saved.enabled(AIRPLAY));
        let _ = std::fs::remove_file(&h.cfg_path);
    }

    #[test]
    fn dispatch_handles_status_config_logs_and_set_commands() {
        let mut h = test_hub();
        h.log.log("hub", "hello");
        let text = h.dispatch("status");
        assert!(text.contains("owner: -"));
        assert!(text.contains("airplay: starting"));

        let json = h.dispatch("status json");
        let st: Status = serde_json::from_str(&json).unwrap();
        assert_eq!(st.config.name, "测试设备");
        assert_eq!(st.receivers.len(), TAGS.len());
        assert!(!st.receivers[LELINK].enabled);

        assert!(h.dispatch("config").contains("测试设备"));
        assert_eq!(h.dispatch("logs 10"), "[hub] hello");
        assert_eq!(h.dispatch("set name  客厅  "), "OK");
        assert_eq!(h.cfg.name, "客厅");
        assert_eq!(h.dispatch("set name   "), SET_USAGE);
        assert_eq!(h.dispatch("set dlna-port 50000"), "OK");
        assert_eq!(h.cfg.dlna_port, 50000);
        assert_eq!(h.dispatch("set dlna-port 0"), "ERR 端口无效: 0");
        assert!(h.dispatch("version").starts_with("cast-hub "));
        assert_eq!(h.dispatch("reload"), "OK");
        assert_eq!(h.dispatch("nope"), "ERR unknown command");
        assert_eq!(h.dispatch(""), "ERR unknown command");
        assert_eq!(
            h.dispatch("enable nope"),
            "ERR usage: enable|disable airplay|dlna|miracast|lelink"
        );
        let _ = std::fs::remove_file(&h.cfg_path);
    }

    #[test]
    fn dispatch_toggle_and_usage_errors() {
        let mut h = test_hub();
        assert_eq!(h.dispatch("disable dlna"), "OK");
        assert!(!h.cfg.enabled(DLNA));
        assert_eq!(h.dispatch("enable dlna"), "OK");
        assert!(h.cfg.enabled(DLNA));
        assert_eq!(
            h.dispatch("test-peer 1.2.3.4"),
            "ERR usage: test-peer IP PORT"
        );
        let _ = std::fs::remove_file(&h.cfg_path);
    }

    #[test]
    fn dispatch_silent_start_and_autostart_usage() {
        let mut h = test_hub();
        assert_eq!(h.dispatch("set silent-start on"), "OK");
        assert!(h.cfg.silent_start);
        let saved = Config::load_from(&h.cfg_path).unwrap();
        assert!(saved.silent_start);
        assert_eq!(h.dispatch("set silent-start off"), "OK");
        assert!(!h.cfg.silent_start);
        assert_eq!(
            h.dispatch("set silent-start bogus"),
            "ERR usage: set silent-start on|off"
        );
        assert_eq!(
            h.dispatch("set autostart bogus"),
            "ERR usage: set autostart on|off"
        );
        let _ = std::fs::remove_file(&h.cfg_path);
    }

    #[test]
    fn command_builders_match_receiver_invocations() {
        let cfg = Config {
            name: "客厅".into(),
            dlna_port: 49500,
            ..Default::default()
        };
        let ux = uxplay_cmd(&cfg);
        assert_eq!(ux[0], "/usr/bin/stdbuf");
        assert!(ux.windows(2).any(|w| w == ["-n", "客厅"]));
        assert!(ux.iter().any(|arg| arg == "-avdec"));
        assert!(ux.windows(2).any(|w| w == ["-vs", "ximagesink"]));
        assert!(ux.windows(3).any(|w| w == ["-p", "tcp", "7002,7000,7001"]));
        assert!(ux.windows(3).any(|w| w == ["-p", "udp", "7011,6001,6000"]));
        assert!(!ux.iter().any(|arg| arg == "-fs"));
        let gm = gmrender_cmd(&cfg);
        assert_eq!(gm[0], "/usr/local/bin/gmediarender");
        assert!(gm.windows(2).any(|w| w == ["-p", "49500"]));
        assert!(
            gm.windows(2)
                .any(|w| w == ["--gstout-videosink", "xvimagesink"])
        );
        assert!(!gm.iter().any(|arg| arg == "--gstout-fullscreen"));

        let full = Config {
            default_fullscreen: true,
            ..cfg.clone()
        };
        assert!(uxplay_cmd(&full).iter().any(|arg| arg == "-fs"));
        assert!(
            gmrender_cmd(&full)
                .iter()
                .any(|arg| arg == "--gstout-fullscreen")
        );

        let mut only_dlna_off = full.clone();
        only_dlna_off.set_window_mode(DLNA, WindowMode::Window);
        assert!(uxplay_cmd(&only_dlna_off).iter().any(|arg| arg == "-fs"));
        assert!(
            !gmrender_cmd(&only_dlna_off)
                .iter()
                .any(|arg| arg == "--gstout-fullscreen")
        );

        let mut only_airplay_on = cfg.clone();
        only_airplay_on.set_window_mode(AIRPLAY, WindowMode::Fullscreen);
        assert!(uxplay_cmd(&only_airplay_on).iter().any(|arg| arg == "-fs"));
        assert!(
            !gmrender_cmd(&only_airplay_on)
                .iter()
                .any(|arg| arg == "--gstout-fullscreen")
        );
    }

    #[test]
    fn dispatch_overlay_command_updates_saves_and_defers_while_casting() {
        let mut h = test_hub();
        assert!(h.cfg.debug_overlay);
        assert_eq!(h.dispatch("set overlay off"), "OK");
        assert!(!h.cfg.debug_overlay);
        let saved = Config::load_from(&h.cfg_path).unwrap();
        assert!(!saved.debug_overlay);

        assert_eq!(
            h.dispatch("set overlay bogus"),
            "ERR usage: set overlay on|off"
        );
        assert_eq!(h.dispatch("set overlay"), SET_USAGE);

        assert_eq!(h.dispatch("set overlay on"), "OK");
        h.handle_event(ev(AIRPLAY, EventKind::Active, 0));
        assert_eq!(h.dispatch("set overlay off"), "OK");
        assert!(h.pending_overlay_airplay);
        assert!(!h.pending_overlay_dlna);
        h.handle_event(ev(AIRPLAY, EventKind::Idle, 0));
        assert!(!h.pending_overlay_airplay);
        let _ = std::fs::remove_file(&h.cfg_path);
    }

    #[test]
    fn dispatch_lelink_quality_updates_status_and_saved_config() {
        let mut h = test_hub();
        assert_eq!(h.snapshot().config.lelink_quality, LelinkQuality::P1080);
        for quality in LelinkQuality::ALL {
            assert_eq!(
                h.dispatch(&format!("set lelink-quality {}", quality.as_str())),
                "OK"
            );
            assert_eq!(h.snapshot().config.lelink_quality, quality);
            assert_eq!(
                Config::load_from(&h.cfg_path).unwrap().lelink_quality,
                quality
            );
        }
        for command in ["set lelink-quality native", "set lelink-quality 720p extra"] {
            assert!(h.dispatch(command).starts_with("ERR "));
            assert_eq!(h.snapshot().config.lelink_quality, LelinkQuality::P1440);
        }
        let _ = std::fs::remove_file(&h.cfg_path);
    }

    #[test]
    fn dispatch_window_mode_commands_update_and_save_config() {
        let mut h = test_hub();
        assert!(!h.cfg.default_fullscreen);
        assert_eq!(h.dispatch("set window-default fullscreen"), "OK");
        assert!(h.cfg.default_fullscreen);
        assert_eq!(h.cfg.window_mode(DLNA), WindowMode::Follow);
        assert!(h.cfg.fullscreen_for(DLNA));
        let saved = Config::load_from(&h.cfg_path).unwrap();
        assert!(saved.default_fullscreen);

        assert_eq!(h.dispatch("set window dlna window"), "OK");
        assert_eq!(h.cfg.window_mode(DLNA), WindowMode::Window);
        assert!(!h.cfg.fullscreen_for(DLNA));
        assert_eq!(h.dispatch("set window miracast follow"), "OK");
        assert_eq!(h.cfg.window_mode(MIRACAST), WindowMode::Follow);

        assert_eq!(
            h.dispatch("set window-default bogus"),
            "ERR usage: set window-default fullscreen|window"
        );
        assert_eq!(
            h.dispatch("set window nope fullscreen"),
            "ERR usage: set window <tag> follow|fullscreen|window"
        );
        assert_eq!(
            h.dispatch("set window dlna bogus"),
            "ERR usage: set window <tag> follow|fullscreen|window"
        );
        assert_eq!(
            h.dispatch("set window dlna"),
            "ERR usage: set window <tag> follow|fullscreen|window"
        );
        let _ = std::fs::remove_file(&h.cfg_path);
    }
}
