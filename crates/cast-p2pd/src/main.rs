use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{SocketAddr, UnixDatagram, UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use cast_core::ipc::p2pd_hub_socket_path;
use regex::Regex;

const RUN_DIR: &str = "/run/cast-p2pd";
const WPA_DIR: &str = "/run/cast-p2pd/wpa";
const WPA_CONF: &str = "/run/cast-p2pd/wpa_supplicant.conf";
const GO_IP: &str = "192.168.173.1";
const DHCP_RANGE: &str = "192.168.173.80,192.168.173.89";
const LEASES: &str = "/run/cast-p2pd/dnsmasq.leases";
const WFD_PORT: u16 = 7236;

const WFD_AVAILABLE: &str = "000600111c44012c";
const WFD_BUSY: &str = "000600011c44012c";

const CONFIG_METHODS: &str = "virtual_push_button";
/// The sink prefers to be GO, but must not use intent 15: many Android
/// Miracast sources also request 15 and two 15s cannot elect a GO.
const SINK_GO_INTENT: u8 = 14;

static CTRL_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Peer {
    name: String,
    port: u16,
}

impl Default for Peer {
    fn default() -> Self {
        Peer {
            name: String::new(),
            port: WFD_PORT,
        }
    }
}

#[derive(Debug, Clone)]
struct Negotiation {
    mac: String,
    deadline: Instant,
}

#[derive(Debug, Clone)]
enum TimerAction {
    StartNegotiation(String),
}

#[derive(Debug, Clone)]
struct Timer {
    at: Instant,
    what: String,
    action: TimerAction,
}

enum Signal {
    Accept(UnixStream),
    HubLine(String),
    HubClosed,
    WpaEvent(String),
}

fn logf(args: std::fmt::Arguments<'_>) {
    println!("{args}");
}

macro_rules! log {
    ($($arg:tt)*) => { logf(format_args!($($arg)*)) };
}

fn sh(cmd: &[&str]) -> (String, i32) {
    let out = Command::new(cmd[0]).args(&cmd[1..]).output();
    match out {
        Ok(o) => {
            let text = String::from_utf8_lossy(&o.stdout).to_string()
                + &String::from_utf8_lossy(&o.stderr);
            if !o.status.success() {
                log!("cmd failed: {}: {}", cmd.join(" "), text.trim());
            }
            (text, o.status.code().unwrap_or(1))
        }
        Err(e) => {
            log!("cmd failed: {}: {e}", cmd.join(" "));
            (String::new(), 1)
        }
    }
}

fn ago(at: Option<Instant>) -> Duration {
    at.map(|t| t.elapsed())
        .unwrap_or(Duration::from_secs(86_400))
}

pub struct WpaCtrl {
    conn: Arc<UnixDatagram>,
    stop: Arc<AtomicBool>,
    reader: Option<thread::JoinHandle<()>>,
}

impl WpaCtrl {
    pub fn connect(path: &Path) -> io::Result<Self> {
        let seq = CTRL_SEQ.fetch_add(1, Ordering::Relaxed);
        let local = SocketAddr::from_abstract_name(
            format!("cast-p2pd-{}-{seq}", std::process::id()).as_bytes(),
        )?;
        let conn = UnixDatagram::bind_addr(&local)?;
        let remote = SocketAddr::from_pathname(path)?;
        conn.connect_addr(&remote)?;
        conn.set_read_timeout(Some(Duration::from_secs(5)))?;
        conn.set_write_timeout(Some(Duration::from_secs(5)))?;
        Ok(Self {
            conn: Arc::new(conn),
            stop: Arc::new(AtomicBool::new(false)),
            reader: None,
        })
    }

    fn request(&self, command: &str, timeout: Duration) -> io::Result<String> {
        let timeout = if timeout.is_zero() {
            Duration::from_secs(5)
        } else {
            timeout
        };
        self.conn.set_read_timeout(Some(timeout))?;
        self.conn.set_write_timeout(Some(timeout))?;
        self.conn.send(command.as_bytes())?;
        let mut buf = [0u8; 16_384];
        loop {
            let n = self.conn.recv(&mut buf)?;
            let data = String::from_utf8_lossy(&buf[..n]).trim().to_string();
            if data.starts_with('<') {
                continue;
            }
            return Ok(data);
        }
    }

    pub fn attach(&mut self) -> bool {
        self.request("ATTACH", Duration::from_secs(5))
            .map(|r| r == "OK")
            .unwrap_or(false)
    }

    fn spawn_events(&mut self, tx: mpsc::Sender<Signal>) {
        let conn = self.conn.clone();
        let stop = self.stop.clone();
        self.reader = Some(thread::spawn(move || {
            let mut buf = [0u8; 16_384];
            let event_re = Regex::new(r"^<\d>").expect("event prefix regex");
            while !stop.load(Ordering::Relaxed) {
                match conn.recv(&mut buf) {
                    Ok(n) => {
                        let data = String::from_utf8_lossy(&buf[..n]);
                        for line in data.split('\n') {
                            let line = line.trim();
                            if line.is_empty() {
                                continue;
                            }
                            let _ =
                                tx.send(Signal::WpaEvent(event_re.replace(line, "").to_string()));
                        }
                    }
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::TimedOut =>
                    {
                        continue;
                    }
                    Err(_) => return,
                }
            }
        }));
    }

    pub fn close(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WpaCtrl {
    fn drop(&mut self) {
        self.close();
    }
}

pub fn default_cast_user() -> String {
    for key in ["CAST_USER", "SUDO_USER"] {
        if let Ok(value) = std::env::var(key) {
            let value = value.trim().to_string();
            if !value.is_empty() && (key != "SUDO_USER" || value != "root") {
                return value;
            }
        }
    }
    let Ok(entries) = fs::read_dir("/run/user") else {
        return String::new();
    };
    for entry in entries.flatten() {
        let Ok(uid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if uid < 1000 {
            continue;
        }
        if !entry.path().join("wayland-0").exists() {
            continue;
        }
        if let Some(name) = username_for_uid(uid) {
            return name;
        }
    }
    String::new()
}

fn username_for_uid(uid: u32) -> Option<String> {
    let data = fs::read_to_string("/etc/passwd").ok()?;
    for line in data.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() >= 3 && fields[2].parse::<u32>().ok() == Some(uid) {
            return Some(fields[0].to_string());
        }
    }
    None
}

fn uid_gid_for_user(name: &str) -> Option<(u32, u32)> {
    let data = fs::read_to_string("/etc/passwd").ok()?;
    for line in data.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() >= 4 && fields[0] == name {
            return Some((fields[2].parse().ok()?, fields[3].parse().ok()?));
        }
    }
    None
}

pub struct Server {
    wifi_if: String,
    wpa_debug: bool,
    cast_user: String,
    go_freq: String,
    autonomous_go: bool,

    dev: String,
    ctrl: Option<WpaCtrl>,
    mon: Option<WpaCtrl>,
    gmon: Option<WpaCtrl>,
    mode: String,
    name: String,
    hub_ln: Option<UnixListener>,
    hub: Option<UnixStream>,

    group_if: String,
    role: String,

    dnsmasq: Option<Child>,
    sta: String,
    peers: HashMap<String, Peer>,
    last_peer: String,
    peer_sent: bool,
    next_group_try: Option<Instant>,
    group_fail: u32,
    last_event: String,
    last_event_t: Option<Instant>,
    supp: Option<Child>,
    negotiating: Option<Negotiation>,
    connecting: HashMap<String, Instant>,
    timers: Vec<Timer>,
    pd_seen: HashMap<String, Instant>,
    last_listen: Option<Instant>,
    warned_no_if: Option<Instant>,

    tx: mpsc::Sender<Signal>,
    rx: mpsc::Receiver<Signal>,
}

impl Server {
    pub fn new() -> Self {
        let env = |key: &str| std::env::var(key).unwrap_or_default();
        let go_freq = {
            let v = env("CAST_GO_FREQ");
            match v.as_str() {
                "" => String::new(),
                "5" => "5180".to_string(),
                "2.4" => "2437".to_string(),
                _ => v,
            }
        };
        let (tx, rx) = mpsc::channel();
        Self {
            wifi_if: env("CAST_WIFI_IF"),
            wpa_debug: env("CAST_P2P_DEBUG") == "1",
            cast_user: default_cast_user(),
            go_freq,
            autonomous_go: env("CAST_AUTONOMOUS_GO") == "1",
            dev: String::new(),
            ctrl: None,
            mon: None,
            gmon: None,
            mode: "off".into(),
            name: "Ubuntu-投屏".into(),
            hub_ln: None,
            hub: None,
            group_if: String::new(),
            role: String::new(),
            dnsmasq: None,
            sta: String::new(),
            peers: HashMap::new(),
            last_peer: String::new(),
            peer_sent: false,
            next_group_try: None,
            group_fail: 0,
            last_event: String::new(),
            last_event_t: None,
            supp: None,
            negotiating: None,
            connecting: HashMap::new(),
            timers: Vec::new(),
            pd_seen: HashMap::new(),
            last_listen: None,
            warned_no_if: None,
            tx,
            rx,
        }
    }

    pub fn run(&mut self) -> anyhow::Result<()> {
        self.open_hub_socket()?;
        let sock = p2pd_hub_socket_path();
        log!("cast-p2pd ready, hub socket {}", sock.display());
        loop {
            if let Some(child) = self.supp.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                log!(
                    "wpa_supplicant exited ({}), restarting",
                    status.code().unwrap_or(-1)
                );
                self.drop_wpa();
                self.stop_dnsmasq();
                self.supp = None;
            }
            if self.ctrl.is_none() && (!self.start_supplicant() || !self.connect_wpa()) {
                thread::sleep(Duration::from_secs(3));
                continue;
            }
            if let Ok(signal) = self.rx.recv_timeout(Duration::from_secs(1)) {
                self.handle_signal(signal);
            }
            self.run_timers();
            self.poll_lease();
            self.ensure_group();
            if ago(self.last_listen) > Duration::from_secs(60) {
                self.listen(false);
            }
            let dnsmasq_died = self
                .dnsmasq
                .as_mut()
                .and_then(|c| c.try_wait().ok().flatten())
                .is_some();
            if dnsmasq_died {
                log!("dnsmasq exited, restarting");
                self.dnsmasq = None;
                if !self.group_if.is_empty() {
                    self.start_dnsmasq();
                }
            }
        }
    }

    fn handle_signal(&mut self, signal: Signal) {
        match signal {
            Signal::Accept(conn) => {
                if let Some(old) = self.hub.take() {
                    let _ = old.shutdown(Shutdown::Both);
                }
                self.hub = Some(conn.try_clone().expect("clone hub stream"));
                log!("hub connected");
                let stream = conn;
                let tx = self.tx.clone();
                thread::spawn(move || {
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line) {
                            Ok(0) => {
                                let _ = tx.send(Signal::HubClosed);
                                return;
                            }
                            Ok(_) => {
                                let _ = tx.send(Signal::HubLine(line.trim().to_string()));
                            }
                            Err(_) => {
                                let _ = tx.send(Signal::HubClosed);
                                return;
                            }
                        }
                    }
                });
            }
            Signal::HubLine(line) => self.on_hub_line(&line),
            Signal::HubClosed => self.hub_closed(),
            Signal::WpaEvent(event) => self.on_event(&event),
        }
    }

    fn wifi_interface(&self) -> String {
        if !self.wifi_if.is_empty() {
            return self.wifi_if.clone();
        }
        let (out, _) = sh(&["iw", "dev"]);
        let mut current = String::new();
        for line in out.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("Interface ") {
                if let Some(name) = rest.split_whitespace().next() {
                    current = name.to_string();
                }
            } else if line == "type managed" && !current.is_empty() && !current.starts_with("p2p-")
            {
                return current;
            }
        }
        String::new()
    }

    fn start_supplicant(&mut self) -> bool {
        if self.supp.is_some() {
            return true;
        }
        let ifname = self.wifi_interface();
        if ifname.is_empty() {
            if ago(self.warned_no_if) > Duration::from_secs(60) {
                log!("没有找到无线网卡");
                self.warned_no_if = Some(Instant::now());
            }
            return false;
        }
        if let Ok(entries) = fs::read_dir("/sys/class/net") {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("p2p-") {
                    sh(&["iw", "dev", &name, "del"]);
                }
            }
        }
        if let Err(e) = fs::create_dir_all(WPA_DIR) {
            log!("创建 {WPA_DIR} 失败: {e}");
            return false;
        }
        if let Ok(entries) = fs::read_dir(WPA_DIR) {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }
        let conf = format!(
            "ctrl_interface=DIR={WPA_DIR} GROUP=root\n\
             update_config=0\n\
             device_name={}\n\
             device_type=7-0050F204-1\n\
             config_methods={CONFIG_METHODS}\n\
             p2p_go_ht40=1\n\
             p2p_go_vht=1\n\
             p2p_go_intent={SINK_GO_INTENT}\n\
             persistent_reconnect=0\n",
            self.name
        );
        let write = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(WPA_CONF)
            .and_then(|mut f| f.write_all(conf.as_bytes()));
        if let Err(e) = write {
            log!("写 wpa_supplicant.conf 失败: {e}");
            return false;
        }
        let mut args = vec!["-i", &ifname, "-D", "nl80211", "-c", WPA_CONF, "-t"];
        if self.wpa_debug {
            args.push("-dd");
        }
        log!("start: wpa_supplicant {}", args.join(" "));
        match Command::new("wpa_supplicant")
            .args(&args)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
        {
            Ok(child) => {
                self.supp = Some(child);
            }
            Err(e) => {
                log!("启动 wpa_supplicant 失败: {e}");
                return false;
            }
        }
        for _ in 0..50 {
            if !self.find_dev().is_empty() {
                return true;
            }
            if let Some(child) = self.supp.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                log!(
                    "wpa_supplicant exited {}(网卡还被 NetworkManager 管着?)",
                    status.code().unwrap_or(-1)
                );
                return false;
            }
            thread::sleep(Duration::from_millis(100));
        }
        !self.find_dev().is_empty()
    }

    fn find_dev(&self) -> String {
        let Ok(entries) = fs::read_dir(WPA_DIR) else {
            return String::new();
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("p2p-dev-") {
                return name;
            }
        }
        String::new()
    }

    fn connect_wpa(&mut self) -> bool {
        let dev = self.find_dev();
        if dev.is_empty() {
            return false;
        }
        let path = Path::new(WPA_DIR).join(&dev);
        let ctrl = match WpaCtrl::connect(&path) {
            Ok(c) => c,
            Err(e) => {
                log!("connect to wpa_supplicant {dev} failed: {e}");
                return false;
            }
        };
        let mut mon = match WpaCtrl::connect(&path) {
            Ok(c) => c,
            Err(e) => {
                log!("connect to wpa_supplicant {dev} failed: {e}");
                return false;
            }
        };
        if !mon.attach() {
            log!("connect to wpa_supplicant {dev} failed: ATTACH failed");
            return false;
        }
        mon.spawn_events(self.tx.clone());
        self.ctrl = Some(ctrl);
        self.mon = Some(mon);
        self.dev = dev.clone();
        log!("wpa_supplicant: {dev}");
        self.adopt_existing_group();
        if self.mode != "off" {
            self.apply_settings();
        }
        true
    }

    fn drop_wpa(&mut self) {
        self.ctrl = None;
        self.mon = None;
        self.gmon = None;
        self.dev.clear();
        self.group_if.clear();
        self.role.clear();
    }

    fn cmd(&mut self, command: &str, quiet: bool) -> String {
        let Some(ctrl) = self.ctrl.as_ref() else {
            return "FAIL".into();
        };
        match ctrl.request(command, Duration::from_secs(5)) {
            Ok(r) => {
                if !quiet {
                    log!("wpa> {command} -> {}", first_line(&r));
                }
                r
            }
            Err(e) => {
                log!("wpa {command}: {e}");
                "FAIL".into()
            }
        }
    }

    fn group_cmd(&mut self, command: &str) -> String {
        if self.group_if.is_empty() {
            return "FAIL".into();
        }
        let path = Path::new(WPA_DIR).join(&self.group_if);
        let mut group = match WpaCtrl::connect(&path) {
            Ok(g) => g,
            Err(e) => return format!("ERR {e}"),
        };
        let result = group
            .request(command, Duration::from_secs(5))
            .unwrap_or_else(|e| format!("ERR {e}"));
        log!(
            "wpa[{}]> {command} -> {}",
            self.group_if,
            first_line(&result)
        );
        group.close();
        result
    }

    fn adopt_existing_group(&mut self) {
        let Ok(entries) = fs::read_dir(WPA_DIR) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("p2p-") && !name.starts_with("p2p-dev-") {
                self.cmd(&format!("P2P_GROUP_REMOVE {name}"), true);
            }
        }
    }

    fn apply_settings(&mut self) {
        let avail = if self.mode == "idle" {
            WFD_AVAILABLE
        } else {
            WFD_BUSY
        };
        let commands = [
            format!("SET device_name {}", self.name),
            "SET device_type 7-0050F204-1".into(),
            format!("SET config_methods {CONFIG_METHODS}"),
            "SET p2p_go_ht40 1".into(),
            "SET p2p_go_vht 1".into(),
            "SET persistent_reconnect 0".into(),
            "SET wifi_display 1".into(),
            format!("WFD_SUBELEM_SET 0 {avail}"),
            "WFD_SUBELEM_SET 1 0006000000000000".into(),
            "WFD_SUBELEM_SET 6 000700000000000000".into(),
        ];
        for command in commands {
            self.cmd(&command, true);
        }
        log!(
            "settings applied: name={} mode={} wfd={avail}",
            self.name,
            self.mode
        );
    }

    fn ensure_group(&mut self) {
        if !self.autonomous_go
            || (self.mode != "idle" && self.mode != "busy")
            || !self.group_if.is_empty()
            || self.ctrl.is_none()
        {
            return;
        }
        if let Some(negotiating) = &self.negotiating {
            if Instant::now() < negotiating.deadline {
                return;
            }
            log!("negotiation window over, back to group owner");
            self.negotiating = None;
        }
        if self.next_group_try.is_some_and(|t| Instant::now() < t) {
            return;
        }
        let args = if !self.go_freq.is_empty() && self.group_fail.is_multiple_of(2) {
            format!(" freq={}", self.go_freq)
        } else {
            String::new()
        };
        let r = self.cmd(&format!("P2P_GROUP_ADD{args} ht40 vht"), false);
        if r != "OK" {
            self.group_fail += 1;
            self.next_group_try = Some(Instant::now() + Duration::from_secs(5));
            self.send_hub("LOG 建立 Wi-Fi 直连组主失败，5 秒后重试");
        } else {
            self.next_group_try = Some(Instant::now() + Duration::from_secs(15));
        }
    }

    fn remove_group(&mut self) {
        if self.group_if.is_empty() {
            return;
        }
        let group = self.group_if.clone();
        if self.role == "client" {
            sh(&["dhcpcd", "-x", &group]);
        }
        self.cmd(&format!("P2P_GROUP_REMOVE {group}"), false);
        if !self.group_if.is_empty() {
            self.group_gone("removed by us");
        }
    }

    fn peer_info(&mut self, mac: &str) -> Peer {
        let info = self.cmd(&format!("P2P_PEER {mac}"), true);
        parse_peer_info(&info)
    }

    fn on_event(&mut self, event: &str) {
        let now = Instant::now();
        if event == self.last_event && ago(self.last_event_t) < Duration::from_millis(1500) {
            return;
        }
        self.last_event = event.to_string();
        self.last_event_t = Some(now);
        let fields: Vec<&str> = event.split_whitespace().collect();
        let Some(kind) = fields.first() else {
            return;
        };
        if matches!(
            *kind,
            "CTRL-EVENT-SCAN-STARTED"
                | "CTRL-EVENT-SCAN-RESULTS"
                | "P2P-DEVICE-LOST"
                | "RX-PROBE-REQUEST"
                | "CTRL-EVENT-REGDOM-CHANGE"
                | "P2P-DEVICE-FOUND"
        ) {
            return;
        }
        log!("event: {event}");
        match *kind {
            "P2P-PROV-DISC-PBC-REQ" => {
                if let Some(mac) = fields.get(1) {
                    if self.autonomous_go || !self.group_if.is_empty() {
                        self.accept_pbc(mac);
                    } else {
                        self.pd_request(mac);
                    }
                }
            }
            "P2P-GO-NEG-REQUEST" => {
                if let Some(mac) = fields.get(1) {
                    self.go_neg_request(mac, event);
                }
            }
            "P2P-INVITATION-RECEIVED" => {
                let mac =
                    parse_mac_field(event, "go_dev_addr").or_else(|| parse_mac_field(event, "sa"));
                if let Some(mac) = mac {
                    log!("invitation from {mac}, starting negotiation");
                    self.pd_request(&mac);
                }
            }
            "P2P-PROV-DISC-SHOW-PIN" => {
                if fields.len() >= 3 {
                    let (mac, pin) = (fields[1], fields[2]);
                    if self.mode == "idle" && !self.group_if.is_empty() {
                        self.last_peer = mac.to_string();
                        let peer = self.peer_info(mac);
                        self.peers.insert(mac.to_string(), peer);
                        self.send_hub(&format!("PIN {pin}"));
                        self.group_cmd(&format!("WPS_PIN any {pin}"));
                    }
                }
            }
            "P2P-GROUP-STARTED" => {
                if fields.len() >= 3 {
                    self.group_started(fields[1], fields[2]);
                }
            }
            "P2P-GROUP-REMOVED" => {
                if fields.len() >= 2 && fields[1] == self.group_if {
                    self.group_gone(event);
                }
            }
            "AP-STA-CONNECTED" => {
                if let Some(mac) = fields.get(1) {
                    self.sta = mac.to_string();
                    self.peer_sent = false;
                    log!("phone joined: {}", self.sta);
                }
            }
            "AP-STA-DISCONNECTED" => {
                if fields.len() >= 2 && fields[1] == self.sta {
                    self.phone_left("phone left");
                }
            }
            "P2P-GROUP-FORMATION-FAILURE" | "WPS-TIMEOUT" | "WPS-FAIL" => {
                self.send_hub(&format!("LOG 手机加入失败: {event}"));
            }
            "P2P-PROV-DISC-ENTER-PIN" => {
                log!("phone wants PIN entry; config_methods should prevent this");
            }
            "P2P-GO-NEG-FAILURE" => {
                self.send_hub(&format!("LOG 协商失败: {event}"));
                self.connecting.clear();
                if let Some(n) = &self.negotiating {
                    self.negotiating = Some(Negotiation {
                        mac: n.mac.clone(),
                        deadline: Instant::now() + Duration::from_secs(12),
                    });
                }
                self.listen(true);
            }
            "P2P-GO-NEG-SUCCESS" => {
                self.connecting.clear();
                self.timers.retain(|t| {
                    !t.what.starts_with("connect ") && !t.what.starts_with("retry negotiation")
                });
            }
            _ => {}
        }
    }

    fn later(&mut self, delay: Duration, what: &str, action: TimerAction) {
        self.timers.push(Timer {
            at: Instant::now() + delay,
            what: what.to_string(),
            action,
        });
    }

    fn run_timers(&mut self) {
        let now = Instant::now();
        let mut due = Vec::new();
        let mut keep = Vec::new();
        for timer in self.timers.drain(..) {
            if now >= timer.at {
                due.push(timer);
            } else {
                keep.push(timer);
            }
        }
        self.timers = keep;
        for timer in due {
            log!("timer: {}", timer.what);
            match timer.action {
                TimerAction::StartNegotiation(mac) => {
                    let still_pending = self.negotiating.as_ref().is_some_and(|n| n.mac == mac);
                    if self.mode == "idle" && self.group_if.is_empty() && still_pending {
                        self.start_negotiation(&mac);
                    }
                }
            }
        }
    }

    fn pd_request(&mut self, mac: &str) {
        if self.mode != "idle" || !self.sta.is_empty() {
            return;
        }
        if ago(self.pd_seen.get(mac).copied()) < Duration::from_secs(8) {
            log!("pd from {mac} again, already handling");
            return;
        }
        self.pd_seen.insert(mac.to_string(), Instant::now());
        self.last_peer = mac.to_string();
        let peer = self.peer_info(mac);
        self.peers.insert(mac.to_string(), peer);
        self.negotiating = Some(Negotiation {
            mac: mac.to_string(),
            deadline: Instant::now() + Duration::from_secs(40),
        });
        // P2P_CONNECT ... auth only pre-authorizes WPS and waits for the phone
        // to start GO Negotiation. Many Android sources wait for the sink
        // instead, so send a real connect request after the PD response has
        // been transmitted. Do not P2P_STOP_FIND here: leaving listen mode
        // can make us miss the phone's GO Negotiation Request entirely.
        self.later(
            Duration::from_millis(300),
            &format!("connect {mac} and start GO negotiation"),
            TimerAction::StartNegotiation(mac.to_string()),
        );
        self.later(
            Duration::from_secs(10),
            &format!("retry negotiation with {mac}"),
            TimerAction::StartNegotiation(mac.to_string()),
        );
    }

    fn start_negotiation(&mut self, mac: &str) {
        if self.mode != "idle" || !self.sta.is_empty() || !self.group_if.is_empty() {
            return;
        }
        if ago(self.connecting.get(mac).copied()) < Duration::from_secs(6) {
            log!("negotiation with {mac} already in progress");
            return;
        }
        self.connecting.insert(mac.to_string(), Instant::now());
        self.last_peer = mac.to_string();
        let peer = self.peer_info(mac);
        self.peers.insert(mac.to_string(), peer);
        let result = self.cmd(
            &format!("P2P_CONNECT {mac} pbc go_intent={SINK_GO_INTENT}"),
            false,
        );
        if result != "OK" {
            self.connecting.remove(mac);
            self.send_hub("LOG 发起 Wi-Fi 直连协商失败，请重试");
        }
    }

    fn go_neg_request(&mut self, mac: &str, event: &str) {
        if self.mode != "idle" || !self.sta.is_empty() {
            self.cmd(&format!("P2P_REJECT {mac}"), false);
            self.send_hub(&format!("LOG 已有投屏，拒绝 {mac}"));
            return;
        }
        if ago(self.connecting.get(mac).copied()) < Duration::from_secs(8) {
            log!("negotiation with {mac} already in progress");
            return;
        }
        let phone_intent = parse_number(event, "go_intent=(\\d+)").unwrap_or(7);
        log!("{mac} requested GO negotiation, phone intent={phone_intent}");
        self.connecting.insert(mac.to_string(), Instant::now());
        self.negotiating = Some(Negotiation {
            mac: mac.to_string(),
            deadline: Instant::now() + Duration::from_secs(40),
        });
        self.last_peer = mac.to_string();
        let peer = self.peer_info(mac);
        self.peers.insert(mac.to_string(), peer);
        if !self.group_if.is_empty() {
            self.remove_group();
        }
        let pw_id = parse_number(event, "dev_passwd_id=(\\d+)").unwrap_or(4);
        match pw_id {
            4 => {
                self.cmd(
                    &format!("P2P_CONNECT {mac} pbc go_intent={SINK_GO_INTENT}"),
                    false,
                );
            }
            1 => {
                let pin = self.cmd(
                    &format!("P2P_CONNECT {mac} pin display go_intent={SINK_GO_INTENT}"),
                    false,
                );
                let pin = pin.trim();
                if is_eight_digits(pin) {
                    self.send_hub(&format!("PIN {pin}"));
                }
            }
            _ => {
                log!("phone asked for PIN entry (dev_passwd_id={pw_id}); answering with pbc");
                self.cmd(
                    &format!("P2P_CONNECT {mac} pbc go_intent={SINK_GO_INTENT}"),
                    false,
                );
            }
        }
    }

    fn accept_pbc(&mut self, mac: &str) {
        if self.mode != "idle" || self.group_if.is_empty() || self.role != "GO" {
            log!("ignore {mac}: mode={} group={}", self.mode, self.group_if);
            if self.mode != "idle" {
                self.send_hub(&format!("LOG 已有投屏，拒绝 {mac}"));
            }
            return;
        }
        if !self.sta.is_empty() {
            log!("ignore {mac}: phone {} already connected", self.sta);
            return;
        }
        self.last_peer = mac.to_string();
        let peer = self.peer_info(mac);
        self.peers.insert(mac.to_string(), peer);
        self.group_cmd("WPS_PBC");
    }

    fn group_started(&mut self, ifname: &str, role: &str) {
        self.group_if = ifname.to_string();
        self.role = role.to_string();
        self.peer_sent = false;
        self.sta.clear();
        self.group_fail = 0;
        self.connecting.clear();
        self.negotiating = None;
        log!("group {ifname} started as {role}");
        let path = Path::new(WPA_DIR).join(ifname);
        match WpaCtrl::connect(&path) {
            Ok(mut group) => {
                if group.attach() {
                    group.spawn_events(self.tx.clone());
                    self.gmon = Some(group);
                } else {
                    log!("attach {ifname}: ATTACH failed");
                }
            }
            Err(e) => log!("attach {ifname}: {e}"),
        }
        if role != "GO" {
            self.sta = self.last_peer.clone();
            sh(&[
                "dhcpcd",
                "-4",
                "-t",
                "20",
                "-G",
                "-C",
                "resolv.conf",
                "-C",
                "timesyncd",
                "--noipv4ll",
                ifname,
            ]);
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut local_ip = None;
            while Instant::now() < deadline {
                let (out, _) = sh(&["ip", "-4", "-o", "addr", "show", "dev", ifname]);
                if let Some(ip) = parse_inet_addr(&out) {
                    local_ip = Some(ip);
                    break;
                }
                thread::sleep(Duration::from_millis(250));
            }
            let (lease, _) = sh(&["dhcpcd", "-4", "-U", ifname]);
            let peer_ip =
                parse_dhcp_server(&lease).or_else(|| local_ip.as_deref().and_then(gateway_ip));
            if let Some(ip) = peer_ip {
                self.report_peer(&ip);
            } else {
                self.send_hub("LOG 作为客户端没拿到地址");
                self.remove_group();
            }
            return;
        }
        sh(&["ip", "addr", "flush", "dev", ifname]);
        sh(&["ip", "addr", "add", &format!("{GO_IP}/24"), "dev", ifname]);
        sh(&["ip", "link", "set", ifname, "up"]);
        self.start_dnsmasq();
        let status = self.group_cmd("STATUS");
        let ssid = parse_field(&status, "ssid=(.*)").unwrap_or_else(|| "?".into());
        let freq = parse_field(&status, "freq=(\\d+)").unwrap_or_else(|| "?".into());
        log!("group owner ready: ssid={ssid} freq={freq}");
        self.listen(false);
    }

    fn listen(&mut self, force: bool) {
        if self.mode != "idle" || self.ctrl.is_none() || !self.sta.is_empty() {
            return;
        }
        if !self.group_if.is_empty() && !self.autonomous_go {
            return;
        }
        if !force
            && self
                .negotiating
                .as_ref()
                .is_some_and(|n| Instant::now() < n.deadline)
        {
            return;
        }
        let quiet = ago(self.last_listen) < Duration::from_secs(300);
        self.cmd("P2P_LISTEN", quiet);
        self.last_listen = Some(Instant::now());
    }

    fn start_dnsmasq(&mut self) {
        self.stop_dnsmasq();
        let _ = fs::remove_file(LEASES);
        if self.group_if.is_empty() {
            return;
        }
        let args = [
            "--keep-in-foreground".to_string(),
            "--conf-file=/dev/null".into(),
            "--port=0".into(),
            format!("--interface={}", self.group_if),
            "--bind-interfaces".into(),
            "--except-interface=lo".into(),
            format!("--dhcp-range={DHCP_RANGE},255.255.255.0,1h"),
            "--dhcp-option=3".into(),
            "--dhcp-option=6".into(),
            format!("--dhcp-leasefile={LEASES}"),
            "--pid-file=".into(),
            "--log-dhcp".into(),
        ];
        match Command::new("dnsmasq")
            .args(&args)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
        {
            Ok(child) => self.dnsmasq = Some(child),
            Err(e) => {
                log!("启动 dnsmasq 失败: {e}");
                self.dnsmasq = None;
            }
        }
    }

    fn stop_dnsmasq(&mut self) {
        let Some(mut child) = self.dnsmasq.take() else {
            return;
        };
        unsafe {
            libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                Ok(None) => thread::sleep(Duration::from_millis(50)),
            }
        }
    }

    fn poll_lease(&mut self) {
        if self.peer_sent || self.group_if.is_empty() || self.role != "GO" {
            return;
        }
        let Ok(data) = fs::read_to_string(LEASES) else {
            return;
        };
        if let Some((mac, ip)) = parse_lease(&data, &self.sta) {
            if self.sta.is_empty() {
                self.sta = mac;
            }
            self.report_peer(&ip);
        }
    }

    fn report_peer(&mut self, ip: &str) {
        self.peer_sent = true;
        let mut peer = self.peers.get(&self.last_peer).cloned().unwrap_or_default();
        if peer.name.is_empty() {
            peer.name = "手机".into();
        }
        if peer.port == 0 {
            peer.port = WFD_PORT;
        }
        let name = peer.name.replace(' ', "_");
        log!("peer {} {} ip={ip} rtsp={}", name, self.sta, peer.port);
        self.send_hub(&format!("PEER {ip} {} {} {name}", peer.port, self.sta));
    }

    fn phone_left(&mut self, why: &str) {
        log!("phone {} left: {why}", self.sta);
        let had = self.peer_sent;
        self.sta.clear();
        self.peer_sent = false;
        if !self.group_if.is_empty() && self.role == "GO" && self.autonomous_go {
            self.start_dnsmasq();
        } else if !self.group_if.is_empty() {
            self.remove_group();
        }
        if had {
            self.send_hub("GONE");
        }
    }

    fn group_gone(&mut self, why: &str) {
        log!("group gone: {why}");
        if self.role == "client" && !self.group_if.is_empty() {
            sh(&["dhcpcd", "-x", &self.group_if]);
        }
        if !self.sta.is_empty() {
            self.group_if.clear();
            self.phone_left("group gone");
        }
        self.stop_dnsmasq();
        self.gmon = None;
        self.group_if.clear();
        self.role.clear();
        self.next_group_try = Some(Instant::now() + Duration::from_secs(2));
        self.negotiating = None;
        self.connecting.clear();
        self.pd_seen.clear();
        self.listen(true);
    }

    fn disconnect(&mut self) {
        if !self.group_if.is_empty() && self.sta.is_empty() && !self.autonomous_go {
            self.remove_group();
        } else if !self.sta.is_empty() && !self.group_if.is_empty() {
            if self.role == "GO" && self.autonomous_go {
                let sta = self.sta.clone();
                self.group_cmd(&format!("DISASSOCIATE {sta}"));
                self.phone_left("disconnect requested");
            } else {
                self.remove_group();
            }
        }
        self.negotiating = None;
        self.connecting.clear();
    }

    fn open_hub_socket(&mut self) -> anyhow::Result<()> {
        fs::create_dir_all(RUN_DIR)?;
        let path = p2pd_hub_socket_path();
        if UnixStream::connect(&path).is_ok() {
            anyhow::bail!("已有 cast-p2pd 在运行(控制 socket 可连接)");
        }
        let _ = fs::remove_file(&path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let listener = UnixListener::bind(&path)?;
        if !self.cast_user.is_empty()
            && let Some((uid, gid)) = uid_gid_for_user(&self.cast_user)
        {
            let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
            unsafe {
                libc::chown(c_path.as_ptr(), uid, gid);
            }
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let tx = self.tx.clone();
        let thread_listener = listener.try_clone()?;
        thread::spawn(move || {
            for conn in thread_listener.incoming() {
                match conn {
                    Ok(conn) => {
                        if tx.send(Signal::Accept(conn)).is_err() {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
        });
        self.hub_ln = Some(listener);
        Ok(())
    }

    fn send_hub(&mut self, line: &str) {
        let Some(hub) = self.hub.as_mut() else {
            return;
        };
        if hub.write_all(format!("{line}\n").as_bytes()).is_err() {
            self.hub_closed();
        }
    }

    fn hub_closed(&mut self) {
        log!("hub disconnected");
        if let Some(hub) = self.hub.take() {
            let _ = hub.shutdown(Shutdown::Both);
        }
        self.set_mode("off");
    }

    fn set_mode(&mut self, mode: &str) {
        let old = self.mode.clone();
        self.mode = mode.to_string();
        if mode == "off" || mode == "disabled" {
            self.disconnect();
            self.remove_group();
            self.cmd(&format!("WFD_SUBELEM_SET 0 {WFD_BUSY}"), true);
            self.cmd("P2P_STOP_FIND", true);
        } else {
            self.apply_settings();
            if old == "off" || old == "disabled" {
                self.next_group_try = None;
            }
            self.ensure_group();
            self.listen(true);
        }
        log!("mode {old} -> {mode}");
    }

    fn on_hub_line(&mut self, line: &str) {
        log!("hub: {line}");
        if let Some(rest) = line.strip_prefix("ENABLE") {
            let name = rest.trim();
            if !name.is_empty() {
                self.name = name.to_string();
            }
            self.set_mode("idle");
        } else if line == "BUSY" {
            self.set_mode("busy");
        } else if line == "DISABLE" {
            self.set_mode("disabled");
        } else if line == "DISCONNECT" {
            self.disconnect();
        }
    }
}

impl Default for Server {
    fn default() -> Self {
        Self::new()
    }
}

fn first_line(text: &str) -> &str {
    text.split('\n').next().unwrap_or("")
}

fn parse_number(text: &str, pattern: &str) -> Option<i64> {
    let re = Regex::new(pattern).ok()?;
    re.captures(text)?.get(1)?.as_str().parse().ok()
}

fn parse_field(text: &str, pattern: &str) -> Option<String> {
    let re = Regex::new(&format!("(?m)^{pattern}$")).ok()?;
    Some(re.captures(text)?.get(1)?.as_str().trim().to_string())
}

fn is_eight_digits(text: &str) -> bool {
    text.len() == 8 && text.chars().all(|c| c.is_ascii_digit())
}

fn parse_peer_info(info: &str) -> Peer {
    let mut peer = Peer::default();
    if let Some(name) = parse_field(info, "device_name=(.*)") {
        peer.name = name.trim().to_string();
    }
    if let Some(value) = parse_field(info, "wfd_subelems=([0-9a-fA-F]+)")
        && value.len() >= 14
        && value.starts_with("000006")
        && let Ok(port) = u16::from_str_radix(&value[10..14], 16)
        && port > 0
    {
        peer.port = port;
    }
    peer
}

fn parse_lease(data: &str, sta: &str) -> Option<(String, String)> {
    for line in data.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() >= 3 && (sta.is_empty() || fields[1].eq_ignore_ascii_case(sta)) {
            return Some((fields[1].to_string(), fields[2].to_string()));
        }
    }
    None
}

fn parse_dhcp_server(out: &str) -> Option<String> {
    parse_field(out, "dhcp_server_identifier='?([\\d.]+)'?")
}

fn parse_inet_addr(out: &str) -> Option<String> {
    let re = Regex::new(r"inet (\d+\.\d+\.\d+\.\d+)/").ok()?;
    Some(re.captures(out)?.get(1)?.as_str().to_string())
}

fn parse_mac_field(text: &str, name: &str) -> Option<String> {
    let re = Regex::new(&format!(
        r"(?i){name}=([0-9a-f]{{2}}(?::[0-9a-f]{{2}}){{5}})"
    ))
    .ok()?;
    Some(re.captures(text)?.get(1)?.as_str().to_string())
}

fn gateway_ip(ip: &str) -> Option<String> {
    let parts: Vec<&str> = ip.split('.').collect();
    if parts.len() != 4 || parts.iter().any(|p| p.parse::<u8>().is_err()) {
        return None;
    }
    Some(format!("{}.{}.{}.1", parts[0], parts[1], parts[2]))
}

fn main() {
    let mut server = Server::new();
    if let Err(e) = server.run() {
        eprintln!("cast-p2pd: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_peer_name_and_wfd_port() {
        let info = "device_name=Xiaomi 14\nwfd_subelems=0000061c44012c\n";
        let peer = parse_peer_info(info);
        assert_eq!(peer.name, "Xiaomi 14");
        assert_eq!(peer.port, 0x012c);
        let plain = parse_peer_info("device_name=Phone\n");
        assert_eq!(plain.port, WFD_PORT);
    }

    #[test]
    fn parses_lease_for_connected_station() {
        let data = "1700000000 aa:bb:cc:dd:ee:ff 192.168.173.81 * 01:aa:bb:cc:dd:ee:ff\n";
        assert_eq!(
            parse_lease(data, "AA:BB:CC:DD:EE:FF"),
            Some(("aa:bb:cc:dd:ee:ff".into(), "192.168.173.81".into()))
        );
        assert_eq!(parse_lease(data, "11:22:33:44:55:66"), None);
        assert_eq!(
            parse_lease(data, ""),
            Some(("aa:bb:cc:dd:ee:ff".into(), "192.168.173.81".into()))
        );
    }

    #[test]
    fn parses_dhcp_server_identifier() {
        assert_eq!(
            parse_dhcp_server("dhcp_server_identifier='192.168.173.1'\n"),
            Some("192.168.173.1".into())
        );
        assert_eq!(parse_dhcp_server("nope"), None);
    }

    #[test]
    fn parses_client_inet_address() {
        let out = "3: p2p-wlp12s0-0    inet 192.168.49.241/24 brd 192.168.49.255 scope global p2p-wlp12s0-0\n";
        assert_eq!(parse_inet_addr(out), Some("192.168.49.241".into()));
        assert_eq!(
            parse_inet_addr("3: p2p-wlp12s0-0    inet6 fe80::1/64"),
            None
        );
    }

    #[test]
    fn infers_p2p_go_gateway() {
        assert_eq!(gateway_ip("192.168.49.241"), Some("192.168.49.1".into()));
        assert_eq!(gateway_ip("192.168.173.80"), Some("192.168.173.1".into()));
        assert_eq!(gateway_ip("not-an-ip"), None);
        assert_eq!(gateway_ip("192.168.49"), None);
    }

    #[test]
    fn parses_negotiation_numbers() {
        let ev = "P2P-GO-NEG-REQUEST aa:bb go_intent=7 dev_passwd_id=4";
        assert_eq!(parse_number(ev, "go_intent=(\\d+)"), Some(7));
        assert_eq!(parse_number(ev, "dev_passwd_id=(\\d+)"), Some(4));
        assert_eq!(parse_number("nothing", "go_intent=(\\d+)"), None);
    }

    #[test]
    fn recognizes_eight_digit_pins() {
        assert!(is_eight_digits("12345678"));
        assert!(!is_eight_digits("1234567"));
        assert!(!is_eight_digits("1234567x"));
    }

    #[test]
    fn default_peer_uses_wfd_port() {
        assert_eq!(Peer::default().port, WFD_PORT);
    }

    #[test]
    fn timer_actions_are_addressable() {
        let action = TimerAction::StartNegotiation("aa:bb".into());
        assert!(matches!(action, TimerAction::StartNegotiation(_)));
    }

    #[test]
    fn sink_go_intent_avoids_android_intent_15_tie() {
        const { assert!(SINK_GO_INTENT < 15) };
    }

    #[test]
    fn parses_invitation_peer_address() {
        let ev = "P2P-INVITATION-RECEIVED sa=B6:6D:DC:F1:81:37 go_dev_addr=b6:6d:dc:f1:81:37 unknown-network";
        assert_eq!(
            parse_mac_field(ev, "go_dev_addr").as_deref(),
            Some("b6:6d:dc:f1:81:37")
        );
        assert_eq!(
            parse_mac_field(ev, "sa").as_deref(),
            Some("B6:6D:DC:F1:81:37")
        );
        assert_eq!(parse_mac_field(ev, "bssid"), None);
        assert_eq!(parse_mac_field("P2P-CONNECT", "sa"), None);
    }

    #[test]
    fn first_line_strips_extra_lines() {
        assert_eq!(first_line("OK\nFAIL"), "OK");
        assert_eq!(first_line("OK"), "OK");
    }
}
