use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::hash_map::RandomState;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::entry::{EntryControlPolicy, EntryController, EntrySwitchOutcome};
use crate::fetch_engine::{FetchSizeBucketDto, TopFetchPathDto, TopFetchProcessDto};
use crate::logging::{unix_now_ms, LogLevel, Logger};
use crate::metrics::{EvictionSummary, ReconcileSummary, RuntimeMetrics, TimeSeriesPoint};
use crate::sync_root::provider_guid_for_path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceDiscovery {
    pub pid: u32,
    pub guid_short: String,
    #[serde(default)]
    pub entry_path: Option<PathBuf>,
    pub sync_root: PathBuf,
    pub cold_store: PathBuf,
    pub port: u16,
    pub token: String,
    pub started_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RulesSummary {
    pub pin_extensions: Vec<String>,
    pub pin_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeConfigSummary {
    pub workers: usize,
    #[serde(default)]
    pub ram_cache_mb: u64,
    pub debounce_ms: u64,
    pub min_residency_secs: u64,
    pub reconcile_interval_secs: u64,
    #[serde(default)]
    pub watch_cold_store: bool,
    pub evict_interval_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub pid: u32,
    pub uptime_secs: u64,
    pub sync_root: String,
    pub cold_store: String,
    pub cold_store_health: String,
    pub last_cold_error: Option<String>,
    pub max_cache_bytes: u64,
    pub high_watermark_pct: u8,
    pub low_watermark_pct: u8,
    pub emergency_watermark_pct: u8,
    pub estimated_cache_bytes: u64,
    pub last_scan_ts_ms: u64,
    pub fetch_requests: u64,
    pub fetch_aligned: u64,
    pub fetch_seq_coalesced: u64,
    pub fetch_req_bytes: u64,
    pub fetch_xfer_bytes: u64,
    pub fetch_waf: f64,
    pub fetch_dedup: u64,
    pub fetch_cancel_saved: u64,
    pub fetch_errors: u64,
    pub fetch_cancels: u64,
    pub wb_completed: u64,
    pub wb_errors: u64,
    pub ren_propagated: u64,
    pub del_propagated: u64,
    pub dirty_pending: usize,
    pub tbw_today_bytes: u64,
    pub tbw_session_bytes: u64,
    pub tbw_daily_limit_bytes: u64,
    pub tbw_level: String,
    pub ghost_hits: u64,
    pub rehydration_churn: u64,
    pub reconcile_running: bool,
    pub evict_running: bool,
    pub last_reconcile: Option<ReconcileSummary>,
    pub last_evict: Option<EvictionSummary>,
    pub rules: RulesSummary,
    #[serde(default)]
    pub rules_file: Option<String>,
    #[serde(default)]
    pub rules_reload_seq: u64,
    #[serde(default)]
    pub last_rules_reload_error: Option<String>,
    #[serde(default)]
    pub config_file: Option<String>,
    #[serde(default)]
    pub can_restart: bool,
    #[serde(default)]
    pub wb_deferred_locked: u64,
    #[serde(default)]
    pub wb_toctou_retries: u64,
    #[serde(default)]
    pub wb_bytes_written: u64,
    #[serde(default)]
    pub watcher_overflows: u64,
    #[serde(default)]
    pub fetch_align_pad_bytes: u64,
    #[serde(default)]
    pub fetch_readahead_bytes: u64,
    #[serde(default)]
    pub fetch_speculative_confirmed_bytes: u64,
    #[serde(default)]
    pub fetch_raw_ratio: f64,
    #[serde(default)]
    pub fetch_overlap_bytes: u64,
    #[serde(default)]
    pub fetch_optional_hint_requests: u64,
    #[serde(default)]
    pub fetch_optional_hint_bytes: u64,
    #[serde(default)]
    pub ram_cache_hits: u64,
    #[serde(default)]
    pub ram_cache_hit_bytes: u64,
    #[serde(default)]
    pub ram_cache_bytes: u64,
    #[serde(default)]
    pub fetch_size_buckets: Vec<FetchSizeBucketDto>,
    #[serde(default)]
    pub top_fetch_paths: Vec<TopFetchPathDto>,
    #[serde(default)]
    pub top_fetch_processes: Vec<TopFetchProcessDto>,
    #[serde(default)]
    pub runtime_config: Option<RuntimeConfigSummary>,
    #[serde(default)]
    pub log_level: String,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub build_rev: String,
    #[serde(default)]
    pub fetch_queue_coalesced: u64,
    #[serde(default)]
    pub fetch_queue_wait_us: u64,
    #[serde(default)]
    pub fetch_hdd_read_us: u64,
    #[serde(default)]
    pub fetch_cf_execute_us: u64,
    #[serde(default)]
    pub entry_path: String,
    #[serde(default)]
    pub entry_mode: String,
    #[serde(default)]
    pub entry_policy: String,
    #[serde(default)]
    pub entry_active_pids: usize,
    #[serde(default)]
    pub entry_dirty_blocked: bool,
    #[serde(default)]
    pub entry_cooldown_secs: Option<u64>,
    #[serde(default)]
    pub entry_auto_hot_count: u64,
    #[serde(default)]
    pub entry_manual_hot_count: u64,
    #[serde(default)]
    pub entry_auto_cold_count: u64,
    #[serde(default)]
    pub entry_manual_cold_count: u64,
    #[serde(default)]
    pub entry_dirty_block_count: u64,
    #[serde(default)]
    pub entry_ignored_exe_hits: u64,
    #[serde(default)]
    pub entry_usn_checked_count: u64,
    #[serde(default)]
    pub entry_usn_fast_skip_count: u64,
    #[serde(default)]
    pub entry_usn_incremental_count: u64,
    #[serde(default)]
    pub entry_cold_incremental_count: u64,
    #[serde(default)]
    pub entry_last_switch_ms: u64,
    #[serde(default)]
    pub entry_last_trigger: Option<String>,
    #[serde(default)]
    pub entry_switching: String,
    #[serde(default)]
    pub entry_active_pid_blocked: bool,
    #[serde(default)]
    pub entry_switch_seq: u64,
    #[serde(default)]
    pub entry_last_switch_error: Option<String>,
    #[serde(default)]
    pub entry_blocked_items: Vec<String>,
    #[serde(default)]
    pub smart_auto_hot: bool,
    #[serde(default)]
    pub update_retreat_state: String,
    #[serde(default)]
    pub auto_passthrough_dirs: Vec<String>,
    #[serde(default)]
    pub cold_penetration_active: bool,
    #[serde(default)]
    pub cold_penetration_bytes: u64,
    #[serde(default)]
    pub cold_penetration_requests: u64,
    #[serde(default)]
    pub cold_penetration_process: Option<String>,
    #[serde(default)]
    pub cold_penetration_pid: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntryDto {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub level: String,
    pub module: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagBundle {
    pub generated_at_ms: u64,
    pub status: StatusSnapshot,
    pub logs: Vec<LogEntryDto>,
    pub timeseries: Vec<TimeSeriesPoint>,
}

/// Callback interface supplied by the running mount engine so `ipc.rs` stays decoupled
/// from CFAPI internals and can be unit-tested in isolation.
pub trait StatusProvider: Send + Sync + 'static {
    fn snapshot(&self) -> StatusSnapshot;
}

pub fn instances_dir() -> PathBuf {
    if let Some(base) = std::env::var_os("LOCALAPPDATA") {
        PathBuf::from(base).join("TideCache").join("instances")
    } else {
        std::env::temp_dir().join("TideCache").join("instances")
    }
}

pub fn guid_short_for_sync_root(sync_root: &Path) -> String {
    let guid = provider_guid_for_path(sync_root);
    let bytes = guid.to_u128().to_be_bytes();
    bytes[..8].iter().map(|b| format!("{:02x}", b)).collect()
}

pub fn discovery_path_for(sync_root: &Path) -> PathBuf {
    instances_dir().join(format!("{}.json", guid_short_for_sync_root(sync_root)))
}

pub fn generate_session_token() -> String {
    let mut hasher = Sha256::new();
    for i in 0..4u64 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(i);
        hasher.update(h.finish().to_le_bytes());
    }
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(unix_now_ms().to_le_bytes());
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{:02x}", b)).collect()
}

pub fn read_discovery(path: &Path) -> Result<InstanceDiscovery> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read instance discovery {}", path.display()))?;
    let info: InstanceDiscovery = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse instance discovery {}", path.display()))?;
    Ok(info)
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut exit_code).is_ok();
        let _ = CloseHandle(handle);
        // STILL_ACTIVE == 259
        ok && exit_code == 259
    }
}

/// Find a running instance discovery file (matching `sync_root` if given, or the sole active one).
/// Cleans up stale discovery JSON files left behind by dead PIDs.
pub fn find_active_discovery(sync_root: Option<&Path>) -> Result<InstanceDiscovery> {
    if let Some(sr) = sync_root {
        let p = discovery_path_for(sr);
        let info = read_discovery(&p)?;
        if !is_pid_alive(info.pid) {
            let _ = fs::remove_file(&p);
            bail!(
                "Stale TideCache discovery file removed for dead PID {} ({})",
                info.pid,
                sr.display()
            );
        }
        return Ok(info);
    }
    let dir = instances_dir();
    if !dir.exists() {
        bail!("No running TideCache instances found (discovery dir does not exist)");
    }
    let mut found = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("json") {
            if let Ok(info) = read_discovery(&path) {
                if is_pid_alive(info.pid) {
                    found.push(info);
                } else {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }
    match found.len() {
        0 => bail!("No running TideCache instances found"),
        1 => Ok(found.remove(0)),
        _ => bail!(
            "Multiple running TideCache instances found ({}); specify --sync-root",
            found.len()
        ),
    }
}

/// Find a running instance matching `sync_root`, `entry_path`, or the sole active instance.
pub fn find_active_discovery_matching(
    sync_root: Option<&Path>,
    entry_path: Option<&Path>,
) -> Result<InstanceDiscovery> {
    if sync_root.is_some() {
        return find_active_discovery(sync_root);
    }
    let Some(ep) = entry_path else {
        return find_active_discovery(None);
    };
    let target_norm = crate::entry::normalize_win_path(ep);
    let dir = instances_dir();
    if !dir.exists() {
        bail!("No running TideCache instances found");
    }
    for entry in fs::read_dir(&dir)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("json") {
            if let Ok(info) = read_discovery(&path) {
                if !is_pid_alive(info.pid) {
                    let _ = fs::remove_file(&path);
                    continue;
                }
                if let Some(ref info_ep) = info.entry_path {
                    if crate::entry::normalize_win_path(info_ep) == target_norm {
                        return Ok(info);
                    }
                }
            }
        }
    }
    bail!(
        "No running TideCache instance found for entry_path {}",
        ep.display()
    )
}

pub struct IpcServer {
    pub discovery: InstanceDiscovery,
    discovery_path: PathBuf,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl IpcServer {
    pub fn start(
        sync_root: PathBuf,
        cold_store: PathBuf,
        metrics: Arc<RuntimeMetrics>,
        logger: Option<Arc<Logger>>,
        provider: Arc<dyn StatusProvider>,
        write_discovery: bool,
    ) -> Result<Self> {
        Self::start_with_entry(
            sync_root,
            cold_store,
            metrics,
            logger,
            provider,
            None,
            write_discovery,
        )
    }

    pub fn start_with_entry(
        sync_root: PathBuf,
        cold_store: PathBuf,
        metrics: Arc<RuntimeMetrics>,
        logger: Option<Arc<Logger>>,
        provider: Arc<dyn StatusProvider>,
        entry: Option<Arc<EntryController>>,
        write_discovery: bool,
    ) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .context("failed to bind local IPC HTTP server on 127.0.0.1:0")?;
        listener
            .set_nonblocking(true)
            .context("failed to set nonblocking on IPC listener")?;
        let port = listener.local_addr()?.port();
        let token = generate_session_token();
        let guid_short = guid_short_for_sync_root(&sync_root);
        let discovery_path = instances_dir().join(format!("{}.json", guid_short));
        let discovery = InstanceDiscovery {
            pid: std::process::id(),
            guid_short,
            entry_path: entry.as_ref().map(|e| e.entry_path().to_path_buf()),
            sync_root,
            cold_store,
            port,
            token: token.clone(),
            started_at_ms: unix_now_ms(),
        };

        if write_discovery {
            if let Some(parent) = discovery_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let json = serde_json::to_string_pretty(&discovery)?;
            let _ = fs::write(&discovery_path, json);
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("tidecache-ipc-http".into())
            .spawn(move || {
                accept_loop(listener, token, metrics, logger, provider, entry, stop_bg);
            })
            .context("failed to spawn IPC server thread")?;

        Ok(Self {
            discovery,
            discovery_path: if write_discovery {
                discovery_path
            } else {
                PathBuf::new()
            },
            stop,
            handle: Some(handle),
        })
    }

    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        if !self.discovery_path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.discovery_path);
        }
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn accept_loop(
    listener: TcpListener,
    token: String,
    metrics: Arc<RuntimeMetrics>,
    logger: Option<Arc<Logger>>,
    provider: Arc<dyn StatusProvider>,
    entry: Option<Arc<EntryController>>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                let tok = token.clone();
                let met = Arc::clone(&metrics);
                let log = logger.clone();
                let prov = Arc::clone(&provider);
                let ent = entry.clone();
                let _ = thread::Builder::new()
                    .name("tidecache-ipc-req".to_string())
                    .spawn(move || {
                        handle_connection(
                            stream,
                            &tok,
                            &met,
                            log.as_deref(),
                            prov.as_ref(),
                            ent.as_ref(),
                        );
                    });
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn is_allowed_host(host_header: &str) -> bool {
    let host = host_header
        .trim()
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    host == "127.0.0.1" || host == "localhost"
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn parse_query_param(query: &str, name: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == name {
                return Some(url_decode(v));
            }
        }
    }
    None
}

fn url_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((h << 4) | l);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn handle_connection(
    mut stream: TcpStream,
    expected_token: &str,
    metrics: &RuntimeMetrics,
    logger: Option<&Logger>,
    provider: &dyn StatusProvider,
    entry: Option<&Arc<EntryController>>,
) {
    let mut buf = [0u8; 8192];
    let n = match stream.read(&mut buf) {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let req_str = String::from_utf8_lossy(&buf[..n]);
    let (head_part, body_part) = req_str
        .split_once("\r\n\r\n")
        .unwrap_or((req_str.as_ref(), ""));
    let mut lines = head_part.lines();
    let Some(req_line) = lines.next() else {
        return;
    };
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    let mut host_hdr = None;
    let mut auth_hdr = None;
    let mut content_len: usize = 0;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "host" {
                host_hdr = Some(val);
            } else if key == "authorization" {
                auth_hdr = Some(val);
            } else if key == "content-length" {
                content_len = val.parse::<usize>().unwrap_or(0).min(8192);
            }
        }
    }
    let mut body_str = body_part.to_string();
    if content_len > body_str.len() {
        let remaining = content_len - body_str.len();
        let mut extra = vec![0u8; remaining];
        if stream.read_exact(&mut extra).is_ok() {
            body_str.push_str(&String::from_utf8_lossy(&extra));
        }
    }

    // DNS rebinding defense: reject any Host other than 127.0.0.1 / localhost.
    if !host_hdr.map(is_allowed_host).unwrap_or(false) {
        write_json(&mut stream, 403, "Forbidden", r#"{"error":"forbidden host"}"#);
        return;
    }

    // Bearer token check for all /api/* routes.
    let provided = auth_hdr
        .and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")))
        .map(str::trim)
        .unwrap_or("");
    if !constant_time_eq(provided, expected_token) {
        write_json(&mut stream, 401, "Unauthorized", r#"{"error":"unauthorized"}"#);
        return;
    }

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };

    match (method, path) {
        ("GET", "/api/status") => {
            let snap = provider.snapshot();
            let body = serde_json::to_string(&snap).unwrap_or_else(|_| "{}".into());
            write_json(&mut stream, 200, "OK", &body);
        }
        ("GET", "/api/logs") => {
            let level = parse_query_param(query, "level")
                .and_then(|s| LogLevel::parse(&s))
                .unwrap_or(LogLevel::Debug);
            let limit = parse_query_param(query, "limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(200)
                .clamp(1, 1000);
            let q = parse_query_param(query, "q");
            let dtos = collect_log_dtos(logger, level, limit, q.as_deref());
            let body = serde_json::to_string(&dtos).unwrap_or_else(|_| "[]".into());
            write_json(&mut stream, 200, "OK", &body);
        }
        ("GET", "/api/timeseries") => {
            let window_limit = parse_query_param(query, "window").and_then(|w| match w.to_ascii_lowercase().as_str() {
                "5m" => Some(30usize),
                "10m" => Some(60usize),
                "15m" => Some(90usize),
                "30m" => Some(180usize),
                "1h" | "60m" => Some(360usize),
                _ => None,
            });
            let limit = parse_query_param(query, "limit")
                .and_then(|s| s.parse::<usize>().ok())
                .or(window_limit)
                .unwrap_or(360)
                .clamp(1, 360);
            let pts = metrics.timeseries(limit);
            let body = serde_json::to_string(&pts).unwrap_or_else(|_| "[]".into());
            write_json(&mut stream, 200, "OK", &body);
        }
        ("GET", "/api/diag-bundle") => {
            let bundle = DiagBundle {
                generated_at_ms: unix_now_ms(),
                status: provider.snapshot(),
                logs: collect_log_dtos(logger, LogLevel::Debug, 500, None),
                timeseries: metrics.timeseries(360),
            };
            let body = serde_json::to_string_pretty(&bundle).unwrap_or_else(|_| "{}".into());
            write_json(&mut stream, 200, "OK", &body);
        }
        ("POST", "/api/actions/reconcile") => {
            let accepted = metrics.trigger_reconcile();
            let body = format!(r#"{{"accepted":{},"action":"reconcile"}}"#, accepted);
            write_json(&mut stream, if accepted { 202 } else { 409 }, "OK", &body);
        }
        ("POST", "/api/actions/evict") => {
            let accepted = metrics.trigger_evict();
            let body = format!(r#"{{"accepted":{},"action":"evict"}}"#, accepted);
            write_json(&mut stream, if accepted { 202 } else { 409 }, "OK", &body);
        }
        ("POST", "/api/actions/reload-rules") => {
            if !metrics.has_rules_file() {
                write_json(
                    &mut stream,
                    409,
                    "Conflict",
                    r#"{"accepted":false,"action":"reload-rules","error":"no rules_file configured on daemon"}"#,
                );
            } else {
                metrics.trigger_reload_rules();
                let body = format!(
                    r#"{{"accepted":true,"action":"reload-rules","prev_seq":{}}}"#,
                    metrics.rules_reload_seq()
                );
                write_json(&mut stream, 202, "Accepted", &body);
            }
        }
        ("POST", "/api/actions/shutdown") => {
            metrics.trigger_shutdown();
            write_json(
                &mut stream,
                202,
                "Accepted",
                r#"{"accepted":true,"action":"shutdown"}"#,
            );
        }
        ("POST", "/api/actions/log-level") => {
            if let Some(lvl) = parse_query_param(query, "level").and_then(|s| LogLevel::parse(&s)) {
                crate::logging::set_global_level(lvl);
                crate::tc_info!("LOGGING", "runtime log level changed to {}", lvl.as_str());
                let body = format!(
                    r#"{{"accepted":true,"action":"log-level","level":"{}"}}"#,
                    lvl.as_str().to_lowercase()
                );
                write_json(&mut stream, 200, "OK", &body);
            } else {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    r#"{"accepted":false,"error":"invalid level (expected off|error|warn|info|debug)"}"#,
                );
            }
        }
        ("POST", "/api/actions/set-mode") => {
            #[derive(Deserialize, Default)]
            struct SetModeReq {
                #[serde(default)]
                mode: String,
                #[serde(default)]
                policy: String,
                #[serde(default)]
                force: bool,
                #[serde(default, rename = "async")]
                async_mode: bool,
            }
            let parsed_body: SetModeReq = if !body_str.trim().is_empty() {
                serde_json::from_str(body_str.trim()).unwrap_or_default()
            } else {
                SetModeReq::default()
            };
            let target_raw = if !parsed_body.policy.is_empty() {
                parsed_body.policy
            } else if !parsed_body.mode.is_empty() {
                parsed_body.mode
            } else {
                parse_query_param(query, "policy")
                    .or_else(|| parse_query_param(query, "mode"))
                    .unwrap_or_default()
            };
            let force = parsed_body.force
                || parse_query_param(query, "force")
                    .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
                    .unwrap_or(false);
            let async_mode = parsed_body.async_mode
                || parse_query_param(query, "async")
                    .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
                    .unwrap_or(false);

            let Some(target_policy) = EntryControlPolicy::parse(&target_raw) else {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    r#"{"accepted":false,"error":"invalid mode/policy (expected auto|cold|hot|manual_cold|manual_hot)"}"#,
                );
                return;
            };
            let Some(ctrl) = entry else {
                write_json(
                    &mut stream,
                    409,
                    "Conflict",
                    r#"{"accepted":false,"error":"entry_path is not configured on this instance"}"#,
                );
                return;
            };
            if async_mode {
                let sw_now = ctrl.switching_state();
                if !sw_now.is_empty() {
                    let body = format!(
                        r#"{{"accepted":false,"action":"set-mode","error":"switch already in progress","switching":"{}"}}"#,
                        sw_now
                    );
                    write_json(&mut stream, 409, "Conflict", &body);
                    return;
                }
                let prev_seq = ctrl.switch_seq();
                let ctrl_bg = Arc::clone(ctrl);
                let _ = thread::Builder::new()
                    .name("tidecache-entry-switch".to_string())
                    .spawn(move || {
                        if let Err(e) = ctrl_bg.set_policy(target_policy, force) {
                            crate::tc_warn!(
                                "ENTRY",
                                "async set-mode ({}) failed: {:#}",
                                target_policy.as_str(),
                                e
                            );
                        }
                    });
                let body = format!(
                    r#"{{"accepted":true,"action":"set-mode","async":true,"policy":"{}","prev_seq":{}}}"#,
                    target_policy.as_str(),
                    prev_seq
                );
                write_json(&mut stream, 202, "Accepted", &body);
                return;
            }
            match ctrl.set_policy(target_policy, force) {
                Ok(EntrySwitchOutcome::Switched {
                    mode,
                    policy,
                    changed,
                }) => {
                    let body = format!(
                        r#"{{"accepted":true,"action":"set-mode","mode":"{}","policy":"{}","changed":{}}}"#,
                        mode.as_str(),
                        policy.as_str(),
                        changed
                    );
                    write_json(&mut stream, 200, "OK", &body);
                }
                Ok(EntrySwitchOutcome::DirtyBlocked {
                    dirty_pending,
                    policy,
                }) => {
                    let body = serde_json::json!({
                        "accepted": false,
                        "action": "set-mode",
                        "error": "dirty files locked",
                        "dirty_pending": dirty_pending,
                        "blocked_items": ctrl.blocked_items(),
                        "mode": "hot",
                        "policy": policy.as_str(),
                    })
                    .to_string();
                    write_json(&mut stream, 409, "Conflict", &body);
                }
                Ok(EntrySwitchOutcome::ActiveProcessBlocked {
                    active_pids,
                    sample_exes,
                    policy,
                }) => {
                    let body = serde_json::json!({
                        "accepted": false,
                        "action": "set-mode",
                        "error": "active processes running",
                        "active_pids": active_pids,
                        "blocked_items": sample_exes,
                        "mode": "hot",
                        "policy": policy.as_str(),
                    })
                    .to_string();
                    write_json(&mut stream, 409, "Conflict", &body);
                }
                Ok(EntrySwitchOutcome::Busy {
                    switching,
                    mode,
                    policy,
                }) => {
                    let body = serde_json::json!({
                        "accepted": false,
                        "action": "set-mode",
                        "error": "switch already in progress",
                        "switching": switching,
                        "mode": mode.as_str(),
                        "policy": policy.as_str(),
                    })
                    .to_string();
                    write_json(&mut stream, 409, "Conflict", &body);
                }
                Ok(EntrySwitchOutcome::AbortedByActivity { mode, policy }) => {
                    let body = format!(
                        r#"{{"accepted":true,"action":"set-mode","mode":"{}","policy":"{}","changed":false}}"#,
                        mode.as_str(),
                        policy.as_str()
                    );
                    write_json(&mut stream, 200, "OK", &body);
                }
                Err(e) => {
                    let msg = format!("{:#}", e).replace('"', "'");
                    let body = format!(
                        r#"{{"accepted":false,"action":"set-mode","error":"{}"}}"#,
                        msg
                    );
                    write_json(&mut stream, 500, "Internal Server Error", &body);
                }
            }
        }
        ("POST", "/api/actions/track-pid") => {
            #[derive(Deserialize, Default)]
            struct TrackPidReq {
                #[serde(default)]
                pid: u32,
                #[serde(default)]
                auto_hot: bool,
            }
            let parsed_body: TrackPidReq = if !body_str.trim().is_empty() {
                serde_json::from_str(body_str.trim()).unwrap_or_default()
            } else {
                TrackPidReq::default()
            };
            let pid = if parsed_body.pid != 0 {
                parsed_body.pid
            } else {
                parse_query_param(query, "pid")
                    .and_then(|v| v.parse::<u32>().ok())
                    .unwrap_or(0)
            };
            let auto_hot = parsed_body.auto_hot
                || parse_query_param(query, "auto_hot")
                    .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
                    .unwrap_or(false);
            if pid == 0 {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    r#"{"accepted":false,"error":"pid is required"}"#,
                );
                return;
            }
            let Some(ctrl) = entry else {
                write_json(
                    &mut stream,
                    409,
                    "Conflict",
                    r#"{"accepted":false,"error":"entry_path is not configured on this instance"}"#,
                );
                return;
            };
            let newly_tracked = ctrl.track_pid(pid);
            if auto_hot {
                let _ = ctrl.try_auto_hot(pid, true);
            }
            let body = format!(
                r#"{{"accepted":true,"action":"track-pid","pid":{},"tracked":{},"mode":"{}","policy":"{}"}}"#,
                pid,
                newly_tracked,
                ctrl.mode().as_str(),
                ctrl.policy().as_str()
            );
            write_json(&mut stream, 200, "OK", &body);
        }
        ("POST", "/api/actions/remove-auto-passthrough") => {
            #[derive(Deserialize, Default)]
            struct RemoveAutoPtReq {
                #[serde(default)]
                dir: String,
            }
            let parsed_body: RemoveAutoPtReq = if !body_str.trim().is_empty() {
                serde_json::from_str(body_str.trim()).unwrap_or_default()
            } else {
                RemoveAutoPtReq::default()
            };
            let dir = if !parsed_body.dir.trim().is_empty() {
                parsed_body.dir
            } else {
                parse_query_param(query, "dir").unwrap_or_default()
            };
            let dir = dir.trim().to_string();
            if dir.is_empty() {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    r#"{"accepted":false,"action":"remove-auto-passthrough","error":"dir is required"}"#,
                );
                return;
            }
            let Some(ctrl) = entry else {
                write_json(
                    &mut stream,
                    409,
                    "Conflict",
                    r#"{"accepted":false,"action":"remove-auto-passthrough","error":"entry_path is not configured on this instance"}"#,
                );
                return;
            };
            match ctrl.remove_auto_passthrough(&dir) {
                Ok(removed) => {
                    let dirs_json = serde_json::to_string(&ctrl.auto_passthrough_dirs())
                        .unwrap_or_else(|_| "[]".into());
                    let dir_json = serde_json::to_string(&dir).unwrap_or_else(|_| "\"\"".into());
                    let body = format!(
                        r#"{{"accepted":true,"action":"remove-auto-passthrough","dir":{},"removed":{},"auto_passthrough_dirs":{}}}"#,
                        dir_json, removed, dirs_json
                    );
                    write_json(&mut stream, 200, "OK", &body);
                }
                Err(e) => {
                    let msg = serde_json::to_string(&format!("{:#}", e))
                        .unwrap_or_else(|_| "\"error\"".into());
                    let body = format!(
                        r#"{{"accepted":false,"action":"remove-auto-passthrough","error":{}}}"#,
                        msg
                    );
                    write_json(&mut stream, 500, "Internal Server Error", &body);
                }
            }
        }
        ("POST", "/api/actions/restart") => {
            if metrics.trigger_restart() {
                write_json(
                    &mut stream,
                    202,
                    "Accepted",
                    r#"{"accepted":true,"action":"restart"}"#,
                );
            } else {
                write_json(
                    &mut stream,
                    409,
                    "Conflict",
                    r#"{"accepted":false,"action":"restart","error":"restart is only supported when running under tidecache-tray"}"#,
                );
            }
        }
        _ => {
            write_json(&mut stream, 404, "Not Found", r#"{"error":"not found"}"#);
        }
    }
}

fn collect_log_dtos(
    logger: Option<&Logger>,
    level: LogLevel,
    limit: usize,
    query: Option<&str>,
) -> Vec<LogEntryDto> {
    let Some(logger) = logger else {
        return Vec::new();
    };
    logger
        .recent(level, limit, query)
        .into_iter()
        .map(|e| LogEntryDto {
            seq: e.seq,
            timestamp_ms: e.timestamp_ms,
            level: e.level.as_str().to_string(),
            module: e.module,
            message: e.message,
        })
        .collect()
}

fn write_json(stream: &mut TcpStream, code: u16, reason: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n{}",
        code,
        reason,
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

/// Minimal zero-dep HTTP client for CLI (`status` / `stop` / `trigger`) and future `iced` UI.
pub fn send_ipc_request(
    disc: &InstanceDiscovery,
    method: &str,
    path: &str,
) -> Result<(u16, String)> {
    send_ipc_request_with_body(disc, method, path, None)
}

pub fn send_ipc_post_json(
    disc: &InstanceDiscovery,
    path: &str,
    json_body: &str,
) -> Result<(u16, String)> {
    send_ipc_request_with_body(disc, "POST", path, Some(json_body))
}

fn send_ipc_request_with_body(
    disc: &InstanceDiscovery,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<(u16, String)> {
    let mut stream = TcpStream::connect(("127.0.0.1", disc.port))
        .with_context(|| format!("failed to connect to TideCache IPC on 127.0.0.1:{}", disc.port))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let payload = body.unwrap_or("");
    let content_type = if body.is_some() {
        "Content-Type: application/json\r\n"
    } else {
        ""
    };
    let req = format!(
        "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        method,
        path,
        disc.port,
        disc.token,
        content_type,
        payload.len(),
        payload
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut raw = String::new();
    stream.read_to_string(&mut raw)?;
    let (head, resp_body) = raw
        .split_once("\r\n\r\n")
        .unwrap_or((raw.as_str(), ""));
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    Ok((status, resp_body.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyProvider;
    impl StatusProvider for DummyProvider {
        fn snapshot(&self) -> StatusSnapshot {
            StatusSnapshot {
                pid: 42,
                uptime_secs: 7,
                sync_root: r"E:\Test".into(),
                cold_store: r"F:\Cold".into(),
                cold_store_health: "healthy".into(),
                last_cold_error: None,
                max_cache_bytes: 1024,
                high_watermark_pct: 85,
                low_watermark_pct: 70,
                emergency_watermark_pct: 95,
                estimated_cache_bytes: 512,
                last_scan_ts_ms: 0,
                fetch_requests: 1,
                fetch_aligned: 1,
                fetch_seq_coalesced: 0,
                fetch_req_bytes: 4096,
                fetch_xfer_bytes: 4096,
                fetch_waf: 1.0,
                fetch_dedup: 0,
                fetch_cancel_saved: 0,
                fetch_errors: 0,
                fetch_cancels: 0,
                wb_completed: 2,
                wb_errors: 0,
                ren_propagated: 0,
                del_propagated: 0,
                dirty_pending: 0,
                tbw_today_bytes: 4096,
                tbw_session_bytes: 4096,
                tbw_daily_limit_bytes: 8192,
                tbw_level: "normal".into(),
                ghost_hits: 0,
                rehydration_churn: 0,
                reconcile_running: false,
                evict_running: false,
                last_reconcile: None,
                last_evict: None,
                rules: RulesSummary {
                    pin_extensions: vec!["sav".into()],
                    pin_paths: vec![],
                },
                rules_file: None,
                rules_reload_seq: 0,
                last_rules_reload_error: None,
                config_file: None,
                can_restart: false,
                wb_deferred_locked: 0,
                wb_toctou_retries: 0,
                wb_bytes_written: 0,
                watcher_overflows: 0,
                fetch_align_pad_bytes: 0,
                fetch_readahead_bytes: 0,
                fetch_speculative_confirmed_bytes: 0,
                fetch_raw_ratio: 1.0,
                fetch_overlap_bytes: 0,
                fetch_optional_hint_requests: 0,
                fetch_optional_hint_bytes: 0,
                ram_cache_hits: 0,
                ram_cache_hit_bytes: 0,
                ram_cache_bytes: 0,
                fetch_size_buckets: vec![],
                top_fetch_paths: vec![],
                top_fetch_processes: vec![],
                runtime_config: None,
                log_level: "info".into(),
                profile: "balanced".into(),
                build_rev: "test".into(),
                fetch_queue_coalesced: 0,
                fetch_queue_wait_us: 0,
                fetch_hdd_read_us: 0,
                fetch_cf_execute_us: 0,
                entry_path: String::new(),
                entry_mode: String::new(),
                entry_policy: String::new(),
                entry_active_pids: 0,
                entry_dirty_blocked: false,
                entry_cooldown_secs: None,
                entry_auto_hot_count: 0,
                entry_manual_hot_count: 0,
                entry_auto_cold_count: 0,
                entry_manual_cold_count: 0,
                entry_dirty_block_count: 0,
                entry_ignored_exe_hits: 0,
                entry_usn_checked_count: 0,
                entry_usn_fast_skip_count: 0,
                entry_usn_incremental_count: 0,
                entry_cold_incremental_count: 0,
                entry_last_switch_ms: 0,
                entry_last_trigger: None,
                entry_switching: String::new(),
                entry_active_pid_blocked: false,
                entry_switch_seq: 0,
                entry_last_switch_error: None,
                entry_blocked_items: vec![],
                smart_auto_hot: false,
                update_retreat_state: String::new(),
                auto_passthrough_dirs: vec![],
                cold_penetration_active: false,
                cold_penetration_bytes: 0,
                cold_penetration_requests: 0,
                cold_penetration_process: None,
                cold_penetration_pid: None,
            }
        }
    }

    fn raw_http(port: u16, req: &str) -> (u16, String) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        let (head, body) = resp.split_once("\r\n\r\n").unwrap();
        let code = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (code, body.to_string())
    }

    #[test]
    fn test_ipc_auth_host_check_and_single_flight() {
        let metrics = Arc::new(RuntimeMetrics::new());
        let srv = IpcServer::start(
            PathBuf::from(r"E:\TideCache\test_ipc_root"),
            PathBuf::from(r"F:\Cold"),
            Arc::clone(&metrics),
            None,
            Arc::new(DummyProvider),
            false,
        )
        .unwrap();
        let port = srv.discovery.port;

        // 1. Missing/wrong token -> 401
        let (code, _) = raw_http(
            port,
            &format!("GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", port),
        );
        assert_eq!(code, 401);

        // 2. Forged Host -> 403
        let (code, _) = raw_http(
            port,
            &format!(
                "GET /api/status HTTP/1.1\r\nHost: evil.example\r\nAuthorization: Bearer {}\r\n\r\n",
                srv.discovery.token
            ),
        );
        assert_eq!(code, 403);

        // 3. Valid status -> 200
        let (code, body) = send_ipc_request(&srv.discovery, "GET", "/api/status").unwrap();
        assert_eq!(code, 200);
        let parsed: StatusSnapshot = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed.estimated_cache_bytes, 512);
        assert_eq!(parsed.wb_completed, 2);

        // 4. Single-flight reconcile trigger: first 202, duplicate 409
        let (c1, _) = send_ipc_request(&srv.discovery, "POST", "/api/actions/reconcile").unwrap();
        let (c2, _) = send_ipc_request(&srv.discovery, "POST", "/api/actions/reconcile").unwrap();
        assert_eq!(c1, 202);
        assert_eq!(c2, 409);

        // 5. reload-rules rejected with 409 when no rules_file configured, accepted (202) when set
        let (cr1, _) = send_ipc_request(&srv.discovery, "POST", "/api/actions/reload-rules").unwrap();
        assert_eq!(cr1, 409);
        metrics.set_has_rules_file(true);
        let (cr2, body2) =
            send_ipc_request(&srv.discovery, "POST", "/api/actions/reload-rules").unwrap();
        assert_eq!(cr2, 202);
        assert!(body2.contains("\"prev_seq\":0"));

        // 6. live log-level endpoint rejects invalid input (400) and switches valid levels (200)
        crate::logging::set_global_level(LogLevel::Info);
        let (lc_bad, _) =
            send_ipc_request(&srv.discovery, "POST", "/api/actions/log-level?level=bogus").unwrap();
        assert_eq!(lc_bad, 400);
        assert_eq!(crate::logging::current_global_level(), LogLevel::Info);

        let (lc_missing, _) =
            send_ipc_request(&srv.discovery, "POST", "/api/actions/log-level").unwrap();
        assert_eq!(lc_missing, 400);

        let (lc_dbg, _) =
            send_ipc_request(&srv.discovery, "POST", "/api/actions/log-level?level=debug").unwrap();
        assert_eq!(lc_dbg, 200);
        assert_eq!(crate::logging::current_global_level(), LogLevel::Debug);

        let (lc_info, _) =
            send_ipc_request(&srv.discovery, "POST", "/api/actions/log-level?level=info").unwrap();
        assert_eq!(lc_info, 200);
        assert_eq!(crate::logging::current_global_level(), LogLevel::Info);

        // 7. restart rejected with 409 when can_restart=false, accepted (202) when true
        let (rr1, _) = send_ipc_request(&srv.discovery, "POST", "/api/actions/restart").unwrap();
        assert_eq!(rr1, 409);
        assert!(!metrics.restart_requested());
        metrics.set_can_restart(true);
        let (rr2, body_r2) =
            send_ipc_request(&srv.discovery, "POST", "/api/actions/restart").unwrap();
        assert_eq!(rr2, 202);
        assert!(body_r2.contains("\"action\":\"restart\""));
        assert!(metrics.restart_requested());
        assert!(metrics.pending_shutdown.load(Ordering::SeqCst));

        srv.stop();
    }

    #[test]
    fn test_ipc_async_set_mode_and_track_pid() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_ipc_entry_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let cold_dir = base.join("cold");
        let sync_dir = base.join("sync");
        let entry_dir = base.join("entry");
        std::fs::create_dir_all(&cold_dir).unwrap();
        std::fs::create_dir_all(&sync_dir).unwrap();

        let dirty = crate::writeback::DirtyTracker::new();
        let metrics = Arc::new(RuntimeMetrics::new());
        let access = Arc::new(crate::eviction::AccessTracker::new(0));
        let rules = Arc::new(crate::rules::SharedRules::new(
            crate::rules::RuleEngine::empty(),
        ));
        let tbw = Arc::new(crate::tbw::TbwBudget::new(0, None));
        let fetch = crate::fetch_engine::FetchEngine::new(
            cold_dir.clone(),
            1,
            0,
            access,
            rules,
            tbw,
            false,
        );
        let ctrl = EntryController::new(
            entry_dir.clone(),
            cold_dir.clone(),
            sync_dir.clone(),
            crate::config::EntrySection::default(),
            dirty,
            fetch,
            Arc::clone(&metrics),
            None,
            None,
        );
        ctrl.init_on_startup().unwrap();

        let srv = IpcServer::start_with_entry(
            sync_dir.clone(),
            cold_dir.clone(),
            Arc::clone(&metrics),
            None,
            Arc::new(DummyProvider),
            Some(Arc::clone(&ctrl)),
            false,
        )
        .unwrap();

        // 1. async=true set-mode returns 202 Accepted immediately and completes in background
        let (c_async, b_async) = send_ipc_request(
            &srv.discovery,
            "POST",
            "/api/actions/set-mode?policy=manual_hot&async=true",
        )
        .unwrap();
        assert_eq!(c_async, 202);
        assert!(b_async.contains("\"async\":true"));

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while ctrl.policy() != EntryControlPolicy::ManualHot
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(ctrl.policy(), EntryControlPolicy::ManualHot);
        assert_eq!(ctrl.mode(), crate::entry::EntryMode::Hot);

        // 2. Synchronous set-mode back to auto -> 200 OK
        let (c_auto, b_auto) =
            send_ipc_request(&srv.discovery, "POST", "/api/actions/set-mode?policy=auto").unwrap();
        assert_eq!(c_auto, 200);
        assert!(b_auto.contains("\"policy\":\"auto\""));

        // 3. track-pid endpoint registers PID and responds 200 OK
        let pid_path = format!(
            "/api/actions/track-pid?pid={}&auto_hot=true",
            std::process::id()
        );
        let (c_pid, b_pid) = send_ipc_request(&srv.discovery, "POST", &pid_path).unwrap();
        assert_eq!(c_pid, 200);
        assert!(b_pid.contains("\"tracked\":true"));
        assert_eq!(ctrl.active_pid_count(), 1);

        srv.stop();
        let _ = std::fs::remove_dir(&entry_dir);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_ipc_async_set_mode_foolproofing_closed_loop() {
        struct LiveEntryProvider {
            ctrl: Arc<EntryController>,
        }
        impl StatusProvider for LiveEntryProvider {
            fn snapshot(&self) -> StatusSnapshot {
                let mut snap = DummyProvider.snapshot();
                snap.entry_path = self.ctrl.entry_path().display().to_string();
                snap.entry_mode = self.ctrl.mode().as_str().to_string();
                snap.entry_policy = self.ctrl.policy().as_str().to_string();
                snap.entry_active_pids = self.ctrl.active_pid_count();
                snap.entry_dirty_blocked = self.ctrl.dirty_blocked();
                snap.entry_active_pid_blocked = self.ctrl.active_pid_blocked();
                snap.entry_switch_seq = self.ctrl.switch_seq();
                snap.entry_last_switch_error = self.ctrl.last_switch_error();
                snap.entry_blocked_items = self.ctrl.blocked_items();
                snap.entry_switching = self.ctrl.switching_state().to_string();
                snap
            }
        }

        let base = std::env::temp_dir().join(format!(
            "tidecache_ipc_foolproof_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let cold_dir = base.join("cold");
        let sync_dir = base.join("sync");
        let entry_dir = base.join("entry");
        std::fs::create_dir_all(&cold_dir).unwrap();
        std::fs::create_dir_all(&sync_dir).unwrap();

        let dirty = crate::writeback::DirtyTracker::new();
        let metrics = Arc::new(RuntimeMetrics::new());
        let access = Arc::new(crate::eviction::AccessTracker::new(0));
        let rules = Arc::new(crate::rules::SharedRules::new(
            crate::rules::RuleEngine::empty(),
        ));
        let tbw = Arc::new(crate::tbw::TbwBudget::new(0, None));
        let fetch = crate::fetch_engine::FetchEngine::new(
            cold_dir.clone(),
            1,
            0,
            access,
            rules,
            tbw,
            false,
        );
        let ctrl = EntryController::new(
            entry_dir.clone(),
            cold_dir.clone(),
            sync_dir.clone(),
            crate::config::EntrySection::default(),
            Arc::clone(&dirty),
            fetch,
            Arc::clone(&metrics),
            None,
            None,
        );
        ctrl.init_on_startup().unwrap();

        let srv = IpcServer::start_with_entry(
            sync_dir.clone(),
            cold_dir.clone(),
            Arc::clone(&metrics),
            None,
            Arc::new(LiveEntryProvider {
                ctrl: Arc::clone(&ctrl),
            }),
            Some(Arc::clone(&ctrl)),
            false,
        )
        .unwrap();

        let poll_seq = |disc: &InstanceDiscovery, prev: u64| -> StatusSnapshot {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let (c, b) = send_ipc_request(disc, "GET", "/api/status").unwrap();
                assert_eq!(c, 200);
                let s: StatusSnapshot = serde_json::from_str(&b).unwrap();
                if s.entry_switch_seq > prev || std::time::Instant::now() >= deadline {
                    return s;
                }
                thread::sleep(Duration::from_millis(20));
            }
        };

        // 1. Async switch to ManualHot -> prev_seq returned, status converges to Hot with no error.
        let (c1, b1) = send_ipc_request(
            &srv.discovery,
            "POST",
            "/api/actions/set-mode?policy=manual_hot&async=true",
        )
        .unwrap();
        assert_eq!(c1, 202);
        let v1: serde_json::Value = serde_json::from_str(&b1).unwrap();
        let seq1 = v1["prev_seq"].as_u64().unwrap();
        let st1 = poll_seq(&srv.discovery, seq1);
        assert!(st1.entry_switch_seq > seq1);
        assert_eq!(st1.entry_mode, "hot");
        assert_eq!(st1.entry_policy, "manual_hot");
        assert!(st1.entry_last_switch_error.is_none());

        // 2. Register alive PID, then async ManualCold -> blocked via status snapshot (no silent failure!).
        let pid_url = format!("/api/actions/track-pid?pid={}", std::process::id());
        let (cp, _) = send_ipc_request(&srv.discovery, "POST", &pid_url).unwrap();
        assert_eq!(cp, 200);

        let (c2, b2) = send_ipc_request(
            &srv.discovery,
            "POST",
            "/api/actions/set-mode?policy=manual_cold&async=true",
        )
        .unwrap();
        assert_eq!(c2, 202);
        let v2: serde_json::Value = serde_json::from_str(&b2).unwrap();
        let seq2 = v2["prev_seq"].as_u64().unwrap();
        let st2 = poll_seq(&srv.discovery, seq2);
        assert!(st2.entry_switch_seq > seq2);
        assert_eq!(st2.entry_mode, "hot");
        assert!(st2.entry_active_pid_blocked);
        assert!(st2.entry_last_switch_error.is_some());
        assert!(!st2.entry_blocked_items.is_empty());

        // 3. Async ManualCold with force=true bypasses both active PID & dirty file and clears errors.
        dirty.mark_dirty("saves\\autosave.sav");
        let (c3, b3) = send_ipc_request(
            &srv.discovery,
            "POST",
            "/api/actions/set-mode?policy=manual_cold&force=true&async=true",
        )
        .unwrap();
        assert_eq!(c3, 202);
        let v3: serde_json::Value = serde_json::from_str(&b3).unwrap();
        let seq3 = v3["prev_seq"].as_u64().unwrap();
        let st3 = poll_seq(&srv.discovery, seq3);
        assert!(st3.entry_switch_seq > seq3);
        assert_eq!(st3.entry_mode, "cold");
        assert_eq!(st3.entry_policy, "manual_cold");
        assert!(!st3.entry_active_pid_blocked);
        assert!(!st3.entry_dirty_blocked);
        assert!(st3.entry_last_switch_error.is_none());
        assert!(st3.entry_blocked_items.is_empty());

        srv.stop();
        let _ = std::fs::remove_dir(&entry_dir);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_ipc_remove_auto_passthrough_and_phase12_status_fields() {
        struct Phase12Provider {
            ctrl: Arc<EntryController>,
        }
        impl StatusProvider for Phase12Provider {
            fn snapshot(&self) -> StatusSnapshot {
                let mut snap = DummyProvider.snapshot();
                snap.smart_auto_hot = self.ctrl.smart_auto_hot();
                snap.update_retreat_state = self.ctrl.update_retreat_state().as_str().to_string();
                snap.auto_passthrough_dirs = self.ctrl.auto_passthrough_dirs();
                snap
            }
        }

        let base = std::env::temp_dir().join(format!(
            "tidecache_ipc_phase12_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let cold_dir = base.join("cold");
        let sync_dir = base.join("sync");
        let entry_dir = base.join("entry");
        std::fs::create_dir_all(cold_dir.join("Logs")).unwrap();
        std::fs::create_dir_all(sync_dir.join("Logs")).unwrap();
        std::fs::write(cold_dir.join("Logs\\app.bin"), b"keep").unwrap();

        let dirty = crate::writeback::DirtyTracker::new();
        let metrics = Arc::new(RuntimeMetrics::new());
        let access = Arc::new(crate::eviction::AccessTracker::new(0));
        let rules = Arc::new(crate::rules::SharedRules::new(
            crate::rules::RuleEngine::empty(),
        ));
        let tbw = Arc::new(crate::tbw::TbwBudget::new(0, None));
        let fetch = crate::fetch_engine::FetchEngine::new(
            cold_dir.clone(),
            1,
            0,
            access,
            rules,
            tbw,
            false,
        );
        let mut cfg = crate::config::EntrySection::default();
        cfg.auto_passthrough_threshold_mb = 1;
        let ctrl = EntryController::new(
            entry_dir.clone(),
            cold_dir.clone(),
            sync_dir.clone(),
            cfg,
            Arc::clone(&dirty),
            fetch,
            Arc::clone(&metrics),
            None,
            None,
        );
        ctrl.init_on_startup().unwrap();
        ctrl.auto_passthrough()
            .record_writeback("Logs\\app.bin", 2 * 1024 * 1024);
        let _ = ctrl.set_policy(crate::entry::EntryControlPolicy::ManualHot, false);
        let _ = ctrl.set_policy(crate::entry::EntryControlPolicy::ManualCold, false);

        let srv = IpcServer::start_with_entry(
            sync_dir.clone(),
            cold_dir.clone(),
            Arc::clone(&metrics),
            None,
            Arc::new(Phase12Provider {
                ctrl: Arc::clone(&ctrl),
            }),
            Some(Arc::clone(&ctrl)),
            false,
        )
        .unwrap();

        let (c0, b0) = send_ipc_request(&srv.discovery, "GET", "/api/status").unwrap();
        assert_eq!(c0, 200);
        let s0: StatusSnapshot = serde_json::from_str(&b0).unwrap();
        assert!(s0.smart_auto_hot);
        assert_eq!(s0.auto_passthrough_dirs, vec!["Logs".to_string()]);

        let (c1, b1) = send_ipc_post_json(
            &srv.discovery,
            "/api/actions/remove-auto-passthrough",
            r#"{"dir":"Logs"}"#,
        )
        .unwrap();
        assert_eq!(c1, 200);
        let v1: serde_json::Value = serde_json::from_str(&b1).unwrap();
        assert_eq!(v1["accepted"], true);
        assert_eq!(v1["removed"], true);
        assert!(ctrl.auto_passthrough_dirs().is_empty());
        assert_eq!(std::fs::read(cold_dir.join("Logs\\app.bin")).unwrap(), b"keep");

        srv.stop();
        let _ = std::fs::remove_dir(&entry_dir);
        let _ = std::fs::remove_dir_all(&base);
    }
}
