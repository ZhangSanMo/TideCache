use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::core::{GUID, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, BOOL, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::Storage::CloudFilters::{
    CfConnectSyncRoot, CfDisconnectSyncRoot, CfRegisterSyncRoot, CfUnregisterSyncRoot,
    CF_CALLBACK_REGISTRATION, CF_CALLBACK_TYPE_CANCEL_FETCH_DATA, CF_CALLBACK_TYPE_FETCH_DATA,
    CF_CALLBACK_TYPE_NONE, CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE, CF_CONNECTION_KEY,
    CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO, CF_HARDLINK_POLICY_NONE, CF_HYDRATION_POLICY,
    CF_HYDRATION_POLICY_MODIFIER_AUTO_DEHYDRATION_ALLOWED, CF_HYDRATION_POLICY_PARTIAL,
    CF_INSYNC_POLICY_NONE, CF_PLACEHOLDER_MANAGEMENT_POLICY_DEFAULT, CF_POPULATION_POLICY,
    CF_POPULATION_POLICY_ALWAYS_FULL, CF_POPULATION_POLICY_MODIFIER_NONE, CF_REGISTER_FLAG_NONE,
    CF_SYNC_POLICIES, CF_SYNC_REGISTRATION,
};
use windows::Win32::System::Console::{
    SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT, CTRL_LOGOFF_EVENT,
    CTRL_SHUTDOWN_EVENT,
};
use windows::Win32::System::Threading::CreateMutexW;

use crate::callback::{
    cancel_fetch_data_callback, fetch_data_callback, notify_dehydrate_callback, CallbackContext,
};

static CTRL_SHUTDOWN_FLAG: AtomicBool = AtomicBool::new(false);
static CTRL_HANDLER_INSTALLED: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT
        | CTRL_SHUTDOWN_EVENT => {
            CTRL_SHUTDOWN_FLAG.store(true, Ordering::SeqCst);
            BOOL(1)
        }
        _ => BOOL(0),
    }
}

/// Register a Win32 console/session control handler so Ctrl+C, window close, logoff,
/// and Windows shutdown trigger graceful drain + writeback flush + CfDisconnectSyncRoot.
pub fn install_ctrl_handler() -> &'static AtomicBool {
    if !CTRL_HANDLER_INSTALLED.swap(true, Ordering::SeqCst) {
        CTRL_SHUTDOWN_FLAG.store(false, Ordering::SeqCst);
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), true);
        }
    }
    &CTRL_SHUTDOWN_FLAG
}

pub fn to_wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// Convert a filesystem path to a null-terminated UTF-16 buffer, automatically adding
/// the `\\?\` extended-length prefix when an absolute path approaches `MAX_PATH` (248+ chars).
pub fn to_wide_path(path: &Path) -> Vec<u16> {
    let raw = path.as_os_str();
    let utf16_len = raw.encode_wide().count();
    if utf16_len >= 248 {
        if let Some(s) = path.to_str() {
            if !s.starts_with(r"\\?\") {
                if let Some(rest) = s.strip_prefix(r"\\") {
                    let extended = format!(r"\\?\UNC\{}", rest.replace('/', "\\"));
                    return extended.encode_utf16().chain(std::iter::once(0)).collect();
                } else if path.is_absolute() {
                    let extended = format!(r"\\?\{}", s.replace('/', "\\"));
                    return extended.encode_utf16().chain(std::iter::once(0)).collect();
                }
            }
        }
    }
    raw.encode_wide().chain(std::iter::once(0)).collect()
}

/// Deterministically derive a Provider GUID from the sync root path so each
/// sync root has its own isolated provider identity across restarts.
pub fn provider_guid_for_path(sync_root: &Path) -> GUID {
    let norm = sync_root
        .to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase();
    let hash = Sha256::digest(format!("TideCache:v1:{}", norm).as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hash[..16]);
    GUID::from_u128(u128::from_be_bytes(bytes))
}

/// Process-wide single-instance guard per Sync Root using a Win32 Named Mutex.
/// Prevents two `tidecache mount` processes from colliding on the same Sync Root.
pub struct InstanceGuard {
    handle: HANDLE,
}

impl InstanceGuard {
    pub fn acquire(sync_root: &Path) -> Result<Self> {
        let norm = sync_root
            .to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase();
        let hash = Sha256::digest(format!("TideCache:mutex:v1:{}", norm).as_bytes());
        let hex: String = hash[..16].iter().map(|b| format!("{:02x}", b)).collect();
        let name = format!("Local\\TideCache_{}", hex);
        let name_wide = to_wide(&name);

        let handle = unsafe {
            CreateMutexW(None, false, PCWSTR(name_wide.as_ptr()))
                .with_context(|| format!("CreateMutexW failed for {}", sync_root.display()))?
        };
        let last_err = unsafe { GetLastError() };
        if last_err == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(handle);
            }
            bail!(
                "Another TideCache instance is already mounted on {}",
                sync_root.display()
            );
        }
        Ok(Self { handle })
    }
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

pub fn register_sync_root(sync_root: &Path) -> Result<()> {
    std::fs::create_dir_all(sync_root)
        .with_context(|| format!("failed to create sync root dir: {}", sync_root.display()))?;

    let root_wide = to_wide_path(sync_root);
    let provider_name = to_wide("TideCache");
    let provider_version = to_wide(env!("CARGO_PKG_VERSION"));
    let identity_str = format!("TideCache:{}", sync_root.to_string_lossy().to_lowercase());
    let identity_bytes = identity_str.as_bytes();
    let provider_guid = provider_guid_for_path(sync_root);

    let registration = CF_SYNC_REGISTRATION {
        StructSize: size_of::<CF_SYNC_REGISTRATION>() as u32,
        ProviderName: PCWSTR(provider_name.as_ptr()),
        ProviderVersion: PCWSTR(provider_version.as_ptr()),
        SyncRootIdentity: identity_bytes.as_ptr() as *const _,
        SyncRootIdentityLength: identity_bytes.len() as u32,
        FileIdentity: std::ptr::null(),
        FileIdentityLength: 0,
        ProviderId: provider_guid,
    };

    let policies = CF_SYNC_POLICIES {
        StructSize: size_of::<CF_SYNC_POLICIES>() as u32,
        Hydration: CF_HYDRATION_POLICY {
            Primary: CF_HYDRATION_POLICY_PARTIAL,
            Modifier: CF_HYDRATION_POLICY_MODIFIER_AUTO_DEHYDRATION_ALLOWED,
        },
        Population: CF_POPULATION_POLICY {
            Primary: CF_POPULATION_POLICY_ALWAYS_FULL,
            Modifier: CF_POPULATION_POLICY_MODIFIER_NONE,
        },
        InSync: CF_INSYNC_POLICY_NONE,
        HardLink: CF_HARDLINK_POLICY_NONE,
        PlaceholderManagement: CF_PLACEHOLDER_MANAGEMENT_POLICY_DEFAULT,
    };

    unsafe {
        CfRegisterSyncRoot(
            PCWSTR(root_wide.as_ptr()),
            &registration,
            &policies,
            CF_REGISTER_FLAG_NONE,
        )
        .with_context(|| format!("CfRegisterSyncRoot failed for {}", sync_root.display()))?;
    }

    Ok(())
}

pub fn unregister_sync_root(sync_root: &Path) -> Result<()> {
    let root_wide = to_wide_path(sync_root);
    unsafe {
        CfUnregisterSyncRoot(PCWSTR(root_wide.as_ptr()))
            .with_context(|| format!("CfUnregisterSyncRoot failed for {}", sync_root.display()))?;
    }
    Ok(())
}

pub fn format_cf_connect_error(sync_root: &Path, err: &windows::core::Error) -> String {
    let code = err.code().0 as u32;
    let hint = match code {
        0x80070002 => {
            if !sync_root.exists() {
                "Sync Root 目录不存在（可先创建目录并注册，或在界面中重新配置路径）"
            } else {
                "Sync Root 目录尚未注册为 Cloud Files Sync Root（需先执行注册）"
            }
        }
        0x8007018B => "该目录尚未注册为 Cloud Files Sync Root（需先执行注册）",
        0x8007017A => {
            "该 Sync Root 已被另一个 TideCache 实例（或另一个 Windows 会话）占用，请先退出已有实例后再启动"
        }
        0x80070005 | 0x80070187 | 0x8007018A => {
            "Cloud Files 拒绝访问（请确认以普通用户桌面会话运行，而非管理员或 Session 0 服务）"
        }
        _ => "请检查 Sync Root 路径及 Cloud Files 注册状态",
    };
    format!(
        "CfConnectSyncRoot failed for {}: {} ({:#010x})\n{}",
        sync_root.display(),
        err.message(),
        code,
        hint
    )
}

pub fn is_sync_root_unregistered_msg(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("0x80070002") || lower.contains("0x8007018b")
}

pub struct SyncConnection {
    key: CF_CONNECTION_KEY,
    ctx_ptr: *mut CallbackContext,
}

impl SyncConnection {
    pub fn connect(sync_root: &Path, ctx: CallbackContext) -> Result<Self> {
        let root_wide = to_wide_path(sync_root);
        let ctx_ptr = Box::into_raw(Box::new(ctx));

        let callback_table = [
            CF_CALLBACK_REGISTRATION {
                Type: CF_CALLBACK_TYPE_FETCH_DATA,
                Callback: Some(fetch_data_callback),
            },
            CF_CALLBACK_REGISTRATION {
                Type: CF_CALLBACK_TYPE_CANCEL_FETCH_DATA,
                Callback: Some(cancel_fetch_data_callback),
            },
            CF_CALLBACK_REGISTRATION {
                Type: CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE,
                Callback: Some(notify_dehydrate_callback),
            },
            CF_CALLBACK_REGISTRATION {
                Type: CF_CALLBACK_TYPE_NONE,
                Callback: None,
            },
        ];

        let key = unsafe {
            CfConnectSyncRoot(
                PCWSTR(root_wide.as_ptr()),
                callback_table.as_ptr(),
                Some(ctx_ptr as *const _),
                CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO,
            )
        };

        match key {
            Ok(k) => Ok(Self { key: k, ctx_ptr }),
            Err(e) => {
                unsafe {
                    drop(Box::from_raw(ctx_ptr));
                }
                let formatted = format_cf_connect_error(sync_root, &e);
                Err(e).context(formatted)
            }
        }
    }

    #[allow(dead_code)]
    pub fn context(&self) -> &CallbackContext {
        unsafe { &*self.ctx_ptr }
    }

    #[allow(dead_code)]
    pub fn disconnect(self) -> Result<()> {
        let res = unsafe { CfDisconnectSyncRoot(self.key) };
        let ctx_ptr = self.ctx_ptr;
        std::mem::forget(self);
        unsafe {
            drop(Box::from_raw(ctx_ptr));
        }
        res.context("CfDisconnectSyncRoot failed")?;
        Ok(())
    }
}

impl Drop for SyncConnection {
    fn drop(&mut self) {
        unsafe {
            let _ = CfDisconnectSyncRoot(self.key);
            drop(Box::from_raw(self.ctx_ptr));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_to_wide_path_long_path_prefix() {
        let short = Path::new(r"E:\TideCache\a.txt");
        let short_w = to_wide_path(short);
        let short_s = String::from_utf16_lossy(&short_w[..short_w.len() - 1]);
        assert_eq!(short_s, r"E:\TideCache\a.txt");

        let long_seg = "a".repeat(260);
        let long = Path::new(r"E:\TideCache").join(&long_seg);
        let long_w = to_wide_path(&long);
        let long_s = String::from_utf16_lossy(&long_w[..long_w.len() - 1]);
        assert!(long_s.starts_with(r"\\?\E:\TideCache\"));
    }

    #[test]
    fn test_format_cf_connect_error_hints() {
        let sr = Path::new(r"E:\TideCacheRoot");
        let e_conflict =
            windows::core::Error::new(windows::core::HRESULT(0x8007017Au32 as i32), "in use");
        let msg_conflict = format_cf_connect_error(sr, &e_conflict);
        assert!(msg_conflict.contains("0x8007017a"));
        assert!(msg_conflict.contains("占用") || msg_conflict.contains("Windows 会话"));
        assert!(!is_sync_root_unregistered_msg(&msg_conflict));

        let e_unreg =
            windows::core::Error::new(windows::core::HRESULT(0x8007018Bu32 as i32), "unreg");
        let msg_unreg = format_cf_connect_error(sr, &e_unreg);
        assert!(msg_unreg.contains("尚未注册"));
        assert!(is_sync_root_unregistered_msg(&msg_unreg));

        let e_perm =
            windows::core::Error::new(windows::core::HRESULT(0x80070005u32 as i32), "denied");
        let msg_perm = format_cf_connect_error(sr, &e_perm);
        assert!(msg_perm.contains("Session 0"));
    }
}
