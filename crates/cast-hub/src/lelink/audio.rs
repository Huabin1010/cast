use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use cast_core::{config::LELINK, logbus::LogBus};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::AppSrc;

use super::Peer;

const RECORDING: u8 = 1;
const VIDEO_READY: u8 = 2;
const STOPPED: u8 = 4;
const HEADER: usize = 12;
const MAX_PACKET: usize = 2048;
const MAX_QUEUED_BYTES: u64 = 4096;
const RATE: i32 = 44_100;
const SAMPLES: u64 = 480;
const WINDOW: u16 = 8;
const REORDER_WAIT: Duration = Duration::from_millis(20);
const AUDIO_IDLE: Duration = Duration::from_millis(250);

pub(super) fn supports_sdp(body: &[u8]) -> bool {
    let Ok(sdp) = std::str::from_utf8(body) else {
        return false;
    };
    sdp.lines().any(|line| {
        line.trim()
            .eq_ignore_ascii_case("a=rtpmap:96 mpeg4-generic/44100/2")
    }) && sdp.lines().any(|line| {
        let Some(fmtp) = line.trim().strip_prefix("a=fmtp:96 ") else {
            return false;
        };
        let mut eld = false;
        let mut duration = false;
        for (key, value) in fmtp.split(';').filter_map(|param| param.split_once('=')) {
            let (key, value) = (key.trim(), value.trim());
            if key.eq_ignore_ascii_case("mode") {
                eld = value.eq_ignore_ascii_case("AAC-eld");
            } else if key.eq_ignore_ascii_case("constantDuration") {
                duration = value == "480";
            } else if key.eq_ignore_ascii_case("config") && !value.eq_ignore_ascii_case("f8e85000")
            {
                return false;
            }
        }
        eld && duration
    })
}

#[derive(Default)]
pub(super) struct AudioGate(AtomicU8);

impl AudioGate {
    pub(super) fn record(&self) {
        self.0.fetch_or(RECORDING, Relaxed);
    }

    pub(super) fn set_video_ready(&self) {
        self.0.fetch_or(VIDEO_READY, Relaxed);
    }

    pub(super) fn video_ready(&self) -> bool {
        self.0.load(Relaxed) & (VIDEO_READY | STOPPED) == VIDEO_READY
    }

    pub(super) fn stop(&self) {
        self.0.fetch_or(STOPPED, Relaxed);
    }

    fn stopped(&self) -> bool {
        self.0.load(Relaxed) & STOPPED != 0
    }

    fn playing(&self) -> bool {
        self.0.load(Relaxed) == RECORDING | VIDEO_READY
    }
}

pub(super) struct AudioSession {
    pub(super) port: u16,
    pub(super) gate: Arc<AudioGate>,
    worker: Option<JoinHandle<()>>,
}

impl AudioSession {
    pub(super) fn new(peer: Peer, playable: bool, log: Arc<LogBus>) -> Result<Self> {
        let socket = UdpSocket::bind((peer.0, 0)).context("绑定音频 UDP 端口")?;
        socket.set_read_timeout(Some(REORDER_WAIT))?;
        let port = socket.local_addr()?.port();
        let gate = Arc::new(AudioGate::default());
        let flags = gate.clone();
        let worker = thread::Builder::new()
            .name("lelink-audio".into())
            .spawn(move || {
                if playable && let Err(err) = play(&socket, peer.1.into(), &flags) {
                    log.log(
                        LELINK,
                        &format!("模拟电视音频不可用（不影响画面）: {err:#}"),
                    );
                }
                // Keep the negotiated port reserved until this session ends, even if
                // an unsupported format or audio output error leaves the video playing.
                while !flags.stopped() {
                    thread::sleep(REORDER_WAIT);
                }
            })?;
        Ok(Self {
            port,
            gate,
            worker: Some(worker),
        })
    }
}

impl Drop for AudioSession {
    fn drop(&mut self) {
        self.gate.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn packet(data: &[u8]) -> Option<(u16, &[u8])> {
    if !(HEADER + 1..=MAX_PACKET).contains(&data.len()) || data[..2] != [0x80, 96] {
        return None;
    }
    // Bytes 4–11 are the sender's wall-clock milliseconds, not an RTP sample clock.
    Some((u16::from_be_bytes([data[2], data[3]]), &data[HEADER..]))
}

#[derive(Default)]
struct Reorder {
    next: Option<u16>,
    frames: HashMap<u16, (Instant, Vec<u8>)>,
    last: Option<Instant>,
}

impl Reorder {
    fn insert(&mut self, seq: u16, data: &[u8], now: Instant) {
        if self.last.is_some_and(|last| now - last > AUDIO_IDLE) {
            *self = Self::default();
        }
        let next = self.next.get_or_insert(seq);
        let delta = seq.wrapping_sub(*next);
        if delta >= 0x8000 {
            return;
        }
        if delta >= WINDOW {
            self.frames.clear();
            *next = seq;
        }
        self.frames
            .entry(seq)
            .or_insert_with(|| (now, data.to_vec()));
        self.last = Some(now);
    }

    fn pop(&mut self, now: Instant) -> Option<(u16, Vec<u8>)> {
        let next = self.next?;
        let mut seq = next;
        if !self.frames.contains_key(&next) {
            if !self
                .frames
                .values()
                .any(|(since, _)| now - *since >= REORDER_WAIT)
            {
                return None;
            }
            seq = *self
                .frames
                .keys()
                .min_by_key(|seq| seq.wrapping_sub(next))?;
        }
        let (_, data) = self.frames.remove(&seq)?;
        self.next = Some(seq.wrapping_add(1));
        Some((seq, data))
    }
}

fn receive<'a>(
    socket: &UdpSocket,
    peer: IpAddr,
    data: &'a mut [u8; MAX_PACKET + 1],
) -> io::Result<Option<(u16, &'a [u8])>> {
    match socket.recv_from(data) {
        Ok((n, addr)) if addr.ip() == peer => Ok(packet(&data[..n])),
        Ok(_) => Ok(None),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

fn play(socket: &UdpSocket, peer: IpAddr, gate: &AudioGate) -> Result<()> {
    let mut data = [0; MAX_PACKET + 1];
    let mut player: Option<Player> = None;
    let mut reorder = Reorder::default();
    let mut clock = AudioClock::default();
    while !gate.stopped() {
        let datagram = receive(socket, peer, &mut data)?;
        if !gate.playing() {
            continue;
        }
        let now = Instant::now();
        if let Some((seq, aac)) = datagram {
            reorder.insert(seq, aac, now);
        }
        while !gate.stopped() {
            let Some((seq, aac)) = reorder.pop(now) else {
                break;
            };
            if player.is_none() {
                player = Some(Player::new("pulsesink")?);
            }
            let player = player.as_ref().unwrap();
            let running = player
                .pipeline
                .current_running_time()
                .unwrap_or(gst::ClockTime::ZERO);
            let (pts, duration, discont) = clock.stamp(seq, running);
            player.push(aac, pts, duration, discont)?;
        }
        if let Some(player) = &player {
            player.poll()?;
        }
    }
    Ok(())
}

#[derive(Default)]
struct AudioClock {
    origin: gst::ClockTime,
    frames: u64,
    last: Option<u16>,
}

fn samples_time(frames: u64) -> gst::ClockTime {
    let samples = frames * SAMPLES;
    let rate = RATE as u64;
    gst::ClockTime::from_nseconds(
        samples / rate * 1_000_000_000 + samples % rate * 1_000_000_000 / rate,
    )
}

impl AudioClock {
    fn stamp(&mut self, seq: u16, now: gst::ClockTime) -> (gst::ClockTime, gst::ClockTime, bool) {
        let step = self.last.map_or(0, |last| seq.wrapping_sub(last));
        self.frames += u64::from(step);
        let mut pts = self.origin + samples_time(self.frames);
        // Re-anchor after starvation or clock drift rather than accumulating stale audio.
        let reset = self.last.is_none()
            || step >= WINDOW
            || pts + gst::ClockTime::from_mseconds(10) < now
            || pts > now + gst::ClockTime::from_mseconds(100);
        if reset {
            self.frames = 0;
            self.origin = now + gst::ClockTime::from_mseconds(30);
            pts = self.origin;
        }
        self.last = Some(seq);
        let duration = samples_time(self.frames + 1) - samples_time(self.frames);
        (pts, duration, reset || step != 1)
    }
}

struct Player {
    pipeline: gst::Pipeline,
    input: AppSrc,
    bus: gst::Bus,
}

impl Player {
    fn new(sink_factory: &str) -> Result<Self> {
        gst::init()?;
        let pipeline = gst::Pipeline::new();
        let input = AppSrc::builder()
            .caps(
                &gst::Caps::builder("audio/mpeg")
                    .field("mpegversion", 4i32)
                    .field("stream-format", "raw")
                    .field("framed", true)
                    .field("rate", RATE)
                    .field("channels", 2i32)
                    // AOT 39, stereo 44.1 kHz, 480-sample ELD frame, no SBR.
                    .field(
                        "codec_data",
                        gst::Buffer::from_slice([0xf8, 0xe8, 0x50, 0x00]),
                    )
                    .build(),
            )
            .is_live(true)
            .format(gst::Format::Time)
            .max_bytes(MAX_QUEUED_BYTES)
            .build();
        let decoder = gst::ElementFactory::make("avdec_aac")
            .property("max-errors", 12i32)
            .build()?;
        let convert = gst::ElementFactory::make("audioconvert").build()?;
        let resample = gst::ElementFactory::make("audioresample").build()?;
        let sink = gst::ElementFactory::make(sink_factory)
            .name("lelink-audio-output")
            .build()?;
        if sink_factory == "pulsesink" {
            sink.set_property("buffer-time", 40_000i64);
        }
        let elements = [input.upcast_ref(), &decoder, &convert, &resample, &sink];
        pipeline.add_many(elements)?;
        gst::Element::link_many(elements)?;
        let player = Self {
            bus: pipeline.bus().unwrap(),
            pipeline,
            input,
        };
        player.pipeline.set_state(gst::State::Playing)?;
        Ok(player)
    }

    fn push(
        &self,
        data: Vec<u8>,
        pts: gst::ClockTime,
        duration: gst::ClockTime,
        discont: bool,
    ) -> Result<()> {
        if self.input.current_level_bytes() + data.len() as u64 > MAX_QUEUED_BYTES {
            return Ok(());
        }
        let mut buffer = gst::Buffer::from_mut_slice(data);
        let meta = buffer.get_mut().unwrap();
        meta.set_pts(pts);
        meta.set_duration(duration);
        if discont {
            meta.set_flags(gst::BufferFlags::DISCONT);
        }
        self.input.push_buffer(buffer)?;
        Ok(())
    }

    fn poll(&self) -> Result<()> {
        while let Some(msg) = self.bus.pop() {
            match msg.view() {
                gst::MessageView::Error(err) => anyhow::bail!("{}", err.error()),
                gst::MessageView::Eos(_) => anyhow::bail!("音频播放已结束"),
                gst::MessageView::Latency(_) => {
                    let _ = self.pipeline.recalculate_latency();
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) const SDP: &str = "m=audio 0 RTP/AVP 96\r\na=rtpmap:96 mpeg4-generic/44100/2\r\na=fmtp:96 mode=AAC-eld; constantDuration=480\r\n";

    #[test]
    fn accepts_only_the_supported_eld_sdp() {
        assert!(supports_sdp(SDP.as_bytes()));
        for (from, to) in [
            ("44100", "48000"),
            ("480\r\n", "512\r\n"),
            ("AAC-eld", "AAC-hbr"),
            ("480\r\n", "480; config=1210\r\n"),
        ] {
            assert!(!supports_sdp(SDP.replace(from, to).as_bytes()));
        }
    }

    #[test]
    fn packet_strips_the_private_header_and_rejects_heartbeat_and_truncation() {
        let mut p = [0; MAX_PACKET + 1];
        p[..4].copy_from_slice(&[0x80, 96, 0xff, 0xfe]);
        p[HEADER] = 0x71;
        assert_eq!(packet(&p[..HEADER + 1]), Some((65534, &[0x71][..])));
        assert!(packet(&p[..HEADER]).is_none());
        assert!(packet(&p[..2]).is_none());
        assert!(packet(&p).is_none());
        p[0] = 0x90;
        assert!(packet(&p[..HEADER + 1]).is_none());
    }

    #[test]
    fn udp_only_accepts_audio_from_the_control_peer() {
        let peer = std::net::Ipv4Addr::LOCALHOST;
        let socket = UdpSocket::bind((peer, 0)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let other = UdpSocket::bind("127.0.0.2:0").unwrap();
        let sender = UdpSocket::bind((peer, 0)).unwrap();
        let port = socket.local_addr().unwrap();
        let mut data = [0; MAX_PACKET + 1];
        let mut frame = [0; HEADER + 1];
        frame[..4].copy_from_slice(&[0x80, 96, 0, 42]);
        frame[HEADER] = 0x71;
        other.send_to(&frame, port).unwrap();
        sender.send_to(&frame, port).unwrap();
        assert_eq!(receive(&socket, peer.into(), &mut data).unwrap(), None);
        assert_eq!(
            receive(&socket, peer.into(), &mut data).unwrap(),
            Some((42, &[0x71][..]))
        );
    }

    #[test]
    fn reorders_across_wrap_and_skips_gaps_after_a_bounded_wait() {
        let now = Instant::now();
        let mut reorder = Reorder::default();
        reorder.insert(65534, &[1], now);
        assert_eq!(reorder.pop(now), Some((65534, vec![1])));
        reorder.insert(0, &[3], now);
        assert_eq!(reorder.pop(now), None);
        reorder.insert(0, &[9], now);
        reorder.insert(65535, &[2], now);
        assert_eq!(reorder.pop(now), Some((65535, vec![2])));
        assert_eq!(reorder.pop(now), Some((0, vec![3])));
        reorder.insert(2, &[4], now);
        assert_eq!(reorder.pop(now), None);
        assert_eq!(reorder.pop(now + REORDER_WAIT), Some((2, vec![4])));
        reorder.insert(1, &[9], now + REORDER_WAIT);
        assert!(reorder.frames.is_empty());
        let resumed = now + REORDER_WAIT + AUDIO_IDLE + Duration::from_millis(1);
        reorder.insert(1, &[5], resumed);
        assert_eq!(reorder.pop(resumed), Some((1, vec![5])));
    }

    #[test]
    fn clock_preserves_missing_sample_slots_and_recovers_after_a_stall() {
        let mut clock = AudioClock::default();
        let now = gst::ClockTime::ZERO;
        let (first, duration, discont) = clock.stamp(u16::MAX, now);
        assert_eq!(duration, samples_time(1));
        assert!(discont);
        let (second, _, discont) = clock.stamp(0, samples_time(1));
        assert_eq!(second - first, duration);
        assert!(!discont);
        let (fourth, _, discont) = clock.stamp(2, samples_time(3));
        assert_eq!(fourth - first, samples_time(3));
        assert!(discont);
        let (resumed, _, discont) = clock.stamp(3, gst::ClockTime::from_seconds(1));
        assert_eq!(resumed, gst::ClockTime::from_mseconds(1030));
        assert!(discont);
    }

    #[test]
    fn recording_needs_video_and_cannot_resume_after_stop() {
        let gate = AudioGate::default();
        gate.record();
        assert!(!gate.playing());
        gate.set_video_ready();
        assert!(gate.playing());
        gate.stop();
        gate.record();
        gate.set_video_ready();
        assert!(!gate.playing());
    }

    #[test]
    fn decodes_synthetic_eld_frames_to_stereo_pcm() {
        gst::init().unwrap();
        if gst::ElementFactory::find("avdec_aac").is_none() {
            eprintln!("skipped: GStreamer libav is not installed");
            return;
        }
        // A 440 Hz tone encoded by FDK-AAC with AOT 39, 44.1 kHz stereo,
        // 480 samples per frame and a bitrate of 96 kb/s.
        let frames = [
            concat!(
                "71fffffff8cb444185a267dbf5eb8b9572492e4d4ea8ece65b88310804447c3fd",
                "b3e23fa783024995c3ab3b9399e67078c79678df873643792b0477d2b05d9a5211",
                "b3148469aa8234d2a01bb490a37696449bb16458d8f0be4dffad0f930f6732a26",
                "edd2da61bb4b224ddc1514756b644c92bd06b8419e05681ad12f96e20c42011110"
            ),
            concat!(
                "7279b5419084700bedff6ff1fcfb716c28aa942852c9ff57177d97f297979927",
                "a040dca0834ad022d5d331e45f058b6aa33d1a1d28e8b0d0912e7148bc52ab34",
                "afbc2852e72bc2f81c6cf699c32027ac4e6f682e010c30b00e0429696969696969",
                "69696969696969696969696969696969696969696969696969696969696940"
            ),
        ];
        let player = Player::new("appsink").unwrap();
        let sink = player
            .pipeline
            .by_name("lelink-audio-output")
            .unwrap()
            .downcast::<gstreamer_app::AppSink>()
            .unwrap();
        sink.set_property("sync", false);
        for (i, frame) in frames.iter().enumerate() {
            let bytes = (0..frame.len())
                .step_by(2)
                .map(|j| u8::from_str_radix(&frame[j..j + 2], 16).unwrap())
                .collect();
            let pts = samples_time(i as u64);
            player
                .push(bytes, pts, samples_time(i as u64 + 1) - pts, i == 0)
                .unwrap();
        }
        player.input.end_of_stream().unwrap();
        let mut signal = false;
        for _ in frames {
            let sample = sink
                .try_pull_sample(gst::ClockTime::from_seconds(3))
                .expect("expected decoded AAC-ELD PCM");
            let caps = sample.caps().unwrap().structure(0).unwrap();
            assert_eq!(caps.name(), "audio/x-raw");
            assert_eq!(caps.get::<i32>("rate").unwrap(), RATE);
            assert_eq!(caps.get::<i32>("channels").unwrap(), 2);
            let pcm = sample.buffer().unwrap().map_readable().unwrap();
            assert_eq!(pcm.size(), SAMPLES as usize * 2 * 4);
            signal |= pcm.as_slice().iter().any(|byte| *byte != 0);
        }
        assert!(signal);
    }
}
