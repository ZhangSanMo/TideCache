use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(not(windows))]
use std::time::{SystemTime, UNIX_EPOCH};

/// Multi-stage SSD TBW protection level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TbwLevel {
    /// Below soft threshold (< 70% of daily limit, or unlimited).
    Normal,
    /// Soft threshold reached (70%..100%): shrink read-ahead cap and double min residency.
    Soft,
    /// Hard daily budget reached (>= 100%): disable read-ahead, drop alignment to 4 KiB,
    /// and freeze non-emergency eviction churn.
    Hard,
}

impl TbwLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            TbwLevel::Normal => "normal",
            TbwLevel::Soft => "soft",
            TbwLevel::Hard => "hard",
        }
    }
}

/// Tracks daily cumulative SSD hydration writes and enforces a multi-stage TBW budget.
/// - Soft limit (70%): halves/shrinks sequential read-ahead and doubles min residency.
/// - Hard limit (100%): disables read-ahead, drops alignment to 4 KiB cluster size,
///   and freezes non-emergency eviction while keeping foreground demand reads functional.
pub struct TbwBudget {
    daily_limit_bytes: u64,
    soft_limit_bytes: u64,
    day_key: AtomicU64,
    today_bytes: AtomicU64,
    session_bytes: AtomicU64,
    soft_logged: AtomicBool,
    exceeded_logged: AtomicBool,
    state_file: Option<PathBuf>,
    persist_lock: Mutex<()>,
    day_provider: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl TbwBudget {
    pub fn new(daily_limit_bytes: u64, state_file: Option<PathBuf>) -> Self {
        Self::with_day_provider(daily_limit_bytes, state_file, Arc::new(current_local_day))
    }

    pub fn with_day_provider(
        daily_limit_bytes: u64,
        state_file: Option<PathBuf>,
        day_provider: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Self {
        let today = day_provider();
        let mut initial_bytes = 0u64;

        if let Some(ref p) = state_file {
            if let Some((saved_day, saved_bytes)) = load_state(p) {
                if saved_day == today {
                    initial_bytes = saved_bytes;
                }
            }
        }

        let soft_limit_bytes = daily_limit_bytes.saturating_mul(70) / 100;
        let already_hard = daily_limit_bytes > 0 && initial_bytes >= daily_limit_bytes;
        let already_soft = !already_hard && soft_limit_bytes > 0 && initial_bytes >= soft_limit_bytes;

        Self {
            daily_limit_bytes,
            soft_limit_bytes,
            day_key: AtomicU64::new(today),
            today_bytes: AtomicU64::new(initial_bytes),
            session_bytes: AtomicU64::new(0),
            soft_logged: AtomicBool::new(already_soft || already_hard),
            exceeded_logged: AtomicBool::new(already_hard),
            state_file,
            persist_lock: Mutex::new(()),
            day_provider,
        }
    }

    pub fn record_ssd_write(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        self.session_bytes.fetch_add(bytes, Ordering::Relaxed);

        let today = (self.day_provider)();
        let prev_day = self.day_key.load(Ordering::Relaxed);
        if today != prev_day {
            if self
                .day_key
                .compare_exchange(prev_day, today, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                self.today_bytes.store(0, Ordering::SeqCst);
                self.soft_logged.store(false, Ordering::SeqCst);
                self.exceeded_logged.store(false, Ordering::SeqCst);
            }
        }

        let new_total = self.today_bytes.fetch_add(bytes, Ordering::Relaxed) + bytes;
        if self.daily_limit_bytes > 0 {
            if new_total >= self.daily_limit_bytes {
                if !self.exceeded_logged.swap(true, Ordering::SeqCst) {
                    crate::tc_warn!(
                        "TBW",
                        "HARD limit reached ({:.2} MiB / {:.2} MiB): disabling read-ahead, dropping to 4 KiB align, freezing routine eviction",
                        new_total as f64 / (1024.0 * 1024.0),
                        self.daily_limit_bytes as f64 / (1024.0 * 1024.0),
                    );
                    self.persist();
                }
            } else if self.soft_limit_bytes > 0 && new_total >= self.soft_limit_bytes {
                if !self.soft_logged.swap(true, Ordering::SeqCst) {
                    crate::tc_warn!(
                        "TBW",
                        "SOFT 70% limit reached ({:.2} MiB / {:.2} MiB): shrinking read-ahead to 64 KiB and doubling min residency",
                        new_total as f64 / (1024.0 * 1024.0),
                        self.daily_limit_bytes as f64 / (1024.0 * 1024.0),
                    );
                    self.persist();
                }
            }
        }
    }

    pub fn level(&self) -> TbwLevel {
        if self.daily_limit_bytes == 0 {
            return TbwLevel::Normal;
        }
        let today = (self.day_provider)();
        if today != self.day_key.load(Ordering::Relaxed) {
            return TbwLevel::Normal;
        }
        let written = self.today_bytes.load(Ordering::Relaxed);
        if written >= self.daily_limit_bytes {
            TbwLevel::Hard
        } else if self.soft_limit_bytes > 0 && written >= self.soft_limit_bytes {
            TbwLevel::Soft
        } else {
            TbwLevel::Normal
        }
    }

    pub fn is_budget_exceeded(&self) -> bool {
        self.level() == TbwLevel::Hard
    }

    pub fn today_written(&self) -> u64 {
        let today = (self.day_provider)();
        if today != self.day_key.load(Ordering::Relaxed) {
            return 0;
        }
        self.today_bytes.load(Ordering::Relaxed)
    }

    pub fn session_written(&self) -> u64 {
        self.session_bytes.load(Ordering::Relaxed)
    }

    pub fn daily_limit(&self) -> u64 {
        self.daily_limit_bytes
    }

    pub fn persist(&self) {
        if let Some(ref p) = self.state_file {
            let _guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
            let day = self.day_key.load(Ordering::Relaxed);
            let bytes = self.today_bytes.load(Ordering::Relaxed);
            let content = format!("day={}\nbytes={}\n", day, bytes);
            if let Some(parent) = p.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let tmp = p.with_extension("tmp");
            if fs::write(&tmp, &content).is_ok() {
                let _ = fs::rename(&tmp, p);
            } else {
                let _ = fs::write(p, content);
            }
        }
    }
}

#[cfg(windows)]
fn current_local_day() -> u64 {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    let st = unsafe { GetLocalTime() };
    (st.wYear as u64) * 10_000 + (st.wMonth as u64) * 100 + (st.wDay as u64)
}

#[cfg(not(windows))]
fn current_local_day() -> u64 {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tbw_soft_hard_and_30_day_midnight_rollover() {
        let fake_day = Arc::new(AtomicU64::new(20_000));
        let day_clone = Arc::clone(&fake_day);
        let budget = TbwBudget::with_day_provider(
            1000,
            None,
            Arc::new(move || day_clone.load(Ordering::SeqCst)),
        );

        assert_eq!(budget.level(), TbwLevel::Normal);
        budget.record_ssd_write(699);
        assert_eq!(budget.level(), TbwLevel::Normal);
        budget.record_ssd_write(1);
        assert_eq!(budget.level(), TbwLevel::Soft);
        budget.record_ssd_write(300);
        assert_eq!(budget.level(), TbwLevel::Hard);
        assert!(budget.is_budget_exceeded());
        assert_eq!(budget.today_written(), 1000);

        // Simulate 30 consecutive UTC midnight rollovers in <1ms (zero disk wear!)
        for d in 1..=30u64 {
            fake_day.store(20_000 + d, Ordering::SeqCst);
            assert_eq!(budget.level(), TbwLevel::Normal);
            assert_eq!(budget.today_written(), 0);
            budget.record_ssd_write(1000);
            assert_eq!(budget.level(), TbwLevel::Hard);
        }
        assert_eq!(budget.session_written(), 31_000);
    }

    #[test]
    fn test_tbw_persists_and_restores_same_day_across_restart() {
        let tmp = std::env::temp_dir().join(format!(
            "tidecache_tbw_persist_test_{}.state",
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp);

        let fake_day = Arc::new(AtomicU64::new(20_500));
        {
            let d = Arc::clone(&fake_day);
            let b1 = TbwBudget::with_day_provider(
                1000,
                Some(tmp.clone()),
                Arc::new(move || d.load(Ordering::SeqCst)),
            );
            b1.record_ssd_write(750);
            assert_eq!(b1.level(), TbwLevel::Soft);
            b1.persist();
        }

        // Same day restart restores today_bytes and soft level immediately
        {
            let d = Arc::clone(&fake_day);
            let b2 = TbwBudget::with_day_provider(
                1000,
                Some(tmp.clone()),
                Arc::new(move || d.load(Ordering::SeqCst)),
            );
            assert_eq!(b2.today_written(), 750);
            assert_eq!(b2.session_written(), 0);
            assert_eq!(b2.level(), TbwLevel::Soft);
            assert!(b2.soft_logged.load(Ordering::Relaxed));
        }

        // Next day restart resets cleanly to 0
        fake_day.store(20_501, Ordering::SeqCst);
        {
            let d = Arc::clone(&fake_day);
            let b3 = TbwBudget::with_day_provider(
                1000,
                Some(tmp.clone()),
                Arc::new(move || d.load(Ordering::SeqCst)),
            );
            assert_eq!(b3.today_written(), 0);
            assert_eq!(b3.level(), TbwLevel::Normal);
        }

        let _ = fs::remove_file(&tmp);
    }
}
