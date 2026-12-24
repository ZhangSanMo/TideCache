use anyhow::Result;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::callback::CallbackContext;
use crate::config::TideConfig;
use crate::eviction::{run_eviction_cycle, AccessTracker, EvictionConfig};
use crate::ipc::{IpcServer, RulesSummary, RuntimeConfigSummary, StatusProvider, StatusSnapshot};
use crate::logging::{resolve_log_file, unix_now_ms, LogLevel, LoggerConfig};
use crate::metrics::{ColdStoreHealth, EvictionSummary, ReconcileSummary, RuntimeMetrics};
use crate::reconcile::reconcile_cold_to_sync;
use crate::rules::{RuleEngine, SharedRules};
use crate::sync_root::{InstanceGuard, SyncConnection};
use crate::tbw::TbwBudget;
use crate::writeback::{DirtyTracker, WritebackService};

pub struct ReadyHandle {
    pub sync_root: PathBuf,
    pub cold_store: PathBuf,
    pub log_dir: Option<PathBuf>,
    pub discovery_port: u16,
    pub discovery_token: String,
    pub discovery_path: PathBuf,
    pub metrics: Arc<RuntimeMetrics>,
    pub status_provider: Arc<dyn StatusProvider>,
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
            fetch_align_pad_bytes: fstats.align_pad_bytes.load(Ordering::Relaxed),
            fetch_readahead_bytes: fstats.readahead_bytes.load(Ordering::Relaxed),
            fetch_speculative_confirmed_bytes: fstats
                .speculative_confirmed_bytes
                .load(Ordering::Relaxed),
            fetch_raw_ratio: fstats.raw_ratio(),
            fetch_overlap_bytes: fstats.overlap_retransfer_bytes.load(Ordering::Relaxed),
            fetch_optional_hint_requests: fstats.optional_hint_requests.load(Ordering::Relaxed),
            fetch_optional_hint_bytes: fstats.optional_hint_bytes.load(Ordering::Relaxed),
            fetch_size_buckets: fstats.size_buckets(),
            top_fetch_paths: self.fetch_engine.top_fetch_paths(10),
            top_fetch_processes: self.fetch_engine.top_fetch_processes(10),
            runtime_config: Some(self.runtime_cfg.clone()),
            log_level: crate::logging::current_global_level().as_str().to_lowercase(),
            profile: self.profile.clone(),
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
    let profile_str = cfg.protection_profile().as_str().to_string();
    crate::tc_info!(
        "MOUNT",
        "starting sync_root={} cold_store={} profile={} workers={} level={} log_file={}",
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
    if let Some(ref hf) = cfg.cache.heat_state_file {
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

    let ctx = CallbackContext::new(
        cold_store.clone(),
        effective_workers,
        cfg.mount.random_align_kb,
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
        let on_change: Arc<dyn Fn() + Send + Sync> = Arc::new(move || fe_inv.invalidate_handles());
        Some(WritebackService::start(
            sync_root.clone(),
            cold_store.clone(),
            dirty_tracker.clone(),
            cfg.writeback.debounce_ms,
            args.verbose,
            Some(on_change),
        )?)
    } else {
        None
    };

    let runtime_cfg = RuntimeConfigSummary {
        workers: effective_workers,
        random_align_kb: cfg.mount.random_align_kb,
        debounce_ms: cfg.writeback.debounce_ms,
        min_residency_secs: cfg.cache.min_residency_secs,
        reconcile_interval_secs: cfg.reconcile.interval_secs,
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
    });
    let ipc_server = IpcServer::start(
        sync_root.clone(),
        cold_store.clone(),
        Arc::clone(&metrics),
        Some(Arc::clone(&logger)),
        Arc::clone(&status_provider),
        true,
    )?;
    let disc_path = crate::ipc::discovery_path_for(&sync_root);
    crate::tc_info!("IPC", "listening on http://127.0.0.1:{}", ipc_server.discovery.port);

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
        });
    }

    let mut last_reconcile = Instant::now();
    let mut last_evict = Instant::now();
    let mut last_full_scan = Instant::now();
    let mut last_heat_persist = Instant::now();
    let mut last_tbw_persist = Instant::now();
    let mut last_tbw_persisted_bytes = tbw.today_written();
    let mut last_ts_sample = Instant::now();
    let mut last_evict_hydrated_bytes = 0u64;
    let mut last_churn_count = 0u64;
    let mut churn_residency_mult = 1u64;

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

        if metrics.pending_reload_rules.swap(false, Ordering::SeqCst) {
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
            last_reconcile = Instant::now();
            metrics.reconcile_running.store(true, Ordering::SeqCst);
            let inv_fn = || fetch_engine_ref.invalidate_handles();
            let res = reconcile_cold_to_sync(
                &cold_store,
                &sync_root,
                Some(&dirty_tracker),
                Some(&inv_fn),
            );
            metrics.reconcile_running.store(false, Ordering::SeqCst);
            match &res {
                Ok(st) => {
                    metrics.set_last_reconcile(ReconcileSummary::from_stats(st));
                    if st.errors_skipped == 0 {
                        metrics.record_cold_io_ok();
                    } else {
                        metrics.record_cold_io_err(
                            None,
                            format!("reconcile skipped {} error(s)", st.errors_skipped),
                        );
                    }
                }
                Err(e) => {
                    let os_code = e
                        .downcast_ref::<std::io::Error>()
                        .and_then(|ioe| ioe.raw_os_error());
                    metrics.record_cold_io_err(os_code, format!("{:#}", e));
                }
            }
            if let Some(ref trig) = args.reconcile_trigger {
                if trigger_fired {
                    let _ = std::fs::remove_file(trig);
                    let done_path = trig.with_extension("done");
                    let msg = match &res {
                        Ok(st) => format!(
                            "OK dirs={} added={} updated={} deleted={} conflicts={} errors_skipped={}",
                            st.dirs_added,
                            st.files_added,
                            st.files_updated,
                            st.files_deleted,
                            st.conflicts_preserved,
                            st.errors_skipped,
                        ),
                        Err(e) => format!("ERR {:#}", e),
                    };
                    let _ = std::fs::write(done_path, msg);
                }
            }
            match res {
                Ok(st) => {
                    if st.dirs_added > 0
                        || st.files_added > 0
                        || st.files_updated > 0
                        || st.files_deleted > 0
                        || st.conflicts_preserved > 0
                        || st.errors_skipped > 0
                    {
                        crate::tc_info!(
                            "RECONCILE",
                            "dirs={} added={} updated={} deleted={} conflicts={} errors_skipped={}",
                            st.dirs_added,
                            st.files_added,
                            st.files_updated,
                            st.files_deleted,
                            st.conflicts_preserved,
                            st.errors_skipped
                        );
                    }
                }
                Err(e) => crate::tc_error!("RECONCILE", "{:#}", e),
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
        let should_run_periodic = burst_due
            || (evict_int_due
                && (hydrated_delta > 0 || last_full_scan.elapsed() >= Duration::from_secs(300)));

        if ipc_evict || evict_trig_fired || should_run_periodic {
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

            let tbw_level = tbw.level();
            metrics.evict_running.store(true, Ordering::SeqCst);
            let res = run_eviction_cycle(
                &sync_root,
                &effective_evict_cfg,
                &access_tracker,
                &dirty_tracker,
                &rules_snap,
                tbw_level,
                args.verbose,
            );
            metrics.evict_running.store(false, Ordering::SeqCst);
            if let Ok(ref st) = res {
                metrics.record_scan_baseline(st.total_physical_after, cur_session_hydrated);
                if let Some(ref cbf) = cache_baseline_file {
                    crate::metrics::save_cache_baseline(
                        cbf,
                        st.total_physical_after,
                        metrics.last_scan_ts_ms(),
                    );
                }
                metrics.set_last_evict(EvictionSummary::from_stats(st));
                let persist_due = evict_trig_fired
                    || (cfg.cache.state_persist_interval_secs > 0
                        && last_heat_persist.elapsed()
                            >= Duration::from_secs(cfg.cache.state_persist_interval_secs));
                if (st.evicted_files > 0 || st.region_evicted > 0)
                    && persist_due
                    && cfg.cache.heat_state_file.is_some()
                {
                    if let Some(ref hf) = cfg.cache.heat_state_file {
                        let _ = access_tracker.save_to_file(hf);
                        last_heat_persist = Instant::now();
                    }
                }
            }
            if let Some(ref trig) = args.evict_trigger {
                if evict_trig_fired {
                    let _ = std::fs::remove_file(trig);
                    let done_path = trig.with_extension("done");
                    let fstats = conn.context().fetch_engine.stats();
                    let seq_coal = fstats.seq_coalesced.load(Ordering::Relaxed);
                    let waf = fstats.waf();
                    let ghost_hits = access_tracker.ghost_hits.load(Ordering::Relaxed);
                    let msg = match &res {
                        Ok(st) => format!(
                            "OK triggered={} before={} after={} evicted={} region_evicted={} reclaimed={} pinned={} dirty={} residency={} tbw_frozen={} small_skip={} seq_coalesced={} tbw_written={} tbw_exceeded={} tbw_level={} waf={:.2} ghost_hits={}",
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
                            seq_coal,
                            tbw.today_written(),
                            tbw.is_budget_exceeded(),
                            tbw.level().as_str(),
                            waf,
                            ghost_hits,
                        ),
                        Err(e) => format!("ERR {:#}", e),
                    };
                    let _ = std::fs::write(done_path, msg);
                }
            }
            if let Ok(st) = res {
                if st.evicted_files > 0 || st.region_evicted > 0 {
                    crate::tc_info!(
                        "EVICT",
                        "triggered={} before={} after={} evicted={} region={} reclaimed={} B",
                        st.triggered,
                        st.total_physical_before,
                        st.total_physical_after,
                        st.evicted_files,
                        st.region_evicted,
                        st.bytes_reclaimed
                    );
                } else if st.triggered {
                    crate::tc_debug!("EVICT", "{:?}", st);
                }
            }
        } else if evict_int_due {
            last_evict = Instant::now();
        }

        std::thread::sleep(Duration::from_millis(100));
    }

    // Unified graceful drain path
    ipc_server.stop();
    conn.context().fetch_engine.shutdown();
    if let Some(ref mut wb) = wb_service {
        wb.stop();
    }
    tbw.persist();
    if let Some(ref hf) = cfg.cache.heat_state_file {
        let _ = access_tracker.save_to_file(hf);
    }
    let summary = conn.context().fetch_engine.stats().summary();
    conn.disconnect()?;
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
