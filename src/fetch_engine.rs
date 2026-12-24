use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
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
use crate::rules::SharedRules;
use crate::tbw::{TbwBudget, TbwLevel};

pub const CLUSTER_ALIGN_SIZE: u64 = 4 * 1024; // 4 KiB NTFS cluster (zero alignment waste)
pub const SEQ_ALIGN_SIZE: u64 = 64 * 1024; // 64 KiB HDD-friendly / NTFS sparse unit boundary
pub const DEFAULT_RANDOM_ALIGN_KB: u64 = 4; // Adaptive slow-start always begins at 4 KiB (zero backward pad)
pub const MAX_READAHEAD_BYTES: u64 = 256 * 1024; // 256 KiB TBW-safe hard cap (Normal TBW)
pub const SOFT_MAX_READAHEAD_BYTES: u64 = 64 * 1024; // 64 KiB cap (Soft TBW >= 70%)
const STREAM_SLOTS: usize = 4; // Per-file concurrent sequential stream slots (prevents multi-thread streak resets)
const TRANSFER_CHUNK_SIZE: usize = 512 * 1024; // 512 KiB per CfExecute call
const MAX_SEQ_ENTRIES: usize = 4096; // Bounded seq_map prevents unbounded 7x24 memory growth
const MAX_PROCESS_ENTRIES: usize = 256; // Bounded process_stats prevents unbounded memory growth
pub const CALLER_ID_KERNEL_NULL: u16 = 0;
pub const CALLER_ID_SYSTEM: u16 = 1;
pub const CALLER_ID_OTHER: u16 = 2;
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
    pub optional_len: u64,
    pub submit_seq: u64,
    pub caller_id: u16,
    pub caller_pid: Option<u32>,
    pub priority_hint: u8,
}

#[derive(Default, Clone, Copy)]
struct StreamSlot {
    /// End offset of the last transfer in this stream (exact contiguity anchor).
    last_xfer_end: u64,
    /// Start offset of the last transfer (for overlap detection).
    last_xfer_start: u64,
    /// Speculative bytes transferred beyond `base_aligned_end` in the previous transfer.
    /// Confirmed as genuinely consumed when the next callback lands at `aligned_start == last_xfer_end`.
    last_spec_bytes: u64,
    /// Consecutive exact-contiguity hits (0 = initial/random 4K, 1 = 16K, 2 = 64K, 3 = 128K, 4+ = 256K).
    streak: u32,
    /// Interned caller_id of the process that performed the last transfer in this slot.
    last_caller_id: u16,
    /// Monotonic touch tick for LRU slot replacement.
    last_tick: u64,
}

#[derive(Default)]
struct SeqTracker {
    slots: [StreamSlot; STREAM_SLOTS],
    tick: u64,
}

#[derive(Default, Clone)]
struct PathFetchAccum {
    requests: u64,
    req_bytes: u64,
    xfer_bytes: u64,
    confirmed_spec_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FetchSizeBucketDto {
    pub label: String,
    pub requests: u64,
    pub req_bytes: u64,
    pub xfer_bytes: u64,
    pub waf: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopFetchPathDto {
    pub rel_path: String,
    pub requests: u64,
    pub req_bytes: u64,
    pub xfer_bytes: u64,
    pub extra_bytes: u64,
    pub waf: f64,
    #[serde(default)]
    pub confirmed_spec_bytes: u64,
    #[serde(default)]
    pub raw_ratio: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopFetchProcessDto {
    pub process: String,
    #[serde(default)]
    pub image_path: String,
    #[serde(default)]
    pub last_pid: Option<u32>,
    pub requests: u64,
    pub req_bytes: u64,
    pub xfer_bytes: u64,
    #[serde(default)]
    pub confirmed_spec_bytes: u64,
    pub waf: f64,
    #[serde(default)]
    pub raw_ratio: f64,
    #[serde(default)]
    pub last_seen_ms: u64,
}

#[derive(Default, Clone)]
struct ProcessAccum {
    label: String,
    image_path: String,
    last_pid: Option<u32>,
    requests: u64,
    req_bytes: u64,
    xfer_bytes: u64,
    confirmed_spec_bytes: u64,
    last_seen_ms: u64,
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

struct ProcessTracker {
    key_to_id: HashMap<String, u16>,
    entries: Vec<ProcessAccum>,
}

impl ProcessTracker {
    fn new() -> Self {
        let mut entries = Vec::with_capacity(16);
        entries.push(ProcessAccum {
            label: "<kernel/null>".to_string(),
            ..Default::default()
        });
        entries.push(ProcessAccum {
            label: "<system:4>".to_string(),
            last_pid: Some(4),
            ..Default::default()
        });
        entries.push(ProcessAccum {
            label: "<other>".to_string(),
            ..Default::default()
        });
        Self {
            key_to_id: HashMap::new(),
            entries,
        }
    }

    fn intern(
        &mut self,
        pid: Option<u32>,
        image_path: Option<&str>,
        command_line: Option<&str>,
    ) -> u16 {
        if pid == Some(4) {
            return CALLER_ID_SYSTEM;
        }
        let Some(raw_img) = image_path.filter(|s| !s.trim().is_empty()) else {
            return CALLER_ID_KERNEL_NULL;
        };
        let label = normalize_process_label(raw_img, command_line);
        if let Some(&id) = self.key_to_id.get(&label) {
            if let Some(acc) = self.entries.get_mut(id as usize) {
                if acc.image_path.is_empty() {
                    acc.image_path = raw_img.to_string();
                }
            }
            return id;
        }
        if self.entries.len() >= MAX_PROCESS_ENTRIES {
            return CALLER_ID_OTHER;
        }
        let id = self.entries.len() as u16;
        self.key_to_id.insert(label.clone(), id);
        self.entries.push(ProcessAccum {
            label,
            image_path: raw_img.to_string(),
            last_pid: pid,
            ..Default::default()
        });
        id
    }

    fn record(
        &mut self,
        caller_id: u16,
        pid: Option<u32>,
        req_bytes: u64,
        xfer_bytes: u64,
        confirmed_spec_bytes: u64,
    ) {
        let idx = (caller_id as usize).min(self.entries.len().saturating_sub(1));
        if let Some(acc) = self.entries.get_mut(idx) {
            acc.requests = acc.requests.saturating_add(1);
            acc.req_bytes = acc.req_bytes.saturating_add(req_bytes);
            acc.xfer_bytes = acc.xfer_bytes.saturating_add(xfer_bytes);
            acc.confirmed_spec_bytes = acc
                .confirmed_spec_bytes
                .saturating_add(confirmed_spec_bytes);
            if pid.is_some() && caller_id != CALLER_ID_KERNEL_NULL && caller_id != CALLER_ID_OTHER {
                acc.last_pid = pid;
            }
            acc.last_seen_ms = crate::logging::unix_now_ms();
        }
    }

    fn top(&self, limit: usize) -> Vec<TopFetchProcessDto> {
        let mut items: Vec<TopFetchProcessDto> = self
            .entries
            .iter()
            .filter(|acc| acc.requests > 0 || acc.xfer_bytes > 0)
            .map(|acc| {
                let useful = acc.req_bytes.saturating_add(acc.confirmed_spec_bytes);
                let waf = if useful == 0 || acc.xfer_bytes == 0 {
                    1.0
                } else {
                    (acc.xfer_bytes as f64 / useful as f64).max(1.0)
                };
                let raw_ratio = if acc.req_bytes == 0 || acc.xfer_bytes == 0 {
                    1.0
                } else {
                    acc.xfer_bytes as f64 / acc.req_bytes as f64
                };
                TopFetchProcessDto {
                    process: acc.label.clone(),
                    image_path: acc.image_path.clone(),
                    last_pid: acc.last_pid,
                    requests: acc.requests,
                    req_bytes: acc.req_bytes,
                    xfer_bytes: acc.xfer_bytes,
                    confirmed_spec_bytes: acc.confirmed_spec_bytes,
                    waf,
                    raw_ratio,
                    last_seen_ms: acc.last_seen_ms,
                }
            })
            .collect();
        items.sort_by(|a, b| {
            b.xfer_bytes
                .cmp(&a.xfer_bytes)
                .then_with(|| b.requests.cmp(&a.requests))
        });
        items.truncate(limit);
        items
    }
}

const BUCKET_LABELS: [&str; 5] = ["<=4K", "4K-16K", "16K-64K", "64K-256K", ">256K"];

fn req_len_bucket(req_len: u64) -> usize {
    if req_len <= 4 * 1024 {
        0
    } else if req_len <= 16 * 1024 {
        1
    } else if req_len <= 64 * 1024 {
        2
    } else if req_len <= 256 * 1024 {
        3
    } else {
        4
    }
}

#[derive(Default)]
pub struct FetchStats {
    pub total_requests: AtomicU64,
    pub aligned_requests: AtomicU64,
    pub seq_coalesced: AtomicU64,
    pub requested_bytes: AtomicU64,
    pub bytes_transferred: AtomicU64,
    pub align_pad_bytes: AtomicU64,
    pub readahead_bytes: AtomicU64,
    pub speculative_confirmed_bytes: AtomicU64,
    pub overlap_retransfer_bytes: AtomicU64,
    pub optional_hint_requests: AtomicU64,
    pub optional_hint_bytes: AtomicU64,
    pub bucket_requests: [AtomicU64; 5],
    pub bucket_req_bytes: [AtomicU64; 5],
    pub bucket_xfer_bytes: [AtomicU64; 5],
    pub in_flight_deduped: AtomicU64,
    pub in_flight_canceled_bytes: AtomicU64,
    pub errors: AtomicU64,
    pub cancellations: AtomicU64,
}

impl FetchStats {
    /// True effective SSD write amplification:
    /// `bytes_transferred / (requested_bytes + speculative_confirmed_bytes)`.
    /// Speculative bytes are counted as useful ONLY when a subsequent callback lands
    /// at the exact `last_xfer_end`, proving the application consumed them.
    pub fn waf(&self) -> f64 {
        let req = self.requested_bytes.load(Ordering::Relaxed);
        let confirmed = self.speculative_confirmed_bytes.load(Ordering::Relaxed);
        let xfer = self.bytes_transferred.load(Ordering::Relaxed);
        let useful = req.saturating_add(confirmed);
        if useful == 0 || xfer == 0 {
            1.0
        } else {
            (xfer as f64 / useful as f64).max(1.0)
        }
    }

    /// Raw transfer-to-callback ratio (`bytes_transferred / requested_bytes`),
    /// showing how many times fewer CFAPI callbacks were needed via adaptive coalescing.
    pub fn raw_ratio(&self) -> f64 {
        let req = self.requested_bytes.load(Ordering::Relaxed);
        let xfer = self.bytes_transferred.load(Ordering::Relaxed);
        if req == 0 || xfer == 0 {
            1.0
        } else {
            xfer as f64 / req as f64
        }
    }

    pub fn size_buckets(&self) -> Vec<FetchSizeBucketDto> {
        (0..5)
            .map(|i| {
                let requests = self.bucket_requests[i].load(Ordering::Relaxed);
                let req_bytes = self.bucket_req_bytes[i].load(Ordering::Relaxed);
                let xfer_bytes = self.bucket_xfer_bytes[i].load(Ordering::Relaxed);
                let waf = if req_bytes == 0 {
                    1.0
                } else {
                    xfer_bytes as f64 / req_bytes as f64
                };
                FetchSizeBucketDto {
                    label: BUCKET_LABELS[i].to_string(),
                    requests,
                    req_bytes,
                    xfer_bytes,
                    waf,
                }
            })
            .collect()
    }

    pub fn summary(&self) -> String {
        format!(
            "requests={} aligned={} seq_coalesced={} req_bytes={} xfer_bytes={} waf={:.2}x raw_ratio={:.2}x confirmed_spec={} pad={} ra={} overlap={} dedup={} cancel_saved={} errors={} cancels={}",
            self.total_requests.load(Ordering::Relaxed),
            self.aligned_requests.load(Ordering::Relaxed),
            self.seq_coalesced.load(Ordering::Relaxed),
            self.requested_bytes.load(Ordering::Relaxed),
            self.bytes_transferred.load(Ordering::Relaxed),
            self.waf(),
            self.raw_ratio(),
            self.speculative_confirmed_bytes.load(Ordering::Relaxed),
            self.align_pad_bytes.load(Ordering::Relaxed),
            self.readahead_bytes.load(Ordering::Relaxed),
            self.overlap_retransfer_bytes.load(Ordering::Relaxed),
            self.in_flight_deduped.load(Ordering::Relaxed),
            self.in_flight_canceled_bytes.load(Ordering::Relaxed),
            self.errors.load(Ordering::Relaxed),
            self.cancellations.load(Ordering::Relaxed),
        )
    }
}

struct SharedState {
    queue: VecDeque<FetchJob>,
    shutting_down: bool,
    seq_map: HashMap<String, SeqTracker>,
    /// Bounded per-path hydration stats for Top-N WAF/TBW attribution in diag-bundle.
    path_stats: HashMap<String, PathFetchAccum>,
    /// Active worker transfer ranges: (worker_slot_id, rel_path, start, end)
    in_flight: Vec<(u64, String, u64, u64)>,
    next_flight_id: u64,
    /// Shared monotonic sequence counter ordering submit() vs cancel_range() so a
    /// stale CANCEL_FETCH_DATA can never abort a newer FETCH_DATA on the same TransferKey.
    event_seq: u64,
    /// Recent CANCEL_FETCH_DATA ranges to abort in-flight speculative chunks mid-loop:
    /// (transfer_key, cancel_start, cancel_end, cancel_event_seq, timestamp)
    canceled_ranges: Vec<(i64, u64, u64, u64, Instant)>,
}

pub struct FetchEngine {
    cold_store: PathBuf,
    #[allow(dead_code)]
    random_align_bytes: u64,
    #[allow(dead_code)]
    verbose: bool,
    state: Arc<(Mutex<SharedState>, Condvar)>,
    /// Independent lock for process attribution so callback interning and per-process
    /// telemetry never contend with the SharedState job queue mutex.
    process_tracker: Mutex<ProcessTracker>,
    has_active_cancels: AtomicBool,
    /// Generation counter bumped whenever cold_store files are updated/renamed/deleted
    /// so per-worker HDD handle caches immediately reopen fresh inodes (zero stale reads).
    handle_gen: AtomicU64,
    stats: Arc<FetchStats>,
    access_tracker: Arc<AccessTracker>,
    #[allow(dead_code)]
    rules: Arc<SharedRules>,
    tbw: Arc<TbwBudget>,
    cold_health_cb: std::sync::OnceLock<Arc<dyn Fn(Option<(Option<i32>, String)>) + Send + Sync>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
    stopped: AtomicBool,
}

impl FetchEngine {
    pub fn new(
        cold_store: PathBuf,
        num_workers: usize,
        random_align_kb: u64,
        access_tracker: Arc<AccessTracker>,
        rules: Arc<SharedRules>,
        tbw: Arc<TbwBudget>,
        verbose: bool,
    ) -> Arc<Self> {
        let num_workers = num_workers.clamp(1, 8);
        // Clamp random alignment to [4 KiB, 64 KiB] on 4 KiB cluster boundaries
        let clamped_kb = random_align_kb.clamp(4, 64);
        let random_align_bytes = ((clamped_kb + 3) / 4) * 4 * 1024;

        let state = Arc::new((
            Mutex::new(SharedState {
                queue: VecDeque::new(),
                shutting_down: false,
                seq_map: HashMap::new(),
                path_stats: HashMap::new(),
                in_flight: Vec::new(),
                next_flight_id: 1,
                event_seq: 1,
                canceled_ranges: Vec::new(),
            }),
            Condvar::new(),
        ));
        let stats = Arc::new(FetchStats::default());

        let engine = Arc::new(Self {
            cold_store,
            random_align_bytes,
            verbose,
            state,
            process_tracker: Mutex::new(ProcessTracker::new()),
            has_active_cancels: AtomicBool::new(false),
            handle_gen: AtomicU64::new(1),
            stats,
            access_tracker,
            rules,
            tbw,
            cold_health_cb: std::sync::OnceLock::new(),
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

        engine
    }

    pub fn set_cold_health_cb(
        &self,
        cb: Arc<dyn Fn(Option<(Option<i32>, String)>) + Send + Sync>,
    ) {
        let _ = self.cold_health_cb.set(cb);
    }

    pub fn stats(&self) -> &FetchStats {
        &self.stats
    }

    /// Return Top-N hydrated paths sorted by transferred bytes descending (zero disk I/O).
    pub fn top_fetch_paths(&self, limit: usize) -> Vec<TopFetchPathDto> {
        let (lock, _) = &*self.state;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut items: Vec<TopFetchPathDto> = guard
            .path_stats
            .iter()
            .map(|(rel_path, acc)| {
                let useful = acc.req_bytes.saturating_add(acc.confirmed_spec_bytes);
                let extra_bytes = acc.xfer_bytes.saturating_sub(useful);
                let waf = if useful == 0 || acc.xfer_bytes == 0 {
                    1.0
                } else {
                    (acc.xfer_bytes as f64 / useful as f64).max(1.0)
                };
                let raw_ratio = if acc.req_bytes == 0 || acc.xfer_bytes == 0 {
                    1.0
                } else {
                    acc.xfer_bytes as f64 / acc.req_bytes as f64
                };
                TopFetchPathDto {
                    rel_path: rel_path.clone(),
                    requests: acc.requests,
                    req_bytes: acc.req_bytes,
                    xfer_bytes: acc.xfer_bytes,
                    extra_bytes,
                    waf,
                    confirmed_spec_bytes: acc.confirmed_spec_bytes,
                    raw_ratio,
                }
            })
            .collect();
        items.sort_by(|a, b| {
            b.xfer_bytes
                .cmp(&a.xfer_bytes)
                .then_with(|| b.extra_bytes.cmp(&a.extra_bytes))
        });
        items.truncate(limit);
        items
    }

    /// Intern a caller process identity into a bounded `u16` slot for zero-allocation FetchJob tracking.
    pub fn intern_process(
        &self,
        pid: Option<u32>,
        image_path: Option<&str>,
        command_line: Option<&str>,
    ) -> u16 {
        if pid == Some(4) {
            return CALLER_ID_SYSTEM;
        }
        if image_path.map(|s| s.trim().is_empty()).unwrap_or(true) {
            return CALLER_ID_KERNEL_NULL;
        }
        self.process_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .intern(pid, image_path, command_line)
    }

    /// Return Top-N processes sorted by transferred bytes descending (zero disk I/O).
    pub fn top_fetch_processes(&self, limit: usize) -> Vec<TopFetchProcessDto> {
        self.process_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .top(limit)
    }

    fn record_process_fetch(
        &self,
        caller_id: u16,
        pid: Option<u32>,
        req_bytes: u64,
        xfer_bytes: u64,
        confirmed_spec_bytes: u64,
    ) {
        self.process_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(caller_id, pid, req_bytes, xfer_bytes, confirmed_spec_bytes);
    }

    /// Invalidate all per-worker cached HDD file handles (e.g., before/after reconcile or
    /// writeback renames/deletes/replaces a file or directory on HDD) so workers immediately
    /// release open OS handles and never block directory renames or serve stale inode data.
    pub fn invalidate_handles(&self) {
        self.handle_gen.fetch_add(1, Ordering::Release);
        let (_, cv) = &*self.state;
        cv.notify_all();
    }

    pub fn submit(&self, mut job: FetchJob) -> bool {
        let (lock, cv) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutting_down {
            return false;
        }
        guard.event_seq = guard.event_seq.saturating_add(1);
        job.submit_seq = guard.event_seq;
        guard.queue.push_back(job);
        cv.notify_one();
        true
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
        guard.queue.retain(|j| {
            let job_end = j.required_offset.saturating_add(j.required_len);
            !(j.transfer_key == transfer_key
                && j.required_offset >= cancel_offset
                && job_end <= cancel_end)
        });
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
        let handles: Vec<JoinHandle<()>> = {
            let mut w = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *w)
        };
        for h in handles {
            let _ = h.join();
        }
    }

    fn worker_loop(&self) {
        let (lock, cv) = &*self.state;
        // Per-worker reusable 512 KiB transfer buffer & small read-only HDD handle cache
        // (eliminates per-request heap zeroing and CreateFileW/CloseHandle churn).
        let mut transfer_buf = vec![0u8; TRANSFER_CHUNK_SIZE];
        let mut handle_cache: HashMap<String, (File, u64, Instant, u64)> = HashMap::new();
        let mut seen_gen = self.handle_gen.load(Ordering::Acquire);

        loop {
            let job = {
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    let cur_gen = self.handle_gen.load(Ordering::Acquire);
                    if cur_gen != seen_gen {
                        handle_cache.clear();
                        seen_gen = cur_gen;
                    }
                    if let Some(j) = guard.queue.pop_front() {
                        break j;
                    }
                    if guard.shutting_down {
                        return;
                    }
                    guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
            };

            self.stats.total_requests.fetch_add(1, Ordering::Relaxed);
            self.stats
                .requested_bytes
                .fetch_add(job.required_len, Ordering::Relaxed);
            if job.optional_len > 0 {
                self.stats
                    .optional_hint_requests
                    .fetch_add(1, Ordering::Relaxed);
                self.stats
                    .optional_hint_bytes
                    .fetch_add(job.optional_len, Ordering::Relaxed);
            }
            let b_idx = req_len_bucket(job.required_len);
            self.stats.bucket_requests[b_idx].fetch_add(1, Ordering::Relaxed);
            self.stats.bucket_req_bytes[b_idx].fetch_add(job.required_len, Ordering::Relaxed);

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

    /// Plan aligned hydration range with exact-contiguity adaptive slow-start, 4-slot
    /// concurrent stream tracking, tiered TBW ceilings, and in-flight tail deduplication.
    ///
    /// Core principles:
    /// 1. Never pad backwards past a 4 KiB NTFS cluster boundary (`aligned_start` is always
    ///    4 KiB cluster-exact), eliminating random-read alignment waste.
    /// 2. First/random reads transfer exact 4 KiB (true WAF = 1.00x).
    /// 3. Only when a subsequent callback lands on the EXACT `last_xfer_end` of one of the
    ///    file's 4 stream slots (proving the prior speculative bytes were genuinely consumed)
    ///    does the window ramp `4K -> 16K -> 64K -> 128K -> 256K`, naturally snapping to
    ///    64 KiB NTFS sparse allocation units.
    /// Returns `(flight_id, aligned_start, final_len)`.
    #[cfg(test)]
    fn plan_and_register_flight(
        &self,
        rel_path: &str,
        req_offset: u64,
        req_len: u64,
        file_size: u64,
    ) -> (u64, u64, u64) {
        let (fid, start, len, _) = self.plan_and_register_flight_for_caller(
            rel_path,
            req_offset,
            req_len,
            file_size,
            CALLER_ID_KERNEL_NULL,
        );
        (fid, start, len)
    }

    /// Returns `(flight_id, aligned_start, final_len, confirmed_spec_for_caller)`.
    fn plan_and_register_flight_for_caller(
        &self,
        rel_path: &str,
        req_offset: u64,
        req_len: u64,
        file_size: u64,
        caller_id: u16,
    ) -> (u64, u64, u64, u64) {
        if file_size == 0 || req_offset >= file_size {
            let (lock, _) = &*self.state;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let id = guard.next_flight_id;
            guard.next_flight_id += 1;
            return (id, req_offset, req_len, 0);
        }

        let tbw_level = self.tbw.level();
        let req_end = req_offset.saturating_add(req_len).min(file_size);

        let max_window = if tbw_level == TbwLevel::Hard {
            0
        } else if tbw_level == TbwLevel::Soft {
            SOFT_MAX_READAHEAD_BYTES
        } else {
            MAX_READAHEAD_BYTES
        };

        // Always start on exact 4 KiB NTFS cluster boundary (zero backward alignment waste)
        let aligned_start = (req_offset / CLUSTER_ALIGN_SIZE) * CLUSTER_ALIGN_SIZE;
        let base_aligned_end = req_end
            .div_ceil(CLUSTER_ALIGN_SIZE)
            .saturating_mul(CLUSTER_ALIGN_SIZE)
            .min(file_size);

        let (lock, _) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());

        // Bound seq_map size to prevent unbounded memory growth over 7x24 operation
        if guard.seq_map.len() >= MAX_SEQ_ENTRIES && !guard.seq_map.contains_key(rel_path) {
            guard.seq_map.clear();
        }

        let (slot_idx, streak, confirmed_spec, confirmed_spec_for_caller, overlaps_recent, overlap_bytes) = {
            let entry = guard.seq_map.entry(rel_path.to_string()).or_default();
            entry.tick = entry.tick.saturating_add(1);

            // Detect overlap against any recently hydrated range in the 4 stream slots
            let mut max_ov = 0u64;
            for slot in &entry.slots {
                if slot.last_xfer_end > slot.last_xfer_start {
                    let ov_s = aligned_start.max(slot.last_xfer_start);
                    let ov_e = base_aligned_end.min(slot.last_xfer_end);
                    if ov_e > ov_s {
                        max_ov = max_ov.max(ov_e - ov_s);
                    }
                }
            }
            let overlaps = max_ov > 0;

            // Exact contiguity check: a subsequent miss landing at `aligned_start == last_xfer_end`
            // is mathematical proof that the application consumed all prior speculative bytes.
            let exact_hit = entry
                .slots
                .iter()
                .position(|s| s.last_xfer_end > 0 && aligned_start == s.last_xfer_end);

            if let Some(idx) = exact_hit {
                let slot = &entry.slots[idx];
                let conf = slot.last_spec_bytes;
                let conf_caller = if slot.last_caller_id == caller_id {
                    conf
                } else {
                    0
                };
                let next_streak = if !overlaps && max_window > 0 {
                    slot.streak.saturating_add(1)
                } else {
                    0
                };
                (idx, next_streak, conf, conf_caller, overlaps, max_ov)
            } else {
                // Pick an empty slot first, otherwise evict the least-recently-used slot
                let lru_idx = entry
                    .slots
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, s)| if s.last_xfer_end == 0 { 0 } else { s.last_tick })
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                (lru_idx, 0, 0, 0, overlaps, max_ov)
            }
        };

        // Record proven-useful speculative bytes (both global and per-path)
        if confirmed_spec > 0 {
            self.stats
                .speculative_confirmed_bytes
                .fetch_add(confirmed_spec, Ordering::Relaxed);
            if let Some(acc) = guard.path_stats.get_mut(rel_path) {
                acc.confirmed_spec_bytes = acc.confirmed_spec_bytes.saturating_add(confirmed_spec);
            } else if guard.path_stats.len() < MAX_SEQ_ENTRIES {
                let acc = guard.path_stats.entry(rel_path.to_string()).or_default();
                acc.confirmed_spec_bytes = acc.confirmed_spec_bytes.saturating_add(confirmed_spec);
            }
        }

        let mut aligned_end = base_aligned_end;
        if streak >= 1 && max_window > 0 && !overlaps_recent {
            let target_window = match streak {
                1 => (16 * 1024).min(max_window),
                2 => (64 * 1024).min(max_window),
                3 => (128 * 1024).min(max_window),
                _ => max_window,
            };

            let mut candidate_end = if streak == 1 {
                // Snap to next 16 KiB boundary (or advance 16 KiB if already aligned)
                let snap = base_aligned_end
                    .div_ceil(16 * 1024)
                    .saturating_mul(16 * 1024);
                if snap > base_aligned_end {
                    snap
                } else {
                    base_aligned_end.saturating_add(target_window)
                }
            } else if streak == 2 {
                // Finish current 64 KiB NTFS sparse unit (or advance 64 KiB if already aligned)
                let snap = base_aligned_end
                    .div_ceil(SEQ_ALIGN_SIZE)
                    .saturating_mul(SEQ_ALIGN_SIZE);
                if snap > base_aligned_end {
                    snap
                } else {
                    base_aligned_end.saturating_add(target_window)
                }
            } else {
                // 128 KiB / 256 KiB ramp, snapped to 64 KiB NTFS sparse boundaries
                let min_span = base_aligned_end.saturating_sub(aligned_start);
                let raw_end = aligned_start.saturating_add(target_window.max(min_span));
                let snapped = (raw_end / SEQ_ALIGN_SIZE) * SEQ_ALIGN_SIZE;
                if snapped > base_aligned_end && raw_end < file_size {
                    snapped
                } else {
                    raw_end
                }
            };

            // Enforce TBW ceiling relative to aligned_start (never shrinking below base_aligned_end)
            let ceiling = aligned_start
                .saturating_add(max_window)
                .max(base_aligned_end);
            candidate_end = candidate_end.min(ceiling).min(file_size);

            if candidate_end > aligned_end {
                aligned_end = candidate_end;
                self.stats.seq_coalesced.fetch_add(1, Ordering::Relaxed);
            }
        }

        // In-flight overlap trimming: never trim below base_aligned_end (required range),
        // but trim speculative read-ahead tail if another worker is already hydrating it.
        if aligned_end > base_aligned_end {
            let mut trimmed_end = aligned_end;
            for (_, other_path, other_s, other_e) in &guard.in_flight {
                if other_path == rel_path && *other_e > base_aligned_end && *other_s < trimmed_end {
                    let candidate = (*other_s).max(base_aligned_end);
                    if candidate < trimmed_end {
                        trimmed_end = candidate;
                    }
                }
            }
            if trimmed_end < aligned_end {
                aligned_end = trimmed_end;
                self.stats.in_flight_deduped.fetch_add(1, Ordering::Relaxed);
            }
        }

        // Record WAF breakdown & overlap telemetry (zero disk I/O)
        let actual_req = req_end.saturating_sub(req_offset);
        let base_len = base_aligned_end.saturating_sub(aligned_start);
        let pad_bytes = base_len.saturating_sub(actual_req);
        let spec_bytes = aligned_end.saturating_sub(base_aligned_end);
        if pad_bytes > 0 {
            self.stats
                .align_pad_bytes
                .fetch_add(pad_bytes, Ordering::Relaxed);
        }
        if spec_bytes > 0 {
            self.stats
                .readahead_bytes
                .fetch_add(spec_bytes, Ordering::Relaxed);
        }
        if overlap_bytes > 0 {
            self.stats
                .overlap_retransfer_bytes
                .fetch_add(overlap_bytes, Ordering::Relaxed);
        }

        if let Some(entry) = guard.seq_map.get_mut(rel_path) {
            let tick = entry.tick;
            entry.slots[slot_idx] = StreamSlot {
                last_xfer_start: aligned_start,
                last_xfer_end: aligned_end,
                last_spec_bytes: spec_bytes,
                streak,
                last_caller_id: caller_id,
                last_tick: tick,
            };
        }

        let flight_id = guard.next_flight_id;
        guard.next_flight_id += 1;
        guard
            .in_flight
            .push((flight_id, rel_path.to_string(), aligned_start, aligned_end));

        let final_len = aligned_end.saturating_sub(aligned_start);
        if final_len >= req_len && (aligned_start % CLUSTER_ALIGN_SIZE == 0) {
            self.stats.aligned_requests.fetch_add(1, Ordering::Relaxed);
        }
        (flight_id, aligned_start, final_len, confirmed_spec_for_caller)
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

        let needs_open = match handle_cache.get(&job.rel_path) {
            Some((_, sz, opened_at, cached_gen)) => {
                *cached_gen != cur_gen
                    || now.duration_since(*opened_at) > Duration::from_secs(2)
                    || req_end > *sz
            }
            None => true,
        };
        if needs_open {
            if handle_cache.len() >= 16 {
                handle_cache.clear();
            }
            let f = File::open(&source_path)
                .with_context(|| format!("failed to open cold source {}", source_path.display()))?;
            let sz = f.metadata()?.len();
            handle_cache.insert(job.rel_path.clone(), (f, sz, now, cur_gen));
        }
        let (file, file_size, _, _) = handle_cache.get_mut(&job.rel_path).unwrap();
        let file_size = *file_size;

        // Guard against externally truncated cold file: transferring fewer bytes than
        // required_len would leave cldflt.sys waiting indefinitely for the remainder.
        if job.required_len > 0 && req_end > file_size {
            handle_cache.remove(&job.rel_path);
            bail!(
                "cold source {} truncated (file_size={} < required_end={})",
                source_path.display(),
                file_size,
                req_end
            );
        }

        let (flight_id, start, total_len, confirmed_spec_for_caller) =
            self.plan_and_register_flight_for_caller(
                &job.rel_path,
                job.required_offset,
                job.required_len,
                file_size,
                job.caller_id,
            );

        // Record both file-level and 16 MiB region-level heat for S3-FIFO / partial dehydration
        self.access_tracker
            .record_fetch_range(&job.rel_path, start, total_len, file_size);

        let mut job_transferred = 0u64;
        let res = (|| -> Result<()> {
            crate::tc_debug!(
                "FETCH",
                "file={} caller={} pid={:?} prio={} req=({},{}) aligned=({},{})",
                job.rel_path,
                job.caller_id,
                job.caller_pid,
                job.priority_hint,
                job.required_offset,
                job.required_len,
                start,
                total_len
            );

            file.seek(SeekFrom::Start(start))?;
            let mut remaining = total_len;
            let mut current_offset = start;

            while remaining > 0 {
                let to_read = (remaining as usize).min(transfer_buf.len());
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
                                Buffer: transfer_buf.as_ptr() as *const _,
                                Offset: current_offset as i64,
                                Length: filled as i64,
                            },
                        },
                    };

                    CfExecute(&op_info, &mut op_params)?;
                }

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

        let b_idx = req_len_bucket(job.required_len);
        if job_transferred > 0 {
            self.stats.bucket_xfer_bytes[b_idx].fetch_add(job_transferred, Ordering::Relaxed);
        }

        {
            let (lock, _) = &*self.state;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.in_flight.retain(|(id, _, _, _)| *id != flight_id);
            if guard.path_stats.len() >= MAX_SEQ_ENTRIES
                && !guard.path_stats.contains_key(&job.rel_path)
            {
                // Bound memory: drop lowest-impact half rather than wiping all Top-N history
                let mut entries: Vec<(String, PathFetchAccum)> =
                    guard.path_stats.drain().collect();
                entries.sort_by(|a, b| b.1.xfer_bytes.cmp(&a.1.xfer_bytes));
                entries.truncate(MAX_SEQ_ENTRIES / 2);
                guard.path_stats = entries.into_iter().collect();
            }
            let acc = guard.path_stats.entry(job.rel_path.clone()).or_default();
            acc.requests = acc.requests.saturating_add(1);
            acc.req_bytes = acc.req_bytes.saturating_add(job.required_len);
            acc.xfer_bytes = acc.xfer_bytes.saturating_add(job_transferred);
        }

        self.record_process_fetch(
            job.caller_id,
            job.caller_pid,
            job.required_len,
            job_transferred,
            confirmed_spec_for_caller,
        );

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

    fn make_test_engine(rules: crate::rules::RuleEngine, tbw_limit: u64) -> Arc<FetchEngine> {
        let tracker = Arc::new(AccessTracker::new(1000));
        let tbw = Arc::new(TbwBudget::new(tbw_limit, None));
        let eng = FetchEngine::new(
            PathBuf::from(r"E:\TideCache\.nonexistent_unit_test"),
            1,
            16,
            tracker,
            Arc::new(SharedRules::new(rules)),
            tbw,
            false,
        );
        // Stop worker immediately so unit tests only exercise pure scheduling state (0 disk I/O)
        eng.shutdown();
        eng
    }

    #[test]
    fn test_ordered_cancel_and_reused_transfer_key() {
        let eng = make_test_engine(crate::rules::RuleEngine::empty(), 0);
        // Cancel at seq=2 for TransferKey=42
        eng.cancel_range(42, 0, 1024 * 1024);
        // Older job (submit_seq=1) MUST see cancel
        assert!(eng.is_chunk_canceled(42, 1, 65536, 131072));
        // Newer job (submit_seq=99) reusing TransferKey=42 MUST NOT be canceled by stale tombstone!
        assert!(!eng.is_chunk_canceled(42, 99, 65536, 131072));
    }

    fn release_flight(eng: &FetchEngine, fid: u64) {
        let (lock, _) = &*eng.state;
        lock.lock().unwrap().in_flight.retain(|(id, _, _, _)| *id != fid);
    }

    #[test]
    fn test_seq_map_bounded_and_zero_backward_pad() {
        let eng = make_test_engine(crate::rules::RuleEngine::empty(), 0);

        // Random first 4K read -> exact 4 KiB (zero backward pad, zero read-ahead)
        let (f1, s, len) = eng.plan_and_register_flight("movie.mkv", 4096, 4096, 10 * 1024 * 1024);
        assert_eq!((s, len), (4096, 4096));
        release_flight(&eng, f1);

        let (f2, s2, len2) = eng.plan_and_register_flight("data.pak", 4096, 4096, 10 * 1024 * 1024);
        assert_eq!((s2, len2), (4096, 4096));
        release_flight(&eng, f2);
        assert_eq!(eng.stats.align_pad_bytes.load(Ordering::Relaxed), 0);
        assert_eq!(eng.stats.readahead_bytes.load(Ordering::Relaxed), 0);

        // Stress seq_map beyond MAX_SEQ_ENTRIES -> must stay bounded
        for i in 0..(MAX_SEQ_ENTRIES + 500) {
            let name = format!("f_{}.bin", i);
            let (fid, _, _) = eng.plan_and_register_flight(&name, 0, 4096, 65536);
            release_flight(&eng, fid);
        }
        let (lock, _) = &*eng.state;
        assert!(lock.lock().unwrap().seq_map.len() <= MAX_SEQ_ENTRIES);
    }

    #[test]
    fn test_adaptive_slow_start_ramp_and_effective_waf() {
        let eng = make_test_engine(crate::rules::RuleEngine::empty(), 0);
        let file_sz = 10 * 1024 * 1024;

        // Simulate a true sequential 4 KiB stream (like LoL loading a .wad.client from 0 to EOF):
        // Each callback lands at the exact `last_xfer_end` because cldflt.sys served the hydrated
        // intermediate pages from SSD cache without waking us up.
        let expected: &[(u64, u64)] = &[
            (0, 4 * 1024),                 // streak 0: exact 4K
            (4 * 1024, 12 * 1024),         // streak 1: [4K, 16K)
            (16 * 1024, 48 * 1024),        // streak 2: [16K, 64K) (exact 64K sparse boundary)
            (64 * 1024, 128 * 1024),       // streak 3: [64K, 192K)
            (192 * 1024, 256 * 1024),      // streak 4: [192K, 448K)
            (448 * 1024, 256 * 1024),      // streak 5: [448K, 704K)
        ];

        let mut offset = 0u64;
        for &(exp_start, exp_len) in expected {
            eng.stats.requested_bytes.fetch_add(4096, Ordering::Relaxed);
            let (fid, s, len) = eng.plan_and_register_flight("Ahri.wad.client", offset, 4096, file_sz);
            assert_eq!((s, len), (exp_start, exp_len));
            eng.stats.bytes_transferred.fetch_add(len, Ordering::Relaxed);
            release_flight(&eng, fid);
            offset = s + len;
        }

        // All speculative tails except the final in-flight tail (252 KiB) were proven consumed!
        let confirmed = eng.stats.speculative_confirmed_bytes.load(Ordering::Relaxed);
        // Confirmed = 8K + 44K + 124K + 252K = 428 KiB
        assert_eq!(confirmed, (8 + 44 + 124 + 252) * 1024);
        // Raw ratio = 704K / 24K = 29.33x fewer CFAPI callbacks
        assert!(eng.stats.raw_ratio() > 25.0);
        // Effective WAF honestly accounts for the unconfirmed 252 KiB tail at stream end:
        // 704K / (24K + 428K) = 704 / 452 = 1.557x (and approaches 1.00x over a full 200 MiB file!)
        let eff_waf = eng.stats.waf();
        assert!(eff_waf > 1.5 && eff_waf < 1.6, "unexpected effective WAF: {}", eff_waf);
    }

    #[test]
    fn test_sparse_random_no_snowball_and_tbw_tiers() {
        let eng = make_test_engine(crate::rules::RuleEngine::empty(), 1000);
        let file_sz = 10 * 1024 * 1024;

        // 1. Sparse 4 KiB reads separated by 32 KiB -> strictly 4 KiB each, 0 readahead, WAF == 1.00x
        for i in 0..8u64 {
            let off = i * 32 * 1024;
            eng.stats.requested_bytes.fetch_add(4096, Ordering::Relaxed);
            let (fid, s, len) = eng.plan_and_register_flight("sparse.wad", off, 4096, file_sz);
            assert_eq!((s, len), (off, 4096));
            eng.stats.bytes_transferred.fetch_add(len, Ordering::Relaxed);
            release_flight(&eng, fid);
        }
        assert_eq!(eng.stats.seq_coalesced.load(Ordering::Relaxed), 0);
        assert_eq!(eng.stats.waf(), 1.0);

        // 2. Soft TBW (>= 70%) caps slow-start ramp at 64 KiB
        eng.tbw.record_ssd_write(700);
        assert_eq!(eng.tbw.level(), TbwLevel::Soft);
        let mut off = 0u64;
        for step in 0..5 {
            let (fid, s, len) = eng.plan_and_register_flight("soft.wad", off, 4096, file_sz);
            release_flight(&eng, fid);
            assert!(len <= SOFT_MAX_READAHEAD_BYTES, "step {} exceeded 64K Soft cap: {}", step, len);
            off = s + len;
        }
        assert_eq!(off, 4 * 1024 + 12 * 1024 + 48 * 1024 + 64 * 1024 + 64 * 1024);

        // 3. Hard TBW (>= 100%) locks all reads to exact 4 KiB even on contiguous streams
        eng.tbw.record_ssd_write(300);
        assert_eq!(eng.tbw.level(), TbwLevel::Hard);
        for i in 0..4u64 {
            let (fid, s, len) = eng.plan_and_register_flight("hard.wad", i * 4096, 4096, file_sz);
            release_flight(&eng, fid);
            assert_eq!((s, len), (i * 4096, 4096));
        }
    }

    #[test]
    fn test_four_slot_concurrent_interleaved_streams() {
        let eng = make_test_engine(crate::rules::RuleEngine::empty(), 0);
        let file_sz = 64 * 1024 * 1024;
        // Two independent sequential streams interleaved inside the SAME file
        let mut off_a = 0u64;
        let mut off_b = 16 * 1024 * 1024;

        let expected_lens = [4 * 1024, 12 * 1024, 48 * 1024, 128 * 1024, 256 * 1024];
        for &exp_len in &expected_lens {
            let (fa, sa, la) = eng.plan_and_register_flight("multi.wad", off_a, 4096, file_sz);
            assert_eq!((sa, la), (off_a, exp_len));
            release_flight(&eng, fa);
            off_a += la;

            let (fb, sb, lb) = eng.plan_and_register_flight("multi.wad", off_b, 4096, file_sz);
            assert_eq!((sb, lb), (off_b, exp_len));
            release_flight(&eng, fb);
            off_b += lb;
        }
    }

    #[test]
    fn test_concurrent_plan_and_cancel_fuzz_zero_disk() {
        let eng = make_test_engine(crate::rules::RuleEngine::empty(), 0);
        let mut handles = Vec::new();
        for t in 0..4u64 {
            let e = Arc::clone(&eng);
            handles.push(thread::spawn(move || {
                for i in 0..2500u64 {
                    let off = ((i.wrapping_mul(131) + t * 17) % 1000) * 4096;
                    let (fid, start, len) =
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
    fn test_process_attribution_buckets_host_cmd_and_bounds() {
        let eng = make_test_engine(crate::rules::RuleEngine::empty(), 0);

        // Fixed kernel/system buckets
        assert_eq!(eng.intern_process(None, None, None), CALLER_ID_KERNEL_NULL);
        assert_eq!(eng.intern_process(Some(4), Some("System"), None), CALLER_ID_SYSTEM);

        // Normal NT device path normalization
        let lol = eng.intern_process(
            Some(1234),
            Some(r"\Device\HarddiskVolume3\Games\League of Legends\Game\League of Legends.exe"),
            None,
        );
        let lol_again = eng.intern_process(
            Some(5678),
            Some(r"\Device\HarddiskVolume3\Games\League of Legends\Game\LEAGUE OF LEGENDS.EXE"),
            None,
        );
        assert_eq!(lol, lol_again);

        // Host process disambiguation via CommandLine
        let svc_a = eng.intern_process(
            Some(100),
            Some(r"\Device\HarddiskVolume3\Windows\System32\svchost.exe"),
            Some(r"C:\Windows\System32\svchost.exe -k netsvcs -p -s Schedule"),
        );
        let svc_b = eng.intern_process(
            Some(101),
            Some(r"\Device\HarddiskVolume3\Windows\System32\svchost.exe"),
            Some(r"C:\Windows\System32\svchost.exe -k LocalServiceNetworkRestricted"),
        );
        assert_ne!(svc_a, svc_b);

        // Record transfers and verify Top-N sorting & metrics
        eng.record_process_fetch(CALLER_ID_KERNEL_NULL, None, 4096, 4096, 0);
        eng.record_process_fetch(lol, Some(5678), 4096, 65536, 61440);
        eng.record_process_fetch(svc_a, Some(100), 8192, 16384, 0);

        let top = eng.top_fetch_processes(10);
        assert_eq!(top.len(), 3);
        assert_eq!(top[0].process, "league of legends.exe");
        assert_eq!(top[0].xfer_bytes, 65536);
        assert!((top[0].waf - 1.0).abs() < 1e-6);
        assert_eq!(top[1].process, "svchost.exe (-k netsvcs -p -s Schedule)");
        assert_eq!(top[2].process, "<kernel/null>");

        // Cross-process confirmed_spec_bytes must not leak across different callers
        let (f1, _, l1, c1) = eng.plan_and_register_flight_for_caller(
            "shared.wad",
            0,
            4096,
            10 * 1024 * 1024,
            lol,
        );
        release_flight(&eng, f1);
        assert_eq!(c1, 0);
        let (f2, _, l2, c2) = eng.plan_and_register_flight_for_caller(
            "shared.wad",
            l1,
            4096,
            10 * 1024 * 1024,
            lol,
        );
        release_flight(&eng, f2);
        assert_eq!(c2, 0); // first chunk had 0 spec bytes, second chunk has 8 KiB spec bytes
        // Different caller lands at exact end -> must NOT get lol's 8 KiB confirmed_spec_bytes
        let (f3, _, _, c3) = eng.plan_and_register_flight_for_caller(
            "shared.wad",
            l1 + l2,
            4096,
            10 * 1024 * 1024,
            svc_a,
        );
        release_flight(&eng, f3);
        assert_eq!(c3, 0);

        // Overflow beyond MAX_PROCESS_ENTRIES falls into CALLER_ID_OTHER
        for i in 0..(MAX_PROCESS_ENTRIES + 20) {
            let img = format!(r"\Device\HarddiskVolume3\Apps\app_{}.exe", i);
            let cid = eng.intern_process(Some(10000 + i as u32), Some(&img), None);
            assert!((cid as usize) < MAX_PROCESS_ENTRIES);
        }
        let overflow_id = eng.intern_process(Some(99999), Some(r"C:\overflow_proc.exe"), None);
        assert_eq!(overflow_id, CALLER_ID_OTHER);
    }
}
