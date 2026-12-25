# Cloud Files API & Toolchain Gotchas

Verified findings on Windows 10 Pro (Build 19045) with Rust `x86_64-pc-windows-gnu` and `windows` crate `0.58`. Consult before editing CFAPI calls or dependencies.

## Session 0 restriction (`ERROR_CLOUD_FILE_ACCESS_DENIED` / `0x8007018B` / os error 395)

- `cldflt.sys` denies non-`%SystemRoot%` processes in **Session 0** (Windows Services / background MCP agents) from hydrating placeholders, failing `CreateFileW` with `0x8007018B` (`os error 395`).
- Check `(Get-Process -Id $PID).SessionId` before running CFAPI tests or `bench`. When `SessionId == 0`, execute the command in the logged-in user's desktop session via a temporary self-cleaning PowerShell `ScheduledTask` (`-LogonType Interactive`) and capture stdout/stderr to files:

```powershell
$user = (Get-CimInstance Win32_ComputerSystem).UserName
if (-not $user) {
    $exp = Get-CimInstance Win32_Process -Filter "Name='explorer.exe'" | Select-Object -First 1
    if ($exp) {
        $owner = Invoke-CimMethod -InputObject $exp -MethodName GetOwner
        if ($owner.User) { $user = if ($owner.Domain) { "$($owner.Domain)\$($owner.User)" } else { $owner.User } }
    }
}
$task = "TideCacheInteractiveTmp"
$out  = "E:\TideCache\logs\tmp_stdout.txt"; $err = "E:\TideCache\logs\tmp_stderr.txt"
$act  = New-ScheduledTaskAction -Execute "cmd.exe" -Argument "/c E:\TideCache\target\release\tidecache-cli.exe bench > `"$out`" 2> `"$err`"" -WorkingDirectory "E:\TideCache"
$pri  = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Highest
$set  = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit (New-TimeSpan -Minutes 5)
Register-ScheduledTask -TaskName $task -Action $act -Principal $pri -Settings $set -Force | Out-Null
Start-ScheduledTask -TaskName $task
while ((Get-ScheduledTask -TaskName $task).State -eq 'Running') { Start-Sleep -Seconds 2 }
$rc = (Get-ScheduledTaskInfo -TaskName $task).LastTaskResult
Unregister-ScheduledTask -TaskName $task -Confirm:$false -ErrorAction SilentlyContinue
```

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
- Expanding `4 KiB` `FETCH_DATA` callbacks to `256 KiB` directly via `CfExecute(TRANSFER_DATA)` creates a `64×` positive feedback loop with Windows Cache Manager prefetch (`8 MiB` read → `20.38 MiB` hydrated, `raw_ratio=37.26x`, while `waf=1.01x` looks falsely healthy because Cache Manager consumes the prefetched bytes). **Even restricting expansion to user-process `streak >= 4` RAM-resident `OptionalLength` windows (`4K → 16K → 64K → 128K`) still triggers the exact same Win10 19045 Cache Manager runaway** (verified on real-disk `bench` W4 `4K Seq 8 MiB`: SSD footprint exploded `8.00 → 94.38 MiB` = `11.8×`, random `4K` exploded `15.69 → 54.31 MiB`, `raw_ratio=22.02x` while `waf=1.02x` masked it, and `4K Seq Cold` *regressed* `8.1 → 6.3 MB/s`) because buffered reads emit contiguous `4 KiB` probes attributed to the user process (`caller_id = app.exe`, not `<system:4>`). Likewise, executing `CfExecute` synchronously inside `fetch_data_callback` on `RamReadCache` hits regressed `4K Seq Cold` (`8.1 → 7.3 MB/s`, `cf_exec_us 3.75 s → 5.56 s`) by bypassing `seq_map` streak tracking and stalling the CFAPI callback thread. **Decouple HDD read-ahead from SSD hydration**: read `512 KiB` sequential slabs from HDD into TideCache's shared `RamReadCache` (invisible to Cache Manager, 0 TBW, `handle_gen`-invalidated), while keeping `CfExecute` at exact `base_aligned_end` (`1×`) for `<= 4 KiB` callbacks and `<= 2× req_len` (max `128 KiB` Normal / `64 KiB` Soft) for larger callbacks. Verified on `phase4-test` Gate 3B: `8.00 MiB` read → `8.00 MiB` exact SSD hydration (`0 B` overshoot), `87.6%` RAM hit rate.
- **Same-file concurrent `CfExecute` stall (`15.625 ms` timer tick) vs. HDD NCQ**: Windows Cache Manager splits buffered `1 MiB` sequential reads into paired `4 KiB` (`off`) + `1,044,480 B` (`off + 4 KiB`) callbacks. Concurrent `CfExecute` calls on the same file stall for 1–2 Windows timer ticks (`P50 14.0–15.1 ms`, capping `1M Seq Cold` at `~50.8 MB/s`). However, serializing the *entire* `execute_fetch` per file (`active_files`) collapses multi-thread same-file reads to HDD QD=1 (`4T Mixed Cold` regressed to `5.5 MB/s`, `q_wait_us=10.72 s`). **Lock ONLY `CfExecute` (and `send_transfer_error_raw`) per normalized `rel_path` via bounded `cf_exec_locks`**, keeping HDD reads (NCQ), `wait_for_active_prefetch`, and `RamReadCache` lookups concurrent; tighten `use_ram_prefetch` to `streak >= 1 || total_len >= 256 KiB` so random `64 KiB` reads do not trigger 16× HDD read amplification. Pair with `PrefetchQueue.active_key` dedup (`25 ms` cap) and adaptive 2-slab prefetch (`streak >= 2`). Verified on real-disk `bench` (2 runs, `cargo test --lib` `54/54`): `1M Seq Cold` `191.4–191.6 MB/s` (`100%` raw HDD), `4T Mixed Cold` `5.5 → 9.9–10.1 MB/s` (`+80%`, beating Direct Cold `6.6–7.1 MB/s`), `q_wait_us` `10.72 s → 3.00–3.09 s` (`-72%`), `waf=1.00x`.
- **Diagnostic env hooks** (zero overhead when unset): `TIDECACHE_TRACE_FETCH=1` logs callback offset/req/opt/streak/spec; `TIDECACHE_TRACE_TIMING=1` logs per-chunk `src_us` and `cf_us`; `TIDECACHE_BENCH_WORKERS=<1..8>` overrides `bench` worker count for A/B testing.
- Hard-killing (`TerminateProcess`) a `mount` process while an in-flight `CfExecute` callback is active can leave a kernel `WaitReason=Executive` thread on that volume's `cldflt.sys` instance until reboot. Use `--stop-file` for graceful `CfDisconnectSyncRoot` shutdown in normal operation, and wait for OS read-ahead callbacks to settle before testing crash recovery.
- Offline reads of an already-hydrated range must stay inside hydrated bounds (e.g., leaving trailing margin) or OS sequential read-ahead will cross into unhydrated bytes and block waiting for a provider.
- While offline (provider stopped), `CreateFileW` / `File::open` on an unhydrated placeholder still succeeds (so Explorer can inspect metadata/icons); it is **reading bytes** that fails cleanly with `ERROR_CLOUD_FILE_PROVIDER_NOT_RUNNING (os error 362)`.

## Writeback watcher, directory renames, `mmap`, and long paths

- `ReadDirectoryChangesW` requires `FILE_NOTIFY_CHANGE_DIR_NAME` to receive directory rename events (`FILE_ACTION_RENAMED_OLD_NAME`/`NEW_NAME`), and `FILE_NOTIFY_CHANGE_ATTRIBUTES` to detect pure memory-mapped (`CreateFileMappingW` / `MapViewOfFile` / `FlushViewOfFile`) dirty writes where `FILE_NOTIFY_CHANGE_LAST_WRITE` is delayed or omitted on Windows 10.
- **`FILE_APPEND_DATA` (`append(true)`) silent `InSync` retention**: Under `CF_INSYNC_POLICY_NONE`, opening an existing hydrated placeholder with `FILE_APPEND_DATA` (Rust `OpenOptions::new().write(true).append(true)`), appending bytes, and closing the handle leaves `CF_IN_SYNC_STATE_IN_SYNC` set even though the placeholder's logical size and `LastWriteTime` diverged from `cold_store`. Never rely solely on `!is_placeholder_in_sync()` when classifying `ReadDirectoryChangesW` `Changed` events: fall back to `sync_diverged_from_cold()` comparing `(len, mtime)` against `cold_store` (normal CFAPI hydration never changes logical size or `LastWriteTime`, so zero false positives).
- Cached idle read-only HDD handles inside `FetchEngine` block renames/deletes on Windows with `os error 5 (Access Denied)`. Use `invalidate_path(rel_path) -> bool` for single-file flushes/renames/deletes (preserving unrelated `RamReadCache` slabs and handles) and `invalidate_all() -> bool` only for directory renames/deletes or full reconcile; sleep `25 ms` before `fs::rename` / `fs::remove_*` **only** when the call returns `true` (an open OS handle was actually tracked).
- `ReadDirectoryChangesW` shutdown race: calling `CancelIoEx` once after setting `stop_flag` can miss a watcher thread that just passed `while !stop_flag` and has not yet entered `ReadDirectoryChangesW`. Pair `stop_flag` with a `watcher_done` atomic and retry `CancelIoEx` in short `5 ms` ticks until `watcher_done` flips.
- Unhydrated (`0 B`) cross-directory moves often arrive as `FILE_ACTION_REMOVED` + `FILE_ACTION_ADDED` rather than `RENAMED_OLD_NAME`/`NEW_NAME`. In `flush_one_file()`, run `set_in_sync_with_usn(..., pre_usn)` **before** `update_placeholder_identity()`—`CfUpdatePlaceholder` bumps the NTFS USN and would otherwise trigger a false `0x8007018C` conflict.
- Updating a directory placeholder's `FileIdentity` requires `FILE_FLAG_BACKUP_SEMANTICS`; cascading updates to child files inside a renamed directory should use `preserve_dirty = true` (`CF_UPDATE_FLAG_NONE`) so unsaved dirty child edits are never falsely marked `InSync`.
- When adding `\\?\` extended-length prefixes during recursive `reconcile_cold_to_sync`, strip `\\?\` (or `\\?\UNC\`) from both sides before calling `strip_prefix` — otherwise deep entries silently fail `strip_prefix` and disappear from `cold_rel_paths`. As a fail-safe, never run `reconcile_deletions` when `stats.errors_skipped > 0`.
- `ColdStoreWatcher` uses a `256 KiB` `ReadDirectoryChangesW` buffer (matching `WritebackWatcher`) to absorb bulk creates, skips recursive HDD walks for existing parent-directory `FILE_ACTION_MODIFIED` events, suppresses `WritebackService` self-writeback echoes via `SelfWriteSuppressor` (`3 s` TTL; parent directory suppressed only for non-structural `MODIFIED`, never `ADDED`/`RENAMED` or sibling files), and while `defer_sync == true` (Cold mode) invokes `on_cold_activity` immediately inside `cold_watcher_loop` (0 ms debounce lag, skipping `ColdWatchQueue`) so a `< 500 ms` `Cold → Hot` flip never misses cold edits/truncates.

## Unbuffered direct disk I/O (`FILE_FLAG_NO_BUFFERING`)

- `CreateFileW` with `FILE_FLAG_NO_BUFFERING` fails with `ERROR_INVALID_PARAMETER (0x80070057)` if `FILE_APPEND_DATA` is requested (which is included inside `FILE_GENERIC_WRITE`). Request explicit `FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES` (write) and `FILE_READ_DATA | FILE_READ_ATTRIBUTES` (read), and use `4 KiB`-aligned buffers, offsets, and lengths.

## Entry junction flip & `SetWinEventHook` (`entry.rs`)

- Updating an existing NTFS Directory Junction in place with `FSCTL_SET_REPARSE_POINT` (same `IO_REPARSE_TAG_MOUNT_POINT`, opened with `FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS`) is atomic (`~0.1 ms`), requires no elevation, and leaves pre-existing open handles valid while new opens resolve to the new target.
- Applying `FSCTL_SET_REPARSE_POINT` directly to an existing CFAPI placeholder directory inside `sync_root` (e.g. adding a previously synced subfolder to `passthrough_dirs`) fails with `ERROR_CLOUD_FILE_ACCESS_DENIED (0x8007018B)` or `ERROR_DIR_NOT_EMPTY`. Always verify zero `NOT_IN_SYNC` dirty files inside the subtree (`find_first_dirty_file_in_dir`) before calling `fs::remove_dir_all` and creating the clean passthrough junction; refuse migration if any dirty file exists.
- `SetWinEventHook(EVENT_OBJECT_CREATE)` runs under standard-user privileges with `0%` idle CPU via `MsgWaitForMultipleObjects`; normalize both exe paths and roots (strip `\\?\`, lowercase) before containment checks.
- On `Hot → Cold`, if `DirtyTracker.watcher_overflows` increased since the last transition, run `scan_dirty_placeholders` before checking `pending_len() == 0` so missed `ReadDirectoryChangesW` `NOT_IN_SYNC` files are rescued to `cold_store` prior to flipping Cold.
- **USN Journal self-invalidation on same-volume `entry_path`**: Because `entry_path` and `cold_store` share the HDD NTFS volume, calling `FSCTL_SET_REPARSE_POINT` during `Hot → Cold` advances the volume's `NextUsn`. Always call `snapshot_usn_cursor` *after* `flip_to_cold_locked` finishes updating the junction (when `!needs_startup_reconcile && !cold_changes_pending`) so the next `Cold → Hot` restart can genuinely hit O(1) `usn_fast_skip`.

## GNU toolchain (`x86_64-pc-windows-gnu`) & Cargo dependencies

- Keep `clap` with `default-features = false` (omitting `color` / `anstream`) so Cargo does not pull `windows-sys v0.101+` with `raw-dylib`, which invokes `dlltool.exe` and fails without an external MinGW binutils setup.
- For `ui/` (`iced 0.13.1` with `tiny-skia` + `canvas` + `tokio`), pin `softbuffer` to `0.4.6` (`cargo update -p softbuffer --precise 0.4.6`, locked in `ui/Cargo.lock`). `softbuffer 0.4.8` pulls `windows-sys 0.61.2` which triggers the same `dlltool.exe: program not found` failure on `x86_64-pc-windows-gnu`.
- `windows v0.58` links via bundled `windows-targets` import libraries and builds cleanly with zero MSVC / Build Tools installed. Required features: `Win32_Foundation`, `Win32_Graphics_Gdi`, `Win32_Security`, `Win32_Storage_CloudFilters`, `Win32_Storage_FileSystem`, `Win32_System_IO`, `Win32_System_LibraryLoader`, `Win32_System_Shutdown`, `Win32_System_Threading`, `Win32_System_CorrelationVector`, `Win32_System_Console`, `Win32_System_Ioctl`, `Win32_System_Memory`, `Win32_UI_Shell`, `Win32_UI_WindowsAndMessaging`.
