use anyhow::Result;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::callback::CallbackContext;
use crate::config::TideConfig;
use crate::entry::{EntryAutoWatcher, EntryController};
use crate::eviction::{run_eviction_cycle_cancellable, AccessTracker, EvictionConfig};
use crate::ipc::{IpcServer, RulesSummary, RuntimeConfigSummary, StatusProvider, StatusSnapshot};
use crate::logging::{resolve_log_file, unix_now_ms, LogLevel, LoggerConfig};
use crate::metrics::{ColdStoreHealth, EvictionSummary, ReconcileSummary, RuntimeMetrics};
use crate::reconcile::{reconcile_cold_to_sync_cancellable, ColdStoreWatcher};
use crate::rules::{RuleEngine, SharedRules};
use crate::sync_root::{InstanceGuard, SyncConnection};
use crate::tbw::TbwBudget;
use crate::writeback::{DirtyTracker, WritebackService};

const BUILD_REV: &str = match option_env!("TIDECACHE_BUILD_REV") {
    Some(v) => v,
    None => "unknown",
};
const MAX_SESSION_SNAPSHOTS: usize = 30;
const SESSION_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(15 * 60);

fn sanitize_build_rev(rev: &str) -> String {
    rev.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn write_snapshot_atomic(path: &std::path::Path, status: &StatusSnapshot, timeseries: &[crate::metrics::TimeSeriesPoint]) -> Option<PathBuf> {
    let payload = serde_json::json!({
        "generated_at_ms": unix_now_ms(),
        "status": status,
        "timeseries": timeseries,
    });
    let json = serde_json::to_string_pretty(&payload).ok()?;
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, &json).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    } else {
        std::fs::write(path, json).ok()?;
    }
    Some(path.to_path_buf())
}

fn write_checkpoint_snapshot(
    log_dir: &std::path::Path,
    status: &StatusSnapshot,
    timeseries: &[crate::metrics::TimeSeriesPoint],
) -> Option<PathBuf> {
    let sessions_dir = log_dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).ok()?;
    let safe_rev = sanitize_build_rev(&status.build_rev);
    let path = sessions_dir.join(format!("current_{}.json", safe_rev));
    write_snapshot_atomic(&path, status, timeseries)
}

fn write_session_snapshot(
    log_dir: &std::path::Path,
    status: &StatusSnapshot,
    timeseries: &[crate::metrics::TimeSeriesPoint],
) -> Option<PathBuf> {
    let sessions_dir = log_dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).ok()?;
    let safe_rev = sanitize_build_rev(&status.build_rev);
    let ts = crate::logging::local_timestamp_compact();
    let path = sessions_dir.join(format!("{}_{}.json", ts, safe_rev));
    write_snapshot_atomic(&path, status, timeseries)?;
    prune_session_snapshots(&sessions_dir, MAX_SESSION_SNAPSHOTS);
    Some(path)
}

#[derive(Clone, Copy, Default)]
struct HotRoundBaseline {
    entered_at_ms: u64,
    requests: u64,
    req_bytes: u64,
    xfer_bytes: u64,
    confirmed_spec_bytes: u64,
    ram_cache_hits: u64,
    ram_cache_hit_bytes: u64,
    q_wait_us: u64,
    hdd_read_us: u64,
    cf_exec_us: u64,
    wb_completed: u64,
    fetch_errors: u64,
}

fn prune_session_snapshots(dir: &std::path::Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) != Some("json") {
                return None;
            }
            let name = p.file_name()?.to_string_lossy().into_owned();
            Some((name, p))
        })
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let drop_count = files.len() - keep;
    for (_, p) in files.into_iter().take(drop_count) {
        let _ = std::fs::remove_file(p);
    }
}

pub struct ReadyHandle {
    pub sync_root: PathBuf,
    pub cold_store: PathBuf,
    pub log_dir: Option<PathBuf>,
    pub discovery_port: u16,
    pub discovery_token: String,
    pub discovery_path: PathBuf,
    pub metrics: Arc<RuntimeMetrics>,
    pub status_provider: Arc<dyn StatusProvider>,
    pub entry_controller: Option<Arc<EntryController>>,
}

pub struct MountRuntimeArgs {
    pub cfg: TideConfig,
    pub config_path: Option<PathBuf>,
    pub enable_file_logging: bool,
    pub verbose: bool,
    pub stop_file: Option<PathBuf>,
    pub reconcile_trigger: Option<PathBuf>,
    pub evict_trigger: Option<PathBuf>,
    pub external_shutdown: Arc<AtomicBool>,
    pub can_restart: bool,
    pub on_ready: Option<Box<dyn FnOnce(ReadyHandle) + Send>>,
}

struct EngineStatusProvider {
    sync_root: PathBuf,
    cold_store: PathBuf,
    profile: String,
    config_file: Option<String>,
    rules_file: Option<String>,
    evict_cfg: EvictionConfig,
    runtime_cfg: RuntimeConfigSummary,
    fetch_engine: Arc<crate::fetch_engine::FetchEngine>,
    dirty_tracker: Arc<DirtyTracker>,
    access_tracker: Arc<AccessTracker>,
    tbw: Arc<TbwBudget>,
    rules: Arc<SharedRules>,
    metrics: Arc<RuntimeMetrics>,
    entry_controller: Option<Arc<EntryController>>,
}

impl StatusProvider for EngineStatusProvider {
    fn snapshot(&self) -> StatusSnapshot {
        let fstats = self.fetch_engine.stats();
        let req_bytes = fstats.requested_bytes.load(Ordering::Relaxed);
        let xfer_bytes = fstats.bytes_transferred.load(Ordering::Relaxed);
        let session_hydrated = self.tbw.session_written();
        let now_ms = unix_now_ms();
        let uptime_secs = now_ms.saturating_sub(self.metrics.started_at_ms) / 1000;
        let rules_sum: RulesSummary = self.rules.summary();
        let cold_pen = self.fetch_engine.cold_penetration_snapshot();
        StatusSnapshot {
            pid: std::process::id(),
            uptime_secs,
            sync_root: self.sync_root.display().to_string(),
            cold_store: self.cold_store.display().to_string(),
            cold_store_health: self.metrics.cold_health().as_str().to_string(),
            last_cold_error: self.metrics.last_cold_error(),
            max_cache_bytes: self.evict_cfg.max_cache_bytes,
            high_watermark_pct: self.evict_cfg.high_watermark_pct,
            low_watermark_pct: self.evict_cfg.low_watermark_pct,
            emergency_watermark_pct: self.evict_cfg.emergency_watermark_pct,
            estimated_cache_bytes: self.metrics.estimated_physical_bytes(session_hydrated),
            last_scan_ts_ms: self.metrics.last_scan_ts_ms(),
            fetch_requests: fstats.total_requests.load(Ordering::Relaxed),
            fetch_aligned: fstats.aligned_requests.load(Ordering::Relaxed),
            fetch_seq_coalesced: fstats.seq_coalesced.load(Ordering::Relaxed),
            fetch_req_bytes: req_bytes,
            fetch_xfer_bytes: xfer_bytes,
            fetch_waf: fstats.waf(),
            fetch_dedup: fstats.in_flight_deduped.load(Ordering::Relaxed),
            fetch_cancel_saved: fstats.in_flight_canceled_bytes.load(Ordering::Relaxed),
            fetch_errors: fstats.errors.load(Ordering::Relaxed),
            fetch_cancels: fstats.cancellations.load(Ordering::Relaxed),
            wb_completed: self
                .dirty_tracker
                .writebacks_completed
                .load(Ordering::Relaxed),
            wb_errors: self.dirty_tracker.writeback_errors.load(Ordering::Relaxed),
            ren_propagated: self
                .dirty_tracker
                .renames_propagated
                .load(Ordering::Relaxed),
            del_propagated: self
                .dirty_tracker
                .deletes_propagated
                .load(Ordering::Relaxed),
            dirty_pending: self.dirty_tracker.pending_len(),
            tbw_today_bytes: self.tbw.today_written(),
            tbw_session_bytes: session_hydrated,
            tbw_daily_limit_bytes: self.tbw.daily_limit(),
            tbw_level: self.tbw.level().as_str().to_string(),
            ghost_hits: self.access_tracker.ghost_hits.load(Ordering::Relaxed),
            rehydration_churn: self
                .access_tracker
                .rehydration_churn
                .load(Ordering::Relaxed),
            reconcile_running: self.metrics.reconcile_running.load(Ordering::Relaxed),
            evict_running: self.metrics.evict_running.load(Ordering::Relaxed),
            last_reconcile: self.metrics.last_reconcile(),
            last_evict: self.metrics.last_evict(),
            rules: rules_sum,
            rules_file: self.rules_file.clone(),
            rules_reload_seq: self.metrics.rules_reload_seq(),
            last_rules_reload_error: self.metrics.last_rules_reload_error(),
            config_file: self.config_file.clone(),
            can_restart: self.metrics.can_restart(),
            wb_deferred_locked: self
                .dirty_tracker
                .writebacks_deferred_locked
                .load(Ordering::Relaxed),
            wb_toctou_retries: self
                .dirty_tracker
                .writebacks_toctou_retries
                .load(Ordering::Relaxed),
            wb_bytes_written: self
                .dirty_tracker
                .writeback_bytes_written
                .load(Ordering::Relaxed),
            watcher_overflows: self
                .dirty_tracker
                .watcher_overflows
                .load(Ordering::Relaxed),
            fetch_align_pad_bytes: fstats.align_pad_bytes.load(Ordering::Relaxed),
            fetch_readahead_bytes: fstats.readahead_bytes.load(Ordering::Relaxed),
            fetch_speculative_confirmed_bytes: fstats
                .speculative_confirmed_bytes
                .load(Ordering::Relaxed),
            fetch_raw_ratio: fstats.raw_ratio(),
            fetch_overlap_bytes: fstats.overlap_retransfer_bytes.load(Ordering::Relaxed),
            fetch_optional_hint_requests: fstats.optional_hint_requests.load(Ordering::Relaxed),
            fetch_optional_hint_bytes: fstats.optional_hint_bytes.load(Ordering::Relaxed),
            ram_cache_hits: fstats.ram_cache_hits.load(Ordering::Relaxed),
            ram_cache_hit_bytes: fstats.ram_cache_hit_bytes.load(Ordering::Relaxed),
            ram_cache_bytes: self.fetch_engine.ram_cache_bytes(),
            fetch_size_buckets: fstats.size_buckets(),
            top_fetch_paths: self.fetch_engine.top_fetch_paths(10),
            top_fetch_processes: self.fetch_engine.top_fetch_processes(10),
            runtime_config: Some(self.runtime_cfg.clone()),
            log_level: crate::logging::current_global_level().as_str().to_lowercase(),
            profile: self.profile.clone(),
            build_rev: BUILD_REV.to_string(),
            fetch_queue_coalesced: fstats.queue_coalesced.load(Ordering::Relaxed),
            fetch_queue_wait_us: fstats.queue_wait_us.load(Ordering::Relaxed),
            fetch_hdd_read_us: fstats.hdd_read_us.load(Ordering::Relaxed),
            fetch_cf_execute_us: fstats.cf_execute_us.load(Ordering::Relaxed),
            entry_path: self
                .entry_controller
                .as_ref()
                .map(|e| e.entry_path().display().to_string())
                .unwrap_or_default(),
            entry_mode: self
                .entry_controller
                .as_ref()
                .map(|e| e.mode().as_str().to_string())
                .unwrap_or_default(),
            entry_policy: self
                .entry_controller
                .as_ref()
                .map(|e| e.policy().as_str().to_string())
                .unwrap_or_default(),
            entry_active_pids: self
                .entry_controller
                .as_ref()
                .map(|e| e.active_pid_count())
                .unwrap_or(0),
            entry_dirty_blocked: self
                .entry_controller
                .as_ref()
                .map(|e| e.dirty_blocked())
                .unwrap_or(false),
            entry_cooldown_secs: self
                .entry_controller
                .as_ref()
                .and_then(|e| e.cooldown_remaining_secs()),
            entry_switching: self
                .entry_controller
                .as_ref()
                .map(|e| e.switching_state().to_string())
                .unwrap_or_default(),
            entry_active_pid_blocked: self
                .entry_controller
                .as_ref()
                .map(|e| e.active_pid_blocked())
                .unwrap_or(false),
            entry_switch_seq: self
                .entry_controller
                .as_ref()
                .map(|e| e.switch_seq())
                .unwrap_or(0),
            entry_last_switch_error: self
                .entry_controller
                .as_ref()
                .and_then(|e| e.last_switch_error()),
            entry_blocked_items: self
                .entry_controller
                .as_ref()
                .map(|e| e.blocked_items())
                .unwrap_or_default(),
            entry_auto_hot_count: self
                .entry_controller
                .as_ref()
                .map(|e| e.telemetry_snapshot().auto_hot_count)
                .unwrap_or(0),
            entry_manual_hot_count: self
                .entry_controller
                .as_ref()
                .map(|e| e.telemetry_snapshot().manual_hot_count)
                .unwrap_or(0),
            entry_auto_cold_count: self
                .entry_controller
                .as_ref()
                .map(|e| e.telemetry_snapshot().auto_cold_count)
                .unwrap_or(0),
            entry_manual_cold_count: self
                .entry_controller
                .as_ref()
                .map(|e| e.telemetry_snapshot().manual_cold_count)
                .unwrap_or(0),
            entry_dirty_block_count: self
                .entry_controller
                .as_ref()
                .map(|e| e.telemetry_snapshot().dirty_block_count)
                .unwrap_or(0),
            entry_ignored_exe_hits: self
                .entry_controller
                .as_ref()
                .map(|e| e.telemetry_snapshot().ignored_exe_hits)
                .unwrap_or(0),
            entry_usn_checked_count: self
                .entry_controller
                .as_ref()
                .map(|e| e.telemetry_snapshot().usn_checked_count)
                .unwrap_or(0),
            entry_usn_fast_skip_count: self
                .entry_controller
                .as_ref()
                .map(|e| e.telemetry_snapshot().usn_fast_skip_count)
                .unwrap_or(0),
            entry_usn_incremental_count: self
                .entry_controller
                .as_ref()
                .map(|e| e.telemetry_snapshot().usn_incremental_count)
                .unwrap_or(0),
            entry_cold_incremental_count: self
                .entry_controller
                .as_ref()
                .map(|e| e.telemetry_snapshot().cold_incremental_count)
                .unwrap_or(0),
            entry_last_switch_ms: self
                .entry_controller
                .as_ref()
                .map(|e| e.telemetry_snapshot().last_switch_ms)
                .unwrap_or(0),
            entry_last_trigger: self
                .entry_controller
                .as_ref()
                .and_then(|e| e.telemetry_snapshot().last_trigger),
            smart_auto_hot: self
                .entry_controller
                .as_ref()
                .map(|e| e.smart_auto_hot())
                .unwrap_or(false),
            update_retreat_state: self
                .entry_controller
                .as_ref()
                .map(|e| e.update_retreat_state().as_str().to_string())
                .unwrap_or_default(),
            auto_passthrough_dirs: self
                .entry_controller
                .as_ref()
                .map(|e| e.auto_passthrough_dirs())
                .unwrap_or_default(),
            cold_penetration_active: cold_pen.active,
            cold_penetration_bytes: cold_pen.bytes,
            cold_penetration_requests: cold_pen.requests,
            cold_penetration_process: cold_pen.process,
            cold_penetration_pid: cold_pen.pid,
        }
    }
}

pub fn run_mount_engine(args: MountRuntimeArgs) -> Result<String> {
    let cfg = args.cfg;
    let cold_store = cfg.mount.cold_store.clone().ok_or_else(|| {
        anyhow::anyhow!("--cold-store is required (or set [mount].cold_store in config.toml)")
    })?;
    let sync_root = cfg.mount.sync_root.clone().ok_or_else(|| {
        anyhow::anyhow!("--sync-root is required (or set [mount].sync_root in config.toml)")
    })?;

    if !cold_store.exists() || !cold_store.is_dir() {
        anyhow::bail!(
            "Cold store directory does not exist or is not a directory: {}",
            cold_store.display()
        );
    }

    let _instance_guard = InstanceGuard::acquire(&sync_root)?;

    let parsed_level = if args.verbose {
        LogLevel::Debug
    } else {
        LogLevel::parse(&cfg.logging.level).unwrap_or(LogLevel::Info)
    };
    let resolved_log_file = if args.enable_file_logging {
        resolve_log_file(cfg.logging.file.clone(), cfg.logging.dir.clone())
    } else {
        None
    };
    let log_dir_for_ui = resolved_log_file
        .as_ref()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));

    if let Some(ref ld) = log_dir_for_ui {
        crate::logging::init_events_file(ld);
    }

    let logger = crate::logging::init_global(LoggerConfig {
        level: parsed_level,
        log_file: resolved_log_file.clone(),
        max_file_bytes: cfg.logging.max_file_mb.saturating_mul(1024 * 1024),
        max_files: cfg.logging.max_files,
        stderr_level: if args.verbose {
            LogLevel::Debug
        } else {
            LogLevel::Warn
        },
        ..Default::default()
    });
    let effective_workers = cfg.effective_workers();
    let profile_str = cfg.protection_profile().as_str().to_string();
    crate::tc_info!(
        "MOUNT",
        "starting rev={} sync_root={} cold_store={} profile={} workers={} level={} log_file={}",
        BUILD_REV,
        sync_root.display(),
        cold_store.display(),
        profile_str,
        effective_workers,
        parsed_level.as_str(),
        resolved_log_file
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "none (memory ring only)".to_string())
    );

    let dirty_tracker = DirtyTracker::new();
    let access_tracker = Arc::new(AccessTracker::new(cfg.cache.freq_cooldown_ms));
    let effective_heat_state_file =
        resolve_heat_state_file(cfg.cache.heat_state_file.as_ref(), &sync_root, args.enable_file_logging);
    if let Some(ref hf) = effective_heat_state_file {
        let loaded = access_tracker.load_from_file(hf);
        if loaded > 0 {
            crate::tc_info!("HEAT", "restored {} tracked entries from {}", loaded, hf.display());
        }
    }
    let rules = Arc::new(SharedRules::new(match cfg.mount.rules_file {
        Some(ref p) => RuleEngine::from_toml_file(p)?,
        None => RuleEngine::empty(),
    }));
    let effective_tbw_state_file = cfg.tbw.state_file.clone().or_else(|| {
        if args.enable_file_logging {
            let base = std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir)
                .join("TideCache")
                .join("state");
            let guid = crate::ipc::guid_short_for_sync_root(&sync_root);
            Some(base.join(format!("tbw_{}.state", guid)))
        } else {
            None
        }
    });
    let tbw = Arc::new(TbwBudget::new(
        cfg.tbw.daily_budget_mb.saturating_mul(1024 * 1024),
        effective_tbw_state_file.clone(),
    ));
    if tbw.today_written() > 0 {
        crate::tc_info!(
            "TBW",
            "restored today's cumulative writes: {:.2} MiB (limit={:.2} MiB, level={})",
            tbw.today_written() as f64 / (1024.0 * 1024.0),
            tbw.daily_limit() as f64 / (1024.0 * 1024.0),
            tbw.level().as_str(),
        );
    }
    let evict_cfg = EvictionConfig {
        max_cache_bytes: cfg.cache.max_cache_mb.saturating_mul(1024 * 1024),
        high_watermark_pct: cfg.cache.high_watermark,
        low_watermark_pct: cfg.cache.low_watermark,
        min_residency_secs: cfg.cache.min_residency_secs,
        emergency_watermark_pct: cfg.cache.emergency_watermark,
    };

    let metrics = Arc::new(RuntimeMetrics::new());
    metrics.set_has_rules_file(cfg.mount.rules_file.is_some());
    metrics.set_can_restart(args.can_restart);
    let cache_baseline_file = if args.enable_file_logging {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("TideCache")
            .join("state");
        let guid = crate::ipc::guid_short_for_sync_root(&sync_root);
        let p = base.join(format!("cache_{}.state", guid));
        if let Some((saved_bytes, saved_ts)) = crate::metrics::load_cache_baseline(&p) {
            metrics.restore_scan_baseline(saved_bytes, saved_ts);
            crate::tc_info!(
                "CACHE",
                "restored last scan baseline: {:.2} MiB (ts_ms={})",
                saved_bytes as f64 / (1024.0 * 1024.0),
                saved_ts
            );
        }
        Some(p)
    } else {
        None
    };
    let cold_health_cb: Arc<dyn Fn(Option<(Option<i32>, String)>) + Send + Sync> = {
        let m = Arc::clone(&metrics);
        Arc::new(move |err| match err {
            None => m.record_cold_io_ok(),
            Some((code, msg)) => m.record_cold_io_err(code, msg),
        })
    };
    dirty_tracker.set_cold_health_cb(Arc::clone(&cold_health_cb));

    let effective_ram_cache_mb = cfg.effective_ram_cache_mb();
    let ctx = CallbackContext::new(
        cold_store.clone(),
        effective_workers,
        effective_ram_cache_mb,
        dirty_tracker.clone(),
        access_tracker.clone(),
        rules.clone(),
        tbw.clone(),
        args.verbose,
    );
    ctx.fetch_engine.set_cold_health_cb(cold_health_cb);
    let fetch_engine_ref = Arc::clone(&ctx.fetch_engine);
    let conn = SyncConnection::connect(&sync_root, ctx)?;

    let mut wb_service = if cfg.writeback.enabled {
        let fe_inv = Arc::clone(&fetch_engine_ref);
        let on_change: Arc<dyn Fn(Option<&str>) -> bool + Send + Sync> =
            Arc::new(move |rel| match rel {
                Some(p) => fe_inv.invalidate_path(p),
                None => fe_inv.invalidate_all(),
            });
        Some(WritebackService::start_with_options(
            sync_root.clone(),
            cold_store.clone(),
            dirty_tracker.clone(),
            cfg.writeback.debounce_ms,
            args.verbose,
            Some(on_change),
            Some(Arc::clone(&access_tracker)),
            true,
        )?)
    } else {
        None
    };

    let entry_controller: Option<Arc<EntryController>> = if let Some(ref ep) = cfg.mount.entry_path {
        let usn_state = if args.enable_file_logging {
            let base = std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir)
                .join("TideCache")
                .join("state");
            let guid = crate::ipc::guid_short_for_sync_root(&sync_root);
            Some(base.join(format!("usn_{}.state", guid)))
        } else if cfg.entry.use_usn_sync {
            let base = std::env::temp_dir().join("TideCache").join("state");
            let guid = crate::ipc::guid_short_for_sync_root(&sync_root);
            Some(base.join(format!("usn_{}.state", guid)))
        } else {
            None
        };
        let auto_pt_state = if args.enable_file_logging {
            Some(crate::auto_passthrough::default_auto_passthrough_state_file())
        } else {
            None
        };
        let ctrl = EntryController::new_with_auto_passthrough_file(
            ep.clone(),
            cold_store.clone(),
            sync_root.clone(),
            cfg.entry.clone(),
            Arc::clone(&dirty_tracker),
            Arc::clone(&fetch_engine_ref),
            Arc::clone(&metrics),
            wb_service.as_ref().map(|w| w.flush_handle()),
            usn_state,
            auto_pt_state,
        );
        let ap_wb = Arc::clone(ctrl.auto_passthrough());
        dirty_tracker.set_writeback_flushed_cb(Arc::new(move |rel_path, bytes| {
            ap_wb.record_writeback(rel_path, bytes);
        }));
        dirty_tracker.set_cold_mode_flag(ctrl.defer_cold_watcher_flag());
        fetch_engine_ref.set_cold_mode_flag(ctrl.defer_cold_watcher_flag());
        let ec_stale = Arc::clone(&ctrl);
        dirty_tracker.set_stale_cold_skip_cb(Arc::new(move |rel_path| {
            ec_stale.record_cold_events(vec![(rel_path.to_string(), false)], false);
        }));
        let ap_read = Arc::clone(ctrl.auto_passthrough());
        let dt_read = Arc::clone(&dirty_tracker);
        fetch_engine_ref.set_read_hit_cb(Arc::new(move |rel_path, bytes| {
            ap_read.record_cfapi_read(rel_path);
            dt_read.record_cfapi_read_bytes(bytes);
        }));
        ctrl.init_on_startup()?;
        Some(ctrl)
    } else {
        None
    };

    let mut entry_auto_watcher = if let Some(ref ctrl) = entry_controller {
        match EntryAutoWatcher::start(Arc::clone(ctrl)) {
            Ok(w) => Some(w),
            Err(e) => {
                crate::tc_warn!("ENTRY", "failed to start EntryAutoWatcher: {:#}", e);
                None
            }
        }
    } else {
        None
    };

    if let Some(ref mut wb) = wb_service {
        let auto_hot_on_launch = cfg.entry.auto_hot_on_launch;
        let wait_while: Option<Arc<dyn Fn() -> bool + Send + Sync>> =
            entry_controller.as_ref().map(|ec| {
                let ec = Arc::clone(ec);
                Arc::new(move || {
                    ec.switching_state() == "to_hot"
                        || (auto_hot_on_launch
                            && ec.mode() == crate::entry::EntryMode::Cold
                            && ec.policy() == crate::entry::EntryControlPolicy::Auto
                            && ec.active_pid_count() > 0
                            && ec.last_switch_error().is_none())
                }) as Arc<dyn Fn() -> bool + Send + Sync>
            });
        wb.spawn_startup_recovery(wait_while);
    }

    let mut cold_watcher = if cfg.reconcile.watch_cold_store {
        let fe_inv = Arc::clone(&fetch_engine_ref);
        let on_change: Arc<dyn Fn(Option<&str>) -> bool + Send + Sync> =
            Arc::new(move |rel| match rel {
                Some(p) => fe_inv.invalidate_path(p),
                None => fe_inv.invalidate_all(),
            });
        let m_ov = Arc::clone(&metrics);
        let on_overflow: Arc<dyn Fn() + Send + Sync> =
            Arc::new(move || m_ov.pending_reconcile.store(true, Ordering::SeqCst));
        let defer_flag = entry_controller
            .as_ref()
            .map(|c| c.defer_cold_watcher_flag());
        let on_cold_events: Option<crate::reconcile::DeferredColdEventsCallback> =
            entry_controller.as_ref().map(|c| {
                let ec = Arc::clone(c);
                Arc::new(move |events, overflowed| ec.record_cold_events(events, overflowed))
                    as crate::reconcile::DeferredColdEventsCallback
            });
        match ColdStoreWatcher::start_with_defer(
            cold_store.clone(),
            sync_root.clone(),
            dirty_tracker.clone(),
            Some(on_change),
            Some(on_overflow),
            Some(Arc::clone(&access_tracker)),
            defer_flag,
            on_cold_events,
        ) {
            Ok(w) => {
                crate::tc_info!(
                    "RECONCILE",
                    "passive cold_store watcher active on {}",
                    cold_store.display()
                );
                Some(w)
            }
            Err(e) => {
                crate::tc_warn!(
                    "RECONCILE",
                    "failed to start cold_store watcher (falling back to manual/interval reconcile): {:#}",
                    e
                );
                None
            }
        }
    } else {
        None
    };

    let runtime_cfg = RuntimeConfigSummary {
        workers: effective_workers,
        ram_cache_mb: effective_ram_cache_mb,
        debounce_ms: cfg.writeback.debounce_ms,
        min_residency_secs: cfg.cache.min_residency_secs,
        reconcile_interval_secs: cfg.reconcile.interval_secs,
        watch_cold_store: cfg.reconcile.watch_cold_store,
        evict_interval_secs: cfg.cache.evict_interval_secs,
    };

    let status_provider: Arc<dyn StatusProvider> = Arc::new(EngineStatusProvider {
        sync_root: sync_root.clone(),
        cold_store: cold_store.clone(),
        profile: profile_str,
        config_file: args.config_path.as_ref().map(|p| p.display().to_string()),
        rules_file: cfg.mount.rules_file.as_ref().map(|p| p.display().to_string()),
        evict_cfg: evict_cfg.clone(),
        runtime_cfg,
        fetch_engine: Arc::clone(&fetch_engine_ref),
        dirty_tracker: dirty_tracker.clone(),
        access_tracker: access_tracker.clone(),
        tbw: tbw.clone(),
        rules: rules.clone(),
        metrics: Arc::clone(&metrics),
        entry_controller: entry_controller.clone(),
    });
    let ipc_server = IpcServer::start_with_entry(
        sync_root.clone(),
        cold_store.clone(),
        Arc::clone(&metrics),
        Some(Arc::clone(&logger)),
        Arc::clone(&status_provider),
        entry_controller.clone(),
        true,
    )?;
    let disc_path = crate::ipc::discovery_path_for(&sync_root);
    crate::tc_info!("IPC", "listening on http://127.0.0.1:{}", ipc_server.discovery.port);

    let log_dir_for_session = log_dir_for_ui.clone();
    if let Some(ref ec) = entry_controller {
        let fe_cb = Arc::clone(&fetch_engine_ref);
        let dt_cb = Arc::clone(&dirty_tracker);
        let hot_base = Arc::new(std::sync::Mutex::new(None::<HotRoundBaseline>));
        ec.set_transition_callback(Arc::new(move |from, to, trigger, elapsed_ms| {
            let fstats = fe_cb.stats();
            let cur = HotRoundBaseline {
                entered_at_ms: unix_now_ms(),
                requests: fstats.total_requests.load(Ordering::Relaxed),
                req_bytes: fstats.requested_bytes.load(Ordering::Relaxed),
                xfer_bytes: fstats.bytes_transferred.load(Ordering::Relaxed),
                confirmed_spec_bytes: fstats.speculative_confirmed_bytes.load(Ordering::Relaxed),
                ram_cache_hits: fstats.ram_cache_hits.load(Ordering::Relaxed),
                ram_cache_hit_bytes: fstats.ram_cache_hit_bytes.load(Ordering::Relaxed),
                q_wait_us: fstats.queue_wait_us.load(Ordering::Relaxed),
                hdd_read_us: fstats.hdd_read_us.load(Ordering::Relaxed),
                cf_exec_us: fstats.cf_execute_us.load(Ordering::Relaxed),
                wb_completed: dt_cb.writebacks_completed.load(Ordering::Relaxed),
                fetch_errors: fstats.errors.load(Ordering::Relaxed),
            };
            let mut guard = hot_base.lock().unwrap_or_else(|e| e.into_inner());
            if from == crate::entry::EntryMode::Cold && to == crate::entry::EntryMode::Hot {
                *guard = Some(cur);
            } else if from == crate::entry::EntryMode::Hot && to == crate::entry::EntryMode::Cold {
                if let Some(base) = guard.take() {
                    let dur_secs = cur.entered_at_ms.saturating_sub(base.entered_at_ms) / 1000;
                    let d_req = cur.requests.saturating_sub(base.requests);
                    let d_req_b = cur.req_bytes.saturating_sub(base.req_bytes);
                    let d_xfer_b = cur.xfer_bytes.saturating_sub(base.xfer_bytes);
                    let d_conf_b = cur.confirmed_spec_bytes.saturating_sub(base.confirmed_spec_bytes);
                    let d_ram_hits = cur.ram_cache_hits.saturating_sub(base.ram_cache_hits);
                    let d_ram_b = cur.ram_cache_hit_bytes.saturating_sub(base.ram_cache_hit_bytes);
                    let d_useful = d_req_b.saturating_add(d_conf_b);
                    let waf = if d_useful > 0 && d_xfer_b > 0 {
                        (d_xfer_b as f64 / d_useful as f64).max(1.0)
                    } else {
                        1.0
                    };
                    let top_paths: Vec<serde_json::Value> = fe_cb
                        .top_fetch_paths(3)
                        .into_iter()
                        .map(|p| {
                            serde_json::json!({
                                "path": p.rel_path,
                                "requests": p.requests,
                                "req_bytes": p.req_bytes,
                                "xfer_bytes": p.xfer_bytes,
                                "waf": p.waf,
                            })
                        })
                        .collect();
                    crate::tc_info!(
                        "ENTRY",
                        "hot round summary: dur={}s trigger={} switch_ms={} req={} req_bytes={} xfer_bytes={} waf={:.2}x ram_hits={} wb={} err={}",
                        dur_secs,
                        trigger,
                        elapsed_ms,
                        d_req,
                        d_req_b,
                        d_xfer_b,
                        waf,
                        d_ram_hits,
                        cur.wb_completed.saturating_sub(base.wb_completed),
                        cur.fetch_errors.saturating_sub(base.fetch_errors)
                    );
                    crate::logging::record_event(
                        "hot_round_summary",
                        serde_json::json!({
                            "duration_secs": dur_secs,
                            "trigger": trigger,
                            "switch_ms": elapsed_ms,
                            "requests": d_req,
                            "req_bytes": d_req_b,
                            "xfer_bytes": d_xfer_b,
                            "confirmed_spec_bytes": d_conf_b,
                            "waf": waf,
                            "ram_cache_hits": d_ram_hits,
                            "ram_cache_hit_bytes": d_ram_b,
                            "q_wait_us": cur.q_wait_us.saturating_sub(base.q_wait_us),
                            "hdd_read_us": cur.hdd_read_us.saturating_sub(base.hdd_read_us),
                            "cf_exec_us": cur.cf_exec_us.saturating_sub(base.cf_exec_us),
                            "wb_completed": cur.wb_completed.saturating_sub(base.wb_completed),
                            "fetch_errors": cur.fetch_errors.saturating_sub(base.fetch_errors),
                            "top_paths": top_paths,
                        }),
                    );
                }
            }
        }));
    }
    crate::logging::record_event(
        "session_start",
        serde_json::json!({
            "build_rev": BUILD_REV,
            "sync_root": sync_root.display().to_string(),
            "cold_store": cold_store.display().to_string(),
            "entry_path": entry_controller.as_ref().map(|e| e.entry_path().display().to_string()),
            "entry_mode": entry_controller.as_ref().map(|e| e.mode().as_str()),
            "profile": cfg.protection_profile().as_str(),
        }),
    );
    if let Some(cb) = args.on_ready {
        cb(ReadyHandle {
            sync_root: sync_root.clone(),
            cold_store: cold_store.clone(),
            log_dir: log_dir_for_ui,
            discovery_port: ipc_server.discovery.port,
            discovery_token: ipc_server.discovery.token.clone(),
            discovery_path: disc_path,
            metrics: Arc::clone(&metrics),
            status_provider: Arc::clone(&status_provider),
            entry_controller: entry_controller.clone(),
        });
    }

    let mut last_reconcile = Instant::now();
    let mut last_evict = Instant::now();
    let mut last_full_scan = Instant::now();
    let last_heat_persist = Arc::new(std::sync::Mutex::new(Instant::now()));
    let mut last_tbw_persist = Instant::now();
    let mut last_tbw_persisted_bytes = tbw.today_written();
    let mut last_ts_sample = Instant::now();
    let mut last_checkpoint = Instant::now();
    let mut last_evict_hydrated_bytes = 0u64;
    let mut last_churn_count = 0u64;
    let mut churn_residency_mult = 1u64;
    let maintenance_stop = Arc::new(AtomicBool::new(false));
    let mut reconcile_handle: Option<std::thread::JoinHandle<()>> = None;
    let mut evict_handle: Option<std::thread::JoinHandle<()>> = None;

    loop {
        if args.external_shutdown.load(Ordering::SeqCst)
            || metrics.pending_shutdown.load(Ordering::SeqCst)
        {
            break;
        }
        if let Some(ref sf) = args.stop_file {
            if sf.exists() {
                break;
            }
        }
        if effective_tbw_state_file.is_some()
            && last_tbw_persist.elapsed() >= Duration::from_secs(60)
        {
            last_tbw_persist = Instant::now();
            let cur = tbw.today_written();
            if cur != last_tbw_persisted_bytes {
                tbw.persist();
                last_tbw_persisted_bytes = cur;
            }
        }
        if last_ts_sample.elapsed() >= Duration::from_secs(10) {
            last_ts_sample = Instant::now();
            let fs = fetch_engine_ref.stats();
            metrics.sample_timeseries(
                fs.total_requests.load(Ordering::Relaxed),
                fs.requested_bytes.load(Ordering::Relaxed),
                fs.speculative_confirmed_bytes.load(Ordering::Relaxed),
                fs.bytes_transferred.load(Ordering::Relaxed),
                fs.errors.load(Ordering::Relaxed),
                dirty_tracker.pending_len(),
                metrics.estimated_physical_bytes(tbw.session_written()),
            );
        }
        if last_checkpoint.elapsed() >= SESSION_CHECKPOINT_INTERVAL {
            last_checkpoint = Instant::now();
            if let Some(ref ld) = log_dir_for_session {
                let cp_snap = status_provider.snapshot();
                let cp_ts = metrics.timeseries(360);
                let _ = write_checkpoint_snapshot(ld, &cp_snap, &cp_ts);
            }
        }

        if metrics.pending_reload_rules.swap(false, Ordering::SeqCst) {
            if let (Some(ref cp), Some(ref ec)) = (&args.config_path, &entry_controller) {
                if let Ok(reloaded_cfg) = TideConfig::load_from_file(cp) {
                    ec.update_config(reloaded_cfg.entry);
                    crate::tc_info!("ENTRY", "hot-reloaded [entry] settings from {}", cp.display());
                }
            }
            match cfg.mount.rules_file {
                Some(ref p) => match RuleEngine::from_toml_file(p) {
                    Ok(new_engine) => {
                        let sum = new_engine.summary();
                        rules.replace(new_engine);
                        metrics.record_rules_reload_ok();
                        crate::tc_info!(
                            "RULES",
                            "hot-reloaded from {}: pin_ext={:?} pin_paths={:?}",
                            p.display(),
                            sum.pin_extensions,
                            sum.pin_paths
                        );
                    }
                    Err(e) => {
                        let msg = format!("{:#}", e);
                        metrics.record_rules_reload_err(msg.clone());
                        crate::tc_error!(
                            "RULES",
                            "hot-reload failed for {} (keeping previous rules): {}",
                            p.display(),
                            msg
                        );
                    }
                },
                None => {
                    metrics.record_rules_reload_err("no rules_file configured".to_string());
                    crate::tc_warn!("RULES", "reload-rules requested but no rules_file configured");
                }
            }
        }

        let ipc_reconcile = metrics.pending_reconcile.swap(false, Ordering::SeqCst);
        let trigger_fired = args
            .reconcile_trigger
            .as_ref()
            .map(|p| p.exists())
            .unwrap_or(false);
        let interval_fired = cfg.reconcile.interval_secs > 0
            && last_reconcile.elapsed() >= Duration::from_secs(cfg.reconcile.interval_secs);

        if ipc_reconcile || trigger_fired || interval_fired {
            if metrics
                .reconcile_running
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                if let Some(h) = reconcile_handle.take() {
                    let _ = h.join();
                }
                last_reconcile = Instant::now();
                let trig_path = if trigger_fired {
                    if let Some(ref trig) = args.reconcile_trigger {
                        let _ = std::fs::remove_file(trig);
                        Some(trig.clone())
                    } else {
                        None
                    }
                } else {
                    None
                };
                let cs = cold_store.clone();
                let sr = sync_root.clone();
                let dt = Arc::clone(&dirty_tracker);
                let fe = Arc::clone(&fetch_engine_ref);
                let m = Arc::clone(&metrics);
                let stop_f = Arc::clone(&maintenance_stop);
                reconcile_handle = std::thread::Builder::new()
                    .name("tidecache-reconcile".to_string())
                    .spawn(move || {
                        let inv_fn = || fe.invalidate_handles();
                        let res = reconcile_cold_to_sync_cancellable(
                            &cs,
                            &sr,
                            Some(&dt),
                            Some(&inv_fn),
                            Some(&stop_f),
                        );
                        let was_cancelled = stop_f.load(Ordering::Relaxed);
                        if !was_cancelled {
                            match &res {
                                Ok(st) => {
                                    m.set_last_reconcile(ReconcileSummary::from_stats(st));
                                    if st.errors_skipped == 0 {
                                        m.record_cold_io_ok();
                                    } else {
                                        m.record_cold_io_err(
                                            None,
                                            format!(
                                                "reconcile skipped {} error(s)",
                                                st.errors_skipped
                                            ),
                                        );
                                    }
                                }
                                Err(e) => {
                                    let os_code = e
                                        .downcast_ref::<std::io::Error>()
                                        .and_then(|ioe| ioe.raw_os_error());
                                    m.record_cold_io_err(os_code, format!("{:#}", e));
                                }
                            }
                        }
                        if let Some(trig) = trig_path {
                            let done_path = trig.with_extension("done");
                            let msg = match &res {
                                Ok(st) => format!(
                                    "OK dirs={} added={} updated={} deleted={} conflicts={} locked={} errors_skipped={}",
                                    st.dirs_added,
                                    st.files_added,
                                    st.files_updated,
                                    st.files_deleted,
                                    st.conflicts_preserved,
                                    st.locked_skipped,
                                    st.errors_skipped,
                                ),
                                Err(e) => format!("ERR {:#}", e),
                            };
                            let _ = std::fs::write(done_path, msg);
                        }
                        match res {
                            Ok(st) => {
                                if st.dirs_added > 0
                                    || st.files_added > 0
                                    || st.files_updated > 0
                                    || st.files_deleted > 0
                                    || st.conflicts_preserved > 0
                                    || st.locked_skipped > 0
                                    || st.errors_skipped > 0
                                {
                                    let samples = st.format_samples_suffix();
                                    crate::tc_info!(
                                        "RECONCILE",
                                        "dirs={} added={} updated={} deleted={} conflicts={} locked={} errors_skipped={}{}",
                                        st.dirs_added,
                                        st.files_added,
                                        st.files_updated,
                                        st.files_deleted,
                                        st.conflicts_preserved,
                                        st.locked_skipped,
                                        st.errors_skipped,
                                        samples
                                    );
                                }
                            }
                            Err(e) => crate::tc_error!("RECONCILE", "{:#}", e),
                        }
                        m.reconcile_running.store(false, Ordering::SeqCst);
                    })
                    .ok();
                if reconcile_handle.is_none() {
                    metrics.reconcile_running.store(false, Ordering::SeqCst);
                }
            }
        }

        let ipc_evict = metrics.pending_evict.swap(false, Ordering::SeqCst);
        let evict_trig_fired = args
            .evict_trigger
            .as_ref()
            .map(|p| p.exists())
            .unwrap_or(false);
        let evict_int_due = evict_cfg.is_enabled()
            && cfg.cache.evict_interval_secs > 0
            && last_evict.elapsed() >= Duration::from_secs(cfg.cache.evict_interval_secs);

        let cur_session_hydrated = tbw.session_written();
        let hydrated_delta = cur_session_hydrated.saturating_sub(last_evict_hydrated_bytes);
        // Event-driven fast reaction during heavy hydration bursts (>= 1% quota or 64 MiB),
        // otherwise periodic check only when new data was hydrated or 5-min safety scan elapsed.
        let burst_threshold = (evict_cfg.max_cache_bytes / 100).max(64 * 1024 * 1024);
        let burst_due = evict_cfg.is_enabled()
            && hydrated_delta >= burst_threshold
            && last_evict.elapsed() >= Duration::from_secs(2);
        let rules_snap = rules.snapshot();
        // High-watermark pre-gate: avoid scanning 100k+ files via GetCompressedFileSizeW every
        // 10s when estimated SSD occupancy is far below `high_watermark` (< 90% of high_bytes).
        // Still runs an immediate scan if no baseline exists, volume free space is critically low,
        // or the low-frequency calibration timer (600s active / 900s idle) elapses.
        let estimated_phys = metrics.estimated_physical_bytes(cur_session_hydrated);
        let pre_gate_bytes = evict_cfg.high_bytes().saturating_mul(90) / 100;
        let has_baseline = metrics.last_scan_ts_ms() > 0;
        let near_watermark = !has_baseline
            || estimated_phys >= pre_gate_bytes
            || crate::eviction::is_volume_critically_low(&sync_root);
        let calibration_due = !has_baseline
            || (hydrated_delta > 0 && last_full_scan.elapsed() >= Duration::from_secs(600))
            || last_full_scan.elapsed() >= Duration::from_secs(900);
        let should_run_periodic = (near_watermark
            && (burst_due || (evict_int_due && hydrated_delta > 0)))
            || (evict_int_due && calibration_due);

        if ipc_evict || evict_trig_fired || should_run_periodic {
            if metrics
                .evict_running
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                if let Some(h) = evict_handle.take() {
                    let _ = h.join();
                }
                last_evict = Instant::now();
                last_full_scan = Instant::now();
                last_evict_hydrated_bytes = cur_session_hydrated;

                // Churn-adaptive residency damping: stretch min_residency_secs (up to 4x, capped 600s)
                // when rehydration churn rises, and decay back to 1x once stable.
                let cur_churn = access_tracker.rehydration_churn.load(Ordering::Relaxed);
                if cur_churn > last_churn_count {
                    churn_residency_mult = (churn_residency_mult * 2).min(4);
                    last_churn_count = cur_churn;
                } else if churn_residency_mult > 1 {
                    churn_residency_mult /= 2;
                }
                let mut effective_evict_cfg = evict_cfg.clone();
                if effective_evict_cfg.min_residency_secs > 0 && churn_residency_mult > 1 {
                    effective_evict_cfg.min_residency_secs = effective_evict_cfg
                        .min_residency_secs
                        .saturating_mul(churn_residency_mult)
                        .min(600);
                }

                let evict_trig_path = if evict_trig_fired {
                    if let Some(ref trig) = args.evict_trigger {
                        let _ = std::fs::remove_file(trig);
                        Some(trig.clone())
                    } else {
                        None
                    }
                } else {
                    None
                };
                let sr = sync_root.clone();
                let at = Arc::clone(&access_tracker);
                let dt = Arc::clone(&dirty_tracker);
                let tbw_bg = Arc::clone(&tbw);
                let fe_bg = Arc::clone(&fetch_engine_ref);
                let m = Arc::clone(&metrics);
                let cbf = cache_baseline_file.clone();
                let hf = effective_heat_state_file.clone();
                let persist_interval = cfg.cache.state_persist_interval_secs;
                let hp_lock = Arc::clone(&last_heat_persist);
                let stop_f = Arc::clone(&maintenance_stop);
                let verbose_flag = args.verbose;
                let tbw_level = tbw.level();

                evict_handle = std::thread::Builder::new()
                    .name("tidecache-evict".to_string())
                    .spawn(move || {
                        let res = run_eviction_cycle_cancellable(
                            &sr,
                            &effective_evict_cfg,
                            &at,
                            &dt,
                            &rules_snap,
                            tbw_level,
                            verbose_flag,
                            Some(&stop_f),
                        );
                        if let Ok(ref st) = res {
                            m.record_scan_baseline(st.total_physical_after, cur_session_hydrated);
                            if let Some(ref cbf_path) = cbf {
                                crate::metrics::save_cache_baseline(
                                    cbf_path,
                                    st.total_physical_after,
                                    m.last_scan_ts_ms(),
                                );
                            }
                            m.set_last_evict(EvictionSummary::from_stats(st));
                            let mut hp_guard = hp_lock.lock().unwrap_or_else(|e| e.into_inner());
                            let persist_due = evict_trig_path.is_some()
                                || (persist_interval > 0
                                    && hp_guard.elapsed() >= Duration::from_secs(persist_interval));
                            if should_persist_heat_state(
                                st.evicted_files,
                                st.region_evicted,
                                st.active_boosts,
                                cur_session_hydrated,
                                persist_due,
                            ) {
                                if let Some(ref hf_path) = hf {
                                    let _ = at.save_to_file(hf_path);
                                    *hp_guard = Instant::now();
                                }
                            }
                        }
                        if let Some(trig) = evict_trig_path {
                            let done_path = trig.with_extension("done");
                            let fstats = fe_bg.stats();
                            let seq_coal = fstats.seq_coalesced.load(Ordering::Relaxed);
                            let waf = fstats.waf();
                            let ghost_hits = at.ghost_hits.load(Ordering::Relaxed);
                            let msg = match &res {
                                Ok(st) => format!(
                                    "OK triggered={} before={} after={} evicted={} region_evicted={} reclaimed={} pinned={} dirty={} residency={} tbw_frozen={} small_skip={} active_boosts={} seq_coalesced={} tbw_written={} tbw_exceeded={} tbw_level={} waf={:.2} ghost_hits={}",
                                    st.triggered,
                                    st.total_physical_before,
                                    st.total_physical_after,
                                    st.evicted_files,
                                    st.region_evicted,
                                    st.bytes_reclaimed,
                                    st.skipped_pinned,
                                    st.skipped_dirty,
                                    st.skipped_residency,
                                    st.skipped_tbw_frozen,
                                    st.skipped_small_resident,
                                    st.active_boosts,
                                    seq_coal,
                                    tbw_bg.today_written(),
                                    tbw_bg.is_budget_exceeded(),
                                    tbw_bg.level().as_str(),
                                    waf,
                                    ghost_hits,
                                ),
                                Err(e) => format!("ERR {:#}", e),
                            };
                            let _ = std::fs::write(done_path, msg);
                        }
                        if let Ok(st) = res {
                            if st.evicted_files > 0 || st.region_evicted > 0 {
                                crate::tc_info!(
                                    "EVICT",
                                    "triggered={} before={} after={} evicted={} region={} reclaimed={} B active_boosts={}",
                                    st.triggered,
                                    st.total_physical_before,
                                    st.total_physical_after,
                                    st.evicted_files,
                                    st.region_evicted,
                                    st.bytes_reclaimed,
                                    st.active_boosts
                                );
                            } else if st.triggered
                                || st.skipped_tbw_frozen > 0
                                || st.active_boosts > 0
                            {
                                crate::tc_log_dedup!(
                                    crate::logging::LogLevel::Info,
                                    "EVICT",
                                    "evict_skipped",
                                    "no files evicted: triggered={} before={} B pinned={} dirty={} residency={} tbw_frozen={} small_skip={} active_boosts={}",
                                    st.triggered,
                                    st.total_physical_before,
                                    st.skipped_pinned,
                                    st.skipped_dirty,
                                    st.skipped_residency,
                                    st.skipped_tbw_frozen,
                                    st.skipped_small_resident,
                                    st.active_boosts
                                );
                            }
                        }
                        m.evict_running.store(false, Ordering::SeqCst);
                    })
                    .ok();
                if evict_handle.is_none() {
                    metrics.evict_running.store(false, Ordering::SeqCst);
                }
            }
        } else if evict_int_due {
            last_evict = Instant::now();
        }

        std::thread::sleep(Duration::from_millis(100));
    }

    // Unified graceful drain path: stop entry hook, passive cold watcher, and cancel/join maintenance threads first
    if let Some(ref mut ew) = entry_auto_watcher {
        ew.stop();
    }
    if let Some(ref mut cw) = cold_watcher {
        cw.stop();
    }
    maintenance_stop.store(true, Ordering::SeqCst);
    if let Some(h) = reconcile_handle.take() {
        let _ = h.join();
    }
    if let Some(h) = evict_handle.take() {
        let _ = h.join();
    }
    ipc_server.stop();
    conn.context().fetch_engine.shutdown();
    if let Some(ref mut wb) = wb_service {
        wb.stop();
    }
    if let Some(ref ec) = entry_controller {
        ec.shutdown_return_to_cold_if_default();
    }
    tbw.persist();
    if let Some(ref hf) = effective_heat_state_file {
        let _ = access_tracker.save_to_file(hf);
    }
    let summary = conn.context().fetch_engine.stats().summary();
    let final_snap = status_provider.snapshot();
    let final_ts = metrics.timeseries(360);
    conn.disconnect()?;
    if let Some(ref ld) = log_dir_for_session {
        if let Some(sp) = write_session_snapshot(ld, &final_snap, &final_ts) {
            crate::tc_info!("MOUNT", "saved session snapshot to {}", sp.display());
        }
    }
    crate::logging::record_event(
        "session_end",
        serde_json::json!({
            "build_rev": final_snap.build_rev,
            "uptime_secs": final_snap.uptime_secs,
            "fetch_requests": final_snap.fetch_requests,
            "fetch_req_bytes": final_snap.fetch_req_bytes,
            "fetch_xfer_bytes": final_snap.fetch_xfer_bytes,
            "fetch_waf": final_snap.fetch_waf,
            "fetch_raw_ratio": final_snap.fetch_raw_ratio,
            "ram_cache_hits": final_snap.ram_cache_hits,
            "fetch_errors": final_snap.fetch_errors,
            "wb_completed": final_snap.wb_completed,
            "wb_errors": final_snap.wb_errors,
            "entry_auto_hot_count": final_snap.entry_auto_hot_count,
            "entry_manual_hot_count": final_snap.entry_manual_hot_count,
            "entry_auto_cold_count": final_snap.entry_auto_cold_count,
            "entry_manual_cold_count": final_snap.entry_manual_cold_count,
            "entry_dirty_block_count": final_snap.entry_dirty_block_count,
            "entry_ignored_exe_hits": final_snap.entry_ignored_exe_hits,
        }),
    );
    let line = format!(
        "Disconnected Sync Root cleanly: {} | {} | wb={} ren={} del={} | tbw_today={} B (limit={} B, level={}) | ghost_hits={} churn={}",
        sync_root.display(),
        summary,
        dirty_tracker.writebacks_completed.load(Ordering::Relaxed),
        dirty_tracker.renames_propagated.load(Ordering::Relaxed),
        dirty_tracker.deletes_propagated.load(Ordering::Relaxed),
        tbw.today_written(),
        tbw.daily_limit(),
        tbw.level().as_str(),
        access_tracker.ghost_hits.load(Ordering::Relaxed),
        access_tracker.rehydration_churn.load(Ordering::Relaxed),
    );
    crate::tc_info!("MOUNT", "{}", line);
    crate::logging::shutdown_global();
    Ok(line)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayHealthColor {
    Green,
    Amber,
    Red,
}

pub fn tray_color_for_snapshot(s: &StatusSnapshot) -> TrayHealthColor {
    if s.cold_store_health != ColdStoreHealth::Healthy.as_str()
        || s.tbw_level == "hard"
        || s.fetch_errors > 0
        || s.wb_errors > 0
    {
        TrayHealthColor::Red
    } else if s.tbw_level == "soft" || s.dirty_pending > 0 || s.reconcile_running || s.evict_running
    {
        TrayHealthColor::Amber
    } else {
        TrayHealthColor::Green
    }
}

fn resolve_heat_state_file(
    configured: Option<&PathBuf>,
    sync_root: &std::path::Path,
    enable_file_logging: bool,
) -> Option<PathBuf> {
    if let Some(p) = configured {
        return Some(p.clone());
    }
    if !enable_file_logging {
        return None;
    }
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("TideCache")
        .join("state");
    let guid = crate::ipc::guid_short_for_sync_root(sync_root);
    Some(base.join(format!("heat_{}.state", guid)))
}

fn should_persist_heat_state(
    evicted_files: usize,
    region_evicted: usize,
    active_boosts: usize,
    session_hydrated_bytes: u64,
    persist_due: bool,
) -> bool {
    persist_due
        && (evicted_files > 0
            || region_evicted > 0
            || active_boosts > 0
            || session_hydrated_bytes > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_heat_state_file_and_persist_trigger() {
        let sync_root = std::path::Path::new(r"E:\TideCacheTestRoot");
        let explicit = PathBuf::from(r"F:\.tidecache\custom_heat.state");

        // Explicit override always wins even when file logging is disabled.
        assert_eq!(
            resolve_heat_state_file(Some(&explicit), sync_root, false),
            Some(explicit.clone())
        );
        // Unset + file logging disabled -> None (keeps unit/integration tests isolated).
        assert_eq!(resolve_heat_state_file(None, sync_root, false), None);
        // Unset + file logging enabled -> %LOCALAPPDATA%\TideCache\state\heat_<guid>.state.
        let resolved = resolve_heat_state_file(None, sync_root, true).unwrap();
        let guid = crate::ipc::guid_short_for_sync_root(sync_root);
        assert_eq!(
            resolved.file_name().unwrap().to_string_lossy(),
            format!("heat_{}.state", guid)
        );
        let parent_str = resolved.parent().unwrap().to_string_lossy().to_lowercase();
        assert!(parent_str.ends_with(r"tidecache\state"));

        // Persist gating: never write when idle or before interval is due.
        assert!(!should_persist_heat_state(0, 0, 0, 0, true));
        assert!(!should_persist_heat_state(1, 0, 0, 1024, false));
        // Write when due and any meaningful heat state activity occurred.
        assert!(should_persist_heat_state(0, 0, 0, 4096, true));
        assert!(should_persist_heat_state(0, 0, 1, 0, true));
        assert!(should_persist_heat_state(1, 0, 0, 0, true));
        assert!(should_persist_heat_state(0, 1, 0, 0, true));
    }

    #[test]
    fn test_build_rev_and_prune_session_snapshots() {
        assert!(!BUILD_REV.is_empty());

        let tmp = std::env::temp_dir().join(format!(
            "tidecache_sess_prune_{}_{}",
            std::process::id(),
            unix_now_ms()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        for i in 0..5 {
            let p = tmp.join(format!("20261223_12000{}_abc.json", i));
            std::fs::write(&p, "{}").unwrap();
        }
        std::fs::write(tmp.join("notes.txt"), "keep").unwrap();

        prune_session_snapshots(&tmp, 3);

        let mut remaining: Vec<String> = std::fs::read_dir(&tmp)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        remaining.sort();
        assert_eq!(
            remaining,
            vec![
                "20261223_120002_abc.json",
                "20261223_120003_abc.json",
                "20261223_120004_abc.json",
                "notes.txt",
            ]
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
