use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::Config;

pub const P2PD_HUB_SOCKET: &str = "/run/cast-p2pd/hub.sock";

pub fn p2pd_hub_socket_path() -> PathBuf {
    std::env::var_os("CAST_P2PD_SOCK")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(P2PD_HUB_SOCKET))
}

pub fn hub_socket_path() -> PathBuf {
    if let Some(p) = std::env::var_os("CAST_HUB_SOCK").filter(|v| !v.is_empty()) {
        return PathBuf::from(p);
    }
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })));
    base.join("cast-hub.sock")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiverStatus {
    pub enabled: bool,
    pub state: String,
    pub owner: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub owner: String,
    pub receivers: BTreeMap<String, ReceiverStatus>,
    pub config: Config,
    pub p2p_connected: bool,
}

pub fn request(socket: &std::path::Path, line: &str) -> Result<String, String> {
    let mut conn =
        UnixStream::connect(socket).map_err(|err| format!("连接 {}: {err}", socket.display()))?;
    conn.set_read_timeout(Some(Duration::from_secs(3)))
        .map_err(|err| err.to_string())?;
    conn.set_write_timeout(Some(Duration::from_secs(3)))
        .map_err(|err| err.to_string())?;
    conn.write_all(format!("{line}\n").as_bytes())
        .map_err(|err| err.to_string())?;
    conn.shutdown(std::net::Shutdown::Write).ok();

    let mut data = Vec::new();
    conn.read_to_end(&mut data).map_err(|err| err.to_string())?;
    Ok(String::from_utf8_lossy(&data).trim().to_string())
}

pub fn status_json(socket: &std::path::Path) -> Result<Status, String> {
    let text = request(socket, "status json")?;
    if text.starts_with("ERR") {
        return Err(text);
    }
    serde_json::from_str(&text).map_err(|err| format!("解析状态: {err}"))
}

pub fn logs(socket: &std::path::Path, n: usize) -> Result<Vec<String>, String> {
    let text = request(socket, &format!("logs {n}"))?;
    if text.starts_with("ERR") {
        return Err(text);
    }
    if text.is_empty() {
        return Ok(Vec::new());
    }
    Ok(text.lines().map(ToOwned::to_owned).collect())
}

pub fn command(socket: &std::path::Path, line: &str) -> Result<(), String> {
    let text = request(socket, line)?;
    if text == "OK" {
        return Ok(());
    }
    if text.is_empty() {
        return Err("服务没有返回结果".into());
    }
    Err(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn socket_path(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "cast-ipc-test-{}-{}-{n}.sock",
            std::process::id(),
            tag
        ))
    }

    fn serve_once(path: PathBuf, response: &'static str, seen: Arc<Mutex<Vec<String>>>) {
        let listener = UnixListener::bind(&path).unwrap();
        thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut data = Vec::new();
            let mut buf = [0u8; 1024];
            while !data.contains(&b'\n') {
                let n = conn.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&buf[..n]);
            }
            seen.lock().unwrap().push(
                String::from_utf8_lossy(&data)
                    .trim_end_matches('\n')
                    .to_string(),
            );
            conn.write_all(response.as_bytes()).unwrap();
            conn.write_all(b"\n").unwrap();
            let _ = std::fs::remove_file(&path);
        });
    }

    #[test]
    fn socket_paths_honor_environment_and_uid_fallback() {
        unsafe {
            std::env::set_var("CAST_P2PD_SOCK", "/tmp/p2p.sock");
            std::env::set_var("CAST_HUB_SOCK", "/tmp/hub.sock");
        }
        assert_eq!(p2pd_hub_socket_path(), PathBuf::from("/tmp/p2p.sock"));
        assert_eq!(hub_socket_path(), PathBuf::from("/tmp/hub.sock"));
        unsafe {
            std::env::remove_var("CAST_P2PD_SOCK");
            std::env::remove_var("CAST_HUB_SOCK");
            std::env::remove_var("XDG_RUNTIME_DIR");
        }
        assert_eq!(p2pd_hub_socket_path(), PathBuf::from(P2PD_HUB_SOCKET));
        assert_eq!(
            hub_socket_path(),
            PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })).join("cast-hub.sock")
        );
    }

    #[test]
    fn request_command_and_logs_decode_protocol() {
        let path = socket_path("command");
        let seen = Arc::new(Mutex::new(Vec::new()));
        serve_once(path.clone(), "OK", seen.clone());
        command(&path, "enable airplay").unwrap();
        assert_eq!(seen.lock().unwrap().as_slice(), ["enable airplay"]);

        let path = socket_path("logs");
        let seen = Arc::new(Mutex::new(Vec::new()));
        serve_once(path.clone(), "[hub] a\n[hub] b", seen);
        let lines = logs(&path, 300).unwrap();
        assert_eq!(lines, ["[hub] a", "[hub] b"]);
    }

    #[test]
    fn command_reports_server_errors_and_empty_replies() {
        let path = socket_path("err");
        let seen = Arc::new(Mutex::new(Vec::new()));
        serve_once(path.clone(), "ERR nope", seen);
        assert_eq!(command(&path, "x").unwrap_err(), "ERR nope");

        let path = socket_path("empty");
        let seen = Arc::new(Mutex::new(Vec::new()));
        serve_once(path.clone(), "", seen);
        assert_eq!(command(&path, "x").unwrap_err(), "服务没有返回结果");
    }

    #[test]
    fn status_json_parses_config_and_receivers() {
        let path = socket_path("status");
        let seen = Arc::new(Mutex::new(Vec::new()));
        serve_once(
            path.clone(),
            r#"{"owner":"airplay","receivers":{"airplay":{"enabled":true,"state":"casting","owner":true}},"config":{"name":"客厅","dlna_port":49494,"receivers":{"airplay":true,"dlna":true,"miracast":true}},"p2p_connected":false}"#,
            seen.clone(),
        );
        let st = status_json(&path).unwrap();
        assert_eq!(st.owner, "airplay");
        assert_eq!(st.config.name, "客厅");
        assert!(st.receivers["airplay"].owner);
        assert!(!st.p2p_connected);
        assert_eq!(seen.lock().unwrap().as_slice(), ["status json"]);
    }

    #[test]
    fn status_json_rejects_err_and_invalid_json() {
        let path = socket_path("status-err");
        let seen = Arc::new(Mutex::new(Vec::new()));
        serve_once(path.clone(), "ERR busy", seen);
        assert_eq!(status_json(&path).unwrap_err(), "ERR busy");

        let path = socket_path("status-bad");
        let seen = Arc::new(Mutex::new(Vec::new()));
        serve_once(path.clone(), "{", seen);
        assert!(status_json(&path).unwrap_err().contains("解析状态"));
    }

    #[test]
    fn request_without_server_fails() {
        let path = socket_path("missing");
        assert!(request(&path, "status").is_err());
    }
}
