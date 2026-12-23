use anyhow::{bail, Context, Result};
use std::mem::size_of;
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, NO_ERROR};
use windows::Win32::Storage::CloudFilters::{
    CfConvertToPlaceholder, CfCreatePlaceholders, CfDehydratePlaceholder, CfGetPlaceholderInfo,
    CfSetInSyncState, CfUpdatePlaceholder, CF_CONVERT_FLAG_MARK_IN_SYNC, CF_CREATE_FLAG_NONE,
    CF_DEHYDRATE_FLAG_NONE, CF_FS_METADATA, CF_IN_SYNC_STATE_IN_SYNC,
    CF_IN_SYNC_STATE_NOT_IN_SYNC, CF_PLACEHOLDER_BASIC_INFO,
    CF_PLACEHOLDER_CREATE_FLAG_DISABLE_ON_DEMAND_POPULATION,
    CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC, CF_PLACEHOLDER_CREATE_INFO,
    CF_PLACEHOLDER_INFO_BASIC, CF_SET_IN_SYNC_FLAG_NONE, CF_UPDATE_FLAG_DEHYDRATE,
    CF_UPDATE_FLAG_MARK_IN_SYNC,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetCompressedFileSizeW, GetFileAttributesW, SetFileAttributesW,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED,
    FILE_BASIC_INFO, FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_OPEN_NO_RECALL, FILE_GENERIC_WRITE,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_WRITE_ATTRIBUTES, INVALID_FILE_ATTRIBUTES, INVALID_FILE_SIZE, OPEN_EXISTING,
};

use crate::sync_root::to_wide;
use crate::writeback::DirtyTracker;

pub struct SyncStats {
    pub dirs_created: usize,
    pub files_created: usize,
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
        let cold_path = entry.path();
        let file_name = entry.file_name();
        let meta = entry.metadata()?;
        let rel_path = cold_path
            .strip_prefix(cold_root)
            .context("strip_prefix failed")?;
        let rel_str = rel_path.to_string_lossy().replace('/', "\\");
        let sync_target = current_sync_dir.join(&file_name);

        if meta.is_dir() {
            if !sync_target.exists() {
                create_dir_placeholder(current_sync_dir, &file_name, &meta, &rel_str)?;
                stats.dirs_created += 1;
            }
            sync_dir_recursive(cold_root, &cold_path, &sync_target, stats)?;
        } else if meta.is_file() {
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
    let base_wide = to_wide(parent_sync_dir);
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
    let base_wide = to_wide(parent_sync_dir);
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
                FileAttributes: (FILE_ATTRIBUTE_NORMAL | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED).0,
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
/// `CfCreatePlaceholders` strips this bit from `CF_FS_METADATA.BasicInfo.FileAttributes`.
/// Prevents Windows Search Indexer from crawling and silently hydrating placeholders.
pub fn mark_not_content_indexed(path: &Path) {
    let path_wide = to_wide(path);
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

/// Query kernel Cloud Files placeholder InSync state without triggering hydration.
pub fn is_placeholder_in_sync(path: &Path) -> Result<bool> {
    let path_wide = to_wide(path);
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

pub fn set_in_sync(path: &Path, in_sync: bool) -> Result<()> {
    let path_wide = to_wide(path);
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

        let res = CfSetInSyncState(handle, state, CF_SET_IN_SYNC_FLAG_NONE, None);
        let _ = CloseHandle(handle);
        res.with_context(|| format!("CfSetInSyncState failed for {}", path.display()))?;
    }
    Ok(())
}

/// Convert a newly created plain file in Sync Root into an InSync placeholder
/// after its contents have been safely written back to HDD.
pub fn convert_to_in_sync_placeholder(path: &Path, rel_str: &str) -> Result<()> {
    let path_wide = to_wide(path);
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
    Ok(())
}

/// Refresh placeholder metadata from updated HDD source and dehydrate stale SSD cache.
pub fn update_placeholder_from_cold(
    cold_path: &Path,
    sync_path: &Path,
    rel_str: &str,
) -> Result<()> {
    let meta = std::fs::metadata(cold_path)?;
    let path_wide = to_wide(sync_path);
    let rel_bytes = rel_str.as_bytes();

    let fs_meta = CF_FS_METADATA {
        BasicInfo: FILE_BASIC_INFO {
            CreationTime: meta.creation_time() as i64,
            LastAccessTime: meta.last_access_time() as i64,
            LastWriteTime: meta.last_write_time() as i64,
            ChangeTime: meta.last_write_time() as i64,
            FileAttributes: (FILE_ATTRIBUTE_NORMAL | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED).0,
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
    let path_wide = to_wide(path);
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

pub fn get_compressed_file_size(path: &Path) -> Result<u64> {
    let path_wide = to_wide(path);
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
