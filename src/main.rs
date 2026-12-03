//! `tailpipe.exe`: the window, plus the entry points Windows and the installer call
//! (`service-run --config <toml>` for the service, `admin …` for elevated setup steps).

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() {
    use std::path::PathBuf;
    use tailpipe::{config, gui, install, service};

    let args: Vec<String> = std::env::args_os().map(|a| a.to_string_lossy().into_owned()).collect();
    let flag = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(PathBuf::from);
    match args.get(1).map(String::as_str) {
        Some("service-run") => {
            let path = config::resolve_path(flag("--config").as_deref());
            if service::run_dispatcher(path).is_err() {
                std::process::exit(1);
            }
        }
        Some("admin") => std::process::exit(install::admin_main(&args[2..])),
        _ => {
            if let Err(e) = gui::run(flag("--config")) {
                install::show_message("Tailpipe", &format!("창을 열 수 없습니다.\n\n{e:#}"));
                std::process::exit(1);
            }
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("The Tailpipe GUI is Windows-only for now; use tailpipe-cli.");
    std::process::exit(1);
}
