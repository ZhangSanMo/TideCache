use anyhow::{Context, Result};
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
use crate::rules::{CachePolicy, RuleEngine};
use crate::tbw::TbwBudget;

pub const ALIGN_SIZE: u64 = 64 * 1024; // 64 KiB HDD-friendly alignment
pub const MAX_READAHEAD_BYTES: u64 = 1024 * 1024; // 1 MiB TBW-safe hard cap
const TRANSFER_CHUNK_SIZE: usize = 512 * 1024; // 512 KiB per CfExecute call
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
}

#[derive(Default)]
struct SeqTracker {
    last_end: u64,
    streak: u32,
}

#[derive(Default)]
pub struct FetchStats {
    pub total_requests: AtomicU64,
    pub aligned_requests: AtomicU64,
    pub seq_coalesced: AtomicU64,
    pub bytes_transferred: AtomicU64,
    pub errors: AtomicU64,
    pub cancellations: AtomicU64,
}

impl FetchStats {
    pub fn summary(&self) -> String {
        format!(
            "requests={} aligned={} seq_coalesced={} bytes={} errors={} cancels={}",
            self.total_requests.load(Ordering::Relaxed),
            self.aligned_requests.load(Ordering::Relaxed),
            self.seq_coalesced.load(Ordering::Relaxed),
            self.bytes_transferred.load(Ordering::Relaxed),
            self.errors.load(Ordering::Relaxed),
            self.cancellations.load(Ordering::Relaxed),
        )
    }
}

struct SharedState {
    queue: VecDeque<FetchJob>,
    shutting_down: bool,
    seq_map: HashMap<String, SeqTracker>,
    in_flight: HashSet<(String, u64, u64)>,
}

pub struct FetchEngine {
    cold_store: PathBuf,
    verbose: bool,
    state: Arc<(Mutex<SharedState>, Condvar)>,
    stats: Arc<FetchStats>,
    access_tracker: Arc<AccessTracker>,
    rules: Arc<RuleEngine>,
    tbw: Arc<TbwBudget>,
    workers: Mutex<Vec<JoinHandle<()>>>,
    stopped: AtomicBool,
}

impl FetchEngine {
    pub fn new(
        cold_store: PathBuf,
        num_workers: usize,
        access_tracker: Arc<AccessTracker>,
        rules: Arc<RuleEngine>,
        tbw: Arc<TbwBudget>,
        verbose: bool,
    ) -> Arc<Self> {
        let num_workers = num_workers.clamp(1, 8);
        let state = Arc::new((
            Mutex::new(SharedState {
                queue: VecDeque::new(),
                shutting_down: false,
                seq_map: HashMap::new(),
                in_flight: HashSet::new(),
            }),
            Condvar::new(),
        ));
        let stats = Arc::new(FetchStats::default());

        let engine = Arc::new(Self {
            cold_store,
            verbose,
            state,
            stats,
            access_tracker,
            rules,
            tbw,
            workers: Mutex::new(Vec::with_capacity(num_workers)),
            stopped: AtomicBool::new(false),
        });

        let mut handles = engine.workers.lock().unwrap();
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

    pub fn stats(&self) -> &FetchStats {
        &self.stats
    }

    pub fn submit(&self, job: FetchJob) -> bool {
        let (lock, cv) = &*self.state;
        let mut guard = lock.lock().unwrap();
        if guard.shutting_down {
            return false;
        }
        guard.queue.push_back(job);
        cv.notify_one();
        true
    }

    /// Cancel queued FETCH_DATA jobs matching exact (TransferKey, offset, len) range.
    /// Note: RequestKey is 0 for FETCH_DATA on Windows 10, so never match by RequestKey.
    pub fn cancel_range(&self, transfer_key: i64, cancel_offset: u64, cancel_len: u64) {
        let cancel_end = cancel_offset.saturating_add(cancel_len);
        let (lock, _) = &*self.state;
        let mut guard = lock.lock().unwrap();
        guard.queue.retain(|j| {
            let job_end = j.required_offset.saturating_add(j.required_len);
            !(j.transfer_key == transfer_key
                && j.required_offset >= cancel_offset
                && job_end <= cancel_end)
        });
        self.stats.cancellations.fetch_add(1, Ordering::Relaxed);
    }

    /// Stop accepting new jobs and wait for all queued/in-flight transfers to complete.
    pub fn shutdown(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        {
            let (lock, cv) = &*self.state;
            let mut guard = lock.lock().unwrap();
            guard.shutting_down = true;
            cv.notify_all();
        }
        let handles: Vec<JoinHandle<()>> = {
            let mut w = self.workers.lock().unwrap();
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
        let mut handle_cache: HashMap<String, (File, u64, Instant)> = HashMap::new();

        loop {
            let job = {
                let mut guard = lock.lock().unwrap();
                while guard.queue.is_empty() && !guard.shutting_down {
                    guard = cv.wait(guard).unwrap();
                }
                match guard.queue.pop_front() {
                    Some(j) => j,
                    None => return, // shutting_down and queue drained
                }
            };

            self.stats.total_requests.fetch_add(1, Ordering::Relaxed);
            if let Err(err) = self.execute_fetch(&job, &mut transfer_buf, &mut handle_cache) {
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
                eprintln!(
                    "[TideCache][FETCH_ENGINE][ERROR] {} offset={} len={}: {err:#}",
                    job.rel_path, job.required_offset, job.required_len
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

    fn plan_aligned_range(&self, rel_path: &str, req_offset: u64, req_len: u64, file_size: u64) -> (u64, u64) {
        if file_size == 0 || req_offset >= file_size {
            return (req_offset, req_len);
        }

        // Align down to 64 KiB boundary; align end up to 64 KiB (clamped to EOF)
        let aligned_start = (req_offset / ALIGN_SIZE) * ALIGN_SIZE;
        let req_end = req_offset.saturating_add(req_len).min(file_size);
        let mut aligned_end = req_end.div_ceil(ALIGN_SIZE).saturating_mul(ALIGN_SIZE).min(file_size);

        // Sequential stream detection with TBW-safe 1 MiB readahead cap.
        // Disabled for NeverCache files or once daily TBW write budget is exceeded.
        let suppress_readahead =
            self.rules.evaluate(rel_path) == CachePolicy::NeverCache || self.tbw.is_budget_exceeded();

        let (lock, _) = &*self.state;
        let mut guard = lock.lock().unwrap();
        let entry = guard.seq_map.entry(rel_path.to_string()).or_default();
        let is_seq = req_offset >= entry.last_end.saturating_sub(ALIGN_SIZE)
            && req_offset <= entry.last_end.saturating_add(ALIGN_SIZE);

        if is_seq && !suppress_readahead {
            entry.streak = entry.streak.saturating_add(1);
            if entry.streak >= 2 {
                let extra = match entry.streak {
                    2 => 256 * 1024,
                    3 => 512 * 1024,
                    _ => MAX_READAHEAD_BYTES,
                };
                let max_end = aligned_start
                    .saturating_add(req_len.max(ALIGN_SIZE))
                    .saturating_add(extra)
                    .min(aligned_start.saturating_add(MAX_READAHEAD_BYTES + req_len))
                    .min(file_size);
                // Keep extra readahead strictly capped at MAX_READAHEAD_BYTES above aligned_end
                let capped_end = aligned_end
                    .saturating_add(extra.min(MAX_READAHEAD_BYTES))
                    .min(max_end)
                    .min(file_size);
                if capped_end > aligned_end {
                    aligned_end = capped_end;
                    self.stats.seq_coalesced.fetch_add(1, Ordering::Relaxed);
                }
            }
        } else {
            entry.streak = 1;
        }
        entry.last_end = aligned_end;

        let final_len = aligned_end.saturating_sub(aligned_start);
        if final_len >= req_len && (aligned_start % ALIGN_SIZE == 0) {
            self.stats.aligned_requests.fetch_add(1, Ordering::Relaxed);
        }
        (aligned_start, final_len)
    }

    fn execute_fetch(
        &self,
        job: &FetchJob,
        transfer_buf: &mut [u8],
        handle_cache: &mut HashMap<String, (File, u64, Instant)>,
    ) -> Result<()> {
        self.access_tracker.record_fetch(&job.rel_path);
        let source_path = self.cold_store.join(&job.rel_path);
        let now = Instant::now();
        let req_end = job.required_offset.saturating_add(job.required_len);

        let needs_open = match handle_cache.get(&job.rel_path) {
            Some((_, sz, opened_at)) => {
                now.duration_since(*opened_at) > Duration::from_secs(2) || req_end > *sz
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
            handle_cache.insert(job.rel_path.clone(), (f, sz, now));
        }
        let (file, file_size, _) = handle_cache.get_mut(&job.rel_path).unwrap();
        let file_size = *file_size;

        let (start, total_len) = self.plan_aligned_range(
            &job.rel_path,
            job.required_offset,
            job.required_len,
            file_size,
        );

        let key = (job.rel_path.clone(), start, total_len);
        {
            let (lock, _) = &*self.state;
            let mut guard = lock.lock().unwrap();
            guard.in_flight.insert(key.clone());
        }

        let res = (|| -> Result<()> {
            if self.verbose {
                eprintln!(
                    "[TideCache][FETCH] file={} req=({},{}) aligned=({},{})",
                    job.rel_path, job.required_offset, job.required_len, start, total_len
                );
            }

            file.seek(SeekFrom::Start(start))?;
            let mut remaining = total_len;
            let mut current_offset = start;

            while remaining > 0 {
                let to_read = (remaining as usize).min(transfer_buf.len());
                let mut filled = 0usize;
                while filled < to_read {
                    let n = file.read(&mut transfer_buf[filled..to_read])?;
                    if n == 0 {
                        break;
                    }
                    filled += n;
                }
                if filled == 0 {
                    anyhow::bail!(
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
                current_offset += filled as u64;
                remaining -= filled as u64;
            }
            Ok(())
        })();

        {
            let (lock, _) = &*self.state;
            let mut guard = lock.lock().unwrap();
            guard.in_flight.remove(&key);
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
