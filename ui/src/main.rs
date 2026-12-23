#![windows_subsystem = "windows"]

mod i18n;

use i18n::{load_lang_pref, save_lang_pref, Lang};
use iced::widget::canvas::{self, Frame, Geometry, Path as CanvasPath, Stroke};
use iced::widget::{
    button, column, container, progress_bar, row, scrollable, text, text_input, Space,
};
use iced::{
    Background, Border, Color, Element, Length, Point, Rectangle, Renderer, Size, Subscription,
    Task, Theme,
};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

// Light theme palette
const BG_APP: Color = Color::from_rgb(0.953, 0.965, 0.980); // #F3F6FA
const BG_CARD: Color = Color::WHITE;
const BORDER_CARD: Color = Color::from_rgb(0.847, 0.878, 0.918); // #D8E0EA
const TEXT_PRIMARY: Color = Color::from_rgb(0.094, 0.133, 0.184); // #18222F
const TEXT_SECONDARY: Color = Color::from_rgb(0.329, 0.388, 0.467); // #546377
const TEXT_MUTED: Color = Color::from_rgb(0.435, 0.494, 0.573); // #6F7E92
const ACCENT_GREEN: Color = Color::from_rgb(0.098, 0.529, 0.329); // #198754
const ACCENT_AMBER: Color = Color::from_rgb(0.753, 0.427, 0.0); // #C06D00
const ACCENT_RED: Color = Color::from_rgb(0.788, 0.165, 0.165); // #C92A2A
const ACCENT_BLUE: Color = Color::from_rgb(0.098, 0.443, 0.761); // #1971C2
const GRID_LINE: Color = Color::from_rgb(0.902, 0.925, 0.953); // #E6ECF3

fn app_bg_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_APP)),
        text_color: Some(TEXT_PRIMARY),
        ..Default::default()
    }
}

fn card_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_CARD)),
        text_color: Some(TEXT_PRIMARY),
        border: Border {
            color: BORDER_CARD,
            width: 1.0,
            radius: 8.0.into(),
        },
        ..Default::default()
    }
}

fn badge_style(bg: Color, fg: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        background: Some(Background::Color(bg)),
        text_color: Some(fg),
        border: Border {
            color: fg,
            width: 1.0,
            radius: 6.0.into(),
        },
        ..Default::default()
    }
}

#[derive(Debug, Clone, Deserialize)]
struct InstanceDiscovery {
    #[allow(dead_code)]
    pid: u32,
    #[allow(dead_code)]
    guid_short: String,
    #[allow(dead_code)]
    sync_root: PathBuf,
    #[allow(dead_code)]
    cold_store: PathBuf,
    port: u16,
    token: String,
    #[allow(dead_code)]
    started_at_ms: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
struct RulesSummary {
    pin_extensions: Vec<String>,
    pin_paths: Vec<String>,
    never_cache_extensions: Vec<String>,
    never_cache_paths: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
struct StatusSnapshot {
    pid: u32,
    uptime_secs: u64,
    sync_root: String,
    cold_store: String,
    cold_store_health: String,
    last_cold_error: Option<String>,
    max_cache_bytes: u64,
    high_watermark_pct: u8,
    low_watermark_pct: u8,
    emergency_watermark_pct: u8,
    estimated_cache_bytes: u64,
    last_scan_ts_ms: u64,
    fetch_requests: u64,
    fetch_aligned: u64,
    fetch_seq_coalesced: u64,
    fetch_req_bytes: u64,
    fetch_xfer_bytes: u64,
    fetch_waf: f64,
    fetch_dedup: u64,
    fetch_cancel_saved: u64,
    fetch_errors: u64,
    fetch_cancels: u64,
    wb_completed: u64,
    wb_errors: u64,
    ren_propagated: u64,
    del_propagated: u64,
    dirty_pending: usize,
    tbw_today_bytes: u64,
    tbw_session_bytes: u64,
    tbw_daily_limit_bytes: u64,
    tbw_level: String,
    ghost_hits: u64,
    rehydration_churn: u64,
    reconcile_running: bool,
    evict_running: bool,
    rules: RulesSummary,
    #[serde(default)]
    rules_file: Option<String>,
    #[serde(default)]
    config_file: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct LogEntryDto {
    seq: u64,
    timestamp_ms: u64,
    level: String,
    module: String,
    message: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct TimeSeriesPoint {
    ts_ms: u64,
    hydrated_delta_bytes: u64,
    interval_waf: f64,
    dirty_pending: usize,
    estimated_cache_bytes: u64,
    error_delta: u64,
}

#[derive(Debug, Clone, Default)]
struct RulesEditor {
    initialized: bool,
    loaded_from: String,
    pin_ext: String,
    pin_paths: String,
    nc_ext: String,
    nc_paths: String,
    error: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct ConfigEditor {
    initialized: bool,
    loaded_from: String,
    max_cache_mb: String,
    daily_budget_mb: String,
    low_watermark: String,
    high_watermark: String,
    emergency_watermark: String,
    min_residency_secs: String,
    never_cache_idle_secs: String,
    evict_interval_secs: String,
    log_level: String,
    error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Overview,
    Trends,
    Config,
    Logs,
}

#[derive(Debug, Clone)]
struct PollResult {
    status: Option<StatusSnapshot>,
    logs: Vec<LogEntryDto>,
    series: Vec<TimeSeriesPoint>,
    error: Option<String>,
}

#[derive(Debug, Clone)]
enum Message {
    Tick,
    Polled(PollResult),
    SwitchTab(Tab),
    ToggleLang,
    LogLevelFilter(String),
    LogSearchChanged(String),
    Action(&'static str),
    ActionDone(String),
    ExportDiagBundle,
    // Rules editor
    PinExtChanged(String),
    PinPathsChanged(String),
    NcExtChanged(String),
    NcPathsChanged(String),
    SaveAndReloadRules,
    ReloadRulesFromDisk,
    // Config editor
    CfgMaxCacheChanged(String),
    CfgTbwBudgetChanged(String),
    CfgLowWmChanged(String),
    CfgHighWmChanged(String),
    CfgEmergWmChanged(String),
    CfgMinResChanged(String),
    CfgNcIdleChanged(String),
    CfgEvictIntChanged(String),
    CfgLogLevelChanged(String),
    SaveConfig,
    ReloadConfigFromDisk,
}

struct TideUi {
    discovery: Option<InstanceDiscovery>,
    discovery_path: Option<PathBuf>,
    tab: Tab,
    lang: Lang,
    status: Option<StatusSnapshot>,
    logs: Vec<LogEntryDto>,
    series: Vec<TimeSeriesPoint>,
    log_level: String,
    log_query: String,
    conn_error: Option<String>,
    toast: Option<(String, bool)>, // (message, is_error)
    rules_ed: RulesEditor,
    cfg_ed: ConfigEditor,
}

fn find_discovery(explicit: Option<&Path>) -> Option<(PathBuf, InstanceDiscovery)> {
    if let Some(p) = explicit {
        if let Ok(raw) = std::fs::read_to_string(p) {
            if let Ok(info) = serde_json::from_str::<InstanceDiscovery>(&raw) {
                return Some((p.to_path_buf(), info));
            }
        }
    }
    let dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("TideCache")
        .join("instances");
    let entries = std::fs::read_dir(dir).ok()?;
    for e in entries.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) == Some("json") {
            if let Ok(raw) = std::fs::read_to_string(&p) {
                if let Ok(info) = serde_json::from_str::<InstanceDiscovery>(&raw) {
                    return Some((p, info));
                }
            }
        }
    }
    None
}

fn default_config_path() -> PathBuf {
    if let Some(base) = std::env::var_os("APPDATA") {
        PathBuf::from(base).join("TideCache").join("config.toml")
    } else {
        PathBuf::from("config.toml")
    }
}

fn default_rules_path() -> PathBuf {
    if let Some(base) = std::env::var_os("APPDATA") {
        PathBuf::from(base).join("TideCache").join("rules.toml")
    } else {
        PathBuf::from("rules.toml")
    }
}

fn split_strict_csv(s: &str) -> Vec<&str> {
    s.split([',', '，', '\n'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect()
}

fn push_unique(out: &mut Vec<String>, item: String) {
    if !out.contains(&item) {
        out.push(item);
    }
}

fn parse_and_validate_extensions(
    label: &str,
    raw: &str,
    lang: Lang,
) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for tok in split_strict_csv(raw) {
        if tok.contains(';') {
            return Err(lang.err_semicolon_ext(label, tok));
        }
        if !tok.starts_with('.') {
            return Err(lang.err_missing_dot(label, tok));
        }
        let body = &tok[1..];
        if body.is_empty() || body.len() > 15 {
            return Err(lang.err_ext_len(label, tok));
        }
        if !body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(lang.err_ext_chars(label, tok));
        }
        push_unique(&mut out, tok.to_ascii_lowercase());
    }
    Ok(out)
}

fn parse_and_validate_paths(
    label: &str,
    raw: &str,
    lang: Lang,
) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for tok in split_strict_csv(raw) {
        if tok.contains(';') {
            return Err(lang.err_semicolon_path(label, tok));
        }
        if tok
            .chars()
            .any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '|' | '"'))
        {
            return Err(lang.err_illegal_path(label, tok));
        }
        let norm = tok.replace('\\', "/").trim_start_matches('/').to_string();
        if norm.is_empty() {
            return Err(lang.err_empty_path(label, tok));
        }
        if norm.split('/').any(|seg| seg.is_empty() || seg == "..") {
            return Err(lang.err_bad_segment(label, tok));
        }
        push_unique(&mut out, norm);
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ValidatedRules {
    pin_ext: Vec<String>,
    pin_paths: Vec<String>,
    nc_ext: Vec<String>,
    nc_paths: Vec<String>,
}

fn validate_rules_editor(ed: &RulesEditor, lang: Lang) -> Result<ValidatedRules, String> {
    let pin_ext = parse_and_validate_extensions(
        lang.tr("[pin] extensions", "[pin] 常驻扩展名"),
        &ed.pin_ext,
        lang,
    )?;
    let nc_ext = parse_and_validate_extensions(
        lang.tr("[never_cache] extensions", "[never_cache] 不缓存扩展名"),
        &ed.nc_ext,
        lang,
    )?;
    let pin_paths = parse_and_validate_paths(
        lang.tr("[pin] paths", "[pin] 常驻路径"),
        &ed.pin_paths,
        lang,
    )?;
    let nc_paths = parse_and_validate_paths(
        lang.tr("[never_cache] paths", "[never_cache] 不缓存路径"),
        &ed.nc_paths,
        lang,
    )?;

    for e in &pin_ext {
        if nc_ext.contains(e) {
            return Err(lang.err_conflict_ext(e));
        }
    }
    for p in &pin_paths {
        if nc_paths.contains(p) {
            return Err(lang.err_conflict_path(p));
        }
    }

    Ok(ValidatedRules {
        pin_ext,
        pin_paths,
        nc_ext,
        nc_paths,
    })
}

fn format_csv_list(items: &[String]) -> String {
    items.join(", ")
}

fn format_toml_array(items: &[String]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|s| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    format!("[{}]", quoted.join(", "))
}

fn load_rules_into_editor(path: &Path, fallback: &RulesSummary) -> RulesEditor {
    if let Ok(raw) = std::fs::read_to_string(path) {
        if let Ok(val) = raw.parse::<toml::Value>() {
            let get_arr = |section: &str, key: &str| -> Vec<String> {
                val.get(section)
                    .and_then(|s| s.get(key))
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            return RulesEditor {
                initialized: true,
                loaded_from: path.display().to_string(),
                pin_ext: format_csv_list(&get_arr("pin", "extensions")),
                pin_paths: format_csv_list(&get_arr("pin", "paths")),
                nc_ext: format_csv_list(&get_arr("never_cache", "extensions")),
                nc_paths: format_csv_list(&get_arr("never_cache", "paths")),
                error: None,
            };
        }
    }
    RulesEditor {
        initialized: true,
        loaded_from: path.display().to_string(),
        pin_ext: format_csv_list(&fallback.pin_extensions),
        pin_paths: format_csv_list(&fallback.pin_paths),
        nc_ext: format_csv_list(&fallback.never_cache_extensions),
        nc_paths: format_csv_list(&fallback.never_cache_paths),
        error: None,
    }
}

fn write_rules_toml(path: &Path, vr: &ValidatedRules) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create dir failed: {}", e))?;
    }
    let body = format!(
        "[pin]\nextensions = {}\npaths = {}\n\n[never_cache]\nextensions = {}\npaths = {}\n",
        format_toml_array(&vr.pin_ext),
        format_toml_array(&vr.pin_paths),
        format_toml_array(&vr.nc_ext),
        format_toml_array(&vr.nc_paths),
    );
    body.parse::<toml::Value>()
        .map_err(|e| format!("invalid TOML generated: {}", e))?;
    std::fs::write(path, body).map_err(|e| format!("write rules.toml failed: {}", e))?;
    Ok(())
}

fn load_config_into_editor(path: &Path, status: Option<&StatusSnapshot>) -> ConfigEditor {
    let mut ed = ConfigEditor {
        initialized: true,
        loaded_from: path.display().to_string(),
        max_cache_mb: status
            .map(|s| (s.max_cache_bytes / (1024 * 1024)).to_string())
            .unwrap_or_else(|| "51200".into()),
        daily_budget_mb: status
            .map(|s| (s.tbw_daily_limit_bytes / (1024 * 1024)).to_string())
            .unwrap_or_else(|| "20480".into()),
        low_watermark: status
            .map(|s| s.low_watermark_pct.to_string())
            .unwrap_or_else(|| "70".into()),
        high_watermark: status
            .map(|s| s.high_watermark_pct.to_string())
            .unwrap_or_else(|| "85".into()),
        emergency_watermark: status
            .map(|s| s.emergency_watermark_pct.to_string())
            .unwrap_or_else(|| "95".into()),
        min_residency_secs: "120".into(),
        never_cache_idle_secs: "30".into(),
        evict_interval_secs: "10".into(),
        log_level: "info".into(),
        error: None,
    };

    if let Ok(raw) = std::fs::read_to_string(path) {
        if let Ok(val) = raw.parse::<toml::Value>() {
            if let Some(v) = val.get("cache").and_then(|c| c.get("max_cache_mb")).and_then(|x| x.as_integer()) {
                ed.max_cache_mb = v.to_string();
            }
            if let Some(v) = val.get("cache").and_then(|c| c.get("low_watermark")).and_then(|x| x.as_integer()) {
                ed.low_watermark = v.to_string();
            }
            if let Some(v) = val.get("cache").and_then(|c| c.get("high_watermark")).and_then(|x| x.as_integer()) {
                ed.high_watermark = v.to_string();
            }
            if let Some(v) = val.get("cache").and_then(|c| c.get("emergency_watermark")).and_then(|x| x.as_integer()) {
                ed.emergency_watermark = v.to_string();
            }
            if let Some(v) = val.get("cache").and_then(|c| c.get("min_residency_secs")).and_then(|x| x.as_integer()) {
                ed.min_residency_secs = v.to_string();
            }
            if let Some(v) = val.get("cache").and_then(|c| c.get("never_cache_idle_secs")).and_then(|x| x.as_integer()) {
                ed.never_cache_idle_secs = v.to_string();
            }
            if let Some(v) = val.get("cache").and_then(|c| c.get("evict_interval_secs")).and_then(|x| x.as_integer()) {
                ed.evict_interval_secs = v.to_string();
            }
            if let Some(v) = val.get("tbw").and_then(|c| c.get("daily_budget_mb")).and_then(|x| x.as_integer()) {
                ed.daily_budget_mb = v.to_string();
            }
            if let Some(v) = val.get("logging").and_then(|c| c.get("level")).and_then(|x| x.as_str()) {
                ed.log_level = v.to_string();
            }
        }
    }
    ed
}

fn save_config_toml(path: &Path, ed: &ConfigEditor) -> Result<(), String> {
    let parse_u64 = |label: &str, s: &str| -> Result<i64, String> {
        let v: u64 = s
            .trim()
            .parse()
            .map_err(|_| format!("{} must be a non-negative integer", label))?;
        Ok(v as i64)
    };
    let max_cache_mb = parse_u64("Max Cache (MiB)", &ed.max_cache_mb)?;
    let daily_budget_mb = parse_u64("Daily TBW Budget (MiB)", &ed.daily_budget_mb)?;
    let low = parse_u64("Low Watermark (%)", &ed.low_watermark)?;
    let high = parse_u64("High Watermark (%)", &ed.high_watermark)?;
    let emerg = parse_u64("Emergency Watermark (%)", &ed.emergency_watermark)?;
    let min_res = parse_u64("Min Residency (s)", &ed.min_residency_secs)?;
    let nc_idle = parse_u64("NeverCache Idle (s)", &ed.never_cache_idle_secs)?;
    let evict_int = parse_u64("Evict Interval (s)", &ed.evict_interval_secs)?;

    if max_cache_mb != 0 && !(16..=16_777_216).contains(&max_cache_mb) {
        return Err("Max Cache (MiB) must be 0 (unlimited) or between 16 and 16777216".into());
    }
    if daily_budget_mb != 0 && !(16..=16_777_216).contains(&daily_budget_mb) {
        return Err("Daily TBW Budget (MiB) must be 0 (unlimited) or between 16 and 16777216".into());
    }
    if !(1 <= low && low < high && high <= emerg && emerg <= 100) {
        return Err(format!(
            "Watermarks must satisfy 1 <= low < high <= emergency <= 100 (got {}/{}/{})",
            low, high, emerg
        ));
    }
    if min_res > 604_800 {
        return Err("Min Residency (s) must be <= 604800 (7 days)".into());
    }
    if nc_idle > 86_400 {
        return Err("NeverCache Idle (s) must be <= 86400 (1 day)".into());
    }
    if !(1..=3600).contains(&evict_int) {
        return Err("Evict Interval (s) must be between 1 and 3600".into());
    }
    let lvl = ed.log_level.trim().to_ascii_lowercase();
    if !matches!(lvl.as_str(), "off" | "error" | "warn" | "info" | "debug") {
        return Err("Log Level must be one of: off, error, warn, info, debug".into());
    }

    let mut root: toml::Value = if path.exists() {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("read config.toml failed: {}", e))?;
        raw.parse::<toml::Value>()
            .map_err(|e| format!("parse existing config.toml failed: {}", e))?
    } else {
        toml::Value::Table(toml::map::Map::new())
    };

    let tbl = root
        .as_table_mut()
        .ok_or_else(|| "config.toml root is not a TOML table".to_string())?;

    fn ensure_table<'a>(
        m: &'a mut toml::map::Map<String, toml::Value>,
        key: &str,
    ) -> &'a mut toml::map::Map<String, toml::Value> {
        m.entry(key.to_string())
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
            .as_table_mut()
            .unwrap()
    }

    {
        let cache = ensure_table(tbl, "cache");
        cache.insert("max_cache_mb".into(), toml::Value::Integer(max_cache_mb));
        cache.insert("low_watermark".into(), toml::Value::Integer(low));
        cache.insert("high_watermark".into(), toml::Value::Integer(high));
        cache.insert("emergency_watermark".into(), toml::Value::Integer(emerg));
        cache.insert("min_residency_secs".into(), toml::Value::Integer(min_res));
        cache.insert("never_cache_idle_secs".into(), toml::Value::Integer(nc_idle));
        cache.insert("evict_interval_secs".into(), toml::Value::Integer(evict_int));
    }
    {
        let tbw = ensure_table(tbl, "tbw");
        tbw.insert("daily_budget_mb".into(), toml::Value::Integer(daily_budget_mb));
    }
    {
        let logging = ensure_table(tbl, "logging");
        logging.insert("level".into(), toml::Value::String(lvl));
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create dir failed: {}", e))?;
    }
    let out = toml::to_string_pretty(&root).map_err(|e| format!("serialize TOML failed: {}", e))?;
    std::fs::write(path, out).map_err(|e| format!("write config.toml failed: {}", e))?;
    Ok(())
}

fn http_req(disc: &InstanceDiscovery, method: &str, path: &str) -> Result<(u16, String), String> {
    let mut s = TcpStream::connect(("127.0.0.1", disc.port))
        .map_err(|e| format!("IPC connect failed: {}", e))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(3)));
    let req = format!(
        "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        method, path, disc.port, disc.token
    );
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut raw = String::new();
    s.read_to_string(&mut raw).map_err(|e| e.to_string())?;
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw.as_str(), ""));
    let code = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(0);
    Ok((code, body.to_string()))
}

fn do_poll(
    disc_opt: Option<InstanceDiscovery>,
    disc_path: Option<PathBuf>,
    level: String,
    query: String,
) -> PollResult {
    let disc = match disc_opt.or_else(|| find_discovery(disc_path.as_deref()).map(|(_, d)| d)) {
        Some(d) => d,
        None => {
            return PollResult {
                status: None,
                logs: Vec::new(),
                series: Vec::new(),
                error: Some("No running TideCache instance found".into()),
            };
        }
    };

    let status = match http_req(&disc, "GET", "/api/status") {
        Ok((200, body)) => serde_json::from_str::<StatusSnapshot>(&body).ok(),
        Ok((code, body)) => {
            return PollResult {
                status: None,
                logs: Vec::new(),
                series: Vec::new(),
                error: Some(format!("HTTP {}: {}", code, body)),
            };
        }
        Err(e) => {
            return PollResult {
                status: None,
                logs: Vec::new(),
                series: Vec::new(),
                error: Some(e),
            };
        }
    };

    let log_path = format!(
        "/api/logs?level={}&limit=200&q={}",
        level.to_lowercase(),
        query.replace(' ', "+")
    );
    let logs = http_req(&disc, "GET", &log_path)
        .ok()
        .and_then(|(c, b)| {
            if c == 200 {
                serde_json::from_str(&b).ok()
            } else {
                None
            }
        })
        .unwrap_or_default();

    let series = http_req(&disc, "GET", "/api/timeseries?limit=180")
        .ok()
        .and_then(|(c, b)| {
            if c == 200 {
                serde_json::from_str(&b).ok()
            } else {
                None
            }
        })
        .unwrap_or_default();

    PollResult {
        status,
        logs,
        series,
        error: None,
    }
}

fn parse_discovery_arg() -> Option<PathBuf> {
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--discovery" {
            return args.get(i + 1).map(PathBuf::from);
        }
        i += 1;
    }
    None
}

impl TideUi {
    fn new() -> (Self, Task<Message>) {
        let arg_path = parse_discovery_arg();
        let found = find_discovery(arg_path.as_deref());
        let (discovery_path, discovery) = match found {
            Some((p, d)) => (Some(p), Some(d)),
            None => (arg_path, None),
        };
        let ui = Self {
            discovery,
            discovery_path,
            tab: Tab::Overview,
            lang: load_lang_pref(),
            status: None,
            logs: Vec::new(),
            series: Vec::new(),
            log_level: "INFO".to_string(),
            log_query: String::new(),
            conn_error: None,
            toast: None,
            rules_ed: RulesEditor::default(),
            cfg_ed: ConfigEditor::default(),
        };
        let task = ui.spawn_poll();
        (ui, task)
    }

    fn active_rules_path(&self) -> PathBuf {
        self.status
            .as_ref()
            .and_then(|s| s.rules_file.as_ref())
            .map(PathBuf::from)
            .unwrap_or_else(default_rules_path)
    }

    fn active_config_path(&self) -> PathBuf {
        self.status
            .as_ref()
            .and_then(|s| s.config_file.as_ref())
            .map(PathBuf::from)
            .unwrap_or_else(default_config_path)
    }

    fn ensure_editors_loaded(&mut self) {
        if let Some(ref s) = self.status {
            if !self.rules_ed.initialized {
                let rp = s
                    .rules_file
                    .as_ref()
                    .map(PathBuf::from)
                    .unwrap_or_else(default_rules_path);
                self.rules_ed = load_rules_into_editor(&rp, &s.rules);
            }
            if !self.cfg_ed.initialized {
                let cp = s
                    .config_file
                    .as_ref()
                    .map(PathBuf::from)
                    .unwrap_or_else(default_config_path);
                self.cfg_ed = load_config_into_editor(&cp, Some(s));
            }
        }
    }

    fn spawn_poll(&self) -> Task<Message> {
        let disc = self.discovery.clone();
        let path = self.discovery_path.clone();
        let level = self.log_level.clone();
        let query = self.log_query.clone();
        Task::perform(
            async move { do_poll(disc, path, level, query) },
            Message::Polled,
        )
    }

    fn title(&self) -> String {
        match &self.status {
            Some(s) => format!(
                "TideCache Dashboard — {} ({})",
                s.cold_store_health, s.tbw_level
            ),
            None => "TideCache Dashboard".to_string(),
        }
    }

    fn update(&mut self, msg: Message) -> Task<Message> {
        match msg {
            Message::Tick => self.spawn_poll(),
            Message::Polled(res) => {
                if let Some(s) = res.status {
                    self.status = Some(s);
                    self.logs = res.logs;
                    self.series = res.series;
                    self.conn_error = None;
                    self.ensure_editors_loaded();
                } else {
                    self.conn_error = res.error;
                    self.discovery = find_discovery(self.discovery_path.as_deref()).map(|(_, d)| d);
                }
                Task::none()
            }
            Message::SwitchTab(t) => {
                self.tab = t;
                if t == Tab::Config {
                    self.ensure_editors_loaded();
                }
                Task::none()
            }
            Message::ToggleLang => {
                self.lang = self.lang.toggle();
                save_lang_pref(self.lang);
                self.rules_ed.error = None;
                self.cfg_ed.error = None;
                self.toast = None;
                Task::none()
            }
            Message::LogLevelFilter(lvl) => {
                self.log_level = lvl;
                self.spawn_poll()
            }
            Message::LogSearchChanged(q) => {
                self.log_query = q;
                self.spawn_poll()
            }
            Message::Action(endpoint) => {
                let Some(disc) = self.discovery.clone() else {
                    self.toast = Some(("No active TideCache connection".into(), true));
                    return Task::none();
                };
                Task::perform(
                    async move {
                        match http_req(&disc, "POST", endpoint) {
                            Ok((c, b)) => format!("{} -> HTTP {} {}", endpoint, c, b),
                            Err(e) => format!("ERR: Action failed: {}", e),
                        }
                    },
                    Message::ActionDone,
                )
            }
            Message::ActionDone(t) => {
                let is_err = t.starts_with("ERR:");
                let clean = t.strip_prefix("ERR: ").unwrap_or(&t).to_string();
                self.toast = Some((clean, is_err));
                self.spawn_poll()
            }
            Message::ExportDiagBundle => {
                let Some(disc) = self.discovery.clone() else {
                    self.toast = Some(("No active TideCache connection".into(), true));
                    return Task::none();
                };
                Task::perform(
                    async move {
                        match http_req(&disc, "GET", "/api/diag-bundle") {
                            Ok((200, body)) => {
                                let out = std::env::var_os("LOCALAPPDATA")
                                    .map(PathBuf::from)
                                    .unwrap_or_else(std::env::temp_dir)
                                    .join("TideCache")
                                    .join("logs")
                                    .join("diag-bundle.json");
                                if let Some(parent) = out.parent() {
                                    let _ = std::fs::create_dir_all(parent);
                                }
                                match std::fs::write(&out, body) {
                                    Ok(()) => format!("Saved diag bundle: {}", out.display()),
                                    Err(e) => format!("ERR: Failed to save diag bundle: {}", e),
                                }
                            }
                            Ok((c, b)) => format!("ERR: Export failed HTTP {}: {}", c, b),
                            Err(e) => format!("ERR: Export failed: {}", e),
                        }
                    },
                    Message::ActionDone,
                )
            }
            Message::PinExtChanged(v) => {
                self.rules_ed.pin_ext = v;
                self.rules_ed.error = None;
                Task::none()
            }
            Message::PinPathsChanged(v) => {
                self.rules_ed.pin_paths = v;
                self.rules_ed.error = None;
                Task::none()
            }
            Message::NcExtChanged(v) => {
                self.rules_ed.nc_ext = v;
                self.rules_ed.error = None;
                Task::none()
            }
            Message::NcPathsChanged(v) => {
                self.rules_ed.nc_paths = v;
                self.rules_ed.error = None;
                Task::none()
            }
            Message::SaveAndReloadRules => {
                let vr = match validate_rules_editor(&self.rules_ed, self.lang) {
                    Ok(v) => v,
                    Err(e) => {
                        self.rules_ed.error = Some(e.clone());
                        self.toast = Some((e, true));
                        return Task::none();
                    }
                };
                let path = self.active_rules_path();
                if let Err(e) = write_rules_toml(&path, &vr) {
                    self.rules_ed.error = Some(e.clone());
                    self.toast = Some((e, true));
                    return Task::none();
                }
                // Write normalized, deduplicated values back so the user sees the clean result.
                self.rules_ed.pin_ext = format_csv_list(&vr.pin_ext);
                self.rules_ed.pin_paths = format_csv_list(&vr.pin_paths);
                self.rules_ed.nc_ext = format_csv_list(&vr.nc_ext);
                self.rules_ed.nc_paths = format_csv_list(&vr.nc_paths);
                self.rules_ed.error = None;
                self.rules_ed.loaded_from = path.display().to_string();
                let disc_opt = self.discovery.clone();
                Task::perform(
                    async move {
                        if let Some(disc) = disc_opt {
                            match http_req(&disc, "POST", "/api/actions/reload-rules") {
                                Ok((c, _)) if c == 200 || c == 202 => {
                                    format!("Saved & hot-reloaded rules: {}", path.display())
                                }
                                Ok((c, b)) => format!(
                                    "Saved {}, reload returned HTTP {}: {}",
                                    path.display(),
                                    c,
                                    b
                                ),
                                Err(e) => format!("Saved {}, reload failed: {}", path.display(), e),
                            }
                        } else {
                            format!("Saved rules: {} (no daemon connected)", path.display())
                        }
                    },
                    Message::ActionDone,
                )
            }
            Message::ReloadRulesFromDisk => {
                let path = self.active_rules_path();
                let fallback = self
                    .status
                    .as_ref()
                    .map(|s| s.rules.clone())
                    .unwrap_or_default();
                self.rules_ed = load_rules_into_editor(&path, &fallback);
                self.toast = Some((format!("Loaded rules from {}", path.display()), false));
                Task::none()
            }
            Message::CfgMaxCacheChanged(v) => {
                self.cfg_ed.max_cache_mb = v;
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgTbwBudgetChanged(v) => {
                self.cfg_ed.daily_budget_mb = v;
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgLowWmChanged(v) => {
                self.cfg_ed.low_watermark = v;
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgHighWmChanged(v) => {
                self.cfg_ed.high_watermark = v;
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgEmergWmChanged(v) => {
                self.cfg_ed.emergency_watermark = v;
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgMinResChanged(v) => {
                self.cfg_ed.min_residency_secs = v;
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgNcIdleChanged(v) => {
                self.cfg_ed.never_cache_idle_secs = v;
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgEvictIntChanged(v) => {
                self.cfg_ed.evict_interval_secs = v;
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgLogLevelChanged(v) => {
                self.cfg_ed.log_level = v;
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::SaveConfig => {
                let path = self.active_config_path();
                match save_config_toml(&path, &self.cfg_ed) {
                    Ok(()) => {
                        self.cfg_ed.error = None;
                        self.cfg_ed.loaded_from = path.display().to_string();
                        self.toast = Some((
                            format!("Saved {} — restart TideCache to apply", path.display()),
                            false,
                        ));
                    }
                    Err(e) => {
                        self.cfg_ed.error = Some(e.clone());
                        self.toast = Some((e, true));
                    }
                }
                Task::none()
            }
            Message::ReloadConfigFromDisk => {
                let path = self.active_config_path();
                self.cfg_ed = load_config_into_editor(&path, self.status.as_ref());
                self.toast = Some((format!("Reloaded {}", path.display()), false));
                Task::none()
            }
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        iced::time::every(Duration::from_secs(2)).map(|_| Message::Tick)
    }

    fn theme(&self) -> Theme {
        Theme::Light
    }

    fn view(&self) -> Element<'_, Message> {
        let lang = self.lang;
        let nav = container(
            row![
                text("TideCache").size(18).color(TEXT_PRIMARY),
                Space::with_width(10),
                tab_btn(lang.tr("Overview", "概览"), Tab::Overview, self.tab),
                tab_btn(lang.tr("Trends (1h)", "趋势 (1h)"), Tab::Trends, self.tab),
                tab_btn(lang.tr("Rules & Config", "规则与配置"), Tab::Config, self.tab),
                tab_btn(lang.tr("Logs", "日志"), Tab::Logs, self.tab),
                Space::with_width(Length::Fill),
                button(text(lang.toggle_label()).size(12))
                    .style(button::secondary)
                    .padding([6, 10])
                    .on_press(Message::ToggleLang),
                button(text(lang.tr("Sync Now", "立即同步")).size(12))
                    .style(button::secondary)
                    .on_press(Message::Action("/api/actions/reconcile")),
                button(text(lang.tr("Reclaim", "回收空间")).size(12))
                    .style(button::secondary)
                    .on_press(Message::Action("/api/actions/evict")),
                button(text(lang.tr("Quit Safely", "安全退出")).size(12))
                    .style(button::danger)
                    .on_press(Message::Action("/api/actions/shutdown")),
            ]
            .spacing(6)
            .align_y(iced::Alignment::Center),
        )
        .padding([10, 14])
        .width(Length::Fill)
        .style(card_style);

        let body: Element<'_, Message> = if let Some(ref err) = self.conn_error {
            container(
                column![
                    text(lang.tr(
                        "Disconnected from TideCache daemon",
                        "未连接到 TideCache 后台服务"
                    ))
                    .size(20)
                    .color(TEXT_PRIMARY),
                    text(err).size(14).color(ACCENT_RED),
                    text(lang.tr(
                        "Start tidecache-tray.exe or `tidecache mount` to connect automatically.",
                        "启动 tidecache-tray.exe 或执行 `tidecache mount` 后将自动连接。"
                    ))
                    .size(13)
                    .color(TEXT_SECONDARY),
                ]
                .spacing(8),
            )
            .padding(24)
            .width(Length::Fill)
            .style(card_style)
            .into()
        } else if let Some(ref s) = self.status {
            match self.tab {
                Tab::Overview => view_overview(s, lang),
                Tab::Trends => view_trends(&self.series, lang),
                Tab::Config => view_config(s, &self.rules_ed, &self.cfg_ed, lang),
                Tab::Logs => view_logs(&self.logs, &self.log_level, &self.log_query, lang),
            }
        } else {
            container(
                text(lang.tr("Connecting to TideCache IPC...", "正在连接 TideCache IPC..."))
                    .size(14)
                    .color(TEXT_SECONDARY),
            )
            .padding(24)
            .width(Length::Fill)
            .style(card_style)
            .into()
        };

        let footer = match &self.toast {
            Some((msg, true)) => text(msg).size(12).color(ACCENT_RED),
            Some((msg, false)) => text(msg).size(12).color(ACCENT_GREEN),
            None => text(lang.tr(
                "Light theme · Read-only IPC polling (2s) · 0 HDD wakeups",
                "浅色主题 · 只读 IPC 轮询 (2s) · 零机械盘唤醒",
            ))
            .size(12)
            .color(TEXT_MUTED),
        };

        let content = column![nav, body, footer].spacing(12).padding(16);
        container(content)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(app_bg_style)
            .into()
    }
}

fn tab_btn(label: &str, target: Tab, active: Tab) -> Element<'_, Message> {
    let btn = button(text(label).size(13)).padding([6, 12]);
    if target == active {
        btn.style(button::primary)
            .on_press(Message::SwitchTab(target))
            .into()
    } else {
        btn.style(button::secondary)
            .on_press(Message::SwitchTab(target))
            .into()
    }
}

fn fmt_mib_or_gib(bytes: u64) -> String {
    let mib = bytes as f64 / (1024.0 * 1024.0);
    if mib >= 1024.0 {
        format!("{:.2} GiB", mib / 1024.0)
    } else {
        format!("{:.2} MiB", mib)
    }
}

fn card<'a>(title: &'a str, value: String, sub: String) -> Element<'a, Message> {
    container(
        column![
            text(title).size(11).color(TEXT_SECONDARY),
            text(value).size(22).color(TEXT_PRIMARY),
            text(sub).size(11).color(TEXT_MUTED),
        ]
        .spacing(4),
    )
    .padding(14)
    .width(Length::FillPortion(1))
    .style(card_style)
    .into()
}

fn view_overview(s: &StatusSnapshot, lang: Lang) -> Element<'_, Message> {
    let cache_ratio = if s.max_cache_bytes > 0 {
        (s.estimated_cache_bytes as f32 / s.max_cache_bytes as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let tbw_ratio = if s.tbw_daily_limit_bytes > 0 {
        (s.tbw_today_bytes as f32 / s.tbw_daily_limit_bytes as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let (health_fg, health_bg) = match s.cold_store_health.as_str() {
        "healthy" => (ACCENT_GREEN, Color::from_rgb(0.91, 0.97, 0.93)),
        "degraded" => (ACCENT_AMBER, Color::from_rgb(0.99, 0.96, 0.89)),
        _ => (ACCENT_RED, Color::from_rgb(0.99, 0.92, 0.92)),
    };

    let top_cards = row![
        card(
            lang.tr("CACHE USED (EST)", "SSD 缓存占用（估算）"),
            fmt_mib_or_gib(s.estimated_cache_bytes),
            if s.max_cache_bytes > 0 {
                format!(
                    "{} {} ({}/{}/{}%)",
                    lang.tr("Quota", "配额"),
                    fmt_mib_or_gib(s.max_cache_bytes),
                    s.low_watermark_pct,
                    s.high_watermark_pct,
                    s.emergency_watermark_pct
                )
            } else {
                lang.tr("No quota limit", "无配额上限").into()
            },
        ),
        card(
            lang.tr("TODAY TBW", "今日 TBW 写入"),
            fmt_mib_or_gib(s.tbw_today_bytes),
            format!(
                "{} · {} {}",
                lang.tbw_level_label(&s.tbw_level),
                lang.tr("Limit", "上限"),
                fmt_mib_or_gib(s.tbw_daily_limit_bytes)
            ),
        ),
        card(
            lang.tr("HYDRATION WAF", "水化写放大 (WAF)"),
            format!("{:.2}x", s.fetch_waf),
            format!(
                "{} {} · {} {}",
                lang.tr("Req", "请求"),
                fmt_mib_or_gib(s.fetch_req_bytes),
                lang.tr("Xfer", "实写"),
                fmt_mib_or_gib(s.fetch_xfer_bytes)
            ),
        ),
        card(
            lang.tr("DIRTY & WRITEBACK", "脏数据与回写"),
            format!(
                "{} {}",
                s.dirty_pending,
                lang.tr("pending", "待回写")
            ),
            format!(
                "wb={} ren={} del={} err={}",
                s.wb_completed, s.ren_propagated, s.del_propagated, s.wb_errors
            ),
        ),
    ]
    .spacing(10);

    let bars = container(
        column![
            row![
                text(lang.tr("Cache Footprint", "缓存空间占用")).size(13).color(TEXT_PRIMARY),
                Space::with_width(Length::Fill),
                text(format!("{:.1}%", cache_ratio * 100.0))
                    .size(13)
                    .color(TEXT_SECONDARY),
            ],
            progress_bar(0.0..=1.0, cache_ratio).height(10),
            Space::with_height(10),
            row![
                text(lang.tr("Daily TBW Budget", "每日 TBW 预算")).size(13).color(TEXT_PRIMARY),
                Space::with_width(Length::Fill),
                text(format!("{:.1}%", tbw_ratio * 100.0))
                    .size(13)
                    .color(TEXT_SECONDARY),
            ],
            progress_bar(0.0..=1.0, tbw_ratio).height(10),
        ]
        .spacing(6),
    )
    .padding(16)
    .style(card_style);

    let health_badge = container(
        text(format!(
            "{}: {}",
            lang.tr("Cold Store", "冷盘状态"),
            lang.health_label(&s.cold_store_health)
        ))
        .size(12)
        .color(health_fg),
    )
    .padding([4, 10])
    .style(badge_style(health_bg, health_fg));

    let meta = container(
        column![
            row![
                health_badge,
                Space::with_width(12),
                text(format!("PID {} · Uptime {}s", s.pid, s.uptime_secs))
                    .size(12)
                    .color(TEXT_SECONDARY),
                Space::with_width(Length::Fill),
                text(format!(
                    "Ghost hits: {} · Churn: {}",
                    s.ghost_hits, s.rehydration_churn
                ))
                .size(12)
                .color(TEXT_SECONDARY),
            ]
            .align_y(iced::Alignment::Center),
            Space::with_height(4),
            text(format!("Sync Root:  {}", s.sync_root))
                .size(12)
                .color(TEXT_SECONDARY),
            text(format!("Cold Store: {}", s.cold_store))
                .size(12)
                .color(TEXT_SECONDARY),
            text(format!(
                "Fetch: req={} aligned={} seq_coalesced={} dedup={} cancel_saved={} B err={}",
                s.fetch_requests,
                s.fetch_aligned,
                s.fetch_seq_coalesced,
                s.fetch_dedup,
                s.fetch_cancel_saved,
                s.fetch_errors
            ))
            .size(12)
            .color(TEXT_MUTED),
        ]
        .spacing(4),
    )
    .padding(16)
    .style(card_style);

    column![top_cards, bars, meta].spacing(12).into()
}

struct SeriesChart {
    values: Vec<f32>,
    stroke: Color,
}

impl<Message> canvas::Program<Message> for SeriesChart {
    type State = ();

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: iced::mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let bg = CanvasPath::rectangle(Point::ORIGIN, bounds.size());
        frame.fill(&bg, Color::WHITE);
        frame.stroke(
            &bg,
            Stroke::default().with_width(1.0).with_color(BORDER_CARD),
        );

        let w = bounds.width;
        let h = bounds.height;
        for frac in [0.25f32, 0.5, 0.75] {
            let y = h * frac;
            let grid = CanvasPath::line(Point::new(0.0, y), Point::new(w, y));
            frame.stroke(
                &grid,
                Stroke::default().with_width(1.0).with_color(GRID_LINE),
            );
        }

        if self.values.len() >= 2 {
            let max_v = self
                .values
                .iter()
                .copied()
                .fold(0.001f32, f32::max);
            let n = (self.values.len() - 1) as f32;
            let pad = 8.0f32;
            let usable_h = (h - 2.0 * pad).max(1.0);
            let path = CanvasPath::new(|b| {
                for (i, &v) in self.values.iter().enumerate() {
                    let x = pad + (i as f32 / n) * (w - 2.0 * pad).max(1.0);
                    let y = h - pad - (v / max_v) * usable_h;
                    if i == 0 {
                        b.move_to(Point::new(x, y));
                    } else {
                        b.line_to(Point::new(x, y));
                    }
                }
            });
            frame.stroke(
                &path,
                Stroke::default().with_width(2.0).with_color(self.stroke),
            );
        }
        vec![frame.into_geometry()]
    }
}

fn view_trends(series: &[TimeSeriesPoint], lang: Lang) -> Element<'_, Message> {
    let hyd: Vec<f32> = series
        .iter()
        .map(|p| p.hydrated_delta_bytes as f32 / 1024.0)
        .collect();
    let cache: Vec<f32> = series
        .iter()
        .map(|p| p.estimated_cache_bytes as f32 / (1024.0 * 1024.0))
        .collect();
    let waf: Vec<f32> = series.iter().map(|p| p.interval_waf as f32).collect();

    column![
        text(format!(
            "{} — {} {}",
            lang.tr(
                "Hydrated Bytes / 10s Interval (KiB)",
                "10秒水化流量 (KiB)"
            ),
            series.len(),
            lang.tr("samples", "个采样点")
        ))
        .size(13)
        .color(TEXT_PRIMARY),
        canvas::Canvas::new(SeriesChart {
            values: hyd,
            stroke: ACCENT_BLUE
        })
        .width(Length::Fill)
        .height(Length::Fixed(118.0)),
        text(lang.tr(
            "Estimated Cache Footprint (MiB)",
            "估算缓存占用 (MiB)"
        ))
        .size(13)
        .color(TEXT_PRIMARY),
        canvas::Canvas::new(SeriesChart {
            values: cache,
            stroke: ACCENT_GREEN
        })
        .width(Length::Fill)
        .height(Length::Fixed(118.0)),
        text(lang.tr("Interval WAF", "区间写放大 WAF"))
            .size(13)
            .color(TEXT_PRIMARY),
        canvas::Canvas::new(SeriesChart {
            values: waf,
            stroke: ACCENT_AMBER
        })
        .width(Length::Fill)
        .height(Length::Fixed(118.0)),
    ]
    .spacing(8)
    .into()
}

fn field_row<'a>(
    label: &'a str,
    placeholder: &'a str,
    value: &'a str,
    on_change: fn(String) -> Message,
) -> Element<'a, Message> {
    column![
        text(label).size(12).color(TEXT_SECONDARY),
        text_input(placeholder, value)
            .on_input(on_change)
            .size(13)
            .padding(7),
    ]
    .spacing(4)
    .width(Length::FillPortion(1))
    .into()
}

fn inline_error_banner<'a>(err: &'a str) -> Element<'a, Message> {
    container(text(err).size(12).color(ACCENT_RED))
        .padding([8, 12])
        .width(Length::Fill)
        .style(badge_style(Color::from_rgb(0.99, 0.92, 0.92), ACCENT_RED))
        .into()
}

fn view_config<'a>(
    s: &'a StatusSnapshot,
    rules_ed: &'a RulesEditor,
    cfg_ed: &'a ConfigEditor,
    lang: Lang,
) -> Element<'a, Message> {
    let mut rules_col = column![
        row![
            column![
                text(lang.tr("Rules (Hot-Reloadable)", "缓存规则（保存即热生效）"))
                    .size(15)
                    .color(TEXT_PRIMARY),
                text(format!(
                    "{}: {}",
                    lang.tr("File", "文件"),
                    rules_ed.loaded_from
                ))
                .size(11)
                .color(TEXT_MUTED),
            ]
            .spacing(2),
            Space::with_width(Length::Fill),
            button(text(lang.tr("Reload", "重新加载")).size(12))
                .style(button::secondary)
                .on_press(Message::ReloadRulesFromDisk),
            button(text(lang.tr("Save & Apply Rules", "保存并热生效")).size(12))
                .style(button::primary)
                .on_press(Message::SaveAndReloadRules),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center),
        text(lang.tr(
            "[pin] = keep on SSD after first read (never evicted, overrides [never_cache]).  [never_cache] = 4K align, no read-ahead, reclaim when idle.",
            "[pin] 常驻 SSD（首次读取后永不驱逐，优先于不缓存）· [never_cache] 不缓存（4K 对齐不预读，闲置自动回收）"
        ))
        .size(11)
        .color(TEXT_MUTED),
        row![
            field_row(
                lang.tr("[pin] extensions (comma-separated)", "[pin] 常驻扩展名（逗号分隔）"),
                ".ini, .cfg, .json",
                &rules_ed.pin_ext,
                Message::PinExtChanged,
            ),
            field_row(
                lang.tr("[pin] paths (prefix or glob *, **, ?)", "[pin] 常驻路径（前缀或 glob）"),
                "games/meta/*.ini",
                &rules_ed.pin_paths,
                Message::PinPathsChanged,
            ),
        ]
        .spacing(12),
        row![
            field_row(
                lang.tr("[never_cache] extensions", "[never_cache] 不缓存扩展名"),
                ".iso, .mkv",
                &rules_ed.nc_ext,
                Message::NcExtChanged,
            ),
            field_row(
                lang.tr("[never_cache] paths (prefix or glob)", "[never_cache] 不缓存路径（前缀或 glob）"),
                "games/meta/*.txt",
                &rules_ed.nc_paths,
                Message::NcPathsChanged,
            ),
        ]
        .spacing(12),
        text(format!(
            "{} — Ghost Hits: {} · Churn: {}",
            lang.tr("Live counters", "实时热度计数"),
            s.ghost_hits,
            s.rehydration_churn
        ))
        .size(12)
        .color(TEXT_SECONDARY),
    ]
    .spacing(10);
    if let Some(ref err) = rules_ed.error {
        rules_col = rules_col.push(inline_error_banner(err));
    }

    let rules_card = container(rules_col)
        .padding(16)
        .width(Length::Fill)
        .style(card_style);

    let mut cfg_col = column![
        row![
            column![
                text(lang.tr(
                    "Engine Config (Restart to Apply)",
                    "引擎参数配置（重启后生效）"
                ))
                .size(15)
                .color(TEXT_PRIMARY),
                text(format!(
                    "{}: {}",
                    lang.tr("File", "文件"),
                    cfg_ed.loaded_from
                ))
                .size(11)
                .color(TEXT_MUTED),
            ]
            .spacing(2),
            Space::with_width(Length::Fill),
            button(text(lang.tr("Reload", "重新加载")).size(12))
                .style(button::secondary)
                .on_press(Message::ReloadConfigFromDisk),
            button(text(lang.tr("Save Config", "保存配置")).size(12))
                .style(button::primary)
                .on_press(Message::SaveConfig),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center),
        row![
            field_row(
                lang.tr("Max Cache Quota (MiB, 0=unlimited)", "缓存上限 (MiB，0=不限)"),
                "51200",
                &cfg_ed.max_cache_mb,
                Message::CfgMaxCacheChanged,
            ),
            field_row(
                lang.tr("Daily TBW Budget (MiB, 0=unlimited)", "每日 TBW 预算 (MiB，0=不限)"),
                "20480",
                &cfg_ed.daily_budget_mb,
                Message::CfgTbwBudgetChanged,
            ),
            field_row(
                lang.tr("Log Level (off|error|warn|info|debug)", "日志级别 (off|error|warn|info|debug)"),
                "info",
                &cfg_ed.log_level,
                Message::CfgLogLevelChanged,
            ),
        ]
        .spacing(12),
        row![
            field_row(
                lang.tr("Low Watermark (%)", "低水位 (%)"),
                "70",
                &cfg_ed.low_watermark,
                Message::CfgLowWmChanged,
            ),
            field_row(
                lang.tr("High Watermark (%)", "高水位 (%)"),
                "85",
                &cfg_ed.high_watermark,
                Message::CfgHighWmChanged,
            ),
            field_row(
                lang.tr("Emergency Watermark (%)", "紧急水位 (%)"),
                "95",
                &cfg_ed.emergency_watermark,
                Message::CfgEmergWmChanged,
            ),
        ]
        .spacing(12),
        row![
            field_row(
                lang.tr("Min Residency (secs)", "最短驻留 (秒)"),
                "120",
                &cfg_ed.min_residency_secs,
                Message::CfgMinResChanged,
            ),
            field_row(
                lang.tr("NeverCache Idle (secs)", "不缓存回收延迟 (秒)"),
                "30",
                &cfg_ed.never_cache_idle_secs,
                Message::CfgNcIdleChanged,
            ),
            field_row(
                lang.tr("Evict Interval (secs)", "回收检查周期 (秒)"),
                "10",
                &cfg_ed.evict_interval_secs,
                Message::CfgEvictIntChanged,
            ),
        ]
        .spacing(12),
    ]
    .spacing(10);
    if let Some(ref err) = cfg_ed.error {
        cfg_col = cfg_col.push(inline_error_banner(err));
    }

    let cfg_card = container(cfg_col)
        .padding(16)
        .width(Length::Fill)
        .style(card_style);

    scrollable(column![rules_card, cfg_card].spacing(12))
        .height(Length::Fill)
        .into()
}

fn view_logs<'a>(
    logs: &'a [LogEntryDto],
    level: &'a str,
    query: &'a str,
    lang: Lang,
) -> Element<'a, Message> {
    let controls = row![
        text(lang.tr("Level:", "级别:")).size(13).color(TEXT_SECONDARY),
        lvl_btn("ERROR", level),
        lvl_btn("WARN", level),
        lvl_btn("INFO", level),
        lvl_btn("DEBUG", level),
        text_input(lang.tr("Search logs...", "搜索日志..."), query)
            .on_input(Message::LogSearchChanged)
            .size(13)
            .padding(6)
            .width(Length::Fixed(210.0)),
        Space::with_width(Length::Fill),
        button(text(lang.tr("Export Diag Bundle", "导出诊断包")).size(12))
            .style(button::secondary)
            .on_press(Message::ExportDiagBundle),
    ]
    .spacing(6)
    .align_y(iced::Alignment::Center);

    let mut list = column![].spacing(4);
    for e in logs.iter().rev() {
        let color = match e.level.as_str() {
            "ERROR" => ACCENT_RED,
            "WARN" => ACCENT_AMBER,
            "DEBUG" => TEXT_MUTED,
            _ => TEXT_PRIMARY,
        };
        list = list.push(
            text(format!("[{}] [{}] {}", e.level, e.module, e.message))
                .size(12)
                .color(color),
        );
    }

    column![
        controls,
        container(scrollable(list).height(Length::Fill))
            .padding(12)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(card_style),
    ]
    .spacing(10)
    .height(Length::Fill)
    .into()
}

fn lvl_btn<'a>(label: &'static str, active: &'a str) -> Element<'a, Message> {
    let btn = button(text(label).size(12)).padding([5, 10]);
    if active == label {
        btn.style(button::primary)
            .on_press(Message::LogLevelFilter(label.into()))
            .into()
    } else {
        btn.style(button::secondary)
            .on_press(Message::LogLevelFilter(label.into()))
            .into()
    }
}

pub fn main() -> iced::Result {
    iced::application(TideUi::title, TideUi::update, TideUi::view)
        .subscription(TideUi::subscription)
        .theme(TideUi::theme)
        .default_font(iced::Font::with_name("Microsoft YaHei UI"))
        .window_size(Size::new(1060.0, 680.0))
        .run_with(TideUi::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_semicolon_and_missing_dot_extensions() {
        let err = parse_and_validate_extensions("[pin] extensions", ".ini, .cfg, .json;djf", Lang::En)
            .unwrap_err();
        assert!(err.contains("';'"), "unexpected error: {}", err);

        let err2 =
            parse_and_validate_extensions("[pin] extensions", ".ini, djf", Lang::En).unwrap_err();
        assert!(err2.contains("start with '.'"), "unexpected error: {}", err2);

        let err_zh =
            parse_and_validate_extensions("[pin] 常驻扩展名", ".ini, .cfg, .json;djf", Lang::Zh)
                .unwrap_err();
        assert!(err_zh.contains("分隔符"), "unexpected zh error: {}", err_zh);
    }

    #[test]
    fn normalizes_and_dedups_valid_extensions() {
        let got = parse_and_validate_extensions(
            "[pin] extensions",
            ".INI, .cfg， .ini, .7z_1",
            Lang::En,
        )
        .unwrap();
        assert_eq!(got, vec![".ini", ".cfg", ".7z_1"]);
    }

    #[test]
    fn detects_cross_section_conflicts() {
        let ed = RulesEditor {
            pin_ext: ".ini, .cfg".into(),
            nc_ext: ".iso, .INI".into(),
            ..Default::default()
        };
        let err = validate_rules_editor(&ed, Lang::En).unwrap_err();
        assert!(err.contains("Conflict"), "unexpected error: {}", err);
    }

    #[test]
    fn validates_path_globs() {
        assert!(parse_and_validate_paths("[pin] paths", r"games\meta\*", Lang::En).is_ok());
        assert!(parse_and_validate_paths("[pin] paths", "games/../secret/*", Lang::En).is_err());
        assert!(parse_and_validate_paths("[pin] paths", "games/a;games/b", Lang::En).is_err());
    }
}
