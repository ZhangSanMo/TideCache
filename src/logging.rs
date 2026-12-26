use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_RING_CAPACITY: usize = 1000;
pub const DEFAULT_MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
pub const DEFAULT_MAX_FILES: usize = 3;
pub const DEFAULT_DEDUP_WINDOW: Duration = Duration::from_secs(10);
pub const DEFAULT_BATCH_INTERVAL: Duration = Duration::from_secs(3);
pub const DEFAULT_EVENTS_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub const DEFAULT_EVENTS_MAX_FILES: usize = 2;
const MAX_DEDUP_KEYS: usize = 256;

static GLOBAL_EVENTS: OnceLock<Mutex<EventLog>> = OnceLock::new();

/// Bounded append-only JSONL structured event log (`events.jsonl`) for cross-session
/// analysis (`日志 -> 优化 -> 日志 -> 优化`). Rotates cleanly at `max_file_bytes * max_files`.
pub struct EventLog {
    path: PathBuf,
    max_file_bytes: u64,
    max_files: usize,
    cur_size: u64,
    dedup: HashMap<String, (Instant, u64)>,
}

impl EventLog {
    pub fn open(path: PathBuf, max_file_bytes: u64, max_files: usize) -> Self {
        let cur_size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        Self {
            path,
            max_file_bytes: max_file_bytes.max(1024),
            max_files: max_files.max(1),
            cur_size,
            dedup: HashMap::new(),
        }
    }

    pub fn record(&mut self, event: &str, data: serde_json::Value) {
        let now_ms = unix_now_ms();
        let line = match serde_json::json!({
            "ts_ms": now_ms,
            "ts_local": format_timestamp_ms(now_ms),
            "event": event,
            "data": data,
        }) {
            v => match serde_json::to_string(&v) {
                Ok(s) => s,
                Err(_) => return,
            },
        };
        let byte_len = line.len() as u64 + 1;
        if self.cur_size.saturating_add(byte_len) > self.max_file_bytes && self.cur_size > 0 {
            rotate_log_files(&self.path, self.max_files);
            self.cur_size = 0;
        }
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            if writeln!(file, "{}", line).is_ok() {
                self.cur_size = self.cur_size.saturating_add(byte_len);
            }
        }
    }

    /// Rate-limited variant of `record`: emits at most once per `window` for a given
    /// `dedup_key`, attaching `"suppressed": N` to the next emitted object payload if
    /// intermediate events were coalesced.
    pub fn record_dedup(
        &mut self,
        event: &str,
        dedup_key: &str,
        window: Duration,
        mut data: serde_json::Value,
    ) {
        let now = Instant::now();
        let full_key = format!("{}::{}", event, dedup_key);
        if let Some((last_emit, suppressed)) = self.dedup.get_mut(&full_key) {
            if now.duration_since(*last_emit) < window {
                *suppressed = suppressed.saturating_add(1);
                return;
            }
            let prev_suppressed = *suppressed;
            *last_emit = now;
            *suppressed = 0;
            if prev_suppressed > 0 {
                if let Some(obj) = data.as_object_mut() {
                    obj.insert(
                        "suppressed".to_string(),
                        serde_json::Value::from(prev_suppressed),
                    );
                }
            }
        } else {
            if self.dedup.len() >= MAX_DEDUP_KEYS {
                // Evict oldest slot to keep memory strictly bounded.
                if let Some(oldest_key) = self
                    .dedup
                    .iter()
                    .min_by_key(|(_, (ts, _))| *ts)
                    .map(|(k, _)| k.clone())
                {
                    self.dedup.remove(&oldest_key);
                }
            }
            self.dedup.insert(full_key, (now, 0));
        }
        self.record(event, data);
    }
}

/// Initialize the global `events.jsonl` stream under `log_dir`.
pub fn init_events_file(log_dir: &Path) {
    let path = log_dir.join("events.jsonl");
    let _ = GLOBAL_EVENTS.set(Mutex::new(EventLog::open(
        path,
        DEFAULT_EVENTS_MAX_FILE_BYTES,
        DEFAULT_EVENTS_MAX_FILES,
    )));
}

/// Append a structured event to the global `events.jsonl` stream (no-op if disabled).
pub fn record_event(event: &str, data: serde_json::Value) {
    if let Some(ev) = GLOBAL_EVENTS.get() {
        let mut guard = ev.lock().unwrap_or_else(|e| e.into_inner());
        guard.record(event, data);
    }
}

/// Append a rate-limited structured event to the global `events.jsonl` stream.
pub fn record_event_dedup(
    event: &str,
    dedup_key: &str,
    window: Duration,
    data: serde_json::Value,
) {
    if let Some(ev) = GLOBAL_EVENTS.get() {
        let mut guard = ev.lock().unwrap_or_else(|e| e.into_inner());
        guard.record_dedup(event, dedup_key, window, data);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum LogLevel {
    Off = 0,
    Error = 1,
    Warn = 2,
    Info = 3,
    Debug = 4,
}

impl LogLevel {
    #[allow(dead_code)]
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Off,
            1 => Self::Error,
            2 => Self::Warn,
            3 => Self::Info,
            4 => Self::Debug,
            _ => Self::Info,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Some(Self::Off),
            "error" | "err" => Some(Self::Error),
            "warn" | "warning" => Some(Self::Warn),
            "info" => Some(Self::Info),
            "debug" | "dbg" | "trace" => Some(Self::Debug),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "OFF",
            Self::Error => "ERROR",
            Self::Warn => "WARN",
            Self::Info => "INFO",
            Self::Debug => "DEBUG",
        }
    }
}

impl fmt::Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

static GLOBAL_LEVEL: AtomicU8 = AtomicU8::new(LogLevel::Info as u8);
static GLOBAL_LOGGER: OnceLock<Arc<Logger>> = OnceLock::new();
static PANIC_HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);

#[inline]
pub fn enabled(level: LogLevel) -> bool {
    let cur = GLOBAL_LEVEL.load(Ordering::Relaxed);
    level != LogLevel::Off && (level as u8) <= cur
}

pub fn set_global_level(level: LogLevel) {
    GLOBAL_LEVEL.store(level as u8, Ordering::Relaxed);
}

pub fn current_global_level() -> LogLevel {
    LogLevel::from_u8(GLOBAL_LEVEL.load(Ordering::Relaxed))
}

#[allow(dead_code)]
pub fn default_log_dir() -> PathBuf {
    if let Some(base) = std::env::var_os("LOCALAPPDATA") {
        PathBuf::from(base).join("TideCache").join("logs")
    } else {
        std::env::temp_dir().join("TideCache").join("logs")
    }
}

pub fn resolve_log_file(log_file: Option<PathBuf>, log_dir: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(file) = log_file {
        return Some(file);
    }
    log_dir.map(|dir| dir.join("tidecache.log"))
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    #[allow(dead_code)]
    pub seq: u64,
    pub timestamp_ms: u64,
    pub level: LogLevel,
    pub module: String,
    pub message: String,
}

impl LogEntry {
    pub fn format_line(&self) -> String {
        format!(
            "{} [{}] [{}] {}",
            format_timestamp_ms(self.timestamp_ms),
            self.level.as_str(),
            self.module,
            self.message
        )
    }
}

#[derive(Debug, Clone)]
pub struct LoggerConfig {
    pub level: LogLevel,
    pub ring_capacity: usize,
    pub log_file: Option<PathBuf>,
    pub max_file_bytes: u64,
    pub max_files: usize,
    pub dedup_window: Duration,
    pub batch_interval: Duration,
    /// Echo entries at or more severe than this level to stderr (`Off` disables stderr echo).
    pub stderr_level: LogLevel,
}

impl Default for LoggerConfig {
    fn default() -> Self {
        Self {
            level: LogLevel::Info,
            ring_capacity: DEFAULT_RING_CAPACITY,
            log_file: None,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_files: DEFAULT_MAX_FILES,
            dedup_window: DEFAULT_DEDUP_WINDOW,
            batch_interval: DEFAULT_BATCH_INTERVAL,
            stderr_level: LogLevel::Warn,
        }
    }
}

struct DedupSlot {
    window_start: Instant,
    suppressed: u64,
    level: LogLevel,
    module: String,
    sample_message: String,
}

struct WriterState {
    pending: Vec<String>,
    urgent: bool,
    flush_gen: u64,
    flushed_gen: u64,
    shutdown: bool,
}

struct WriterShared {
    state: Mutex<WriterState>,
    cvar: Condvar,
}

pub struct Logger {
    level: AtomicU8,
    stderr_level: AtomicU8,
    seq: AtomicU64,
    ring_capacity: usize,
    dedup_window: Duration,
    ring: Mutex<VecDeque<LogEntry>>,
    dedup: Mutex<HashMap<String, DedupSlot>>,
    writer: Option<Arc<WriterShared>>,
    writer_handle: Mutex<Option<JoinHandle<()>>>,
}

impl Logger {
    pub fn new(cfg: LoggerConfig) -> Arc<Self> {
        let (writer, writer_handle) = if let Some(path) = cfg.log_file.clone() {
            let shared = Arc::new(WriterShared {
                state: Mutex::new(WriterState {
                    pending: Vec::new(),
                    urgent: false,
                    flush_gen: 0,
                    flushed_gen: 0,
                    shutdown: false,
                }),
                cvar: Condvar::new(),
            });
            let shared_bg = Arc::clone(&shared);
            let max_bytes = cfg.max_file_bytes.max(1024);
            let max_files = cfg.max_files.max(1);
            let batch_interval = cfg.batch_interval;
            let handle = thread::Builder::new()
                .name("tidecache-log-writer".into())
                .spawn(move || writer_loop(shared_bg, path, max_bytes, max_files, batch_interval))
                .ok();
            (Some(shared), handle)
        } else {
            (None, None)
        };

        Arc::new(Self {
            level: AtomicU8::new(cfg.level as u8),
            stderr_level: AtomicU8::new(cfg.stderr_level as u8),
            seq: AtomicU64::new(1),
            ring_capacity: cfg.ring_capacity.max(16),
            dedup_window: cfg.dedup_window,
            ring: Mutex::new(VecDeque::with_capacity(cfg.ring_capacity.min(1024))),
            dedup: Mutex::new(HashMap::new()),
            writer,
            writer_handle: Mutex::new(writer_handle),
        })
    }

    #[allow(dead_code)]
    pub fn level(&self) -> LogLevel {
        LogLevel::from_u8(self.level.load(Ordering::Relaxed))
    }

    #[allow(dead_code)]
    pub fn set_level(&self, level: LogLevel) {
        self.level.store(level as u8, Ordering::Relaxed);
        if let Some(g) = GLOBAL_LOGGER.get() {
            if std::ptr::eq(self, Arc::as_ptr(g)) {
                GLOBAL_LEVEL.store(level as u8, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    pub fn is_enabled(&self, level: LogLevel) -> bool {
        let cur = self.level.load(Ordering::Relaxed);
        level != LogLevel::Off && (level as u8) <= cur
    }

    pub fn log(&self, level: LogLevel, module: &str, message: String) {
        self.log_internal(level, module, None, message);
    }

    pub fn log_dedup(&self, level: LogLevel, module: &str, dedup_key: &str, message: String) {
        self.log_internal(level, module, Some(dedup_key), message);
    }

    fn log_internal(&self, level: LogLevel, module: &str, dedup_key: Option<&str>, message: String) {
        if !self.is_enabled(level) {
            return;
        }

        let now = Instant::now();
        let mut rollover_msg: Option<(LogLevel, String, String)> = None;

        if let Some(key) = dedup_key {
            let full_key = format!("{}::{}", module, key);
            let mut map = self.dedup.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = map.get_mut(&full_key) {
                if now.duration_since(slot.window_start) < self.dedup_window {
                    slot.suppressed = slot.suppressed.saturating_add(1);
                    return;
                }
                if slot.suppressed > 0 {
                    rollover_msg = Some((
                        slot.level,
                        slot.module.clone(),
                        format!("{} (suppressed x{})", slot.sample_message, slot.suppressed),
                    ));
                }
                slot.window_start = now;
                slot.suppressed = 0;
                slot.level = level;
                slot.sample_message = message.clone();
            } else {
                if map.len() >= MAX_DEDUP_KEYS {
                    // Evict any expired entries first; otherwise clear oldest slot by dropping one.
                    map.retain(|_, s| {
                        s.suppressed > 0 || now.duration_since(s.window_start) < self.dedup_window
                    });
                    if map.len() >= MAX_DEDUP_KEYS {
                        if let Some(oldest_key) = map
                            .iter()
                            .min_by_key(|(_, s)| s.window_start)
                            .map(|(k, _)| k.clone())
                        {
                            if let Some(old) = map.remove(&oldest_key) {
                                if old.suppressed > 0 {
                                    rollover_msg = Some((
                                        old.level,
                                        old.module,
                                        format!(
                                            "{} (suppressed x{})",
                                            old.sample_message, old.suppressed
                                        ),
                                    ));
                                }
                            }
                        }
                    }
                }
                map.insert(
                    full_key,
                    DedupSlot {
                        window_start: now,
                        suppressed: 0,
                        level,
                        module: module.to_string(),
                        sample_message: message.clone(),
                    },
                );
            }
        }

        if let Some((rl, rm, rmsg)) = rollover_msg {
            self.emit_entry(rl, &rm, rmsg);
        }
        self.emit_entry(level, module, message);
    }

    fn emit_entry(&self, level: LogLevel, module: &str, message: String) {
        let entry = LogEntry {
            seq: self.seq.fetch_add(1, Ordering::Relaxed),
            timestamp_ms: unix_now_ms(),
            level,
            module: module.to_string(),
            message,
        };
        let line = entry.format_line();

        let stderr_lvl = self.stderr_level.load(Ordering::Relaxed);
        if stderr_lvl > 0 && (level as u8) <= stderr_lvl {
            let _ = writeln!(std::io::stderr(), "{}", line);
        }

        {
            let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
            if ring.len() >= self.ring_capacity {
                ring.pop_front();
            }
            ring.push_back(entry);
        }

        if let Some(ref shared) = self.writer {
            let urgent = level <= LogLevel::Warn;
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.pending.push(line);
            if urgent {
                st.urgent = true;
            }
            shared.cvar.notify_one();
        }
    }

    /// Flush any pending `(suppressed xK)` dedup summaries into the ring buffer and file queue.
    pub fn flush_suppressed(&self) {
        let mut to_emit = Vec::new();
        {
            let mut map = self.dedup.lock().unwrap_or_else(|e| e.into_inner());
            for slot in map.values_mut() {
                if slot.suppressed > 0 {
                    to_emit.push((
                        slot.level,
                        slot.module.clone(),
                        format!("{} (suppressed x{})", slot.sample_message, slot.suppressed),
                    ));
                    slot.suppressed = 0;
                    slot.window_start = Instant::now();
                }
            }
        }
        for (lvl, module, msg) in to_emit {
            self.emit_entry(lvl, &module, msg);
        }
    }

    /// Synchronously flush all queued log lines (and suppressed dedup counts) to disk.
    pub fn flush(&self) {
        self.flush_suppressed();
        if let Some(ref shared) = self.writer {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.flush_gen = st.flush_gen.saturating_add(1);
            let target = st.flush_gen;
            st.urgent = true;
            shared.cvar.notify_one();
            let deadline = Instant::now() + Duration::from_secs(3);
            while st.flushed_gen < target && !st.shutdown {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let (next, _) = shared
                    .cvar
                    .wait_timeout(st, deadline - now)
                    .unwrap_or_else(|e| e.into_inner());
                st = next;
            }
        }
    }

    /// Shut down the background file writer cleanly after draining pending lines.
    pub fn shutdown(&self) {
        self.flush_suppressed();
        if let Some(ref shared) = self.writer {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.shutdown = true;
            st.urgent = true;
            shared.cvar.notify_all();
        }
        if let Some(handle) = self
            .writer_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }

    /// Respawn the background file writer if it was previously stopped by `shutdown()`,
    /// ensuring in-process engine restarts continue persisting logs to disk.
    pub fn restart_writer_if_stopped(
        &self,
        path: PathBuf,
        max_file_bytes: u64,
        max_files: usize,
        batch_interval: Duration,
    ) {
        let Some(ref shared) = self.writer else {
            return;
        };
        let mut handle_guard = self
            .writer_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if handle_guard.is_some() {
            return;
        }
        {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.shutdown = false;
            st.urgent = !st.pending.is_empty();
        }
        let shared_bg = Arc::clone(shared);
        let max_bytes = max_file_bytes.max(1024);
        let max_files = max_files.max(1);
        *handle_guard = thread::Builder::new()
            .name("tidecache-log-writer".into())
            .spawn(move || writer_loop(shared_bg, path, max_bytes, max_files, batch_interval))
            .ok();
    }

    /// Read recent structured log entries from the in-memory ring buffer (zero disk I/O).
    #[allow(dead_code)]
    pub fn recent(&self, max_level: LogLevel, limit: usize, query: Option<&str>) -> Vec<LogEntry> {
        let q = query.map(|s| s.to_ascii_lowercase());
        let ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<LogEntry> = ring
            .iter()
            .rev()
            .filter(|e| max_level == LogLevel::Off || (e.level as u8) <= (max_level as u8))
            .filter(|e| {
                if let Some(ref needle) = q {
                    if needle.is_empty() {
                        true
                    } else {
                        e.message.to_ascii_lowercase().contains(needle)
                            || e.module.to_ascii_lowercase().contains(needle)
                    }
                } else {
                    true
                }
            })
            .take(limit)
            .cloned()
            .collect();
        out.reverse();
        out
    }

    #[allow(dead_code)]
    pub fn ring_len(&self) -> usize {
        self.ring.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

impl Drop for Logger {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn init_global(cfg: LoggerConfig) -> Arc<Logger> {
    GLOBAL_LEVEL.store(cfg.level as u8, Ordering::Relaxed);
    let level = cfg.level;
    let log_file = cfg.log_file.clone();
    let max_file_bytes = cfg.max_file_bytes;
    let max_files = cfg.max_files;
    let batch_interval = cfg.batch_interval;
    let mut created = false;
    let logger = GLOBAL_LOGGER
        .get_or_init(|| {
            created = true;
            Logger::new(cfg)
        })
        .clone();
    if !created {
        logger.set_level(level);
        if let Some(path) = log_file {
            logger.restart_writer_if_stopped(path, max_file_bytes, max_files, batch_interval);
        }
    }
    install_panic_hook();
    logger
}

pub fn global() -> Option<&'static Arc<Logger>> {
    GLOBAL_LOGGER.get()
}

#[allow(dead_code)]
pub fn flush_global() {
    if let Some(logger) = GLOBAL_LOGGER.get() {
        logger.flush();
    }
}

pub fn shutdown_global() {
    if let Some(logger) = GLOBAL_LOGGER.get() {
        logger.shutdown();
    }
}

pub fn install_panic_hook() {
    if PANIC_HOOK_INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_string());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_string()
        };
        if let Some(logger) = GLOBAL_LOGGER.get() {
            logger.emit_entry(
                LogLevel::Error,
                "PANIC",
                format!("fatal panic at {}: {}", loc, payload),
            );
            logger.flush();
        }
        prev(info);
    }));
}

fn writer_loop(
    shared: Arc<WriterShared>,
    path: PathBuf,
    max_file_bytes: u64,
    max_files: usize,
    batch_interval: Duration,
) {
    let mut writer: Option<(BufWriter<File>, u64)> = None;

    loop {
        let (lines, target_flush_gen, shutting_down) = {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            // Idle zero-wakeup wait: blocks indefinitely when nothing is queued.
            while st.pending.is_empty() && st.flush_gen <= st.flushed_gen && !st.shutdown {
                st = shared.cvar.wait(st).unwrap_or_else(|e| e.into_inner());
            }

            // If non-urgent entries arrived, coalesce writes for batch_interval.
            if !st.urgent && !st.shutdown && st.flush_gen <= st.flushed_gen {
                let deadline = Instant::now() + batch_interval;
                while !st.urgent && !st.shutdown && st.flush_gen <= st.flushed_gen {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let (next, res) = shared
                        .cvar
                        .wait_timeout(st, deadline - now)
                        .unwrap_or_else(|e| e.into_inner());
                    st = next;
                    if res.timed_out() {
                        break;
                    }
                }
            }

            st.urgent = false;
            let lines = std::mem::take(&mut st.pending);
            (lines, st.flush_gen, st.shutdown)
        };

        if !lines.is_empty() {
            for line in lines {
                let byte_len = line.len() as u64 + 1;
                let need_rotate = writer
                    .as_ref()
                    .map(|(_, cur)| cur.saturating_add(byte_len) > max_file_bytes && *cur > 0)
                    .unwrap_or(false);
                if need_rotate {
                    if let Some((mut bw, _)) = writer.take() {
                        let _ = bw.flush();
                    }
                    rotate_log_files(&path, max_files);
                }

                if writer.is_none() {
                    if let Some(parent) = path.parent() {
                        if !parent.as_os_str().is_empty() {
                            let _ = fs::create_dir_all(parent);
                        }
                    }
                    if let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) {
                        let cur_size = file.metadata().map(|m| m.len()).unwrap_or(0);
                        writer = Some((BufWriter::new(file), cur_size));
                    }
                }

                if let Some((ref mut bw, ref mut cur_size)) = writer {
                    if writeln!(bw, "{}", line).is_ok() {
                        *cur_size = cur_size.saturating_add(byte_len);
                    }
                }
            }

            if let Some((ref mut bw, _)) = writer {
                let _ = bw.flush();
            }
        }

        if target_flush_gen > 0 || shutting_down {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if target_flush_gen > st.flushed_gen {
                st.flushed_gen = target_flush_gen;
            }
            shared.cvar.notify_all();
        }

        if shutting_down {
            if let Some((mut bw, _)) = writer.take() {
                let _ = bw.flush();
            }
            break;
        }
    }
}

fn rotated_path(base: &Path, idx: usize) -> PathBuf {
    let name = base
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tidecache.log".to_string());
    let rotated = format!("{}.{}", name, idx);
    base.with_file_name(rotated)
}

fn rotate_log_files(base: &Path, max_files: usize) {
    if max_files <= 1 {
        let _ = fs::remove_file(base);
        return;
    }
    let oldest = rotated_path(base, max_files - 1);
    let _ = fs::remove_file(&oldest);

    for idx in (1..max_files - 1).rev() {
        let src = rotated_path(base, idx);
        let dst = rotated_path(base, idx + 1);
        if src.exists() {
            let _ = fs::rename(&src, &dst);
        }
    }
    if base.exists() {
        let _ = fs::rename(base, rotated_path(base, 1));
    }
}

pub fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Howard Hinnant's days_from_civil algorithm (inverse of civil_from_days).
#[cfg(windows)]
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

#[cfg(windows)]
fn local_utc_offset_ms() -> i64 {
    static OFFSET_MS: OnceLock<i64> = OnceLock::new();
    *OFFSET_MS.get_or_init(|| {
        use windows::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
        let (utc, loc) = unsafe { (GetSystemTime(), GetLocalTime()) };
        let to_secs = |st: windows::Win32::Foundation::SYSTEMTIME| -> i64 {
            let days = days_from_civil(st.wYear as i64, st.wMonth as u32, st.wDay as u32);
            days * 86_400 + st.wHour as i64 * 3_600 + st.wMinute as i64 * 60 + st.wSecond as i64
        };
        let diff_secs = to_secs(loc) - to_secs(utc);
        // Round to nearest minute to eliminate sub-second race between the two calls.
        let rounded_mins = if diff_secs >= 0 {
            (diff_secs + 30) / 60
        } else {
            (diff_secs - 30) / 60
        };
        rounded_mins * 60_000
    })
}

#[cfg(not(windows))]
fn local_utc_offset_ms() -> i64 {
    0
}

/// Compact local timestamp `YYYYMMDD_HHMMSS` for session snapshot filenames.
pub fn local_timestamp_compact() -> String {
    #[cfg(windows)]
    {
        use windows::Win32::System::SystemInformation::GetLocalTime;
        let st = unsafe { GetLocalTime() };
        format!(
            "{:04}{:02}{:02}_{:02}{:02}{:02}",
            st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
        )
    }
    #[cfg(not(windows))]
    {
        let s = format_timestamp_ms(unix_now_ms());
        let date = s[..10].replace('-', "");
        let time = s[11..19].replace(':', "");
        format!("{}_{}", date, time)
    }
}

/// Format Unix epoch milliseconds as local `YYYY-MM-DD HH:MM:SS.mmm` on Windows
/// (UTC on non-Windows) with zero external crates. JSON `timestamp_ms` stays UTC epoch.
pub fn format_timestamp_ms(ms: u64) -> String {
    let local_ms = (ms as i64).saturating_add(local_utc_offset_ms());
    format_epoch_ms_signed(local_ms)
}

#[cfg(test)]
fn format_timestamp_ms_utc(ms: u64) -> String {
    format_epoch_ms_signed(ms as i64)
}

fn format_epoch_ms_signed(signed_ms: i64) -> String {
    let total_secs = signed_ms.div_euclid(1000);
    let millis = signed_ms.rem_euclid(1000) as u64;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let sec = secs_of_day % 60;

    // Howard Hinnant's civil_from_days algorithm.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        year, m, d, hour, min, sec, millis
    )
}

#[macro_export]
macro_rules! tc_log {
    ($level:expr, $module:expr, $($arg:tt)*) => {{
        if $crate::logging::enabled($level) {
            if let Some(logger) = $crate::logging::global() {
                logger.log($level, $module, format!($($arg)*));
            } else if $level <= $crate::logging::LogLevel::Warn {
                eprintln!("[TideCache][{}][{}] {}", $level.as_str(), $module, format_args!($($arg)*));
            }
        }
    }};
}

#[macro_export]
macro_rules! tc_log_dedup {
    ($level:expr, $module:expr, $key:expr, $($arg:tt)*) => {{
        if $crate::logging::enabled($level) {
            if let Some(logger) = $crate::logging::global() {
                logger.log_dedup($level, $module, $key, format!($($arg)*));
            } else if $level <= $crate::logging::LogLevel::Warn {
                eprintln!("[TideCache][{}][{}] {}", $level.as_str(), $module, format_args!($($arg)*));
            }
        }
    }};
}

#[macro_export]
macro_rules! tc_error {
    ($module:expr, $($arg:tt)*) => {
        $crate::tc_log!($crate::logging::LogLevel::Error, $module, $($arg)*)
    };
}

#[macro_export]
macro_rules! tc_warn {
    ($module:expr, $($arg:tt)*) => {
        $crate::tc_log!($crate::logging::LogLevel::Warn, $module, $($arg)*)
    };
}

#[macro_export]
macro_rules! tc_info {
    ($module:expr, $($arg:tt)*) => {
        $crate::tc_log!($crate::logging::LogLevel::Info, $module, $($arg)*)
    };
}

#[macro_export]
macro_rules! tc_debug {
    ($module:expr, $($arg:tt)*) => {
        $crate::tc_log!($crate::logging::LogLevel::Debug, $module, $($arg)*)
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_level_parsing_and_filtering() {
        assert_eq!(LogLevel::parse("ERROR"), Some(LogLevel::Error));
        assert_eq!(LogLevel::parse("warning"), Some(LogLevel::Warn));
        assert_eq!(LogLevel::parse("info"), Some(LogLevel::Info));
        assert_eq!(LogLevel::parse("debug"), Some(LogLevel::Debug));
        assert_eq!(LogLevel::parse("bogus"), None);

        let logger = Logger::new(LoggerConfig {
            level: LogLevel::Info,
            stderr_level: LogLevel::Off,
            ..Default::default()
        });
        logger.log(LogLevel::Debug, "TEST", "hidden debug".into());
        logger.log(LogLevel::Info, "TEST", "visible info".into());
        logger.log(LogLevel::Error, "TEST", "visible error".into());

        assert_eq!(logger.ring_len(), 2);
        let errs = logger.recent(LogLevel::Error, 10, None);
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].message, "visible error");
    }

    #[test]
    fn test_ring_buffer_truncation_and_search() {
        let logger = Logger::new(LoggerConfig {
            level: LogLevel::Debug,
            ring_capacity: 16,
            stderr_level: LogLevel::Off,
            ..Default::default()
        });
        for i in 0..30 {
            logger.log(LogLevel::Info, "MOD", format!("entry-{}", i));
        }
        assert_eq!(logger.ring_len(), 16);
        let all = logger.recent(LogLevel::Debug, 50, None);
        assert_eq!(all.first().unwrap().message, "entry-14");
        assert_eq!(all.last().unwrap().message, "entry-29");

        let filtered = logger.recent(LogLevel::Debug, 50, Some("entry-2"));
        assert_eq!(filtered.len(), 10);
    }

    #[test]
    fn test_error_dedup_suppression_summary() {
        let logger = Logger::new(LoggerConfig {
            level: LogLevel::Info,
            dedup_window: Duration::from_secs(60),
            stderr_level: LogLevel::Off,
            ..Default::default()
        });
        for i in 0..5 {
            logger.log_dedup(
                LogLevel::Error,
                "FETCH",
                "missing:foo.pak",
                format!("cold file missing attempt {}", i),
            );
        }
        assert_eq!(logger.ring_len(), 1);
        logger.flush_suppressed();
        assert_eq!(logger.ring_len(), 2);
        let entries = logger.recent(LogLevel::Debug, 10, None);
        assert!(entries[1].message.contains("(suppressed x4)"));
    }

    #[test]
    fn test_log_file_rotation_limit() {
        let tmp = std::env::temp_dir().join(format!(
            "tidecache_log_rot_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let log_path = tmp.join("tidecache.log");

        let logger = Logger::new(LoggerConfig {
            level: LogLevel::Info,
            log_file: Some(log_path.clone()),
            max_file_bytes: 1200,
            max_files: 3,
            batch_interval: Duration::from_millis(50),
            stderr_level: LogLevel::Off,
            ..Default::default()
        });

        for i in 0..40 {
            logger.log(
                LogLevel::Info,
                "ROT",
                format!("payload line {} {}", i, "x".repeat(80)),
            );
        }
        logger.shutdown();

        assert!(log_path.exists());
        assert!(rotated_path(&log_path, 1).exists());
        assert!(rotated_path(&log_path, 2).exists());
        assert!(!rotated_path(&log_path, 3).exists());

        let total: u64 = [
            log_path.clone(),
            rotated_path(&log_path, 1),
            rotated_path(&log_path, 2),
        ]
        .iter()
        .filter_map(|p| fs::metadata(p).ok().map(|m| m.len()))
        .sum();
        assert!(total <= 1200 * 3 + 256, "total bytes {} exceeded limit", total);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_timestamp_formatter_epoch() {
        assert_eq!(format_timestamp_ms_utc(0), "1970-01-01 00:00:00.000");
        assert_eq!(
            format_timestamp_ms_utc(1_700_000_000_123),
            "2023-11-14 22:13:20.123"
        );
        let expected_local =
            format_epoch_ms_signed(1_700_000_000_123i64.saturating_add(local_utc_offset_ms()));
        assert_eq!(format_timestamp_ms(1_700_000_000_123), expected_local);

        let compact = local_timestamp_compact();
        assert_eq!(compact.len(), 15);
        assert_eq!(compact.as_bytes()[8], b'_');
        assert!(compact
            .bytes()
            .enumerate()
            .all(|(i, b)| i == 8 || b.is_ascii_digit()));
    }

    #[test]
    fn test_event_log_jsonl_and_rotation() {
        let tmp = std::env::temp_dir().join(format!(
            "tidecache_event_log_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let path = tmp.join("events.jsonl");

        let mut ev = EventLog::open(path.clone(), 1024, 2);
        for i in 0..20 {
            ev.record(
                "entry_switch",
                serde_json::json!({
                    "seq": i,
                    "from": "cold",
                    "to": "hot",
                    "pad": "x".repeat(80),
                }),
            );
        }

        assert!(path.exists());
        let raw = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert!(!lines.is_empty());
        for line in lines {
            let v: serde_json::Value = serde_json::from_str(line).expect("valid JSONL line");
            assert_eq!(v["event"], "entry_switch");
            assert!(v["ts_ms"].as_u64().is_some());
            assert!(v["ts_local"].as_str().is_some());
        }
        assert!(rotated_path(&path, 1).exists());
        assert!(!rotated_path(&path, 2).exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_logger_writer_restarts_after_shutdown() {
        let tmp = std::env::temp_dir().join(format!(
            "tidecache_log_restart_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let log_path = tmp.join("tidecache.log");

        let logger = Logger::new(LoggerConfig {
            level: LogLevel::Info,
            log_file: Some(log_path.clone()),
            max_file_bytes: 64 * 1024,
            max_files: 3,
            batch_interval: Duration::from_millis(20),
            stderr_level: LogLevel::Off,
            ..Default::default()
        });

        logger.log(LogLevel::Info, "BOOT", "session-1 line".into());
        logger.shutdown();

        // Simulate in-process restart: respawn writer and verify subsequent lines reach disk.
        logger.restart_writer_if_stopped(
            log_path.clone(),
            64 * 1024,
            3,
            Duration::from_millis(20),
        );
        logger.log(LogLevel::Info, "BOOT", "session-2 line".into());
        logger.shutdown();

        let content = fs::read_to_string(&log_path).unwrap();
        assert!(content.contains("session-1 line"));
        assert!(content.contains("session-2 line"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_event_log_dedup_suppresses_burst_and_emits_count() {
        let tmp = std::env::temp_dir().join(format!(
            "tidecache_event_dedup_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let path = tmp.join("events.jsonl");

        let mut ev = EventLog::open(path.clone(), 64 * 1024, 2);
        let window = Duration::from_millis(50);

        for i in 0..10 {
            ev.record_dedup(
                "probe_cold_stale_ssd_write",
                "game_26.db-journal",
                window,
                serde_json::json!({ "seq": i }),
            );
        }
        // Only the first event in the burst should be written immediately.
        let lines1: Vec<String> = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(lines1.len(), 1);

        // Wait for the dedup window to elapse and emit again.
        std::thread::sleep(Duration::from_millis(70));
        ev.record_dedup(
            "probe_cold_stale_ssd_write",
            "game_26.db-journal",
            window,
            serde_json::json!({ "seq": 10 }),
        );
        let lines2: Vec<String> = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(lines2.len(), 2);
        let second: serde_json::Value = serde_json::from_str(&lines2[1]).unwrap();
        assert_eq!(second["data"]["suppressed"], 9);
        assert_eq!(second["data"]["seq"], 10);

        let _ = fs::remove_dir_all(&tmp);
    }
}
