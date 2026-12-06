use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const AIRPLAY: &str = "airplay";
pub const DLNA: &str = "dlna";
pub const MIRACAST: &str = "miracast";
pub const LELINK: &str = "lelink";
pub const TAGS: [&str; 4] = [AIRPLAY, DLNA, MIRACAST, LELINK];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowMode {
    #[default]
    Follow,
    Fullscreen,
    Window,
}

impl WindowMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "follow" => Some(Self::Follow),
            "fullscreen" => Some(Self::Fullscreen),
            "window" => Some(Self::Window),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Follow => "follow",
            Self::Fullscreen => "fullscreen",
            Self::Window => "window",
        }
    }

    pub fn resolve(self, default_fullscreen: bool) -> bool {
        match self {
            Self::Follow => default_fullscreen,
            Self::Fullscreen => true,
            Self::Window => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum LelinkQuality {
    #[serde(rename = "720p")]
    P720,
    #[default]
    #[serde(rename = "1080p")]
    P1080,
    #[serde(rename = "1440p")]
    P1440,
}

impl LelinkQuality {
    pub const ALL: [Self; 3] = [Self::P720, Self::P1080, Self::P1440];

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|quality| quality.as_str() == value)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::P720 => "720p",
            Self::P1080 => "1080p",
            Self::P1440 => "1440p",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    pub name: String,
    pub dlna_port: u16,
    pub receivers: BTreeMap<String, bool>,
    #[serde(default)]
    pub default_fullscreen: bool,
    #[serde(default)]
    pub window_modes: BTreeMap<String, WindowMode>,
    #[serde(default)]
    pub lelink_quality: LelinkQuality,
    #[serde(default = "default_debug_overlay")]
    pub debug_overlay: bool,
    #[serde(default)]
    pub autostart: bool,
    #[serde(default)]
    pub silent_start: bool,
}

fn default_debug_overlay() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct RawConfig {
    #[serde(default)]
    name: String,
    #[serde(default)]
    dlna_port: u16,
    #[serde(default)]
    receivers: BTreeMap<String, bool>,
    #[serde(default)]
    default_fullscreen: bool,
    #[serde(default)]
    window_modes: BTreeMap<String, String>,
    #[serde(default)]
    lelink_quality: String,
    #[serde(default = "default_debug_overlay")]
    debug_overlay: bool,
    #[serde(default)]
    autostart: bool,
    #[serde(default)]
    silent_start: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("设备名不能为空")]
    EmptyName,
    #[error("设备名不能包含换行")]
    NewlineInName,
    #[error("DLNA 端口无效: {0}")]
    InvalidPort(u16),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("解析 {path}: {source}")]
    Parse {
        path: String,
        source: serde_json::Error,
    },
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl Default for Config {
    fn default() -> Self {
        let name = std::env::var("CAST_NAME").unwrap_or_default();
        let name = if name.trim().is_empty() {
            "Ubuntu-投屏".to_string()
        } else {
            name
        };
        let port = std::env::var("CAST_DLNA_PORT")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|p| *p > 0)
            .unwrap_or(49494);
        Self {
            name,
            dlna_port: port,
            receivers: TAGS
                .iter()
                .map(|&tag| (tag.to_string(), tag != LELINK))
                .collect(),
            default_fullscreen: false,
            window_modes: BTreeMap::new(),
            lelink_quality: LelinkQuality::default(),
            debug_overlay: true,
            autostart: false,
            silent_start: false,
        }
    }
}

pub fn path() -> PathBuf {
    if let Ok(p) = std::env::var("CAST_CONFIG")
        && !p.is_empty()
    {
        return PathBuf::from(p);
    }
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|home| home.join(".config"))
        })
        .unwrap_or_else(|| PathBuf::from(".config"));
    base.join("cast").join("config.json")
}

impl Config {
    pub fn load() -> Result<Self, ConfigError> {
        Self::load_from(&path())
    }

    pub fn load_from(path: &Path) -> Result<Self, ConfigError> {
        let mut cfg = Self::default();
        let data = match fs::read(path) {
            Ok(data) => data,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(cfg),
            Err(err) => return Err(err.into()),
        };
        let raw: RawConfig =
            serde_json::from_slice(&data).map_err(|source| ConfigError::Parse {
                path: path.display().to_string(),
                source,
            })?;
        if !raw.name.trim().is_empty() {
            cfg.name = raw.name.trim().to_string();
        }
        if raw.dlna_port > 0 {
            cfg.dlna_port = raw.dlna_port;
        }
        for (tag, on) in raw.receivers {
            if is_tag(&tag) {
                cfg.receivers.insert(tag, on);
            }
        }
        cfg.default_fullscreen = raw.default_fullscreen;
        cfg.lelink_quality = LelinkQuality::parse(&raw.lelink_quality).unwrap_or_default();
        cfg.debug_overlay = raw.debug_overlay;
        cfg.autostart = raw.autostart;
        cfg.silent_start = raw.silent_start;
        for (tag, mode) in raw.window_modes {
            if let Some(mode) = WindowMode::parse(&mode)
                && is_tag(&tag)
            {
                cfg.set_window_mode(&tag, mode);
            }
        }
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.name.trim().is_empty() {
            return Err(ConfigError::EmptyName);
        }
        if self.name.contains(['\r', '\n']) {
            return Err(ConfigError::NewlineInName);
        }
        if self.dlna_port == 0 {
            return Err(ConfigError::InvalidPort(self.dlna_port));
        }
        Ok(())
    }

    pub fn enabled(&self, tag: &str) -> bool {
        self.receivers.get(tag).copied().unwrap_or(false)
    }

    pub fn set_enabled(&mut self, tag: &str, on: bool) {
        self.receivers.insert(tag.to_string(), on);
    }

    pub fn window_mode(&self, tag: &str) -> WindowMode {
        self.window_modes.get(tag).copied().unwrap_or_default()
    }

    pub fn set_window_mode(&mut self, tag: &str, mode: WindowMode) {
        if mode == WindowMode::Follow {
            self.window_modes.remove(tag);
        } else {
            self.window_modes.insert(tag.to_string(), mode);
        }
    }

    pub fn fullscreen_for(&self, tag: &str) -> bool {
        self.window_mode(tag).resolve(self.default_fullscreen)
    }

    pub fn clone_config(&self) -> Self {
        self.clone()
    }

    pub fn save(&self) -> Result<(), ConfigError> {
        self.save_to(&path())
    }

    pub fn save_to(&self, path: &Path) -> Result<(), ConfigError> {
        self.validate()?;
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let existed = dir.exists();
        fs::create_dir_all(dir)?;
        if !existed {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        let data = serde_json::to_vec_pretty(self)?;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        static SAVE_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".config-{}-{stamp}-{seq}.json", std::process::id()));
        let result = (|| -> Result<(), ConfigError> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            file.write_all(&data)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            fs::rename(&tmp, path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }
}

pub fn is_tag(tag: &str) -> bool {
    TAGS.contains(&tag)
}

pub fn tag_title(tag: &str) -> &str {
    match tag {
        AIRPLAY => "AirPlay",
        DLNA => "DLNA",
        MIRACAST => "Miracast",
        LELINK => "模拟电视",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_path(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "cast-config-test-{}-{}-{n}.json",
            std::process::id(),
            tag
        ))
    }

    #[test]
    fn default_and_tag_helpers() {
        let cfg = Config::default();
        assert_eq!(cfg.name, "Ubuntu-投屏");
        assert_eq!(cfg.dlna_port, 49494);
        assert!(!cfg.default_fullscreen);
        assert!(cfg.debug_overlay);
        for tag in TAGS {
            assert_eq!(cfg.enabled(tag), tag != LELINK);
            assert!(is_tag(tag));
            assert_eq!(cfg.window_mode(tag), WindowMode::Follow);
            assert!(!cfg.fullscreen_for(tag));
        }
        assert!(!cfg.enabled("other"));
        assert_eq!(tag_title("airplay"), "AirPlay");
        assert_eq!(tag_title("custom"), "custom");
    }

    #[test]
    fn load_missing_file_returns_default() {
        let path = temp_path("missing");
        let cfg = Config::load_from(&path).unwrap();
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn save_and_load_round_trip_with_private_permissions() {
        let path = temp_path("roundtrip");
        let mut cfg = Config {
            name: "客厅".into(),
            dlna_port: 49500,
            ..Default::default()
        };
        cfg.set_enabled(DLNA, false);
        cfg.set_enabled(LELINK, true);
        cfg.set_window_mode(AIRPLAY, WindowMode::Fullscreen);
        cfg.set_window_mode(DLNA, WindowMode::Window);
        cfg.lelink_quality = LelinkQuality::P1440;
        cfg.debug_overlay = false;
        cfg.autostart = true;
        cfg.silent_start = true;
        cfg.save_to(&path).unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let loaded = Config::load_from(&path).unwrap();
        assert_eq!(loaded, cfg);
        assert!(!loaded.enabled(DLNA));
        assert!(loaded.enabled(AIRPLAY));
        assert!(loaded.enabled(LELINK));
        assert_eq!(loaded.window_mode(AIRPLAY), WindowMode::Fullscreen);
        assert_eq!(loaded.window_mode(DLNA), WindowMode::Window);
        assert!(loaded.fullscreen_for(AIRPLAY));
        assert!(!loaded.fullscreen_for(DLNA));
        assert!(!loaded.debug_overlay);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn window_mode_resolution_and_parsing() {
        let mut cfg = Config::default();
        assert_eq!(WindowMode::parse("follow"), Some(WindowMode::Follow));
        assert_eq!(
            WindowMode::parse("fullscreen"),
            Some(WindowMode::Fullscreen)
        );
        assert_eq!(WindowMode::parse("window"), Some(WindowMode::Window));
        assert_eq!(WindowMode::parse("other"), None);
        assert_eq!(WindowMode::Fullscreen.as_str(), "fullscreen");

        cfg.default_fullscreen = true;
        assert!(cfg.fullscreen_for(MIRACAST));
        cfg.set_window_mode(MIRACAST, WindowMode::Window);
        assert!(!cfg.fullscreen_for(MIRACAST));
        cfg.default_fullscreen = false;
        cfg.set_window_mode(MIRACAST, WindowMode::Fullscreen);
        assert!(cfg.fullscreen_for(MIRACAST));
        cfg.set_window_mode(MIRACAST, WindowMode::Follow);
        assert!(!cfg.fullscreen_for(MIRACAST));
        assert!(!cfg.window_modes.contains_key(MIRACAST));
    }

    #[test]
    fn load_window_modes_tolerates_unknown_values() {
        let path = temp_path("window-modes");
        fs::write(
            &path,
            r#"{"default_fullscreen":true,"window_modes":{"airplay":"window","dlna":"bogus","other":"fullscreen"}}"#,
        )
        .unwrap();
        let cfg = Config::load_from(&path).unwrap();
        assert!(cfg.default_fullscreen);
        assert_eq!(cfg.window_mode(AIRPLAY), WindowMode::Window);
        assert!(!cfg.fullscreen_for(AIRPLAY));
        assert_eq!(cfg.window_mode(DLNA), WindowMode::Follow);
        assert!(cfg.fullscreen_for(DLNA));
        assert!(!cfg.window_modes.contains_key("other"));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn load_merges_defaults_and_ignores_unknown_receivers() {
        let path = temp_path("merge");
        fs::write(
            &path,
            r#"{"name":"  桌面  ","dlna_port":50000,"receivers":{"dlna":false,"bogus":false}}"#,
        )
        .unwrap();
        let cfg = Config::load_from(&path).unwrap();
        assert_eq!(cfg.name, "桌面");
        assert_eq!(cfg.dlna_port, 50000);
        assert!(!cfg.enabled(DLNA));
        assert!(cfg.enabled(AIRPLAY));
        assert!(cfg.enabled(MIRACAST));
        assert!(!cfg.enabled(LELINK));
        assert!(!cfg.receivers.contains_key("bogus"));
        assert!(cfg.debug_overlay);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn load_reads_debug_overlay_and_defaults_it_on() {
        let path = temp_path("debug-overlay");
        fs::write(&path, r#"{"debug_overlay":false}"#).unwrap();
        let off = Config::load_from(&path).unwrap();
        assert!(!off.debug_overlay);
        fs::write(&path, r#"{"name":"旧配置"}"#).unwrap();
        let old = Config::load_from(&path).unwrap();
        assert!(old.debug_overlay);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn load_keeps_defaults_for_invalid_optional_fields() {
        let path = temp_path("invalid-fields");
        fs::write(
            &path,
            r#"{"name":"","dlna_port":0,"receivers":{},"lelink_quality":"unknown"}"#,
        )
        .unwrap();
        let cfg = Config::load_from(&path).unwrap();
        assert_eq!(cfg, Config::default());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn validate_rejects_bad_names_and_port() {
        let mut cfg = Config {
            name: "   ".into(),
            ..Default::default()
        };
        assert!(matches!(cfg.validate(), Err(ConfigError::EmptyName)));
        cfg.name = "a\nb".into();
        assert!(matches!(cfg.validate(), Err(ConfigError::NewlineInName)));
        cfg.name = "ok".into();
        cfg.dlna_port = 0;
        assert!(matches!(cfg.validate(), Err(ConfigError::InvalidPort(0))));
    }

    #[test]
    fn load_invalid_json_reports_path() {
        let path = temp_path("bad-json");
        fs::write(&path, "{").unwrap();
        let err = Config::load_from(&path).unwrap_err().to_string();
        assert!(err.contains(&path.display().to_string()));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn tag_title_and_config_clone_are_independent() {
        let mut cfg = Config::default();
        let mut clone = cfg.clone_config();
        clone.set_enabled(AIRPLAY, false);
        assert!(cfg.enabled(AIRPLAY));
        assert!(!clone.enabled(AIRPLAY));
        cfg.set_enabled(MIRACAST, false);
        assert!(!cfg.enabled(MIRACAST));
    }
}
