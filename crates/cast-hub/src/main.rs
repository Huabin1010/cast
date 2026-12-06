mod hub;
mod lelink;
mod miracast;
mod player;
mod process;
mod rtsp;

use std::sync::Arc;
use std::sync::mpsc;

use cast_core::config::Config;
use cast_core::ipc;
use cast_core::logbus::LogBus;

fn usage() -> ! {
    eprintln!(
        "用法:\n  cast-hub [run]\n  cast-hub status [json]\n  cast-hub logs [行数]\n  cast-hub set name <设备名>\n  cast-hub set dlna-port <端口>\n  cast-hub set window-default fullscreen|window\n  cast-hub set window airplay|dlna|miracast|lelink follow|fullscreen|window\n  cast-hub set overlay on|off\n  cast-hub set lelink-quality 720p|1080p|1440p\n  cast-hub set autostart on|off\n  cast-hub set silent-start on|off\n  cast-hub enable|disable airplay|dlna|miracast|lelink\n  cast-hub test-peer IP PORT\n  cast-hub wfd-play PORT [fullscreen|window] [overlay|no-overlay]\n  cast-hub version"
    );
    std::process::exit(2);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first().map(String::as_str) else {
        run();
        return;
    };
    match command {
        "run" => run(),
        "logs" => {
            let count = match args.get(1) {
                Some(value) => match value.parse::<usize>() {
                    Ok(count) if count > 0 => count,
                    _ => {
                        eprintln!("logs: 行数无效");
                        std::process::exit(2);
                    }
                },
                None => 100,
            };
            let socket = ipc::hub_socket_path();
            match ipc::logs(&socket, count) {
                Ok(lines) => {
                    for line in lines {
                        println!("{line}");
                    }
                }
                Err(err) => fail(&err),
            }
        }
        "set" | "enable" | "disable" => {
            if args.len() < 2 {
                usage();
            }
            let socket = ipc::hub_socket_path();
            match ipc::request(&socket, &args.join(" ")) {
                Ok(text) if text == "OK" => {}
                Ok(text) => fail(&text),
                Err(err) => fail(&err),
            }
        }
        "status" => {
            let socket = ipc::hub_socket_path();
            if args.get(1).map(String::as_str) == Some("json") {
                match ipc::status_json(&socket) {
                    Ok(st) => println!("{}", serde_json::to_string(&st).unwrap_or_default()),
                    Err(err) => fail(&err),
                }
            } else {
                match ipc::request(&socket, "status") {
                    Ok(text) if !text.starts_with("ERR") => println!("{text}"),
                    Ok(text) => fail(&text),
                    Err(err) => fail(&err),
                }
            }
        }
        "test-peer" => {
            if args.len() != 3 {
                usage();
            }
            let socket = ipc::hub_socket_path();
            match ipc::request(&socket, &format!("test-peer {} {}", args[1], args[2])) {
                Ok(text) => {
                    println!("{text}");
                    if text == "ERR" || text.starts_with("ERR") || text == "BUSY" {
                        std::process::exit(1);
                    }
                }
                Err(err) => fail(&err),
            }
        }
        "wfd-play" => {
            let Some(port) = args.get(1).and_then(|v| v.parse::<u16>().ok()) else {
                eprintln!("wfd-play: 端口无效");
                std::process::exit(2);
            };
            let fullscreen = match args.get(2).map(String::as_str) {
                Some("window") => false,
                Some("fullscreen") | None => true,
                Some(other) => {
                    eprintln!("wfd-play: 未知窗口模式 {other}");
                    std::process::exit(2);
                }
            };
            let debug_overlay = match args.get(3).map(String::as_str) {
                Some("no-overlay") => false,
                Some("overlay") | None => true,
                Some(other) => {
                    eprintln!("wfd-play: 未知画面信息模式 {other}");
                    std::process::exit(2);
                }
            };
            std::process::exit(player::run(port, fullscreen, debug_overlay));
        }
        "version" | "-v" | "--version" => println!("cast-hub {}", hub::VERSION),
        _ => usage(),
    }
}

fn run() {
    let cfg = match Config::load() {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("cast-hub: 读取配置: {err}");
            std::process::exit(1);
        }
    };
    let log = Arc::new(LogBus::stdout(2000));
    let (tx, rx) = mpsc::channel();
    let hub = match hub::Hub::new(log, cfg, tx) {
        Ok(hub) => hub,
        Err(err) => {
            eprintln!("cast-hub: {err}");
            std::process::exit(1);
        }
    };
    if let Err(err) = hub.run(rx) {
        eprintln!("cast-hub: {err}");
        std::process::exit(1);
    }
}

fn fail(err: &str) -> ! {
    eprintln!("{err}");
    std::process::exit(1);
}
