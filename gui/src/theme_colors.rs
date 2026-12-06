//! 界面自定义配色：随 gpui-kit 主题的明暗模式切换。
//!
//! gpui-kit 的组件（按钮、开关、标签等）自带主题色，这里只负责本应用
//! 手工绘制的卡片、侧栏、状态胶囊等颜色，让它们在浅色/深色下都保持可读。

use std::path::PathBuf;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::{App, Hsla, Window, rgb};
use serde_json::{Value, json};

use crate::locale::Language;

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

    pub fn label(self, language: Language) -> &'static str {
        match self {
            Self::System => language.pick("跟随系统", "Follow system"),
            Self::Light => language.pick("浅色", "Light"),
            Self::Dark => language.pick("深色", "Dark"),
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UiPrefs {
    pub theme: ThemeChoice,
    pub language: Language,
}

impl UiPrefs {
    pub fn load() -> Self {
        match std::fs::read(prefs_path()) {
            Ok(data) => Self::decode(&data),
            Err(_) => Self::default(),
        }
    }

    pub fn save(self) {
        let Ok(data) = serde_json::to_vec_pretty(&self.encode()) else {
            return;
        };
        let path = prefs_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, data);
    }

    fn decode(data: &[u8]) -> Self {
        let Ok(prefs) = serde_json::from_slice::<Value>(data) else {
            return Self::default();
        };
        Self {
            theme: prefs["theme"]
                .as_str()
                .and_then(ThemeChoice::parse)
                .unwrap_or_default(),
            language: prefs["language"]
                .as_str()
                .and_then(|value| {
                    Language::ALL
                        .into_iter()
                        .find(|lang| lang.as_str() == value)
                })
                .unwrap_or_default(),
        }
    }

    fn encode(self) -> Value {
        json!({ "theme": self.theme.as_str(), "language": self.language.as_str() })
    }
}

fn prefs_path() -> PathBuf {
    cast_core::config::path().with_file_name("ui.json")
}

/// 把外观选择应用到 gpui-kit 主题。
pub fn apply_theme(choice: ThemeChoice, window: Option<&mut Window>, cx: &mut App) {
    match choice {
        ThemeChoice::System => Theme::sync_system_appearance(window, cx),
        ThemeChoice::Light => Theme::change(ThemeMode::Light, window, cx),
        ThemeChoice::Dark => Theme::change(ThemeMode::Dark, window, cx),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_all_theme_and_language_choices() {
        for theme in ThemeChoice::ALL {
            for language in Language::ALL {
                let prefs = UiPrefs { theme, language };
                let data = serde_json::to_vec_pretty(&prefs.encode()).unwrap();
                assert_eq!(UiPrefs::decode(&data), prefs);
            }
        }
    }

    #[test]
    fn supports_legacy_theme_only_preferences() {
        assert_eq!(
            UiPrefs::decode(br#"{"theme":"dark"}"#),
            UiPrefs {
                theme: ThemeChoice::Dark,
                language: Language::ZhCn,
            }
        );
    }

    #[test]
    fn defaults_invalid_fields_independently() {
        for data in [
            br#"{"theme":"future","language":"en","unused":true}"#.as_slice(),
            br#"{"theme":false,"language":"en"}"#,
        ] {
            assert_eq!(
                UiPrefs::decode(data),
                UiPrefs {
                    theme: ThemeChoice::System,
                    language: Language::En,
                }
            );
        }
        for data in [
            br#"{"theme":"light","language":"future"}"#.as_slice(),
            br#"{"theme":"light","language":[]}"#,
        ] {
            assert_eq!(
                UiPrefs::decode(data),
                UiPrefs {
                    theme: ThemeChoice::Light,
                    language: Language::ZhCn,
                }
            );
        }
        assert_eq!(UiPrefs::decode(b"invalid JSON"), UiPrefs::default());
        assert_eq!(UiPrefs::decode(b"{}"), UiPrefs::default());
    }
}
