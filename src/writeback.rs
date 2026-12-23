use anyhow::{Context, Result};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadDirectoryChangesW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED,
    FILE_ACTION_RENAMED_NEW_NAME, FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::CancelIoEx;

use crate::placeholder::{convert_to_in_sync_placeholder, is_placeholder_in_sync, set_in_sync};
use crate::sync_root::to_wide;

pub struct DirtyTracker {
    dirty: Mutex<HashMap<String, Instant>>,
    pub writebacks_completed: AtomicU64,
    pub writeback_errors: AtomicU64,
    pub dehydrates_blocked: AtomicU64,
}

impl DirtyTracker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            dirty: Mutex::new(HashMap::new()),
            writebacks_completed: AtomicU64::new(0),
            writeback_errors: AtomicU64::new(0),
            dehydrates_blocked: AtomicU64::new(0),
        })
    }

    pub fn normalize(rel: &str) -> String {
        rel.replace('/', "\\").trim_start_matches('\\').to_lowercase()
    }

    pub fn mark_dirty(&self, rel_path: &str) {
        let key = Self::normalize(rel_path);
        if key.is_empty() || key.ends_with(".tidecache.tmp") {
            return;
        }
        let mut guard = self.dirty.lock().unwrap();
        guard.insert(key, Instant::now());
    }

    pub fn is_dirty(&self, rel_path: &str) -> bool {
        let key = Self::normalize(rel_path);
        let guard = self.dirty.lock().unwrap();
        guard.contains_key(&key)
    }

    pub fn record_blocked_dehydrate(&self) {
        self.dehydrates_blocked.fetch_add(1, Ordering::Relaxed);
    }

    pub fn take_ready(&self, debounce: Duration) -> Vec<(String, Instant)> {
        let now = Instant::now();
        let guard = self.dirty.lock().unwrap();
        guard
            .iter()
            .filter(|(_, ts)| now.duration_since(**ts) >= debounce)
            .map(|(k, ts)| (k.clone(), *ts))
            .collect()
    }

    pub fn clear_if_unchanged(&self, rel_key: &str, expected_ts: Instant) {
        let mut guard = self.dirty.lock().unwrap();
        if let Some(ts) = guard.get(rel_key) {
            if *ts == expected_ts {
                guard.remove(rel_key);
            }
        }
    }
}

pub struct WritebackService {
    stop_flag: Arc<AtomicBool>,
    dir_handle_raw: isize,
    watcher_thread: Option<JoinHandle<()>>,
    flusher_thread: Option<JoinHandle<()>>,
}

impl WritebackService {
    pub fn start(
        sync_root: PathBuf,
        cold_store: PathBuf,
        tracker: Arc<DirtyTracker>,
        debounce_ms: u64,
        verbose: bool,
    ) -> Result<Self> {
        let root_wide = to_wide(&sync_root);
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
        let raw_handle = handle.0 as isize;

        let watcher_stop = Arc::clone(&stop_flag);
        let watcher_tracker = Arc::clone(&tracker);
        let watcher_sync_root = sync_root.clone();
        let watcher_thread = thread::Builder::new()
            .name("tidecache-watcher".to_string())
            .spawn(move || {
                watcher_loop(
                    raw_handle,
                    watcher_sync_root,
                    watcher_tracker,
                    watcher_stop,
                    verbose,
                );
            })?;

        let flusher_stop = Arc::clone(&stop_flag);
        let flusher_tracker = Arc::clone(&tracker);
        let debounce = Duration::from_millis(debounce_ms);
        let flusher_thread = thread::Builder::new()
            .name("tidecache-writeback".to_string())
            .spawn(move || {
                flusher_loop(
                    sync_root,
                    cold_store,
                    flusher_tracker,
                    flusher_stop,
                    debounce,
                    verbose,
                );
            })?;

        Ok(Self {
            stop_flag,
            dir_handle_raw: raw_handle,
            watcher_thread: Some(watcher_thread),
            flusher_thread: Some(flusher_thread),
        })
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        unsafe {
            let h = HANDLE(self.dir_handle_raw as *mut _);
            let _ = CancelIoEx(h, None);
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

fn watcher_loop(
    raw_handle: isize,
    sync_root: PathBuf,
    tracker: Arc<DirtyTracker>,
    stop_flag: Arc<AtomicBool>,
    verbose: bool,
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
            thread::sleep(Duration::from_millis(50));
            continue;
        }

        let mut offset = 0usize;
        while offset < bytes_returned as usize {
            let info = unsafe { &*(buf.as_ptr().add(offset) as *const FILE_NOTIFY_INFORMATION) };
            let name_len_u16 = (info.FileNameLength as usize) / 2;
            let name_slice =
                unsafe { std::slice::from_raw_parts(info.FileName.as_ptr(), name_len_u16) };
            let rel_name = String::from_utf16_lossy(name_slice);

            if info.Action == FILE_ACTION_ADDED
                || info.Action == FILE_ACTION_MODIFIED
                || info.Action == FILE_ACTION_RENAMED_NEW_NAME
            {
                let full_path = sync_root.join(&rel_name);
                // Only mark regular files whose kernel InSync state is NOT_IN_SYNC
                // (avoids marking hydration writes triggered by cldflt itself!)
                if let Ok(meta) = fs::metadata(&full_path) {
                    if meta.is_file() {
                        let in_sync = is_placeholder_in_sync(&full_path).unwrap_or(false);
                        if !in_sync {
                            tracker.mark_dirty(&rel_name);
                            if verbose {
                                eprintln!("[TideCache][DIRTY] marked dirty: {}", rel_name);
                            }
                        }
                    }
                }
            }

            if info.NextEntryOffset == 0 {
                break;
            }
            offset += info.NextEntryOffset as usize;
        }
    }
}

fn flusher_loop(
    sync_root: PathBuf,
    cold_store: PathBuf,
    tracker: Arc<DirtyTracker>,
    stop_flag: Arc<AtomicBool>,
    debounce: Duration,
    verbose: bool,
) {
    while !stop_flag.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(200));
        let ready = tracker.take_ready(debounce);
        for (rel_key, ts) in ready {
            if stop_flag.load(Ordering::SeqCst) {
                break;
            }
            match flush_one_file(&sync_root, &cold_store, &rel_key, verbose) {
                Ok(()) => {
                    tracker.clear_if_unchanged(&rel_key, ts);
                    tracker.writebacks_completed.fetch_add(1, Ordering::Relaxed);
                }
                Err(err) => {
                    tracker.writeback_errors.fetch_add(1, Ordering::Relaxed);
                    eprintln!("[TideCache][WRITEBACK][ERROR] {}: {err:#}", rel_key);
                }
            }
        }
    }
}

/// Atomically write a dirty file from Sync Root back to HDD cold_store,
/// then mark it InSync (converting newly created files to placeholders first).
pub fn flush_one_file(
    sync_root: &Path,
    cold_store: &Path,
    rel_path: &str,
    verbose: bool,
) -> Result<()> {
    let sync_path = sync_root.join(rel_path);
    if !sync_path.exists() {
        return Ok(());
    }
    let cold_path = cold_store.join(rel_path);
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

    let src_mtime = fs::metadata(&sync_path).ok().and_then(|m| m.modified().ok());

    {
        let mut src = File::open(&sync_path)
            .with_context(|| format!("failed to open dirty sync file {}", sync_path.display()))?;
        let mut dst = File::create(&tmp_path)
            .with_context(|| format!("failed to create tmp file {}", tmp_path.display()))?;
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n])?;
        }
        // Preserve SSD file's LastWriteTime on the HDD copy so subsequent reconcile
        // passes do not mistake the freshly flushed file for an external HDD update
        // and falsely dehydrate it (eliminating 2x writeback->rehydrate amplification).
        if let Some(mtime) = src_mtime {
            let _ = dst.set_modified(mtime);
        }
        dst.sync_all()?;
    }

    // Atomic replace on NTFS
    fs::rename(&tmp_path, &cold_path).with_context(|| {
        format!(
            "atomic rename failed {} -> {}",
            tmp_path.display(),
            cold_path.display()
        )
    })?;

    // Try setting InSync; if it's a brand new plain file, convert to placeholder first
    if set_in_sync(&sync_path, true).is_err() {
        convert_to_in_sync_placeholder(&sync_path, rel_path)?;
    }

    if verbose {
        eprintln!("[TideCache][WRITEBACK] flushed {} -> HDD & marked InSync", rel_path);
    }
    Ok(())
}
