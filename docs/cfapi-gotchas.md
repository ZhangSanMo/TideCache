# Cloud Files API & Toolchain Gotchas

Verified findings on Windows 10 Pro (Build 19045) with Rust `x86_64-pc-windows-gnu` and `windows` crate `0.58`. Consult before editing CFAPI calls or dependencies.

## Session 0 restriction (`ERROR_CLOUD_FILE_ACCESS_DENIED` / os error 395)

- `cldflt.sys` denies non-`%SystemRoot%` processes in **Session 0** (Windows Services / background agents) from triggering hydration on unhydrated placeholders, returning `os error 395` at `CreateFileW`.
- Always run `tidecache` and its integration tests in an **interactive user desktop session** (e.g., user terminal or interactive scheduled task `/IT`).

## `CfExecute` parameter sizing

- `CF_OPERATION_PARAMETERS.ParamSize` is validated strictly by `cldapi.dll` per operation variant, not against `size_of::<CF_OPERATION_PARAMETERS>()`.
- Always compute exact variant size via `offset_of!(CF_OPERATION_PARAMETERS, Anonymous) + size_of::<VariantStruct>()` (e.g., `TRANSFER_DATA_PARAM_SIZE`, `ACK_DEHYDRATE_PARAM_SIZE`). Passing the full union size fails `CfExecute` and stalls the calling read thread.
- Register `CF_CALLBACK_TYPE_CANCEL_FETCH_DATA` alongside `CF_CALLBACK_TYPE_FETCH_DATA`.
- With `CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO`, `CF_CALLBACK_INFO.ProcessInfo` is valid only for the duration of the callback (copy/intern before queuing), can be `null` for kernel/cache-manager reads, and supplies `ImagePath` as an NT device path (e.g., `\Device\HarddiskVolume4\...`, not a DOS drive letter).

## Dehydration (`CfDehydratePlaceholder`)

- Register the Sync Root with `CF_HYDRATION_POLICY_MODIFIER_AUTO_DEHYDRATION_ALLOWED` and handle `CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE` by acknowledging via `CfExecute(CF_OPERATION_TYPE_ACK_DEHYDRATE, STATUS_SUCCESS)`.
- Open the target placeholder with `CreateFileW` using `FILE_GENERIC_WRITE`, exclusive share mode (`FILE_SHARE_MODE(0)`), and `FILE_FLAG_OPEN_NO_RECALL`. Using `CfOpenFileWithOplock(..., CF_OPEN_FILE_FLAG_EXCLUSIVE)` without write access or while OS cache holds handles can block indefinitely.

## Provider isolation & hard-kill behavior

- Register the Sync Root with `CF_POPULATION_POLICY_ALWAYS_FULL` (not `CF_POPULATION_POLICY_FULL`). With `CF_POPULATION_POLICY_FULL` and no `FETCH_PLACEHOLDERS` callback, creating a new file directly inside the root Sync Root directory (or looking up a missing root-level name) deadlocks the directory in `cldflt.sys` (`FLT_E_INVALID_NAME_REQUEST` / `0x801F0005` on disconnect). `CF_POPULATION_POLICY_ALWAYS_FULL` tells `cldflt.sys` that all placeholders are pre-populated and eliminates root-level hangs.
- Derive `ProviderId` GUID and `SyncRootIdentity` deterministically from the normalized `sync_root` path so multiple sandboxes or roots never collide.
- While a sync provider holds an active `CfConnectSyncRoot` connection, `cldflt.sys` denies `CfCreatePlaceholders` from *other* processes with `ERROR_CLOUD_FILE_ACCESS_DENIED (0x8007018B)`. Run live incremental `reconcile` inside the connected `mount` provider process (via `--reconcile-trigger` or `--reconcile-interval-secs`) so it shares the connection and live `DirtyTracker`.
- During concurrent or overlapping read-ahead, `CfExecute(TransferData)` can legitimately return `ERROR_CLOUD_FILE_REQUEST_CANCELED (0x8007018E)`. Count `0x8007018E` as a normal cancellation rather than an I/O error.
- In `CF_CALLBACK_TYPE_CANCEL_FETCH_DATA`, `CF_CALLBACK_INFO.RequestKey` is `0` on Windows 10 for `FETCH_DATA` operations. Never drop queued jobs by `RequestKey`; match by `(TransferKey, Cancel.FetchData.FileOffset, Cancel.FetchData.Length)` instead. Because `TransferKey` is reused across sequential requests on the same open file, track a shared monotonic `event_seq` between `submit()` and `cancel_range()` and only abort **speculative tail chunks** from cancels newer than `job.submit_seq`—otherwise a stale tombstone silently drops a later `FETCH_DATA` and stalls the reader.
- Newly created plain files smaller than ~700 B stay **MFT-resident** on NTFS; even after `CfConvertToPlaceholder` + `CfDehydratePlaceholder`, `GetCompressedFileSizeW` still reports their tiny MFT-resident size (zero external cluster allocation). Non-resident files (`>= 4 KiB`) reclaim clusters down to `0 B`.
- `CfCreatePlaceholders` strips `FILE_ATTRIBUTE_NOT_CONTENT_INDEXED` from `CF_FS_METADATA.BasicInfo.FileAttributes` on Win10 19045. Apply `FILE_ATTRIBUTE_NOT_CONTENT_INDEXED` via `SetFileAttributesW` right after placeholder creation to keep Windows Search Indexer from silently hydrating placeholders.
- NTFS sparse files allocate on `64 KiB` sparse-unit boundaries (`GetCompressedFileSizeW` reports `64 KiB` per disjoint hydrated offset), even when `CfExecute(TRANSFER_DATA)` only transfers `4 KiB` or `16 KiB` of actual data. Measure actual SSD transfer WAF from `FetchStats::bytes_transferred` / `requested_bytes` rather than `GetCompressedFileSizeW` on scattered sparse reads.
- Expanding `4 KiB` `FETCH_DATA` callbacks to `256 KiB` directly via `CfExecute(TRANSFER_DATA)` creates a `64×` positive feedback loop with Windows Cache Manager prefetch (`8 MiB` read → `20.38 MiB` hydrated, `raw_ratio=37.26x`, while `waf=1.01x` looks falsely healthy because Cache Manager consumes the prefetched bytes). **Decouple HDD read-ahead from SSD hydration**: read `512 KiB` sequential slabs from HDD into TideCache's shared `RamReadCache` (invisible to Cache Manager, 0 TBW, `handle_gen`-invalidated), while keeping `CfExecute` at exact `base_aligned_end` (`1×`) for `<= 4 KiB` callbacks and `<= 2× req_len` (max `128 KiB` Normal / `64 KiB` Soft) for larger callbacks. Verified on `phase4-test` Gate 3B: `8.00 MiB` read → `8.00 MiB` exact SSD hydration (`0 B` overshoot), `87.6%` RAM hit rate.
- Hard-killing (`TerminateProcess`) a `mount` process while an in-flight `CfExecute` callback is active can leave a kernel `WaitReason=Executive` thread on that volume's `cldflt.sys` instance until reboot. Use `--stop-file` for graceful `CfDisconnectSyncRoot` shutdown in normal operation, and wait for OS read-ahead callbacks to settle before testing crash recovery.
- Offline reads of an already-hydrated range must stay inside hydrated bounds (e.g., leaving trailing margin) or OS sequential read-ahead will cross into unhydrated bytes and block waiting for a provider.
- While offline (provider stopped), `CreateFileW` / `File::open` on an unhydrated placeholder still succeeds (so Explorer can inspect metadata/icons); it is **reading bytes** that fails cleanly with `ERROR_CLOUD_FILE_PROVIDER_NOT_RUNNING (os error 362)`.

## Writeback watcher, directory renames, `mmap`, and long paths

- `ReadDirectoryChangesW` requires `FILE_NOTIFY_CHANGE_DIR_NAME` to receive directory rename events (`FILE_ACTION_RENAMED_OLD_NAME`/`NEW_NAME`), and `FILE_NOTIFY_CHANGE_ATTRIBUTES` to detect pure memory-mapped (`CreateFileMappingW` / `MapViewOfFile` / `FlushViewOfFile`) dirty writes where `FILE_NOTIFY_CHANGE_LAST_WRITE` is delayed or omitted on Windows 10.
- Cached idle read-only HDD handles inside `FetchEngine` block directory renames on Windows with `os error 5 (Access Denied)`. Calling `invalidate_handles()` (which notifies the worker condvar to immediately `handle_cache.clear()`) plus a brief yield *before* `fs::rename` / `fs::remove_*` releases them in `< 1ms`.
- Unhydrated (`0 B`) cross-directory moves often arrive as `FILE_ACTION_REMOVED` + `FILE_ACTION_ADDED` rather than `RENAMED_OLD_NAME`/`NEW_NAME`. `flush_one_file()` compares `get_placeholder_identity()` against the current `rel_path` and refreshes stale identities via `update_placeholder_identity()`.
- Updating a directory placeholder's `FileIdentity` requires `FILE_FLAG_BACKUP_SEMANTICS`; cascading updates to child files inside a renamed directory should use `preserve_dirty = true` (`CF_UPDATE_FLAG_NONE`) so unsaved dirty child edits are never falsely marked `InSync`.
- When adding `\\?\` extended-length prefixes during recursive `reconcile_cold_to_sync`, strip `\\?\` (or `\\?\UNC\`) from both sides before calling `strip_prefix` — otherwise deep entries silently fail `strip_prefix` and disappear from `cold_rel_paths`. As a fail-safe, never run `reconcile_deletions` when `stats.errors_skipped > 0`.

## Unbuffered direct disk I/O (`FILE_FLAG_NO_BUFFERING`)

- `CreateFileW` with `FILE_FLAG_NO_BUFFERING` fails with `ERROR_INVALID_PARAMETER (0x80070057)` if `FILE_APPEND_DATA` is requested (which is included inside `FILE_GENERIC_WRITE`). Request explicit `FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES` (write) and `FILE_READ_DATA | FILE_READ_ATTRIBUTES` (read), and use `4 KiB`-aligned buffers, offsets, and lengths.

## GNU toolchain (`x86_64-pc-windows-gnu`) & Cargo dependencies

- Keep `clap` with `default-features = false` (omitting `color` / `anstream`) so Cargo does not pull `windows-sys v0.101+` with `raw-dylib`, which invokes `dlltool.exe` and fails without an external MinGW binutils setup.
- For `ui/` (`iced 0.13.1` with `tiny-skia` + `canvas` + `tokio`), pin `softbuffer` to `0.4.6` (`cargo update -p softbuffer --precise 0.4.6`, locked in `ui/Cargo.lock`). `softbuffer 0.4.8` pulls `windows-sys 0.61.2` which triggers the same `dlltool.exe: program not found` failure on `x86_64-pc-windows-gnu`.
- `windows v0.58` links via bundled `windows-targets` import libraries and builds cleanly with zero MSVC / Build Tools installed. Required features: `Win32_Foundation`, `Win32_Graphics_Gdi`, `Win32_Security`, `Win32_Storage_CloudFilters`, `Win32_Storage_FileSystem`, `Win32_System_IO`, `Win32_System_LibraryLoader`, `Win32_System_Shutdown`, `Win32_System_Threading`, `Win32_System_CorrelationVector`, `Win32_System_Console`, `Win32_System_Ioctl`, `Win32_System_Memory`, `Win32_UI_Shell`, `Win32_UI_WindowsAndMessaging`.
