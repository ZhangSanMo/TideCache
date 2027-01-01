use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tidecache::bench::run_bench;
use tidecache::config::{apply_overrides, MountCliOverrides, TideConfig};
use tidecache::engine::{run_mount_engine, MountRuntimeArgs};
use tidecache::ipc::{
    find_active_discovery, find_active_discovery_matching, send_ipc_post_json, send_ipc_request,
    StatusSnapshot,
};
use tidecache::placeholder::{get_compressed_file_size, is_placeholder_in_sync};
use tidecache::scenario_test::{run_scenario_test, run_test_gui_window};
use tidecache::sync_root::{install_ctrl_handler, unregister_sync_root};

#[derive(Parser)]
#[command(
    name = "tidecache-cli",
    version,
    about = "TideCache Windows Cloud Files SSD Tiering Engine"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    Unregister {
        #[arg(long)]
        sync_root: PathBuf,
    },
    Mount {
        /// Optional path to config.toml (CLI flags always override config values)
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        entry_path: Option<PathBuf>,
        #[arg(long)]
        entry_default_mode: Option<String>,
        #[arg(long)]
        cold_store: Option<PathBuf>,
        #[arg(long)]
        sync_root: Option<PathBuf>,
        #[arg(long)]
        workers: Option<usize>,
        #[arg(long, default_value_t = false)]
        enable_writeback: bool,
        #[arg(long)]
        debounce_ms: Option<u64>,
        #[arg(long, default_value_t = false)]
        verbose: bool,
        /// Log level: off | error | warn | info | debug (overrides config; --verbose forces debug)
        #[arg(long)]
        log_level: Option<String>,
        /// Optional log directory for rotating tidecache.log (5 MiB x 3)
        #[arg(long)]
        log_dir: Option<PathBuf>,
        /// Optional explicit rotating log file path (overrides --log-dir)
        #[arg(long)]
        log_file: Option<PathBuf>,
        #[arg(long)]
        stop_file: Option<PathBuf>,
        #[arg(long)]
        reconcile_trigger: Option<PathBuf>,
        #[arg(long)]
        reconcile_interval_secs: Option<u64>,
        #[arg(long)]
        max_cache_mb: Option<u64>,
        #[arg(long)]
        high_watermark: Option<u8>,
        #[arg(long)]
        low_watermark: Option<u8>,
        #[arg(long)]
        emergency_watermark: Option<u8>,
        #[arg(long)]
        min_residency_secs: Option<u64>,
        #[arg(long)]
        freq_cooldown_ms: Option<u64>,
        #[arg(long)]
        tbw_state_file: Option<PathBuf>,
        #[arg(long)]
        heat_state_file: Option<PathBuf>,
        #[arg(long)]
        evict_trigger: Option<PathBuf>,
        #[arg(long)]
        evict_interval_secs: Option<u64>,
    },
    /// Write a default config.toml template
    InitConfig {
        #[arg(long)]
        path: Option<PathBuf>,
        #[arg(long, default_value_t = false)]
        force: bool,
    },
    /// Query or switch active entry_path mode (auto | cold | hot | status)
    Mode {
        /// Target mode: auto | cold | hot | status (default: status)
        #[arg(default_value = "status")]
        mode: String,
        /// Bypass dirty-drain gate when switching Hot -> Cold with locked files
        #[arg(long, default_value_t = false)]
        force: bool,
        #[arg(long)]
        sync_root: Option<PathBuf>,
        #[arg(long)]
        entry: Option<PathBuf>,
    },
    /// Query status of a running TideCache instance over local HTTP IPC
    Status {
        #[arg(long)]
        sync_root: Option<PathBuf>,
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Request graceful shutdown of a running TideCache instance
    Stop {
        #[arg(long)]
        sync_root: Option<PathBuf>,
    },
    /// Trigger a non-blocking action on a running TideCache instance (reconcile | evict | restart)
    Trigger {
        action: String,
        #[arg(long)]
        sync_root: Option<PathBuf>,
    },
    /// Manage standard-user interactive-session logon autostart (install | uninstall)
    Autostart {
        action: String,
        #[arg(long)]
        config: Option<PathBuf>,
    },
    Stat {
        #[arg(long)]
        path: PathBuf,
    },
    ScenarioTest {
        #[arg(long, default_value = r"F:\.sandbox_scenario")]
        hdd_sandbox: PathBuf,
        #[arg(long, default_value = r"E:\TideCache\.sandbox_scenario_sync")]
        ssd_sync_root: PathBuf,
        #[arg(long)]
        vhdx_sync_root: Option<PathBuf>,
        #[arg(long)]
        gate: Option<u8>,
    },
    #[command(hide = true)]
    TestGuiWindow {
        #[arg(long, default_value_t = 1000)]
        duration_ms: u64,
    },
    Bench {
        #[arg(long, default_value = r"F:\.tidecache_bench_sandbox")]
        cold_sandbox: PathBuf,
        #[arg(long, default_value = r"E:\TideCache\.sandbox_bench_sync")]
        sync_root: PathBuf,
        #[arg(long, default_value_t = 256)]
        size_mb: u64,
        #[arg(long, default_value_t = false)]
        keep_fixture: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Unregister { sync_root } => {
            unregister_sync_root(&sync_root)?;
            println!("Unregistered Sync Root: {}", sync_root.display());
        }
        Commands::Mount {
            config,
            entry_path,
            entry_default_mode,
            cold_store,
            sync_root,
            workers,
            enable_writeback,
            debounce_ms,
            verbose,
            log_level,
            log_dir,
            log_file,
            stop_file,
            reconcile_trigger,
            reconcile_interval_secs,
            max_cache_mb,
            high_watermark,
            low_watermark,
            emergency_watermark,
            min_residency_secs,
            freq_cooldown_ms,
            tbw_state_file,
            heat_state_file,
            evict_trigger,
            evict_interval_secs,
        } => {
            let has_config = config.is_some();
            let base_cfg = match config {
                Some(ref cfg_path) => TideConfig::load_from_file(cfg_path)?,
                None => TideConfig::default(),
            };
            let enable_file_logging = has_config || log_file.is_some() || log_dir.is_some();
            let ov = MountCliOverrides {
                entry_path,
                entry_default_mode,
                cold_store,
                sync_root,
                workers,
                enable_writeback: if enable_writeback { Some(true) } else { None },
                debounce_ms,
                verbose,
                log_level,
                log_dir,
                log_file,
                reconcile_interval_secs,
                max_cache_mb,
                high_watermark,
                low_watermark,
                emergency_watermark,
                min_residency_secs,
                freq_cooldown_ms,
                tbw_state_file,
                heat_state_file,
                evict_interval_secs,
                ..Default::default()
            };
            let cfg = apply_overrides(base_cfg, &ov);

            let ctrl_shutdown = install_ctrl_handler();
            let ext_shutdown = Arc::new(AtomicBool::new(false));
            let ext_bridge = Arc::clone(&ext_shutdown);
            std::thread::spawn(move || loop {
                if ctrl_shutdown.load(Ordering::SeqCst) {
                    ext_bridge.store(true, Ordering::SeqCst);
                    break;
                }
                if ext_bridge.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            });

            let summary = run_mount_engine(MountRuntimeArgs {
                cfg,
                config_path: config.clone(),
                enable_file_logging,
                verbose,
                stop_file,
                reconcile_trigger,
                evict_trigger,
                external_shutdown: Arc::clone(&ext_shutdown),
                can_restart: false,
                on_ready: Some(Box::new(|ready| {
                    println!("Mounted Sync Root: {}", ready.sync_root.display());
                })),
            })?;
            ext_shutdown.store(true, Ordering::SeqCst);
            println!("{}", summary);
        }
        Commands::InitConfig { path, force } => {
            let target = path.unwrap_or_else(TideConfig::default_config_path);
            if target.exists() && !force {
                bail!(
                    "Config file already exists at {} (use --force to overwrite)",
                    target.display()
                );
            }
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&target, TideConfig::default_template())?;
            println!("Wrote default config: {}", target.display());
        }
        Commands::Mode {
            mode,
            force,
            sync_root,
            entry,
        } => {
            let disc = find_active_discovery_matching(sync_root.as_deref(), entry.as_deref())?;
            let action = mode.trim().to_ascii_lowercase();
            if action == "status" {
                let (code, body) = send_ipc_request(&disc, "GET", "/api/status")?;
                if code != 200 {
                    bail!("IPC status failed (HTTP {}): {}", code, body);
                }
                let s: StatusSnapshot = serde_json::from_str(&body)?;
                if s.entry_path.is_empty() {
                    println!("entry_path is not configured on this instance");
                } else {
                    println!(
                        "entry_mode={} entry_policy={} entry_path={} active_pids={} cooldown_secs={:?} dirty_blocked={}",
                        s.entry_mode,
                        s.entry_policy,
                        s.entry_path,
                        s.entry_active_pids,
                        s.entry_cooldown_secs,
                        s.entry_dirty_blocked
                    );
                }
            } else if matches!(
                action.as_str(),
                "auto" | "cold" | "hot" | "manual_cold" | "manual-cold" | "manual_hot" | "manual-hot"
            ) {
                let payload = format!(r#"{{"mode":"{}","force":{}}}"#, action, force);
                let (code, body) = send_ipc_post_json(&disc, "/api/actions/set-mode", &payload)?;
                if code == 200 {
                    println!("Switched mode -> {} ({})", action, body);
                } else {
                    bail!("set-mode failed (HTTP {}): {}", code, body);
                }
            } else {
                bail!(
                    "Invalid mode '{}' (expected auto | cold | hot | status)",
                    mode
                );
            }
        }
        Commands::Status { sync_root, json } => {
            let disc = find_active_discovery(sync_root.as_deref())?;
            let (code, body) = send_ipc_request(&disc, "GET", "/api/status")?;
            if code != 200 {
                bail!("IPC status failed (HTTP {}): {}", code, body);
            }
            if json {
                println!("{}", body);
            } else {
                let s: StatusSnapshot = serde_json::from_str(&body)?;
                let entry_line = if s.entry_path.is_empty() {
                    String::new()
                } else {
                    format!(
                        "\n  entry: {} (mode={}, policy={}, active_pids={}, cooldown={:?}s, dirty_blocked={})",
                        s.entry_path,
                        s.entry_mode,
                        s.entry_policy,
                        s.entry_active_pids,
                        s.entry_cooldown_secs,
                        s.entry_dirty_blocked
                    )
                };
                println!(
                    "TideCache PID={} uptime={}s health={}{}\n  sync_root: {}\n  cold_store: {}\n  cache: {:.2} / {:.2} MiB (est, wm={}%/{}%/{}%)\n  ssd_writes: today={:.2} MiB session={:.2} MiB\n  fetch: req={} req_bytes={} B xfer={} B whole={} ({:.2} MiB) ram_hits={} cancel_saved={} err={}\n  writeback: wb={} ren={} del={} pending={}\n  heat: ghost_hits={} churn={}",
                    s.pid,
                    s.uptime_secs,
                    s.cold_store_health,
                    entry_line,
                    s.sync_root,
                    s.cold_store,
                    s.estimated_cache_bytes as f64 / (1024.0 * 1024.0),
                    s.max_cache_bytes as f64 / (1024.0 * 1024.0),
                    s.low_watermark_pct,
                    s.high_watermark_pct,
                    s.emergency_watermark_pct,
                    s.tbw_today_bytes as f64 / (1024.0 * 1024.0),
                    s.tbw_session_bytes as f64 / (1024.0 * 1024.0),
                    s.fetch_requests,
                    s.fetch_req_bytes,
                    s.fetch_xfer_bytes,
                    s.fetch_whole_files,
                    s.fetch_whole_bytes as f64 / (1024.0 * 1024.0),
                    s.ram_cache_hits,
                    s.fetch_cancel_saved,
                    s.fetch_errors,
                    s.wb_completed,
                    s.ren_propagated,
                    s.del_propagated,
                    s.dirty_pending,
                    s.ghost_hits,
                    s.rehydration_churn,
                );
                if !s.whole_only_rules.is_empty() || !s.auto_passthrough_dirs.is_empty() {
                    println!(
                        "  fault_healing: whole_only_rules={} auto_passthrough_dirs={}",
                        s.whole_only_rules.len(),
                        s.auto_passthrough_dirs.len()
                    );
                    for r in &s.whole_only_rules {
                        println!("    [WholeOnly] {} ({}) [{}]", r.game_root, r.ext, r.reason);
                    }
                    for d in &s.auto_passthrough_dirs {
                        println!("    [AutoPassthrough] {} ({} B) [{}]", d.dir, d.trigger_file_size, d.reason);
                    }
                }
            }
        }
        Commands::Stop { sync_root } => {
            let disc = find_active_discovery(sync_root.as_deref())?;
            let (code, body) = send_ipc_request(&disc, "POST", "/api/actions/shutdown")?;
            if code != 202 {
                bail!("IPC stop failed (HTTP {}): {}", code, body);
            }
            println!(
                "Shutdown requested for PID {} ({})",
                disc.pid,
                disc.sync_root.display()
            );
        }
        Commands::Trigger { action, sync_root } => {
            let endpoint = match action.to_ascii_lowercase().as_str() {
                "reconcile" => "/api/actions/reconcile",
                "evict" => "/api/actions/evict",
                "restart" => "/api/actions/restart",
                other => bail!(
                    "Unknown trigger action '{}' (expected: reconcile | evict | restart)",
                    other
                ),
            };
            let disc = find_active_discovery(sync_root.as_deref())?;
            let (code, body) = send_ipc_request(&disc, "POST", endpoint)?;
            println!("HTTP {}: {}", code, body);
        }
        Commands::Autostart { action, config } => {
            let task_name = "TideCache";
            match action.to_ascii_lowercase().as_str() {
                "install" => {
                    let exe_dir = std::env::current_exe()?
                        .parent()
                        .ok_or_else(|| anyhow::anyhow!("cannot resolve exe directory"))?
                        .to_path_buf();
                    let tray_exe = exe_dir.join("tidecache-tray.exe");
                    if !tray_exe.exists() {
                        bail!(
                            "tidecache-tray.exe not found next to tidecache-cli.exe ({})",
                            tray_exe.display()
                        );
                    }
                    let cfg_path = config.unwrap_or_else(TideConfig::default_config_path);
                    let tr = format!(
                        "\"{}\" --config \"{}\"",
                        tray_exe.display(),
                        cfg_path.display()
                    );
                    // Interactive user session logon task (/IT /RL LIMITED), never Session 0.
                    let status = std::process::Command::new("schtasks")
                        .args([
                            "/Create",
                            "/TN",
                            task_name,
                            "/SC",
                            "ONLOGON",
                            "/IT",
                            "/RL",
                            "LIMITED",
                            "/F",
                            "/TR",
                            &tr,
                        ])
                        .status()?;
                    if !status.success() {
                        bail!("schtasks /Create failed with status {}", status);
                    }
                    println!(
                        "Installed interactive logon autostart task '{}': {}",
                        task_name, tr
                    );
                }
                "uninstall" => {
                    let status = std::process::Command::new("schtasks")
                        .args(["/Delete", "/TN", task_name, "/F"])
                        .status()?;
                    if !status.success() {
                        bail!("schtasks /Delete failed with status {}", status);
                    }
                    println!("Removed autostart task '{}'", task_name);
                }
                other => bail!(
                    "Unknown autostart action '{}' (expected: install | uninstall)",
                    other
                ),
            }
        }
        Commands::Stat { path } => {
            let logical = std::fs::metadata(&path)?.len();
            let phys = get_compressed_file_size(&path)?;
            let in_sync = is_placeholder_in_sync(&path).unwrap_or(false);
            println!(
                "{}: logical={} B, physical={} B, in_sync={}",
                path.display(),
                logical,
                phys,
                in_sync
            );
        }
        Commands::ScenarioTest {
            hdd_sandbox,
            ssd_sync_root,
            vhdx_sync_root,
            gate,
        } => {
            run_scenario_test(&hdd_sandbox, &ssd_sync_root, vhdx_sync_root.as_deref(), gate)?;
        }
        Commands::TestGuiWindow { duration_ms } => {
            run_test_gui_window(duration_ms)?;
        }
        Commands::Bench {
            cold_sandbox,
            sync_root,
            size_mb,
            keep_fixture,
        } => {
            run_bench(&cold_sandbox, &sync_root, size_mb, keep_fixture)?;
        }
    }
    Ok(())
}
