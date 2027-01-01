use anyhow::Result;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::callback::CallbackContext;
use crate::config::TideConfig;
use crate::entry::{EntryAutoWatcher, EntryController};
use crate::eviction::{run_eviction_cycle_with_whole_only, AccessTracker, EvictionConfig, QueueTier};
use crate::fault_healing::{
    default_fault_healing_state_file, AttributionDecision, CrashEvent, EventLogMonitor,
    FaultHealingEngine,
};
use crate::ipc::{IpcServer, RuntimeConfigSummary, StatusProvider, StatusSnapshot};
use crate::logging::{resolve_log_file, unix_now_ms, LogLevel, LoggerConfig};
use crate::metrics::{ColdStoreHealth, EvictionSummary, ReconcileSummary, RuntimeMetrics};
use crate::reconcile::{reconcile_cold_to_sync_with_passthrough, ColdStoreWatcher};
use crate::sync_root::{InstanceGuard, SyncConnection};
use crate::tbw::TbwCounter;
use crate::writeback::{DirtyTracker, WritebackService};

const BUILD_REV: &str = match option_env!("TIDECACHE_BUILD_REV") {
    Some(v) => v,
    None => "unknown",
};

#[derive(Clone, Copy, Default)]
struct HotRoundBaseline {
    entered_at_ms: u64,
    requests: u64,
    req_bytes: u64,
    xfer_bytes: u64,
    whole_files: u64,
    whole_bytes: u64,
    ram_cache_hits: u64,
    wb_completed: u64,
    fetch_errors: u64,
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
    config_file: Option<String>,
    evict_cfg: EvictionConfig,
    runtime_cfg: RuntimeConfigSummary,
    fetch_engine: Arc<crate::fetch_engine::FetchEngine>,
    dirty_tracker: Arc<DirtyTracker>,
    access_tracker: Arc<AccessTracker>,
    tbw: Arc<TbwCounter>,
    metrics: Arc<RuntimeMetrics>,
    entry_controller: Option<Arc<EntryController>>,
    write_alert: Arc<crate::write_alert::WriteAlertTracker>,
    fault_healing: Arc<FaultHealingEngine>,
    prewarm_cancel: Arc<AtomicBool>,
    maintenance_stop: Arc<AtomicBool>,
}

impl StatusProvider for EngineStatusProvider {
    fn snapshot(&self) -> StatusSnapshot {
        let fstats = self.fetch_engine.stats();
        let req_bytes = fstats.requested_bytes.load(Ordering::Relaxed);
        let xfer_bytes = fstats.bytes_transferred.load(Ordering::Relaxed);
        let session_hydrated = self.tbw.session_written();
        let now_ms = unix_now_ms();
        let uptime_secs = now_ms.saturating_sub(self.metrics.started_at_ms) / 1000;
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
            fetch_req_bytes: req_bytes,
            fetch_xfer_bytes: xfer_bytes,
            fetch_whole_files: fstats.whole_hydrated_files.load(Ordering::Relaxed),
            fetch_whole_bytes: fstats.whole_hydrated_bytes.load(Ordering::Relaxed),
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
            ghost_hits: self.access_tracker.ghost_hits.load(Ordering::Relaxed),
            rehydration_churn: self
                .access_tracker
                .rehydration_churn
                .load(Ordering::Relaxed),
            reconcile_running: self.metrics.reconcile_running.load(Ordering::Relaxed),
            evict_running: self.metrics.evict_running.load(Ordering::Relaxed),
            last_reconcile: self.metrics.last_reconcile(),
            last_evict: self.metrics.last_evict(),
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
            ram_cache_hits: fstats.ram_cache_hits.load(Ordering::Relaxed),
            ram_cache_hit_bytes: fstats.ram_cache_hit_bytes.load(Ordering::Relaxed),
            ram_cache_bytes: self.fetch_engine.ram_cache_bytes(),
            runtime_config: Some(self.runtime_cfg.clone()),
            log_level: crate::logging::current_global_level().as_str().to_lowercase(),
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
            write_alert: self.write_alert.active_alert(),
            cold_penetration_active: cold_pen.active,
            cold_penetration_bytes: cold_pen.bytes,
            cold_penetration_requests: cold_pen.requests,
            cold_penetration_process: cold_pen.process,
            cold_penetration_pid: cold_pen.pid,
            whole_only_rules: self.fault_healing.rules_snapshot(),
            auto_passthrough_dirs: self.fault_healing.auto_passthrough_snapshot(),
        }
    }

    fn handle_write_alert(&self, action: &str, dir: &str) -> bool {
        match action {
            "ack" => self.write_alert.ack_dir(dir),
            "mute" => self.write_alert.mute_dir_for_boot(dir),
            _ => false,
        }
    }

    fn handle_fault_healing(
        &self,
        action: &str,
        game_root: &str,
        ext: &str,
        dir: &str,
        pid: u32,
        event_id: u32,
        app_path: &str,
        exception_code: Option<&str>,
    ) -> (bool, String) {
        match action {
            "remove-rule" => {
                let ok = self.fault_healing.remove_rule(game_root, ext);
                (
                    ok,
                    if ok {
                        format!("removed WholeOnly rule ({}, {})", game_root, ext)
                    } else {
                        "rule not found".to_string()
                    },
                )
            }
            "clear-rules" => {
                let n = self.fault_healing.clear_rules();
                (true, format!("cleared {} WholeOnly rule(s)", n))
            }
            "revert-passthrough" => {
                let norm = crate::fault_healing::normalize_rel_path(dir);
                if norm.is_empty() {
                    return (false, "dir is required".to_string());
                }
                let sync_sub = self.sync_root.join(&norm);
                if crate::entry::is_reparse_point(&sync_sub) {
                    if let Err(e) = std::fs::remove_dir(&sync_sub) {
                        return (
                            false,
                            format!("failed to remove passthrough junction {}: {}", sync_sub.display(), e),
                        );
                    }
                }
                let removed = self.fault_healing.remove_auto_passthrough(&norm);
                let _ = self.metrics.trigger_reconcile();
                (
                    removed,
                    if removed {
                        format!("reverted auto-passthrough {} and triggered reconcile", norm)
                    } else {
                        "auto-passthrough entry not found".to_string()
                    },
                )
            }
            "inject-crash" => {
                let ev = CrashEvent {
                    event_id,
                    timestamp_ms: unix_now_ms(),
                    pid,
                    faulting_app_path: app_path.to_string(),
                    exception_code: exception_code.map(|s| s.to_string()),
                };
                match self.fault_healing.handle_crash_event(ev) {
                    Some(dec) => {
                        let msg = apply_crash_decision(
                            dec,
                            &self.cold_store,
                            &self.sync_root,
                            &self.dirty_tracker,
                            &self.prewarm_cancel,
                            &self.maintenance_stop,
                        );
                        (true, msg)
                    }
                    None => (false, "no matching recent partial fetch in attribution window".to_string()),
                }
            }
            _ => (false, "unknown fault-healing action".to_string()),
        }
    }
}

fn apply_crash_decision(
    decision: AttributionDecision,
    cold_store: &std::path::Path,
    sync_root: &std::path::Path,
    dirty_tracker: &Arc<DirtyTracker>,
    prewarm_cancel: &Arc<AtomicBool>,
    maintenance_stop: &Arc<AtomicBool>,
) -> String {
    match decision {
        AttributionDecision::PromoteWholeOnly {
            rule,
            recent_touched_files,
            newly_added,
        } => {
            crate::tc_warn!(
                "HEAL",
                "cldflt 327 self-healing promoted ({}, {}) to WholeOnly (new={}, reason={}, completing {} recent file(s))",
                rule.game_root,
                rule.ext,
                newly_added,
                rule.reason,
                recent_touched_files.len()
            );
            if !recent_touched_files.is_empty() {
                let sr = sync_root.to_path_buf();
                let dt = Arc::clone(dirty_tracker);
                let stop_m = Arc::clone(maintenance_stop);
                let cancel_p = Arc::clone(prewarm_cancel);
                let _ = std::thread::Builder::new()
                    .name("tidecache-heal-complete".to_string())
                    .spawn(move || {
                        for rel in recent_touched_files {
                            if stop_m.load(Ordering::Relaxed) || cancel_p.load(Ordering::Relaxed) {
                                break;
                            }
                            if dt.is_dirty(&rel) {
                                continue;
                            }
                            let p = sr.join(&rel);
                            let logical = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                            if logical == 0 {
                                continue;
                            }
                            let phys = crate::placeholder::get_compressed_file_size(&p).unwrap_or(0);
                            if phys >= logical {
                                continue;
                            }
                            if let Err(e) = crate::placeholder::hydrate_placeholder_whole(&p) {
                                crate::tc_debug!(
                                    "HEAL",
                                    "post-crash background completion skipped {}: {:#}",
                                    rel,
                                    e
                                );
                            } else {
                                crate::tc_info!("HEAL", "post-crash completed 100% hydration: {}", rel);
                            }
                        }
                    });
            }
            format!("promoted WholeOnly ({}, {})", rule.game_root, rule.ext)
        }
        AttributionDecision::AutoPassthrough { entry, newly_added } => {
            crate::tc_warn!(
                "HEAL",
                "oversized-file safety valve triggered for {} ({} = {} B > 20% quota, new={}): migrating to reversible Passthrough Directory",
                entry.dir,
                entry.trigger_file,
                entry.trigger_file_size,
                newly_added
            );
            let ok = crate::entry::ensure_single_passthrough_junction(
                cold_store,
                sync_root,
                &entry.dir,
                false,
            );
            format!(
                "auto-passthrough {} (junction_applied={})",
                entry.dir, ok
            )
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
    crate::tc_info!(
        "MOUNT",
        "starting rev={} sync_root={} cold_store={} workers={} level={} log_file={}",
        BUILD_REV,
        sync_root.display(),
        cold_store.display(),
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
    let tbw = Arc::new(TbwCounter::new(effective_tbw_state_file.clone()));
    if tbw.today_written() > 0 {
        crate::tc_info!(
            "TBW",
            "restored today's cumulative writes: {:.2} MiB",
            tbw.today_written() as f64 / (1024.0 * 1024.0),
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
    let fault_healing_state_file = if args.enable_file_logging {
        Some(default_fault_healing_state_file(&sync_root))
    } else {
        None
    };
    let mut managed_roots = vec![sync_root.clone(), cold_store.clone()];
    if let Some(ref ep) = cfg.mount.entry_path {
        managed_roots.push(ep.clone());
    }
    let fault_healing = FaultHealingEngine::new(
        fault_healing_state_file,
        managed_roots,
        evict_cfg.max_cache_bytes,
    );
    let maintenance_stop = Arc::new(AtomicBool::new(false));
    let prewarm_cancel = Arc::new(AtomicBool::new(false));

    let ctx = CallbackContext::new(
        cold_store.clone(),
        effective_workers,
        effective_ram_cache_mb,
        dirty_tracker.clone(),
        access_tracker.clone(),
        tbw.clone(),
        args.verbose,
    );
    ctx.fetch_engine.set_cold_health_cb(cold_health_cb);
    ctx.fetch_engine.set_fault_healing(Arc::clone(&fault_healing));
    let fetch_engine_ref = Arc::clone(&ctx.fetch_engine);
    let conn = SyncConnection::connect(&sync_root, ctx)?;

    let mut event_log_monitor = {
        let fh = Arc::clone(&fault_healing);
        let cs = cold_store.clone();
        let sr = sync_root.clone();
        let dt = Arc::clone(&dirty_tracker);
        let pc = Arc::clone(&prewarm_cancel);
        let ms = Arc::clone(&maintenance_stop);
        EventLogMonitor::start(Arc::new(move |ev| {
            if let Some(dec) = fh.handle_crash_event(ev) {
                let _ = apply_crash_decision(dec, &cs, &sr, &dt, &pc, &ms);
            }
        }))
    };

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
        let ctrl = EntryController::new(
            ep.clone(),
            cold_store.clone(),
            sync_root.clone(),
            cfg.entry.clone(),
            Arc::clone(&dirty_tracker),
            Arc::clone(&fetch_engine_ref),
            Arc::clone(&metrics),
            wb_service.as_ref().map(|w| w.flush_handle()),
        );
        dirty_tracker.set_cold_mode_flag(ctrl.defer_cold_watcher_flag());
        fetch_engine_ref.set_cold_mode_flag(ctrl.defer_cold_watcher_flag());
        let ec_stale = Arc::clone(&ctrl);
        dirty_tracker.set_stale_cold_skip_cb(Arc::new(move |rel_path| {
            ec_stale.record_cold_events(vec![(rel_path.to_string(), false)], false);
        }));
        ctrl.init_on_startup()?;
        Some(ctrl)
    } else {
        None
    };

    let write_alert_state = if args.enable_file_logging {
        Some(crate::write_alert::default_write_alert_state_file())
    } else {
        None
    };
    let write_alert = Arc::new(crate::write_alert::WriteAlertTracker::new(write_alert_state));
    {
        let wa_cb = Arc::clone(&write_alert);
        dirty_tracker.set_writeback_flushed_cb(Arc::new(move |rel_path, delta_bytes| {
            wa_cb.record_hot_write(rel_path, delta_bytes);
        }));
    }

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
        let passthrough_hook: Option<Arc<dyn crate::reconcile::PassthroughIntercept>> =
            entry_controller
                .as_ref()
                .map(|c| Arc::clone(c) as Arc<dyn crate::reconcile::PassthroughIntercept>);
        match ColdStoreWatcher::start_with_defer_and_passthrough(
            cold_store.clone(),
            sync_root.clone(),
            dirty_tracker.clone(),
            Some(on_change),
            Some(on_overflow),
            Some(Arc::clone(&access_tracker)),
            defer_flag,
            on_cold_events,
            passthrough_hook,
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
        config_file: args.config_path.as_ref().map(|p| p.display().to_string()),
        evict_cfg: evict_cfg.clone(),
        runtime_cfg,
        fetch_engine: Arc::clone(&fetch_engine_ref),
        dirty_tracker: dirty_tracker.clone(),
        access_tracker: access_tracker.clone(),
        tbw: tbw.clone(),
        metrics: Arc::clone(&metrics),
        entry_controller: entry_controller.clone(),
        write_alert: Arc::clone(&write_alert),
        fault_healing: Arc::clone(&fault_healing),
        prewarm_cancel: Arc::clone(&prewarm_cancel),
        maintenance_stop: Arc::clone(&maintenance_stop),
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

    if let Some(ref ec) = entry_controller {
        let fe_cb = Arc::clone(&fetch_engine_ref);
        let dt_cb = Arc::clone(&dirty_tracker);
        let at_cb = Arc::clone(&access_tracker);
        let fh_cb = Arc::clone(&fault_healing);
        let sr_cb = sync_root.clone();
        let pc_cb = Arc::clone(&prewarm_cancel);
        let ms_cb = Arc::clone(&maintenance_stop);
        let m_cb = Arc::clone(&metrics);
        let hot_base = Arc::new(std::sync::Mutex::new(None::<HotRoundBaseline>));
        ec.set_transition_callback(Arc::new(move |from, to, trigger, elapsed_ms| {
            let fstats = fe_cb.stats();
            let cur = HotRoundBaseline {
                entered_at_ms: unix_now_ms(),
                requests: fstats.total_requests.load(Ordering::Relaxed),
                req_bytes: fstats.requested_bytes.load(Ordering::Relaxed),
                xfer_bytes: fstats.bytes_transferred.load(Ordering::Relaxed),
                whole_files: fstats.whole_hydrated_files.load(Ordering::Relaxed),
                whole_bytes: fstats.whole_hydrated_bytes.load(Ordering::Relaxed),
                ram_cache_hits: fstats.ram_cache_hits.load(Ordering::Relaxed),
                wb_completed: dt_cb.writebacks_completed.load(Ordering::Relaxed),
                fetch_errors: fstats.errors.load(Ordering::Relaxed),
            };
            let mut guard = hot_base.lock().unwrap_or_else(|e| e.into_inner());
            if from == crate::entry::EntryMode::Cold && to == crate::entry::EntryMode::Hot {
                *guard = Some(cur);
                pc_cb.store(false, Ordering::SeqCst);
                if fh_cb.has_rules() {
                    let snap = at_cb.snapshot();
                    let mut cands: Vec<(bool, u32, Instant, String, u64)> = snap
                        .into_values()
                        .filter(|e| fh_cb.is_whole_only(&e.rel_orig))
                        .map(|e| {
                            (
                                e.tier == QueueTier::Main,
                                e.freq,
                                e.last_access,
                                e.rel_orig,
                                e.file_size,
                            )
                        })
                        .collect();
                    cands.sort_by(|a, b| {
                        b.0.cmp(&a.0)
                            .then_with(|| b.1.cmp(&a.1))
                            .then_with(|| b.2.cmp(&a.2))
                    });
                    if !cands.is_empty() {
                        let sr = sr_cb.clone();
                        let dt = Arc::clone(&dt_cb);
                        let pc = Arc::clone(&pc_cb);
                        let ms = Arc::clone(&ms_cb);
                        let m = Arc::clone(&m_cb);
                        let _ = std::thread::Builder::new()
                            .name("tidecache-prewarm".to_string())
                            .spawn(move || {
                                let mut warmed = 0usize;
                                for (_, _, _, rel, expected_sz) in cands {
                                    if pc.load(Ordering::Relaxed)
                                        || ms.load(Ordering::Relaxed)
                                        || m.evict_running.load(Ordering::Relaxed)
                                        || crate::eviction::is_volume_critically_low(&sr)
                                    {
                                        break;
                                    }
                                    if dt.is_dirty(&rel) {
                                        continue;
                                    }
                                    let p = sr.join(&rel);
                                    let logical = std::fs::metadata(&p)
                                        .map(|md| md.len())
                                        .unwrap_or(expected_sz);
                                    if logical == 0 {
                                        continue;
                                    }
                                    let phys =
                                        crate::placeholder::get_compressed_file_size(&p).unwrap_or(0);
                                    if phys >= logical {
                                        continue;
                                    }
                                    if crate::placeholder::hydrate_placeholder_whole(&p).is_ok() {
                                        warmed += 1;
                                    }
                                }
                                if warmed > 0 {
                                    crate::tc_info!(
                                        "HEAL",
                                        "lobby background pre-warm completed {} WholeOnly file(s)",
                                        warmed
                                    );
                                }
                            });
                    }
                }
            } else if from == crate::entry::EntryMode::Hot && to == crate::entry::EntryMode::Cold {
                pc_cb.store(true, Ordering::SeqCst);
                if let Some(base) = guard.take() {
                    let dur_secs = cur.entered_at_ms.saturating_sub(base.entered_at_ms) / 1000;
                    let d_req = cur.requests.saturating_sub(base.requests);
                    let d_req_b = cur.req_bytes.saturating_sub(base.req_bytes);
                    let d_xfer_b = cur.xfer_bytes.saturating_sub(base.xfer_bytes);
                    let d_whole_f = cur.whole_files.saturating_sub(base.whole_files);
                    let d_whole_b = cur.whole_bytes.saturating_sub(base.whole_bytes);
                    let d_ram_hits = cur.ram_cache_hits.saturating_sub(base.ram_cache_hits);
                    crate::tc_info!(
                        "ENTRY",
                        "hot round summary: dur={}s trigger={} switch_ms={} req={} req_bytes={} xfer_bytes={} whole_files={} whole_bytes={} ram_hits={} wb={} err={}",
                        dur_secs,
                        trigger,
                        elapsed_ms,
                        d_req,
                        d_req_b,
                        d_xfer_b,
                        d_whole_f,
                        d_whole_b,
                        d_ram_hits,
                        cur.wb_completed.saturating_sub(base.wb_completed),
                        cur.fetch_errors.saturating_sub(base.fetch_errors)
                    );
                }
            }
        }));
    }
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
    let mut last_tbw_persist = Instant::now();
    let mut last_tbw_persisted_bytes = tbw.today_written();
    let mut last_evict_hydrated_bytes = 0u64;
    let mut last_churn_count = 0u64;
    let mut churn_residency_mult = 1u64;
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
                let ec_opt = entry_controller.as_ref().map(Arc::clone);
                reconcile_handle = std::thread::Builder::new()
                    .name("tidecache-reconcile".to_string())
                    .spawn(move || {
                        let inv_fn = || fe.invalidate_handles();
                        let rules_snap = ec_opt
                            .as_ref()
                            .map(|ec| ec.passthrough_rules_snapshot());
                        let pt_ref: Option<&dyn crate::reconcile::PassthroughIntercept> =
                            match (&ec_opt, &rules_snap) {
                                (Some(ec), Some(rs)) if rs.has_globs() => {
                                    Some(ec.as_ref() as &dyn crate::reconcile::PassthroughIntercept)
                                }
                                _ => None,
                            };
                        let res = reconcile_cold_to_sync_with_passthrough(
                            &cs,
                            &sr,
                            Some(&dt),
                            Some(&inv_fn),
                            Some(&stop_f),
                            4,
                            pt_ref,
                        );
                        let was_cancelled = stop_f.load(Ordering::Relaxed);
                        if !was_cancelled {
                            match &res {
                                Ok(st) => {
                                    m.set_last_reconcile(ReconcileSummary::from_stats(st));
                                    if st.errors_skipped == 0 {
                                        m.record_cold_io_ok();
                                        if let (Some(ec), Some(rs)) = (&ec_opt, &rules_snap) {
                                            if let Some(hash) = rs.patterns_hash() {
                                                ec.commit_passthrough_cache_snapshot(
                                                    hash,
                                                    &st.passthrough_matched_dirs,
                                                );
                                            }
                                        }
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
                let stop_f = Arc::clone(&maintenance_stop);
                let fh_ev = Arc::clone(&fault_healing);
                let pc_ev = Arc::clone(&prewarm_cancel);
                let verbose_flag = args.verbose;

                evict_handle = std::thread::Builder::new()
                    .name("tidecache-evict".to_string())
                    .spawn(move || {
                        if crate::eviction::is_volume_critically_low(&sr) {
                            pc_ev.store(true, Ordering::SeqCst);
                        }
                        let whole_check = |rel: &str| fh_ev.is_whole_only(rel);
                        let res = run_eviction_cycle_with_whole_only(
                            &sr,
                            &effective_evict_cfg,
                            &at,
                            &dt,
                            verbose_flag,
                            Some(&stop_f),
                            Some(&whole_check),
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
                            if evict_trig_path.is_some() {
                                if let Some(ref hf_path) = hf {
                                    let _ = at.save_to_file(hf_path);
                                }
                            }
                        }
                        if let Some(trig) = evict_trig_path {
                            let done_path = trig.with_extension("done");
                            let fstats = fe_bg.stats();
                            let whole_files = fstats.whole_hydrated_files.load(Ordering::Relaxed);
                            let whole_bytes = fstats.whole_hydrated_bytes.load(Ordering::Relaxed);
                            let ghost_hits = at.ghost_hits.load(Ordering::Relaxed);
                            let msg = match &res {
                                Ok(st) => format!(
                                    "OK triggered={} before={} after={} evicted={} region_evicted={} reclaimed={} dirty={} residency={} small_skip={} active_boosts={} tbw_written={} whole_files={} whole_bytes={} ghost_hits={}",
                                    st.triggered,
                                    st.total_physical_before,
                                    st.total_physical_after,
                                    st.evicted_files,
                                    st.region_evicted,
                                    st.bytes_reclaimed,
                                    st.skipped_dirty,
                                    st.skipped_residency,
                                    st.skipped_small_resident,
                                    st.active_boosts,
                                    tbw_bg.today_written(),
                                    whole_files,
                                    whole_bytes,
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
                            } else if st.triggered || st.active_boosts > 0 {
                                crate::tc_log_dedup!(
                                    crate::logging::LogLevel::Info,
                                    "EVICT",
                                    "evict_skipped",
                                    "no files evicted: triggered={} before={} B dirty={} residency={} small_skip={} active_boosts={}",
                                    st.triggered,
                                    st.total_physical_before,
                                    st.skipped_dirty,
                                    st.skipped_residency,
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
    prewarm_cancel.store(true, Ordering::SeqCst);
    event_log_monitor.stop();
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
    write_alert.flush_persist();
    if let Some(ref hf) = effective_heat_state_file {
        let _ = access_tracker.save_to_file(hf);
    }
    let summary = conn.context().fetch_engine.stats().summary();
    conn.disconnect()?;
    let line = format!(
        "Disconnected Sync Root cleanly: {} | {} | wb={} ren={} del={} | tbw_today={} B | ghost_hits={} churn={}",
        sync_root.display(),
        summary,
        dirty_tracker.writebacks_completed.load(Ordering::Relaxed),
        dirty_tracker.renames_propagated.load(Ordering::Relaxed),
        dirty_tracker.deletes_propagated.load(Ordering::Relaxed),
        tbw.today_written(),
        access_tracker.ghost_hits.load(Ordering::Relaxed),
        access_tracker.rehydration_churn.load(Ordering::Relaxed),
    );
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
        || s.fetch_errors > 0
        || s.wb_errors > 0
    {
        TrayHealthColor::Red
    } else if s.dirty_pending > 0 || s.reconcile_running || s.evict_running {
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

        assert!(!BUILD_REV.is_empty());
    }
}
