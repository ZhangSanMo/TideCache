mod callback;
mod fetch_engine;
mod phase1_test;
mod placeholder;
mod poc;
mod reconcile;
mod sync_root;
mod writeback;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::time::Duration;

use crate::callback::CallbackContext;
use crate::phase1_test::run_phase1_test;
use crate::placeholder::{
    get_compressed_file_size, is_placeholder_in_sync, safe_dehydrate_placeholder, sync_placeholders,
};
use crate::poc::run_poc;
use crate::reconcile::reconcile_cold_to_sync;
use crate::sync_root::{register_sync_root, unregister_sync_root, SyncConnection};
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
        } => {
            let dirty_tracker = DirtyTracker::new();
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
                verbose,
            );
            let conn = SyncConnection::connect(&sync_root, ctx)?;
            println!("Mounted Sync Root: {}", sync_root.display());
            let mut last_reconcile = std::time::Instant::now();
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
                std::thread::sleep(Duration::from_millis(100));
            }

            // Drain fetch engine before disconnecting so no IRP is left dangling
            conn.context().fetch_engine.shutdown();
            let summary = conn.context().fetch_engine.stats().summary();
            if let Some(ref mut wb) = wb_service {
                wb.stop();
            }
            conn.disconnect()?;
            println!(
                "Disconnected Sync Root cleanly: {} | {}",
                sync_root.display(),
                summary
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
    }
    Ok(())
}
