use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::mem::size_of;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use windows::Win32::Foundation::NTSTATUS;
use windows::Win32::Storage::CloudFilters::{
    CfExecute, CF_CALLBACK_INFO, CF_CALLBACK_PARAMETERS, CF_OPERATION_ACK_DEHYDRATE_FLAG_NONE,
    CF_OPERATION_INFO, CF_OPERATION_PARAMETERS, CF_OPERATION_PARAMETERS_0,
    CF_OPERATION_PARAMETERS_0_1, CF_OPERATION_PARAMETERS_0_6, CF_OPERATION_TYPE_ACK_DEHYDRATE,
    CF_OPERATION_TYPE_TRANSFER_DATA,
};

const CHUNK_SIZE: usize = 1024 * 1024; // 1 MiB transfer chunks
const STATUS_SUCCESS: i32 = 0;
const STATUS_UNSUCCESSFUL: i32 = 0xC000_0001u32 as i32;
const TRANSFER_DATA_PARAM_SIZE: u32 =
    (std::mem::offset_of!(CF_OPERATION_PARAMETERS, Anonymous)
        + size_of::<CF_OPERATION_PARAMETERS_0_6>()) as u32;
const ACK_DEHYDRATE_PARAM_SIZE: u32 =
    (std::mem::offset_of!(CF_OPERATION_PARAMETERS, Anonymous)
        + size_of::<CF_OPERATION_PARAMETERS_0_1>()) as u32;

pub struct CallbackContext {
    pub cold_store: PathBuf,
    pub fetch_calls: AtomicU64,
    pub bytes_transferred: AtomicU64,
    pub verbose: bool,
}

impl CallbackContext {
    pub fn new(cold_store: PathBuf, verbose: bool) -> Self {
        Self {
            cold_store,
            fetch_calls: AtomicU64::new(0),
            bytes_transferred: AtomicU64::new(0),
            verbose,
        }
    }
}

pub unsafe extern "system" fn fetch_data_callback(
    callback_info: *const CF_CALLBACK_INFO,
    callback_parameters: *const CF_CALLBACK_PARAMETERS,
) {
    if callback_info.is_null() || callback_parameters.is_null() {
        return;
    }

    let info = &*callback_info;
    let params = &*callback_parameters;

    if info.CallbackContext.is_null() {
        return;
    }
    let ctx = &*(info.CallbackContext as *const CallbackContext);
    ctx.fetch_calls.fetch_add(1, Ordering::Relaxed);

    let fetch = params.Anonymous.FetchData;
    let required_offset = fetch.RequiredFileOffset as u64;
    let required_len = fetch.RequiredLength as u64;

    let result = handle_fetch(info, ctx, required_offset, required_len);
    if let Err(err) = result {
        eprintln!("[TideCache][FETCH_DATA][ERROR] {err:#}");
        let _ = send_transfer_error(info, required_offset as i64, required_len as i64);
    }
}

unsafe fn handle_fetch(
    info: &CF_CALLBACK_INFO,
    ctx: &CallbackContext,
    required_offset: u64,
    required_len: u64,
) -> anyhow::Result<()> {
    if info.FileIdentity.is_null() || info.FileIdentityLength == 0 {
        anyhow::bail!("missing FileIdentity in FETCH_DATA callback");
    }

    let id_slice = std::slice::from_raw_parts(
        info.FileIdentity as *const u8,
        info.FileIdentityLength as usize,
    );
    let rel_path = std::str::from_utf8(id_slice)?;
    let source_path = ctx.cold_store.join(rel_path);

    if ctx.verbose {
        eprintln!(
            "[TideCache][FETCH_DATA] file={} offset={} len={}",
            rel_path, required_offset, required_len
        );
    }

    let mut file = File::open(&source_path)?;
    file.seek(SeekFrom::Start(required_offset))?;

    let mut buf = vec![0u8; CHUNK_SIZE.min(required_len.max(1) as usize)];
    let mut remaining = required_len;
    let mut current_offset = required_offset;

    while remaining > 0 {
        let to_read = (remaining as usize).min(buf.len());
        let mut filled = 0usize;
        while filled < to_read {
            let n = file.read(&mut buf[filled..to_read])?;
            if n == 0 {
                break;
            }
            filled += n;
        }

        if filled == 0 {
            anyhow::bail!(
                "unexpected EOF reading {} at offset {}",
                source_path.display(),
                current_offset
            );
        }

        let op_info = CF_OPERATION_INFO {
            StructSize: size_of::<CF_OPERATION_INFO>() as u32,
            Type: CF_OPERATION_TYPE_TRANSFER_DATA,
            ConnectionKey: info.ConnectionKey,
            TransferKey: info.TransferKey,
            CorrelationVector: std::ptr::null(),
            SyncStatus: std::ptr::null(),
            RequestKey: info.RequestKey,
        };

        let mut op_params = CF_OPERATION_PARAMETERS {
            ParamSize: TRANSFER_DATA_PARAM_SIZE,
            Anonymous: CF_OPERATION_PARAMETERS_0 {
                TransferData: CF_OPERATION_PARAMETERS_0_6 {
                    Flags: windows::Win32::Storage::CloudFilters::CF_OPERATION_TRANSFER_DATA_FLAG_NONE,
                    CompletionStatus: NTSTATUS(STATUS_SUCCESS),
                    Buffer: buf.as_ptr() as *const _,
                    Offset: current_offset as i64,
                    Length: filled as i64,
                },
            },
        };

        CfExecute(&op_info, &mut op_params)?;

        ctx.bytes_transferred
            .fetch_add(filled as u64, Ordering::Relaxed);
        current_offset += filled as u64;
        remaining -= filled as u64;
    }

    Ok(())
}

unsafe fn send_transfer_error(
    info: &CF_CALLBACK_INFO,
    offset: i64,
    length: i64,
) -> windows::core::Result<()> {
    let op_info = CF_OPERATION_INFO {
        StructSize: size_of::<CF_OPERATION_INFO>() as u32,
        Type: CF_OPERATION_TYPE_TRANSFER_DATA,
        ConnectionKey: info.ConnectionKey,
        TransferKey: info.TransferKey,
        CorrelationVector: std::ptr::null(),
        SyncStatus: std::ptr::null(),
        RequestKey: info.RequestKey,
    };

    let mut op_params = CF_OPERATION_PARAMETERS {
        ParamSize: TRANSFER_DATA_PARAM_SIZE,
        Anonymous: CF_OPERATION_PARAMETERS_0 {
            TransferData: CF_OPERATION_PARAMETERS_0_6 {
                Flags: windows::Win32::Storage::CloudFilters::CF_OPERATION_TRANSFER_DATA_FLAG_NONE,
                CompletionStatus: NTSTATUS(STATUS_UNSUCCESSFUL),
                Buffer: std::ptr::null(),
                Offset: offset,
                Length: length,
            },
        },
    };

    CfExecute(&op_info, &mut op_params)
}

pub unsafe extern "system" fn notify_dehydrate_callback(
    callback_info: *const CF_CALLBACK_INFO,
    _callback_parameters: *const CF_CALLBACK_PARAMETERS,
) {
    if callback_info.is_null() {
        return;
    }
    let info = &*callback_info;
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
                CompletionStatus: NTSTATUS(STATUS_SUCCESS),
                FileIdentity: std::ptr::null(),
                FileIdentityLength: 0,
            },
        },
    };
    let _ = CfExecute(&op_info, &mut op_params);
}

pub unsafe extern "system" fn cancel_fetch_data_callback(
    callback_info: *const CF_CALLBACK_INFO,
    _callback_parameters: *const CF_CALLBACK_PARAMETERS,
) {
    if callback_info.is_null() {
        return;
    }
    let info = &*callback_info;
    if !info.CallbackContext.is_null() {
        let ctx = &*(info.CallbackContext as *const CallbackContext);
        if ctx.verbose {
            eprintln!("[TideCache][CANCEL_FETCH_DATA] received");
        }
    }
}
