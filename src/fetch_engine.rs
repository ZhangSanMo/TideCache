use anyhow::{bail, Context, Result};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::mem::size_of;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::NTSTATUS;
use windows::Win32::Storage::CloudFilters::{
    CfExecute, CF_CONNECTION_KEY, CF_OPERATION_INFO, CF_OPERATION_PARAMETERS,
    CF_OPERATION_PARAMETERS_0, CF_OPERATION_PARAMETERS_0_6,
    CF_OPERATION_TRANSFER_DATA_FLAG_NONE, CF_OPERATION_TYPE_TRANSFER_DATA,
};

use crate::eviction::AccessTracker;
use crate::fault_healing::FaultHealingEngine;
use crate::tbw::TbwCounter;

pub const CLUSTER_ALIGN_SIZE: u64 = 4 * 1024; // 4 KiB NTFS cluster (pure 1.0x demand hydration)
pub const MAX_QUEUE_COALESCE_BYTES: u64 = 256 * 1024; // 256 KiB queue-coalescing cap
pub const RAM_CHUNK_SIZE: u64 = 512 * 1024; // 512 KiB HDD-optimal shared RAM read-ahead chunk
const RAM_CACHE_IDLE_TTL: Duration = Duration::from_secs(90); // Reclaim idle cold RAM slabs promptly
const STREAM_SLOTS: usize = 4; // Per-file concurrent sequential stream slots for RAM prefetch detection
const TRANSFER_CHUNK_SIZE: usize = 512 * 1024; // 512 KiB per CfExecute call
const MAX_SEQ_ENTRIES: usize = 4096; // Bounded seq_map prevents unbounded 7x24 memory growth
const HOST_PROCESS_NAMES: &[&str] = &[
    "svchost.exe",
    "dllhost.exe",
    "rundll32.exe",
    "backgroundtaskhost.exe",
    "taskhostw.exe",
];
const STATUS_SUCCESS: i32 = 0;
const STATUS_UNSUCCESSFUL: i32 = 0xC000_0001u32 as i32;

pub const TRANSFER_DATA_PARAM_SIZE: u32 =
    (std::mem::offset_of!(CF_OPERATION_PARAMETERS, Anonymous)
        + size_of::<CF_OPERATION_PARAMETERS_0_6>()) as u32;

pub struct FetchJob {
    pub rel_path: String,
    pub connection_key: CF_CONNECTION_KEY,
    pub transfer_key: i64,
    pub request_key: i64,
    pub required_offset: u64,
    pub required_len: u64,
    pub submit_seq: u64,
    /// Populated only when in Cold Mode to report Cold-Mode Penetration (ADR-0001).
    pub caller_process: Option<String>,
    pub caller_pid: Option<u32>,
    pub priority_hint: u8,
    pub enqueued_at: Option<Instant>,
}

#[derive(Default, Clone, Copy)]
struct StreamSlot {
    /// End offset of the last transfer in this stream (exact contiguity anchor for RAM prefetch).
    last_xfer_end: u64,
    /// Consecutive exact-contiguity hits (streak >= 1 activates 512 KiB RAM read-ahead).
    streak: u32,
    /// Monotonic touch tick for LRU slot replacement.
    last_tick: u64,
}

#[derive(Default)]
struct SeqTracker {
    slots: [StreamSlot; STREAM_SLOTS],
    tick: u64,
}

pub fn extract_image_basename(image_path: &str) -> String {
    image_path
        .rsplit(|c| c == '\\' || c == '/')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase()
}

pub fn is_generic_host_image(image_path: &str) -> bool {
    let base = extract_image_basename(image_path);
    HOST_PROCESS_NAMES.iter().any(|&h| h == base)
}

/// Extract concise argument hint for generic host processes (e.g. `svchost.exe -k netsvcs`).
fn extract_cmd_hint(command_line: &str) -> Option<String> {
    let trimmed = command_line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let rest = if let Some(after_open) = trimmed.strip_prefix('"') {
        after_open.split_once('"').map(|(_, r)| r.trim()).unwrap_or("")
    } else {
        trimmed
            .split_once(char::is_whitespace)
            .map(|(_, r)| r.trim())
            .unwrap_or("")
    };
    if rest.is_empty() {
        return None;
    }
    let mut compact = String::new();
    for tok in rest.split_whitespace() {
        if !compact.is_empty() {
            compact.push(' ');
        }
        compact.push_str(tok);
        if compact.len() >= 48 {
            compact.truncate(48);
            break;
        }
    }
    if compact.is_empty() {
        None
    } else {
        Some(compact)
    }
}

pub fn normalize_process_label(image_path: &str, command_line: Option<&str>) -> String {
    let base = extract_image_basename(image_path);
    if base.is_empty() {
        return "<unknown>".to_string();
    }
    if HOST_PROCESS_NAMES.iter().any(|&h| h == base) {
        if let Some(hint) = command_line.and_then(extract_cmd_hint) {
            return format!("{} ({})", base, hint);
        }
    }
    base
}

#[derive(Debug, Clone, Default)]
pub struct ColdPenetrationSnapshot {
    pub active: bool,
    pub bytes: u64,
    pub requests: u64,
    pub process: Option<String>,
    pub pid: Option<u32>,
}

/// Lightweight Cold-Mode Penetration tracker (only locked when a fetch occurs in Cold Mode).
#[derive(Default)]
struct ColdPenetrationTracker {
    bytes: u64,
    requests: u64,
    last_proc: Option<String>,
    last_pid: Option<u32>,
    last_at: Option<Instant>,
    last_log: Option<Instant>,
}

impl ColdPenetrationTracker {
    fn record(
        &mut self,
        proc_label: String,
        pid: Option<u32>,
        xfer_bytes: u64,
    ) -> Option<(String, Option<u32>, u64, u64)> {
        let now = Instant::now();
        self.bytes = self.bytes.saturating_add(xfer_bytes);
        self.requests = self.requests.saturating_add(1);
        self.last_proc = Some(proc_label.clone());
        self.last_pid = pid;
        self.last_at = Some(now);
        let should_log = self
            .last_log
            .map(|t| now.duration_since(t) >= Duration::from_secs(30))
            .unwrap_or(true);
        if should_log {
            self.last_log = Some(now);
            Some((proc_label, pid, self.bytes, self.requests))
        } else {
            None
        }
    }
}

#[derive(Default)]
pub struct FetchStats {
    pub total_requests: AtomicU64,
    pub aligned_requests: AtomicU64,
    pub requested_bytes: AtomicU64,
    pub bytes_transferred: AtomicU64,
    pub in_flight_canceled_bytes: AtomicU64,
    pub queue_coalesced: AtomicU64,
    pub queue_wait_us: AtomicU64,
    pub hdd_read_us: AtomicU64,
    pub cf_execute_us: AtomicU64,
    pub ram_cache_hits: AtomicU64,
    pub ram_cache_hit_bytes: AtomicU64,
    pub whole_hydrated_files: AtomicU64,
    pub whole_hydrated_bytes: AtomicU64,
    pub errors: AtomicU64,
    pub cancellations: AtomicU64,
}

impl FetchStats {
    pub fn summary(&self) -> String {
        format!(
            "requests={} aligned={} q_coalesced={} req_bytes={} xfer_bytes={} whole_files={} whole_bytes={} cancel_saved={} ram_hits={} ram_hit_bytes={} q_wait_us={} hdd_read_us={} cf_exec_us={} errors={} cancels={}",
            self.total_requests.load(Ordering::Relaxed),
            self.aligned_requests.load(Ordering::Relaxed),
            self.queue_coalesced.load(Ordering::Relaxed),
            self.requested_bytes.load(Ordering::Relaxed),
            self.bytes_transferred.load(Ordering::Relaxed),
            self.whole_hydrated_files.load(Ordering::Relaxed),
            self.whole_hydrated_bytes.load(Ordering::Relaxed),
            self.in_flight_canceled_bytes.load(Ordering::Relaxed),
            self.ram_cache_hits.load(Ordering::Relaxed),
            self.ram_cache_hit_bytes.load(Ordering::Relaxed),
            self.queue_wait_us.load(Ordering::Relaxed),
            self.hdd_read_us.load(Ordering::Relaxed),
            self.cf_execute_us.load(Ordering::Relaxed),
            self.errors.load(Ordering::Relaxed),
            self.cancellations.load(Ordering::Relaxed),
        )
    }
}
struct RamChunk {
    data: Arc<Vec<u8>>,
    gen: u64,
    last_hit: Instant,
    tick: u64,
}

/// Shared lazy-allocated LRU RAM read-ahead cache decoupling HDD sequential read granularity
/// (`512 KiB`) from SSD `CfExecute` hydration granularity (exact / tightly bounded).
/// Every entry is tagged with `handle_gen` so any writeback/reconcile/rename invalidates it
/// immediately, and idle chunks expire after `RAM_CACHE_IDLE_TTL` to return memory to the OS.
struct RamReadCache {
    chunks: HashMap<(String, u64), RamChunk>,
    total_bytes: u64,
    max_bytes: u64,
    tick: u64,
    last_prune: Instant,
}

impl RamReadCache {
    fn new(max_bytes: u64) -> Self {
        Self {
            chunks: HashMap::new(),
            total_bytes: 0,
            max_bytes,
            tick: 0,
            last_prune: Instant::now(),
        }
    }

    fn get(&mut self, rel_path: &str, chunk_idx: u64, cur_gen: u64) -> Option<Arc<Vec<u8>>> {
        if self.max_bytes == 0 {
            return None;
        }
        let key = (rel_path.to_string(), chunk_idx);
        let expired = match self.chunks.get(&key) {
            Some(c) => c.gen != cur_gen || c.last_hit.elapsed() > RAM_CACHE_IDLE_TTL,
            None => return None,
        };
        if expired {
            if let Some(old) = self.chunks.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(old.data.len() as u64);
            }
            return None;
        }
        self.tick = self.tick.saturating_add(1);
        let tick = self.tick;
        let entry = self.chunks.get_mut(&key)?;
        entry.last_hit = Instant::now();
        entry.tick = tick;
        Some(Arc::clone(&entry.data))
    }

    fn prune_stale(&mut self, cur_gen: u64) {
        let now = Instant::now();
        self.last_prune = now;
        self.chunks.retain(|_, c| {
            let keep = c.gen == cur_gen && now.duration_since(c.last_hit) <= RAM_CACHE_IDLE_TTL;
            if !keep {
                self.total_bytes = self.total_bytes.saturating_sub(c.data.len() as u64);
            }
            keep
        });
    }

    fn insert(&mut self, rel_path: String, chunk_idx: u64, data: Arc<Vec<u8>>, cur_gen: u64) {
        let sz = data.len() as u64;
        if self.max_bytes == 0 || sz == 0 || sz > self.max_bytes {
            return;
        }
        if self.last_prune.elapsed() >= Duration::from_secs(15) {
            self.prune_stale(cur_gen);
        }
        let key = (rel_path, chunk_idx);
        if let Some(old) = self.chunks.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.data.len() as u64);
        }
        while self.total_bytes.saturating_add(sz) > self.max_bytes && !self.chunks.is_empty() {
            if let Some(oldest_key) = self
                .chunks
                .iter()
                .min_by_key(|(_, c)| c.tick)
                .map(|(k, _)| k.clone())
            {
                if let Some(evicted) = self.chunks.remove(&oldest_key) {
                    self.total_bytes = self.total_bytes.saturating_sub(evicted.data.len() as u64);
                }
            } else {
                break;
            }
        }
        self.tick = self.tick.saturating_add(1);
        let now = Instant::now();
        self.chunks.insert(
            key,
            RamChunk {
                data,
                gen: cur_gen,
                last_hit: now,
                tick: self.tick,
            },
        );
        self.total_bytes = self.total_bytes.saturating_add(sz);
    }

    fn clear(&mut self) {
        self.chunks.clear();
        self.total_bytes = 0;
    }

    fn remove_path(&mut self, rel_path: &str) -> bool {
        let before = self.chunks.len();
        self.chunks.retain(|(p, _), c| {
            let keep = !same_rel_path(p, rel_path);
            if !keep {
                self.total_bytes = self.total_bytes.saturating_sub(c.data.len() as u64);
            }
            keep
        });
        self.chunks.len() != before
    }

    fn contains(&self, rel_path: &str, chunk_idx: u64, cur_gen: u64) -> bool {
        if self.max_bytes == 0 {
            return false;
        }
        match self.chunks.get(&(rel_path.to_string(), chunk_idx)) {
            Some(c) => c.gen == cur_gen && c.last_hit.elapsed() <= RAM_CACHE_IDLE_TTL,
            None => false,
        }
    }

    fn total_bytes(&self) -> u64 {
        self.total_bytes
    }
}

struct PrefetchQueue {
    /// `(rel_path, chunk_idx, file_size, expected_gen)`
    jobs: VecDeque<(String, u64, u64, u64)>,
    in_flight: HashSet<(String, u64)>,
    /// The slab currently being read from HDD by `tidecache-prefetch`.
    /// Workers wait on `prefetch_state.1` only when requesting this exact active slab,
    /// eliminating duplicate HDD seeks without blocking behind unrelated queued slabs.
    active_key: Option<(String, u64)>,
    shutting_down: bool,
}

impl PrefetchQueue {
    fn new() -> Self {
        Self {
            jobs: VecDeque::new(),
            in_flight: HashSet::new(),
            active_key: None,
            shutting_down: false,
        }
    }
}

fn norm_rel_key(rel_path: &str) -> String {
    rel_path.replace('/', "\\").to_lowercase()
}

fn same_rel_path(a: &str, b: &str) -> bool {
    let mut ia = a
        .bytes()
        .map(|c| if c == b'/' { b'\\' } else { c.to_ascii_lowercase() });
    let mut ib = b
        .bytes()
        .map(|c| if c == b'/' { b'\\' } else { c.to_ascii_lowercase() });
    loop {
        match (ia.next(), ib.next()) {
            (Some(x), Some(y)) if x == y => continue,
            (None, None) => return true,
            _ => return false,
        }
    }
}

struct SharedState {
    /// Higher-priority interactive jobs (`priority_hint > 0`).
    high_queue: VecDeque<FetchJob>,
    /// Default / background jobs (`priority_hint == 0`).
    low_queue: VecDeque<FetchJob>,
    /// Consecutive pops from `high_queue` used for 4:1 anti-starvation scheduling.
    high_streak: u32,
    shutting_down: bool,
    seq_map: HashMap<String, SeqTracker>,
    /// Recent per-path invalidations `(path_inv_seq, normalized_rel_path)` so workers drop
    /// only the affected file's cached HDD handle without nuking unrelated hot files.
    path_invalidations: VecDeque<(u64, String)>,
    /// Refcount of open cached HDD handles per normalized `rel_path` across workers + prefetcher.
    open_handles: HashMap<String, usize>,
    /// Active worker transfer ranges: (worker_slot_id, rel_path, start, end)
    in_flight: Vec<(u64, String, u64, u64)>,
    next_flight_id: u64,
    /// Shared monotonic sequence counter ordering submit() vs cancel_range() so a
    /// stale CANCEL_FETCH_DATA can never abort a newer FETCH_DATA on the same TransferKey.
    event_seq: u64,
    /// Recent CANCEL_FETCH_DATA ranges to abort in-flight chunks mid-loop:
    /// (transfer_key, cancel_start, cancel_end, cancel_event_seq, timestamp)
    canceled_ranges: Vec<(i64, u64, u64, u64, Instant)>,
}

pub struct FetchEngine {
    cold_store: PathBuf,
    #[allow(dead_code)]
    verbose: bool,
    state: Arc<(Mutex<SharedState>, Condvar)>,
    /// Lightweight Cold-Mode Penetration tracker (only locked when a fetch occurs in Cold Mode).
    cold_penetration: Mutex<ColdPenetrationTracker>,
    has_active_cancels: AtomicBool,
    /// Generation counter bumped on global invalidation (directory rename/delete or full
    /// reconcile) so per-worker HDD handle caches and the shared RAM read cache drop stale data.
    handle_gen: AtomicU64,
    /// Monotonic counter bumped on targeted single-file invalidation (`invalidate_path`)
    /// so workers evict only that file's handle without clearing unrelated hot RAM slabs.
    path_inv_seq: AtomicU64,
    /// Per-file mutex serializing ONLY `CfExecute` calls on the same `rel_path`.
    /// Prevents concurrent/out-of-order `CfExecute` on the same file from hitting cldflt.sys's
    /// ~15.625 ms timer stall while allowing full concurrent HDD reads (NCQ) and RAM lookups.
    cf_exec_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Per-file concurrent `TransferKey` dedup guard for `WholeOnly` synchronous whole-file hydration.
    /// Value: `(in_progress, last_done_event_seq)`.
    whole_inflight: Mutex<HashMap<String, (bool, u64)>>,
    /// Shared lazy-allocated LRU RAM read-ahead cache (`512 KiB` HDD-optimal slabs).
    /// Independent mutex so RAM lookups never contend with the job queue mutex.
    ram_cache: Mutex<RamReadCache>,
    /// Single-thread async next-slab prefetcher so HDD reads pipeline with SSD `CfExecute` writes.
    prefetch_state: Arc<(Mutex<PrefetchQueue>, Condvar)>,
    prefetch_handle: Mutex<Option<JoinHandle<()>>>,
    stats: Arc<FetchStats>,
    access_tracker: Arc<AccessTracker>,
    tbw: Arc<TbwCounter>,
    cold_health_cb: std::sync::OnceLock<Arc<dyn Fn(Option<(Option<i32>, String)>) + Send + Sync>>,
    read_hit_cb: std::sync::OnceLock<Arc<dyn Fn(&str, u64) + Send + Sync>>,
    cold_mode_flag: std::sync::OnceLock<Arc<AtomicBool>>,
    fault_healing: std::sync::OnceLock<Arc<FaultHealingEngine>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
    stopped: AtomicBool,
}

impl FetchEngine {
    pub fn new(
        cold_store: PathBuf,
        num_workers: usize,
        ram_cache_mb: u64,
        access_tracker: Arc<AccessTracker>,
        tbw: Arc<TbwCounter>,
        verbose: bool,
    ) -> Arc<Self> {
        let num_workers = num_workers.clamp(1, 8);
        let ram_cache_bytes = ram_cache_mb.saturating_mul(1024 * 1024);

        let state = Arc::new((
            Mutex::new(SharedState {
                high_queue: VecDeque::new(),
                low_queue: VecDeque::new(),
                high_streak: 0,
                shutting_down: false,
                seq_map: HashMap::new(),
                path_invalidations: VecDeque::new(),
                open_handles: HashMap::new(),
                in_flight: Vec::new(),
                next_flight_id: 1,
                event_seq: 1,
                canceled_ranges: Vec::new(),
            }),
            Condvar::new(),
        ));
        let prefetch_state = Arc::new((Mutex::new(PrefetchQueue::new()), Condvar::new()));
        let stats = Arc::new(FetchStats::default());

        let engine = Arc::new(Self {
            cold_store,
            verbose,
            state,
            cold_penetration: Mutex::new(ColdPenetrationTracker::default()),
            has_active_cancels: AtomicBool::new(false),
            handle_gen: AtomicU64::new(1),
            path_inv_seq: AtomicU64::new(0),
            cf_exec_locks: Mutex::new(HashMap::new()),
            whole_inflight: Mutex::new(HashMap::new()),
            ram_cache: Mutex::new(RamReadCache::new(ram_cache_bytes)),
            prefetch_state,
            prefetch_handle: Mutex::new(None),
            stats,
            access_tracker,
            tbw,
            cold_health_cb: std::sync::OnceLock::new(),
            read_hit_cb: std::sync::OnceLock::new(),
            cold_mode_flag: std::sync::OnceLock::new(),
            fault_healing: std::sync::OnceLock::new(),
            workers: Mutex::new(Vec::with_capacity(num_workers)),
            stopped: AtomicBool::new(false),
        });

        let mut handles = engine.workers.lock().unwrap_or_else(|e| e.into_inner());
        for idx in 0..num_workers {
            let eng = Arc::clone(&engine);
            let h = thread::Builder::new()
                .name(format!("tidecache-hdd-{}", idx))
                .spawn(move || eng.worker_loop())
                .expect("failed to spawn fetch worker");
            handles.push(h);
        }
        drop(handles);

        if ram_cache_bytes > 0 {
            let eng = Arc::clone(&engine);
            let ph = thread::Builder::new()
                .name("tidecache-prefetch".to_string())
                .spawn(move || eng.prefetch_loop())
                .ok();
            *engine.prefetch_handle.lock().unwrap_or_else(|e| e.into_inner()) = ph;
        }

        engine
    }

    pub fn ram_cache_bytes(&self) -> u64 {
        self.ram_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .total_bytes()
    }

    pub fn set_cold_health_cb(
        &self,
        cb: Arc<dyn Fn(Option<(Option<i32>, String)>) + Send + Sync>,
    ) {
        let _ = self.cold_health_cb.set(cb);
    }

    pub fn set_read_hit_cb(&self, cb: Arc<dyn Fn(&str, u64) + Send + Sync>) {
        let _ = self.read_hit_cb.set(cb);
    }

    /// Share the EntryController Cold-mode flag so FetchEngine can detect and report
    /// Cold-mode hydration penetration (processes bypassing `entry_path` to read `sync_root` directly).
    pub fn set_cold_mode_flag(&self, flag: Arc<AtomicBool>) {
        let _ = self.cold_mode_flag.set(flag);
    }

    pub fn set_fault_healing(&self, fh: Arc<FaultHealingEngine>) {
        let _ = self.fault_healing.set(fh);
    }

    pub fn is_cold_mode(&self) -> bool {
        self.cold_mode_flag
            .get()
            .map(|f| f.load(Ordering::Acquire))
            .unwrap_or(false)
    }

    /// Snapshot of Cold-mode hydration penetration telemetry for IPC/UI live warning badge.
    pub fn cold_penetration_snapshot(&self) -> ColdPenetrationSnapshot {
        let in_cold = self.is_cold_mode();
        let pt = self
            .cold_penetration
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let active = in_cold
            && pt.bytes > 0
            && pt
                .last_at
                .map(|t| t.elapsed() < Duration::from_secs(60))
                .unwrap_or(false);
        ColdPenetrationSnapshot {
            active,
            bytes: pt.bytes,
            requests: pt.requests,
            process: pt.last_proc.clone(),
            pid: pt.last_pid,
        }
    }

    pub fn stats(&self) -> &FetchStats {
        &self.stats
    }

    fn record_cold_penetration(
        &self,
        caller_process: Option<&str>,
        pid: Option<u32>,
        xfer_bytes: u64,
    ) {
        if xfer_bytes == 0 || !self.is_cold_mode() {
            return;
        }
        let proc_label = caller_process
            .filter(|s| !s.is_empty())
            .unwrap_or("<unknown>")
            .to_string();
        let cold_log = self
            .cold_penetration
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(proc_label, pid, xfer_bytes);
        if let Some((label, eff_pid, total_bytes, total_reqs)) = cold_log {
            crate::tc_warn!(
                "FETCH",
                "cold-mode hydration penetration detected: proc={} pid={:?} cold_total={:.2} MiB ({} reqs) — process is bypassing entry_path and reading sync_root directly",
                label,
                eff_pid,
                total_bytes as f64 / (1024.0 * 1024.0),
                total_reqs,
            );
        }
    }
    fn cf_exec_lock_for(&self, rel_path: &str) -> Arc<Mutex<()>> {
        let key = norm_rel_key(rel_path);
        let mut map = self.cf_exec_locks.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() > 256 && !map.contains_key(&key) {
            map.retain(|_, v| Arc::strong_count(v) > 1);
        }
        Arc::clone(map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
    }

    fn track_handle_open(&self, rel_path: &str) {
        let key = norm_rel_key(rel_path);
        let (lock, _) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard.open_handles.entry(key).or_insert(0) += 1;
    }

    fn track_handle_close(&self, rel_path: &str) {
        let key = norm_rel_key(rel_path);
        let (lock, _) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cnt) = guard.open_handles.get_mut(&key) {
            *cnt = cnt.saturating_sub(1);
            if *cnt == 0 {
                guard.open_handles.remove(&key);
            }
        }
    }

    fn track_handles_clear(&self, handle_cache: &mut HashMap<String, (File, u64, Instant, u64)>) {
        if handle_cache.is_empty() {
            return;
        }
        let keys: Vec<String> = handle_cache.drain().map(|(k, _)| norm_rel_key(&k)).collect();
        let (lock, _) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        for key in keys {
            if let Some(cnt) = guard.open_handles.get_mut(&key) {
                *cnt = cnt.saturating_sub(1);
                if *cnt == 0 {
                    guard.open_handles.remove(&key);
                }
            }
        }
    }

    fn sync_worker_handle_cache(
        &self,
        handle_cache: &mut HashMap<String, (File, u64, Instant, u64)>,
        seen_gen: &mut u64,
        seen_path_inv: &mut u64,
        guard: &mut SharedState,
    ) {
        let cur_gen = self.handle_gen.load(Ordering::Acquire);
        if cur_gen != *seen_gen {
            for (k, _) in handle_cache.drain() {
                let key = norm_rel_key(&k);
                if let Some(cnt) = guard.open_handles.get_mut(&key) {
                    *cnt = cnt.saturating_sub(1);
                    if *cnt == 0 {
                        guard.open_handles.remove(&key);
                    }
                }
            }
            *seen_gen = cur_gen;
            *seen_path_inv = self.path_inv_seq.load(Ordering::Acquire);
            return;
        }
        let cur_path_inv = self.path_inv_seq.load(Ordering::Acquire);
        if cur_path_inv != *seen_path_inv {
            if !handle_cache.is_empty() {
                // If the ring buffer wrapped past seen_path_inv, clear conservatively.
                let oldest = guard
                    .path_invalidations
                    .front()
                    .map(|(s, _)| *s)
                    .unwrap_or(cur_path_inv);
                if *seen_path_inv + 1 < oldest {
                    for (k, _) in handle_cache.drain() {
                        let key = norm_rel_key(&k);
                        if let Some(cnt) = guard.open_handles.get_mut(&key) {
                            *cnt = cnt.saturating_sub(1);
                            if *cnt == 0 {
                                guard.open_handles.remove(&key);
                            }
                        }
                    }
                } else {
                    let mut to_remove = Vec::new();
                    for (seq, inv_norm) in &guard.path_invalidations {
                        if *seq > *seen_path_inv {
                            for k in handle_cache.keys() {
                                if same_rel_path(k, inv_norm) {
                                    to_remove.push(k.clone());
                                }
                            }
                        }
                    }
                    for k in to_remove {
                        if handle_cache.remove(&k).is_some() {
                            let key = norm_rel_key(&k);
                            if let Some(cnt) = guard.open_handles.get_mut(&key) {
                                *cnt = cnt.saturating_sub(1);
                                if *cnt == 0 {
                                    guard.open_handles.remove(&key);
                                }
                            }
                        }
                    }
                }
            }
            *seen_path_inv = cur_path_inv;
        }
    }

    fn was_path_invalidated_since(&self, rel_path: &str, since_seq: u64) -> bool {
        let cur = self.path_inv_seq.load(Ordering::Acquire);
        if cur == since_seq {
            return false;
        }
        let (lock, _) = &*self.state;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let oldest = guard
            .path_invalidations
            .front()
            .map(|(s, _)| *s)
            .unwrap_or(cur);
        if since_seq + 1 < oldest {
            return true;
        }
        guard
            .path_invalidations
            .iter()
            .any(|(seq, inv_norm)| *seq > since_seq && same_rel_path(rel_path, inv_norm))
    }

    /// Global invalidation of all per-worker cached HDD handles and shared RAM read-ahead chunks
    /// (used for directory renames/deletes or full cold-store reconcile).
    /// Returns `true` if any worker/prefetcher held an open HDD handle or active flight.
    pub fn invalidate_all(&self) -> bool {
        self.handle_gen.fetch_add(1, Ordering::Release);
        self.ram_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let prefetch_active = {
            let mut pq = self
                .prefetch_state
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            pq.jobs.clear();
            pq.in_flight.clear();
            pq.active_key.take().is_some()
        };
        self.prefetch_state.1.notify_all();
        let (lock, cv) = &*self.state;
        let had_handles = {
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            !guard.open_handles.is_empty() || !guard.in_flight.is_empty() || prefetch_active
        };
        cv.notify_all();
        had_handles
    }

    /// Backwards-compatible wrapper for callers that only need global invalidation.
    pub fn invalidate_handles(&self) {
        let _ = self.invalidate_all();
    }

    /// Targeted single-file invalidation: drops only `rel_path` from `RamReadCache`,
    /// `PrefetchQueue`, and per-worker HDD handle caches—preserving all unrelated hot
    /// `.wad`/`.pak` slabs and handles during frequent background log/save writebacks.
    /// Returns `true` if any worker/prefetcher currently holds an open OS handle or active
    /// transfer for `rel_path` (so callers only sleep when a handle actually needs release).
    pub fn invalidate_path(&self, rel_path: &str) -> bool {
        let norm = norm_rel_key(rel_path);
        self.ram_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove_path(&norm);
        let prefetch_matched = {
            let mut pq = self
                .prefetch_state
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            pq.jobs.retain(|(p, _, _, _)| !same_rel_path(p, &norm));
            pq.in_flight.retain(|(p, _)| !same_rel_path(p, &norm));
            let active_hit = pq
                .active_key
                .as_ref()
                .map(|(p, _)| same_rel_path(p, &norm))
                .unwrap_or(false);
            if active_hit {
                pq.active_key = None;
            }
            active_hit
        };
        if prefetch_matched {
            self.prefetch_state.1.notify_all();
        }
        let seq = self.path_inv_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let (lock, cv) = &*self.state;
        let had_open_handle = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if guard.path_invalidations.len() >= 256 {
                guard.path_invalidations.pop_front();
            }
            guard.path_invalidations.push_back((seq, norm.clone()));
            guard.open_handles.get(&norm).copied().unwrap_or(0) > 0
                || guard
                    .in_flight
                    .iter()
                    .any(|(_, p, _, _)| same_rel_path(p, &norm))
                || prefetch_matched
        };
        if had_open_handle {
            self.prefetch_state.1.notify_all();
            cv.notify_all();
        }
        had_open_handle
    }

    pub fn submit(&self, mut job: FetchJob) -> bool {
        let (lock, cv) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutting_down {
            return false;
        }
        guard.event_seq = guard.event_seq.saturating_add(1);
        job.submit_seq = guard.event_seq;
        job.enqueued_at = Some(Instant::now());
        if job.priority_hint > 0 {
            guard.high_queue.push_back(job);
        } else {
            guard.low_queue.push_back(job);
        }
        cv.notify_one();
        true
    }

    /// Coalesce adjacent or overlapping queued jobs for the same `(rel_path, transfer_key)`
    /// within `MAX_READAHEAD_BYTES` (256 KiB) total span so one HDD seek satisfies them all.
    fn coalesce_queued_jobs(head: &mut FetchJob, queue: &mut VecDeque<FetchJob>) -> usize {
        let mut merged = 0usize;
        let mut head_start = head.required_offset;
        let mut head_end = head.required_offset.saturating_add(head.required_len);
        // Iterate until no more jobs in the front window can extend the contiguous/overlapping span.
        loop {
            let scan_limit = queue.len().min(16);
            let mut found_idx: Option<usize> = None;
            for i in 0..scan_limit {
                let cand = &queue[i];
                if cand.transfer_key != head.transfer_key
                    || cand.connection_key.0 != head.connection_key.0
                    || cand.rel_path != head.rel_path
                {
                    continue;
                }
                let cs = cand.required_offset;
                let ce = cand.required_offset.saturating_add(cand.required_len);
                // Adjacent or overlapping
                if cs <= head_end && ce >= head_start {
                    let new_s = head_start.min(cs);
                    let new_e = head_end.max(ce);
                    if new_e.saturating_sub(new_s) <= MAX_QUEUE_COALESCE_BYTES {
                        found_idx = Some(i);
                        break;
                    }
                }
            }
            let Some(idx) = found_idx else {
                break;
            };
            let cand = queue.remove(idx).unwrap();
            let cs = cand.required_offset;
            let ce = cand.required_offset.saturating_add(cand.required_len);
            head_start = head_start.min(cs);
            head_end = head_end.max(ce);
            head.required_offset = head_start;
            head.required_len = head_end.saturating_sub(head_start);
            head.submit_seq = head.submit_seq.max(cand.submit_seq);
            head.priority_hint = head.priority_hint.max(cand.priority_hint);
            merged += 1;
        }
        merged
    }

    /// Pop the front job from `queue` and coalesce any adjacent queued jobs for the same file.
    /// Multiple workers may concurrently fetch different offsets of the same file from HDD
    /// (preserving HDD NCQ), while `cf_exec_locks` serializes only the `CfExecute` syscall.
    fn pop_eligible_from(queue: &mut VecDeque<FetchJob>) -> Option<(FetchJob, usize)> {
        let mut job = queue.pop_front()?;
        let merged = Self::coalesce_queued_jobs(&mut job, queue);
        Some((job, merged))
    }

    /// Pop the next eligible job respecting `priority_hint` with a 4:1 anti-starvation ratio
    /// and adjacent same-file coalescing.
    fn pop_next_job(guard: &mut SharedState) -> Option<(FetchJob, usize)> {
        let take_low_for_fairness = !guard.low_queue.is_empty() && guard.high_streak >= 4;
        if !guard.high_queue.is_empty() && !take_low_for_fairness {
            if let Some(pair) = Self::pop_eligible_from(&mut guard.high_queue) {
                guard.high_streak = guard.high_streak.saturating_add(1);
                return Some(pair);
            }
        }
        if let Some(pair) = Self::pop_eligible_from(&mut guard.low_queue) {
            guard.high_streak = 0;
            return Some(pair);
        }
        if let Some(pair) = Self::pop_eligible_from(&mut guard.high_queue) {
            guard.high_streak = guard.high_streak.saturating_add(1);
            return Some(pair);
        }
        None
    }

    /// Cancel queued FETCH_DATA jobs matching exact (TransferKey, offset, len) range,
    /// AND record the cancel range with a monotonic sequence number so any in-flight
    /// worker submitted *before* this cancel aborts remaining speculative chunks.
    /// Note: RequestKey is 0 for FETCH_DATA on Windows 10, so never match by RequestKey.
    pub fn cancel_range(&self, transfer_key: i64, cancel_offset: u64, cancel_len: u64) {
        let cancel_end = cancel_offset.saturating_add(cancel_len);
        let now = Instant::now();
        let (lock, _) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.event_seq = guard.event_seq.saturating_add(1);
        let cancel_seq = guard.event_seq;
        let keep = |j: &FetchJob| {
            let job_end = j.required_offset.saturating_add(j.required_len);
            !(j.transfer_key == transfer_key
                && j.required_offset >= cancel_offset
                && job_end <= cancel_end)
        };
        guard.high_queue.retain(keep);
        guard.low_queue.retain(keep);
        guard
            .canceled_ranges
            .retain(|(_, _, _, _, ts)| now.duration_since(*ts) < Duration::from_secs(5));
        if guard.canceled_ranges.len() >= 64 {
            guard.canceled_ranges.remove(0);
        }
        guard
            .canceled_ranges
            .push((transfer_key, cancel_offset, cancel_end, cancel_seq, now));
        self.has_active_cancels.store(true, Ordering::Release);
        self.stats.cancellations.fetch_add(1, Ordering::Relaxed);
    }

    fn is_chunk_canceled(
        &self,
        transfer_key: i64,
        submit_seq: u64,
        chunk_start: u64,
        chunk_end: u64,
    ) -> bool {
        if !self.has_active_cancels.load(Ordering::Acquire) {
            return false;
        }
        let now = Instant::now();
        let (lock, _) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .canceled_ranges
            .retain(|(_, _, _, _, ts)| now.duration_since(*ts) < Duration::from_secs(5));
        if guard.canceled_ranges.is_empty() {
            self.has_active_cancels.store(false, Ordering::Release);
            return false;
        }
        guard.canceled_ranges.iter().any(|&(tk, cs, ce, cseq, _)| {
            tk == transfer_key && cseq > submit_seq && chunk_start >= cs && chunk_end <= ce
        })
    }

    /// Stop accepting new jobs and wait for all queued/in-flight transfers to complete.
    pub fn shutdown(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        {
            let (lock, cv) = &*self.state;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutting_down = true;
            cv.notify_all();
        }
        {
            let (plock, pcv) = &*self.prefetch_state;
            let mut pq = plock.lock().unwrap_or_else(|e| e.into_inner());
            pq.shutting_down = true;
            pq.jobs.clear();
            pq.in_flight.clear();
            pcv.notify_all();
        }
        let handles: Vec<JoinHandle<()>> = {
            let mut w = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *w)
        };
        for h in handles {
            let _ = h.join();
        }
        if let Some(ph) = self
            .prefetch_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = ph.join();
        }
        self.ram_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn enqueue_next_slab_prefetch(
        &self,
        rel_path: &str,
        next_chunk_idx: u64,
        file_size: u64,
        cur_gen: u64,
    ) {
        if next_chunk_idx.saturating_mul(RAM_CHUNK_SIZE) >= file_size {
            return;
        }
        if self
            .ram_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(rel_path, next_chunk_idx, cur_gen)
        {
            return;
        }
        let (plock, pcv) = &*self.prefetch_state;
        let mut pq = plock.lock().unwrap_or_else(|e| e.into_inner());
        if pq.shutting_down || pq.jobs.len() >= 16 {
            return;
        }
        let key = (rel_path.to_string(), next_chunk_idx);
        if pq.in_flight.insert(key) {
            pq.jobs
                .push_back((rel_path.to_string(), next_chunk_idx, file_size, cur_gen));
            pcv.notify_one();
        }
    }

    fn prefetch_loop(&self) {
        let (plock, pcv) = &*self.prefetch_state;
        let mut handle_cache: HashMap<String, (File, u64, Instant, u64)> = HashMap::new();
        let mut seen_gen = self.handle_gen.load(Ordering::Acquire);
        let mut seen_path_inv = self.path_inv_seq.load(Ordering::Acquire);

        loop {
            let cur_gen_check = self.handle_gen.load(Ordering::Acquire);
            let cur_pinv_check = self.path_inv_seq.load(Ordering::Acquire);
            if cur_gen_check != seen_gen || cur_pinv_check != seen_path_inv {
                let (slock, _) = &*self.state;
                let mut sguard = slock.lock().unwrap_or_else(|e| e.into_inner());
                self.sync_worker_handle_cache(
                    &mut handle_cache,
                    &mut seen_gen,
                    &mut seen_path_inv,
                    &mut sguard,
                );
            }
            let job = {
                let mut pq = plock.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if self.handle_gen.load(Ordering::Acquire) != seen_gen
                        || self.path_inv_seq.load(Ordering::Acquire) != seen_path_inv
                    {
                        break None;
                    }
                    if let Some(item) = pq.jobs.pop_front() {
                        pq.active_key = Some((item.0.clone(), item.1));
                        break Some(item);
                    }
                    if pq.shutting_down {
                        drop(pq);
                        self.track_handles_clear(&mut handle_cache);
                        return;
                    }
                    pq = pcv.wait(pq).unwrap_or_else(|e| e.into_inner());
                }
            };
            let Some((rel_path, chunk_idx, file_size, expected_gen)) = job else {
                continue;
            };
            let key = (rel_path.clone(), chunk_idx);

            let cur_gen = self.handle_gen.load(Ordering::Acquire);
            let cur_path_inv = self.path_inv_seq.load(Ordering::Acquire);
            if cur_gen == expected_gen
                && !self
                    .ram_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(&rel_path, chunk_idx, cur_gen)
            {
                let chunk_start = chunk_idx.saturating_mul(RAM_CHUNK_SIZE);
                if chunk_start < file_size {
                    let slab_target =
                        RAM_CHUNK_SIZE.min(file_size.saturating_sub(chunk_start)) as usize;
                    let now = Instant::now();
                    let needs_open = match handle_cache.get(&rel_path) {
                        Some((_, _, opened_at, cached_gen)) => {
                            *cached_gen != cur_gen
                                || now.duration_since(*opened_at) > Duration::from_secs(2)
                        }
                        None => true,
                    };
                    if needs_open {
                        if handle_cache.remove(&rel_path).is_some() {
                            self.track_handle_close(&rel_path);
                        }
                        if handle_cache.len() >= 8 {
                            if let Some(oldest_key) = handle_cache
                                .iter()
                                .min_by_key(|(_, (_, _, opened_at, _))| *opened_at)
                                .map(|(k, _)| k.clone())
                            {
                                if handle_cache.remove(&oldest_key).is_some() {
                                    self.track_handle_close(&oldest_key);
                                }
                            }
                        }
                        let source_path = self.cold_store.join(&rel_path);
                        if let Ok(f) = File::open(&source_path) {
                            let sz = f.metadata().map(|m| m.len()).unwrap_or(file_size);
                            handle_cache.insert(rel_path.clone(), (f, sz, now, cur_gen));
                            self.track_handle_open(&rel_path);
                        }
                    }
                    if let Some((file, _, _, _)) = handle_cache.get_mut(&rel_path) {
                        let t_hdd = Instant::now();
                        if file.seek(SeekFrom::Start(chunk_start)).is_ok() {
                            let mut slab = vec![0u8; slab_target];
                            let mut slab_filled = 0usize;
                            while slab_filled < slab_target {
                                match file.read(&mut slab[slab_filled..slab_target]) {
                                    Ok(0) => break,
                                    Ok(n) => slab_filled += n,
                                    Err(_) => {
                                        slab_filled = 0;
                                        break;
                                    }
                                }
                            }
                            if slab_filled > 0
                                && self.handle_gen.load(Ordering::Acquire) == cur_gen
                                && !self.was_path_invalidated_since(&rel_path, cur_path_inv)
                            {
                                self.stats
                                    .hdd_read_us
                                    .fetch_add(t_hdd.elapsed().as_micros() as u64, Ordering::Relaxed);
                                slab.truncate(slab_filled);
                                self.ram_cache
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .insert(rel_path, chunk_idx, Arc::new(slab), cur_gen);
                            }
                        }
                    }
                }
            }

            let mut pq = plock.lock().unwrap_or_else(|e| e.into_inner());
            pq.in_flight.remove(&key);
            if pq.active_key.as_ref() == Some(&key) {
                pq.active_key = None;
            }
            pcv.notify_all();
        }
    }

    fn worker_loop(&self) {
        let (lock, cv) = &*self.state;
        // Per-worker reusable 512 KiB transfer buffer & small read-only HDD handle cache
        // (eliminates per-request heap zeroing and CreateFileW/CloseHandle churn).
        let mut transfer_buf = vec![0u8; TRANSFER_CHUNK_SIZE];
        let mut handle_cache: HashMap<String, (File, u64, Instant, u64)> = HashMap::new();
        let mut seen_gen = self.handle_gen.load(Ordering::Acquire);
        let mut seen_path_inv = self.path_inv_seq.load(Ordering::Acquire);

        loop {
            let (job, merged_count) = {
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    self.sync_worker_handle_cache(
                        &mut handle_cache,
                        &mut seen_gen,
                        &mut seen_path_inv,
                        &mut guard,
                    );
                    if let Some(pair) = Self::pop_next_job(&mut guard) {
                        break pair;
                    }
                    if guard.shutting_down {
                        drop(guard);
                        self.track_handles_clear(&mut handle_cache);
                        return;
                    }
                    guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
            };
            if merged_count > 0 {
                self.stats
                    .queue_coalesced
                    .fetch_add(merged_count as u64, Ordering::Relaxed);
            }
            if let Some(enq) = job.enqueued_at {
                self.stats
                    .queue_wait_us
                    .fetch_add(enq.elapsed().as_micros() as u64, Ordering::Relaxed);
            }

            self.stats.total_requests.fetch_add(1, Ordering::Relaxed);
            self.stats
                .requested_bytes
                .fetch_add(job.required_len, Ordering::Relaxed);
            match self.execute_fetch(&job, &mut transfer_buf, &mut handle_cache) {
                Ok(()) => {
                    if let Some(cb) = self.cold_health_cb.get() {
                        cb(None);
                    }
                }
                Err(err) => {
                    // 0x8007018E = HRESULT_FROM_WIN32(ERROR_CLOUD_FILE_REQUEST_CANCELED):
                    // Normal kernel cancellation during concurrent/overlapping read-ahead.
                    let is_canceled = err
                        .downcast_ref::<windows::core::Error>()
                        .map(|e| (e.code().0 as u32) == 0x8007_018E)
                        .unwrap_or(false);
                    if is_canceled {
                        self.stats.cancellations.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    let os_code = err
                        .downcast_ref::<std::io::Error>()
                        .and_then(|ioe| ioe.raw_os_error());
                    if let Some(cb) = self.cold_health_cb.get() {
                        cb(Some((os_code, format!("{:#}", err))));
                    }
                    let dedup_key = format!("fetch_err:{}", job.rel_path);
                    crate::tc_log_dedup!(
                        crate::logging::LogLevel::Error,
                        "FETCH",
                        &dedup_key,
                        "{} offset={} len={}: {err:#}",
                        job.rel_path,
                        job.required_offset,
                        job.required_len
                    );
                    let cf_lock = self.cf_exec_lock_for(&job.rel_path);
                    let _cf_guard = cf_lock.lock().unwrap_or_else(|e| e.into_inner());
                    unsafe {
                        let _ = send_transfer_error_raw(
                            job.connection_key,
                            job.transfer_key,
                            job.request_key,
                            job.required_offset as i64,
                            job.required_len as i64,
                        );
                    }
                }
            }
        }
    }

    /// Plan pure 1.0x on-demand 4 KiB-aligned hydration range (ADR-0001).
    /// Zero SSD speculative read-ahead; tracks 4-slot exact-contiguity `streak` solely
    /// to trigger 512 KiB HDD-to-RAM prefetching in `RamReadCache`.
    /// Returns `(flight_id, aligned_start, final_len, streak)`.
    fn plan_and_register_flight(
        &self,
        rel_path: &str,
        req_offset: u64,
        req_len: u64,
        file_size: u64,
    ) -> (u64, u64, u64, u32) {
        if file_size == 0 || req_offset >= file_size {
            let (lock, _) = &*self.state;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let id = guard.next_flight_id;
            guard.next_flight_id += 1;
            return (id, req_offset, req_len, 0);
        }

        let req_end = req_offset.saturating_add(req_len).min(file_size);
        let aligned_start = (req_offset / CLUSTER_ALIGN_SIZE) * CLUSTER_ALIGN_SIZE;
        let aligned_end = req_end
            .div_ceil(CLUSTER_ALIGN_SIZE)
            .saturating_mul(CLUSTER_ALIGN_SIZE)
            .min(file_size);

        let (lock, _) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());

        if guard.seq_map.len() >= MAX_SEQ_ENTRIES && !guard.seq_map.contains_key(rel_path) {
            let mut entries: Vec<(String, SeqTracker)> = guard.seq_map.drain().collect();
            entries.sort_by_key(|(_, st)| {
                std::cmp::Reverse(st.slots.iter().map(|s| s.last_tick).max().unwrap_or(0))
            });
            entries.truncate(MAX_SEQ_ENTRIES / 2);
            guard.seq_map = entries.into_iter().collect();
        }

        let streak = {
            let entry = guard.seq_map.entry(rel_path.to_string()).or_default();
            entry.tick = entry.tick.saturating_add(1);
            let tick = entry.tick;

            let exact_hit = entry
                .slots
                .iter()
                .position(|s| s.last_xfer_end > 0 && aligned_start == s.last_xfer_end);

            let (slot_idx, next_streak) = if let Some(idx) = exact_hit {
                (idx, entry.slots[idx].streak.saturating_add(1))
            } else {
                let lru_idx = entry
                    .slots
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, s)| if s.last_xfer_end == 0 { 0 } else { s.last_tick })
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                (lru_idx, 0)
            };

            entry.slots[slot_idx] = StreamSlot {
                last_xfer_end: aligned_end,
                streak: next_streak,
                last_tick: tick,
            };
            next_streak
        };

        let flight_id = guard.next_flight_id;
        guard.next_flight_id += 1;
        guard
            .in_flight
            .push((flight_id, rel_path.to_string(), aligned_start, aligned_end));

        let final_len = aligned_end.saturating_sub(aligned_start);
        if final_len >= req_len && (aligned_start % CLUSTER_ALIGN_SIZE == 0) {
            self.stats.aligned_requests.fetch_add(1, Ordering::Relaxed);
        }
        (flight_id, aligned_start, final_len, streak)
    }
    fn wait_for_active_prefetch(&self, rel_path: &str, chunk_idx: u64, cur_gen: u64) -> Option<Arc<Vec<u8>>> {
        let (plock, pcv) = &*self.prefetch_state;
        let target = (rel_path.to_string(), chunk_idx);
        let mut pq = plock.lock().unwrap_or_else(|e| e.into_inner());
        if pq.active_key.as_ref() != Some(&target) || pq.shutting_down {
            return None;
        }
        let deadline = Instant::now() + Duration::from_millis(25);
        while pq.active_key.as_ref() == Some(&target) && !pq.shutting_down {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (guard, _) = pcv
                .wait_timeout(pq, deadline.duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            pq = guard;
        }
        drop(pq);
        self.ram_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(rel_path, chunk_idx, cur_gen)
    }

    fn execute_fetch(
        &self,
        job: &FetchJob,
        transfer_buf: &mut [u8],
        handle_cache: &mut HashMap<String, (File, u64, Instant, u64)>,
    ) -> Result<()> {
        let source_path = self.cold_store.join(&job.rel_path);
        let now = Instant::now();
        let req_end = job.required_offset.saturating_add(job.required_len);
        let cur_gen = self.handle_gen.load(Ordering::Acquire);
        let cur_path_inv = self.path_inv_seq.load(Ordering::Acquire);

        let needs_open = match handle_cache.get(&job.rel_path) {
            Some((_, sz, opened_at, cached_gen)) => {
                *cached_gen != cur_gen
                    || now.duration_since(*opened_at) > Duration::from_secs(2)
                    || req_end > *sz
            }
            None => true,
        };
        if needs_open {
            if handle_cache.remove(&job.rel_path).is_some() {
                self.track_handle_close(&job.rel_path);
            }
            if handle_cache.len() >= 16 {
                // Evict only the single oldest cached handle instead of clearing all hot handles.
                if let Some(oldest_key) = handle_cache
                    .iter()
                    .min_by_key(|(_, (_, _, opened_at, _))| *opened_at)
                    .map(|(k, _)| k.clone())
                {
                    if handle_cache.remove(&oldest_key).is_some() {
                        self.track_handle_close(&oldest_key);
                    }
                }
            }
            let f = File::open(&source_path)
                .with_context(|| format!("failed to open cold source {}", source_path.display()))?;
            let sz = f.metadata()?.len();
            handle_cache.insert(job.rel_path.clone(), (f, sz, now, cur_gen));
            self.track_handle_open(&job.rel_path);
        }
        let (file, file_size, _, _) = handle_cache.get_mut(&job.rel_path).unwrap();
        let file_size = *file_size;

        // Guard against externally truncated cold file: transferring fewer bytes than
        // required_len would leave cldflt.sys waiting indefinitely for the remainder.
        if job.required_len > 0 && req_end > file_size {
            if handle_cache.remove(&job.rel_path).is_some() {
                self.track_handle_close(&job.rel_path);
            }
            bail!(
                "cold source {} truncated (file_size={} < required_end={})",
                source_path.display(),
                file_size,
                req_end
            );
        }

        // WholeOnly dual-state hydration path (0% -> 100% atomic transition on PARTIAL sync root):
        // Validated prefix [0, req_start) -> tail [req_end, file_size) -> required [req_start, req_end) LAST,
        // bypassing RamReadCache, with concurrent TransferKey dedup guard.
        let is_whole_only = self
            .fault_healing
            .get()
            .map(|fh| fh.is_whole_only(&job.rel_path))
            .unwrap_or(false);
        if is_whole_only && file_size > 0 {
            return self.execute_whole_only_fetch(job, file, file_size, &source_path, transfer_buf);
        }

        // Record recent PARTIAL hydration in the hot-path ring buffer for crash attribution.
        if let Some(fh) = self.fault_healing.get() {
            fh.record_partial_fetch(job.caller_pid.unwrap_or(0), &job.rel_path, file_size);
        }

        let (flight_id, start, total_len, streak) = self.plan_and_register_flight(
            &job.rel_path,
            job.required_offset,
            job.required_len,
            file_size,
        );

        // Record both file-level and 16 MiB region-level heat for S3-FIFO / partial dehydration
        self.access_tracker
            .record_fetch_range(&job.rel_path, start, total_len, file_size);

        let use_ram_prefetch = streak >= 1 || total_len >= 256 * 1024;
        let cf_file_lock = self.cf_exec_lock_for(&job.rel_path);
        let mut job_transferred = 0u64;
        let res = (|| -> Result<()> {
            crate::tc_debug!(
                "FETCH",
                "file={} proc={:?} pid={:?} prio={} req=({},{}) aligned=({},{}) streak={}",
                job.rel_path,
                job.caller_process,
                job.caller_pid,
                job.priority_hint,
                job.required_offset,
                job.required_len,
                start,
                total_len,
                streak
            );

            let mut remaining = total_len;
            let mut current_offset = start;

            while remaining > 0 {
                let chunk_idx = current_offset / RAM_CHUNK_SIZE;
                let chunk_start = chunk_idx.saturating_mul(RAM_CHUNK_SIZE);
                let in_chunk_off = (current_offset - chunk_start) as usize;
                let avail_in_chunk = RAM_CHUNK_SIZE - (current_offset - chunk_start);
                let to_read = (remaining.min(avail_in_chunk) as usize).min(transfer_buf.len());
                let chunk_end = current_offset.saturating_add(to_read as u64);

                // Mid-transfer cancellation check (only for speculative tail chunks beyond
                // required_end, and only from a CANCEL_FETCH_DATA newer than submit_seq).
                if current_offset >= req_end
                    && self.is_chunk_canceled(
                        job.transfer_key,
                        job.submit_seq,
                        current_offset,
                        chunk_end,
                    )
                {
                    self.stats
                        .in_flight_canceled_bytes
                        .fetch_add(remaining, Ordering::Relaxed);
                    self.stats.cancellations.fetch_add(1, Ordering::Relaxed);
                    break;
                }

                static TRACE_TIMING: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                let trace_timing = *TRACE_TIMING
                    .get_or_init(|| std::env::var_os("TIDECACHE_TRACE_TIMING").is_some());
                let t_src_start = Instant::now();
                let src_kind: &'static str;

                // Fast path: check shared RAM read-ahead cache (zero HDD seek, zero copy).
                // If miss and `tidecache-prefetch` is actively reading this exact slab right now,
                // wait briefly to coalesce instead of issuing a competing HDD seek.
                let mut cached_slab = self
                    .ram_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&job.rel_path, chunk_idx, cur_gen);
                if cached_slab.is_none() && use_ram_prefetch {
                    cached_slab = self.wait_for_active_prefetch(&job.rel_path, chunk_idx, cur_gen);
                }

                let (slab_hold, data_ptr, filled): (Option<Arc<Vec<u8>>>, *const u8, usize) =
                    if let Some(arc_slab) = cached_slab.filter(|s| in_chunk_off < s.len()) {
                        let n = to_read.min(arc_slab.len() - in_chunk_off);
                        let ptr = unsafe { arc_slab.as_ptr().add(in_chunk_off) };
                        self.stats.ram_cache_hits.fetch_add(1, Ordering::Relaxed);
                        self.stats
                            .ram_cache_hit_bytes
                            .fetch_add(n as u64, Ordering::Relaxed);
                        src_kind = "ram";
                        (Some(arc_slab), ptr, n)
                    } else if use_ram_prefetch {
                        src_kind = "hdd_slab";
                        // Sequential / large cold read: fetch one 512 KiB HDD-optimal slab into RAM,
                        // then commit only the requested SSD slice via CfExecute.
                        let slab_target =
                            RAM_CHUNK_SIZE.min(file_size.saturating_sub(chunk_start)) as usize;
                        file.seek(SeekFrom::Start(chunk_start))?;
                        let mut slab = vec![0u8; slab_target];
                        let mut slab_filled = 0usize;
                        while slab_filled < slab_target {
                            let n = file.read(&mut slab[slab_filled..slab_target])?;
                            if n == 0 {
                                break;
                            }
                            slab_filled += n;
                        }
                        if slab_filled <= in_chunk_off {
                            bail!(
                                "unexpected EOF reading {} at offset {}",
                                source_path.display(),
                                current_offset
                            );
                        }
                        slab.truncate(slab_filled);
                        let arc_slab = Arc::new(slab);
                        // Only populate RAM cache if no invalidation occurred during the HDD read
                        if self.handle_gen.load(Ordering::Acquire) == cur_gen
                            && !self.was_path_invalidated_since(&job.rel_path, cur_path_inv)
                        {
                            self.ram_cache
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(
                                    job.rel_path.clone(),
                                    chunk_idx,
                                    Arc::clone(&arc_slab),
                                    cur_gen,
                                );
                        }
                        let n = to_read.min(arc_slab.len() - in_chunk_off);
                        let ptr = unsafe { arc_slab.as_ptr().add(in_chunk_off) };
                        (Some(arc_slab), ptr, n)
                    } else {
                        src_kind = "hdd_raw";
                        // Pure random small read (streak == 0, < 64 KiB): read exact range directly
                        // into per-worker transfer_buf without polluting the RAM cache.
                        file.seek(SeekFrom::Start(current_offset))?;
                        let mut filled = 0usize;
                        while filled < to_read {
                            let n = file.read(&mut transfer_buf[filled..to_read])?;
                            if n == 0 {
                                break;
                            }
                            filled += n;
                        }
                        if filled == 0 {
                            bail!(
                                "unexpected EOF reading {} at offset {}",
                                source_path.display(),
                                current_offset
                            );
                        }
                        (None, transfer_buf.as_ptr(), filled)
                    };
                let src_us = t_src_start.elapsed().as_micros();
                if src_kind != "ram" {
                    self.stats
                        .hdd_read_us
                        .fetch_add(src_us as u64, Ordering::Relaxed);
                }

                // Pipeline sequential cold streams: prefetch next 512 KiB slab(s) from HDD into RAM
                // asynchronously *before* CfExecute blocks on the SSD write.
                // Once streak >= 2 (confirmed sequential stream), keep 2 slabs (1 MiB) ahead so
                // multi-slab 1 MiB reads overlap HDD I/O with CfExecute without stalling.
                if use_ram_prefetch {
                    let depth: u64 = if streak >= 2 { 2 } else { 1 };
                    for ahead in 1..=depth {
                        self.enqueue_next_slab_prefetch(
                            &job.rel_path,
                            chunk_idx.saturating_add(ahead),
                            file_size,
                            cur_gen,
                        );
                    }
                }

                let cf_us = {
                    let _cf_guard = cf_file_lock.lock().unwrap_or_else(|e| e.into_inner());
                    let t_cf_start = Instant::now();
                    unsafe {
                        let op_info = CF_OPERATION_INFO {
                            StructSize: size_of::<CF_OPERATION_INFO>() as u32,
                            Type: CF_OPERATION_TYPE_TRANSFER_DATA,
                            ConnectionKey: job.connection_key,
                            TransferKey: job.transfer_key,
                            CorrelationVector: std::ptr::null(),
                            SyncStatus: std::ptr::null(),
                            RequestKey: job.request_key,
                        };

                        let mut op_params = CF_OPERATION_PARAMETERS {
                            ParamSize: TRANSFER_DATA_PARAM_SIZE,
                            Anonymous: CF_OPERATION_PARAMETERS_0 {
                                TransferData: CF_OPERATION_PARAMETERS_0_6 {
                                    Flags: CF_OPERATION_TRANSFER_DATA_FLAG_NONE,
                                    CompletionStatus: NTSTATUS(STATUS_SUCCESS),
                                    Buffer: data_ptr as *const _,
                                    Offset: current_offset as i64,
                                    Length: filled as i64,
                                },
                            },
                        };

                        CfExecute(&op_info, &mut op_params)?;
                    }
                    t_cf_start.elapsed().as_micros()
                };
                self.stats
                    .cf_execute_us
                    .fetch_add(cf_us as u64, Ordering::Relaxed);
                if trace_timing {
                    eprintln!(
                        "[TRACE_TIME] off={} len={} src={} src_us={} cf_us={}",
                        current_offset, filled, src_kind, src_us, cf_us
                    );
                }
                drop(slab_hold);

                self.stats
                    .bytes_transferred
                    .fetch_add(filled as u64, Ordering::Relaxed);
                self.tbw.record_ssd_write(filled as u64);
                job_transferred += filled as u64;
                current_offset += filled as u64;
                remaining -= filled as u64;
            }
            Ok(())
        })();
        {
            let (lock, _) = &*self.state;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.in_flight.retain(|(id, _, _, _)| *id != flight_id);
        }

        if job_transferred > 0 && self.is_cold_mode() {
            self.record_cold_penetration(
                job.caller_process.as_deref(),
                job.caller_pid,
                job_transferred,
            );
        }
        if let Some(cb) = self.read_hit_cb.get() {
            cb(&job.rel_path, job_transferred);
        }

        res
    }

    /// Acquire leader status for whole-file hydration of `rel_path`.
    /// Returns `true` if this callback should perform the full `[0, req_start) -> [req_end, EOF) -> [req_start, req_end)`
    /// transfer; returns `false` if another concurrent `TransferKey` is already hydrating or just completed
    /// this file after this job was submitted (so this callback only transfers its own required range).
    fn try_claim_whole_leader(&self, rel_path: &str, submit_seq: u64) -> bool {
        let key = norm_rel_key(rel_path);
        let mut map = self
            .whole_inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if map.len() > 256 {
            map.retain(|_, (active, _)| *active);
        }
        let prev_done = if let Some(&(active, done_seq)) = map.get(&key) {
            if active || submit_seq <= done_seq {
                return false;
            }
            done_seq
        } else {
            0
        };
        map.insert(key, (true, prev_done));
        true
    }

    fn release_whole_leader(&self, rel_path: &str, succeeded: bool) {
        let key = norm_rel_key(rel_path);
        let cur_seq = if succeeded {
            let (lock, _) = &*self.state;
            lock.lock().unwrap_or_else(|e| e.into_inner()).event_seq
        } else {
            0
        };
        let mut map = self
            .whole_inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if succeeded {
            map.insert(key, (false, cur_seq));
        } else {
            map.remove(&key);
        }
    }

    fn transfer_direct_range(
        &self,
        job: &FetchJob,
        file: &mut File,
        source_path: &std::path::Path,
        cf_file_lock: &Arc<Mutex<()>>,
        transfer_buf: &mut [u8],
        range_start: u64,
        range_end: u64,
        ignore_cancel_code: bool,
    ) -> Result<u64> {
        if range_end <= range_start {
            return Ok(0);
        }
        let mut cur = range_start;
        let mut transferred = 0u64;
        while cur < range_end {
            let to_read = ((range_end - cur) as usize).min(transfer_buf.len());
            let t_hdd = Instant::now();
            file.seek(SeekFrom::Start(cur))?;
            let mut filled = 0usize;
            while filled < to_read {
                let n = file.read(&mut transfer_buf[filled..to_read])?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            self.stats
                .hdd_read_us
                .fetch_add(t_hdd.elapsed().as_micros() as u64, Ordering::Relaxed);
            if filled == 0 {
                bail!(
                    "unexpected EOF reading {} at offset {}",
                    source_path.display(),
                    cur
                );
            }

            let cf_res = {
                let _cf_guard = cf_file_lock.lock().unwrap_or_else(|e| e.into_inner());
                let t_cf = Instant::now();
                let r = unsafe {
                    let op_info = CF_OPERATION_INFO {
                        StructSize: size_of::<CF_OPERATION_INFO>() as u32,
                        Type: CF_OPERATION_TYPE_TRANSFER_DATA,
                        ConnectionKey: job.connection_key,
                        TransferKey: job.transfer_key,
                        CorrelationVector: std::ptr::null(),
                        SyncStatus: std::ptr::null(),
                        RequestKey: job.request_key,
                    };
                    let mut op_params = CF_OPERATION_PARAMETERS {
                        ParamSize: TRANSFER_DATA_PARAM_SIZE,
                        Anonymous: CF_OPERATION_PARAMETERS_0 {
                            TransferData: CF_OPERATION_PARAMETERS_0_6 {
                                Flags: CF_OPERATION_TRANSFER_DATA_FLAG_NONE,
                                CompletionStatus: NTSTATUS(STATUS_SUCCESS),
                                Buffer: transfer_buf.as_ptr() as *const _,
                                Offset: cur as i64,
                                Length: filled as i64,
                            },
                        },
                    };
                    CfExecute(&op_info, &mut op_params)
                };
                self.stats
                    .cf_execute_us
                    .fetch_add(t_cf.elapsed().as_micros() as u64, Ordering::Relaxed);
                r
            };

            match cf_res {
                Ok(()) => {
                    self.stats
                        .bytes_transferred
                        .fetch_add(filled as u64, Ordering::Relaxed);
                    self.tbw.record_ssd_write(filled as u64);
                    transferred += filled as u64;
                }
                Err(e) if ignore_cancel_code && (e.code().0 as u32) == 0x8007_018E => {
                    self.stats.cancellations.fetch_add(1, Ordering::Relaxed);
                    break;
                }
                Err(e) => return Err(e.into()),
            }
            cur += filled as u64;
        }
        Ok(transferred)
    }

    fn execute_whole_only_fetch(
        &self,
        job: &FetchJob,
        file: &mut File,
        file_size: u64,
        source_path: &std::path::Path,
        transfer_buf: &mut [u8],
    ) -> Result<()> {
        let req_start = (job.required_offset / CLUSTER_ALIGN_SIZE) * CLUSTER_ALIGN_SIZE;
        let req_end = job
            .required_offset
            .saturating_add(job.required_len)
            .min(file_size)
            .div_ceil(CLUSTER_ALIGN_SIZE)
            .saturating_mul(CLUSTER_ALIGN_SIZE)
            .min(file_size);
        let cf_file_lock = self.cf_exec_lock_for(&job.rel_path);
        let is_leader = self.try_claim_whole_leader(&job.rel_path, job.submit_seq);

        self.access_tracker
            .record_fetch_range(&job.rel_path, 0, file_size, file_size);

        let mut total_xfer = 0u64;
        let res = (|| -> Result<()> {
            if is_leader {
                crate::tc_debug!(
                    "HEAL",
                    "WholeOnly sync hydrate {} size={} req=({},{})",
                    job.rel_path,
                    file_size,
                    req_start,
                    req_end.saturating_sub(req_start)
                );
                // 1. Prefix [0, req_start)
                if req_start > 0 {
                    total_xfer += self.transfer_direct_range(
                        job,
                        file,
                        source_path,
                        &cf_file_lock,
                        transfer_buf,
                        0,
                        req_start,
                        true,
                    )?;
                }
                // 2. Tail [req_end, file_size)
                if req_end < file_size {
                    total_xfer += self.transfer_direct_range(
                        job,
                        file,
                        source_path,
                        &cf_file_lock,
                        transfer_buf,
                        req_end,
                        file_size,
                        true,
                    )?;
                }
                // 3. Required [req_start, req_end) LAST — unblocks caller only after 100% resident!
                total_xfer += self.transfer_direct_range(
                    job,
                    file,
                    source_path,
                    &cf_file_lock,
                    transfer_buf,
                    req_start,
                    req_end,
                    false,
                )?;
                self.stats
                    .whole_hydrated_files
                    .fetch_add(1, Ordering::Relaxed);
                self.stats
                    .whole_hydrated_bytes
                    .fetch_add(total_xfer, Ordering::Relaxed);
            } else {
                // Concurrent follower callback: transfer only own required range; ignore benign 0x8007018E
                total_xfer += self.transfer_direct_range(
                    job,
                    file,
                    source_path,
                    &cf_file_lock,
                    transfer_buf,
                    req_start,
                    req_end,
                    true,
                )?;
            }
            Ok(())
        })();

        if is_leader {
            self.release_whole_leader(&job.rel_path, res.is_ok());
        }
        if total_xfer > 0 && self.is_cold_mode() {
            self.record_cold_penetration(
                job.caller_process.as_deref(),
                job.caller_pid,
                total_xfer,
            );
        }
        if let Some(cb) = self.read_hit_cb.get() {
            cb(&job.rel_path, total_xfer);
        }
        res
    }
}

pub unsafe fn send_transfer_error_raw(
    connection_key: CF_CONNECTION_KEY,
    transfer_key: i64,
    request_key: i64,
    offset: i64,
    length: i64,
) -> windows::core::Result<()> {
    let op_info = CF_OPERATION_INFO {
        StructSize: size_of::<CF_OPERATION_INFO>() as u32,
        Type: CF_OPERATION_TYPE_TRANSFER_DATA,
        ConnectionKey: connection_key,
        TransferKey: transfer_key,
        CorrelationVector: std::ptr::null(),
        SyncStatus: std::ptr::null(),
        RequestKey: request_key,
    };

    let mut op_params = CF_OPERATION_PARAMETERS {
        ParamSize: TRANSFER_DATA_PARAM_SIZE,
        Anonymous: CF_OPERATION_PARAMETERS_0 {
            TransferData: CF_OPERATION_PARAMETERS_0_6 {
                Flags: CF_OPERATION_TRANSFER_DATA_FLAG_NONE,
                CompletionStatus: NTSTATUS(STATUS_UNSUCCESSFUL),
                Buffer: std::ptr::null(),
                Offset: offset,
                Length: length,
            },
        },
    };

    CfExecute(&op_info, &mut op_params)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_engine() -> Arc<FetchEngine> {
        let tracker = Arc::new(AccessTracker::new(1000));
        let tbw = Arc::new(TbwCounter::new(None));
        let eng = FetchEngine::new(
            PathBuf::from(r"E:\TideCache\.nonexistent_unit_test"),
            1,
            64,
            tracker,
            tbw,
            false,
        );
        // Stop worker immediately so unit tests only exercise pure scheduling state (0 disk I/O)
        eng.shutdown();
        eng
    }

    fn release_flight(eng: &FetchEngine, fid: u64) {
        let (lock, _) = &*eng.state;
        lock.lock().unwrap().in_flight.retain(|(id, _, _, _)| *id != fid);
    }

    #[test]
    fn test_ordered_cancel_and_reused_transfer_key() {
        let eng = make_test_engine();
        eng.cancel_range(42, 0, 1024 * 1024);
        assert!(eng.is_chunk_canceled(42, 1, 65536, 131072));
        assert!(!eng.is_chunk_canceled(42, 99, 65536, 131072));
    }

    #[test]
    fn test_pure_demand_4k_alignment_and_seq_map_bounded() {
        let eng = make_test_engine();
        let file_sz = 10 * 1024 * 1024;

        // Random 4K read -> exact 4 KiB (zero backward pad, zero SSD read-ahead)
        let (f1, s, len, streak) = eng.plan_and_register_flight("movie.mkv", 4096, 4096, file_sz);
        assert_eq!((s, len, streak), (4096, 4096, 0));
        release_flight(&eng, f1);

        // Unaligned read rounds strictly to 4 KiB cluster boundaries
        let (f2, s2, len2, _) = eng.plan_and_register_flight("data.pak", 5000, 1000, file_sz);
        assert_eq!((s2, len2), (4096, 4096));
        release_flight(&eng, f2);

        // Contiguous 64 KiB reads stay strictly 1.0x on SSD while streak climbs for RAM prefetch
        let mut off = 0u64;
        for step in 0..5u32 {
            eng.stats.requested_bytes.fetch_add(64 * 1024, Ordering::Relaxed);
            let (fid, start, xfer, st) =
                eng.plan_and_register_flight("Ahri.wad.client", off, 64 * 1024, file_sz);
            assert_eq!((start, xfer, st), (off, 64 * 1024, step));
            eng.stats.bytes_transferred.fetch_add(xfer, Ordering::Relaxed);
            release_flight(&eng, fid);
            off += xfer;
        }
        assert_eq!(eng.stats.requested_bytes.load(Ordering::Relaxed), 5 * 64 * 1024);
        assert_eq!(eng.stats.bytes_transferred.load(Ordering::Relaxed), 5 * 64 * 1024);
        assert_eq!(eng.stats.whole_hydrated_files.load(Ordering::Relaxed), 0);
        assert_eq!(eng.stats.whole_hydrated_bytes.load(Ordering::Relaxed), 0);

        // Stress seq_map beyond MAX_SEQ_ENTRIES -> must stay bounded
        for i in 0..(MAX_SEQ_ENTRIES + 500) {
            let name = format!("f_{}.bin", i);
            let (fid, _, _, _) = eng.plan_and_register_flight(&name, 0, 4096, 65536);
            release_flight(&eng, fid);
        }
        let (lock, _) = &*eng.state;
        assert!(lock.lock().unwrap().seq_map.len() <= MAX_SEQ_ENTRIES);
    }

    #[test]
    fn test_four_slot_concurrent_interleaved_streams_keep_ram_prefetch_streak() {
        let eng = make_test_engine();
        let file_sz = 64 * 1024 * 1024;
        let mut off_a = 0u64;
        let mut off_b = 16 * 1024 * 1024;

        for step in 0..4u32 {
            let (fa, sa, la, sta) =
                eng.plan_and_register_flight("multi.wad", off_a, 32 * 1024, file_sz);
            assert_eq!((sa, la, sta), (off_a, 32 * 1024, step));
            release_flight(&eng, fa);
            off_a += la;

            let (fb, sb, lb, stb) =
                eng.plan_and_register_flight("multi.wad", off_b, 32 * 1024, file_sz);
            assert_eq!((sb, lb, stb), (off_b, 32 * 1024, step));
            release_flight(&eng, fb);
            off_b += lb;
        }
    }

    #[test]
    fn test_concurrent_plan_and_cancel_fuzz_zero_disk() {
        let eng = make_test_engine();
        let mut handles = Vec::new();
        for t in 0..4u64 {
            let e = Arc::clone(&eng);
            handles.push(thread::spawn(move || {
                for i in 0..2500u64 {
                    let off = ((i.wrapping_mul(131) + t * 17) % 1000) * 4096;
                    let (fid, start, len, _) =
                        e.plan_and_register_flight("shared.pak", off, 4096, 64 * 1024 * 1024);
                    assert!(start <= off);
                    assert!(start + len >= off + 4096);
                    if i % 10 == 0 {
                        e.cancel_range((t + 1) as i64, off, 65536);
                    }
                    let (lock, _) = &*e.state;
                    let mut g = lock.lock().unwrap();
                    g.in_flight.retain(|(id, _, _, _)| *id != fid);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let (lock, _) = &*eng.state;
        assert!(lock.lock().unwrap().in_flight.is_empty());
    }

    #[test]
    fn test_cold_mode_penetration_attribution_and_process_label() {
        assert_eq!(
            normalize_process_label(
                r"\Device\HarddiskVolume3\Games\League of Legends\Game\League of Legends.exe",
                None
            ),
            "league of legends.exe"
        );
        assert_eq!(
            normalize_process_label(
                r"\Device\HarddiskVolume3\Windows\System32\svchost.exe",
                Some(r"C:\Windows\System32\svchost.exe -k netsvcs -p -s Schedule")
            ),
            "svchost.exe (-k netsvcs -p -s Schedule)"
        );

        let eng = make_test_engine();
        let cold_flag = Arc::new(AtomicBool::new(false));
        eng.set_cold_mode_flag(Arc::clone(&cold_flag));

        // Hot mode: no cold penetration recorded
        eng.record_cold_penetration(Some("game.exe"), Some(1234), 65536);
        assert!(!eng.cold_penetration_snapshot().active);
        assert_eq!(eng.cold_penetration_snapshot().bytes, 0);

        // Cold mode: records offending process, PID, and bytes
        cold_flag.store(true, Ordering::Release);
        eng.record_cold_penetration(Some("scanner.exe"), Some(4321), 8192);
        let snap = eng.cold_penetration_snapshot();
        assert!(snap.active);
        assert_eq!(snap.bytes, 8192);
        assert_eq!(snap.requests, 1);
        assert_eq!(snap.process.as_deref(), Some("scanner.exe"));
        assert_eq!(snap.pid, Some(4321));
    }

    #[test]
    fn test_queue_level_coalescing_merges_adjacent_same_file_jobs() {
        let mk = |rel: &str, tk: i64, off: u64, len: u64, prio: u8| FetchJob {
            rel_path: rel.to_string(),
            connection_key: CF_CONNECTION_KEY(1),
            transfer_key: tk,
            request_key: 0,
            required_offset: off,
            required_len: len,
            submit_seq: off / 4096 + 1,
            caller_process: None,
            caller_pid: None,
            priority_hint: prio,
            enqueued_at: None,
        };

        let mut q = VecDeque::new();
        q.push_back(mk("a.pak", 10, 4096, 4096, 1));
        q.push_back(mk("other.pak", 20, 8192, 4096, 1));
        q.push_back(mk("a.pak", 10, 8192, 4096, 1));
        q.push_back(mk("a.pak", 10, 12288, 4096, 1));
        q.push_back(mk("a.pak", 10, 16384, 4096, 1));
        q.push_back(mk("a.pak", 10, 64 * 1024, 4096, 1));

        let mut head = q.pop_front().unwrap();
        let merged = FetchEngine::coalesce_queued_jobs(&mut head, &mut q);
        assert_eq!(merged, 3);
        assert_eq!(head.required_offset, 4096);
        assert_eq!(head.required_len, 16384);
        assert_eq!(q.len(), 2);
        assert_eq!(q[0].rel_path, "other.pak");
        assert_eq!(q[1].required_offset, 64 * 1024);
    }

    #[test]
    fn test_ram_read_cache_lru_and_gen_invalidation() {
        let mut cache = RamReadCache::new(2 * RAM_CHUNK_SIZE);
        let c0 = Arc::new(vec![0xAAu8; RAM_CHUNK_SIZE as usize]);
        let c1 = Arc::new(vec![0xBBu8; RAM_CHUNK_SIZE as usize]);
        let c2 = Arc::new(vec![0xCCu8; RAM_CHUNK_SIZE as usize]);

        cache.insert("a.pak".into(), 0, Arc::clone(&c0), 1);
        cache.insert("a.pak".into(), 1, Arc::clone(&c1), 1);
        assert_eq!(cache.total_bytes, 2 * RAM_CHUNK_SIZE);

        assert_eq!(cache.get("a.pak", 0, 1).unwrap()[0], 0xAA);

        cache.insert("a.pak".into(), 2, Arc::clone(&c2), 1);
        assert_eq!(cache.total_bytes, 2 * RAM_CHUNK_SIZE);
        assert!(cache.get("a.pak", 1, 1).is_none());
        assert_eq!(cache.get("a.pak", 0, 1).unwrap()[0], 0xAA);
        assert_eq!(cache.get("a.pak", 2, 1).unwrap()[0], 0xCC);

        assert!(cache.get("a.pak", 0, 2).is_none());
        assert_eq!(cache.total_bytes, RAM_CHUNK_SIZE);

        cache.clear();
        assert_eq!(cache.total_bytes, 0);
    }

    #[test]
    fn test_priority_queue_and_anti_starvation() {
        let mk = |rel: &str, prio: u8| FetchJob {
            rel_path: rel.to_string(),
            connection_key: CF_CONNECTION_KEY(1),
            transfer_key: 1,
            request_key: 0,
            required_offset: 0,
            required_len: 4096,
            submit_seq: 1,
            caller_process: None,
            caller_pid: None,
            priority_hint: prio,
            enqueued_at: None,
        };
        let mut st = SharedState {
            high_queue: VecDeque::new(),
            low_queue: VecDeque::new(),
            high_streak: 0,
            shutting_down: false,
            seq_map: HashMap::new(),
            path_invalidations: VecDeque::new(),
            open_handles: HashMap::new(),
            in_flight: Vec::new(),
            next_flight_id: 1,
            event_seq: 1,
            canceled_ranges: Vec::new(),
        };
        for i in 0..6 {
            st.high_queue.push_back(mk(&format!("hi_{}.pak", i), 5));
        }
        st.low_queue.push_back(mk("lo_0.pak", 0));
        st.low_queue.push_back(mk("lo_1.pak", 0));

        let mut order = Vec::new();
        while let Some((j, _)) = FetchEngine::pop_next_job(&mut st) {
            order.push(j.rel_path);
        }
        assert_eq!(
            order,
            vec![
                "hi_0.pak", "hi_1.pak", "hi_2.pak", "hi_3.pak", "lo_0.pak", "hi_4.pak", "hi_5.pak",
                "lo_1.pak",
            ]
        );
    }

    #[test]
    fn test_same_file_jobs_pop_concurrently_and_per_path_invalidation_preserves_hot_ram() {
        let eng = make_test_engine();
        let cur_gen = eng.handle_gen.load(Ordering::Acquire);
        {
            let mut rc = eng.ram_cache.lock().unwrap();
            rc.insert(
                "Assets\\Ahri.wad.client".into(),
                0,
                Arc::new(vec![0xAAu8; RAM_CHUNK_SIZE as usize]),
                cur_gen,
            );
            rc.insert(
                "Logs\\Riot Client.log".into(),
                0,
                Arc::new(vec![0xBBu8; 4096]),
                cur_gen,
            );
        }

        assert!(!eng.invalidate_path("logs/riot client.log"));
        {
            let mut rc = eng.ram_cache.lock().unwrap();
            assert!(rc.get("Logs\\Riot Client.log", 0, cur_gen).is_none());
            assert_eq!(rc.get("Assets\\Ahri.wad.client", 0, cur_gen).unwrap()[0], 0xAA);
        }
        let l1 = eng.cf_exec_lock_for("Assets\\Ahri.wad.client");
        let l2 = eng.cf_exec_lock_for("assets/AHRI.WAD.CLIENT");
        assert!(Arc::ptr_eq(&l1, &l2));
    }

    #[test]
    fn test_prefetch_active_key_coordination_and_wakeup() {
        let eng = make_test_engine();
        let cur_gen = eng.handle_gen.load(Ordering::Acquire);
        let t0 = Instant::now();
        assert!(eng.wait_for_active_prefetch("pref.pak", 3, cur_gen).is_none());
        assert!(t0.elapsed() < Duration::from_millis(10));
    }
}
