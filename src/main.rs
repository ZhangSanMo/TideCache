mod bench;
mod callback;
mod eviction;
mod fetch_engine;
mod phase1_test;
mod phase2_test;
mod phase4_test;
mod phase5_test;
mod phase6_test;
mod phase7_test;
mod placeholder;
mod poc;
mod reconcile;
mod rules;
mod sync_root;
mod tbw;
mod writeback;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::bench::run_bench;
use crate::callback::CallbackContext;
use crate::eviction::{run_eviction_cycle, AccessTracker, EvictionConfig};
use crate::fetch_engine::DEFAULT_RANDOM_ALIGN_KB;
use crate::phase1_test::run_phase1_test;
use crate::phase2_test::run_phase2_test;
use crate::phase4_test::run_phase4_test;
use crate::phase5_test::run_phase5_test;
use crate::phase6_test::run_phase6_test;
use crate::phase7_test::run_phase7_test;
use crate::placeholder::{
    get_compressed_file_size, is_placeholder_in_sync, safe_dehydrate_placeholder, sync_placeholders,
};
use crate::poc::run_poc;
use crate::reconcile::reconcile_cold_to_sync;
use crate::rules::RuleEngine;
use crate::sync_root::{
    install_ctrl_handler, register_sync_root, unregister_sync_root, InstanceGuard, SyncConnection,
};
use crate::tbw::TbwBudget;
use crate::writeback::{DirtyTracker, WritebackService};

#[derive(Parser)]
#[command(name = "tidecache", version, about = "TideCache Windows Cloud Files SSD Tiering Engine")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    Register {
        #[arg(long)]
        sync_root: PathBuf,
    },
    Unregister {
        #[arg(long)]
        sync_root: PathBuf,
    },
    SyncPlaceholders {
        #[arg(long)]
        cold_store: PathBuf,
        #[arg(long)]
        sync_root: PathBuf,
    },
    Reconcile {
        #[arg(long)]
        cold_store: PathBuf,
        #[arg(long)]
        sync_root: PathBuf,
    },
    Mount {
        #[arg(long)]
        cold_store: PathBuf,
        #[arg(long)]
        sync_root: PathBuf,
        #[arg(long, default_value_t = 4)]
        workers: usize,
        #[arg(long, default_value_t = DEFAULT_RANDOM_ALIGN_KB)]
        random_align_kb: u64,
        #[arg(long, default_value_t = false)]
        enable_writeback: bool,
        #[arg(long, default_value_t = 1500)]
        debounce_ms: u64,
        #[arg(long, default_value_t = false)]
        verbose: bool,
        #[arg(long)]
        stop_file: Option<PathBuf>,
        #[arg(long)]
        reconcile_trigger: Option<PathBuf>,
        #[arg(long, default_value_t = 0)]
        reconcile_interval_secs: u64,
        #[arg(long, default_value_t = 0)]
        max_cache_mb: u64,
        #[arg(long, default_value_t = 85)]
        high_watermark: u8,
        #[arg(long, default_value_t = 70)]
        low_watermark: u8,
        #[arg(long, default_value_t = 95)]
        emergency_watermark: u8,
        #[arg(long, default_value_t = 60)]
        min_residency_secs: u64,
        #[arg(long, default_value_t = 30)]
        never_cache_idle_secs: u64,
        #[arg(long, default_value_t = 1000)]
        freq_cooldown_ms: u64,
        #[arg(long, default_value_t = 0)]
        daily_tbw_budget_mb: u64,
        #[arg(long)]
        tbw_state_file: Option<PathBuf>,
        #[arg(long)]
        heat_state_file: Option<PathBuf>,
        /// Minimum interval between periodic HDD heat-state saves (default 1800s = 30 min)
        /// to avoid waking up a spun-down HDD on every eviction cycle.
        #[arg(long, default_value_t = 1800)]
        state_persist_interval_secs: u64,
        #[arg(long)]
        rules_file: Option<PathBuf>,
        #[arg(long)]
        evict_trigger: Option<PathBuf>,
        #[arg(long, default_value_t = 10)]
        evict_interval_secs: u64,
    },
    Dehydrate {
        #[arg(long)]
        path: PathBuf,
        #[arg(long, default_value_t = 0)]
        offset: i64,
        #[arg(long, default_value_t = -1)]
        length: i64,
    },
    Stat {
        #[arg(long)]
        path: PathBuf,
    },
    PocTest {
        #[arg(long, default_value = r"E:\TideCache\.sandbox_poc")]
        sandbox_dir: PathBuf,
        #[arg(long, default_value_t = 16)]
        size_mb: u64,
        #[arg(long, default_value_t = false)]
        keep_sandbox: bool,
    },
    Phase1Test {
        #[arg(long, default_value = r"E:\TideCache\.sandbox_poc")]
        sandbox_dir: PathBuf,
    },
    Phase2Test {
        #[arg(long, default_value = r"E:\TideCache\.sandbox_poc")]
        sandbox_dir: PathBuf,
    },
    Phase4Test {
        #[arg(long, default_value = r"E:\TideCache\.sandbox_poc")]
        sandbox_dir: PathBuf,
    },
    Phase5Test {
        #[arg(long, default_value = r"E:\TideCache\.sandbox_poc")]
        sandbox_dir: PathBuf,
    },
    Phase6Test {
        #[arg(long, default_value = r"E:\TideCache\.sandbox_poc")]
        sandbox_dir: PathBuf,
    },
    Phase7Test {
        #[arg(long, default_value = r"E:\TideCache\.sandbox_poc")]
        sandbox_dir: PathBuf,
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
        Commands::Register { sync_root } => {
            register_sync_root(&sync_root)?;
            println!("Registered Sync Root: {}", sync_root.display());
        }
        Commands::Unregister { sync_root } => {
            unregister_sync_root(&sync_root)?;
            println!("Unregistered Sync Root: {}", sync_root.display());
        }
        Commands::SyncPlaceholders {
            cold_store,
            sync_root,
        } => {
            let stats = sync_placeholders(&cold_store, &sync_root)?;
            println!(
                "Synced placeholders: {} dirs, {} files",
                stats.dirs_created, stats.files_created
            );
        }
        Commands::Reconcile {
            cold_store,
            sync_root,
        } => {
            let stats = reconcile_cold_to_sync(&cold_store, &sync_root, None, None)?;
            println!("Reconcile complete: {:?}", stats);
        }
        Commands::Mount {
            cold_store,
            sync_root,
            workers,
            random_align_kb,
            enable_writeback,
            debounce_ms,
            verbose,
            stop_file,
            reconcile_trigger,
            reconcile_interval_secs,
            max_cache_mb,
            high_watermark,
            low_watermark,
            emergency_watermark,
            min_residency_secs,
            never_cache_idle_secs,
            freq_cooldown_ms,
            daily_tbw_budget_mb,
            tbw_state_file,
            heat_state_file,
            state_persist_interval_secs,
            rules_file,
            evict_trigger,
            evict_interval_secs,
        } => {
            let _instance_guard = InstanceGuard::acquire(&sync_root)?;
            let ctrl_shutdown = install_ctrl_handler();

            let dirty_tracker = DirtyTracker::new();
            let access_tracker = Arc::new(AccessTracker::new(freq_cooldown_ms));
            if let Some(ref hf) = heat_state_file {
                let loaded = access_tracker.load_from_file(hf);
                if verbose && loaded > 0 {
                    eprintln!(
                        "[TideCache][HEAT] Restored {} tracked entries from {}",
                        loaded,
                        hf.display()
                    );
                }
            }
            let rules = Arc::new(match rules_file {
                Some(ref p) => RuleEngine::from_toml_file(p)?,
                None => RuleEngine::empty(),
            });
            let tbw = Arc::new(TbwBudget::new(
                daily_tbw_budget_mb.saturating_mul(1024 * 1024),
                tbw_state_file,
            ));
            let evict_cfg = EvictionConfig {
                max_cache_bytes: max_cache_mb.saturating_mul(1024 * 1024),
                high_watermark_pct: high_watermark,
                low_watermark_pct: low_watermark,
                min_residency_secs,
                never_cache_idle_secs,
                emergency_watermark_pct: emergency_watermark,
            };

            let ctx = CallbackContext::new(
                cold_store.clone(),
                workers,
                random_align_kb,
                dirty_tracker.clone(),
                access_tracker.clone(),
                rules.clone(),
                tbw.clone(),
                verbose,
            );
            let fetch_engine_ref = Arc::clone(&ctx.fetch_engine);
            let conn = SyncConnection::connect(&sync_root, ctx)?;

            let mut wb_service = if enable_writeback {
                let fe_inv = Arc::clone(&fetch_engine_ref);
                let on_change: Arc<dyn Fn() + Send + Sync> =
                    Arc::new(move || fe_inv.invalidate_handles());
                Some(WritebackService::start(
                    sync_root.clone(),
                    cold_store.clone(),
                    dirty_tracker.clone(),
                    debounce_ms,
                    verbose,
                    Some(on_change),
                )?)
            } else {
                None
            };

            println!("Mounted Sync Root: {}", sync_root.display());
            let mut last_reconcile = Instant::now();
            let mut last_evict = Instant::now();
            let mut last_full_scan = Instant::now();
            let mut last_heat_persist = Instant::now();
            let mut last_evict_hydrated_bytes = 0u64;

            loop {
                if ctrl_shutdown.load(Ordering::SeqCst) {
                    break;
                }
                if let Some(ref sf) = stop_file {
                    if sf.exists() {
                        break;
                    }
                }
                let trigger_fired = reconcile_trigger.as_ref().map(|p| p.exists()).unwrap_or(false);
                let interval_fired = reconcile_interval_secs > 0
                    && last_reconcile.elapsed() >= Duration::from_secs(reconcile_interval_secs);

                if trigger_fired || interval_fired {
                    last_reconcile = Instant::now();
                    let inv_fn = || fetch_engine_ref.invalidate_handles();
                    let res = reconcile_cold_to_sync(
                        &cold_store,
                        &sync_root,
                        Some(&dirty_tracker),
                        Some(&inv_fn),
                    );
                    if let Some(ref trig) = reconcile_trigger {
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
                    if verbose {
                        match res {
                            Ok(st) => eprintln!("[TideCache][RECONCILE] {:?}", st),
                            Err(e) => eprintln!("[TideCache][RECONCILE][ERROR] {:#}", e),
                        }
                    }
                }

                let evict_trig_fired = evict_trigger.as_ref().map(|p| p.exists()).unwrap_or(false);
                let evict_int_due = (evict_cfg.is_enabled() || evict_cfg.never_cache_idle_secs > 0)
                    && evict_interval_secs > 0
                    && last_evict.elapsed() >= Duration::from_secs(evict_interval_secs);

                // Delta-gated eviction scan: skip periodic directory crawls when zero new bytes
                // were hydrated since last scan and no NeverCache file has gone idle (with a 5-min safety rescan).
                let cur_session_hydrated = tbw.session_written();
                let should_run_periodic = evict_int_due
                    && (cur_session_hydrated != last_evict_hydrated_bytes
                        || access_tracker.has_idle_never_cache(&rules, evict_cfg.never_cache_idle_secs)
                        || last_full_scan.elapsed() >= Duration::from_secs(300));

                if evict_trig_fired || should_run_periodic {
                    last_evict = Instant::now();
                    last_full_scan = Instant::now();
                    last_evict_hydrated_bytes = cur_session_hydrated;

                    let tbw_level = tbw.level();
                    let res = run_eviction_cycle(
                        &sync_root,
                        &evict_cfg,
                        &access_tracker,
                        &dirty_tracker,
                        &rules,
                        tbw_level,
                        verbose,
                    );
                    if let Ok(ref st) = res {
                        // HDD spin-up protection: only persist heat state on explicit trigger
                        // or after state_persist_interval_secs (default 30 min), never waking
                        // a spun-down HDD on every periodic eviction tick.
                        let persist_due = evict_trig_fired
                            || (state_persist_interval_secs > 0
                                && last_heat_persist.elapsed()
                                    >= Duration::from_secs(state_persist_interval_secs));
                        if (st.evicted_files > 0 || st.region_evicted > 0)
                            && persist_due
                            && heat_state_file.is_some()
                        {
                            if let Some(ref hf) = heat_state_file {
                                let _ = access_tracker.save_to_file(hf);
                                last_heat_persist = Instant::now();
                            }
                        }
                    }
                    if let Some(ref trig) = evict_trigger {
                        if evict_trig_fired {
                            let _ = std::fs::remove_file(trig);
                            let done_path = trig.with_extension("done");
                            let fstats = conn.context().fetch_engine.stats();
                            let seq_coal = fstats.seq_coalesced.load(Ordering::Relaxed);
                            let waf = fstats.waf();
                            let ghost_hits = access_tracker.ghost_hits.load(Ordering::Relaxed);
                            let msg = match &res {
                                Ok(st) => format!(
                                    "OK triggered={} before={} after={} evicted={} region_evicted={} nc_idle_evicted={} reclaimed={} pinned={} dirty={} residency={} tbw_frozen={} small_skip={} seq_coalesced={} tbw_written={} tbw_exceeded={} tbw_level={} waf={:.2} ghost_hits={}",
                                    st.triggered,
                                    st.total_physical_before,
                                    st.total_physical_after,
                                    st.evicted_files,
                                    st.region_evicted,
                                    st.nc_idle_evicted,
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
                    if verbose {
                        if let Ok(st) = res {
                            if st.triggered || st.nc_idle_evicted > 0 {
                                eprintln!("[TideCache][EVICT] {:?}", st);
                            }
                        }
                    }
                } else if evict_int_due {
                    last_evict = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(100));
            }

            // Drain fetch engine & flush all remaining dirty writebacks before disconnecting
            conn.context().fetch_engine.shutdown();
            if let Some(ref mut wb) = wb_service {
                wb.stop();
            }
            tbw.persist();
            if let Some(ref hf) = heat_state_file {
                let _ = access_tracker.save_to_file(hf);
            }
            let summary = conn.context().fetch_engine.stats().summary();
            conn.disconnect()?;
            println!(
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
        }
        Commands::Dehydrate {
            path,
            offset,
            length,
        } => {
            safe_dehydrate_placeholder(&path, offset, length, None, None)?;
            let phys = get_compressed_file_size(&path)?;
            println!("Dehydrated {}. Physical size now: {} B", path.display(), phys);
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
        Commands::PocTest {
            sandbox_dir,
            size_mb,
            keep_sandbox,
        } => {
            run_poc(&sandbox_dir, size_mb, keep_sandbox)?;
        }
        Commands::Phase1Test { sandbox_dir } => {
            run_phase1_test(&sandbox_dir)?;
        }
        Commands::Phase2Test { sandbox_dir } => {
            run_phase2_test(&sandbox_dir)?;
        }
        Commands::Phase4Test { sandbox_dir } => {
            run_phase4_test(&sandbox_dir)?;
        }
        Commands::Phase5Test { sandbox_dir } => {
            run_phase5_test(&sandbox_dir)?;
        }
        Commands::Phase6Test { sandbox_dir } => {
            run_phase6_test(&sandbox_dir)?;
        }
        Commands::Phase7Test { sandbox_dir } => {
            run_phase7_test(&sandbox_dir)?;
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
