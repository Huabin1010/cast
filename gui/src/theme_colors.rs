//! 界面自定义配色：随 gpui-kit 主题的明暗模式切换。
//!
//! gpui-kit 的组件（按钮、开关、标签等）自带主题色，这里只负责本应用
//! 手工绘制的卡片、侧栏、状态胶囊等颜色，让它们在浅色/深色下都保持可读。

use std::path::PathBuf;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::{App, Hsla, Window, rgb};
use serde::{Deserialize, Serialize};

fn color(hex: u32) -> Hsla {
    rgb(hex).into()
}

/// 一个界面帧里用到的全部自定义颜色。
#[derive(Clone, Copy)]
pub struct Palette {
    pub bg: Hsla,
    pub card: Hsla,
    pub border: Hsla,
    pub text: Hsla,
    /// 正文次级文字（比 muted 更深一点）
    pub body: Hsla,
    pub muted: Hsla,
    pub hover: Hsla,
    pub green: Hsla,
    pub green_soft: Hsla,
    pub red: Hsla,
    pub red_soft: Hsla,
    pub yellow: Hsla,
    pub yellow_soft: Hsla,
    pub blue: Hsla,
    pub blue_soft: Hsla,
    /// 中性浅底（例如“已关闭”状态胶囊）
    pub neutral_soft: Hsla,
    /// 深色/浅色反色提示条
    pub tooltip_border: Hsla,
    pub console_bg: Hsla,
    pub console_text: Hsla,
    /// 强调色背景上的文字
    pub on_accent: Hsla,
}

impl Palette {
    pub fn get(cx: &App) -> Self {
        if cx.theme().is_dark() {
            Self::dark()
        } else {
            Self::light()
        }
    }

    fn light() -> Self {
        Self {
            bg: color(0xf4f6fa),
            card: color(0xffffff),
            border: color(0xe3e7ef),
            text: color(0x1f2430),
            body: color(0x4b5563),
            muted: color(0x77808f),
            hover: color(0xf5f7fb),
            green: color(0x2f9e6b),
            green_soft: color(0xe7f6ee),
            red: color(0xc24545),
            red_soft: color(0xfbeaea),
            yellow: color(0xb98218),
            yellow_soft: color(0xfdf3df),
            blue: color(0x3b6fd4),
            blue_soft: color(0xecf2ff),
            neutral_soft: color(0xf0f2f5),
            tooltip_border: color(0x363d4b),
            console_bg: color(0x11151c),
            console_text: color(0xc9d4e3),
            on_accent: color(0xffffff),
        }
    }

    fn dark() -> Self {
        Self {
            bg: color(0x0f1217),
            card: color(0x171c24),
            border: color(0x272e3a),
            text: color(0xe6eaf2),
            body: color(0xb9c2d0),
            muted: color(0x8b95a5),
            hover: color(0x1e2430),
            green: color(0x57d195),
            green_soft: color(0x16301f),
            red: color(0xff8078),
            red_soft: color(0x3a1e1f),
            yellow: color(0xe8b056),
            yellow_soft: color(0x322615),
            blue: color(0x7ba4ff),
            blue_soft: color(0x17223c),
            neutral_soft: color(0x1c232d),
            tooltip_border: color(0x333b48),
            console_bg: color(0x0a0d12),
            console_text: color(0xc9d4e3),
            on_accent: color(0xffffff),
        }
    }
}

/// 用户对外观的选择，默认跟随系统。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ThemeChoice {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeChoice {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn label(self) -> &'static str {
        match self {
            Self::System => "跟随系统",
            Self::Light => "浅色",
            Self::Dark => "深色",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "system" => Some(Self::System),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct UiPrefs {
    #[serde(default)]
    theme: Option<String>,
}

fn prefs_path() -> PathBuf {
    cast_core::config::path().with_file_name("ui.json")
}

/// 读取上次选择的外观；没有记录或读取失败时跟随系统。
pub fn load_theme_choice() -> ThemeChoice {
    let Ok(data) = std::fs::read(prefs_path()) else {
        return ThemeChoice::System;
    };
    let Ok(prefs) = serde_json::from_slice::<UiPrefs>(&data) else {
        return ThemeChoice::System;
    };
    prefs
        .theme
        .as_deref()
        .and_then(ThemeChoice::parse)
        .unwrap_or_default()
}

/// 记住用户选择的外观，失败时忽略（只影响下次启动）。
pub fn save_theme_choice(choice: ThemeChoice) {
    let prefs = UiPrefs {
        theme: Some(choice.as_str().to_string()),
    };
    let Ok(data) = serde_json::to_vec_pretty(&prefs) else {
        return;
    };
    let path = prefs_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, data);
}

/// 把外观选择应用到 gpui-kit 主题。
pub fn apply_theme(choice: ThemeChoice, window: Option<&mut Window>, cx: &mut App) {
    match choice {
        ThemeChoice::System => Theme::sync_system_appearance(window, cx),
        ThemeChoice::Light => Theme::change(ThemeMode::Light, window, cx),
        ThemeChoice::Dark => Theme::change(ThemeMode::Dark, window, cx),
    }
}
