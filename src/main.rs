mod callback;
mod placeholder;
mod poc;
mod sync_root;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::time::Duration;

use crate::callback::CallbackContext;
use crate::placeholder::{dehydrate_placeholder, get_compressed_file_size, sync_placeholders};
use crate::poc::run_poc;
use crate::sync_root::{register_sync_root, unregister_sync_root, SyncConnection};

#[derive(Parser)]
#[command(name = "tidecache", version, about = "TideCache Phase 0 Cloud Files POC")]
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
    Mount {
        #[arg(long)]
        cold_store: PathBuf,
        #[arg(long)]
        sync_root: PathBuf,
        #[arg(long, default_value_t = false)]
        verbose: bool,
        #[arg(long)]
        stop_file: Option<PathBuf>,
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
        #[arg(long, default_value = r"E:\TideCache\.sandbox")]
        sandbox_dir: PathBuf,
        #[arg(long, default_value_t = 16)]
        size_mb: u64,
        #[arg(long, default_value_t = false)]
        keep_sandbox: bool,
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
        Commands::Mount {
            cold_store,
            sync_root,
            verbose,
            stop_file,
        } => {
            let ctx = CallbackContext::new(cold_store, verbose);
            let conn = SyncConnection::connect(&sync_root, ctx)?;
            println!("Mounted Sync Root: {}", sync_root.display());
            loop {
                if let Some(ref sf) = stop_file {
                    if sf.exists() {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            conn.disconnect()?;
            println!("Disconnected Sync Root cleanly: {}", sync_root.display());
        }
        Commands::Dehydrate {
            path,
            offset,
            length,
        } => {
            dehydrate_placeholder(&path, offset, length)?;
            let phys = get_compressed_file_size(&path)?;
            println!("Dehydrated {}. Physical size now: {} B", path.display(), phys);
        }
        Commands::Stat { path } => {
            let logical = std::fs::metadata(&path)?.len();
            let phys = get_compressed_file_size(&path)?;
            println!(
                "{}: logical={} B, physical={} B",
                path.display(),
                logical,
                phys
            );
        }
        Commands::PocTest {
            sandbox_dir,
            size_mb,
            keep_sandbox,
        } => {
            run_poc(&sandbox_dir, size_mb, keep_sandbox)?;
        }
    }
    Ok(())
}
