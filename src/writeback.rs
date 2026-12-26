use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW,
    FindNextFileW, MoveFileExW, ReadDirectoryChangesW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED,
    FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_DIR_NAME,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FIND_FIRST_EX_LARGE_FETCH, MOVEFILE_REPLACE_EXISTING, OPEN_EXISTING, WIN32_FIND_DATAW,
};
use windows::Win32::System::IO::CancelIoEx;

use crate::placeholder::{
    convert_to_in_sync_placeholder, get_placeholder_identity, is_in_sync_from_find_data,
    is_placeholder_in_sync, probe_convert_lock, read_file_usn, set_in_sync_with_usn,
    update_placeholder_identity, PlaceholderExposeGuard,
};
use crate::sync_root::{to_wide, to_wide_path};

#[derive(Clone)]
struct DirtyEntry {
    orig_rel: String,
    dirty_at: Instant,
    retry_count: u32,
    next_retry_at: Instant,
    /// True only when `flusher_loop` observed a real `DeferredLocked` sharing violation
    /// since the last modification (`mark_dirty` clears this back to `false`).
    locked_deferred: bool,
}

const SELF_WRITE_SUPPRESS_TTL: Duration = Duration::from_secs(3);
const WRITE_STORM_WINDOW: Duration = Duration::from_secs(10);
/// Behavior-based retreat gate thresholds (zero extension hardcoding):
/// A pending dirty file is tolerated across Hot -> Cold Update Retreat ONLY when it is
/// (1) confirmed `DeferredLocked`, (2) quiescent (no new writes for >= 500 ms), and
/// (3) a small companion file (< 5 MiB). Any actively growing, unlocked, or large file blocks retreat.
pub const RETREAT_QUIESCENT_LOCK_MAX_BYTES: u64 = 5 * 1024 * 1024; // 5 MiB
pub const RETREAT_QUIESCENT_MIN_IDLE: Duration = Duration::from_millis(500);

#[derive(Default)]
struct WriteStormWindow {
    samples: VecDeque<(Instant, u64)>,
    window_bytes: u64,
    /// Tracks the last observed file size of currently dirty files so repeated `MODIFIED`
    /// events on the same growing file only contribute their incremental byte delta.
    tracked_sizes: HashMap<String, u64>,
}

impl WriteStormWindow {
    fn prune(&mut self, now: Instant) {
        while let Some(&(ts, bytes)) = self.samples.front() {
            if now.duration_since(ts) > WRITE_STORM_WINDOW {
                self.samples.pop_front();
                self.window_bytes = self.window_bytes.saturating_sub(bytes);
            } else {
                break;
            }
        }
    }

    fn record_bytes(&mut self, bytes: u64, now: Instant) {
        self.prune(now);
        if bytes == 0 {
            return;
        }
        self.samples.push_back((now, bytes));
        self.window_bytes = self.window_bytes.saturating_add(bytes);
    }

    fn record_file_size(&mut self, norm_key: &str, new_size: u64, now: Instant) {
        if self.tracked_sizes.len() >= 4096 && !self.tracked_sizes.contains_key(norm_key) {
            self.tracked_sizes.clear();
        }
        let delta = match self.tracked_sizes.get_mut(norm_key) {
            Some(prev) => {
                let d = if new_size >= *prev {
                    new_size - *prev
                } else {
                    new_size
                };
                *prev = new_size;
                d
            }
            None => {
                self.tracked_sizes.insert(norm_key.to_string(), new_size);
                new_size
            }
        };
        self.record_bytes(delta, now);
    }

    fn clear_file_size(&mut self, norm_key: &str) {
        self.tracked_sizes.remove(norm_key);
    }

    fn current_bytes(&mut self, now: Instant) -> u64 {
        self.prune(now);
        self.window_bytes
    }

    fn reset(&mut self) {
        self.samples.clear();
        self.window_bytes = 0;
        self.tracked_sizes.clear();
    }
}

#[derive(Default)]
struct SelfWriteSuppressor {
    files: HashMap<String, Instant>,
    dirs: HashMap<String, Instant>,
}

impl SelfWriteSuppressor {
    fn record(&mut self, norm_rel: &str, now: Instant) {
        if norm_rel.is_empty() {
            return;
        }
        if self.files.len() >= 256 {
            self.files
                .retain(|_, ts| now.duration_since(*ts) < SELF_WRITE_SUPPRESS_TTL);
        }
        if self.dirs.len() >= 128 {
            self.dirs
                .retain(|_, ts| now.duration_since(*ts) < SELF_WRITE_SUPPRESS_TTL);
        }
        self.files.insert(norm_rel.to_string(), now);
        if let Some((parent, _)) = norm_rel.rsplit_once('\\') {
            if !parent.is_empty() {
                self.dirs.insert(parent.to_string(), now);
            }
        }
    }

    fn is_suppressed(&self, norm_rel: &str, allow_dir_walk: bool, now: Instant) -> bool {
        if let Some(&ts) = self.files.get(norm_rel) {
            if now.duration_since(ts) < SELF_WRITE_SUPPRESS_TTL {
                return true;
            }
        }
        if !allow_dir_walk {
            if let Some(&ts) = self.dirs.get(norm_rel) {
                if now.duration_since(ts) < SELF_WRITE_SUPPRESS_TTL {
                    return true;
                }
            }
        }
        false
    }
}

pub struct DirtyTracker {
    dirty: Mutex<HashMap<String, DirtyEntry>>,
    pending_deletes: Mutex<HashMap<String, (String, Instant)>>,
    pending_renames: Mutex<Vec<(String, String, Instant)>>,
    self_cold_writes: Mutex<SelfWriteSuppressor>,
    write_storm: Mutex<WriteStormWindow>,
    read_window: Mutex<WriteStormWindow>,
    pub writebacks_completed: AtomicU64,
    pub writeback_errors: AtomicU64,
    pub writebacks_deferred_locked: AtomicU64,
    pub writebacks_toctou_retries: AtomicU64,
    pub writeback_bytes_written: AtomicU64,
    pub dehydrates_blocked: AtomicU64,
    pub deletes_propagated: AtomicU64,
    pub renames_propagated: AtomicU64,
    pub watcher_overflows: AtomicU64,
    pub cold_stale_writes_observed: AtomicU64,
    pub cold_stale_overwrites_skipped: AtomicU64,
    cold_health_cb: std::sync::OnceLock<Arc<dyn Fn(Option<(Option<i32>, String)>) + Send + Sync>>,
    writeback_flushed_cb: std::sync::OnceLock<Arc<dyn Fn(&str, u64) + Send + Sync>>,
    cold_mode_flag: std::sync::OnceLock<Arc<AtomicBool>>,
    stale_cold_skip_cb: std::sync::OnceLock<Arc<dyn Fn(&str) + Send + Sync>>,
}

impl DirtyTracker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            dirty: Mutex::new(HashMap::new()),
            pending_deletes: Mutex::new(HashMap::new()),
            pending_renames: Mutex::new(Vec::new()),
            self_cold_writes: Mutex::new(SelfWriteSuppressor::default()),
            write_storm: Mutex::new(WriteStormWindow::default()),
            read_window: Mutex::new(WriteStormWindow::default()),
            writebacks_completed: AtomicU64::new(0),
            writeback_errors: AtomicU64::new(0),
            writebacks_deferred_locked: AtomicU64::new(0),
            writebacks_toctou_retries: AtomicU64::new(0),
            writeback_bytes_written: AtomicU64::new(0),
            dehydrates_blocked: AtomicU64::new(0),
            deletes_propagated: AtomicU64::new(0),
            renames_propagated: AtomicU64::new(0),
            watcher_overflows: AtomicU64::new(0),
            cold_stale_writes_observed: AtomicU64::new(0),
            cold_stale_overwrites_skipped: AtomicU64::new(0),
            cold_health_cb: std::sync::OnceLock::new(),
            writeback_flushed_cb: std::sync::OnceLock::new(),
            cold_mode_flag: std::sync::OnceLock::new(),
            stale_cold_skip_cb: std::sync::OnceLock::new(),
        })
    }

    pub fn set_cold_health_cb(
        &self,
        cb: Arc<dyn Fn(Option<(Option<i32>, String)>) + Send + Sync>,
    ) {
        let _ = self.cold_health_cb.set(cb);
    }

    pub fn set_writeback_flushed_cb(&self, cb: Arc<dyn Fn(&str, u64) + Send + Sync>) {
        let _ = self.writeback_flushed_cb.set(cb);
    }

    pub fn set_cold_mode_flag(&self, flag: Arc<AtomicBool>) {
        let _ = self.cold_mode_flag.set(flag);
    }

    pub fn is_cold_mode(&self) -> bool {
        self.cold_mode_flag
            .get()
            .map(|f| f.load(Ordering::Acquire))
            .unwrap_or(false)
    }

    pub fn set_stale_cold_skip_cb(&self, cb: Arc<dyn Fn(&str) + Send + Sync>) {
        let _ = self.stale_cold_skip_cb.set(cb);
    }

    fn report_stale_cold_skip(&self, rel_path: &str) {
        if let Some(cb) = self.stale_cold_skip_cb.get() {
            cb(rel_path);
        }
    }

    /// Record CFAPI hydration read bytes into a 10s sliding window for read-only
    /// retreat I/O profile telemetry (`probe_retreat_io_profile`).
    pub fn record_cfapi_read_bytes(&self, bytes: u64) {
        self.read_window
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_bytes(bytes, Instant::now());
    }

    /// Total CFAPI hydration read bytes observed within the last 10 seconds.
    pub fn cfapi_read_window_bytes(&self) -> u64 {
        self.read_window
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current_bytes(Instant::now())
    }

    fn report_writeback_flushed(&self, rel_path: &str, bytes_written: u64) {
        if bytes_written > 0 {
            if let Some(cb) = self.writeback_flushed_cb.get() {
                cb(rel_path, bytes_written);
            }
        }
    }

    /// Record observed size of a dirty file in Hot mode into the 10s sliding write-storm window.
    pub fn record_hot_dirty_size(&self, rel_path: &str, new_size: u64) {
        let key = Self::normalize(rel_path);
        if key.is_empty() || key.ends_with(".tidecache.tmp") {
            return;
        }
        self.write_storm
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_file_size(&key, new_size, Instant::now());
    }

    /// Directly add dirty write bytes into the 10s sliding write-storm window (used by tests/direct callers).
    pub fn record_hot_write_bytes(&self, bytes: u64) {
        self.write_storm
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_bytes(bytes, Instant::now());
    }

    /// Total dirty write bytes recorded within the last 10 seconds.
    pub fn hot_write_window_bytes(&self) -> u64 {
        self.write_storm
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current_bytes(Instant::now())
    }

    /// Clear the 10s sliding write-storm window (e.g. after Update Retreat or mode switch).
    pub fn reset_hot_write_window(&self) {
        self.write_storm
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset();
    }

    /// Pure behavior-based check (zero filename/extension hardcoding):
    /// Returns `true` when `entry` is a small (`< 5 MiB`), quiescent (no writes for >= `min_idle`),
    /// confirmed `DeferredLocked` companion handle (such as a launcher's resident lock/log handle)
    /// that should not stall an Update Retreat.
    fn is_quiescent_locked_companion(
        sync_root: &Path,
        entry: &DirtyEntry,
        now: Instant,
        min_idle: Duration,
    ) -> bool {
        if !entry.locked_deferred {
            return false;
        }
        if now.duration_since(entry.dirty_at) < min_idle {
            return false;
        }
        match fs::metadata(sync_root.join(&entry.orig_rel)) {
            Ok(m) => m.is_file() && m.len() < RETREAT_QUIESCENT_LOCK_MAX_BYTES,
            Err(_) => false,
        }
    }

    /// Count of pending dirty/delete/rename operations that MUST block an Update Retreat:
    /// all pending deletes/renames plus any dirty file that is NOT a small, quiescent,
    /// confirmed-locked companion handle.
    pub fn retreat_blocking_pending_count(&self, sync_root: &Path) -> usize {
        self.retreat_blocking_pending_count_with_idle(sync_root, RETREAT_QUIESCENT_MIN_IDLE)
    }

    pub fn retreat_blocking_pending_count_with_idle(
        &self,
        sync_root: &Path,
        min_idle: Duration,
    ) -> usize {
        let now = Instant::now();
        let d = {
            let guard = self.dirty.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .values()
                .filter(|e| !Self::is_quiescent_locked_companion(sync_root, e, now, min_idle))
                .count()
        };
        let del = self
            .pending_deletes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        let ren = self
            .pending_renames
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        d + del + ren
    }

    /// Sample up to `limit` retreat-blocking pending paths for diagnostic logging.
    pub fn sample_retreat_blocking_paths(&self, sync_root: &Path, limit: usize) -> Vec<String> {
        if limit == 0 {
            return Vec::new();
        }
        let now = Instant::now();
        let mut out = Vec::with_capacity(limit);
        {
            let guard = self.dirty.lock().unwrap_or_else(|e| e.into_inner());
            let mut items: Vec<&str> = guard
                .values()
                .filter(|e| {
                    !Self::is_quiescent_locked_companion(
                        sync_root,
                        e,
                        now,
                        RETREAT_QUIESCENT_MIN_IDLE,
                    )
                })
                .map(|e| e.orig_rel.as_str())
                .collect();
            items.sort_unstable();
            for p in items {
                if out.len() >= limit {
                    return out;
                }
                out.push(p.to_string());
            }
        }
        {
            let del = self
                .pending_deletes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut items: Vec<&str> = del.values().map(|(orig, _)| orig.as_str()).collect();
            items.sort_unstable();
            for p in items {
                if out.len() >= limit {
                    return out;
                }
                out.push(format!("[del] {}", p));
            }
        }
        {
            let ren = self
                .pending_renames
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (old_rel, new_rel, _) in ren.iter() {
                if out.len() >= limit {
                    return out;
                }
                out.push(format!("[ren] {} -> {}", old_rel, new_rel));
            }
        }
        out
    }

    fn report_cold_health(&self, err: Option<(Option<i32>, String)>) {
        if let Some(cb) = self.cold_health_cb.get() {
            cb(err);
        }
    }

    pub fn normalize(rel: &str) -> String {
        rel.replace('/', "\\").trim_start_matches('\\').to_lowercase()
    }

    fn clean_orig(rel: &str) -> String {
        rel.replace('/', "\\").trim_start_matches('\\').to_string()
    }

    pub fn mark_dirty(&self, rel_path: &str) {
        let key = Self::normalize(rel_path);
        if key.is_empty() || key.ends_with(".tidecache.tmp") {
            return;
        }
        // Cancel any pending delete for this path (handles delete-then-recreate save pattern)
        {
            let mut del = self.pending_deletes.lock().unwrap_or_else(|e| e.into_inner());
            del.remove(&key);
        }
        let now = Instant::now();
        let mut guard = self.dirty.lock().unwrap_or_else(|e| e.into_inner());
        let orig_rel = Self::clean_orig(rel_path);
        // Preserve existing retry_count & next_retry_at when an already-tracked file
        // receives continuous appends (e.g., active game logs), so exponential backoff
        // is not defeated on every write.
        if let Some(existing) = guard.get_mut(&key) {
            existing.orig_rel = orig_rel;
            existing.dirty_at = now;
            existing.locked_deferred = false;
        } else {
            guard.insert(
                key,
                DirtyEntry {
                    orig_rel,
                    dirty_at: now,
                    retry_count: 0,
                    next_retry_at: now,
                    locked_deferred: false,
                },
            );
        }
    }

    pub fn mark_deleted(&self, rel_path: &str) {
        let key = Self::normalize(rel_path);
        if key.is_empty() || key.ends_with(".tidecache.tmp") {
            return;
        }
        let mut del = self.pending_deletes.lock().unwrap_or_else(|e| e.into_inner());
        del.insert(key, (Self::clean_orig(rel_path), Instant::now()));
    }

    pub fn mark_renamed(&self, old_rel: &str, new_rel: &str) {
        let old_clean = Self::clean_orig(old_rel);
        let new_clean = Self::clean_orig(new_rel);
        let new_key = Self::normalize(&new_clean);
        if new_key.is_empty() || new_key.ends_with(".tidecache.tmp") {
            return;
        }
        {
            let mut del = self.pending_deletes.lock().unwrap_or_else(|e| e.into_inner());
            del.remove(&new_key);
        }
        let mut ren = self.pending_renames.lock().unwrap_or_else(|e| e.into_inner());
        ren.push((old_clean, new_clean, Instant::now()));
    }

    pub fn is_dirty(&self, rel_path: &str) -> bool {
        let key = Self::normalize(rel_path);
        let guard = self.dirty.lock().unwrap_or_else(|e| e.into_inner());
        guard.contains_key(&key)
    }

    /// Remove a path from the in-memory dirty map without touching disk.
    /// Used by integration tests to simulate a `ReadDirectoryChangesW` missed event.
    pub fn forget_dirty_for_test(&self, rel_path: &str) {
        let key = Self::normalize(rel_path);
        let mut guard = self.dirty.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&key);
    }

    /// Record a cold-store mutation initiated by `WritebackService` so `ColdStoreWatcher`
    /// suppresses its own echo events for a short window (`SELF_WRITE_SUPPRESS_TTL`).
    pub fn record_self_cold_write(&self, rel_path: &str) {
        let key = Self::normalize(rel_path);
        if key.is_empty() {
            return;
        }
        self.self_cold_writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(&key, Instant::now());
    }

    /// Returns `true` if `rel_path` was recently mutated on `cold_store` by `WritebackService`
    /// itself (or is a non-structural `MODIFIED` event on its immediate parent directory).
    pub fn is_self_cold_write_suppressed(&self, rel_path: &str, allow_dir_walk: bool) -> bool {
        let key = Self::normalize(rel_path);
        if key.is_empty() {
            return false;
        }
        self.self_cold_writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_suppressed(&key, allow_dir_walk, Instant::now())
    }

    pub fn pending_len(&self) -> usize {
        let d = self.dirty.lock().unwrap_or_else(|e| e.into_inner()).len();
        let del = self
            .pending_deletes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        let ren = self
            .pending_renames
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        d + del + ren
    }

    /// Return up to `limit` sample relative paths currently pending writeback/delete/rename,
    /// for actionable user feedback when a `Hot -> Cold` switch is blocked.
    pub fn sample_pending_paths(&self, limit: usize) -> Vec<String> {
        if limit == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(limit);
        {
            let guard = self.dirty.lock().unwrap_or_else(|e| e.into_inner());
            let mut items: Vec<&str> = guard.values().map(|e| e.orig_rel.as_str()).collect();
            items.sort_unstable();
            for p in items {
                if out.len() >= limit {
                    return out;
                }
                out.push(p.to_string());
            }
        }
        {
            let del = self
                .pending_deletes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut items: Vec<&str> = del.values().map(|(orig, _)| orig.as_str()).collect();
            items.sort_unstable();
            for p in items {
                if out.len() >= limit {
                    return out;
                }
                out.push(format!("[del] {}", p));
            }
        }
        {
            let ren = self
                .pending_renames
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (old_rel, new_rel, _) in ren.iter() {
                if out.len() >= limit {
                    return out;
                }
                out.push(format!("[ren] {} -> {}", old_rel, new_rel));
            }
        }
        out
    }

    /// Remap any tracked dirty entries under `old_prefix\` to `new_prefix\` when a
    /// directory placeholder is renamed while files inside it have unsaved edits.
    pub fn migrate_prefix(&self, old_rel: &str, new_rel: &str) {
        let old_prefix = format!("{}\\", Self::normalize(old_rel).trim_end_matches('\\'));
        let new_orig_prefix = format!("{}\\", Self::clean_orig(new_rel).trim_end_matches('\\'));
        let mut guard = self.dirty.lock().unwrap_or_else(|e| e.into_inner());
        let to_move: Vec<(String, DirtyEntry)> = guard
            .iter()
            .filter(|(k, _)| k.starts_with(&old_prefix))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (old_k, mut entry) in to_move {
            guard.remove(&old_k);
            let suffix_orig = entry
                .orig_rel
                .get(old_prefix.len()..)
                .unwrap_or("")
                .to_string();
            let new_orig = format!("{}{}", new_orig_prefix, suffix_orig);
            let new_k = Self::normalize(&new_orig);
            entry.orig_rel = new_orig;
            guard.insert(new_k, entry);
        }
    }

    pub fn record_blocked_dehydrate(&self) {
        self.dehydrates_blocked.fetch_add(1, Ordering::Relaxed);
    }

    pub fn take_ready(&self, debounce: Duration, ignore_backoff: bool) -> Vec<(String, String, Instant)> {
        let now = Instant::now();
        let guard = self.dirty.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .filter(|(_, e)| {
                now.duration_since(e.dirty_at) >= debounce
                    && (ignore_backoff || now >= e.next_retry_at)
            })
            .map(|(k, e)| (k.clone(), e.orig_rel.clone(), e.dirty_at))
            .collect()
    }

    pub fn clear_if_unchanged(&self, norm_key: &str, expected_ts: Instant) {
        let removed = {
            let mut guard = self.dirty.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get(norm_key) {
                if entry.dirty_at == expected_ts {
                    guard.remove(norm_key);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if removed {
            self.write_storm
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear_file_size(norm_key);
        }
    }

    /// Record a real `DeferredLocked` sharing violation for `norm_key` and apply exponential backoff.
    pub fn record_deferred_locked(&self, norm_key: &str) -> u32 {
        let mut guard = self.dirty.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_mut(norm_key) {
            entry.locked_deferred = true;
            entry.retry_count = entry.retry_count.saturating_add(1);
            let secs = (1u64 << entry.retry_count.min(6)).min(60);
            entry.next_retry_at = Instant::now() + Duration::from_secs(secs);
            entry.retry_count
        } else {
            0
        }
    }

    /// Apply exponential backoff (2s -> 4s -> 8s -> 16s -> 32s -> 60s cap) on retryable I/O errors.
    /// Explicitly clears `locked_deferred` so an I/O error is never misclassified as a quiescent lock.
    pub fn record_retry_backoff(&self, norm_key: &str) -> u32 {
        let mut guard = self.dirty.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_mut(norm_key) {
            entry.locked_deferred = false;
            entry.retry_count = entry.retry_count.saturating_add(1);
            let secs = (1u64 << entry.retry_count.min(6)).min(60);
            entry.next_retry_at = Instant::now() + Duration::from_secs(secs);
            entry.retry_count
        } else {
            0
        }
    }

    pub fn take_ready_deletes(&self, debounce: Duration) -> Vec<(String, String)> {
        let now = Instant::now();
        let mut guard = self.pending_deletes.lock().unwrap_or_else(|e| e.into_inner());
        let ready_keys: Vec<String> = guard
            .iter()
            .filter(|(_, (_, ts))| now.duration_since(*ts) >= debounce)
            .map(|(k, _)| k.clone())
            .collect();
        let mut out = Vec::with_capacity(ready_keys.len());
        for k in ready_keys {
            if let Some((orig, _)) = guard.remove(&k) {
                out.push((k, orig));
            }
        }
        out
    }

    pub fn take_ready_renames(&self, debounce: Duration) -> Vec<(String, String)> {
        let now = Instant::now();
        let mut guard = self.pending_renames.lock().unwrap_or_else(|e| e.into_inner());
        let mut ready = Vec::new();
        let mut keep = Vec::new();
        for (old, new, ts) in guard.drain(..) {
            if now.duration_since(ts) >= debounce {
                ready.push((old, new));
            } else {
                keep.push((old, new, ts));
            }
        }
        *guard = keep;
        ready
    }
}

#[derive(Debug, Clone)]
enum RawFsEvent {
    Changed(String),
    Removed(String),
    Renamed(String, String),
}

/// Hard cap on queued raw watcher events so extreme patch storms never grow memory unboundedly.
const MAX_RAW_EVENTS: usize = 65_536;

struct RawEventQueue {
    events: VecDeque<RawFsEvent>,
    overflow_rescan: bool,
    flush_req_seq: u64,
    flush_done_seq: u64,
}

impl RawEventQueue {
    fn new() -> Self {
        Self {
            events: VecDeque::new(),
            overflow_rescan: false,
            flush_req_seq: 0,
            flush_done_seq: 0,
        }
    }

    fn push_batch(&mut self, batch: Vec<RawFsEvent>, tracker: &DirtyTracker) {
        if batch.is_empty() {
            return;
        }
        if self.events.len().saturating_add(batch.len()) > MAX_RAW_EVENTS {
            self.events.clear();
            self.overflow_rescan = true;
            tracker.watcher_overflows.fetch_add(1, Ordering::Relaxed);
            crate::tc_warn!(
                "WATCHER",
                "raw event queue exceeded {} entries; scheduling async dirty rescan",
                MAX_RAW_EVENTS
            );
            return;
        }
        self.events.extend(batch);
    }
}

/// Cloneable handle allowing external controllers (such as `EntryController` during
/// `Hot -> Cold` dirty-drain gates) to trigger an immediate synchronous writeback flush.
#[derive(Clone)]
pub struct WritebackFlushHandle {
    raw_events: Arc<(Mutex<RawEventQueue>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
}

impl WritebackFlushHandle {
    /// Wake the writeback flusher to immediately drain raw events and flush all non-locked
    /// dirty/renamed/deleted items (ignoring debounce and backoff), waiting up to `timeout`.
    pub fn flush_now_sync(&self, timeout: Duration) {
        if self.stop_flag.load(Ordering::SeqCst) {
            return;
        }
        let target_seq = {
            let mut q = self.raw_events.0.lock().unwrap_or_else(|e| e.into_inner());
            q.flush_req_seq = q.flush_req_seq.wrapping_add(1);
            if q.flush_req_seq == 0 {
                q.flush_req_seq = 1;
            }
            q.flush_req_seq
        };
        self.raw_events.1.notify_all();

        let deadline = Instant::now() + timeout;
        let mut q = self.raw_events.0.lock().unwrap_or_else(|e| e.into_inner());
        while q.flush_done_seq != target_seq && !self.stop_flag.load(Ordering::SeqCst) {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait = deadline.saturating_duration_since(now);
            let (guard, res) = self
                .raw_events
                .1
                .wait_timeout(q, wait)
                .unwrap_or_else(|e| e.into_inner());
            q = guard;
            if res.timed_out() {
                break;
            }
        }
    }
}

pub struct WritebackService {
    sync_root: PathBuf,
    tracker: Arc<DirtyTracker>,
    stop_flag: Arc<AtomicBool>,
    watcher_done: Arc<AtomicBool>,
    raw_events: Arc<(Mutex<RawEventQueue>, Condvar)>,
    dir_handle_raw: isize,
    watcher_thread: Option<JoinHandle<()>>,
    flusher_thread: Option<JoinHandle<()>>,
    recovery_thread: Option<JoinHandle<()>>,
}

impl WritebackService {
    pub fn start(
        sync_root: PathBuf,
        cold_store: PathBuf,
        tracker: Arc<DirtyTracker>,
        debounce_ms: u64,
        verbose: bool,
        on_cold_change: Option<Arc<dyn Fn(Option<&str>) -> bool + Send + Sync>>,
        access_tracker: Option<Arc<crate::eviction::AccessTracker>>,
    ) -> Result<Self> {
        Self::start_with_options(
            sync_root,
            cold_store,
            tracker,
            debounce_ms,
            verbose,
            on_cold_change,
            access_tracker,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_with_options(
        sync_root: PathBuf,
        cold_store: PathBuf,
        tracker: Arc<DirtyTracker>,
        debounce_ms: u64,
        verbose: bool,
        on_cold_change: Option<Arc<dyn Fn(Option<&str>) -> bool + Send + Sync>>,
        access_tracker: Option<Arc<crate::eviction::AccessTracker>>,
        defer_recovery: bool,
    ) -> Result<Self> {
        let root_wide = to_wide_path(&sync_root);
        let handle = unsafe {
            CreateFileW(
                PCWSTR(root_wide.as_ptr()),
                FILE_LIST_DIRECTORY.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
            .with_context(|| {
                format!(
                    "CreateFileW failed for ReadDirectoryChangesW on {}",
                    sync_root.display()
                )
            })?
        };

        let stop_flag = Arc::new(AtomicBool::new(false));
        let watcher_done = Arc::new(AtomicBool::new(false));
        let raw_events = Arc::new((Mutex::new(RawEventQueue::new()), Condvar::new()));
        let raw_handle = handle.0 as isize;

        let watcher_stop = Arc::clone(&stop_flag);
        let watcher_done_flag = Arc::clone(&watcher_done);
        let watcher_tracker = Arc::clone(&tracker);
        let watcher_events = Arc::clone(&raw_events);
        let watcher_thread = thread::Builder::new()
            .name("tidecache-watcher".to_string())
            .spawn(move || {
                watcher_loop(
                    raw_handle,
                    watcher_tracker,
                    watcher_events,
                    watcher_stop,
                    verbose,
                );
                watcher_done_flag.store(true, Ordering::Release);
            })?;

        let flusher_stop = Arc::clone(&stop_flag);
        let flusher_tracker = Arc::clone(&tracker);
        let flusher_sync_root = sync_root.clone();
        let flusher_events = Arc::clone(&raw_events);
        let debounce = Duration::from_millis(debounce_ms);
        let flusher_thread = thread::Builder::new()
            .name("tidecache-writeback".to_string())
            .spawn(move || {
                flusher_loop(
                    flusher_sync_root,
                    cold_store,
                    flusher_tracker,
                    flusher_events,
                    flusher_stop,
                    debounce,
                    verbose,
                    on_cold_change,
                    access_tracker,
                );
            })?;

        let mut svc = Self {
            sync_root,
            tracker,
            stop_flag,
            watcher_done,
            raw_events,
            dir_handle_raw: raw_handle,
            watcher_thread: Some(watcher_thread),
            flusher_thread: Some(flusher_thread),
            recovery_thread: None,
        };
        if !defer_recovery {
            svc.spawn_startup_recovery(None);
        }
        Ok(svc)
    }

    /// Launch the asynchronous leftover `NOT_IN_SYNC` startup crash-recovery scan.
    /// When `wait_while` is provided and returns `true` (e.g., while an initial `Cold -> Hot`
    /// `pre-Hot alignment` reconcile is in flight), recovery yields in 50 ms steps (up to 30 s,
    /// cancellable via `stop_flag`) so startup `Cold -> Hot` never contends with recovery I/O.
    pub fn spawn_startup_recovery(
        &mut self,
        wait_while: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) {
        if self.recovery_thread.is_some() {
            return;
        }
        let recovery_stop = Arc::clone(&self.stop_flag);
        let recovery_tracker = Arc::clone(&self.tracker);
        let recovery_sync_root = self.sync_root.clone();
        self.recovery_thread = thread::Builder::new()
            .name("tidecache-recovery".to_string())
            .spawn(move || {
                if let Some(ref pred) = wait_while {
                    let wait_start = Instant::now();
                    let max_wait = Duration::from_secs(30);
                    while pred() && wait_start.elapsed() < max_wait {
                        if recovery_stop.load(Ordering::Relaxed) {
                            return;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                }
                if recovery_stop.load(Ordering::Relaxed) {
                    return;
                }
                let t0 = Instant::now();
                let recovered = scan_dirty_placeholders_cancellable(
                    &recovery_sync_root,
                    &recovery_tracker,
                    &recovery_stop,
                );
                let elapsed_ms = t0.elapsed().as_millis();
                if recovered > 0 {
                    crate::tc_info!(
                        "WRITEBACK",
                        "startup recovery queued {} leftover NOT_IN_SYNC file(s) in {}ms",
                        recovered,
                        elapsed_ms
                    );
                }
            })
            .ok();
    }

    pub fn flush_handle(&self) -> WritebackFlushHandle {
        WritebackFlushHandle {
            raw_events: Arc::clone(&self.raw_events),
            stop_flag: Arc::clone(&self.stop_flag),
        }
    }

    pub fn flush_now_sync(&self, timeout: Duration) {
        self.flush_handle().flush_now_sync(timeout);
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.raw_events.1.notify_all();
        if self.dir_handle_raw != 0 {
            let h = HANDLE(self.dir_handle_raw as *mut _);
            // Retry CancelIoEx briefly until watcher_loop exits so a narrow race between
            // checking `stop_flag` and entering `ReadDirectoryChangesW` can never hang shutdown.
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
        if let Some(t) = self.recovery_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.watcher_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.flusher_thread.take() {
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

impl Drop for WritebackService {
    fn drop(&mut self) {
        self.stop();
    }
}

const DIRTY_SCAN_WORKERS: usize = 4;
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

/// Walk Sync Root without triggering hydration and queue any `NOT_IN_SYNC` or plain files.
/// Used on startup crash recovery and after `ReadDirectoryChangesW` buffer overflow.
///
/// Uses 4 worker threads + thread-scoped `PHCM_EXPOSE_PLACEHOLDERS` (`FindFirstFileExW` +
/// `CfGetPlaceholderStateFromAttributeTag`) to check `CF_PLACEHOLDER_STATE_IN_SYNC` with zero
/// per-file `CreateFileW` syscalls, falling back automatically to handle-based
/// `is_placeholder_in_sync` if `RtlSetThreadPlaceholderCompatibilityMode` is unavailable.
pub fn scan_dirty_placeholders(sync_root: &Path, tracker: &DirtyTracker) -> usize {
    scan_dirty_placeholders_impl(sync_root, tracker, None)
}

fn scan_dirty_placeholders_cancellable(
    sync_root: &Path,
    tracker: &DirtyTracker,
    stop_flag: &AtomicBool,
) -> usize {
    scan_dirty_placeholders_impl(sync_root, tracker, Some(stop_flag))
}

fn scan_dirty_placeholders_impl(
    sync_root: &Path,
    tracker: &DirtyTracker,
    stop_flag: Option<&AtomicBool>,
) -> usize {
    if stop_flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false) {
        return 0;
    }
    if !sync_root.exists() {
        return 0;
    }

    struct ScanQueueState {
        pending: VecDeque<(PathBuf, String)>,
        active: usize,
    }

    let queue = (
        Mutex::new(ScanQueueState {
            pending: VecDeque::from([(sync_root.to_path_buf(), String::new())]),
            active: 0,
        }),
        Condvar::new(),
    );
    let total_found = AtomicUsize::new(0);

    thread::scope(|s| {
        for _ in 0..DIRTY_SCAN_WORKERS {
            s.spawn(|| {
                let expose_guard = PlaceholderExposeGuard::enter();
                let fast_mode = expose_guard.is_active();
                let mut local_subdirs: Vec<(PathBuf, String)> = Vec::new();
                let mut local_found = 0usize;

                loop {
                    let next_item = {
                        let mut q = queue.0.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if stop_flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false) {
                                break None;
                            }
                            if let Some(item) = q.pending.pop_front() {
                                q.active += 1;
                                break Some(item);
                            }
                            if q.active == 0 {
                                break None;
                            }
                            q = queue.1.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                    };

                    let Some((cur_dir, rel_prefix)) = next_item else {
                        break;
                    };

                    local_subdirs.clear();
                    if fast_mode {
                        scan_dirty_dir_fast(
                            &cur_dir,
                            &rel_prefix,
                            tracker,
                            stop_flag,
                            &mut local_subdirs,
                            &mut local_found,
                        );
                    } else {
                        scan_dirty_dir_fallback(
                            &cur_dir,
                            &rel_prefix,
                            tracker,
                            stop_flag,
                            &mut local_subdirs,
                            &mut local_found,
                        );
                    }

                    {
                        let mut q = queue.0.lock().unwrap_or_else(|e| e.into_inner());
                        q.active -= 1;
                        if !stop_flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false) {
                            for sd in local_subdirs.drain(..) {
                                q.pending.push_back(sd);
                            }
                        } else {
                            local_subdirs.clear();
                        }
                        queue.1.notify_all();
                    }
                }

                if local_found > 0 {
                    total_found.fetch_add(local_found, Ordering::Relaxed);
                }
            });
        }
    });

    total_found.load(Ordering::Relaxed)
}

fn build_find_pattern(dir: &Path) -> Vec<u16> {
    let raw = dir.to_string_lossy();
    let trimmed = raw.trim_end_matches(['\\', '/']);
    let mut pattern = if trimmed.starts_with(r"\\?\") || trimmed.starts_with(r"\\.\") {
        trimmed.to_string()
    } else if let Some(unc) = trimmed.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{}", unc)
    } else {
        format!(r"\\?\{}", trimmed)
    };
    pattern.push_str(r"\*");
    to_wide(&pattern)
}

fn scan_dirty_dir_fast(
    cur: &Path,
    rel_prefix: &str,
    tracker: &DirtyTracker,
    stop_flag: Option<&AtomicBool>,
    out_subdirs: &mut Vec<(PathBuf, String)>,
    found: &mut usize,
) {
    let pattern = build_find_pattern(cur);
    let mut fd = WIN32_FIND_DATAW::default();
    let handle = match unsafe {
        FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoBasic,
            (&mut fd as *mut WIN32_FIND_DATAW).cast(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    } {
        Ok(h) => h,
        Err(_) => return,
    };

    loop {
        if stop_flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false) {
            break;
        }
        let name_len = fd
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(fd.cFileName.len());
        let name_slice = &fd.cFileName[..name_len];
        let is_dot = (name_len == 1 && name_slice[0] == b'.' as u16)
            || (name_len == 2 && name_slice[0] == b'.' as u16 && name_slice[1] == b'.' as u16);

        if !is_dot && name_len > 0 {
            let attrs = fd.dwFileAttributes;
            let tag = fd.dwReserved0;
            let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
            let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;

            if is_dir {
                // Skip NTFS junctions (e.g., auto-passthrough dirs) and symlinks,
                // while still recursing into Cloud Files directory placeholders.
                let is_link_or_junction = is_reparse
                    && (tag == IO_REPARSE_TAG_MOUNT_POINT || tag == IO_REPARSE_TAG_SYMLINK);
                if !is_link_or_junction {
                    let file_name = OsString::from_wide(name_slice);
                    let name_str = file_name.to_string_lossy();
                    let rel_str = if rel_prefix.is_empty() {
                        name_str.into_owned()
                    } else {
                        format!("{}\\{}", rel_prefix, name_str)
                    };
                    out_subdirs.push((cur.join(&file_name), rel_str));
                }
            } else {
                let is_symlink = is_reparse && tag == IO_REPARSE_TAG_SYMLINK;
                if !is_symlink && !is_in_sync_from_find_data(attrs, tag) {
                    let file_name = OsString::from_wide(name_slice);
                    let name_str = file_name.to_string_lossy();
                    let rel_str = if rel_prefix.is_empty() {
                        name_str.into_owned()
                    } else {
                        format!("{}\\{}", rel_prefix, name_str)
                    };
                    tracker.mark_dirty(&rel_str);
                    *found += 1;
                }
            }
        }

        if unsafe { FindNextFileW(handle, &mut fd) }.is_err() {
            break;
        }
    }

    unsafe {
        let _ = FindClose(handle);
    }
}

fn scan_dirty_dir_fallback(
    cur: &Path,
    rel_prefix: &str,
    tracker: &DirtyTracker,
    stop_flag: Option<&AtomicBool>,
    out_subdirs: &mut Vec<(PathBuf, String)>,
    found: &mut usize,
) {
    let Ok(rd) = fs::read_dir(cur) else {
        return;
    };
    for entry in rd.flatten() {
        if stop_flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false) {
            return;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let file_name = entry.file_name();
        let name_str = file_name.to_string_lossy();
        let rel_str = if rel_prefix.is_empty() {
            name_str.into_owned()
        } else {
            format!("{}\\{}", rel_prefix, name_str)
        };
        let path = entry.path();
        if ft.is_dir() {
            out_subdirs.push((path, rel_str));
        } else if ft.is_file() && !is_placeholder_in_sync(&path).unwrap_or(true) {
            tracker.mark_dirty(&rel_str);
            *found += 1;
        }
    }
}

fn watcher_loop(
    raw_handle: isize,
    tracker: Arc<DirtyTracker>,
    raw_events: Arc<(Mutex<RawEventQueue>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
    _verbose: bool,
) {
    // Larger 256 KiB kernel buffer + zero inline CFAPI/metadata syscalls eliminates
    // ERROR_NOTIFY_ENUM_DIR overflows during hydration bursts and game patches.
    let mut buf = vec![0u8; 256 * 1024];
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
                    | FILE_NOTIFY_CHANGE_ATTRIBUTES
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
            // Buffer overflow (ERROR_NOTIFY_ENUM_DIR) or transient read error:
            // delegate async dirty rescan to flusher_loop so watcher_loop immediately
            // re-posts ReadDirectoryChangesW without stalling.
            tracker.watcher_overflows.fetch_add(1, Ordering::Relaxed);
            {
                let mut q = raw_events.0.lock().unwrap_or_else(|e| e.into_inner());
                q.overflow_rescan = true;
            }
            raw_events.1.notify_one();
            crate::tc_warn!(
                "WATCHER",
                "buffer overflow/reset detected ({:?}); scheduled async dirty rescan",
                ok.err()
            );
            thread::sleep(Duration::from_millis(50));
            continue;
        }

        let mut batch: Vec<RawFsEvent> = Vec::new();
        let mut offset = 0usize;
        let mut pending_old_name: Option<String> = None;

        while offset < bytes_returned as usize {
            let info = unsafe { &*(buf.as_ptr().add(offset) as *const FILE_NOTIFY_INFORMATION) };
            let name_len_u16 = (info.FileNameLength as usize) / 2;
            let name_slice =
                unsafe { std::slice::from_raw_parts(info.FileName.as_ptr(), name_len_u16) };
            let rel_name = String::from_utf16_lossy(name_slice);

            match info.Action {
                FILE_ACTION_RENAMED_OLD_NAME => {
                    pending_old_name = Some(rel_name);
                }
                FILE_ACTION_RENAMED_NEW_NAME => {
                    if let Some(old_name) = pending_old_name.take() {
                        batch.push(RawFsEvent::Renamed(old_name, rel_name.clone()));
                    }
                    batch.push(RawFsEvent::Changed(rel_name));
                }
                FILE_ACTION_REMOVED => {
                    batch.push(RawFsEvent::Removed(rel_name));
                }
                FILE_ACTION_ADDED | FILE_ACTION_MODIFIED => {
                    batch.push(RawFsEvent::Changed(rel_name));
                }
                _ => {}
            }

            if info.NextEntryOffset == 0 {
                break;
            }
            offset += info.NextEntryOffset as usize;
        }

        if !batch.is_empty() {
            {
                let mut q = raw_events.0.lock().unwrap_or_else(|e| e.into_inner());
                q.push_batch(batch, &tracker);
            }
            raw_events.1.notify_one();
        }
    }
}

/// Deduplicate repeated `Changed` events within a batch before calling the potentially
/// expensive `is_dirty_file` probe (`fs::metadata` + `is_placeholder_in_sync`).
fn classify_raw_events<F>(events: Vec<RawFsEvent>, tracker: &DirtyTracker, mut is_dirty_file: F)
where
    F: FnMut(&str) -> bool,
{
    let mut checked_changed: HashSet<String> = HashSet::new();
    for ev in events {
        match ev {
            RawFsEvent::Renamed(old_name, new_name) => {
                let new_key = DirtyTracker::normalize(&new_name);
                checked_changed.remove(&new_key);
                tracker.mark_renamed(&old_name, &new_name);
                crate::tc_debug!("RENAME", "{} -> {}", old_name, new_name);
            }
            RawFsEvent::Removed(rel_name) => {
                let key = DirtyTracker::normalize(&rel_name);
                checked_changed.remove(&key);
                tracker.mark_deleted(&rel_name);
                crate::tc_debug!("DELETE", "queued delete: {}", rel_name);
            }
            RawFsEvent::Changed(rel_name) => {
                let key = DirtyTracker::normalize(&rel_name);
                if key.is_empty() || key.ends_with(".tidecache.tmp") {
                    continue;
                }
                if !checked_changed.insert(key) {
                    continue;
                }
                if is_dirty_file(&rel_name) {
                    tracker.mark_dirty(&rel_name);
                    crate::tc_debug!("DIRTY", "marked dirty: {}", rel_name);
                }
            }
        }
    }
}

/// Fallback dirty check for `cldflt.sys` edge cases (such as `FILE_APPEND_DATA` / `append(true)`
/// writes on an existing hydrated placeholder under `CF_INSYNC_POLICY_NONE`) where Windows leaves
/// `CF_IN_SYNC_STATE_IN_SYNC` set even though the placeholder's size or LastWriteTime diverged
/// from `cold_store`. Normal CFAPI hydration never alters logical size or LastWriteTime.
fn sync_diverged_from_cold(sync_meta: &fs::Metadata, cold_path: &Path) -> bool {
    let Ok(cold_meta) = fs::metadata(cold_path) else {
        // Placeholder exists in sync_root but has no cold counterpart -> treat as dirty
        return true;
    };
    if sync_meta.len() != cold_meta.len() {
        return true;
    }
    if let (Ok(sm), Ok(cm)) = (sync_meta.modified(), cold_meta.modified()) {
        if let Ok(delta) = sm.duration_since(cm) {
            if delta > Duration::from_millis(10) {
                return true;
            }
        }
    }
    false
}

fn drain_and_classify_raw_events(
    sync_root: &Path,
    cold_store: &Path,
    tracker: &DirtyTracker,
    raw_events: &(Mutex<RawEventQueue>, Condvar),
    stop_flag: &AtomicBool,
) {
    let (drained, need_rescan): (Vec<RawFsEvent>, bool) = {
        let mut q = raw_events.0.lock().unwrap_or_else(|e| e.into_inner());
        let rescan = q.overflow_rescan;
        q.overflow_rescan = false;
        (q.events.drain(..).collect(), rescan)
    };
    if need_rescan {
        let recovered = scan_dirty_placeholders_cancellable(sync_root, tracker, stop_flag);
        crate::tc_warn!(
            "WATCHER",
            "async overflow recovery scanned sync_root and queued {} dirty file(s)",
            recovered
        );
    }
    if drained.is_empty() {
        return;
    }
    classify_raw_events(drained, tracker, |rel_name| {
        let full_path = sync_root.join(rel_name);
        // Mark regular files whose kernel InSync state is NOT_IN_SYNC, OR whose logical
        // size / LastWriteTime diverged from cold_store (catches FILE_APPEND_DATA writes
        // where cldflt.sys leaves InSyncState == IN_SYNC).
        if let Ok(meta) = fs::metadata(&full_path) {
            if meta.is_file() {
                let dirty = !is_placeholder_in_sync(&full_path).unwrap_or(false)
                    || sync_diverged_from_cold(&meta, &cold_store.join(rel_name));
                if dirty {
                    tracker.record_hot_dirty_size(rel_name, meta.len());
                    if tracker.is_cold_mode() {
                        let observed = tracker
                            .cold_stale_writes_observed
                            .fetch_add(1, Ordering::Relaxed)
                            + 1;
                        let ext = Path::new(rel_name)
                            .extension()
                            .map(|e| e.to_string_lossy().to_ascii_lowercase())
                            .unwrap_or_default();
                        let cold_exists = cold_store.join(rel_name).exists();
                        crate::logging::record_event_dedup(
                            "probe_cold_stale_ssd_write",
                            &format!("cold_stale_ssd_write:{}", DirtyTracker::normalize(rel_name)),
                            crate::logging::DEFAULT_DEDUP_WINDOW,
                            serde_json::json!({
                                "rel_path": rel_name,
                                "ext": ext,
                                "size_bytes": meta.len(),
                                "cold_exists": cold_exists,
                                "observed_total": observed,
                            }),
                        );
                        crate::tc_log_dedup!(
                            crate::logging::LogLevel::Info,
                            "PROBE",
                            &format!("cold_stale_ssd_write:{}", DirtyTracker::normalize(rel_name)),
                            "Cold-mode residual SSD write observed: {} (ext=.{}, {} B, cold_exists={})",
                            rel_name,
                            ext,
                            meta.len(),
                            cold_exists
                        );
                    }
                    return true;
                }
            }
        }
        false
    });
}

#[allow(clippy::too_many_arguments)]
fn process_pending_ops(
    sync_root: &Path,
    cold_store: &Path,
    tracker: &DirtyTracker,
    debounce: Duration,
    ignore_backoff: bool,
    verbose: bool,
    on_cold_change: &Option<Arc<dyn Fn(Option<&str>) -> bool + Send + Sync>>,
    access_tracker: &Option<Arc<crate::eviction::AccessTracker>>,
    copy_buf: &mut [u8],
) {
    // 1. Renames first (so placeholder FileIdentity updates before any dirty flush or delete)
    for (old_rel, new_rel) in tracker.take_ready_renames(debounce) {
        // Release any cached HDD handles BEFORE renaming so Windows does not fail with
        // ERROR_ACCESS_DENIED (os error 5) when renaming a directory containing a hot file.
        // Use per-path invalidation for regular files and only sleep when a handle was open.
        if let Some(cb) = on_cold_change {
            let is_dir = cold_store.join(&old_rel).is_dir() || sync_root.join(&new_rel).is_dir();
            let target = if is_dir { None } else { Some(old_rel.as_str()) };
            if cb(target) {
                thread::sleep(Duration::from_millis(25));
            }
        }
        tracker.record_self_cold_write(&old_rel);
        tracker.record_self_cold_write(&new_rel);
        if handle_rename(sync_root, cold_store, &old_rel, &new_rel, tracker, verbose) {
            tracker.record_self_cold_write(&old_rel);
            tracker.record_self_cold_write(&new_rel);
            tracker.renames_propagated.fetch_add(1, Ordering::Relaxed);
            if let Some(at) = access_tracker {
                at.remove(&old_rel);
            }
        }
    }

    // 2. Dirty file write-backs (small files first so saves/configs flush ahead of huge logs).
    // In Cold mode background ticks (non-flush), coalesce rapid residual writes (e.g. external
    // updaters hammering SQLite DBs) over 15s to cut redundant HDD writeback churn ~10x.
    let effective_debounce = if !ignore_backoff && tracker.is_cold_mode() {
        debounce.max(Duration::from_secs(15))
    } else {
        debounce
    };
    let mut ready = tracker.take_ready(effective_debounce, ignore_backoff);
    if ready.len() > 1 {
        ready.sort_by_key(|(_, orig_rel, _)| {
            fs::metadata(sync_root.join(orig_rel))
                .map(|m| m.len())
                .unwrap_or(u64::MAX)
        });
    }
    let inv_ref = on_cold_change
        .as_deref()
        .map(|cb| cb as &dyn Fn(Option<&str>) -> bool);
    for (norm_key, orig_rel, ts) in ready {
        tracker.record_self_cold_write(&orig_rel);
        let is_cold = tracker.is_cold_mode();
        match flush_one_file_with_buf(
            sync_root,
            cold_store,
            &orig_rel,
            verbose,
            inv_ref,
            copy_buf,
            is_cold,
        ) {
            Ok(FlushOutcome::Flushed(bytes_written)) => {
                tracker.record_self_cold_write(&orig_rel);
                tracker.clear_if_unchanged(&norm_key, ts);
                tracker.writebacks_completed.fetch_add(1, Ordering::Relaxed);
                if bytes_written > 0 {
                    tracker
                        .writeback_bytes_written
                        .fetch_add(bytes_written, Ordering::Relaxed);
                    tracker.report_writeback_flushed(&orig_rel, bytes_written);
                }
                tracker.report_cold_health(None);
                if let Some(cb) = on_cold_change {
                    let _ = cb(Some(&orig_rel));
                }
            }
            Ok(FlushOutcome::SkippedStaleCold) => {
                tracker.clear_if_unchanged(&norm_key, ts);
                let skipped_total = tracker
                    .cold_stale_overwrites_skipped
                    .fetch_add(1, Ordering::Relaxed)
                    + 1;
                tracker.report_stale_cold_skip(&orig_rel);
                crate::logging::record_event(
                    "writeback_stale_cold_skipped",
                    serde_json::json!({
                        "rel_path": &orig_rel,
                        "cold_mode": is_cold,
                        "skipped_total": skipped_total,
                    }),
                );
                crate::tc_info!(
                    "WRITEBACK",
                    "skipped stale SSD overwrite of newer cold file (marked for alignment): {} (cold_mode={})",
                    orig_rel,
                    is_cold
                );
            }
            Ok(FlushOutcome::DeferredLocked) => {
                tracker
                    .writebacks_deferred_locked
                    .fetch_add(1, Ordering::Relaxed);
                let retries = tracker.record_deferred_locked(&norm_key);
                // Local app lock (ERROR_SHARING_VIOLATION) is normal while a game/app holds
                // its log open; do NOT pollute wb_errors or cold_store_health.
                if retries == 1 || retries % 20 == 0 {
                    crate::tc_debug!(
                        "WRITEBACK",
                        "deferred locked file (0 HDD I/O, attempt {}): {}",
                        retries,
                        orig_rel
                    );
                }
            }
            Ok(FlushOutcome::ModifiedDuringFlush(bytes_written)) => {
                tracker.record_self_cold_write(&orig_rel);
                tracker
                    .writebacks_toctou_retries
                    .fetch_add(1, Ordering::Relaxed);
                if bytes_written > 0 {
                    tracker
                        .writeback_bytes_written
                        .fetch_add(bytes_written, Ordering::Relaxed);
                }
                // File changed mid-copy; keep dirty so next pass flushes the latest bytes
                crate::tc_debug!(
                    "WRITEBACK",
                    "{} modified mid-flush; retrying next cycle",
                    orig_rel
                );
                if let Some(cb) = on_cold_change {
                    let _ = cb(Some(&orig_rel));
                }
            }
            Err(err) => {
                tracker.writeback_errors.fetch_add(1, Ordering::Relaxed);
                let retries = tracker.record_retry_backoff(&norm_key);
                let os_code = err
                    .downcast_ref::<std::io::Error>()
                    .and_then(|ioe| ioe.raw_os_error());
                tracker.report_cold_health(Some((os_code, format!("{:#}", err))));
                let dedup_key = format!("wb_err:{}", orig_rel);
                crate::tc_log_dedup!(
                    crate::logging::LogLevel::Error,
                    "WRITEBACK",
                    &dedup_key,
                    "{} (attempt {}): {err:#}",
                    orig_rel,
                    retries
                );
            }
        }
    }

    // 3. Debounced deletes (re-verify sync_path is still absent to protect delete+recreate saves)
    for (_, orig_rel) in tracker.take_ready_deletes(debounce) {
        let sync_path = sync_root.join(&orig_rel);
        if sync_path.exists() {
            continue;
        }
        let cold_path = cold_store.join(&orig_rel);
        if cold_path.exists() {
            let is_dir = cold_path.is_dir();
            if let Some(cb) = on_cold_change {
                let target = if is_dir { None } else { Some(orig_rel.as_str()) };
                if cb(target) {
                    thread::sleep(Duration::from_millis(25));
                }
            }
            tracker.record_self_cold_write(&orig_rel);
            let res = if is_dir {
                fs::remove_dir_all(&cold_path)
            } else {
                fs::remove_file(&cold_path)
            };
            match res {
                Ok(()) => {
                    tracker.record_self_cold_write(&orig_rel);
                    tracker.deletes_propagated.fetch_add(1, Ordering::Relaxed);
                    tracker.report_cold_health(None);
                    if let Some(at) = access_tracker {
                        at.remove(&orig_rel);
                    }
                    crate::tc_debug!("WRITEBACK", "propagated delete -> HDD: {}", orig_rel);
                }
                Err(err) => {
                    tracker.writeback_errors.fetch_add(1, Ordering::Relaxed);
                    let os_code = err.raw_os_error();
                    tracker.report_cold_health(Some((os_code, format!("delete {}: {}", orig_rel, err))));
                    let dedup_key = format!("del_err:{}", orig_rel);
                    crate::tc_log_dedup!(
                        crate::logging::LogLevel::Warn,
                        "WRITEBACK",
                        &dedup_key,
                        "delete propagation failed for {}: {}",
                        orig_rel,
                        err
                    );
                }
            }
        } else if let Some(at) = access_tracker {
            at.remove(&orig_rel);
        }
    }
}

fn cascade_dir_identities(
    sync_root: &Path,
    cur_dir: &Path,
    tracker: &DirtyTracker,
    verbose: bool,
) -> usize {
    let mut updated = 0usize;
    let Ok(rd) = fs::read_dir(cur_dir) else {
        return 0;
    };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        let Ok(rel_path) = path.strip_prefix(sync_root) else {
            continue;
        };
        let rel_str = rel_path.to_string_lossy().replace('/', "\\");
        let is_dirty = ft.is_file()
            && (tracker.is_dirty(&rel_str) || !is_placeholder_in_sync(&path).unwrap_or(false));

        if let Ok(Some(cur_id)) = get_placeholder_identity(&path) {
            if DirtyTracker::normalize(&cur_id) != DirtyTracker::normalize(&rel_str) {
                match update_placeholder_identity(&path, &rel_str, is_dirty) {
                    Ok(()) => {
                        updated += 1;
                    }
                    Err(e) => {
                        crate::tc_warn!("RENAME", "cascade identity {} failed: {:#}", rel_str, e);
                    }
                }
            }
        }
        if ft.is_dir() {
            updated += cascade_dir_identities(sync_root, &path, tracker, verbose);
        }
    }
    updated
}

/// Atomically replace `dst` with `src` on the same volume via `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`
/// without an intermediate `remove_file` window that risks data loss if the rename fails.
pub fn atomic_replace_file(src: &Path, dst: &Path) -> Result<()> {
    let src_w = to_wide_path(src);
    let dst_w = to_wide_path(dst);
    unsafe {
        MoveFileExW(
            PCWSTR(src_w.as_ptr()),
            PCWSTR(dst_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING,
        )
        .with_context(|| {
            format!(
                "atomic MoveFileExW failed {} -> {}",
                src.display(),
                dst.display()
            )
        })
    }
}

fn is_retryable_replace_err(err: &anyhow::Error) -> bool {
    if let Some(ioe) = err.downcast_ref::<std::io::Error>() {
        if matches!(ioe.raw_os_error(), Some(5) | Some(32) | Some(33)) {
            return true;
        }
    }
    if let Some(we) = err.downcast_ref::<windows::core::Error>() {
        let code = we.code().0 as u32;
        if code == 0x8007_0005 || code == 0x8007_0020 || code == 0x8007_0021 {
            return true;
        }
    }
    false
}

fn handle_rename(
    sync_root: &Path,
    cold_store: &Path,
    old_rel: &str,
    new_rel: &str,
    tracker: &DirtyTracker,
    verbose: bool,
) -> bool {
    let new_sync = sync_root.join(new_rel);
    if !new_sync.exists() {
        return false;
    }
    let old_cold = cold_store.join(old_rel);
    let new_cold = cold_store.join(new_rel);
    let is_dir = new_sync.is_dir();

    if is_dir {
        tracker.migrate_prefix(old_rel, new_rel);
        let mut hdd_mirrored = false;
        if old_cold.exists() && DirtyTracker::normalize(old_rel) != DirtyTracker::normalize(new_rel) {
            if let Some(parent) = new_cold.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Err(e) = fs::rename(&old_cold, &new_cold) {
                crate::tc_warn!(
                    "RENAME",
                    "HDD dir rename {} -> {} failed: {}",
                    old_rel,
                    new_rel,
                    e
                );
                return false;
            }
            hdd_mirrored = true;
        }
        if let Ok(Some(cur_id)) = get_placeholder_identity(&new_sync) {
            if DirtyTracker::normalize(&cur_id) != DirtyTracker::normalize(new_rel) {
                let _ = update_placeholder_identity(&new_sync, new_rel, false);
            }
        }
        let cascaded = cascade_dir_identities(sync_root, &new_sync, tracker, verbose);
        crate::tc_debug!(
            "RENAME",
            "DIR {} -> {} (hdd_mirrored={}, child_ids_updated={})",
            old_rel,
            new_rel,
            hdd_mirrored,
            cascaded
        );
        return hdd_mirrored || cascaded > 0;
    }

    match get_placeholder_identity(&new_sync) {
        Ok(Some(cur_id)) => {
            // Existing placeholder renamed (A -> B): mirror rename on HDD and update FileIdentity
            // WITHOUT dehydrating hot SSD bytes!
            if DirtyTracker::normalize(&cur_id) != DirtyTracker::normalize(new_rel) {
                if old_cold.exists() {
                    if let Some(parent) = new_cold.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    if let Err(e) = atomic_replace_file(&old_cold, &new_cold) {
                        crate::tc_warn!(
                            "RENAME",
                            "HDD rename {} -> {} failed: {:#}",
                            old_rel,
                            new_rel,
                            e
                        );
                        // Fallback: mark new_rel dirty so full flush writes it safely
                        tracker.mark_dirty(new_rel);
                        return false;
                    }
                }
                let preserve_dirty = tracker.is_dirty(new_rel)
                    || !is_placeholder_in_sync(&new_sync).unwrap_or(false);
                if let Err(e) = update_placeholder_identity(&new_sync, new_rel, preserve_dirty) {
                    crate::tc_warn!(
                        "RENAME",
                        "update_placeholder_identity {} failed: {:#}",
                        new_rel,
                        e
                    );
                } else {
                    crate::tc_debug!(
                        "RENAME",
                        "mirrored {} -> {} & refreshed FileIdentity",
                        old_rel,
                        new_rel
                    );
                }
                return true;
            }
            false
        }
        Ok(None) => {
            // Plain file renamed into place (e.g. atomic save: temp.tmp -> target.sav).
            // Ensure new_rel is flushed; remove old_cold if it happened to exist.
            tracker.mark_dirty(new_rel);
            if old_cold.exists() && DirtyTracker::normalize(old_rel) != DirtyTracker::normalize(new_rel) {
                let _ = fs::remove_file(&old_cold);
                return true;
            }
            false
        }
        Err(_) => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn flusher_loop(
    sync_root: PathBuf,
    cold_store: PathBuf,
    tracker: Arc<DirtyTracker>,
    raw_events: Arc<(Mutex<RawEventQueue>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
    debounce: Duration,
    verbose: bool,
    on_cold_change: Option<Arc<dyn Fn(Option<&str>) -> bool + Send + Sync>>,
    access_tracker: Option<Arc<crate::eviction::AccessTracker>>,
) {
    let mut copy_buf = vec![0u8; 256 * 1024];
    while !stop_flag.load(Ordering::SeqCst) {
        let immediate_req = {
            let mut guard = raw_events.0.lock().unwrap_or_else(|e| e.into_inner());
            if guard.events.is_empty()
                && !guard.overflow_rescan
                && guard.flush_req_seq == guard.flush_done_seq
                && !stop_flag.load(Ordering::SeqCst)
            {
                guard = raw_events
                    .1
                    .wait_timeout(guard, Duration::from_millis(200))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            if guard.flush_req_seq != guard.flush_done_seq {
                Some(guard.flush_req_seq)
            } else {
                None
            }
        };
        if stop_flag.load(Ordering::SeqCst) {
            break;
        }
        drain_and_classify_raw_events(&sync_root, &cold_store, &tracker, &raw_events, &stop_flag);
        let (eff_debounce, ignore_backoff) = if immediate_req.is_some() {
            (Duration::ZERO, true)
        } else {
            (debounce, false)
        };
        process_pending_ops(
            &sync_root,
            &cold_store,
            &tracker,
            eff_debounce,
            ignore_backoff,
            verbose,
            &on_cold_change,
            &access_tracker,
            &mut copy_buf,
        );
        if let Some(seq) = immediate_req {
            let mut guard = raw_events.0.lock().unwrap_or_else(|e| e.into_inner());
            guard.flush_done_seq = seq;
            raw_events.1.notify_all();
        }
    }

    // Graceful shutdown final drain: classify any remaining raw events and flush all
    // dirty/renamed/deleted items immediately (ignoring debounce/backoff)!
    drain_and_classify_raw_events(
        &sync_root,
        &cold_store,
        &tracker,
        &raw_events,
        &AtomicBool::new(false),
    );
    process_pending_ops(
        &sync_root,
        &cold_store,
        &tracker,
        Duration::ZERO,
        true,
        verbose,
        &on_cold_change,
        &access_tracker,
        &mut copy_buf,
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlushOutcome {
    Flushed(u64),
    ModifiedDuringFlush(u64),
    DeferredLocked,
    /// Skipped overwriting `cold_store` because `cold_store` already holds a strictly newer copy
    /// (during Cold mode or for a tolerated small `.log`); caller clears dirty state and schedules
    /// alignment so the stale SSD copy is refreshed from `cold_store`.
    SkippedStaleCold,
}

fn is_sharing_violation_err(err: &anyhow::Error) -> bool {
    if let Some(ioe) = err.downcast_ref::<std::io::Error>() {
        if matches!(ioe.raw_os_error(), Some(32) | Some(33)) {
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

/// Atomically write a dirty file from Sync Root back to HDD cold_store,
/// then mark it InSync using optimistic USN + (size, mtime) verification so a concurrent
/// modification during copy is never silently marked InSync.
pub fn flush_one_file(
    sync_root: &Path,
    cold_store: &Path,
    rel_path: &str,
    verbose: bool,
) -> Result<FlushOutcome> {
    flush_one_file_with_invalidate(sync_root, cold_store, rel_path, verbose, None)
}

pub fn flush_one_file_with_mode(
    sync_root: &Path,
    cold_store: &Path,
    rel_path: &str,
    verbose: bool,
    is_cold_mode: bool,
) -> Result<FlushOutcome> {
    let mut buf = vec![0u8; 256 * 1024];
    flush_one_file_with_buf(
        sync_root,
        cold_store,
        rel_path,
        verbose,
        None,
        &mut buf,
        is_cold_mode,
    )
}

pub fn flush_one_file_with_invalidate(
    sync_root: &Path,
    cold_store: &Path,
    rel_path: &str,
    verbose: bool,
    on_cold_change: Option<&dyn Fn(Option<&str>) -> bool>,
) -> Result<FlushOutcome> {
    let mut buf = vec![0u8; 256 * 1024];
    flush_one_file_with_buf(
        sync_root,
        cold_store,
        rel_path,
        verbose,
        on_cold_change,
        &mut buf,
        false,
    )
}

fn flush_one_file_with_buf(
    sync_root: &Path,
    cold_store: &Path,
    rel_path: &str,
    _verbose: bool,
    on_cold_change: Option<&dyn Fn(Option<&str>) -> bool>,
    buf: &mut [u8],
    is_cold_mode: bool,
) -> Result<FlushOutcome> {
    let sync_path = sync_root.join(rel_path);
    if !sync_path.exists() {
        return Ok(FlushOutcome::Flushed(0));
    }

    // Pre-copy lock probe for newly created plain files: if another process holds a
    // conflicting write lock, `CfConvertToPlaceholder` is guaranteed to fail with
    // `ERROR_SHARING_VIOLATION (0x80070020)`. Defer immediately with zero HDD I/O.
    let existing_id = get_placeholder_identity(&sync_path).ok().flatten();
    if existing_id.is_none() {
        match probe_convert_lock(&sync_path) {
            Ok(false) => return Ok(FlushOutcome::DeferredLocked),
            Ok(true) => {}
            Err(e) => {
                if !sync_path.exists() {
                    return Ok(FlushOutcome::Flushed(0));
                }
                if is_sharing_violation_err(&e) {
                    return Ok(FlushOutcome::DeferredLocked);
                }
            }
        }
    }

    // Snapshot pre-copy metadata + NTFS USN for TOCTOU optimistic lock
    let pre_meta = match fs::metadata(&sync_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(FlushOutcome::Flushed(0)),
        Err(e) => return Err(e.into()),
    };
    let pre_len = pre_meta.len();
    let pre_mtime_100ns = pre_meta.last_write_time();
    let pre_mtime_sys = pre_meta.modified().ok();
    let pre_usn = read_file_usn(&sync_path);

    let mut src = match File::open(&sync_path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(FlushOutcome::Flushed(0)),
        Err(e) if matches!(e.raw_os_error(), Some(32) | Some(33)) => {
            return Ok(FlushOutcome::DeferredLocked);
        }
        Err(e) => {
            return Err(e).with_context(|| {
                format!("failed to open dirty sync file {}", sync_path.display())
            });
        }
    };

    let cold_path = cold_store.join(rel_path);
    // Universal Cold-mode stale-overwrite guard (zero extension hardcoding):
    // during Cold mode, if cold_store already holds a strictly newer copy (> 1s newer mtime),
    // skip overwriting cold_store and best-effort clear the stale SSD file's NOT_IN_SYNC state
    // so crash recovery does not re-queue it while Cold->Hot alignment refreshes it from cold_store.
    if is_cold_mode {
        if let (Some(sync_mt), Ok(cold_meta)) = (pre_mtime_sys, fs::metadata(&cold_path)) {
            if let Ok(cold_mt) = cold_meta.modified() {
                if cold_mt > sync_mt + Duration::from_secs(1) {
                    drop(src);
                    if existing_id.is_some() {
                        let _ = set_in_sync_with_usn(&sync_path, true, pre_usn);
                    } else {
                        let _ = convert_to_in_sync_placeholder(&sync_path, rel_path);
                    }
                    crate::tc_debug!(
                        "WRITEBACK",
                        "skipping stale flush for {} (cold_store mtime is newer, cold_mode={})",
                        rel_path,
                        is_cold_mode
                    );
                    return Ok(FlushOutcome::SkippedStaleCold);
                }
            }
        }
    }
    if let Some(parent) = cold_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let tmp_name = format!(
        ".{}.tidecache.tmp",
        cold_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
    );
    let tmp_path = cold_path.with_file_name(tmp_name);

    let mut bytes_written = 0u64;
    {
        let mut dst = File::create(&tmp_path)
            .with_context(|| format!("failed to create tmp file {}", tmp_path.display()))?;
        loop {
            let n = src.read(buf)?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n])?;
            bytes_written += n as u64;
        }
        // Preserve SSD file's LastWriteTime on the HDD copy so subsequent reconcile
        // passes do not mistake the freshly flushed file for an external HDD update.
        if let Some(mtime) = pre_mtime_sys {
            let _ = dst.set_modified(mtime);
        }
        dst.sync_all()?;
    }
    drop(src);

    // Atomic replace on NTFS via MoveFileExW(MOVEFILE_REPLACE_EXISTING).
    // If a cached HDD read handle blocked the overwrite (os error 5/32/33),
    // invalidate worker handle caches and retry with bounded backoff so busy
    // workers finish their active HDD read and release the old handle cleanly.
    let mut replace_res = atomic_replace_file(&tmp_path, &cold_path);
    if let Err(ref first_err) = replace_res {
        let retryable = is_retryable_replace_err(first_err);
        if retryable {
            if let Some(cb) = on_cold_change {
                for wait_ms in [25u64, 75, 150] {
                    let _ = cb(Some(rel_path));
                    thread::sleep(Duration::from_millis(wait_ms));
                    replace_res = atomic_replace_file(&tmp_path, &cold_path);
                    if replace_res.is_ok() {
                        break;
                    }
                    if let Err(ref next_err) = replace_res {
                        if !is_retryable_replace_err(next_err) {
                            break;
                        }
                    }
                }
            }
        }
    }
    if let Err(err) = replace_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    // TOCTOU check: verify file wasn't modified while we were streaming it to HDD
    if let Ok(post_meta) = fs::metadata(&sync_path) {
        if post_meta.len() != pre_len || post_meta.last_write_time() != pre_mtime_100ns {
            return Ok(FlushOutcome::ModifiedDuringFlush(bytes_written));
        }
    }

    // Mark InSync with kernel USN optimistic lock; if it's a brand-new plain file,
    // convert it to an InSync placeholder (preserving original filename casing in FileIdentity).
    match get_placeholder_identity(&sync_path) {
        Ok(Some(cur_id)) => {
            if let Err(err) = set_in_sync_with_usn(&sync_path, true, pre_usn) {
                // If kernel rejected due to USN conflict (0x8007018C), treat as ModifiedDuringFlush
                let is_conflict = err
                    .downcast_ref::<windows::core::Error>()
                    .map(|e| (e.code().0 as u32) == 0x8007_018C)
                    .unwrap_or(false);
                if is_conflict {
                    return Ok(FlushOutcome::ModifiedDuringFlush(bytes_written));
                }
                if is_sharing_violation_err(&err) {
                    return Ok(FlushOutcome::DeferredLocked);
                }
                return Err(err);
            }
            if DirtyTracker::normalize(&cur_id) != DirtyTracker::normalize(rel_path) {
                // Cross-directory move emitted REMOVED + ADDED instead of RENAME:
                // after USN optimistic lock verified zero concurrent writes, refresh FileIdentity.
                update_placeholder_identity(&sync_path, rel_path, false)?;
            }
        }
        Ok(None) => {
            if let Err(err) = convert_to_in_sync_placeholder(&sync_path, rel_path) {
                if is_sharing_violation_err(&err) {
                    return Ok(FlushOutcome::DeferredLocked);
                }
                return Err(err);
            }
        }
        Err(_) => {
            if set_in_sync_with_usn(&sync_path, true, pre_usn).is_err() {
                if let Err(err) = convert_to_in_sync_placeholder(&sync_path, rel_path) {
                    if is_sharing_violation_err(&err) {
                        return Ok(FlushOutcome::DeferredLocked);
                    }
                    return Err(err);
                }
            }
        }
    }

    crate::tc_debug!("WRITEBACK", "flushed {} -> HDD & marked InSync", rel_path);
    Ok(FlushOutcome::Flushed(bytes_written))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dirty_tracker_casing_backoff_and_delete_cancel() {
        let tracker = DirtyTracker::new();
        tracker.mark_deleted("Saves\\Slot1.Sav");
        // Recreating the file before debounce cancels the pending delete!
        tracker.mark_dirty("Saves\\Slot1.Sav");
        assert!(tracker.take_ready_deletes(Duration::ZERO).is_empty());

        let ready = tracker.take_ready(Duration::ZERO, false);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].0, "saves\\slot1.sav");
        assert_eq!(ready[0].1, "Saves\\Slot1.Sav");

        // Backoff defers retries unless ignore_backoff=true (shutdown drain)
        assert_eq!(tracker.record_retry_backoff(&ready[0].0), 1);
        assert!(tracker.take_ready(Duration::ZERO, false).is_empty());
        // Continuous appends (mark_dirty) MUST NOT reset retry_count or clear next_retry_at
        tracker.mark_dirty("Saves\\Slot1.Sav");
        assert!(tracker.take_ready(Duration::ZERO, false).is_empty());
        assert_eq!(tracker.record_retry_backoff(&ready[0].0), 2);
        assert_eq!(tracker.take_ready(Duration::ZERO, true).len(), 1);
    }

    #[test]
    fn test_locked_plain_file_defers_with_zero_cold_io() {
        use std::os::windows::fs::OpenOptionsExt;

        let base = std::env::temp_dir().join(format!("tidecache_wb_lock_test_{}", std::process::id()));
        let sync_dir = base.join("sync");
        let cold_dir = base.join("cold");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&sync_dir).unwrap();
        fs::create_dir_all(&cold_dir).unwrap();

        let log_path = sync_dir.join("active.log");
        // Simulate a game holding an exclusive-write handle (share read only, deny write)
        let mut locked = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .share_mode(1) // FILE_SHARE_READ only -> denies FILE_GENERIC_WRITE
            .open(&log_path)
            .unwrap();
        locked.write_all(b"live game log line\n").unwrap();
        locked.flush().unwrap();

        let outcome = flush_one_file(&sync_dir, &cold_dir, "active.log", false).unwrap();
        assert_eq!(outcome, FlushOutcome::DeferredLocked);
        // Zero cold-store writes: neither target nor .tmp should be created!
        assert!(!cold_dir.join("active.log").exists());
        assert!(!cold_dir.join(".active.log.tidecache.tmp").exists());

        drop(locked);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_scan_dirty_placeholders_cancellable_stops_early() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_wb_cancel_scan_test_{}",
            std::process::id()
        ));
        let sub = base.join("sub");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("a.txt"), b"hello").unwrap();

        let tracker = DirtyTracker::new();
        let stop = AtomicBool::new(true);
        let found = scan_dirty_placeholders_cancellable(&base, &tracker, &stop);
        assert_eq!(found, 0);
        assert_eq!(tracker.pending_len(), 0);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_classify_raw_events_dedups_burst_changed() {
        let tracker = DirtyTracker::new();
        let mut events = Vec::new();
        for _ in 0..1000 {
            events.push(RawFsEvent::Changed("game\\hero.wad".to_string()));
        }
        let mut probe_count = 0usize;
        classify_raw_events(events, &tracker, |_| {
            probe_count += 1;
            true
        });
        assert_eq!(probe_count, 1, "1000 duplicate Changed events must probe only once");
        assert!(tracker.is_dirty("game\\hero.wad"));
    }

    #[test]
    fn test_atomic_replace_preserves_target_on_missing_source() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_atomic_replace_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let dst = base.join("target.sav");
        let missing = base.join("missing.tmp");
        fs::write(&dst, b"important-save-data").unwrap();

        let err = atomic_replace_file(&missing, &dst);
        assert!(err.is_err());
        assert_eq!(fs::read(&dst).unwrap(), b"important-save-data");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_raw_event_queue_bounds_and_overflow_flag() {
        let tracker = DirtyTracker::new();
        let mut q = RawEventQueue::new();
        let big_batch = vec![RawFsEvent::Changed("a.bin".to_string()); MAX_RAW_EVENTS + 1];
        q.push_batch(big_batch, &tracker);
        assert!(q.events.is_empty());
        assert!(q.overflow_rescan);
        assert_eq!(tracker.watcher_overflows.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn test_self_write_suppressor_ttl_and_dir_scope() {
        let mut sup = SelfWriteSuppressor::default();
        let t0 = Instant::now();
        sup.record("game\\logs\\match.log", t0);

        // Same file suppressed within TTL (both structural and non-structural)
        assert!(sup.is_suppressed("game\\logs\\match.log", false, t0));
        assert!(sup.is_suppressed("game\\logs\\match.log", true, t0));

        // Immediate parent dir suppressed ONLY for non-structural MODIFIED (allow_dir_walk=false)
        assert!(sup.is_suppressed("game\\logs", false, t0));
        assert!(
            !sup.is_suppressed("game\\logs", true, t0),
            "structural dir events (ADDED/RENAMED) must never be suppressed"
        );

        // Unrelated sibling file in same dir is never suppressed
        assert!(!sup.is_suppressed("game\\logs\\external_new.txt", true, t0));
        assert!(!sup.is_suppressed("game\\logs\\external_new.txt", false, t0));

        // Expired after TTL
        let after_ttl = t0 + SELF_WRITE_SUPPRESS_TTL + Duration::from_millis(1);
        assert!(!sup.is_suppressed("game\\logs\\match.log", false, after_ttl));
        assert!(!sup.is_suppressed("game\\logs", false, after_ttl));
    }

    #[test]
    fn test_sync_diverged_from_cold_detects_append_size_change() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_diverge_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let cold = base.join("cold.log");
        let sync = base.join("sync.log");
        fs::write(&cold, b"hello world").unwrap();
        fs::write(&sync, b"hello world").unwrap();
        let cold_mtime = fs::metadata(&cold).unwrap().modified().unwrap();
        File::options()
            .write(true)
            .open(&sync)
            .unwrap()
            .set_modified(cold_mtime)
            .unwrap();
        let sync_meta_eq = fs::metadata(&sync).unwrap();
        assert!(!sync_diverged_from_cold(&sync_meta_eq, &cold));

        fs::write(&sync, b"hello world + appended").unwrap();
        let sync_meta_appended = fs::metadata(&sync).unwrap();
        assert!(sync_diverged_from_cold(&sync_meta_appended, &cold));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_phase12_write_storm_window_and_behavior_retreat_gate() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_phase12_wb_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let tracker = DirtyTracker::new();
        // Incremental delta tracking: repeated MODIFIED on same file must NOT double-count.
        tracker.record_hot_dirty_size("patch\\chunk1.pak", 10 * 1024 * 1024);
        tracker.record_hot_dirty_size("patch\\chunk1.pak", 10 * 1024 * 1024);
        assert_eq!(tracker.hot_write_window_bytes(), 10 * 1024 * 1024);
        tracker.record_hot_dirty_size("patch\\chunk1.pak", 25 * 1024 * 1024);
        assert_eq!(tracker.hot_write_window_bytes(), 25 * 1024 * 1024);
        tracker.record_hot_dirty_size("patch\\chunk2.pak", 24 * 1024 * 1024);
        assert_eq!(tracker.hot_write_window_bytes(), 49 * 1024 * 1024);
        tracker.reset_hot_write_window();
        assert_eq!(tracker.hot_write_window_bytes(), 0);

        // Behavior-based gate (zero extension hardcoding):
        // 1. Small companion handle (even `.lock`, not `.log`) blocks while unlocked,
        //    and is tolerated ONLY once confirmed DeferredLocked + quiescent.
        let companion_lock = base.join("cef.lock");
        let active_log = base.join("wal.log");
        let large_tmp = base.join("patch.tmp");
        fs::write(&companion_lock, vec![b'a'; 64 * 1024]).unwrap();
        fs::write(&active_log, vec![b'b'; 128 * 1024]).unwrap();
        fs::write(
            &large_tmp,
            vec![b'c'; (RETREAT_QUIESCENT_LOCK_MAX_BYTES + 1024) as usize],
        )
        .unwrap();

        tracker.mark_dirty("cef.lock");
        // Not yet DeferredLocked -> MUST block retreat
        assert_eq!(
            tracker.retreat_blocking_pending_count_with_idle(&base, Duration::ZERO),
            1
        );
        // Confirmed DeferredLocked + quiescent -> tolerated regardless of extension
        tracker.record_deferred_locked(&DirtyTracker::normalize("cef.lock"));
        assert_eq!(
            tracker.retreat_blocking_pending_count_with_idle(&base, Duration::ZERO),
            0
        );
        // Still blocks if min_idle has not elapsed (actively written within window)
        assert_eq!(
            tracker.retreat_blocking_pending_count_with_idle(&base, Duration::from_secs(60)),
            1
        );

        // 2. Even a small `.log` that receives fresh writes clears locked_deferred -> MUST block
        tracker.mark_dirty("wal.log");
        tracker.record_deferred_locked(&DirtyTracker::normalize("wal.log"));
        assert_eq!(
            tracker.retreat_blocking_pending_count_with_idle(&base, Duration::ZERO),
            0
        );
        tracker.mark_dirty("wal.log");
        assert_eq!(
            tracker.retreat_blocking_pending_count_with_idle(&base, Duration::ZERO),
            1
        );

        // 3. Large locked file (>= 5 MiB) MUST always block even if DeferredLocked & quiescent
        tracker.mark_dirty("patch.tmp");
        tracker.record_deferred_locked(&DirtyTracker::normalize("patch.tmp"));
        assert_eq!(
            tracker.retreat_blocking_pending_count_with_idle(&base, Duration::ZERO),
            2
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_phase12_cold_mode_stale_log_does_not_overwrite_newer_cold_log() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_phase12_log_guard_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let sync_dir = base.join("sync");
        let cold_dir = base.join("cold");
        fs::create_dir_all(&sync_dir).unwrap();
        fs::create_dir_all(&cold_dir).unwrap();

        let sync_log = sync_dir.join("launcher.log");
        let cold_log = cold_dir.join("launcher.log");
        fs::write(&sync_log, b"old sync log").unwrap();
        fs::write(&cold_log, b"newer cold log").unwrap();

        let now = std::time::SystemTime::now();
        let older = now - Duration::from_secs(10);
        File::options()
            .write(true)
            .open(&sync_log)
            .unwrap()
            .set_modified(older)
            .unwrap();

        let out = flush_one_file_with_mode(&sync_dir, &cold_dir, "launcher.log", false, true).unwrap();
        assert_eq!(out, FlushOutcome::SkippedStaleCold);
        assert_eq!(fs::read(&cold_log).unwrap(), b"newer cold log");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_cold_mode_stale_overwrite_guard_covers_non_log_files_and_triggers_reconcile_cb() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_cold_stale_all_files_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let sync_dir = base.join("sync");
        let cold_dir = base.join("cold");
        fs::create_dir_all(&sync_dir).unwrap();
        fs::create_dir_all(&cold_dir).unwrap();

        let sync_save = sync_dir.join("manifest.json");
        let cold_save = cold_dir.join("manifest.json");
        fs::write(&sync_save, b"{\"ver\":1}").unwrap();
        fs::write(&cold_save, b"{\"ver\":2}").unwrap();

        let now = std::time::SystemTime::now();
        let older = now - Duration::from_secs(10);
        File::options()
            .write(true)
            .open(&sync_save)
            .unwrap()
            .set_modified(older)
            .unwrap();

        // In Cold mode, stale non-.log SSD file must NOT overwrite newer cold_store file.
        let out_cold =
            flush_one_file_with_mode(&sync_dir, &cold_dir, "manifest.json", false, true).unwrap();
        assert_eq!(out_cold, FlushOutcome::SkippedStaleCold);
        assert_eq!(fs::read(&cold_save).unwrap(), b"{\"ver\":2}");

        // Verify process_pending_ops clears dirty state, increments counter, and notifies alignment callback.
        let tracker = DirtyTracker::new();
        let cold_flag = Arc::new(AtomicBool::new(true));
        tracker.set_cold_mode_flag(cold_flag);
        let marked: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let marked_cb = Arc::clone(&marked);
        tracker.set_stale_cold_skip_cb(Arc::new(move |rel| {
            marked_cb.lock().unwrap().push(rel.to_string());
        }));
        tracker.mark_dirty("manifest.json");
        let mut copy_buf = vec![0u8; 64 * 1024];
        process_pending_ops(
            &sync_dir,
            &cold_dir,
            &tracker,
            Duration::from_millis(0),
            true,
            false,
            &None,
            &None,
            &mut copy_buf,
        );
        assert_eq!(tracker.pending_len(), 0);
        assert_eq!(tracker.cold_stale_overwrites_skipped.load(Ordering::Relaxed), 1);
        assert_eq!(marked.lock().unwrap().as_slice(), &["manifest.json"]);
        assert_eq!(fs::read(&cold_save).unwrap(), b"{\"ver\":2}");

        // Verify 10s CFAPI read window telemetry helper.
        tracker.record_cfapi_read_bytes(1024 * 1024);
        tracker.record_cfapi_read_bytes(512 * 1024);
        assert_eq!(tracker.cfapi_read_window_bytes(), 1536 * 1024);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_cold_mode_residual_debounce_coalescing() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_cold_debounce_{}",
            std::process::id()
        ));
        let sync_root = base.join("sync");
        let cold_store = base.join("cold");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&sync_root).unwrap();
        fs::create_dir_all(&cold_store).unwrap();

        let sync_file = sync_root.join("Game_26.db");
        fs::write(&sync_file, b"payload-v1").unwrap();

        let tracker = DirtyTracker::new();
        let cold_flag = Arc::new(AtomicBool::new(true));
        tracker.set_cold_mode_flag(cold_flag);
        tracker.mark_dirty("Game_26.db");

        // Normal background tick (ignore_backoff=false) in Cold mode must hold back
        // a freshly dirty file even when base debounce is 0ms (coalesced to 15s).
        let mut copy_buf = vec![0u8; 4096];
        process_pending_ops(
            &sync_root,
            &cold_store,
            &tracker,
            Duration::from_millis(0),
            false,
            false,
            &None,
            &None,
            &mut copy_buf,
        );
        assert_eq!(
            tracker.pending_len(),
            1,
            "Cold-mode background tick should coalesce fresh residual write"
        );
        assert!(!cold_store.join("Game_26.db").exists());

        // Explicit flush (ignore_backoff=true) must bypass the 15s Cold coalesce and write
        // to cold_store immediately (note: in a non-CFAPI temp dir CfConvertToPlaceholder
        // returns ERROR_INVALID_FUNCTION after the cold write succeeds, so verify the cold file).
        process_pending_ops(
            &sync_root,
            &cold_store,
            &tracker,
            Duration::from_millis(0),
            true,
            false,
            &None,
            &None,
            &mut copy_buf,
        );
        assert_eq!(fs::read(cold_store.join("Game_26.db")).unwrap(), b"payload-v1");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_scan_dirty_placeholders_parallel_fast_path_and_skips_junction() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_fast_dirty_scan_{}",
            std::process::id()
        ));
        let sync_root = base.join("sync");
        let external = base.join("external_passthrough");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(sync_root.join("a\\b")).unwrap();
        fs::create_dir_all(sync_root.join("c")).unwrap();
        fs::create_dir_all(&external).unwrap();

        fs::write(sync_root.join("root.txt"), b"r").unwrap();
        fs::write(sync_root.join("a\\b\\deep.dat"), b"d").unwrap();
        fs::write(sync_root.join("c\\sibling.log"), b"s").unwrap();
        fs::write(external.join("should_not_scan.bin"), b"ext").unwrap();

        // Create an NTFS junction inside sync_root pointing to external dir (simulates auto-passthrough).
        let junc = sync_root.join("passthrough_dir");
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junc.to_string_lossy(),
                &external.to_string_lossy(),
            ])
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J should succeed");

        let guard = PlaceholderExposeGuard::enter();
        assert!(
            guard.is_active(),
            "RtlSetThreadPlaceholderCompatibilityMode should be available on Windows 10+"
        );
        drop(guard);

        let tracker = DirtyTracker::new();
        let found = scan_dirty_placeholders(&sync_root, &tracker);
        assert_eq!(found, 3, "should detect all 3 plain files and skip junction");
        assert!(tracker.is_dirty("root.txt"));
        assert!(tracker.is_dirty("a\\b\\deep.dat"));
        assert!(tracker.is_dirty("c\\sibling.log"));
        assert!(!tracker.is_dirty("passthrough_dir\\should_not_scan.bin"));

        let _ = fs::remove_dir(&junc);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_spawn_startup_recovery_staggers_until_gate_clears() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_recovery_stagger_{}",
            std::process::id()
        ));
        let sync_root = base.join("sync");
        let cold_store = base.join("cold");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&sync_root).unwrap();
        fs::create_dir_all(&cold_store).unwrap();
        fs::write(sync_root.join("leftover.sav"), b"save-data").unwrap();

        let tracker = Arc::new(DirtyTracker::new());
        let mut svc = WritebackService::start_with_options(
            sync_root.clone(),
            cold_store.clone(),
            Arc::clone(&tracker),
            60_000, // keep pending in tracker so we can observe queued dirty item
            false,
            None,
            None,
            true,
        )
        .unwrap();

        let gate_busy = Arc::new(AtomicBool::new(true));
        let gate_ref = Arc::clone(&gate_busy);
        svc.spawn_startup_recovery(Some(Arc::new(move || gate_ref.load(Ordering::Acquire))));

        // While gate_busy is true, recovery must NOT queue leftover.sav.
        thread::sleep(Duration::from_millis(200));
        assert_eq!(
            tracker.pending_len(),
            0,
            "startup recovery must wait while pre-Hot alignment gate is busy"
        );

        // Once gate clears, recovery scans and queues leftover.sav promptly.
        gate_busy.store(false, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !tracker.is_dirty("leftover.sav") {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            tracker.is_dirty("leftover.sav"),
            "startup recovery should queue leftover.sav once gate clears"
        );

        svc.stop();
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    #[ignore]
    fn verify_fast_dirty_scan_real_cfapi_4_states() {
        let base = PathBuf::from(format!(
            r"E:\TideCache\logs\_cfapi_dirty_probe_{}",
            std::process::id()
        ));
        let cold_dir = base.join("cold");
        let sync_dir = base.join("sync");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(cold_dir.join("sub")).unwrap();
        fs::write(cold_dir.join("sub\\dehydrated_insync.bin"), b"cold-payload-1234").unwrap();

        crate::sync_root::register_sync_root(&sync_dir).unwrap();
        let run_result = std::panic::catch_unwind(|| {
            // 1. Dehydrated IN_SYNC placeholder (inside a cloud placeholder directory `sub`)
            let _ = crate::placeholder::sync_placeholders(&cold_dir, &sync_dir).unwrap();
            let p_dehydrated = sync_dir.join("sub\\dehydrated_insync.bin");
            assert!(
                is_placeholder_in_sync(&p_dehydrated).unwrap(),
                "dehydrated placeholder must be IN_SYNC"
            );

            // 2. Hydrated IN_SYNC placeholder
            let p_hydrated = sync_dir.join("sub\\hydrated_insync.bin");
            fs::write(&p_hydrated, b"hydrated-insync-data").unwrap();
            convert_to_in_sync_placeholder(&p_hydrated, "sub\\hydrated_insync.bin").unwrap();
            assert!(
                is_placeholder_in_sync(&p_hydrated).unwrap(),
                "hydrated placeholder must be IN_SYNC"
            );

            // 3. Modified NOT_IN_SYNC placeholder (via explicit CfSetInSyncState + write)
            let p_modified = sync_dir.join("sub\\modified_not_insync.bin");
            fs::write(&p_modified, b"v1-data").unwrap();
            convert_to_in_sync_placeholder(&p_modified, "sub\\modified_not_insync.bin").unwrap();
            assert!(is_placeholder_in_sync(&p_modified).unwrap());
            set_in_sync_with_usn(&p_modified, false, None).unwrap();
            fs::write(&p_modified, b"v2-modified-data").unwrap();
            assert!(
                !is_placeholder_in_sync(&p_modified).unwrap(),
                "modified placeholder must be NOT_IN_SYNC"
            );

            // 4. Direct game overwrite on hydrated IN_SYNC placeholder (NO manual CfSetInSyncState)
            let p_direct_overwrite = sync_dir.join("sub\\direct_overwrite.sav");
            fs::write(&p_direct_overwrite, b"save-v1").unwrap();
            convert_to_in_sync_placeholder(&p_direct_overwrite, "sub\\direct_overwrite.sav").unwrap();
            assert!(is_placeholder_in_sync(&p_direct_overwrite).unwrap());
            fs::write(&p_direct_overwrite, b"save-v2-game-write").unwrap();
            let direct_old = is_placeholder_in_sync(&p_direct_overwrite).unwrap();
            assert!(!direct_old, "cldflt must auto-clear IN_SYNC on direct write");

            // 5. 1-byte append on hydrated IN_SYNC placeholder (NO manual CfSetInSyncState)
            let p_append = sync_dir.join("sub\\append_1byte.log");
            fs::write(&p_append, b"line1").unwrap();
            convert_to_in_sync_placeholder(&p_append, "sub\\append_1byte.log").unwrap();
            assert!(is_placeholder_in_sync(&p_append).unwrap());
            {
                let mut f = fs::OpenOptions::new().append(true).open(&p_append).unwrap();
                f.write_all(b"!").unwrap();
                f.sync_all().unwrap();
            }
            let append_old_in_sync = is_placeholder_in_sync(&p_append).unwrap();

            // 6. Read-only hydrated IN_SYNC placeholder
            let p_readonly = sync_dir.join("sub\\readonly_insync.pak");
            fs::write(&p_readonly, b"immutable-pak").unwrap();
            convert_to_in_sync_placeholder(&p_readonly, "sub\\readonly_insync.pak").unwrap();
            let mut perms = fs::metadata(&p_readonly).unwrap().permissions();
            perms.set_readonly(true);
            fs::set_permissions(&p_readonly, perms).unwrap();
            assert!(is_placeholder_in_sync(&p_readonly).unwrap());

            // 7. Brand-new plain (non-placeholder) file
            let p_plain = sync_dir.join("sub\\plain_new.bin");
            fs::write(&p_plain, b"brand-new-plain").unwrap();
            assert!(
                !is_placeholder_in_sync(&p_plain).unwrap(),
                "plain file must be NOT_IN_SYNC"
            );

            // Run fast zero-handle parallel dirty scan and verify 100% match with CfGetPlaceholderInfo
            let tracker = DirtyTracker::new();
            let found = scan_dirty_placeholders(&sync_dir, &tracker);
            println!(
                "CFAPI 7-state probe: found={} dehydrated_dirty={} hydrated_dirty={} readonly_dirty={} modified_dirty={} direct_overwrite_dirty={} append_dirty={} (append_old_in_sync={}) plain_dirty={}",
                found,
                tracker.is_dirty("sub\\dehydrated_insync.bin"),
                tracker.is_dirty("sub\\hydrated_insync.bin"),
                tracker.is_dirty("sub\\readonly_insync.pak"),
                tracker.is_dirty("sub\\modified_not_insync.bin"),
                tracker.is_dirty("sub\\direct_overwrite.sav"),
                tracker.is_dirty("sub\\append_1byte.log"),
                append_old_in_sync,
                tracker.is_dirty("sub\\plain_new.bin"),
            );
            // Clear readonly before cleanup
            let mut perms2 = fs::metadata(&p_readonly).unwrap().permissions();
            perms2.set_readonly(false);
            let _ = fs::set_permissions(&p_readonly, perms2);

            let expected_found = if append_old_in_sync { 3 } else { 4 };
            assert_eq!(found, expected_found, "must match CfGetPlaceholderInfo count exactly");
            assert!(!tracker.is_dirty("sub\\dehydrated_insync.bin"));
            assert!(!tracker.is_dirty("sub\\hydrated_insync.bin"));
            assert!(!tracker.is_dirty("sub\\readonly_insync.pak"));
            assert!(tracker.is_dirty("sub\\modified_not_insync.bin"));
            assert!(tracker.is_dirty("sub\\direct_overwrite.sav"));
            assert_eq!(tracker.is_dirty("sub\\append_1byte.log"), !append_old_in_sync);
            assert!(tracker.is_dirty("sub\\plain_new.bin"));
        });

        let _ = crate::sync_root::unregister_sync_root(&sync_dir);
        let _ = fs::remove_dir_all(&base);
        if let Err(e) = run_result {
            std::panic::resume_unwind(e);
        }
    }

    #[test]
    #[ignore]
    fn bench_fast_dirty_scan_real_sync_root() {
        let sync_root = Path::new(r"E:\TideCacheRoot");
        assert!(sync_root.exists(), "E:\\TideCacheRoot must exist");
        let tracker = DirtyTracker::new();
        let t0 = Instant::now();
        let found = scan_dirty_placeholders(sync_root, &tracker);
        let elapsed_ms = t0.elapsed().as_millis();
        println!(
            "REAL_SYNC_ROOT_FAST_SCAN: elapsed_ms={} found={}",
            elapsed_ms, found
        );
    }
}
