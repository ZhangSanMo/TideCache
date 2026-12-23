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
use crate::rules::{CachePolicy, SharedRules};
use crate::tbw::{TbwBudget, TbwLevel};

pub const CLUSTER_ALIGN_SIZE: u64 = 4 * 1024; // 4 KiB NTFS cluster (zero alignment waste)
pub const SEQ_ALIGN_SIZE: u64 = 64 * 1024; // 64 KiB HDD-friendly sequential alignment
pub const DEFAULT_RANDOM_ALIGN_KB: u64 = 16; // 16 KiB default random read alignment (4x less WAF than 64 KiB)
pub const MAX_READAHEAD_BYTES: u64 = 256 * 1024; // 256 KiB TBW-safe hard cap (prevents OS+CFAPI readahead feedback amplification)
pub const SOFT_MAX_READAHEAD_BYTES: u64 = 64 * 1024; // 64 KiB cap (Soft TBW >= 70%)
const TRANSFER_CHUNK_SIZE: usize = 512 * 1024; // 512 KiB per CfExecute call
const MAX_SEQ_ENTRIES: usize = 4096; // Bounded seq_map prevents unbounded 7x24 memory growth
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
}

#[derive(Default)]
struct SeqTracker {
    /// True kernel-requested end offset (never inflated by alignment/read-ahead).
    last_req_end: u64,
    /// Most recent hydrated range for overlap/re-transfer detection.
    last_xfer_start: u64,
    last_xfer_end: u64,
    streak: u32,
}

#[derive(Default, Clone)]
struct PathFetchAccum {
    requests: u64,
    req_bytes: u64,
    xfer_bytes: u64,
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
    pub fn waf(&self) -> f64 {
        let req = self.requested_bytes.load(Ordering::Relaxed);
        let xfer = self.bytes_transferred.load(Ordering::Relaxed);
        if req == 0 {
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
            "requests={} aligned={} seq_coalesced={} req_bytes={} xfer_bytes={} waf={:.2}x pad={} ra={} overlap={} dedup={} cancel_saved={} errors={} cancels={}",
            self.total_requests.load(Ordering::Relaxed),
            self.aligned_requests.load(Ordering::Relaxed),
            self.seq_coalesced.load(Ordering::Relaxed),
            self.requested_bytes.load(Ordering::Relaxed),
            self.bytes_transferred.load(Ordering::Relaxed),
            self.waf(),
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
    random_align_bytes: u64,
    #[allow(dead_code)]
    verbose: bool,
    state: Arc<(Mutex<SharedState>, Condvar)>,
    has_active_cancels: AtomicBool,
    /// Generation counter bumped whenever cold_store files are updated/renamed/deleted
    /// so per-worker HDD handle caches immediately reopen fresh inodes (zero stale reads).
    handle_gen: AtomicU64,
    stats: Arc<FetchStats>,
    access_tracker: Arc<AccessTracker>,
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
                let extra_bytes = acc.xfer_bytes.saturating_sub(acc.req_bytes);
                let waf = if acc.req_bytes == 0 {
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

    /// Plan aligned hydration range with adaptive SSD-wear-aware alignment, tiered TBW
    /// read-ahead caps, and in-flight speculative tail deduplication.
    /// Returns `(flight_id, aligned_start, final_len)`.
    fn plan_and_register_flight(
        &self,
        rel_path: &str,
        req_offset: u64,
        req_len: u64,
        file_size: u64,
    ) -> (u64, u64, u64) {
        if file_size == 0 || req_offset >= file_size {
            let (lock, _) = &*self.state;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let id = guard.next_flight_id;
            guard.next_flight_id += 1;
            return (id, req_offset, req_len);
        }

        let policy = self.rules.evaluate(rel_path);
        let tbw_level = self.tbw.level();
        let req_end = req_offset.saturating_add(req_len).min(file_size);

        let max_ra = if policy == CachePolicy::NeverCache || tbw_level == TbwLevel::Hard {
            0
        } else if tbw_level == TbwLevel::Soft {
            SOFT_MAX_READAHEAD_BYTES
        } else {
            MAX_READAHEAD_BYTES
        };

        let (lock, _) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());

        // Bound seq_map size to prevent unbounded memory growth over 7x24 operation
        if guard.seq_map.len() >= MAX_SEQ_ENTRIES && !guard.seq_map.contains_key(rel_path) {
            guard.seq_map.clear();
        }

        let (is_seq, streak, prev_xfer_start, prev_xfer_end) = {
            let entry = guard.seq_map.entry(rel_path.to_string()).or_default();
            // Strict monotonic forward sequential detection against the *true* kernel
            // requested end (not the inflated aligned_end) so sparse 4 KiB / mmap reads
            // scattered within a 64 KiB window never snowball into sequential mode.
            let seq = entry.last_req_end > 0
                && req_offset >= entry.last_req_end
                && req_offset <= entry.last_req_end.saturating_add(CLUSTER_ALIGN_SIZE);
            if seq && max_ra > 0 {
                entry.streak = entry.streak.saturating_add(1);
            } else {
                entry.streak = 1;
            }
            (
                seq && max_ra > 0,
                entry.streak,
                entry.last_xfer_start,
                entry.last_xfer_end,
            )
        };

        let overlaps_recent = prev_xfer_end > prev_xfer_start
            && req_offset < prev_xfer_end
            && req_end > prev_xfer_start;

        // Adaptive SSD-wear-aware alignment:
        // - OS RAM Page Cache already coalesces sequential HDD reads on `cold_store`,
        //   so never spend SSD TBW on 64 KiB alignment for small/sparse callbacks.
        // - NeverCache, TBW Hard, TBW Soft (70%), strict sequential streams, or requests
        //   overlapping recently hydrated ranges: exact 4 KiB NTFS cluster alignment.
        // - Random first reads in Normal TBW mode: configurable `random_align_bytes`.
        let align_size = if policy == CachePolicy::NeverCache
            || tbw_level != TbwLevel::Normal
            || overlaps_recent
            || (is_seq && streak >= 2)
        {
            CLUSTER_ALIGN_SIZE
        } else {
            self.random_align_bytes
        };

        let aligned_start = (req_offset / align_size) * align_size;
        let base_aligned_end = req_end
            .div_ceil(align_size)
            .saturating_mul(align_size)
            .min(file_size);
        let mut aligned_end = base_aligned_end;

        if is_seq && streak >= 2 && max_ra > 0 && !overlaps_recent {
            if req_len >= 16 * 1024 {
                // True sequential large-block stream: proportional + bounded read-ahead,
                // snapped down to a 64 KiB NTFS sparse boundary when crossing it with a
                // small tail so we never waste a second 64 KiB sparse unit.
                let streak_cap = match streak {
                    2 => (64 * 1024).min(max_ra),
                    3 => (128 * 1024).min(max_ra),
                    _ => max_ra,
                };
                let proportional = req_len.saturating_mul(2).min(streak_cap);
                let extra = (proportional / CLUSTER_ALIGN_SIZE) * CLUSTER_ALIGN_SIZE;
                let mut candidate_end = aligned_end.saturating_add(extra).min(file_size);
                let snapped_end = (candidate_end / SEQ_ALIGN_SIZE) * SEQ_ALIGN_SIZE;
                if snapped_end > base_aligned_end && candidate_end < file_size {
                    candidate_end = snapped_end;
                }
                if candidate_end > aligned_end {
                    aligned_end = candidate_end;
                    self.stats.seq_coalesced.fetch_add(1, Ordering::Relaxed);
                }
            } else if tbw_level == TbwLevel::Normal && streak >= 3 {
                // Small (<16 KiB) strict-contiguous stream in Normal TBW mode:
                // finish only the *current* 64 KiB NTFS sparse unit without straddling
                // into the next sparse unit (eliminates 64K+8K=72K 18x double-unit waste).
                let sparse_unit_end = base_aligned_end
                    .div_ceil(SEQ_ALIGN_SIZE)
                    .saturating_mul(SEQ_ALIGN_SIZE)
                    .min(file_size);
                if sparse_unit_end > aligned_end {
                    aligned_end = sparse_unit_end;
                    self.stats.seq_coalesced.fetch_add(1, Ordering::Relaxed);
                }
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
        let ra_bytes = aligned_end.saturating_sub(base_aligned_end);
        if pad_bytes > 0 {
            self.stats
                .align_pad_bytes
                .fetch_add(pad_bytes, Ordering::Relaxed);
        }
        if ra_bytes > 0 {
            self.stats
                .readahead_bytes
                .fetch_add(ra_bytes, Ordering::Relaxed);
        }
        if prev_xfer_end > prev_xfer_start {
            let ov_start = aligned_start.max(prev_xfer_start);
            let ov_end = aligned_end.min(prev_xfer_end);
            if ov_end > ov_start {
                self.stats
                    .overlap_retransfer_bytes
                    .fetch_add(ov_end - ov_start, Ordering::Relaxed);
            }
        }

        if let Some(entry) = guard.seq_map.get_mut(rel_path) {
            entry.last_req_end = req_end;
            entry.last_xfer_start = aligned_start;
            entry.last_xfer_end = aligned_end;
        }

        let flight_id = guard.next_flight_id;
        guard.next_flight_id += 1;
        guard
            .in_flight
            .push((flight_id, rel_path.to_string(), aligned_start, aligned_end));

        let final_len = aligned_end.saturating_sub(aligned_start);
        if final_len >= req_len && (aligned_start % align_size == 0) {
            self.stats.aligned_requests.fetch_add(1, Ordering::Relaxed);
        }
        (flight_id, aligned_start, final_len)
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

        let (flight_id, start, total_len) = self.plan_and_register_flight(
            &job.rel_path,
            job.required_offset,
            job.required_len,
            file_size,
        );

        // Record both file-level and 16 MiB region-level heat for S3-FIFO / partial dehydration
        self.access_tracker
            .record_fetch_range(&job.rel_path, start, total_len, file_size);

        let mut job_transferred = 0u64;
        let res = (|| -> Result<()> {
            crate::tc_debug!(
                "FETCH",
                "file={} req=({},{}) aligned=({},{})",
                job.rel_path,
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

    #[test]
    fn test_seq_map_bounded_and_adaptive_alignment() {
        let rules = crate::rules::RuleEngine::from_toml_str("[never_cache]\nextensions=[\"mkv\"]\n").unwrap();
        let eng = make_test_engine(rules, 0);

        // NeverCache random 4K read -> 4 KiB align, 0 read-ahead
        let (_, s, len) = eng.plan_and_register_flight("movie.mkv", 4096, 4096, 10 * 1024 * 1024);
        assert_eq!((s, len), (4096, 4096));

        // Normal random 4K read -> 16 KiB align
        let (_, s2, len2) = eng.plan_and_register_flight("data.pak", 4096, 4096, 10 * 1024 * 1024);
        assert_eq!((s2, len2), (0, 16 * 1024));

        // Stress seq_map beyond MAX_SEQ_ENTRIES -> must stay bounded
        for i in 0..(MAX_SEQ_ENTRIES + 500) {
            let name = format!("f_{}.bin", i);
            let (fid, _, _) = eng.plan_and_register_flight(&name, 0, 4096, 65536);
            let (lock, _) = &*eng.state;
            let mut g = lock.lock().unwrap();
            g.in_flight.retain(|(id, _, _, _)| *id != fid);
        }
        let (lock, _) = &*eng.state;
        assert!(lock.lock().unwrap().seq_map.len() <= MAX_SEQ_ENTRIES);
    }

    #[test]
    fn test_phase9_sparse_no_snowball_and_soft_tbw_4k() {
        let eng = make_test_engine(crate::rules::RuleEngine::empty(), 1000);
        let file_sz = 10 * 1024 * 1024;

        // 1. Sparse 4 KiB reads separated by 32 KiB must NOT snowball into 64K+8K=72K (18x)
        let mut total_planned = 0u64;
        for i in 0..8u64 {
            let off = i * 32 * 1024;
            let (fid, s, len) = eng.plan_and_register_flight("lol.wad", off, 4096, file_sz);
            assert!(len <= 16 * 1024, "sparse 4K read over-expanded to {}", len);
            assert_eq!(s, off);
            total_planned += len;
            let (lock, _) = &*eng.state;
            lock.lock().unwrap().in_flight.retain(|(id, _, _, _)| *id != fid);
        }
        assert_eq!(eng.stats.seq_coalesced.load(Ordering::Relaxed), 0);
        assert_eq!(total_planned, 8 * 16 * 1024);

        // 2. Strict contiguous 4 KiB stream (completed sequentially) must NEVER straddle into a second 64 KiB sparse unit (no 72K!)
        let (f1, s1, l1) = eng.plan_and_register_flight("seq4k.bin", 0, 4096, file_sz);
        {
            let (lock, _) = &*eng.state;
            lock.lock().unwrap().in_flight.retain(|(id, _, _, _)| *id != f1);
        }
        let (f2, s2, l2) = eng.plan_and_register_flight("seq4k.bin", 4096, 4096, file_sz);
        {
            let (lock, _) = &*eng.state;
            lock.lock().unwrap().in_flight.retain(|(id, _, _, _)| *id != f2);
        }
        let (f3, s3, l3) = eng.plan_and_register_flight("seq4k.bin", 8192, 4096, file_sz);
        {
            let (lock, _) = &*eng.state;
            lock.lock().unwrap().in_flight.retain(|(id, _, _, _)| *id != f3);
        }
        assert_eq!((s1, l1), (0, 16 * 1024));
        // Second 4K overlaps [0, 16K), so exact 4K with zero readahead
        assert_eq!((s2, l2), (4096, 4096));
        assert!(eng.stats.overlap_retransfer_bytes.load(Ordering::Relaxed) >= 4096);
        // Third 4K is outside previous [4K, 8K) and streak==3 -> finishes current 64K unit only (end == 64K, never 72K)
        assert_eq!(s3, 8192);
        assert_eq!(s3 + l3, 64 * 1024);

        // 3. Soft TBW (>= 70%) MUST drop alignment to 4 KiB even on Normal files
        eng.tbw.record_ssd_write(700);
        assert_eq!(eng.tbw.level(), TbwLevel::Soft);
        let (f4, s4, l4) = eng.plan_and_register_flight("soft.wad", 4096, 4096, file_sz);
        assert_eq!((s4, l4), (4096, 4096));
        let (lock, _) = &*eng.state;
        lock.lock().unwrap().in_flight.retain(|(id, _, _, _)| *id != f4);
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
}
