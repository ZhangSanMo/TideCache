use anyhow::Result;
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
    pub errors_skipped: usize,
}

fn strip_extended_prefix(p: &Path) -> std::path::PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        std::path::PathBuf::from(format!(r"\\{}", rest))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        std::path::PathBuf::from(rest)
    } else {
        p.to_path_buf()
    }
}

fn ensure_long_prefix(p: &Path) -> std::path::PathBuf {
    let s = p.to_string_lossy();
    if s.len() < 240 || s.starts_with(r"\\?\") || s.starts_with(r"\\.\") {
        p.to_path_buf()
    } else if let Some(rest) = s.strip_prefix(r"\\") {
        std::path::PathBuf::from(format!(r"\\?\UNC\{}", rest))
    } else {
        std::path::PathBuf::from(format!(r"\\?\{}", s))
    }
}

/// Incrementally synchronize HDD cold_store -> SSD sync_root placeholders.
/// Dirty SSD files (NotInSync or tracked dirty) are never overwritten or deleted.
/// Per-file errors (e.g. sharing violations) are skipped without aborting the pass.
pub fn reconcile_cold_to_sync(
    cold_store: &Path,
    sync_root: &Path,
    dirty: Option<&DirtyTracker>,
    on_cold_change: Option<&dyn Fn()>,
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
    );

    // Fail-safe: never run deletion sweep if forward scan encountered any read/stat/prefix error.
    if stats.errors_skipped == 0 {
        reconcile_deletions(sync_root, sync_root, &cold_rel_paths, dirty, &mut stats);
    }

    if stats.files_updated > 0 || stats.files_deleted > 0 {
        if let Some(cb) = on_cold_change {
            cb();
        }
    }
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
) {
    let Ok(rd) = fs::read_dir(cur_cold) else {
        stats.errors_skipped += 1;
        return;
    };

    for entry in rd {
        let Ok(entry) = entry else {
            stats.errors_skipped += 1;
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            stats.errors_skipped += 1;
            continue;
        };
        // Never follow symlinks / NTFS junctions (prevents loops and escaping cold_store)
        if ft.is_symlink() {
            continue;
        }

        let cold_path = ensure_long_prefix(&entry.path());
        let file_name = entry.file_name();
        let name_str = file_name.to_string_lossy();
        if name_str.ends_with(".tidecache.tmp") {
            continue;
        }

        let Ok(cold_meta) = entry.metadata() else {
            stats.errors_skipped += 1;
            continue;
        };
        let raw_cold_path = strip_extended_prefix(&entry.path());
        let clean_cold_root = strip_extended_prefix(cold_root);
        let Ok(rel_path) = raw_cold_path.strip_prefix(&clean_cold_root) else {
            stats.errors_skipped += 1;
            continue;
        };
        let rel_str = rel_path.to_string_lossy().replace('/', "\\");
        cold_rel_paths.insert(rel_str.to_lowercase());

        let sync_target = ensure_long_prefix(&cur_sync.join(&file_name));

        if ft.is_dir() {
            if sync_target.exists() && sync_target.is_file() {
                if is_dirty_entry(&sync_target, &rel_str, dirty) {
                    stats.conflicts_preserved += 1;
                    continue;
                }
                if fs::remove_file(&sync_target).is_err() {
                    stats.errors_skipped += 1;
                    continue;
                }
            }
            if !sync_target.exists() {
                if let Err(e) = create_dir_placeholder(cur_sync, &file_name, &cold_meta, &rel_str) {
                    crate::tc_log_dedup!(
                        crate::logging::LogLevel::Error,
                        "RECONCILE",
                        &format!("dir_err:{}", rel_str),
                        "dir placeholder failed {}: {:#}",
                        rel_str,
                        e
                    );
                    stats.errors_skipped += 1;
                    continue;
                }
                stats.dirs_added += 1;
            }
            reconcile_forward(
                cold_root,
                &cold_path,
                &sync_target,
                dirty,
                cold_rel_paths,
                stats,
            );
        } else if ft.is_file() {
            if sync_target.exists() && sync_target.is_dir() {
                if fs::remove_dir(&sync_target).is_err() {
                    stats.errors_skipped += 1;
                    continue;
                }
            }
            if !sync_target.exists() {
                if let Err(e) = create_file_placeholder(cur_sync, &file_name, &cold_meta, &rel_str) {
                    crate::tc_log_dedup!(
                        crate::logging::LogLevel::Error,
                        "RECONCILE",
                        &format!("file_err:{}", rel_str),
                        "file placeholder failed {}: {:#}",
                        rel_str,
                        e
                    );
                    stats.errors_skipped += 1;
                } else {
                    stats.files_added += 1;
                }
            } else {
                let Ok(sync_meta) = fs::metadata(&sync_target) else {
                    stats.errors_skipped += 1;
                    continue;
                };
                let changed = sync_meta.len() != cold_meta.len()
                    || sync_meta.last_write_time() != cold_meta.last_write_time();
                if changed {
                    if is_dirty_entry(&sync_target, &rel_str, dirty) {
                        // Conflict: preserve SSD dirty data, never silently overwrite!
                        stats.conflicts_preserved += 1;
                    } else if update_placeholder_from_cold(&cold_path, &sync_target, &rel_str)
                        .is_ok()
                    {
                        stats.files_updated += 1;
                    } else {
                        stats.errors_skipped += 1;
                    }
                }
            }
        }
    }
}

fn reconcile_deletions(
    sync_root: &Path,
    cur_sync: &Path,
    cold_rel_paths: &HashSet<String>,
    dirty: Option<&DirtyTracker>,
    stats: &mut ReconcileStats,
) {
    if !cur_sync.exists() {
        return;
    }
    let Ok(rd) = fs::read_dir(cur_sync) else {
        stats.errors_skipped += 1;
        return;
    };
    for entry in rd {
        let Ok(entry) = entry else {
            stats.errors_skipped += 1;
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            stats.errors_skipped += 1;
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let sync_path = entry.path();
        let Ok(rel_path) = sync_path.strip_prefix(sync_root) else {
            stats.errors_skipped += 1;
            continue;
        };
        let rel_str = rel_path.to_string_lossy().replace('/', "\\");

        if ft.is_dir() {
            reconcile_deletions(sync_root, &sync_path, cold_rel_paths, dirty, stats);
            if !cold_rel_paths.contains(&rel_str.to_lowercase()) {
                let _ = fs::remove_dir(&sync_path);
            }
        } else if ft.is_file() {
            if !cold_rel_paths.contains(&rel_str.to_lowercase()) {
                if is_dirty_entry(&sync_path, &rel_str, dirty) {
                    stats.conflicts_preserved += 1;
                } else if fs::remove_file(&sync_path).is_ok() {
                    stats.files_deleted += 1;
                } else {
                    stats.errors_skipped += 1;
                }
            }
        }
    }
}
