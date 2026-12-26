#![windows_subsystem = "windows"]

mod i18n;

use i18n::{load_lang_pref, save_lang_pref, Lang};
use iced::widget::canvas::{self, Frame, Geometry, Path as CanvasPath};
use iced::widget::{
    button, column, container, progress_bar, row, scrollable, text, text_input, Space,
};
use iced::{
    Background, Border, Color, Element, Length, Point, Rectangle, Renderer, Size, Subscription,
    Task, Theme,
};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(windows)]
mod win32 {
    use std::ffi::c_void;
    use std::path::Path;

    type Handle = *mut c_void;
    type Hwnd = *mut c_void;
    type Bool = i32;
    type Dword = u32;
    type Lparam = isize;
    type WndEnumProc = unsafe extern "system" fn(Hwnd, Lparam) -> Bool;

    const ERROR_ACCESS_DENIED: Dword = 5;
    const ERROR_ALREADY_EXISTS: Dword = 183;
    const PROCESS_QUERY_LIMITED_INFORMATION: Dword = 0x1000;
    const STILL_ACTIVE: Dword = 259;
    const SW_RESTORE: i32 = 9;

    #[repr(C)]
    struct SystemTime {
        w_year: u16,
        w_month: u16,
        w_day_of_week: u16,
        w_day: u16,
        w_hour: u16,
        w_minute: u16,
        w_second: u16,
        w_milliseconds: u16,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetLocalTime(lp_system_time: *mut SystemTime);
        fn CreateMutexW(
            lp_mutex_attributes: *const c_void,
            b_initial_owner: Bool,
            lp_name: *const u16,
        ) -> Handle;
        fn CloseHandle(h_object: Handle) -> Bool;
        fn GetLastError() -> Dword;
        fn GetCurrentProcessId() -> Dword;
        fn OpenProcess(
            dw_desired_access: Dword,
            b_inherit_handle: Bool,
            dw_process_id: Dword,
        ) -> Handle;
        fn GetExitCodeProcess(h_process: Handle, lp_exit_code: *mut Dword) -> Bool;
        fn QueryFullProcessImageNameW(
            h_process: Handle,
            dw_flags: Dword,
            lp_exe_name: *mut u16,
            lpdw_size: *mut Dword,
        ) -> Bool;
    }

    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(lp_enum_func: WndEnumProc, l_param: Lparam) -> Bool;
        fn GetWindowThreadProcessId(hwnd: Hwnd, lpdw_process_id: *mut Dword) -> Dword;
        fn IsWindowVisible(hwnd: Hwnd) -> Bool;
        fn IsIconic(hwnd: Hwnd) -> Bool;
        fn ShowWindow(hwnd: Hwnd, n_cmd_show: i32) -> Bool;
        fn SetForegroundWindow(hwnd: Hwnd) -> Bool;
        fn GetWindowTextW(hwnd: Hwnd, lp_string: *mut u16, n_max_count: i32) -> i32;
    }

    fn to_wide_z(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub struct SingleInstanceGuard {
        handle: Handle,
    }

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
                self.handle = std::ptr::null_mut();
            }
        }
    }

    /// Acquires a per-session named mutex for `tidecache-ui.exe`.
    /// Returns `Some(guard)` if this process is the sole instance, or `None`
    /// after attempting to focus an existing instance window.
    pub fn acquire_single_instance() -> Option<SingleInstanceGuard> {
        let name = to_wide_z("Local\\TideCacheUI_SingleInstance");
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            // If mutex creation unexpectedly fails, avoid blocking launch.
            return Some(SingleInstanceGuard { handle });
        }
        let err = unsafe { GetLastError() };
        if err == ERROR_ALREADY_EXISTS {
            focus_existing_ui_window();
            unsafe {
                let _ = CloseHandle(handle);
            }
            return None;
        }
        Some(SingleInstanceGuard { handle })
    }

    pub fn is_pid_alive(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                // Access denied means the process exists under another privilege level.
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            let mut exit_code: Dword = 0;
            let ok = GetExitCodeProcess(h, &mut exit_code);
            let _ = CloseHandle(h);
            ok != 0 && exit_code == STILL_ACTIVE
        }
    }

    fn is_pid_ui_exe(pid: u32) -> bool {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return false;
            }
            let mut buf = [0u16; 1024];
            let mut len: Dword = buf.len() as Dword;
            let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
            let _ = CloseHandle(h);
            if ok == 0 || len == 0 {
                return false;
            }
            let path = String::from_utf16_lossy(&buf[..len as usize]);
            Path::new(&path)
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.eq_ignore_ascii_case("tidecache-ui.exe"))
                .unwrap_or(false)
        }
    }

    unsafe extern "system" fn find_existing_ui_cb(hwnd: Hwnd, lparam: Lparam) -> Bool {
        if IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let mut pid: Dword = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 || pid == GetCurrentProcessId() || !is_pid_ui_exe(pid) {
            return 1;
        }
        let mut buf = [0u16; 128];
        let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if len > 0 {
            let title = String::from_utf16_lossy(&buf[..len as usize]);
            if title.starts_with("TideCache") {
                let slot = &mut *(lparam as *mut Option<Hwnd>);
                *slot = Some(hwnd);
                return 0;
            }
        }
        1
    }

    fn focus_existing_ui_window() {
        unsafe {
            let mut found: Option<Hwnd> = None;
            let _ = EnumWindows(
                find_existing_ui_cb,
                &mut found as *mut Option<Hwnd> as Lparam,
            );
            if let Some(hwnd) = found {
                if IsIconic(hwnd) != 0 {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                }
                let _ = SetForegroundWindow(hwnd);
            }
        }
    }

    pub fn local_timestamp_compact() -> String {
        let mut st = SystemTime {
            w_year: 0,
            w_month: 0,
            w_day_of_week: 0,
            w_day: 0,
            w_hour: 0,
            w_minute: 0,
            w_second: 0,
            w_milliseconds: 0,
        };
        unsafe {
            GetLocalTime(&mut st);
        }
        format!(
            "{:04}{:02}{:02}_{:02}{:02}{:02}",
            st.w_year, st.w_month, st.w_day, st.w_hour, st.w_minute, st.w_second
        )
    }
}

#[cfg(not(windows))]
mod win32 {
    pub struct SingleInstanceGuard;
    pub fn acquire_single_instance() -> Option<SingleInstanceGuard> {
        Some(SingleInstanceGuard)
    }
    pub fn is_pid_alive(pid: u32) -> bool {
        pid != 0
    }
    pub fn local_timestamp_compact() -> String {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs().to_string())
            .unwrap_or_else(|_| "0".to_string())
    }
}

fn resolve_unique_diag_bundle_path(dir: &Path, ts: &str) -> PathBuf {
    let base = dir.join(format!("diag-bundle-{}.json", ts));
    if !base.exists() {
        return base;
    }
    let mut seq = 2u32;
    loop {
        let candidate = dir.join(format!("diag-bundle-{}-{}.json", ts, seq));
        if !candidate.exists() {
            return candidate;
        }
        seq = seq.saturating_add(1);
    }
}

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
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(default)]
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
    rules_reload_seq: u64,
    #[serde(default)]
    last_rules_reload_error: Option<String>,
    #[serde(default)]
    config_file: Option<String>,
    #[serde(default)]
    can_restart: bool,
    #[serde(default)]
    log_level: String,
    #[serde(default)]
    profile: String,
    #[serde(default)]
    entry_path: String,
    #[serde(default)]
    entry_mode: String,
    #[serde(default)]
    entry_policy: String,
    #[serde(default)]
    entry_active_pids: usize,
    #[serde(default)]
    entry_dirty_blocked: bool,
    #[serde(default)]
    entry_cooldown_secs: Option<u64>,
    #[serde(default)]
    entry_switching: String,
    #[serde(default)]
    entry_active_pid_blocked: bool,
    #[serde(default)]
    entry_switch_seq: u64,
    #[serde(default)]
    entry_last_switch_error: Option<String>,
    #[serde(default)]
    entry_blocked_items: Vec<String>,
    #[serde(default)]
    smart_auto_hot: bool,
    #[serde(default)]
    update_retreat_state: String,
    #[serde(default)]
    auto_passthrough_dirs: Vec<String>,
    #[serde(default)]
    cold_penetration_active: bool,
    #[serde(default)]
    cold_penetration_bytes: u64,
    #[serde(default)]
    cold_penetration_requests: u64,
    #[serde(default)]
    cold_penetration_process: Option<String>,
    #[serde(default)]
    cold_penetration_pid: Option<u32>,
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
    error: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct ProfilePreset {
    id: String,
    label: String,
    label_en: String,
    daily_budget_gb: u64,
    min_residency_secs: u64,
}

impl ProfilePreset {
    fn display_label(&self, lang: Lang) -> &str {
        match lang {
            Lang::En if !self.label_en.trim().is_empty() => self.label_en.as_str(),
            _ if !self.label.trim().is_empty() => self.label.as_str(),
            _ => self.id.as_str(),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct PinPreset {
    id: String,
    label: String,
    label_en: String,
    extensions: Vec<String>,
    paths: Vec<String>,
}

impl PinPreset {
    fn display_label(&self, lang: Lang) -> &str {
        match lang {
            Lang::En if !self.label_en.trim().is_empty() => self.label_en.as_str(),
            _ if !self.label.trim().is_empty() => self.label.as_str(),
            _ => self.id.as_str(),
        }
    }
}

fn default_profiles() -> Vec<ProfilePreset> {
    vec![
        ProfilePreset {
            id: "performance".into(),
            label: "极速性能".into(),
            label_en: "Performance".into(),
            daily_budget_gb: 50,
            min_residency_secs: 60,
        },
        ProfilePreset {
            id: "balanced".into(),
            label: "均衡护盘".into(),
            label_en: "Balanced".into(),
            daily_budget_gb: 20,
            min_residency_secs: 120,
        },
        ProfilePreset {
            id: "eco".into(),
            label: "极致省盘".into(),
            label_en: "Eco".into(),
            daily_budget_gb: 10,
            min_residency_secs: 240,
        },
    ]
}

fn default_pin_presets() -> Vec<PinPreset> {
    vec![
        PinPreset {
            id: "saves".into(),
            label: "存档与配置".into(),
            label_en: "Saves & Configs".into(),
            extensions: vec![
                ".ini".into(),
                ".cfg".into(),
                ".json".into(),
                ".toml".into(),
                ".sav".into(),
                ".save".into(),
            ],
            paths: vec!["config/".into(), "saves/".into()],
        },
        PinPreset {
            id: "shaders".into(),
            label: "程序与着色器".into(),
            label_en: "Binaries & Shaders".into(),
            extensions: vec![".exe".into(), ".dll".into(), ".dxbc".into(), ".pso".into()],
            paths: vec!["shaders/".into()],
        },
    ]
}

#[derive(Debug, Clone, Default)]
struct ConfigEditor {
    initialized: bool,
    loaded_from: String,
    entry_path: String,
    cold_store: String,
    sync_root: String,
    ignore_exes: String,
    ignore_exes_draft: String,
    passthrough_dirs: String,
    passthrough_dirs_draft: String,
    smart_auto_hot: bool,
    show_advanced_entry: bool,
    profile: String,
    max_cache_gb: String,
    daily_budget_gb: String,
    profiles: Vec<ProfilePreset>,
    pin_presets: Vec<PinPreset>,
    error: Option<String>,
}

impl ConfigEditor {
    /// Flushes any uncommitted tag-editor draft inputs into their CSV fields so
    /// clicking "Save Config" never drops text the user typed without pressing Enter.
    fn flush_tag_drafts(&mut self) {
        if !self.ignore_exes_draft.trim().is_empty() {
            self.ignore_exes = append_csv_tags(&self.ignore_exes, &self.ignore_exes_draft);
            self.ignore_exes_draft.clear();
        }
        if !self.passthrough_dirs_draft.trim().is_empty() {
            self.passthrough_dirs =
                append_csv_tags(&self.passthrough_dirs, &self.passthrough_dirs_draft);
            self.passthrough_dirs_draft.clear();
        }
    }
}

fn parse_csv_tags(csv: &str) -> Vec<String> {
    csv.split(|c| c == ',' || c == '，')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

fn append_csv_tags(csv: &str, raw_input: &str) -> String {
    let mut items = parse_csv_tags(csv);
    for candidate in parse_csv_tags(raw_input) {
        if !items
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&candidate))
        {
            items.push(candidate);
        }
    }
    items.join(", ")
}

fn remove_csv_tag(csv: &str, idx: usize) -> (String, Option<String>) {
    let mut items = parse_csv_tags(csv);
    let removed = if idx < items.len() {
        Some(items.remove(idx))
    } else {
        None
    };
    (items.join(", "), removed)
}

fn estimate_tag_units(tag: &str) -> usize {
    let text_units: usize = tag
        .chars()
        .map(|c| if c.is_ascii() { 1 } else { 2 })
        .sum();
    // Account for horizontal chip padding + trailing " ×" button + inter-chip gap.
    text_units + 6
}

fn pack_tag_rows(items: &[String], max_row_units: usize) -> Vec<Vec<(usize, String)>> {
    let mut rows: Vec<Vec<(usize, String)>> = Vec::new();
    let mut cur_row: Vec<(usize, String)> = Vec::new();
    let mut cur_units = 0usize;
    let limit = max_row_units.max(12);
    for (idx, item) in items.iter().enumerate() {
        let u = estimate_tag_units(item);
        if !cur_row.is_empty() && cur_units + u > limit {
            rows.push(std::mem::take(&mut cur_row));
            cur_units = 0;
        }
        cur_row.push((idx, item.clone()));
        cur_units += u;
    }
    if !cur_row.is_empty() {
        rows.push(cur_row);
    }
    rows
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
    discovery: Option<InstanceDiscovery>,
    status: Option<StatusSnapshot>,
    logs: Vec<LogEntryDto>,
    series: Vec<TimeSeriesPoint>,
    error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServiceTransition {
    None,
    Starting,
    Restarting { prev_started_at_ms: u64 },
    Quitting,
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
    SetEntryPolicy(&'static str, bool),
    ActionDone(String),
    RestartService,
    RestartRequested(Result<(), String>),
    QuitService,
    QuitRequested(Result<(), String>),
    StartService,
    OpenSetupFromDisconnected,
    ExportDiagBundle,
    // Rules editor
    PinExtChanged(String),
    PinPathsChanged(String),
    ApplyPinPreset(String),
    SaveAndReloadRules,
    ReloadRulesFromDisk,
    // Config editor (streamlined)
    CfgEntryPathChanged(String),
    CfgColdStoreChanged(String),
    CfgSyncRootChanged(String),
    CfgIgnoreExesDraftChanged(String),
    CfgIgnoreExesAdd,
    CfgIgnoreExesRemove(usize),
    CfgIgnoreExesEdit(usize),
    CfgPassthroughDirsDraftChanged(String),
    CfgPassthroughDirsAdd,
    CfgPassthroughDirsRemove(usize),
    CfgPassthroughDirsEdit(usize),
    CfgSmartAutoHotChanged(bool),
    ToggleAdvancedEntryDrawer,
    RemoveAutoPassthrough(String),
    CfgProfileSelected(String),
    CfgMaxCacheGbChanged(String),
    CfgTbwBudgetGbChanged(String),
    ToggleRuntimeDebugLog,
    SaveConfig,
    SaveAndRestartConfig,
    ReloadConfigFromDisk,
    SetupSaveAndStart,
    SetupCancel,
}

struct TideUi {
    setup_mode: bool,
    started_in_setup: bool,
    setup_config_path: PathBuf,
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
    transition: ServiceTransition,
    transition_ticks: u32,
    pending_rules_reload_seq: Option<u64>,
    pending_switch_seq: Option<u64>,
    rules_ed: RulesEditor,
    cfg_ed: ConfigEditor,
}

fn find_discovery(explicit: Option<&Path>) -> Option<(PathBuf, InstanceDiscovery)> {
    if let Some(p) = explicit {
        if let Ok(raw) = std::fs::read_to_string(p) {
            if let Ok(info) = serde_json::from_str::<InstanceDiscovery>(&raw) {
                if win32::is_pid_alive(info.pid) {
                    return Some((p.to_path_buf(), info));
                }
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
                    if win32::is_pid_alive(info.pid) {
                        return Some((p, info));
                    }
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
        let norm = tok.replace('\\', "/").trim_matches('/').to_string();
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
}

fn validate_rules_editor(ed: &RulesEditor, lang: Lang) -> Result<ValidatedRules, String> {
    let pin_ext = parse_and_validate_extensions(
        lang.tr("[pin] extensions", "[pin] 常驻扩展名"),
        &ed.pin_ext,
        lang,
    )?;
    let pin_paths = parse_and_validate_paths(
        lang.tr("[pin] paths", "[pin] 常驻路径"),
        &ed.pin_paths,
        lang,
    )?;

    Ok(ValidatedRules { pin_ext, pin_paths })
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
                error: None,
            };
        }
    }
    RulesEditor {
        initialized: true,
        loaded_from: path.display().to_string(),
        pin_ext: format_csv_list(&fallback.pin_extensions),
        pin_paths: format_csv_list(&fallback.pin_paths),
        error: None,
    }
}

fn write_rules_toml(path: &Path, vr: &ValidatedRules) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create dir failed: {}", e))?;
    }
    let body = format!(
        "[pin]\nextensions = {}\npaths = {}\n",
        format_toml_array(&vr.pin_ext),
        format_toml_array(&vr.pin_paths),
    );
    body.parse::<toml::Value>()
        .map_err(|e| format!("invalid TOML generated: {}", e))?;
    std::fs::write(path, body).map_err(|e| format!("write rules.toml failed: {}", e))?;
    Ok(())
}

fn mb_to_gb_string(mb: u64) -> String {
    if mb == 0 {
        "0".into()
    } else {
        ((mb + 512) / 1024).max(1).to_string()
    }
}

fn normalize_profile_key(s: &str) -> &'static str {
    match s.trim().to_ascii_lowercase().as_str() {
        "performance" | "perf" | "fast" => "performance",
        "eco" | "saver" | "strict" | "tbw" => "eco",
        _ => "balanced",
    }
}

fn profile_defaults(profile: &str) -> (u64 /* tbw_gb */, i64 /* min_res_secs */) {
    match normalize_profile_key(profile) {
        "performance" => (50, 60),
        "eco" => (10, 240),
        _ => (20, 120),
    }
}

fn parse_profiles_from_toml(val: &toml::Value) -> Vec<ProfilePreset> {
    let Some(arr) = val.get("profiles").and_then(|v| v.as_array()) else {
        return default_profiles();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(tbl) = item.as_table() else { continue };
        let Some(id) = tbl.get("id").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let label = tbl.get("label").and_then(|x| x.as_str()).unwrap_or(id).to_string();
        let label_en = tbl.get("label_en").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let mb = tbl.get("daily_budget_mb").and_then(|x| x.as_integer()).unwrap_or(20480).max(0) as u64;
        let gb = if mb == 0 { 0 } else { ((mb + 512) / 1024).max(1) };
        let min_res = tbl.get("min_residency_secs").and_then(|x| x.as_integer()).unwrap_or(120).max(0) as u64;
        out.push(ProfilePreset {
            id: id.to_ascii_lowercase(),
            label,
            label_en,
            daily_budget_gb: gb,
            min_residency_secs: min_res,
        });
    }
    if out.is_empty() {
        default_profiles()
    } else {
        out
    }
}

fn parse_pin_presets_from_toml(val: &toml::Value) -> Vec<PinPreset> {
    let Some(arr) = val.get("pin_presets").and_then(|v| v.as_array()) else {
        return default_pin_presets();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(tbl) = item.as_table() else { continue };
        let Some(id) = tbl.get("id").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let label = tbl.get("label").and_then(|x| x.as_str()).unwrap_or(id).to_string();
        let label_en = tbl.get("label_en").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let extensions = tbl
            .get("extensions")
            .and_then(|x| x.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let paths = tbl
            .get("paths")
            .and_then(|x| x.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        out.push(PinPreset {
            id: id.to_string(),
            label,
            label_en,
            extensions,
            paths,
        });
    }
    if out.is_empty() {
        default_pin_presets()
    } else {
        out
    }
}

fn find_profile<'a>(profiles: &'a [ProfilePreset], id: &str) -> Option<&'a ProfilePreset> {
    let needle = id.trim().to_ascii_lowercase();
    profiles.iter().find(|p| p.id.eq_ignore_ascii_case(&needle))
}

fn load_config_into_editor(path: &Path, status: Option<&StatusSnapshot>) -> ConfigEditor {
    let mut ed = ConfigEditor {
        initialized: true,
        loaded_from: path.display().to_string(),
        entry_path: status.map(|s| s.entry_path.clone()).unwrap_or_default(),
        cold_store: status.map(|s| s.cold_store.clone()).unwrap_or_default(),
        sync_root: status.map(|s| s.sync_root.clone()).unwrap_or_default(),
        ignore_exes: "*unins*.exe, *卸载*.exe, *crash*.exe, *bugreport*.exe".into(),
        ignore_exes_draft: String::new(),
        passthrough_dirs: String::new(),
        passthrough_dirs_draft: String::new(),
        smart_auto_hot: status.map(|s| s.smart_auto_hot).unwrap_or(true),
        show_advanced_entry: false,
        profile: status
            .map(|s| s.profile.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "balanced".into()),
        max_cache_gb: status
            .map(|s| mb_to_gb_string(s.max_cache_bytes / (1024 * 1024)))
            .unwrap_or_else(|| "50".into()),
        daily_budget_gb: status
            .map(|s| mb_to_gb_string(s.tbw_daily_limit_bytes / (1024 * 1024)))
            .unwrap_or_else(|| "20".into()),
        profiles: default_profiles(),
        pin_presets: default_pin_presets(),
        error: None,
    };

    if let Ok(raw) = std::fs::read_to_string(path) {
        if let Ok(val) = raw.parse::<toml::Value>() {
            ed.profiles = parse_profiles_from_toml(&val);
            ed.pin_presets = parse_pin_presets_from_toml(&val);
            if let Some(v) = val.get("profile").and_then(|x| x.as_str()) {
                let norm = v.trim().to_ascii_lowercase();
                if !norm.is_empty() {
                    ed.profile = norm;
                }
            }
            if let Some(v) = val.get("mount").and_then(|c| c.get("entry_path")).and_then(|x| x.as_str()) {
                ed.entry_path = v.to_string();
            }
            if let Some(v) = val.get("mount").and_then(|c| c.get("cold_store")).and_then(|x| x.as_str()) {
                ed.cold_store = v.to_string();
            }
            if let Some(v) = val.get("mount").and_then(|c| c.get("sync_root")).and_then(|x| x.as_str()) {
                ed.sync_root = v.to_string();
            }
            if let Some(v) = val.get("entry").and_then(|c| c.get("smart_auto_hot")).and_then(|x| x.as_bool()) {
                ed.smart_auto_hot = v;
            }
            if let Some(arr) = val.get("entry").and_then(|c| c.get("ignore_exes")).and_then(|x| x.as_array()) {
                let list: Vec<String> = arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect();
                ed.ignore_exes = list.join(", ");
            }
            if let Some(arr) = val.get("entry").and_then(|c| c.get("passthrough_dirs")).and_then(|x| x.as_array()) {
                let list: Vec<String> = arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect();
                ed.passthrough_dirs = list.join(", ");
            }
            if let Some(v) = val.get("cache").and_then(|c| c.get("max_cache_mb")).and_then(|x| x.as_integer()) {
                ed.max_cache_gb = mb_to_gb_string(v.max(0) as u64);
            }
            if let Some(v) = val.get("tbw").and_then(|c| c.get("daily_budget_mb")).and_then(|x| x.as_integer()) {
                ed.daily_budget_gb = mb_to_gb_string(v.max(0) as u64);
            }
        }
    }
    ed
}

fn ensure_rules_file_in_config(cfg_path: &Path, rules_path: &Path) -> Result<(), String> {
    let mut root: toml::Value = if cfg_path.exists() {
        let raw = std::fs::read_to_string(cfg_path)
            .map_err(|e| format!("read config.toml failed: {}", e))?;
        raw.parse::<toml::Value>()
            .map_err(|e| format!("parse config.toml failed: {}", e))?
    } else {
        toml::Value::Table(toml::map::Map::new())
    };
    let tbl = root
        .as_table_mut()
        .ok_or_else(|| "config.toml root is not a TOML table".to_string())?;
    let mount = tbl
        .entry("mount".to_string())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
        .as_table_mut()
        .ok_or_else(|| "[mount] is not a TOML table".to_string())?;
    mount.insert(
        "rules_file".into(),
        toml::Value::String(rules_path.display().to_string()),
    );
    if let Some(parent) = cfg_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create dir failed: {}", e))?;
    }
    let out = toml::to_string_pretty(&root).map_err(|e| format!("serialize TOML failed: {}", e))?;
    std::fs::write(cfg_path, out).map_err(|e| format!("write config.toml failed: {}", e))?;
    Ok(())
}

fn save_config_toml(path: &Path, ed: &ConfigEditor) -> Result<(), String> {
    let parse_u64 = |label: &str, s: &str| -> Result<u64, String> {
        s.trim()
            .parse::<u64>()
            .map_err(|_| format!("{} must be a non-negative integer", label))
    };
    let max_cache_gb = parse_u64("Max Cache (GB)", &ed.max_cache_gb)?;
    let daily_budget_gb = parse_u64("Daily TBW Budget (GB)", &ed.daily_budget_gb)?;

    if max_cache_gb != 0 && !(1..=16_384).contains(&max_cache_gb) {
        return Err("Max Cache (GB) must be 0 (unlimited) or between 1 and 16384".into());
    }
    if daily_budget_gb != 0 && !(1..=16_384).contains(&daily_budget_gb) {
        return Err("Daily TBW Budget (GB) must be 0 (unlimited) or between 1 and 16384".into());
    }

    let profile_key = ed.profile.trim().to_ascii_lowercase();
    let profile_key = if profile_key.is_empty() {
        "balanced".to_string()
    } else {
        profile_key
    };
    let profile_min_res = find_profile(&ed.profiles, &profile_key)
        .map(|p| p.min_residency_secs as i64)
        .unwrap_or_else(|| profile_defaults(&profile_key).1);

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

    tbl.insert("profile".into(), toml::Value::String(profile_key.to_string()));
    {
        let mount = ensure_table(tbl, "mount");
        let ep = ed.entry_path.trim();
        if !ep.is_empty() {
            mount.insert("entry_path".into(), toml::Value::String(ep.to_string()));
        }
        let cs = ed.cold_store.trim();
        if !cs.is_empty() {
            mount.insert("cold_store".into(), toml::Value::String(cs.to_string()));
        }
        let sr = ed.sync_root.trim();
        if !sr.is_empty() {
            mount.insert("sync_root".into(), toml::Value::String(sr.to_string()));
        }
        let rf_missing = mount
            .get("rules_file")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().is_empty())
            .unwrap_or(true);
        if rf_missing {
            mount.insert(
                "rules_file".into(),
                toml::Value::String(default_rules_path().display().to_string()),
            );
        }
    }
    {
        let entry = ensure_table(tbl, "entry");
        if !entry.contains_key("default_mode") {
            entry.insert("default_mode".into(), toml::Value::String("cold".into()));
        }
        entry.insert("smart_auto_hot".into(), toml::Value::Boolean(ed.smart_auto_hot));
        let ignore_list: Vec<toml::Value> = ed
            .ignore_exes
            .split([',', '\n'])
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| toml::Value::String(s.to_string()))
            .collect();
        entry.insert("ignore_exes".into(), toml::Value::Array(ignore_list));
        let pass_list: Vec<toml::Value> = ed
            .passthrough_dirs
            .split([',', '\n'])
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| toml::Value::String(s.to_string()))
            .collect();
        entry.insert("passthrough_dirs".into(), toml::Value::Array(pass_list));
    }
    {
        let cache = ensure_table(tbl, "cache");
        cache.insert(
            "max_cache_mb".into(),
            toml::Value::Integer((max_cache_gb * 1024) as i64),
        );
        cache.insert("min_residency_secs".into(), toml::Value::Integer(profile_min_res));
        cache.remove("never_cache_idle_secs");
    }
    {
        let tbw = ensure_table(tbl, "tbw");
        tbw.insert(
            "daily_budget_mb".into(),
            toml::Value::Integer((daily_budget_gb * 1024) as i64),
        );
    }

    // Materialize built-in presets into config.toml if missing or empty so users
    // can discover and customize them directly without reading docs.
    let profiles_missing = tbl
        .get("profiles")
        .and_then(|v| v.as_array())
        .map(|a| a.is_empty())
        .unwrap_or(true);
    if profiles_missing {
        let src = if ed.profiles.is_empty() {
            default_profiles()
        } else {
            ed.profiles.clone()
        };
        let arr: Vec<toml::Value> = src
            .into_iter()
            .map(|p| {
                let mut m = toml::map::Map::new();
                m.insert("id".into(), toml::Value::String(p.id));
                m.insert("label".into(), toml::Value::String(p.label));
                m.insert("label_en".into(), toml::Value::String(p.label_en));
                m.insert(
                    "daily_budget_mb".into(),
                    toml::Value::Integer((p.daily_budget_gb * 1024) as i64),
                );
                m.insert(
                    "min_residency_secs".into(),
                    toml::Value::Integer(p.min_residency_secs as i64),
                );
                toml::Value::Table(m)
            })
            .collect();
        tbl.insert("profiles".into(), toml::Value::Array(arr));
    }

    let pin_presets_missing = tbl
        .get("pin_presets")
        .and_then(|v| v.as_array())
        .map(|a| a.is_empty())
        .unwrap_or(true);
    if pin_presets_missing {
        let src = if ed.pin_presets.is_empty() {
            default_pin_presets()
        } else {
            ed.pin_presets.clone()
        };
        let arr: Vec<toml::Value> = src
            .into_iter()
            .map(|p| {
                let mut m = toml::map::Map::new();
                m.insert("id".into(), toml::Value::String(p.id));
                m.insert("label".into(), toml::Value::String(p.label));
                m.insert("label_en".into(), toml::Value::String(p.label_en));
                m.insert(
                    "extensions".into(),
                    toml::Value::Array(p.extensions.into_iter().map(toml::Value::String).collect()),
                );
                m.insert(
                    "paths".into(),
                    toml::Value::Array(p.paths.into_iter().map(toml::Value::String).collect()),
                );
                toml::Value::Table(m)
            })
            .collect();
        tbl.insert("pin_presets".into(), toml::Value::Array(arr));
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create dir failed: {}", e))?;
    }
    let out = toml::to_string_pretty(&root).map_err(|e| format!("serialize TOML failed: {}", e))?;
    std::fs::write(path, out).map_err(|e| format!("write config.toml failed: {}", e))?;
    Ok(())
}

fn http_req(disc: &InstanceDiscovery, method: &str, path: &str) -> Result<(u16, String), String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], disc.port));
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(1200))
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

fn http_post_json(
    disc: &InstanceDiscovery,
    path: &str,
    json_body: &str,
) -> Result<(u16, String), String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], disc.port));
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(1200))
        .map_err(|e| format!("IPC connect failed: {}", e))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(3)));
    let req = format!(
        "POST {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        path,
        disc.port,
        disc.token,
        json_body.len(),
        json_body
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
                discovery: None,
                status: None,
                logs: Vec::new(),
                series: Vec::new(),
                error: Some("No running TideCache instance found".into()),
            };
        }
    };

    let status = match http_req(&disc, "GET", "/api/status") {
        Ok((200, body)) => match serde_json::from_str::<StatusSnapshot>(&body) {
            Ok(s) => Some(s),
            Err(e) => {
                return PollResult {
                    discovery: Some(disc),
                    status: None,
                    logs: Vec::new(),
                    series: Vec::new(),
                    error: Some(format!(
                        "IPC schema mismatch (daemon/UI version out of sync?): {}",
                        e
                    )),
                };
            }
        },
        Ok((code, body)) => {
            return PollResult {
                discovery: None,
                status: None,
                logs: Vec::new(),
                series: Vec::new(),
                error: Some(format!("HTTP {}: {}", code, body)),
            };
        }
        Err(e) => {
            return PollResult {
                discovery: None,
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
        discovery: Some(disc),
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

fn parse_setup_args() -> (bool, PathBuf) {
    let args: Vec<String> = std::env::args().collect();
    let mut setup = false;
    let mut cfg = default_config_path();
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--setup" {
            setup = true;
        } else if args[i] == "--config" {
            if let Some(p) = args.get(i + 1) {
                cfg = PathBuf::from(p);
                i += 1;
            }
        }
        i += 1;
    }
    (setup, cfg)
}

fn norm_win_path_str(p: &str) -> String {
    let trimmed = p.trim();
    let stripped = trimmed
        .strip_prefix(r"\\?\")
        .or_else(|| trimmed.strip_prefix(r"\??\"))
        .unwrap_or(trimmed);
    stripped
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

fn paths_overlap(a: &str, b: &str) -> bool {
    let na = norm_win_path_str(a);
    let nb = norm_win_path_str(b);
    if na.is_empty() || nb.is_empty() {
        return false;
    }
    if na == nb {
        return true;
    }
    (na.starts_with(&nb) && na.as_bytes().get(nb.len()) == Some(&b'\\'))
        || (nb.starts_with(&na) && nb.as_bytes().get(na.len()) == Some(&b'\\'))
}

fn is_drive_root_str(p: &str) -> bool {
    let n = norm_win_path_str(p);
    let b = n.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn validate_three_paths(ed: &ConfigEditor, lang: Lang) -> Result<(), String> {
    let ep = ed.entry_path.trim();
    let cs = ed.cold_store.trim();
    let sr = ed.sync_root.trim();
    if !cs.is_empty() && !sr.is_empty() && paths_overlap(cs, sr) {
        return Err(lang
            .tr(
                "Cold store and Sync root must not be identical or nested inside each other",
                "冷盘源目录与缓存挂载目录不能相同或互相包含",
            )
            .to_string());
    }
    if !ep.is_empty() {
        if is_drive_root_str(ep) {
            return Err(lang
                .tr(
                    "Entry path cannot be a drive root (e.g. F:\\); specify a subdirectory",
                    "统一入口路径不能是盘符根目录（如 F:\\），请指定子目录",
                )
                .to_string());
        }
        if !cs.is_empty() && paths_overlap(ep, cs) {
            return Err(lang
                .tr(
                    "Entry path and Cold store must not be identical or nested inside each other",
                    "统一入口路径与冷盘源目录不能相同或互相包含（否则会造成目录循环）",
                )
                .to_string());
        }
        if !sr.is_empty() && paths_overlap(ep, sr) {
            return Err(lang
                .tr(
                    "Entry path and Sync root must not be identical or nested inside each other",
                    "统一入口路径与缓存挂载目录不能相同或互相包含（否则会造成目录循环）",
                )
                .to_string());
        }
    }
    Ok(())
}

fn validate_setup_paths(ed: &ConfigEditor, lang: Lang) -> Result<(), String> {
    let cs = ed.cold_store.trim();
    let sr = ed.sync_root.trim();
    if cs.is_empty() {
        return Err(lang
            .tr(
                "Cold store path cannot be empty",
                "冷盘源目录不能为空",
            )
            .to_string());
    }
    let cs_path = Path::new(cs);
    if !cs_path.exists() || !cs_path.is_dir() {
        return Err(format!(
            "{}: {}",
            lang.tr(
                "Cold store directory does not exist",
                "冷盘源目录不存在或不是文件夹"
            ),
            cs
        ));
    }
    if sr.is_empty() {
        return Err(lang
            .tr(
                "Sync root path cannot be empty",
                "缓存挂载目录不能为空",
            )
            .to_string());
    }
    validate_three_paths(ed, lang)
}

fn launch_tray_with_config(config_path: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {}", e))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "cannot resolve exe directory".to_string())?;
    let tray_exe = dir.join("tidecache-tray.exe");
    if !tray_exe.exists() {
        return Err(format!("tidecache-tray.exe not found next to UI: {}", tray_exe.display()));
    }
    std::process::Command::new(&tray_exe)
        .arg("--config")
        .arg(config_path)
        .spawn()
        .map_err(|e| format!("failed to launch tidecache-tray.exe: {}", e))?;
    Ok(())
}

impl TideUi {
    fn new() -> (Self, Task<Message>) {
        let (setup_mode, setup_config_path) = parse_setup_args();
        let arg_path = parse_discovery_arg();
        let found = if setup_mode {
            None
        } else {
            find_discovery(arg_path.as_deref())
        };
        let (discovery_path, discovery) = match found {
            Some((p, d)) => (Some(p), Some(d)),
            None => (arg_path, None),
        };
        let cfg_ed = if setup_mode {
            load_config_into_editor(&setup_config_path, None)
        } else {
            ConfigEditor::default()
        };
        let ui = Self {
            setup_mode,
            started_in_setup: setup_mode,
            setup_config_path,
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
            transition: ServiceTransition::None,
            transition_ticks: 0,
            pending_rules_reload_seq: None,
            pending_switch_seq: None,
            rules_ed: RulesEditor::default(),
            cfg_ed,
        };
        let task = if setup_mode {
            Task::none()
        } else {
            ui.spawn_poll()
        };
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
        if self.setup_mode {
            return self.setup_config_path.clone();
        }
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
        if self.setup_mode {
            return self
                .lang
                .tr("TideCache — Setup", "TideCache — 初始化配置")
                .to_string();
        }
        match self.transition {
            ServiceTransition::Starting => {
                return self
                    .lang
                    .tr("TideCache — Starting...", "TideCache — 正在启动...")
                    .to_string();
            }
            ServiceTransition::Restarting { .. } => {
                return self
                    .lang
                    .tr("TideCache — Restarting...", "TideCache — 正在重启...")
                    .to_string();
            }
            ServiceTransition::Quitting => {
                return self
                    .lang
                    .tr("TideCache — Shutting down...", "TideCache — 正在安全退出...")
                    .to_string();
            }
            ServiceTransition::None => {}
        }
        match &self.status {
            Some(s) => {
                let entry_tag = if s.entry_path.is_empty() {
                    String::new()
                } else if s.entry_switching == "to_hot" {
                    self.lang
                        .tr(" [Switching -> Hot...]", " [正在切热盘...]")
                        .to_string()
                } else if s.entry_switching == "to_cold" {
                    self.lang
                        .tr(" [Switching -> Cold...]", " [正在切冷盘...]")
                        .to_string()
                } else {
                    match (self.lang, s.entry_policy.as_str(), s.entry_mode.as_str()) {
                        (Lang::Zh, "manual_hot", _) => " [锁定热盘]".to_string(),
                        (Lang::Zh, "manual_cold", _) => " [锁定冷盘]".to_string(),
                        (Lang::Zh, _, "hot") => {
                            if s.entry_active_pids > 0 {
                                format!(" [自动·热盘·{}进程]", s.entry_active_pids)
                            } else if let Some(sec) = s.entry_cooldown_secs {
                                format!(" [自动·热盘·{}s回冷]", sec)
                            } else {
                                " [自动·热盘]".to_string()
                            }
                        }
                        (Lang::Zh, _, _) => " [自动·冷盘]".to_string(),
                        (Lang::En, "manual_hot", _) => " [Locked Hot]".to_string(),
                        (Lang::En, "manual_cold", _) => " [Locked Cold]".to_string(),
                        (Lang::En, _, "hot") => {
                            if s.entry_active_pids > 0 {
                                format!(" [Auto·Hot·{}pid]", s.entry_active_pids)
                            } else if let Some(sec) = s.entry_cooldown_secs {
                                format!(" [Auto·Hot·{}s]", sec)
                            } else {
                                " [Auto·Hot]".to_string()
                            }
                        }
                        (Lang::En, _, _) => " [Auto·Cold]".to_string(),
                    }
                };
                let dirty_tag = if s.entry_dirty_blocked {
                    self.lang.tr(" [Dirty Locked]", " [脏文件锁定]")
                } else {
                    ""
                };
                format!(
                    "{}{}{} — {} ({})",
                    self.lang.tr("TideCache", "TideCache"),
                    entry_tag,
                    dirty_tag,
                    self.lang.health_label(&s.cold_store_health),
                    self.lang.tbw_level_label(&s.tbw_level)
                )
            }
            None => self
                .lang
                .tr("TideCache Dashboard", "TideCache 控制台")
                .to_string(),
        }
    }

    fn update(&mut self, msg: Message) -> Task<Message> {
        match msg {
            Message::Tick => {
                // Keep language synced if toggled from system tray
                let disk_lang = load_lang_pref();
                if disk_lang != self.lang {
                    self.lang = disk_lang;
                }
                if self.transition != ServiceTransition::None {
                    self.transition_ticks = self.transition_ticks.saturating_add(1);
                    if self.transition == ServiceTransition::Quitting && self.transition_ticks >= 20
                    {
                        return iced::exit();
                    }
                    if matches!(
                        self.transition,
                        ServiceTransition::Starting | ServiceTransition::Restarting { .. }
                    ) && self.transition_ticks >= 100
                    {
                        self.transition = ServiceTransition::None;
                        self.transition_ticks = 0;
                        self.toast = Some((
                            self.lang
                                .tr(
                                    "Timed out waiting for TideCache service to come online",
                                    "等待 TideCache 后台服务上线超时",
                                )
                                .to_string(),
                            true,
                        ));
                    }
                }
                self.spawn_poll()
            }
            Message::Polled(res) => {
                if let Some(s) = res.status {
                    if let Some(ref d) = res.discovery {
                        self.discovery = Some(d.clone());
                    }
                    match self.transition {
                        ServiceTransition::Restarting { prev_started_at_ms } => {
                            let new_started = res
                                .discovery
                                .as_ref()
                                .map(|d| d.started_at_ms)
                                .unwrap_or(0);
                            if new_started != prev_started_at_ms || s.uptime_secs <= 3 {
                                self.transition = ServiceTransition::None;
                                self.transition_ticks = 0;
                                self.cfg_ed.initialized = false;
                                self.rules_ed.initialized = false;
                                self.toast = Some((
                                    self.lang
                                        .tr(
                                            "TideCache service restarted and reconnected",
                                            "TideCache 服务已重启并重新连接",
                                        )
                                        .to_string(),
                                    false,
                                ));
                            } else {
                                // Still talking to the old instance before it finishes draining
                                return Task::none();
                            }
                        }
                        ServiceTransition::Starting => {
                            self.transition = ServiceTransition::None;
                            self.transition_ticks = 0;
                            self.cfg_ed.initialized = false;
                            self.rules_ed.initialized = false;
                            self.toast = Some((
                                self.lang
                                    .tr(
                                        "TideCache service started and connected",
                                        "TideCache 服务已启动并连接",
                                    )
                                    .to_string(),
                                false,
                            ));
                        }
                        ServiceTransition::Quitting => {
                            // Still shutting down/draining dirty writes
                            return Task::none();
                        }
                        ServiceTransition::None => {}
                    }
                    if let Some(prev_seq) = self.pending_rules_reload_seq {
                        if s.rules_reload_seq > prev_seq {
                            self.pending_rules_reload_seq = None;
                            if let Some(ref err) = s.last_rules_reload_error {
                                let msg = match self.lang {
                                    Lang::En => format!(
                                        "Hot-reload failed (previous rules kept): {}",
                                        err
                                    ),
                                    Lang::Zh => format!(
                                        "规则热重载失败（已保留旧规则）：{}",
                                        err
                                    ),
                                };
                                self.rules_ed.error = Some(msg.clone());
                                self.toast = Some((msg, true));
                            } else {
                                self.rules_ed.error = None;
                                self.toast = Some((
                                    self.lang
                                        .tr("Rules hot-reloaded by daemon", "后台已成功热重载规则")
                                        .to_string(),
                                    false,
                                ));
                            }
                        }
                    }
                    if let Some(prev_seq) = self.pending_switch_seq {
                        if s.entry_switch_seq > prev_seq {
                            self.pending_switch_seq = None;
                            if let Some(ref err) = s.entry_last_switch_error {
                                let items_suffix = if s.entry_blocked_items.is_empty() {
                                    String::new()
                                } else {
                                    format!(" ({})", s.entry_blocked_items.join(", "))
                                };
                                let msg = if s.entry_active_pid_blocked {
                                    match self.lang {
                                        Lang::En => format!(
                                            "Lock Cold blocked: active app(s) running{} — close them or click Force Lock Cold",
                                            items_suffix
                                        ),
                                        Lang::Zh => format!(
                                            "已拦截锁定冷盘：检测到程序运行中{} — 建议先关闭程序，或点击「强制锁定冷盘」",
                                            items_suffix
                                        ),
                                    }
                                } else if s.entry_dirty_blocked {
                                    match self.lang {
                                        Lang::En => format!(
                                            "Lock Cold blocked: dirty file(s) locked{} — close the app or click Force Lock Cold",
                                            items_suffix
                                        ),
                                        Lang::Zh => format!(
                                            "无法切回冷盘：脏文件被程序独占锁定{} — 请关闭程序后重试，或点击「强制锁定冷盘」",
                                            items_suffix
                                        ),
                                    }
                                } else {
                                    match self.lang {
                                        Lang::En => format!("Mode switch failed: {}", err),
                                        Lang::Zh => format!("冷热切换失败：{}", err),
                                    }
                                };
                                self.toast = Some((msg, true));
                            } else {
                                let ok_msg = match (self.lang, s.entry_policy.as_str(), s.entry_mode.as_str()) {
                                    (Lang::Zh, "manual_hot", _) => "已锁定热盘加速 (SSD)",
                                    (Lang::Zh, "manual_cold", _) => "已锁定冷盘直通 (HDD · 0-TBW)",
                                    (Lang::Zh, _, "hot") => "已切换为自动托管（当前：热盘）",
                                    (Lang::Zh, _, _) => "已切换为自动托管（当前：冷盘）",
                                    (Lang::En, "manual_hot", _) => "Locked to Hot (SSD Cache)",
                                    (Lang::En, "manual_cold", _) => "Locked to Cold (HDD · 0-TBW)",
                                    (Lang::En, _, "hot") => "Switched to Auto (Now: Hot)",
                                    (Lang::En, _, _) => "Switched to Auto (Now: Cold)",
                                };
                                self.toast = Some((ok_msg.to_string(), false));
                            }
                        }
                    }
                    self.status = Some(s);
                    self.logs = res.logs;
                    self.series = res.series;
                    self.conn_error = None;
                    self.ensure_editors_loaded();
                } else {
                    self.status = None;
                    self.discovery = find_discovery(self.discovery_path.as_deref()).map(|(_, d)| d);
                    if self.transition == ServiceTransition::Quitting {
                        // Daemon + tray finished draining and exited — exit UI cleanly too!
                        return iced::exit();
                    }
                    if self.transition == ServiceTransition::None {
                        self.conn_error = res.error;
                    }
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
                let lang = self.lang;
                let Some(disc) = self.discovery.clone() else {
                    self.toast = Some((
                        lang.tr("No active TideCache connection", "未连接到 TideCache 后台服务")
                            .to_string(),
                        true,
                    ));
                    return Task::none();
                };
                Task::perform(
                    async move {
                        match http_req(&disc, "POST", endpoint) {
                            Ok((202, _)) | Ok((200, _)) => match endpoint {
                                "/api/actions/reconcile" => lang
                                    .tr("Sync triggered", "已触发立即同步")
                                    .to_string(),
                                "/api/actions/evict" => lang
                                    .tr("Cache reclaim triggered", "已触发缓存空间回收")
                                    .to_string(),
                                _ => format!("{} OK", endpoint),
                            },
                            Ok((409, _)) => match endpoint {
                                "/api/actions/reconcile" => lang
                                    .tr("Sync is already running", "同步任务正在运行中")
                                    .to_string(),
                                "/api/actions/evict" => lang
                                    .tr("Cache reclaim is already running", "空间回收任务正在运行中")
                                    .to_string(),
                                _ => format!("ERR: {} HTTP 409", endpoint),
                            },
                            Ok((c, b)) => format!("ERR: {} -> HTTP {} {}", endpoint, c, b),
                            Err(e) => format!(
                                "ERR: {}: {}",
                                lang.tr("Action failed", "操作失败"),
                                e
                            ),
                        }
                    },
                    Message::ActionDone,
                )
            }
            Message::SetEntryPolicy(target_policy, force) => {
                let lang = self.lang;
                let Some(disc) = self.discovery.clone() else {
                    self.toast = Some((
                        lang.tr("No active TideCache connection", "未连接到 TideCache 后台服务")
                            .to_string(),
                        true,
                    ));
                    return Task::none();
                };
                if self
                    .status
                    .as_ref()
                    .map(|s| !s.entry_switching.is_empty())
                    .unwrap_or(false)
                {
                    self.toast = Some((
                        lang.tr(
                            "A Cold/Hot switch is already in progress, please wait",
                            "已有冷热切换正在执行，请等待当前切换完成",
                        )
                        .to_string(),
                        true,
                    ));
                    return Task::none();
                }
                let cur_seq = self
                    .status
                    .as_ref()
                    .map(|s| s.entry_switch_seq)
                    .unwrap_or(0);
                self.pending_switch_seq = Some(cur_seq);
                let endpoint = format!(
                    "/api/actions/set-mode?policy={}&force={}&async=true",
                    target_policy, force
                );
                Task::perform(
                    async move {
                        match http_req(&disc, "POST", &endpoint) {
                            Ok((200 | 202, _)) => match target_policy {
                                "auto" => lang
                                    .tr(
                                        "Switching to Auto mode...",
                                        "已提交：正在切换为自动托管模式...",
                                    )
                                    .to_string(),
                                "manual_hot" => lang
                                    .tr(
                                        "Locking Hot mode (aligning cold/hot directories)...",
                                        "已提交：正在对齐冷热目录并锁定热盘...",
                                    )
                                    .to_string(),
                                _ => lang
                                    .tr(
                                        "Locking Cold mode (flushing dirty writes)...",
                                        "已提交：正在刷盘并锁定冷盘...",
                                    )
                                    .to_string(),
                            },
                            Ok((409, b)) => {
                                if b.contains("in progress") {
                                    format!(
                                        "ERR: {}",
                                        lang.tr(
                                            "Another Cold/Hot switch is already in progress",
                                            "已有冷热切换正在执行，请等待当前切换完成"
                                        )
                                    )
                                } else {
                                    format!(
                                        "ERR: {}",
                                        lang.tr(
                                            "Cannot switch to Cold: dirty files or active apps are blocking",
                                            "无法切回冷盘：存在运行中的程序或被锁定的脏文件"
                                        )
                                    )
                                }
                            }
                            Ok((c, b)) => format!("ERR: set-mode HTTP {} {}", c, b),
                            Err(e) => format!(
                                "ERR: {}: {}",
                                lang.tr("Mode switch failed", "切换模式失败"),
                                e
                            ),
                        }
                    },
                    Message::ActionDone,
                )
            }
            Message::ActionDone(t) => {
                let is_err = t.starts_with("ERR:");
                if is_err {
                    self.pending_rules_reload_seq = None;
                    self.pending_switch_seq = None;
                }
                let clean = t.strip_prefix("ERR: ").unwrap_or(&t).to_string();
                self.toast = Some((clean, is_err));
                self.spawn_poll()
            }
            Message::RestartService => {
                let lang = self.lang;
                let Some(disc) = self.discovery.clone() else {
                    self.toast = Some((
                        lang.tr("No active TideCache connection", "未连接到 TideCache 后台服务")
                            .to_string(),
                        true,
                    ));
                    return Task::none();
                };
                let prev_started = disc.started_at_ms;
                self.transition = ServiceTransition::Restarting {
                    prev_started_at_ms: prev_started,
                };
                self.transition_ticks = 0;
                self.toast = Some((
                    lang.tr("Restarting TideCache service...", "正在重启 TideCache 服务...")
                        .to_string(),
                    false,
                ));
                Task::perform(
                    async move {
                        match http_req(&disc, "POST", "/api/actions/restart") {
                            Ok((202, _)) | Ok((200, _)) => Ok(()),
                            Ok((409, _)) => Err(lang
                                .tr(
                                    "Restart is only supported when running via tidecache-tray",
                                    "仅在通过托盘程序 (tidecache-tray) 运行时支持一键重启",
                                )
                                .to_string()),
                            Ok((c, b)) => Err(format!("HTTP {}: {}", c, b)),
                            Err(e) => Err(e),
                        }
                    },
                    Message::RestartRequested,
                )
            }
            Message::RestartRequested(res) => match res {
                Ok(()) => {
                    self.discovery = None;
                    self.status = None;
                    Task::none()
                }
                Err(e) => {
                    self.transition = ServiceTransition::None;
                    self.transition_ticks = 0;
                    self.toast = Some((e, true));
                    Task::none()
                }
            },
            Message::QuitService => {
                let lang = self.lang;
                let Some(disc) = self.discovery.clone() else {
                    // Already disconnected — exit UI window cleanly
                    return iced::exit();
                };
                self.transition = ServiceTransition::Quitting;
                self.transition_ticks = 0;
                self.toast = Some((
                    lang.tr(
                        "Safely shutting down TideCache (flushing dirty writes to HDD)...",
                        "正在安全退出 TideCache（将缓存修改刷新到冷盘）...",
                    )
                    .to_string(),
                    false,
                ));
                Task::perform(
                    async move {
                        match http_req(&disc, "POST", "/api/actions/shutdown") {
                            Ok((202, _)) | Ok((200, _)) => Ok(()),
                            Ok((c, b)) => Err(format!("HTTP {}: {}", c, b)),
                            Err(e) => Err(e),
                        }
                    },
                    Message::QuitRequested,
                )
            }
            Message::QuitRequested(res) => match res {
                Ok(()) => self.spawn_poll(),
                Err(e) => {
                    let daemon_gone = self
                        .discovery
                        .as_ref()
                        .map(|d| !win32::is_pid_alive(d.pid))
                        .unwrap_or(true)
                        || e.starts_with("IPC connect failed:");
                    if daemon_gone {
                        // Daemon already exited or closed its IPC socket — finish exiting UI cleanly.
                        return iced::exit();
                    }
                    self.transition = ServiceTransition::None;
                    self.transition_ticks = 0;
                    self.toast = Some((e, true));
                    Task::none()
                }
            },
            Message::StartService => {
                let cfg_path = self.active_config_path();
                match launch_tray_with_config(&cfg_path) {
                    Ok(()) => {
                        self.transition = ServiceTransition::Starting;
                        self.transition_ticks = 0;
                        self.conn_error = None;
                        self.discovery = None;
                        self.toast = Some((
                            self.lang
                                .tr("Starting TideCache service...", "正在启动 TideCache 后台服务...")
                                .to_string(),
                            false,
                        ));
                    }
                    Err(e) => {
                        self.toast = Some((e, true));
                    }
                }
                Task::none()
            }
            Message::OpenSetupFromDisconnected => {
                let cfg_path = self.active_config_path();
                self.setup_config_path = cfg_path.clone();
                self.cfg_ed = load_config_into_editor(&cfg_path, None);
                self.setup_mode = true;
                self.toast = None;
                Task::none()
            }
            Message::ExportDiagBundle => {
                let lang = self.lang;
                let Some(disc) = self.discovery.clone() else {
                    self.toast = Some((
                        lang.tr("No active TideCache connection", "未连接到 TideCache 后台服务")
                            .to_string(),
                        true,
                    ));
                    return Task::none();
                };
                Task::perform(
                    async move {
                        match http_req(&disc, "GET", "/api/diag-bundle") {
                            Ok((200, body)) => {
                                let dir = std::env::var_os("LOCALAPPDATA")
                                    .map(PathBuf::from)
                                    .unwrap_or_else(std::env::temp_dir)
                                    .join("TideCache")
                                    .join("logs");
                                let _ = std::fs::create_dir_all(&dir);
                                let out = resolve_unique_diag_bundle_path(
                                    &dir,
                                    &win32::local_timestamp_compact(),
                                );
                                match std::fs::write(&out, body) {
                                    Ok(()) => format!(
                                        "{}: {}",
                                        lang.tr("Saved diag bundle", "已导出诊断包"),
                                        out.display()
                                    ),
                                    Err(e) => format!(
                                        "ERR: {}: {}",
                                        lang.tr("Failed to save diag bundle", "保存诊断包失败"),
                                        e
                                    ),
                                }
                            }
                            Ok((c, b)) => format!("ERR: HTTP {}: {}", c, b),
                            Err(e) => format!("ERR: {}", e),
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
            Message::ApplyPinPreset(preset_id) => {
                if let Some(p) = self.cfg_ed.pin_presets.iter().find(|x| x.id == preset_id) {
                    let mut existing_ext: Vec<String> = split_strict_csv(&self.rules_ed.pin_ext)
                        .into_iter()
                        .map(|s| s.to_ascii_lowercase())
                        .collect();
                    for ext in &p.extensions {
                        let norm = if ext.starts_with('.') {
                            ext.to_ascii_lowercase()
                        } else {
                            format!(".{}", ext.to_ascii_lowercase())
                        };
                        if !existing_ext.iter().any(|e| e == &norm) {
                            existing_ext.push(norm);
                        }
                    }
                    self.rules_ed.pin_ext = format_csv_list(&existing_ext);

                    let mut existing_paths: Vec<String> = split_strict_csv(&self.rules_ed.pin_paths)
                        .into_iter()
                        .map(|s| s.replace('\\', "/").trim_matches('/').to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    for path in &p.paths {
                        let norm = path.replace('\\', "/").trim_matches('/').to_string();
                        if !norm.is_empty() && !existing_paths.iter().any(|x| x.eq_ignore_ascii_case(&norm)) {
                            existing_paths.push(norm);
                        }
                    }
                    self.rules_ed.pin_paths = format_csv_list(&existing_paths);
                    self.rules_ed.error = None;
                }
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
                self.rules_ed.error = None;
                self.rules_ed.loaded_from = path.display().to_string();
                let disc_opt = self.discovery.clone();
                let daemon_has_rules_file = self
                    .status
                    .as_ref()
                    .and_then(|s| s.rules_file.as_ref())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                if disc_opt.is_some() && !daemon_has_rules_file {
                    // Auto-wire [mount].rules_file into config.toml so the user never hits
                    // a raw 409 {"error":"no rules_file configured"} error.
                    let cfg_path = self.active_config_path();
                    let _ = ensure_rules_file_in_config(&cfg_path, &path);
                    self.toast = Some((
                        match self.lang {
                            Lang::En => format!(
                                "Saved {} and enabled mount.rules_file in config.toml — restart service once to activate hot-reload",
                                path.display()
                            ),
                            Lang::Zh => format!(
                                "已保存 {} 并自动写入 config.toml — 点击「重启服务」一次即可启用热重载",
                                path.display()
                            ),
                        },
                        false,
                    ));
                    return Task::none();
                }
                let current_seq = self
                    .status
                    .as_ref()
                    .map(|s| s.rules_reload_seq)
                    .unwrap_or(0);
                if disc_opt.is_some() {
                    self.pending_rules_reload_seq = Some(current_seq);
                }
                Task::perform(
                    async move {
                        if let Some(disc) = disc_opt {
                            match http_req(&disc, "POST", "/api/actions/reload-rules") {
                                Ok((c, _)) if c == 200 || c == 202 => {
                                    format!("Saved {}, awaiting daemon reload...", path.display())
                                }
                                Ok((409, b)) => format!(
                                    "ERR: Saved {}, but daemon rejected reload (409): {}",
                                    path.display(),
                                    b
                                ),
                                Ok((c, b)) => format!(
                                    "ERR: Saved {}, reload returned HTTP {}: {}",
                                    path.display(),
                                    c,
                                    b
                                ),
                                Err(e) => {
                                    format!("ERR: Saved {}, reload failed: {}", path.display(), e)
                                }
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
            Message::CfgProfileSelected(prof_id) => {
                if let Some(p) = find_profile(&self.cfg_ed.profiles, &prof_id) {
                    self.cfg_ed.profile = p.id.clone();
                    self.cfg_ed.daily_budget_gb = p.daily_budget_gb.to_string();
                } else {
                    let key = normalize_profile_key(&prof_id);
                    let (tbw_gb, _) = profile_defaults(key);
                    self.cfg_ed.profile = key.to_string();
                    self.cfg_ed.daily_budget_gb = tbw_gb.to_string();
                }
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgMaxCacheGbChanged(v) => {
                self.cfg_ed.max_cache_gb = v;
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgTbwBudgetGbChanged(v) => {
                self.cfg_ed.daily_budget_gb = v;
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgEntryPathChanged(v) => {
                self.cfg_ed.entry_path = v;
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgColdStoreChanged(v) => {
                self.cfg_ed.cold_store = v;
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgSyncRootChanged(v) => {
                self.cfg_ed.sync_root = v;
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgIgnoreExesDraftChanged(v) => {
                self.cfg_ed.ignore_exes_draft = v;
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgIgnoreExesAdd => {
                if !self.cfg_ed.ignore_exes_draft.trim().is_empty() {
                    self.cfg_ed.ignore_exes =
                        append_csv_tags(&self.cfg_ed.ignore_exes, &self.cfg_ed.ignore_exes_draft);
                    self.cfg_ed.ignore_exes_draft.clear();
                    self.cfg_ed.error = None;
                }
                Task::none()
            }
            Message::CfgIgnoreExesRemove(idx) => {
                let (updated, _) = remove_csv_tag(&self.cfg_ed.ignore_exes, idx);
                self.cfg_ed.ignore_exes = updated;
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgIgnoreExesEdit(idx) => {
                // Commit any in-progress draft first so switching chips never loses text.
                if !self.cfg_ed.ignore_exes_draft.trim().is_empty() {
                    self.cfg_ed.ignore_exes =
                        append_csv_tags(&self.cfg_ed.ignore_exes, &self.cfg_ed.ignore_exes_draft);
                    self.cfg_ed.ignore_exes_draft.clear();
                }
                let (updated, removed) = remove_csv_tag(&self.cfg_ed.ignore_exes, idx);
                self.cfg_ed.ignore_exes = updated;
                if let Some(item) = removed {
                    self.cfg_ed.ignore_exes_draft = item;
                }
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgPassthroughDirsDraftChanged(v) => {
                self.cfg_ed.passthrough_dirs_draft = v;
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgPassthroughDirsAdd => {
                if !self.cfg_ed.passthrough_dirs_draft.trim().is_empty() {
                    self.cfg_ed.passthrough_dirs = append_csv_tags(
                        &self.cfg_ed.passthrough_dirs,
                        &self.cfg_ed.passthrough_dirs_draft,
                    );
                    self.cfg_ed.passthrough_dirs_draft.clear();
                    self.cfg_ed.error = None;
                }
                Task::none()
            }
            Message::CfgPassthroughDirsRemove(idx) => {
                let (updated, _) = remove_csv_tag(&self.cfg_ed.passthrough_dirs, idx);
                self.cfg_ed.passthrough_dirs = updated;
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgPassthroughDirsEdit(idx) => {
                if !self.cfg_ed.passthrough_dirs_draft.trim().is_empty() {
                    self.cfg_ed.passthrough_dirs = append_csv_tags(
                        &self.cfg_ed.passthrough_dirs,
                        &self.cfg_ed.passthrough_dirs_draft,
                    );
                    self.cfg_ed.passthrough_dirs_draft.clear();
                }
                let (updated, removed) = remove_csv_tag(&self.cfg_ed.passthrough_dirs, idx);
                self.cfg_ed.passthrough_dirs = updated;
                if let Some(item) = removed {
                    self.cfg_ed.passthrough_dirs_draft = item;
                }
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::CfgSmartAutoHotChanged(v) => {
                self.cfg_ed.smart_auto_hot = v;
                self.cfg_ed.error = None;
                Task::none()
            }
            Message::ToggleAdvancedEntryDrawer => {
                self.cfg_ed.show_advanced_entry = !self.cfg_ed.show_advanced_entry;
                Task::none()
            }
            Message::RemoveAutoPassthrough(dir) => {
                let lang = self.lang;
                let Some(disc) = self.discovery.clone() else {
                    self.toast = Some((
                        lang.tr("No active TideCache connection", "未连接到 TideCache 后台服务")
                            .to_string(),
                        true,
                    ));
                    return Task::none();
                };
                let payload = serde_json::json!({ "dir": dir }).to_string();
                Task::perform(
                    async move {
                        match http_post_json(&disc, "/api/actions/remove-auto-passthrough", &payload) {
                            Ok((200, _)) => match lang {
                                Lang::Zh => format!("已撤销自动直通并加入排除名单：{}", dir),
                                Lang::En => format!("Revoked auto-passthrough and excluded: {}", dir),
                            },
                            Ok((code, body)) => {
                                format!("remove-auto-passthrough HTTP {}: {}", code, body)
                            }
                            Err(e) => format!("remove-auto-passthrough failed: {}", e),
                        }
                    },
                    Message::ActionDone,
                )
            }
            Message::ToggleRuntimeDebugLog => {
                let lang = self.lang;
                let Some(disc) = self.discovery.clone() else {
                    self.toast = Some((
                        lang.tr("No active TideCache connection", "未连接到 TideCache 后台服务")
                            .to_string(),
                        true,
                    ));
                    return Task::none();
                };
                let currently_debug = self
                    .status
                    .as_ref()
                    .map(|s| s.log_level.eq_ignore_ascii_case("debug"))
                    .unwrap_or(false);
                let target = if currently_debug { "info" } else { "debug" };
                let endpoint = format!("/api/actions/log-level?level={}", target);
                Task::perform(
                    async move {
                        match http_req(&disc, "POST", &endpoint) {
                            Ok((200, _)) => {
                                if target == "debug" {
                                    lang.tr(
                                        "Debug logging enabled (live, no restart needed)",
                                        "已开启调试日志（即时生效，无需重启）",
                                    )
                                    .to_string()
                                } else {
                                    lang.tr(
                                        "Debug logging disabled (back to INFO)",
                                        "已关闭调试日志（恢复为 INFO 级别）",
                                    )
                                    .to_string()
                                }
                            }
                            Ok((c, b)) => format!("ERR: HTTP {} {}", c, b),
                            Err(e) => format!("ERR: {}", e),
                        }
                    },
                    Message::ActionDone,
                )
            }
            Message::SaveConfig => {
                self.cfg_ed.flush_tag_drafts();
                let path = self.active_config_path();
                let path_check = if self.setup_mode {
                    validate_setup_paths(&self.cfg_ed, self.lang)
                } else {
                    validate_three_paths(&self.cfg_ed, self.lang)
                };
                if let Err(e) = path_check {
                    self.cfg_ed.error = Some(e.clone());
                    self.toast = Some((e, true));
                    return Task::none();
                }
                match save_config_toml(&path, &self.cfg_ed) {
                    Ok(()) => {
                        self.cfg_ed.error = None;
                        self.cfg_ed.loaded_from = path.display().to_string();
                        self.toast = Some((
                            match self.lang {
                                Lang::En => format!("Saved {} — restart service to apply", path.display()),
                                Lang::Zh => format!("已保存 {} — 点击「重启服务」即可生效", path.display()),
                            },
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
            Message::SaveAndRestartConfig => {
                self.cfg_ed.flush_tag_drafts();
                let path = self.active_config_path();
                if let Err(e) = validate_three_paths(&self.cfg_ed, self.lang) {
                    self.cfg_ed.error = Some(e.clone());
                    self.toast = Some((e, true));
                    return Task::none();
                }
                if let Err(e) = save_config_toml(&path, &self.cfg_ed) {
                    self.cfg_ed.error = Some(e.clone());
                    self.toast = Some((e, true));
                    return Task::none();
                }
                self.cfg_ed.error = None;
                self.cfg_ed.loaded_from = path.display().to_string();
                self.update(Message::RestartService)
            }
            Message::SetupSaveAndStart => {
                let path = self.active_config_path();
                if let Err(e) = validate_setup_paths(&self.cfg_ed, self.lang) {
                    self.cfg_ed.error = Some(e.clone());
                    self.toast = Some((e, true));
                    return Task::none();
                }
                if let Err(e) = save_config_toml(&path, &self.cfg_ed) {
                    self.cfg_ed.error = Some(e.clone());
                    self.toast = Some((e, true));
                    return Task::none();
                }
                // Running service connected: reuse graceful restart so new paths take effect
                if !self.started_in_setup && self.discovery.is_some() {
                    let can_restart = self
                        .status
                        .as_ref()
                        .map(|s| s.can_restart)
                        .unwrap_or(false);
                    self.setup_mode = false;
                    self.cfg_ed.error = None;
                    self.cfg_ed.loaded_from = path.display().to_string();
                    if can_restart {
                        return self.update(Message::RestartService);
                    }
                    self.toast = Some((
                        match self.lang {
                            Lang::En => format!("Saved {} — restart service to apply", path.display()),
                            Lang::Zh => format!("已保存 {} — 重启服务后生效", path.display()),
                        },
                        false,
                    ));
                    return Task::none();
                }
                match launch_tray_with_config(&path) {
                    Ok(()) => {
                        if self.started_in_setup {
                            iced::exit()
                        } else {
                            self.setup_mode = false;
                            self.transition = ServiceTransition::Starting;
                            self.transition_ticks = 0;
                            self.conn_error = None;
                            self.discovery = None;
                            self.toast = Some((
                                self.lang
                                    .tr(
                                        "Saved config and starting TideCache...",
                                        "配置已保存，正在启动 TideCache...",
                                    )
                                    .to_string(),
                                false,
                            ));
                            self.spawn_poll()
                        }
                    }
                    Err(e) => {
                        self.cfg_ed.error = Some(e.clone());
                        self.toast = Some((e, true));
                        Task::none()
                    }
                }
            }
            Message::SetupCancel => {
                if self.started_in_setup {
                    iced::exit()
                } else {
                    self.setup_mode = false;
                    self.toast = None;
                    Task::none()
                }
            }
            Message::ReloadConfigFromDisk => {
                let path = self.active_config_path();
                self.cfg_ed = load_config_into_editor(&path, self.status.as_ref());
                self.toast = Some((
                    match self.lang {
                        Lang::En => format!("Reloaded {}", path.display()),
                        Lang::Zh => format!("已重新加载 {}", path.display()),
                    },
                    false,
                ));
                Task::none()
            }
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        if self.setup_mode {
            Subscription::none()
        } else if self.transition != ServiceTransition::None {
            iced::time::every(Duration::from_millis(600)).map(|_| Message::Tick)
        } else {
            iced::time::every(Duration::from_secs(2)).map(|_| Message::Tick)
        }
    }

    fn theme(&self) -> Theme {
        Theme::Light
    }

    fn view(&self) -> Element<'_, Message> {
        let lang = self.lang;
        if self.setup_mode {
            let live_restart = !self.started_in_setup
                && self.discovery.is_some()
                && self.status.as_ref().map(|s| s.can_restart).unwrap_or(false);
            return view_setup(
                &self.cfg_ed,
                &self.setup_config_path,
                &self.toast,
                lang,
                live_restart,
            );
        }
        let connected = self.status.is_some() && self.transition == ServiceTransition::None;
        let can_restart = self
            .status
            .as_ref()
            .map(|s| s.can_restart)
            .unwrap_or(false);

        let mut nav_row = row![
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
        ]
        .spacing(6)
        .align_y(iced::Alignment::Center);

        if connected {
            nav_row = nav_row
                .push(
                    button(text(lang.tr("Sync Now", "立即同步")).size(12))
                        .style(button::secondary)
                        .on_press(Message::Action("/api/actions/reconcile")),
                )
                .push(
                    button(text(lang.tr("Reclaim", "回收空间")).size(12))
                        .style(button::secondary)
                        .on_press(Message::Action("/api/actions/evict")),
                );
            if can_restart {
                nav_row = nav_row.push(
                    button(text(lang.tr("Restart", "重启服务")).size(12))
                        .style(button::secondary)
                        .on_press(Message::RestartService),
                );
            }
            nav_row = nav_row.push(
                button(text(lang.tr("Quit Safely", "安全退出")).size(12))
                    .style(button::danger)
                    .on_press(Message::QuitService),
            );
        } else if self.transition == ServiceTransition::None {
            nav_row = nav_row.push(
                button(text(lang.tr("Start Service", "启动服务")).size(12))
                    .style(button::primary)
                    .on_press(Message::StartService),
            );
        }

        let nav = container(nav_row)
            .padding([10, 14])
            .width(Length::Fill)
            .style(card_style);

        let body: Element<'_, Message> = if self.transition != ServiceTransition::None {
            let elapsed_secs = self.transition_ticks as f32 * 0.6;
            let (headline, detail, accent, steps, active_idx, progress, tip): (
                &str,
                &str,
                Color,
                [&str; 3],
                usize,
                f32,
                &str,
            ) = match self.transition {
                ServiceTransition::Starting => {
                    let step = if self.transition_ticks < 2 {
                        0
                    } else if self.transition_ticks < 5 {
                        1
                    } else {
                        2
                    };
                    let pct = (0.15 + (self.transition_ticks as f32 * 0.14)).min(0.92);
                    let tip_msg = if self.transition_ticks >= 8 {
                        lang.tr(
                            "Still waiting for IPC — if this is the first launch after reboot, Windows Cloud Filter may take a moment to mount.",
                            "仍在等待 IPC 就绪 — 若为重启后首次挂载或冷盘休眠唤醒，系统可能需要多几秒。",
                        )
                    } else {
                        lang.tr(
                            "Crash-recovery scan runs silently in the background once connected.",
                            "连接成功后，异常恢复扫描将在后台静默执行，不再阻塞进入控制台。",
                        )
                    };
                    (
                        lang.tr("Starting TideCache service...", "正在启动 TideCache 服务..."),
                        lang.tr(
                            "Launching background tray daemon and mounting Sync Root.",
                            "正在拉起后台托盘服务并挂载缓存目录，完成后自动进入控制台。",
                        ),
                        ACCENT_BLUE,
                        [
                            lang.tr("Launch background tray process", "启动后台托盘进程"),
                            lang.tr("Connect Cloud Filter Sync Root", "挂载 Cloud Filter 缓存目录"),
                            lang.tr("Establish local IPC connection", "建立本地 IPC 监控连接"),
                        ],
                        step,
                        pct,
                        tip_msg,
                    )
                }
                ServiceTransition::Restarting { .. } => {
                    let step = if self.transition_ticks < 3 {
                        0
                    } else if self.transition_ticks < 6 {
                        1
                    } else {
                        2
                    };
                    let pct = (0.12 + (self.transition_ticks as f32 * 0.12)).min(0.92);
                    let tip_msg = if self.transition_ticks >= 8 {
                        lang.tr(
                            "Flushing dirty writes to HDD can take longer if files were recently modified.",
                            "若近期有修改文件，将脏数据安全刷回冷盘可能会多花几秒。",
                        )
                    } else {
                        lang.tr(
                            "New configuration values will take effect automatically once reconnected.",
                            "新配置将在重新连接后自动生效。",
                        )
                    };
                    (
                        lang.tr("Restarting TideCache service...", "正在重启 TideCache 服务..."),
                        lang.tr(
                            "Flushing cached writes safely to HDD and reloading configuration.",
                            "正在将缓存修改安全刷新到冷盘并重新加载配置。",
                        ),
                        ACCENT_BLUE,
                        [
                            lang.tr("Flush pending writes to HDD", "刷新待回写脏数据到冷盘"),
                            lang.tr("Restart daemon with new config", "按新配置重启后台服务"),
                            lang.tr("Reconnect dashboard IPC", "重新连接控制台 IPC"),
                        ],
                        step,
                        pct,
                        tip_msg,
                    )
                }
                ServiceTransition::Quitting => {
                    let step = if self.transition_ticks < 2 {
                        0
                    } else if self.transition_ticks < 5 {
                        1
                    } else {
                        2
                    };
                    let pct = (0.20 + (self.transition_ticks as f32 * 0.18)).min(0.95);
                    (
                        lang.tr("Safely shutting down TideCache...", "正在安全退出 TideCache..."),
                        lang.tr(
                            "Flushing dirty writes to HDD before stopping service, tray, and dashboard.",
                            "正在将未落盘修改安全刷新到冷盘，完成后将自动关闭后台服务、托盘与控制台。",
                        ),
                        ACCENT_AMBER,
                        [
                            lang.tr("Stop accepting new sync work", "停止接收新同步任务"),
                            lang.tr("Flush dirty writes to HDD", "将脏数据安全写回冷盘"),
                            lang.tr("Disconnect mount & exit cleanly", "断开挂载并安全退出"),
                        ],
                        step,
                        pct,
                        lang.tr(
                            "Closing safely prevents data loss or out-of-sync placeholders.",
                            "安全退出可避免数据丢失或占位符状态不同步。",
                        ),
                    )
                }
                ServiceTransition::None => ("", "", TEXT_PRIMARY, ["", "", ""], 0, 0.0, ""),
            };

            let elapsed_text = match lang {
                Lang::En => format!("Elapsed: {:.1}s", elapsed_secs),
                Lang::Zh => format!("已耗时 {:.1} 秒", elapsed_secs),
            };
            let mut steps_col = column![].spacing(6);
            for (i, label) in steps.iter().enumerate() {
                let (marker, color) = if i < active_idx {
                    ("√", ACCENT_GREEN)
                } else if i == active_idx {
                    ("●", accent)
                } else {
                    ("○", TEXT_MUTED)
                };
                steps_col = steps_col.push(
                    row![
                        text(marker).size(12).color(color),
                        text(*label).size(12).color(if i == active_idx {
                            TEXT_PRIMARY
                        } else if i < active_idx {
                            TEXT_SECONDARY
                        } else {
                            TEXT_MUTED
                        }),
                    ]
                    .spacing(8)
                    .align_y(iced::Alignment::Center),
                );
            }

            container(
                column![
                    row![
                        text(headline).size(19).color(accent),
                        Space::with_width(Length::Fill),
                        text(elapsed_text).size(12).color(TEXT_SECONDARY),
                    ]
                    .align_y(iced::Alignment::Center),
                    text(detail).size(13).color(TEXT_SECONDARY),
                    progress_bar(0.0..=1.0, progress).height(8),
                    Space::with_height(2),
                    steps_col,
                    Space::with_height(2),
                    text(tip).size(11).color(TEXT_MUTED),
                ]
                .spacing(10),
            )
            .padding(24)
            .width(Length::Fill)
            .style(card_style)
            .into()
        } else if let Some(ref err) = self.conn_error {
            container(
                column![
                    text(lang.tr(
                        "TideCache Service Is Not Running",
                        "TideCache 后台服务未运行"
                    ))
                    .size(20)
                    .color(TEXT_PRIMARY),
                    text(lang.tr(
                        "The background service is stopped or has not been started yet. You can start it directly or edit the configuration first.",
                        "后台服务已停止或尚未启动。你可以直接启动后台服务，或先修改配置后再启动。"
                    ))
                    .size(13)
                    .color(TEXT_SECONDARY),
                    Space::with_height(6),
                    row![
                        button(text(lang.tr("Start TideCache Service", "启动 TideCache 服务")).size(13))
                            .style(button::primary)
                            .padding([8, 16])
                            .on_press(Message::StartService),
                        button(text(lang.tr("Edit Config", "修改配置")).size(13))
                            .style(button::secondary)
                            .padding([8, 14])
                            .on_press(Message::OpenSetupFromDisconnected),
                    ]
                    .spacing(10),
                    Space::with_height(4),
                    text(format!("{}: {}", lang.tr("Detail", "详情"), err))
                        .size(11)
                        .color(TEXT_MUTED),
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
                Tab::Logs => view_logs(
                    &self.logs,
                    &self.log_level,
                    &self.log_query,
                    s.log_level.eq_ignore_ascii_case("debug"),
                    lang,
                ),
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

fn fmt_baseline_age(last_scan_ts_ms: u64, lang: Lang) -> String {
    if last_scan_ts_ms == 0 {
        return lang
            .tr("Awaiting first scan", "待首次扫描校准")
            .to_string();
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(last_scan_ts_ms);
    let age_secs = now_ms.saturating_sub(last_scan_ts_ms) / 1000;
    if age_secs < 60 {
        lang.tr("Synced just now", "刚刚校准").to_string()
    } else if age_secs < 3600 {
        let mins = age_secs / 60;
        match lang {
            Lang::En => format!("Baseline {}m ago", mins),
            Lang::Zh => format!("基线 {} 分钟前", mins),
        }
    } else {
        let hrs = age_secs / 3600;
        match lang {
            Lang::En => format!("Baseline {}h ago", hrs),
            Lang::Zh => format!("基线 {} 小时前", hrs),
        }
    }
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

    let cache_value = if s.last_scan_ts_ms == 0 && s.estimated_cache_bytes == 0 {
        lang.tr("Pending", "待扫描").to_string()
    } else {
        fmt_mib_or_gib(s.estimated_cache_bytes)
    };
    let age_label = fmt_baseline_age(s.last_scan_ts_ms, lang);
    let cache_sub = if s.max_cache_bytes > 0 {
        format!(
            "{} · {} {}",
            age_label,
            lang.tr("Quota", "配额"),
            fmt_mib_or_gib(s.max_cache_bytes),
        )
    } else {
        format!("{} · {}", age_label, lang.tr("No quota limit", "无配额上限"))
    };

    let top_cards = row![
        card(
            lang.tr("CACHE USED (EST)", "SSD 缓存占用（估算）"),
            cache_value,
            cache_sub,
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

    let mut header_row = row![health_badge].spacing(8).align_y(iced::Alignment::Center);
    if !s.entry_path.is_empty() {
        let is_hot = s.entry_mode.eq_ignore_ascii_case("hot");
        let policy = if s.entry_policy.is_empty() {
            "auto"
        } else {
            s.entry_policy.as_str()
        };
        let (mode_fg, mode_bg, mode_txt) = if is_hot {
            let suffix = match policy {
                "manual_hot" => lang.tr(" · Locked", " · 已锁定").to_string(),
                _ if s.entry_active_pids > 0 => match lang {
                    Lang::Zh => format!(" · 自动 ({} 进程)", s.entry_active_pids),
                    Lang::En => format!(" · Auto ({} active)", s.entry_active_pids),
                },
                _ => match s.entry_cooldown_secs {
                    Some(sec) => match lang {
                        Lang::Zh => format!(" · 自动 ({}s 后回冷)", sec),
                        Lang::En => format!(" · Auto ({}s to Cold)", sec),
                    },
                    None => lang.tr(" · Auto", " · 自动").to_string(),
                },
            };
            (
                Color::from_rgb(0.85, 0.36, 0.06),
                Color::from_rgb(1.0, 0.94, 0.88),
                format!("{}{}", lang.tr("Hot (SSD)", "热盘加速 (SSD)"), suffix),
            )
        } else {
            let suffix = if policy == "manual_cold" {
                lang.tr(" · Locked", " · 已锁定")
            } else {
                lang.tr(" · Auto", " · 自动")
            };
            (
                ACCENT_GREEN,
                Color::from_rgb(0.91, 0.97, 0.93),
                format!(
                    "{}{}",
                    lang.tr("Cold (HDD · 0-TBW)", "冷盘直通 (HDD · 0-TBW)"),
                    suffix
                ),
            )
        };
        let mode_badge = container(text(mode_txt).size(12).color(mode_fg))
            .padding([4, 10])
            .style(badge_style(mode_bg, mode_fg));

        let is_switching = !s.entry_switching.is_empty();
        let auto_btn_base = button(text(lang.tr("Auto", "自动")).size(11))
            .style(if policy == "auto" {
                button::primary
            } else {
                button::secondary
            })
            .padding([4, 9]);
        let auto_btn = if is_switching {
            auto_btn_base
        } else {
            auto_btn_base.on_press(Message::SetEntryPolicy("auto", false))
        };
        let hot_btn_base = button(text(lang.tr("Lock Hot", "锁定热盘")).size(11))
            .style(if policy == "manual_hot" {
                button::primary
            } else {
                button::secondary
            })
            .padding([4, 9]);
        let hot_btn = if is_switching {
            hot_btn_base
        } else {
            hot_btn_base.on_press(Message::SetEntryPolicy("manual_hot", false))
        };
        let cold_btn_base = button(text(lang.tr("Lock Cold", "锁定冷盘")).size(11))
            .style(if policy == "manual_cold" {
                button::primary
            } else {
                button::secondary
            })
            .padding([4, 9]);
        let cold_btn = if is_switching {
            cold_btn_base
        } else {
            cold_btn_base.on_press(Message::SetEntryPolicy("manual_cold", false))
        };

        header_row = header_row
            .push(mode_badge)
            .push(row![auto_btn, hot_btn, cold_btn].spacing(4));
        if s.cold_penetration_active {
            let proc_name = s
                .cold_penetration_process
                .as_deref()
                .unwrap_or("unknown");
            let mb = s.cold_penetration_bytes as f64 / (1024.0 * 1024.0);
            let warn_txt = match lang {
                Lang::Zh => format!(
                    "⚠ 冷模式穿透: {} ({:.1} MiB) · 请检查启动器是否直指缓存目录",
                    proc_name, mb
                ),
                Lang::En => format!(
                    "⚠ Cold bypass: {} ({:.1} MiB) · Check launcher path",
                    proc_name, mb
                ),
            };
            header_row = header_row.push(
                container(text(warn_txt).size(11).color(ACCENT_AMBER))
                    .padding([3, 8])
                    .style(badge_style(Color::from_rgb(0.99, 0.96, 0.89), ACCENT_AMBER)),
            );
        }
        if !s.update_retreat_state.is_empty() {
            let (rt_fg, rt_bg, rt_txt) = match s.update_retreat_state.as_str() {
                "retreating" => (
                    ACCENT_AMBER,
                    Color::from_rgb(0.99, 0.96, 0.89),
                    lang.tr(
                        "Update write detected · Retreating to Cold...",
                        "检测到更新写入 · 正在安全退冷...",
                    ),
                ),
                "cold_updating" => (
                    ACCENT_BLUE,
                    Color::from_rgb(0.91, 0.95, 1.0),
                    lang.tr(
                        "Updating · Cold 0-TBW Guard",
                        "更新写入中 · 冷盘 0-TBW 保护",
                    ),
                ),
                _ => (
                    ACCENT_GREEN,
                    Color::from_rgb(0.91, 0.97, 0.93),
                    lang.tr(
                        "Writes settled · Returning to Hot...",
                        "写入已停止，即将自动切回热盘...",
                    ),
                ),
            };
            header_row = header_row.push(
                container(text(rt_txt).size(11).color(rt_fg))
                    .padding([3, 8])
                    .style(badge_style(rt_bg, rt_fg)),
            );
        } else if is_switching {
            let sw_txt = if s.entry_switching == "to_hot" {
                lang.tr("Aligning -> Hot...", "正在对齐切热盘...")
            } else {
                lang.tr("Flushing -> Cold...", "正在刷盘切冷盘...")
            };
            header_row = header_row.push(
                container(text(sw_txt).size(11).color(ACCENT_AMBER))
                    .padding([3, 8])
                    .style(badge_style(Color::from_rgb(0.99, 0.96, 0.89), ACCENT_AMBER)),
            );
        }
        if s.entry_dirty_blocked {
            header_row = header_row.push(
                container(
                    text(lang.tr("Dirty locked", "脏文件锁定中"))
                        .size(11)
                        .color(ACCENT_AMBER),
                )
                .padding([3, 8])
                .style(badge_style(Color::from_rgb(0.99, 0.96, 0.89), ACCENT_AMBER)),
            );
        } else if s.entry_active_pid_blocked {
            header_row = header_row.push(
                container(
                    text(lang.tr("App running", "程序运行中"))
                        .size(11)
                        .color(ACCENT_AMBER),
                )
                .padding([3, 8])
                .style(badge_style(Color::from_rgb(0.99, 0.96, 0.89), ACCENT_AMBER)),
            );
        }
    }
    header_row = header_row
        .push(Space::with_width(8))
        .push(
            text(format!(
                "PID {} · {} {}s",
                s.pid,
                lang.tr("Uptime", "运行时间"),
                s.uptime_secs
            ))
            .size(12)
            .color(TEXT_SECONDARY),
        )
        .push(Space::with_width(Length::Fill))
        .push(
            text(format!(
                "{}: {} · {}: {}",
                lang.tr("Ghost hits", "幽灵命中"),
                s.ghost_hits,
                lang.tr("Churn", "回流抖动"),
                s.rehydration_churn
            ))
            .size(12)
            .color(TEXT_SECONDARY),
        );

    let mut meta_col = column![header_row, Space::with_height(4)].spacing(4);
    if !s.entry_path.is_empty()
        && (s.entry_dirty_blocked
            || s.entry_active_pid_blocked
            || s.entry_last_switch_error.is_some())
    {
        let is_switching = !s.entry_switching.is_empty();
        let items_str = if s.entry_blocked_items.is_empty() {
            String::new()
        } else {
            format!(" — {}", s.entry_blocked_items.join(", "))
        };
        let (banner_fg, banner_bg, banner_msg, show_force_cold) = if s.entry_active_pid_blocked {
            (
                ACCENT_AMBER,
                Color::from_rgb(0.99, 0.96, 0.89),
                match lang {
                    Lang::En => format!(
                        "Switch to Cold blocked: active app(s) still running{}. Close them first to avoid split Cold/Hot I/O.",
                        items_str
                    ),
                    Lang::Zh => format!(
                        "已拦截切回冷盘：检测到程序仍在运行{}。建议先退出程序以避免冷热视图分裂。",
                        items_str
                    ),
                },
                true,
            )
        } else if s.entry_dirty_blocked {
            (
                ACCENT_AMBER,
                Color::from_rgb(0.99, 0.96, 0.89),
                match lang {
                    Lang::En => format!(
                        "Switch to Cold blocked: dirty file(s) locked by an active app{}. Close the app to flush safely.",
                        items_str
                    ),
                    Lang::Zh => format!(
                        "已拦截切回冷盘：脏文件被程序独占锁定{}。关闭程序后即可安全刷盘切冷。",
                        items_str
                    ),
                },
                true,
            )
        } else {
            let err_txt = s.entry_last_switch_error.as_deref().unwrap_or("");
            (
                ACCENT_RED,
                Color::from_rgb(0.99, 0.92, 0.92),
                match lang {
                    Lang::En => format!("Last Cold/Hot switch error: {}", err_txt),
                    Lang::Zh => format!("最近一次冷热切换失败：{}", err_txt),
                },
                false,
            )
        };
        let mut alert_row = row![text(banner_msg).size(12).color(banner_fg)]
            .spacing(10)
            .align_y(iced::Alignment::Center);
        if show_force_cold {
            let force_btn_base = button(
                text(lang.tr("Force Lock Cold", "强制锁定冷盘")).size(11),
            )
            .style(button::danger)
            .padding([4, 10]);
            let force_btn = if is_switching {
                force_btn_base
            } else {
                force_btn_base.on_press(Message::SetEntryPolicy("manual_cold", true))
            };
            alert_row = alert_row
                .push(Space::with_width(Length::Fill))
                .push(force_btn);
        }
        meta_col = meta_col.push(
            container(alert_row)
                .padding([7, 10])
                .width(Length::Fill)
                .style(badge_style(banner_bg, banner_fg)),
        );
    }
    if !s.entry_path.is_empty() {
        meta_col = meta_col.push(
            text(format!(
                "{}: {} (pids={})",
                lang.tr("Entry Path", "统一入口"),
                s.entry_path,
                s.entry_active_pids
            ))
            .size(12)
            .color(TEXT_SECONDARY),
        );
    }
    meta_col = meta_col
        .push(
            text(format!("{}:  {}", lang.tr("Sync Root", "挂载目录"), s.sync_root))
                .size(12)
                .color(TEXT_SECONDARY),
        )
        .push(
            text(format!("{}: {}", lang.tr("Cold Store", "冷盘目录"), s.cold_store))
                .size(12)
                .color(TEXT_SECONDARY),
        )
        .push(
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
        );

    let meta = container(meta_col).padding(16).style(card_style);

    column![top_cards, bars, meta].spacing(12).into()
}

fn bar_fill_style(color: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        background: Some(Background::Color(color)),
        border: Border {
            color,
            width: 0.0,
            radius: 2.0.into(),
        },
        ..Default::default()
    }
}

fn chart_plot_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgb(0.976, 0.984, 0.992))), // #F9FBFE
        border: Border {
            color: GRID_LINE,
            width: 1.0,
            radius: 6.0.into(),
        },
        ..Default::default()
    }
}

fn trend_card<'a>(
    title: String,
    values: &[f32],
    color: Color,
    unit: &'static str,
    lang: Lang,
) -> Element<'a, Message> {
    let clean: Vec<f32> = values
        .iter()
        .map(|&v| if v.is_finite() && v > 0.0 { v } else { 0.0 })
        .collect();
    let max_v = clean.iter().copied().fold(0.0f32, f32::max);
    let last_v = clean.last().copied().unwrap_or(0.0);

    let stats_text = if clean.is_empty() {
        lang.tr("Waiting for samples...", "等待采样数据...").to_string()
    } else if unit == "x" {
        format!(
            "{} {:.2}x · {} {:.2}x",
            lang.tr("Now", "当前"),
            last_v,
            lang.tr("Peak", "峰值"),
            max_v
        )
    } else {
        format!(
            "{} {:.1} {} · {} {:.1} {}",
            lang.tr("Now", "当前"),
            last_v,
            unit,
            lang.tr("Peak", "峰值"),
            max_v,
            unit
        )
    };

    let header = row![
        text(title).size(13).color(TEXT_PRIMARY),
        Space::with_width(Length::Fill),
        text(stats_text).size(12).color(TEXT_SECONDARY),
    ]
    .align_y(iced::Alignment::Center);

    let plot: Element<'a, Message> = if clean.is_empty() {
        container(
            text(lang.tr(
                "No time-series samples yet (10s interval).",
                "暂无趋势采样数据（每 10 秒记录一次）。",
            ))
            .size(12)
            .color(TEXT_MUTED),
        )
        .width(Length::Fill)
        .height(Length::Fixed(104.0))
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .style(chart_plot_style)
        .into()
    } else {
        let gap = if clean.len() <= 60 { 3.0 } else { 1.0 };
        let mut bars = row![].spacing(gap).height(Length::Fill).width(Length::Fill);
        for v in clean {
            let bar_col: Element<'a, Message> = if max_v <= 0.0 || v <= 0.0 {
                column![
                    Space::with_height(Length::Fill),
                    container(Space::with_height(2.0))
                        .width(Length::Fill)
                        .height(Length::Fixed(2.0))
                        .style(bar_fill_style(GRID_LINE)),
                ]
                .width(Length::FillPortion(1))
                .height(Length::Fill)
                .into()
            } else {
                let pct = ((v / max_v) * 1000.0).round() as u16;
                let bar_portion = pct.max(25).min(1000);
                let top_portion = 1000u16.saturating_sub(bar_portion);
                if top_portion == 0 {
                    column![container(Space::with_height(Length::Fill))
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .style(bar_fill_style(color)),]
                    .width(Length::FillPortion(1))
                    .height(Length::Fill)
                    .into()
                } else {
                    column![
                        Space::with_height(Length::FillPortion(top_portion)),
                        container(Space::with_height(Length::Fill))
                            .width(Length::Fill)
                            .height(Length::FillPortion(bar_portion))
                            .style(bar_fill_style(color)),
                    ]
                    .width(Length::FillPortion(1))
                    .height(Length::Fill)
                    .into()
                }
            };
            bars = bars.push(bar_col);
        }

        container(bars)
            .padding([8, 10])
            .width(Length::Fill)
            .height(Length::Fixed(104.0))
            .style(chart_plot_style)
            .into()
    };

    container(column![header, plot].spacing(8))
        .padding([12, 14])
        .width(Length::Fill)
        .style(card_style)
        .into()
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

    let content = column![
        trend_card(
            format!(
                "{} — {} {}",
                lang.tr("Hydrated Bytes / 10s Interval (KiB)", "10秒水化流量 (KiB)"),
                series.len(),
                lang.tr("samples", "个采样点")
            ),
            &hyd,
            ACCENT_BLUE,
            "KiB",
            lang,
        ),
        trend_card(
            lang.tr("Estimated Cache Footprint (MiB)", "估算缓存占用 (MiB)")
                .to_string(),
            &cache,
            ACCENT_GREEN,
            "MiB",
            lang,
        ),
        trend_card(
            lang.tr("Interval WAF", "区间写放大 WAF").to_string(),
            &waf,
            ACCENT_AMBER,
            "x",
            lang,
        ),
    ]
    .spacing(12);

    scrollable(content).height(Length::Fill).into()
}

/// Workaround for two `iced_tiny_skia` / `iced_graphics` 0.13 bugs on `text_input`:
/// 1. `iced_tiny_skia` ignores `Text::Paragraph.clip_bounds` (`clip_bounds: _, // TODO`),
///    so wrapping in `with_layer` forces a real `tiny_skia::Mask` clip.
/// 2. `iced_graphics::text::Text::visible_bounds()` intersects `clip_bounds` BEFORE
///    shifting `y` by `-height / 2.0` for `Vertical::Center` paragraphs, causing partial
///    damage tracking to only repaint the middle ~50% strip of a horizontally scrolled or
///    edited `text_input` and leaving frozen ghost strokes at the top/bottom edges.
///    Tracking a monotonic `revision` counter and emitting a full-bounds transparent
///    damage-sentinel quad whenever input events occur forces a clean full-box repaint.
struct ClipLayer<'a, Message> {
    content: Element<'a, Message>,
}

#[derive(Debug, Default)]
struct ClipLayerState {
    revision: u64,
}

fn clip_layer<'a, Message: 'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    Element::new(ClipLayer {
        content: content.into(),
    })
}

impl<'a, Message> iced::advanced::Widget<Message, Theme, Renderer> for ClipLayer<'a, Message> {
    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(
        &self,
        tree: &mut iced::advanced::widget::Tree,
        renderer: &Renderer,
        limits: &iced::advanced::layout::Limits,
    ) -> iced::advanced::layout::Node {
        self.content
            .as_widget()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn draw(
        &self,
        tree: &iced::advanced::widget::Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &iced::advanced::renderer::Style,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &Rectangle,
    ) {
        use iced::advanced::Renderer as _;
        if let Some(clipped) = layout.bounds().intersection(viewport) {
            let rev = tree.state.downcast_ref::<ClipLayerState>().revision;
            renderer.with_layer(clipped, |renderer| {
                if clipped.width.is_normal() && clipped.height.is_normal() {
                    renderer.fill_quad(
                        iced::advanced::renderer::Quad {
                            bounds: clipped,
                            ..Default::default()
                        },
                        Background::Color(Color::from_rgba(
                            ((rev % 255) as f32) / 255.0,
                            0.0,
                            0.0,
                            0.0,
                        )),
                    );
                }
                self.content.as_widget().draw(
                    &tree.children[0],
                    renderer,
                    theme,
                    style,
                    layout,
                    cursor,
                    &clipped,
                );
            });
        }
    }

    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<ClipLayerState>()
    }

    fn state(&self) -> iced::advanced::widget::tree::State {
        iced::advanced::widget::tree::State::new(ClipLayerState::default())
    }

    fn children(&self) -> Vec<iced::advanced::widget::Tree> {
        vec![iced::advanced::widget::Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut iced::advanced::widget::Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn operate(
        &self,
        tree: &mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn iced::advanced::widget::Operation,
    ) {
        self.content
            .as_widget()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn on_event(
        &mut self,
        tree: &mut iced::advanced::widget::Tree,
        event: iced::Event,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn iced::advanced::Clipboard,
        shell: &mut iced::advanced::Shell<'_, Message>,
        viewport: &Rectangle,
    ) -> iced::event::Status {
        let should_bump_pre = matches!(
            event,
            iced::Event::Keyboard(_)
                | iced::Event::Mouse(iced::mouse::Event::ButtonPressed(_))
        );
        let status = self.content.as_widget_mut().on_event(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        if should_bump_pre || status == iced::event::Status::Captured {
            let st = tree.state.downcast_mut::<ClipLayerState>();
            st.revision = st.revision.wrapping_add(1);
        }
        status
    }

    fn mouse_interaction(
        &self,
        tree: &iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        cursor: iced::mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> iced::mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut iced::advanced::widget::Tree,
        layout: iced::advanced::Layout<'_>,
        renderer: &Renderer,
        translation: iced::Vector,
    ) -> Option<iced::advanced::overlay::Element<'b, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            translation,
        )
    }
}

fn tag_list_editor<'a>(
    label: String,
    empty_hint: &'a str,
    input_placeholder: &'a str,
    csv_value: &str,
    draft: &'a str,
    lang: Lang,
    on_draft_change: fn(String) -> Message,
    on_add: Message,
    on_edit: fn(usize) -> Message,
    on_remove: fn(usize) -> Message,
) -> Element<'a, Message> {
    let items = parse_csv_tags(csv_value);
    let mut tray_col = column![].spacing(6);
    if items.is_empty() {
        tray_col = tray_col.push(text(empty_hint).size(11).color(TEXT_MUTED));
    } else {
        for packed_row in pack_tag_rows(&items, 72) {
            let mut r = row![].spacing(6).align_y(iced::Alignment::Center);
            for (idx, item) in packed_row {
                let chip = container(
                    row![
                        button(text(item).size(11).color(TEXT_PRIMARY))
                            .padding([1, 2])
                            .style(button::text)
                            .on_press(on_edit(idx)),
                        button(text("×").size(11).color(TEXT_MUTED))
                            .padding([1, 3])
                            .style(button::text)
                            .on_press(on_remove(idx)),
                    ]
                    .spacing(2)
                    .align_y(iced::Alignment::Center),
                )
                .padding([2, 7])
                .style(badge_style(
                    Color::from_rgb(0.95, 0.96, 0.98),
                    Color::from_rgb(0.80, 0.84, 0.90),
                ));
                r = r.push(chip);
            }
            tray_col = tray_col.push(r);
        }
    }

    let tray = container(tray_col)
        .padding([8, 10])
        .width(Length::Fill)
        .style(|_theme: &Theme| container::Style {
            background: Some(Background::Color(Color::from_rgb(0.98, 0.99, 1.0))),
            border: Border {
                color: Color::from_rgb(0.86, 0.89, 0.93),
                width: 1.0,
                radius: 6.0.into(),
            },
            ..Default::default()
        });

    let add_row = row![
        clip_layer(
            text_input(input_placeholder, draft)
                .on_input(on_draft_change)
                .on_submit(on_add.clone())
                .size(12)
                .padding(6),
        ),
        button(text(lang.tr("+ Add", "+ 添加")).size(12))
            .padding([5, 10])
            .style(button::secondary)
            .on_press(on_add),
    ]
    .spacing(6)
    .align_y(iced::Alignment::Center);

    column![
        row![
            text(label).size(12).color(TEXT_SECONDARY),
            Space::with_width(Length::Fill),
            text(lang.tr(
                "Click tag to edit · × to remove",
                "点击标签可修改 · 点 × 删除",
            ))
            .size(10)
            .color(TEXT_MUTED),
        ]
        .align_y(iced::Alignment::Center),
        tray,
        add_row,
    ]
    .spacing(5)
    .width(Length::Fill)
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
        clip_layer(
            text_input(placeholder, value)
                .on_input(on_change)
                .size(13)
                .padding(7),
        ),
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
            "[pin] = keep on SSD after first read (never evicted). Ideal for saves, configs, and shaders.",
            "[pin] 常驻 SSD（首次读取后永不驱逐，适合游戏存档、配置文件与着色器等小文件）"
        ))
        .size(11)
        .color(TEXT_MUTED),
        {
            let mut preset_row = row![
                text(lang.tr("Quick presets:", "快捷预设："))
                    .size(12)
                    .color(TEXT_SECONDARY),
            ]
            .spacing(8)
            .align_y(iced::Alignment::Center);
            for p in &cfg_ed.pin_presets {
                let lbl = format!("+ {}", p.display_label(lang));
                preset_row = preset_row.push(
                    button(text(lbl).size(11))
                        .style(button::secondary)
                        .padding([4, 10])
                        .on_press(Message::ApplyPinPreset(p.id.clone())),
                );
            }
            preset_row
        },
        row![
            field_row(
                lang.tr("[pin] extensions (comma-separated)", "[pin] 常驻扩展名（逗号分隔）"),
                ".ini, .cfg, .json, .sav",
                &rules_ed.pin_ext,
                Message::PinExtChanged,
            ),
            field_row(
                lang.tr("[pin] paths (prefix or glob *, **, ?)", "[pin] 常驻路径（前缀或 glob）"),
                "config/, saves/, shaders/",
                &rules_ed.pin_paths,
                Message::PinPathsChanged,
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

    let mut cfg_header = row![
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
        button(text(lang.tr("Edit Paths", "修改目录")).size(12))
            .style(button::secondary)
            .on_press(Message::OpenSetupFromDisconnected),
        button(text(lang.tr("Reload", "重新加载")).size(12))
            .style(button::secondary)
            .on_press(Message::ReloadConfigFromDisk),
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center);

    if s.can_restart {
        cfg_header = cfg_header
            .push(
                button(text(lang.tr("Save Only", "仅保存")).size(12))
                    .style(button::secondary)
                    .on_press(Message::SaveConfig),
            )
            .push(
                button(text(lang.tr("Save & Restart", "保存并重启")).size(12))
                    .style(button::primary)
                    .on_press(Message::SaveAndRestartConfig),
            );
    } else {
        cfg_header = cfg_header.push(
            button(text(lang.tr("Save Config", "保存配置")).size(12))
                .style(button::primary)
                .on_press(Message::SaveConfig),
        );
    }

    let active_prof = cfg_ed.profile.trim().to_ascii_lowercase();
    let mut profile_row = row![
        text(lang.tr("Protection Mode:", "护盘模式："))
            .size(12)
            .color(TEXT_SECONDARY),
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center);
    for p in &cfg_ed.profiles {
        let is_active = active_prof == p.id.to_ascii_lowercase();
        let b = button(text(p.display_label(lang)).size(12)).padding([6, 12]);
        let btn = if is_active {
            b.style(button::primary)
                .on_press(Message::CfgProfileSelected(p.id.clone()))
        } else {
            b.style(button::secondary)
                .on_press(Message::CfgProfileSelected(p.id.clone()))
        };
        profile_row = profile_row.push(btn);
    }
    let profile_desc = if let Some(p) = find_profile(&cfg_ed.profiles, &active_prof) {
        match lang {
            Lang::En => format!(
                "{}: {} GB/day TBW budget · {}s base residency",
                p.display_label(lang),
                p.daily_budget_gb,
                p.min_residency_secs
            ),
            Lang::Zh => format!(
                "{}：每日 {} GB TBW 预算 · {} 秒基准驻留",
                p.display_label(lang),
                p.daily_budget_gb,
                p.min_residency_secs
            ),
        }
    } else {
        lang.tr(
            "Custom values active (customize presets via [[profiles]] in config.toml)",
            "当前为自定义参数（可在 config.toml 中通过 [[profiles]] 配置快捷预设）",
        )
        .to_string()
    };

    // Phase 12C: Smart Auto-Switch segmented control + collapsed-by-default advanced drawer.
    let smart_btn = button(
        text(lang.tr(
            "Smart Auto-Switch (Recommended)",
            "智能热启与更新退冷（推荐）",
        ))
        .size(12),
    )
    .padding([5, 12])
    .style(if cfg_ed.smart_auto_hot {
        button::primary
    } else {
        button::secondary
    })
    .on_press(Message::CfgSmartAutoHotChanged(true));
    let classic_btn = button(
        text(lang.tr("Classic List Mode", "传统名单模式")).size(12),
    )
    .padding([5, 12])
    .style(if !cfg_ed.smart_auto_hot {
        button::primary
    } else {
        button::secondary
    })
    .on_press(Message::CfgSmartAutoHotChanged(false));
    let smart_row = row![
        text(lang.tr("Smart Auto-Switch:", "自动冷热识别："))
            .size(12)
            .color(TEXT_SECONDARY),
        smart_btn,
        classic_btn,
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center);
    let smart_desc = text(lang.tr(
        "Auto-hots apps on launch; safely retreats to Cold during heavy updates to protect SSD TBW, then returns Hot once settled.",
        "自动放行目录内程序热启；检测到大量更新写入时自动安全退冷防损耗，更新完毕后自动切回。",
    ))
    .size(11)
    .color(TEXT_MUTED);

    let auto_pt_count = s.auto_passthrough_dirs.len();
    let drawer_arrow = if cfg_ed.show_advanced_entry { "▲" } else { "▼" };
    let drawer_label = match lang {
        Lang::Zh => format!(
            "{} 手动补充与自动直通（已自动直通 {} 个目录）",
            drawer_arrow, auto_pt_count
        ),
        Lang::En => format!(
            "{} Manual Rules & Auto-Passthrough ({} auto-detected)",
            drawer_arrow, auto_pt_count
        ),
    };
    let drawer_toggle = button(text(drawer_label).size(12).color(TEXT_SECONDARY))
        .padding([5, 10])
        .style(button::secondary)
        .on_press(Message::ToggleAdvancedEntryDrawer);

    let mut advanced_drawer_col = column![drawer_toggle].spacing(8);
    if cfg_ed.show_advanced_entry {
        let mut pt_section = column![
            text(lang.tr(
                "Auto-passthrough write-only directories (click × to revoke and exclude):",
                "引擎已自动直通的纯写目录（点击 × 撤销并永久排除）：",
            ))
            .size(11)
            .color(TEXT_SECONDARY),
        ]
        .spacing(6);
        if s.auto_passthrough_dirs.is_empty() {
            pt_section = pt_section.push(
                text(lang.tr(
                    "None yet — automatically detected when pure writes reach 256 MB with 0 reads.",
                    "暂无自动直通目录（单目录纯写入满 256 MB 且无读取命中时自动识别）。",
                ))
                .size(11)
                .color(TEXT_MUTED),
            );
        } else {
            for chunk in s.auto_passthrough_dirs.chunks(4) {
                let mut chip_row = row![].spacing(6).align_y(iced::Alignment::Center);
                for dir in chunk {
                    let chip = container(
                        row![
                            text(dir.as_str()).size(11).color(ACCENT_BLUE),
                            button(text("×").size(11).color(TEXT_SECONDARY))
                                .padding([0, 4])
                                .style(button::text)
                                .on_press(Message::RemoveAutoPassthrough(dir.clone())),
                        ]
                        .spacing(4)
                        .align_y(iced::Alignment::Center),
                    )
                    .padding([3, 8])
                    .style(badge_style(Color::from_rgb(0.91, 0.95, 1.0), ACCENT_BLUE));
                    chip_row = chip_row.push(chip);
                }
                pt_section = pt_section.push(chip_row);
            }
        }
        let ignore_count = parse_csv_tags(&cfg_ed.ignore_exes).len();
        let pt_manual_count = parse_csv_tags(&cfg_ed.passthrough_dirs).len();
        advanced_drawer_col = advanced_drawer_col
            .push(pt_section)
            .push(tag_list_editor(
                match lang {
                    Lang::Zh => format!("手动补充忽略程序 (ignore_exes，共 {} 项)", ignore_count),
                    Lang::En => format!("Extra ignore_exes ({} patterns)", ignore_count),
                },
                lang.tr("No manual ignore patterns.", "暂无手动忽略程序规则。"),
                lang.tr(
                    "Add glob (e.g. *unins*.exe) and press Enter — commas supported",
                    "输入规则按回车添加（如 *unins*.exe，支持逗号批量添加）",
                ),
                &cfg_ed.ignore_exes,
                &cfg_ed.ignore_exes_draft,
                lang,
                Message::CfgIgnoreExesDraftChanged,
                Message::CfgIgnoreExesAdd,
                Message::CfgIgnoreExesEdit,
                Message::CfgIgnoreExesRemove,
            ))
            .push(tag_list_editor(
                match lang {
                    Lang::Zh => format!(
                        "手动补充冷盘直通目录 (passthrough_dirs，共 {} 项)",
                        pt_manual_count
                    ),
                    Lang::En => format!("Extra passthrough_dirs ({} patterns)", pt_manual_count),
                },
                lang.tr("No manual passthrough directories.", "暂无手动冷盘直通目录。"),
                lang.tr(
                    "Add dir glob (e.g. Logs, **/Game/Logs) and press Enter",
                    "输入目录规则按回车添加（如 Logs, **/Game/Logs，支持逗号批量添加）",
                ),
                &cfg_ed.passthrough_dirs,
                &cfg_ed.passthrough_dirs_draft,
                lang,
                Message::CfgPassthroughDirsDraftChanged,
                Message::CfgPassthroughDirsAdd,
                Message::CfgPassthroughDirsEdit,
                Message::CfgPassthroughDirsRemove,
            ));
    }

    let mut cfg_col = column![
        cfg_header,
        profile_row,
        text(profile_desc).size(11).color(TEXT_MUTED),
        row![
            field_row(
                lang.tr("Max Cache Quota (GB, 0=unlimited)", "SSD 缓存上限 (GB，0=不限)"),
                "50",
                &cfg_ed.max_cache_gb,
                Message::CfgMaxCacheGbChanged,
            ),
            field_row(
                lang.tr("Daily TBW Budget (GB, 0=unlimited)", "每日 TBW 预算 (GB，0=不限)"),
                "20",
                &cfg_ed.daily_budget_gb,
                Message::CfgTbwBudgetGbChanged,
            ),
        ]
        .spacing(12),
        smart_row,
        smart_desc,
        advanced_drawer_col,
        text(lang.tr(
            "Watermarks (70/85/95%), SSD free-space guard (<10 GB emergency reclaim), churn damping, and scan cadence are managed automatically (advanced overrides remain supported in config.toml).",
            "水位滞回 (70/85/95%)、SSD 物理剩余空间红线 (<10 GB 紧急回收)、回流防抖驻留及扫描周期均由引擎自动管理（高级参数仍可在 config.toml 中覆写）。"
        ))
        .size(11)
        .color(TEXT_MUTED),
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
    debug_enabled: bool,
    lang: Lang,
) -> Element<'a, Message> {
    let dbg_btn = button(
        text(if debug_enabled {
            lang.tr("Debug Log: ON", "调试日志：开")
        } else {
            lang.tr("Debug Log: OFF", "调试日志：关")
        })
        .size(12),
    )
    .style(if debug_enabled {
        button::primary
    } else {
        button::secondary
    })
    .on_press(Message::ToggleRuntimeDebugLog);

    let controls = row![
        text(lang.tr("Level:", "级别:")).size(13).color(TEXT_SECONDARY),
        lvl_btn("ERROR", level),
        lvl_btn("WARN", level),
        lvl_btn("INFO", level),
        lvl_btn("DEBUG", level),
        clip_layer(
            text_input(lang.tr("Search logs...", "搜索日志..."), query)
                .on_input(Message::LogSearchChanged)
                .size(13)
                .padding(6)
                .width(Length::Fixed(190.0)),
        ),
        Space::with_width(Length::Fill),
        dbg_btn,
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

fn rounded_rect_sdf(px: f32, py: f32, cx: f32, cy: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hw - r);
    let qy = (py - cy).abs() - (hh - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t.clamp(0.0, 1.0)
}

/// Generate a crisp 64x64 anti-aliased RGBA TideCache window/taskbar icon (matching tray badge).
fn create_window_icon() -> Option<iced::window::Icon> {
    const SIZE: u32 = 64;
    const SS: u32 = 2;
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    let inv_ss = 1.0 / (SS as f32);
    let inv_samples = 1.0 / ((SS * SS) as f32);

    for y in 0..SIZE {
        for x in 0..SIZE {
            let mut ar = 0.0f32;
            let mut ag = 0.0f32;
            let mut ab = 0.0f32;
            let mut aa = 0.0f32;

            for sy in 0..SS {
                for sx in 0..SS {
                    let fx = x as f32 + (sx as f32 + 0.5) * inv_ss;
                    let fy = y as f32 + (sy as f32 + 0.5) * inv_ss;

                    let badge_d = rounded_rect_sdf(fx, fy, 32.0, 32.0, 28.0, 28.0, 13.5);
                    if badge_d <= 0.0 {
                        let t = ((fy - 4.0) / 56.0).clamp(0.0, 1.0);
                        let mut pr = lerp_f32(37.0, 20.0, t);
                        let mut pg = lerp_f32(52.0, 29.0, t);
                        let mut pb = lerp_f32(71.0, 41.0, t);

                        if badge_d > -2.0 && fy < 32.0 {
                            pr = lerp_f32(pr, 255.0, 0.14);
                            pg = lerp_f32(pg, 255.0, 0.14);
                            pb = lerp_f32(pb, 255.0, 0.14);
                        }

                        // Top tier bar (SSD hot cache — #60A5FA)
                        if rounded_rect_sdf(fx, fy, 32.0, 24.5, 15.5, 4.6, 4.5) <= 0.0 {
                            pr = 96.0;
                            pg = 165.0;
                            pb = 250.0;
                        }
                        // Bottom tier bar (HDD cold store — #E2E8F0)
                        if rounded_rect_sdf(fx, fy, 32.0, 39.5, 15.5, 4.6, 4.5) <= 0.0 {
                            pr = 226.0;
                            pg = 232.0;
                            pb = 240.0;
                        }

                        ar += pr;
                        ag += pg;
                        ab += pb;
                        aa += 1.0;
                    }
                }
            }

            let fa = (aa * inv_samples).clamp(0.0, 1.0);
            if aa > 0.0001 {
                rgba.push((ar / aa).clamp(0.0, 255.0) as u8);
                rgba.push((ag / aa).clamp(0.0, 255.0) as u8);
                rgba.push((ab / aa).clamp(0.0, 255.0) as u8);
                rgba.push((fa * 255.0).round() as u8);
            } else {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
            }
        }
    }

    iced::window::icon::from_rgba(rgba, SIZE, SIZE).ok()
}

struct BrandMark;

impl canvas::Program<Message> for BrandMark {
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
        let w = bounds.width;
        let h = bounds.height;
        let badge = CanvasPath::rounded_rectangle(Point::ORIGIN, Size::new(w, h), 10.0.into());
        frame.fill(&badge, Color::from_rgb(0.114, 0.165, 0.227)); // #1D2A3A

        let bar_w = w * 0.54;
        let bar_h = h * 0.16;
        let x = (w - bar_w) / 2.0;
        let top_bar =
            CanvasPath::rounded_rectangle(Point::new(x, h * 0.29), Size::new(bar_w, bar_h), 3.0.into());
        frame.fill(&top_bar, Color::from_rgb(0.376, 0.647, 0.980)); // #60A5FA

        let bot_bar =
            CanvasPath::rounded_rectangle(Point::new(x, h * 0.55), Size::new(bar_w, bar_h), 3.0.into());
        frame.fill(&bot_bar, Color::from_rgb(0.886, 0.910, 0.941)); // #E2E8F0

        vec![frame.into_geometry()]
    }
}

fn setup_input_style(_theme: &Theme, status: text_input::Status) -> text_input::Style {
    let border_color = match status {
        text_input::Status::Focused => ACCENT_BLUE,
        text_input::Status::Hovered => Color::from_rgb(0.65, 0.72, 0.80),
        _ => BORDER_CARD,
    };
    text_input::Style {
        background: Background::Color(Color::from_rgb(0.984, 0.988, 0.996)),
        border: Border {
            color: border_color,
            width: 1.0,
            radius: 6.0.into(),
        },
        icon: TEXT_MUTED,
        placeholder: TEXT_MUTED,
        value: TEXT_PRIMARY,
        selection: Color::from_rgba(0.098, 0.443, 0.761, 0.25),
    }
}

fn format_gb_hint(s: &str, lang: Lang) -> String {
    match s.trim().parse::<u64>() {
        Ok(0) => lang.tr("Unlimited", "不限制").to_string(),
        Ok(gb) => format!("{} GiB", gb),
        Err(_) => String::new(),
    }
}

fn view_setup<'a>(
    cfg_ed: &'a ConfigEditor,
    config_path: &'a Path,
    toast: &'a Option<(String, bool)>,
    lang: Lang,
    live_restart: bool,
) -> Element<'a, Message> {
    let cs_trim = cfg_ed.cold_store.trim();
    let cs_ok = !cs_trim.is_empty() && Path::new(cs_trim).is_dir();
    let cs_badge = if cs_trim.is_empty() {
        container(text(lang.tr("Required", "必填")).size(11).color(ACCENT_AMBER))
            .padding([2, 8])
            .style(badge_style(Color::from_rgb(1.0, 0.96, 0.88), ACCENT_AMBER))
    } else if cs_ok {
        container(text(lang.tr("Found", "目录存在")).size(11).color(ACCENT_GREEN))
            .padding([2, 8])
            .style(badge_style(Color::from_rgb(0.90, 0.97, 0.93), ACCENT_GREEN))
    } else {
        container(text(lang.tr("Not found", "目录不存在")).size(11).color(ACCENT_RED))
            .padding([2, 8])
            .style(badge_style(Color::from_rgb(0.99, 0.91, 0.91), ACCENT_RED))
    };

    let brand_icon: Element<'a, Message> = canvas::Canvas::new(BrandMark)
        .width(Length::Fixed(36.0))
        .height(Length::Fixed(36.0))
        .into();

    let header = row![
        brand_icon,
        Space::with_width(10),
        column![
            text("TideCache").size(19).color(TEXT_PRIMARY),
            text(lang.tr(
                "SSD / HDD Tiering Cache · Initial Setup",
                "SSD / HDD 智能分层缓存 · 初始化配置"
            ))
            .size(12)
            .color(TEXT_SECONDARY),
        ]
        .spacing(1),
        Space::with_width(Length::Fill),
        button(text(lang.toggle_label()).size(11))
            .style(button::secondary)
            .padding([5, 10])
            .on_press(Message::ToggleLang),
    ]
    .align_y(iced::Alignment::Center);

    let cache_hint = format_gb_hint(&cfg_ed.max_cache_gb, lang);
    let tbw_hint = format_gb_hint(&cfg_ed.daily_budget_gb, lang);
    let active_prof = cfg_ed.profile.trim().to_ascii_lowercase();
    let mut setup_prof_row = row![
        text(lang.tr("Protection mode:", "护盘模式："))
            .size(12)
            .color(TEXT_SECONDARY),
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center);
    for p in &cfg_ed.profiles {
        let is_active = active_prof == p.id.to_ascii_lowercase();
        let b = button(text(p.display_label(lang)).size(12)).padding([5, 11]);
        let btn = if is_active {
            b.style(button::primary)
                .on_press(Message::CfgProfileSelected(p.id.clone()))
        } else {
            b.style(button::secondary)
                .on_press(Message::CfgProfileSelected(p.id.clone()))
        };
        setup_prof_row = setup_prof_row.push(btn);
    }

    let mut form = column![
        text(lang.tr(
            "Entry path (Fixed Junction exposed to apps/launchers, same HDD volume as cold_store)",
            "统一入口目录（固定 Junction，给游戏/启动器使用，建议与冷盘同盘符）"
        ))
        .size(13)
        .color(TEXT_PRIMARY),
        clip_layer(
            text_input(r"e.g. F:\Games", &cfg_ed.entry_path)
                .on_input(Message::CfgEntryPathChanged)
                .style(setup_input_style)
                .padding([9, 11])
                .size(13),
        ),
        Space::with_height(4),
        row![
            text(lang.tr("Cold store directory (HDD)", "冷盘源目录（HDD 完整数据）"))
                .size(13)
                .color(TEXT_PRIMARY),
            Space::with_width(8),
            cs_badge,
        ]
        .align_y(iced::Alignment::Center),
        clip_layer(
            text_input(r"e.g. D:\Data or F:\Games", &cfg_ed.cold_store)
                .on_input(Message::CfgColdStoreChanged)
                .style(setup_input_style)
                .padding([9, 11])
                .size(13),
        ),
        Space::with_height(4),
        text(lang.tr(
            "Sync root mount directory (SSD — created & registered automatically)",
            "缓存挂载目录（SSD — 启动时自动创建并注册 Sync Root）"
        ))
        .size(13)
        .color(TEXT_PRIMARY),
        clip_layer(
            text_input(r"e.g. E:\TideCacheRoot", &cfg_ed.sync_root)
                .on_input(Message::CfgSyncRootChanged)
                .style(setup_input_style)
                .padding([9, 11])
                .size(13),
        ),
        Space::with_height(4),
        setup_prof_row,
        row![
            column![
                row![
                    text(lang.tr("Max cache (GB)", "最大缓存上限 (GB)"))
                        .size(12)
                        .color(TEXT_SECONDARY),
                    Space::with_width(Length::Fill),
                    text(cache_hint).size(11).color(TEXT_MUTED),
                ],
                clip_layer(
                    text_input("50", &cfg_ed.max_cache_gb)
                        .on_input(Message::CfgMaxCacheGbChanged)
                        .style(setup_input_style)
                        .padding([8, 11])
                        .size(13),
                ),
            ]
            .spacing(4)
            .width(Length::Fill),
            column![
                row![
                    text(lang.tr("Daily TBW budget (GB)", "每日 TBW 预算 (GB)"))
                        .size(12)
                        .color(TEXT_SECONDARY),
                    Space::with_width(Length::Fill),
                    text(tbw_hint).size(11).color(TEXT_MUTED),
                ],
                clip_layer(
                    text_input("20", &cfg_ed.daily_budget_gb)
                        .on_input(Message::CfgTbwBudgetGbChanged)
                        .style(setup_input_style)
                        .padding([8, 11])
                        .size(13),
                ),
            ]
            .spacing(4)
            .width(Length::Fill),
        ]
        .spacing(14),
        Space::with_height(2),
        text(format!(
            "{}: {}",
            lang.tr("Config", "配置文件"),
            config_path.display()
        ))
        .size(11)
        .color(TEXT_MUTED),
    ]
    .spacing(7);

    if live_restart {
        form = form.push(
            text(lang.tr(
                "Changing sync root will restart the service and prompt to create/register it if needed. Existing data is preserved.",
                "修改挂载目录后将自动重启服务；若新目录尚未创建/注册，重启时会弹窗提示。原有目录数据会保留。",
            ))
            .size(11)
            .color(ACCENT_BLUE),
        );
    }

    if let Some(ref err) = cfg_ed.error {
        form = form.push(
            container(text(err).size(12).color(ACCENT_RED))
                .padding([6, 10])
                .width(Length::Fill)
                .style(badge_style(Color::from_rgb(0.99, 0.92, 0.92), ACCENT_RED)),
        );
    } else if let Some((ref msg, is_err)) = toast {
        let (fg, bg) = if *is_err {
            (ACCENT_RED, Color::from_rgb(0.99, 0.92, 0.92))
        } else {
            (ACCENT_GREEN, Color::from_rgb(0.90, 0.97, 0.93))
        };
        form = form.push(
            container(text(msg).size(12).color(fg))
                .padding([6, 10])
                .width(Length::Fill)
                .style(badge_style(bg, fg)),
        );
    }

    let primary_label = if live_restart {
        lang.tr("Save & Restart", "保存并重启")
    } else {
        lang.tr("Save & Start", "保存并启动")
    };
    let actions = row![
        button(text(primary_label).size(13))
            .style(button::primary)
            .padding([9, 18])
            .on_press(Message::SetupSaveAndStart),
        button(text(lang.tr("Save Only", "仅保存配置")).size(13))
            .style(button::secondary)
            .padding([9, 14])
            .on_press(Message::SaveConfig),
        Space::with_width(Length::Fill),
        button(text(lang.tr("Cancel", "取消")).size(13))
            .style(button::secondary)
            .padding([9, 14])
            .on_press(Message::SetupCancel),
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center);

    let card = container(column![header, Space::with_height(10), form, Space::with_height(10), actions].spacing(6))
        .padding([20, 22])
        .width(Length::Fill)
        .style(card_style);

    container(card)
        .padding(16)
        .width(Length::Fill)
        .height(Length::Fill)
        .center_y(Length::Fill)
        .style(app_bg_style)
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
    let Some(_single_instance) = win32::acquire_single_instance() else {
        return Ok(());
    };
    let (setup_mode, _) = parse_setup_args();
    let (win_size, resizable) = if setup_mode {
        (Size::new(560.0, 505.0), false)
    } else {
        (Size::new(1060.0, 680.0), true)
    };
    iced::application(TideUi::title, TideUi::update, TideUi::view)
        .subscription(TideUi::subscription)
        .theme(TideUi::theme)
        .default_font(iced::Font::with_name("Microsoft YaHei UI"))
        .window(iced::window::Settings {
            size: win_size,
            resizable,
            position: iced::window::Position::Centered,
            icon: create_window_icon(),
            ..Default::default()
        })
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
    fn validates_pin_rules_cleanly() {
        let ed = RulesEditor {
            pin_ext: ".INI, .cfg, .sav".into(),
            pin_paths: "saves/, games/meta/*.ini".into(),
            ..Default::default()
        };
        let vr = validate_rules_editor(&ed, Lang::En).unwrap();
        assert_eq!(vr.pin_ext, vec![".ini", ".cfg", ".sav"]);
        assert_eq!(vr.pin_paths, vec!["saves", "games/meta/*.ini"]);
    }

    #[test]
    fn profile_and_gb_conversion() {
        assert_eq!(mb_to_gb_string(0), "0");
        assert_eq!(mb_to_gb_string(51200), "50");
        assert_eq!(mb_to_gb_string(20480), "20");
        assert_eq!(profile_defaults("performance"), (50, 60));
        assert_eq!(profile_defaults("balanced"), (20, 120));
        assert_eq!(profile_defaults("eco"), (10, 240));
    }

    #[test]
    fn validates_path_globs() {
        assert!(parse_and_validate_paths("[pin] paths", r"games\meta\*", Lang::En).is_ok());
        assert!(parse_and_validate_paths("[pin] paths", "games/../secret/*", Lang::En).is_err());
        assert!(parse_and_validate_paths("[pin] paths", "games/a;games/b", Lang::En).is_err());
    }

    #[test]
    fn validates_setup_paths_constraints() {
        let mut ed = ConfigEditor::default();
        assert!(validate_setup_paths(&ed, Lang::Zh).is_err());

        ed.cold_store = r"Z:\__nonexistent_tidecache_test_dir__".into();
        ed.sync_root = r"E:\TideCacheRoot".into();
        assert!(validate_setup_paths(&ed, Lang::Zh).unwrap_err().contains("不存在"));

        let existing = std::env::temp_dir().display().to_string();
        ed.cold_store = existing.clone();
        ed.sync_root = format!("{}\\", existing.trim_end_matches(['\\', '/']));
        assert!(validate_setup_paths(&ed, Lang::Zh).unwrap_err().contains("不能相同"));

        ed.sync_root = r"E:\__tidecache_distinct_sync_root__".into();
        assert!(validate_setup_paths(&ed, Lang::Zh).is_ok());
    }

    #[test]
    fn save_config_preserves_advanced_and_rejects_bad_input() {
        let tmp = std::env::temp_dir().join(format!(
            "tidecache_ui_cfg_test_{}.toml",
            std::process::id()
        ));
        let initial = r#"
[mount]
cold_store = "F:\\Games"
sync_root = "E:\\TideCacheRoot"
workers = 6

[cache]
max_cache_mb = 51200
high_watermark = 90
never_cache_idle_secs = 30
"#;
        std::fs::write(&tmp, initial).unwrap();

        // Bad GB inputs must fail without touching the file on disk
        let bad = ConfigEditor {
            cold_store: r"F:\Games".into(),
            sync_root: r"E:\TideCacheRoot".into(),
            profile: "balanced".into(),
            max_cache_gb: "-5".into(),
            daily_budget_gb: "20".into(),
            ..Default::default()
        };
        assert!(save_config_toml(&tmp, &bad).is_err());
        let bad2 = ConfigEditor {
            max_cache_gb: "999999".into(),
            ..bad.clone()
        };
        assert!(save_config_toml(&tmp, &bad2).is_err());

        // Valid save updates core fields, strips legacy never_cache_idle_secs,
        // and preserves manually configured advanced overrides (workers=6, high_watermark=90).
        let good = ConfigEditor {
            cold_store: r"F:\Games".into(),
            sync_root: r"E:\TideCacheRoot".into(),
            profile: "eco".into(),
            max_cache_gb: "80".into(),
            daily_budget_gb: "10".into(),
            ..Default::default()
        };
        save_config_toml(&tmp, &good).unwrap();
        let saved: toml::Value = std::fs::read_to_string(&tmp).unwrap().parse().unwrap();
        assert_eq!(saved["profile"].as_str(), Some("eco"));
        assert_eq!(saved["mount"]["workers"].as_integer(), Some(6));
        assert_eq!(saved["cache"]["high_watermark"].as_integer(), Some(90));
        assert_eq!(saved["cache"]["max_cache_mb"].as_integer(), Some(80 * 1024));
        assert_eq!(saved["cache"]["min_residency_secs"].as_integer(), Some(240));
        assert!(saved["cache"].get("never_cache_idle_secs").is_none());
        assert_eq!(saved["tbw"]["daily_budget_mb"].as_integer(), Some(10 * 1024));

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn save_config_materializes_builtin_presets_and_rules_file() {
        let tmp = std::env::temp_dir().join(format!(
            "tidecache_ui_materialize_test_{}.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp);

        let ed = ConfigEditor {
            cold_store: r"F:\Games".into(),
            sync_root: r"E:\TideCacheRoot".into(),
            profile: "balanced".into(),
            max_cache_gb: "50".into(),
            daily_budget_gb: "20".into(),
            ..Default::default()
        };
        save_config_toml(&tmp, &ed).unwrap();

        let saved: toml::Value = std::fs::read_to_string(&tmp).unwrap().parse().unwrap();
        let profs = saved["profiles"].as_array().unwrap();
        assert_eq!(profs.len(), 3);
        assert_eq!(profs[0]["id"].as_str(), Some("performance"));
        assert_eq!(profs[1]["id"].as_str(), Some("balanced"));
        assert_eq!(profs[2]["id"].as_str(), Some("eco"));

        let pins = saved["pin_presets"].as_array().unwrap();
        assert_eq!(pins.len(), 2);
        assert_eq!(pins[0]["id"].as_str(), Some("saves"));
        assert_eq!(pins[1]["id"].as_str(), Some("shaders"));

        let rf = saved["mount"]["rules_file"].as_str().unwrap_or("");
        assert!(!rf.is_empty(), "mount.rules_file should be auto-populated");

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn save_config_preserves_custom_presets_and_rules_file() {
        let tmp = std::env::temp_dir().join(format!(
            "tidecache_ui_custom_presets_test_{}.toml",
            std::process::id()
        ));
        let initial = r#"
profile = "ultra_eco"

[mount]
cold_store = "F:\\Games"
sync_root = "E:\\TideCacheRoot"
rules_file = "D:\\Custom\\my_rules.toml"

[[profiles]]
id = "ultra_eco"
label = "超级无敌保守"
label_en = "Ultra Eco"
daily_budget_mb = 4096
min_residency_secs = 600

[[pin_presets]]
id = "images"
label = "图片相关"
label_en = "Images"
extensions = [".png", ".jpg"]
paths = ["images/"]
"#;
        std::fs::write(&tmp, initial).unwrap();

        let ed = ConfigEditor {
            cold_store: r"F:\Games".into(),
            sync_root: r"E:\TideCacheRoot".into(),
            profile: "ultra_eco".into(),
            max_cache_gb: "50".into(),
            daily_budget_gb: "4".into(),
            ..Default::default()
        };
        save_config_toml(&tmp, &ed).unwrap();

        let saved: toml::Value = std::fs::read_to_string(&tmp).unwrap().parse().unwrap();
        assert_eq!(
            saved["mount"]["rules_file"].as_str(),
            Some(r"D:\Custom\my_rules.toml")
        );
        let profs = saved["profiles"].as_array().unwrap();
        assert_eq!(profs.len(), 1);
        assert_eq!(profs[0]["id"].as_str(), Some("ultra_eco"));
        let pins = saved["pin_presets"].as_array().unwrap();
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0]["id"].as_str(), Some("images"));

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn ensure_rules_file_in_config_sets_mount_rules_file() {
        let tmp = std::env::temp_dir().join(format!(
            "tidecache_ui_ensure_rf_test_{}.toml",
            std::process::id()
        ));
        std::fs::write(&tmp, "profile = \"eco\"\n").unwrap();

        let rules_path = Path::new(r"C:\Users\Test\AppData\Roaming\TideCache\rules.toml");
        ensure_rules_file_in_config(&tmp, rules_path).unwrap();

        let saved: toml::Value = std::fs::read_to_string(&tmp).unwrap().parse().unwrap();
        assert_eq!(saved["profile"].as_str(), Some("eco"));
        assert_eq!(
            saved["mount"]["rules_file"].as_str(),
            Some(r"C:\Users\Test\AppData\Roaming\TideCache\rules.toml")
        );

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn diag_bundle_path_uses_timestamp_and_avoids_overwrite() {
        let ts = win32::local_timestamp_compact();
        assert_eq!(ts.len(), 15, "expected YYYYMMDD_HHMMSS, got {}", ts);
        assert_eq!(ts.as_bytes()[8], b'_');

        let tmp_dir = std::env::temp_dir().join(format!(
            "tidecache_ui_diag_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let p1 = resolve_unique_diag_bundle_path(&tmp_dir, "20261224_233500");
        assert_eq!(p1.file_name().unwrap(), "diag-bundle-20261224_233500.json");
        std::fs::write(&p1, b"{}").unwrap();

        let p2 = resolve_unique_diag_bundle_path(&tmp_dir, "20261224_233500");
        assert_eq!(p2.file_name().unwrap(), "diag-bundle-20261224_233500-2.json");
        std::fs::write(&p2, b"{}").unwrap();

        let p3 = resolve_unique_diag_bundle_path(&tmp_dir, "20261224_233500");
        assert_eq!(p3.file_name().unwrap(), "diag-bundle-20261224_233500-3.json");

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn fmt_baseline_age_distinguishes_unscanned_and_aged() {
        assert_eq!(fmt_baseline_age(0, Lang::Zh), "待首次扫描校准");
        assert_eq!(fmt_baseline_age(0, Lang::En), "Awaiting first scan");

        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        assert_eq!(fmt_baseline_age(now_ms.saturating_sub(15_000), Lang::Zh), "刚刚校准");
        assert!(fmt_baseline_age(now_ms.saturating_sub(180_000), Lang::Zh).contains("分钟前"));
        assert!(fmt_baseline_age(now_ms.saturating_sub(7_200_000), Lang::En).contains("2h ago"));
    }

    #[test]
    fn validates_three_paths_overlap_and_drive_root() {
        let mut ed = ConfigEditor {
            entry_path: r"F:\".into(),
            cold_store: r"F:\Cold".into(),
            sync_root: r"E:\Sync".into(),
            ..Default::default()
        };
        assert!(validate_three_paths(&ed, Lang::Zh).is_err());

        ed.entry_path = r"F:\Games".into();
        ed.cold_store = r"F:\Games\Cold".into();
        assert!(validate_three_paths(&ed, Lang::Zh).is_err());

        ed.cold_store = r"F:\Games_Cold".into();
        assert!(validate_three_paths(&ed, Lang::Zh).is_ok());
    }

    #[test]
    fn phase12_config_editor_smart_auto_hot_and_snapshot_roundtrip() {
        let tmp = std::env::temp_dir().join(format!(
            "tidecache_ui_phase12_test_{}.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp);

        // Default editor has smart_auto_hot = true, collapsed drawer, and slimmed ignore_exes.
        let mut ed = load_config_into_editor(&tmp, None);
        assert!(ed.smart_auto_hot);
        assert!(!ed.show_advanced_entry);
        assert!(ed.ignore_exes.contains("*unins*.exe"));
        assert!(!ed.ignore_exes.contains("*updater*.exe"));

        // Save smart_auto_hot = false and reload.
        ed.entry_path = r"F:\Games".into();
        ed.cold_store = r"F:\Games_Cold".into();
        ed.sync_root = r"E:\TideCacheRoot\Games".into();
        ed.smart_auto_hot = false;
        save_config_toml(&tmp, &ed).unwrap();

        let reloaded = load_config_into_editor(&tmp, None);
        assert!(!reloaded.smart_auto_hot);
        let _ = std::fs::remove_file(&tmp);

        // StatusSnapshot deserializes Phase 12C fields cleanly.
        let snap: StatusSnapshot = serde_json::from_str(
            r#"{
                "smart_auto_hot": true,
                "update_retreat_state": "cold_updating",
                "auto_passthrough_dirs": ["Logs\\Patch", "Replays"]
            }"#,
        )
        .unwrap();
        assert!(snap.smart_auto_hot);
        assert_eq!(snap.update_retreat_state, "cold_updating");
        assert_eq!(snap.auto_passthrough_dirs, vec!["Logs\\Patch", "Replays"]);
    }

    #[test]
    fn ui_source_avoids_glyphs_missing_from_microsoft_yahei_ui() {
        // Microsoft YaHei UI (msyh.ttc) lacks these Unicode geometric/dingbat glyphs,
        // causing iced/cosmic-text to render tofu boxes (□) on Windows.
        const FORBIDDEN_MISSING_GLYPHS: &[char] = &[
            '\u{25B8}', // ▸
            '\u{25BE}', // ▾
            '\u{25B6}', // ▶
            '\u{25C0}', // ◀
            '\u{25BA}', // ►
            '\u{2713}', // ✓
            '\u{2714}', // ✔
            '\u{2715}', // ✕
            '\u{2716}', // ✖
        ];
        // Scan only non-test code (everything before `#[cfg(test)]`).
        let src = include_str!("main.rs");
        let prod_src = src.split("#[cfg(test)]").next().unwrap_or(src);
        for &ch in FORBIDDEN_MISSING_GLYPHS {
            assert!(
                !prod_src.contains(ch),
                "ui/src/main.rs contains glyph U+{:04X} ({}) which is missing in Microsoft YaHei UI",
                ch as u32,
                ch
            );
        }
    }

    #[test]
    fn tag_list_helpers_parse_append_dedup_remove_and_wrap() {
        let initial = "*update*.exe, *卸载*.exe";
        // Supports both ASCII and Chinese commas, trims, and deduplicates case-insensitively.
        let added = append_csv_tags(initial, " *UPDATE*.exe，TenioDL.exe, , tcls_core.exe ");
        assert_eq!(
            parse_csv_tags(&added),
            vec!["*update*.exe", "*卸载*.exe", "TenioDL.exe", "tcls_core.exe"]
        );

        let (after_rm, removed) = remove_csv_tag(&added, 2);
        assert_eq!(removed.as_deref(), Some("TenioDL.exe"));
        assert_eq!(
            parse_csv_tags(&after_rm),
            vec!["*update*.exe", "*卸载*.exe", "tcls_core.exe"]
        );

        // Packing wraps cleanly when items exceed max_row_units.
        let items: Vec<String> = vec![
            "*update*.exe".into(),
            "*patch*.exe".into(),
            "ExceptionReport.exe".into(),
            "**/Game/Saved/Logs/CrashReport".into(),
        ];
        let rows = pack_tag_rows(&items, 42);
        assert!(rows.len() >= 2, "expected multiple rows, got {:?}", rows);
        let flat: Vec<usize> = rows.iter().flatten().map(|(i, _)| *i).collect();
        assert_eq!(flat, vec![0, 1, 2, 3]);

        // Flushing drafts commits uncommitted text before saving.
        let mut ed = ConfigEditor {
            ignore_exes: "*unins*.exe".into(),
            ignore_exes_draft: "TenioDL.exe".into(),
            passthrough_dirs: "Logs".into(),
            passthrough_dirs_draft: "Replays，Cache".into(),
            ..Default::default()
        };
        ed.flush_tag_drafts();
        assert!(ed.ignore_exes_draft.is_empty());
        assert!(ed.passthrough_dirs_draft.is_empty());
        assert_eq!(parse_csv_tags(&ed.ignore_exes), vec!["*unins*.exe", "TenioDL.exe"]);
        assert_eq!(
            parse_csv_tags(&ed.passthrough_dirs),
            vec!["Logs", "Replays", "Cache"]
        );
    }
}
