use cast_core::config;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Language {
    #[default]
    ZhCn,
    En,
}

impl Language {
    pub const ALL: [Self; 2] = [Self::ZhCn, Self::En];

    pub fn label(self) -> &'static str {
        self.pick("简体中文", "English")
    }

    pub fn as_str(self) -> &'static str {
        self.pick("zh-CN", "en")
    }

    pub fn pick<T>(self, zh: T, en: T) -> T {
        match self {
            Self::ZhCn => zh,
            Self::En => en,
        }
    }

    pub fn name(self) -> &'static str {
        self.pick("投屏中心", "Cast Center")
    }

    pub fn receiver_name(self, tag: &str) -> &str {
        match tag {
            config::LELINK => self.pick("模拟电视", "LeLink"),
            _ => config::tag_title(tag),
        }
    }

    pub fn receiver_hint(self, tag: &str) -> &'static str {
        match tag {
            config::AIRPLAY => self.pick(
                "iPhone / iPad / Mac 镜像与投音频",
                "Screen mirroring and audio streaming from iPhone, iPad, and Mac",
            ),
            config::DLNA => self.pick(
                "安卓、Windows 与影音 App 推送",
                "Media streaming from Android, Windows, and media apps",
            ),
            config::MIRACAST => self.pick(
                "Wi-Fi 直连投屏，需要 cast-p2pd",
                "Casting over Wi-Fi Direct (requires cast-p2pd)",
            ),
            config::LELINK => self.pick(
                "小米系统投屏 · 同一局域网，无需 Wi-Fi 直连",
                "Xiaomi's built-in casting on the same local network; no Wi-Fi Direct needed",
            ),
            _ => "",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_ids_and_labels() {
        assert_eq!(Language::default(), Language::ZhCn);
        assert_eq!(Language::ALL.map(Language::as_str), ["zh-CN", "en"]);
        assert_eq!(Language::ALL.map(Language::label), ["简体中文", "English"]);
    }

    #[test]
    fn localizes_known_receivers_without_changing_unknown_tags() {
        assert_eq!(Language::ZhCn.receiver_name(config::LELINK), "模拟电视");
        assert_eq!(Language::En.receiver_name(config::LELINK), "LeLink");
        for tag in [
            config::AIRPLAY,
            config::DLNA,
            config::MIRACAST,
            config::LELINK,
        ] {
            let hints = Language::ALL.map(|language| language.receiver_hint(tag));
            assert!(hints.iter().all(|hint| !hint.is_empty()));
            assert_ne!(hints[0], hints[1]);
        }
        let unknown = String::from("future-receiver");
        for language in Language::ALL {
            assert_eq!(language.receiver_name(&unknown), unknown);
            assert_eq!(language.receiver_hint(&unknown), "");
        }
    }
}
