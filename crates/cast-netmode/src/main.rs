use cast_core::netmode::{self, MODE_MIRACAST, MODE_WIFI};

fn usage() {
    eprintln!("用法:");
    eprintln!("  cast-netmode status [--json]");
    eprintln!("  sudo cast-netmode wifi       # 无线网卡交还 NetworkManager");
    eprintln!("  sudo cast-netmode miracast   # 无线网卡交给 cast-p2pd");
}

fn parse_args<I: IntoIterator<Item = String>>(args: I) -> (String, bool, bool) {
    let mut action = "status".to_string();
    let mut json_output = false;
    let mut help = false;
    for arg in args {
        match arg.as_str() {
            "--json" | "-json" => json_output = true,
            "-h" | "--help" => help = true,
            other => action = other.to_string(),
        }
    }
    (action, json_output, help)
}

fn main() {
    let (action, json_output, help) = parse_args(std::env::args().skip(1));
    if help {
        usage();
        return;
    }
    match action.as_str() {
        "status" => {
            let status = netmode::current();
            if json_output {
                match serde_json::to_string_pretty(&status) {
                    Ok(text) => println!("{text}"),
                    Err(e) => {
                        eprintln!("cast-netmode: {e}");
                        std::process::exit(1);
                    }
                }
            } else {
                print!("{}", status.display_text());
            }
        }
        MODE_WIFI | MODE_MIRACAST => {
            if let Err(e) = netmode::switch(&action) {
                eprintln!("cast-netmode: {e}");
                std::process::exit(1);
            }
            if action == MODE_WIFI {
                println!("已切换: Wi-Fi 上网（Miracast 暂停，AirPlay / DLNA 不受影响）");
            } else {
                println!("已切换: Miracast 投屏（无线网卡由 cast-p2pd 独占）");
            }
        }
        _ => {
            usage();
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> (String, bool, bool) {
        parse_args(items.iter().map(|s| s.to_string()))
    }

    #[test]
    fn defaults_to_human_status() {
        assert_eq!(args(&[]), ("status".into(), false, false));
    }

    #[test]
    fn accepts_json_and_help_flags() {
        assert_eq!(args(&["status", "--json"]), ("status".into(), true, false));
        assert_eq!(
            args(&["miracast", "-json"]),
            ("miracast".into(), true, false)
        );
        assert!(args(&["--help"]).2);
    }

    #[test]
    fn last_positional_argument_wins() {
        assert_eq!(
            args(&["wifi", "miracast"]),
            ("miracast".into(), false, false)
        );
    }
}
