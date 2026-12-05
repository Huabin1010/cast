use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::{Duration, Instant};

use cast_core::logbus::LogBus;

use crate::process::{Child, Event};

pub const WFD_RTP_PORT_DEFAULT: u16 = 1028;

pub fn wfd_rtp_port() -> u16 {
    std::env::var("CAST_WFD_RTP_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .filter(|p| *p > 0)
        .unwrap_or(WFD_RTP_PORT_DEFAULT)
}

pub fn wfd_param(key: &str) -> Option<&'static str> {
    Some(match key {
        "wfd_video_formats" => "00 00 02 10 0001ffff 3fffffff 00000fff 00 0000 0000 00 none none",
        "wfd_audio_codecs" => "AAC 00000001 00, LPCM 00000002 00",
        "wfd_3d_video_formats" => "none",
        "wfd_content_protection" => "none",
        "wfd_display_edid" => "none",
        "wfd_coupled_sink" => "none",
        "wfd_connector_type" => "05",
        "wfd_uibc_capability" => "none",
        "wfd_standby_resume_capability" => "none",
        "wfd_idr_request_capability" => "1",
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub first: String,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

impl Message {
    pub fn cseq(&self) -> String {
        self.headers
            .get("cseq")
            .cloned()
            .unwrap_or_else(|| "0".into())
    }

    pub fn status_code(&self) -> u32 {
        self.first
            .split_whitespace()
            .nth(1)
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }

    pub fn method(&self) -> &str {
        self.first.split_whitespace().next().unwrap_or("")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RtspError {
    #[error("rtsp read timeout")]
    Timeout,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub struct RtspConn {
    conn: TcpStream,
    buf: Vec<u8>,
    cseq: u32,
    log: Arc<LogBus>,
}

impl RtspConn {
    pub fn new(conn: TcpStream, log: Arc<LogBus>) -> Self {
        Self {
            conn,
            buf: Vec::new(),
            cseq: 0,
            log,
        }
    }

    pub fn read(&mut self, timeout: Duration) -> Result<Message, RtspError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(end) = index_header_end(&self.buf) {
                let header_text = String::from_utf8_lossy(&self.buf[..end]).to_string();
                let headers = parse_headers(&header_text);
                let n: usize = headers
                    .get("content-length")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                if self.buf.len() >= end + 4 + n {
                    let body = String::from_utf8_lossy(&self.buf[end + 4..end + 4 + n]).to_string();
                    self.buf.drain(..end + 4 + n);
                    let first = header_text.lines().next().unwrap_or("").trim().to_string();
                    return Ok(Message {
                        first,
                        headers,
                        body,
                    });
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(RtspError::Timeout);
            }
            self.conn.set_read_timeout(Some(remaining))?;
            let mut tmp = [0u8; 65536];
            match self.conn.read(&mut tmp) {
                Ok(0) => {
                    return Err(RtspError::Io(std::io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "rtsp connection closed",
                    )));
                }
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return Err(RtspError::Timeout);
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(RtspError::Io(err)),
            }
        }
    }

    pub fn send(
        &mut self,
        first: &str,
        headers: &BTreeMap<String, String>,
        body: &str,
    ) -> Result<(), RtspError> {
        let mut out = String::new();
        out.push_str(first);
        out.push_str("\r\n");
        for (k, v) in headers {
            out.push_str(k);
            out.push_str(": ");
            out.push_str(v);
            out.push_str("\r\n");
        }
        if !body.is_empty() {
            out.push_str("Content-Type: text/parameters\r\n");
            out.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        out.push_str("\r\n");
        out.push_str(body);
        self.log.log("miracast", &format!("<< {first}"));
        self.conn.set_write_timeout(Some(Duration::from_secs(5)))?;
        self.conn.write_all(out.as_bytes())?;
        Ok(())
    }

    pub fn reply(
        &mut self,
        cseq: &str,
        headers: Option<&BTreeMap<String, String>>,
        body: &str,
    ) -> Result<(), RtspError> {
        let mut h = BTreeMap::new();
        h.insert("CSeq".into(), cseq.to_string());
        if let Some(extra) = headers {
            for (k, v) in extra {
                h.insert(k.clone(), v.clone());
            }
        }
        self.send("RTSP/1.0 200 OK", &h, body)
    }

    pub fn request(
        &mut self,
        method: &str,
        url: &str,
        headers: Option<&BTreeMap<String, String>>,
        body: &str,
    ) -> Result<String, RtspError> {
        self.cseq += 1;
        let cseq = self.cseq.to_string();
        let mut h = BTreeMap::new();
        h.insert("CSeq".into(), cseq.clone());
        if let Some(extra) = headers {
            for (k, v) in extra {
                h.insert(k.clone(), v.clone());
            }
        }
        self.send(&format!("{method} {url} RTSP/1.0"), &h, body)?;
        Ok(cseq)
    }
}

pub fn index_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

pub fn parse_headers(header_text: &str) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    for line in header_text.lines().skip(1) {
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    headers
}

pub fn parse_params(body: &str) -> BTreeMap<String, String> {
    let mut params = BTreeMap::new();
    for line in body.split('\n') {
        if let Some((key, value)) = line.split_once(':') {
            params.insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    params
}

pub fn get_parameter_reply(body: &str, rtp_port: u16) -> String {
    let asked: Vec<&str> = body
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let mut out = String::new();
    for key in asked {
        if key == "wfd_client_rtp_ports" {
            out.push_str(&format!(
                "wfd_client_rtp_ports: RTP/AVP/UDP;unicast {rtp_port} 0 mode=play\r\n"
            ));
        } else if let Some(value) = wfd_param(key) {
            out.push_str(key);
            out.push_str(": ");
            out.push_str(value);
            out.push_str("\r\n");
        }
    }
    out
}

pub trait SessionHost: Send + Sync {
    fn session_playing(&self, session: &Arc<Session>);
    fn session_ended(&self, session: &Arc<Session>);
}

pub struct Session {
    pub ip: String,
    pub port: u16,
    host: Weak<dyn SessionHost>,
    log: Arc<LogBus>,
    fullscreen: bool,
    debug_overlay: bool,
    event_tx: mpsc::Sender<Event>,
    stop_flag: AtomicBool,
    playing: AtomicBool,
    conn: Mutex<Option<TcpStream>>,
    player: Mutex<Option<Child>>,
}

impl Session {
    pub fn new(
        ip: &str,
        port: u16,
        host: Weak<dyn SessionHost>,
        log: Arc<LogBus>,
        fullscreen: bool,
        debug_overlay: bool,
        event_tx: mpsc::Sender<Event>,
    ) -> Arc<Self> {
        Arc::new(Self {
            ip: ip.to_string(),
            port,
            host,
            log,
            fullscreen,
            debug_overlay,
            event_tx,
            stop_flag: AtomicBool::new(false),
            playing: AtomicBool::new(false),
            conn: Mutex::new(None),
            player: Mutex::new(None),
        })
    }

    pub fn start(self: &Arc<Self>) {
        let this = self.clone();
        std::thread::Builder::new()
            .name(format!("miracast-{}", self.ip))
            .spawn(move || this.run())
            .ok();
    }

    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Ok(conn) = self.conn.lock()
            && let Some(conn) = conn.as_ref()
        {
            let _ = conn.shutdown(Shutdown::Both);
        }
        if let Ok(player) = self.player.lock()
            && let Some(player) = player.as_ref()
        {
            player.stop();
        }
    }

    pub fn alive(&self) -> bool {
        !self.stop_flag.load(Ordering::SeqCst)
    }

    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::SeqCst)
    }

    fn connect(&self) -> Result<TcpStream, String> {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut last_err = String::new();
        while !self.stop_flag.load(Ordering::SeqCst) {
            let addr: SocketAddr = format!("{}:{}", self.ip, self.port)
                .parse()
                .map_err(|err| format!("无效的投屏源地址: {err}"))?;
            match TcpStream::connect_timeout(&addr, Duration::from_secs(3)) {
                Ok(conn) => {
                    let _ = conn.set_nodelay(true);
                    return Ok(conn);
                }
                Err(err) => last_err = err.to_string(),
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        if self.stop_flag.load(Ordering::SeqCst) {
            Err("已取消".into())
        } else {
            Err(format!("连不上 {}:{}: {last_err}", self.ip, self.port))
        }
    }

    fn session_header(session: &str) -> Option<BTreeMap<String, String>> {
        if session.is_empty() {
            None
        } else {
            let mut h = BTreeMap::new();
            h.insert("Session".into(), session.to_string());
            Some(h)
        }
    }

    fn run(self: Arc<Self>) {
        let result = self.run_inner();
        if let Err(err) = &result {
            self.log.log("miracast", &format!("会话结束: {err}"));
        }
        if let Ok(player) = self.player.lock()
            && let Some(player) = player.as_ref()
        {
            player.stop();
        }
        let host = self.host.upgrade();
        if let Some(host) = host {
            host.session_ended(&self);
        }
    }

    fn run_inner(self: &Arc<Self>) -> Result<(), String> {
        let conn = self.connect()?;
        let read_conn = conn.try_clone().map_err(|err| err.to_string())?;
        {
            let mut slot = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some(conn);
        }
        self.log.log(
            "miracast",
            &format!("已连上手机 RTSP {}:{}", self.ip, self.port),
        );
        let mut rtsp = RtspConn::new(read_conn, self.log.clone());
        let mut url = format!("rtsp://{}/wfd1.0/streamid=0", self.ip);
        let mut session_id = String::new();
        let mut pending: BTreeMap<String, String> = BTreeMap::new();
        let mut sent_m2 = false;
        let mut torn = false;
        let mut last_rx = Instant::now();
        let mut idr_at: Vec<Instant> = Vec::new();

        while !self.stop_flag.load(Ordering::SeqCst) {
            if let Ok(player) = self.player.lock()
                && let Some(player) = player.as_ref()
                && !player.is_alive()
            {
                self.log.log("miracast", "播放窗口已关闭");
                break;
            }
            if !idr_at.is_empty() && Instant::now() >= idr_at[0] {
                idr_at.remove(0);
                let headers = Self::session_header(&session_id);
                match rtsp.request(
                    "SET_PARAMETER",
                    &url,
                    headers.as_ref(),
                    "wfd_idr_request\r\n",
                ) {
                    Ok(cseq) => {
                        pending.insert(cseq, "IDR".into());
                    }
                    Err(_) => break,
                }
            }

            let msg = match rtsp.read(Duration::from_millis(500)) {
                Ok(msg) => msg,
                Err(RtspError::Timeout) => {
                    if last_rx.elapsed() > Duration::from_secs(75) {
                        self.log.log("miracast", "手机长时间没响应");
                        break;
                    }
                    continue;
                }
                Err(err) => return Err(err.to_string()),
            };
            last_rx = Instant::now();
            self.log.log("miracast", &format!(">> {}", msg.first));

            if msg.first.starts_with("RTSP/") {
                let code = msg.status_code();
                let method = pending.remove(&msg.cseq()).unwrap_or_default();
                match method.as_str() {
                    "SETUP" => {
                        if code != 200 {
                            return Err(format!("SETUP 失败 {code}"));
                        }
                        session_id = msg
                            .headers
                            .get("session")
                            .map(|v| v.split(';').next().unwrap_or("").trim().to_string())
                            .unwrap_or_default();
                        let exe = std::env::current_exe()
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|_| "cast-hub".into());
                        let player = Child::new(
                            "miracast-player",
                            vec![
                                exe,
                                "wfd-play".into(),
                                wfd_rtp_port().to_string(),
                                if self.fullscreen {
                                    "fullscreen".into()
                                } else {
                                    "window".into()
                                },
                                if self.debug_overlay {
                                    "overlay".into()
                                } else {
                                    "no-overlay".into()
                                },
                            ],
                            self.event_tx.clone(),
                            self.log.clone(),
                        );
                        let log = self.log.clone();
                        player.set_on_line(move |line| log.log("miracast-player", line));
                        if !player.start() {
                            return Err("播放窗口启动失败".into());
                        }
                        *self.player.lock().unwrap_or_else(|e| e.into_inner()) = Some(player);
                        let headers = Self::session_header(&session_id);
                        if let Ok(cseq) = rtsp.request("PLAY", &url, headers.as_ref(), "") {
                            pending.insert(cseq, "PLAY".into());
                        }
                    }
                    "PLAY" => {
                        if code == 200 && !self.playing.swap(true, Ordering::SeqCst) {
                            if let Some(host) = self.host.upgrade() {
                                host.session_playing(self);
                            }
                            let now = Instant::now();
                            idr_at =
                                vec![now + Duration::from_secs(1), now + Duration::from_secs(3)];
                        }
                    }
                    "TEARDOWN" => torn = true,
                    _ => {}
                }
                if torn {
                    break;
                }
                continue;
            }

            let cseq = msg.cseq();
            match msg.method() {
                "OPTIONS" => {
                    let mut h = BTreeMap::new();
                    h.insert(
                        "Public".into(),
                        "org.wfa.wfd1.0, GET_PARAMETER, SET_PARAMETER".into(),
                    );
                    let _ = rtsp.reply(&cseq, Some(&h), "");
                    if !sent_m2 {
                        sent_m2 = true;
                        let mut h = BTreeMap::new();
                        h.insert("Require".into(), "org.wfa.wfd1.0".into());
                        if let Ok(cseq) = rtsp.request("OPTIONS", "*", Some(&h), "") {
                            pending.insert(cseq, "OPTIONS".into());
                        }
                    }
                }
                "GET_PARAMETER" => {
                    let body = get_parameter_reply(&msg.body, wfd_rtp_port());
                    let headers = Self::session_header(&session_id);
                    let _ = rtsp.reply(
                        &cseq,
                        if body.is_empty() {
                            headers.as_ref()
                        } else {
                            None
                        },
                        &body,
                    );
                }
                "SET_PARAMETER" => {
                    let headers = Self::session_header(&session_id);
                    let _ = rtsp.reply(&cseq, headers.as_ref(), "");
                    let params = parse_params(&msg.body);
                    if let Some(v) = params.get("wfd_presentation_url")
                        && let Some(first) = v.split_whitespace().next()
                    {
                        url = first.to_string();
                    }
                    if let Some(v) = params.get("wfd_video_formats") {
                        self.log
                            .log("miracast", &format!("手机选择 wfd_video_formats: {v}"));
                    }
                    if let Some(v) = params.get("wfd_audio_codecs") {
                        self.log
                            .log("miracast", &format!("手机选择 wfd_audio_codecs: {v}"));
                    }
                    let trigger = params
                        .get("wfd_trigger_method")
                        .map(|v| v.to_ascii_uppercase())
                        .unwrap_or_default();
                    match trigger.as_str() {
                        "SETUP" => {
                            let mut h = BTreeMap::new();
                            h.insert(
                                "Transport".into(),
                                format!("RTP/AVP/UDP;unicast;client_port={}", wfd_rtp_port()),
                            );
                            if let Ok(cseq) = rtsp.request("SETUP", &url, Some(&h), "") {
                                pending.insert(cseq, "SETUP".into());
                            }
                        }
                        "TEARDOWN" => {
                            let headers = Self::session_header(&session_id);
                            if let Ok(cseq) = rtsp.request("TEARDOWN", &url, headers.as_ref(), "") {
                                pending.insert(cseq, "TEARDOWN".into());
                            }
                        }
                        "PLAY" | "PAUSE" => {
                            let headers = Self::session_header(&session_id);
                            if let Ok(cseq) = rtsp.request(&trigger, &url, headers.as_ref(), "") {
                                pending.insert(cseq, trigger);
                            }
                        }
                        _ => {}
                    }
                }
                _ => {
                    let headers = Self::session_header(&session_id);
                    let _ = rtsp.reply(&cseq, headers.as_ref(), "");
                }
            }
        }

        if !session_id.is_empty() && !torn && !self.stop_flag.load(Ordering::SeqCst) {
            let headers = Self::session_header(&session_id);
            let _ = rtsp.request("TEARDOWN", &url, headers.as_ref(), "");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn logger() -> Arc<LogBus> {
        Arc::new(LogBus::new(30, None))
    }

    #[test]
    fn header_end_and_parse_headers_are_case_insensitive() {
        let data = b"RTSP/1.0 200 OK\r\nCSeq: 2\r\nSession: abc;timeout=60\r\n\r\nbody";
        assert_eq!(index_header_end(data), Some(49));
        let text = std::str::from_utf8(&data[..49]).unwrap();
        let h = parse_headers(text);
        assert_eq!(h["cseq"], "2");
        assert_eq!(h["session"], "abc;timeout=60");
        assert_eq!(index_header_end(b"none"), None);
    }

    #[test]
    fn parse_params_and_wfd_parameter_reply() {
        let params = parse_params(
            "wfd_presentation_url: rtsp://1.2.3.4/wfd1.0/streamid=0 none\r\nWFD_TRIGGER_METHOD: SETUP\r\n",
        );
        assert_eq!(params["wfd_trigger_method"], "SETUP");
        assert_eq!(
            params["wfd_presentation_url"],
            "rtsp://1.2.3.4/wfd1.0/streamid=0 none"
        );

        let reply = get_parameter_reply(
            "wfd_client_rtp_ports\r\nwfd_video_formats\r\nwfd_unknown\r\n",
            1028,
        );
        assert!(reply.contains("unicast 1028 0 mode=play"));
        assert!(reply.contains("wfd_video_formats: 00 00 02 10"));
        assert!(!reply.contains("wfd_unknown"));
        assert_eq!(get_parameter_reply("", 1028), "");
    }

    #[test]
    fn wfd_rtp_port_env_and_default() {
        unsafe {
            std::env::remove_var("CAST_WFD_RTP_PORT");
        }
        assert_eq!(wfd_rtp_port(), 1028);
        unsafe {
            std::env::set_var("CAST_WFD_RTP_PORT", "5004");
        }
        assert_eq!(wfd_rtp_port(), 5004);
        unsafe {
            std::env::set_var("CAST_WFD_RTP_PORT", "0");
        }
        assert_eq!(wfd_rtp_port(), 1028);
        unsafe {
            std::env::remove_var("CAST_WFD_RTP_PORT");
        }
    }

    #[test]
    fn rtsp_read_handles_fragmented_message_with_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let data = b"RTSP/1.0 200 OK\r\nCSeq: 9\r\nContent-Length: 5\r\n\r\nhello";
            for chunk in data.chunks(7) {
                conn.write_all(chunk).unwrap();
                conn.flush().unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let conn = TcpStream::connect(addr).unwrap();
        let mut rtsp = RtspConn::new(conn, logger());
        let msg = rtsp.read(Duration::from_secs(2)).unwrap();
        assert_eq!(msg.first, "RTSP/1.0 200 OK");
        assert_eq!(msg.status_code(), 200);
        assert_eq!(msg.cseq(), "9");
        assert_eq!(msg.body, "hello");
        handle.join().unwrap();
    }

    #[test]
    fn rtsp_send_and_request_write_protocol() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut data = Vec::new();
            let mut buf = [0u8; 4096];
            while !data.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = conn.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&buf[..n]);
            }
            String::from_utf8(data).unwrap()
        });
        let conn = TcpStream::connect(addr).unwrap();
        let mut rtsp = RtspConn::new(conn, logger());
        let mut h = BTreeMap::new();
        h.insert("Transport".into(), "RTP/AVP/UDP".into());
        let cseq = rtsp
            .request("SETUP", "rtsp://x/y", Some(&h), "body")
            .unwrap();
        assert_eq!(cseq, "1");
        let text = handle.join().unwrap();
        assert!(text.starts_with("SETUP rtsp://x/y RTSP/1.0\r\n"));
        assert!(text.contains("CSeq: 1\r\n"));
        assert!(text.contains("Transport: RTP/AVP/UDP\r\n"));
        assert!(text.contains("Content-Type: text/parameters\r\n"));
        assert!(text.contains("Content-Length: 4\r\n"));
        assert!(text.ends_with("\r\n\r\nbody"));
    }

    #[test]
    fn rtsp_read_timeout_is_reported() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (conn, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_millis(400));
            drop(conn);
        });
        let conn = TcpStream::connect(addr).unwrap();
        let mut rtsp = RtspConn::new(conn, logger());
        assert!(matches!(
            rtsp.read(Duration::from_millis(100)),
            Err(RtspError::Timeout)
        ));
        handle.join().unwrap();
    }
}
