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
    CreateFileW, ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
    FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::CancelIoEx;

use crate::placeholder::{
    create_dir_placeholder, create_file_placeholder, is_placeholder_in_sync,
    update_placeholder_from_cold,
};
use crate::sync_root::to_wide_path;
use crate::writeback::DirtyTracker;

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
                    stats.conflicts_preserved += 1;
                    continue;
                }
                if let Err(e) = fs::remove_file(&sync_target) {
                    if is_lock_io_err(&e) {
                        stats.locked_skipped += 1;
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
                        stats.conflicts_preserved += 1;
                    } else {
                        match update_placeholder_from_cold(&cold_path, &sync_target, &rel_str) {
                            Ok(()) => stats.files_updated += 1,
                            Err(e) if is_lock_anyhow_err(&e) => stats.locked_skipped += 1,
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
                    stats.conflicts_preserved += 1;
                } else {
                    match fs::remove_file(&sync_path) {
                        Ok(()) => stats.files_deleted += 1,
                        Err(e) if is_lock_io_err(&e) => stats.locked_skipped += 1,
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
                            stats.conflicts_preserved += 1;
                        } else {
                            match update_placeholder_from_cold(&cold_path, &sync_target, &rel_str) {
                                Ok(()) => stats.files_updated += 1,
                                Err(e) if is_lock_anyhow_err(&e) => stats.locked_skipped += 1,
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
                    stats.conflicts_preserved += 1;
                } else {
                    match fs::remove_file(&sync_target) {
                        Ok(()) => stats.files_deleted += 1,
                        Err(e) if is_lock_io_err(&e) => stats.locked_skipped += 1,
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

struct ColdWatchQueue {
    /// `normalized_lower -> (orig_rel, last_seen)`
    pending: HashMap<String, (String, Instant)>,
    overflow: bool,
}

impl ColdWatchQueue {
    fn new() -> Self {
        Self {
            pending: HashMap::new(),
            overflow: false,
        }
    }

    fn push_paths(&mut self, paths: Vec<String>) {
        if paths.is_empty() {
            return;
        }
        let now = Instant::now();
        for p in paths {
            if p.is_empty() || p.ends_with(".tidecache.tmp") {
                continue;
            }
            let key = p.replace('/', "\\").to_lowercase();
            if self.pending.len() >= MAX_COLD_WATCH_PENDING && !self.pending.contains_key(&key) {
                self.pending.clear();
                self.overflow = true;
                return;
            }
            self.pending.insert(key, (p, now));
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
        let watcher_thread = thread::Builder::new()
            .name("tidecache-cold-watcher".to_string())
            .spawn(move || {
                cold_watcher_loop(raw_handle, w_queue, w_stop);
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
) {
    let mut buf = vec![0u8; 64 * 1024];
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

        if ok.is_err() || bytes_returned == 0 {
            if stop_flag.load(Ordering::SeqCst) {
                break;
            }
            {
                let mut q = queue.0.lock().unwrap_or_else(|e| e.into_inner());
                q.overflow = true;
            }
            queue.1.notify_one();
            thread::sleep(Duration::from_millis(200));
            continue;
        }

        let mut paths = Vec::new();
        let mut offset = 0usize;
        while offset < bytes_returned as usize {
            let info = unsafe { &*(buf.as_ptr().add(offset) as *const FILE_NOTIFY_INFORMATION) };
            let name_len_u16 = (info.FileNameLength as usize) / 2;
            let name_slice =
                unsafe { std::slice::from_raw_parts(info.FileName.as_ptr(), name_len_u16) };
            let rel_name = String::from_utf16_lossy(name_slice);
            if !rel_name.is_empty() && !rel_name.ends_with(".tidecache.tmp") {
                paths.push(rel_name);
            }
            if info.NextEntryOffset == 0 {
                break;
            }
            offset += info.NextEntryOffset as usize;
        }

        if !paths.is_empty() {
            {
                let mut q = queue.0.lock().unwrap_or_else(|e| e.into_inner());
                q.push_paths(paths);
            }
            queue.1.notify_one();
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
                .filter(|(_, (_, ts))| now.duration_since(*ts) >= debounce)
                .map(|(k, _)| k.clone())
                .collect();
            let mut ready = Vec::with_capacity(ready_keys.len());
            for k in ready_keys {
                if let Some((orig, _)) = q.pending.remove(&k) {
                    ready.push(orig);
                }
            }
            (ready, ov)
        };

        if overflowed {
            crate::tc_warn!(
                "RECONCILE",
                "cold_store watcher overflowed; requesting full reconcile pass"
            );
            if let Some(ref cb) = on_overflow {
                cb();
            }
        }

        if !ready.is_empty() {
            let mut agg = ReconcileStats::default();
            for rel in ready {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                let st = reconcile_single_path(&cold_store, &sync_root, &rel, Some(&dirty), inv_ref);
                if st.files_deleted > 0 {
                    if let Some(ref at) = access_tracker {
                        at.remove(&rel);
                    }
                }
                agg.dirs_added += st.dirs_added;
                agg.files_added += st.files_added;
                agg.files_updated += st.files_updated;
                agg.files_deleted += st.files_deleted;
                agg.conflicts_preserved += st.conflicts_preserved;
                agg.locked_skipped += st.locked_skipped;
                agg.errors_skipped += st.errors_skipped;
            }
            if agg.dirs_added > 0
                || agg.files_added > 0
                || agg.files_updated > 0
                || agg.files_deleted > 0
                || agg.conflicts_preserved > 0
            {
                crate::tc_info!(
                    "RECONCILE",
                    "event-driven cold sync: dirs={} added={} updated={} deleted={} conflicts={} locked={}",
                    agg.dirs_added,
                    agg.files_added,
                    agg.files_updated,
                    agg.files_deleted,
                    agg.conflicts_preserved,
                    agg.locked_skipped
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
    fn test_cold_watch_queue_dedup_tmp_skip_and_overflow() {
        let mut q = ColdWatchQueue::new();
        q.push_paths(vec![
            "a.bin".into(),
            "A.BIN".into(),
            ".save.tidecache.tmp".into(),
            "".into(),
        ]);
        assert_eq!(q.pending.len(), 1);
        assert!(!q.overflow);

        // Single-path self-write skip: matching (len, mtime) returns all-zero stats
        let base = std::env::temp_dir().join(format!("tidecache_reconcile_unit_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let cold = base.join("cold");
        let sync = base.join("sync");
        fs::create_dir_all(&cold).unwrap();
        fs::create_dir_all(&sync).unwrap();
        fs::write(cold.join("same.dat"), b"hello-world").unwrap();
        fs::copy(cold.join("same.dat"), sync.join("same.dat")).unwrap();
        // Match exact mtime
        let mtime = fs::metadata(cold.join("same.dat")).unwrap().modified().unwrap();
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
}
