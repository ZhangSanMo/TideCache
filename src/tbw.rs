use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Tracks daily cumulative SSD hydration writes and enforces a TBW budget.
/// When `daily_limit_bytes > 0` and today's writes reach the limit, FetchEngine
/// automatically disables sequential read-ahead amplification while keeping
/// foreground demand reads functional.
pub struct TbwBudget {
    daily_limit_bytes: u64,
    day_key: AtomicU64,
    today_bytes: AtomicU64,
    exceeded_logged: AtomicBool,
    state_file: Option<PathBuf>,
    persist_lock: Mutex<()>,
}

impl TbwBudget {
    pub fn new(daily_limit_bytes: u64, state_file: Option<PathBuf>) -> Self {
        let today = current_utc_day();
        let mut initial_bytes = 0u64;

        if let Some(ref p) = state_file {
            if let Some((saved_day, saved_bytes)) = load_state(p) {
                if saved_day == today {
                    initial_bytes = saved_bytes;
                }
            }
        }

        Self {
            daily_limit_bytes,
            day_key: AtomicU64::new(today),
            today_bytes: AtomicU64::new(initial_bytes),
            exceeded_logged: AtomicBool::new(false),
            state_file,
            persist_lock: Mutex::new(()),
        }
    }

    pub fn record_ssd_write(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let today = current_utc_day();
        let prev_day = self.day_key.load(Ordering::Relaxed);
        if today != prev_day {
            if self
                .day_key
                .compare_exchange(prev_day, today, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                self.today_bytes.store(0, Ordering::SeqCst);
                self.exceeded_logged.store(false, Ordering::SeqCst);
            }
        }

        let new_total = self.today_bytes.fetch_add(bytes, Ordering::Relaxed) + bytes;
        if self.daily_limit_bytes > 0 && new_total >= self.daily_limit_bytes {
            if !self.exceeded_logged.swap(true, Ordering::SeqCst) {
                eprintln!(
                    "[TideCache][TBW] Daily SSD write budget reached ({:.2} MiB / {:.2} MiB): disabling sequential read-ahead",
                    new_total as f64 / (1024.0 * 1024.0),
                    self.daily_limit_bytes as f64 / (1024.0 * 1024.0),
                );
                self.persist();
            }
        }
    }

    pub fn is_budget_exceeded(&self) -> bool {
        if self.daily_limit_bytes == 0 {
            return false;
        }
        let today = current_utc_day();
        if today != self.day_key.load(Ordering::Relaxed) {
            return false;
        }
        self.today_bytes.load(Ordering::Relaxed) >= self.daily_limit_bytes
    }

    pub fn today_written(&self) -> u64 {
        self.today_bytes.load(Ordering::Relaxed)
    }

    pub fn daily_limit(&self) -> u64 {
        self.daily_limit_bytes
    }

    pub fn persist(&self) {
        if let Some(ref p) = self.state_file {
            let _guard = self.persist_lock.lock().unwrap();
            let day = self.day_key.load(Ordering::Relaxed);
            let bytes = self.today_bytes.load(Ordering::Relaxed);
            let content = format!("day={}\nbytes={}\n", day, bytes);
            if let Some(parent) = p.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(p, content);
        }
    }
}

fn current_utc_day() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0)
}

fn load_state(path: &Path) -> Option<(u64, u64)> {
    let text = fs::read_to_string(path).ok()?;
    let mut day = None;
    let mut bytes = None;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("day=") {
            day = v.trim().parse::<u64>().ok();
        } else if let Some(v) = line.strip_prefix("bytes=") {
            bytes = v.trim().parse::<u64>().ok();
        }
    }
    Some((day?, bytes?))
}
