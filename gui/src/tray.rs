//! System tray integration (StatusNotifierItem over D-Bus).

use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, Sender};

use ksni::Tray;
use ksni::blocking::TrayMethods;
use ksni::menu;

use crate::tray_icon;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TrayState {
    #[default]
    Connecting,
    Idle,
    Casting,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayReceiver {
    pub tag: &'static str,
    pub title: &'static str,
    pub enabled: bool,
    pub owner: bool,
    pub state: &'static str,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TraySnapshot {
    pub state: TrayState,
    pub summary: String,
    pub detail: String,
    pub device: String,
    /// Human-readable name of the active sender, empty when nobody is casting.
    pub owner: String,
    /// Network description, empty while unknown.
    pub network: String,
    pub receivers: Vec<TrayReceiver>,
}

#[derive(Clone, Debug)]
pub enum TrayAction {
    Show,
    Quit,
    Refresh,
    StartService,
    ToggleReceiver(&'static str, bool),
    SetAll(bool),
}

pub struct TrayBridge {
    handle: ksni::blocking::Handle<CastTray>,
    last: Mutex<TraySnapshot>,
    rx: Receiver<TrayAction>,
}

impl TrayBridge {
    pub fn start() -> Option<Self> {
        let (action_tx, action_rx) = mpsc::channel();
        let tray = CastTray {
            snapshot: TraySnapshot::default(),
            actions: action_tx,
        };
        match tray.spawn() {
            Ok(handle) => Some(Self {
                handle,
                last: Mutex::new(TraySnapshot::default()),
                rx: action_rx,
            }),
            Err(err) => {
                eprintln!("cast-gui: 无法创建系统托盘: {err}");
                None
            }
        }
    }

    pub fn update(&self, snapshot: TraySnapshot) {
        let mut last = match self.last.lock() {
            Ok(last) => last,
            Err(poisoned) => poisoned.into_inner(),
        };
        if *last == snapshot {
            return;
        }
        if self
            .handle
            .update(|tray| tray.snapshot = snapshot.clone())
            .is_some()
        {
            *last = snapshot;
        }
    }

    pub fn try_recv(&self) -> Option<TrayAction> {
        self.rx.try_recv().ok()
    }
}

struct CastTray {
    snapshot: TraySnapshot,
    actions: Sender<TrayAction>,
}

impl CastTray {
    fn send(&self, action: TrayAction) {
        let _ = self.actions.send(action);
    }
}

impl Tray for CastTray {
    fn id(&self) -> String {
        "cast-gui".into()
    }

    fn title(&self) -> String {
        "投屏中心".into()
    }

    fn icon_name(&self) -> String {
        match self.snapshot.state {
            TrayState::Casting => "media-playback-start-symbolic",
            TrayState::Error => "dialog-error-symbolic",
            TrayState::Idle | TrayState::Connecting => "video-display-symbolic",
        }
        .into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![tray_icon::pixmap(self.snapshot.state)]
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let description = if self.snapshot.network.is_empty() {
            self.snapshot.detail.clone()
        } else {
            format!("{}\n{}", self.snapshot.detail, self.snapshot.network)
        };
        ksni::ToolTip {
            title: format!("投屏中心 · {}", self.snapshot.summary),
            description,
            icon_pixmap: vec![tray_icon::pixmap(self.snapshot.state)],
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        let connected = matches!(self.snapshot.state, TrayState::Idle | TrayState::Casting);

        let mut items: Vec<ksni::MenuItem<Self>> = vec![
            menu::StandardItem {
                label: format!("状态：{}", self.snapshot.summary),
                enabled: false,
                ..Default::default()
            }
            .into(),
            menu::StandardItem {
                label: self.snapshot.detail.clone(),
                enabled: false,
                ..Default::default()
            }
            .into(),
        ];

        if !self.snapshot.owner.is_empty() {
            items.push(
                menu::StandardItem {
                    label: format!("投屏源：{}", self.snapshot.owner),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        }
        if !self.snapshot.device.is_empty() {
            items.push(
                menu::StandardItem {
                    label: format!("设备：{}", self.snapshot.device),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        }
        if !self.snapshot.network.is_empty() {
            items.push(
                menu::StandardItem {
                    label: format!("网络：{}", self.snapshot.network),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        }

        items.push(menu::MenuItem::Separator);

        for receiver in &self.snapshot.receivers {
            let tag = receiver.tag;
            let enabled = receiver.enabled;
            let label = if receiver.owner {
                format!("{} · {}（当前）", receiver.title, receiver.state)
            } else {
                format!("{} · {}", receiver.title, receiver.state)
            };
            items.push(
                menu::CheckmarkItem {
                    label,
                    enabled: connected,
                    checked: enabled,
                    activate: Box::new(move |tray: &mut Self| {
                        tray.send(TrayAction::ToggleReceiver(tag, !enabled));
                    }),
                    ..Default::default()
                }
                .into(),
            );
        }

        if connected {
            items.push(menu::MenuItem::Separator);
            items.push(
                menu::StandardItem {
                    label: "全部启用".to_string(),
                    activate: Box::new(|tray: &mut Self| tray.send(TrayAction::SetAll(true))),
                    ..Default::default()
                }
                .into(),
            );
            items.push(
                menu::StandardItem {
                    label: "全部关闭".to_string(),
                    activate: Box::new(|tray: &mut Self| tray.send(TrayAction::SetAll(false))),
                    ..Default::default()
                }
                .into(),
            );
        }

        items.push(menu::MenuItem::Separator);
        items.push(
            menu::StandardItem {
                label: "打开投屏中心".to_string(),
                icon_name: "window-new-symbolic".into(),
                activate: Box::new(|tray: &mut Self| tray.send(TrayAction::Show)),
                ..Default::default()
            }
            .into(),
        );
        if self.snapshot.state == TrayState::Error {
            items.push(
                menu::StandardItem {
                    label: "启动 cast-hub 服务".to_string(),
                    activate: Box::new(|tray: &mut Self| tray.send(TrayAction::StartService)),
                    ..Default::default()
                }
                .into(),
            );
        }
        items.push(
            menu::StandardItem {
                label: "刷新状态".to_string(),
                icon_name: "view-refresh-symbolic".into(),
                activate: Box::new(|tray: &mut Self| tray.send(TrayAction::Refresh)),
                ..Default::default()
            }
            .into(),
        );
        items.push(
            menu::StandardItem {
                label: "退出".to_string(),
                icon_name: "application-exit-symbolic".into(),
                activate: Box::new(|tray: &mut Self| tray.send(TrayAction::Quit)),
                ..Default::default()
            }
            .into(),
        );

        items
    }
}
