#![windows_subsystem = "windows"]

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use windows::core::PCWSTR;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

use tidecache::config::TideConfig;
use tidecache::engine::{run_mount_engine, MountRuntimeArgs};
use tidecache::ipc::find_active_discovery;
use tidecache::sync_root::to_wide;
use tidecache::tray::{launch_dashboard_ui, run_tray_loop};

fn show_error_box(msg: &str) {
    let title = to_wide("TideCache");
    let body = to_wide(msg);
    unsafe {
        MessageBoxW(
            HWND::default(),
            PCWSTR(body.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

fn parse_config_arg() -> PathBuf {
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--config" {
            if let Some(p) = args.get(i + 1) {
                return PathBuf::from(p);
            }
        }
        i += 1;
    }
    TideConfig::default_config_path()
}

fn main() {
    let config_path = parse_config_arg();
    if !config_path.exists() {
        if let Some(parent) = config_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&config_path, TideConfig::default_template());
        show_error_box(&format!(
            "Created default config at:\n{}\n\nPlease set [mount].cold_store and [mount].sync_root, then restart TideCache Tray.",
            config_path.display()
        ));
        return;
    }

    let cfg = match TideConfig::load_from_file(&config_path) {
        Ok(c) => c,
        Err(e) => {
            show_error_box(&format!("Failed to load config:\n{:#}", e));
            return;
        }
    };

    let sync_root_opt = cfg.mount.sync_root.clone();
    let shutdown_flag = Arc::new(AtomicBool::new(false));
    let shutdown_bg = Arc::clone(&shutdown_flag);
    let (ready_tx, ready_rx) = mpsc::channel();

    let engine_config_path = config_path.clone();
    let engine_handle = thread::Builder::new()
        .name("tidecache-engine".into())
        .spawn(move || {
            run_mount_engine(MountRuntimeArgs {
                cfg,
                config_path: Some(engine_config_path),
                enable_file_logging: true,
                verbose: false,
                stop_file: None,
                reconcile_trigger: None,
                evict_trigger: None,
                external_shutdown: shutdown_bg,
                on_ready: Some(Box::new(move |handle| {
                    let _ = ready_tx.send(handle);
                })),
            })
        });

    let engine_handle = match engine_handle {
        Ok(h) => h,
        Err(e) => {
            show_error_box(&format!("Failed to spawn engine thread:\n{:#}", e));
            return;
        }
    };

    match ready_rx.recv() {
        Ok(ready) => {
            if let Err(e) = run_tray_loop(ready, Some(config_path), shutdown_flag, engine_handle) {
                show_error_box(&format!("Tray loop failed:\n{:#}", e));
            }
        }
        Err(_) => {
            // Engine exited before becoming ready (e.g., already running instance).
            if let Ok(Err(e)) = engine_handle.join() {
                let msg = format!("{:#}", e);
                if msg.contains("Another TideCache instance") {
                    if let Ok(disc) = find_active_discovery(sync_root_opt.as_deref()) {
                        let disc_path =
                            tidecache::ipc::discovery_path_for(&disc.sync_root);
                        if launch_dashboard_ui(&disc_path) {
                            return;
                        }
                    }
                }
                show_error_box(&format!("TideCache failed to start:\n{}", msg));
            }
        }
    }
}
