use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows::core::{GUID, PCWSTR};
use windows::Win32::Storage::CloudFilters::{
    CfConnectSyncRoot, CfDisconnectSyncRoot, CfRegisterSyncRoot, CfUnregisterSyncRoot,
    CF_CALLBACK_REGISTRATION, CF_CALLBACK_TYPE_CANCEL_FETCH_DATA, CF_CALLBACK_TYPE_FETCH_DATA,
    CF_CALLBACK_TYPE_NONE, CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE, CF_CONNECTION_KEY,
    CF_CONNECT_FLAG_NONE, CF_HARDLINK_POLICY_NONE, CF_HYDRATION_POLICY,
    CF_HYDRATION_POLICY_MODIFIER_AUTO_DEHYDRATION_ALLOWED, CF_HYDRATION_POLICY_PARTIAL,
    CF_INSYNC_POLICY_NONE, CF_PLACEHOLDER_MANAGEMENT_POLICY_DEFAULT, CF_POPULATION_POLICY,
    CF_POPULATION_POLICY_FULL, CF_POPULATION_POLICY_MODIFIER_NONE, CF_REGISTER_FLAG_NONE,
    CF_SYNC_POLICIES, CF_SYNC_REGISTRATION,
};

use crate::callback::{
    cancel_fetch_data_callback, fetch_data_callback, notify_dehydrate_callback, CallbackContext,
};

pub fn to_wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// Deterministically derive a Provider GUID from the sync root path so each
/// sync root has its own isolated provider identity across restarts.
fn provider_guid_for_path(sync_root: &Path) -> GUID {
    let norm = sync_root.to_string_lossy().to_lowercase();
    let hash = Sha256::digest(format!("TideCache:v1:{}", norm).as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hash[..16]);
    GUID::from_u128(u128::from_be_bytes(bytes))
}

pub fn register_sync_root(sync_root: &Path) -> Result<()> {
    std::fs::create_dir_all(sync_root)
        .with_context(|| format!("failed to create sync root dir: {}", sync_root.display()))?;

    let root_wide = to_wide(sync_root);
    let provider_name = to_wide("TideCache");
    let provider_version = to_wide("0.1.0");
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
            Primary: CF_POPULATION_POLICY_FULL,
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
    let root_wide = to_wide(sync_root);
    unsafe {
        CfUnregisterSyncRoot(PCWSTR(root_wide.as_ptr()))
            .with_context(|| format!("CfUnregisterSyncRoot failed for {}", sync_root.display()))?;
    }
    Ok(())
}

pub struct SyncConnection {
    key: CF_CONNECTION_KEY,
    ctx_ptr: *mut CallbackContext,
}

impl SyncConnection {
    pub fn connect(sync_root: &Path, ctx: CallbackContext) -> Result<Self> {
        let root_wide = to_wide(sync_root);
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
                CF_CONNECT_FLAG_NONE,
            )
        };

        match key {
            Ok(k) => Ok(Self { key: k, ctx_ptr }),
            Err(e) => {
                unsafe {
                    drop(Box::from_raw(ctx_ptr));
                }
                Err(e).with_context(|| {
                    format!("CfConnectSyncRoot failed for {}", sync_root.display())
                })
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
