#![windows_subsystem = "windows"]

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use windows::core::PCWSTR;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_YESNO,
    SW_SHOWNORMAL,
};

use tidecache::config::TideConfig;
use tidecache::engine::{run_mount_engine, MountRuntimeArgs};
use tidecache::ipc::find_active_discovery;
use tidecache::sync_root::{is_sync_root_unregistered_msg, register_sync_root, to_wide};
use tidecache::tray::{launch_dashboard_ui, run_tray_loop, TrayExitReason, TrayLang};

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

fn show_info_box(msg: &str) {
    let title = to_wide("TideCache");
    let body = to_wide(msg);
    unsafe {
        MessageBoxW(
            HWND::default(),
            PCWSTR(body.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

fn ask_yes_no(msg: &str) -> bool {
    let title = to_wide("TideCache");
    let body = to_wide(msg);
    unsafe {
        MessageBoxW(
            HWND::default(),
            PCWSTR(body.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_YESNO | MB_ICONQUESTION,
        ) == IDYES
    }
}

fn launch_setup_ui(config_path: &Path) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(dir) = exe.parent() else {
        return false;
    };
    let ui_exe = dir.join("tidecache-ui.exe");
    if !ui_exe.exists() {
        return false;
    }
    std::process::Command::new(&ui_exe)
        .arg("--setup")
        .arg("--config")
        .arg(config_path)
        .spawn()
        .is_ok()
}

fn open_config_folder(config_path: &Path) {
    if let Some(parent) = config_path.parent() {
        let op = to_wide("open");
        let target = to_wide(parent.as_os_str());
        unsafe {
            let _ = ShellExecuteW(
                HWND::default(),
                PCWSTR(op.as_ptr()),
                PCWSTR(target.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        }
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

fn start_engine_once(
    cfg: TideConfig,
    config_path: &Path,
) -> (
    std::sync::Arc<AtomicBool>,
    mpsc::Receiver<tidecache::engine::ReadyHandle>,
    thread::JoinHandle<anyhow::Result<String>>,
) {
    let shutdown_flag = Arc::new(AtomicBool::new(false));
    let shutdown_bg = Arc::clone(&shutdown_flag);
    let (ready_tx, ready_rx) = mpsc::channel();
    let engine_config_path = config_path.to_path_buf();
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
                can_restart: true,
                on_ready: Some(Box::new(move |handle| {
                    let _ = ready_tx.send(handle);
                })),
            })
        })
        .expect("Failed to spawn engine thread");
    (shutdown_flag, ready_rx, engine_handle)
}

fn main() {
    let config_path = parse_config_arg();

    'service: loop {
        let lang = TrayLang::load();

        if !config_path.exists() {
            if let Some(parent) = config_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&config_path, TideConfig::default_template());
            if launch_setup_ui(&config_path) {
                return;
            }
            show_info_box(&match lang {
                TrayLang::Zh => format!(
                    "已生成默认配置文件：\n{}\n\n请先配置 [mount].cold_store（冷盘源目录）和 [mount].sync_root（缓存挂载目录），然后重新启动 TideCache。",
                    config_path.display()
                ),
                TrayLang::En => format!(
                    "Default config file created:\n{}\n\nPlease configure [mount].cold_store and [mount].sync_root, then restart TideCache.",
                    config_path.display()
                ),
            });
            open_config_folder(&config_path);
            return;
        }

        let cfg = match TideConfig::load_from_file(&config_path) {
            Ok(c) => c,
            Err(e) => {
                show_error_box(&match lang {
                    TrayLang::Zh => {
                        format!("无法加载配置文件：\n{}\n\n{:#}", config_path.display(), e)
                    }
                    TrayLang::En => {
                        format!("Failed to load config file:\n{}\n\n{:#}", config_path.display(), e)
                    }
                });
                open_config_folder(&config_path);
                return;
            }
        };

        let cold_ok = cfg
            .mount
            .cold_store
            .as_ref()
            .map(|p| p.exists() && p.is_dir())
            .unwrap_or(false);
        let sync_root_opt = cfg.mount.sync_root.clone();
        let sync_set = sync_root_opt
            .as_ref()
            .map(|p| !p.as_os_str().is_empty())
            .unwrap_or(false);

        if !cold_ok || !sync_set {
            if launch_setup_ui(&config_path) {
                return;
            }
            let unset = lang.tr("(not set)", "(未设置)");
            let cold_disp = cfg
                .mount
                .cold_store
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| unset.to_string());
            let sync_disp = sync_root_opt
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| unset.to_string());
            show_info_box(&match lang {
                TrayLang::Zh => format!(
                    "请先完成路径配置：\n\n冷盘源目录 (cold_store): {}\n缓存挂载目录 (sync_root): {}\n\n配置文件位置：\n{}",
                    cold_disp,
                    sync_disp,
                    config_path.display()
                ),
                TrayLang::En => format!(
                    "Please configure paths first:\n\nCold Store (cold_store): {}\nSync Root (sync_root): {}\n\nConfig file:\n{}",
                    cold_disp,
                    sync_disp,
                    config_path.display()
                ),
            });
            open_config_folder(&config_path);
            return;
        }

        let sync_root = sync_root_opt.clone().unwrap();
        // Fast cross-session single-instance check: if an active instance already owns this sync_root,
        // bring its dashboard UI to the front instead of colliding at CfConnectSyncRoot (0x8007017A).
        if let Ok(disc) = find_active_discovery(Some(&sync_root)) {
            let disc_path = tidecache::ipc::discovery_path_for(&disc.sync_root);
            if launch_dashboard_ui(&disc_path) {
                return;
            }
        }
        if !sync_root.exists() {
            let should_create = ask_yes_no(&match lang {
                TrayLang::Zh => format!(
                    "缓存挂载目录尚未创建：\n{}\n\n是否现在自动创建并注册为 Cloud Files Sync Root？\n\n选择“否”将打开配置界面修改路径。",
                    sync_root.display()
                ),
                TrayLang::En => format!(
                    "Sync root directory does not exist:\n{}\n\nCreate and register it as a Cloud Files Sync Root now?\n\nChoose 'No' to open setup and edit paths.",
                    sync_root.display()
                ),
            });
            if should_create {
                if let Err(e) = register_sync_root(&sync_root) {
                    show_error_box(&match lang {
                        TrayLang::Zh => format!("创建/注册 Sync Root 失败：\n{:#}", e),
                        TrayLang::En => format!("Failed to create/register Sync Root:\n{:#}", e),
                    });
                    return;
                }
            } else {
                let _ = launch_setup_ui(&config_path);
                return;
            }
        }

        let mut retried_register = false;
        loop {
            let (shutdown_flag, ready_rx, engine_handle) =
                start_engine_once(cfg.clone(), &config_path);

            match ready_rx.recv() {
                Ok(ready) => {
                    match run_tray_loop(
                        ready,
                        Some(config_path.clone()),
                        shutdown_flag,
                        engine_handle,
                    ) {
                        Ok(TrayExitReason::Restart) => {
                            // Brief pause to let OS release CFAPI connection & handles cleanly before re-mounting
                            std::thread::sleep(std::time::Duration::from_millis(250));
                            continue 'service;
                        }
                        Ok(TrayExitReason::Quit) => return,
                        Err(e) => {
                            show_error_box(&format!("Tray loop failed:\n{:#}", e));
                            return;
                        }
                    }
                }
                Err(_) => {
                    if let Ok(Err(e)) = engine_handle.join() {
                        let msg = format!("{:#}", e);
                        if msg.contains("Another TideCache instance") {
                            if let Ok(disc) = find_active_discovery(sync_root_opt.as_deref()) {
                                let disc_path = tidecache::ipc::discovery_path_for(&disc.sync_root);
                                if launch_dashboard_ui(&disc_path) {
                                    return;
                                }
                            }
                        }
                        if !retried_register && is_sync_root_unregistered_msg(&msg) {
                            let should_reg = ask_yes_no(&match lang {
                                TrayLang::Zh => format!(
                                    "目录尚未注册为 Cloud Files Sync Root：\n{}\n\n是否现在自动注册并重试启动？",
                                    sync_root.display()
                                ),
                                TrayLang::En => format!(
                                    "Directory is not registered as a Cloud Files Sync Root:\n{}\n\nRegister it now and retry?",
                                    sync_root.display()
                                ),
                            });
                            if should_reg {
                                retried_register = true;
                                if let Err(re) = register_sync_root(&sync_root) {
                                    show_error_box(&match lang {
                                        TrayLang::Zh => format!("注册 Sync Root 失败：\n{:#}", re),
                                        TrayLang::En => {
                                            format!("Failed to register Sync Root:\n{:#}", re)
                                        }
                                    });
                                    return;
                                }
                                continue;
                            }
                        }
                        show_error_box(&match lang {
                            TrayLang::Zh => format!("TideCache 启动失败：\n{}", msg),
                            TrayLang::En => format!("TideCache failed to start:\n{}", msg),
                        });
                    }
                    return;
                }
            }
        }
    }
}
