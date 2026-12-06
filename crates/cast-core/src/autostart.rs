//! 用户级开机启动项（XDG autostart）。
//!
//! 「开机自动启动」通过写入 `~/.config/autostart/cast-gui.desktop` 实现，
//! 桌面登录时会自动拉起投屏中心；关闭时删除该文件。

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const DESKTOP_FILE: &str = "cast-gui.desktop";

/// autostart 目录，默认 `$XDG_CONFIG_HOME/autostart`（通常是 `~/.config/autostart`）。
pub fn dir() -> PathBuf {
    if let Ok(dir) = std::env::var("CAST_AUTOSTART_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    base_config_dir().join("autostart")
}

/// 开机启动项文件路径。
pub fn path() -> PathBuf {
    dir().join(DESKTOP_FILE)
}

fn base_config_dir() -> PathBuf {
    std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|home| home.join(".config"))
        })
        .unwrap_or_else(|| PathBuf::from(".config"))
}

/// 写入（`enabled = true`）或删除（`enabled = false`）开机启动项。
pub fn sync(enabled: bool) -> io::Result<()> {
    sync_to(&path(), enabled)
}

pub fn sync_to(path: &Path, enabled: bool) -> io::Result<()> {
    if !enabled {
        return match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        };
    }

    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let exec = exec_command();
    let contents = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=投屏中心\n\
         Name[en]=Cast Center\n\
         Comment=登录桌面后自动启动投屏中心\n\
         Comment[en]=Start Cast Center after login\n\
         Exec={exec}\n\
         Icon=cast\n\
         Terminal=false\n\
         Categories=AudioVideo;Network;\n\
         StartupNotify=false\n\
         X-GNOME-Autostart-enabled=true\n"
    );
    let tmp = path.with_extension(format!("desktop.{}.tmp", std::process::id()));
    let result = (|| -> io::Result<()> {
        std::fs::write(&tmp, contents)?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// 找到 cast-gui 可执行文件：优先环境变量，其次同级目录，最后交给 PATH 解析。
fn exec_command() -> String {
    if let Ok(bin) = std::env::var("CAST_GUI_BIN")
        && !bin.is_empty()
    {
        return quote_exec(&bin);
    }
    let local = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("cast-gui")))
        .filter(|candidate| candidate.is_file());
    match local {
        Some(candidate) => quote_exec(&candidate.display().to_string()),
        None => "cast-gui".to_string(),
    }
}

fn quote_exec(value: &str) -> String {
    if !value.chars().any(char::is_whitespace) {
        return value.to_string();
    }
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for ch in value.chars() {
        match ch {
            '"' | '\\' | '`' | '$' => {
                quoted.push('\\');
                quoted.push(ch);
            }
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_path(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "cast-autostart-test-{}-{}-{n}.desktop",
            std::process::id(),
            tag
        ))
    }

    #[test]
    fn sync_creates_and_removes_desktop_entry() {
        let path = temp_path("toggle");
        sync_to(&path, true).unwrap();
        assert!(path.is_file());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[Desktop Entry]"));
        assert!(text.contains("Exec="));
        assert!(text.contains("X-GNOME-Autostart-enabled=true"));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);

        sync_to(&path, false).unwrap();
        assert!(!path.exists());
        // 重复删除不报错。
        sync_to(&path, false).unwrap();
    }

    #[test]
    fn quote_exec_handles_spaces() {
        assert_eq!(
            quote_exec("/usr/local/bin/cast-gui"),
            "/usr/local/bin/cast-gui"
        );
        assert_eq!(
            quote_exec("/opt/my apps/cast-gui"),
            "\"/opt/my apps/cast-gui\""
        );
    }
}
