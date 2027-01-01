use anyhow::{bail, Context, Result};
use std::mem::size_of;
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use windows::core::{PCSTR, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, NO_ERROR};
use windows::Win32::Storage::CloudFilters::{
    CfConvertToPlaceholder, CfCreatePlaceholders, CfDehydratePlaceholder, CfGetPlaceholderInfo,
    CfGetPlaceholderStateFromAttributeTag, CfHydratePlaceholder, CfSetInSyncState,
    CfUpdatePlaceholder, CF_CONVERT_FLAG_MARK_IN_SYNC, CF_CREATE_FLAG_NONE,
    CF_DEHYDRATE_FLAG_NONE, CF_FS_METADATA, CF_HYDRATE_FLAG_NONE, CF_IN_SYNC_STATE_IN_SYNC,
    CF_IN_SYNC_STATE_NOT_IN_SYNC, CF_PLACEHOLDER_BASIC_INFO,
    CF_PLACEHOLDER_CREATE_FLAG_DISABLE_ON_DEMAND_POPULATION,
    CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC, CF_PLACEHOLDER_CREATE_INFO,
    CF_PLACEHOLDER_INFO_BASIC, CF_PLACEHOLDER_STATE_IN_SYNC, CF_SET_IN_SYNC_FLAG_NONE,
    CF_UPDATE_FLAG_DEHYDRATE, CF_UPDATE_FLAG_MARK_IN_SYNC, CF_UPDATE_FLAG_NONE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetCompressedFileSizeW, GetFileAttributesW, SetFileAttributesW,
    FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN,
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, FILE_ATTRIBUTE_READONLY,
    FILE_ATTRIBUTE_SYSTEM, FILE_BASIC_INFO, FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_NO_RECALL, FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES,
    INVALID_FILE_ATTRIBUTES, INVALID_FILE_SIZE, OPEN_EXISTING,
};
use windows::Win32::System::Ioctl::{
    FILE_ALLOCATED_RANGE_BUFFER, FSCTL_QUERY_ALLOCATED_RANGES, FSCTL_READ_FILE_USN_DATA,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

use crate::sync_root::{to_wide, to_wide_path};
use crate::writeback::DirtyTracker;

pub struct SyncStats {
    pub dirs_created: usize,
    pub files_created: usize,
}

fn preserved_file_attrs(meta: &std::fs::Metadata) -> u32 {
    let keep_mask = (FILE_ATTRIBUTE_READONLY
        | FILE_ATTRIBUTE_HIDDEN
        | FILE_ATTRIBUTE_SYSTEM
        | FILE_ATTRIBUTE_ARCHIVE)
        .0;
    let kept = meta.file_attributes() & keep_mask;
    if kept == 0 {
        (FILE_ATTRIBUTE_NORMAL | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED).0
    } else {
        kept | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED.0
    }
}

pub fn sync_placeholders(cold_store: &Path, sync_root: &Path) -> Result<SyncStats> {
    mark_not_content_indexed(sync_root);
    let mut stats = SyncStats {
        dirs_created: 0,
        files_created: 0,
    };
    sync_dir_recursive(cold_store, cold_store, sync_root, &mut stats)?;
    Ok(stats)
}

fn sync_dir_recursive(
    cold_root: &Path,
    current_cold_dir: &Path,
    current_sync_dir: &Path,
    stats: &mut SyncStats,
) -> Result<()> {
    for entry in std::fs::read_dir(current_cold_dir)
        .with_context(|| format!("failed to read_dir {}", current_cold_dir.display()))?
    {
        let entry = entry?;
        let ft = entry.file_type()?;
        // Never follow symlinks / NTFS junctions (prevents loops and escaping cold_store)
        if ft.is_symlink() {
            continue;
        }
        let cold_path = entry.path();
        let file_name = entry.file_name();
        let meta = entry.metadata()?;
        let rel_path = cold_path
            .strip_prefix(cold_root)
            .context("strip_prefix failed")?;
        let rel_str = rel_path.to_string_lossy().replace('/', "\\");
        let sync_target = current_sync_dir.join(&file_name);

        if ft.is_dir() {
            if !sync_target.exists() {
                create_dir_placeholder(current_sync_dir, &file_name, &meta, &rel_str)?;
                stats.dirs_created += 1;
            }
            sync_dir_recursive(cold_root, &cold_path, &sync_target, stats)?;
        } else if ft.is_file() {
            if !sync_target.exists() {
                create_file_placeholder(current_sync_dir, &file_name, &meta, &rel_str)?;
                stats.files_created += 1;
            }
        }
    }

    Ok(())
}

pub fn create_dir_placeholder(
    parent_sync_dir: &Path,
    file_name: &std::ffi::OsStr,
    meta: &std::fs::Metadata,
    rel_str: &str,
) -> Result<()> {
    let base_wide = to_wide_path(parent_sync_dir);
    let name_wide = to_wide(file_name);
    let rel_bytes = rel_str.as_bytes();

    let mut create_info = [CF_PLACEHOLDER_CREATE_INFO {
        RelativeFileName: PCWSTR(name_wide.as_ptr()),
        FsMetadata: CF_FS_METADATA {
            BasicInfo: FILE_BASIC_INFO {
                CreationTime: meta.creation_time() as i64,
                LastAccessTime: meta.last_access_time() as i64,
                LastWriteTime: meta.last_write_time() as i64,
                ChangeTime: meta.last_write_time() as i64,
                FileAttributes: (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED).0,
            },
            FileSize: 0,
        },
        FileIdentity: rel_bytes.as_ptr() as *const _,
        FileIdentityLength: rel_bytes.len() as u32,
        Flags: CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC
            | CF_PLACEHOLDER_CREATE_FLAG_DISABLE_ON_DEMAND_POPULATION,
        Result: windows::core::HRESULT(0),
        CreateUsn: 0,
    }];

    unsafe {
        CfCreatePlaceholders(
            PCWSTR(base_wide.as_ptr()),
            &mut create_info,
            CF_CREATE_FLAG_NONE,
            None,
        )
        .with_context(|| format!("CfCreatePlaceholders(dir) failed for {}", rel_str))?;
    }
    if create_info[0].Result.is_err() {
        bail!(
            "dir placeholder entry failed for {}: {:?}",
            rel_str,
            create_info[0].Result
        );
    }
    mark_not_content_indexed(&parent_sync_dir.join(file_name));
    Ok(())
}

pub fn create_file_placeholder(
    parent_sync_dir: &Path,
    file_name: &std::ffi::OsStr,
    meta: &std::fs::Metadata,
    rel_str: &str,
) -> Result<()> {
    let base_wide = to_wide_path(parent_sync_dir);
    let name_wide = to_wide(file_name);
    let rel_bytes = rel_str.as_bytes();

    let mut create_info = [CF_PLACEHOLDER_CREATE_INFO {
        RelativeFileName: PCWSTR(name_wide.as_ptr()),
        FsMetadata: CF_FS_METADATA {
            BasicInfo: FILE_BASIC_INFO {
                CreationTime: meta.creation_time() as i64,
                LastAccessTime: meta.last_access_time() as i64,
                LastWriteTime: meta.last_write_time() as i64,
                ChangeTime: meta.last_write_time() as i64,
                FileAttributes: preserved_file_attrs(meta),
            },
            FileSize: meta.len() as i64,
        },
        FileIdentity: rel_bytes.as_ptr() as *const _,
        FileIdentityLength: rel_bytes.len() as u32,
        Flags: CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC,
        Result: windows::core::HRESULT(0),
        CreateUsn: 0,
    }];

    unsafe {
        CfCreatePlaceholders(
            PCWSTR(base_wide.as_ptr()),
            &mut create_info,
            CF_CREATE_FLAG_NONE,
            None,
        )
        .with_context(|| format!("CfCreatePlaceholders(file) failed for {}", rel_str))?;
    }
    if create_info[0].Result.is_err() {
        bail!(
            "file placeholder entry failed for {}: {:?}",
            rel_str,
            create_info[0].Result
        );
    }
    mark_not_content_indexed(&parent_sync_dir.join(file_name));
    Ok(())
}

/// Set `FILE_ATTRIBUTE_NOT_CONTENT_INDEXED` via Win32 `SetFileAttributesW` because
/// `CfCreatePlaceholders` / `CfUpdatePlaceholder` can strip this bit on Win10 19045.
/// Prevents Windows Search Indexer from crawling and silently hydrating placeholders.
pub fn mark_not_content_indexed(path: &Path) {
    let path_wide = to_wide_path(path);
    unsafe {
        let cur = GetFileAttributesW(PCWSTR(path_wide.as_ptr()));
        if cur != INVALID_FILE_ATTRIBUTES && (cur & FILE_ATTRIBUTE_NOT_CONTENT_INDEXED.0) == 0 {
            let _ = SetFileAttributesW(
                PCWSTR(path_wide.as_ptr()),
                FILE_FLAGS_AND_ATTRIBUTES(cur | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED.0),
            );
        }
    }
}

/// Read the current NTFS USN of a file via `FSCTL_READ_FILE_USN_DATA` (returns `None` if unavailable).
/// Used as an optimistic concurrency token for `CfSetInSyncState` to prevent writeback TOCTOU races.
pub fn read_file_usn(path: &Path) -> Option<i64> {
    let path_wide = to_wide_path(path);
    unsafe {
        let handle = CreateFileW(
            PCWSTR(path_wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_NO_RECALL,
            None,
        )
        .ok()?;

        // USN_RECORD_V2/V3 header: offset 32 (8 bytes) is Usn (i64) in V2,
        // offset 40 in V3. Inspect MajorVersion (u16 at offset 4).
        let mut out_buf = [0u8; 512];
        let mut returned: u32 = 0;
        let ok = DeviceIoControl(
            handle,
            FSCTL_READ_FILE_USN_DATA,
            None,
            0,
            Some(out_buf.as_mut_ptr() as *mut _),
            out_buf.len() as u32,
            Some(&mut returned),
            None,
        );
        let _ = CloseHandle(handle);
        if ok.is_err() || returned < 48 {
            return None;
        }
        let major_ver = u16::from_le_bytes([out_buf[4], out_buf[5]]);
        let usn_offset = match major_ver {
            2 => 32,
            3 => 40,
            _ => return None,
        };
        if (returned as usize) < usn_offset + 8 {
            return None;
        }
        let usn = i64::from_le_bytes(out_buf[usn_offset..usn_offset + 8].try_into().ok()?);
        if usn > 0 {
            Some(usn)
        } else {
            None
        }
    }
}

/// Query kernel Cloud Files placeholder InSync state without triggering hydration.
pub fn is_placeholder_in_sync(path: &Path) -> Result<bool> {
    let path_wide = to_wide_path(path);
    unsafe {
        let handle = CreateFileW(
            PCWSTR(path_wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_NO_RECALL,
            None,
        )
        .with_context(|| format!("CreateFileW failed for placeholder info {}", path.display()))?;

        let mut buf = vec![0u8; size_of::<CF_PLACEHOLDER_BASIC_INFO>() + 1024];
        let mut returned: u32 = 0;
        let res = CfGetPlaceholderInfo(
            handle,
            CF_PLACEHOLDER_INFO_BASIC,
            buf.as_mut_ptr() as *mut _,
            buf.len() as u32,
            Some(&mut returned),
        );
        let _ = CloseHandle(handle);

        match res {
            Ok(()) => {
                let info = &*(buf.as_ptr() as *const CF_PLACEHOLDER_BASIC_INFO);
                Ok(info.InSyncState == CF_IN_SYNC_STATE_IN_SYNC)
            }
            Err(_) => {
                // Plain (non-placeholder) newly created file is NOT in sync
                Ok(false)
            }
        }
    }
}

/// `PHCM_EXPOSE_PLACEHOLDERS` from `ntifs.h`: makes directory enumeration (`FindFirstFileExW`)
/// return the raw `FILE_ATTRIBUTE_REPARSE_POINT` flag and `IO_REPARSE_TAG_CLOUD_*` in
/// `WIN32_FIND_DATAW.dwReserved0` for the current thread so `CfGetPlaceholderStateFromAttributeTag`
/// can determine `CF_PLACEHOLDER_STATE_IN_SYNC` with zero per-file `CreateFileW` syscalls.
const PHCM_EXPOSE_PLACEHOLDERS: i8 = 2;

type SetThreadPlaceholderCompatFn = unsafe extern "system" fn(i8) -> i8;

fn resolve_set_thread_placeholder_compat() -> Option<SetThreadPlaceholderCompatFn> {
    use std::sync::OnceLock;
    static FN_PTR: OnceLock<Option<SetThreadPlaceholderCompatFn>> = OnceLock::new();
    *FN_PTR.get_or_init(|| unsafe {
        let ntdll = to_wide("ntdll.dll");
        let hmod = GetModuleHandleW(PCWSTR(ntdll.as_ptr())).ok()?;
        let proc = GetProcAddress(
            hmod,
            PCSTR(b"RtlSetThreadPlaceholderCompatibilityMode\0".as_ptr()),
        )?;
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            SetThreadPlaceholderCompatFn,
        >(proc))
    })
}

/// Thread-scoped RAII guard that enables `PHCM_EXPOSE_PLACEHOLDERS` and restores the previous
/// mode on drop. If the ntdll API is unavailable or returns an error (`< 0`), `is_active()` is
/// `false` and callers gracefully fall back to handle-based `is_placeholder_in_sync`.
pub struct PlaceholderExposeGuard {
    prev_mode: Option<i8>,
    set_fn: Option<SetThreadPlaceholderCompatFn>,
}

impl PlaceholderExposeGuard {
    pub fn enter() -> Self {
        let Some(f) = resolve_set_thread_placeholder_compat() else {
            return Self {
                prev_mode: None,
                set_fn: None,
            };
        };
        let prev = unsafe { f(PHCM_EXPOSE_PLACEHOLDERS) };
        if prev < 0 {
            Self {
                prev_mode: None,
                set_fn: None,
            }
        } else {
            Self {
                prev_mode: Some(prev),
                set_fn: Some(f),
            }
        }
    }

    pub fn is_active(&self) -> bool {
        self.prev_mode.is_some()
    }
}

impl Drop for PlaceholderExposeGuard {
    fn drop(&mut self) {
        if let (Some(f), Some(prev)) = (self.set_fn, self.prev_mode) {
            unsafe {
                let _ = f(prev);
            }
        }
    }
}

/// Determine whether a file enumerated under `PHCM_EXPOSE_PLACEHOLDERS` is an `IN_SYNC` Cloud
/// Files placeholder purely from `WIN32_FIND_DATAW.(dwFileAttributes, dwReserved0)` — zero
/// `CreateFileW` / `CfGetPlaceholderInfo` syscalls. Plain (non-placeholder) files and
/// `NOT_IN_SYNC` placeholders both return `false`.
#[inline]
pub fn is_in_sync_from_find_data(file_attributes: u32, reparse_tag: u32) -> bool {
    let state = unsafe { CfGetPlaceholderStateFromAttributeTag(file_attributes, reparse_tag) };
    (state.0 & CF_PLACEHOLDER_STATE_IN_SYNC.0) != 0
}

/// Query the UTF-8 `FileIdentity` stored in a Cloud Files placeholder without hydrating it.
/// Returns `Ok(None)` if the file is a plain (non-placeholder) file.
pub fn get_placeholder_identity(path: &Path) -> Result<Option<String>> {
    let path_wide = to_wide_path(path);
    unsafe {
        let handle = CreateFileW(
            PCWSTR(path_wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_NO_RECALL | FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
        .with_context(|| format!("CreateFileW failed for placeholder id {}", path.display()))?;

        let mut buf = vec![0u8; size_of::<CF_PLACEHOLDER_BASIC_INFO>() + 2048];
        let mut returned: u32 = 0;
        let res = CfGetPlaceholderInfo(
            handle,
            CF_PLACEHOLDER_INFO_BASIC,
            buf.as_mut_ptr() as *mut _,
            buf.len() as u32,
            Some(&mut returned),
        );
        let _ = CloseHandle(handle);

        match res {
            Ok(()) => {
                let info = &*(buf.as_ptr() as *const CF_PLACEHOLDER_BASIC_INFO);
                let id_len = info.FileIdentityLength as usize;
                let id_off = std::mem::offset_of!(CF_PLACEHOLDER_BASIC_INFO, FileIdentity);
                if id_len > 0 && id_off + id_len <= buf.len() {
                    let slice = &buf[id_off..id_off + id_len];
                    Ok(std::str::from_utf8(slice).ok().map(|s| s.to_string()))
                } else {
                    Ok(Some(String::new()))
                }
            }
            Err(_) => Ok(None),
        }
    }
}

/// Mark placeholder InSync state, optionally enforcing an optimistic NTFS USN lock.
/// If `expected_usn` is `Some(u)` and the file was modified since `u`, `CfSetInSyncState`
/// returns `ERROR_CLOUD_FILE_IN_SYNC_STATE_CONFLICT` so the file stays `NOT_IN_SYNC`.
pub fn set_in_sync_with_usn(path: &Path, in_sync: bool, expected_usn: Option<i64>) -> Result<()> {
    let path_wide = to_wide_path(path);
    let state = if in_sync {
        CF_IN_SYNC_STATE_IN_SYNC
    } else {
        CF_IN_SYNC_STATE_NOT_IN_SYNC
    };

    unsafe {
        let handle = CreateFileW(
            PCWSTR(path_wide.as_ptr()),
            FILE_WRITE_ATTRIBUTES.0 | FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_NO_RECALL,
            None,
        )
        .with_context(|| format!("CreateFileW failed for set_in_sync {}", path.display()))?;

        let mut usn_val = expected_usn.unwrap_or(0);
        let usn_ptr = if expected_usn.is_some() {
            Some(&mut usn_val as *mut i64)
        } else {
            None
        };
        let res = CfSetInSyncState(handle, state, CF_SET_IN_SYNC_FLAG_NONE, usn_ptr);
        let _ = CloseHandle(handle);
        res.with_context(|| format!("CfSetInSyncState failed for {}", path.display()))?;
    }
    Ok(())
}

/// Probe whether a newly created plain file can be opened with `FILE_GENERIC_WRITE`
/// (as required by `CfConvertToPlaceholder`) before spending HDD I/O copying it.
/// Returns `Ok(true)` if lock-free, `Ok(false)` if another process holds a conflicting lock
/// (`ERROR_SHARING_VIOLATION` / `0x80070020` / `os error 32`).
pub fn probe_convert_lock(path: &Path) -> Result<bool> {
    let path_wide = to_wide_path(path);
    unsafe {
        match CreateFileW(
            PCWSTR(path_wide.as_ptr()),
            FILE_GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_NO_RECALL,
            None,
        ) {
            Ok(handle) => {
                let _ = CloseHandle(handle);
                Ok(true)
            }
            Err(err) => {
                let code = err.code().0 as u32;
                // 0x80070020 = HRESULT_FROM_WIN32(ERROR_SHARING_VIOLATION)
                // 0x80070021 = HRESULT_FROM_WIN32(ERROR_LOCK_VIOLATION)
                if code == 0x8007_0020 || code == 0x8007_0021 {
                    Ok(false)
                } else {
                    Err(err).with_context(|| {
                        format!("CreateFileW probe failed for {}", path.display())
                    })
                }
            }
        }
    }
}

/// Convert a newly created plain file in Sync Root into an InSync placeholder
/// after its contents have been safely written back to HDD.
pub fn convert_to_in_sync_placeholder(path: &Path, rel_str: &str) -> Result<()> {
    let path_wide = to_wide_path(path);
    let rel_bytes = rel_str.as_bytes();
    unsafe {
        let handle = CreateFileW(
            PCWSTR(path_wide.as_ptr()),
            FILE_GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_NO_RECALL,
            None,
        )
        .with_context(|| format!("CreateFileW failed for convert {}", path.display()))?;

        let res = CfConvertToPlaceholder(
            handle,
            Some(rel_bytes.as_ptr() as *const _),
            rel_bytes.len() as u32,
            CF_CONVERT_FLAG_MARK_IN_SYNC,
            None,
            None,
        );
        let _ = CloseHandle(handle);
        res.with_context(|| format!("CfConvertToPlaceholder failed for {}", path.display()))?;
    }
    mark_not_content_indexed(path);
    Ok(())
}

/// Update only a renamed placeholder's `FileIdentity` (without dehydrating hot SSD data)
/// so future dehydrate/rehydrate cycles fetch from the new HDD path.
/// Works for both file and directory placeholders (`FILE_FLAG_BACKUP_SEMANTICS`).
/// When `preserve_dirty` is true, omits `CF_UPDATE_FLAG_MARK_IN_SYNC` so unsaved edits
/// are never silently cleared.
pub fn update_placeholder_identity(
    sync_path: &Path,
    new_rel_str: &str,
    preserve_dirty: bool,
) -> Result<()> {
    let path_wide = to_wide_path(sync_path);
    let rel_bytes = new_rel_str.as_bytes();
    let flags = if preserve_dirty {
        CF_UPDATE_FLAG_NONE
    } else {
        CF_UPDATE_FLAG_MARK_IN_SYNC
    };
    unsafe {
        let handle = CreateFileW(
            PCWSTR(path_wide.as_ptr()),
            FILE_GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_NO_RECALL | FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
        .with_context(|| format!("CreateFileW failed for rename identity {}", sync_path.display()))?;

        let res = CfUpdatePlaceholder(
            handle,
            None,
            Some(rel_bytes.as_ptr() as *const _),
            rel_bytes.len() as u32,
            None,
            flags,
            None,
            None,
        );
        let _ = CloseHandle(handle);
        res.with_context(|| format!("CfUpdatePlaceholder(identity) failed for {}", sync_path.display()))?;
    }
    mark_not_content_indexed(sync_path);
    Ok(())
}

/// Refresh placeholder metadata from updated HDD source and dehydrate stale SSD cache.
pub fn update_placeholder_from_cold(
    cold_path: &Path,
    sync_path: &Path,
    rel_str: &str,
) -> Result<()> {
    let meta = std::fs::metadata(cold_path)?;
    let path_wide = to_wide_path(sync_path);
    let rel_bytes = rel_str.as_bytes();

    let fs_meta = CF_FS_METADATA {
        BasicInfo: FILE_BASIC_INFO {
            CreationTime: meta.creation_time() as i64,
            LastAccessTime: meta.last_access_time() as i64,
            LastWriteTime: meta.last_write_time() as i64,
            ChangeTime: meta.last_write_time() as i64,
            FileAttributes: preserved_file_attrs(&meta),
        },
        FileSize: meta.len() as i64,
    };

    unsafe {
        let handle = CreateFileW(
            PCWSTR(path_wide.as_ptr()),
            FILE_GENERIC_WRITE.0,
            FILE_SHARE_MODE(0),
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_NO_RECALL,
            None,
        )
        .with_context(|| format!("CreateFileW failed for update {}", sync_path.display()))?;

        let res = CfUpdatePlaceholder(
            handle,
            Some(&fs_meta),
            Some(rel_bytes.as_ptr() as *const _),
            rel_bytes.len() as u32,
            None,
            CF_UPDATE_FLAG_DEHYDRATE | CF_UPDATE_FLAG_MARK_IN_SYNC,
            None,
            None,
        );
        let _ = CloseHandle(handle);
        res.with_context(|| format!("CfUpdatePlaceholder failed for {}", sync_path.display()))?;
    }
    mark_not_content_indexed(sync_path);
    Ok(())
}

/// Dual-guard dehydration: refuses to dehydrate if file is tracked dirty OR kernel InSync != IN_SYNC.
pub fn safe_dehydrate_placeholder(
    path: &Path,
    offset: i64,
    length: i64,
    rel_path: Option<&str>,
    dirty: Option<&DirtyTracker>,
) -> Result<()> {
    if let (Some(rel), Some(tracker)) = (rel_path, dirty) {
        if tracker.is_dirty(rel) {
            tracker.record_blocked_dehydrate();
            bail!("Refusing to dehydrate dirty file (tracked in DirtyTracker): {}", rel);
        }
    }
    if !is_placeholder_in_sync(path)? {
        if let Some(tracker) = dirty {
            tracker.record_blocked_dehydrate();
        }
        bail!(
            "Refusing to dehydrate not-in-sync file (kernel InSyncState != IN_SYNC): {}",
            path.display()
        );
    }
    dehydrate_placeholder(path, offset, length)
}

pub fn dehydrate_placeholder(path: &Path, offset: i64, length: i64) -> Result<()> {
    let path_wide = to_wide_path(path);
    unsafe {
        let handle = CreateFileW(
            PCWSTR(path_wide.as_ptr()),
            FILE_GENERIC_WRITE.0,
            FILE_SHARE_MODE(0),
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_NO_RECALL,
            None,
        )
        .with_context(|| format!("CreateFileW failed for dehydrate {}", path.display()))?;

        let dehydrate_res = CfDehydratePlaceholder(
            handle,
            offset,
            length,
            CF_DEHYDRATE_FLAG_NONE,
            None,
        );
        let _ = CloseHandle(handle);

        dehydrate_res
            .with_context(|| format!("CfDehydratePlaceholder failed for {}", path.display()))?;
    }
    Ok(())
}

/// Hydrate an entire Cloud Files placeholder `(0, -1)` via native `CfHydratePlaceholder`
/// (standard user privileges, used for post-crash completion and lobby background pre-warming).
pub fn hydrate_placeholder_whole(path: &Path) -> Result<()> {
    let path_wide = to_wide_path(path);
    unsafe {
        let handle = CreateFileW(
            PCWSTR(path_wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0 | windows::Win32::Storage::FileSystem::FILE_READ_DATA.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_NO_RECALL,
            None,
        )
        .with_context(|| format!("CreateFileW failed for hydrate {}", path.display()))?;

        let hydrate_res = CfHydratePlaceholder(handle, 0, -1, CF_HYDRATE_FLAG_NONE, None);
        let _ = CloseHandle(handle);

        hydrate_res
            .with_context(|| format!("CfHydratePlaceholder failed for {}", path.display()))?;
    }
    Ok(())
}

pub fn get_compressed_file_size(path: &Path) -> Result<u64> {
    let path_wide = to_wide_path(path);
    let mut high: u32 = 0;
    let low = unsafe { GetCompressedFileSizeW(PCWSTR(path_wide.as_ptr()), Some(&mut high)) };
    if low == INVALID_FILE_SIZE {
        let err = unsafe { GetLastError() };
        if err != NO_ERROR {
            bail!(
                "GetCompressedFileSizeW failed for {}: {:?}",
                path.display(),
                err
            );
        }
    }
    Ok(((high as u64) << 32) | (low as u64))
}

/// Query NTFS physically allocated (hydrated) byte ranges `(offset, length)` of a sparse/placeholder
/// file via `FSCTL_QUERY_ALLOCATED_RANGES` without triggering hydration (`FILE_FLAG_OPEN_NO_RECALL`).
pub fn query_allocated_ranges(path: &Path, file_size: u64) -> Result<Vec<(u64, u64)>> {
    if file_size == 0 {
        return Ok(Vec::new());
    }
    let path_wide = to_wide_path(path);
    unsafe {
        let handle = CreateFileW(
            PCWSTR(path_wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0 | windows::Win32::Storage::FileSystem::FILE_READ_DATA.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_NO_RECALL,
            None,
        )
        .with_context(|| format!("CreateFileW failed for allocated ranges {}", path.display()))?;

        let mut results: Vec<(u64, u64)> = Vec::new();
        let mut cursor: i64 = 0;
        let total = file_size as i64;
        let mut out_buf = [FILE_ALLOCATED_RANGE_BUFFER::default(); 64];
        const MAX_RANGES: usize = 2048;

        while cursor < total && results.len() < MAX_RANGES {
            let query = FILE_ALLOCATED_RANGE_BUFFER {
                FileOffset: cursor,
                Length: total - cursor,
            };
            let mut bytes_ret: u32 = 0;
            let call_res = DeviceIoControl(
                handle,
                FSCTL_QUERY_ALLOCATED_RANGES,
                Some(&query as *const _ as *const _),
                size_of::<FILE_ALLOCATED_RANGE_BUFFER>() as u32,
                Some(out_buf.as_mut_ptr() as *mut _),
                (out_buf.len() * size_of::<FILE_ALLOCATED_RANGE_BUFFER>()) as u32,
                Some(&mut bytes_ret),
                None,
            );
            let more_data = match call_res {
                Ok(()) => false,
                Err(e) if (e.code().0 as u32) == 0x8007_00EA => true, // ERROR_MORE_DATA (234)
                Err(e) => {
                    let _ = CloseHandle(handle);
                    return Err(e).with_context(|| {
                        format!("FSCTL_QUERY_ALLOCATED_RANGES failed for {}", path.display())
                    });
                }
            };
            let count = (bytes_ret as usize) / size_of::<FILE_ALLOCATED_RANGE_BUFFER>();
            if count == 0 {
                break;
            }
            for item in &out_buf[..count] {
                if item.Length > 0 && item.FileOffset >= 0 {
                    let off = item.FileOffset as u64;
                    let len = item.Length as u64;
                    results.push((off, len));
                    cursor = item.FileOffset.saturating_add(item.Length);
                }
            }
            if !more_data {
                break;
            }
        }
        let _ = CloseHandle(handle);
        Ok(results)
    }
}

