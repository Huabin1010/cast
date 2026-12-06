use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cast_core::config::{self, Config};
use cast_core::ipc::{self, ReceiverStatus, Status};
use cast_core::netmode;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::base::motion::{Transition, transition};
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::group_box::GroupBox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::status_bar::StatusBar;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    Disableable as _, Icon, IconName, Sizable as _, Size, TitleBar, WindowExt as _,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, Div, Entity, Focusable as _, FontWeight,
    Hsla, InteractiveElement as _, IntoElement, ParentElement as _, Point, Render, RenderImage,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, WindowBounds,
    WindowDecorations, WindowOptions, div, img, prelude::FluentBuilder as _, px, rgb,
};

mod locale;
mod single_instance;
mod theme_colors;
mod tray;
mod tray_icon;
mod update;

use locale::Language;
use single_instance::Launch;
use theme_colors::{Palette, ThemeChoice, UiPrefs, apply_theme};
use tray::{TrayAction, TrayBridge, TrayReceiver, TraySnapshot, TrayState};

const APP_ID: &str = "cast-gui";

fn main() {
    let instance = match Launch::acquire() {
        Launch::Primary(instance) => Some(instance),
        Launch::Forwarded => return,
        Launch::Standalone => None,
    };

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let prefs = UiPrefs::load();
            cx.set_app_identity(APP_ID, prefs.language.name());
            // 先按上次选择设定主题，避免窗口首次绘制时闪一下浅色。
            apply_theme(prefs.theme, None, cx);
            let options = WindowOptions {
                app_id: Some(APP_ID.to_string()),
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: gpui_kit::size(px(1120.), px(820.)),
                })),
                window_min_size: Some(gpui_kit::size(px(820.), px(560.))),
                window_decorations: Some(WindowDecorations::Client),
                titlebar: Some(gpui_kit::TitlebarOptions {
                    title: Some(prefs.language.name().into()),
                    ..TitleBar::title_bar_options()
                }),
                ..TitleBar::window_options()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                let hub: Arc<dyn HubApi> = Arc::new(RealHub::new(ipc::hub_socket_path()));
                let net: Arc<dyn NetmodeApi> = Arc::new(RealNetmode);
                cx.new(|cx| CastApp::new(window, cx, hub, net, prefs, true))
            })
            .expect("cannot open the Cast Center window");

            if let Some(instance) = instance {
                let (show_tx, mut show_rx) = futures::channel::mpsc::unbounded();
                instance.listen(move || {
                    let _ = show_tx.unbounded_send(());
                });
                cx.spawn(async move |cx| {
                    while show_rx.recv().await.is_ok() {
                        cx.update(|cx| {
                            cx.activate(true);
                            for window in cx.windows() {
                                let _ = window.update(cx, |_, window, _| window.activate_window());
                            }
                        });
                    }
                })
                .detach();
            }
        });
}

pub trait HubApi: Send + Sync {
    fn status(&self) -> Result<Status, String>;
    fn logs(&self, n: usize) -> Result<Vec<String>, String>;
    fn command(&self, line: &str) -> Result<(), String>;
}

pub trait NetmodeApi: Send + Sync {
    fn current(&self) -> netmode::Status;
    fn switch(&self, mode: &str) -> Result<(), NetSwitchError>;
    fn path(&self) -> String;
}

pub enum NetSwitchError {
    Launch(std::io::Error),
    Cancelled,
    Failed(Option<i32>, String),
}

impl NetSwitchError {
    fn message(self, lang: Language) -> String {
        match self {
            Self::Launch(err) => lang.pick(
                format!("无法执行 pkexec: {err}"),
                format!("Cannot run pkexec: {err}"),
            ),
            Self::Cancelled => lang.pick("已取消授权", "Authorization cancelled").into(),
            Self::Failed(_, detail) if !detail.is_empty() => detail,
            Self::Failed(code, _) => lang.pick(
                format!("网络模式切换失败，退出码 {code:?}"),
                format!("Could not switch network mode (exit code {code:?})"),
            ),
        }
    }
}

pub struct RealHub {
    socket: PathBuf,
}

impl RealHub {
    pub fn new(socket: PathBuf) -> Self {
        Self { socket }
    }
}

impl HubApi for RealHub {
    fn status(&self) -> Result<Status, String> {
        ipc::status_json(&self.socket)
    }

    fn logs(&self, n: usize) -> Result<Vec<String>, String> {
        ipc::logs(&self.socket, n)
    }

    fn command(&self, line: &str) -> Result<(), String> {
        ipc::command(&self.socket, line)
    }
}

fn start_cast_hub() -> Result<(), String> {
    let user_unit = Command::new("systemctl")
        .args(["--user", "enable", "--now", "cast-hub.service"])
        .status();
    if let Ok(status) = user_unit
        && status.success()
    {
        return Ok(());
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("/tmp/cast-hub.log");
    let mut cmd = Command::new("setsid");
    cmd.arg("cast-hub").arg("run");
    if let Ok(log) = log {
        let err = log.try_clone();
        cmd.stdout(log);
        if let Ok(err) = err {
            cmd.stderr(err);
        }
    }
    cmd.spawn().map(|_| ()).map_err(|err| err.to_string())
}

fn wait_for_hub(hub: &Arc<dyn HubApi>, attempts: u32) -> Result<Status, String> {
    let mut last = String::new();
    for _ in 0..attempts {
        match hub.status() {
            Ok(status) => return Ok(status),
            Err(err) => last = err,
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err(last)
}

pub struct RealNetmode;

impl NetmodeApi for RealNetmode {
    fn current(&self) -> netmode::Status {
        netmode::current()
    }

    fn switch(&self, mode: &str) -> Result<(), NetSwitchError> {
        let path = netmode_binary();
        let output = Command::new("pkexec")
            .arg(&path)
            .arg(mode)
            .output()
            .map_err(NetSwitchError::Launch)?;
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if output.status.success() {
            Ok(())
        } else if output.status.code() == Some(126) {
            Err(NetSwitchError::Cancelled)
        } else {
            Err(NetSwitchError::Failed(
                output.status.code(),
                if stderr.is_empty() { stdout } else { stderr },
            ))
        }
    }

    fn path(&self) -> String {
        netmode_binary()
    }
}

fn netmode_binary() -> String {
    if let Ok(path) = std::env::var("CAST_NETMODE")
        && !path.is_empty()
    {
        return path;
    }
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            let candidate = Path::new(dir).join("cast-netmode");
            if candidate.is_file() {
                return candidate.display().to_string();
            }
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let candidate = dir.join("cast-netmode");
        if candidate.is_file() {
            return candidate.display().to_string();
        }
    }
    for candidate in ["/usr/local/bin/cast-netmode", "/usr/bin/cast-netmode"] {
        if Path::new(candidate).is_file() {
            return candidate.to_string();
        }
    }
    "cast-netmode".into()
}

struct ReceiverCard {
    id: &'static str,
    tag: &'static str,
    accent: u32,
}

const RECEIVERS: [ReceiverCard; 4] = [
    ReceiverCard {
        id: "receiver-airplay",
        tag: config::AIRPLAY,
        accent: 0x3b6fd4,
    },
    ReceiverCard {
        id: "receiver-dlna",
        tag: config::DLNA,
        accent: 0x2f9e6b,
    },
    ReceiverCard {
        id: "receiver-miracast",
        tag: config::MIRACAST,
        accent: 0xa266d8,
    },
    ReceiverCard {
        id: "receiver-lelink",
        tag: config::LELINK,
        accent: 0xc47331,
    },
];

const SIDEBAR_WIDTH: f32 = 224.;
const SIDEBAR_COLLAPSED_WIDTH: f32 = 64.;
const SIDEBAR_ANIMATION_MS: u64 = 220;
const RECEIVER_LOADING_MS: u64 = 400;
const RECEIVER_CARD_MIN_WIDTH: f32 = 200.;
const RECEIVER_CARD_GAP: f32 = 12.;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    Receivers,
    Network,
    Settings,
    Logs,
}

/// 软件更新流程的状态，驱动设置页的按钮和说明文字。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum UpdateState {
    #[default]
    Idle,
    Checking,
    /// 已发现新版本，等待用户确认安装。
    Available(String),
    Downloading(String),
    Installing(String),
    /// 安装完成，需要重启应用加载新版本。
    RestartNeeded(String),
    UpToDate,
    Failed(String),
}

impl Page {
    const ALL: [Page; 5] = [
        Page::Home,
        Page::Receivers,
        Page::Network,
        Page::Settings,
        Page::Logs,
    ];

    fn id(self) -> &'static str {
        match self {
            Page::Home => "home",
            Page::Receivers => "receivers",
            Page::Network => "network",
            Page::Settings => "settings",
            Page::Logs => "logs",
        }
    }

    fn title(self, lang: Language) -> &'static str {
        match self {
            Page::Home => lang.pick("首页", "Home"),
            Page::Receivers => lang.pick("接收端", "Receivers"),
            Page::Network => lang.pick("网络模式", "Network"),
            Page::Settings => lang.pick("接收设置", "Settings"),
            Page::Logs => lang.pick("运行日志", "Logs"),
        }
    }

    fn subtitle(self, lang: Language) -> &'static str {
        match self {
            Page::Home => lang.pick(
                "快捷管理接收端与网络模式，更多功能请使用左侧菜单",
                "Quick access to receivers and network modes",
            ),
            Page::Receivers => lang.pick(
                "管理接收服务与投屏窗口模式",
                "Manage receivers and casting window modes",
            ),
            Page::Network => lang.pick(
                "在 Wi-Fi 上网与 Miracast 投屏模式之间切换",
                "Switch between Wi-Fi access and Miracast casting",
            ),
            Page::Settings => lang.pick(
                "管理设备、启动和界面偏好",
                "Manage device, startup, and appearance preferences",
            ),
            Page::Logs => lang.pick("查看 cast-hub 的运行日志", "View cast-hub logs"),
        }
    }

    fn icon(self) -> IconName {
        match self {
            Page::Home => IconName::LayoutDashboard,
            Page::Receivers => IconName::Frame,
            Page::Network => IconName::Network,
            Page::Settings => IconName::Settings,
            Page::Logs => IconName::SquareTerminal,
        }
    }
}

pub struct CastApp {
    hub: Arc<dyn HubApi>,
    net: Arc<dyn NetmodeApi>,
    status: Option<Status>,
    conn_error: Option<String>,
    net_status: Option<netmode::Status>,
    net_busy: bool,
    service_busy: bool,
    receiver_pending: [Option<bool>; RECEIVERS.len()],
    logs: String,
    auto_log: bool,
    name_input: Entity<InputState>,
    port_input: Entity<InputState>,
    brand_icon: Option<Arc<RenderImage>>,
    tray: Option<TrayBridge>,
    page: Page,
    sidebar_collapsed: bool,
    prefs: UiPrefs,
    persist_prefs: bool,
    /// 软件更新状态与待安装的 Release。
    update_state: UpdateState,
    pending_release: Option<update::ReleaseInfo>,
    /// 跟随系统外观时，系统主题变化需要重新应用。
    _appearance_subscription: Option<Subscription>,
}

struct CastToast;

struct SidebarTooltip {
    label: SharedString,
}

impl Render for SidebarTooltip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = Palette::get(cx);
        // GPUI places tooltips at the pointer; keep the visible card clear of the
        // collapsed sidebar so it always reads as a tooltip on the right.
        div().pl(px(32.)).child(
            div()
                .px(px(9.))
                .py(px(5.))
                .rounded(px(7.))
                .border_1()
                .border_color(c.tooltip_border)
                .bg(c.text)
                .text_color(c.card)
                .text_size(px(12.))
                .line_height(px(16.))
                .font_weight(FontWeight::MEDIUM)
                .child(self.label.clone()),
        )
    }
}

impl CastApp {
    fn push_toast(&self, note: Notification, window: &mut Window, cx: &mut Context<Self>) {
        window.push_notification(note.id::<CastToast>(), cx);
    }

    fn toast_info(
        &self,
        message: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.push_toast(Notification::info(message), window, cx);
    }

    fn toast_success(
        &self,
        message: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.push_toast(Notification::success(message), window, cx);
    }

    fn toast_warning(
        &self,
        message: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.push_toast(Notification::warning(message), window, cx);
    }

    fn toast_error(
        &self,
        message: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.push_toast(Notification::error(message), window, cx);
    }

    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        hub: Arc<dyn HubApi>,
        net: Arc<dyn NetmodeApi>,
        prefs: UiPrefs,
        start_tasks: bool,
    ) -> Self {
        let cfg = Config::load().unwrap_or_default();
        let name_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(device_name_placeholder(prefs.language))
                .default_value(cfg.name.clone())
        });
        let port_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("49494")
                .default_value(cfg.dlna_port.to_string())
        });
        let brand_icon = cx
            .svg_renderer()
            .render_single_frame(include_bytes!("../../assets/cast.svg"), 2.0)
            .ok();
        let mut app = Self {
            hub,
            net,
            status: None,
            conn_error: None,
            net_status: None,
            net_busy: false,
            service_busy: false,
            receiver_pending: [None; RECEIVERS.len()],
            logs: String::new(),
            auto_log: true,
            name_input,
            port_input,
            brand_icon,
            tray: if start_tasks {
                TrayBridge::start(prefs.language)
            } else {
                None
            },
            page: Page::Home,
            sidebar_collapsed: false,
            prefs,
            persist_prefs: start_tasks,
            update_state: UpdateState::Idle,
            pending_release: None,
            _appearance_subscription: None,
        };
        if start_tasks {
            apply_theme(prefs.theme, Some(window), cx);
            app._appearance_subscription =
                Some(cx.observe_window_appearance(window, |this, window, cx| {
                    if this.prefs.theme == ThemeChoice::System {
                        apply_theme(ThemeChoice::System, Some(window), cx);
                        cx.notify();
                    }
                }));
            // Close requests (title bar or window manager) only hide the window while
            // the tray is available; quitting stays in the tray menu.
            let weak = cx.entity().downgrade();
            window.on_window_should_close(cx, move |window, cx| {
                let has_tray = weak
                    .read_with(cx, |this, _| this.tray.is_some())
                    .unwrap_or(false);
                if has_tray {
                    window.defer(cx, |window, _| window.minimize_window());
                }
                !has_tray
            });
            app.sync_tray();
            app.start_polling(window, cx);
            app.start_tray_actions(window, cx);
            app.auto_start_service(window, cx);
            app.schedule_update_check(window, cx);
            if cfg.silent_start {
                cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(600))
                        .await;
                    this.update_in(cx, |_, window, _| window.minimize_window())
                        .ok();
                })
                .detach();
            }
        }
        app
    }

    fn set_theme(&mut self, choice: ThemeChoice, window: &mut Window, cx: &mut Context<Self>) {
        if self.prefs.theme == choice {
            return;
        }
        self.prefs.theme = choice;
        apply_theme(choice, Some(window), cx);
        self.save_ui_prefs();
        cx.notify();
    }

    fn save_ui_prefs(&self) {
        if self.persist_prefs {
            self.prefs.save();
        }
    }

    fn set_language(&mut self, language: Language, window: &mut Window, cx: &mut Context<Self>) {
        if self.prefs.language == language {
            return;
        }
        self.prefs.language = language;
        self.save_ui_prefs();
        window.set_window_title(language.name());
        self.name_input.update(cx, |input, cx| {
            input.set_placeholder(device_name_placeholder(language), window, cx);
        });
        self.sync_tray();
        cx.notify();
    }

    fn start_polling(&mut self, window: &Window, cx: &mut Context<Self>) {
        let hub = self.hub.clone();
        cx.spawn_in(window, async move |this, cx| {
            loop {
                let hub = hub.clone();
                let (status, logs) = cx
                    .background_spawn(async move { (hub.status(), hub.logs(300)) })
                    .await;
                this.update_in(cx, |this, window, cx| {
                    this.apply_status(status, window, cx);
                    if this.auto_log
                        && let Ok(lines) = logs
                    {
                        this.logs = lines.join("\n");
                    }
                    cx.notify();
                })
                .ok();
                cx.background_executor().timer(Duration::from_secs(1)).await;
            }
        })
        .detach();

        let net = self.net.clone();
        cx.spawn_in(window, async move |this, cx| {
            loop {
                let net = net.clone();
                let status = cx.background_spawn(async move { net.current() }).await;
                this.update_in(cx, |this, _, cx| {
                    this.net_status = Some(status);
                    this.sync_tray();
                    cx.notify();
                })
                .ok();
                cx.background_executor().timer(Duration::from_secs(3)).await;
            }
        })
        .detach();
    }

    fn start_tray_actions(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.tray.is_none() {
            return;
        }
        cx.spawn_in(window, async move |this, cx| {
            loop {
                let action = match this.read_with(cx, |this, _| {
                    this.tray.as_ref().and_then(TrayBridge::try_recv)
                }) {
                    Ok(action) => action,
                    Err(_) => break,
                };
                if let Some(action) = action {
                    let updated = this.update_in(cx, |this, window, cx| {
                        this.handle_tray_action(action, window, cx);
                        cx.notify();
                    });
                    if updated.is_err() {
                        break;
                    }
                    continue;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
            }
        })
        .detach();
    }

    fn handle_tray_action(
        &mut self,
        action: TrayAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            TrayAction::Show => {
                window.activate_window();
                cx.activate(true);
            }
            TrayAction::Quit => cx.quit(),
            TrayAction::Refresh => self.refresh_status(window, cx),
            TrayAction::StartService => self.start_service(window, cx),
            TrayAction::ToggleReceiver(tag, enabled) => {
                self.set_receiver(tag, enabled, window, cx);
            }
            TrayAction::SetAll(enabled) => {
                let verb = if enabled { "enable" } else { "disable" };
                let lines = RECEIVERS
                    .iter()
                    .map(|card| format!("{verb} {}", card.tag))
                    .collect();
                self.run_commands(
                    lines,
                    move |lang: Language| {
                        if enabled {
                            lang.pick("已启用全部接收端", "All receivers enabled")
                        } else {
                            lang.pick("已关闭全部接收端", "All receivers disabled")
                        }
                        .into()
                    },
                    window,
                    cx,
                );
            }
        }
    }

    fn refresh_status(&mut self, window: &Window, cx: &mut Context<Self>) {
        let hub = self.hub.clone();
        let net = self.net.clone();
        cx.spawn_in(window, async move |this, cx| {
            let (status, logs, net) = cx
                .background_spawn(async move { (hub.status(), hub.logs(300), net.current()) })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.apply_status(status, window, cx);
                if let Ok(lines) = logs {
                    this.logs = lines.join("\n");
                }
                this.net_status = Some(net);
                this.sync_tray();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn sync_tray(&self) {
        if let Some(tray) = &self.tray {
            tray.update(self.tray_snapshot());
        }
    }

    fn tray_snapshot(&self) -> TraySnapshot {
        let lang = self.prefs.language;
        let (summary, detail) = self.status_summary();
        let state = if self.status.is_some() {
            if self
                .status
                .as_ref()
                .map(|status| !status.owner.is_empty())
                .unwrap_or(false)
            {
                TrayState::Casting
            } else {
                TrayState::Idle
            }
        } else if self.conn_error.is_some() {
            TrayState::Error
        } else {
            TrayState::Connecting
        };
        let owner = self
            .status
            .as_ref()
            .map(|status| lang.receiver_name(&status.owner).to_string())
            .unwrap_or_default();
        let device = self
            .status
            .as_ref()
            .map(|status| status.config.name.clone())
            .unwrap_or_default();
        let network = self
            .net_status
            .as_ref()
            .map(|status| network_title(lang, Some(status)).to_string())
            .unwrap_or_default();
        let receivers = RECEIVERS
            .iter()
            .map(|card| {
                let receiver = self.receiver(card.tag);
                TrayReceiver {
                    tag: card.tag,
                    title: lang.receiver_name(card.tag),
                    enabled: receiver.map(|receiver| receiver.enabled).unwrap_or(false),
                    owner: receiver.map(|receiver| receiver.owner).unwrap_or(false),
                    state: if self.miracast_blocked(card.tag) {
                        lang.pick("无网卡", "No Wi-Fi adapter")
                    } else {
                        state_text(lang, receiver)
                    },
                }
            })
            .collect();
        TraySnapshot {
            language: lang,
            state,
            summary: summary.to_string(),
            detail,
            device,
            owner,
            network,
            receivers,
        }
    }

    fn apply_status(
        &mut self,
        result: Result<Status, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(status) => {
                self.conn_error = None;
                if !self.name_input.read(cx).focus_handle(cx).is_focused(window) {
                    let value = status.config.name.clone();
                    if self.name_input.read(cx).value().as_ref() != value {
                        self.name_input.update(cx, |state, cx| {
                            state.set_value(value, window, cx);
                        });
                    }
                }
                if !self.port_input.read(cx).focus_handle(cx).is_focused(window) {
                    let value = status.config.dlna_port.to_string();
                    if self.port_input.read(cx).value().as_ref() != value {
                        self.port_input.update(cx, |state, cx| {
                            state.set_value(value, window, cx);
                        });
                    }
                }
                self.status = Some(status);
            }
            Err(err) => {
                self.conn_error = Some(err);
                self.status = None;
            }
        }
        self.sync_tray();
    }

    fn run_commands(
        &mut self,
        lines: Vec<String>,
        success_message: impl FnOnce(Language) -> String + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_commands_with(lines, success_message, None, window, cx);
    }

    fn run_commands_with(
        &mut self,
        lines: Vec<String>,
        success_message: impl FnOnce(Language) -> String + 'static,
        receiver: Option<&'static str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if lines.is_empty() {
            return;
        }
        let hub = self.hub.clone();
        cx.spawn_in(window, async move |this, cx| {
            let started = Instant::now();
            let mut first_error = None;
            for line in lines {
                let hub = hub.clone();
                if let Err(err) = cx.background_spawn(async move { hub.command(&line) }).await {
                    first_error = Some(err);
                    break;
                }
            }
            let hub = hub.clone();
            let status = cx.background_spawn(async move { hub.status() }).await;
            if receiver.is_some() {
                let minimum = Duration::from_millis(RECEIVER_LOADING_MS);
                let elapsed = started.elapsed();
                if elapsed < minimum {
                    cx.background_executor().timer(minimum - elapsed).await;
                }
            }
            this.update_in(cx, |this, window, cx| {
                if let Some(tag) = receiver {
                    this.set_receiver_pending(tag, None);
                }
                if let Some(err) = first_error {
                    this.toast_error(err, window, cx);
                } else {
                    this.toast_success(success_message(this.prefs.language), window, cx);
                }
                this.apply_status(status, window, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn set_receiver(
        &mut self,
        tag: &'static str,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.receiver_pending(tag).is_some() {
            return;
        }
        if enabled && self.miracast_blocked(tag) {
            self.toast_warning(
                self.prefs.language.pick(
                    "未检测到无线网卡，Miracast 无法开启",
                    "Miracast requires a Wi-Fi adapter",
                ),
                window,
                cx,
            );
            return;
        }
        let verb = if enabled { "enable" } else { "disable" };
        self.set_receiver_pending(tag, Some(enabled));
        cx.notify();
        self.run_commands_with(
            vec![format!("{verb} {tag}")],
            move |lang| {
                let name = lang.receiver_name(tag);
                let action = if enabled {
                    lang.pick("已启用", "Enabled")
                } else {
                    lang.pick("已关闭", "Disabled")
                };
                format!("{action} {name}")
            },
            Some(tag),
            window,
            cx,
        );
    }

    fn receiver_pending(&self, tag: &str) -> Option<bool> {
        receiver_index(tag).and_then(|index| self.receiver_pending[index])
    }

    fn set_receiver_pending(&mut self, tag: &str, pending: Option<bool>) {
        if let Some(index) = receiver_index(tag) {
            self.receiver_pending[index] = pending;
        }
    }

    fn window_mode(&self, tag: &str) -> config::WindowMode {
        self.status
            .as_ref()
            .map(|status| status.config.window_mode(tag))
            .unwrap_or_default()
    }

    fn set_default_fullscreen(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .status
            .as_ref()
            .map(|status| status.config.default_fullscreen)
            == Some(on)
        {
            return;
        }
        self.run_commands(
            vec![format!(
                "set window-default {}",
                if on { "fullscreen" } else { "window" }
            )],
            move |lang| {
                if on {
                    lang.pick("已开启默认全屏", "Fullscreen is now the default")
                        .into()
                } else {
                    lang.pick("已切换为默认窗口模式", "Windowed mode is now the default")
                        .into()
                }
            },
            window,
            cx,
        );
    }

    fn set_debug_overlay(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .status
            .as_ref()
            .map(|status| status.config.debug_overlay)
            == Some(on)
        {
            return;
        }
        self.run_commands(
            vec![format!("set overlay {}", if on { "on" } else { "off" })],
            move |lang| {
                if on {
                    lang.pick(
                        "已显示分辨率与帧率",
                        "Resolution and frame rate overlay enabled",
                    )
                    .into()
                } else {
                    lang.pick(
                        "已关闭分辨率与帧率显示",
                        "Resolution and frame rate overlay disabled",
                    )
                    .into()
                }
            },
            window,
            cx,
        );
    }

    fn lelink_quality(&self) -> config::LelinkQuality {
        self.status
            .as_ref()
            .map(|status| status.config.lelink_quality)
            .unwrap_or_default()
    }

    fn set_lelink_quality(
        &mut self,
        quality: config::LelinkQuality,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.lelink_quality() != quality {
            let label = quality.as_str();
            self.run_commands(
                vec![format!("set lelink-quality {label}")],
                move |lang| {
                    lang.pick(
                        format!("已选择 {label}，重新连接模拟电视后生效"),
                        format!("Selected {label}. Reconnect LeLink to apply."),
                    )
                },
                window,
                cx,
            );
        }
    }

    fn set_autostart(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.status.as_ref().map(|status| status.config.autostart) == Some(on) {
            return;
        }
        self.run_commands(
            vec![format!("set autostart {}", if on { "on" } else { "off" })],
            move |lang| {
                if on {
                    lang.pick("已开启开机启动", "Start at login enabled").into()
                } else {
                    lang.pick("已关闭开机启动", "Start at login disabled")
                        .into()
                }
            },
            window,
            cx,
        );
    }

    fn set_silent_start(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .status
            .as_ref()
            .map(|status| status.config.silent_start)
            == Some(on)
        {
            return;
        }
        self.run_commands(
            vec![format!(
                "set silent-start {}",
                if on { "on" } else { "off" }
            )],
            move |lang| {
                if on {
                    lang.pick("已开启静默启动", "Silent startup enabled").into()
                } else {
                    lang.pick("已关闭静默启动", "Silent startup disabled")
                        .into()
                }
            },
            window,
            cx,
        );
    }

    fn set_receiver_window_mode(
        &mut self,
        tag: &'static str,
        mode: config::WindowMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.window_mode(tag) == mode {
            return;
        }
        self.run_commands(
            vec![format!("set window {tag} {}", mode.as_str())],
            move |lang| {
                let label = lang.receiver_name(tag);
                lang.pick(
                    format!("{label} 窗口模式已更新"),
                    format!("{label} window mode updated"),
                )
            },
            window,
            cx,
        );
    }

    fn save_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let lang = self.prefs.language;
        let name = self.name_input.read(cx).value().trim().to_string();
        let port_text = self.port_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            self.toast_warning(
                lang.pick("设备名不能为空", "Device name cannot be empty"),
                window,
                cx,
            );
            return;
        }
        if name.contains('\n') || name.contains('\r') {
            self.toast_warning(
                lang.pick(
                    "设备名不能包含换行",
                    "Device name cannot contain line breaks",
                ),
                window,
                cx,
            );
            return;
        }
        let port: u16 = match port_text.parse() {
            Ok(port) if port > 0 => port,
            _ => {
                self.toast_warning(
                    lang.pick(
                        "DLNA 端口必须在 1-65535 之间",
                        "DLNA port must be between 1 and 65535",
                    ),
                    window,
                    cx,
                );
                return;
            }
        };
        let mut lines = Vec::new();
        let current = self.status.as_ref().map(|s| s.config.clone());
        if current.as_ref().map(|c| c.name.as_str()) != Some(name.as_str()) {
            lines.push(format!("set name {name}"));
        }
        if current.as_ref().map(|c| c.dlna_port) != Some(port) {
            lines.push(format!("set dlna-port {port}"));
        }
        if lines.is_empty() {
            self.toast_info(lang.pick("设置没有变化", "No changes to save"), window, cx);
            return;
        }
        self.run_commands(
            lines,
            |lang| lang.pick("设置已保存", "Settings saved").into(),
            window,
            cx,
        );
    }

    fn switch_network(&mut self, mode: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        if self.net_busy {
            return;
        }
        self.net_busy = true;
        self.toast_info(
            self.prefs
                .language
                .pick("正在切换网络模式…", "Switching network mode…"),
            window,
            cx,
        );
        let net = self.net.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_spawn(async move { net.switch(mode) }).await;
            let net = this
                .read_with(cx, |this, _| this.net.clone())
                .unwrap_or_else(|_| Arc::new(RealNetmode) as Arc<dyn NetmodeApi>);
            let status = cx.background_spawn(async move { net.current() }).await;
            this.update_in(cx, |this, window, cx| {
                this.net_busy = false;
                let lang = this.prefs.language;
                match result {
                    Ok(()) => this.toast_success(
                        lang.pick("网络模式已切换", "Network mode switched"),
                        window,
                        cx,
                    ),
                    Err(NetSwitchError::Cancelled) => {
                        this.toast_info(NetSwitchError::Cancelled.message(lang), window, cx)
                    }
                    Err(err) => this.toast_error(err.message(lang), window, cx),
                }
                this.net_status = Some(status);
                this.sync_tray();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn refresh_logs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let hub = self.hub.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_spawn(async move { hub.logs(300) }).await;
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(lines) => this.logs = lines.join("\n"),
                    Err(err) => this.toast_error(err, window, cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn start_service(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.service_busy || self.connected() {
            return;
        }
        self.service_busy = true;
        self.toast_info(
            self.prefs.language.pick(
                "正在启动投屏接收服务（cast-hub）…",
                "Starting the cast-hub receiver service…",
            ),
            window,
            cx,
        );
        self.spawn_service_start(window, cx);
    }

    fn auto_start_service(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let hub = self.hub.clone();
        cx.spawn_in(window, async move |this, cx| {
            let probe = hub.clone();
            let status = cx.background_spawn(async move { probe.status() }).await;
            if status.is_ok() {
                return;
            }
            let proceed = this
                .update_in(cx, |this, window, cx| {
                    if this.service_busy || this.connected() {
                        return false;
                    }
                    this.service_busy = true;
                    this.toast_info(
                        this.prefs.language.pick(
                            "投屏接收服务未运行，正在自动启动…",
                            "The receiver service is offline. Starting it now…",
                        ),
                        window,
                        cx,
                    );
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !proceed {
                return;
            }
            let hub = hub.clone();
            let result = cx
                .background_spawn(
                    async move { start_cast_hub().and_then(|()| wait_for_hub(&hub, 20)) },
                )
                .await;
            this.update_in(cx, |this, window, cx| {
                this.finish_service_start(result, window, cx);
            })
            .ok();
        })
        .detach();
    }

    fn spawn_service_start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let hub = self.hub.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(
                    async move { start_cast_hub().and_then(|()| wait_for_hub(&hub, 20)) },
                )
                .await;
            this.update_in(cx, |this, window, cx| {
                this.finish_service_start(result, window, cx);
            })
            .ok();
        })
        .detach();
    }

    fn finish_service_start(
        &mut self,
        result: Result<Status, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.service_busy = false;
        match result {
            Ok(status) => {
                self.apply_status(Ok(status), window, cx);
                self.toast_success(
                    self.prefs
                        .language
                        .pick("投屏接收服务已启动", "Receiver service started"),
                    window,
                    cx,
                );
            }
            Err(err) => {
                self.apply_status(Err(err.clone()), window, cx);
                let title = self
                    .prefs
                    .language
                    .pick("投屏服务启动失败", "Could not start the receiver service");
                self.toast_error(format!("{title}: {err}"), window, cx);
            }
        }
        cx.notify();
    }

    fn open_config_dir(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let lang = self.prefs.language;
        let path = config::path();
        let dir = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let _ = std::fs::create_dir_all(&dir);
        match Command::new("xdg-open").arg(&dir).spawn() {
            Ok(_) => self.toast_success(
                format!("{} {}", lang.pick("已打开", "Opened"), dir.display()),
                window,
                cx,
            ),
            Err(err) => self.toast_error(
                lang.pick(
                    format!("打开配置目录失败: {err}"),
                    format!("Cannot open the config folder: {err}"),
                ),
                window,
                cx,
            ),
        }
        cx.notify();
    }

    /// 启动后延迟检查一次更新，避免和首次状态刷新抢网络。
    fn schedule_update_check(&mut self, window: &Window, cx: &mut Context<Self>) {
        if std::env::var_os("CAST_DISABLE_UPDATE_CHECK").is_some() {
            return;
        }
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(3))
                .await;
            this.update_in(cx, |this, window, cx| this.check_updates(window, cx))
                .ok();
        })
        .detach();
    }

    fn check_updates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(
            self.update_state,
            UpdateState::Checking | UpdateState::Downloading(_) | UpdateState::Installing(_)
        ) {
            return;
        }
        self.update_state = UpdateState::Checking;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move { update::latest_release() })
                .await;
            this.update_in(cx, |this, window, cx| {
                let lang = this.prefs.language;
                match result {
                    Ok(release) if update::is_newer(&release.version, update::CURRENT_VERSION) => {
                        let version = release.version.clone();
                        this.pending_release = Some(release);
                        this.update_state = UpdateState::Available(version.clone());
                        this.toast_info(
                            lang.pick(
                                format!("发现新版本 v{version}，可在「设置」中更新"),
                                format!("Update v{version} is available in Settings"),
                            ),
                            window,
                            cx,
                        );
                    }
                    Ok(_) => {
                        this.pending_release = None;
                        this.update_state = UpdateState::UpToDate;
                        this.toast_success(
                            lang.pick(
                                "当前已是最新版本",
                                "You are already on the latest version",
                            ),
                            window,
                            cx,
                        );
                    }
                    Err(err) => {
                        this.pending_release = None;
                        this.update_state = UpdateState::Failed(err.clone());
                        this.toast_error(
                            lang.pick(
                                format!("检查更新失败：{err}"),
                                format!("Update check failed: {err}"),
                            ),
                            window,
                            cx,
                        );
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn install_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(release) = self.pending_release.clone() else {
            self.check_updates(window, cx);
            return;
        };
        let version = release.version.clone();
        self.update_state = UpdateState::Downloading(version.clone());
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let downloaded = cx
                .background_spawn(async move { update::download(&release) })
                .await;
            let deb = match downloaded {
                Ok(deb) => deb,
                Err(err) => {
                    this.update_in(cx, |this, window, cx| {
                        this.update_state = UpdateState::Failed(err.clone());
                        let lang = this.prefs.language;
                        this.toast_error(
                            lang.pick(
                                format!("更新失败：{err}"),
                                format!("Update failed: {err}"),
                            ),
                            window,
                            cx,
                        );
                        cx.notify();
                    })
                    .ok();
                    return;
                }
            };
            this.update_in(cx, |this, _, cx| {
                this.update_state = UpdateState::Installing(version.clone());
                cx.notify();
            })
            .ok();
            let installed = cx
                .background_spawn(async move {
                    let report = update::install(&deb)?;
                    update::restart_hub();
                    Ok::<_, String>(report)
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                let lang = this.prefs.language;
                match installed {
                    Ok(report) => {
                        this.update_state = UpdateState::RestartNeeded(version.clone());
                        this.toast_success(
                            lang.pick(
                                format!(
                                    "v{version} 已安装（{}），重启应用后生效",
                                    report.location
                                ),
                                format!(
                                    "Installed v{version} ({}). Restart to apply.",
                                    report.location
                                ),
                            ),
                            window,
                            cx,
                        );
                    }
                    Err(err) => {
                        this.update_state = UpdateState::Failed(err.clone());
                        this.toast_error(
                            lang.pick(
                                format!("更新失败：{err}"),
                                format!("Update failed: {err}"),
                            ),
                            window,
                            cx,
                        );
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn restart_app(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let lang = self.prefs.language;
        let Ok(exe) = std::env::current_exe() else {
            self.toast_error(
                lang.pick("无法定位当前程序，请手动重新打开", "Cannot locate the app; reopen it manually"),
                window,
                cx,
            );
            return;
        };
        // 等当前进程退出、释放单实例套接字后再启动新版本。
        let command = format!("sleep 1; exec {}", update::shell_quote(&exe.display().to_string()));
        match Command::new("setsid")
            .arg("sh")
            .arg("-c")
            .arg(command)
            .spawn()
        {
            Ok(_) => cx.quit(),
            Err(err) => self.toast_error(
                lang.pick(
                    format!("无法重启应用：{err}，请手动重新打开"),
                    format!("Cannot restart the app: {err}; reopen it manually"),
                ),
                window,
                cx,
            ),
        }
    }

    fn open_github(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let lang = self.prefs.language;
        if let Err(err) = Command::new("xdg-open").arg(update::REPO_URL).spawn() {
            self.toast_error(
                lang.pick(
                    format!("无法打开浏览器：{err}"),
                    format!("Cannot open the browser: {err}"),
                ),
                window,
                cx,
            );
        }
        cx.notify();
    }

    /// Minimise to the tray instead of quitting. Without a tray there is no way
    /// back, so fall back to quitting as before.
    fn minimize_to_tray(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tray.is_none() {
            cx.quit();
            return;
        }
        window.minimize_window();
    }

    fn title_bar(&self, c: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.prefs.language;
        TitleBar::new()
            .bg(c.card)
            .border_color(c.border)
            .on_close_window(cx.listener(|this, _, window, cx| this.minimize_to_tray(window, cx)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c.text)
                            .child(lang.name()),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(c.muted)
                            .child(lang.pick(
                                "AirPlay · DLNA · Miracast · 模拟电视",
                                "AirPlay · DLNA · Miracast · LeLink",
                            )),
                    ),
            )
            .into_any_element()
    }

    fn sidebar(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.prefs.language;
        let c = Palette::get(cx);
        let target_width = if self.sidebar_collapsed {
            px(SIDEBAR_COLLAPSED_WIDTH)
        } else {
            px(SIDEBAR_WIDTH)
        };
        let width = transition(
            "sidebar-width",
            target_width,
            Transition::new(Duration::from_millis(SIDEBAR_ANIMATION_MS)),
            window,
            cx,
        );
        let reveal = ((width.as_f32() - SIDEBAR_COLLAPSED_WIDTH)
            / (SIDEBAR_WIDTH - SIDEBAR_COLLAPSED_WIDTH))
            .clamp(0., 1.);

        let brand_icon = match self.brand_icon.clone() {
            Some(icon) => img(icon).w(px(34.)).h(px(34.)).into_any_element(),
            None => div()
                .w(px(34.))
                .h(px(34.))
                .rounded(px(10.))
                .bg(c.blue)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(16.))
                .font_weight(FontWeight::BOLD)
                .text_color(c.on_accent)
                .child(lang.pick("投", "C"))
                .into_any_element(),
        };

        let brand = div()
            .flex()
            .items_center()
            .gap_3()
            .px(px(16.))
            .h_full()
            .child(
                div()
                    .id("sidebar-brand-icon")
                    .test_support()
                    .flex_shrink_0()
                    .w(px(34.))
                    .h(px(34.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(self.sidebar_collapsed, |this| {
                        this.tooltip(move |_window, cx| {
                            cx.new(|_| SidebarTooltip {
                                label: lang.name().into(),
                            })
                            .into()
                        })
                        .tooltip_show_delay(Duration::from_millis(250))
                    })
                    .child(brand_icon),
            )
            .child(
                div()
                    .id("sidebar-brand-text")
                    .test_support()
                    .flex()
                    .flex_col()
                    .justify_center()
                    .h(px(34.))
                    .gap(px(1.))
                    .opacity(reveal)
                    .child(
                        div()
                            .line_height(px(18.))
                            .text_size(px(14.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c.text)
                            .child(lang.name()),
                    )
                    .child(
                        div()
                            .line_height(px(13.))
                            .text_size(px(10.))
                            .text_color(c.muted)
                            .child(lang.pick("Cast Hub", "Screen Casting")),
                    ),
            );

        let toggle_icon = div()
            .relative()
            .w(px(18.))
            .h(px(18.))
            .child(
                Icon::new(IconName::PanelLeftOpen)
                    .absolute()
                    .top_0()
                    .left_0()
                    .w(px(18.))
                    .h(px(18.))
                    .text_color(c.body)
                    .opacity(1. - reveal),
            )
            .child(
                Icon::new(IconName::PanelLeftClose)
                    .absolute()
                    .top_0()
                    .left_0()
                    .w(px(18.))
                    .h(px(18.))
                    .text_color(c.body)
                    .opacity(reveal),
            );

        let toggle_label = if reveal > 0.5 {
            lang.pick("收起菜单", "Collapse menu")
        } else {
            lang.pick("展开菜单", "Expand menu")
        };
        let toggle = div()
            .id("sidebar-toggle")
            .test_support()
            .w(px(40. + reveal * (SIDEBAR_WIDTH - 24. - 40.)))
            .h(px(40.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .rounded(px(10.))
            .overflow_hidden()
            .cursor_pointer()
            .text_size(px(13.))
            .text_color(c.body)
            .hover(|this| this.bg(c.hover).text_color(c.text))
            .when(self.sidebar_collapsed, |this| {
                this.tooltip(move |_window, cx| {
                    cx.new(|_| SidebarTooltip {
                        label: lang.pick("展开菜单", "Expand menu").into(),
                    })
                    .into()
                })
                .tooltip_show_delay(Duration::from_millis(250))
            })
            .child(
                div()
                    .w(px(40.))
                    .h_full()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(toggle_icon),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .pl(px(2.))
                    .opacity(reveal)
                    .child(toggle_label),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.sidebar_collapsed = !this.sidebar_collapsed;
                cx.notify();
            }));

        div()
            .id("sidebar")
            .test_support()
            .flex_shrink_0()
            .h_full()
            .w(width)
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(c.card)
            .border_r_1()
            .border_color(c.border)
            .child(
                div()
                    .flex_shrink_0()
                    .w(px(SIDEBAR_WIDTH))
                    .h(px(64.))
                    .border_b_1()
                    .border_color(c.border)
                    .flex()
                    .items_center()
                    .child(brand),
            )
            .child(
                div()
                    .id("sidebar-scroll")
                    .w(px(SIDEBAR_WIDTH))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(12.))
                    .py(px(14.))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(
                        Page::ALL
                            .into_iter()
                            .map(|page| self.nav_item(page, reveal, cx)),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .w(px(SIDEBAR_WIDTH))
                    .p(px(12.))
                    .border_t_1()
                    .border_color(c.border)
                    .child(toggle),
            )
            .into_any_element()
    }

    fn nav_item(&self, page: Page, reveal: f32, cx: &mut Context<Self>) -> AnyElement {
        let title = page.title(self.prefs.language);
        let c = Palette::get(cx);
        let active = self.page == page;
        let fg = if active { c.blue } else { c.body };
        let icon = Icon::new(page.icon()).w(px(18.)).h(px(18.)).text_color(fg);
        let id = SharedString::from(format!("nav-{}", page.id()));
        let width = px(40. + reveal * (SIDEBAR_WIDTH - 24. - 40.));

        div()
            .id(id)
            .test_support()
            .w(width)
            .flex_shrink_0()
            .h(px(40.))
            .flex()
            .items_center()
            .rounded(px(10.))
            .overflow_hidden()
            .cursor_pointer()
            .text_size(px(13.))
            .text_color(fg)
            .when(active, |this| {
                this.bg(c.blue_soft).font_weight(FontWeight::SEMIBOLD)
            })
            .when(!active, |this| {
                this.hover(|this| this.bg(c.hover).text_color(c.text))
            })
            .when(self.sidebar_collapsed, |this| {
                this.tooltip(move |_window, cx| {
                    cx.new(|_| SidebarTooltip {
                        label: title.into(),
                    })
                    .into()
                })
                .tooltip_show_delay(Duration::from_millis(250))
            })
            .child(
                div()
                    .w(px(40.))
                    .h_full()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .pl(px(2.))
                    .opacity(reveal)
                    .child(title),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                if this.page != page {
                    this.page = page;
                    cx.notify();
                }
            }))
            .into_any_element()
    }

    fn page_header(&self, c: &Palette) -> AnyElement {
        let (summary, detail) = self.status_summary();
        let tone = if self.service_busy {
            Tone::Info
        } else if self.conn_error.is_some() {
            Tone::Danger
        } else if self.status.is_some() {
            Tone::Success
        } else {
            Tone::Warning
        };
        let (badge_bg, badge_fg) = tone.colors(c);

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_6()
            .px(px(24.))
            .pt(px(18.))
            .pb(px(14.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(22.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(c.text)
                            .child(self.page.title(self.prefs.language)),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(c.muted)
                            .child(self.page.subtitle(self.prefs.language)),
                    ),
            )
            .child(
                div()
                    .id("status")
                    .test_support()
                    .flex()
                    .flex_col()
                    .items_end()
                    .gap(px(4.))
                    .flex_shrink_0()
                    .child(
                        chip_shell(badge_bg, badge_fg)
                            .id("pill")
                            .test_support()
                            .gap(px(6.))
                            .px_3()
                            .py(px(4.))
                            .child(div().size(px(6.)).rounded_full().bg(badge_fg))
                            .child(summary),
                    )
                    .child(
                        div()
                            .max_w(px(320.))
                            .truncate()
                            .text_size(px(12.))
                            .text_color(c.muted)
                            .child(detail),
                    ),
            )
            .into_any_element()
    }

    fn home_alerts(&self) -> Option<AnyElement> {
        let lang = self.prefs.language;
        let detail = self.conn_error.clone();
        let net_conflict = self.net_status.as_ref().map(|status| status.mode.as_str())
            == Some(netmode::MODE_CONFLICT);
        if detail.is_none() && !net_conflict {
            return None;
        }

        let mut alerts = div().flex().flex_col().gap_2();
        if let Some(detail) = detail {
            alerts = alerts.child(
                Alert::error("home-hub-alert", detail)
                    .title(lang.pick("无法连接 cast-hub", "Cannot connect to cast-hub")),
            );
        }
        if net_conflict {
            alerts = alerts.child(
                Alert::warning(
                    "home-net-alert",
                    lang.pick(
                        "当前无线网卡处于冲突状态，请到网络模式页处理",
                        "Resolve the Wi-Fi adapter conflict on the Network page.",
                    ),
                )
                .title(lang.pick("网络模式冲突", "Network conflict")),
            );
        }
        Some(alerts.into_any_element())
    }

    fn quick_receivers(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.prefs.language;
        let c = Palette::get(cx);
        let connected = self.connected();
        let rows = RECEIVERS
            .iter()
            .map(|card| {
                let receiver = self.receiver(card.tag);
                let enabled = receiver.map(|r| r.enabled).unwrap_or(false);
                let is_owner = receiver.map(|r| r.owner).unwrap_or(false);
                let pending = self.receiver_pending(card.tag);
                let blocked = self.miracast_blocked(card.tag);
                let checked = pending.unwrap_or(if blocked { false } else { enabled });
                let hint = if blocked {
                    lang.pick("需要无线网卡才能开启", "Requires a Wi-Fi adapter")
                } else {
                    lang.receiver_hint(card.tag)
                };
                let state_tag = if let Some(target) = pending {
                    receiver_busy_chip(lang, card.tag, target, &c)
                } else if blocked {
                    status_chip(Tone::Warning, lang.pick("无网卡", "No Wi-Fi adapter"), &c)
                } else if !enabled {
                    status_chip(Tone::Neutral, lang.pick("已关闭", "Off"), &c)
                } else if is_owner {
                    status_chip(Tone::Success, lang.pick("投屏中", "Casting"), &c)
                } else if receiver.map(|r| r.state == "suspended").unwrap_or(false) {
                    status_chip(Tone::Warning, lang.pick("已暂停", "Paused"), &c)
                } else {
                    status_chip(Tone::Info, lang.pick("待连接", "Ready"), &c)
                };

                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .py_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .w(px(9.))
                                    .h(px(9.))
                                    .rounded_full()
                                    .bg(rgb(card.accent)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(14.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .child(lang.receiver_name(card.tag)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .line_height(px(16.))
                                            .text_color(c.muted)
                                            .child(hint),
                                    ),
                            ),
                    )
                    .child(div().flex().items_center().gap_3().child(state_tag).child(
                        receiver_toggle(
                            card.id,
                            checked,
                            pending.is_some(),
                            !connected || blocked,
                            cx.listener(move |this, checked, window, cx| {
                                this.set_receiver(card.tag, *checked, window, cx);
                            }),
                            &c,
                        ),
                    ))
                    .into_any_element()
            })
            .collect::<Vec<_>>();

        GroupBox::new()
            .id("home-receivers")
            .title(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .w_full()
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c.text)
                            .child(lang.pick("接收端快捷开关", "Receiver shortcuts")),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(c.muted)
                            .child(lang.pick("详细状态见「接收端」", "See Receivers for details")),
                    ),
            )
            .p_4()
            .gap_2()
            .bg(c.card)
            .border_1()
            .border_color(c.border)
            .rounded(px(14.))
            .child(div().flex().flex_col().gap_1().children(rows))
            .into_any_element()
    }

    fn quick_network(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.prefs.language;
        let c = Palette::get(cx);
        let net = self.net_status.clone();
        let net_title = network_title(lang, net.as_ref());
        let net_hint = network_hint(lang, net.as_ref());
        let iface = net
            .as_ref()
            .map(|status| status.interface.clone())
            .unwrap_or_default();
        let p2pd_active = net
            .as_ref()
            .map(|status| status.p2pd_active)
            .unwrap_or(false);
        let net_mode = net.as_ref().map(|s| s.mode.clone()).unwrap_or_default();
        let net_available = net.is_some();
        let net_tag = match net_mode.as_str() {
            netmode::MODE_WIFI => status_chip(Tone::Info, lang.pick("Wi-Fi 上网", "Wi-Fi"), &c),
            netmode::MODE_MIRACAST => status_chip(Tone::Success, "Miracast", &c),
            netmode::MODE_CONFLICT => status_chip(Tone::Danger, lang.pick("冲突", "Conflict"), &c),
            netmode::MODE_UNKNOWN => {
                status_chip(Tone::Danger, lang.pick("无网卡", "No Wi-Fi adapter"), &c)
            }
            _ => status_chip(Tone::Neutral, lang.pick("检测中", "Checking…"), &c),
        };

        GroupBox::new()
            .id("home-network")
            .title(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .w_full()
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c.text)
                            .child(Page::Network.title(lang)),
                    )
                    .child(net_tag),
            )
            .p_4()
            .gap_2()
            .bg(c.card)
            .border_1()
            .border_color(c.border)
            .rounded(px(14.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(net_title),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .line_height(px(16.))
                                    .text_color(c.muted)
                                    .truncate()
                                    .child(net_hint),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .gap_2()
                            .child(
                                Button::new("netmode-wifi")
                                    .secondary()
                                    .compact()
                                    .label("Wi-Fi")
                                    .disabled(
                                        !net_available
                                            || self.net_busy
                                            || net_mode == netmode::MODE_WIFI,
                                    )
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.switch_network("wifi", window, cx);
                                    })),
                            )
                            .child(
                                Button::new("netmode-miracast")
                                    .primary()
                                    .compact()
                                    .label("Miracast")
                                    .disabled(
                                        !net_available
                                            || self.net_busy
                                            || self.wireless_missing()
                                            || net_mode == netmode::MODE_MIRACAST,
                                    )
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.switch_network("miracast", window, cx);
                                    })),
                            ),
                    ),
            )
            .child(
                StatusBar::new()
                    .px(px(0.))
                    .py(px(6.))
                    .bg(c.card)
                    .border_color(c.border)
                    .left(if iface.is_empty() {
                        status_metric(
                            lang.pick("网卡", "Adapter"),
                            lang.pick("未检测到", "Not found"),
                            Tone::Danger,
                            &c,
                        )
                    } else {
                        status_metric(lang.pick("网卡", "Adapter"), iface, Tone::Neutral, &c)
                    })
                    .right(status_metric(
                        "cast-p2pd",
                        if p2pd_active {
                            lang.pick("运行中", "Running")
                        } else {
                            lang.pick("未运行", "Stopped")
                        },
                        if p2pd_active {
                            Tone::Success
                        } else {
                            Tone::Neutral
                        },
                        &c,
                    ))
                    .right(
                        div()
                            .text_color(c.muted)
                            .child(lang.pick("详情见「网络模式」", "See Network for details")),
                    ),
            )
            .into_any_element()
    }

    fn bottom_actions(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.prefs.language;
        let c = Palette::get(cx);
        div()
            .flex()
            .flex_shrink_0()
            .w_full()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_4()
            .px(px(24.))
            .py(px(12.))
            .bg(c.card)
            .border_t_1()
            .border_color(c.border)
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(c.muted)
                    .child(lang.pick(
                        "设备设置、运行日志等更多功能在左侧菜单中",
                        "Use the sidebar for settings and logs",
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .gap_3()
                    .child(
                        Button::new("start-service")
                            .primary()
                            .label(if self.service_busy {
                                lang.pick("正在启动…", "Starting…")
                            } else if self.connected() {
                                lang.pick("服务已运行", "Service running")
                            } else {
                                lang.pick("启动投屏服务", "Start service")
                            })
                            .disabled(self.service_busy || self.connected())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.start_service(window, cx);
                            })),
                    )
                    .child(
                        Button::new("open-config")
                            .secondary()
                            .label(lang.pick("配置目录", "Config folder"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_config_dir(window, cx);
                            })),
                    )
                    .child(
                        Button::new("quit")
                            .secondary()
                            .label(lang.pick("退出", "Quit"))
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.quit();
                            })),
                    ),
            )
            .into_any_element()
    }

    fn receiver_cards(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.prefs.language;
        let c = Palette::get(cx);
        let connected = self.connected();
        let mut render_card = |card: &ReceiverCard| {
            let tag = card.tag;
            let receiver = self.receiver(tag);
            let enabled = receiver.map(|r| r.enabled).unwrap_or(false);
            let is_owner = receiver.map(|r| r.owner).unwrap_or(false);
            let pending = self.receiver_pending(tag);
            let blocked = self.miracast_blocked(tag);
            let checked = pending.unwrap_or(if blocked { false } else { enabled });
            let tone = if blocked {
                Tone::Warning
            } else {
                state_tone(receiver)
            };
            let state_label = if blocked {
                lang.pick("无网卡", "No Wi-Fi adapter")
            } else {
                state_text(lang, receiver)
            };
            let hint = if blocked {
                lang.pick("需要无线网卡才能开启", "Requires a Wi-Fi adapter")
            } else {
                lang.receiver_hint(tag)
            };
            div()
                .id(SharedString::from(format!("receiver-card-{tag}")))
                .test_support()
                .flex()
                .flex_col()
                .gap_3()
                .flex_1()
                .min_w_0()
                .p_4()
                .bg(c.card)
                .border_1()
                .border_color(c.border)
                .rounded(px(14.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .min_w_0()
                                .child(
                                    div()
                                        .w(px(9.))
                                        .h(px(9.))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(rgb(card.accent)),
                                )
                                .child(
                                    div()
                                        .text_size(px(16.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c.text)
                                        .child(lang.receiver_name(tag)),
                                ),
                        )
                        .child(receiver_toggle(
                            card.id,
                            checked,
                            pending.is_some(),
                            !connected || blocked,
                            cx.listener(move |this, checked, window, cx| {
                                this.set_receiver(tag, *checked, window, cx);
                            }),
                            &c,
                        )),
                )
                .child(
                    div()
                        .flex_grow_1()
                        .whitespace_normal()
                        .text_size(px(12.))
                        .line_height(px(18.))
                        .text_color(c.muted)
                        .child(hint),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .when_some(pending, |this, target| {
                            this.child(receiver_busy_chip(lang, tag, target, &c))
                        })
                        .when(pending.is_none(), |this| {
                            this.child(status_chip(tone, state_label, &c))
                        })
                        .when(is_owner && pending.is_none(), |this| {
                            this.child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(c.green)
                                    .child(lang.pick("当前投屏", "Active source")),
                            )
                        }),
                )
        };

        div()
            .w_full()
            .flex()
            .flex_wrap()
            .gap(px(RECEIVER_CARD_GAP))
            .children(RECEIVERS.chunks(2).map(|pair| {
                div()
                    .flex()
                    .flex_1()
                    .flex_basis(px(RECEIVER_CARD_MIN_WIDTH * 2. + RECEIVER_CARD_GAP))
                    .min_w_0()
                    .gap(px(RECEIVER_CARD_GAP))
                    .children(pair.iter().map(&mut render_card))
            }))
            .into_any_element()
    }

    fn window_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.prefs.language;
        let c = Palette::get(cx);
        let connected = self.connected();
        let cfg = self.status.as_ref().map(|status| &status.config);
        let default_fullscreen = cfg.map(|cfg| cfg.default_fullscreen).unwrap_or(false);
        let default_detail = if default_fullscreen {
            lang.pick(
                "跟随全局的接收端将直接全屏打开",
                "Receivers using the default open fullscreen",
            )
        } else {
            lang.pick(
                "跟随全局的接收端将以窗口模式打开",
                "Receivers using the default open in a window",
            )
        };
        let default_tag = if default_fullscreen {
            status_chip(Tone::Success, lang.pick("全屏", "Fullscreen"), &c)
        } else {
            status_chip(Tone::Neutral, lang.pick("窗口", "Windowed"), &c)
        };

        let mut rows = Vec::new();
        for card in RECEIVERS {
            let mode = self.window_mode(card.tag);
            let resolved = cfg.map(|cfg| cfg.fullscreen_for(card.tag)).unwrap_or(false);
            let hint = match mode {
                config::WindowMode::Follow if resolved => {
                    lang.pick("跟随全局（当前：全屏）", "Default: fullscreen")
                }
                config::WindowMode::Follow => {
                    lang.pick("跟随全局（当前：窗口）", "Default: windowed")
                }
                config::WindowMode::Fullscreen => {
                    lang.pick("固定全屏打开", "Always open fullscreen")
                }
                config::WindowMode::Window => lang.pick("固定窗口模式", "Always open in a window"),
            };
            let mut buttons = Vec::new();
            for (choice, label, id) in [
                (
                    config::WindowMode::Follow,
                    lang.pick("跟随全局", "Default"),
                    format!("window-mode-{}-follow", card.tag),
                ),
                (
                    config::WindowMode::Fullscreen,
                    lang.pick("全屏", "Fullscreen"),
                    format!("window-mode-{}-fullscreen", card.tag),
                ),
                (
                    config::WindowMode::Window,
                    lang.pick("窗口", "Windowed"),
                    format!("window-mode-{}-window", card.tag),
                ),
            ] {
                let button = Button::new(id)
                    .label(label)
                    .compact()
                    .disabled(!connected)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_receiver_window_mode(card.tag, choice, window, cx);
                    }));
                buttons.push(if mode == choice {
                    button.primary()
                } else {
                    button.secondary()
                });
            }
            rows.push(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .py_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .w(px(9.))
                                    .h(px(9.))
                                    .rounded_full()
                                    .bg(rgb(card.accent)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(px(14.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(c.text)
                                            .child(lang.receiver_name(card.tag)),
                                    )
                                    .child(
                                        div().text_size(px(11.)).text_color(c.muted).child(hint),
                                    ),
                            ),
                    )
                    .child(div().flex().items_center().gap_2().children(buttons)),
            );
        }

        GroupBox::new()
            .id("window-modes")
            .title(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .w_full()
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c.text)
                            .child(lang.pick("投屏窗口", "Casting window")),
                    )
                    .child(default_tag),
            )
            .p_4()
            .gap_2()
            .bg(c.card)
            .border_1()
            .border_color(c.border)
            .rounded(px(14.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(c.text)
                                    .child(lang.pick("默认全屏打开", "Open fullscreen by default")),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .line_height(px(16.))
                                    .text_color(c.muted)
                                    .child(default_detail),
                            ),
                    )
                    .child(
                        Switch::new("window-default-fullscreen")
                            .checked(default_fullscreen)
                            .disabled(!connected)
                            .on_click(cx.listener(|this, checked, window, cx| {
                                this.set_default_fullscreen(*checked, window, cx);
                            })),
                    ),
            )
            .child(div().h(px(1.)).bg(c.border))
            .child(div().flex().flex_col().children(rows))
            .child(
                div()
                    .text_size(px(11.))
                    .line_height(px(16.))
                    .text_color(c.muted)
                    .child(
                        lang.pick("修改 AirPlay / DLNA 窗口模式会重启对应接收端（正在投屏会断开）；Miracast 和模拟电视于下一次投屏生效", "Changing the AirPlay or DLNA window mode restarts that receiver and disconnects any active cast. Changes for Miracast and LeLink apply on the next connection."),
                    ),
            )
            .into_any_element()
    }

    fn net_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.prefs.language;
        let c = Palette::get(cx);
        let net = self.net_status.clone();
        let net_title = network_title(lang, net.as_ref());
        let net_detail = net
            .as_ref()
            .map(|status| network_details(lang, status))
            .unwrap_or_else(|| {
                lang.pick("等待 cast-netmode 状态", "Waiting for cast-netmode status")
                    .to_string()
            });
        let net_mode = net.as_ref().map(|s| s.mode.clone()).unwrap_or_default();
        let net_available = net.is_some();
        let net_path = self.net.path();

        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .bg(c.card)
            .border_1()
            .border_color(c.border)
            .rounded(px(14.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c.text)
                            .child(net_title),
                    )
                    .child(div().text_size(px(11.)).text_color(c.muted).child(net_path)),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .line_height(px(19.))
                    .text_color(c.muted)
                    .child(net_detail),
            )
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(
                        Button::new("netmode-wifi")
                            .secondary()
                            .label(lang.pick("切到 Wi-Fi 上网", "Switch to Wi-Fi"))
                            .disabled(
                                !net_available || self.net_busy || net_mode == netmode::MODE_WIFI,
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.switch_network("wifi", window, cx);
                            })),
                    )
                    .child(
                        Button::new("netmode-miracast")
                            .primary()
                            .label(lang.pick("切到 Miracast 投屏", "Switch to Miracast"))
                            .disabled(
                                !net_available
                                    || self.net_busy
                                    || self.wireless_missing()
                                    || net_mode == netmode::MODE_MIRACAST,
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.switch_network("miracast", window, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn settings_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.prefs.language;
        let c = Palette::get(cx);
        let connected = self.connected();
        let debug_overlay = self
            .status
            .as_ref()
            .map(|status| status.config.debug_overlay)
            .unwrap_or(true);
        let autostart = self
            .status
            .as_ref()
            .map(|status| status.config.autostart)
            .unwrap_or(false);
        let silent_start = self
            .status
            .as_ref()
            .map(|status| status.config.silent_start)
            .unwrap_or(false);

        let mut theme_buttons = Vec::new();
        for choice in ThemeChoice::ALL {
            let button = Button::new(SharedString::from(format!("theme-{}", choice.as_str())))
                .label(choice.label(lang))
                .compact()
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_theme(choice, window, cx);
                }));
            theme_buttons.push(if self.prefs.theme == choice {
                button.primary()
            } else {
                button.secondary()
            });
        }

        let language_buttons = Language::ALL.map(|choice| {
            let button = Button::new(SharedString::from(format!("language-{}", choice.as_str())))
                .label(choice.label())
                .compact()
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_language(choice, window, cx);
                }));
            if lang == choice {
                button.primary()
            } else {
                button.secondary()
            }
        });

        let quality = self.lelink_quality();
        let quality_buttons = config::LelinkQuality::ALL.map(|choice| {
            let label = choice.as_str();
            let button = Button::new(SharedString::from(format!("lelink-quality-{label}")))
                .label(label)
                .compact()
                .disabled(!connected)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_lelink_quality(choice, window, cx);
                }));
            if choice == quality {
                button.primary()
            } else {
                button.secondary()
            }
        });

        let update_detail: SharedString = {
            let current = update::CURRENT_VERSION;
            match &self.update_state {
                UpdateState::Idle => lang
                    .pick(
                        format!("当前版本 v{current} · 通过 GitHub Releases 检查更新"),
                        format!("Version v{current} · updates come from GitHub Releases"),
                    )
                    .into(),
                UpdateState::Checking => lang
                    .pick(
                        "正在向 GitHub 查询最新版本…",
                        "Checking GitHub for the latest release…",
                    )
                    .into(),
                UpdateState::Available(version) => lang
                    .pick(
                        format!("发现新版本 v{version}（当前 v{current}）"),
                        format!("Version v{version} is available (current v{current})"),
                    )
                    .into(),
                UpdateState::Downloading(version) => lang
                    .pick(
                        format!("正在下载 v{version} 安装包…"),
                        format!("Downloading the v{version} package…"),
                    )
                    .into(),
                UpdateState::Installing(version) => lang
                    .pick(
                        format!("正在安装 v{version}，系统安装时可能需要管理员授权…"),
                        format!("Installing v{version}; system installs may ask for administrator approval…"),
                    )
                    .into(),
                UpdateState::RestartNeeded(version) => lang
                    .pick(
                        format!("v{version} 已安装，重启应用后生效"),
                        format!("v{version} is installed; restart the app to apply it"),
                    )
                    .into(),
                UpdateState::UpToDate => lang
                    .pick(
                        format!("当前已是最新版本 v{current}"),
                        format!("You are on the latest version v{current}"),
                    )
                    .into(),
                UpdateState::Failed(err) => lang
                    .pick(
                        format!("更新失败：{err}"),
                        format!("Update failed: {err}"),
                    )
                    .into(),
            }
        };

        let update_control: AnyElement = match &self.update_state {
            UpdateState::Checking => Button::new("update-check")
                .secondary()
                .disabled(true)
                .label(lang.pick("检查中…", "Checking…"))
                .into_any_element(),
            UpdateState::Downloading(_) => Button::new("update-progress")
                .secondary()
                .disabled(true)
                .label(lang.pick("下载中…", "Downloading…"))
                .into_any_element(),
            UpdateState::Installing(_) => Button::new("update-progress")
                .secondary()
                .disabled(true)
                .label(lang.pick("安装中…", "Installing…"))
                .into_any_element(),
            UpdateState::Available(version) => Button::new("update-install")
                .primary()
                .label(lang.pick(
                    format!("更新到 v{version}"),
                    format!("Update to v{version}"),
                ))
                .on_click(cx.listener(|this, _, window, cx| this.install_update(window, cx)))
                .into_any_element(),
            UpdateState::RestartNeeded(_) => Button::new("update-restart")
                .primary()
                .label(lang.pick("立即重启", "Restart now"))
                .on_click(cx.listener(|this, _, window, cx| this.restart_app(window, cx)))
                .into_any_element(),
            _ => Button::new("update-check")
                .secondary()
                .label(lang.pick("检查更新", "Check for updates"))
                .on_click(cx.listener(|this, _, window, cx| this.check_updates(window, cx)))
                .into_any_element(),
        };

        div()
            .flex()
            .flex_col()
            .gap_8()
            .child(settings_section(
                lang.pick("外观", "Appearance"),
                &c,
                vec![
                    settings_control_row(
                        lang.pick("界面语言", "Language"),
                        lang.pick("立即切换界面和托盘语言", "Switch the window and tray language immediately"),
                        &c,
                        div().flex().gap_2().flex_shrink_0().children(language_buttons).into_any_element(),
                    ),
                    settings_control_row(
                        lang.pick("主题", "Theme"),
                        lang.pick("跟随系统外观，或固定使用浅色 / 深色", "Follow the system appearance or use light or dark mode"),
                        &c,
                        div().flex().gap_2().flex_shrink_0().children(theme_buttons).into_any_element(),
                    ),
                ],
            ))
            .child(settings_section(
                lang.pick("设备", "Device"),
                &c,
                vec![
                    settings_control_row(
                        lang.pick("设备名称", "Device name"),
                        lang.pick("会显示在其他设备的投屏列表中", "Shown in the casting list on other devices"),
                        &c,
                        div()
                            .flex_shrink_0()
                            .w(px(280.))
                            .child(
                                Input::new(&self.name_input)
                                    .id("settings-name")
                                    .aria_label(lang.pick("设备名称", "Device name")),
                            )
                            .into_any_element(),
                    ),
                    settings_control_row(
                        lang.pick("DLNA 端口", "DLNA port"),
                        lang.pick("DLNA 接收端监听端口，默认 49494", "DLNA listening port (default: 49494)"),
                        &c,
                        div()
                            .flex_shrink_0()
                            .w(px(140.))
                            .child(
                                Input::new(&self.port_input)
                                    .id("settings-port")
                                    .aria_label(lang.pick("DLNA 端口", "DLNA port")),
                            )
                            .into_any_element(),
                    ),
                    settings_control_row(
                        lang.pick("模拟电视分辨率", "LeLink resolution"),
                        lang.pick("重新连接后生效，实际分辨率由手机决定", "Applies on reconnect; your phone determines the actual resolution"),
                        &c,
                        div()
                            .flex()
                            .flex_shrink_0()
                            .gap_2()
                            .children(quality_buttons)
                            .into_any_element(),
                    ),
                    settings_control_row(
                        lang.pick("保存名称与端口", "Save name and port"),
                        lang.pick("修改名称或端口会重启对应接收端，正在投屏会断开", "Changes restart the affected receivers and disconnect active casts"),
                        &c,
                        Button::new("settings-save")
                            .primary()
                            .label(lang.pick("保存名称与端口", "Save changes"))
                            .disabled(!connected)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_settings(window, cx);
                            }))
                            .into_any_element(),
                    ),
                ],
            ))
            .child(settings_section(
                lang.pick("启动", "Startup"),
                &c,
                vec![
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_4()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(c.text)
                                        .child(lang.pick("开机自动启动", "Start at login")),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(c.muted)
                                        .child(lang.pick("登录桌面后自动启动投屏中心（接收服务随之启动）", "Launch Cast Center and its receiver service when you sign in")),
                                ),
                        )
                        .child(
                            Switch::new("autostart")
                                .checked(autostart)
                                .disabled(!connected)
                                .on_click(cx.listener(|this, checked, window, cx| {
                                    this.set_autostart(*checked, window, cx);
                                })),
                        )
                        .into_any_element(),
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_4()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(c.text)
                                        .child(lang.pick("静默启动", "Silent startup")),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(c.muted)
                                        .child(lang.pick("启动时最小化到系统托盘，不弹出主窗口", "Start in the system tray without opening the main window")),
                                ),
                        )
                        .child(
                            Switch::new("silent-start")
                                .checked(silent_start)
                                .disabled(!connected)
                                .on_click(cx.listener(|this, checked, window, cx| {
                                    this.set_silent_start(*checked, window, cx);
                                })),
                        )
                        .into_any_element(),
                ],
            ))
            .child(settings_section(
                lang.pick("调试", "Diagnostics"),
                &c,
                vec![
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_4()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(c.text)
                                        .child(lang.pick("显示分辨率与帧率", "Show resolution and frame rate")),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(c.muted)
                                        .child(lang.pick("投屏画面左下角显示分辨率、右下角显示帧率（绿色）；正在投屏时在本次结束后生效", "Show resolution at bottom left and frame rate at bottom right. Changes apply after the current cast ends.")),
                                ),
                        )
                        .child(
                            Switch::new("debug-overlay")
                                .checked(debug_overlay)
                                .disabled(!connected)
                                .on_click(cx.listener(|this, checked, window, cx| {
                                    this.set_debug_overlay(*checked, window, cx);
                                })),
                        )
                        .into_any_element(),
                ],
            ))
            .child(settings_section(
                lang.pick("关于", "About"),
                &c,
                vec![
                    settings_control_row(
                        lang.pick("GitHub 仓库", "GitHub repository"),
                        lang.pick(
                            "查看源码、提交问题反馈和浏览所有发布版本",
                            "Source code, issue tracker, and every release",
                        ),
                        &c,
                        Button::new("open-github")
                            .secondary()
                            .label(lang.pick("打开 GitHub", "Open GitHub"))
                            .on_click(cx.listener(|this, _, window, cx| this.open_github(window, cx)))
                            .into_any_element(),
                    ),
                    settings_control_row(
                        lang.pick("软件更新", "Software update"),
                        update_detail,
                        &c,
                        update_control,
                    ),
                ],
            ))
            .into_any_element()
    }

    fn logs_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.prefs.language;
        let c = Palette::get(cx);
        let logs = if self.logs.is_empty() {
            lang.pick("暂无日志", "No logs yet").to_string()
        } else {
            self.logs.clone()
        };

        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .bg(c.card)
            .border_1()
            .border_color(c.border)
            .rounded(px(14.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c.text)
                            .child(Page::Logs.title(lang)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(c.muted)
                                            .child(lang.pick("自动刷新", "Auto-refresh")),
                                    )
                                    .child(
                                        Switch::new("logs-auto").checked(self.auto_log).on_click(
                                            cx.listener(|this, checked, window, cx| {
                                                this.auto_log = *checked;
                                                if this.auto_log {
                                                    this.refresh_logs(window, cx);
                                                }
                                                cx.notify();
                                            }),
                                        ),
                                    ),
                            )
                            .child(
                                Button::new("logs-refresh")
                                    .secondary()
                                    .label(lang.pick("刷新", "Refresh"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.refresh_logs(window, cx);
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .id("logs")
                    .test_support()
                    .h(px(190.))
                    .w_full()
                    .p_3()
                    .rounded(px(10.))
                    .bg(c.console_bg)
                    .overflow_y_scroll()
                    .child(
                        div()
                            .text_size(px(11.))
                            .line_height(px(17.))
                            .text_color(c.console_text)
                            .child(logs),
                    ),
            )
            .into_any_element()
    }

    fn page_content(&self, cx: &mut Context<Self>) -> AnyElement {
        match self.page {
            Page::Home => div()
                .flex()
                .flex_col()
                .gap_4()
                .when_some(self.home_alerts(), |this, alerts| this.child(alerts))
                .child(self.quick_receivers(cx))
                .child(self.quick_network(cx))
                .into_any_element(),
            Page::Receivers => div()
                .flex()
                .flex_col()
                .gap_4()
                .when_some(self.wireless_alert(), |this, alert| this.child(alert))
                .child(self.receiver_cards(cx))
                .child(self.window_card(cx))
                .into_any_element(),
            Page::Network => div()
                .flex()
                .flex_col()
                .gap_4()
                .child(self.net_card(cx))
                .into_any_element(),
            Page::Settings => div()
                .flex()
                .flex_col()
                .gap_4()
                .child(self.settings_card(cx))
                .into_any_element(),
            Page::Logs => div()
                .flex()
                .flex_col()
                .gap_4()
                .child(self.logs_card(cx))
                .into_any_element(),
        }
    }

    fn connected(&self) -> bool {
        self.status.is_some()
    }

    /// 网卡探测完成但没有找到任何无线网卡（区别于「还没探测」）。
    fn wireless_missing(&self) -> bool {
        self.net_status
            .as_ref()
            .is_some_and(|status| status.mode == netmode::MODE_UNKNOWN)
    }

    fn miracast_blocked(&self, tag: &str) -> bool {
        tag == config::MIRACAST && self.wireless_missing()
    }

    fn wireless_alert(&self) -> Option<AnyElement> {
        if !self.wireless_missing() {
            return None;
        }
        let lang = self.prefs.language;
        Some(
            Alert::warning(
                "receivers-no-wifi",
                lang.pick("未检测到无线网卡，Miracast 接收端无法开启。请接入无线网卡或检查驱动后重试。", "Miracast requires a Wi-Fi adapter. Connect one or check its driver and try again."),
            )
            .title(lang.pick("Miracast 不可用", "Miracast unavailable"))
            .into_any_element(),
        )
    }

    fn receiver(&self, tag: &str) -> Option<&ReceiverStatus> {
        self.status.as_ref()?.receivers.get(tag)
    }

    fn status_summary(&self) -> (&'static str, String) {
        let lang = self.prefs.language;
        if self.service_busy {
            (
                lang.pick("启动中", "Starting"),
                lang.pick(
                    "正在启动 cast-hub 接收服务",
                    "Starting the cast-hub receiver service",
                )
                .into(),
            )
        } else if let Some(status) = &self.status {
            if status.owner.is_empty() {
                (
                    lang.pick("已连接", "Connected"),
                    lang.pick("等待设备投屏", "Waiting for a device to cast")
                        .into(),
                )
            } else {
                let title = lang.receiver_name(&status.owner);
                (
                    lang.pick("投屏中", "Casting"),
                    lang.pick(
                        format!("当前来自 {title}"),
                        format!("Receiving from {title}"),
                    ),
                )
            }
        } else if let Some(err) = &self.conn_error {
            (lang.pick("未运行", "Offline"), err.clone())
        } else {
            (
                lang.pick("连接中", "Connecting"),
                lang.pick("正在读取 cast-hub 状态", "Checking cast-hub status")
                    .into(),
            )
        }
    }
}

fn device_name_placeholder(lang: Language) -> &'static str {
    lang.pick("例如: 客厅电视", "e.g. Living room TV")
}

fn network_title(lang: Language, status: Option<&netmode::Status>) -> &'static str {
    match status.map(|status| status.mode.as_str()) {
        Some(netmode::MODE_WIFI) => lang.pick("Wi-Fi 上网模式", "Wi-Fi mode"),
        Some(netmode::MODE_MIRACAST) => lang.pick("Miracast 投屏模式", "Miracast mode"),
        Some(netmode::MODE_MIRACAST_STOPPED) => lang.pick("Miracast 已停止", "Miracast stopped"),
        Some(netmode::MODE_CONFLICT) => lang.pick("网络模式冲突", "Network conflict"),
        Some(netmode::MODE_UNKNOWN) => lang.pick("未检测到无线网卡", "No Wi-Fi adapter found"),
        _ => lang.pick("正在检测无线网卡", "Checking for a Wi-Fi adapter"),
    }
}

/// 网络卡片的一句话说明，细节交给状态栏徽标与「网络模式」页。
fn network_hint(lang: Language, status: Option<&netmode::Status>) -> &'static str {
    match status.map(|status| status.mode.as_str()) {
        Some(netmode::MODE_WIFI) => lang.pick(
            "无线网卡已交还 NetworkManager",
            "NetworkManager controls the Wi-Fi adapter",
        ),
        Some(netmode::MODE_MIRACAST) => lang.pick(
            "无线网卡由 cast-p2pd 独占",
            "cast-p2pd has exclusive use of the Wi-Fi adapter",
        ),
        Some(netmode::MODE_MIRACAST_STOPPED) => lang.pick(
            "cast-p2pd 未运行，Miracast 暂不可用",
            "Miracast is unavailable while cast-p2pd is stopped",
        ),
        Some(netmode::MODE_CONFLICT) => lang.pick(
            "cast-p2pd 与 NetworkManager 冲突",
            "cast-p2pd and NetworkManager are in conflict",
        ),
        Some(netmode::MODE_UNKNOWN) => lang.pick(
            "接入无线网卡后即可使用投屏",
            "Connect a Wi-Fi adapter to use Miracast",
        ),
        _ => lang.pick("正在读取网络状态", "Checking network status"),
    }
}

fn network_details(lang: Language, status: &netmode::Status) -> String {
    let mut lines = vec![network_hint(lang, Some(status)).to_string()];
    if !status.interface.is_empty() {
        lines.push(format!(
            "{}: {}",
            lang.pick("网卡", "Adapter"),
            status.interface
        ));
    }
    lines.push(format!(
        "cast-p2pd: {}",
        if status.p2pd_active {
            lang.pick("运行中", "Running")
        } else {
            lang.pick("未运行", "Stopped")
        }
    ));
    lines.push(format!(
        "{}: {}",
        lang.pick("NetworkManager 排除", "Unmanaged by NetworkManager"),
        if status.nm_unmanaged {
            lang.pick("是", "Yes")
        } else {
            lang.pick("否", "No")
        }
    ));
    if !status.nm_state.is_empty() {
        lines.push(format!(
            "{}: {}",
            lang.pick("NetworkManager 状态", "NetworkManager status"),
            status.nm_state
        ));
    }
    lines.join("\n")
}

fn state_text(lang: Language, receiver: Option<&ReceiverStatus>) -> &'static str {
    match receiver {
        Some(r) if !r.enabled => lang.pick("已关闭", "Off"),
        Some(r) => match r.state.as_str() {
            "casting" => lang.pick("正在投屏", "Casting"),
            "suspended" => lang.pick("已暂停", "Paused"),
            _ => lang.pick("等待连接", "Ready"),
        },
        None => lang.pick("未知", "Unknown"),
    }
}

/// 状态色的语义分组：浅色/深色下都从调色板取成对的「底色 + 前景色」。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tone {
    Success,
    Danger,
    Warning,
    Info,
    Neutral,
}

impl Tone {
    fn colors(self, c: &Palette) -> (Hsla, Hsla) {
        match self {
            Tone::Success => (c.green_soft, c.green),
            Tone::Danger => (c.red_soft, c.red),
            Tone::Warning => (c.yellow_soft, c.yellow),
            Tone::Info => (c.blue_soft, c.blue),
            Tone::Neutral => (c.neutral_soft, c.body),
        }
    }
}

fn state_tone(receiver: Option<&ReceiverStatus>) -> Tone {
    match receiver {
        Some(r) if !r.enabled => Tone::Neutral,
        Some(r) if r.state == "casting" => Tone::Success,
        Some(r) if r.state == "suspended" => Tone::Warning,
        _ => Tone::Info,
    }
}

/// 状态胶囊的公共外壳：柔和底色 + 高对比前景色，圆角胶囊。
fn chip_shell(bg: Hsla, fg: Hsla) -> Div {
    div()
        .flex()
        .items_center()
        .flex_shrink_0()
        .px_2()
        .py(px(2.))
        .rounded_full()
        .bg(bg)
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
}

fn status_chip(tone: Tone, label: impl Into<SharedString>, c: &Palette) -> AnyElement {
    let (bg, fg) = tone.colors(c);
    chip_shell(bg, fg).child(label.into()).into_any_element()
}

/// 状态栏里的「指标」项：小圆点 + 名称 + 状态值，用来替代成段文字。
fn status_metric(
    label: &'static str,
    value: impl Into<SharedString>,
    tone: Tone,
    c: &Palette,
) -> AnyElement {
    let (_, fg) = tone.colors(c);
    div()
        .flex()
        .items_center()
        .gap(px(5.))
        .child(div().w(px(5.)).h(px(5.)).rounded_full().bg(fg))
        .child(div().text_color(c.muted).child(label))
        .child(
            div()
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .child(value.into()),
        )
        .into_any_element()
}

fn receiver_index(tag: &str) -> Option<usize> {
    RECEIVERS.iter().position(|card| card.tag == tag)
}

fn receiver_toggle(
    id: &'static str,
    checked: bool,
    busy: bool,
    disabled: bool,
    on_click: impl Fn(&bool, &mut Window, &mut App) + 'static,
    c: &Palette,
) -> AnyElement {
    div()
        .relative()
        .flex_shrink_0()
        .w(px(36.))
        .h(px(20.))
        .flex()
        .items_center()
        .justify_center()
        .child(
            Switch::new(id)
                .checked(checked)
                .disabled(disabled || busy)
                .on_click(on_click),
        )
        .when(busy, |this| {
            this.child(
                div()
                    .id(SharedString::from(format!("{id}-loading")))
                    .test_support()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .bg(c.blue_soft)
                    .child(Spinner::new().with_size(Size::Small).color(c.blue)),
            )
        })
        .into_any_element()
}

fn receiver_busy_chip(lang: Language, tag: &'static str, target: bool, c: &Palette) -> AnyElement {
    chip_shell(c.blue_soft, c.blue)
        .id(SharedString::from(format!("receiver-busy-{tag}")))
        .test_support()
        .gap_1()
        .child(Spinner::new().with_size(Size::Small).color(c.blue))
        .child(if target {
            lang.pick("正在启用…", "Enabling…")
        } else {
            lang.pick("正在关闭…", "Disabling…")
        })
        .into_any_element()
}

fn settings_section(title: &'static str, c: &Palette, rows: Vec<AnyElement>) -> AnyElement {
    let count = rows.len();

    div()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .pl(px(4.))
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(c.muted)
                .child(title),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .bg(c.card)
                .border_1()
                .border_color(c.border)
                .rounded(px(14.))
                .overflow_hidden()
                .children(rows.into_iter().enumerate().map(|(index, row)| {
                    div()
                        .px_4()
                        .py(px(14.))
                        .when(index + 1 < count, |this| {
                            this.border_b_1().border_color(c.border)
                        })
                        .child(row)
                        .into_any_element()
                })),
        )
        .into_any_element()
}

fn settings_control_row(
    title: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    c: &Palette,
    control: AnyElement,
) -> AnyElement {
    let title: SharedString = title.into();
    let detail: SharedString = detail.into();
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.))
                .min_w_0()
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(c.text)
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(c.muted)
                        .child(detail),
                ),
        )
        .child(control)
        .into_any_element()
}

impl Render for CastApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let scroll_id = SharedString::from(format!("page-scroll-{}", self.page.id()));
        let c = Palette::get(cx);

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(c.bg)
            .text_color(c.text)
            .child(self.title_bar(&c, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(self.sidebar(window, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(self.page_header(&c))
                            .child(
                                div()
                                    .id(scroll_id)
                                    .test_support()
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scroll()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .px(px(24.))
                                            .pb(px(28.))
                                            .child(self.page_content(cx)),
                                    ),
                            )
                            .child(self.bottom_actions(cx)),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::base::Root;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        ScrollDelta, TestAppContext, WindowBounds, WindowHandle,
        WindowOptions as TestWindowOptions, point, size,
    };
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    struct MockHub {
        status: Mutex<Status>,
        logs: Mutex<Vec<String>>,
        commands: Mutex<Vec<String>>,
        fail: bool,
    }

    impl MockHub {
        fn new(status: Status) -> Self {
            Self {
                status: Mutex::new(status),
                logs: Mutex::new(vec!["[hub] started".into(), "[airplay] waiting".into()]),
                commands: Mutex::new(Vec::new()),
                fail: false,
            }
        }

        fn commands(&self) -> Vec<String> {
            self.commands.lock().unwrap().clone()
        }
    }

    impl HubApi for MockHub {
        fn status(&self) -> Result<Status, String> {
            if self.fail {
                return Err("连接失败".into());
            }
            Ok(self.status.lock().unwrap().clone())
        }

        fn logs(&self, _n: usize) -> Result<Vec<String>, String> {
            if self.fail {
                return Err("连接失败".into());
            }
            Ok(self.logs.lock().unwrap().clone())
        }

        fn command(&self, line: &str) -> Result<(), String> {
            self.commands.lock().unwrap().push(line.to_string());
            let mut status = self.status.lock().unwrap();
            let mut parts = line.split_whitespace();
            match (parts.next(), parts.next()) {
                (Some("enable"), Some(tag)) => {
                    if let Some(r) = status.receivers.get_mut(tag) {
                        r.enabled = true;
                    }
                }
                (Some("disable"), Some(tag)) => {
                    if let Some(r) = status.receivers.get_mut(tag) {
                        r.enabled = false;
                    }
                }
                (Some("set"), Some("window-default")) => {
                    status.config.default_fullscreen = parts.next() == Some("fullscreen");
                }
                (Some("set"), Some("overlay")) => {
                    status.config.debug_overlay = parts.next() == Some("on");
                }
                (Some("set"), Some("lelink-quality")) => {
                    if let Some(quality) = parts.next().and_then(config::LelinkQuality::parse) {
                        status.config.lelink_quality = quality;
                    }
                }
                (Some("set"), Some("window")) => {
                    if let (Some(tag), Some(mode)) = (parts.next(), parts.next())
                        && let Some(mode) = config::WindowMode::parse(mode)
                    {
                        status.config.set_window_mode(tag, mode);
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }

    struct MockNet {
        status: Mutex<netmode::Status>,
        switched: Mutex<Vec<String>>,
    }

    impl MockNet {
        fn new(mode: &str) -> Self {
            Self {
                status: Mutex::new(netmode::Status {
                    mode: mode.to_string(),
                    interface: "wlan0".into(),
                    p2pd_active: false,
                    nm_unmanaged: false,
                    nm_state: "disconnected".into(),
                    detail: "测试网络".into(),
                }),
                switched: Mutex::new(Vec::new()),
            }
        }
    }

    impl NetmodeApi for MockNet {
        fn current(&self) -> netmode::Status {
            self.status.lock().unwrap().clone()
        }

        fn switch(&self, mode: &str) -> Result<(), NetSwitchError> {
            self.switched.lock().unwrap().push(mode.into());
            self.status.lock().unwrap().mode = mode.into();
            Ok(())
        }

        fn path(&self) -> String {
            "/usr/bin/cast-netmode".into()
        }
    }

    fn sample_status() -> Status {
        let mut receivers = BTreeMap::new();
        for tag in config::TAGS {
            receivers.insert(
                tag.to_string(),
                ReceiverStatus {
                    enabled: tag != config::LELINK,
                    state: "idle".into(),
                    owner: false,
                },
            );
        }
        Status {
            owner: String::new(),
            receivers,
            config: Config {
                name: "客厅电视".into(),
                dlna_port: 49494,
                receivers: config::TAGS
                    .iter()
                    .map(|t| ((*t).to_string(), true))
                    .collect(),
                ..Default::default()
            },
            p2p_connected: false,
        }
    }

    fn open(
        cx: &mut TestAppContext,
        hub: Arc<MockHub>,
        net: Arc<MockNet>,
    ) -> (WindowHandle<Root>, Entity<CastApp>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        cx.update(|cx| {
            let (window, app) = gpui_kit::open_window(
                TestWindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: point(px(0.), px(0.)),
                        size: size(px(980.), px(820.)),
                    })),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let hub_api: Arc<dyn HubApi> = hub.clone();
                    let net_api: Arc<dyn NetmodeApi> = net.clone();
                    cx.new(|cx| {
                        CastApp::new(window, cx, hub_api, net_api, UiPrefs::default(), false)
                    })
                },
            )
            .expect("open window");
            (window.downcast::<Root>().expect("base root"), app)
        })
    }

    fn render(cx: &mut TestAppContext, handle: WindowHandle<Root>, app: &Entity<CastApp>) {
        cx.update_window(handle.into(), |_, window, cx| {
            app.update(cx, |app, cx| {
                app.apply_status(Ok(sample_status()), window, cx);
                app.net_status = Some(MockNet::new(netmode::MODE_WIFI).current());
                cx.notify();
            });
            window.render_frame(cx);
        })
        .unwrap();
    }

    fn goto(cx: &mut TestAppContext, handle: WindowHandle<Root>, nav_id: &'static str) {
        cx.update_window(handle.into(), |_, window, cx| {
            window.click(nav_id, cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn switches_language_while_offline_without_changing_unsaved_input(cx: &mut TestAppContext) {
        let hub = Arc::new(MockHub::new(sample_status()));
        let net = Arc::new(MockNet::new(netmode::MODE_UNKNOWN));
        let (handle, app) = open(cx, hub.clone(), net);
        render(cx, handle, &app);
        goto(cx, handle, "nav-settings");
        cx.simulate_window_resize(handle.into(), size(px(820.), px(560.)));
        cx.update_window(handle.into(), |_, window, cx| {
            app.update(cx, |app, cx| {
                app.apply_status(Err("diagnostic".into()), window, cx);
                app.name_input.update(cx, |input, cx| {
                    input.set_value("Unsaved name", window, cx);
                });
            });
            window.render_frame(cx);
            for (choice, expected_device_name, expected_status) in [
                (Language::En, "Device name", "Offline"),
                (Language::ZhCn, "设备名称", "未运行"),
            ] {
                let id = SharedString::from(format!("language-{}", choice.as_str()));
                let button = window.find(id.clone());
                assert!(button.visible());
                assert!(button.bounds().right() <= window.viewport_size().width);
                window.click(id, cx);
                window.render_frame(cx);
                let input = window.find("settings-name");
                assert_eq!(input.label(), Some(expected_device_name));
                assert_eq!(input.placeholder(), Some(device_name_placeholder(choice)));
                let app = app.read(cx);
                assert_eq!(app.prefs.language, choice);
                assert_eq!(app.name_input.read(cx).value().as_ref(), "Unsaved name");
                let tray = app.tray_snapshot();
                assert_eq!(tray.language, choice);
                assert_eq!(tray.summary, expected_status);
            }
        })
        .unwrap();
        assert!(hub.commands().is_empty());
    }

    #[gpui_kit::test]
    fn renders_quick_home_and_detailed_pages(cx: &mut TestAppContext) {
        let hub = Arc::new(MockHub::new(sample_status()));
        let net = Arc::new(MockNet::new(netmode::MODE_WIFI));
        let (handle, app) = open(cx, hub, net);
        render(cx, handle, &app);
        cx.update_window(handle.into(), |_, window, _| {
            for id in [
                "pill",
                "status",
                "receiver-airplay",
                "receiver-dlna",
                "receiver-miracast",
                "receiver-lelink",
                "netmode-wifi",
                "netmode-miracast",
                "start-service",
                "open-config",
                "quit",
            ] {
                assert!(
                    window.try_find(id).is_some(),
                    "缺少首页控件 {id}，已注册路径: {}",
                    window.find_all("pill").len()
                );
            }
            assert!(
                window.try_find("settings-save").is_none(),
                "设置表单不应出现在首页"
            );
            assert!(window.try_find("logs").is_none(), "日志面板不应出现在首页");
            assert!(
                window.try_find("home-status").is_none(),
                "首页不再单独展示运行状态卡片，状态收敛到右上角徽标"
            );
            assert!(
                window.try_find("home-receivers-progress").is_none(),
                "首页不再展示接收端进度条"
            );
            assert_eq!(window.find("receiver-airplay").checked(), Some(true));
            assert_eq!(window.find("receiver-dlna").checked(), Some(true));
            assert_eq!(window.find("receiver-miracast").checked(), Some(true));
            assert_eq!(window.find("receiver-lelink").checked(), Some(false));
            assert_eq!(
                window.find("start-service").disabled(),
                Some(true),
                "服务在线时启动按钮应禁用"
            );
        })
        .unwrap();

        goto(cx, handle, "nav-settings");
        cx.update_window(handle.into(), |_, window, _| {
            assert!(window.try_find("settings-name").is_some());
            assert!(window.try_find("settings-port").is_some());
            assert!(window.try_find("settings-save").is_some());
            assert!(window.try_find("debug-overlay").is_some());
            assert_eq!(window.find("debug-overlay").checked(), Some(true));
            for id in ["theme-system", "theme-light", "theme-dark"] {
                assert!(window.try_find(id).is_some(), "缺少主题选项 {id}");
            }
            assert!(window.try_find("logs").is_none(), "日志不属于设置页");
        })
        .unwrap();

        goto(cx, handle, "nav-logs");
        cx.update_window(handle.into(), |_, window, _| {
            assert!(window.try_find("logs").is_some());
            assert!(window.try_find("settings-save").is_none());
            assert!(
                window.try_find("start-service").is_some(),
                "底部操作栏应始终固定显示"
            );
            let y = window.find("start-service").bounds().origin.y.as_f32();
            assert!(y > 700., "底部操作栏没有固定在窗口底部: y={y}");
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn sidebar_collapses_and_switches_pages(cx: &mut TestAppContext) {
        let hub = Arc::new(MockHub::new(sample_status()));
        let net = Arc::new(MockNet::new(netmode::MODE_WIFI));
        let (handle, app) = open(cx, hub, net);
        assert!(
            app.read_with(cx, |app, _| app.brand_icon.is_some()),
            "品牌 SVG 图标没有成功渲染"
        );
        render(cx, handle, &app);
        cx.update_window(handle.into(), |_, window, cx| {
            for id in [
                "sidebar",
                "sidebar-toggle",
                "sidebar-brand-icon",
                "sidebar-brand-text",
                "nav-home",
                "nav-receivers",
                "nav-network",
                "nav-settings",
                "nav-logs",
            ] {
                assert!(window.try_find(id).is_some(), "缺少控件 {id}");
            }
            assert_eq!(window.find("sidebar").bounds().size.width, px(224.));
            let icon_center = window
                .find("sidebar-brand-icon")
                .bounds()
                .center()
                .y
                .as_f32();
            let text_center = window
                .find("sidebar-brand-text")
                .bounds()
                .center()
                .y
                .as_f32();
            assert!(
                (icon_center - text_center).abs() <= 0.5,
                "品牌图标和文字没有垂直居中: {icon_center} vs {text_center}"
            );
            window.click("sidebar-toggle", cx);
        })
        .unwrap();
        cx.executor()
            .advance_clock(Duration::from_millis(SIDEBAR_ANIMATION_MS));
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
        cx.update_window(handle.into(), |_, window, _| {
            assert_eq!(window.find("sidebar").bounds().size.width, px(64.));
        })
        .unwrap();

        cx.update_window(handle.into(), |_, window, cx| {
            window.click("nav-network", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
        cx.update_window(handle.into(), |_, window, _| {
            assert!(window.try_find("netmode-wifi").is_some());
            assert!(window.try_find("receiver-airplay").is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn clicking_airplay_switch_sends_disable_and_enable(cx: &mut TestAppContext) {
        let hub = Arc::new(MockHub::new(sample_status()));
        let net = Arc::new(MockNet::new(netmode::MODE_WIFI));
        let (handle, app) = open(cx, hub.clone(), net);
        render(cx, handle, &app);
        cx.update_window(handle.into(), |_, window, cx| {
            window.click("receiver-airplay", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
        assert_eq!(hub.commands(), vec!["disable airplay"]);
        cx.update_window(handle.into(), |_, window, _| {
            assert_eq!(window.find("receiver-airplay").checked(), Some(false));
            assert_eq!(
                window.find("receiver-airplay").disabled(),
                Some(true),
                "切换期间开关应显示 loading 并禁止重复点击"
            );
            assert!(
                window.try_find("receiver-airplay-loading").is_some(),
                "缺少开关 loading 指示"
            );
            assert!(
                window.try_find("receiver-busy-airplay").is_some(),
                "缺少切换中的状态提示"
            );
        })
        .unwrap();

        cx.executor()
            .advance_clock(Duration::from_millis(RECEIVER_LOADING_MS));
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
        cx.update_window(handle.into(), |_, window, _| {
            assert!(window.try_find("receiver-airplay-loading").is_none());
            assert!(window.try_find("receiver-busy-airplay").is_none());
        })
        .unwrap();

        cx.update_window(handle.into(), |_, window, cx| {
            window.click("receiver-airplay", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.executor()
            .advance_clock(Duration::from_millis(RECEIVER_LOADING_MS));
        cx.run_until_parked();
        assert_eq!(
            hub.commands(),
            vec!["disable airplay".to_string(), "enable airplay".to_string()]
        );
    }

    #[gpui_kit::test]
    fn saving_settings_sends_name_and_port_changes(cx: &mut TestAppContext) {
        let hub = Arc::new(MockHub::new(sample_status()));
        let net = Arc::new(MockNet::new(netmode::MODE_WIFI));
        let (handle, app) = open(cx, hub.clone(), net);
        render(cx, handle, &app);
        goto(cx, handle, "nav-settings");
        cx.update_window(handle.into(), |_, window, cx| {
            app.update(cx, |app, cx| {
                app.name_input.update(cx, |state, cx| {
                    state.set_value("书房电视", window, cx);
                });
                app.port_input.update(cx, |state, cx| {
                    state.set_value("49501", window, cx);
                });
                cx.notify();
            });
            window.render_frame(cx);
            window.click("settings-save", cx);
        })
        .unwrap();
        cx.run_until_parked();
        let commands = hub.commands();
        assert!(
            commands.contains(&"set name 书房电视".to_string()),
            "{commands:?}"
        );
        assert!(
            commands.contains(&"set dlna-port 49501".to_string()),
            "{commands:?}"
        );
        cx.update_window(handle.into(), |_, window, cx| {
            assert!(
                !window.notifications(cx).is_empty(),
                "保存设置后应显示 toast"
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn netmode_buttons_are_disabled_for_current_mode(cx: &mut TestAppContext) {
        let hub = Arc::new(MockHub::new(sample_status()));
        let net = Arc::new(MockNet::new(netmode::MODE_WIFI));
        let (handle, app) = open(cx, hub, net);
        render(cx, handle, &app);
        cx.update_window(handle.into(), |_, window, _| {
            assert_eq!(window.find("netmode-wifi").disabled(), Some(true));
            assert_eq!(window.find("netmode-miracast").disabled(), None);
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn miracast_is_unavailable_without_wireless_nic(cx: &mut TestAppContext) {
        let hub = Arc::new(MockHub::new(sample_status()));
        let net = Arc::new(MockNet::new(netmode::MODE_UNKNOWN));
        let (handle, app) = open(cx, hub, net);
        cx.update_window(handle.into(), |_, window, cx| {
            app.update(cx, |app, cx| {
                app.apply_status(Ok(sample_status()), window, cx);
                app.net_status = Some(MockNet::new(netmode::MODE_UNKNOWN).current());
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(
                window.find("receiver-miracast").disabled(),
                Some(true),
                "无无线网卡时 Miracast 接收端开关应禁用"
            );
            assert_eq!(
                window.find("receiver-miracast").checked(),
                Some(false),
                "无无线网卡时 Miracast 不应显示为已开启"
            );
            assert_eq!(
                window.find("receiver-airplay").disabled(),
                None,
                "没有无线网卡不应影响 AirPlay"
            );
            assert_eq!(window.find("receiver-lelink").disabled(), None);
            assert_eq!(
                window.find("netmode-miracast").disabled(),
                Some(true),
                "无无线网卡时不应允许切到 Miracast 模式"
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn shows_disconnected_state_when_hub_is_unreachable(cx: &mut TestAppContext) {
        let mut hub = MockHub::new(sample_status());
        hub.fail = true;
        let hub = Arc::new(hub);
        let net = Arc::new(MockNet::new(netmode::MODE_UNKNOWN));
        let (handle, app) = open(cx, hub, net);
        cx.update_window(handle.into(), |_, window, cx| {
            app.update(cx, |app, cx| {
                app.apply_status(Err("连接失败".into()), window, cx);
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.find("pill").visible());
            assert_eq!(window.find("receiver-airplay").disabled(), Some(true));
            assert_eq!(
                window.find("start-service").disabled(),
                None,
                "服务未运行时应允许手动启动"
            );
        })
        .unwrap();
        let (connected, (summary, _)) =
            app.read_with(cx, |app, _| (app.connected(), app.status_summary()));
        assert!(!connected, "服务不可达时不能被判定为在线");
        assert_eq!(summary, "未运行");
    }

    #[gpui_kit::test]
    fn receiver_cards_reflow_without_clipping(cx: &mut TestAppContext) {
        let mut status = sample_status();
        status.owner = config::LELINK.into();
        *status.receivers.get_mut(config::LELINK).unwrap() = ReceiverStatus {
            enabled: true,
            state: "casting".into(),
            owner: true,
        };
        let hub = Arc::new(MockHub::new(status.clone()));
        let net = Arc::new(MockNet::new(netmode::MODE_UNKNOWN));
        let (handle, app) = open(cx, hub, net.clone());
        render(cx, handle, &app);
        goto(cx, handle, "nav-receivers");
        cx.update_window(handle.into(), |_, window, cx| {
            app.update(cx, |app, cx| {
                app.apply_status(Ok(status), window, cx);
                app.net_status = Some(net.current());
                cx.notify();
            });
        })
        .unwrap();

        let assert_layout = |window: &Window, cols: usize| {
            let left = window.find("sidebar").bounds().right();
            let right = window.viewport_size().width;
            let bounds = RECEIVERS.map(|receiver| {
                let card = window
                    .find(SharedString::from(format!(
                        "receiver-card-{}",
                        receiver.tag
                    )))
                    .bounds();
                let toggle = window.find(receiver.id);
                assert!(card.left() >= left && card.right() <= right, "{card:?}");
                assert!(toggle.visible(), "{} 不可见", receiver.id);
                let toggle = toggle.bounds();
                assert!(toggle.right() <= card.right());
                card
            });
            for row in bounds.chunks(cols) {
                assert_eq!(row[0].left(), bounds[0].left());
                for (i, card) in row.iter().enumerate() {
                    assert_eq!(card.top(), row[0].top());
                    assert_eq!(card.size, row[0].size);
                    if i > 0 {
                        assert!(row[i - 1].right() < card.left());
                    }
                }
            }
            if cols == 2 {
                assert!(bounds[2].top() > bounds[0].bottom());
            }
        };

        cx.simulate_window_resize(handle.into(), size(px(820.), px(560.)));
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_layout(window, 2);
            app.update(cx, |app, cx| app.set_language(Language::En, window, cx));
            window.render_frame(cx);
            assert_layout(window, 2);
        })
        .unwrap();

        cx.simulate_window_resize(handle.into(), size(px(980.), px(820.)));
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_layout(window, 2);
            window.click("sidebar-toggle", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_layout(window, 4);
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn receiver_page_window_mode_controls_send_commands(cx: &mut TestAppContext) {
        let hub = Arc::new(MockHub::new(sample_status()));
        let net = Arc::new(MockNet::new(netmode::MODE_WIFI));
        let (handle, app) = open(cx, hub.clone(), net);
        render(cx, handle, &app);
        goto(cx, handle, "nav-receivers");

        cx.update_window(handle.into(), |_, window, cx| {
            for id in [
                "window-default-fullscreen",
                "window-mode-airplay-follow",
                "window-mode-airplay-fullscreen",
                "window-mode-airplay-window",
                "window-mode-dlna-follow",
                "window-mode-dlna-fullscreen",
                "window-mode-dlna-window",
                "window-mode-miracast-follow",
                "window-mode-miracast-fullscreen",
                "window-mode-miracast-window",
            ] {
                assert!(window.try_find(id).is_some(), "缺少窗口模式控件 {id}");
            }
            assert_eq!(
                window.find("window-default-fullscreen").checked(),
                Some(false)
            );
            window.click("window-default-fullscreen", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
        assert!(
            hub.commands()
                .contains(&"set window-default fullscreen".to_string()),
            "{:?}",
            hub.commands()
        );
        cx.update_window(handle.into(), |_, window, _| {
            assert_eq!(
                window.find("window-default-fullscreen").checked(),
                Some(true)
            );
        })
        .unwrap();

        cx.update_window(handle.into(), |_, window, cx| {
            window.click("window-mode-dlna-window", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
        assert!(
            hub.commands()
                .contains(&"set window dlna window".to_string()),
            "{:?}",
            hub.commands()
        );
        app.read_with(cx, |app, _| {
            assert_eq!(app.window_mode(config::DLNA), config::WindowMode::Window);
            assert_eq!(app.window_mode(config::AIRPLAY), config::WindowMode::Follow);
        });
    }

    #[gpui_kit::test]
    fn settings_lelink_quality_sends_command_and_refreshes_status(cx: &mut TestAppContext) {
        let hub = Arc::new(MockHub::new(sample_status()));
        let net = Arc::new(MockNet::new(netmode::MODE_WIFI));
        let (handle, app) = open(cx, hub.clone(), net);
        render(cx, handle, &app);
        goto(cx, handle, "nav-settings");

        app.read_with(cx, |app, _| {
            assert_eq!(app.lelink_quality(), config::LelinkQuality::P1080);
        });
        cx.update_window(handle.into(), |_, window, cx| {
            for id in [
                "lelink-quality-720p",
                "lelink-quality-1080p",
                "lelink-quality-1440p",
            ] {
                assert!(window.try_find(id).is_some(), "缺少分辨率档位 {id}");
            }
            window.click("lelink-quality-1440p", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            hub.commands()
                .contains(&"set lelink-quality 1440p".to_string())
        );
        app.read_with(cx, |app, _| {
            assert_eq!(app.lelink_quality(), config::LelinkQuality::P1440);
        });
    }

    #[gpui_kit::test]
    fn debug_overlay_switch_sends_commands_and_reflects_state(cx: &mut TestAppContext) {
        let hub = Arc::new(MockHub::new(sample_status()));
        let net = Arc::new(MockNet::new(netmode::MODE_WIFI));
        let (handle, app) = open(cx, hub.clone(), net);
        render(cx, handle, &app);
        goto(cx, handle, "nav-settings");

        cx.update_window(handle.into(), |_, window, cx| {
            window.scroll(
                "page-scroll-settings",
                ScrollDelta::Pixels(point(px(0.), px(-400.))),
                cx,
            );
            assert_eq!(window.find("debug-overlay").checked(), Some(true));
            window.click("debug-overlay", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
        assert!(
            hub.commands().contains(&"set overlay off".to_string()),
            "{:?}",
            hub.commands()
        );
        cx.update_window(handle.into(), |_, window, _| {
            assert_eq!(window.find("debug-overlay").checked(), Some(false));
        })
        .unwrap();

        cx.update_window(handle.into(), |_, window, cx| {
            window.click("debug-overlay", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
        })
        .unwrap();
        assert!(
            hub.commands().contains(&"set overlay on".to_string()),
            "{:?}",
            hub.commands()
        );
    }

    #[gpui_kit::test]
    fn debug_overlay_switch_is_disabled_when_hub_is_unreachable(cx: &mut TestAppContext) {
        let mut hub = MockHub::new(sample_status());
        hub.fail = true;
        let hub = Arc::new(hub);
        let net = Arc::new(MockNet::new(netmode::MODE_UNKNOWN));
        let (handle, app) = open(cx, hub, net);
        cx.update_window(handle.into(), |_, window, cx| {
            app.update(cx, |app, cx| {
                app.page = Page::Settings;
                app.apply_status(Err("连接失败".into()), window, cx);
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(window.find("debug-overlay").disabled(), Some(true));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn window_mode_controls_are_disabled_when_hub_is_unreachable(cx: &mut TestAppContext) {
        let mut hub = MockHub::new(sample_status());
        hub.fail = true;
        let hub = Arc::new(hub);
        let net = Arc::new(MockNet::new(netmode::MODE_UNKNOWN));
        let (handle, app) = open(cx, hub, net);
        cx.update_window(handle.into(), |_, window, cx| {
            app.update(cx, |app, cx| {
                app.page = Page::Receivers;
                app.apply_status(Err("连接失败".into()), window, cx);
                cx.notify();
            });
            window.render_frame(cx);
            assert_eq!(
                window.find("window-default-fullscreen").disabled(),
                Some(true)
            );
            assert_eq!(
                window.find("window-mode-airplay-window").disabled(),
                Some(true)
            );
        })
        .unwrap();
    }

    #[test]
    fn desktop_entry_matches_window_identity_and_icon() {
        let desktop = include_str!("../../packaging/cast-gui.desktop");
        let icon = include_str!("../../assets/cast.svg");

        assert!(desktop.contains(&format!("StartupWMClass={APP_ID}")));
        assert!(desktop.contains("Name=投屏中心"));
        assert!(desktop.contains("Icon=cast"));
        assert!(icon.contains("viewBox=\"0 0 128 128\""));
        assert!(icon.contains("<title>投屏中心</title>"));
    }

    #[test]
    fn sidebar_icons_are_bundled() {
        use gpui_kit::AssetSource as _;
        use gpui_kit::component::IconNamed as _;

        let assets = gpui_kit::assets::Assets;
        let icons = Page::ALL
            .map(Page::icon)
            .into_iter()
            .chain([IconName::PanelLeftOpen, IconName::PanelLeftClose]);
        for icon in icons {
            let path = icon.path();
            assert!(
                assets.load(&path).unwrap().is_some(),
                "缺少图标资源: {path}"
            );
        }
    }
}
