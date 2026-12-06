//! 通过 GitHub Releases 检查并安装更新。
//!
//! 发布包以 Debian 安装包（`.deb`）形式上传到 GitHub Release。更新流程：
//! 1. 请求 GitHub API 获取最新 Release；
//! 2. 下载与当前架构匹配的 `.deb`，并按 Release 中的 `.sha256` 校验；
//! 3. 用户目录安装（`~/.local/bin` 等）直接解包替换，系统安装则用 `pkexec`
//!    调起 `apt-get`。
//!
//! 这里全部使用阻塞调用（`curl` / `dpkg-deb` / `sha256sum`），由界面放到
//! 后台执行器里运行，避免卡住渲染线程。

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

pub const REPO_URL: &str = "https://github.com/Huabin1010/cast";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const RELEASE_API: &str = "https://api.github.com/repos/Huabin1010/cast/releases/latest";
const USER_AGENT: &str = concat!("cast-gui/", env!("CARGO_PKG_VERSION"));

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseInfo {
    /// 去掉前缀 `v` 的版本号，例如 `2026.12.7`。
    pub version: String,
    pub deb_url: String,
    pub deb_name: String,
    pub deb_size: Option<u64>,
    pub sha_url: Option<String>,
}

/// 查询最新的正式 Release。
pub fn latest_release() -> Result<ReleaseInfo, String> {
    let body = curl_text(RELEASE_API)?;
    parse_release(&body)
}

pub fn parse_release(body: &str) -> Result<ReleaseInfo, String> {
    let value: Value =
        serde_json::from_str(body).map_err(|err| format!("无法解析 GitHub 返回的数据: {err}"))?;
    if let Some(message) = value.get("message").and_then(Value::as_str) {
        return Err(format!("GitHub API 返回错误: {message}"));
    }
    let tag = value
        .get("tag_name")
        .and_then(Value::as_str)
        .ok_or_else(|| "GitHub Release 缺少版本号".to_string())?
        .to_string();
    let version = normalize_version(&tag).to_string();

    let arch = deb_arch();
    let assets = value
        .get("assets")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let deb = assets
        .iter()
        .find_map(|asset| {
            let name = asset.get("name").and_then(Value::as_str)?;
            name.ends_with(&format!("_{arch}.deb")).then_some(asset)
        })
        .ok_or_else(|| format!("该 Release 没有适用于 {arch} 的 .deb 安装包"))?;
    let deb_name = deb
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "安装包缺少文件名".to_string())?
        .to_string();
    let deb_url = deb
        .get("browser_download_url")
        .and_then(Value::as_str)
        .ok_or_else(|| "该 Release 缺少安装包下载地址".to_string())?
        .to_string();
    let deb_size = deb.get("size").and_then(Value::as_u64);
    let sha_name = format!("{deb_name}.sha256");
    let sha_url = assets
        .iter()
        .find(|asset| asset.get("name").and_then(Value::as_str) == Some(sha_name.as_str()))
        .and_then(|asset| asset.get("browser_download_url"))
        .and_then(Value::as_str)
        .map(str::to_string);

    Ok(ReleaseInfo {
        version,
        deb_url,
        deb_name,
        deb_size,
        sha_url,
    })
}

/// 下载并校验安装包，返回本地路径。
pub fn download(release: &ReleaseInfo) -> Result<PathBuf, String> {
    let dir = cache_dir();
    fs::create_dir_all(&dir).map_err(|err| format!("无法创建下载目录: {err}"))?;
    let dest = dir.join(&release.deb_name);
    let _ = fs::remove_file(&dest);
    curl_download(&release.deb_url, &dest)?;

    if let Some(expected) = release.deb_size {
        let actual = fs::metadata(&dest)
            .map_err(|err| format!("无法读取安装包: {err}"))?
            .len();
        if actual != expected {
            let _ = fs::remove_file(&dest);
            return Err(format!(
                "安装包大小不匹配（期望 {expected} 字节，实际 {actual} 字节）"
            ));
        }
    }
    if let Some(sha_url) = &release.sha_url {
        verify_sha256(&dest, sha_url)?;
    }
    Ok(dest)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallReport {
    pub location: String,
}

/// 安装已下载的 `.deb`。能写当前程序目录时直接替换二进制，否则走系统安装。
pub fn install(deb: &Path) -> Result<InstallReport, String> {
    let exe = std::env::current_exe().map_err(|err| format!("无法定位当前程序: {err}"))?;
    let exe_dir = exe
        .parent()
        .ok_or_else(|| "无法定位当前程序所在目录".to_string())?
        .to_path_buf();
    if dir_writable(&exe_dir) {
        install_into_user_dir(deb, &exe_dir)
    } else {
        install_system(deb)
    }
}

/// 安装后重启后台接收服务，让新二进制立即生效。
pub fn restart_hub() {
    let _ = Command::new("systemctl")
        .args(["--user", "restart", "cast-hub.service"])
        .status();
}

pub fn is_newer(candidate: &str, current: &str) -> bool {
    parse_version(candidate) > parse_version(current)
}

/// 把任意字符串包成 shell 单引号参数。
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn normalize_version(tag: &str) -> &str {
    tag.trim().trim_start_matches(['v', 'V'])
}

fn parse_version(version: &str) -> Vec<u64> {
    normalize_version(version)
        .split('.')
        .map(|part| {
            part.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse()
                .unwrap_or(0)
        })
        .collect()
}

fn deb_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("cast")
        .join("updates")
}

fn curl_text(url: &str) -> Result<String, String> {
    let output = curl()
        .args(["-fsSL", "--max-time", "30", "--retry", "2", "-H"])
        .arg("Accept: application/vnd.github+json")
        .arg("-H")
        .arg(format!("User-Agent: {USER_AGENT}"))
        .arg(url)
        .output()
        .map_err(|err| format!("无法运行 curl（请确认已安装 curl）: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("网络请求失败，退出码 {}", output.status.code().unwrap_or(-1))
        } else {
            format!("网络请求失败: {detail}")
        });
    }
    String::from_utf8(output.stdout).map_err(|err| format!("GitHub 返回了非 UTF-8 数据: {err}"))
}

fn curl_download(url: &str, dest: &Path) -> Result<(), String> {
    let output = curl()
        .args(["-fsSL", "--max-time", "600", "--retry", "3", "--retry-delay", "2"])
        .arg("-H")
        .arg(format!("User-Agent: {USER_AGENT}"))
        .arg("-o")
        .arg(dest)
        .arg(url)
        .output()
        .map_err(|err| format!("无法运行 curl（请确认已安装 curl）: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("下载失败，退出码 {}", output.status.code().unwrap_or(-1))
        } else {
            format!("下载失败: {detail}")
        });
    }
    Ok(())
}

fn curl() -> Command {
    Command::new("curl")
}

fn verify_sha256(deb: &Path, sha_url: &str) -> Result<(), String> {
    let text = curl_text(sha_url)?;
    let expected = text
        .split_whitespace()
        .next()
        .ok_or_else(|| "SHA-256 校验文件为空".to_string())?
        .to_ascii_lowercase();
    let output = Command::new("sha256sum")
        .arg(deb)
        .output()
        .map_err(|err| format!("无法运行 sha256sum: {err}"))?;
    if !output.status.success() {
        return Err("无法计算安装包的 SHA-256".to_string());
    }
    let actual = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if actual != expected {
        let _ = fs::remove_file(deb);
        return Err("安装包校验失败（SHA-256 不匹配），已删除下载文件".to_string());
    }
    Ok(())
}

fn dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".cast-update-probe-{}", std::process::id()));
    match fs::write(&probe, b"") {
        Ok(()) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn install_into_user_dir(deb: &Path, exe_dir: &Path) -> Result<InstallReport, String> {
    let tmp = std::env::temp_dir().join(format!("cast-update-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).map_err(|err| format!("无法创建解包目录: {err}"))?;

    let result = (|| -> Result<InstallReport, String> {
        let status = Command::new("dpkg-deb")
            .arg("-x")
            .arg(deb)
            .arg(&tmp)
            .status()
            .map_err(|err| format!("无法运行 dpkg-deb（请确认已安装 dpkg）: {err}"))?;
        if !status.success() {
            return Err("无法解包更新文件（dpkg-deb 失败）".to_string());
        }

        let mut count = 0;
        for name in ["cast-gui", "cast-hub", "cast-netmode"] {
            let source = tmp.join("usr/bin").join(name);
            replace_file(&source, &exe_dir.join(name))?;
            count += 1;
        }

        let sbin_dir = exe_dir
            .parent()
            .map(|parent| parent.join("sbin"))
            .unwrap_or_else(|| PathBuf::from("/usr/local/sbin"));
        let p2pd = tmp.join("usr/sbin/cast-p2pd");
        if p2pd.is_file() && fs::create_dir_all(&sbin_dir).is_ok() {
            replace_file(&p2pd, &sbin_dir.join("cast-p2pd"))?;
            count += 1;
        }

        sync_user_assets(&tmp);

        Ok(InstallReport {
            location: format!("{} 个程序 → {}", count, exe_dir.display()),
        })
    })();

    let _ = fs::remove_dir_all(&tmp);
    result
}

fn sync_user_assets(extracted: &Path) {
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
        });
    let Some(data_home) = data_home else {
        return;
    };
    let entries = [
        (
            "applications/cast-gui.desktop",
            "usr/share/applications/cast-gui.desktop",
        ),
        (
            "icons/hicolor/scalable/apps/cast.svg",
            "usr/share/icons/hicolor/scalable/apps/cast.svg",
        ),
        ("pixmaps/cast.svg", "usr/share/pixmaps/cast.svg"),
    ];
    for (local, packaged) in entries {
        let target = data_home.join(local);
        let source = extracted.join(packaged);
        if target.is_file() && source.is_file() {
            let _ = fs::copy(source, &target);
        }
    }
}

fn replace_file(source: &Path, target: &Path) -> Result<(), String> {
    if !source.is_file() {
        return Err(format!(
            "安装包中缺少 {}",
            source
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| source.display().to_string())
        ));
    }
    let staging = staging_path(target);
    // 正在运行的进程仍持有旧文件；先写临时文件再原子替换，避免破坏运行中的程序。
    let contents =
        fs::read(source).map_err(|err| format!("无法读取 {}: {err}", source.display()))?;
    fs::write(&staging, contents)
        .map_err(|err| format!("无法写入 {}: {err}", staging.display()))?;
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o755))
        .map_err(|err| format!("无法设置权限: {err}"))?;
    fs::rename(&staging, target).map_err(|err| {
        let _ = fs::remove_file(&staging);
        format!("无法替换 {}: {err}", target.display())
    })
}

fn staging_path(target: &Path) -> PathBuf {
    let mut name: OsString = target
        .file_name()
        .map(|name| name.to_owned())
        .unwrap_or_else(|| OsString::from("cast"));
    name.push(format!(".update-{}", std::process::id()));
    target.with_file_name(name)
}

fn install_system(deb: &Path) -> Result<InstallReport, String> {
    let dir = deb.parent().unwrap_or_else(|| Path::new("."));
    let name = deb
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| "安装包文件名无效".to_string())?;
    let output = Command::new("pkexec")
        .args(["env", "DEBIAN_FRONTEND=noninteractive"])
        .args(["apt-get", "install", "-y", "--allow-downgrades"])
        .arg(format!("./{name}"))
        .current_dir(dir)
        .output()
        .map_err(|err| format!("无法运行 pkexec: {err}"))?;
    if output.status.success() {
        return Ok(InstallReport {
            location: "系统安装（apt-get）".to_string(),
        });
    }
    if output.status.code() == Some(126) || output.status.code() == Some(127) {
        return Err("已取消管理员授权".to_string());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    Err(format!(
        "系统安装失败（退出码 {}）{}",
        output.status.code().unwrap_or(-1),
        if detail.is_empty() {
            String::new()
        } else {
            format!(": {detail}")
        }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
    {
      "tag_name": "v2026.12.7",
      "html_url": "https://github.com/Huabin1010/cast/releases/tag/v2026.12.7",
      "body": "release notes",
      "assets": [
        {"name": "cast_2026.12.7_amd64.deb", "size": 123, "browser_download_url": "https://example.test/cast.deb"},
        {"name": "cast_2026.12.7_amd64.deb.sha256", "browser_download_url": "https://example.test/cast.deb.sha256"},
        {"name": "cast_2026.12.7_arm64.deb", "size": 456, "browser_download_url": "https://example.test/cast-arm64.deb"}
      ]
    }
    "#;

    #[test]
    fn compares_dotted_versions() {
        assert!(is_newer("2026.12.7", "2026.12.6"));
        assert!(is_newer("v2026.12.10", "2026.12.9"));
        assert!(is_newer("2026.13", "2026.12.99"));
        assert!(!is_newer("2026.12.6", "2026.12.6"));
        assert!(!is_newer("v2026.12.5", "2026.12.6"));
        assert_eq!(parse_version("v2026.12.7"), vec![2026, 12, 7]);
        assert_eq!(parse_version(" 2026.12 "), vec![2026, 12]);
    }

    #[test]
    fn parses_release_and_picks_local_architecture() {
        let release = parse_release(SAMPLE).unwrap();
        assert_eq!(release.version, "2026.12.7");
        assert!(release.deb_url.ends_with("cast.deb") || release.deb_url.ends_with("cast-arm64.deb"));
        if std::env::consts::ARCH == "x86_64" {
            assert_eq!(release.deb_name, "cast_2026.12.7_amd64.deb");
            assert_eq!(release.deb_size, Some(123));
            assert_eq!(
                release.sha_url.as_deref(),
                Some("https://example.test/cast.deb.sha256")
            );
        }
    }

    #[test]
    fn reports_missing_assets_and_api_errors() {
        assert!(
            parse_release(r#"{"tag_name":"v1.0.0","assets":[]}"#)
                .unwrap_err()
                .contains("没有适用于")
        );
        assert!(
            parse_release(r#"{"message":"API rate limit exceeded"}"#)
                .unwrap_err()
                .contains("API rate limit")
        );
        assert!(parse_release("not json").is_err());
    }

    #[test]
    fn quotes_shell_arguments() {
        assert_eq!(shell_quote("/home/me/cast gui"), "'/home/me/cast gui'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }
}
