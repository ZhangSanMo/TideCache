use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(not(windows))]
use std::time::{SystemTime, UNIX_EPOCH};

/// Lightweight atomic session & daily SSD hydration write counter (ADR-0002).
/// Provides visibility into SSD write volume without throttling or freezing eviction.
pub struct TbwCounter {
    day_key: AtomicU64,
    today_bytes: AtomicU64,
    session_bytes: AtomicU64,
    state_file: Option<PathBuf>,
    persist_lock: Mutex<()>,
    day_provider: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl TbwCounter {
    pub fn new(state_file: Option<PathBuf>) -> Self {
        Self::with_day_provider(state_file, Arc::new(current_local_day))
    }

    pub fn with_day_provider(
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

        Self {
            day_key: AtomicU64::new(today),
            today_bytes: AtomicU64::new(initial_bytes),
            session_bytes: AtomicU64::new(0),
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
        if today != prev_day
            && self
                .day_key
                .compare_exchange(prev_day, today, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
        {
            self.today_bytes.store(0, Ordering::SeqCst);
        }

        self.today_bytes.fetch_add(bytes, Ordering::Relaxed);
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
    fn test_tbw_counter_midnight_rollover() {
        let fake_day = Arc::new(AtomicU64::new(20_000));
        let day_clone = Arc::clone(&fake_day);
        let counter = TbwCounter::with_day_provider(
            None,
            Arc::new(move || day_clone.load(Ordering::SeqCst)),
        );

        counter.record_ssd_write(700);
        counter.record_ssd_write(300);
        assert_eq!(counter.today_written(), 1000);
        assert_eq!(counter.session_written(), 1000);

        for d in 1..=30u64 {
            fake_day.store(20_000 + d, Ordering::SeqCst);
            assert_eq!(counter.today_written(), 0);
            counter.record_ssd_write(1000);
            assert_eq!(counter.today_written(), 1000);
        }
        assert_eq!(counter.session_written(), 31_000);
    }

    #[test]
    fn test_tbw_counter_persists_and_restores_same_day() {
        let tmp = std::env::temp_dir().join(format!(
            "tidecache_tbw_persist_test_{}.state",
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp);

        let fake_day = Arc::new(AtomicU64::new(20_500));
        {
            let d = Arc::clone(&fake_day);
            let c1 = TbwCounter::with_day_provider(
                Some(tmp.clone()),
                Arc::new(move || d.load(Ordering::SeqCst)),
            );
            c1.record_ssd_write(750);
            c1.persist();
        }

        {
            let d = Arc::clone(&fake_day);
            let c2 = TbwCounter::with_day_provider(
                Some(tmp.clone()),
                Arc::new(move || d.load(Ordering::SeqCst)),
            );
            assert_eq!(c2.today_written(), 750);
            assert_eq!(c2.session_written(), 0);
        }

        fake_day.store(20_501, Ordering::SeqCst);
        {
            let d = Arc::clone(&fake_day);
            let c3 = TbwCounter::with_day_provider(
                Some(tmp.clone()),
                Arc::new(move || d.load(Ordering::SeqCst)),
            );
            assert_eq!(c3.today_written(), 0);
        }

        let _ = fs::remove_file(&tmp);
    }
}
