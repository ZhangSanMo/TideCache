use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadDirectoryChangesW, FILE_ACTION_MODIFIED, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::CancelIoEx;

use crate::placeholder::{
    create_dir_placeholder, create_file_placeholder, is_placeholder_in_sync,
    update_placeholder_from_cold,
};
use crate::sync_root::to_wide_path;
use crate::writeback::DirtyTracker;

pub const MAX_RECONCILE_SAMPLES: usize = 3;

#[derive(Default, Debug)]
pub struct ReconcileStats {
    pub dirs_added: usize,
    pub files_added: usize,
    pub files_updated: usize,
    pub files_deleted: usize,
    pub conflicts_preserved: usize,
    /// Benign per-file sharing/lock violations (os error 32/33 / 0x80070020):
    /// do NOT indicate an incomplete directory walk or degraded HDD health.
    pub locked_skipped: usize,
    /// True traversal, read_dir, strip_prefix, or non-lock I/O errors.
    pub errors_skipped: usize,
    /// Existing parent-directory `FILE_ACTION_MODIFIED` events skipped without recursive HDD walk.
    pub dir_walks_skipped: usize,
    /// Up to `MAX_RECONCILE_SAMPLES` relative paths preserved as dirty conflicts.
    pub conflict_samples: Vec<String>,
    /// Up to `MAX_RECONCILE_SAMPLES` relative paths skipped due to file locks.
    pub locked_samples: Vec<String>,
}

impl ReconcileStats {
    pub fn record_conflict(&mut self, rel: &str) {
        self.conflicts_preserved += 1;
        if self.conflict_samples.len() < MAX_RECONCILE_SAMPLES
            && !self.conflict_samples.iter().any(|s| s == rel)
        {
            self.conflict_samples.push(rel.to_string());
        }
    }

    pub fn record_locked(&mut self, rel: &str) {
        self.locked_skipped += 1;
        if self.locked_samples.len() < MAX_RECONCILE_SAMPLES
            && !self.locked_samples.iter().any(|s| s == rel)
        {
            self.locked_samples.push(rel.to_string());
        }
    }

    pub fn merge_from(&mut self, other: &ReconcileStats) {
        self.dirs_added += other.dirs_added;
        self.files_added += other.files_added;
        self.files_updated += other.files_updated;
        self.files_deleted += other.files_deleted;
        self.conflicts_preserved += other.conflicts_preserved;
        self.locked_skipped += other.locked_skipped;
        self.errors_skipped += other.errors_skipped;
        self.dir_walks_skipped += other.dir_walks_skipped;
        for s in &other.conflict_samples {
            if self.conflict_samples.len() >= MAX_RECONCILE_SAMPLES {
                break;
            }
            if !self.conflict_samples.iter().any(|x| x == s) {
                self.conflict_samples.push(s.clone());
            }
        }
        for s in &other.locked_samples {
            if self.locked_samples.len() >= MAX_RECONCILE_SAMPLES {
                break;
            }
            if !self.locked_samples.iter().any(|x| x == s) {
                self.locked_samples.push(s.clone());
            }
        }
    }

    pub fn format_samples_suffix(&self) -> String {
        let mut parts = Vec::new();
        if !self.conflict_samples.is_empty() {
            parts.push(format!("conflict_samples={:?}", self.conflict_samples));
        }
        if !self.locked_samples.is_empty() {
            parts.push(format!("locked_samples={:?}", self.locked_samples));
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!(" {}", parts.join(" "))
        }
    }
}

fn is_lock_io_err(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(32) | Some(33))
}

fn is_lock_anyhow_err(err: &anyhow::Error) -> bool {
    if let Some(ioe) = err.downcast_ref::<std::io::Error>() {
        if is_lock_io_err(ioe) {
            return true;
        }
    }
    if let Some(we) = err.downcast_ref::<windows::core::Error>() {
        let code = we.code().0 as u32;
        if code == 0x8007_0020 || code == 0x8007_0021 {
            return true;
        }
    }
    false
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
    reconcile_cold_to_sync_cancellable(cold_store, sync_root, dirty, on_cold_change, None)
}

pub fn reconcile_cold_to_sync_cancellable(
    cold_store: &Path,
    sync_root: &Path,
    dirty: Option<&DirtyTracker>,
    on_cold_change: Option<&dyn Fn()>,
    stop_flag: Option<&AtomicBool>,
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
        stop_flag,
    );

    let stopped = stop_flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false);
    // Fail-safe: never run deletion sweep if forward scan encountered any error or was cancelled.
    if !stopped && stats.errors_skipped == 0 {
        reconcile_deletions(
            sync_root,
            sync_root,
            &cold_rel_paths,
            dirty,
            &mut stats,
            stop_flag,
        );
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
    stop_flag: Option<&AtomicBool>,
) {
    if stop_flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false) {
        return;
    }
    let Ok(rd) = fs::read_dir(cur_cold) else {
        stats.errors_skipped += 1;
        return;
    };

    for entry in rd {
        if stop_flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false) {
            return;
        }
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
                    stats.record_conflict(&rel_str);
                    continue;
                }
                if let Err(e) = fs::remove_file(&sync_target) {
                    if is_lock_io_err(&e) {
                        stats.record_locked(&rel_str);
                    } else {
                        stats.errors_skipped += 1;
                    }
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
            if fs::symlink_metadata(&sync_target)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                // Passthrough NTFS Junction inside sync_root — leave bypassed to HDD.
                continue;
            }
            reconcile_forward(
                cold_root,
                &cold_path,
                &sync_target,
                dirty,
                cold_rel_paths,
                stats,
                stop_flag,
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
                        stats.record_conflict(&rel_str);
                    } else {
                        match update_placeholder_from_cold(&cold_path, &sync_target, &rel_str) {
                            Ok(()) => stats.files_updated += 1,
                            Err(e) if is_lock_anyhow_err(&e) => stats.record_locked(&rel_str),
                            Err(_) => stats.errors_skipped += 1,
                        }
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
    stop_flag: Option<&AtomicBool>,
) {
    if stop_flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false) {
        return;
    }
    if !cur_sync.exists() {
        return;
    }
    let Ok(rd) = fs::read_dir(cur_sync) else {
        stats.errors_skipped += 1;
        return;
    };
    for entry in rd {
        if stop_flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false) {
            return;
        }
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
            reconcile_deletions(sync_root, &sync_path, cold_rel_paths, dirty, stats, stop_flag);
            if !cold_rel_paths.contains(&rel_str.to_lowercase()) {
                let _ = fs::remove_dir(&sync_path);
            }
        } else if ft.is_file() {
            if !cold_rel_paths.contains(&rel_str.to_lowercase()) {
                if is_dirty_entry(&sync_path, &rel_str, dirty) {
                    stats.record_conflict(&rel_str);
                } else {
                    match fs::remove_file(&sync_path) {
                        Ok(()) => stats.files_deleted += 1,
                        Err(e) if is_lock_io_err(&e) => stats.record_locked(&rel_str),
                        Err(_) => stats.errors_skipped += 1,
                    }
                }
            }
        }
    }
}

/// Ensure every ancestor directory placeholder exists under `sync_root` for `rel_str`.
fn ensure_parent_dir_placeholders(
    cold_store: &Path,
    sync_root: &Path,
    rel_str: &str,
    stats: &mut ReconcileStats,
) -> bool {
    let rel_path = Path::new(rel_str);
    let Some(parent) = rel_path.parent() else {
        return true;
    };
    if parent.as_os_str().is_empty() {
        return true;
    }
    let mut cur_rel = PathBuf::new();
    for comp in parent.components() {
        let name = comp.as_os_str();
        let parent_sync = ensure_long_prefix(&sync_root.join(&cur_rel));
        cur_rel.push(name);
        let target_sync = ensure_long_prefix(&sync_root.join(&cur_rel));
        if target_sync.exists() {
            continue;
        }
        let target_cold = ensure_long_prefix(&cold_store.join(&cur_rel));
        let Ok(meta) = fs::metadata(&target_cold) else {
            stats.errors_skipped += 1;
            return false;
        };
        let cur_rel_str = cur_rel.to_string_lossy().replace('/', "\\");
        if create_dir_placeholder(&parent_sync, name, &meta, &cur_rel_str).is_err() {
            stats.errors_skipped += 1;
            return false;
        }
        stats.dirs_added += 1;
    }
    true
}

/// Targeted incremental reconciliation for a single relative path reported by `ColdStoreWatcher`.
/// Skips self-writes from `WritebackService` in O(1) when `(len, mtime)` already match.
pub fn reconcile_single_path(
    cold_store: &Path,
    sync_root: &Path,
    rel_raw: &str,
    dirty: Option<&DirtyTracker>,
    on_cold_change: Option<&dyn Fn(Option<&str>) -> bool>,
) -> ReconcileStats {
    reconcile_single_path_inner(cold_store, sync_root, rel_raw, dirty, on_cold_change, true)
}

fn reconcile_single_path_inner(
    cold_store: &Path,
    sync_root: &Path,
    rel_raw: &str,
    dirty: Option<&DirtyTracker>,
    on_cold_change: Option<&dyn Fn(Option<&str>) -> bool>,
    allow_existing_dir_walk: bool,
) -> ReconcileStats {
    let mut stats = ReconcileStats::default();
    let mut is_dir_change = false;
    let rel_str = rel_raw.trim_matches(['\\', '/']).replace('/', "\\");
    if rel_str.is_empty() || rel_str.ends_with(".tidecache.tmp") {
        return stats;
    }

    let cold_path = ensure_long_prefix(&cold_store.join(&rel_str));
    let sync_target = ensure_long_prefix(&sync_root.join(&rel_str));

    if let Ok(sym_meta) = fs::symlink_metadata(&cold_path) {
        if sym_meta.file_type().is_symlink() {
            return stats;
        }
        if sym_meta.is_dir() {
            if !allow_existing_dir_walk && sync_target.is_dir() {
                stats.dir_walks_skipped += 1;
                return stats;
            }
            is_dir_change = true;
            if !ensure_parent_dir_placeholders(cold_store, sync_root, &rel_str, &mut stats) {
                return stats;
            }
            if !sync_target.exists() {
                if let (Some(parent), Some(name)) = (sync_target.parent(), sync_target.file_name())
                {
                    if create_dir_placeholder(parent, name, &sym_meta, &rel_str).is_ok() {
                        stats.dirs_added += 1;
                    } else {
                        stats.errors_skipped += 1;
                        return stats;
                    }
                }
            }
            let mut seen = HashSet::new();
            reconcile_forward(
                cold_store,
                &cold_path,
                &sync_target,
                dirty,
                &mut seen,
                &mut stats,
                None,
            );
        } else if sym_meta.is_file() {
            if !ensure_parent_dir_placeholders(cold_store, sync_root, &rel_str, &mut stats) {
                return stats;
            }
            if !sync_target.exists() {
                if let (Some(parent), Some(name)) = (sync_target.parent(), sync_target.file_name())
                {
                    if create_file_placeholder(parent, name, &sym_meta, &rel_str).is_ok() {
                        stats.files_added += 1;
                    } else {
                        stats.errors_skipped += 1;
                    }
                }
            } else if let Ok(sync_meta) = fs::metadata(&sync_target) {
                if sync_meta.is_file() {
                    let changed = sync_meta.len() != sym_meta.len()
                        || sync_meta.last_write_time() != sym_meta.last_write_time();
                    if changed {
                        if is_dirty_entry(&sync_target, &rel_str, dirty) {
                            stats.record_conflict(&rel_str);
                        } else {
                            match update_placeholder_from_cold(&cold_path, &sync_target, &rel_str) {
                                Ok(()) => stats.files_updated += 1,
                                Err(e) if is_lock_anyhow_err(&e) => stats.record_locked(&rel_str),
                                Err(_) => stats.errors_skipped += 1,
                            }
                        }
                    }
                }
            }
        }
    } else if sync_target.exists() {
        // Cold path disappeared (deleted or renamed away on HDD)
        if let Ok(sync_meta) = fs::symlink_metadata(&sync_target) {
            if sync_meta.is_file() {
                if is_dirty_entry(&sync_target, &rel_str, dirty) {
                    stats.record_conflict(&rel_str);
                } else {
                    match fs::remove_file(&sync_target) {
                        Ok(()) => stats.files_deleted += 1,
                        Err(e) if is_lock_io_err(&e) => stats.record_locked(&rel_str),
                        Err(_) => stats.errors_skipped += 1,
                    }
                }
            } else if sync_meta.is_dir() {
                is_dir_change = true;
                let _ = fs::remove_dir(&sync_target);
            }
        }
    }

    if stats.files_updated > 0 || stats.files_deleted > 0 {
        if let Some(cb) = on_cold_change {
            let target = if is_dir_change {
                None
            } else {
                Some(rel_str.as_str())
            };
            let _ = cb(target);
        }
    }
    stats
}

const MAX_COLD_WATCH_PENDING: usize = 16_384;
const COLD_WATCH_BUF_BYTES: usize = 256 * 1024;

struct ColdWatchQueue {
    /// `normalized_lower -> (orig_rel, last_seen, allow_existing_dir_walk)`
    /// `allow_existing_dir_walk` is sticky-OR'd so structural events (`ADDED`/`RENAMED_NEW_NAME`)
    /// are never downgraded by a subsequent `FILE_ACTION_MODIFIED` during the debounce window.
    pending: HashMap<String, (String, Instant, bool)>,
    overflow: bool,
}

impl ColdWatchQueue {
    fn new() -> Self {
        Self {
            pending: HashMap::new(),
            overflow: false,
        }
    }

    fn push_events(&mut self, events: Vec<(String, bool)>) {
        if events.is_empty() {
            return;
        }
        let now = Instant::now();
        for (p, is_structural) in events {
            if p.is_empty() || p.ends_with(".tidecache.tmp") {
                continue;
            }
            let key = p.replace('/', "\\").to_lowercase();
            if let Some(entry) = self.pending.get_mut(&key) {
                entry.0 = p;
                entry.1 = now;
                entry.2 |= is_structural;
            } else {
                if self.pending.len() >= MAX_COLD_WATCH_PENDING {
                    self.pending.clear();
                    self.overflow = true;
                    return;
                }
                self.pending.insert(key, (p, now, is_structural));
            }
        }
    }
}

/// Passive event-driven HDD `ReadDirectoryChangesW` watcher that synchronizes external
/// `cold_store` additions/updates/deletes into `sync_root` without periodic polling or
/// waking an idle spun-down HDD.
pub struct ColdStoreWatcher {
    stop_flag: Arc<AtomicBool>,
    watcher_done: Arc<AtomicBool>,
    queue: Arc<(Mutex<ColdWatchQueue>, Condvar)>,
    dir_handle_raw: isize,
    watcher_thread: Option<JoinHandle<()>>,
    worker_thread: Option<JoinHandle<()>>,
}

impl ColdStoreWatcher {
    pub fn start(
        cold_store: PathBuf,
        sync_root: PathBuf,
        dirty: Arc<DirtyTracker>,
        on_cold_change: Option<Arc<dyn Fn(Option<&str>) -> bool + Send + Sync>>,
        on_overflow: Option<Arc<dyn Fn() + Send + Sync>>,
        access_tracker: Option<Arc<crate::eviction::AccessTracker>>,
    ) -> Result<Self> {
        Self::start_with_defer(
            cold_store,
            sync_root,
            dirty,
            on_cold_change,
            on_overflow,
            access_tracker,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_with_defer(
        cold_store: PathBuf,
        sync_root: PathBuf,
        dirty: Arc<DirtyTracker>,
        on_cold_change: Option<Arc<dyn Fn(Option<&str>) -> bool + Send + Sync>>,
        on_overflow: Option<Arc<dyn Fn() + Send + Sync>>,
        access_tracker: Option<Arc<crate::eviction::AccessTracker>>,
        defer_sync: Option<Arc<AtomicBool>>,
        on_cold_activity: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self> {
        let cold_wide = to_wide_path(&cold_store);
        let handle = unsafe {
            CreateFileW(
                PCWSTR(cold_wide.as_ptr()),
                FILE_LIST_DIRECTORY.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
            .with_context(|| {
                format!(
                    "CreateFileW failed for cold_store watcher on {}",
                    cold_store.display()
                )
            })?
        };

        let stop_flag = Arc::new(AtomicBool::new(false));
        let watcher_done = Arc::new(AtomicBool::new(false));
        let queue = Arc::new((Mutex::new(ColdWatchQueue::new()), Condvar::new()));
        let raw_handle = handle.0 as isize;

        let w_stop = Arc::clone(&stop_flag);
        let w_done = Arc::clone(&watcher_done);
        let w_queue = Arc::clone(&queue);
        let w_defer = defer_sync.clone();
        let w_on_cold_activity = on_cold_activity.clone();
        let watcher_thread = thread::Builder::new()
            .name("tidecache-cold-watcher".to_string())
            .spawn(move || {
                cold_watcher_loop(
                    raw_handle,
                    w_queue,
                    w_stop,
                    COLD_WATCH_BUF_BYTES,
                    w_defer,
                    w_on_cold_activity,
                );
                w_done.store(true, Ordering::Release);
            })?;

        let s_stop = Arc::clone(&stop_flag);
        let s_queue = Arc::clone(&queue);
        let worker_thread = thread::Builder::new()
            .name("tidecache-cold-sync".to_string())
            .spawn(move || {
                cold_sync_loop(
                    cold_store,
                    sync_root,
                    dirty,
                    s_queue,
                    s_stop,
                    on_cold_change,
                    on_overflow,
                    access_tracker,
                    defer_sync,
                    on_cold_activity,
                )
            })?;

        Ok(Self {
            stop_flag,
            watcher_done,
            queue,
            dir_handle_raw: raw_handle,
            watcher_thread: Some(watcher_thread),
            worker_thread: Some(worker_thread),
        })
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.queue.1.notify_all();
        if self.dir_handle_raw != 0 {
            let h = HANDLE(self.dir_handle_raw as *mut _);
            for _ in 0..40 {
                unsafe {
                    let _ = CancelIoEx(h, None);
                }
                if self.watcher_done.load(Ordering::Acquire) {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
        if let Some(t) = self.watcher_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.worker_thread.take() {
            let _ = t.join();
        }
        if self.dir_handle_raw != 0 {
            unsafe {
                let _ = CloseHandle(HANDLE(self.dir_handle_raw as *mut _));
            }
            self.dir_handle_raw = 0;
        }
    }
}

impl Drop for ColdStoreWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

fn cold_watcher_loop(
    raw_handle: isize,
    queue: Arc<(Mutex<ColdWatchQueue>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
    buf_bytes: usize,
    defer_sync: Option<Arc<AtomicBool>>,
    on_cold_activity: Option<Arc<dyn Fn() + Send + Sync>>,
) {
    // 256 KiB kernel buffer (matching WritebackWatcher) absorbs bulk file bursts
    // without triggering ERROR_NOTIFY_ENUM_DIR full-tree fallback walks.
    let mut buf = vec![0u8; buf_bytes];
    let handle = HANDLE(raw_handle as *mut _);

    while !stop_flag.load(Ordering::SeqCst) {
        let mut bytes_returned: u32 = 0;
        let ok = unsafe {
            ReadDirectoryChangesW(
                handle,
                buf.as_mut_ptr() as *mut _,
                buf.len() as u32,
                true,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE,
                Some(&mut bytes_returned),
                None,
                None,
            )
        };

        let deferred = defer_sync
            .as_ref()
            .map(|f| f.load(Ordering::Acquire))
            .unwrap_or(false);

        if ok.is_err() || bytes_returned == 0 {
            if stop_flag.load(Ordering::SeqCst) {
                break;
            }
            if deferred {
                // Immediately mark cold activity without waiting for the 500ms debounce window
                // so a rapid Cold -> Hot transition never misses an overflowed cold change.
                if let Some(ref cb) = on_cold_activity {
                    cb();
                }
            } else {
                {
                    let mut q = queue.0.lock().unwrap_or_else(|e| e.into_inner());
                    q.overflow = true;
                }
                queue.1.notify_one();
            }
            thread::sleep(Duration::from_millis(200));
            continue;
        }

        let mut events = Vec::new();
        let mut offset = 0usize;
        while offset < bytes_returned as usize {
            let info = unsafe { &*(buf.as_ptr().add(offset) as *const FILE_NOTIFY_INFORMATION) };
            let name_len_u16 = (info.FileNameLength as usize) / 2;
            let name_slice =
                unsafe { std::slice::from_raw_parts(info.FileName.as_ptr(), name_len_u16) };
            let rel_name = String::from_utf16_lossy(name_slice);
            let is_structural = info.Action != FILE_ACTION_MODIFIED;
            if !rel_name.is_empty() && !rel_name.ends_with(".tidecache.tmp") {
                events.push((rel_name, is_structural));
            }
            if info.NextEntryOffset == 0 {
                break;
            }
            offset += info.NextEntryOffset as usize;
        }

        if !events.is_empty() {
            if deferred {
                // While entry_path is in Cold mode, signal cold_changes_pending immediately
                // (zero debounce lag) so an immediate Cold -> Hot flip always runs alignment,
                // without queuing stale per-file events into ColdWatchQueue.
                if let Some(ref cb) = on_cold_activity {
                    cb();
                }
            } else {
                {
                    let mut q = queue.0.lock().unwrap_or_else(|e| e.into_inner());
                    q.push_events(events);
                }
                queue.1.notify_one();
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn cold_sync_loop(
    cold_store: PathBuf,
    sync_root: PathBuf,
    dirty: Arc<DirtyTracker>,
    queue: Arc<(Mutex<ColdWatchQueue>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
    on_cold_change: Option<Arc<dyn Fn(Option<&str>) -> bool + Send + Sync>>,
    on_overflow: Option<Arc<dyn Fn() + Send + Sync>>,
    access_tracker: Option<Arc<crate::eviction::AccessTracker>>,
    defer_sync: Option<Arc<AtomicBool>>,
    on_cold_activity: Option<Arc<dyn Fn() + Send + Sync>>,
) {
    let debounce = Duration::from_millis(500);
    let inv_ref = on_cold_change
        .as_deref()
        .map(|cb| cb as &dyn Fn(Option<&str>) -> bool);

    while !stop_flag.load(Ordering::SeqCst) {
        let (ready, overflowed) = {
            let mut q = queue.0.lock().unwrap_or_else(|e| e.into_inner());
            if q.pending.is_empty() && !q.overflow && !stop_flag.load(Ordering::SeqCst) {
                q = queue
                    .1
                    .wait_timeout(q, Duration::from_millis(250))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            if stop_flag.load(Ordering::SeqCst) {
                break;
            }
            let ov = q.overflow;
            q.overflow = false;
            let now = Instant::now();
            let ready_keys: Vec<String> = q
                .pending
                .iter()
                .filter(|(_, (_, ts, _))| now.duration_since(*ts) >= debounce)
                .map(|(k, _)| k.clone())
                .collect();
            let mut ready = Vec::with_capacity(ready_keys.len());
            for k in ready_keys {
                if let Some((orig, _, allow_dir_walk)) = q.pending.remove(&k) {
                    ready.push((orig, allow_dir_walk));
                }
            }
            (ready, ov)
        };

        let deferred = defer_sync
            .as_ref()
            .map(|f| f.load(Ordering::Acquire))
            .unwrap_or(false);

        if overflowed {
            if deferred {
                if let Some(ref cb) = on_cold_activity {
                    cb();
                }
            } else {
                crate::tc_warn!(
                    "RECONCILE",
                    "cold_store watcher overflowed; requesting full reconcile pass"
                );
                if let Some(ref cb) = on_overflow {
                    cb();
                }
            }
        }

        if !ready.is_empty() {
            if deferred {
                // While entry_path is in Cold mode, record HDD activity without touching SSD
                // placeholders (0 B SSD data & metadata writes during updates); a single
                // incremental sync runs upon the next Cold -> Hot transition.
                if let Some(ref cb) = on_cold_activity {
                    cb();
                }
                continue;
            }
            let mut agg = ReconcileStats::default();
            for (rel, allow_dir_walk) in ready {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                if dirty.is_self_cold_write_suppressed(&rel, allow_dir_walk) {
                    crate::tc_debug!(
                        "RECONCILE",
                        "suppressed self-writeback cold event: {} (structural={})",
                        rel,
                        allow_dir_walk
                    );
                    continue;
                }
                let st = reconcile_single_path_inner(
                    &cold_store,
                    &sync_root,
                    &rel,
                    Some(&dirty),
                    inv_ref,
                    allow_dir_walk,
                );
                if st.files_deleted > 0 {
                    if let Some(ref at) = access_tracker {
                        at.remove(&rel);
                    }
                }
                agg.merge_from(&st);
            }
            if agg.dirs_added > 0
                || agg.files_added > 0
                || agg.files_updated > 0
                || agg.files_deleted > 0
                || agg.conflicts_preserved > 0
            {
                let samples = agg.format_samples_suffix();
                crate::tc_info!(
                    "RECONCILE",
                    "event-driven cold sync: dirs={} added={} updated={} deleted={} conflicts={} locked={} dir_walks_skipped={}{}",
                    agg.dirs_added,
                    agg.files_added,
                    agg.files_updated,
                    agg.files_deleted,
                    agg.conflicts_preserved,
                    agg.locked_skipped,
                    agg.dir_walks_skipped,
                    samples
                );
            }
        } else {
            thread::sleep(Duration::from_millis(100));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lock_error_classification() {
        let sharing_io = std::io::Error::from_raw_os_error(32);
        assert!(is_lock_io_err(&sharing_io));
        let lock_io = std::io::Error::from_raw_os_error(33);
        assert!(is_lock_io_err(&lock_io));
        let not_found_io = std::io::Error::from_raw_os_error(2);
        assert!(!is_lock_io_err(&not_found_io));

        let sharing_win = anyhow::Error::new(windows::core::Error::new(
            windows::core::HRESULT(0x8007_0020u32 as i32),
            "sharing violation",
        ));
        assert!(is_lock_anyhow_err(&sharing_win));
        let other_win = anyhow::Error::new(windows::core::Error::new(
            windows::core::HRESULT(0x8007_0005u32 as i32),
            "access denied",
        ));
        assert!(!is_lock_anyhow_err(&other_win));
    }

    #[test]
    fn test_reconcile_stats_sample_cap_and_merge() {
        let mut a = ReconcileStats::default();
        a.record_conflict("logs\\a.log");
        a.record_conflict("logs\\a.log"); // dedup
        a.record_conflict("logs\\b.log");
        a.record_locked("cache\\l1.dat");
        assert_eq!(a.conflicts_preserved, 3);
        assert_eq!(a.conflict_samples, vec!["logs\\a.log", "logs\\b.log"]);
        assert_eq!(a.locked_samples, vec!["cache\\l1.dat"]);

        let mut b = ReconcileStats::default();
        b.record_conflict("logs\\c.log");
        b.record_conflict("logs\\d.log"); // exceeds MAX_RECONCILE_SAMPLES (3)
        a.merge_from(&b);
        assert_eq!(a.conflicts_preserved, 5);
        assert_eq!(a.conflict_samples.len(), MAX_RECONCILE_SAMPLES);
        let suffix = a.format_samples_suffix();
        assert!(suffix.contains("conflict_samples="));
        assert!(suffix.contains("locked_samples="));
    }

    #[test]
    fn test_cold_watch_queue_dedup_tmp_skip_and_overflow() {
        let mut q = ColdWatchQueue::new();
        q.push_events(vec![
            ("a.bin".into(), false),
            ("A.BIN".into(), false),
            (".save.tidecache.tmp".into(), true),
            ("".into(), true),
        ]);
        assert_eq!(q.pending.len(), 1);
        assert!(!q.overflow);
        assert!(!q.pending.get("a.bin").unwrap().2);

        // Sticky-OR: structural event (ADDED/RENAMED) must survive a subsequent MODIFIED
        q.push_events(vec![
            ("new_dir".into(), true),
            ("NEW_DIR".into(), false),
        ]);
        assert!(q.pending.get("new_dir").unwrap().2);

        // Sticky-OR reverse order: MODIFIED then structural upgrades to true
        q.push_events(vec![("a.bin".into(), true)]);
        assert!(q.pending.get("a.bin").unwrap().2);

        // Single-path self-write skip: matching (len, mtime) returns all-zero stats
        let base =
            std::env::temp_dir().join(format!("tidecache_reconcile_unit_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let cold = base.join("cold");
        let sync = base.join("sync");
        fs::create_dir_all(&cold).unwrap();
        fs::create_dir_all(&sync).unwrap();
        fs::write(cold.join("same.dat"), b"hello-world").unwrap();
        fs::copy(cold.join("same.dat"), sync.join("same.dat")).unwrap();
        let mtime = fs::metadata(cold.join("same.dat"))
            .unwrap()
            .modified()
            .unwrap();
        fs::File::options()
            .write(true)
            .open(sync.join("same.dat"))
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let st = reconcile_single_path(&cold, &sync, "same.dat", None, None);
        assert_eq!(st.files_updated, 0);
        assert_eq!(st.files_added, 0);
        assert_eq!(st.errors_skipped, 0);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_parent_dir_modified_skips_existing_dir_walk() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_reconcile_parent_skip_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cold = base.join("cold");
        let sync = base.join("sync");
        let cold_sub = cold.join("GameData");
        let sync_sub = sync.join("GameData");
        fs::create_dir_all(&cold_sub).unwrap();
        fs::create_dir_all(&sync_sub).unwrap();
        fs::write(cold_sub.join("existing.pak"), b"data").unwrap();

        // Existing dir + non-structural MODIFIED => skipped in O(1), no recursive walk
        let st_skip = reconcile_single_path_inner(&cold, &sync, "GameData", None, None, false);
        assert_eq!(st_skip.dir_walks_skipped, 1);
        assert_eq!(st_skip.files_added, 0);
        assert_eq!(st_skip.errors_skipped, 0);

        // Non-existent dir in sync_root + non-structural MODIFIED => must NOT skip
        let cold_new = cold.join("BrandNew");
        fs::create_dir_all(&cold_new).unwrap();
        let st_new = reconcile_single_path_inner(&cold, &sync, "BrandNew", None, None, false);
        assert_eq!(st_new.dir_walks_skipped, 0);
        // Outside a registered CFAPI sync root, create_dir_placeholder fails -> errors_skipped == 1,
        // proving we entered the creation/walk path instead of skipping.
        assert_eq!(st_new.errors_skipped, 1);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    #[ignore]
    fn bench_cold_watcher_parent_debounce_and_buf_ab() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_cold_watcher_verify_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cold = base.join("cold");
        let sync = base.join("sync");
        let cold_sub = cold.join("GameData");
        let sync_sub = sync.join("GameData");
        fs::create_dir_all(&cold_sub).unwrap();
        fs::create_dir_all(&sync_sub).unwrap();

        // Part 1: Parent-dir recursive walk cost A/B on a 2,000-file directory
        let file_count = 2_000usize;
        for i in 0..file_count {
            let name = format!("asset_{:04}.bin", i);
            let p_cold = cold_sub.join(&name);
            let p_sync = sync_sub.join(&name);
            fs::write(&p_cold, b"0123456789abcdef").unwrap();
            fs::copy(&p_cold, &p_sync).unwrap();
            let mt = fs::metadata(&p_cold).unwrap().modified().unwrap();
            fs::File::options()
                .write(true)
                .open(&p_sync)
                .unwrap()
                .set_modified(mt)
                .unwrap();
        }

        let t0 = Instant::now();
        let st_before = reconcile_single_path_inner(&cold, &sync, "GameData", None, None, true);
        let before_us = t0.elapsed().as_micros();

        let t1 = Instant::now();
        let st_after = reconcile_single_path_inner(&cold, &sync, "GameData", None, None, false);
        let after_us = t1.elapsed().as_micros();

        println!(
            "[VERIFY-1] 2000-file dir parent MODIFIED: before(walk)={} us (skipped={}) vs after(debounce-skip)={} us (skipped={}) -> {:.1}x faster",
            before_us,
            st_before.dir_walks_skipped,
            after_us,
            st_after.dir_walks_skipped,
            (before_us as f64) / (after_us.max(1) as f64)
        );
        assert_eq!(st_before.dir_walks_skipped, 0);
        assert_eq!(st_after.dir_walks_skipped, 1);

        // Part 2: Live NTFS ReadDirectoryChangesW event classification check
        let cold_wide = to_wide_path(&cold);
        let open_dir = || unsafe {
            CreateFileW(
                PCWSTR(cold_wide.as_ptr()),
                FILE_LIST_DIRECTORY.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
            .unwrap()
        };

        let h = open_dir();
        let raw_h = h.0 as isize;
        let stop = Arc::new(AtomicBool::new(false));
        let q = Arc::new((Mutex::new(ColdWatchQueue::new()), Condvar::new()));
        let w_stop = Arc::clone(&stop);
        let w_q = Arc::clone(&q);
        let handle_thread = thread::spawn(move || {
            cold_watcher_loop(raw_h, w_q, w_stop, COLD_WATCH_BUF_BYTES, None, None);
        });
        thread::sleep(Duration::from_millis(100));

        // Trigger child file write inside existing GameData + create a brand-new dir
        fs::write(cold_sub.join("patch_live.bin"), b"patched-payload").unwrap();
        fs::create_dir_all(cold.join("NewDLC")).unwrap();
        fs::write(cold.join("NewDLC").join("dlc.pak"), b"dlc-data").unwrap();
        thread::sleep(Duration::from_millis(250));

        stop.store(true, Ordering::SeqCst);
        unsafe {
            let _ = CancelIoEx(h, None);
        }
        let _ = handle_thread.join();
        unsafe {
            let _ = CloseHandle(h);
        }

        {
            let guard = q.0.lock().unwrap();
            let gamedata_ev = guard.pending.get("gamedata").map(|e| e.2);
            let child_ev = guard.pending.get("gamedata\\patch_live.bin").map(|e| e.2);
            let newdlc_ev = guard.pending.get("newdlc").map(|e| e.2);
            println!(
                "[VERIFY-2] Live NTFS events: overflow={} gamedata_structural={:?} child_structural={:?} newdlc_structural={:?} total_pending={}",
                guard.overflow, gamedata_ev, child_ev, newdlc_ev, guard.pending.len()
            );
            assert!(!guard.overflow);
            assert_eq!(child_ev, Some(true));
            assert_eq!(newdlc_ev, Some(true));
            if let Some(gd_struct) = gamedata_ev {
                assert!(
                    !gd_struct,
                    "existing parent dir GameData must only receive non-structural MODIFIED"
                );
            }
        }

        // Part 3: 64 KiB vs 256 KiB ReadDirectoryChangesW buffer overflow A/B under rapid burst
        let run_burst = |buf_bytes: usize, label: &str| -> (bool, usize, u128) {
            let burst_dir = base.join(format!("burst_{}", label));
            let _ = fs::remove_dir_all(&burst_dir);
            fs::create_dir_all(&burst_dir).unwrap();
            let wide = to_wide_path(&burst_dir);
            let bh = unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    FILE_LIST_DIRECTORY.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS,
                    None,
                )
                .unwrap()
            };
            let raw_bh = bh.0 as isize;
            let b_stop = Arc::new(AtomicBool::new(false));
            let b_q = Arc::new((Mutex::new(ColdWatchQueue::new()), Condvar::new()));
            let bw_stop = Arc::clone(&b_stop);
            let bw_q = Arc::clone(&b_q);
            let t = thread::spawn(move || {
                cold_watcher_loop(raw_bh, bw_q, bw_stop, buf_bytes, None, None);
            });
            thread::sleep(Duration::from_millis(100));

            // Hold queue mutex briefly (simulating cold_sync_loop draining) while firing 1,500
            // long-named file creates from 4 threads to stress the kernel notify buffer.
            let t_start = Instant::now();
            let lock_q = Arc::clone(&b_q);
            let blocker = thread::spawn(move || {
                thread::sleep(Duration::from_millis(5));
                let _g = lock_q.0.lock().unwrap();
                thread::sleep(Duration::from_millis(80));
            });

            let mut writers = Vec::new();
            for tid in 0..4usize {
                let d = burst_dir.clone();
                writers.push(thread::spawn(move || {
                    for i in 0..375usize {
                        let fname = format!(
                            "long_game_asset_bundle_subdirectory_payload_chunk_t{}_idx_{:04}.pak",
                            tid, i
                        );
                        let _ = fs::write(d.join(fname), b"x");
                    }
                }));
            }
            for w in writers {
                let _ = w.join();
            }
            let _ = blocker.join();
            let elapsed_ms = t_start.elapsed().as_millis();
            thread::sleep(Duration::from_millis(200));

            b_stop.store(true, Ordering::SeqCst);
            unsafe {
                let _ = CancelIoEx(bh, None);
            }
            let _ = t.join();
            unsafe {
                let _ = CloseHandle(bh);
            }
            let guard = b_q.0.lock().unwrap();
            let res = (guard.overflow, guard.pending.len(), elapsed_ms);
            drop(guard);
            let _ = fs::remove_dir_all(&burst_dir);
            res
        };

        let (ov64, n64, ms64) = run_burst(64 * 1024, "64k");
        let (ov256, n256, ms256) = run_burst(COLD_WATCH_BUF_BYTES, "256k");
        println!(
            "[VERIFY-3] 1500-file 4T burst (80ms queue contention): 64 KiB -> overflow={} captured={} ({} ms) | 256 KiB -> overflow={} captured={} ({} ms)",
            ov64, n64, ms64, ov256, n256, ms256
        );
        assert!(!ov256, "256 KiB buffer must not overflow under 1500-file burst");
        assert_eq!(n256, 1500, "256 KiB buffer should capture all 1500 files");

        let _ = fs::remove_dir_all(&base);
    }
}
