use anyhow::{bail, Context, Result};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FileIdType, GetFinalPathNameByHandleW, GetVolumeInformationW, OpenFileById,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_ID_DESCRIPTOR, FILE_ID_DESCRIPTOR_0,
    FILE_NAME_NORMALIZED, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::{
    FSCTL_GET_REPARSE_POINT, FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL,
    FSCTL_SET_REPARSE_POINT, READ_USN_JOURNAL_DATA_V0, USN_JOURNAL_DATA_V0,
    USN_REASON_BASIC_INFO_CHANGE, USN_REASON_DATA_EXTEND, USN_REASON_DATA_OVERWRITE,
    USN_REASON_DATA_TRUNCATION, USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE,
    USN_REASON_HARD_LINK_CHANGE, USN_REASON_RENAME_NEW_NAME, USN_REASON_RENAME_OLD_NAME,
    USN_REASON_REPARSE_POINT_CHANGE, USN_RECORD_V2,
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
use crate::auto_passthrough::{clean_rel_dir, AutoPassthroughManager};
use crate::fetch_engine::FetchEngine;
use crate::metrics::{ReconcileSummary, RuntimeMetrics};
use crate::reconcile::{
    reconcile_cold_to_sync_cancellable, reconcile_single_path_with_dir_walk, ReconcileStats,
};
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

/// Authority policy governing who controls `EntryMode` transitions.
/// Separating `policy` (who is in charge) from `mode` (physical junction target)
/// eliminates races between manual switches and automatic hot/cold transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum EntryControlPolicy {
    /// Automatic management: auto-hot on process launch + auto-cold after exit cooldown.
    Auto = 0,
    /// Manually locked to Cold (HDD direct, 0-TBW); blocks auto-hot.
    ManualCold = 1,
    /// Manually locked to Hot (SSD CFAPI); blocks auto-cold.
    ManualHot = 2,
}

impl EntryControlPolicy {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::ManualCold,
            2 => Self::ManualHot,
            _ => Self::Auto,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "cold" | "hdd" | "manual_cold" | "manual-cold" | "lock_cold" | "lock-cold" => {
                Some(Self::ManualCold)
            }
            "hot" | "ssd" | "manual_hot" | "manual-hot" | "lock_hot" | "lock-hot" => {
                Some(Self::ManualHot)
            }
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::ManualCold => "manual_cold",
            Self::ManualHot => "manual_hot",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntrySwitchOutcome {
    Switched {
        mode: EntryMode,
        policy: EntryControlPolicy,
        changed: bool,
    },
    DirtyBlocked {
        dirty_pending: usize,
        policy: EntryControlPolicy,
    },
    ActiveProcessBlocked {
        active_pids: usize,
        sample_exes: Vec<String>,
        policy: EntryControlPolicy,
    },
    Busy {
        switching: String,
        mode: EntryMode,
        policy: EntryControlPolicy,
    },
    AbortedByActivity {
        mode: EntryMode,
        policy: EntryControlPolicy,
    },
}

/// Phase 12 Smart Auto-Switch update retreat state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum UpdateRetreatState {
    None = 0,
    /// Hot-mode write storm detected; running 0ms flush and waiting for non-log dirty == 0.
    Retreating = 1,
    /// Safely retreated to Cold while updates stream directly to HDD (0-TBW guard active).
    ColdUpdating = 2,
    /// Cold writes settled (or game launched); incrementally reconciling and returning to Hot.
    ReturningHot = 3,
}

impl UpdateRetreatState {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Retreating,
            2 => Self::ColdUpdating,
            3 => Self::ReturningHot,
            _ => Self::None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Retreating => "retreating",
            Self::ColdUpdating => "cold_updating",
            Self::ReturningHot => "returning_hot",
        }
    }
}

const RETREAT_DRAIN_MAX_WAIT: Duration = Duration::from_millis(3500);
const RETREAT_FAIL_BACKOFF: Duration = Duration::from_secs(15);
const RETREAT_COLD_SETTLE_SECS: u64 = 8;
const RETREAT_FAST_LAUNCH_QUIET_SECS: u64 = 2;

#[derive(Default)]
struct UpdateRetreatMeta {
    last_cold_write_at: Option<Instant>,
    cold_write_seq: u64,
    returning_cold_seq: u64,
    backoff_until: Option<Instant>,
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

fn is_drive_root_path(p: &Path) -> bool {
    let norm = normalize_win_path(p);
    let bytes = norm.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn query_volume_filesystem(p: &Path) -> Option<String> {
    let norm = clean_abs_path(p).ok()?;
    let bytes = norm.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return None;
    }
    let root = format!("{}:\\", (bytes[0] as char).to_ascii_uppercase());
    let wide = to_wide_path(Path::new(&root));
    let mut fs_buf = [0u16; 64];
    let ok = unsafe {
        GetVolumeInformationW(
            PCWSTR(wide.as_ptr()),
            None,
            None,
            None,
            None,
            Some(&mut fs_buf),
        )
        .is_ok()
    };
    if !ok {
        return None;
    }
    let nul = fs_buf.iter().position(|&c| c == 0).unwrap_or(fs_buf.len());
    Some(String::from_utf16_lossy(&fs_buf[..nul]))
}

/// Validate the three-path model (`entry_path`, `cold_store`, `sync_root`) to prevent
/// junction loops, nested overlaps, drive-root junctions, or non-NTFS entry volumes.
pub fn validate_entry_paths(entry_path: &Path, cold_store: &Path, sync_root: &Path) -> Result<()> {
    let ep = normalize_win_path(entry_path);
    let cs = normalize_win_path(cold_store);
    let sr = normalize_win_path(sync_root);
    if ep.is_empty() || cs.is_empty() || sr.is_empty() {
        bail!("entry_path, cold_store, and sync_root must all be non-empty paths");
    }
    if is_drive_root_path(entry_path) {
        bail!(
            "entry_path {} cannot be a drive root (NTFS directory junctions require a subdirectory)",
            entry_path.display()
        );
    }
    let pairs: [(&str, &Path, &str, &Path); 3] = [
        ("entry_path", entry_path, "cold_store", cold_store),
        ("entry_path", entry_path, "sync_root", sync_root),
        ("cold_store", cold_store, "sync_root", sync_root),
    ];
    for (name_a, path_a, name_b, path_b) in pairs {
        if is_path_inside(path_a, path_b) || is_path_inside(path_b, path_a) {
            bail!(
                "{} ({}) and {} ({}) must not be identical or nested inside each other",
                name_a,
                path_a.display(),
                name_b,
                path_b.display()
            );
        }
    }
    if let Some(fs_name) = query_volume_filesystem(entry_path) {
        if !fs_name.eq_ignore_ascii_case("NTFS") {
            bail!(
                "entry_path {} is on a {} volume; NTFS is required for atomic directory junctions",
                entry_path.display(),
                fs_name
            );
        }
    }
    Ok(())
}

/// Normalize a glob pattern to forward slashes, trimming whitespace and leading `./` or `/`.
fn normalize_glob_pattern(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    if let Some(rest) = s.strip_prefix('/') {
        s = rest.to_string();
    }
    s
}

/// Path-aware, case-insensitive glob matcher powered by `globset`
/// (`*` matches within a single path segment; `**` matches across arbitrary directory depths;
/// `?`, `[abc]`, and `{a,b}` are supported; `/` and `\` are treated equivalently).
pub fn glob_match_ci(pattern: &str, text: &str) -> bool {
    let pat = normalize_glob_pattern(pattern);
    if pat.is_empty() {
        return false;
    }
    let txt = text.replace('\\', "/");
    let Ok(glob) = GlobBuilder::new(&pat)
        .case_insensitive(true)
        .literal_separator(true)
        .build()
    else {
        return false;
    };
    glob.compile_matcher().is_match(&txt)
}

/// Precompiled `globset`-backed matcher for `[entry].ignore_exes`.
///
/// Patterns without `/` match the executable basename at any depth (e.g. `*update*.exe`,
/// `TinyDL*.exe`). Patterns containing `/` match the path relative to `entry_path` or
/// `cold_store` using standard path-aware glob semantics (`*` single segment, `**` recursive,
/// leading `/` anchored to root, case-insensitive).
#[derive(Debug)]
pub struct IgnoreExeMatcher {
    basename_set: GlobSet,
    relpath_set: GlobSet,
    empty: bool,
}

impl IgnoreExeMatcher {
    pub fn compile(patterns: &[String]) -> Self {
        let mut base_builder = GlobSetBuilder::new();
        let mut rel_builder = GlobSetBuilder::new();
        let mut count = 0usize;

        for raw in patterns {
            let pat = normalize_glob_pattern(raw);
            if pat.is_empty() {
                continue;
            }
            match GlobBuilder::new(&pat)
                .case_insensitive(true)
                .literal_separator(true)
                .build()
            {
                Ok(glob) => {
                    if pat.contains('/') {
                        rel_builder.add(glob);
                    } else {
                        base_builder.add(glob);
                    }
                    count += 1;
                }
                Err(e) => {
                    crate::tc_warn!(
                        "ENTRY",
                        "skipping invalid ignore_exes glob pattern {:?}: {}",
                        raw,
                        e
                    );
                }
            }
        }

        let basename_set = base_builder.build().unwrap_or_else(|_| GlobSet::empty());
        let relpath_set = rel_builder.build().unwrap_or_else(|_| GlobSet::empty());
        Self {
            basename_set,
            relpath_set,
            empty: count == 0,
        }
    }

    pub fn is_match(&self, exe_path: &Path, roots: &[&Path]) -> bool {
        if self.empty {
            return false;
        }
        if let Some(basename) = exe_path.file_name().and_then(|s| s.to_str()) {
            if !basename.is_empty() && self.basename_set.is_match(basename) {
                return true;
            }
        }
        let norm_exe = normalize_win_path(exe_path);
        for root in roots {
            let norm_root = normalize_win_path(root);
            if norm_exe.starts_with(&norm_root)
                && norm_exe.as_bytes().get(norm_root.len()) == Some(&b'\\')
            {
                let rel = norm_exe[norm_root.len() + 1..].replace('\\', "/");
                if self.relpath_set.is_match(&rel) {
                    return true;
                }
            }
        }
        false
    }
}

/// Returns `true` if `exe_path` matches any pattern in `ignore_exes`, testing
/// basename-only patterns against the executable filename and path patterns
/// (containing `/` or `\`) against the path relative to any matching root.
pub fn matches_ignore_exe(exe_path: &Path, roots: &[&Path], patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    IgnoreExeMatcher::compile(patterns).is_match(exe_path, roots)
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

/// Recursively inspect `dir` for any `NOT_IN_SYNC` or plain (non-placeholder) file.
/// Returns `Ok(Some(path))` on the first dirty file found so callers never delete un-flushed data.
fn find_first_dirty_file_in_dir(dir: &Path) -> Result<Option<PathBuf>> {
    let entries = fs::read_dir(dir)
        .with_context(|| format!("failed to scan {} for dirty files", dir.display()))?;
    for entry_res in entries {
        let entry = entry_res?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            if let Some(dirty) = find_first_dirty_file_in_dir(&path)? {
                return Ok(Some(dirty));
            }
        } else if ft.is_file() {
            let in_sync = crate::placeholder::is_placeholder_in_sync(&path).unwrap_or(false);
            if !in_sync {
                return Ok(Some(path));
            }
        }
    }
    Ok(None)
}

fn has_glob_meta(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[') || s.contains('{')
}

/// Expand `passthrough_dirs` entries into concrete relative Windows paths (`\`-separated)
/// under `cold_store`.
///
/// - Literal entries (no `*`, `?`, `[`, `{`) are returned verbatim (so non-existent dirs can
///   still be pre-created as passthrough junctions, preserving backward compatibility).
/// - Glob entries (e.g. `**/Game/Logs`, `**/Logs`, `WeGameApps/**/tgppatches`) are matched
///   case-insensitively against existing directories under `cold_store` using path-aware
///   `globset` semantics (`*` single segment, `**` recursive, symlinks/junctions skipped).
/// - Overlapping ancestor/descendant matches are pruned so we never create a nested junction
///   inside an already-junctioned passthrough directory.
pub fn resolve_passthrough_dirs(cold_store: &Path, passthrough_dirs: &[String]) -> Vec<String> {
    let mut candidates: Vec<String> = Vec::new();
    let mut glob_builder = GlobSetBuilder::new();
    let mut glob_count = 0usize;

    for raw in passthrough_dirs {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let slash_norm = trimmed.replace('\\', "/");
        if slash_norm.split('/').any(|seg| seg == "..")
            || slash_norm.starts_with("//")
            || (slash_norm.len() >= 2 && slash_norm.as_bytes()[1] == b':')
        {
            crate::tc_warn!("ENTRY", "skipping invalid passthrough_dirs entry: {:?}", raw);
            continue;
        }
        if has_glob_meta(&slash_norm) {
            let pat = normalize_glob_pattern(trimmed);
            let pat = pat.trim_matches('/').to_string();
            if pat.is_empty() {
                continue;
            }
            match GlobBuilder::new(&pat)
                .case_insensitive(true)
                .literal_separator(true)
                .build()
            {
                Ok(glob) => {
                    glob_builder.add(glob);
                    glob_count += 1;
                }
                Err(e) => {
                    crate::tc_warn!(
                        "ENTRY",
                        "skipping invalid passthrough_dirs glob pattern {:?}: {}",
                        raw,
                        e
                    );
                }
            }
        } else {
            let rel = trimmed.replace('/', "\\");
            let rel = rel.trim_matches('\\');
            if rel.is_empty() || Path::new(rel).is_absolute() {
                crate::tc_warn!("ENTRY", "skipping invalid passthrough_dirs entry: {:?}", raw);
                continue;
            }
            candidates.push(rel.to_string());
        }
    }

    if glob_count > 0 && cold_store.is_dir() {
        if let Ok(glob_set) = glob_builder.build() {
            let mut stack: Vec<(PathBuf, String)> = vec![(cold_store.to_path_buf(), String::new())];
            while let Some((cur_dir, rel_prefix)) = stack.pop() {
                let Ok(rd) = fs::read_dir(&cur_dir) else {
                    continue;
                };
                for entry in rd.flatten() {
                    let Ok(ft) = entry.file_type() else {
                        continue;
                    };
                    if !ft.is_dir() || ft.is_symlink() {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let rel_fwd = if rel_prefix.is_empty() {
                        name
                    } else {
                        format!("{}/{}", rel_prefix, name)
                    };
                    if glob_set.is_match(&rel_fwd) {
                        candidates.push(rel_fwd.replace('/', "\\"));
                        // Do not descend into an already-matched passthrough directory.
                        continue;
                    }
                    stack.push((entry.path(), rel_fwd));
                }
            }
        }
    }

    // Sort shallowest first so ancestors always precede descendants, then prune duplicates
    // and any descendant whose ancestor is already a passthrough junction.
    candidates.sort_by(|a, b| {
        let da = a.matches('\\').count();
        let db = b.matches('\\').count();
        da.cmp(&db)
            .then_with(|| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()))
    });

    let mut kept: Vec<String> = Vec::new();
    let mut kept_lower: Vec<String> = Vec::new();
    for rel in candidates {
        let lower = rel.to_ascii_lowercase();
        let covered = kept_lower.iter().any(|anc| {
            lower == *anc
                || (lower.starts_with(anc.as_str())
                    && lower.as_bytes().get(anc.len()) == Some(&b'\\'))
        });
        if !covered {
            kept.push(rel);
            kept_lower.push(lower);
        }
    }
    kept
}

/// Ensure configured `passthrough_dirs` exist as NTFS Junctions inside `sync_root`
/// pointing directly to `cold_store\<rel>` (always 0 B SSD TBW even in Hot mode).
///
/// Supports both exact relative paths (e.g. `Logs`, `Replays/Temp`) and path-aware globs
/// (e.g. `**/Game/Logs`, `**/tgppatches`) matched against existing directories in `cold_store`.
///
/// If `sync_root\<rel>` already exists as a regular/CFAPI placeholder directory (e.g. the user
/// added an existing directory to `passthrough_dirs` after initial mount), verifies that ZERO
/// `NOT_IN_SYNC` dirty files reside under it before safely removing the placeholder copy and
/// replacing it with a clean NTFS Directory Junction.
pub fn ensure_passthrough_junctions(
    cold_store: &Path,
    sync_root: &Path,
    passthrough_dirs: &[String],
) -> Result<usize> {
    let resolved = resolve_passthrough_dirs(cold_store, passthrough_dirs);
    let mut configured = 0usize;
    for rel in &resolved {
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
        // If sync_sub already exists as a non-junction directory (e.g. CFAPI placeholder dir),
        // FSCTL_SET_REPARSE_POINT will fail with ERROR_CLOUD_FILE_ACCESS_DENIED (0x8007018B)
        // or ERROR_DIR_NOT_EMPTY. Safely migrate it ONLY when zero dirty files exist inside.
        if let Ok(meta) = fs::symlink_metadata(&sync_sub) {
            if !meta.file_type().is_symlink() {
                if !meta.is_dir() {
                    crate::tc_warn!(
                        "ENTRY",
                        "skipping passthrough_dirs {}: {} exists and is not a directory",
                        rel,
                        sync_sub.display()
                    );
                    continue;
                }
                match find_first_dirty_file_in_dir(&sync_sub) {
                    Ok(Some(dirty_path)) => {
                        crate::tc_warn!(
                            "ENTRY",
                            "refusing to migrate {} to passthrough junction: un-flushed dirty file detected ({})",
                            sync_sub.display(),
                            dirty_path.display()
                        );
                        continue;
                    }
                    Err(e) => {
                        crate::tc_warn!(
                            "ENTRY",
                            "refusing to migrate {} to passthrough junction: dirty check failed ({:#})",
                            sync_sub.display(),
                            e
                        );
                        continue;
                    }
                    Ok(None) => {
                        if let Err(e) = fs::remove_dir_all(&sync_sub) {
                            crate::tc_warn!(
                                "ENTRY",
                                "failed to remove clean placeholder dir {} before passthrough junction creation: {:#}",
                                sync_sub.display(),
                                e
                            );
                            continue;
                        }
                        crate::tc_info!(
                            "ENTRY",
                            "migrated clean placeholder directory {} to passthrough junction -> {}",
                            sync_sub.display(),
                            cold_sub.display()
                        );
                    }
                }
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

fn enumerate_all_pids() -> Vec<u32> {
    let mut pids = Vec::with_capacity(256);
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return pids;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                if entry.th32ProcessID != 0 {
                    pids.push(entry.th32ProcessID);
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    pids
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

const MAX_USN_RECORDS_SCAN: usize = 100_000;
const MAX_USN_INCREMENTAL_PATHS: usize = 4_096;
const MAX_DEFERRED_COLD_PATHS: usize = 8_192;

const USN_RELEVANT_REASON_MASK: u32 = USN_REASON_DATA_OVERWRITE
    | USN_REASON_DATA_EXTEND
    | USN_REASON_DATA_TRUNCATION
    | USN_REASON_FILE_CREATE
    | USN_REASON_FILE_DELETE
    | USN_REASON_RENAME_OLD_NAME
    | USN_REASON_RENAME_NEW_NAME
    | USN_REASON_BASIC_INFO_CHANGE
    | USN_REASON_REPARSE_POINT_CHANGE
    | USN_REASON_HARD_LINK_CHANGE;

const USN_STRUCTURAL_REASON_MASK: u32 = USN_REASON_FILE_CREATE
    | USN_REASON_FILE_DELETE
    | USN_REASON_RENAME_OLD_NAME
    | USN_REASON_RENAME_NEW_NAME;

#[derive(Debug)]
enum UsnReplayPlan {
    /// Volume handle unavailable (e.g. non-elevated user or non-NTFS volume).
    Unavailable,
    /// Confirmed 0 relevant changes inside `cold_store` since last cursor.
    NoChanges(UsnCursor),
    /// Exact changed relative paths inside `cold_store` to replay incrementally.
    Incremental {
        cursor: UsnCursor,
        paths: Vec<(String, bool)>,
    },
    /// Must run full reconcile (missing/wrapped cursor, deleted parent FRN, or exceeded cap).
    FallbackFull(UsnCursor),
}

#[derive(Clone)]
enum ResolvedParent {
    Outside,
    Inside(String),
    Unresolvable,
}

fn resolve_parent_frn(
    vol_handle: HANDLE,
    parent_frn: u64,
    norm_cold_store: &str,
    cache: &mut HashMap<u64, ResolvedParent>,
) -> ResolvedParent {
    if let Some(hit) = cache.get(&parent_frn) {
        return hit.clone();
    }
    let desc = FILE_ID_DESCRIPTOR {
        dwSize: std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: FileIdType,
        Anonymous: FILE_ID_DESCRIPTOR_0 {
            FileId: parent_frn as i64,
        },
    };
    let h = unsafe {
        OpenFileById(
            vol_handle,
            &desc,
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            FILE_FLAG_BACKUP_SEMANTICS,
        )
    };
    let Ok(dir_handle) = h else {
        cache.insert(parent_frn, ResolvedParent::Unresolvable);
        return ResolvedParent::Unresolvable;
    };

    let mut path_buf = vec![0u16; 1024];
    let len = unsafe { GetFinalPathNameByHandleW(dir_handle, &mut path_buf, FILE_NAME_NORMALIZED) };
    unsafe {
        let _ = CloseHandle(dir_handle);
    }
    if len == 0 || (len as usize) >= path_buf.len() {
        cache.insert(parent_frn, ResolvedParent::Unresolvable);
        return ResolvedParent::Unresolvable;
    }

    let raw = String::from_utf16_lossy(&path_buf[..len as usize]);
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", rest)
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw
    };
    let clean = stripped.replace('/', "\\");
    let clean = clean.trim_end_matches('\\');
    let norm = clean.to_ascii_lowercase();

    let resolved = if norm == norm_cold_store {
        ResolvedParent::Inside(String::new())
    } else if norm.starts_with(norm_cold_store)
        && norm.as_bytes().get(norm_cold_store.len()) == Some(&b'\\')
    {
        ResolvedParent::Inside(clean[norm_cold_store.len() + 1..].to_string())
    } else {
        ResolvedParent::Outside
    };
    cache.insert(parent_frn, resolved.clone());
    resolved
}

/// Elevated NTFS USN Journal incremental scanner:
/// - Returns `NoChanges` when zero relevant changes occurred inside `cold_store` (even if
///   unrelated directories on the same volume had activity).
/// - Returns `Incremental` with the exact relative paths changed inside `cold_store` while
///   TideCache was closed or in Cold mode.
/// - Returns `FallbackFull` safely if cursor is missing/wrapped, a deleted parent FRN cannot be
///   resolved, or the change volume exceeds caps.
/// - Never advances the persisted cursor on disk until the caller completes reconciliation.
fn query_usn_journal_changes(cold_store: &Path, state_file: &Path) -> UsnReplayPlan {
    let Some(vol_path) = drive_volume_device_path(cold_store) else {
        return UsnReplayPlan::Unavailable;
    };
    let wide = to_wide_path(Path::new(&vol_path));
    let Ok(handle) = (unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            Default::default(),
            None,
        )
    }) else {
        return UsnReplayPlan::Unavailable;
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
        return UsnReplayPlan::Unavailable;
    }

    let new_cursor = UsnCursor {
        journal_id: jd.UsnJournalID,
        next_usn: jd.NextUsn,
    };

    let Some(prev_cur) = load_usn_cursor(state_file) else {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return UsnReplayPlan::FallbackFull(new_cursor);
    };

    if prev_cur.journal_id != jd.UsnJournalID
        || prev_cur.next_usn < jd.FirstUsn
        || prev_cur.next_usn > jd.NextUsn
    {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return UsnReplayPlan::FallbackFull(new_cursor);
    }

    if prev_cur.next_usn == jd.NextUsn {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return UsnReplayPlan::NoChanges(new_cursor);
    }

    let norm_cold = normalize_win_path(cold_store);
    let mut parent_cache: HashMap<u64, ResolvedParent> = HashMap::new();
    let mut matched: HashMap<String, (String, bool)> = HashMap::new();
    let mut out_buf = vec![0u8; 64 * 1024];
    let mut cur_usn = prev_cur.next_usn;
    let mut records_scanned = 0usize;
    let mut fallback_full = false;

    while cur_usn < jd.NextUsn {
        let read_data = READ_USN_JOURNAL_DATA_V0 {
            StartUsn: cur_usn,
            ReasonMask: 0xFFFF_FFFF,
            ReturnOnlyOnClose: 0,
            Timeout: 0,
            BytesToWaitFor: 0,
            UsnJournalID: jd.UsnJournalID,
        };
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
        if !r_ok {
            fallback_full = true;
            break;
        }
        let out_len = out_ret as usize;
        if out_len < 8 {
            break;
        }
        let next_batch_usn = i64::from_le_bytes([
            out_buf[0], out_buf[1], out_buf[2], out_buf[3], out_buf[4], out_buf[5], out_buf[6],
            out_buf[7],
        ]);
        if out_len == 8 {
            break;
        }

        let mut offset = 8usize;
        while offset + 8 <= out_len {
            let rec_len = u32::from_le_bytes([
                out_buf[offset],
                out_buf[offset + 1],
                out_buf[offset + 2],
                out_buf[offset + 3],
            ]) as usize;
            if rec_len < std::mem::size_of::<USN_RECORD_V2>() || offset + rec_len > out_len {
                fallback_full = true;
                break;
            }
            let rec = unsafe { &*(out_buf.as_ptr().add(offset) as *const USN_RECORD_V2) };
            offset += rec_len;
            records_scanned += 1;
            if records_scanned > MAX_USN_RECORDS_SCAN {
                fallback_full = true;
                break;
            }
            if rec.MajorVersion != 2 {
                fallback_full = true;
                break;
            }
            if (rec.Reason & USN_RELEVANT_REASON_MASK) == 0 {
                continue;
            }

            let name_off = rec.FileNameOffset as usize;
            let name_bytes = rec.FileNameLength as usize;
            if name_off + name_bytes > rec_len || name_bytes % 2 != 0 || name_bytes == 0 {
                continue;
            }
            let rec_start = offset - rec_len;
            let name_u16: Vec<u16> = out_buf[rec_start + name_off..rec_start + name_off + name_bytes]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            let file_name = String::from_utf16_lossy(&name_u16);
            if file_name.is_empty() || file_name.ends_with(".tidecache.tmp") {
                continue;
            }

            match resolve_parent_frn(
                handle,
                rec.ParentFileReferenceNumber,
                &norm_cold,
                &mut parent_cache,
            ) {
                ResolvedParent::Outside => continue,
                ResolvedParent::Unresolvable => {
                    // A parent directory was deleted offline; fall back to full reconcile
                    // so we never miss a deleted subtree inside cold_store.
                    fallback_full = true;
                    break;
                }
                ResolvedParent::Inside(rel_dir) => {
                    let rel_path = if rel_dir.is_empty() {
                        file_name
                    } else {
                        format!("{}\\{}", rel_dir, file_name)
                    };
                    let is_dir = (rec.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
                    let is_structural = is_dir && (rec.Reason & USN_STRUCTURAL_REASON_MASK) != 0;
                    let key = rel_path.to_ascii_lowercase();
                    if let Some(entry) = matched.get_mut(&key) {
                        entry.0 = rel_path;
                        entry.1 |= is_structural;
                    } else {
                        if matched.len() >= MAX_USN_INCREMENTAL_PATHS {
                            fallback_full = true;
                            break;
                        }
                        matched.insert(key, (rel_path, is_structural));
                    }
                }
            }
        }

        if fallback_full || next_batch_usn <= cur_usn {
            break;
        }
        cur_usn = next_batch_usn;
    }

    unsafe {
        let _ = CloseHandle(handle);
    }

    if fallback_full {
        UsnReplayPlan::FallbackFull(new_cursor)
    } else if matched.is_empty() {
        UsnReplayPlan::NoChanges(new_cursor)
    } else {
        UsnReplayPlan::Incremental {
            cursor: new_cursor,
            paths: matched.into_values().collect(),
        }
    }
}

/// Snapshot the current volume `NextUsn` into `state_file` without running a diff.
/// Called after `Hot -> Cold` junction flips so TideCache's own `FSCTL_SET_REPARSE_POINT`
/// on `entry_path` (which shares the HDD volume with `cold_store`) does not immediately
/// invalidate the saved USN cursor on the very next `Cold -> Hot` switch.
fn snapshot_usn_cursor(cold_store: &Path, state_file: &Path) {
    let Some(vol_path) = drive_volume_device_path(cold_store) else {
        return;
    };
    let wide = to_wide_path(Path::new(&vol_path));
    let Ok(handle) = (unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            Default::default(),
            None,
        )
    }) else {
        return;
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
    unsafe {
        let _ = CloseHandle(handle);
    }
    if q_ok {
        save_usn_cursor(
            state_file,
            UsnCursor {
                journal_id: jd.UsnJournalID,
                next_usn: jd.NextUsn,
            },
        );
    }
}

/// Mutable arbitration state protected by a single leaf mutex (never held across I/O).
struct EntryArbState {
    policy: EntryControlPolicy,
    active_pids: HashSet<u32>,
    last_all_exited: Option<Instant>,
    /// Monotonically incremented on every policy change or PID registration to abort
    /// any in-flight `AutoCold` transition (eliminating TOCTOU races during dirty flush).
    epoch: u64,
}

const IDLE_PRE_RECONCILE_DEBOUNCE: Duration = Duration::from_secs(10);

/// Deferred Cold-mode change accumulator: records exact relative paths reported by
/// `ColdStoreWatcher` while `entry_path` points to Cold (0 B SSD writes), falling back to
/// `need_full_reconcile = true` only on overflow, cap breach, or external drift.
#[derive(Default)]
struct DeferredColdChanges {
    need_full_reconcile: bool,
    /// `normalized_lower -> (orig_rel, allow_existing_dir_walk)`
    paths: HashMap<String, (String, bool)>,
    last_event_at: Option<Instant>,
}

/// Cumulative telemetry snapshot for Phase 11 Cold/Hot entry transitions.
#[derive(Debug, Clone, Default)]
pub struct EntryTelemetrySnapshot {
    pub auto_hot_count: u64,
    pub manual_hot_count: u64,
    pub auto_cold_count: u64,
    pub manual_cold_count: u64,
    pub dirty_block_count: u64,
    pub ignored_exe_hits: u64,
    pub usn_checked_count: u64,
    pub usn_fast_skip_count: u64,
    pub usn_incremental_count: u64,
    pub cold_incremental_count: u64,
    pub last_switch_ms: u64,
    pub last_trigger: Option<String>,
}

/// Optional callback fired after each physical `Cold <-> Hot` junction flip:
/// `(from_mode, to_mode, trigger, elapsed_ms)`.
pub type EntryTransitionCallback = Arc<dyn Fn(EntryMode, EntryMode, &str, u64) + Send + Sync>;

struct SwitchingGuard<'a>(&'a AtomicU8);
impl<'a> SwitchingGuard<'a> {
    fn enter(slot: &'a AtomicU8, target: EntryMode) -> Self {
        let code = match target {
            EntryMode::Cold => 1,
            EntryMode::Hot => 2,
        };
        slot.store(code, Ordering::Release);
        Self(slot)
    }
}
impl Drop for SwitchingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(0, Ordering::Release);
    }
}

/// Core entry junction controller with decoupled control policy (`Auto` / `ManualCold` /
/// `ManualHot`) and physical junction state (`Cold` / `Hot`).
pub struct EntryController {
    entry_path: PathBuf,
    cold_store: PathBuf,
    sync_root: PathBuf,
    cfg: RwLock<EntrySection>,
    ignore_matcher: RwLock<Arc<IgnoreExeMatcher>>,
    mode: AtomicU8,
    policy_atomic: AtomicU8,
    switching_to: AtomicU8,
    retreat_state: AtomicU8,
    retreat_meta: Mutex<UpdateRetreatMeta>,
    auto_passthrough: Arc<AutoPassthroughManager>,
    dirty_blocked: AtomicBool,
    active_pid_blocked: AtomicBool,
    needs_startup_reconcile: AtomicBool,
    cold_changes_pending: AtomicBool,
    deferred_cold: Mutex<DeferredColdChanges>,
    last_watcher_overflows: AtomicU64,
    switch_seq: AtomicU64,
    defer_cold_watcher: Arc<AtomicBool>,
    arb: Mutex<EntryArbState>,
    transition_lock: Mutex<()>,
    dirty_tracker: Arc<DirtyTracker>,
    fetch_engine: Arc<FetchEngine>,
    metrics: Arc<RuntimeMetrics>,
    wb_flush: Option<WritebackFlushHandle>,
    usn_state_file: Option<PathBuf>,
    auto_hot_count: AtomicU64,
    manual_hot_count: AtomicU64,
    auto_cold_count: AtomicU64,
    manual_cold_count: AtomicU64,
    dirty_block_count: AtomicU64,
    ignored_exe_hits: AtomicU64,
    usn_checked_count: AtomicU64,
    usn_fast_skip_count: AtomicU64,
    usn_incremental_count: AtomicU64,
    cold_incremental_count: AtomicU64,
    last_switch_ms: AtomicU64,
    ping_pong_60s_count: AtomicU64,
    recent_transitions: Mutex<std::collections::VecDeque<(Instant, EntryMode, EntryMode)>>,
    last_trigger: Mutex<Option<String>>,
    last_switch_error: Mutex<Option<String>>,
    blocked_items: Mutex<Vec<String>>,
    on_transition: Mutex<Option<EntryTransitionCallback>>,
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
        Self::new_with_auto_passthrough_file(
            entry_path,
            cold_store,
            sync_root,
            entry_cfg,
            dirty_tracker,
            fetch_engine,
            metrics,
            wb_flush,
            usn_state_file,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_auto_passthrough_file(
        entry_path: PathBuf,
        cold_store: PathBuf,
        sync_root: PathBuf,
        entry_cfg: EntrySection,
        dirty_tracker: Arc<DirtyTracker>,
        fetch_engine: Arc<FetchEngine>,
        metrics: Arc<RuntimeMetrics>,
        wb_flush: Option<WritebackFlushHandle>,
        usn_state_file: Option<PathBuf>,
        auto_passthrough_file: Option<PathBuf>,
    ) -> Arc<Self> {
        let initial_mode = EntryMode::parse(&entry_cfg.default_mode).unwrap_or(EntryMode::Cold);
        let ignore_matcher = Arc::new(IgnoreExeMatcher::compile(&entry_cfg.ignore_exes));
        let auto_passthrough = Arc::new(AutoPassthroughManager::new(
            entry_cfg.auto_passthrough_threshold_mb,
            auto_passthrough_file,
        ));
        let defer = Arc::new(AtomicBool::new(initial_mode == EntryMode::Cold));
        let init_ov = dirty_tracker.watcher_overflows.load(Ordering::Acquire);
        Arc::new(Self {
            entry_path,
            cold_store,
            sync_root,
            cfg: RwLock::new(entry_cfg),
            ignore_matcher: RwLock::new(ignore_matcher),
            mode: AtomicU8::new(initial_mode as u8),
            policy_atomic: AtomicU8::new(EntryControlPolicy::Auto as u8),
            switching_to: AtomicU8::new(0),
            retreat_state: AtomicU8::new(UpdateRetreatState::None as u8),
            retreat_meta: Mutex::new(UpdateRetreatMeta::default()),
            auto_passthrough,
            dirty_blocked: AtomicBool::new(false),
            active_pid_blocked: AtomicBool::new(false),
            needs_startup_reconcile: AtomicBool::new(initial_mode == EntryMode::Cold),
            cold_changes_pending: AtomicBool::new(false),
            deferred_cold: Mutex::new(DeferredColdChanges::default()),
            last_watcher_overflows: AtomicU64::new(init_ov),
            switch_seq: AtomicU64::new(0),
            defer_cold_watcher: defer,
            arb: Mutex::new(EntryArbState {
                policy: EntryControlPolicy::Auto,
                active_pids: HashSet::new(),
                last_all_exited: None,
                epoch: 0,
            }),
            transition_lock: Mutex::new(()),
            dirty_tracker,
            fetch_engine,
            metrics,
            wb_flush,
            usn_state_file,
            auto_hot_count: AtomicU64::new(0),
            manual_hot_count: AtomicU64::new(0),
            auto_cold_count: AtomicU64::new(0),
            manual_cold_count: AtomicU64::new(0),
            dirty_block_count: AtomicU64::new(0),
            ignored_exe_hits: AtomicU64::new(0),
            usn_checked_count: AtomicU64::new(0),
            usn_fast_skip_count: AtomicU64::new(0),
            usn_incremental_count: AtomicU64::new(0),
            cold_incremental_count: AtomicU64::new(0),
            last_switch_ms: AtomicU64::new(0),
            ping_pong_60s_count: AtomicU64::new(0),
            recent_transitions: Mutex::new(std::collections::VecDeque::new()),
            last_trigger: Mutex::new(None),
            last_switch_error: Mutex::new(None),
            blocked_items: Mutex::new(Vec::new()),
            on_transition: Mutex::new(None),
        })
    }

    pub fn set_transition_callback(&self, cb: EntryTransitionCallback) {
        *self.on_transition.lock().unwrap_or_else(|e| e.into_inner()) = Some(cb);
    }

    pub fn telemetry_snapshot(&self) -> EntryTelemetrySnapshot {
        EntryTelemetrySnapshot {
            auto_hot_count: self.auto_hot_count.load(Ordering::Relaxed),
            manual_hot_count: self.manual_hot_count.load(Ordering::Relaxed),
            auto_cold_count: self.auto_cold_count.load(Ordering::Relaxed),
            manual_cold_count: self.manual_cold_count.load(Ordering::Relaxed),
            dirty_block_count: self.dirty_block_count.load(Ordering::Relaxed),
            ignored_exe_hits: self.ignored_exe_hits.load(Ordering::Relaxed),
            usn_checked_count: self.usn_checked_count.load(Ordering::Relaxed),
            usn_fast_skip_count: self.usn_fast_skip_count.load(Ordering::Relaxed),
            usn_incremental_count: self.usn_incremental_count.load(Ordering::Relaxed),
            cold_incremental_count: self.cold_incremental_count.load(Ordering::Relaxed),
            last_switch_ms: self.last_switch_ms.load(Ordering::Relaxed),
            last_trigger: self
                .last_trigger
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        }
    }

    pub fn record_ignored_exe(&self, exe_name: &str) {
        self.ignored_exe_hits.fetch_add(1, Ordering::Relaxed);
        crate::tc_log_dedup!(
            crate::logging::LogLevel::Info,
            "ENTRY",
            &format!("ignored_exe:{}", exe_name.to_ascii_lowercase()),
            "ignored in-directory exe by ignore_exes: {}",
            exe_name
        );
    }

    pub fn ping_pong_60s_count(&self) -> u64 {
        self.ping_pong_60s_count.load(Ordering::Relaxed)
    }

    fn record_transition(&self, from: EntryMode, to: EntryMode, trigger: &str, elapsed_ms: u64) {
        self.last_switch_ms.store(elapsed_ms, Ordering::Relaxed);
        *self.last_trigger.lock().unwrap_or_else(|e| e.into_inner()) = Some(trigger.to_string());
        // Read-only telemetry probe 3: detect Hot <-> Cold round-trips within 60 seconds.
        if from != to {
            let now = Instant::now();
            let window = Duration::from_secs(60);
            let (is_ping_pong, in_window) = {
                let mut hist = self
                    .recent_transitions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                while let Some(&(ts, _, _)) = hist.front() {
                    if now.duration_since(ts) > window {
                        hist.pop_front();
                    } else {
                        break;
                    }
                }
                let reversed = hist
                    .iter()
                    .any(|&(_, prev_from, prev_to)| prev_from == to && prev_to == from);
                hist.push_back((now, from, to));
                (reversed, hist.len())
            };
            if is_ping_pong {
                let total = self.ping_pong_60s_count.fetch_add(1, Ordering::Relaxed) + 1;
                crate::logging::record_event(
                    "probe_mode_ping_pong_60s",
                    serde_json::json!({
                        "from": from.as_str(),
                        "to": to.as_str(),
                        "trigger": trigger,
                        "transitions_in_60s": in_window,
                        "total_ping_pong": total,
                    }),
                );
                crate::tc_info!(
                    "PROBE",
                    "60s mode ping-pong observed: {} -> {} (trigger={}, switches_in_60s={}, total={})",
                    from.as_str(),
                    to.as_str(),
                    trigger,
                    in_window,
                    total
                );
            }
        }
        crate::logging::record_event(
            "entry_switch",
            serde_json::json!({
                "from": from.as_str(),
                "to": to.as_str(),
                "trigger": trigger,
                "elapsed_ms": elapsed_ms,
                "policy": self.policy().as_str(),
            }),
        );
        let cb = self
            .on_transition
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(f) = cb {
            f(from, to, trigger, elapsed_ms);
        }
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

    pub fn dirty_tracker(&self) -> &Arc<DirtyTracker> {
        &self.dirty_tracker
    }

    pub fn mode(&self) -> EntryMode {
        EntryMode::from_u8(self.mode.load(Ordering::Acquire))
    }

    pub fn policy(&self) -> EntryControlPolicy {
        EntryControlPolicy::from_u8(self.policy_atomic.load(Ordering::Acquire))
    }

    pub fn smart_auto_hot(&self) -> bool {
        self.config_snapshot().smart_auto_hot
    }

    pub fn update_retreat_state(&self) -> UpdateRetreatState {
        UpdateRetreatState::from_u8(self.retreat_state.load(Ordering::Acquire))
    }

    pub fn auto_passthrough(&self) -> &Arc<AutoPassthroughManager> {
        &self.auto_passthrough
    }

    pub fn auto_passthrough_dirs(&self) -> Vec<String> {
        self.auto_passthrough.active_dirs()
    }

    fn clear_update_retreat_state(&self) {
        self.retreat_state
            .store(UpdateRetreatState::None as u8, Ordering::Release);
        let mut rm = self.retreat_meta.lock().unwrap_or_else(|e| e.into_inner());
        rm.last_cold_write_at = None;
    }

    /// Returns `"to_hot"`, `"to_cold"`, or `""` while a physical transition (reconcile/flush) is in flight.
    pub fn switching_state(&self) -> &'static str {
        match self.switching_to.load(Ordering::Acquire) {
            1 => "to_cold",
            2 => "to_hot",
            _ => "",
        }
    }

    pub fn dirty_blocked(&self) -> bool {
        self.dirty_blocked.load(Ordering::Acquire)
    }

    pub fn active_pid_blocked(&self) -> bool {
        self.active_pid_blocked.load(Ordering::Acquire)
    }

    pub fn switch_seq(&self) -> u64 {
        self.switch_seq.load(Ordering::Acquire)
    }

    pub fn last_switch_error(&self) -> Option<String> {
        self.last_switch_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn blocked_items(&self) -> Vec<String> {
        self.blocked_items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn clear_switch_block_state(&self) {
        self.dirty_blocked.store(false, Ordering::Release);
        self.active_pid_blocked.store(false, Ordering::Release);
        *self
            .last_switch_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.blocked_items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn record_switch_block_state(
        &self,
        err: String,
        items: Vec<String>,
        dirty_blocked: bool,
        active_blocked: bool,
    ) {
        self.dirty_blocked.store(dirty_blocked, Ordering::Release);
        self.active_pid_blocked
            .store(active_blocked, Ordering::Release);
        *self
            .last_switch_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(err);
        *self.blocked_items.lock().unwrap_or_else(|e| e.into_inner()) = items;
    }

    fn bump_switch_seq(&self) {
        self.switch_seq.fetch_add(1, Ordering::AcqRel);
    }

    fn sample_active_exes(&self, pids: &[u32], limit: usize) -> Vec<String> {
        let mut out = Vec::with_capacity(limit.min(pids.len()));
        for &pid in pids.iter().take(limit) {
            let label = query_process_exe_path(pid)
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_else(|| format!("PID {}", pid));
            out.push(format!("{} (PID {})", label, pid));
        }
        out
    }

    /// Detect external junction tampering/drift before executing a switch and reconcile
    /// in-memory `mode` to match the real NTFS junction target on disk.
    fn sync_physical_mode_locked(&self) {
        let Ok(Some(target)) = get_junction_target(&self.entry_path) else {
            return;
        };
        let norm_tgt = normalize_win_path(&target);
        let norm_hot = normalize_win_path(&self.sync_root);
        let norm_cold = normalize_win_path(&self.cold_store);
        let mem_mode = self.mode();
        if norm_tgt == norm_cold && mem_mode != EntryMode::Cold {
            crate::tc_warn!(
                "ENTRY",
                "detected external junction drift: {} physically points to Cold ({}) while memory was Hot; syncing state",
                self.entry_path.display(),
                target.display()
            );
            self.mode.store(EntryMode::Cold as u8, Ordering::Release);
            self.defer_cold_watcher.store(true, Ordering::Release);
            self.mark_cold_activity();
        } else if norm_tgt == norm_hot && mem_mode != EntryMode::Hot {
            crate::tc_warn!(
                "ENTRY",
                "detected external junction drift: {} physically points to Hot ({}) while memory was Cold; syncing state",
                self.entry_path.display(),
                target.display()
            );
            self.mode.store(EntryMode::Hot as u8, Ordering::Release);
            self.defer_cold_watcher.store(false, Ordering::Release);
        }
    }

    /// If `ReadDirectoryChangesW` experienced buffer overflows while in Hot mode,
    /// run a fallback placeholder scan before `Hot -> Cold` so no `NOT_IN_SYNC` file
    /// is ever left behind on SSD.
    fn ensure_overflow_dirty_scan_locked(&self) {
        let cur_ov = self.dirty_tracker.watcher_overflows.load(Ordering::Acquire);
        let prev_ov = self.last_watcher_overflows.load(Ordering::Acquire);
        if cur_ov > prev_ov {
            crate::tc_warn!(
                "ENTRY",
                "watcher overflow detected ({} -> {}); running fallback dirty placeholder scan before Hot -> Cold",
                prev_ov,
                cur_ov
            );
            let found =
                crate::writeback::scan_dirty_placeholders(&self.sync_root, &self.dirty_tracker);
            if found > 0 {
                crate::tc_info!(
                    "ENTRY",
                    "fallback dirty scan recovered {} pending dirty file(s) before Hot -> Cold",
                    found
                );
            }
            self.last_watcher_overflows.store(cur_ov, Ordering::Release);
        }
    }

    pub fn active_pid_count(&self) -> usize {
        self.arb
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_pids
            .len()
    }

    /// Remaining seconds before auto-return `Hot -> Cold`, when currently counting down in `Auto` policy.
    pub fn cooldown_remaining_secs(&self) -> Option<u64> {
        if self.policy() != EntryControlPolicy::Auto || self.mode() != EntryMode::Hot {
            return None;
        }
        let cfg = self.config_snapshot();
        let default_mode = EntryMode::parse(&cfg.default_mode).unwrap_or(EntryMode::Cold);
        if default_mode == EntryMode::Hot || cfg.auto_cold_delay_secs == 0 {
            return None;
        }
        let st = self.arb.lock().unwrap_or_else(|e| e.into_inner());
        if st.policy != EntryControlPolicy::Auto || !st.active_pids.is_empty() {
            return None;
        }
        let t0 = st.last_all_exited?;
        let elapsed = t0.elapsed().as_secs();
        Some(cfg.auto_cold_delay_secs.saturating_sub(elapsed))
    }

    pub fn defer_cold_watcher_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.defer_cold_watcher)
    }

    /// Mark coarse Cold-mode activity requiring full reconciliation on next alignment.
    pub fn mark_cold_activity(&self) {
        {
            let mut dc = self.deferred_cold.lock().unwrap_or_else(|e| e.into_inner());
            dc.need_full_reconcile = true;
            dc.paths.clear();
            dc.last_event_at = Some(Instant::now());
        }
        self.cold_changes_pending.store(true, Ordering::Release);
    }

    /// Record exact Cold-mode `ReadDirectoryChangesW` events `(rel_path, is_structural)` into
    /// the bounded incremental queue (0 B SSD writes during Cold mode). Falls back cleanly to
    /// `need_full_reconcile = true` on overflow or if the cap is exceeded.
    pub fn record_cold_events(&self, events: Vec<(String, bool)>, overflowed: bool) {
        if !overflowed && events.is_empty() {
            return;
        }
        let now = Instant::now();
        {
            let mut dc = self.deferred_cold.lock().unwrap_or_else(|e| e.into_inner());
            dc.last_event_at = Some(now);
            if overflowed || dc.need_full_reconcile {
                dc.need_full_reconcile = true;
                dc.paths.clear();
            } else {
                for (rel, is_structural) in events {
                    let trimmed = rel.trim_matches(['\\', '/']).replace('/', "\\");
                    if trimmed.is_empty() || trimmed.ends_with(".tidecache.tmp") {
                        continue;
                    }
                    let key = trimmed.to_ascii_lowercase();
                    if let Some(entry) = dc.paths.get_mut(&key) {
                        entry.0 = trimmed;
                        entry.1 |= is_structural;
                    } else if dc.paths.len() >= MAX_DEFERRED_COLD_PATHS {
                        dc.need_full_reconcile = true;
                        dc.paths.clear();
                        break;
                    } else {
                        dc.paths.insert(key, (trimmed, is_structural));
                    }
                }
            }
        }
        if matches!(
            self.update_retreat_state(),
            UpdateRetreatState::ColdUpdating | UpdateRetreatState::ReturningHot
        ) {
            let mut rm = self.retreat_meta.lock().unwrap_or_else(|e| e.into_inner());
            rm.last_cold_write_at = Some(now);
            rm.cold_write_seq = rm.cold_write_seq.wrapping_add(1);
        }
        self.cold_changes_pending.store(true, Ordering::Release);
    }

    /// Returns `true` when Cold mode has pending startup or idle-settled changes that should
    /// be pre-reconciled in the background so the next `Cold -> Hot` switch is instant (0 ms).
    pub fn should_background_pre_reconcile(&self) -> bool {
        if self.mode() != EntryMode::Cold {
            return false;
        }
        if self.needs_startup_reconcile.load(Ordering::Acquire) {
            return true;
        }
        if !self.cold_changes_pending.load(Ordering::Acquire) {
            return false;
        }
        let dc = self.deferred_cold.lock().unwrap_or_else(|e| e.into_inner());
        if !dc.need_full_reconcile && dc.paths.is_empty() {
            return false;
        }
        match dc.last_event_at {
            None => true,
            Some(t) => t.elapsed() >= IDLE_PRE_RECONCILE_DEBOUNCE,
        }
    }

    /// Run startup/idle background pre-reconcile while staying in Cold mode.
    /// Uses non-blocking `try_lock` so foreground manual/auto switches are never stalled.
    pub fn try_background_pre_reconcile(&self) -> Result<bool> {
        if !self.should_background_pre_reconcile() {
            return Ok(false);
        }
        let Ok(_guard) = self.transition_lock.try_lock() else {
            return Ok(false);
        };
        if !self.should_background_pre_reconcile() {
            return Ok(false);
        }
        let cfg = self.config_snapshot();
        let t0 = Instant::now();
        let has_skipped_errors = self.run_alignment_reconcile_locked(&cfg)?;
        self.needs_startup_reconcile.store(false, Ordering::Release);
        let still_pending = has_skipped_errors || {
            let dc = self.deferred_cold.lock().unwrap_or_else(|e| e.into_inner());
            dc.need_full_reconcile || !dc.paths.is_empty()
        };
        self.cold_changes_pending
            .store(still_pending, Ordering::Release);
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        crate::tc_info!(
            "ENTRY",
            "background pre-reconcile completed in {} ms (cold mode active; skipped_errors={})",
            elapsed_ms,
            has_skipped_errors
        );
        Ok(true)
    }

    pub fn config_snapshot(&self) -> EntrySection {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn update_config(&self, new_cfg: EntrySection) {
        let passthrough = new_cfg.passthrough_dirs.clone();
        let ap_threshold = new_cfg.auto_passthrough_threshold_mb;
        let new_matcher = Arc::new(IgnoreExeMatcher::compile(&new_cfg.ignore_exes));
        *self.cfg.write().unwrap_or_else(|e| e.into_inner()) = new_cfg;
        *self
            .ignore_matcher
            .write()
            .unwrap_or_else(|e| e.into_inner()) = new_matcher;
        self.auto_passthrough.set_threshold_mb(ap_threshold);
        let mut combined = passthrough;
        combined.extend(self.auto_passthrough.active_dirs());
        if !combined.is_empty() {
            let _ = ensure_passthrough_junctions(&self.cold_store, &self.sync_root, &combined);
        }
    }

    /// Returns `true` if `exe_path` resides under `entry_path`, `cold_store`, or `sync_root`.
    /// Note: Windows `QueryFullProcessImageNameW` resolves NTFS junctions to their physical target,
    /// so processes launched through `entry_path` resolve to `cold_store` in Cold mode and to
    /// `sync_root` in Hot mode (including during an in-flight `Hot -> Cold` flush window).
    pub fn is_managed_exe_path(&self, exe_path: &Path) -> bool {
        is_path_inside(exe_path, &self.entry_path)
            || is_path_inside(exe_path, &self.cold_store)
            || is_path_inside(exe_path, &self.sync_root)
    }

    pub fn is_direct_sync_root_path(&self, exe_path: &Path) -> bool {
        is_path_inside(exe_path, &self.sync_root)
    }

    pub fn is_ignored_exe(&self, exe_path: &Path) -> bool {
        let matcher = self
            .ignore_matcher
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        matcher.is_match(
            exe_path,
            &[&self.entry_path, &self.cold_store, &self.sync_root],
        )
    }

    /// One-shot startup scan of already-running processes under `entry_path`, `cold_store`,
    /// or `sync_root`, filtering out `ignore_exes`. Takes ~1-3 ms with zero ongoing CPU cost.
    pub fn scan_existing_managed_pids(&self) -> Vec<(u32, PathBuf)> {
        let self_pid = std::process::id();
        let mut found = Vec::new();
        for pid in enumerate_all_pids() {
            if pid == 0 || pid == self_pid {
                continue;
            }
            let Some(exe_path) = query_process_exe_path(pid) else {
                continue;
            };
            if !self.is_managed_exe_path(&exe_path) {
                continue;
            }
            if self.is_ignored_exe(&exe_path) {
                let exe_name = exe_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| exe_path.display().to_string());
                self.record_ignored_exe(&exe_name);
                continue;
            }
            found.push((pid, exe_path));
        }
        found
    }

    /// Initialize `entry_path` on engine startup, always resetting control policy to `Auto`
    /// (following config `default_mode`) and performing crash/reboot self-healing if
    /// `entry_path` was left pointing to `sync_root` while `default_mode == "cold"`.
    pub fn init_on_startup(&self) -> Result<()> {
        validate_entry_paths(&self.entry_path, &self.cold_store, &self.sync_root)?;
        let _guard = self.transition_lock.lock().unwrap_or_else(|e| e.into_inner());
        let existing_managed = self.scan_existing_managed_pids();
        {
            let mut st = self.arb.lock().unwrap_or_else(|e| e.into_inner());
            st.policy = EntryControlPolicy::Auto;
            for &(pid, _) in &existing_managed {
                st.active_pids.insert(pid);
            }
            st.last_all_exited = None;
            st.epoch = st.epoch.wrapping_add(1);
        }
        self.policy_atomic
            .store(EntryControlPolicy::Auto as u8, Ordering::Release);
        self.last_watcher_overflows.store(
            self.dirty_tracker.watcher_overflows.load(Ordering::Acquire),
            Ordering::Release,
        );
        self.clear_switch_block_state();

        let cfg = self.config_snapshot();
        let default_mode = EntryMode::parse(&cfg.default_mode).unwrap_or(EntryMode::Cold);
        self.clear_update_retreat_state();
        self.dirty_tracker.reset_hot_write_window();

        // Ensure manual + auto passthrough_dirs junctions inside sync_root first.
        let mut all_passthrough = cfg.passthrough_dirs.clone();
        all_passthrough.extend(self.auto_passthrough.active_dirs());
        if !all_passthrough.is_empty() {
            let count = ensure_passthrough_junctions(
                &self.cold_store,
                &self.sync_root,
                &all_passthrough,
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
            if !existing_managed.is_empty() {
                let sample: Vec<String> = existing_managed
                    .iter()
                    .take(5)
                    .map(|(pid, p)| {
                        let name = p
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| p.display().to_string());
                        format!("{} (PID {})", name, pid)
                    })
                    .collect();
                self.mode.store(EntryMode::Hot as u8, Ordering::Release);
                self.defer_cold_watcher.store(false, Ordering::Release);
                self.needs_startup_reconcile.store(false, Ordering::Release);
                self.cold_changes_pending.store(false, Ordering::Release);
                crate::tc_info!(
                    "ENTRY",
                    "startup detected {} running managed process(es) in Hot mode ({:?}); keeping Hot",
                    existing_managed.len(),
                    sample
                );
                return Ok(());
            }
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
                    "initialized in Auto/Cold mode: {} -> {}",
                    self.entry_path.display(),
                    self.cold_store.display()
                );
            }
            EntryMode::Hot => {
                self.run_alignment_reconcile_locked(&cfg)?;
                set_junction_target(&self.entry_path, &self.sync_root)?;
                self.mode.store(EntryMode::Hot as u8, Ordering::Release);
                self.defer_cold_watcher.store(false, Ordering::Release);
                self.needs_startup_reconcile.store(false, Ordering::Release);
                self.cold_changes_pending.store(false, Ordering::Release);
                crate::tc_info!(
                    "ENTRY",
                    "initialized in Auto/Hot mode: {} -> {}",
                    self.entry_path.display(),
                    self.sync_root.display()
                );
            }
        }
        Ok(())
    }

    /// Replay a list of relative paths incrementally via `reconcile_single_path_with_dir_walk`.
    fn replay_incremental_paths_locked(
        &self,
        mut paths: Vec<(String, bool)>,
        source_label: &str,
    ) -> ReconcileStats {
        // Sort shorter paths first so parent directories are created before child files.
        paths.sort_by(|a, b| a.0.len().cmp(&b.0.len()).then_with(|| a.0.cmp(&b.0)));
        let fe = Arc::clone(&self.fetch_engine);
        let inv_fn = |rel: Option<&str>| match rel {
            Some(p) => fe.invalidate_path(p),
            None => fe.invalidate_all(),
        };
        let mut agg = ReconcileStats::default();
        let total_paths = paths.len();
        for (rel, allow_dir_walk) in paths {
            let st = reconcile_single_path_with_dir_walk(
                &self.cold_store,
                &self.sync_root,
                &rel,
                Some(&self.dirty_tracker),
                Some(&inv_fn),
                allow_dir_walk,
            );
            agg.merge_from(&st);
        }
        self.metrics
            .set_last_reconcile(ReconcileSummary::from_stats(&agg));
        if agg.errors_skipped == 0 {
            self.metrics.record_cold_io_ok();
        } else {
            crate::tc_warn!(
                "ENTRY",
                "{} incremental alignment ({} paths) finished with {} skipped error(s); will run full reconcile next",
                source_label,
                total_paths,
                agg.errors_skipped
            );
        }
        crate::tc_info!(
            "ENTRY",
            "{} incremental alignment ({} paths): dirs={} added={} updated={} deleted={} conflicts={}",
            source_label,
            total_paths,
            agg.dirs_added,
            agg.files_added,
            agg.files_updated,
            agg.files_deleted,
            agg.conflicts_preserved
        );
        agg
    }

    /// Run pre-Hot alignment reconcile (or background pre-reconcile). Returns `Ok(has_skipped_errors)`:
    /// - `Err(e)` if cold_store could not be reconciled at all (caller MUST abort `Cold -> Hot`
    ///   and keep `needs_startup_reconcile` / `cold_changes_pending` set).
    /// - `Ok(true)` if reconcile finished with partial skipped errors (caller may proceed,
    ///   but keeps `cold_changes_pending = true` so next switch retries).
    fn run_alignment_reconcile_locked(&self, cfg: &EntrySection) -> Result<bool> {
        // Pre-flight liveness check: if cold_store root itself is offline/unreadable,
        // abort Cold -> Hot immediately instead of entering a stale Hot view.
        if let Err(e) = fs::read_dir(&self.cold_store) {
            let os_code = e.raw_os_error();
            let msg = format!(
                "cold_store {} is unreachable before Cold -> Hot: {}",
                self.cold_store.display(),
                e
            );
            self.metrics.record_cold_io_err(os_code, msg.clone());
            crate::tc_warn!("ENTRY", "{}", msg);
            bail!("{}", msg);
        }

        let need_startup = self.needs_startup_reconcile.load(Ordering::Acquire);
        let (need_full, deferred_paths) = {
            let mut dc = self.deferred_cold.lock().unwrap_or_else(|e| e.into_inner());
            let full = dc.need_full_reconcile;
            let paths: Vec<(String, bool)> = dc.paths.drain().map(|(_, v)| v).collect();
            dc.need_full_reconcile = false;
            dc.last_event_at = None;
            (full, paths)
        };

        // Fast path 1: Running Cold-mode incremental path queue (no startup/overflow full walk).
        if !need_startup && !need_full {
            if deferred_paths.is_empty() {
                return Ok(false);
            }
            let agg = self.replay_incremental_paths_locked(deferred_paths, "cold-watcher");
            self.cold_incremental_count.fetch_add(1, Ordering::Relaxed);
            if agg.errors_skipped > 0 {
                let mut dc = self.deferred_cold.lock().unwrap_or_else(|e| e.into_inner());
                dc.need_full_reconcile = true;
                return Ok(true);
            }
            if cfg.use_usn_sync {
                if let Some(ref usn_path) = self.usn_state_file {
                    snapshot_usn_cursor(&self.cold_store, usn_path);
                }
            }
            return Ok(false);
        }

        // Fast path 2: Elevated NTFS USN Journal check & incremental offline replay.
        let mut cursor_to_save: Option<UsnCursor> = None;
        if cfg.use_usn_sync {
            if let Some(ref usn_path) = self.usn_state_file {
                match query_usn_journal_changes(&self.cold_store, usn_path) {
                    UsnReplayPlan::Unavailable => {}
                    UsnReplayPlan::NoChanges(cur) => {
                        self.usn_checked_count.fetch_add(1, Ordering::Relaxed);
                        self.usn_fast_skip_count.fetch_add(1, Ordering::Relaxed);
                        save_usn_cursor(usn_path, cur);
                        crate::tc_info!(
                            "ENTRY",
                            "USN Journal confirmed 0 cold_store changes; skipped reconcile"
                        );
                        return Ok(false);
                    }
                    UsnReplayPlan::Incremental { cursor, paths } => {
                        self.usn_checked_count.fetch_add(1, Ordering::Relaxed);
                        self.usn_incremental_count.fetch_add(1, Ordering::Relaxed);
                        let agg = self.replay_incremental_paths_locked(paths, "usn-journal");
                        if agg.errors_skipped > 0 {
                            let mut dc =
                                self.deferred_cold.lock().unwrap_or_else(|e| e.into_inner());
                            dc.need_full_reconcile = true;
                            return Ok(true);
                        }
                        save_usn_cursor(usn_path, cursor);
                        return Ok(false);
                    }
                    UsnReplayPlan::FallbackFull(cur) => {
                        self.usn_checked_count.fetch_add(1, Ordering::Relaxed);
                        cursor_to_save = Some(cur);
                    }
                }
            }
        }

        // Fallback: Paired single-pass full reconcile.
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
                    if let (Some(cur), Some(ref usn_path)) =
                        (cursor_to_save, &self.usn_state_file)
                    {
                        save_usn_cursor(usn_path, cur);
                    }
                } else {
                    let mut dc = self.deferred_cold.lock().unwrap_or_else(|e| e.into_inner());
                    dc.need_full_reconcile = true;
                    crate::tc_warn!(
                        "ENTRY",
                        "pre-Hot alignment finished with {} skipped error(s); will re-check on next switch",
                        st.errors_skipped
                    );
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
                Ok(st.errors_skipped > 0)
            }
            Err(e) => {
                let mut dc = self.deferred_cold.lock().unwrap_or_else(|e| e.into_inner());
                dc.need_full_reconcile = true;
                crate::tc_warn!(
                    "ENTRY",
                    "pre-Hot alignment reconcile failed (aborting Cold -> Hot): {:#}",
                    e
                );
                Err(e).context("pre-Hot alignment reconcile failed")
            }
        }
    }

    /// Perform the physical `Cold -> Hot` flip while `transition_lock` is already held.
    fn flip_to_hot_locked(&self, cfg: &EntrySection) -> Result<()> {
        let _sw = SwitchingGuard::enter(&self.switching_to, EntryMode::Hot);
        let need_align = self.needs_startup_reconcile.load(Ordering::Acquire)
            || self.cold_changes_pending.load(Ordering::Acquire);
        if need_align {
            crate::tc_info!(
                "ENTRY",
                "switching Cold -> Hot: running pre-Hot alignment reconcile..."
            );
            let has_skipped_errors = self.run_alignment_reconcile_locked(cfg)?;
            self.needs_startup_reconcile.store(false, Ordering::Release);
            self.cold_changes_pending
                .store(has_skipped_errors, Ordering::Release);
        }
        set_junction_target(&self.entry_path, &self.sync_root)?;
        self.defer_cold_watcher.store(false, Ordering::Release);
        self.mode.store(EntryMode::Hot as u8, Ordering::Release);
        self.last_watcher_overflows.store(
            self.dirty_tracker.watcher_overflows.load(Ordering::Acquire),
            Ordering::Release,
        );
        self.clear_switch_block_state();
        Ok(())
    }

    /// On clean engine shutdown (after writeback has already drained), return `entry_path`
    /// to `cold_store` when `default_mode == Cold` and no dirty files remain, so the next
    /// startup boots instantaneously without triggering a full crash-recovery dirty scan.
    pub fn shutdown_return_to_cold_if_default(&self) {
        let _guard = self.transition_lock.lock().unwrap_or_else(|e| e.into_inner());
        let cfg = self.config_snapshot();
        let default_mode = EntryMode::parse(&cfg.default_mode).unwrap_or(EntryMode::Cold);
        if default_mode != EntryMode::Cold || self.mode() != EntryMode::Hot {
            return;
        }
        let pending = self.dirty_tracker.pending_len();
        if pending > 0 {
            crate::tc_warn!(
                "ENTRY",
                "shutdown kept Hot junction ({} dirty file(s) still pending)",
                pending
            );
            return;
        }
        if let Err(e) = self.flip_to_cold_locked() {
            crate::tc_warn!("ENTRY", "shutdown return-to-Cold failed: {:#}", e);
        } else {
            self.apply_pending_auto_passthrough_locked();
            crate::tc_info!(
                "ENTRY",
                "clean shutdown returned junction to Cold: {} -> {}",
                self.entry_path.display(),
                self.cold_store.display()
            );
        }
    }

    /// Safely promote queued auto-passthrough candidates into NTFS Junctions inside `sync_root`.
    /// Must be called while `transition_lock` is held and after `Hot -> Cold` dirty drain succeeded.
    fn apply_pending_auto_passthrough_locked(&self) {
        let pending = self
            .auto_passthrough
            .take_eligible_pending(&self.cold_store, &self.sync_root);
        for rel in pending {
            match ensure_passthrough_junctions(
                &self.cold_store,
                &self.sync_root,
                std::slice::from_ref(&rel),
            ) {
                Ok(n) if n > 0 => {
                    self.auto_passthrough.mark_promoted(&rel);
                    crate::tc_info!(
                        "ENTRY",
                        "auto-passthrough activated on idle Cold flip: {}",
                        rel
                    );
                }
                Ok(_) => {}
                Err(e) => {
                    crate::tc_warn!(
                        "ENTRY",
                        "auto-passthrough activation deferred for {}: {:#}",
                        rel,
                        e
                    );
                }
            }
        }
    }

    /// One-click user revocation of an auto-passthrough directory: removes it from active list,
    /// records it in `excluded` so it will never be auto-added again, and safely removes the
    /// NTFS Junction shell inside `sync_root` (without touching any files in `cold_store`).
    pub fn remove_auto_passthrough(&self, rel_dir: &str) -> Result<bool> {
        let clean = clean_rel_dir(rel_dir);
        if clean.is_empty() {
            return Ok(false);
        }
        let _guard = self.transition_lock.lock().unwrap_or_else(|e| e.into_inner());
        let changed = self.auto_passthrough.remove_and_exclude(&clean);
        // Only remove the junction if no manual passthrough_dirs entry still covers it.
        let cfg = self.config_snapshot();
        let manual_resolved = resolve_passthrough_dirs(&self.cold_store, &cfg.passthrough_dirs);
        let still_manual = manual_resolved
            .iter()
            .any(|m| m.eq_ignore_ascii_case(&clean));
        if !still_manual {
            let sync_sub = self.sync_root.join(&clean);
            let cold_sub = self.cold_store.join(&clean);
            if let Ok(Some(target)) = get_junction_target(&sync_sub) {
                if normalize_win_path(&target) == normalize_win_path(&cold_sub) {
                    // `fs::remove_dir` on an NTFS Junction removes ONLY the reparse point shell,
                    // leaving all files inside `cold_store\<clean>` 100% intact.
                    if let Err(e) = fs::remove_dir(&sync_sub) {
                        crate::tc_warn!(
                            "ENTRY",
                            "failed to remove revoked auto-passthrough junction {}: {}",
                            sync_sub.display(),
                            e
                        );
                    } else {
                        if self.mode() == EntryMode::Hot {
                            let fe = Arc::clone(&self.fetch_engine);
                            let inv_fn = |rel: Option<&str>| match rel {
                                Some(p) => fe.invalidate_path(p),
                                None => fe.invalidate_all(),
                            };
                            let _ = reconcile_single_path_with_dir_walk(
                                &self.cold_store,
                                &self.sync_root,
                                &clean,
                                Some(&self.dirty_tracker),
                                Some(&inv_fn),
                                true,
                            );
                        } else {
                            self.record_cold_events(vec![(clean.clone(), true)], false);
                        }
                        crate::tc_info!(
                            "ENTRY",
                            "revoked auto-passthrough junction and excluded: {}",
                            clean
                        );
                    }
                }
            }
        }
        Ok(changed)
    }

    /// Prune exited PIDs and enforce the Active-Process Soft-Gate.
    /// Returns `Some(EntrySwitchOutcome::ActiveProcessBlocked { .. })` when any tracked
    /// process is still alive (recording block state, event, and warning log).
    fn check_active_process_gate_locked(
        &self,
        prev_policy: EntryControlPolicy,
        trigger: &str,
    ) -> Option<EntrySwitchOutcome> {
        let active_list: Vec<u32> = {
            let mut st = self.arb.lock().unwrap_or_else(|e| e.into_inner());
            st.active_pids.retain(|&pid| is_pid_alive(pid));
            let mut v: Vec<u32> = st.active_pids.iter().copied().collect();
            v.sort_unstable();
            v
        };
        if active_list.is_empty() {
            return None;
        }
        let sample_exes = self.sample_active_exes(&active_list, 5);
        let msg = format!(
            "active_process_blocked: {} active process(es): {}",
            active_list.len(),
            sample_exes.join(", ")
        );
        self.record_switch_block_state(msg, sample_exes.clone(), false, true);
        self.bump_switch_seq();
        crate::logging::record_event(
            "entry_active_pid_blocked",
            serde_json::json!({
                "trigger": trigger,
                "active_pids": active_list.len(),
                "sample_exes": &sample_exes,
            }),
        );
        crate::tc_warn!(
            "ENTRY",
            "{} blocked by {} active process(es): {:?}",
            trigger,
            active_list.len(),
            sample_exes
        );
        Some(EntrySwitchOutcome::ActiveProcessBlocked {
            active_pids: active_list.len(),
            sample_exes,
            policy: prev_policy,
        })
    }

    /// Perform the physical `Hot -> Cold` flip (after dirty drain) while `transition_lock` is held.
    fn flip_to_cold_locked(&self) -> Result<()> {
        self.defer_cold_watcher.store(true, Ordering::Release);
        set_junction_target(&self.entry_path, &self.cold_store)?;
        self.mode.store(EntryMode::Cold as u8, Ordering::Release);
        self.clear_switch_block_state();
        if self.config_snapshot().use_usn_sync
            && !self.needs_startup_reconcile.load(Ordering::Acquire)
            && !self.cold_changes_pending.load(Ordering::Acquire)
        {
            if let Some(ref usn_path) = self.usn_state_file {
                snapshot_usn_cursor(&self.cold_store, usn_path);
            }
        }
        Ok(())
    }

    /// Set the explicit control policy (`Auto`, `ManualCold`, or `ManualHot`).
    ///
    /// - Uses non-blocking `try_lock` on `transition_lock` so rapid repeated clicks return
    ///   `EntrySwitchOutcome::Busy` instead of queuing out-of-order flips.
    /// - Reconciles external NTFS junction drift before switching.
    /// - `ManualHot`: switches to `Hot` (if needed, aborting if pre-Hot alignment fails)
    ///   and disables automatic `Hot -> Cold`.
    /// - `ManualCold`: enforces both Active-Process Soft-Gate and Dirty-Drain Gate
    ///   (with `watcher_overflows` fallback scan) unless `force == true`, switches to `Cold`,
    ///   and disables automatic `Cold -> Hot`.
    /// - `Auto`: restores automatic management and immediately converges to `Hot` if any tracked
    ///   process is alive (or `default_mode == Hot`), or starts exit cooldown if idle in `Hot`.
    pub fn set_policy(
        &self,
        target_policy: EntryControlPolicy,
        force: bool,
    ) -> Result<EntrySwitchOutcome> {
        let _guard = match self.transition_lock.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                let sw = self.switching_state().to_string();
                crate::tc_info!(
                    "ENTRY",
                    "rejected concurrent set_policy({}) while switch is in progress (switching={})",
                    target_policy.as_str(),
                    sw
                );
                return Ok(EntrySwitchOutcome::Busy {
                    switching: sw,
                    mode: self.mode(),
                    policy: self.policy(),
                });
            }
        };
        self.sync_physical_mode_locked();
        let current_mode = self.mode();
        let prev_policy = self.policy();
        let cfg = self.config_snapshot();

        match target_policy {
            EntryControlPolicy::ManualHot => {
                self.clear_update_retreat_state();
                self.dirty_tracker.reset_hot_write_window();
                let mut mode_changed = false;
                let t0 = Instant::now();
                if current_mode != EntryMode::Hot {
                    if let Err(e) = self.flip_to_hot_locked(&cfg) {
                        let msg = format!("Cold -> Hot failed: {:#}", e);
                        self.record_switch_block_state(msg, Vec::new(), false, false);
                        self.bump_switch_seq();
                        return Err(e);
                    }
                    mode_changed = true;
                } else {
                    self.clear_switch_block_state();
                }
                {
                    let mut st = self.arb.lock().unwrap_or_else(|e| e.into_inner());
                    st.policy = EntryControlPolicy::ManualHot;
                    st.last_all_exited = None;
                    st.epoch = st.epoch.wrapping_add(1);
                }
                self.policy_atomic
                    .store(EntryControlPolicy::ManualHot as u8, Ordering::Release);
                self.bump_switch_seq();
                let changed = mode_changed || prev_policy != EntryControlPolicy::ManualHot;
                if mode_changed {
                    let elapsed_ms = t0.elapsed().as_millis() as u64;
                    self.manual_hot_count.fetch_add(1, Ordering::Relaxed);
                    self.record_transition(current_mode, EntryMode::Hot, "manual_hot", elapsed_ms);
                }
                if changed {
                    crate::tc_info!(
                        "ENTRY",
                        "policy -> manual_hot (mode=hot, elapsed_ms={}, {} -> {})",
                        t0.elapsed().as_millis(),
                        self.entry_path.display(),
                        self.sync_root.display()
                    );
                }
                Ok(EntrySwitchOutcome::Switched {
                    mode: EntryMode::Hot,
                    policy: EntryControlPolicy::ManualHot,
                    changed,
                })
            }
            EntryControlPolicy::ManualCold => {
                self.clear_update_retreat_state();
                self.dirty_tracker.reset_hot_write_window();
                let mut mode_changed = false;
                let t0 = Instant::now();
                if current_mode != EntryMode::Cold {
                    // Guard 1: Active-Process Soft-Gate (unless force == true).
                    if !force {
                        if let Some(blocked) =
                            self.check_active_process_gate_locked(prev_policy, "manual_cold")
                        {
                            return Ok(blocked);
                        }
                    }

                    let _sw = SwitchingGuard::enter(&self.switching_to, EntryMode::Cold);
                    crate::tc_info!(
                        "ENTRY",
                        "switching Hot -> Cold (manual_cold): draining dirty writes..."
                    );
                    // Guard 2: Fallback placeholder scan if watcher ever overflowed.
                    self.ensure_overflow_dirty_scan_locked();
                    if let Some(ref wb) = self.wb_flush {
                        wb.flush_now_sync(Duration::from_secs(10));
                    }
                    let pending = self.dirty_tracker.pending_len();
                    if pending > 0 && !force {
                        let sample_paths = self.dirty_tracker.sample_pending_paths(5);
                        let msg = format!(
                            "dirty_blocked: {} locked dirty file(s): {}",
                            pending,
                            sample_paths.join(", ")
                        );
                        self.record_switch_block_state(msg, sample_paths.clone(), true, false);
                        self.bump_switch_seq();
                        self.dirty_block_count.fetch_add(1, Ordering::Relaxed);
                        crate::logging::record_event(
                            "entry_dirty_blocked",
                            serde_json::json!({
                                "trigger": "manual_cold",
                                "dirty_pending": pending,
                                "sample_paths": &sample_paths,
                            }),
                        );
                        crate::tc_warn!(
                            "ENTRY",
                            "manual_cold blocked by {} pending/locked dirty file(s): {:?}",
                            pending,
                            sample_paths
                        );
                        return Ok(EntrySwitchOutcome::DirtyBlocked {
                            dirty_pending: pending,
                            policy: prev_policy,
                        });
                    }
                    // Guard 3: Post-flush TOCTOU re-check so a game launched during
                    // `wb.flush_now_sync` is never flipped to Cold underneath its feet.
                    if !force {
                        if let Some(blocked) = self.check_active_process_gate_locked(
                            prev_policy,
                            "manual_cold_post_flush",
                        ) {
                            return Ok(blocked);
                        }
                    }
                    if let Err(e) = self.flip_to_cold_locked() {
                        let msg = format!("Hot -> Cold failed: {:#}", e);
                        self.record_switch_block_state(msg, Vec::new(), false, false);
                        self.bump_switch_seq();
                        return Err(e);
                    }
                    self.apply_pending_auto_passthrough_locked();
                    mode_changed = true;
                } else {
                    self.clear_switch_block_state();
                }
                {
                    let mut st = self.arb.lock().unwrap_or_else(|e| e.into_inner());
                    st.policy = EntryControlPolicy::ManualCold;
                    st.last_all_exited = None;
                    st.epoch = st.epoch.wrapping_add(1);
                }
                self.policy_atomic
                    .store(EntryControlPolicy::ManualCold as u8, Ordering::Release);
                self.bump_switch_seq();
                let changed = mode_changed || prev_policy != EntryControlPolicy::ManualCold;
                if mode_changed {
                    let elapsed_ms = t0.elapsed().as_millis() as u64;
                    self.manual_cold_count.fetch_add(1, Ordering::Relaxed);
                    self.record_transition(
                        current_mode,
                        EntryMode::Cold,
                        if force { "manual_cold_force" } else { "manual_cold" },
                        elapsed_ms,
                    );
                }
                if changed {
                    crate::tc_info!(
                        "ENTRY",
                        "policy -> manual_cold (force={}, mode=cold, {} -> {})",
                        force,
                        self.entry_path.display(),
                        self.cold_store.display()
                    );
                }
                Ok(EntrySwitchOutcome::Switched {
                    mode: EntryMode::Cold,
                    policy: EntryControlPolicy::ManualCold,
                    changed,
                })
            }
            EntryControlPolicy::Auto => {
                self.clear_update_retreat_state();
                self.dirty_tracker.reset_hot_write_window();
                let default_mode =
                    EntryMode::parse(&cfg.default_mode).unwrap_or(EntryMode::Cold);
                let has_active = {
                    let mut st = self.arb.lock().unwrap_or_else(|e| e.into_inner());
                    st.active_pids.retain(|&pid| is_pid_alive(pid));
                    st.policy = EntryControlPolicy::Auto;
                    st.epoch = st.epoch.wrapping_add(1);
                    if st.active_pids.is_empty()
                        && current_mode == EntryMode::Hot
                        && default_mode == EntryMode::Cold
                        && cfg.auto_cold_delay_secs > 0
                    {
                        st.last_all_exited = Some(Instant::now());
                    } else {
                        st.last_all_exited = None;
                    }
                    !st.active_pids.is_empty()
                };
                self.policy_atomic
                    .store(EntryControlPolicy::Auto as u8, Ordering::Release);

                let mut mode_changed = false;
                let mut final_mode = current_mode;
                if current_mode == EntryMode::Cold
                    && ((has_active && cfg.auto_hot_on_launch) || default_mode == EntryMode::Hot)
                {
                    if let Err(e) = self.flip_to_hot_locked(&cfg) {
                        let msg = format!("Auto Cold -> Hot failed: {:#}", e);
                        self.record_switch_block_state(msg, Vec::new(), false, false);
                        self.bump_switch_seq();
                        return Err(e);
                    }
                    final_mode = EntryMode::Hot;
                    mode_changed = true;
                } else {
                    self.clear_switch_block_state();
                }
                self.bump_switch_seq();
                let changed = mode_changed || prev_policy != EntryControlPolicy::Auto;
                if changed {
                    crate::tc_info!(
                        "ENTRY",
                        "policy -> auto (mode={}, active_pids={})",
                        final_mode.as_str(),
                        self.active_pid_count()
                    );
                }
                Ok(EntrySwitchOutcome::Switched {
                    mode: final_mode,
                    policy: EntryControlPolicy::Auto,
                    changed,
                })
            }
        }
    }

    /// Backwards-compatible wrapper that maps `Cold` -> `ManualCold` and `Hot` -> `ManualHot`.
    pub fn set_mode(&self, target: EntryMode, force: bool) -> Result<EntrySwitchOutcome> {
        let policy = match target {
            EntryMode::Cold => EntryControlPolicy::ManualCold,
            EntryMode::Hot => EntryControlPolicy::ManualHot,
        };
        self.set_policy(policy, force)
    }

    /// Register an active in-directory PID (from `SetWinEventHook` or `tidecache-cli launch`).
    /// Always bumps `epoch` and clears any pending auto-cold timer so an in-flight `AutoCold`
    /// will immediately abort. Returns `true` if the PID is newly tracked.
    pub fn track_pid(&self, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        let mut st = self.arb.lock().unwrap_or_else(|e| e.into_inner());
        st.last_all_exited = None;
        st.epoch = st.epoch.wrapping_add(1);
        st.active_pids.insert(pid)
    }

    /// Automatic `Cold -> Hot` triggered by a newly launched process (only takes effect
    /// when `policy == Auto` and `auto_hot_on_launch == true`).
    pub fn try_auto_hot(&self, pid: u32, ignore_config_flag: bool) -> Result<EntrySwitchOutcome> {
        if pid != 0 {
            self.track_pid(pid);
        }
        let cfg = self.config_snapshot();
        if !ignore_config_flag && !cfg.auto_hot_on_launch {
            return Ok(EntrySwitchOutcome::Switched {
                mode: self.mode(),
                policy: self.policy(),
                changed: false,
            });
        }
        if self.policy() != EntryControlPolicy::Auto {
            return Ok(EntrySwitchOutcome::AbortedByActivity {
                mode: self.mode(),
                policy: self.policy(),
            });
        }
        if self.mode() == EntryMode::Hot {
            return Ok(EntrySwitchOutcome::Switched {
                mode: EntryMode::Hot,
                policy: EntryControlPolicy::Auto,
                changed: false,
            });
        }

        let _guard = self.transition_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.sync_physical_mode_locked();
        // Re-verify under transition_lock in case user switched to ManualCold while queued.
        let policy_now = self.policy();
        if policy_now != EntryControlPolicy::Auto {
            return Ok(EntrySwitchOutcome::AbortedByActivity {
                mode: self.mode(),
                policy: policy_now,
            });
        }
        if self.mode() == EntryMode::Hot {
            return Ok(EntrySwitchOutcome::Switched {
                mode: EntryMode::Hot,
                policy: EntryControlPolicy::Auto,
                changed: false,
            });
        }

        let _sw = SwitchingGuard::enter(&self.switching_to, EntryMode::Hot);
        let t0 = Instant::now();
        let need_align = self.needs_startup_reconcile.load(Ordering::Acquire)
            || self.cold_changes_pending.load(Ordering::Acquire);
        if need_align {
            let has_skipped_errors = match self.run_alignment_reconcile_locked(&cfg) {
                Ok(skipped) => skipped,
                Err(e) => {
                    let msg = format!("auto_hot alignment failed: {:#}", e);
                    self.record_switch_block_state(msg, Vec::new(), false, false);
                    return Err(e);
                }
            };
            self.needs_startup_reconcile.store(false, Ordering::Release);
            self.cold_changes_pending
                .store(has_skipped_errors, Ordering::Release);
        }

        // Second check after potentially slow reconcile: respect any ManualCold issued mid-reconcile.
        let policy_after = self.policy();
        if policy_after != EntryControlPolicy::Auto {
            return Ok(EntrySwitchOutcome::AbortedByActivity {
                mode: self.mode(),
                policy: policy_after,
            });
        }

        set_junction_target(&self.entry_path, &self.sync_root)?;
        self.defer_cold_watcher.store(false, Ordering::Release);
        self.mode.store(EntryMode::Hot as u8, Ordering::Release);
        self.last_watcher_overflows.store(
            self.dirty_tracker.watcher_overflows.load(Ordering::Acquire),
            Ordering::Release,
        );
        self.clear_switch_block_state();
        {
            let mut st = self.arb.lock().unwrap_or_else(|e| e.into_inner());
            st.last_all_exited = None;
        }
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        self.auto_hot_count.fetch_add(1, Ordering::Relaxed);
        let trigger = if pid != 0 {
            format!("auto_hot:pid={}", pid)
        } else {
            "auto_hot".to_string()
        };
        self.record_transition(EntryMode::Cold, EntryMode::Hot, &trigger, elapsed_ms);
        crate::tc_info!(
            "ENTRY",
            "auto-hot switched Cold -> Hot (pid={}, elapsed_ms={}): {} -> {}",
            pid,
            elapsed_ms,
            self.entry_path.display(),
            self.sync_root.display()
        );
        Ok(EntrySwitchOutcome::Switched {
            mode: EntryMode::Hot,
            policy: EntryControlPolicy::Auto,
            changed: true,
        })
    }

    /// Epoch-guarded automatic `Hot -> Cold`.
    /// Releases the arbitration lock during `flush_now_sync` and re-verifies
    /// `(policy == Auto && active_pids.is_empty() && epoch == expected_epoch)` right before
    /// flipping the NTFS junction, eliminating TOCTOU races with newly started processes
    /// or concurrent manual switches.
    pub fn try_auto_cold(&self, expected_epoch: u64) -> Result<EntrySwitchOutcome> {
        let _guard = self.transition_lock.lock().unwrap_or_else(|e| e.into_inner());
        {
            let st = self.arb.lock().unwrap_or_else(|e| e.into_inner());
            if st.policy != EntryControlPolicy::Auto
                || !st.active_pids.is_empty()
                || st.epoch != expected_epoch
                || self.mode() != EntryMode::Hot
            {
                return Ok(EntrySwitchOutcome::AbortedByActivity {
                    mode: self.mode(),
                    policy: st.policy,
                });
            }
        }

        let _sw = SwitchingGuard::enter(&self.switching_to, EntryMode::Cold);
        let t0 = Instant::now();
        self.ensure_overflow_dirty_scan_locked();
        // Flush dirty files without holding `arb` so new PIDs / manual commands never block.
        if let Some(ref wb) = self.wb_flush {
            wb.flush_now_sync(Duration::from_secs(10));
        }
        let pending = self.dirty_tracker.pending_len();
        if pending > 0 {
            let sample_paths = self.dirty_tracker.sample_pending_paths(5);
            let msg = format!(
                "dirty_blocked: {} locked dirty file(s): {}",
                pending,
                sample_paths.join(", ")
            );
            self.record_switch_block_state(msg, sample_paths.clone(), true, false);
            self.dirty_block_count.fetch_add(1, Ordering::Relaxed);
            crate::logging::record_event(
                "entry_dirty_blocked",
                serde_json::json!({
                    "trigger": "auto_cold_cooldown",
                    "dirty_pending": pending,
                    "sample_paths": &sample_paths,
                }),
            );
            return Ok(EntrySwitchOutcome::DirtyBlocked {
                dirty_pending: pending,
                policy: self.policy(),
            });
        }

        // Critical TOCTOU re-check right before flipping the junction.
        {
            let st = self.arb.lock().unwrap_or_else(|e| e.into_inner());
            if st.policy != EntryControlPolicy::Auto
                || !st.active_pids.is_empty()
                || st.epoch != expected_epoch
            {
                crate::tc_info!(
                    "ENTRY",
                    "auto-cold aborted after flush (policy={}, active_pids={}, epoch={} vs {})",
                    st.policy.as_str(),
                    st.active_pids.len(),
                    st.epoch,
                    expected_epoch
                );
                return Ok(EntrySwitchOutcome::AbortedByActivity {
                    mode: self.mode(),
                    policy: st.policy,
                });
            }
        }

        self.flip_to_cold_locked()?;
        self.apply_pending_auto_passthrough_locked();
        {
            let mut st = self.arb.lock().unwrap_or_else(|e| e.into_inner());
            st.last_all_exited = None;
        }
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        self.auto_cold_count.fetch_add(1, Ordering::Relaxed);
        self.record_transition(
            EntryMode::Hot,
            EntryMode::Cold,
            "auto_cold_cooldown",
            elapsed_ms,
        );
        crate::tc_info!(
            "ENTRY",
            "auto-cold switched Hot -> Cold (elapsed_ms={}): {} -> {}",
            elapsed_ms,
            self.entry_path.display(),
            self.cold_store.display()
        );
        Ok(EntrySwitchOutcome::Switched {
            mode: EntryMode::Cold,
            policy: EntryControlPolicy::Auto,
            changed: true,
        })
    }

    /// Periodic 2-second maintenance tick: prune exited PIDs and auto-return `Hot -> Cold`
    /// after `auto_cold_delay_secs` ONLY when `policy == Auto` and `default_mode == Cold`.
    pub fn poll_exit_cooldown(&self) {
        let cfg = self.config_snapshot();
        let default_mode = EntryMode::parse(&cfg.default_mode).unwrap_or(EntryMode::Cold);
        let delay_secs = cfg.auto_cold_delay_secs;

        let maybe_epoch = {
            let mut st = self.arb.lock().unwrap_or_else(|e| e.into_inner());
            st.active_pids.retain(|&pid| is_pid_alive(pid));
            if st.policy != EntryControlPolicy::Auto
                || !st.active_pids.is_empty()
                || self.mode() != EntryMode::Hot
                || default_mode == EntryMode::Hot
                || delay_secs == 0
            {
                st.last_all_exited = None;
                return;
            }
            match st.last_all_exited {
                None => {
                    st.last_all_exited = Some(Instant::now());
                    None
                }
                Some(t0) if t0.elapsed() >= Duration::from_secs(delay_secs) => Some(st.epoch),
                Some(_) => None,
            }
        };

        if let Some(snap_epoch) = maybe_epoch {
            match self.try_auto_cold(snap_epoch) {
                Ok(EntrySwitchOutcome::Switched { changed: true, .. }) => {
                    crate::tc_info!(
                        "ENTRY",
                        "auto-returned Hot -> Cold after {}s idle cooldown",
                        delay_secs
                    );
                }
                Ok(EntrySwitchOutcome::DirtyBlocked { dirty_pending, .. }) => {
                    crate::tc_log_dedup!(
                        crate::logging::LogLevel::Info,
                        "ENTRY",
                        "auto_cold_deferred_dirty",
                        "auto-cold deferred ({} locked dirty file(s)); will retry",
                        dirty_pending
                    );
                }
                Ok(EntrySwitchOutcome::AbortedByActivity { .. })
                | Ok(EntrySwitchOutcome::ActiveProcessBlocked { .. })
                | Ok(EntrySwitchOutcome::Busy { .. })
                | Ok(EntrySwitchOutcome::Switched { changed: false, .. }) => {}
                Err(e) => {
                    crate::tc_warn!("ENTRY", "auto-cold switch failed: {:#}", e);
                }
            }
        }
    }

    /// Phase 12A Stage 2 trigger check: returns `true` when Hot-mode 10s sliding-window dirty
    /// writes reached `retreat_write_mb` under `Auto` + `smart_auto_hot`.
    pub fn should_trigger_update_retreat(&self) -> bool {
        if self.policy() != EntryControlPolicy::Auto || self.mode() != EntryMode::Hot {
            return false;
        }
        if self.update_retreat_state() != UpdateRetreatState::None {
            return false;
        }
        let cfg = self.config_snapshot();
        if !cfg.smart_auto_hot || cfg.retreat_write_mb == 0 {
            return false;
        }
        let threshold_bytes = cfg.retreat_write_mb.saturating_mul(1024 * 1024);
        if self.dirty_tracker.hot_write_window_bytes() < threshold_bytes {
            return false;
        }
        let rm = self.retreat_meta.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(until) = rm.backoff_until {
            if Instant::now() < until {
                return false;
            }
        }
        true
    }

    /// Phase 12A Stage 2: Safe Hot -> Cold Update Retreat.
    /// - Flushes dirty writes with 0ms debounce (polling up to 3.5s when writeback service is live).
    /// - Skips the `active_pids` soft-gate (launcher is still open).
    /// - Uses pure behavior-based gating (zero extension hardcoding): tolerates only small (`< 5 MiB`),
    ///   quiescent (`>= 500 ms` idle), confirmed `DeferredLocked` companion handles while strictly
    ///   blocking on any actively written, unlocked, large, or structural pending operation.
    pub fn try_update_retreat(&self) -> Result<EntrySwitchOutcome> {
        let _guard = match self.transition_lock.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                return Ok(EntrySwitchOutcome::Busy {
                    switching: self.switching_state().to_string(),
                    mode: self.mode(),
                    policy: self.policy(),
                });
            }
        };
        let cfg = self.config_snapshot();
        if !cfg.smart_auto_hot
            || self.policy() != EntryControlPolicy::Auto
            || self.mode() != EntryMode::Hot
        {
            return Ok(EntrySwitchOutcome::AbortedByActivity {
                mode: self.mode(),
                policy: self.policy(),
            });
        }

        // Snapshot tracked PIDs before flushing so we can detect if a brand-new managed
        // process (e.g. game binary from launcher) spawns during the 0-3.5s drain window.
        let pre_flush_pids: HashSet<u32> = self
            .arb
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_pids
            .clone();

        self.retreat_state
            .store(UpdateRetreatState::Retreating as u8, Ordering::Release);
        let _sw = SwitchingGuard::enter(&self.switching_to, EntryMode::Cold);
        let t0 = Instant::now();
        let write_bytes_10s = self.dirty_tracker.hot_write_window_bytes();
        let read_bytes_10s = self.dirty_tracker.cfapi_read_window_bytes();
        let storm_mb = write_bytes_10s / (1024 * 1024);
        // Read-only telemetry probe 2: capture pre-retreat 10s read/write I/O profile & active exes.
        let mut active_pid_list: Vec<u32> = pre_flush_pids.iter().copied().collect();
        active_pid_list.sort_unstable();
        let active_exes = self.sample_active_exes(&active_pid_list, 5);
        let read_write_ratio = if write_bytes_10s > 0 {
            (read_bytes_10s as f64 / write_bytes_10s as f64 * 1000.0).round() / 1000.0
        } else {
            0.0
        };
        crate::logging::record_event(
            "probe_retreat_io_profile",
            serde_json::json!({
                "write_bytes_10s": write_bytes_10s,
                "read_bytes_10s": read_bytes_10s,
                "read_write_ratio": read_write_ratio,
                "active_exes": &active_exes,
            }),
        );
        crate::tc_info!(
            "ENTRY",
            "update write storm detected ({} MiB write / {} MiB CFAPI read in 10s, exes={:?}); initiating safe Hot -> Cold retreat...",
            storm_mb,
            read_bytes_10s / (1024 * 1024),
            active_exes
        );

        self.ensure_overflow_dirty_scan_locked();
        let deadline = Instant::now() + RETREAT_DRAIN_MAX_WAIT;
        loop {
            if let Some(ref wb) = self.wb_flush {
                wb.flush_now_sync(Duration::from_millis(800));
            }
            if self
                .dirty_tracker
                .retreat_blocking_pending_count(&self.sync_root)
                == 0
            {
                break;
            }
            if self.wb_flush.is_none() || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(250));
        }

        let blocking_pending = self
            .dirty_tracker
            .retreat_blocking_pending_count(&self.sync_root);
        if blocking_pending > 0 {
            let sample = self
                .dirty_tracker
                .sample_retreat_blocking_paths(&self.sync_root, 5);
            self.retreat_state
                .store(UpdateRetreatState::None as u8, Ordering::Release);
            {
                let mut rm = self.retreat_meta.lock().unwrap_or_else(|e| e.into_inner());
                rm.backoff_until = Some(Instant::now() + RETREAT_FAIL_BACKOFF);
            }
            self.dirty_block_count.fetch_add(1, Ordering::Relaxed);
            crate::logging::record_event(
                "entry_update_retreat_blocked",
                serde_json::json!({
                    "blocking_pending": blocking_pending,
                    "sample_paths": &sample,
                }),
            );
            crate::tc_log_dedup!(
                crate::logging::LogLevel::Warn,
                "ENTRY",
                "update_retreat_blocked",
                "update retreat safely deferred ({} blocking dirty file(s): {:?}); backing off {}s",
                blocking_pending,
                sample,
                RETREAT_FAIL_BACKOFF.as_secs()
            );
            return Ok(EntrySwitchOutcome::DirtyBlocked {
                dirty_pending: blocking_pending,
                policy: self.policy(),
            });
        }

        // Phase 12 Hardening 1 (4x3 Matrix 3B-During): abort retreat if policy changed
        // or a brand-new live managed PID launched during the 0-3.5s flush window.
        if self.retreat_aborted_by_new_activity(&pre_flush_pids) {
            self.retreat_state
                .store(UpdateRetreatState::None as u8, Ordering::Release);
            let pol = self.policy();
            crate::tc_info!(
                "ENTRY",
                "update retreat aborted before flip (policy={}, new managed PID launched during flush)",
                pol.as_str()
            );
            return Ok(EntrySwitchOutcome::AbortedByActivity {
                mode: self.mode(),
                policy: pol,
            });
        }

        if let Err(e) = self.flip_to_cold_locked() {
            self.retreat_state
                .store(UpdateRetreatState::None as u8, Ordering::Release);
            return Err(e);
        }
        self.dirty_tracker.reset_hot_write_window();
        {
            let mut rm = self.retreat_meta.lock().unwrap_or_else(|e| e.into_inner());
            rm.last_cold_write_at = Some(Instant::now());
            rm.backoff_until = None;
        }
        self.retreat_state
            .store(UpdateRetreatState::ColdUpdating as u8, Ordering::Release);
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        self.auto_cold_count.fetch_add(1, Ordering::Relaxed);
        self.record_transition(EntryMode::Hot, EntryMode::Cold, "update_retreat", elapsed_ms);
        crate::tc_info!(
            "ENTRY",
            "update retreat succeeded Hot -> Cold in {} ms (0-TBW guard active)",
            elapsed_ms
        );
        Ok(EntrySwitchOutcome::Switched {
            mode: EntryMode::Cold,
            policy: EntryControlPolicy::Auto,
            changed: true,
        })
    }

    fn retreat_aborted_by_new_activity(&self, pre_flush_pids: &HashSet<u32>) -> bool {
        let st = self.arb.lock().unwrap_or_else(|e| e.into_inner());
        if st.policy != EntryControlPolicy::Auto {
            return true;
        }
        st.active_pids
            .iter()
            .any(|pid| !pre_flush_pids.contains(pid) && is_pid_alive(*pid))
    }

    /// Phase 12A Stage 4 periodic check (Paths A & C):
    /// - Path C: if all tracked processes exited, clear retreat state and stay Cold (0 waste).
    /// - Path A: if tracked launcher is still alive and Cold writes settled for `RETREAT_COLD_SETTLE_SECS` (8s),
    ///   mark `ReturningHot` and return `true` so the worker runs incremental reconcile + Cold -> Hot.
    pub fn poll_update_retreat(&self) -> bool {
        self.poll_update_retreat_with_settle(Duration::from_secs(RETREAT_COLD_SETTLE_SECS))
    }

    pub fn poll_update_retreat_with_settle(&self, settle: Duration) -> bool {
        if self.update_retreat_state() != UpdateRetreatState::ColdUpdating {
            return false;
        }
        if self.policy() != EntryControlPolicy::Auto || self.mode() != EntryMode::Cold {
            self.clear_update_retreat_state();
            return false;
        }
        let has_active = {
            let mut st = self.arb.lock().unwrap_or_else(|e| e.into_inner());
            st.active_pids.retain(|&pid| is_pid_alive(pid));
            !st.active_pids.is_empty()
        };
        if !has_active {
            // Path C: launcher closed after update -> stay Cold cleanly.
            self.clear_update_retreat_state();
            crate::tc_info!(
                "ENTRY",
                "update retreat ended cleanly in Cold mode (all tracked processes exited)"
            );
            return false;
        }
        let settled = {
            let mut rm = self.retreat_meta.lock().unwrap_or_else(|e| e.into_inner());
            let ok = match rm.last_cold_write_at {
                None => true,
                Some(t) => t.elapsed() >= settle,
            };
            if ok {
                rm.returning_cold_seq = rm.cold_write_seq;
            }
            ok
        };
        if settled {
            self.retreat_state
                .store(UpdateRetreatState::ReturningHot as u8, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// Phase 12A Stage 4 Path B: when a brand-new managed process launches during `ColdUpdating`
    /// and no Cold write storm occurred in the last 2 seconds, return Hot immediately without
    /// waiting for the full 8-second settle window.
    pub fn can_fast_return_hot_on_new_process(&self) -> bool {
        self.can_fast_return_hot_with_quiet(Duration::from_secs(RETREAT_FAST_LAUNCH_QUIET_SECS))
    }

    pub fn can_fast_return_hot_with_quiet(&self, quiet: Duration) -> bool {
        if self.update_retreat_state() != UpdateRetreatState::ColdUpdating {
            return false;
        }
        let is_quiet = {
            let mut rm = self.retreat_meta.lock().unwrap_or_else(|e| e.into_inner());
            let ok = match rm.last_cold_write_at {
                None => true,
                Some(t) => t.elapsed() >= quiet,
            };
            if ok {
                rm.returning_cold_seq = rm.cold_write_seq;
            }
            ok
        };
        if is_quiet {
            self.retreat_state
                .store(UpdateRetreatState::ReturningHot as u8, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// Phase 12A Stage 4 execution: incrementally reconcile Cold updates and flip back to Hot.
    pub fn try_auto_return_hot(&self) -> Result<EntrySwitchOutcome> {
        let _guard = self.transition_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.sync_physical_mode_locked();
        if self.policy() != EntryControlPolicy::Auto {
            self.clear_update_retreat_state();
            return Ok(EntrySwitchOutcome::AbortedByActivity {
                mode: self.mode(),
                policy: self.policy(),
            });
        }
        if self.mode() == EntryMode::Hot {
            self.clear_update_retreat_state();
            return Ok(EntrySwitchOutcome::Switched {
                mode: EntryMode::Hot,
                policy: EntryControlPolicy::Auto,
                changed: false,
            });
        }
        // Phase 12 Hardening 2 (4x3 Matrix 2-During): if a fresh Cold write arrived
        // while ReturningHot was queued waiting for transition_lock, stay in ColdUpdating.
        {
            let rm = self.retreat_meta.lock().unwrap_or_else(|e| e.into_inner());
            if self.update_retreat_state() == UpdateRetreatState::ReturningHot
                && rm.cold_write_seq != rm.returning_cold_seq
            {
                self.retreat_state
                    .store(UpdateRetreatState::ColdUpdating as u8, Ordering::Release);
                crate::tc_info!(
                    "ENTRY",
                    "auto-return Hot deferred: fresh Cold writes arrived while queued (seq {} != {})",
                    rm.cold_write_seq,
                    rm.returning_cold_seq
                );
                return Ok(EntrySwitchOutcome::AbortedByActivity {
                    mode: EntryMode::Cold,
                    policy: EntryControlPolicy::Auto,
                });
            }
        }
        let cfg = self.config_snapshot();
        let t0 = Instant::now();
        if let Err(e) = self.flip_to_hot_locked(&cfg) {
            self.retreat_state
                .store(UpdateRetreatState::ColdUpdating as u8, Ordering::Release);
            return Err(e);
        }
        self.clear_update_retreat_state();
        self.dirty_tracker.reset_hot_write_window();
        {
            let mut st = self.arb.lock().unwrap_or_else(|e| e.into_inner());
            st.last_all_exited = None;
        }
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        self.auto_hot_count.fetch_add(1, Ordering::Relaxed);
        self.record_transition(
            EntryMode::Cold,
            EntryMode::Hot,
            "update_retreat_return",
            elapsed_ms,
        );
        crate::tc_info!(
            "ENTRY",
            "auto-returned Cold -> Hot after update settled ({} ms)",
            elapsed_ms
        );
        Ok(EntrySwitchOutcome::Switched {
            mode: EntryMode::Hot,
            policy: EntryControlPolicy::Auto,
            changed: true,
        })
    }
}

enum EntryWorkerMsg {
    AutoHot(u32),
    BackgroundPreReconcile,
    UpdateRetreat,
    AutoReturnHot,
}

struct HookThreadState {
    controller: Arc<EntryController>,
    worker_tx: mpsc::Sender<EntryWorkerMsg>,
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
        if !st.controller.is_managed_exe_path(&exe_path) {
            return;
        }
        let cfg = st.controller.config_snapshot();
        if st.controller.is_ignored_exe(&exe_path) {
            let exe_name = exe_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| exe_path.display().to_string());
            st.controller.record_ignored_exe(&exe_name);
            return;
        }
        // Detect processes launched directly from sync_root while in Cold mode
        // (strong signal that an external launcher cached sync_root instead of entry_path).
        if st.controller.mode() == EntryMode::Cold
            && st.controller.is_direct_sync_root_path(&exe_path)
        {
            let exe_name = exe_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| exe_path.display().to_string());
            let dedup_key = format!("sync_root_bypass:{}", exe_name.to_ascii_lowercase());
            crate::logging::record_event_dedup(
                "entry_sync_root_bypass",
                &dedup_key,
                crate::logging::DEFAULT_DEDUP_WINDOW,
                serde_json::json!({
                    "pid": pid,
                    "exe": exe_name,
                    "exe_path": exe_path.display().to_string(),
                    "policy": st.controller.policy().as_str(),
                }),
            );
            crate::tc_log_dedup!(
                crate::logging::LogLevel::Warn,
                "ENTRY",
                &dedup_key,
                "Process {} (pid={}) launched directly from sync_root while in Cold mode ({}) — check if external launcher saved sync_root instead of entry_path",
                exe_name,
                pid,
                exe_path.display()
            );
        }
        // Immediately register PID + bump epoch (microsecond leaf lock) so any in-flight
        // auto-cold aborts before flipping, then offload reconcile/flip to the async worker
        // so the WinEventHook message pump is never blocked.
        let newly_tracked = st.controller.track_pid(pid);
        if cfg.auto_hot_on_launch
            && st.controller.policy() == EntryControlPolicy::Auto
            && st.controller.mode() == EntryMode::Cold
        {
            if st.controller.update_retreat_state() == UpdateRetreatState::ColdUpdating {
                if newly_tracked && st.controller.can_fast_return_hot_on_new_process() {
                    crate::tc_info!(
                        "ENTRY",
                        "fast auto-return Hot queued by new process pid={} ({})",
                        pid,
                        exe_path.display()
                    );
                    let _ = st.worker_tx.send(EntryWorkerMsg::AutoReturnHot);
                }
            } else {
                crate::tc_info!(
                    "ENTRY",
                    "auto-hot queued by pid={} ({})",
                    pid,
                    exe_path.display()
                );
                let _ = st.worker_tx.send(EntryWorkerMsg::AutoHot(pid));
            }
        }
    });
}

/// Standard-user, 0%-idle-CPU `SetWinEventHook` + async switch worker + 2s exit-cooldown watcher
/// + startup/idle background pre-reconcile scheduler.
pub struct EntryAutoWatcher {
    stop_flag: Arc<AtomicBool>,
    stop_event_raw: isize,
    hook_thread: Option<JoinHandle<()>>,
    worker_thread: Option<JoinHandle<()>>,
}

impl EntryAutoWatcher {
    pub fn start(controller: Arc<EntryController>) -> Result<Self> {
        let ev = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .context("CreateEventW failed for EntryAutoWatcher")?;
        let ev_raw = ev.0 as isize;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let (worker_tx, worker_rx) = mpsc::channel::<EntryWorkerMsg>();
        let pre_reconcile_queued = Arc::new(AtomicBool::new(false));

        // Plan A (Cell 1A): If managed game processes were already running before TideCache
        // started in Auto/Cold mode, immediately queue AutoHot so newly opened game assets
        // switch to SSD CFAPI right away. Otherwise run startup background pre-reconcile.
        let startup_cfg = controller.config_snapshot();
        if controller.mode() == EntryMode::Cold
            && controller.policy() == EntryControlPolicy::Auto
            && startup_cfg.auto_hot_on_launch
            && controller.active_pid_count() > 0
        {
            crate::tc_info!(
                "ENTRY",
                "startup detected {} running managed process(es) in Cold mode; queuing auto-hot",
                controller.active_pid_count()
            );
            let _ = worker_tx.send(EntryWorkerMsg::AutoHot(0));
        } else if controller.should_background_pre_reconcile() {
            pre_reconcile_queued.store(true, Ordering::Release);
            let _ = worker_tx.send(EntryWorkerMsg::BackgroundPreReconcile);
        }

        let ctrl_worker = Arc::clone(&controller);
        let pre_queued_worker = Arc::clone(&pre_reconcile_queued);
        let worker_thread = thread::Builder::new()
            .name("tidecache-entry-worker".to_string())
            .spawn(move || {
                while let Ok(first_msg) = worker_rx.recv() {
                    let mut auto_hot_pid: Option<u32> = None;
                    let mut want_pre_reconcile = false;
                    let mut want_retreat = false;
                    let mut want_auto_return = false;
                    match first_msg {
                        EntryWorkerMsg::AutoHot(pid) => auto_hot_pid = Some(pid),
                        EntryWorkerMsg::BackgroundPreReconcile => want_pre_reconcile = true,
                        EntryWorkerMsg::UpdateRetreat => want_retreat = true,
                        EntryWorkerMsg::AutoReturnHot => want_auto_return = true,
                    }
                    // Coalesce burst messages; foreground transitions take precedence over background pre-reconcile.
                    while let Ok(next_msg) = worker_rx.try_recv() {
                        match next_msg {
                            EntryWorkerMsg::AutoHot(pid) => auto_hot_pid = Some(pid),
                            EntryWorkerMsg::BackgroundPreReconcile => want_pre_reconcile = true,
                            EntryWorkerMsg::UpdateRetreat => want_retreat = true,
                            EntryWorkerMsg::AutoReturnHot => want_auto_return = true,
                        }
                    }
                    if want_pre_reconcile {
                        pre_queued_worker.store(false, Ordering::Release);
                    }
                    if want_auto_return {
                        if let Err(e) = ctrl_worker.try_auto_return_hot() {
                            crate::tc_warn!("ENTRY", "auto-return Hot failed: {:#}", e);
                        }
                    } else if want_retreat {
                        if let Err(e) = ctrl_worker.try_update_retreat() {
                            crate::tc_warn!("ENTRY", "update retreat failed: {:#}", e);
                        }
                    } else if let Some(pid) = auto_hot_pid {
                        if let Err(e) = ctrl_worker.try_auto_hot(pid, false) {
                            crate::tc_warn!("ENTRY", "auto-hot switch failed: {:#}", e);
                        }
                    } else if want_pre_reconcile {
                        if let Err(e) = ctrl_worker.try_background_pre_reconcile() {
                            crate::tc_warn!("ENTRY", "background pre-reconcile failed: {:#}", e);
                        }
                    }
                }
            })
            .context("failed to spawn EntryAutoWatcher worker thread")?;

        let pre_queued_hook = Arc::clone(&pre_reconcile_queued);
        let hook_thread = thread::Builder::new()
            .name("tidecache-entry-hook".to_string())
            .spawn(move || {
                HOOK_STATE.with(|cell| {
                    *cell.borrow_mut() = Some(HookThreadState {
                        controller: Arc::clone(&controller),
                        worker_tx,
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
                        MsgWaitForMultipleObjects(Some(&wait_handles), false, 1000, QS_ALLINPUT)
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
                    if last_poll.elapsed() >= Duration::from_secs(1) {
                        last_poll = Instant::now();
                        controller.poll_exit_cooldown();
                        if controller.should_trigger_update_retreat() {
                            HOOK_STATE.with(|cell| {
                                if let Some(ref st) = *cell.borrow() {
                                    let _ = st.worker_tx.send(EntryWorkerMsg::UpdateRetreat);
                                }
                            });
                        } else if controller.poll_update_retreat() {
                            HOOK_STATE.with(|cell| {
                                if let Some(ref st) = *cell.borrow() {
                                    let _ = st.worker_tx.send(EntryWorkerMsg::AutoReturnHot);
                                }
                            });
                        }
                        if controller.should_background_pre_reconcile()
                            && !pre_queued_hook.swap(true, Ordering::AcqRel)
                        {
                            HOOK_STATE.with(|cell| {
                                if let Some(ref st) = *cell.borrow() {
                                    let _ = st
                                        .worker_tx
                                        .send(EntryWorkerMsg::BackgroundPreReconcile);
                                }
                            });
                        }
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
                    // Dropping `HookThreadState` closes `worker_tx`, causing worker_thread to exit cleanly.
                    *cell.borrow_mut() = None;
                });
            })
            .context("failed to spawn EntryAutoWatcher thread")?;

        Ok(Self {
            stop_flag,
            stop_event_raw: ev_raw,
            hook_thread: Some(hook_thread),
            worker_thread: Some(worker_thread),
        })
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if self.stop_event_raw != 0 {
            unsafe {
                let _ = SetEvent(HANDLE(self.stop_event_raw as *mut _));
            }
        }
        if let Some(h) = self.hook_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.worker_thread.take() {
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
        // Path-aware semantics: single `*` does not cross directory separators; `**` does.
        assert!(!glob_match_ci("tools/*.exe", r"tools\sub\patch1.exe"));
        assert!(glob_match_ci("tools/**/*.exe", r"tools\patch1.exe"));
        assert!(glob_match_ci("tools/**/*.exe", r"tools\sub\patch1.exe"));
        assert!(glob_match_ci(
            "**/WeGameLauncher/**/*.exe",
            r"WeGameLauncher\launcher.exe"
        ));
        assert!(glob_match_ci(
            "**/WeGameLauncher/**/*.exe",
            r"WeGameApps\rail_apps\英雄联盟(26)\WeGameLauncher\tinydl\Assistant.exe"
        ));
        assert!(!glob_match_ci(
            "**/WeGameLauncher/**/*.exe",
            r"FooWeGameLauncher\launcher.exe"
        ));
        // Brace expansion & leading `/` anchoring
        assert!(glob_match_ci("{TinyDL,TenioDL}.exe", "teniodl.exe"));
        assert!(glob_match_ci("/WeGameLauncher/*.exe", r"WeGameLauncher\launcher.exe"));
        assert!(!glob_match_ci(
            "/WeGameLauncher/*.exe",
            r"sub\WeGameLauncher\launcher.exe"
        ));

        let patterns = vec![
            "*updater*.exe".to_string(),
            "tools/helper*.exe".to_string(),
            "**/WeGameLauncher/**/*.exe".to_string(),
            "[invalid-glob".to_string(), // bad pattern must be skipped gracefully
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
            Path::new(r"F:\Games\MyGame\tools\nested\Helper64.exe"),
            &[root],
            &patterns
        ));
        assert!(matches_ignore_exe(
            Path::new(r"F:\Games\MyGame\WeGameLauncher\launcher.exe"),
            &[root],
            &patterns
        ));
        assert!(matches_ignore_exe(
            Path::new(r"F:\Games\MyGame\WeGameApps\rail_apps\LOL\WeGameLauncher\tinydl\TinyDL.exe"),
            &[root],
            &patterns
        ));
        assert!(!matches_ignore_exe(
            Path::new(r"F:\Games\MyGame\FooWeGameLauncher\launcher.exe"),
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

        assert_eq!(
            EntryControlPolicy::parse("auto"),
            Some(EntryControlPolicy::Auto)
        );
        assert_eq!(
            EntryControlPolicy::parse("manual_cold"),
            Some(EntryControlPolicy::ManualCold)
        );
        assert_eq!(
            EntryControlPolicy::parse("cold"),
            Some(EntryControlPolicy::ManualCold)
        );
        assert_eq!(
            EntryControlPolicy::parse("manual-hot"),
            Some(EntryControlPolicy::ManualHot)
        );
        assert_eq!(
            EntryControlPolicy::parse("hot"),
            Some(EntryControlPolicy::ManualHot)
        );
        assert_eq!(EntryControlPolicy::parse("unknown"), None);
        assert_eq!(EntryControlPolicy::Auto.as_str(), "auto");
        assert_eq!(EntryControlPolicy::ManualCold.as_str(), "manual_cold");
        assert_eq!(EntryControlPolicy::ManualHot.as_str(), "manual_hot");
    }

    #[test]
    fn test_policy_arbitration_and_toctou_epoch_guard() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_entry_arb_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cold_dir = base.join("cold");
        let sync_dir = base.join("sync");
        let entry_dir = base.join("entry");
        fs::create_dir_all(&cold_dir).unwrap();
        fs::create_dir_all(&sync_dir).unwrap();

        let mut cfg = EntrySection::default();
        cfg.default_mode = "cold".to_string();
        cfg.auto_hot_on_launch = true;
        cfg.auto_cold_delay_secs = 1;

        let dirty = DirtyTracker::new();
        let metrics = Arc::new(RuntimeMetrics::new());
        let access = Arc::new(crate::eviction::AccessTracker::new(0));
        let rules = Arc::new(crate::rules::SharedRules::new(
            crate::rules::RuleEngine::empty(),
        ));
        let tbw = Arc::new(crate::tbw::TbwBudget::new(0, None));
        let fetch = FetchEngine::new(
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
            cfg,
            dirty,
            fetch,
            metrics,
            None,
            None,
        );
        ctrl.init_on_startup().unwrap();
        assert_eq!(ctrl.policy(), EntryControlPolicy::Auto);
        assert_eq!(ctrl.mode(), EntryMode::Cold);

        // 1. ManualCold MUST block auto-hot, while still tracking active PIDs.
        let out = ctrl
            .set_policy(EntryControlPolicy::ManualCold, false)
            .unwrap();
        assert_eq!(
            out,
            EntrySwitchOutcome::Switched {
                mode: EntryMode::Cold,
                policy: EntryControlPolicy::ManualCold,
                changed: true,
            }
        );
        let self_pid = std::process::id();
        let auto_out = ctrl.try_auto_hot(self_pid, false).unwrap();
        assert_eq!(
            auto_out,
            EntrySwitchOutcome::AbortedByActivity {
                mode: EntryMode::Cold,
                policy: EntryControlPolicy::ManualCold,
            }
        );
        assert_eq!(ctrl.mode(), EntryMode::Cold);
        assert_eq!(ctrl.active_pid_count(), 1);

        // 2. Switching back to Auto with an alive tracked PID immediately converges to Hot!
        let back_auto = ctrl.set_policy(EntryControlPolicy::Auto, false).unwrap();
        assert_eq!(
            back_auto,
            EntrySwitchOutcome::Switched {
                mode: EntryMode::Hot,
                policy: EntryControlPolicy::Auto,
                changed: true,
            }
        );
        assert_eq!(ctrl.mode(), EntryMode::Hot);

        // 3. Epoch TOCTOU guard: a stale epoch passed to try_auto_cold MUST abort.
        let stale_epoch = ctrl.arb.lock().unwrap().epoch;
        ctrl.arb.lock().unwrap().active_pids.clear();
        // Simulate a new PID arriving mid-flush (bumping epoch):
        ctrl.track_pid(self_pid);
        let cold_aborted = ctrl.try_auto_cold(stale_epoch).unwrap();
        assert_eq!(
            cold_aborted,
            EntrySwitchOutcome::AbortedByActivity {
                mode: EntryMode::Hot,
                policy: EntryControlPolicy::Auto,
            }
        );
        assert_eq!(ctrl.mode(), EntryMode::Hot);

        // 4. ManualHot MUST prevent poll_exit_cooldown from auto-returning to Cold.
        ctrl.arb.lock().unwrap().active_pids.clear();
        ctrl.set_policy(EntryControlPolicy::ManualHot, false)
            .unwrap();
        assert_eq!(ctrl.policy(), EntryControlPolicy::ManualHot);
        assert_eq!(ctrl.mode(), EntryMode::Hot);
        assert_eq!(ctrl.cooldown_remaining_secs(), None);
        ctrl.poll_exit_cooldown();
        std::thread::sleep(Duration::from_millis(1100));
        ctrl.poll_exit_cooldown();
        assert_eq!(
            ctrl.mode(),
            EntryMode::Hot,
            "ManualHot must not auto-return to Cold"
        );

        // 5. Returning from ManualHot -> Auto with 0 PIDs starts cooldown and auto-returns to Cold.
        ctrl.set_policy(EntryControlPolicy::Auto, false).unwrap();
        assert!(ctrl.cooldown_remaining_secs().is_some());
        std::thread::sleep(Duration::from_millis(1100));
        ctrl.poll_exit_cooldown();
        assert_eq!(ctrl.mode(), EntryMode::Cold);
        assert_eq!(ctrl.policy(), EntryControlPolicy::Auto);

        // 6. init_on_startup always resets manual locks back to Auto + config default_mode.
        ctrl.set_policy(EntryControlPolicy::ManualHot, false)
            .unwrap();
        assert_eq!(ctrl.policy(), EntryControlPolicy::ManualHot);
        ctrl.init_on_startup().unwrap();
        assert_eq!(ctrl.policy(), EntryControlPolicy::Auto);
        assert_eq!(ctrl.mode(), EntryMode::Cold);

        let _ = fs::remove_dir(&entry_dir);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_shutdown_return_to_cold_and_switching_state() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_entry_shutdown_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cold_dir = base.join("cold");
        let sync_dir = base.join("sync");
        let entry_dir = base.join("entry");
        fs::create_dir_all(&cold_dir).unwrap();
        fs::create_dir_all(&sync_dir).unwrap();

        let mut cfg = EntrySection::default();
        cfg.default_mode = "cold".to_string();

        let dirty = DirtyTracker::new();
        let metrics = Arc::new(RuntimeMetrics::new());
        let access = Arc::new(crate::eviction::AccessTracker::new(0));
        let rules = Arc::new(crate::rules::SharedRules::new(
            crate::rules::RuleEngine::empty(),
        ));
        let tbw = Arc::new(crate::tbw::TbwBudget::new(0, None));
        let fetch = FetchEngine::new(cold_dir.clone(), 1, 0, access, rules, tbw, false);

        let ctrl = EntryController::new(
            entry_dir.clone(),
            cold_dir.clone(),
            sync_dir.clone(),
            cfg,
            Arc::clone(&dirty),
            fetch,
            metrics,
            None,
            None,
        );
        ctrl.init_on_startup().unwrap();
        assert_eq!(ctrl.switching_state(), "");

        // Switch to ManualHot -> clean shutdown with 0 dirty files MUST return junction to Cold.
        ctrl.set_policy(EntryControlPolicy::ManualHot, false)
            .unwrap();
        assert_eq!(ctrl.mode(), EntryMode::Hot);
        assert_eq!(ctrl.switching_state(), "");
        ctrl.shutdown_return_to_cold_if_default();
        assert_eq!(ctrl.mode(), EntryMode::Cold);
        let tgt = get_junction_target(&entry_dir).unwrap().unwrap();
        assert_eq!(normalize_win_path(&tgt), normalize_win_path(&cold_dir));

        // Switch back to ManualHot and mark a dirty file -> shutdown MUST keep Hot to avoid data loss.
        ctrl.set_policy(EntryControlPolicy::ManualHot, false)
            .unwrap();
        dirty.mark_dirty("save.dat");
        ctrl.shutdown_return_to_cold_if_default();
        assert_eq!(ctrl.mode(), EntryMode::Hot);

        let _ = fs::remove_dir(&entry_dir);
        let _ = fs::remove_dir_all(&base);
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

    #[test]
    fn test_validate_entry_paths_rejects_overlap_and_drive_root() {
        // Drive root rejected
        assert!(validate_entry_paths(
            Path::new(r"F:\"),
            Path::new(r"F:\Cold"),
            Path::new(r"E:\Sync")
        )
        .is_err());
        // Identical paths rejected
        assert!(validate_entry_paths(
            Path::new(r"F:\Games\A"),
            Path::new(r"F:\Games\A"),
            Path::new(r"E:\Sync")
        )
        .is_err());
        // Nested child/parent rejected
        assert!(validate_entry_paths(
            Path::new(r"F:\Games\A"),
            Path::new(r"F:\Games\A\Cold"),
            Path::new(r"E:\Sync")
        )
        .is_err());
        assert!(validate_entry_paths(
            Path::new(r"F:\Games\A\Entry"),
            Path::new(r"F:\Games\A"),
            Path::new(r"E:\Sync")
        )
        .is_err());
        // Sibling prefix with similar name MUST be allowed
        assert!(validate_entry_paths(
            Path::new(r"E:\TideCache\.test_entry"),
            Path::new(r"E:\TideCache\.test_entry_cold"),
            Path::new(r"E:\TideCache\.test_entry_sync")
        )
        .is_ok());
    }

    #[test]
    fn test_foolproofing_active_pid_gate_busy_drift_and_align_failure() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_entry_foolproof_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cold_dir = base.join("cold");
        let sync_dir = base.join("sync");
        let entry_dir = base.join("entry");
        fs::create_dir_all(&cold_dir).unwrap();
        fs::create_dir_all(&sync_dir).unwrap();

        let mut cfg = EntrySection::default();
        cfg.default_mode = "cold".to_string();

        let dirty = DirtyTracker::new();
        let metrics = Arc::new(RuntimeMetrics::new());
        let access = Arc::new(crate::eviction::AccessTracker::new(0));
        let rules = Arc::new(crate::rules::SharedRules::new(
            crate::rules::RuleEngine::empty(),
        ));
        let tbw = Arc::new(crate::tbw::TbwBudget::new(0, None));
        let fetch = FetchEngine::new(cold_dir.clone(), 1, 0, access, rules, tbw, false);

        let ctrl = EntryController::new(
            entry_dir.clone(),
            cold_dir.clone(),
            sync_dir.clone(),
            cfg,
            Arc::clone(&dirty),
            fetch,
            metrics,
            None,
            None,
        );
        ctrl.init_on_startup().unwrap();

        // 1. Switch to Hot, track alive PID (self), then ManualCold without force MUST be blocked.
        ctrl.set_policy(EntryControlPolicy::ManualHot, false)
            .unwrap();
        let seq_before = ctrl.switch_seq();
        ctrl.track_pid(std::process::id());
        let res = ctrl.set_policy(EntryControlPolicy::ManualCold, false).unwrap();
        match res {
            EntrySwitchOutcome::ActiveProcessBlocked {
                active_pids,
                sample_exes,
                policy,
            } => {
                assert_eq!(active_pids, 1);
                assert!(!sample_exes.is_empty());
                assert_eq!(policy, EntryControlPolicy::ManualHot);
            }
            other => panic!("expected ActiveProcessBlocked, got {:?}", other),
        }
        assert!(ctrl.active_pid_blocked());
        assert!(ctrl.last_switch_error().is_some());
        assert!(!ctrl.blocked_items().is_empty());
        assert!(ctrl.switch_seq() > seq_before);
        assert_eq!(ctrl.mode(), EntryMode::Hot);

        // 2. ManualCold with force=true bypasses ActiveProcessBlocked and clears error state.
        let forced = ctrl.set_policy(EntryControlPolicy::ManualCold, true).unwrap();
        assert_eq!(
            forced,
            EntrySwitchOutcome::Switched {
                mode: EntryMode::Cold,
                policy: EntryControlPolicy::ManualCold,
                changed: true,
            }
        );
        assert!(!ctrl.active_pid_blocked());
        assert!(ctrl.last_switch_error().is_none());
        assert!(ctrl.blocked_items().is_empty());

        // 3. External junction drift detection: flip junction externally to sync_root while
        //    memory thinks it is Cold, then ManualHot must detect drift without error.
        set_junction_target(&entry_dir, &sync_dir).unwrap();
        assert_eq!(ctrl.mode(), EntryMode::Cold);
        let drift_res = ctrl.set_policy(EntryControlPolicy::ManualHot, false).unwrap();
        assert_eq!(
            drift_res,
            EntrySwitchOutcome::Switched {
                mode: EntryMode::Hot,
                policy: EntryControlPolicy::ManualHot,
                changed: true,
            }
        );
        assert_eq!(ctrl.mode(), EntryMode::Hot);

        // 4. Busy rejection when transition_lock is held concurrently.
        {
            let _held = ctrl.transition_lock.lock().unwrap();
            let busy = ctrl.set_policy(EntryControlPolicy::Auto, false).unwrap();
            assert!(matches!(busy, EntrySwitchOutcome::Busy { .. }));
        }

        // 5. DirtyBlocked populates concrete sample paths.
        ctrl.arb.lock().unwrap().active_pids.clear();
        dirty.mark_dirty("saves\\slot1.sav");
        let dirty_res = ctrl.set_policy(EntryControlPolicy::ManualCold, false).unwrap();
        assert!(matches!(
            dirty_res,
            EntrySwitchOutcome::DirtyBlocked {
                dirty_pending: 1,
                ..
            }
        ));
        assert!(ctrl.dirty_blocked());
        assert_eq!(ctrl.blocked_items(), vec!["saves\\slot1.sav".to_string()]);

        // 6. Pre-Hot alignment failure aborts Cold -> Hot and preserves cold_changes_pending.
        ctrl.set_policy(EntryControlPolicy::ManualCold, true).unwrap();
        ctrl.mark_cold_activity();
        fs::remove_dir_all(&cold_dir).unwrap(); // Simulate cold_store offline/missing
        let align_err = ctrl.set_policy(EntryControlPolicy::ManualHot, false);
        assert!(
            align_err.is_err(),
            "Cold -> Hot must abort when pre-Hot alignment fails"
        );
        assert_eq!(ctrl.mode(), EntryMode::Cold);
        assert!(ctrl.cold_changes_pending.load(Ordering::Acquire));
        assert!(ctrl.last_switch_error().is_some());

        let _ = fs::remove_dir(&entry_dir);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_passthrough_refuses_dirty_existing_dir() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_passthrough_dirty_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cold_dir = base.join("cold");
        let sync_dir = base.join("sync");
        fs::create_dir_all(cold_dir.join("Logs")).unwrap();
        fs::create_dir_all(sync_dir.join("Logs")).unwrap();
        // Plain (non-placeholder) file inside sync_dir\Logs is treated as NOT_IN_SYNC dirty.
        let dirty_file = sync_dir.join("Logs").join("unsynced.log");
        fs::write(&dirty_file, b"important unsynced log").unwrap();

        let configured =
            ensure_passthrough_junctions(&cold_dir, &sync_dir, &["Logs".to_string()]).unwrap();
        assert_eq!(
            configured, 0,
            "must refuse migrating a directory containing un-flushed dirty files"
        );
        assert!(
            dirty_file.exists(),
            "dirty file must never be deleted during passthrough migration refusal"
        );
        assert!(
            get_junction_target(&sync_dir.join("Logs"))
                .unwrap_or(None)
                .is_none(),
            "sync_dir\\Logs must remain a normal directory when refused"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_passthrough_dirs_glob_expansion_and_dedup() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_passthrough_glob_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cold_dir = base.join("cold");
        let sync_dir = base.join("sync");
        fs::create_dir_all(
            cold_dir.join(r"WeGameApps\rail_apps\英雄联盟(26)\Game\Logs\GameLogs"),
        )
        .unwrap();
        fs::create_dir_all(cold_dir.join(r"Game\Logs")).unwrap();
        fs::create_dir_all(cold_dir.join(r"OtherGame\game\logs\sub")).unwrap();
        fs::create_dir_all(cold_dir.join(r"OtherGame\Data")).unwrap();
        fs::create_dir_all(&sync_dir).unwrap();

        let patterns = vec![
            "**/Game/Logs".to_string(),
            "**/Game/Logs/GameLogs".to_string(), // descendant of **/Game/Logs -> must be pruned
            "Replays".to_string(),               // literal non-existent dir -> still preserved
            "../escape".to_string(),             // invalid -> skipped
            r"C:\abs\*".to_string(),             // invalid -> skipped
        ];
        let resolved = resolve_passthrough_dirs(&cold_dir, &patterns);
        let lower: Vec<String> = resolved.iter().map(|s| s.to_ascii_lowercase()).collect();
        assert!(lower.contains(&"replays".to_string()), "got: {:?}", resolved);
        assert!(
            lower.contains(&r"game\logs".to_string()),
            "root-level Game/Logs must match **/Game/Logs, got: {:?}",
            resolved
        );
        assert!(
            lower.contains(&r"othergame\game\logs".to_string()),
            "case-insensitive match must work, got: {:?}",
            resolved
        );
        assert!(
            lower.contains(&r"wegameapps\rail_apps\英雄联盟(26)\game\logs".to_string()),
            "deep Unicode path must match **/Game/Logs, got: {:?}",
            resolved
        );
        assert!(
            !lower.iter().any(|p| p.ends_with("gamelogs")),
            "descendant under an already-matched passthrough dir must be pruned: {:?}",
            resolved
        );
        assert_eq!(resolved.len(), 4, "got: {:?}", resolved);

        // End-to-end: ensure_passthrough_junctions creates real NTFS junctions for all 4 dirs.
        let configured =
            ensure_passthrough_junctions(&cold_dir, &sync_dir, &patterns).unwrap();
        assert_eq!(configured, 4);
        let lol_logs_sync = sync_dir.join(r"WeGameApps\rail_apps\英雄联盟(26)\Game\Logs");
        let lol_logs_cold = cold_dir.join(r"WeGameApps\rail_apps\英雄联盟(26)\Game\Logs");
        let target = get_junction_target(&lol_logs_sync).unwrap().unwrap();
        assert_eq!(
            normalize_win_path(&target),
            normalize_win_path(&lol_logs_cold)
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_usn_cursor_corrupt_and_roundtrip_handling() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_usn_cursor_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let state_file = base.join("usn_test.state");

        // Corrupt / truncated cursor must cleanly parse as None (forcing safe full reconcile)
        fs::write(&state_file, "journal_id=not_a_number\nnext_usn=???\n").unwrap();
        assert!(load_usn_cursor(&state_file).is_none());

        fs::write(&state_file, "").unwrap();
        assert!(load_usn_cursor(&state_file).is_none());

        // Valid roundtrip
        let cur = UsnCursor {
            journal_id: 0x01DB_1234_5678_9ABC,
            next_usn: 987_654_321,
        };
        save_usn_cursor(&state_file, cur);
        let loaded = load_usn_cursor(&state_file).expect("valid cursor should load");
        assert_eq!(loaded.journal_id, cur.journal_id);
        assert_eq!(loaded.next_usn, cur.next_usn);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_cold_deferred_events_incremental_and_background_pre_reconcile() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_entry_cold_incr_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cold_dir = base.join("cold");
        let sync_dir = base.join("sync");
        let entry_dir = base.join("entry");
        fs::create_dir_all(&cold_dir).unwrap();
        fs::create_dir_all(&sync_dir).unwrap();

        let mut cfg = EntrySection::default();
        cfg.default_mode = "cold".to_string();
        cfg.use_usn_sync = false;

        let dirty = DirtyTracker::new();
        let metrics = Arc::new(RuntimeMetrics::new());
        let access = Arc::new(crate::eviction::AccessTracker::new(0));
        let rules = Arc::new(crate::rules::SharedRules::new(
            crate::rules::RuleEngine::empty(),
        ));
        let tbw = Arc::new(crate::tbw::TbwBudget::new(0, None));
        let fetch = FetchEngine::new(cold_dir.clone(), 1, 0, access, rules, tbw, false);

        let ctrl = EntryController::new(
            entry_dir.clone(),
            cold_dir.clone(),
            sync_dir.clone(),
            cfg,
            Arc::clone(&dirty),
            fetch,
            metrics,
            None,
            None,
        );
        ctrl.init_on_startup().unwrap();

        // 1. Right after Cold startup, background pre-reconcile should be requested immediately.
        assert!(ctrl.should_background_pre_reconcile());
        assert!(ctrl.try_background_pre_reconcile().unwrap());
        assert_eq!(
            ctrl.mode(),
            EntryMode::Cold,
            "background pre-reconcile must keep entry in Cold mode"
        );
        assert!(
            !ctrl.should_background_pre_reconcile(),
            "once startup pre-reconcile completes with no changes, idle check must be false (0 I/O)"
        );

        // 2. Record Cold-mode incremental events: dedup + sticky-OR + .tidecache.tmp skip.
        let p_cold = cold_dir.join("same.bin");
        let p_sync = sync_dir.join("same.bin");
        fs::write(&p_cold, b"abc123").unwrap();
        fs::copy(&p_cold, &p_sync).unwrap();
        let mt = fs::metadata(&p_cold).unwrap().modified().unwrap();
        fs::File::options()
            .write(true)
            .open(&p_sync)
            .unwrap()
            .set_modified(mt)
            .unwrap();

        ctrl.record_cold_events(
            vec![
                ("same.bin".into(), false),
                ("SAME.BIN".into(), true),
                ("ignore.tidecache.tmp".into(), true),
            ],
            false,
        );
        {
            let dc = ctrl.deferred_cold.lock().unwrap();
            assert!(!dc.need_full_reconcile);
            assert_eq!(dc.paths.len(), 1);
            assert!(dc.paths.get("same.bin").unwrap().1);
        }
        // Within 10s idle debounce, background pre-reconcile waits so active patching isn't interrupted.
        assert!(!ctrl.should_background_pre_reconcile());

        // Switching to Hot replays ONLY the queued incremental path (increments cold_incremental_count).
        ctrl.set_policy(EntryControlPolicy::ManualHot, false)
            .unwrap();
        assert_eq!(ctrl.telemetry_snapshot().cold_incremental_count, 1);

        // 3. Overflow in Cold mode sets need_full_reconcile and clears path map cleanly.
        ctrl.set_policy(EntryControlPolicy::ManualCold, true)
            .unwrap();
        ctrl.record_cold_events(vec![("a.bin".into(), false)], false);
        ctrl.record_cold_events(Vec::new(), true);
        {
            let dc = ctrl.deferred_cold.lock().unwrap();
            assert!(dc.need_full_reconcile);
            assert!(dc.paths.is_empty());
        }

        let _ = fs::remove_dir(&entry_dir);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_hot_mode_sync_root_exe_detection_and_ignore_matching() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_entry_sync_root_exe_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cold_dir = base.join("cold");
        let sync_dir = base.join("sync");
        let entry_dir = base.join("entry");
        fs::create_dir_all(&cold_dir).unwrap();
        fs::create_dir_all(&sync_dir).unwrap();

        let mut cfg = EntrySection::default();
        cfg.ignore_exes = vec![
            "*updater*.exe".to_string(),
            "WeGameLauncher/*.exe".to_string(),
        ];

        let dirty = DirtyTracker::new();
        let metrics = Arc::new(RuntimeMetrics::new());
        let access = Arc::new(crate::eviction::AccessTracker::new(0));
        let rules = Arc::new(crate::rules::SharedRules::new(
            crate::rules::RuleEngine::empty(),
        ));
        let tbw = Arc::new(crate::tbw::TbwBudget::new(0, None));
        let fetch = FetchEngine::new(cold_dir.clone(), 1, 0, access, rules, tbw, false);

        let ctrl = EntryController::new(
            entry_dir.clone(),
            cold_dir.clone(),
            sync_dir.clone(),
            cfg,
            dirty,
            fetch,
            metrics,
            None,
            None,
        );

        // Processes launched via entry_path resolve to cold_store in Cold mode and sync_root in Hot mode.
        assert!(ctrl.is_managed_exe_path(&entry_dir.join("Game.exe")));
        assert!(ctrl.is_managed_exe_path(&cold_dir.join("bin").join("Game.exe")));
        assert!(ctrl.is_managed_exe_path(&sync_dir.join("bin").join("Game.exe")));
        assert!(!ctrl.is_managed_exe_path(&base.join("sync_other").join("Game.exe")));

        // Relative ignore_exes patterns MUST also match when resolved under sync_root (Hot mode).
        assert!(ctrl.is_ignored_exe(&sync_dir.join("WeGameLauncher").join("helper.exe")));
        assert!(ctrl.is_ignored_exe(&sync_dir.join("GameUpdater.exe")));
        assert!(!ctrl.is_ignored_exe(&sync_dir.join("bin").join("Game.exe")));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_manual_cold_post_flush_active_pid_toctou_gate() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_entry_post_flush_gate_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cold_dir = base.join("cold");
        let sync_dir = base.join("sync");
        let entry_dir = base.join("entry");
        fs::create_dir_all(&cold_dir).unwrap();
        fs::create_dir_all(&sync_dir).unwrap();

        let mut cfg = EntrySection::default();
        cfg.default_mode = "cold".to_string();

        let dirty = DirtyTracker::new();
        let metrics = Arc::new(RuntimeMetrics::new());
        let access = Arc::new(crate::eviction::AccessTracker::new(0));
        let rules = Arc::new(crate::rules::SharedRules::new(
            crate::rules::RuleEngine::empty(),
        ));
        let tbw = Arc::new(crate::tbw::TbwBudget::new(0, None));
        let fetch = FetchEngine::new(cold_dir.clone(), 1, 0, access, rules, tbw, false);

        let ctrl = EntryController::new(
            entry_dir.clone(),
            cold_dir.clone(),
            sync_dir.clone(),
            cfg,
            dirty,
            fetch,
            metrics,
            None,
            None,
        );
        ctrl.init_on_startup().unwrap();
        ctrl.set_policy(EntryControlPolicy::ManualHot, false)
            .unwrap();

        // Simulate a PID arriving after Guard 1 passed (e.g. during wb.flush_now_sync):
        // check_active_process_gate_locked MUST block and preserve Hot mode + prior policy.
        ctrl.track_pid(std::process::id());
        let blocked = ctrl
            .check_active_process_gate_locked(EntryControlPolicy::ManualHot, "manual_cold_post_flush")
            .expect("live PID tracked mid-flush must trigger ActiveProcessBlocked");
        match blocked {
            EntrySwitchOutcome::ActiveProcessBlocked {
                active_pids,
                sample_exes,
                policy,
            } => {
                assert_eq!(active_pids, 1);
                assert!(!sample_exes.is_empty());
                assert_eq!(policy, EntryControlPolicy::ManualHot);
            }
            other => panic!("expected ActiveProcessBlocked, got {:?}", other),
        }
        assert!(ctrl.active_pid_blocked());
        assert_eq!(ctrl.mode(), EntryMode::Hot);

        let _ = fs::remove_dir(&entry_dir);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_startup_scan_existing_process_tracks_pid_filters_ignored_and_keeps_hot() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_entry_startup_scan_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cold_dir = base.join("cold");
        let sync_dir = base.join("sync");
        let entry_dir = base.join("entry");
        fs::create_dir_all(&cold_dir).unwrap();
        fs::create_dir_all(&sync_dir).unwrap();
        set_junction_target(&entry_dir, &cold_dir).unwrap();

        // Copy lightweight Windows cmd.exe as a fake game and a fake ignored updater.
        let sys_cmd = Path::new(r"C:\Windows\System32\cmd.exe");
        let game_exe = cold_dir.join("FakeGame.exe");
        let upd_exe = cold_dir.join("GameUpdater.exe");
        fs::copy(sys_cmd, &game_exe).unwrap();
        fs::copy(sys_cmd, &upd_exe).unwrap();

        // Spawn both BEFORE init_on_startup() (sleeping cleanly via ping loopback).
        let mut game_child = std::process::Command::new(entry_dir.join("FakeGame.exe"))
            .args(["/C", "ping -n 6 127.0.0.1 >nul"])
            .spawn()
            .unwrap();
        let mut upd_child = std::process::Command::new(entry_dir.join("GameUpdater.exe"))
            .args(["/C", "ping -n 6 127.0.0.1 >nul"])
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(150));

        let mut cfg = EntrySection::default();
        cfg.default_mode = "cold".to_string();
        cfg.auto_hot_on_launch = true;
        cfg.ignore_exes = vec!["*updater*.exe".to_string()];

        let dirty = DirtyTracker::new();
        let metrics = Arc::new(RuntimeMetrics::new());
        let access = Arc::new(crate::eviction::AccessTracker::new(0));
        let rules = Arc::new(crate::rules::SharedRules::new(
            crate::rules::RuleEngine::empty(),
        ));
        let tbw = Arc::new(crate::tbw::TbwBudget::new(0, None));
        let fetch = FetchEngine::new(cold_dir.clone(), 1, 0, access, rules, tbw, false);

        let ctrl = EntryController::new(
            entry_dir.clone(),
            cold_dir.clone(),
            sync_dir.clone(),
            cfg,
            dirty,
            fetch,
            metrics,
            None,
            None,
        );

        // 1. Cold startup with pre-existing game + updater: tracks ONLY FakeGame, ignores GameUpdater.
        ctrl.init_on_startup().unwrap();
        assert_eq!(ctrl.active_pid_count(), 1);
        assert!(ctrl.telemetry_snapshot().ignored_exe_hits >= 1);

        // 2. Restart with junction left pointing to Hot while FakeGame is still alive:
        //    init_on_startup MUST preserve Hot instead of yanking it back to Cold.
        set_junction_target(&entry_dir, &sync_dir).unwrap();
        ctrl.init_on_startup().unwrap();
        assert_eq!(ctrl.mode(), EntryMode::Hot);
        assert_eq!(ctrl.active_pid_count(), 1);

        let _ = game_child.kill();
        let _ = game_child.wait();
        let _ = upd_child.kill();
        let _ = upd_child.wait();
        let _ = fs::remove_dir(&entry_dir);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_phase12a_update_retreat_and_auto_return_paths() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_phase12a_retreat_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cold_dir = base.join("cold");
        let sync_dir = base.join("sync");
        let entry_dir = base.join("entry");
        fs::create_dir_all(&cold_dir).unwrap();
        fs::create_dir_all(&sync_dir).unwrap();

        let dirty = crate::writeback::DirtyTracker::new();
        let metrics = Arc::new(crate::metrics::RuntimeMetrics::new());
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
        let mut cfg = EntrySection::default();
        cfg.smart_auto_hot = true;
        cfg.retreat_write_mb = 48;
        let ctrl = EntryController::new(
            entry_dir.clone(),
            cold_dir.clone(),
            sync_dir.clone(),
            cfg,
            Arc::clone(&dirty),
            fetch,
            metrics,
            None,
            None,
        );
        ctrl.init_on_startup().unwrap();
        assert_eq!(ctrl.mode(), EntryMode::Cold);

        // 1. Auto-hot with live PID (current test process).
        let my_pid = std::process::id();
        ctrl.try_auto_hot(my_pid, true).unwrap();
        assert_eq!(ctrl.mode(), EntryMode::Hot);
        assert_eq!(ctrl.active_pid_count(), 1);

        // 2. Write storm >= 48 MiB triggers retreat readiness.
        dirty.record_hot_write_bytes(49 * 1024 * 1024);
        assert!(ctrl.should_trigger_update_retreat());

        // 3. Locked non-log .tmp must safely block retreat (stay Hot).
        fs::write(sync_dir.join("patch.tmp"), b"temp").unwrap();
        dirty.mark_dirty("patch.tmp");
        let blocked = ctrl.try_update_retreat().unwrap();
        assert!(matches!(
            blocked,
            EntrySwitchOutcome::DirtyBlocked { .. }
        ));
        assert_eq!(ctrl.mode(), EntryMode::Hot);
        assert_eq!(ctrl.update_retreat_state(), UpdateRetreatState::None);

        // 4. Clear .tmp, leave a small (< 5 MiB), quiescent, confirmed DeferredLocked companion
        //    handle (deliberately non-.log extension `cef.lock`) + active PID -> retreat succeeds!
        for (k, _, ts) in dirty.take_ready(Duration::ZERO, true) {
            dirty.clear_if_unchanged(&k, ts);
        }
        fs::write(sync_dir.join("cef.lock"), b"resident lock").unwrap();
        dirty.mark_dirty("cef.lock");
        dirty.record_deferred_locked(&crate::writeback::DirtyTracker::normalize("cef.lock"));
        thread::sleep(crate::writeback::RETREAT_QUIESCENT_MIN_IDLE + Duration::from_millis(30));
        // Bypass the 15s backoff for unit test determinism.
        {
            let mut rm = ctrl.retreat_meta.lock().unwrap_or_else(|e| e.into_inner());
            rm.backoff_until = None;
        }
        dirty.record_hot_write_bytes(50 * 1024 * 1024);
        let retreated = ctrl.try_update_retreat().unwrap();
        assert!(matches!(
            retreated,
            EntrySwitchOutcome::Switched { mode: EntryMode::Cold, changed: true, .. }
        ));
        assert_eq!(ctrl.mode(), EntryMode::Cold);
        assert_eq!(ctrl.update_retreat_state(), UpdateRetreatState::ColdUpdating);
        assert_eq!(ctrl.dirty_tracker.hot_write_window_bytes(), 0);

        // 5. Path A: ColdStoreWatcher quiet for settle window with live PID -> auto-return Hot.
        assert!(ctrl.poll_update_retreat_with_settle(Duration::ZERO));
        assert_eq!(ctrl.update_retreat_state(), UpdateRetreatState::ReturningHot);
        assert!(matches!(
            ctrl.try_auto_return_hot().unwrap(),
            EntrySwitchOutcome::Switched { mode: EntryMode::Hot, changed: true, .. }
        ));
        assert_eq!(ctrl.mode(), EntryMode::Hot);
        assert_eq!(ctrl.update_retreat_state(), UpdateRetreatState::None);

        // 6. Path B: Retreat again -> fast return on new process after quiet window.
        dirty.record_hot_write_bytes(50 * 1024 * 1024);
        assert!(matches!(
            ctrl.try_update_retreat().unwrap(),
            EntrySwitchOutcome::Switched { mode: EntryMode::Cold, changed: true, .. }
        ));
        assert_eq!(ctrl.update_retreat_state(), UpdateRetreatState::ColdUpdating);
        assert!(ctrl.can_fast_return_hot_with_quiet(Duration::ZERO));
        assert!(matches!(
            ctrl.try_auto_return_hot().unwrap(),
            EntrySwitchOutcome::Switched { mode: EntryMode::Hot, changed: true, .. }
        ));
        assert_eq!(ctrl.mode(), EntryMode::Hot);
        assert_eq!(ctrl.update_retreat_state(), UpdateRetreatState::None);

        // 7. Path C: Retreat again -> all tracked PIDs exit -> clear retreat state and stay Cold.
        dirty.record_hot_write_bytes(50 * 1024 * 1024);
        assert!(matches!(
            ctrl.try_update_retreat().unwrap(),
            EntrySwitchOutcome::Switched { mode: EntryMode::Cold, changed: true, .. }
        ));
        assert_eq!(ctrl.mode(), EntryMode::Cold);
        {
            let mut st = ctrl.arb.lock().unwrap_or_else(|e| e.into_inner());
            st.active_pids.clear();
        }
        ctrl.poll_update_retreat_with_settle(Duration::ZERO);
        assert_eq!(ctrl.mode(), EntryMode::Cold);
        assert_eq!(ctrl.update_retreat_state(), UpdateRetreatState::None);

        let _ = fs::remove_dir(&entry_dir);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_phase12b_auto_passthrough_idle_activation_and_revoke() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_phase12b_autopt_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cold_dir = base.join("cold");
        let sync_dir = base.join("sync");
        let entry_dir = base.join("entry");
        let state_file = base.join("auto_passthrough.json");
        fs::create_dir_all(cold_dir.join("Logs\\Patch")).unwrap();
        fs::create_dir_all(sync_dir.join("Logs\\Patch")).unwrap();
        fs::write(cold_dir.join("Logs\\Patch\\chunk.bin"), b"cold_data").unwrap();

        let dirty = crate::writeback::DirtyTracker::new();
        let metrics = Arc::new(crate::metrics::RuntimeMetrics::new());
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
        let mut cfg = EntrySection::default();
        cfg.auto_passthrough_threshold_mb = 1; // 1 MiB for test
        let ctrl = EntryController::new_with_auto_passthrough_file(
            entry_dir.clone(),
            cold_dir.clone(),
            sync_dir.clone(),
            cfg,
            Arc::clone(&dirty),
            fetch,
            metrics,
            None,
            None,
            Some(state_file.clone()),
        );
        ctrl.init_on_startup().unwrap();

        // Promote Logs/Patch via 2 MiB pure writeback (0 CFAPI reads, no core assets).
        ctrl.auto_passthrough()
            .record_writeback("Logs\\Patch\\chunk.bin", 2 * 1024 * 1024);
        // Not yet activated until idle Hot -> Cold transition.
        assert!(ctrl.auto_passthrough_dirs().is_empty());

        // Simulate Hot -> idle Auto-Cold transition: activates NTFS Junction in sync_root.
        set_junction_target(&entry_dir, &sync_dir).unwrap();
        ctrl.mode.store(EntryMode::Hot as u8, Ordering::SeqCst);
        let epoch = ctrl.arb.lock().unwrap().epoch;
        let out = ctrl.try_auto_cold(epoch).unwrap();
        assert!(matches!(out, EntrySwitchOutcome::Switched { mode: EntryMode::Cold, .. }));
        assert_eq!(ctrl.auto_passthrough_dirs(), vec!["Logs\\Patch".to_string()]);
        assert!(is_reparse_point(&sync_dir.join("Logs\\Patch")));
        assert!(state_file.exists());

        // Revoke via remove_auto_passthrough: removes junction shell, preserves cold_store files, excludes dir.
        let removed = ctrl.remove_auto_passthrough("Logs/Patch").unwrap();
        assert!(removed);
        assert!(ctrl.auto_passthrough_dirs().is_empty());
        assert!(!is_reparse_point(&sync_dir.join("Logs\\Patch")));
        assert_eq!(
            fs::read(cold_dir.join("Logs\\Patch\\chunk.bin")).unwrap(),
            b"cold_data"
        );

        // Further writeback to excluded dir must never re-promote it.
        ctrl.auto_passthrough()
            .record_writeback("Logs\\Patch\\chunk2.bin", 10 * 1024 * 1024);
        assert!(ctrl.auto_passthrough_dirs().is_empty());

        let _ = fs::remove_dir(&entry_dir);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_phase12_matrix_hardenings_new_pid_and_returning_cold_burst() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_phase12_harden_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cold_dir = base.join("cold");
        let sync_dir = base.join("sync");
        let entry_dir = base.join("entry");
        fs::create_dir_all(&cold_dir).unwrap();
        fs::create_dir_all(&sync_dir).unwrap();

        let dirty = crate::writeback::DirtyTracker::new();
        let metrics = Arc::new(crate::metrics::RuntimeMetrics::new());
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
            EntrySection::default(),
            Arc::clone(&dirty),
            fetch,
            metrics,
            None,
            None,
        );
        ctrl.init_on_startup().unwrap();

        // Hardening 1 (3B-During): new live PID added after pre_flush_pids snapshot aborts retreat.
        let my_pid = std::process::id();
        let empty_pre = HashSet::new();
        assert!(!ctrl.retreat_aborted_by_new_activity(&empty_pre));
        ctrl.try_auto_hot(my_pid, true).unwrap();
        assert!(ctrl.retreat_aborted_by_new_activity(&empty_pre));
        let mut same_pre = HashSet::new();
        same_pre.insert(my_pid);
        assert!(!ctrl.retreat_aborted_by_new_activity(&same_pre));

        // Hardening 2 (2-During): fresh Cold write arriving after ReturningHot is queued aborts flip back to ColdUpdating.
        dirty.record_hot_write_bytes(50 * 1024 * 1024);
        assert!(matches!(
            ctrl.try_update_retreat().unwrap(),
            EntrySwitchOutcome::Switched { mode: EntryMode::Cold, changed: true, .. }
        ));
        assert!(ctrl.poll_update_retreat_with_settle(Duration::ZERO));
        assert_eq!(ctrl.update_retreat_state(), UpdateRetreatState::ReturningHot);
        ctrl.record_cold_events(vec![("patch\\late.pak".into(), false)], false);
        let out = ctrl.try_auto_return_hot().unwrap();
        assert!(matches!(out, EntrySwitchOutcome::AbortedByActivity { mode: EntryMode::Cold, .. }));
        assert_eq!(ctrl.mode(), EntryMode::Cold);
        assert_eq!(ctrl.update_retreat_state(), UpdateRetreatState::ColdUpdating);

        let _ = fs::remove_dir(&entry_dir);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_dogfood_probes_ping_pong_60s_and_retreat_io_profile() {
        let base = std::env::temp_dir().join(format!(
            "tidecache_probes_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let cold_dir = base.join("cold");
        let sync_dir = base.join("sync");
        let entry_dir = base.join("entry");
        fs::create_dir_all(&cold_dir).unwrap();
        fs::create_dir_all(&sync_dir).unwrap();
        set_junction_target(&entry_dir, &sync_dir).unwrap();

        let mut cfg = EntrySection::default();
        cfg.default_mode = "hot".into();
        cfg.smart_auto_hot = true;
        cfg.retreat_write_mb = 48;
        let dirty = DirtyTracker::new();
        let access = Arc::new(crate::eviction::AccessTracker::new(0));
        let rules = Arc::new(crate::rules::SharedRules::new(
            crate::rules::RuleEngine::empty(),
        ));
        let tbw = Arc::new(crate::tbw::TbwBudget::new(0, None));
        let fe = FetchEngine::new(
            cold_dir.clone(),
            1,
            0,
            access,
            rules,
            tbw,
            false,
        );
        let metrics = Arc::new(RuntimeMetrics::new());
        let ctrl = EntryController::new(
            entry_dir.clone(),
            cold_dir.clone(),
            sync_dir.clone(),
            cfg,
            Arc::clone(&dirty),
            fe,
            metrics,
            None,
            None,
        );
        ctrl.mode.store(EntryMode::Hot as u8, Ordering::Release);
        ctrl.track_pid(std::process::id());
        assert_eq!(ctrl.ping_pong_60s_count(), 0);

        // Simulate 10s CFAPI read + 50 MiB hot write -> Hot -> Cold retreat (not yet ping-pong)
        dirty.record_cfapi_read_bytes(12 * 1024 * 1024);
        dirty.record_hot_write_bytes(50 * 1024 * 1024);
        assert!(matches!(
            ctrl.try_update_retreat().unwrap(),
            EntrySwitchOutcome::Switched { mode: EntryMode::Cold, changed: true, .. }
        ));
        assert_eq!(ctrl.ping_pong_60s_count(), 0);

        // Return Cold -> Hot within 60s -> triggers 60s ping-pong probe counter
        assert!(ctrl.poll_update_retreat_with_settle(Duration::ZERO));
        assert!(matches!(
            ctrl.try_auto_return_hot().unwrap(),
            EntrySwitchOutcome::Switched { mode: EntryMode::Hot, changed: true, .. }
        ));
        assert_eq!(ctrl.ping_pong_60s_count(), 1);

        let _ = fs::remove_dir(&entry_dir);
        let _ = fs::remove_dir_all(&base);
    }
}
