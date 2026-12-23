# Cloud Files API & Toolchain Gotchas

Verified findings on Windows 10 Pro (Build 19045) with Rust `x86_64-pc-windows-gnu` and `windows` crate `0.58`. Consult before editing CFAPI calls or dependencies.

## Session 0 restriction (`ERROR_CLOUD_FILE_ACCESS_DENIED` / os error 395)

- `cldflt.sys` denies non-`%SystemRoot%` processes in **Session 0** (Windows Services / background agents) from triggering hydration on unhydrated placeholders, returning `os error 395` at `CreateFileW`.
- Always run `tidecache` and its integration tests in an **interactive user desktop session** (e.g., user terminal or interactive scheduled task `/IT`).

## `CfExecute` parameter sizing

- `CF_OPERATION_PARAMETERS.ParamSize` is validated strictly by `cldapi.dll` per operation variant, not against `size_of::<CF_OPERATION_PARAMETERS>()`.
- Always compute exact variant size via `offset_of!(CF_OPERATION_PARAMETERS, Anonymous) + size_of::<VariantStruct>()` (e.g., `TRANSFER_DATA_PARAM_SIZE`, `ACK_DEHYDRATE_PARAM_SIZE`). Passing the full union size fails `CfExecute` and stalls the calling read thread.
- Register `CF_CALLBACK_TYPE_CANCEL_FETCH_DATA` alongside `CF_CALLBACK_TYPE_FETCH_DATA`.

## Dehydration (`CfDehydratePlaceholder`)

- Register the Sync Root with `CF_HYDRATION_POLICY_MODIFIER_AUTO_DEHYDRATION_ALLOWED` and handle `CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE` by acknowledging via `CfExecute(CF_OPERATION_TYPE_ACK_DEHYDRATE, STATUS_SUCCESS)`.
- Open the target placeholder with `CreateFileW` using `FILE_GENERIC_WRITE`, exclusive share mode (`FILE_SHARE_MODE(0)`), and `FILE_FLAG_OPEN_NO_RECALL`. Using `CfOpenFileWithOplock(..., CF_OPEN_FILE_FLAG_EXCLUSIVE)` without write access or while OS cache holds handles can block indefinitely.

## Provider isolation & hard-kill behavior

- Derive `ProviderId` GUID and `SyncRootIdentity` deterministically from the normalized `sync_root` path so multiple sandboxes or roots never collide.
- While a sync provider holds an active `CfConnectSyncRoot` connection, `cldflt.sys` denies `CfCreatePlaceholders` from *other* processes with `ERROR_CLOUD_FILE_ACCESS_DENIED (0x8007018B)`. Run live incremental `reconcile` inside the connected `mount` provider process (via `--reconcile-trigger` or `--reconcile-interval-secs`) so it shares the connection and live `DirtyTracker`.
- During concurrent or overlapping read-ahead, `CfExecute(TransferData)` can legitimately return `ERROR_CLOUD_FILE_REQUEST_CANCELED (0x8007018E)`. Count `0x8007018E` as a normal cancellation rather than an I/O error.
- In `CF_CALLBACK_TYPE_CANCEL_FETCH_DATA`, `CF_CALLBACK_INFO.RequestKey` is `0` on Windows 10 for `FETCH_DATA` operations. Never drop queued jobs by `RequestKey`; match by `(TransferKey, Cancel.FetchData.FileOffset, Cancel.FetchData.Length)` instead.
- Newly created plain files smaller than ~700 B stay **MFT-resident** on NTFS; even after `CfConvertToPlaceholder` + `CfDehydratePlaceholder`, `GetCompressedFileSizeW` still reports their tiny MFT-resident size (zero external cluster allocation). Non-resident files (`>= 4 KiB`) reclaim clusters down to `0 B`.
- Hard-killing (`TerminateProcess`) a `mount` process while an in-flight `CfExecute` callback is active can leave a kernel `WaitReason=Executive` thread on that volume's `cldflt.sys` instance until reboot. Use `--stop-file` for graceful `CfDisconnectSyncRoot` shutdown in normal operation, and wait for OS read-ahead callbacks to settle before testing crash recovery.
- Offline reads of an already-hydrated range must stay inside hydrated bounds (e.g., leaving trailing margin) or OS sequential read-ahead will cross into unhydrated bytes and block waiting for a provider.

## Unbuffered direct disk I/O (`FILE_FLAG_NO_BUFFERING`)

- `CreateFileW` with `FILE_FLAG_NO_BUFFERING` fails with `ERROR_INVALID_PARAMETER (0x80070057)` if `FILE_APPEND_DATA` is requested (which is included inside `FILE_GENERIC_WRITE`). Request explicit `FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES` (write) and `FILE_READ_DATA | FILE_READ_ATTRIBUTES` (read), and use `4 KiB`-aligned buffers, offsets, and lengths.

## GNU toolchain (`x86_64-pc-windows-gnu`) & Cargo dependencies

- Keep `clap` with `default-features = false` (omitting `color` / `anstream`) so Cargo does not pull `windows-sys v0.101+` with `raw-dylib`, which invokes `dlltool.exe` and fails without an external MinGW binutils setup.
- `windows v0.58` links via bundled `windows-targets` import libraries and builds cleanly with zero MSVC / Build Tools installed. Required features: `Win32_Foundation`, `Win32_Security`, `Win32_Storage_CloudFilters`, `Win32_Storage_FileSystem`, `Win32_System_IO`, `Win32_System_Threading`, `Win32_System_CorrelationVector`.
