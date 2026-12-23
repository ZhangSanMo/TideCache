use anyhow::{Context, Result};
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, NO_ERROR};
use windows::Win32::Storage::CloudFilters::{
    CfCreatePlaceholders, CfDehydratePlaceholder, CF_CREATE_FLAG_NONE, CF_DEHYDRATE_FLAG_NONE,
    CF_FS_METADATA, CF_PLACEHOLDER_CREATE_FLAG_DISABLE_ON_DEMAND_POPULATION,
    CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC, CF_PLACEHOLDER_CREATE_INFO,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetCompressedFileSizeW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_BASIC_INFO, FILE_FLAG_OPEN_NO_RECALL, FILE_GENERIC_WRITE, INVALID_FILE_SIZE,
    OPEN_EXISTING,
};

use crate::sync_root::to_wide;

pub struct SyncStats {
    pub dirs_created: usize,
    pub files_created: usize,
}

pub fn sync_placeholders(cold_store: &Path, sync_root: &Path) -> Result<SyncStats> {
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
    let base_wide = to_wide(current_sync_dir);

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
        let rel_bytes = rel_str.as_bytes();
        let name_wide = to_wide(&file_name);

        let sync_target = current_sync_dir.join(&file_name);

        if meta.is_dir() {
            if !sync_target.exists() {
                let mut create_info = [CF_PLACEHOLDER_CREATE_INFO {
                    RelativeFileName: PCWSTR(name_wide.as_ptr()),
                    FsMetadata: CF_FS_METADATA {
                        BasicInfo: FILE_BASIC_INFO {
                            CreationTime: meta.creation_time() as i64,
                            LastAccessTime: meta.last_access_time() as i64,
                            LastWriteTime: meta.last_write_time() as i64,
                            ChangeTime: meta.last_write_time() as i64,
                            FileAttributes: FILE_ATTRIBUTE_DIRECTORY.0,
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
                    .with_context(|| {
                        format!("CfCreatePlaceholders(dir) failed for {}", rel_str)
                    })?;
                }
                if create_info[0].Result.is_err() {
                    return Err(anyhow::anyhow!(
                        "dir placeholder entry failed for {}: {:?}",
                        rel_str,
                        create_info[0].Result
                    ));
                }
                stats.dirs_created += 1;
            }
            sync_dir_recursive(cold_root, &cold_path, &sync_target, stats)?;
        } else if meta.is_file() {
            if !sync_target.exists() {
                let mut create_info = [CF_PLACEHOLDER_CREATE_INFO {
                    RelativeFileName: PCWSTR(name_wide.as_ptr()),
                    FsMetadata: CF_FS_METADATA {
                        BasicInfo: FILE_BASIC_INFO {
                            CreationTime: meta.creation_time() as i64,
                            LastAccessTime: meta.last_access_time() as i64,
                            LastWriteTime: meta.last_write_time() as i64,
                            ChangeTime: meta.last_write_time() as i64,
                            FileAttributes: FILE_ATTRIBUTE_NORMAL.0,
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
                    .with_context(|| {
                        format!("CfCreatePlaceholders(file) failed for {}", rel_str)
                    })?;
                }
                if create_info[0].Result.is_err() {
                    return Err(anyhow::anyhow!(
                        "file placeholder entry failed for {}: {:?}",
                        rel_str,
                        create_info[0].Result
                    ));
                }
                stats.files_created += 1;
            }
        }
    }

    Ok(())
}

pub fn dehydrate_placeholder(path: &Path, offset: i64, length: i64) -> Result<()> {
    let path_wide = to_wide(path);
    unsafe {
        let handle = CreateFileW(
            PCWSTR(path_wide.as_ptr()),
            FILE_GENERIC_WRITE.0,
            windows::Win32::Storage::FileSystem::FILE_SHARE_MODE(0),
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
            anyhow::bail!(
                "GetCompressedFileSizeW failed for {}: {:?}",
                path.display(),
                err
            );
        }
    }
    Ok(((high as u64) << 32) | (low as u64))
}
