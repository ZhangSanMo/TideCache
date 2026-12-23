use anyhow::{Context, Result};
use std::collections::HashSet;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::Path;

use crate::placeholder::{
    create_dir_placeholder, create_file_placeholder, is_placeholder_in_sync,
    update_placeholder_from_cold,
};
use crate::writeback::DirtyTracker;

#[derive(Default, Debug)]
pub struct ReconcileStats {
    pub dirs_added: usize,
    pub files_added: usize,
    pub files_updated: usize,
    pub files_deleted: usize,
    pub conflicts_preserved: usize,
}

/// Incrementally synchronize HDD cold_store -> SSD sync_root placeholders.
/// Dirty SSD files (NotInSync or tracked dirty) are never overwritten or deleted.
pub fn reconcile_cold_to_sync(
    cold_store: &Path,
    sync_root: &Path,
    dirty: Option<&DirtyTracker>,
) -> Result<ReconcileStats> {
    let mut stats = ReconcileStats::default();
    let mut cold_rel_paths: HashSet<String> = HashSet::new();

    reconcile_forward(
        cold_store,
        cold_store,
        sync_root,
        dirty,
        &mut cold_rel_paths,
        &mut stats,
    )?;

    reconcile_deletions(sync_root, sync_root, &cold_rel_paths, dirty, &mut stats)?;
    Ok(stats)
}

fn is_dirty_entry(sync_path: &Path, rel_str: &str, dirty: Option<&DirtyTracker>) -> bool {
    if let Some(tracker) = dirty {
        if tracker.is_dirty(rel_str) {
            return true;
        }
    }
    !is_placeholder_in_sync(sync_path).unwrap_or(false)
}

fn reconcile_forward(
    cold_root: &Path,
    cur_cold: &Path,
    cur_sync: &Path,
    dirty: Option<&DirtyTracker>,
    cold_rel_paths: &mut HashSet<String>,
    stats: &mut ReconcileStats,
) -> Result<()> {
    for entry in fs::read_dir(cur_cold)
        .with_context(|| format!("read_dir failed: {}", cur_cold.display()))?
    {
        let entry = entry?;
        let cold_path = entry.path();
        let file_name = entry.file_name();
        let name_str = file_name.to_string_lossy();
        if name_str.ends_with(".tidecache.tmp") {
            continue;
        }

        let cold_meta = entry.metadata()?;
        let rel_path = cold_path.strip_prefix(cold_root)?;
        let rel_str = rel_path.to_string_lossy().replace('/', "\\");
        cold_rel_paths.insert(rel_str.to_lowercase());

        let sync_target = cur_sync.join(&file_name);

        if cold_meta.is_dir() {
            if !sync_target.exists() {
                create_dir_placeholder(cur_sync, &file_name, &cold_meta, &rel_str)?;
                stats.dirs_added += 1;
            }
            reconcile_forward(
                cold_root,
                &cold_path,
                &sync_target,
                dirty,
                cold_rel_paths,
                stats,
            )?;
        } else if cold_meta.is_file() {
            if !sync_target.exists() {
                create_file_placeholder(cur_sync, &file_name, &cold_meta, &rel_str)?;
                stats.files_added += 1;
            } else {
                let sync_meta = fs::metadata(&sync_target)?;
                let changed = sync_meta.len() != cold_meta.len()
                    || sync_meta.last_write_time() != cold_meta.last_write_time();
                if changed {
                    if is_dirty_entry(&sync_target, &rel_str, dirty) {
                        // Conflict: preserve SSD dirty data, never silently overwrite!
                        stats.conflicts_preserved += 1;
                    } else {
                        update_placeholder_from_cold(&cold_path, &sync_target, &rel_str)?;
                        stats.files_updated += 1;
                    }
                }
            }
        }
    }
    Ok(())
}

fn reconcile_deletions(
    sync_root: &Path,
    cur_sync: &Path,
    cold_rel_paths: &HashSet<String>,
    dirty: Option<&DirtyTracker>,
    stats: &mut ReconcileStats,
) -> Result<()> {
    if !cur_sync.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(cur_sync)? {
        let entry = entry?;
        let sync_path = entry.path();
        let meta = entry.metadata()?;
        let rel_path = sync_path.strip_prefix(sync_root)?;
        let rel_str = rel_path.to_string_lossy().replace('/', "\\");

        if meta.is_dir() {
            reconcile_deletions(sync_root, &sync_path, cold_rel_paths, dirty, stats)?;
            if !cold_rel_paths.contains(&rel_str.to_lowercase()) {
                let _ = fs::remove_dir(&sync_path);
            }
        } else if meta.is_file() {
            if !cold_rel_paths.contains(&rel_str.to_lowercase()) {
                if is_dirty_entry(&sync_path, &rel_str, dirty) {
                    stats.conflicts_preserved += 1;
                } else {
                    fs::remove_file(&sync_path)?;
                    stats.files_deleted += 1;
                }
            }
        }
    }
    Ok(())
}
