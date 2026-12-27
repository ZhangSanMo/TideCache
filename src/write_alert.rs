use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_TRACKED_DIRS: usize = 256;
const MIN_ALERT_BYTES: u64 = 128 * 1024 * 1024; // 128 MiB floor
const COLD_START_ALERT_BYTES: u64 = 256 * 1024 * 1024; // 256 MiB when no baseline yet
const ANOMALY_MULTIPLIER: f64 = 3.0;
const BASELINE_EMA_ALPHA: f64 = 0.35;
const SAVE_INTERVAL: Duration = Duration::from_secs(30);

/// Public alert payload exposed via IPC status snapshot to Dashboard UI & Tray.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WriteAlertInfo {
    /// Monotonically increasing sequence number (increments only when a new alert opens).
    pub seq: u64,
    /// Relative directory inside the managed root (e.g. `WeGameApps\rail_apps` or `.`).
    pub dir: String,
    /// Bytes written to this directory in the current burst (since boot or last "Got it").
    pub current_bytes: u64,
    /// Historical daily average write bytes for this directory (0 if no prior day recorded).
    pub baseline_bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DirBaselineEntry {
    orig_dir: String,
    avg_daily_bytes: f64,
    sample_days: u32,
    last_day: String,
    today_bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedBaselines {
    #[serde(default)]
    dirs: HashMap<String, DirBaselineEntry>,
}

struct WriteAlertInner {
    baselines: HashMap<String, DirBaselineEntry>,
    /// Current-burst write bytes per normalized dir (in-memory; resets on "Got it" or reboot).
    burst_bytes: HashMap<String, u64>,
    /// Normalized dirs muted via "Don't remind again" (strictly in-memory for this boot only!).
    muted_dirs: HashSet<String>,
    active_alert: Option<WriteAlertInfo>,
    next_seq: u64,
    dirty_persist: bool,
    last_save: Instant,
}

/// Tracks per-directory write volume in Hot mode against historical daily baselines,
/// emitting a lightweight user alert when a directory's writes are much higher than usual.
///
/// User choices:
/// - `ack_dir` ("知道了"): dismisses the current alert and resets the burst counter.
/// - `mute_dir_for_boot` ("不再提示"): mutes that directory in memory only (resets after reboot).
pub struct WriteAlertTracker {
    state_file: Option<PathBuf>,
    min_alert_bytes: u64,
    cold_start_alert_bytes: u64,
    inner: Mutex<WriteAlertInner>,
}

pub fn default_write_alert_state_file() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("TideCache")
        .join("state")
        .join("dir_write_baseline.json")
}

/// Normalize a relative directory path to `\`-separated without leading/trailing separators.
pub fn clean_rel_dir(raw: &str) -> String {
    raw.trim()
        .replace('/', "\\")
        .trim_matches('\\')
        .to_string()
}

fn norm_dir_key(raw: &str) -> String {
    let cleaned = clean_rel_dir(raw);
    if cleaned.is_empty() || cleaned == "." {
        ".".to_string()
    } else {
        cleaned.to_ascii_lowercase()
    }
}

/// Map a relative file path to a human-readable parent directory key (up to 2 levels deep)
/// so writes under deep subtrees aggregate cleanly without fragmenting across hundreds of leaves.
pub fn alert_dir_for_rel_path(rel_file: &str) -> String {
    let cleaned = clean_rel_dir(rel_file);
    let Some((parent, _)) = cleaned.rsplit_once('\\') else {
        return ".".to_string();
    };
    let parts: Vec<&str> = parent.split('\\').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        ".".to_string()
    } else if parts.len() <= 2 {
        parts.join("\\")
    } else {
        format!("{}\\{}", parts[0], parts[1])
    }
}

fn current_day_key() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // Simple UTC day index (YYYY-MM-DD not strictly required for day rollover, but readable)
    let days = secs / 86_400;
    format!("day-{}", days)
}

impl WriteAlertTracker {
    pub fn new(state_file: Option<PathBuf>) -> Self {
        Self::with_thresholds(state_file, MIN_ALERT_BYTES, COLD_START_ALERT_BYTES)
    }

    pub fn with_thresholds(
        state_file: Option<PathBuf>,
        min_alert_bytes: u64,
        cold_start_alert_bytes: u64,
    ) -> Self {
        let mut baselines = HashMap::new();
        if let Some(ref path) = state_file {
            if let Ok(raw) = fs::read_to_string(path) {
                if let Ok(parsed) = serde_json::from_str::<PersistedBaselines>(&raw) {
                    baselines = parsed.dirs;
                }
            }
        }
        Self {
            state_file,
            min_alert_bytes,
            cold_start_alert_bytes,
            inner: Mutex::new(WriteAlertInner {
                baselines,
                burst_bytes: HashMap::new(),
                muted_dirs: HashSet::new(),
                active_alert: None,
                next_seq: 1,
                dirty_persist: false,
                last_save: Instant::now(),
            }),
        }
    }

    /// Record incremental write bytes observed in Hot mode for `rel_path`.
    pub fn record_hot_write(&self, rel_path: &str, delta_bytes: u64) {
        self.record_hot_write_on_day(rel_path, delta_bytes, &current_day_key());
    }

    fn record_hot_write_on_day(&self, rel_path: &str, delta_bytes: u64, day_key: &str) {
        if delta_bytes == 0 {
            return;
        }
        let orig_dir = alert_dir_for_rel_path(rel_path);
        let key = norm_dir_key(&orig_dir);

        let mut save_snapshot: Option<PersistedBaselines> = None;
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());

            // Evict lowest-volume entry if baseline map is at capacity for a brand-new dir.
            if !g.baselines.contains_key(&key) && g.baselines.len() >= MAX_TRACKED_DIRS {
                if let Some(victim) = g
                    .baselines
                    .iter()
                    .min_by_key(|(_, v)| v.today_bytes.max(v.avg_daily_bytes as u64))
                    .map(|(k, _)| k.clone())
                {
                    g.baselines.remove(&victim);
                    g.burst_bytes.remove(&victim);
                }
            }

            let entry = g.baselines.entry(key.clone()).or_insert_with(|| DirBaselineEntry {
                orig_dir: orig_dir.clone(),
                avg_daily_bytes: 0.0,
                sample_days: 0,
                last_day: day_key.to_string(),
                today_bytes: 0,
            });
            if entry.orig_dir.is_empty() {
                entry.orig_dir = orig_dir.clone();
            }
            if entry.last_day != day_key {
                if entry.today_bytes > 0 {
                    if entry.sample_days == 0 {
                        entry.avg_daily_bytes = entry.today_bytes as f64;
                    } else {
                        entry.avg_daily_bytes = BASELINE_EMA_ALPHA * (entry.today_bytes as f64)
                            + (1.0 - BASELINE_EMA_ALPHA) * entry.avg_daily_bytes;
                    }
                    entry.sample_days = entry.sample_days.saturating_add(1);
                }
                entry.today_bytes = 0;
                entry.last_day = day_key.to_string();
            }
            entry.today_bytes = entry.today_bytes.saturating_add(delta_bytes);
            let sample_days = entry.sample_days;
            let avg_daily_bytes = entry.avg_daily_bytes;
            let display_dir = entry.orig_dir.clone();
            g.dirty_persist = true;

            let burst = g.burst_bytes.entry(key.clone()).or_insert(0);
            *burst = burst.saturating_add(delta_bytes);
            let current_burst = *burst;

            if !g.muted_dirs.contains(&key) {
                let threshold = if sample_days >= 1 && avg_daily_bytes > 0.0 {
                    self.min_alert_bytes
                        .max((avg_daily_bytes * ANOMALY_MULTIPLIER) as u64)
                } else {
                    self.cold_start_alert_bytes
                };
                if current_burst >= threshold {
                    let baseline_u64 = if sample_days >= 1 {
                        avg_daily_bytes.round() as u64
                    } else {
                        0
                    };
                    let same_dir = g
                        .active_alert
                        .as_ref()
                        .map(|a| norm_dir_key(&a.dir) == key)
                        .unwrap_or(false);
                    if same_dir {
                        if let Some(ref mut alert) = g.active_alert {
                            alert.current_bytes = current_burst;
                            alert.baseline_bytes = baseline_u64;
                        }
                    } else {
                        let replace = g
                            .active_alert
                            .as_ref()
                            .map(|a| current_burst > a.current_bytes)
                            .unwrap_or(true);
                        if replace {
                            let seq = g.next_seq;
                            g.next_seq = g.next_seq.saturating_add(1);
                            g.active_alert = Some(WriteAlertInfo {
                                seq,
                                dir: display_dir,
                                current_bytes: current_burst,
                                baseline_bytes: baseline_u64,
                            });
                        }
                    }
                }
            }

            if self.state_file.is_some()
                && g.dirty_persist
                && g.last_save.elapsed() >= SAVE_INTERVAL
            {
                g.dirty_persist = false;
                g.last_save = Instant::now();
                save_snapshot = Some(PersistedBaselines {
                    dirs: g.baselines.clone(),
                });
            }
        }

        if let (Some(ref path), Some(snap)) = (&self.state_file, save_snapshot) {
            let _ = write_persisted(path, &snap);
        }
    }

    /// Return the currently active write anomaly alert, if any.
    pub fn active_alert(&self) -> Option<WriteAlertInfo> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_alert
            .clone()
    }

    /// User clicked "知道了" (Got it): dismisses the current alert and resets the burst counter.
    pub fn ack_dir(&self, dir: &str) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let target_key = if dir.trim().is_empty() {
            g.active_alert.as_ref().map(|a| norm_dir_key(&a.dir))
        } else {
            Some(norm_dir_key(dir))
        };
        let Some(key) = target_key else {
            return false;
        };
        g.burst_bytes.insert(key.clone(), 0);
        let dismissed = g
            .active_alert
            .as_ref()
            .map(|a| norm_dir_key(&a.dir) == key)
            .unwrap_or(false);
        if dismissed {
            g.active_alert = None;
        }
        dismissed
    }

    /// User clicked "不再提示" (Don't remind again for this boot):
    /// mutes this directory in memory only (NOT persisted across reboots).
    pub fn mute_dir_for_boot(&self, dir: &str) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let target_key = if dir.trim().is_empty() {
            g.active_alert.as_ref().map(|a| norm_dir_key(&a.dir))
        } else {
            Some(norm_dir_key(dir))
        };
        let Some(key) = target_key else {
            return false;
        };
        g.muted_dirs.insert(key.clone());
        g.burst_bytes.insert(key.clone(), 0);
        if g.active_alert
            .as_ref()
            .map(|a| norm_dir_key(&a.dir) == key)
            .unwrap_or(false)
        {
            g.active_alert = None;
        }
        true
    }

    /// Persist historical baselines on clean shutdown (muted_dirs are NEVER persisted).
    pub fn flush_persist(&self) {
        let Some(ref path) = self.state_file else {
            return;
        };
        let snap = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !g.dirty_persist {
                return;
            }
            g.dirty_persist = false;
            g.last_save = Instant::now();
            PersistedBaselines {
                dirs: g.baselines.clone(),
            }
        };
        let _ = write_persisted(path, &snap);
    }
}

fn write_persisted(path: &Path, snap: &PersistedBaselines) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(snap).unwrap_or_default();
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json)?;
    let _ = fs::rename(&tmp, path).or_else(|_| fs::copy(&tmp, path).map(|_| ()));
    let _ = fs::remove_file(&tmp);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_alert_dir_extraction() {
        assert_eq!(alert_dir_for_rel_path("rootfile.bin"), ".");
        assert_eq!(alert_dir_for_rel_path("Logs\\app.log"), "Logs");
        assert_eq!(
            alert_dir_for_rel_path("WeGameApps\\rail_apps\\LOL\\Game\\patch.pak"),
            "WeGameApps\\rail_apps"
        );
    }

    #[test]
    fn test_cold_start_and_ack_and_boot_only_mute() {
        let tmp = std::env::temp_dir().join(format!(
            "tidecache_write_alert_test_{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp);

        let min_b = 10 * 1024 * 1024; // 10 MiB
        let cold_b = 20 * 1024 * 1024; // 20 MiB
        let tracker = WriteAlertTracker::with_thresholds(Some(tmp.clone()), min_b, cold_b);

        // Below cold-start threshold -> no alert
        tracker.record_hot_write_on_day("Steam\\downloading\\a.tmp", 15 * 1024 * 1024, "day-1");
        assert!(tracker.active_alert().is_none());

        // Crosses 20 MiB -> alert fires
        tracker.record_hot_write_on_day("Steam\\downloading\\b.tmp", 6 * 1024 * 1024, "day-1");
        let a1 = tracker.active_alert().expect("alert should trigger");
        assert_eq!(a1.dir, "Steam\\downloading");
        assert_eq!(a1.seq, 1);
        assert_eq!(a1.baseline_bytes, 0);

        // "知道了" dismisses and resets burst; another 21 MiB triggers seq=2
        assert!(tracker.ack_dir(&a1.dir));
        assert!(tracker.active_alert().is_none());
        tracker.record_hot_write_on_day("Steam\\downloading\\c.tmp", 21 * 1024 * 1024, "day-1");
        let a2 = tracker.active_alert().expect("alert should re-trigger after ack");
        assert_eq!(a2.seq, 2);

        // "不再提示" mutes for this boot even under huge writes
        assert!(tracker.mute_dir_for_boot(&a2.dir));
        assert!(tracker.active_alert().is_none());
        tracker.record_hot_write_on_day("Steam\\downloading\\d.tmp", 200 * 1024 * 1024, "day-1");
        assert!(tracker.active_alert().is_none());

        // Persist and reload (simulating next reboot): mute MUST NOT persist!
        tracker.flush_persist();
        let reloaded = WriteAlertTracker::with_thresholds(Some(tmp.clone()), min_b, cold_b);
        // Day 2 rolls Day 1's total into baseline (~242 MiB); 3x = ~726 MiB
        reloaded.record_hot_write_on_day("Steam\\downloading\\e.tmp", 300 * 1024 * 1024, "day-2");
        assert!(
            reloaded.active_alert().is_none(),
            "below 3x historical baseline should not alert"
        );
        reloaded.record_hot_write_on_day("Steam\\downloading\\f.tmp", 500 * 1024 * 1024, "day-2");
        let a3 = reloaded
            .active_alert()
            .expect("above 3x baseline after reboot should alert again");
        assert!(a3.baseline_bytes > 0);

        let _ = fs::remove_file(&tmp);
    }
}
