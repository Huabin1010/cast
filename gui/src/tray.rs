//! System tray integration (StatusNotifierItem over D-Bus).

use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, Sender};

use ksni::Tray;
use ksni::blocking::TrayMethods;
use ksni::menu;

use crate::locale::Language;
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
    /// Language used for the menu and for the text supplied by the GUI.
    pub language: Language,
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
    pub fn start(language: Language) -> Option<Self> {
        let (action_tx, action_rx) = mpsc::channel();
        let snapshot = TraySnapshot {
            language,
            summary: language.pick("连接中", "Connecting").into(),
            detail: language
                .pick("正在读取 cast-hub 状态", "Checking cast-hub status")
                .into(),
            ..TraySnapshot::default()
        };
        let tray = CastTray {
            snapshot: snapshot.clone(),
            actions: action_tx,
        };
        match tray.spawn() {
            Ok(handle) => Some(Self {
                handle,
                last: Mutex::new(snapshot),
                rx: action_rx,
            }),
            Err(err) => {
                let message = language.pick("无法创建系统托盘", "Could not create system tray");
                eprintln!("cast-gui: {message}: {err}");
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
        self.snapshot.language.name().into()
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
            title: format!(
                "{} · {}",
                self.snapshot.language.name(),
                self.snapshot.summary
            ),
            description,
            icon_pixmap: vec![tray_icon::pixmap(self.snapshot.state)],
            ..Default::default()
        }
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        let language = self.snapshot.language;
        let connected = matches!(self.snapshot.state, TrayState::Idle | TrayState::Casting);

        let mut items: Vec<ksni::MenuItem<Self>> = vec![
            menu::StandardItem {
                label: format!(
                    "{}{}",
                    language.pick("状态：", "Status: "),
                    self.snapshot.summary
                ),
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
                    label: format!(
                        "{}{}",
                        language.pick("投屏源：", "Source: "),
                        self.snapshot.owner
                    ),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        }
        if !self.snapshot.device.is_empty() {
            items.push(
                menu::StandardItem {
                    label: format!(
                        "{}{}",
                        language.pick("设备：", "Device: "),
                        self.snapshot.device
                    ),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        }
        if !self.snapshot.network.is_empty() {
            items.push(
                menu::StandardItem {
                    label: format!(
                        "{}{}",
                        language.pick("网络：", "Network: "),
                        self.snapshot.network
                    ),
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
            let mut label = format!("{} · {}", receiver.title, receiver.state);
            if receiver.owner {
                label.push_str(language.pick("（当前）", " (active)"));
            }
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
                    label: language.pick("全部启用", "Enable all").into(),
                    activate: Box::new(|tray: &mut Self| tray.send(TrayAction::SetAll(true))),
                    ..Default::default()
                }
                .into(),
            );
            items.push(
                menu::StandardItem {
                    label: language.pick("全部关闭", "Disable all").into(),
                    activate: Box::new(|tray: &mut Self| tray.send(TrayAction::SetAll(false))),
                    ..Default::default()
                }
                .into(),
            );
        }

        items.push(menu::MenuItem::Separator);
        items.push(
            menu::StandardItem {
                label: language.pick("打开投屏中心", "Open Cast Center").into(),
                icon_name: "window-new-symbolic".into(),
                activate: Box::new(|tray: &mut Self| tray.send(TrayAction::Show)),
                ..Default::default()
            }
            .into(),
        );
        if self.snapshot.state == TrayState::Error {
            items.push(
                menu::StandardItem {
                    label: language
                        .pick("启动 cast-hub 服务", "Start cast-hub service")
                        .into(),
                    activate: Box::new(|tray: &mut Self| tray.send(TrayAction::StartService)),
                    ..Default::default()
                }
                .into(),
            );
        }
        items.push(
            menu::StandardItem {
                label: language.pick("刷新状态", "Refresh status").into(),
                icon_name: "view-refresh-symbolic".into(),
                activate: Box::new(|tray: &mut Self| tray.send(TrayAction::Refresh)),
                ..Default::default()
            }
            .into(),
        );
        items.push(
            menu::StandardItem {
                label: language.pick("退出", "Quit").into(),
                icon_name: "application-exit-symbolic".into(),
                activate: Box::new(|tray: &mut Self| tray.send(TrayAction::Quit)),
                ..Default::default()
            }
            .into(),
        );

        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn menu_labels(tray: &CastTray) -> Vec<String> {
        tray.menu()
            .into_iter()
            .filter_map(|item| match item {
                menu::MenuItem::Standard(item) => Some(item.label),
                menu::MenuItem::Checkmark(item) => Some(item.label),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn menu_and_tooltip_follow_snapshot_language() {
        let (actions, _) = mpsc::channel();
        let mut tray = CastTray {
            snapshot: TraySnapshot {
                language: Language::En,
                state: TrayState::Casting,
                summary: "Casting".into(),
                detail: "Casting from AirPlay".into(),
                owner: "AirPlay".into(),
                device: "Living Room".into(),
                network: "Wi-Fi".into(),
                receivers: vec![TrayReceiver {
                    tag: "airplay",
                    title: "AirPlay",
                    enabled: true,
                    owner: true,
                    state: "Casting",
                }],
            },
            actions,
        };
        assert_eq!(tray.title(), "Cast Center");
        let tooltip = tray.tool_tip();
        assert_eq!(tooltip.title, "Cast Center · Casting");
        assert_eq!(tooltip.description, "Casting from AirPlay\nWi-Fi");
        assert_eq!(
            menu_labels(&tray),
            [
                "Status: Casting",
                "Casting from AirPlay",
                "Source: AirPlay",
                "Device: Living Room",
                "Network: Wi-Fi",
                "AirPlay · Casting (active)",
                "Enable all",
                "Disable all",
                "Open Cast Center",
                "Refresh status",
                "Quit",
            ]
        );

        tray.snapshot = TraySnapshot {
            language: Language::ZhCn,
            state: TrayState::Error,
            summary: "未运行".into(),
            detail: "服务未连接".into(),
            ..TraySnapshot::default()
        };
        assert_eq!(tray.title(), "投屏中心");
        let tooltip = tray.tool_tip();
        assert_eq!(tooltip.title, "投屏中心 · 未运行");
        assert_eq!(tooltip.description, "服务未连接");
        assert_eq!(
            menu_labels(&tray),
            [
                "状态：未运行",
                "服务未连接",
                "打开投屏中心",
                "启动 cast-hub 服务",
                "刷新状态",
                "退出",
            ]
        );
    }
}
