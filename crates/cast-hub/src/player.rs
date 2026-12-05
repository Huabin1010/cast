use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video as gst_video;
use gstreamer_video::VideoFrameExt;
use x11::xlib;

const WINDOW_MARGIN: u32 = 100;
const OSD_COLOR: u32 = 0xff00ff00;
const OSD_UPDATE: Duration = Duration::from_millis(500);

const OSD_RES_ELEMENT: &str = "cast_osd_res";
const OSD_FPS_ELEMENT: &str = "cast_osd_fps";

fn osd_launch_fragment() -> String {
    format!(
        " ! textoverlay name={OSD_RES_ELEMENT} halignment=left valignment=bottom \
           xpad=24 ypad=20 font-desc=\"Sans Bold 24\" color={OSD_COLOR} \
           shaded-background=false auto-resize=false wrap-mode=none \
         ! textoverlay name={OSD_FPS_ELEMENT} halignment=right valignment=bottom \
           xpad=24 ypad=20 font-desc=\"Sans Bold 24\" color={OSD_COLOR} \
           shaded-background=false auto-resize=false wrap-mode=none"
    )
}

fn format_resolution(video: VideoSize) -> String {
    format!("{}×{}", video.width, video.height)
}

fn format_fps(frames: u64, elapsed: Duration) -> Option<String> {
    if frames == 0 || elapsed.is_zero() {
        return None;
    }
    let fps = frames as f64 / elapsed.as_secs_f64();
    Some(format!("{fps:.0} FPS"))
}

struct OsdTracker {
    frames: u64,
    since: Instant,
    size: Option<VideoSize>,
}

impl OsdTracker {
    fn new() -> Self {
        Self {
            frames: 0,
            since: Instant::now(),
            size: None,
        }
    }

    fn update(&mut self, pad: &gst::Pad, res: &gst::Element, fps: &gst::Element) {
        if let Some(video) = pad_video_size(pad)
            && self.size != Some(video)
        {
            self.size = Some(video);
            res.set_property("text", format_resolution(video));
        }
        self.frames += 1;
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.since);
        if elapsed < OSD_UPDATE {
            return;
        }
        if let Some(text) = format_fps(self.frames, elapsed) {
            fps.set_property("text", text);
        }
        self.frames = 0;
        self.since = now;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VideoSize {
    width: u32,
    height: u32,
    par_n: u32,
    par_d: u32,
}

impl VideoSize {
    fn display_width(self) -> u32 {
        let scaled = self.width as u64 * self.par_n as u64 / self.par_d.max(1) as u64;
        scaled.clamp(1, u32::MAX as u64) as u32
    }
}

#[derive(Default)]
struct InnerWindow {
    xid: u64,
    fullscreen: bool,
    auto_fullscreen: bool,
    user_moved: bool,
    video: Option<VideoSize>,
}

#[derive(Clone, Default)]
struct WindowState {
    inner: Arc<Mutex<InnerWindow>>,
}

impl WindowState {
    fn new(auto_fullscreen: bool) -> Self {
        let state = Self::default();
        {
            let mut guard = state.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.auto_fullscreen = auto_fullscreen;
        }
        state
    }
    fn set_fullscreen(&self, on: bool) {
        let (xid, video) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.fullscreen = on;
            (guard.xid, guard.video)
        };
        if xid == 0 {
            return;
        }
        let action = if on { "add" } else { "remove" };
        let _ = std::process::Command::new("wmctrl")
            .args([
                "-i",
                "-r",
                &format!("0x{xid:x}"),
                "-b",
                &format!("{action},fullscreen"),
            ])
            .status();
        if on {
            let _ = std::process::Command::new("wmctrl")
                .args(["-i", "-a", &format!("0x{xid:x}")])
                .status();
        } else if let Some(video) = video {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(250));
                apply_window_geometry(xid, video);
            });
        }
    }

    fn update_video_size(&self, video: VideoSize) {
        let (xid, fullscreen, changed) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let changed = guard.video != Some(video);
            guard.video = Some(video);
            (guard.xid, guard.fullscreen, changed)
        };
        if changed && xid != 0 && !fullscreen {
            apply_window_geometry(xid, video);
        }
    }

    fn handle_element(&self, msg: &gst::Message) {
        let Some(st) = msg.structure() else {
            return;
        };
        if st.name() == "have-window-handle" {
            let xid = st
                .get::<u64>("window-handle")
                .or_else(|_| st.get::<u32>("window-handle").map(u64::from))
                .or_else(|_| st.get::<i64>("window-handle").map(|v| v as u64))
                .unwrap_or(0);
            if xid == 0 {
                return;
            }
            let (auto_fullscreen, user_moved, video) = {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.xid = xid;
                (guard.auto_fullscreen, guard.user_moved, guard.video)
            };
            println!("window 0x{xid:x}");
            if auto_fullscreen && !user_moved {
                let this = self.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    this.set_fullscreen(true);
                    std::thread::sleep(Duration::from_millis(900));
                    if !this
                        .inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .user_moved
                    {
                        this.set_fullscreen(true);
                    }
                });
            } else if let Some(video) = video {
                apply_window_geometry(xid, video);
            }
            return;
        }
        let Some(event) = st
            .get::<gst::Event>("event")
            .ok()
            .and_then(|event| gst_video::NavigationEvent::parse(event.as_ref()).ok())
        else {
            return;
        };
        let gst_video::NavigationEvent::KeyPress { key, .. } = event else {
            return;
        };
        match key.as_str() {
            "Escape" => {
                let fullscreen = {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.user_moved = true;
                    guard.fullscreen
                };
                if fullscreen {
                    self.set_fullscreen(false);
                }
            }
            "F11" => {
                let fullscreen = {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.user_moved = true;
                    guard.fullscreen
                };
                self.set_fullscreen(!fullscreen);
            }
            _ => {}
        }
    }
}

pub fn run(port: u16, fullscreen: bool, debug_overlay: bool) -> i32 {
    if gst::init().is_err() {
        eprintln!("player: GStreamer 初始化失败");
        return 1;
    }

    let desc = format!(
        "udpsrc port={port} buffer-size=4194304 caps=\"application/x-rtp,media=video,clock-rate=90000,encoding-name=MP2T\" \
         ! rtpjitterbuffer latency=100 ! rtpmp2tdepay ! tsdemux name=demux"
    );
    let element = match gst::parse::launch(&desc) {
        Ok(element) => element,
        Err(err) => {
            eprintln!("player: 创建管道失败: {err}");
            return 1;
        }
    };
    let pipeline = match element.downcast::<gst::Pipeline>() {
        Ok(pipeline) => pipeline,
        Err(_) => {
            eprintln!("player: 不是 pipeline");
            return 1;
        }
    };
    let Some(demux) = pipeline.by_name("demux") else {
        eprintln!("player: 找不到 tsdemux");
        return 1;
    };

    let window = WindowState::new(fullscreen);
    let linked = Arc::new(Mutex::new((false, false)));
    let pipeline_for_pad = pipeline.clone();
    let linked_for_pad = linked.clone();
    let window_for_pad = window.clone();
    demux.connect_pad_added(move |_, pad| {
        let caps = pad.current_caps().or_else(|| Some(pad.query_caps(None)));
        let Some(caps) = caps else {
            return;
        };
        let Some(structure) = caps.structure(0) else {
            println!("pad {} caps 未确定", pad.name());
            return;
        };
        let name = structure.name().to_string();
        println!("pad {} caps {name}", pad.name());
        if name.starts_with("video/") {
            let mut guard = linked_for_pad.lock().unwrap_or_else(|e| e.into_inner());
            if guard.0 {
                return;
            }
            if add_video_branch(&pipeline_for_pad, pad, &window_for_pad, debug_overlay, fullscreen) {
                guard.0 = true;
                println!("stream video: {name}");
            }
        } else if name.starts_with("audio/") {
            let mut guard = linked_for_pad.lock().unwrap_or_else(|e| e.into_inner());
            if guard.1 {
                return;
            }
            if add_audio_branch(&pipeline_for_pad, pad) {
                guard.1 = true;
                println!("stream audio: {name}");
            }
        }
    });

    window.set_fullscreen(fullscreen);
    if pipeline.set_state(gst::State::Playing).is_err() {
        eprintln!("player: 无法进入 PLAYING");
        return 1;
    }
    println!("listening RTP on udp {port}");

    let bus = pipeline.bus().expect("pipeline bus");
    let mut rc = 0;
    loop {
        let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) else {
            continue;
        };
        use gst::MessageView;
        match msg.view() {
            MessageView::Eos(..) => break,
            MessageView::Error(err) => {
                eprintln!("player error: {} ({:?})", err.error(), err.debug());
                rc = 1;
                break;
            }
            MessageView::Element(_) => window.handle_element(&msg),
            _ => {}
        }
    }
    let _ = pipeline.set_state(gst::State::Null);
    rc
}

fn pad_video_size(pad: &gst::Pad) -> Option<VideoSize> {
    let caps = pad.current_caps()?;
    let structure = caps.structure(0)?;
    let width = structure.get::<i32>("width").ok().filter(|v| *v > 0)? as u32;
    let height = structure.get::<i32>("height").ok().filter(|v| *v > 0)? as u32;
    let (par_n, par_d) = structure
        .get::<gst::Fraction>("pixel-aspect-ratio")
        .ok()
        .map(|f| (f.numer(), f.denom()))
        .filter(|(n, d)| *n > 0 && *d > 0)
        .unwrap_or((1, 1));
    Some(VideoSize {
        width,
        height,
        par_n: par_n as u32,
        par_d: par_d as u32,
    })
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let rem = a % b;
        a = b;
        b = rem;
    }
    a.max(1)
}

const BAR_CHECK_EVERY: u64 = 15;
/// 锁定前需要连续采样的次数(15 帧一次,4 次约 1 秒)。
const BAR_SAMPLES: usize = 4;
/// 采样之间允许的波动;超过说明画面还在变,重新采样。
const BAR_SPREAD: i32 = 8;
/// 已锁定后,偏离超过该像素且连续出现,才认为需要重新测量。
const BAR_UNLOCK_DELTA: i32 = 128;
const BAR_UNLOCK_SAMPLES: u32 = 24;
const BAR_LUMA_THRESHOLD: u8 = 24;
const BAR_MIN_WIDTH: usize = 16;

/// 在亮度平面上找左右对称的黑边宽度(像素,偶数);整帧全黑返回 None。
fn detect_side_bars(luma: &[u8], stride: usize, width: usize, height: usize) -> Option<i32> {
    let mut first = width;
    let mut last = 0usize;
    let mut found = false;
    for y in (0..height).step_by(4) {
        let Some(row) = luma.get(y * stride..y * stride + width) else {
            break;
        };
        if let Some(x) = row[..first].iter().position(|v| *v > BAR_LUMA_THRESHOLD) {
            first = x;
            found = true;
        }
        if let Some(x) = row[last..].iter().rposition(|v| *v > BAR_LUMA_THRESHOLD) {
            last += x;
            found = true;
        }
    }
    if !found {
        return None;
    }
    let left = first;
    let right = width - 1 - last;
    let bar = left.min(right) & !1;
    Some(if bar >= BAR_MIN_WIDTH { bar as i32 } else { 0 })
}

#[derive(Default)]
struct BarDetector {
    frames: u64,
    size: Option<(u32, u32)>,
    samples: Vec<i32>,
    locked: Option<i32>,
    applied: i32,
    off_streak: u32,
}

impl BarDetector {
    fn update(&mut self, pad: &gst::Pad, buffer: &gst::BufferRef) -> Option<i32> {
        let n = self.frames;
        self.frames += 1;
        if !n.is_multiple_of(BAR_CHECK_EVERY) {
            return None;
        }
        let debug = std::env::var_os("CAST_BAR_DEBUG").is_some();
        let Some(caps) = pad.current_caps() else {
            if debug {
                eprintln!("bar debug: 没有 caps");
            }
            return None;
        };
        let Ok(info) = gst_video::VideoInfo::from_caps(&caps) else {
            if debug {
                eprintln!("bar debug: VideoInfo 解析失败");
            }
            return None;
        };
        let size = (info.width(), info.height());
        if self.size != Some(size) {
            self.size = Some(size);
            self.samples.clear();
            self.locked = None;
            self.off_streak = 0;
            if self.applied != 0 {
                self.applied = 0;
                return Some(0);
            }
            return None;
        }
        if !matches!(
            info.format(),
            gst_video::VideoFormat::I420 | gst_video::VideoFormat::Yv12 | gst_video::VideoFormat::Nv12
        ) {
            if debug {
                eprintln!("bar debug: 不支持格式 {:?}", info.format());
            }
            return None;
        }
        let Ok(frame) = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info) else {
            if debug {
                eprintln!("bar debug: 无法读取帧");
            }
            return None;
        };
        let Ok(luma) = frame.plane_data(0) else {
            if debug {
                eprintln!("bar debug: 没有亮度平面");
            }
            return None;
        };
        let Some(first_stride) = frame.plane_stride().first() else {
            if debug {
                eprintln!("bar debug: 没有 stride");
            }
            return None;
        };
        let stride = *first_stride as usize;
        let Some(bar) = detect_side_bars(luma, stride, info.width() as usize, info.height() as usize)
        else {
            if debug {
                eprintln!("bar debug: 整帧全黑 {}x{}", info.width(), info.height());
            }
            return None;
        };
        if debug {
            eprintln!("bar debug: 检出 {bar}px, 采样 {} 个", self.samples.len());
        }
        self.decide(bar)
    }

    /// 连续采样稳定后取中位数一次定位并锁定;锁定后不再跟随小幅变化。
    fn decide(&mut self, bar: i32) -> Option<i32> {
        let Some(locked) = self.locked else {
            self.samples.push(bar);
            if self.samples.len() < BAR_SAMPLES {
                return None;
            }
            let (low, high) = self
                .samples
                .iter()
                .fold((i32::MAX, i32::MIN), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
            if high - low > BAR_SPREAD {
                self.samples.remove(0);
                return None;
            }
            let mut sorted = self.samples.clone();
            sorted.sort_unstable();
            let median = sorted[sorted.len() / 2] & !1;
            self.samples.clear();
            self.locked = Some(median);
            if median == self.applied {
                return None;
            }
            self.applied = median;
            return Some(median);
        };
        if (bar - locked).abs() <= BAR_UNLOCK_DELTA {
            self.off_streak = 0;
            return None;
        }
        self.off_streak += 1;
        if self.off_streak >= BAR_UNLOCK_SAMPLES {
            self.locked = None;
            self.samples.clear();
            self.off_streak = 0;
        }
        None
    }
}

fn display_aspect(video: VideoSize) -> (u64, u64) {
    let width = video.width as u64 * video.par_n as u64;
    let height = video.height as u64 * video.par_d.max(1) as u64;
    let divisor = gcd(width, height);
    (width / divisor, height / divisor)
}

fn window_size(video: VideoSize, screen_width: u32, screen_height: u32) -> (u32, u32) {
    let display_width = video.display_width() as f64;
    let display_height = video.height as f64;
    let max_width = screen_width.saturating_sub(WINDOW_MARGIN).max(1) as f64;
    let max_height = screen_height.saturating_sub(WINDOW_MARGIN).max(1) as f64;
    let mut scale = 1.0_f64;
    if display_width > max_width {
        scale = scale.min(max_width / display_width);
    }
    if display_height > max_height {
        scale = scale.min(max_height / display_height);
    }
    let width = (display_width * scale).round().max(1.0) as u32;
    let height = (display_height * scale).round().max(1.0) as u32;
    (width, height)
}

fn apply_window_geometry(xid: u64, video: VideoSize) {
    if xid == 0 {
        return;
    }
    let (aspect_width, aspect_height) = display_aspect(video);
    unsafe {
        let display = xlib::XOpenDisplay(std::ptr::null());
        if display.is_null() {
            eprintln!("window: 无法连接 X11");
            return;
        }
        let screen = xlib::XDefaultScreen(display);
        let screen_width = xlib::XDisplayWidth(display, screen).max(1) as u32;
        let screen_height = xlib::XDisplayHeight(display, screen).max(1) as u32;
        let (width, height) = window_size(video, screen_width, screen_height);
        let mut hints: xlib::XSizeHints = std::mem::zeroed();
        hints.flags = xlib::PAspect;
        hints.min_aspect = xlib::AspectRatio {
            x: aspect_width.min(i32::MAX as u64) as i32,
            y: aspect_height.min(i32::MAX as u64) as i32,
        };
        hints.max_aspect = hints.min_aspect;
        xlib::XSetWMNormalHints(display, xid as xlib::Window, &mut hints);
        let x = (screen_width as i32 - width as i32) / 2;
        let y = (screen_height as i32 - height as i32) / 2;
        xlib::XMoveResizeWindow(
            display,
            xid as xlib::Window,
            x.max(0),
            y.max(0),
            width,
            height,
        );
        xlib::XFlush(display);
        xlib::XCloseDisplay(display);
        println!("window size {width}x{height} aspect {aspect_width}:{aspect_height}");
    }
}

fn add_video_branch(
    pipeline: &gst::Pipeline,
    src: &gst::Pad,
    window: &WindowState,
    debug_overlay: bool,
    fullscreen: bool,
) -> bool {
    let osd = if debug_overlay {
        osd_launch_fragment()
    } else {
        String::new()
    };
    // Xv 在 XWayland 下会把 textoverlay 的 OSD 吞掉;窗口模式用 ximagesink
    // (窗口和视频同尺寸,1:1 显示),全屏则靠 xvimagesink 缩放画面。
    let sink = if fullscreen {
        "xvimagesink sync=false force-aspect-ratio=true"
    } else {
        "ximagesink sync=false force-aspect-ratio=true"
    };
    let desc = format!(
        "queue name=video_queue max-size-buffers=0 max-size-bytes=0 max-size-time=500000000 \
         ! h264parse ! avdec_h264 ! videocrop name=video_crop ! videoconvert name=video_convert{osd} \
         ! {sink}"
    );
    // 不自动 ghost 未连接的 pad:textoverlay 的 text_sink 会抢走名为 sink 的 ghost pad。
    let bin = match gst::parse::bin_from_description(&desc, false) {
        Ok(bin) => bin,
        Err(err) => {
            eprintln!("player: 创建视频分支失败: {err}");
            return false;
        }
    };
    if pipeline.add(&bin).is_err() {
        eprintln!("player: 添加视频分支失败");
        return false;
    }
    let osd_res = bin.by_name(OSD_RES_ELEMENT);
    let osd_fps = bin.by_name(OSD_FPS_ELEMENT);
    for overlay in osd_res.iter().chain(osd_fps.iter()) {
        overlay.set_property("text", "");
    }
    let Some(queue_sink) = bin
        .by_name("video_queue")
        .and_then(|queue| queue.static_pad("sink"))
    else {
        eprintln!("player: 视频分支没有 queue sink pad");
        return false;
    };
    let sink = match gst::GhostPad::builder_with_target(&queue_sink) {
        Ok(builder) => builder.name("sink").build(),
        Err(err) => {
            eprintln!("player: 创建视频分支 ghost pad 失败: {err}");
            return false;
        }
    };
    if bin.add_pad(&sink).is_err() {
        eprintln!("player: 添加视频分支 ghost pad 失败");
        return false;
    }
    if let Err(err) = src.link(&sink) {
        eprintln!("player: 连接视频分支失败: {err:?}");
        return false;
    }
    let count = Arc::new(AtomicU64::new(0));
    let count_probe = count.clone();
    sink.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let n = count_probe.fetch_add(1, Ordering::Relaxed) + 1;
        if n == 1 || n.is_multiple_of(60) {
            let size = info.buffer().map(|buf| buf.size()).unwrap_or(0);
            println!("video buffer #{n} size={size}");
        }
        gst::PadProbeReturn::Ok
    });
    if let Some(crop) = bin.by_name("video_crop")
        && let Some(pad) = crop.static_pad("sink")
    {
        let detector = Mutex::new(BarDetector::default());
        pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            if let Some(buffer) = info.buffer() {
                let bar = detector
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .update(pad, buffer);
                if let Some(bar) = bar {
                    crop.set_property("left", bar);
                    crop.set_property("right", bar);
                    println!("crop side bars {bar}px");
                }
            }
            gst::PadProbeReturn::Ok
        });
    }
    if let Some(convert) = bin.by_name("video_convert")
        && let Some(pad) = convert.static_pad("sink")
    {
        let window = window.clone();
        pad.connect_notify(Some("caps"), move |pad, _| {
            if let Some(video) = pad_video_size(pad) {
                window.update_video_size(video);
            }
        });
        let frames = Arc::new(AtomicU64::new(0));
        let frame_count = frames.clone();
        let osd_tracker = Mutex::new(OsdTracker::new());
        pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            let n = frame_count.fetch_add(1, Ordering::Relaxed) + 1;
            if n == 1 || n.is_multiple_of(60) {
                let (width, height) = match pad.current_caps() {
                    Some(caps) => match caps.structure(0) {
                        Some(s) => (
                            s.get::<i32>("width").unwrap_or(0),
                            s.get::<i32>("height").unwrap_or(0),
                        ),
                        None => (0, 0),
                    },
                    None => (0, 0),
                };
                let size = info.buffer().map(|buf| buf.size()).unwrap_or(0);
                println!("decoded frame #{n} {width}x{height} size={size}");
            }
            if let (Some(res), Some(fps)) = (&osd_res, &osd_fps) {
                osd_tracker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .update(pad, res, fps);
                if n.is_multiple_of(120) && std::env::var_os("CAST_BAR_DEBUG").is_some() {
                    let res_text = res.property::<String>("text");
                    let fps_text = fps.property::<String>("text");
                    eprintln!("osd debug: 分辨率='{res_text}' 帧率='{fps_text}'");
                }
            }
            gst::PadProbeReturn::Ok
        });
    }
    bin.sync_state_with_parent().ok();
    true
}

fn add_audio_branch(pipeline: &gst::Pipeline, src: &gst::Pad) -> bool {
    let factories = [
        ("queue", "audioqueue"),
        ("decodebin", "audiodec"),
        ("audioconvert", "audioconv"),
        ("audioresample", "audiores"),
        ("pulsesink", "audiosink"),
    ];
    let mut elems = Vec::new();
    for (factory, name) in factories {
        let element = match gst::ElementFactory::make(factory).name(name).build() {
            Ok(element) => element,
            Err(_) => {
                eprintln!("player: 找不到元素 {factory}");
                return false;
            }
        };
        if pipeline.add(&element).is_err() {
            eprintln!("player: 添加音频元素失败: {factory}");
            return false;
        }
        elems.push(element);
    }
    let queue = &elems[0];
    let dec = &elems[1];
    let conv = &elems[2];
    let res = &elems[3];
    let sink = &elems[4];
    if queue.link(dec).is_err() || conv.link(res).is_err() || res.link(sink).is_err() {
        eprintln!("player: 音频分支内部连接失败");
        return false;
    }
    let Some(sink_pad) = queue.static_pad("sink") else {
        eprintln!("player: 音频分支没有 sink pad");
        return false;
    };
    if src.link(&sink_pad).is_err() {
        eprintln!("player: 连接音频分支失败");
        return false;
    }
    let conv_clone = conv.clone();
    dec.connect_pad_added(move |_, pad| {
        let Some(conv_sink) = conv_clone.static_pad("sink") else {
            return;
        };
        if pad.link(&conv_sink).is_err() {
            eprintln!("player: 解码后连接音频分支失败");
        }
    });
    for element in &elems {
        element.sync_state_with_parent().ok();
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(width: u32, height: u32) -> VideoSize {
        VideoSize {
            width,
            height,
            par_n: 1,
            par_d: 1,
        }
    }

    #[test]
    fn detects_symmetric_side_bars() {
        let (w, h) = (192usize, 108usize);
        let mut luma = vec![0u8; w * h];
        for y in 0..h {
            for x in 72..120 {
                luma[y * w + x] = 200;
            }
        }
        assert_eq!(detect_side_bars(&luma, w, w, h), Some(72));
        assert_eq!(detect_side_bars(&vec![0u8; w * h], w, w, h), None);
    }

    #[test]
    fn locks_once_after_stable_samples() {
        let mut d = BarDetector::default();
        for _ in 0..BAR_SAMPLES - 1 {
            assert_eq!(d.decide(720), None);
        }
        assert_eq!(d.decide(720), Some(720));
        for _ in 0..500 {
            assert_eq!(d.decide(716), None);
        }
    }

    #[test]
    fn waits_for_next_stable_window_when_samples_disagree() {
        let mut d = BarDetector::default();
        assert_eq!(d.decide(720), None);
        assert_eq!(d.decide(700), None);
        assert_eq!(d.decide(720), None);
        assert_eq!(d.decide(700), None);
        assert_eq!(d.decide(720), None);
        assert_eq!(d.decide(720), None);
        assert_eq!(d.decide(720), None);
        assert_eq!(d.decide(720), Some(720));
    }

    #[test]
    fn re_measures_only_after_sustained_large_change() {
        let mut d = BarDetector::default();
        for _ in 0..BAR_SAMPLES {
            d.decide(720);
        }
        for _ in 0..BAR_UNLOCK_SAMPLES {
            assert_eq!(d.decide(0), None);
        }
        for _ in 0..BAR_SAMPLES - 1 {
            assert_eq!(d.decide(0), None);
        }
        assert_eq!(d.decide(0), Some(0));
    }

    #[test]
    fn keeps_native_size_when_it_fits() {
        assert_eq!(window_size(video(1920, 1080), 3840, 2160), (1920, 1080));
        assert_eq!(window_size(video(1280, 720), 1920, 1080), (1280, 720));
    }

    #[test]
    fn scales_down_to_screen_height_minus_margin() {
        assert_eq!(window_size(video(3840, 2160), 3840, 2160), (3662, 2060));
    }

    #[test]
    fn scales_down_to_screen_width_when_needed() {
        assert_eq!(window_size(video(5120, 1440), 3840, 2160), (3740, 1052));
    }

    #[test]
    fn portrait_video_is_limited_by_height() {
        assert_eq!(window_size(video(1080, 1920), 1920, 1080), (551, 980));
    }

    #[test]
    fn applies_pixel_aspect_ratio() {
        let anamorphic = VideoSize {
            width: 720,
            height: 576,
            par_n: 4,
            par_d: 3,
        };
        assert_eq!(display_aspect(anamorphic), (5, 3));
        assert_eq!(anamorphic.display_width(), 960);
    }

    #[test]
    fn formats_osd_resolution_and_fps() {
        assert_eq!(format_resolution(video(1920, 1080)), "1920×1080");
        assert_eq!(format_resolution(video(720, 576)), "720×576");
        assert_eq!(format_fps(0, Duration::from_secs(1)), None);
        assert_eq!(
            format_fps(30, Duration::from_millis(500)).as_deref(),
            Some("60 FPS")
        );
        assert_eq!(
            format_fps(300, Duration::from_secs(5)).as_deref(),
            Some("60 FPS")
        );
        assert_eq!(
            format_fps(15, Duration::from_millis(500)).as_deref(),
            Some("30 FPS")
        );
    }
}
