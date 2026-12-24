use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Mutex;

use crate::eviction::EvictionStats;
use crate::logging::unix_now_ms;
use crate::reconcile::ReconcileStats;

pub const TIMESERIES_CAPACITY: usize = 360; // 10s * 360 = 1 hour (~30 KB RAM)

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[repr(u8)]
pub enum ColdStoreHealth {
    Healthy = 0,
    Degraded = 1,
    Unreachable = 2,
}

impl ColdStoreHealth {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Healthy,
            1 => Self::Degraded,
            2 => Self::Unreachable,
            _ => Self::Healthy,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::Unreachable => "unreachable",
        }
    }
}

/// Passive check for Win32 error codes indicating missing/disconnected cold storage.
pub fn is_cold_store_disconnect_error(os_code: i32) -> bool {
    matches!(
        os_code,
        3      // ERROR_PATH_NOT_FOUND
        | 15   // ERROR_INVALID_DRIVE
        | 21   // ERROR_NOT_READY
        | 53   // ERROR_BAD_NETPATH
        | 55   // ERROR_DEV_NOT_EXIST
        | 1167 // ERROR_DEVICE_NOT_CONNECTED
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReconcileSummary {
    pub ts_ms: u64,
    pub dirs_added: u64,
    pub files_added: u64,
    pub files_updated: u64,
    pub files_deleted: u64,
    pub conflicts_preserved: u64,
    #[serde(default)]
    pub locked_skipped: u64,
    pub errors_skipped: u64,
}

impl ReconcileSummary {
    pub fn from_stats(st: &ReconcileStats) -> Self {
        Self {
            ts_ms: unix_now_ms(),
            dirs_added: st.dirs_added as u64,
            files_added: st.files_added as u64,
            files_updated: st.files_updated as u64,
            files_deleted: st.files_deleted as u64,
            conflicts_preserved: st.conflicts_preserved as u64,
            locked_skipped: st.locked_skipped as u64,
            errors_skipped: st.errors_skipped as u64,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvictionSummary {
    pub ts_ms: u64,
    pub triggered: bool,
    pub total_physical_before: u64,
    pub total_physical_after: u64,
    pub evicted_files: u64,
    pub region_evicted: u64,
    pub bytes_reclaimed: u64,
    #[serde(default)]
    pub active_boosts: u64,
}

impl EvictionSummary {
    pub fn from_stats(st: &EvictionStats) -> Self {
        Self {
            ts_ms: unix_now_ms(),
            triggered: st.triggered,
            total_physical_before: st.total_physical_before,
            total_physical_after: st.total_physical_after,
            evicted_files: st.evicted_files as u64,
            region_evicted: st.region_evicted as u64,
            bytes_reclaimed: st.bytes_reclaimed,
            active_boosts: st.active_boosts as u64,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimeSeriesPoint {
    pub ts_ms: u64,
    pub hydrated_delta_bytes: u64,
    #[serde(default)]
    pub req_bytes_delta: u64,
    #[serde(default)]
    pub req_count_delta: u64,
    pub interval_waf: f64,
    pub dirty_pending: usize,
    pub estimated_cache_bytes: u64,
    pub error_delta: u64,
}

struct TimeSeriesState {
    points: VecDeque<TimeSeriesPoint>,
    last_req_count: u64,
    last_req_bytes: u64,
    last_confirmed_spec_bytes: u64,
    last_xfer_bytes: u64,
    last_errors: u64,
}

/// Shared zero-disk-I/O runtime state exposed via local HTTP/JSON IPC.
pub struct RuntimeMetrics {
    pub started_at_ms: u64,
    cold_health: AtomicU8,
    last_cold_error: Mutex<Option<String>>,

    // Baseline + delta cache footprint (never walks SSD inside status/timeseries handlers).
    last_scanned_physical_bytes: AtomicU64,
    last_scan_ts_ms: AtomicU64,
    hydrated_at_last_scan: AtomicU64,

    // Single-flight action flags
    pub reconcile_running: AtomicBool,
    pub evict_running: AtomicBool,
    pub pending_reconcile: AtomicBool,
    pub pending_evict: AtomicBool,
    pub pending_reload_rules: AtomicBool,
    pub pending_shutdown: AtomicBool,
    pub pending_restart: AtomicBool,
    can_restart: AtomicBool,

    has_rules_file: AtomicBool,
    rules_reload_seq: AtomicU64,
    last_rules_reload_error: Mutex<Option<String>>,

    last_reconcile: Mutex<Option<ReconcileSummary>>,
    last_evict: Mutex<Option<EvictionSummary>>,
    ts: Mutex<TimeSeriesState>,
}

impl RuntimeMetrics {
    pub fn new() -> Self {
        Self {
            started_at_ms: unix_now_ms(),
            cold_health: AtomicU8::new(ColdStoreHealth::Healthy as u8),
            last_cold_error: Mutex::new(None),
            last_scanned_physical_bytes: AtomicU64::new(0),
            last_scan_ts_ms: AtomicU64::new(0),
            hydrated_at_last_scan: AtomicU64::new(0),
            reconcile_running: AtomicBool::new(false),
            evict_running: AtomicBool::new(false),
            pending_reconcile: AtomicBool::new(false),
            pending_evict: AtomicBool::new(false),
            pending_reload_rules: AtomicBool::new(false),
            pending_shutdown: AtomicBool::new(false),
            pending_restart: AtomicBool::new(false),
            can_restart: AtomicBool::new(false),
            has_rules_file: AtomicBool::new(false),
            rules_reload_seq: AtomicU64::new(0),
            last_rules_reload_error: Mutex::new(None),
            last_reconcile: Mutex::new(None),
            last_evict: Mutex::new(None),
            ts: Mutex::new(TimeSeriesState {
                points: VecDeque::with_capacity(TIMESERIES_CAPACITY),
                last_req_count: 0,
                last_req_bytes: 0,
                last_confirmed_spec_bytes: 0,
                last_xfer_bytes: 0,
                last_errors: 0,
            }),
        }
    }

    pub fn cold_health(&self) -> ColdStoreHealth {
        ColdStoreHealth::from_u8(self.cold_health.load(Ordering::Relaxed))
    }

    pub fn last_cold_error(&self) -> Option<String> {
        self.last_cold_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Passively record a cold-store I/O success (restores Healthy state).
    pub fn record_cold_io_ok(&self) {
        if self.cold_health.swap(ColdStoreHealth::Healthy as u8, Ordering::Relaxed)
            != ColdStoreHealth::Healthy as u8
        {
            *self
                .last_cold_error
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    /// Passively record a cold-store I/O error without ever probing the HDD.
    pub fn record_cold_io_err(&self, os_code: Option<i32>, msg: String) {
        let next = match os_code {
            Some(c) if is_cold_store_disconnect_error(c) => ColdStoreHealth::Unreachable,
            _ => ColdStoreHealth::Degraded,
        };
        self.cold_health.store(next as u8, Ordering::Relaxed);
        *self
            .last_cold_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(msg);
    }

    /// Record an exact SSD physical footprint baseline after an eviction scan.
    pub fn record_scan_baseline(&self, physical_bytes: u64, current_session_hydrated: u64) {
        self.last_scanned_physical_bytes
            .store(physical_bytes, Ordering::Relaxed);
        self.hydrated_at_last_scan
            .store(current_session_hydrated, Ordering::Relaxed);
        self.last_scan_ts_ms
            .store(unix_now_ms(), Ordering::Relaxed);
    }

    /// Restore a previously persisted scan baseline on startup (zero I/O scan cost).
    /// `hydrated_at_last_scan` resets to 0 for the new session so subsequent hydrations
    /// add cleanly on top of the restored baseline until the next natural scan.
    pub fn restore_scan_baseline(&self, physical_bytes: u64, ts_ms: u64) {
        self.last_scanned_physical_bytes
            .store(physical_bytes, Ordering::Relaxed);
        self.hydrated_at_last_scan.store(0, Ordering::Relaxed);
        self.last_scan_ts_ms.store(ts_ms, Ordering::Relaxed);
    }

    /// Zero-I/O estimate: `last_scanned + hydrated_since_scan`.
    pub fn estimated_physical_bytes(&self, current_session_hydrated: u64) -> u64 {
        let base = self.last_scanned_physical_bytes.load(Ordering::Relaxed);
        let at_scan = self.hydrated_at_last_scan.load(Ordering::Relaxed);
        let delta_hyd = current_session_hydrated.saturating_sub(at_scan);
        base.saturating_add(delta_hyd)
    }

    pub fn set_has_rules_file(&self, has: bool) {
        self.has_rules_file.store(has, Ordering::SeqCst);
    }

    pub fn has_rules_file(&self) -> bool {
        self.has_rules_file.load(Ordering::SeqCst)
    }

    pub fn record_rules_reload_ok(&self) {
        *self
            .last_rules_reload_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.rules_reload_seq.fetch_add(1, Ordering::SeqCst);
    }

    pub fn record_rules_reload_err(&self, msg: String) {
        *self
            .last_rules_reload_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(msg);
        self.rules_reload_seq.fetch_add(1, Ordering::SeqCst);
    }

    pub fn rules_reload_seq(&self) -> u64 {
        self.rules_reload_seq.load(Ordering::SeqCst)
    }

    pub fn last_rules_reload_error(&self) -> Option<String> {
        self.last_rules_reload_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn last_scan_ts_ms(&self) -> u64 {
        self.last_scan_ts_ms.load(Ordering::Relaxed)
    }

    pub fn set_last_reconcile(&self, summary: ReconcileSummary) {
        *self
            .last_reconcile
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(summary);
    }

    pub fn last_reconcile(&self) -> Option<ReconcileSummary> {
        self.last_reconcile
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_last_evict(&self, summary: EvictionSummary) {
        *self.last_evict.lock().unwrap_or_else(|e| e.into_inner()) = Some(summary);
    }

    pub fn last_evict(&self) -> Option<EvictionSummary> {
        self.last_evict
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Non-blocking single-flight trigger for reconcile. Returns `false` if already queued/running.
    pub fn trigger_reconcile(&self) -> bool {
        if self.reconcile_running.load(Ordering::SeqCst) {
            return false;
        }
        !self.pending_reconcile.swap(true, Ordering::SeqCst)
    }

    /// Non-blocking single-flight trigger for eviction. Returns `false` if already queued/running.
    pub fn trigger_evict(&self) -> bool {
        if self.evict_running.load(Ordering::SeqCst) {
            return false;
        }
        !self.pending_evict.swap(true, Ordering::SeqCst)
    }

    pub fn trigger_reload_rules(&self) {
        self.pending_reload_rules.store(true, Ordering::SeqCst);
    }

    pub fn trigger_shutdown(&self) {
        self.pending_shutdown.store(true, Ordering::SeqCst);
    }

    pub fn set_can_restart(&self, can: bool) {
        self.can_restart.store(can, Ordering::SeqCst);
    }

    pub fn can_restart(&self) -> bool {
        self.can_restart.load(Ordering::SeqCst)
    }

    /// Request a graceful engine restart (only accepted when hosted by a supervisor such as `tidecache-tray`).
    pub fn trigger_restart(&self) -> bool {
        if !self.can_restart.load(Ordering::SeqCst) {
            return false;
        }
        self.pending_restart.store(true, Ordering::SeqCst);
        self.pending_shutdown.store(true, Ordering::SeqCst);
        true
    }

    pub fn restart_requested(&self) -> bool {
        self.pending_restart.load(Ordering::SeqCst)
    }

    pub fn sample_timeseries(
        &self,
        total_req_count: u64,
        total_req_bytes: u64,
        total_confirmed_spec_bytes: u64,
        total_xfer_bytes: u64,
        total_errors: u64,
        dirty_pending: usize,
        estimated_cache_bytes: u64,
    ) {
        let mut st = self.ts.lock().unwrap_or_else(|e| e.into_inner());
        let d_count = total_req_count.saturating_sub(st.last_req_count);
        let d_req = total_req_bytes.saturating_sub(st.last_req_bytes);
        let d_confirmed = total_confirmed_spec_bytes.saturating_sub(st.last_confirmed_spec_bytes);
        let d_xfer = total_xfer_bytes.saturating_sub(st.last_xfer_bytes);
        let d_err = total_errors.saturating_sub(st.last_errors);
        st.last_req_count = total_req_count;
        st.last_req_bytes = total_req_bytes;
        st.last_confirmed_spec_bytes = total_confirmed_spec_bytes;
        st.last_xfer_bytes = total_xfer_bytes;
        st.last_errors = total_errors;

        let d_useful = d_req.saturating_add(d_confirmed);
        let waf = if d_useful > 0 && d_xfer > 0 {
            (d_xfer as f64 / d_useful as f64).max(1.0)
        } else {
            0.0
        };

        if st.points.len() >= TIMESERIES_CAPACITY {
            st.points.pop_front();
        }
        st.points.push_back(TimeSeriesPoint {
            ts_ms: unix_now_ms(),
            hydrated_delta_bytes: d_xfer,
            req_bytes_delta: d_req,
            req_count_delta: d_count,
            interval_waf: waf,
            dirty_pending,
            estimated_cache_bytes,
            error_delta: d_err,
        });
    }

    pub fn timeseries(&self, limit: usize) -> Vec<TimeSeriesPoint> {
        let st = self.ts.lock().unwrap_or_else(|e| e.into_inner());
        let take = limit.min(st.points.len());
        let start = st.points.len().saturating_sub(take);
        st.points.iter().skip(start).cloned().collect()
    }
}

/// Atomically persist the last scanned SSD physical footprint baseline (~30 bytes).
pub fn save_cache_baseline(path: &std::path::Path, physical_bytes: u64, ts_ms: u64) {
    let content = format!("bytes={}\nts_ms={}\n", physical_bytes, ts_ms);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, &content).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    } else {
        let _ = std::fs::write(path, content);
    }
}

/// Load a previously persisted SSD physical footprint baseline (if present and valid).
pub fn load_cache_baseline(path: &std::path::Path) -> Option<(u64, u64)> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut bytes = None;
    let mut ts_ms = None;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("bytes=") {
            bytes = v.trim().parse::<u64>().ok();
        } else if let Some(v) = line.strip_prefix("ts_ms=") {
            ts_ms = v.trim().parse::<u64>().ok();
        }
    }
    Some((bytes?, ts_ms?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_estimated_cache_footprint_zero_io() {
        let m = RuntimeMetrics::new();
        m.record_scan_baseline(10_000, 1_000);
        assert_eq!(m.estimated_physical_bytes(1_000), 10_000);
        assert_eq!(m.estimated_physical_bytes(3_500), 12_500);
        m.record_scan_baseline(8_000, 3_500);
        assert_eq!(m.estimated_physical_bytes(3_500), 8_000);
    }

    #[test]
    fn test_rules_reload_status_tracking() {
        let m = RuntimeMetrics::new();
        assert!(!m.has_rules_file());
        assert_eq!(m.rules_reload_seq(), 0);
        assert!(m.last_rules_reload_error().is_none());
        m.set_has_rules_file(true);
        assert!(m.has_rules_file());
        m.record_rules_reload_err("parse failed".into());
        assert_eq!(m.rules_reload_seq(), 1);
        assert_eq!(m.last_rules_reload_error().as_deref(), Some("parse failed"));
        m.record_rules_reload_ok();
        assert_eq!(m.rules_reload_seq(), 2);
        assert!(m.last_rules_reload_error().is_none());
    }

    #[test]
    fn test_passive_cold_store_health_transitions() {
        let m = RuntimeMetrics::new();
        assert_eq!(m.cold_health(), ColdStoreHealth::Healthy);
        m.record_cold_io_err(Some(3), "path not found".into());
        assert_eq!(m.cold_health(), ColdStoreHealth::Unreachable);
        m.record_cold_io_err(Some(32), "sharing violation".into());
        assert_eq!(m.cold_health(), ColdStoreHealth::Degraded);
        m.record_cold_io_ok();
        assert_eq!(m.cold_health(), ColdStoreHealth::Healthy);
        assert!(m.last_cold_error().is_none());
    }

    #[test]
    fn test_single_flight_and_timeseries_cap() {
        let m = RuntimeMetrics::new();
        assert!(m.trigger_reconcile());
        assert!(!m.trigger_reconcile());
        m.pending_reconcile.store(false, Ordering::SeqCst);
        m.reconcile_running.store(true, Ordering::SeqCst);
        assert!(!m.trigger_reconcile());
        m.reconcile_running.store(false, Ordering::SeqCst);
        assert!(m.trigger_reconcile());

        for i in 0..(TIMESERIES_CAPACITY + 20) {
            let v = (i as u64) * 100;
            m.sample_timeseries(i as u64, v, 0, v * 2, i as u64, 1, 4096);
        }
        let pts = m.timeseries(TIMESERIES_CAPACITY + 50);
        assert_eq!(pts.len(), TIMESERIES_CAPACITY);
        assert_eq!(pts.last().unwrap().hydrated_delta_bytes, 200);
        assert!((pts.last().unwrap().interval_waf - 2.0).abs() < 1e-6);
    }

    #[test]
    fn test_cache_baseline_persist_and_restore_zero_io() {
        let tmp = std::env::temp_dir().join(format!(
            "tidecache_cache_baseline_test_{}.state",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp);

        save_cache_baseline(&tmp, 12_345_678, 1_700_000_000_000);
        let (bytes, ts_ms) = load_cache_baseline(&tmp).expect("baseline should load");
        assert_eq!(bytes, 12_345_678);
        assert_eq!(ts_ms, 1_700_000_000_000);

        let m = RuntimeMetrics::new();
        m.restore_scan_baseline(bytes, ts_ms);
        assert_eq!(m.last_scan_ts_ms(), 1_700_000_000_000);
        assert_eq!(m.estimated_physical_bytes(0), 12_345_678);
        // New session hydration adds cleanly on top of restored baseline
        assert_eq!(m.estimated_physical_bytes(2048), 12_345_678 + 2048);

        let _ = std::fs::remove_file(&tmp);
    }
}
