mod bench;
mod callback;
mod eviction;
mod fetch_engine;
mod phase1_test;
mod phase2_test;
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
use std::time::Duration;

use crate::bench::run_bench;
use crate::callback::CallbackContext;
use crate::eviction::{run_eviction_cycle, AccessTracker, EvictionConfig};
use crate::phase1_test::run_phase1_test;
use crate::phase2_test::run_phase2_test;
use crate::placeholder::{
    get_compressed_file_size, is_placeholder_in_sync, safe_dehydrate_placeholder, sync_placeholders,
};
use crate::poc::run_poc;
use crate::reconcile::reconcile_cold_to_sync;
use crate::rules::RuleEngine;
use crate::sync_root::{register_sync_root, unregister_sync_root, SyncConnection};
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
        #[arg(long, default_value_t = 60)]
        min_residency_secs: u64,
        #[arg(long, default_value_t = 1000)]
        freq_cooldown_ms: u64,
        #[arg(long, default_value_t = 0)]
        daily_tbw_budget_mb: u64,
        #[arg(long)]
        tbw_state_file: Option<PathBuf>,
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
            let stats = reconcile_cold_to_sync(&cold_store, &sync_root, None)?;
            println!("Reconcile complete: {:?}", stats);
        }
        Commands::Mount {
            cold_store,
            sync_root,
            workers,
            enable_writeback,
            debounce_ms,
            verbose,
            stop_file,
            reconcile_trigger,
            reconcile_interval_secs,
            max_cache_mb,
            high_watermark,
            low_watermark,
            min_residency_secs,
            freq_cooldown_ms,
            daily_tbw_budget_mb,
            tbw_state_file,
            rules_file,
            evict_trigger,
            evict_interval_secs,
        } => {
            let dirty_tracker = DirtyTracker::new();
            let access_tracker = Arc::new(AccessTracker::new(freq_cooldown_ms));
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
            };

            let mut wb_service = if enable_writeback {
                Some(WritebackService::start(
                    sync_root.clone(),
                    cold_store.clone(),
                    dirty_tracker.clone(),
                    debounce_ms,
                    verbose,
                )?)
            } else {
                None
            };

            let ctx = CallbackContext::new(
                cold_store.clone(),
                workers,
                dirty_tracker.clone(),
                access_tracker.clone(),
                rules.clone(),
                tbw.clone(),
                verbose,
            );
            let conn = SyncConnection::connect(&sync_root, ctx)?;
            println!("Mounted Sync Root: {}", sync_root.display());
            let mut last_reconcile = std::time::Instant::now();
            let mut last_evict = std::time::Instant::now();
            loop {
                if let Some(ref sf) = stop_file {
                    if sf.exists() {
                        break;
                    }
                }
                let trigger_fired = reconcile_trigger.as_ref().map(|p| p.exists()).unwrap_or(false);
                let interval_fired = reconcile_interval_secs > 0
                    && last_reconcile.elapsed() >= Duration::from_secs(reconcile_interval_secs);

                if trigger_fired || interval_fired {
                    last_reconcile = std::time::Instant::now();
                    let res = reconcile_cold_to_sync(
                        &cold_store,
                        &sync_root,
                        Some(&dirty_tracker),
                    );
                    if let Some(ref trig) = reconcile_trigger {
                        if trigger_fired {
                            let _ = std::fs::remove_file(trig);
                            let done_path = trig.with_extension("done");
                            let msg = match &res {
                                Ok(st) => format!(
                                    "OK dirs={} added={} updated={} deleted={} conflicts={}",
                                    st.dirs_added,
                                    st.files_added,
                                    st.files_updated,
                                    st.files_deleted,
                                    st.conflicts_preserved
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
                let evict_int_fired = evict_cfg.is_enabled()
                    && evict_interval_secs > 0
                    && last_evict.elapsed() >= Duration::from_secs(evict_interval_secs);

                if evict_trig_fired || evict_int_fired {
                    last_evict = std::time::Instant::now();
                    let res = run_eviction_cycle(
                        &sync_root,
                        &evict_cfg,
                        &access_tracker,
                        &dirty_tracker,
                        &rules,
                        verbose,
                    );
                    if let Some(ref trig) = evict_trigger {
                        if evict_trig_fired {
                            let _ = std::fs::remove_file(trig);
                            let done_path = trig.with_extension("done");
                            let seq_coal = conn
                                .context()
                                .fetch_engine
                                .stats()
                                .seq_coalesced
                                .load(Ordering::Relaxed);
                            let msg = match &res {
                                Ok(st) => format!(
                                    "OK triggered={} before={} after={} evicted={} reclaimed={} pinned={} dirty={} residency={} seq_coalesced={} tbw_written={} tbw_exceeded={}",
                                    st.triggered,
                                    st.total_physical_before,
                                    st.total_physical_after,
                                    st.evicted_files,
                                    st.bytes_reclaimed,
                                    st.skipped_pinned,
                                    st.skipped_dirty,
                                    st.skipped_residency,
                                    seq_coal,
                                    tbw.today_written(),
                                    tbw.is_budget_exceeded(),
                                ),
                                Err(e) => format!("ERR {:#}", e),
                            };
                            let _ = std::fs::write(done_path, msg);
                        }
                    }
                    if verbose {
                        if let Ok(st) = res {
                            if st.triggered {
                                eprintln!("[TideCache][EVICT] {:?}", st);
                            }
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }

            // Drain fetch engine before disconnecting so no IRP is left dangling
            conn.context().fetch_engine.shutdown();
            tbw.persist();
            let summary = conn.context().fetch_engine.stats().summary();
            if let Some(ref mut wb) = wb_service {
                wb.stop();
            }
            conn.disconnect()?;
            println!(
                "Disconnected Sync Root cleanly: {} | {} | tbw_today={} B (limit={} B)",
                sync_root.display(),
                summary,
                tbw.today_written(),
                tbw.daily_limit(),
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
