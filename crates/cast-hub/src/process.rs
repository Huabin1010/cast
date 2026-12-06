use std::collections::BTreeMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use cast_core::logbus::LogBus;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    Active,
    Idle,
    Exit,
}

#[derive(Debug, Clone)]
pub struct Event {
    pub tag: String,
    pub kind: EventKind,
    pub generation: u64,
}

pub fn parse_airplay_line(line: &str) -> Option<bool> {
    let rest = line.strip_prefix("CAST_STATE airplay connections=")?;
    let n: u64 = rest.trim().parse().ok()?;
    Some(n > 0)
}

pub fn parse_dlna_line(line: &str) -> Option<bool> {
    let rest = line.strip_prefix("CAST_STATE dlna ")?.trim();
    Some(matches!(
        rest,
        "PLAYING" | "PAUSED_PLAYBACK" | "TRANSITIONING"
    ))
}

struct Running {
    pid: i32,
    exited: Arc<AtomicBool>,
}

type LineHandler = Arc<dyn Fn(&str) + Send + Sync>;

struct Inner {
    tag: String,
    args: Mutex<Vec<String>>,
    env: Mutex<BTreeMap<String, String>>,
    cur: Mutex<Option<Running>>,
    generation: AtomicU64,
    tx: mpsc::Sender<Event>,
    log: Arc<LogBus>,
    on_line: Mutex<Option<LineHandler>>,
}

#[derive(Clone)]
pub struct Child {
    inner: Arc<Inner>,
}

impl Child {
    pub fn new(tag: &str, args: Vec<String>, tx: mpsc::Sender<Event>, log: Arc<LogBus>) -> Self {
        Self {
            inner: Arc::new(Inner {
                tag: tag.to_string(),
                args: Mutex::new(args),
                env: Mutex::new(BTreeMap::new()),
                cur: Mutex::new(None),
                generation: AtomicU64::new(0),
                tx,
                log,
                on_line: Mutex::new(None),
            }),
        }
    }

    pub fn set_on_line<F>(&self, f: F)
    where
        F: Fn(&str) + Send + Sync + 'static,
    {
        *self.inner.on_line.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
    }

    pub fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::SeqCst)
    }

    pub fn is_alive(&self) -> bool {
        let cur = self.inner.cur.lock().unwrap_or_else(|e| e.into_inner());
        cur.as_ref()
            .map(|r| !r.exited.load(Ordering::SeqCst))
            .unwrap_or(false)
    }

    pub fn set_command(&self, args: Vec<String>) {
        *self.inner.args.lock().unwrap_or_else(|e| e.into_inner()) = args;
        self.stop();
    }

    pub fn set_env(&self, key: &str, value: &str) {
        self.inner
            .env
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_string(), value.to_string());
    }

    pub fn start(&self) -> bool {
        let args = self
            .inner
            .args
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let env = self
            .inner
            .env
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if args.is_empty() {
            self.inner.log.log(&self.inner.tag, "未配置启动命令");
            return false;
        }
        if self.is_alive() {
            return true;
        }
        let generation = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let mut cmd = Command::new(&args[0]);
        cmd.args(&args[1..])
            .envs(&env)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                self.inner
                    .log
                    .log(&self.inner.tag, &format!("启动失败: {err}"));
                return false;
            }
        };
        let pid = child.id() as i32;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let exited = Arc::new(AtomicBool::new(false));
        *self.inner.cur.lock().unwrap_or_else(|e| e.into_inner()) = Some(Running {
            pid,
            exited: exited.clone(),
        });
        self.inner
            .log
            .log(&self.inner.tag, &format!("已启动 pid={pid}"));

        if let Some(stdout) = stdout {
            let this = self.clone();
            std::thread::Builder::new()
                .name(format!("{}-stdout", self.inner.tag))
                .spawn(move || this.read_lines(stdout))
                .ok();
        }
        if let Some(stderr) = stderr {
            let this = self.clone();
            std::thread::Builder::new()
                .name(format!("{}-stderr", self.inner.tag))
                .spawn(move || this.read_lines(stderr))
                .ok();
        }

        let this = self.clone();
        std::thread::Builder::new()
            .name(format!("{}-wait", self.inner.tag))
            .spawn(move || {
                let status = child.wait();
                exited.store(true, Ordering::SeqCst);
                match status {
                    Ok(status) => this
                        .inner
                        .log
                        .log(&this.inner.tag, &format!("进程退出: {status}")),
                    Err(err) => this
                        .inner
                        .log
                        .log(&this.inner.tag, &format!("等待进程失败: {err}")),
                }
                let _ = this.inner.tx.send(Event {
                    tag: this.inner.tag.clone(),
                    kind: EventKind::Exit,
                    generation,
                });
            })
            .ok();
        true
    }

    fn read_lines(&self, mut stdout: impl Read) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = match stdout.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            for &b in &chunk[..n] {
                if b == b'\n' || b == b'\r' {
                    if !buf.is_empty() {
                        self.emit_line(&String::from_utf8_lossy(&buf));
                        buf.clear();
                    }
                } else {
                    buf.push(b);
                }
            }
        }
        if !buf.is_empty() {
            self.emit_line(&String::from_utf8_lossy(&buf));
        }
    }

    fn emit_line(&self, line: &str) {
        let line = line.trim();
        if line.is_empty() || line.contains("audio progress") {
            return;
        }
        // CAST_STATE lines drive the UI state machine and would otherwise flood
        // the bus; the receiver logs are what tell us why a session stalled.
        if !line.starts_with("CAST_STATE ") {
            self.inner.log.log(&self.inner.tag, line);
        }
        let cb = self
            .inner
            .on_line
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = cb {
            cb(line);
        }
    }

    pub fn stop(&self) {
        let running = {
            let mut cur = self.inner.cur.lock().unwrap_or_else(|e| e.into_inner());
            match cur.take() {
                Some(r) if !r.exited.load(Ordering::SeqCst) => r,
                _ => return,
            }
        };
        self.inner
            .log
            .log(&self.inner.tag, &format!("停止 pid={}", running.pid));
        unsafe {
            libc::kill(-running.pid, libc::SIGTERM);
        }
        if wait_exited(&running.exited, Duration::from_secs(5)) {
            return;
        }
        unsafe {
            libc::kill(-running.pid, libc::SIGKILL);
        }
        wait_exited(&running.exited, Duration::from_secs(2));
    }
}

fn wait_exited(exited: &AtomicBool, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if exited.load(Ordering::SeqCst) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    exited.load(Ordering::SeqCst)
}

pub struct Daemon {
    pub child: Child,
    pub enabled: bool,
    pub suspended: bool,
    next_start: Option<Instant>,
}

impl Daemon {
    pub fn new(tag: &str, args: Vec<String>, tx: mpsc::Sender<Event>, log: Arc<LogBus>) -> Self {
        let child = Child::new(tag, args, tx.clone(), log.clone());
        let tag_for_cb = tag.to_string();
        let callback_child = child.clone();
        child.set_on_line(move |line| {
            let state = if tag_for_cb == "airplay" {
                parse_airplay_line(line)
            } else {
                parse_dlna_line(line)
            };
            if let Some(active) = state {
                let _ = tx.send(Event {
                    tag: tag_for_cb.clone(),
                    kind: if active {
                        EventKind::Active
                    } else {
                        EventKind::Idle
                    },
                    generation: callback_child.generation(),
                });
            }
        });
        Self {
            child,
            enabled: true,
            suspended: false,
            next_start: None,
        }
    }

    pub fn supervise(&mut self, now: Instant) {
        if !self.enabled || self.suspended || self.child.is_alive() {
            return;
        }
        if let Some(next) = self.next_start
            && now < next
        {
            return;
        }
        if !self.child.start() {
            self.next_start = Some(now + Duration::from_secs(3));
        }
    }

    pub fn suspend(&mut self) {
        self.suspended = true;
        self.child.stop();
    }

    pub fn resume(&mut self) {
        self.suspended = false;
        self.next_start = None;
    }

    pub fn suspend_resume(&mut self) {
        self.resume();
    }

    pub fn set_enabled(&mut self, on: bool) {
        self.enabled = on;
        if on {
            self.suspended = false;
            self.next_start = None;
        } else {
            self.suspended = true;
            self.child.stop();
        }
    }

    pub fn kick(&mut self) {
        self.child.stop();
    }

    pub fn set_command(&mut self, args: Vec<String>) {
        self.child.set_command(args);
    }

    pub fn status(&self) -> String {
        if !self.enabled {
            "disabled".into()
        } else if self.suspended {
            "suspended".into()
        } else if self.child.is_alive() {
            "running".into()
        } else {
            "starting".into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn logger() -> Arc<LogBus> {
        Arc::new(LogBus::new(50, None))
    }

    #[test]
    fn parses_airplay_and_dlna_state_lines() {
        assert_eq!(
            parse_airplay_line("CAST_STATE airplay connections=2"),
            Some(true)
        );
        assert_eq!(
            parse_airplay_line("CAST_STATE airplay connections=0"),
            Some(false)
        );
        assert_eq!(parse_airplay_line("CAST_STATE airplay"), None);
        assert_eq!(parse_airplay_line("noise"), None);
        assert_eq!(parse_dlna_line("CAST_STATE dlna PLAYING"), Some(true));
        assert_eq!(
            parse_dlna_line("CAST_STATE dlna PAUSED_PLAYBACK"),
            Some(true)
        );
        assert_eq!(parse_dlna_line("CAST_STATE dlna TRANSITIONING"), Some(true));
        assert_eq!(parse_dlna_line("CAST_STATE dlna STOPPED"), Some(false));
        assert_eq!(parse_dlna_line("CAST_STATE dlna"), None);
    }

    #[test]
    fn daemon_command_and_enabled_state() {
        let (tx, _rx) = mpsc::channel();
        let mut d = Daemon::new("airplay", vec!["/bin/true".into()], tx, logger());
        assert_eq!(d.status(), "starting");
        d.set_enabled(false);
        assert_eq!(d.status(), "disabled");
        assert!(d.suspended);
        d.set_enabled(true);
        assert_eq!(d.status(), "starting");
        assert!(!d.suspended);
        d.suspend();
        assert_eq!(d.status(), "suspended");
        d.suspend_resume();
        assert_eq!(d.status(), "starting");
        d.kick();
        d.set_command(vec!["/bin/false".into()]);
        assert_eq!(d.status(), "starting");
    }

    #[test]
    fn child_start_stop_and_exit_event() {
        let (tx, rx) = mpsc::channel();
        let log = logger();
        let child = Child::new(
            "airplay",
            vec!["/bin/sleep".into(), "30".into()],
            tx,
            log.clone(),
        );
        assert!(child.start());
        assert!(child.is_alive());
        child.stop();
        assert!(!child.is_alive());
        let ev = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(ev.tag, "airplay");
        assert_eq!(ev.kind, EventKind::Exit);
        assert!(log.lines(20).iter().any(|l| l.contains("停止 pid=")));
    }

    #[test]
    fn child_reports_spawn_failure() {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let (tx, _rx) = mpsc::channel();
        let log = logger();
        let child = Child::new(
            "dlna",
            vec![format!("/nonexistent/cast-test-{}-{n}", std::process::id())],
            tx,
            log.clone(),
        );
        assert!(!child.start());
        assert!(!child.is_alive());
        assert!(log.lines(10).iter().any(|l| l.contains("启动失败")));
    }

    #[test]
    fn child_forwards_receiver_output_to_log_bus() {
        let (tx, rx) = mpsc::channel();
        let log = logger();
        let child = Child::new(
            "airplay",
            vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf 'connection request from phone\\nCAST_STATE airplay connections=1\\n'"
                    .into(),
            ],
            tx,
            log.clone(),
        );
        assert!(child.start());
        let ev = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(ev.kind, EventKind::Exit);
        let mut lines = Vec::new();
        for _ in 0..20 {
            lines = log.lines(20);
            if lines
                .iter()
                .any(|l| l.contains("connection request from phone"))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            lines
                .iter()
                .any(|l| l.contains("connection request from phone")),
            "receiver log line missing: {lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("CAST_STATE")),
            "state lines should stay out of the log bus: {lines:?}"
        );
    }

    #[test]
    fn child_passes_configured_environment() {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("cast-env-test-{}-{n}.txt", std::process::id()));
        let script = format!("printf %s \"$CAST_OSD\" > {}", path.display());
        let (tx, rx) = mpsc::channel();
        let child = Child::new(
            "dlna",
            vec!["/bin/sh".into(), "-c".into(), script],
            tx,
            logger(),
        );
        child.set_env("CAST_OSD", "0");
        assert!(child.start());
        let ev = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(ev.kind, EventKind::Exit);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "0");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn child_emits_parsed_active_and_idle_events() {
        let (tx, rx) = mpsc::channel();
        let log = logger();
        let d = Daemon::new("airplay", vec![], tx, log);
        d.child.set_command(vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf 'CAST_STATE airplay connections=1\\nCAST_STATE airplay connections=0\\n'"
                .into(),
        ]);
        assert!(d.child.start());
        let mut kinds = Vec::new();
        while kinds.len() < 5 {
            let Ok(event) = rx.recv_timeout(Duration::from_secs(2)) else {
                break;
            };
            kinds.push(event.kind);
        }
        assert!(kinds.contains(&EventKind::Active));
        assert!(kinds.contains(&EventKind::Idle));
        assert!(kinds.contains(&EventKind::Exit));
    }
}
