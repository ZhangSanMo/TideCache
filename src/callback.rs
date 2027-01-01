use std::mem::size_of;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::Arc;
use windows::core::PCWSTR;
use windows::Win32::Foundation::NTSTATUS;
use windows::Win32::Storage::CloudFilters::{
    CfExecute, CF_CALLBACK_INFO, CF_CALLBACK_PARAMETERS, CF_OPERATION_ACK_DEHYDRATE_FLAG_NONE,
    CF_OPERATION_INFO, CF_OPERATION_PARAMETERS, CF_OPERATION_PARAMETERS_0,
    CF_OPERATION_PARAMETERS_0_1, CF_OPERATION_TYPE_ACK_DEHYDRATE,
};

use crate::eviction::AccessTracker;
use crate::fetch_engine::{
    is_generic_host_image, normalize_process_label, send_transfer_error_raw, FetchEngine, FetchJob,
};
use crate::tbw::TbwCounter;
use crate::writeback::DirtyTracker;

const STATUS_SUCCESS: i32 = 0;
const STATUS_UNSUCCESSFUL: i32 = 0xC000_0001u32 as i32;
const ACK_DEHYDRATE_PARAM_SIZE: u32 =
    (std::mem::offset_of!(CF_OPERATION_PARAMETERS, Anonymous)
        + size_of::<CF_OPERATION_PARAMETERS_0_1>()) as u32;

pub struct CallbackContext {
    pub fetch_engine: Arc<FetchEngine>,
    pub dirty_tracker: Arc<DirtyTracker>,
    #[allow(dead_code)]
    pub verbose: bool,
}

impl CallbackContext {
    pub fn new(
        cold_store: PathBuf,
        num_workers: usize,
        ram_cache_mb: u64,
        dirty_tracker: Arc<DirtyTracker>,
        access_tracker: Arc<AccessTracker>,
        tbw: Arc<TbwCounter>,
        verbose: bool,
    ) -> Self {
        let fetch_engine = FetchEngine::new(
            cold_store,
            num_workers,
            ram_cache_mb,
            access_tracker,
            tbw,
            verbose,
        );
        Self {
            fetch_engine,
            dirty_tracker,
            verbose,
        }
    }
}

const MAX_PCWSTR_UNITS: usize = 1024;

unsafe fn pwstr_to_string(ptr: PCWSTR) -> Option<String> {
    if ptr.0.is_null() {
        return None;
    }
    let mut len = 0usize;
    while len < MAX_PCWSTR_UNITS && *ptr.0.add(len) != 0 {
        len += 1;
    }
    if len == 0 {
        return None;
    }
    let slice = std::slice::from_raw_parts(ptr.0, len);
    Some(String::from_utf16_lossy(slice))
}

pub unsafe extern "system" fn fetch_data_callback(
    callback_info: *const CF_CALLBACK_INFO,
    callback_parameters: *const CF_CALLBACK_PARAMETERS,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if callback_info.is_null() || callback_parameters.is_null() {
            return;
        }
        let info = &*callback_info;
        let params = &*callback_parameters;
        if info.CallbackContext.is_null() {
            return;
        }
        let ctx = &*(info.CallbackContext as *const CallbackContext);

        let fetch = params.Anonymous.FetchData;
        let required_offset = fetch.RequiredFileOffset as u64;
        let required_len = fetch.RequiredLength as u64;

        if info.FileIdentity.is_null() || info.FileIdentityLength == 0 {
            let _ = send_transfer_error_raw(
                info.ConnectionKey,
                info.TransferKey,
                info.RequestKey,
                required_offset as i64,
                required_len as i64,
            );
            return;
        }

        let id_slice = std::slice::from_raw_parts(
            info.FileIdentity as *const u8,
            info.FileIdentityLength as usize,
        );
        let rel_path = match std::str::from_utf8(id_slice) {
            Ok(s) => s.to_string(),
            Err(_) => {
                let _ = send_transfer_error_raw(
                    info.ConnectionKey,
                    info.TransferKey,
                    info.RequestKey,
                    required_offset as i64,
                    required_len as i64,
                );
                return;
            }
        };

        // ADR-0001: Only decode ProcessInfo strings in Cold Mode to detect Cold-Mode Penetration.
        // In Hot Mode, read only the integer ProcessId (zero syscalls / zero allocations)
        // for the fault-healing partial-fetch ring buffer.
        let (caller_process, caller_pid) = if ctx.fetch_engine.is_cold_mode() {
            if info.ProcessInfo.is_null() {
                (Some("<kernel/null>".to_string()), None)
            } else {
                let pinfo = &*info.ProcessInfo;
                let pid = if pinfo.ProcessId != 0 {
                    Some(pinfo.ProcessId)
                } else {
                    None
                };
                if pid == Some(4) {
                    (Some("<system:4>".to_string()), pid)
                } else {
                    let image_path = pwstr_to_string(pinfo.ImagePath);
                    let cmd_line = match image_path.as_deref() {
                        Some(img) if is_generic_host_image(img) => {
                            pwstr_to_string(pinfo.CommandLine)
                        }
                        _ => None,
                    };
                    let label = match image_path.as_deref().filter(|s| !s.trim().is_empty()) {
                        Some(img) => normalize_process_label(img, cmd_line.as_deref()),
                        None => "<kernel/null>".to_string(),
                    };
                    (Some(label), pid)
                }
            }
        } else {
            let pid = if info.ProcessInfo.is_null() {
                None
            } else {
                let p = (*info.ProcessInfo).ProcessId;
                if p != 0 { Some(p) } else { None }
            };
            (None, pid)
        };

        let job = FetchJob {
            rel_path,
            connection_key: info.ConnectionKey,
            transfer_key: info.TransferKey,
            request_key: info.RequestKey,
            required_offset,
            required_len,
            submit_seq: 0,
            caller_process,
            caller_pid,
            priority_hint: info.PriorityHint,
            enqueued_at: None,
        };

        if !ctx.fetch_engine.submit(job) {
            let _ = send_transfer_error_raw(
                info.ConnectionKey,
                info.TransferKey,
                info.RequestKey,
                required_offset as i64,
                required_len as i64,
            );
        }
    }));
}

pub unsafe extern "system" fn notify_dehydrate_callback(
    callback_info: *const CF_CALLBACK_INFO,
    _callback_parameters: *const CF_CALLBACK_PARAMETERS,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if callback_info.is_null() {
            return;
        }
        let info = &*callback_info;
        let mut status = STATUS_SUCCESS;

        // Dirty-file guard inside kernel dehydrate callback
        if !info.CallbackContext.is_null()
            && !info.FileIdentity.is_null()
            && info.FileIdentityLength > 0
        {
            let ctx = &*(info.CallbackContext as *const CallbackContext);
            let id_slice = std::slice::from_raw_parts(
                info.FileIdentity as *const u8,
                info.FileIdentityLength as usize,
            );
            if let Ok(rel_path) = std::str::from_utf8(id_slice) {
                if ctx.dirty_tracker.is_dirty(rel_path) {
                    ctx.dirty_tracker.record_blocked_dehydrate();
                    status = STATUS_UNSUCCESSFUL;
                    crate::tc_debug!(
                        "DEHYDRATE",
                        "dirty file refused in callback: {}",
                        rel_path
                    );
                }
            }
        }

        let op_info = CF_OPERATION_INFO {
            StructSize: size_of::<CF_OPERATION_INFO>() as u32,
            Type: CF_OPERATION_TYPE_ACK_DEHYDRATE,
            ConnectionKey: info.ConnectionKey,
            TransferKey: info.TransferKey,
            CorrelationVector: std::ptr::null(),
            SyncStatus: std::ptr::null(),
            RequestKey: info.RequestKey,
        };
        let mut op_params = CF_OPERATION_PARAMETERS {
            ParamSize: ACK_DEHYDRATE_PARAM_SIZE,
            Anonymous: CF_OPERATION_PARAMETERS_0 {
                AckDehydrate: CF_OPERATION_PARAMETERS_0_1 {
                    Flags: CF_OPERATION_ACK_DEHYDRATE_FLAG_NONE,
                    CompletionStatus: NTSTATUS(status),
                    FileIdentity: std::ptr::null(),
                    FileIdentityLength: 0,
                },
            },
        };
        let _ = CfExecute(&op_info, &mut op_params);
    }));
}

pub unsafe extern "system" fn cancel_fetch_data_callback(
    callback_info: *const CF_CALLBACK_INFO,
    callback_parameters: *const CF_CALLBACK_PARAMETERS,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if callback_info.is_null() || callback_parameters.is_null() {
            return;
        }
        let info = &*callback_info;
        let params = &*callback_parameters;
        if !info.CallbackContext.is_null() {
            let ctx = &*(info.CallbackContext as *const CallbackContext);
            let cf = params.Anonymous.Cancel.Anonymous.FetchData;
            let off = cf.FileOffset.max(0) as u64;
            let len = cf.Length.max(0) as u64;
            ctx.fetch_engine.cancel_range(info.TransferKey, off, len);
        }
    }));
}
