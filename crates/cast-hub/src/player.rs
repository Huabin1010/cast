use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::AppSrc;
use gstreamer_video as gst_video;
use gstreamer_video::VideoFrameExt;
use x11::xlib;

const WINDOW_MARGIN: u32 = 100;
const OSD_COLOR: u32 = 0xff00ff00;
const OSD_UPDATE: Duration = Duration::from_millis(500);
const LELINK_SCALE: &str = "videoscale name=lelink_scale add-borders=true";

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
            if add_video_branch(
                &pipeline_for_pad,
                pad,
                &window_for_pad,
                debug_overlay,
                fullscreen,
                CropMode::SideBars,
            ) {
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

pub(crate) struct MirrorPlayer {
    pipeline: gst::Pipeline,
    input: AppSrc,
    bus: gst::Bus,
    window: WindowState,
    decoded: Arc<AtomicBool>,
    redraw: ResizeRedraw,
}

impl MirrorPlayer {
    pub(crate) fn new(fullscreen: bool, overlay: bool) -> anyhow::Result<Self> {
        gst::init()?;
        let pipeline = gst::Pipeline::new();
        let input = AppSrc::builder()
            .caps(
                &gst::Caps::builder("video/x-h264")
                    .field("stream-format", "byte-stream")
                    .build(),
            )
            .format(gst::Format::Time)
            .is_live(true)
            .do_timestamp(true)
            .build();
        pipeline.add(&input)?;
        let window = WindowState::new(fullscreen);
        let src = input.static_pad("src").expect("appsrc has a source pad");
        anyhow::ensure!(
            add_video_branch(
                &pipeline,
                &src,
                &window,
                overlay,
                false,
                CropMode::PortraitOnly
            ),
            "创建镜像视频分支失败"
        );
        let decoded = Arc::new(AtomicBool::new(false));
        let flag = decoded.clone();
        let pad = pipeline
            .by_name("video_convert")
            .and_then(|element| element.static_pad("src"))
            .ok_or_else(|| anyhow::anyhow!("找不到镜像视频输出"))?;
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            flag.store(true, Ordering::Relaxed);
            gst::PadProbeReturn::Remove
        });
        let scale = pipeline
            .by_name("lelink_scale")
            .ok_or_else(|| anyhow::anyhow!("找不到镜像缩放器"))?;
        let bus = pipeline.bus().expect("pipeline has a bus");
        let player = Self {
            pipeline,
            input,
            bus,
            window,
            decoded,
            redraw: ResizeRedraw::new(&scale),
        };
        player.pipeline.set_state(gst::State::Playing)?;
        Ok(player)
    }

    pub(crate) fn push(&self, bytes: Vec<u8>) -> anyhow::Result<()> {
        self.poll()?;
        anyhow::ensure!(
            self.input.current_level_bytes() < 8 * 1024 * 1024,
            "镜像解码队列已满"
        );
        self.input.push_buffer(gst::Buffer::from_mut_slice(bytes))?;
        Ok(())
    }

    pub(crate) fn decoded(&self) -> bool {
        self.decoded.load(Ordering::Relaxed)
    }

    pub(crate) fn poll(&self) -> anyhow::Result<()> {
        while let Some(msg) = self.bus.pop() {
            match msg.view() {
                gst::MessageView::Error(err) => anyhow::bail!("镜像播放失败: {}", err.error()),
                gst::MessageView::Eos(..) => anyhow::bail!("镜像播放已结束"),
                gst::MessageView::Element(_) => self.window.handle_element(&msg),
                _ => {}
            }
        }
        self.redraw.refresh()?;
        Ok(())
    }
}

impl Drop for MirrorPlayer {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

struct ResizeRedraw {
    input: gst::Pad,
    output: gst::Pad,
    last: Arc<Mutex<Option<gst::Buffer>>>,
}

impl ResizeRedraw {
    fn new(scale: &gst::Element) -> Self {
        let input = scale.static_pad("sink").expect("videoscale has a sink pad");
        let output = scale
            .static_pad("src")
            .expect("videoscale has a source pad");
        let last = Arc::new(Mutex::new(None));
        let cache = last.clone();
        input.add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
            move |_, probe| {
                let mut cached = cache.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(buffer) = probe.buffer() {
                    *cached = Some(buffer.clone());
                } else if probe.event().is_some_and(|event| {
                    matches!(
                        event.view(),
                        gst::EventView::Caps(_) | gst::EventView::StreamStart(_)
                    )
                }) {
                    *cached = None;
                }
                gst::PadProbeReturn::Ok
            },
        );
        Self {
            input,
            output,
            last,
        }
    }

    fn refresh(&self) -> Result<(), gst::FlowError> {
        if !self.output.needs_reconfigure() {
            return Ok(());
        }
        // Serialize replay with incoming frames and caps. A fresh frame may
        // already have handled the resize by the time we acquire the lock.
        let _stream = self.input.stream_lock();
        if self.output.needs_reconfigure() {
            let buffer = self.last.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(buffer) = buffer {
                self.input.chain(buffer)?;
            }
        }
        Ok(())
    }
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

const BAR_ROWS: usize = 24;
const BAR_SPREAD: i32 = 8;
const BAR_WIDEN_DELTA: i32 = 16;
const BAR_LUMA_THRESHOLD: u8 = 24;
const BAR_MIN_WIDTH: i32 = 16;
const BAR_WIDEN_FRAMES: u8 = 2;
const BAR_NARROW_FRAMES: u8 = 4;

#[derive(Clone, Copy)]
enum CropMode {
    SideBars,
    PortraitOnly,
}

impl CropMode {
    fn minimum_crop(self, info: &gst_video::VideoInfo) -> i32 {
        match self {
            Self::SideBars => BAR_MIN_WIDTH,
            // LeLink embeds a portrait viewport in a landscape canvas. Dark edges
            // of a landscape scene must not resize the window within that orientation.
            Self::PortraitOnly => {
                let par = info.par();
                let portrait_max_width = (i64::from(info.height()) * i64::from(par.denom().max(1))
                    - 1)
                    / i64::from(par.numer().max(1));
                let crop = (i64::from(info.width()) - portrait_max_width + 1) / 2;
                crop.max(i64::from(BAR_MIN_WIDTH)) as i32
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BarObservation {
    limit: i32,
    confirmed_edges: bool,
}

fn detect_side_bars(
    luma: &[u8],
    stride: usize,
    width: usize,
    height: usize,
) -> Option<BarObservation> {
    let rows = height.min(BAR_ROWS);
    if width <= 2 * BAR_MIN_WIDTH as usize || stride < width || rows < 3 {
        return None;
    }
    let mut left = [width; 2];
    let mut right = [width; 2];
    let mut edges = [(width, width); BAR_ROWS];
    let mut active = 0;
    for (i, edges) in edges[..rows].iter_mut().enumerate() {
        let y = (2 * i + 1) * height / (2 * rows);
        let start = y.checked_mul(stride)?;
        let row = luma.get(start..start.checked_add(width)?)?;
        let lit = |v: &u8| *v > BAR_LUMA_THRESHOLD;
        let cluster = |pixels: &[u8]| pixels.iter().filter(|p| lit(p)).count() >= 3;
        let Some((block, pixels)) = row.chunks(8).enumerate().find(|(_, p)| cluster(p)) else {
            continue;
        };
        let mut l = block * 8 + pixels.iter().position(lit)?;
        // A real edge can start with one or two lit pixels in the previous block.
        for _ in 0..2 {
            if l > 0 && lit(&row[l - 1]) {
                l -= 1;
            }
        }
        let Some((block, pixels)) = row.rchunks(8).enumerate().find(|(_, p)| cluster(p)) else {
            continue;
        };
        let mut r = block * 8 + pixels.iter().rev().position(lit)?;
        for _ in 0..2 {
            if r + 1 < width && lit(&row[width - 2 - r]) {
                r += 1;
            }
        }
        track_edge(&mut left, l);
        track_edge(&mut right, r);
        *edges = (l, r);
        active += 1;
    }
    if active < 3 {
        return None;
    }
    // The second-outermost row rejects one noisy scanline. A new crop also
    // needs recurring boundaries, not merely a symmetric bright object.
    let bar = left[1].min(right[1]) & !1;
    let tolerance = (width / 128).max(8);
    let support = |edge: fn(&(usize, usize)) -> usize, target| {
        edges[..rows]
            .chunks(rows.div_ceil(3))
            .filter(|band| {
                band.iter()
                    .any(|pair| edge(pair).abs_diff(target) <= tolerance)
            })
            .count()
            >= 2
            && edges[..rows]
                .iter()
                .filter(|pair| edge(pair).abs_diff(target) <= tolerance)
                .count()
                >= (rows / 4).max(2)
    };
    let solid_edges = left[1].abs_diff(right[1]) <= 2 * tolerance
        && support(|pair| pair.0, left[1])
        && support(|pair| pair.1, right[1]);
    Some(BarObservation {
        limit: if bar >= BAR_MIN_WIDTH as usize {
            bar as i32
        } else {
            0
        },
        confirmed_edges: solid_edges && width - 2 * bar >= width.min(height) / 4,
    })
}

fn track_edge(edges: &mut [usize; 2], value: usize) {
    if value <= edges[0] {
        *edges = [value, edges[0]];
    } else if value < edges[1] {
        edges[1] = value;
    }
}

struct PendingCrop {
    min: i32,
    max: i32,
    frames: u8,
}

#[derive(Default)]
struct CropPolicy {
    applied: i32,
    widen: u8,
    narrow: Option<PendingCrop>,
}

impl CropPolicy {
    fn update(&mut self, observation: Option<BarObservation>, minimum_crop: i32) -> Option<i32> {
        let Some(BarObservation {
            limit,
            confirmed_edges,
        }) = observation
        else {
            self.widen = 0;
            self.narrow = None;
            return None;
        };
        // Losing part of the image is worse than showing padding during a rotation.
        if limit < self.applied && (limit == 0 || self.applied - limit > BAR_WIDEN_DELTA) {
            self.narrow = None;
            self.widen += 1;
            if (limit == 0 && confirmed_edges) || self.widen >= BAR_WIDEN_FRAMES {
                self.widen = 0;
                self.applied = 0;
                return Some(0);
            }
            return None;
        }
        self.widen = 0;
        // Once cropped, dark content inside the viewport is not evidence that it shrank.
        if self.applied != 0 || !confirmed_edges || limit < minimum_crop {
            self.narrow = None;
            return None;
        }
        let next = match self.narrow.take() {
            Some(pending) if pending.max.max(limit) - pending.min.min(limit) <= BAR_SPREAD => {
                PendingCrop {
                    min: pending.min.min(limit),
                    max: pending.max.max(limit),
                    frames: pending.frames + 1,
                }
            }
            _ => PendingCrop {
                min: limit,
                max: limit,
                frames: 1,
            },
        };
        if next.frames >= BAR_NARROW_FRAMES {
            self.applied = next.min;
            Some(next.min)
        } else {
            self.narrow = Some(next);
            None
        }
    }
}

fn measure_bars(info: &gst_video::VideoInfo, buffer: &gst::BufferRef) -> Option<BarObservation> {
    if info.width() <= info.height()
        || !matches!(
            info.format(),
            gst_video::VideoFormat::I420
                | gst_video::VideoFormat::Yv12
                | gst_video::VideoFormat::Nv12
        )
    {
        return None;
    }
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, info).ok()?;
    detect_side_bars(
        frame.plane_data(0).ok()?,
        usize::try_from(frame.plane_stride()[0]).ok()?,
        info.width() as usize,
        info.height() as usize,
    )
}

fn install_auto_crop(crop: &gst::Element, mode: CropMode) {
    let Some(pad) = crop.static_pad("sink") else {
        return;
    };
    let state = Mutex::new((None, CropPolicy::default()));
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
        move |pad, probe| {
            let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
            let (info, policy) = &mut *state;
            let change = if let Some(buffer) = probe.buffer() {
                info.as_ref().and_then(|info| {
                    policy.update(measure_bars(info, buffer), mode.minimum_crop(info))
                })
            } else if let Some(gst::EventView::Caps(event)) = probe.event().map(|e| e.view()) {
                let new_info = gst_video::VideoInfo::from_caps(event.caps()).ok();
                let layout = |info: &gst_video::VideoInfo| {
                    (
                        info.width(),
                        info.height(),
                        info.format(),
                        mode.minimum_crop(info),
                    )
                };
                let changed = info.as_ref().map(layout) != new_info.as_ref().map(layout);
                *info = new_info;
                if !changed {
                    return gst::PadProbeReturn::Ok;
                }
                let was_cropped = policy.applied != 0;
                *policy = CropPolicy::default();
                was_cropped.then_some(0)
            } else {
                return gst::PadProbeReturn::Ok;
            };
            drop(state);
            if let Some(bar) = change
                && let Some(crop) = pad.parent_element()
            {
                crop.set_properties(&[("left", &bar), ("right", &bar)]);
                println!("crop side bars {bar}px");
            }
            gst::PadProbeReturn::Ok
        },
    );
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
    crop_mode: CropMode,
) -> bool {
    let osd = if debug_overlay {
        osd_launch_fragment()
    } else {
        String::new()
    };
    let (scale, sink) = match (crop_mode, fullscreen) {
        // Keep ximagesink for LeLink's OSD. It requests new caps on resize but
        // needs a scaler after crop and OSD to render at the requested size.
        (CropMode::PortraitOnly, _) => (Some(LELINK_SCALE), "ximagesink"),
        (_, true) => (None, "xvimagesink"),
        (_, false) => (None, "ximagesink"),
    };
    let scale = scale.map_or_else(String::new, |s| format!(" ! {s}"));
    let desc = format!(
        "queue name=video_queue max-size-buffers=0 max-size-bytes=0 max-size-time=500000000 \
         ! h264parse ! avdec_h264 ! videocrop name=video_crop ! videoconvert name=video_convert{osd}{scale} \
         ! {sink} sync=false force-aspect-ratio=true"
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
    if let Some(crop) = bin.by_name("video_crop") {
        install_auto_crop(&crop, crop_mode);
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
    fn detects_side_bars_without_counting_stride_padding_or_noise() {
        let (w, h, stride) = (191, 108, 200);
        let mut luma = vec![255; stride * h];
        for row in luma.chunks_exact_mut(stride) {
            row[..w].fill(16);
            row[73..w - 73].fill(120);
            row[0] = 255;
        }
        luma[2 * stride..2 * stride + 8].fill(255);
        assert_eq!(detect_side_bars(&luma, stride, w, h), bars(72));
        assert_eq!(detect_side_bars(&vec![16; stride * h], stride, w, h), None);
        assert_eq!(detect_side_bars(&luma[..stride], stride, w, h), None);
    }

    fn bars(limit: i32) -> Option<BarObservation> {
        Some(BarObservation {
            limit,
            confirmed_edges: true,
        })
    }

    #[test]
    fn does_not_crop_around_subtitles_or_one_sided_content() {
        let (w, h) = (192, 108);
        let mut luma = vec![16; w * h];
        for row in luma.chunks_exact_mut(w).skip(84).take(18) {
            row[48..144].fill(180);
        }
        let subtitle = detect_side_bars(&luma, w, w, h).unwrap();
        assert!(!subtitle.confirmed_edges);
        for row in luma.chunks_exact_mut(w) {
            row[0..24].fill(180);
        }
        let asymmetric = detect_side_bars(&luma, w, w, h).unwrap();
        assert_eq!(asymmetric.limit, 0);
        assert!(!asymmetric.confirmed_edges);
        let mut policy = CropPolicy::default();
        for _ in 0..10 {
            assert_eq!(policy.update(Some(subtitle), BAR_MIN_WIDTH), None);
        }
        for _ in 0..BAR_NARROW_FRAMES {
            policy.update(bars(72), BAR_MIN_WIDTH);
        }
        assert_eq!(policy.update(Some(asymmetric), BAR_MIN_WIDTH), None);
        assert_eq!(policy.update(Some(asymmetric), BAR_MIN_WIDTH), Some(0));
    }

    #[test]
    fn waits_for_stable_crop_and_holds_it_during_dark_frames_and_jitter() {
        let mut policy = CropPolicy::default();
        for limit in [710, 712, 680, 710, 714, 708] {
            assert_eq!(policy.update(bars(limit), BAR_MIN_WIDTH), None);
        }
        assert_eq!(policy.update(None, BAR_MIN_WIDTH), None);
        for limit in [710, 714, 708] {
            assert_eq!(policy.update(bars(limit), BAR_MIN_WIDTH), None);
        }
        assert_eq!(policy.update(bars(712), BAR_MIN_WIDTH), Some(708));
        for _ in 0..5 {
            assert_eq!(policy.update(None, BAR_MIN_WIDTH), None);
            assert_eq!(policy.update(bars(704), BAR_MIN_WIDTH), None);
            assert_eq!(policy.update(bars(714), BAR_MIN_WIDTH), None);
        }
        for _ in 0..6 {
            assert_eq!(policy.update(bars(780), BAR_MIN_WIDTH), None);
        }
        assert_eq!(policy.applied, 708);
        assert_eq!(policy.update(bars(0), BAR_MIN_WIDTH), Some(0));
    }

    #[test]
    fn lelink_crop_requires_a_portrait_display_aspect() {
        gst::init().unwrap();
        let info = |par| {
            gst_video::VideoInfo::builder(gst_video::VideoFormat::I420, 1920, 1080)
                .par(par)
                .build()
                .unwrap()
        };
        assert_eq!(
            CropMode::SideBars.minimum_crop(&info(gst::Fraction::new(1, 1))),
            16
        );
        assert_eq!(
            CropMode::PortraitOnly.minimum_crop(&info(gst::Fraction::new(1, 1))),
            421
        );
        assert_eq!(
            CropMode::PortraitOnly.minimum_crop(&info(gst::Fraction::new(4, 3))),
            556
        );
    }

    #[test]
    fn lelink_crop_pipeline_switches_orientation_without_landscape_jitter() {
        gst::init().unwrap();
        let pipeline = gst::parse::launch(
            "appsrc name=src format=time ! videocrop name=crop ! appsink name=sink sync=false",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let src = pipeline
            .by_name("src")
            .unwrap()
            .downcast::<AppSrc>()
            .unwrap();
        let sink = pipeline
            .by_name("sink")
            .unwrap()
            .downcast::<gstreamer_app::AppSink>()
            .unwrap();
        install_auto_crop(&pipeline.by_name("crop").unwrap(), CropMode::PortraitOnly);
        let info = |w, h| {
            gst_video::VideoInfo::builder(gst_video::VideoFormat::I420, w, h)
                .build()
                .unwrap()
        };
        let landscape = info(1920, 1080);
        src.set_caps(Some(&landscape.to_caps().unwrap()));
        pipeline.set_state(gst::State::Playing).unwrap();

        let mut frame = 0;
        let mut send = |info: &gst_video::VideoInfo, bar: usize, luma: u8| {
            let mut bytes = vec![128; info.size()];
            let stride = info.stride()[0] as usize;
            let width = info.width() as usize;
            for row in bytes[..stride * info.height() as usize].chunks_exact_mut(stride) {
                row[..width].fill(16);
                row[bar..width - bar].fill(luma);
            }
            let mut buffer = gst::Buffer::from_mut_slice(bytes);
            buffer
                .get_mut()
                .unwrap()
                .set_pts(gst::ClockTime::from_mseconds(frame * 16));
            frame += 1;
            src.push_buffer(buffer).unwrap();
            sink.try_pull_sample(gst::ClockTime::from_seconds(2))
                .map(|sample| {
                    let output = gst_video::VideoInfo::from_caps(sample.caps().unwrap()).unwrap();
                    (output.width(), output.height())
                })
        };
        let full = Some((1920, 1080));
        let cropped = Some((500, 1080));
        let mut output = Vec::new();
        let mut expected = Vec::new();
        for landscape_bar in [0, 170] {
            for _ in 0..4 {
                output.push(send(&landscape, 710, 120));
            }
            output.push(send(&landscape, 0, 16));
            expected.extend([full, full, full, cropped, cropped]);
            if landscape_bar > 0 {
                output.push(send(&landscape, landscape_bar, 120));
                expected.push(cropped);
            }
            output.push(send(&landscape, landscape_bar, 120));
            expected.push(full);
            for bar in [166, 0, 170, 0, 162, 420, 0] {
                for _ in 0..8 {
                    output.push(send(&landscape, bar, 120));
                    expected.push(full);
                }
            }
        }
        for _ in 0..4 {
            output.push(send(&landscape, 710, 120));
        }
        let portrait = info(500, 1080);
        src.set_caps(Some(&portrait.to_caps().unwrap()));
        output.push(send(&portrait, 0, 120));
        pipeline.set_state(gst::State::Null).unwrap();
        expected.extend([full, full, full, cropped, cropped]);
        assert_eq!(output, expected);
    }

    #[test]
    fn lelink_scaling_keeps_aspect_when_switching_orientation() {
        gst::init().unwrap();
        let pipeline = gst::parse::launch(&format!(
            "appsrc name=src format=time ! {LELINK_SCALE} ! \
             video/x-raw,width=64,height=36,pixel-aspect-ratio=1/1 ! appsink name=sink sync=false"
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let src = pipeline
            .by_name("src")
            .unwrap()
            .downcast::<AppSrc>()
            .unwrap();
        let sink = pipeline
            .by_name("sink")
            .unwrap()
            .downcast::<gstreamer_app::AppSink>()
            .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();

        let mut observed = Vec::new();
        for (width, height) in [(16, 9), (8, 16), (16, 9)] {
            let info = gst_video::VideoInfo::builder(gst_video::VideoFormat::Rgbx, width, height)
                .build()
                .unwrap();
            src.set_caps(Some(&info.to_caps().unwrap()));
            src.push_buffer(gst::Buffer::from_mut_slice(vec![255; info.size()]))
                .unwrap();
            let sample = sink
                .try_pull_sample(gst::ClockTime::from_seconds(2))
                .unwrap();
            let map = sample.buffer().unwrap().map_readable().unwrap();
            let row = &map.as_slice()[18 * 64 * 4..19 * 64 * 4];
            let bright = row.chunks_exact(4).map(|pixel| pixel[0] > 240);
            observed.push(bright.collect::<Vec<_>>());
        }
        pipeline.set_state(gst::State::Null).unwrap();
        let landscape = vec![true; 64];
        let portrait = (0..64).map(|x| (23..41).contains(&x)).collect();
        assert_eq!(observed, [landscape.clone(), portrait, landscape]);
    }

    #[test]
    fn lelink_redraws_last_frame_on_resize_without_new_input() {
        gst::init().unwrap();
        let pipeline = gst::parse::launch(&format!(
            "appsrc name=src is-live=true format=time caps=video/x-raw,format=RGBx,width=16,height=9,framerate=30/1 ! \
             {LELINK_SCALE} ! capsfilter name=viewport ! appsink name=output sync=false"
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let viewport = pipeline.by_name("viewport").unwrap();
        let resize = |width: i32, height: i32| {
            viewport.set_property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", width)
                    .field("height", height)
                    .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
                    .build(),
            );
        };
        let redraw = ResizeRedraw::new(&pipeline.by_name("lelink_scale").unwrap());
        let src = pipeline
            .by_name("src")
            .unwrap()
            .downcast::<AppSrc>()
            .unwrap();
        let output = pipeline
            .by_name("output")
            .unwrap()
            .downcast::<gstreamer_app::AppSink>()
            .unwrap();
        resize(16, 9);
        pipeline.set_state(gst::State::Playing).unwrap();
        src.push_buffer(gst::Buffer::from_mut_slice(vec![255; 16 * 9 * 4]))
            .unwrap();
        let mut sizes = Vec::new();
        for (width, height) in [(16, 9), (64, 36), (16, 9)] {
            resize(width, height);
            redraw.refresh().unwrap();
            let sample = output.try_pull_sample(gst::ClockTime::from_seconds(1));
            sizes.push(sample.map(|sample| {
                let frame_info = gst_video::VideoInfo::from_caps(sample.caps().unwrap()).unwrap();
                let map = sample.buffer().unwrap().map_readable().unwrap();
                assert_eq!(map.as_slice()[0], 255);
                (frame_info.width(), frame_info.height())
            }));
        }
        pipeline.set_state(gst::State::Null).unwrap();
        assert_eq!(sizes, [Some((16, 9)), Some((64, 36)), Some((16, 9))]);
    }

    #[test]
    #[ignore = "requires an isolated X11 display and xdotool"]
    fn lelink_redraws_paused_x11_window_after_resize() {
        gst::init().unwrap();
        let pipeline = gst::parse::launch(&format!(
            "appsrc name=src is-live=true format=time caps=video/x-raw,format=RGBx,width=320,height=180,framerate=30/1 ! \
             videoconvert ! {LELINK_SCALE} ! ximagesink name=output sync=false force-aspect-ratio=true"
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let redraw = ResizeRedraw::new(&pipeline.by_name("lelink_scale").unwrap());
        let src = pipeline
            .by_name("src")
            .unwrap()
            .downcast::<AppSrc>()
            .unwrap();
        let output = pipeline.by_name("output").unwrap();
        let sink = output.static_pad("sink").unwrap();
        let window = WindowState::new(false);
        let bus = pipeline.bus().unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        src.push_buffer(gst::Buffer::from_mut_slice(vec![255; 320 * 180 * 4]))
            .unwrap();
        let (_, state, _) = pipeline.state(gst::ClockTime::from_seconds(2));
        assert_eq!(state, gst::State::Playing);
        while let Some(msg) = bus.pop() {
            window.handle_element(&msg);
        }
        let xid = window.inner.lock().unwrap().xid;
        assert_ne!(xid, 0);
        for size in [video(640, 360), video(240, 135)] {
            assert!(
                std::process::Command::new("xdotool")
                    .args([
                        "windowsize",
                        &xid.to_string(),
                        &size.width.to_string(),
                        &size.height.to_string()
                    ])
                    .status()
                    .unwrap()
                    .success()
            );
            let deadline = Instant::now() + Duration::from_secs(2);
            while pad_video_size(&sink) != Some(size) && Instant::now() < deadline {
                redraw.refresh().unwrap();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(pad_video_size(&sink), Some(size));
        }
        pipeline.set_state(gst::State::Null).unwrap();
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
