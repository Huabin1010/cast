//! Keeps only one GUI process alive: later launches ask the running instance to
//! show its window instead of creating a second one.

use std::io::{Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

const SOCKET_NAME: &str = "cast-gui.sock";

pub enum Launch {
    Primary(Instance),
    Forwarded,
    Standalone,
}

impl Launch {
    pub fn acquire() -> Self {
        let socket = socket_path();
        if let Some(instance) = bind(&socket) {
            return Self::Primary(instance);
        }
        if notify(&socket) {
            return Self::Forwarded;
        }
        let _ = std::fs::remove_file(&socket);
        match bind(&socket) {
            Some(instance) => Self::Primary(instance),
            None => Self::Standalone,
        }
    }
}

pub struct Instance {
    listener: UnixListener,
    socket: PathBuf,
}

impl Instance {
    pub fn listen<F>(self, on_show: F)
    where
        F: Fn() + Send + 'static,
    {
        let Self { listener, socket } = self;
        let spawned = std::thread::Builder::new()
            .name("cast-gui-single-instance".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else {
                        break;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                    let mut request = [0u8; 32];
                    let _ = stream.read(&mut request);
                    on_show();
                }
                let _ = std::fs::remove_file(socket);
            });
        if let Err(err) = spawned {
            eprintln!("cast-gui: 无法监听单实例端口: {err}");
        }
    }
}

fn socket_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let dir = PathBuf::from(dir);
        if dir.is_absolute() {
            return dir.join(SOCKET_NAME);
        }
    }
    let uid = std::fs::metadata("/proc/self")
        .map(|meta| meta.uid())
        .unwrap_or(0);
    PathBuf::from(format!("/tmp/cast-gui-{uid}.sock"))
}

fn bind(socket: &Path) -> Option<Instance> {
    let listener = UnixListener::bind(socket).ok()?;
    let _ = std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600));
    Some(Instance {
        listener,
        socket: socket.to_owned(),
    })
}

fn notify(socket: &Path) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return false;
    };
    let _ = stream.write_all(b"show\n");
    let _ = stream.flush();
    true
}
