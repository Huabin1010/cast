use std::env;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

const LIB: &str = "libxkbcommon-x11.so";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let dirs = [
        "/usr/lib/x86_64-linux-gnu",
        "/usr/lib/aarch64-linux-gnu",
        "/usr/lib64",
        "/usr/lib",
        "/usr/local/lib",
    ];
    if dirs.iter().any(|dir| Path::new(dir).join(LIB).exists()) {
        return;
    }
    for dir in dirs {
        let versioned = Path::new(dir).join(format!("{LIB}.0"));
        if !versioned.exists() {
            continue;
        }
        let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
        let link = out.join(LIB);
        if !link.exists() {
            let _ = fs::create_dir_all(&out);
            let _ = symlink(&versioned, &link);
        }
        if link.exists() {
            println!("cargo:rustc-link-search=native={}", out.display());
        }
        return;
    }
}
