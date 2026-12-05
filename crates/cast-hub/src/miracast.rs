use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::Duration;

use cast_core::ipc::p2pd_hub_socket_path;
use cast_core::logbus::LogBus;

use crate::process::{Event, EventKind};
use crate::rtsp::{Session, SessionHost};

pub const PEER_PORT_DEFAULT: u16 = 7236;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub ip: String,
    pub port: u16,
    pub name: String,
}

pub fn parse_peer_line(line: &str) -> Option<Peer> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 3 || parts[0] != "PEER" {
        return None;
    }
    let port = parts[2]
        .parse::<u16>()
        .ok()
        .filter(|p| *p > 0)
        .unwrap_or(PEER_PORT_DEFAULT);
    let name = if parts.len() > 4 {
        parts[4].to_string()
    } else {
        "手机".into()
    };
    Some(Peer {
        ip: parts[1].to_string(),
        port,
        name,
    })
}

pub struct Miracast {
    inner: Arc<Inner>,
}

struct Inner {
    log: Arc<LogBus>,
    event_tx: mpsc::Sender<Event>,
    name: Mutex<String>,
    state: Mutex<State>,
    p2p: Mutex<Option<UnixStream>>,
    connected: AtomicBool,
    fullscreen: AtomicBool,
    debug_overlay: AtomicBool,
    shutdown: AtomicBool,
    self_weak: Mutex<Weak<Inner>>,
}

struct State {
    enabled: bool,
    suspended: bool,
    session: Option<Arc<Session>>,
}

impl Miracast {
    pub fn new(
        log: Arc<LogBus>,
        name: &str,
        enabled: bool,
        fullscreen: bool,
        debug_overlay: bool,
        event_tx: mpsc::Sender<Event>,
    ) -> Self {
        Self {
            inner: Arc::new_cyclic(|weak| Inner {
                log,
                event_tx,
                name: Mutex::new(name.to_string()),
                state: Mutex::new(State {
                    enabled,
                    suspended: !enabled,
                    session: None,
                }),
                p2p: Mutex::new(None),
                connected: AtomicBool::new(false),
                fullscreen: AtomicBool::new(fullscreen),
                debug_overlay: AtomicBool::new(debug_overlay),
                shutdown: AtomicBool::new(false),
                self_weak: Mutex::new(weak.clone()),
            }),
        }
    }

    pub fn start(&self) {
        let inner = self.inner.clone();
        std::thread::Builder::new()
            .name("miracast-p2p".into())
            .spawn(move || inner.p2p_loop())
            .ok();
    }

    #[cfg(test)]
    pub fn send(&self, line: &str) {
        self.inner.send(line);
    }

    pub fn on_peer(&self, ip: &str, port: u16, name: &str) -> bool {
        self.inner.on_peer(ip, port, name)
    }

    pub fn kick(&self) {
        self.inner.kick();
    }

    pub fn suspend(&self) {
        self.inner.suspend();
    }

    #[cfg(test)]
    pub fn resume(&self) {
        self.inner.resume();
    }

    pub fn suspend_resume(&self) {
        self.inner.resume();
    }

    pub fn set_enabled(&self, on: bool) {
        self.inner.set_enabled(on);
    }

    #[cfg(test)]
    pub fn enabled(&self) -> bool {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .enabled
    }

    pub fn set_name(&self, name: &str) {
        self.inner.set_name(name);
    }

    pub fn set_fullscreen(&self, on: bool) {
        self.inner.fullscreen.store(on, Ordering::SeqCst);
    }

    pub fn set_debug_overlay(&self, on: bool) {
        self.inner.debug_overlay.store(on, Ordering::SeqCst);
    }

    pub fn status(&self) -> (String, bool) {
        self.inner.status()
    }

    pub fn p2p_connected(&self) -> bool {
        self.inner.connected.load(Ordering::SeqCst)
    }

    pub fn status_with_transport(&self) -> String {
        let (state, _) = self.status();
        if state == "waiting" || state == "casting" {
            let transport = if self.p2p_connected() {
                "p2pd-ok"
            } else {
                "p2pd-missing"
            };
            format!("{state} ({transport})")
        } else {
            state
        }
    }

    pub fn shutdown(&self) {
        self.inner.shutdown();
    }
}

impl Inner {
    fn name(&self) -> String {
        self.name.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn send(&self, line: &str) {
        let mut p2p = self.p2p.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(conn) = p2p.as_mut() {
            let _ = conn.write_all(format!("{line}\n").as_bytes());
        }
    }

    fn p2p_loop(&self) {
        let mut warned = false;
        while !self.shutdown.load(Ordering::SeqCst) {
            let path = p2pd_hub_socket_path();
            let mut conn = match UnixStream::connect(&path) {
                Ok(conn) => conn,
                Err(err) => {
                    self.connected.store(false, Ordering::SeqCst);
                    if !warned {
                        self.log.log(
                            "miracast",
                            &format!("cast-p2pd 未运行({err}),系统自带投屏暂不可用;3 秒后重试"),
                        );
                        warned = true;
                    }
                    std::thread::sleep(Duration::from_secs(3));
                    continue;
                }
            };
            warned = false;
            let _ = conn.set_read_timeout(Some(Duration::from_secs(1)));
            let _ = conn.set_write_timeout(Some(Duration::from_secs(2)));
            // 读写分离：读循环可能长时间阻塞，不能让它一直持有发送端使用的锁。
            let writer = match conn.try_clone() {
                Ok(writer) => writer,
                Err(err) => {
                    self.log
                        .log("miracast", &format!("复制 cast-p2pd 连接失败: {err}"));
                    std::thread::sleep(Duration::from_secs(3));
                    continue;
                }
            };
            *self.p2p.lock().unwrap_or_else(|e| e.into_inner()) = Some(writer);
            self.connected.store(true, Ordering::SeqCst);
            self.log.log("miracast", "已连接 cast-p2pd");

            {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let session_alive = state.session.as_ref().map(|s| s.alive()).unwrap_or(false);
                if !state.enabled || state.suspended {
                    drop(state);
                    self.send("DISABLE");
                } else if session_alive {
                    drop(state);
                    self.send("BUSY");
                } else {
                    drop(state);
                    self.send(&format!("ENABLE {}", self.name()));
                }
            }

            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                if self.shutdown.load(Ordering::SeqCst) {
                    break;
                }
                let n = match conn.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        if self.shutdown.load(Ordering::SeqCst) {
                            break;
                        }
                        continue;
                    }
                    Err(_) => break,
                };
                buf.extend_from_slice(&tmp[..n]);
                while let Some(i) = buf.iter().position(|b| *b == b'\n') {
                    let line = String::from_utf8_lossy(&buf[..i]).trim().to_string();
                    buf.drain(..=i);
                    if !line.is_empty() {
                        self.on_p2p_line(&line);
                    }
                }
            }
            *self.p2p.lock().unwrap_or_else(|e| e.into_inner()) = None;
            self.connected.store(false, Ordering::SeqCst);
            if !self.shutdown.load(Ordering::SeqCst) {
                self.log.log("miracast", "与 cast-p2pd 的连接断开");
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    fn on_p2p_line(&self, line: &str) {
        self.log.log("miracast", &format!("p2pd: {line}"));
        let parts: Vec<&str> = line.split_whitespace().collect();
        let Some(command) = parts.first() else {
            return;
        };
        match *command {
            "PEER" => {
                if let Some(peer) = parse_peer_line(line) {
                    self.on_peer(&peer.ip, peer.port, &peer.name);
                }
            }
            "GONE" => self.kick(),
            "PIN" => {
                if let Some(pin) = parts.get(1) {
                    notify(&format!("Miracast 配对 PIN:{pin}(在手机上输入)"));
                }
            }
            _ => {}
        }
    }

    fn on_peer(&self, ip: &str, port: u16, name: &str) -> bool {
        let rejected = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            !state.enabled
                || state.suspended
                || state.session.as_ref().map(|s| s.alive()).unwrap_or(false)
        };
        if rejected {
            self.log
                .log("miracast", &format!("{name} 想投屏，但已有其他投屏，拒绝"));
            notify("已有其他设备在投屏，Miracast 投屏被拒绝");
            self.send("DISCONNECT");
            return false;
        }
        let host = match self
            .self_weak
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade()
        {
            Some(inner) => {
                let host: Arc<dyn SessionHost> = inner;
                Arc::downgrade(&host)
            }
            None => return false,
        };
        let session = Session::new(
            ip,
            port,
            host,
            self.log.clone(),
            self.fullscreen.load(Ordering::SeqCst),
            self.debug_overlay.load(Ordering::SeqCst),
            self.event_tx.clone(),
        );
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.enabled
                || state.suspended
                || state.session.as_ref().map(|s| s.alive()).unwrap_or(false)
            {
                drop(state);
                self.send("DISCONNECT");
                return false;
            }
            state.session = Some(session.clone());
        }
        self.log.log(
            "miracast",
            &format!("{name} 连上了(Wi-Fi 直连),开始 RTSP 协商 {ip}:{port}"),
        );
        session.start();
        true
    }

    fn session_playing(&self, _session: &Arc<Session>) {
        self.send("BUSY");
        let _ = self.event_tx.send(Event {
            tag: "miracast".into(),
            kind: EventKind::Active,
            generation: 0,
        });
    }

    fn session_ended(&self, session: &Arc<Session>) {
        let (enabled, suspended) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state
                .session
                .as_ref()
                .map(|s| Arc::ptr_eq(s, session))
                .unwrap_or(false)
            {
                state.session = None;
            }
            (state.enabled, state.suspended)
        };
        self.send("DISCONNECT");
        if session.is_playing() {
            let _ = self.event_tx.send(Event {
                tag: "miracast".into(),
                kind: EventKind::Idle,
                generation: 0,
            });
        } else {
            self.log.log("miracast", "协商没完成，投屏失败");
        }
        if enabled && !suspended {
            self.send(&format!("ENABLE {}", self.name()));
        }
    }

    fn suspend(&self) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .suspended = true;
        self.send("DISABLE");
        self.kick();
    }

    fn resume(&self) {
        let enabled = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.suspended = false;
            state.enabled
        };
        if enabled {
            self.send(&format!("ENABLE {}", self.name()));
        }
    }

    fn set_enabled(&self, on: bool) {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.enabled = on;
            state.suspended = !on;
        }
        if on {
            self.send(&format!("ENABLE {}", self.name()));
        } else {
            self.send("DISABLE");
            self.kick();
        }
    }

    fn set_name(&self, name: &str) {
        *self.name.lock().unwrap_or_else(|e| e.into_inner()) = name.to_string();
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let can_enable = state.enabled
            && !state.suspended
            && state.session.as_ref().map(|s| !s.alive()).unwrap_or(true);
        drop(state);
        if can_enable {
            self.send(&format!("ENABLE {name}"));
        }
    }

    fn kick(&self) {
        let session = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session
            .clone();
        if let Some(session) = session {
            session.stop();
        }
    }

    fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.enabled = false;
            state.suspended = true;
            if let Some(session) = state.session.take() {
                drop(state);
                session.stop();
            }
        }
        self.send("DISABLE");
    }

    fn status(&self) -> (String, bool) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.enabled {
            return ("disabled".into(), false);
        }
        if state.suspended {
            return ("suspended".into(), true);
        }
        if state.session.as_ref().map(|s| s.alive()).unwrap_or(false) {
            return ("casting".into(), true);
        }
        ("waiting".into(), true)
    }
}

impl SessionHost for Inner {
    fn session_playing(&self, session: &Arc<Session>) {
        Inner::session_playing(self, session);
    }

    fn session_ended(&self, session: &Arc<Session>) {
        Inner::session_ended(self, session);
    }
}

pub fn notify(msg: &str) {
    let _ = Command::new("notify-send")
        .args(["-a", "投屏", msg])
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn logger() -> Arc<LogBus> {
        Arc::new(LogBus::new(50, None))
    }

    fn miracast(enabled: bool) -> Miracast {
        let (tx, _rx) = mpsc::channel();
        Miracast::new(logger(), "Ubuntu-投屏", enabled, false, true, tx)
    }

    #[test]
    fn parses_peer_lines_with_defaults() {
        assert_eq!(
            parse_peer_line("PEER 192.168.173.80 7236 aa:bb 手机"),
            Some(Peer {
                ip: "192.168.173.80".into(),
                port: 7236,
                name: "手机".into(),
            })
        );
        assert_eq!(
            parse_peer_line("PEER 1.2.3.4 0 aa"),
            Some(Peer {
                ip: "1.2.3.4".into(),
                port: 7236,
                name: "手机".into(),
            })
        );
        assert_eq!(parse_peer_line("GONE"), None);
        assert_eq!(parse_peer_line("PEER 1.2.3.4"), None);
    }

    #[test]
    fn status_transitions_without_p2p() {
        let m = miracast(true);
        assert_eq!(m.status(), ("waiting".into(), true));
        assert_eq!(m.status_with_transport(), "waiting (p2pd-missing)");
        m.suspend();
        assert_eq!(m.status(), ("suspended".into(), true));
        m.resume();
        assert_eq!(m.status(), ("waiting".into(), true));
        m.set_enabled(false);
        assert_eq!(m.status(), ("disabled".into(), false));
        assert_eq!(m.status_with_transport(), "disabled");
        m.set_enabled(true);
        assert_eq!(m.status(), ("waiting".into(), true));
    }

    #[test]
    fn disabled_miracast_starts_suspended() {
        let m = miracast(false);
        assert_eq!(m.status(), ("disabled".into(), false));
        m.set_name("新名字");
        assert_eq!(m.status(), ("disabled".into(), false));
        m.shutdown();
        assert!(!m.enabled());
    }

    #[test]
    fn send_without_p2p_is_safe_and_lines_are_ignored() {
        let m = miracast(true);
        m.send("ENABLE test");
        m.kick();
        m.suspend_resume();
        assert!(!m.p2p_connected());
    }
}
