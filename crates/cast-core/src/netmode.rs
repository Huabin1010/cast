use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub const MODE_WIFI: &str = "wifi";
pub const MODE_MIRACAST: &str = "miracast";
pub const MODE_MIRACAST_STOPPED: &str = "miracast-stopped";
pub const MODE_CONFLICT: &str = "conflict";
pub const MODE_UNKNOWN: &str = "unknown";

pub const NM_CONFIG_PATH: &str = "/etc/NetworkManager/conf.d/99-zz-cast-p2p.conf";
const P2PD_UNIT: &str = "cast-p2pd.service";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub mode: String,
    pub interface: String,
    pub p2pd_active: bool,
    pub nm_unmanaged: bool,
    pub nm_state: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

pub fn classify(iface: &str, unmanaged: bool, active: bool) -> (String, String) {
    match (iface.is_empty(), unmanaged, active) {
        (true, _, _) => (MODE_UNKNOWN.into(), "未找到无线网卡".into()),
        (false, true, true) => (MODE_MIRACAST.into(), String::new()),
        (false, false, false) => (MODE_WIFI.into(), String::new()),
        (false, true, false) => (
            MODE_MIRACAST_STOPPED.into(),
            "无线网卡仍被标记为 Miracast 独占，但 cast-p2pd 没有运行".into(),
        ),
        (false, false, true) => (
            MODE_CONFLICT.into(),
            "cast-p2pd 正在运行，但无线网卡仍受 NetworkManager 管理".into(),
        ),
    }
}

pub fn current() -> Status {
    let iface = interface().unwrap_or_default();
    let unmanaged = config_has_interface(&iface);
    let active = unit_active(P2PD_UNIT);
    let nm_state = nm_device_state(&iface);
    let (mode, detail) = classify(&iface, unmanaged, active);
    Status {
        mode,
        interface: iface,
        p2pd_active: active,
        nm_unmanaged: unmanaged,
        nm_state,
        detail,
    }
}

pub fn interface() -> Result<String, String> {
    if let Ok(value) = std::env::var("CAST_WIFI_IF") {
        let value = value.trim();
        if !value.is_empty() {
            if !Path::new("/sys/class/net").join(value).exists() {
                return Err(format!("CAST_WIFI_IF={value} 不存在"));
            }
            return Ok(value.to_string());
        }
    }
    interface_from_dir(Path::new("/sys/class/net"))
}

pub fn interface_from_dir(root: &Path) -> Result<String, String> {
    let entries = fs::read_dir(root).map_err(|err| format!("读取网卡列表: {err}"))?;
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("p2p-") {
            continue;
        }
        let base = root.join(&name);
        if base.join("phy80211").exists() || base.join("wireless").exists() {
            names.push(name);
        }
    }
    names.sort();
    names
        .into_iter()
        .next()
        .ok_or_else(|| "未找到无线网卡".to_string())
}

pub fn config_has_interface(iface: &str) -> bool {
    config_has_interface_at(Path::new(NM_CONFIG_PATH), iface)
}

pub fn config_has_interface_at(path: &Path, iface: &str) -> bool {
    if iface.is_empty() {
        return false;
    }
    let Ok(data) = fs::read_to_string(path) else {
        return false;
    };
    config_content_has_interface(&data, iface)
}

pub fn config_content_has_interface(data: &str, iface: &str) -> bool {
    if iface.is_empty() {
        return false;
    }
    let needle = format!("interface-name:{iface}");
    data.lines().any(|line| {
        let line = line.trim();
        !line.is_empty() && !line.starts_with('#') && line.contains(&needle)
    })
}

pub fn nm_device_state_from_output(output: &str, iface: &str) -> String {
    for line in output.lines() {
        let mut parts = line.trim().splitn(3, ':');
        if let (Some(device), Some(_), Some(state)) = (parts.next(), parts.next(), parts.next())
            && device == iface
        {
            return state.to_string();
        }
    }
    "unknown".into()
}

fn nm_device_state(iface: &str) -> String {
    if iface.is_empty() {
        return String::new();
    }
    match run_timeout(
        Duration::from_secs(5),
        "nmcli",
        &["-t", "-f", "DEVICE,TYPE,STATE", "device"],
    ) {
        Ok(out) => nm_device_state_from_output(&out.0, iface),
        Err(_) => "unknown".into(),
    }
}

fn unit_active(unit: &str) -> bool {
    run_timeout(
        Duration::from_secs(3),
        "systemctl",
        &["is-active", "--quiet", unit],
    )
    .is_ok()
}

pub fn switch(mode: &str) -> Result<(), String> {
    if unsafe { libc::geteuid() } != 0 {
        return Err("需要 root 权限，请用 sudo cast-netmode 或 pkexec cast-netmode 运行".into());
    }
    match mode {
        MODE_WIFI => switch_to_wifi(),
        MODE_MIRACAST => switch_to_miracast(),
        other => Err(format!("未知模式 \"{other}\"，可用: wifi, miracast")),
    }
}

fn switch_to_wifi() -> Result<(), String> {
    let _ = run_timeout(
        Duration::from_secs(30),
        "systemctl",
        &["disable", "--now", P2PD_UNIT],
    );
    if unit_active(P2PD_UNIT) {
        return Err("无法停止 cast-p2pd，请检查 systemctl status cast-p2pd.service".into());
    }
    cleanup_p2p_interfaces();
    match fs::remove_file(NM_CONFIG_PATH) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("删除 {NM_CONFIG_PATH}: {err}")),
    }
    let _ = run_timeout(
        Duration::from_secs(10),
        "nmcli",
        &["general", "reload", "conf"],
    );
    run_timeout(
        Duration::from_secs(30),
        "systemctl",
        &["restart", "NetworkManager.service"],
    )
    .map_err(|err| format!("重启 NetworkManager: {err}"))?;
    let _ = run_timeout(Duration::from_secs(5), "rfkill", &["unblock", "wifi"]);
    let _ = run_timeout(Duration::from_secs(5), "nmcli", &["radio", "wifi", "on"]);
    if let Ok(iface) = interface() {
        let _ = run_timeout(
            Duration::from_secs(5),
            "nmcli",
            &["device", "set", &iface, "managed", "yes"],
        );
        let _ = run_timeout(Duration::from_secs(5), "ip", &["link", "set", &iface, "up"]);
    }
    Ok(())
}

fn switch_to_miracast() -> Result<(), String> {
    let iface = interface()?;
    write_nm_config(Path::new(NM_CONFIG_PATH), &iface)?;
    let _ = run_timeout(
        Duration::from_secs(10),
        "nmcli",
        &["general", "reload", "conf"],
    );
    run_timeout(
        Duration::from_secs(30),
        "systemctl",
        &["restart", "NetworkManager.service"],
    )
    .map_err(|err| format!("重启 NetworkManager: {err}"))?;
    run_timeout(Duration::from_secs(15), "systemctl", &["enable", P2PD_UNIT])
        .map_err(|err| format!("启用 {P2PD_UNIT}: {err}"))?;
    run_timeout(
        Duration::from_secs(30),
        "systemctl",
        &["restart", P2PD_UNIT],
    )
    .map_err(|err| format!("启动 {P2PD_UNIT}: {err}"))?;
    Ok(())
}

pub fn write_nm_config(path: &Path, iface: &str) -> Result<(), String> {
    let content = format!(
        "[keyfile]\n# cast-netmode 生成：cast-p2pd 在 Miracast 模式下独占无线网卡。\n# NetworkManager 管理这块网卡时，会把不是它发起的 P2P 组拆掉。\nunmanaged-devices+=interface-name:{iface};interface-name:p2p-dev-*;interface-name:p2p-wl*\n"
    );
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir).map_err(|err| format!("创建 {}: {err}", dir.display()))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let tmp = dir.join(format!(
        ".99-zz-cast-p2p-{}-{stamp}.conf",
        std::process::id()
    ));
    let result = (|| -> Result<(), String> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|err| format!("写入 NetworkManager 配置: {err}"))?;
        file.set_permissions(fs::Permissions::from_mode(0o644))
            .map_err(|err| err.to_string())?;
        file.write_all(content.as_bytes())
            .map_err(|err| err.to_string())?;
        fs::rename(&tmp, path).map_err(|err| format!("安装 NetworkManager 配置: {err}"))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn cleanup_p2p_interfaces() {
    let Ok(entries) = fs::read_dir("/sys/class/net") else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("p2p-") {
            let _ = run_timeout(Duration::from_secs(3), "iw", &["dev", name.as_str(), "del"]);
        }
    }
}

fn run_timeout(timeout: Duration, program: &str, args: &[&str]) -> Result<(String, i32), String> {
    let mut child = Command::new(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("{program}: {err}"))?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let output = child
                    .wait_with_output()
                    .map_err(|err| format!("{program}: {err}"))?;
                let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
                let err_text = String::from_utf8_lossy(&output.stderr).trim().to_string();
                let text = if text.is_empty() {
                    err_text
                } else if err_text.is_empty() {
                    text
                } else {
                    format!("{text}\n{err_text}")
                };
                if status.success() {
                    return Ok((text, 0));
                }
                let code = status.code().unwrap_or(1);
                return Err(if text.is_empty() {
                    format!("{program} 退出码 {code}")
                } else {
                    format!("{program}: 退出码 {code}: {text}")
                });
            }
            Ok(None) if start.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{program} 超时"));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(err) => return Err(format!("{program}: {err}")),
        }
    }
}

impl Status {
    pub fn display_text(&self) -> String {
        let mut out = String::new();
        out.push_str(match self.mode.as_str() {
            MODE_MIRACAST => "模式: Miracast 投屏（无线网卡由 cast-p2pd 独占）\n",
            MODE_WIFI => "模式: Wi-Fi 上网（无线网卡已交还 NetworkManager）\n",
            MODE_MIRACAST_STOPPED => "模式: Miracast（cast-p2pd 未运行）\n",
            MODE_CONFLICT => "模式: 状态异常（cast-p2pd 与 NetworkManager 冲突）\n",
            _ => "模式: 未找到无线网卡\n",
        });
        if !self.interface.is_empty() {
            out.push_str(&format!("网卡: {}\n", self.interface));
        }
        out.push_str(&format!(
            "cast-p2pd: {}\n",
            if self.p2pd_active {
                "运行中"
            } else {
                "未运行"
            }
        ));
        out.push_str(&format!(
            "NetworkManager 排除: {}\n",
            if self.nm_unmanaged { "是" } else { "否" }
        ));
        if !self.nm_state.is_empty() {
            out.push_str(&format!("NetworkManager 状态: {}\n", self.nm_state));
        }
        if !self.detail.is_empty() {
            out.push_str(&format!("说明: {}\n", self.detail));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "cast-netmode-test-{}-{tag}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn classify_covers_every_state() {
        assert_eq!(classify("", false, false).0, MODE_UNKNOWN);
        assert_eq!(classify("", true, true).0, MODE_UNKNOWN);
        assert_eq!(classify("wlan0", true, true).0, MODE_MIRACAST);
        assert_eq!(classify("wlan0", false, false).0, MODE_WIFI);
        assert_eq!(classify("wlan0", true, false).0, MODE_MIRACAST_STOPPED);
        assert_eq!(classify("wlan0", false, true).0, MODE_CONFLICT);
        assert!(classify("", false, false).1.contains("未找到"));
    }

    #[test]
    fn detects_interface_in_nm_dropin() {
        let content = "[keyfile]\n# interface-name:old\nunmanaged-devices+=interface-name:wlp12s0;interface-name:p2p-dev-*;interface-name:p2p-wl*\n";
        assert!(config_content_has_interface(content, "wlp12s0"));
        assert!(!config_content_has_interface(content, "old"));
        assert!(!config_content_has_interface(content, ""));
        assert!(!config_content_has_interface("# interface-name:foo", "foo"));
        assert!(config_content_has_interface(
            "interface-name:foo # bar",
            "foo"
        ));
    }

    #[test]
    fn parses_nmcli_terse_device_state() {
        let out = "wlp12s0:wifi:connected\np2p-dev-wlp12s0:wifi-p2p:disconnected\neth0:ethernet:unavailable\n";
        assert_eq!(nm_device_state_from_output(out, "wlp12s0"), "connected");
        assert_eq!(
            nm_device_state_from_output(out, "p2p-dev-wlp12s0"),
            "disconnected"
        );
        assert_eq!(nm_device_state_from_output(out, "missing"), "unknown");
    }

    #[test]
    fn finds_wireless_interface_and_skips_p2p() {
        let root = temp_dir("iface");
        fs::create_dir_all(root.join("eth0")).unwrap();
        fs::create_dir_all(root.join("p2p-wlp12s0")).unwrap();
        fs::create_dir_all(root.join("wlp12s0").join("phy80211")).unwrap();
        fs::create_dir_all(root.join("wlan1").join("wireless")).unwrap();
        assert_eq!(interface_from_dir(&root).unwrap(), "wlan1");
        fs::remove_dir_all(root.join("wlan1")).unwrap();
        assert_eq!(interface_from_dir(&root).unwrap(), "wlp12s0");
        fs::remove_dir_all(root.join("wlp12s0")).unwrap();
        assert!(interface_from_dir(&root).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn writes_nm_dropin_atomically_with_mode_644() {
        let root = temp_dir("dropin");
        let path = root.join("99-zz-cast-p2p.conf");
        write_nm_config(&path, "wlp12s0").unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("unmanaged-devices+=interface-name:wlp12s0"));
        assert!(text.contains("p2p-dev-*"));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert!(config_has_interface_at(&path, "wlp12s0"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn status_text_renders_all_fields() {
        let st = Status {
            mode: MODE_MIRACAST.into(),
            interface: "wlp12s0".into(),
            p2pd_active: true,
            nm_unmanaged: true,
            nm_state: "unmanaged".into(),
            detail: String::new(),
        };
        let text = st.display_text();
        assert!(text.contains("Miracast 投屏"));
        assert!(text.contains("网卡: wlp12s0"));
        assert!(text.contains("cast-p2pd: 运行中"));
        assert!(text.contains("排除: 是"));
        assert!(text.contains("unmanaged"));
    }

    #[test]
    fn status_serializes_detail_only_when_present() {
        let st = Status {
            mode: MODE_WIFI.into(),
            interface: "wlp12s0".into(),
            p2pd_active: false,
            nm_unmanaged: false,
            nm_state: "connected".into(),
            detail: String::new(),
        };
        let json = serde_json::to_string(&st).unwrap();
        assert!(!json.contains("detail"));
        assert!(json.contains("\"mode\":\"wifi\""));
    }
}
