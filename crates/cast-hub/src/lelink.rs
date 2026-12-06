use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use cast_core::{
    config::{LELINK, LelinkQuality},
    logbus::LogBus,
};
use gio::glib::{Variant, variant::ObjectPath};
use openssl::{
    hash::MessageDigest,
    symm::{Cipher, Crypter, Mode},
};
use socket2::{Domain, Protocol, Socket, Type};

use crate::player::MirrorPlayer;

mod audio;
use audio::{AudioGate, AudioSession};

const CONTROL: u16 = 52266;
const MIRROR: u16 = 7100;
const MAX_CONTROL: usize = 32 * 1024;
const MAX_FRAME: usize = 4 * 1024 * 1024;
const SESSION_TIMEOUT: Duration = Duration::from_secs(30);
const PLAYER_POLL_INTERVAL: Duration = Duration::from_millis(50);

fn stream_info(quality: LelinkQuality) -> Vec<u8> {
    let (width, height) = match quality {
        LelinkQuality::P720 => (1280, 720),
        LelinkQuality::P1080 => (1920, 1080),
        LelinkQuality::P1440 => (2560, 1440),
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>width</key><integer>{width}</integer><key>height</key><integer>{height}</integer>
<key>refreshRate</key><real>0.0166666667</real>
<key>overscanned</key><false/><key>version</key><string>150.33</string>
</dict></plist>"#
    )
    .into_bytes()
}

pub(crate) struct Lelink {
    enabled: bool,
    suspended: bool,
    name: String,
    options: Arc<Options>,
    log: Arc<LogBus>,
    worker: Option<(Arc<WorkerState>, JoinHandle<()>)>,
    retry_at: Instant,
}

#[derive(Default)]
struct Options {
    fullscreen: AtomicBool,
    overlay: AtomicBool,
    quality: Mutex<LelinkQuality>,
}

#[derive(Default)]
struct WorkerState {
    stop: AtomicBool,
    ready: AtomicBool,
    active: AtomicBool,
}

impl Lelink {
    pub(crate) fn new(
        log: Arc<LogBus>,
        name: &str,
        enabled: bool,
        fullscreen: bool,
        overlay: bool,
        quality: LelinkQuality,
    ) -> Self {
        Self {
            enabled,
            suspended: false,
            name: name.into(),
            log,
            options: Arc::new(Options {
                fullscreen: fullscreen.into(),
                overlay: overlay.into(),
                quality: Mutex::new(quality),
            }),
            worker: None,
            retry_at: Instant::now(),
        }
    }

    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if enabled {
            self.retry_at = Instant::now();
        } else {
            self.stop();
        }
    }

    pub(crate) fn set_suspended(&mut self, suspended: bool) {
        self.suspended = suspended;
        if suspended {
            self.stop();
        } else {
            self.retry_at = Instant::now();
        }
    }

    pub(crate) fn set_name(&mut self, name: &str) {
        if self.name != name {
            self.name = name.into();
            self.stop();
            self.retry_at = Instant::now();
        }
    }

    pub(crate) fn set_fullscreen(&self, value: bool) {
        self.options.fullscreen.store(value, Relaxed);
    }
    pub(crate) fn set_debug_overlay(&self, value: bool) {
        self.options.overlay.store(value, Relaxed);
    }

    pub(crate) fn set_quality(&self, quality: LelinkQuality) {
        *self
            .options
            .quality
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = quality;
    }

    pub(crate) fn active(&self) -> bool {
        self.enabled
            && !self.suspended
            && self
                .worker
                .as_ref()
                .is_some_and(|(state, _)| !state.stop.load(Relaxed) && state.active.load(Relaxed))
    }

    pub(crate) fn status(&self) -> (String, bool) {
        let status = if !self.enabled {
            "disabled"
        } else if self.suspended {
            "suspended"
        } else if self.active() {
            "casting"
        } else if self
            .worker
            .as_ref()
            .is_some_and(|(s, _)| s.ready.load(Relaxed) && !s.stop.load(Relaxed))
        {
            "waiting"
        } else {
            "starting"
        };
        (status.into(), self.enabled)
    }

    pub(crate) fn supervise(&mut self, now: Instant) {
        if self
            .worker
            .as_ref()
            .is_some_and(|(_, worker)| worker.is_finished())
        {
            self.shutdown();
        }
        if !self.enabled || self.suspended || self.worker.is_some() || now < self.retry_at {
            return;
        }
        self.retry_at = now + Duration::from_secs(5);
        let state = Arc::new(WorkerState::default());
        let ctx = Arc::new(Server::new(
            self.name.clone(),
            state.clone(),
            self.options.clone(),
            self.log.clone(),
        ));
        match thread::Builder::new()
            .name("lelink-listener".into())
            .spawn(move || {
                if let Err(err) = ctx.run() {
                    ctx.log.log(LELINK, &format!("模拟电视接收端: {err:#}"));
                }
            }) {
            Ok(worker) => self.worker = Some((state, worker)),
            Err(err) => self.log.log(LELINK, &format!("创建接收线程失败: {err}")),
        }
    }

    pub(crate) fn stop(&self) {
        if let Some((state, _)) = &self.worker {
            state.stop.store(true, Relaxed);
        }
    }

    pub(crate) fn shutdown(&mut self) {
        self.stop();
        if let Some((_, worker)) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for Lelink {
    fn drop(&mut self) {
        self.shutdown();
    }
}

type Peer = (Ipv4Addr, Ipv4Addr);
type Params = (Instant, FrameCipher);

struct VideoStream {
    peer: Peer,
    socket: TcpStream,
    decoded: bool,
}

#[derive(Default)]
struct Media {
    video: Option<VideoStream>,
    audio: HashMap<Peer, Arc<AudioGate>>,
}

struct Server {
    state: Arc<WorkerState>,
    options: Arc<Options>,
    log: Arc<LogBus>,
    name: String,
    params: Mutex<HashMap<Peer, Params>>,
    media: Mutex<Media>,
}

impl Server {
    fn new(name: String, state: Arc<WorkerState>, options: Arc<Options>, log: Arc<LogBus>) -> Self {
        Self {
            state,
            options,
            log,
            name: service_name(&name).into(),
            params: Mutex::default(),
            media: Mutex::default(),
        }
    }

    fn run(self: &Arc<Self>) -> Result<()> {
        let networks = networks()?;
        ensure!(!networks.is_empty(), "未检测到可用的局域网 IPv4 地址");
        let serving: Vec<_> = networks
            .iter()
            .map(|net| Ok((net, listen(net.ip, CONTROL)?, listen(net.ip, MIRROR)?)))
            .collect::<Result<_>>()?;
        if self.state.stop.load(Relaxed) {
            return Ok(());
        }
        let advert = Advertisement::new(&self.name, &networks)?;
        self.state.ready.store(true, Relaxed);
        self.log.log(
            LELINK,
            &format!("模拟电视已广播，监听 TCP {CONTROL} / {MIRROR}"),
        );
        let mut clients: Vec<(TcpStream, JoinHandle<()>)> = Vec::new();
        let result = self.accept(&advert, &serving, &mut clients);
        self.state.ready.store(false, Relaxed);
        drop(advert);
        for (socket, _) in &clients {
            let _ = socket.shutdown(Shutdown::Both);
        }
        for (_, client) in clients {
            let _ = client.join();
        }
        result
    }

    fn accept(
        self: &Arc<Self>,
        advert: &Advertisement,
        serving: &[(&Network, TcpListener, TcpListener)],
        clients: &mut Vec<(TcpStream, JoinHandle<()>)>,
    ) -> Result<()> {
        let mut next_check = Instant::now() + Duration::from_secs(5);
        while !self.state.stop.load(Relaxed) {
            clients.retain(|(_, client)| !client.is_finished());
            for (net, control, mirror) in serving {
                for (listener, is_mirror) in [(control, false), (mirror, true)] {
                    let (socket, addr) = match listener.accept() {
                        Ok(pair) => pair,
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(err) => return Err(err.into()),
                    };
                    let SocketAddr::V4(addr) = addr else {
                        continue;
                    };
                    if clients.len() >= 12 || !net.contains(*addr.ip()) {
                        continue;
                    }
                    let peer = (net.ip, *addr.ip());
                    let control_socket = socket.try_clone()?;
                    let server = self.clone();
                    let client =
                        thread::Builder::new()
                            .name("lelink-client".into())
                            .spawn(move || {
                                let _ = server.client(socket, peer, is_mirror);
                            })?;
                    clients.push((control_socket, client));
                }
            }
            if Instant::now() >= next_check {
                advert.check()?;
                if !self.state.active.load(Relaxed)
                    && networks()?
                        .iter()
                        .ne(serving.iter().map(|(net, _, _)| *net))
                {
                    break;
                }
                next_check = Instant::now() + Duration::from_secs(5);
            }
            thread::sleep(Duration::from_millis(25));
        }
        Ok(())
    }

    fn client(&self, socket: TcpStream, peer: Peer, is_mirror: bool) -> Result<()> {
        socket.set_write_timeout(Some(Duration::from_secs(2)))?;
        let mut reader = BufReader::new(socket);
        let mut idle = Duration::from_secs(3);
        let mut announced_audio = false;
        let mut audio: Option<AudioLease<'_>> = None;
        while !self.state.stop.load(Relaxed) {
            reader.get_ref().set_read_timeout(Some(idle))?;
            match reader.fill_buf() {
                Ok([]) => break,
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) && audio
                        .as_ref()
                        .is_some_and(|lease| lease.session.gate.video_ready()) =>
                {
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
            let mut wire = RequestReader {
                reader: &mut reader,
                deadline: Instant::now() + Duration::from_secs(5),
            };
            let req = Request::read(&mut wire)?;
            let mut body = vec![0; req.content_length];
            wire.read_exact(&mut body)?;
            if req.rtsp {
                idle = Duration::from_secs(120);
            }
            let endpoint = req.path.split('?').next().unwrap_or_default();
            let mut headers = String::new();
            let (status, content_type, payload) = match (req.method.as_str(), endpoint, req.rtsp) {
                ("GET", "/server-info", _) => (
                    "200 OK",
                    "application/json",
                    serde_json::to_vec(
                        &serde_json::json!({"name": self.name, "leLinkTxt": fields(&self.name)}),
                    )?,
                ),
                ("GET", "/stream.xml", false) if is_mirror => {
                    let Some(time) = req
                        .headers
                        .get("stream-time")
                        .filter(|s| !s.is_empty() && s.len() <= 128)
                    else {
                        return req.reply(reader.get_mut(), "400 Bad Request", "", "", &[]);
                    };
                    let Some(agent) = req
                        .headers
                        .get("user-agent")
                        .filter(|v| v.as_str() == "Happycast/1.0")
                    else {
                        return req.reply(reader.get_mut(), "400 Bad Request", "", "", &[]);
                    };
                    let mut pending = self.params.lock().unwrap();
                    pending.retain(|_, (since, _)| since.elapsed() < SESSION_TIMEOUT);
                    if pending.len() >= 32 && !pending.contains_key(&peer) {
                        return req.reply(reader.get_mut(), "503 Service Unavailable", "", "", &[]);
                    }
                    pending.insert(peer, (Instant::now(), FrameCipher::new(agent, time)?));
                    let quality = *self
                        .options
                        .quality
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    ("200 OK", "text/x-apple-plist+xml", stream_info(quality))
                }
                ("POST", "/stream", false) if is_mirror => {
                    let cipher = self
                        .params
                        .lock()
                        .unwrap()
                        .remove(&peer)
                        .filter(|(since, _)| since.elapsed() < SESSION_TIMEOUT)
                        .map(|(_, cipher)| cipher);
                    let Some(cipher) = cipher else {
                        return req.reply(reader.get_mut(), "409 Conflict", "", "", &[]);
                    };
                    {
                        let mut media = self.media.lock().unwrap();
                        if media.video.is_some() {
                            drop(media);
                            return req.reply(
                                reader.get_mut(),
                                "503 Service Unavailable",
                                "",
                                "",
                                &[],
                            );
                        }
                        media.video = Some(VideoStream {
                            peer,
                            socket: reader.get_ref().try_clone()?,
                            decoded: false,
                        });
                    }
                    let _lease = StreamLease(self);
                    req.reply(reader.get_mut(), "200 OK", "", "", &[])?;
                    if let Err(err) = self.play(&mut reader, cipher)
                        && !self.state.stop.load(Relaxed)
                        && !err.downcast_ref::<io::Error>().is_some_and(|e| {
                            matches!(
                                e.kind(),
                                io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
                            )
                        })
                    {
                        self.log.log(LELINK, &format!("镜像流结束: {err:#}"));
                    }
                    return Ok(());
                }
                ("TEARDOWN", _, true) => {
                    let media = self.media.lock().unwrap();
                    let owns_audio = match (audio.as_ref(), media.audio.get(&peer)) {
                        (Some(lease), Some(gate)) => Arc::ptr_eq(gate, &lease.session.gate),
                        (None, None) => true,
                        _ => false,
                    };
                    if owns_audio {
                        if let Some(video) = media.video.as_ref().filter(|video| video.peer == peer)
                        {
                            let _ = video.socket.shutdown(Shutdown::Both);
                        }
                        self.params.lock().unwrap().remove(&peer);
                    }
                    drop(media);
                    return req.reply(reader.get_mut(), "200 OK", "", "", &[]);
                }
                ("ANNOUNCE", _, true) => {
                    audio = None;
                    announced_audio = audio::supports_sdp(&body);
                    ("200 OK", "", Vec::new())
                }
                ("SETUP", _, true) => {
                    let use_udp = req.headers.get("transport").is_some_and(|value| {
                        value
                            .split(';')
                            .next()
                            .is_some_and(|mode| mode.trim().eq_ignore_ascii_case("RTP/AVP/UDP"))
                    });
                    audio = None;
                    match AudioLease::new(self, peer, announced_audio && use_udp) {
                        Ok(lease) => {
                            headers = format!(
                                "Transport: RTP/AVP/UDP;unicast;mode=record;server_port={}\r\nSession: 1\r\n",
                                lease.session.port
                            );
                            audio = Some(lease);
                            ("200 OK", "", Vec::new())
                        }
                        Err(err) => {
                            self.log
                                .log(LELINK, &format!("协商模拟电视音频失败: {err:#}"));
                            ("503 Service Unavailable", "", Vec::new())
                        }
                    }
                }
                ("RECORD", _, true) => {
                    if let Some(lease) = &audio {
                        lease.session.gate.record();
                    }
                    ("200 OK", "", Vec::new())
                }
                ("OPTIONS", _, true) => {
                    headers.push_str("Public: OPTIONS, ANNOUNCE, SETUP, RECORD, GET_PARAMETER, SET_PARAMETER, TEARDOWN\r\n");
                    ("200 OK", "", Vec::new())
                }
                ("GET_PARAMETER", _, true) => (
                    "200 OK",
                    "text/parameters",
                    b"volume: 0.000000\r\n".to_vec(),
                ),
                ("GET", "/stream", true) => (
                    "200 OK",
                    "application/json",
                    serde_json::to_vec(
                        &serde_json::json!({"name": self.name, "leLinkTxt": fields(&self.name)}),
                    )?,
                ),
                ("SET_PARAMETER", _, true) => ("200 OK", "", Vec::new()),
                _ => ("404 Not Found", "", Vec::new()),
            };
            req.reply(reader.get_mut(), status, content_type, &headers, &payload)?;
        }
        Ok(())
    }

    fn play(&self, reader: &mut BufReader<TcpStream>, mut cipher: FrameCipher) -> Result<()> {
        reader
            .get_ref()
            .set_read_timeout(Some(PLAYER_POLL_INTERVAL))?;
        let mut config = Vec::new();
        let mut player: Option<MirrorPlayer> = None;
        let mut header = [0; 128];
        let mut payload = Vec::new();
        let first_frame_deadline = Instant::now() + SESSION_TIMEOUT;
        while !self.state.stop.load(Relaxed) {
            let tick = || -> Result<()> {
                ensure!(!self.state.stop.load(Relaxed), "接收端已停止");
                if let Some(player) = &player {
                    player.poll()?;
                    if player.decoded() && !self.state.active.load(Relaxed) {
                        let mut media = self.media.lock().unwrap();
                        let video = media.video.as_mut().expect("video stream has a lease");
                        video.decoded = true;
                        let peer = video.peer;
                        if let Some(gate) = media.audio.get(&peer) {
                            gate.set_video_ready();
                        }
                        self.state.active.store(true, Relaxed);
                    }
                }
                ensure!(
                    self.state.active.load(Relaxed) || Instant::now() < first_frame_deadline,
                    "未收到可解码的镜像画面"
                );
                Ok(())
            };
            read_frame_part(reader, &mut header, tick)?;
            let size = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
            ensure!(size <= MAX_FRAME, "镜像包超出大小限制");
            payload.resize(size, 0);
            read_frame_part(reader, &mut payload, tick)?;
            match u16::from_le_bytes([header[4], header[5]]) {
                1 => config = avc_config(&payload)?,
                0 if !config.is_empty() || player.is_some() => {
                    let mut frame = Vec::new();
                    let keyframe =
                        append_frame(&mut frame, &payload, &mut cipher, header[127] == 1)?;
                    if player.is_none() && !keyframe {
                        continue;
                    }
                    if player.is_none() {
                        player = Some(MirrorPlayer::new(
                            self.options.fullscreen.load(Relaxed),
                            self.options.overlay.load(Relaxed),
                        )?);
                    }
                    if !config.is_empty() {
                        config.append(&mut frame);
                        frame = std::mem::take(&mut config);
                    }
                    player.as_ref().unwrap().push(frame)?;
                }
                _ => {}
            }
        }
        Ok(())
    }
}

struct AudioLease<'a> {
    server: &'a Server,
    peer: Peer,
    session: AudioSession,
}

impl<'a> AudioLease<'a> {
    fn new(server: &'a Server, peer: Peer, playable: bool) -> Result<Self> {
        let session = AudioSession::new(peer, playable, server.log.clone())?;
        let mut media = server.media.lock().unwrap();
        if let Some(old) = media.audio.insert(peer, session.gate.clone()) {
            old.stop();
        }
        if media
            .video
            .as_ref()
            .is_some_and(|video| video.peer == peer && video.decoded)
        {
            session.gate.set_video_ready();
        }
        Ok(Self {
            server,
            peer,
            session,
        })
    }
}

impl Drop for AudioLease<'_> {
    fn drop(&mut self) {
        let mut media = self.server.media.lock().unwrap();
        self.session.gate.stop();
        if media
            .audio
            .get(&self.peer)
            .is_some_and(|gate| Arc::ptr_eq(gate, &self.session.gate))
        {
            media.audio.remove(&self.peer);
        }
    }
}

struct StreamLease<'a>(&'a Server);

impl Drop for StreamLease<'_> {
    fn drop(&mut self) {
        let mut media = self.0.media.lock().unwrap();
        if let Some(video) = media.video.take()
            && let Some(gate) = media.audio.remove(&video.peer)
        {
            gate.stop();
        }
        self.0.state.active.store(false, Relaxed);
    }
}

fn read_frame_part(
    reader: &mut impl Read,
    mut out: &mut [u8],
    tick: impl Fn() -> Result<()>,
) -> Result<()> {
    let deadline = Instant::now() + SESSION_TIMEOUT;
    while !out.is_empty() {
        tick()?;
        ensure!(Instant::now() < deadline, "镜像数据超时");
        match reader.read(out) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
            Ok(n) => out = &mut out[n..],
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

struct RequestReader<'a> {
    reader: &'a mut BufReader<TcpStream>,
    deadline: Instant,
}

impl BufRead for RequestReader<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if self.reader.buffer().is_empty() {
            self.reader
                .get_ref()
                .set_read_timeout(Some(remaining.max(Duration::from_millis(1))))?;
        }
        self.reader.fill_buf()
    }

    fn consume(&mut self, amount: usize) {
        self.reader.consume(amount);
    }
}

impl Read for RequestReader<'_> {
    fn read(&mut self, mut out: &mut [u8]) -> io::Result<usize> {
        let len = out.write(self.fill_buf()?)?;
        self.consume(len);
        Ok(len)
    }
}

struct Request {
    method: String,
    path: String,
    rtsp: bool,
    headers: HashMap<String, String>,
    content_length: usize,
}

impl Request {
    fn read(reader: &mut impl BufRead) -> Result<Self> {
        let mut wire = reader.take(MAX_CONTROL as u64);
        let mut line = String::new();
        ensure!(
            wire.read_line(&mut line)? != 0 && line.ends_with('\n'),
            "缺少完整请求行"
        );
        let mut parts = line.split_ascii_whitespace();
        let method = parts.next().context("缺少请求方法")?.to_owned();
        let path = parts.next().context("缺少请求路径")?.to_owned();
        let rtsp = match parts.next() {
            Some("RTSP/1.0") => true,
            Some("HTTP/1.0" | "HTTP/1.1") => false,
            _ => bail!("不支持的协议版本"),
        };
        ensure!(parts.next().is_none(), "请求行格式错误");
        let mut headers = HashMap::new();
        loop {
            line.clear();
            ensure!(
                wire.read_line(&mut line)? != 0 && line.ends_with('\n'),
                "请求头不完整或过长"
            );
            if matches!(line.as_str(), "\r\n" | "\n") {
                break;
            }
            let (name, value) = line
                .trim_end_matches(['\r', '\n'])
                .split_once(':')
                .context("请求头格式错误")?;
            ensure!(
                !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                "请求头名称无效"
            );
            let name = name.to_ascii_lowercase();
            if headers.contains_key(&name) {
                ensure!(name != "content-length", "重复的 Content-Length");
            }
            headers.insert(name, value.trim().to_owned());
        }
        ensure!(!headers.contains_key("transfer-encoding"), "不支持分块传输");
        let content_length = headers
            .get("content-length")
            .map_or(Ok(0), |s| s.parse::<usize>())?;
        ensure!(content_length <= MAX_CONTROL, "请求体过长");
        Ok(Self {
            method,
            path,
            rtsp,
            headers,
            content_length,
        })
    }

    fn reply(
        &self,
        mut sink: impl Write,
        status: &str,
        content_type: &str,
        headers: &str,
        payload: &[u8],
    ) -> Result<()> {
        let version = if self.rtsp { "RTSP/1.0" } else { "HTTP/1.1" };
        let mut reply = format!(
            "{version} {status}\r\n{headers}Content-Length: {}\r\n",
            payload.len()
        );
        if !content_type.is_empty() {
            reply.push_str(&format!("Content-Type: {content_type}\r\n"));
        }
        if let Some(seq) = self.headers.get("cseq").and_then(|s| s.parse::<u32>().ok()) {
            reply.push_str(&format!("CSeq: {seq}\r\n"));
        }
        reply.push_str("\r\n");
        sink.write_all(reply.as_bytes())?;
        sink.write_all(payload)?;
        Ok(())
    }
}

struct FrameCipher {
    key: [u8; 16],
    iv: [u8; 16],
}

impl FrameCipher {
    fn new(agent: &str, time: &str) -> Result<Self> {
        fn derive(value: &str) -> Result<[u8; 16]> {
            let hash = openssl::hash::hash(MessageDigest::md5(), value.as_bytes())?;
            let bytes: [u8; 16] = (*hash).try_into().expect("MD5 emits 16 bytes");
            Ok(bytes.map(|b| b ^ 0x78))
        }
        Ok(Self {
            key: derive(agent)?,
            iv: derive(time)?,
        })
    }

    fn decrypt(&mut self, nal: &mut [u8]) -> Result<()> {
        let size = (nal.len() - 1) / 32 * 16;
        if size == 0 {
            return Ok(());
        }
        let mut output = vec![0; size + 16];
        let mut aes = Crypter::new(
            Cipher::aes_128_cbc(),
            Mode::Decrypt,
            &self.key,
            Some(&self.iv),
        )?;
        aes.pad(false);
        let n = aes.update(&nal[1..1 + size], &mut output)?;
        ensure!(
            n + aes.finalize(&mut output[n..])? == size,
            "解密后的 NAL 长度无效"
        );
        // LeLink carries the CBC IV across encrypted slices, not across packets in general.
        self.iv.copy_from_slice(&nal[1 + size - 16..1 + size]);
        nal[1..1 + size].copy_from_slice(&output[..size]);
        Ok(())
    }
}

fn take<'a>(data: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
    let (part, rest) = data.split_at_checked(len).context("NAL 长度无效")?;
    *data = rest;
    Ok(part)
}

fn avc_config(mut data: &[u8]) -> Result<Vec<u8>> {
    let header = take(&mut data, 6)?;
    ensure!(header[0] == 1 && header[4] & 3 == 3, "不支持的 AVC 配置");
    let mut out = Vec::new();
    for kind in [7, 8] {
        let count = if kind == 7 {
            header[5] & 31
        } else {
            take(&mut data, 1)?[0]
        };
        ensure!(count > 0, "AVC 配置缺少 SPS/PPS");
        for _ in 0..count {
            let len = u16::from_be_bytes(take(&mut data, 2)?.try_into().unwrap());
            let nal = take(&mut data, len.into())?;
            ensure!(
                nal.first().is_some_and(|v| v & 31 == kind),
                "AVC 参数集无效"
            );
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
    }
    Ok(out)
}

fn append_frame(
    out: &mut Vec<u8>,
    mut data: &[u8],
    cipher: &mut FrameCipher,
    encrypted: bool,
) -> Result<bool> {
    let mut keyframe = false;
    ensure!(!data.is_empty(), "空视频帧");
    while !data.is_empty() {
        let len = u32::from_be_bytes(take(&mut data, 4)?.try_into().unwrap()) as usize;
        let nal = take(&mut data, len)?;
        let kind = nal.first().context("空 NAL")? & 31;
        keyframe |= kind == 5;
        out.extend_from_slice(&[0, 0, 0, 1]);
        let start = out.len();
        out.extend_from_slice(nal);
        if encrypted && kind == 5 {
            cipher.decrypt(&mut out[start..])?;
        }
    }
    Ok(keyframe)
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Network {
    name: String,
    ip: Ipv4Addr,
    mask: Ipv4Addr,
}

impl Network {
    fn contains(&self, peer: Ipv4Addr) -> bool {
        let mask = u32::from(self.mask);
        u32::from(peer) & mask == u32::from(self.ip) & mask
    }
}

fn networks() -> Result<Vec<Network>> {
    let mut result = Vec::new();
    for iface in if_addrs::get_if_addrs()? {
        if iface.is_oper_up()
            && !iface.is_p2p()
            && let if_addrs::IfAddr::V4(addr) = iface.addr
            && (addr.ip.is_private() || addr.ip.is_link_local())
            && !addr.netmask.is_unspecified()
            && !["docker", "br-", "incus", "virbr", "veth", "p2p-"]
                .iter()
                .any(|prefix| iface.name.starts_with(prefix))
        {
            result.push(Network {
                name: iface.name,
                ip: addr.ip,
                mask: addr.netmask,
            });
        }
    }
    result.sort_unstable();
    result.dedup_by(|a, b| a.name == b.name);
    Ok(result)
}

fn listen(ip: Ipv4Addr, port: u16) -> Result<TcpListener> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket
        .bind(&SocketAddr::from((ip, port)).into())
        .with_context(|| format!("监听 {ip}:{port}"))?;
    socket.listen(16)?;
    Ok(socket.into())
}

fn service_name(name: &str) -> &str {
    &name[..name.floor_char_boundary(63)]
}

fn device_mac() -> String {
    let seed = std::fs::read("/etc/machine-id")
        .unwrap_or_else(|_| std::env::var("HOSTNAME").unwrap_or_default().into_bytes());
    let digest = openssl::sha::sha256(&[b"cast-lelink:".as_slice(), &seed].concat());
    let [a, b, c, d, e] = digest[..5].try_into().unwrap();
    format!("02:{a:02X}:{b:02X}:{c:02X}:{d:02X}:{e:02X}")
}

fn fields(name: &str) -> BTreeMap<&'static str, String> {
    let port = CONTROL.to_string();
    let mac = device_mac();
    BTreeMap::from([
        ("name", name.into()),
        ("lelinkport", port.clone()),
        ("airplay", port.clone()),
        ("mirror", MIRROR.to_string()),
        ("raop", port.clone()),
        ("remote", port),
        ("version", "2.0".into()),
        ("vv", "1".into()),
        ("channel", "5.0".into()),
        ("uid", mac.replace(':', "")),
        ("mac", mac),
        ("model", "Cast".into()),
        ("manufacturer", "Cast".into()),
        ("features", "0x5A7FFFF7,0x1E".into()),
    ])
}

const AVAHI: &str = "org.freedesktop.Avahi";
const SERVER: &str = "org.freedesktop.Avahi.Server";
const GROUP: &str = "org.freedesktop.Avahi.EntryGroup";

struct Advertisement {
    bus: gio::DBusConnection,
    path: ObjectPath,
}

impl Advertisement {
    fn new(name: &str, networks: &[Network]) -> Result<Self> {
        let bus = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE)?;
        let path = avahi(&bus, "/", SERVER, "EntryGroupNew", None)?;
        let (path,) = path
            .get::<(ObjectPath,)>()
            .context("Avahi 未返回广播对象")?;
        let advert = Self { bus, path };
        let fields = fields(name);
        let host = format!("cast-{}.local", fields["uid"].to_ascii_lowercase());
        let txt: Vec<_> = fields
            .into_iter()
            .map(|(key, value)| format!("{key}={value}").into_bytes())
            .collect();
        for network in networks {
            let idx = avahi(
                &advert.bus,
                "/",
                SERVER,
                "GetNetworkInterfaceIndexByName",
                Some(&(network.name.as_str(),).into()),
            )?
            .get::<(i32,)>()
            .context("无法识别广播网卡")?
            .0;
            advert.call(
                "AddAddress",
                Some(&(idx, 0i32, 16u32, &host, network.ip.to_string()).into()),
            )?;
            advert.call(
                "AddService",
                Some(
                    &(
                        idx,
                        0i32,
                        0u32,
                        name,
                        "_leboremote._tcp",
                        "",
                        &host,
                        CONTROL,
                        &txt,
                    )
                        .into(),
                ),
            )?;
        }
        advert.call("Commit", None)?;
        Ok(advert)
    }

    fn check(&self) -> Result<()> {
        let (state,) = self
            .call("GetState", None)?
            .get::<(i32,)>()
            .context("Avahi 未返回广播状态")?;
        if matches!(state, 1..=2) {
            Ok(())
        } else {
            Err(anyhow!("Avahi 广播不可用（状态 {state}）"))
        }
    }

    fn call(&self, method: &str, args: Option<&Variant>) -> Result<Variant> {
        avahi(&self.bus, &self.path, GROUP, method, args)
    }
}

impl Drop for Advertisement {
    fn drop(&mut self) {
        let _ = self.call("Free", None);
    }
}

fn avahi(
    bus: &gio::DBusConnection,
    path: &str,
    interface: &str,
    method: &str,
    args: Option<&Variant>,
) -> Result<Variant> {
    bus.call_sync(
        Some(AVAHI),
        path,
        interface,
        method,
        args,
        None,
        gio::DBusCallFlags::NONE,
        1000,
        gio::Cancellable::NONE,
    )
    .with_context(|| format!("Avahi {method}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_body_and_stream_share_the_buffered_socket() {
        let mut reader = BufReader::with_capacity(9, &b"OPTIONS * RTSP/1.0\r\nCSeq: 7\r\ncontent-length: 3\r\n\r\nabcPOST /stream HTTP/1.1\r\n\r\n\0\xff"[..]);
        let req = Request::read(&mut reader).unwrap();
        let mut reply = Vec::new();
        req.reply(&mut reply, "200 OK", "", "", &[]).unwrap();
        assert!(reply.starts_with(b"RTSP/1.0 200 OK\r\n"));
        assert!(reply.ends_with(b"CSeq: 7\r\n\r\n"));
        assert_eq!(req.content_length, 3);
        let mut body = [0; 3];
        reader.read_exact(&mut body).unwrap();
        assert_eq!(&body, b"abc");
        assert_eq!(Request::read(&mut reader).unwrap().path, "/stream");
        let mut frame = Vec::new();
        reader.read_to_end(&mut frame).unwrap();
        assert_eq!(frame, [0, 255]);
    }

    #[test]
    fn stream_xml_advertises_selected_quality_on_next_connection() {
        let ip = Ipv4Addr::LOCALHOST;
        let lelink = Lelink::new(
            Arc::new(LogBus::new(10, None)),
            "test",
            true,
            false,
            true,
            LelinkQuality::default(),
        );
        let server = Server::new(
            "test".into(),
            Arc::default(),
            lelink.options.clone(),
            lelink.log.clone(),
        );
        let listener = TcpListener::bind((ip, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        for (quality, width, height) in [
            (LelinkQuality::P1080, 1920, 1080),
            (LelinkQuality::P1440, 2560, 1440),
            (LelinkQuality::P720, 1280, 720),
        ] {
            lelink.set_quality(quality);
            thread::scope(|scope| {
                let worker =
                    scope.spawn(|| server.client(listener.accept().unwrap().0, (ip, ip), true));
                let mut client = TcpStream::connect(address).unwrap();
                client
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                client.write_all(b"GET /stream.xml HTTP/1.1\r\nStream-Time: 1\r\nUser-Agent: Happycast/1.0\r\n\r\n").unwrap();
                client.shutdown(Shutdown::Write).unwrap();
                let mut reply = String::new();
                client.read_to_string(&mut reply).unwrap();
                worker.join().unwrap().unwrap();
                assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"), "{reply}");
                let (_, body) = reply.split_once("\r\n\r\n").unwrap();
                assert!(body.contains(&format!("<key>width</key><integer>{width}</integer>")));
                assert!(body.contains(&format!("<key>height</key><integer>{height}</integer>")));
                assert!(body.contains("<key>refreshRate</key><real>0.0166666667</real>"));
            });
        }
    }

    #[test]
    fn rtsp_audio_port_is_reserved_and_released_on_teardown_or_eof() {
        use std::net::UdpSocket;

        let ip = Ipv4Addr::LOCALHOST;
        let server = Server::new(
            "test".into(),
            Arc::default(),
            Arc::default(),
            Arc::new(LogBus::new(10, None)),
        );
        let listener = TcpListener::bind((ip, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        for teardown in [true, false] {
            thread::scope(|scope| {
                let worker =
                    scope.spawn(|| server.client(listener.accept().unwrap().0, (ip, ip), false));
                let mut client = BufReader::new(TcpStream::connect(address).unwrap());
                client
                    .get_ref()
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = |method: &str, cseq: u8, headers: &str, body: &str| {
                    write!(client.get_mut(), "{method} rtsp://localhost/1 RTSP/1.0\r\nCSeq: {cseq}\r\nContent-Length: {}\r\n{headers}\r\n{body}", body.len()).unwrap();
                    let mut reply = String::new();
                    loop {
                        let mut line = String::new();
                        assert_ne!(client.read_line(&mut line).unwrap(), 0);
                        if line == "\r\n" {
                            break;
                        }
                        reply.push_str(&line);
                    }
                    assert!(reply.starts_with("RTSP/1.0 200 OK\r\n"), "{reply}");
                    assert!(reply.contains(&format!("CSeq: {cseq}\r\n")));
                    reply
                };
                request(
                    "ANNOUNCE",
                    1,
                    "Content-Type: application/sdp\r\n",
                    "a=rtpmap:96 mpeg4-generic/44100/2\r\na=fmtp:96 mode=AAC-eld; constantDuration=480\r\n",
                );
                let reply = request(
                    "SETUP",
                    2,
                    "Transport: RTP/AVP/UDP;unicast;mode=screen\r\n",
                    "",
                );
                let port: u16 = reply
                    .split_once(";server_port=")
                    .unwrap()
                    .1
                    .lines()
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap();
                assert_eq!(
                    UdpSocket::bind((ip, port)).unwrap_err().kind(),
                    io::ErrorKind::AddrInUse
                );
                request("RECORD", 3, "Session: 1\r\n", "");
                assert!(!server.state.active.load(Relaxed));
                assert!(!server.media.lock().unwrap().audio[&(ip, ip)].video_ready());
                if teardown {
                    request("TEARDOWN", 4, "Session: 1\r\n", "");
                } else {
                    client.get_ref().shutdown(Shutdown::Write).unwrap();
                }
                worker.join().unwrap().unwrap();
                assert!(server.media.lock().unwrap().audio.is_empty());
                UdpSocket::bind((ip, port)).unwrap();
            });
        }
    }

    #[test]
    fn dropping_a_replaced_audio_lease_preserves_the_current_lease() {
        let server = Server::new(
            "test".into(),
            Arc::default(),
            Arc::default(),
            Arc::new(LogBus::new(10, None)),
        );
        let peer = (Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST);
        let old = AudioLease::new(&server, peer, true).unwrap();
        let new = AudioLease::new(&server, peer, true).unwrap();
        assert_ne!(old.session.port, new.session.port);
        drop(old);
        assert!(Arc::ptr_eq(
            &server.media.lock().unwrap().audio[&peer],
            &new.session.gate
        ));
        drop(new);
        assert!(server.media.lock().unwrap().audio.is_empty());
    }

    #[test]
    fn ending_video_stops_only_that_peers_audio() {
        let server = Server::new(
            "test".into(),
            Arc::default(),
            Arc::default(),
            Arc::new(LogBus::new(10, None)),
        );
        let ip = Ipv4Addr::LOCALHOST;
        let peer = (ip, ip);
        let other = (ip, Ipv4Addr::new(127, 0, 0, 2));
        let listener = TcpListener::bind((ip, 0)).unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        server.media.lock().unwrap().video = Some(VideoStream {
            peer,
            socket: listener.accept().unwrap().0,
            decoded: true,
        });
        server.state.active.store(true, Relaxed);
        let video = StreamLease(&server);
        let current = AudioLease::new(&server, peer, false).unwrap();
        let pending = AudioLease::new(&server, other, false).unwrap();
        assert!(current.session.gate.video_ready());
        assert!(!pending.session.gate.video_ready());
        drop(video);
        assert!(!current.session.gate.video_ready());
        assert!(!server.state.active.load(Relaxed));
        let media = server.media.lock().unwrap();
        assert!(!media.audio.contains_key(&peer));
        assert!(media.audio.contains_key(&other));
    }

    #[test]
    fn rejects_invalid_framing_and_parameter_sets() {
        for header in [
            b"GET / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n".as_slice(),
            b"GET / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
            b"GET / HTTP/1.1\r\nContent-Length: 65536\r\n\r\n",
            b"GET / HTTP/1.1\r\n",
        ] {
            assert!(Request::read(&mut BufReader::new(header)).is_err());
        }
        let avcc = [1, 100, 0, 31, 255, 225, 0, 2, 0x67, 1, 1, 0, 2, 0x68, 2];
        assert_eq!(
            avc_config(&avcc).unwrap(),
            [0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2]
        );
        assert!(avc_config(&avcc[..14]).is_err());
        let mut cipher = FrameCipher::new("Happycast/1.0", "test").unwrap();
        for nal in [b"\0\0\0\0".as_slice(), b"\0\0\0\x02\x65"] {
            assert!(append_frame(&mut Vec::new(), nal, &mut cipher, true).is_err());
        }
    }

    #[test]
    fn cbc_chain_only_advances_for_encrypted_slice_bytes() {
        // The first two AES-128 CBC blocks from NIST SP 800-38A F.2.1.
        let mut cipher = FrameCipher {
            key: *b"\x2b\x7e\x15\x16\x28\xae\xd2\xa6\xab\xf7\x15\x88\x09\xcf\x4f\x3c",
            iv: *b"\x00\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0a\x0b\x0c\x0d\x0e\x0f",
        };
        let encrypted = [
            b"\x76\x49\xab\xac\x81\x19\xb2\x46\xce\xe9\x8e\x9b\x12\xe9\x19\x7d",
            b"\x50\x86\xcb\x9b\x50\x72\x19\xee\x95\xdb\x11\x3a\x91\x76\x78\xb2",
        ];
        let mut out = Vec::new();
        for block in encrypted {
            let mut frame = vec![0, 0, 0, 33, 0x65];
            frame.extend_from_slice(block);
            frame.extend_from_slice(&[21; 16]);
            assert!(append_frame(&mut out, &frame, &mut cipher, true).unwrap());
            assert!(!append_frame(&mut out, &[0, 0, 0, 1, 0x41], &mut cipher, false).unwrap());
        }
        assert_eq!(
            &out[5..21],
            b"\x6b\xc1\xbe\xe2\x2e\x40\x9f\x96\xe9\x3d\x7e\x11\x73\x93\x17\x2a"
        );
        assert_eq!(
            &out[47..63],
            b"\xae\x2d\x8a\x57\x1e\x03\xac\x9c\x9e\xb7\x6f\xac\x45\xaf\x8e\x51"
        );
    }

    #[test]
    fn service_name_preserves_utf8_within_mdns_label_limit() {
        assert_eq!(service_name(&format!("{}电视", "a".repeat(62))).len(), 62);
        assert_eq!(service_name(&"汉".repeat(30)).len(), 63);
    }
}
