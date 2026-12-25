use anyhow::{bail, Context, Result};
use std::cell::RefCell;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::{
    FSCTL_GET_REPARSE_POINT, FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL,
    FSCTL_SET_REPARSE_POINT, READ_USN_JOURNAL_DATA_V0, USN_JOURNAL_DATA_V0,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW, SetEvent,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetWindowThreadProcessId, MsgWaitForMultipleObjects, PeekMessageW,
    TranslateMessage, EVENT_OBJECT_CREATE, MSG, OBJID_WINDOW, PM_REMOVE, QS_ALLINPUT,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
};

use crate::config::EntrySection;
use crate::fetch_engine::FetchEngine;
use crate::metrics::{ReconcileSummary, RuntimeMetrics};
use crate::reconcile::reconcile_cold_to_sync_cancellable;
use crate::sync_root::to_wide_path;
use crate::writeback::{DirtyTracker, WritebackFlushHandle};

const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const GENERIC_WRITE_ACCESS: u32 = 0x4000_0000;
const MAX_REPARSE_BUF: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum EntryMode {
    Cold = 0,
    Hot = 1,
}

impl EntryMode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Hot,
            _ => Self::Cold,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cold" | "hdd" => Some(Self::Cold),
            "hot" | "ssd" => Some(Self::Hot),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cold => "cold",
            Self::Hot => "hot",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntrySwitchOutcome {
    Switched { mode: EntryMode, changed: bool },
    DirtyBlocked { dirty_pending: usize },
}

/// Normalize a Windows path for case-insensitive comparison:
/// strips `\\?\` / `\??\` prefixes, converts `/` to `\`, trims trailing `\`, lowercases.
pub fn normalize_win_path(p: &Path) -> String {
    let raw = p.to_string_lossy();
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", rest)
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else if let Some(rest) = raw.strip_prefix(r"\??\") {
        rest.to_string()
    } else {
        raw.into_owned()
    };
    let replaced = stripped.replace('/', "\\");
    let trimmed = replaced.trim_end_matches('\\');
    trimmed.to_ascii_lowercase()
}

/// Clean absolute path without `\\?\` / `\??\` prefix for NTFS Junction PrintName/SubstituteName.
fn clean_abs_path(p: &Path) -> Result<String> {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()?.join(p)
    };
    let raw = abs.to_string_lossy();
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", rest)
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else if let Some(rest) = raw.strip_prefix(r"\??\") {
        rest.to_string()
    } else {
        raw.into_owned()
    };
    let replaced = stripped.replace('/', "\\");
    // Keep drive root trailing backslash (e.g. `F:\`), strip trailing backslash otherwise.
    if replaced.len() == 3 && replaced.ends_with(":\\") {
        Ok(replaced)
    } else {
        Ok(replaced.trim_end_matches('\\').to_string())
    }
}

/// Returns `true` if `child` is strictly inside `parent` (or equal to `parent`) on Windows.
pub fn is_path_inside(child: &Path, parent: &Path) -> bool {
    let c = normalize_win_path(child);
    let p = normalize_win_path(parent);
    if p.is_empty() || c.is_empty() {
        return false;
    }
    if c == p {
        return true;
    }
    c.starts_with(&p) && c.as_bytes().get(p.len()) == Some(&b'\\')
}

/// Zero-dependency case-insensitive glob matcher supporting `*` and `?` wildcards.
/// Path separators `/` and `\` are treated equivalently.
pub fn glob_match_ci(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern
        .replace('/', "\\")
        .to_ascii_lowercase()
        .chars()
        .collect();
    let txt: Vec<char> = text
        .replace('/', "\\")
        .to_ascii_lowercase()
        .chars()
        .collect();

    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None::<usize>, 0usize);

    while ti < txt.len() {
        if pi < pat.len() && (pat[pi] == '?' || pat[pi] == txt[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

/// Returns `true` if `exe_path` matches any pattern in `ignore_exes`, testing both
/// its file basename (e.g. `updater.exe`) and its path relative to any matching root.
pub fn matches_ignore_exe(exe_path: &Path, roots: &[&Path], patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let basename = exe_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let norm_exe = normalize_win_path(exe_path);
    let rel_candidates: Vec<String> = roots
        .iter()
        .filter_map(|root| {
            let norm_root = normalize_win_path(root);
            if norm_exe.starts_with(&norm_root)
                && norm_exe.as_bytes().get(norm_root.len()) == Some(&b'\\')
            {
                Some(norm_exe[norm_root.len() + 1..].to_string())
            } else {
                None
            }
        })
        .collect();

    for raw_pat in patterns {
        let pat = raw_pat.trim();
        if pat.is_empty() {
            continue;
        }
        if !basename.is_empty() && glob_match_ci(pat, basename) {
            return true;
        }
        for rel in &rel_candidates {
            if glob_match_ci(pat, rel) {
                return true;
            }
        }
    }
    false
}

/// Check if `path` exists as an NTFS reparse point (junction/symlink).
pub fn is_reparse_point(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    fs::symlink_metadata(path)
        .map(|m| (m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0)
        .unwrap_or(false)
}

/// Read the target path of an NTFS Directory Junction (`IO_REPARSE_TAG_MOUNT_POINT`).
/// Returns `Ok(None)` if `path` does not exist or is not a mount-point junction.
pub fn get_junction_target(junction_path: &Path) -> Result<Option<PathBuf>> {
    if !is_reparse_point(junction_path) {
        return Ok(None);
    }
    let wide = to_wide_path(junction_path);
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
        .with_context(|| format!("CreateFileW failed for junction {}", junction_path.display()))?
    };

    let mut buf = vec![0u8; MAX_REPARSE_BUF];
    let mut bytes_ret = 0u32;
    let res = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_GET_REPARSE_POINT,
            None,
            0,
            Some(buf.as_mut_ptr() as *mut _),
            buf.len() as u32,
            Some(&mut bytes_ret),
            None,
        )
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    res.with_context(|| {
        format!(
            "FSCTL_GET_REPARSE_POINT failed on {}",
            junction_path.display()
        )
    })?;

    if (bytes_ret as usize) < 16 {
        return Ok(None);
    }
    let tag = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if tag != IO_REPARSE_TAG_MOUNT_POINT {
        return Ok(None);
    }
    let sub_offset = u16::from_le_bytes([buf[8], buf[9]]) as usize;
    let sub_len = u16::from_le_bytes([buf[10], buf[11]]) as usize;
    let path_buf_start = 16usize + sub_offset;
    let path_buf_end = path_buf_start + sub_len;
    if path_buf_end > bytes_ret as usize || sub_len % 2 != 0 {
        return Ok(None);
    }
    let u16s: Vec<u16> = buf[path_buf_start..path_buf_end]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let s = String::from_utf16_lossy(&u16s);
    let clean = s.strip_prefix(r"\??\").unwrap_or(&s);
    Ok(Some(PathBuf::from(clean)))
}

/// Atomically create or in-place flip an NTFS Directory Junction (`IO_REPARSE_TAG_MOUNT_POINT`)
/// via `FSCTL_SET_REPARSE_POINT`.
///
/// Safety guard: if `junction_path` already exists as a non-reparse directory containing files,
/// returns an error instead of overwriting user data.
pub fn set_junction_target(junction_path: &Path, target: &Path) -> Result<()> {
    let target_clean = clean_abs_path(target)?;
    let sub_name = format!(r"\??\{}", target_clean);
    let print_name = target_clean;

    // Ensure directory exists (or verify existing directory is safe to turn into a junction).
    match fs::symlink_metadata(junction_path) {
        Ok(meta) => {
            if !is_reparse_point(junction_path) {
                if !meta.is_dir() {
                    bail!(
                        "entry_path {} exists and is a regular file (refusing to overwrite)",
                        junction_path.display()
                    );
                }
                let has_entries = fs::read_dir(junction_path)
                    .map(|mut rd| rd.next().is_some())
                    .unwrap_or(true);
                if has_entries {
                    bail!(
                        "entry_path {} is a non-empty regular directory; move its contents to cold_store first",
                        junction_path.display()
                    );
                }
            }
        }
        Err(_) => {
            if let Some(parent) = junction_path.parent() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create parent directory {}", parent.display())
                })?;
            }
            fs::create_dir(junction_path).with_context(|| {
                format!(
                    "failed to create junction directory {}",
                    junction_path.display()
                )
            })?;
        }
    }

    let sub_u16: Vec<u16> = sub_name.encode_utf16().collect();
    let print_u16: Vec<u16> = print_name.encode_utf16().collect();
    let sub_bytes = (sub_u16.len() * 2) as u16;
    let print_bytes = (print_u16.len() * 2) as u16;
    let print_offset = sub_bytes + 2; // after NUL terminator of SubstituteName
    let reparse_data_len = 8u16 + sub_bytes + 2 + print_bytes + 2;
    let total_len = 8usize + reparse_data_len as usize;

    let mut buf = Vec::with_capacity(total_len);
    buf.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    buf.extend_from_slice(&reparse_data_len.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    buf.extend_from_slice(&0u16.to_le_bytes()); // SubstituteNameOffset
    buf.extend_from_slice(&sub_bytes.to_le_bytes());
    buf.extend_from_slice(&print_offset.to_le_bytes());
    buf.extend_from_slice(&print_bytes.to_le_bytes());
    for w in &sub_u16 {
        buf.extend_from_slice(&w.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
    for w in &print_u16 {
        buf.extend_from_slice(&w.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());

    let wide = to_wide_path(junction_path);
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_WRITE_ACCESS,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
        .with_context(|| {
            format!(
                "CreateFileW failed for FSCTL_SET_REPARSE_POINT on {}",
                junction_path.display()
            )
        })?
    };

    let mut bytes_ret = 0u32;
    let res = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_SET_REPARSE_POINT,
            Some(buf.as_ptr() as *const _),
            buf.len() as u32,
            None,
            0,
            Some(&mut bytes_ret),
            None,
        )
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    res.with_context(|| {
        format!(
            "FSCTL_SET_REPARSE_POINT failed on {} -> {}",
            junction_path.display(),
            target.display()
        )
    })?;
    Ok(())
}

/// Ensure configured `passthrough_dirs` exist as NTFS Junctions inside `sync_root`
/// pointing directly to `cold_store\<rel>` (always 0 B SSD TBW even in Hot mode).
pub fn ensure_passthrough_junctions(
    cold_store: &Path,
    sync_root: &Path,
    passthrough_dirs: &[String],
) -> Result<usize> {
    let mut configured = 0usize;
    for raw in passthrough_dirs {
        let rel = raw.trim().replace('/', "\\");
        let rel = rel.trim_matches('\\');
        if rel.is_empty() || rel.contains("..") || Path::new(rel).is_absolute() {
            crate::tc_warn!("ENTRY", "skipping invalid passthrough_dirs entry: {:?}", raw);
            continue;
        }
        let cold_sub = cold_store.join(rel);
        let sync_sub = sync_root.join(rel);
        fs::create_dir_all(&cold_sub).with_context(|| {
            format!(
                "failed to ensure passthrough cold dir {}",
                cold_sub.display()
            )
        })?;
        if let Ok(Some(existing)) = get_junction_target(&sync_sub) {
            if normalize_win_path(&existing) == normalize_win_path(&cold_sub) {
                configured += 1;
                continue;
            }
        }
        if let Err(e) = set_junction_target(&sync_sub, &cold_sub) {
            crate::tc_warn!(
                "ENTRY",
                "failed to create passthrough junction {} -> {}: {:#}",
                sync_sub.display(),
                cold_sub.display(),
                e
            );
            continue;
        }
        configured += 1;
    }
    Ok(configured)
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut exit_code).is_ok();
        let _ = CloseHandle(handle);
        ok && exit_code == 259 // STILL_ACTIVE
    }
}

fn query_process_exe_path(pid: u32) -> Option<PathBuf> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
    }
}

/// Optional NTFS USN Journal cursor persisted per sync root.
#[derive(Debug, Clone, Copy)]
struct UsnCursor {
    journal_id: u64,
    next_usn: i64,
}

fn load_usn_cursor(path: &Path) -> Option<UsnCursor> {
    let raw = fs::read_to_string(path).ok()?;
    let mut journal_id = None;
    let mut next_usn = None;
    for line in raw.lines() {
        if let Some(v) = line.strip_prefix("journal_id=") {
            journal_id = v.trim().parse::<u64>().ok();
        } else if let Some(v) = line.strip_prefix("next_usn=") {
            next_usn = v.trim().parse::<i64>().ok();
        }
    }
    Some(UsnCursor {
        journal_id: journal_id?,
        next_usn: next_usn?,
    })
}

fn save_usn_cursor(path: &Path, cursor: UsnCursor) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let content = format!(
        "journal_id={}\nnext_usn={}\n",
        cursor.journal_id, cursor.next_usn
    );
    let _ = fs::write(path, content);
}

fn drive_volume_device_path(p: &Path) -> Option<String> {
    let norm = clean_abs_path(p).ok()?;
    let bytes = norm.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(format!(r"\\.\{}:", (bytes[0] as char).to_ascii_uppercase()))
    } else {
        None
    }
}

/// Best-effort elevated NTFS USN Journal check: queries current `NextUsn` and, when a valid
/// prior cursor exists, checks whether zero USN records were written since last sync (instant
/// O(1) skip) or falls back cleanly to incremental `reconcile` if unprivileged/wrapped/changed.
fn check_usn_journal_no_changes(cold_store: &Path, state_file: &Path) -> Option<bool> {
    let vol_path = drive_volume_device_path(cold_store)?;
    let wide = to_wide_path(Path::new(&vol_path));
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            Default::default(),
            None,
        )
        .ok()?
    };

    let mut jd = USN_JOURNAL_DATA_V0::default();
    let mut bytes_ret = 0u32;
    let q_ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_QUERY_USN_JOURNAL,
            None,
            0,
            Some(&mut jd as *mut _ as *mut _),
            std::mem::size_of::<USN_JOURNAL_DATA_V0>() as u32,
            Some(&mut bytes_ret),
            None,
        )
        .is_ok()
    };
    if !q_ok {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return None;
    }

    let prev = load_usn_cursor(state_file);
    let mut no_changes = false;
    if let Some(prev_cur) = prev {
        if prev_cur.journal_id == jd.UsnJournalID && prev_cur.next_usn >= jd.FirstUsn {
            if prev_cur.next_usn == jd.NextUsn {
                no_changes = true;
            } else {
                // Probe FSCTL_READ_USN_JOURNAL to confirm whether any records exist.
                let read_data = READ_USN_JOURNAL_DATA_V0 {
                    StartUsn: prev_cur.next_usn,
                    ReasonMask: 0xFFFF_FFFF,
                    ReturnOnlyOnClose: 0,
                    Timeout: 0,
                    BytesToWaitFor: 0,
                    UsnJournalID: jd.UsnJournalID,
                };
                let mut out_buf = vec![0u8; 4096];
                let mut out_ret = 0u32;
                let r_ok = unsafe {
                    DeviceIoControl(
                        handle,
                        FSCTL_READ_USN_JOURNAL,
                        Some(&read_data as *const _ as *const _),
                        std::mem::size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
                        Some(out_buf.as_mut_ptr() as *mut _),
                        out_buf.len() as u32,
                        Some(&mut out_ret),
                        None,
                    )
                    .is_ok()
                };
                if r_ok && out_ret <= 8 {
                    no_changes = true;
                }
            }
        }
    }

    unsafe {
        let _ = CloseHandle(handle);
    }
    save_usn_cursor(
        state_file,
        UsnCursor {
            journal_id: jd.UsnJournalID,
            next_usn: jd.NextUsn,
        },
    );
    Some(no_changes)
}

/// Core two-state (`Cold` <-> `Hot`) entry junction controller.
pub struct EntryController {
    entry_path: PathBuf,
    cold_store: PathBuf,
    sync_root: PathBuf,
    cfg: RwLock<EntrySection>,
    mode: AtomicU8,
    dirty_blocked: AtomicBool,
    needs_startup_reconcile: AtomicBool,
    cold_changes_pending: AtomicBool,
    defer_cold_watcher: Arc<AtomicBool>,
    active_pids: Mutex<HashSet<u32>>,
    last_all_exited: Mutex<Option<Instant>>,
    transition_lock: Mutex<()>,
    dirty_tracker: Arc<DirtyTracker>,
    fetch_engine: Arc<FetchEngine>,
    metrics: Arc<RuntimeMetrics>,
    wb_flush: Option<WritebackFlushHandle>,
    usn_state_file: Option<PathBuf>,
}

impl EntryController {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        entry_path: PathBuf,
        cold_store: PathBuf,
        sync_root: PathBuf,
        entry_cfg: EntrySection,
        dirty_tracker: Arc<DirtyTracker>,
        fetch_engine: Arc<FetchEngine>,
        metrics: Arc<RuntimeMetrics>,
        wb_flush: Option<WritebackFlushHandle>,
        usn_state_file: Option<PathBuf>,
    ) -> Arc<Self> {
        let initial_mode = EntryMode::parse(&entry_cfg.default_mode).unwrap_or(EntryMode::Cold);
        let defer = Arc::new(AtomicBool::new(initial_mode == EntryMode::Cold));
        Arc::new(Self {
            entry_path,
            cold_store,
            sync_root,
            cfg: RwLock::new(entry_cfg),
            mode: AtomicU8::new(initial_mode as u8),
            dirty_blocked: AtomicBool::new(false),
            needs_startup_reconcile: AtomicBool::new(initial_mode == EntryMode::Cold),
            cold_changes_pending: AtomicBool::new(false),
            defer_cold_watcher: defer,
            active_pids: Mutex::new(HashSet::new()),
            last_all_exited: Mutex::new(None),
            transition_lock: Mutex::new(()),
            dirty_tracker,
            fetch_engine,
            metrics,
            wb_flush,
            usn_state_file,
        })
    }

    pub fn entry_path(&self) -> &Path {
        &self.entry_path
    }

    pub fn cold_store(&self) -> &Path {
        &self.cold_store
    }

    pub fn sync_root(&self) -> &Path {
        &self.sync_root
    }

    pub fn mode(&self) -> EntryMode {
        EntryMode::from_u8(self.mode.load(Ordering::Acquire))
    }

    pub fn dirty_blocked(&self) -> bool {
        self.dirty_blocked.load(Ordering::Acquire)
    }

    pub fn active_pid_count(&self) -> usize {
        self.active_pids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub fn defer_cold_watcher_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.defer_cold_watcher)
    }

    pub fn mark_cold_activity(&self) {
        self.cold_changes_pending.store(true, Ordering::Release);
    }

    pub fn config_snapshot(&self) -> EntrySection {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn update_config(&self, new_cfg: EntrySection) {
        let passthrough = new_cfg.passthrough_dirs.clone();
        *self.cfg.write().unwrap_or_else(|e| e.into_inner()) = new_cfg;
        if !passthrough.is_empty() {
            let _ = ensure_passthrough_junctions(&self.cold_store, &self.sync_root, &passthrough);
        }
    }

    /// Initialize `entry_path` on engine startup, performing crash/reboot self-healing if
    /// `entry_path` was left pointing to `sync_root` while `default_mode == "cold"`.
    pub fn init_on_startup(&self) -> Result<()> {
        let _guard = self.transition_lock.lock().unwrap_or_else(|e| e.into_inner());
        let cfg = self.config_snapshot();
        let default_mode = EntryMode::parse(&cfg.default_mode).unwrap_or(EntryMode::Cold);

        // Ensure passthrough_dirs junctions inside sync_root first.
        if !cfg.passthrough_dirs.is_empty() {
            let count = ensure_passthrough_junctions(
                &self.cold_store,
                &self.sync_root,
                &cfg.passthrough_dirs,
            )?;
            if count > 0 {
                crate::tc_info!(
                    "ENTRY",
                    "configured {} passthrough junction(s) inside sync_root",
                    count
                );
            }
        }

        let current_target = get_junction_target(&self.entry_path)?;
        let pointing_to_hot = current_target
            .as_ref()
            .map(|t| normalize_win_path(t) == normalize_win_path(&self.sync_root))
            .unwrap_or(false);

        if pointing_to_hot && default_mode == EntryMode::Cold {
            // Crash/reboot self-healing: drain any leftover NOT_IN_SYNC dirty files first.
            let recovered =
                crate::writeback::scan_dirty_placeholders(&self.sync_root, &self.dirty_tracker);
            if recovered > 0 {
                crate::tc_info!(
                    "ENTRY",
                    "startup recovery found {} leftover dirty file(s); draining before returning to Cold",
                    recovered
                );
            }
            if let Some(ref wb) = self.wb_flush {
                wb.flush_now_sync(Duration::from_secs(10));
            }
            let remaining = self.dirty_tracker.pending_len();
            if remaining == 0 {
                set_junction_target(&self.entry_path, &self.cold_store)?;
                self.mode.store(EntryMode::Cold as u8, Ordering::Release);
                self.defer_cold_watcher.store(true, Ordering::Release);
                self.needs_startup_reconcile.store(true, Ordering::Release);
                crate::tc_info!(
                    "ENTRY",
                    "recovered stale Hot junction {} -> Cold ({})",
                    self.entry_path.display(),
                    self.cold_store.display()
                );
            } else {
                // Keep Hot if dirty files are still locked so we never lose data.
                self.mode.store(EntryMode::Hot as u8, Ordering::Release);
                self.defer_cold_watcher.store(false, Ordering::Release);
                self.dirty_blocked.store(true, Ordering::Release);
                crate::tc_warn!(
                    "ENTRY",
                    "startup recovery kept Hot mode ({} locked dirty file(s) pending)",
                    remaining
                );
            }
            return Ok(());
        }

        match default_mode {
            EntryMode::Cold => {
                let already_cold = current_target
                    .as_ref()
                    .map(|t| normalize_win_path(t) == normalize_win_path(&self.cold_store))
                    .unwrap_or(false);
                if !already_cold {
                    set_junction_target(&self.entry_path, &self.cold_store)?;
                }
                self.mode.store(EntryMode::Cold as u8, Ordering::Release);
                self.defer_cold_watcher.store(true, Ordering::Release);
                // Defer startup reconcile until first Cold -> Hot so idle boot never wakes HDD.
                self.needs_startup_reconcile.store(true, Ordering::Release);
                crate::tc_info!(
                    "ENTRY",
                    "initialized in Cold mode: {} -> {}",
                    self.entry_path.display(),
                    self.cold_store.display()
                );
            }
            EntryMode::Hot => {
                self.run_alignment_reconcile_locked(&cfg);
                set_junction_target(&self.entry_path, &self.sync_root)?;
                self.mode.store(EntryMode::Hot as u8, Ordering::Release);
                self.defer_cold_watcher.store(false, Ordering::Release);
                self.needs_startup_reconcile.store(false, Ordering::Release);
                self.cold_changes_pending.store(false, Ordering::Release);
                crate::tc_info!(
                    "ENTRY",
                    "initialized in Hot mode: {} -> {}",
                    self.entry_path.display(),
                    self.sync_root.display()
                );
            }
        }
        Ok(())
    }

    fn run_alignment_reconcile_locked(&self, cfg: &EntrySection) {
        if cfg.use_usn_sync {
            if let Some(ref usn_path) = self.usn_state_file {
                if let Some(true) = check_usn_journal_no_changes(&self.cold_store, usn_path) {
                    crate::tc_info!("ENTRY", "USN Journal confirmed 0 HDD changes; skipped reconcile");
                    return;
                }
            }
        }
        let inv_fn = || self.fetch_engine.invalidate_handles();
        match reconcile_cold_to_sync_cancellable(
            &self.cold_store,
            &self.sync_root,
            Some(&self.dirty_tracker),
            Some(&inv_fn),
            None,
        ) {
            Ok(st) => {
                self.metrics
                    .set_last_reconcile(ReconcileSummary::from_stats(&st));
                if st.errors_skipped == 0 {
                    self.metrics.record_cold_io_ok();
                }
                if st.dirs_added > 0
                    || st.files_added > 0
                    || st.files_updated > 0
                    || st.files_deleted > 0
                {
                    crate::tc_info!(
                        "ENTRY",
                        "pre-Hot alignment: dirs={} added={} updated={} deleted={} conflicts={}",
                        st.dirs_added,
                        st.files_added,
                        st.files_updated,
                        st.files_deleted,
                        st.conflicts_preserved
                    );
                }
            }
            Err(e) => {
                crate::tc_warn!("ENTRY", "pre-Hot alignment reconcile failed: {:#}", e);
            }
        }
    }

    /// Transition `entry_path` to `target` (`Cold` or `Hot`).
    /// For `Hot -> Cold`, enforces the Dirty-Drain Gate unless `force == true`.
    pub fn set_mode(&self, target: EntryMode, force: bool) -> Result<EntrySwitchOutcome> {
        let _guard = self.transition_lock.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.mode();
        if current == target {
            if target == EntryMode::Hot {
                self.dirty_blocked.store(false, Ordering::Release);
            }
            return Ok(EntrySwitchOutcome::Switched {
                mode: current,
                changed: false,
            });
        }

        match target {
            EntryMode::Hot => {
                let cfg = self.config_snapshot();
                let need_align = self.needs_startup_reconcile.load(Ordering::Acquire)
                    || self.cold_changes_pending.load(Ordering::Acquire);
                if need_align {
                    self.run_alignment_reconcile_locked(&cfg);
                    self.needs_startup_reconcile.store(false, Ordering::Release);
                    self.cold_changes_pending.store(false, Ordering::Release);
                }
                set_junction_target(&self.entry_path, &self.sync_root)?;
                self.defer_cold_watcher.store(false, Ordering::Release);
                self.mode.store(EntryMode::Hot as u8, Ordering::Release);
                self.dirty_blocked.store(false, Ordering::Release);
                *self
                    .last_all_exited
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
                crate::tc_info!(
                    "ENTRY",
                    "switched Cold -> Hot: {} -> {}",
                    self.entry_path.display(),
                    self.sync_root.display()
                );
                Ok(EntrySwitchOutcome::Switched {
                    mode: EntryMode::Hot,
                    changed: true,
                })
            }
            EntryMode::Cold => {
                // Dirty-Drain Gate: flush all non-locked dirty files immediately before flipping.
                if let Some(ref wb) = self.wb_flush {
                    wb.flush_now_sync(Duration::from_secs(10));
                }
                let pending = self.dirty_tracker.pending_len();
                if pending > 0 && !force {
                    self.dirty_blocked.store(true, Ordering::Release);
                    crate::tc_warn!(
                        "ENTRY",
                        "Hot -> Cold blocked by {} pending/locked dirty file(s)",
                        pending
                    );
                    return Ok(EntrySwitchOutcome::DirtyBlocked {
                        dirty_pending: pending,
                    });
                }
                self.defer_cold_watcher.store(true, Ordering::Release);
                set_junction_target(&self.entry_path, &self.cold_store)?;
                self.mode.store(EntryMode::Cold as u8, Ordering::Release);
                self.dirty_blocked.store(false, Ordering::Release);
                *self
                    .last_all_exited
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
                crate::tc_info!(
                    "ENTRY",
                    "switched Hot -> Cold (force={}): {} -> {}",
                    force,
                    self.entry_path.display(),
                    self.cold_store.display()
                );
                Ok(EntrySwitchOutcome::Switched {
                    mode: EntryMode::Cold,
                    changed: true,
                })
            }
        }
    }

    /// Register an active in-directory PID (from `SetWinEventHook` or `tidecache-cli launch`).
    /// Returns `true` if the PID is newly tracked.
    pub fn track_pid(&self, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        *self
            .last_all_exited
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.active_pids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(pid)
    }

    /// Periodic 2-second maintenance tick: prune exited PIDs and auto-return `Hot -> Cold`
    /// after `auto_cold_delay_secs` when no tracked in-directory processes remain.
    pub fn poll_exit_cooldown(&self) {
        let remaining = {
            let mut pids = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
            pids.retain(|&pid| is_pid_alive(pid));
            pids.len()
        };
        if remaining > 0 {
            *self
                .last_all_exited
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            return;
        }
        if self.mode() != EntryMode::Hot {
            return;
        }
        let delay_secs = self.config_snapshot().auto_cold_delay_secs;
        if delay_secs == 0 {
            return;
        }
        let should_return = {
            let mut ts = self
                .last_all_exited
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match *ts {
                None => {
                    *ts = Some(Instant::now());
                    false
                }
                Some(t0) => t0.elapsed() >= Duration::from_secs(delay_secs),
            }
        };
        if should_return {
            match self.set_mode(EntryMode::Cold, false) {
                Ok(EntrySwitchOutcome::Switched { .. }) => {
                    crate::tc_info!(
                        "ENTRY",
                        "auto-returned Hot -> Cold after {}s idle cooldown",
                        delay_secs
                    );
                }
                Ok(EntrySwitchOutcome::DirtyBlocked { dirty_pending }) => {
                    crate::tc_debug!(
                        "ENTRY",
                        "auto-cold deferred ({} locked dirty file(s)); will retry",
                        dirty_pending
                    );
                }
                Err(e) => {
                    crate::tc_warn!("ENTRY", "auto-cold switch failed: {:#}", e);
                }
            }
        }
    }
}

struct HookThreadState {
    controller: Arc<EntryController>,
    seen_pids: HashSet<u32>,
}

thread_local! {
    static HOOK_STATE: RefCell<Option<HookThreadState>> = const { RefCell::new(None) };
}

unsafe extern "system" fn entry_win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _id_event_thread: u32,
    _dwms_event_time: u32,
) {
    if event != EVENT_OBJECT_CREATE || id_object != OBJID_WINDOW.0 || id_child != 0 || hwnd.0.is_null() {
        return;
    }
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == 0 || pid == std::process::id() {
        return;
    }

    HOOK_STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(ref mut st) = *borrow else {
            return;
        };
        if st.seen_pids.len() > 2048 {
            st.seen_pids.clear();
        }
        if !st.seen_pids.insert(pid) {
            return;
        }
        let Some(exe_path) = query_process_exe_path(pid) else {
            return;
        };
        let entry_root = st.controller.entry_path();
        let cold_root = st.controller.cold_store();
        let inside = is_path_inside(&exe_path, entry_root) || is_path_inside(&exe_path, cold_root);
        if !inside {
            return;
        }
        let cfg = st.controller.config_snapshot();
        if matches_ignore_exe(&exe_path, &[entry_root, cold_root], &cfg.ignore_exes) {
            crate::tc_debug!(
                "ENTRY",
                "ignored in-directory exe pid={} path={}",
                pid,
                exe_path.display()
            );
            return;
        }
        st.controller.track_pid(pid);
        if cfg.auto_hot_on_launch && st.controller.mode() == EntryMode::Cold {
            crate::tc_info!(
                "ENTRY",
                "auto-hot triggered by pid={} ({})",
                pid,
                exe_path.display()
            );
            if let Err(e) = st.controller.set_mode(EntryMode::Hot, false) {
                crate::tc_warn!("ENTRY", "auto-hot switch failed: {:#}", e);
            }
        }
    });
}

/// Standard-user, 0%-idle-CPU `SetWinEventHook` + 2s exit-cooldown watcher thread.
pub struct EntryAutoWatcher {
    stop_flag: Arc<AtomicBool>,
    stop_event_raw: isize,
    thread: Option<JoinHandle<()>>,
}

impl EntryAutoWatcher {
    pub fn start(controller: Arc<EntryController>) -> Result<Self> {
        let ev = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .context("CreateEventW failed for EntryAutoWatcher")?;
        let ev_raw = ev.0 as isize;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);

        let handle = thread::Builder::new()
            .name("tidecache-entry-hook".to_string())
            .spawn(move || {
                HOOK_STATE.with(|cell| {
                    *cell.borrow_mut() = Some(HookThreadState {
                        controller: Arc::clone(&controller),
                        seen_pids: HashSet::new(),
                    });
                });

                let hook = unsafe {
                    SetWinEventHook(
                        EVENT_OBJECT_CREATE,
                        EVENT_OBJECT_CREATE,
                        None,
                        Some(entry_win_event_proc),
                        0,
                        0,
                        WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                    )
                };
                if hook.0.is_null() {
                    crate::tc_warn!("ENTRY", "SetWinEventHook returned null; auto-hot disabled");
                }

                let wait_handles = [HANDLE(ev_raw as *mut _)];
                let mut last_poll = Instant::now();
                let mut msg = MSG::default();

                while !stop_bg.load(Ordering::Acquire) {
                    let wait_res = unsafe {
                        MsgWaitForMultipleObjects(Some(&wait_handles), false, 2000, QS_ALLINPUT)
                    };
                    if wait_res == WAIT_OBJECT_0 || stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    unsafe {
                        while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                    if last_poll.elapsed() >= Duration::from_secs(2) {
                        last_poll = Instant::now();
                        controller.poll_exit_cooldown();
                        // Periodically drop exited PIDs from the hook dedup cache.
                        HOOK_STATE.with(|cell| {
                            if let Some(ref mut st) = *cell.borrow_mut() {
                                st.seen_pids.retain(|&p| is_pid_alive(p));
                            }
                        });
                    }
                }

                if !hook.0.is_null() {
                    unsafe {
                        let _ = UnhookWinEvent(hook);
                    }
                }
                HOOK_STATE.with(|cell| {
                    *cell.borrow_mut() = None;
                });
            })
            .context("failed to spawn EntryAutoWatcher thread")?;

        Ok(Self {
            stop_flag,
            stop_event_raw: ev_raw,
            thread: Some(handle),
        })
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if self.stop_event_raw != 0 {
            unsafe {
                let _ = SetEvent(HANDLE(self.stop_event_raw as *mut _));
            }
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
        if self.stop_event_raw != 0 {
            unsafe {
                let _ = CloseHandle(HANDLE(self.stop_event_raw as *mut _));
            }
            self.stop_event_raw = 0;
        }
    }
}

impl Drop for EntryAutoWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_path_normalization_and_containment() {
        assert_eq!(
            normalize_win_path(Path::new(r"\\?\F:\Games\MyGame\")),
            r"f:\games\mygame"
        );
        assert_eq!(
            normalize_win_path(Path::new(r"\??\F:/Games/MyGame")),
            r"f:\games\mygame"
        );

        assert!(is_path_inside(
            Path::new(r"\\?\F:\Games\MyGame\bin\game.exe"),
            Path::new(r"f:\games\mygame")
        ));
        assert!(is_path_inside(
            Path::new(r"F:\Games\MyGame"),
            Path::new(r"F:\Games\MyGame\")
        ));
        // Must NOT false-match sibling prefix
        assert!(!is_path_inside(
            Path::new(r"F:\Games\MyGame2\game.exe"),
            Path::new(r"F:\Games\MyGame")
        ));
    }

    #[test]
    fn test_glob_match_and_ignore_exes() {
        assert!(glob_match_ci("*updater*.exe", "GameUpdater64.EXE"));
        assert!(glob_match_ci("*patch*.exe", "hotpatch.exe"));
        assert!(glob_match_ci("tools/patch?.exe", r"TOOLS\patch1.exe"));
        assert!(!glob_match_ci("*updater*.exe", "League of Legends.exe"));
        assert!(!glob_match_ci("patch?.exe", "patch12.exe"));

        let patterns = vec![
            "*updater*.exe".to_string(),
            "tools/helper*.exe".to_string(),
        ];
        let root = Path::new(r"F:\Games\MyGame");
        assert!(matches_ignore_exe(
            Path::new(r"F:\Games\MyGame\MyUpdater.exe"),
            &[root],
            &patterns
        ));
        assert!(matches_ignore_exe(
            Path::new(r"\\?\F:\Games\MyGame\tools\Helper64.exe"),
            &[root],
            &patterns
        ));
        assert!(!matches_ignore_exe(
            Path::new(r"F:\Games\MyGame\bin\Game.exe"),
            &[root],
            &patterns
        ));
    }

    #[test]
    fn test_entry_mode_parse_and_roundtrip() {
        assert_eq!(EntryMode::parse("cold"), Some(EntryMode::Cold));
        assert_eq!(EntryMode::parse("HOT"), Some(EntryMode::Hot));
        assert_eq!(EntryMode::parse("hdd"), Some(EntryMode::Cold));
        assert_eq!(EntryMode::parse("ssd"), Some(EntryMode::Hot));
        assert_eq!(EntryMode::parse("invalid"), None);
        assert_eq!(EntryMode::Cold.as_str(), "cold");
        assert_eq!(EntryMode::Hot.as_str(), "hot");
    }

    #[test]
    fn test_junction_create_read_and_in_place_flip() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_entry_junction_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let dir_a = base.join("cold_a");
        let dir_b = base.join("hot_b");
        let entry = base.join("entry");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        fs::write(dir_a.join("marker.txt"), b"COLD").unwrap();
        fs::write(dir_b.join("marker.txt"), b"HOT").unwrap();

        set_junction_target(&entry, &dir_a).unwrap();
        assert!(is_reparse_point(&entry));
        let t1 = get_junction_target(&entry).unwrap().unwrap();
        assert_eq!(normalize_win_path(&t1), normalize_win_path(&dir_a));
        assert_eq!(fs::read(entry.join("marker.txt")).unwrap(), b"COLD");

        // In-place atomic flip to dir_b
        set_junction_target(&entry, &dir_b).unwrap();
        let t2 = get_junction_target(&entry).unwrap().unwrap();
        assert_eq!(normalize_win_path(&t2), normalize_win_path(&dir_b));
        assert_eq!(fs::read(entry.join("marker.txt")).unwrap(), b"HOT");

        // Refuses to overwrite a non-empty regular directory
        let non_empty = base.join("populated");
        fs::create_dir_all(&non_empty).unwrap();
        fs::write(non_empty.join("keep.txt"), b"important").unwrap();
        assert!(set_junction_target(&non_empty, &dir_a).is_err());

        // Cleanup junction before remove_dir_all
        let _ = fs::remove_dir(&entry);
        let _ = fs::remove_dir_all(&base);
    }
}
