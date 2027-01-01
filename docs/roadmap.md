# TideCache Roadmap & Phase Gates

Each phase starts with a short design proposal and checkable acceptance criteria approved by the user before implementation.

## Phase 0: Feasibility POC (Completed)

Verified all 5 binary gates on both 16 MiB and 1 GiB (`1,073,741,824 B`) files inside `E:\TideCache\.sandbox_poc` under standard user privileges (Win10 Build 19045, zero leftover processes or registrations):

1. **Sync Root lifecycle**: `CfRegisterSyncRoot` → `CfConnectSyncRoot` → `CfDisconnectSyncRoot` → `CfUnregisterSyncRoot` all passed with no UAC and clean teardown.
2. **Zero-footprint placeholders**: Multi-level directories + 1 GiB file mapped to `logical = 1,073,741,824 B`, `physical = 0 B`.
3. **Partial hydration**: Reading 4 MiB at `offset = 256 MiB` matched SHA-256 100% with `physical = 4,194,304 B (4.00 MiB)`.
4. **Dehydration & re-hydration**: `CfDehydratePlaceholder` dropped `physical` back to `0 B`; re-reading the same 4 MiB range transparently re-hydrated to `4.00 MiB` with matching SHA-256.
5. **Crash recovery**: After hard-killing `mount`, the hydrated range remained readable offline; restarting `mount` resumed `FETCH_DATA` for `offset = 512 MiB` (4 MiB) with matching SHA-256 and `physical = 8,388,608 B (8.00 MiB)`.

## Phase 1: High-Performance I/O Loop & Data Safety (Completed)

Verified all 4 integration gates on the reused 1 GiB `world_1024mb.pak` fixture (`0 B` big-file regeneration) in interactive Session 1 with `0` errors and `0` leftover processes:

1. **Concurrent fetch & aligned reads (`fetch_engine.rs`)**: 4-worker HDD pool with 64 KiB block alignment and TBW-safe sequential read-ahead coalescing (`<= 1 MiB` cap). 8-thread concurrent test (32 mixed 4K–256K ranges + 4 sequential 256 KiB segments) passed 100% SHA-256 verification with `10.56 MiB / 1024 MiB` SSD footprint (`requests=132, aligned=132, seq_coalesced=13, errors=0`).
2. **Write path & dirty protection (`writeback.rs`)**: `ReadDirectoryChangesW` watcher + dual-guard dehydration blocker (`DirtyTracker` + kernel `CF_IN_SYNC_STATE`) + debounced atomic `.tidecache.tmp` → rename write-back to HDD + `CfSetInSyncState` / `CfConvertToPlaceholder`. Verified dirty files refuse dehydration, flush cleanly to HDD with matching SHA-256, restore `InSync`, and dehydrate to `0 B`.
3. **Incremental sync & conflict protection (`reconcile.rs`)**: In-process HDD → SSD incremental add/update/delete (`dirs=0, added=1, updated=3, deleted=1, conflicts=1`) with two-sided conflict preservation (never overwrites dirty SSD edits).
4. **Graceful drain & shutdown**: `FetchEngine::shutdown()` drains in-flight I/O before `WritebackService::stop()` and `CfDisconnectSyncRoot` / `CfUnregisterSyncRoot` under concurrent read load.

## Phase 2: Automatic Cold/Hot Watermark Management (TBW-Aware) (Completed)

Verified all 4 integration gates in interactive Session 1 (`9.73s`, `0` errors, `0` leftover processes):

1. **Real-quota watermark hysteresis (`eviction.rs`)**: Tracks real SSD footprint via `GetCompressedFileSizeW` with configurable `max_cache_mb`, `high_watermark`, and `low_watermark`. Gate 1 (`max=12 MiB, high=80%, low=50%`) reclaimed `12.00 MiB → 4.00 MiB` (`evicted=2`) and re-hydrated evicted files with 100% SHA-256 match.
2. **S3-FIFO scan resistance & minimum residency (`eviction.rs`)**: Burst-coalesced frequency cooldown (`--freq-cooldown-ms`) keeps one-hit sequential scans in `Small` while multi-access hot files promote to `Main`; `--min-residency-secs` blocks premature churn. Gate 2 (`max=14 MiB, high=80%, low=60%, min_res=3s`) evicted the one-hit scan file first while preserving both `Main` hot and fresh (`residency=1`) files.
3. **Pin / Never-Cache rules & dirty immunity (`rules.rs`, `callback.rs`)**: Zero-dependency TOML rule engine (`[pin]` and `[never_cache]` by extensions and path prefixes) plus kernel-callback Pin/dirty defense-in-depth. Gate 3 evicted `.nocache` to `0 B` while preserving `pinned=1` and `dirty=1`.
4. **Daily SSD TBW write budget (`tbw.rs`, `fetch_engine.rs`)**: Persisted daily SSD hydration counter (`--daily-tbw-budget-mb`, `--tbw-state-file`). Gate 4 (`budget=2 MiB` on reused 1 GiB `world_1024mb.pak`) triggered automatic read-ahead shutdown at `2.06 MiB / 2.00 MiB`, freezing `seq_coalesced` (`8 → 8`, `delta=0`) during the second 2 MiB sequential stream while keeping all reads 100% intact.

## Phase 3: Benchmarks & Real-World Validation (Completed)

Verified real-disk performance (`bench.rs`) from **TOSHIBA HDWD120 2TB SATA HDD (`F:`)** → **KIOXIA-EXCERIA G2 NVMe SSD (`E:`)** using `FILE_FLAG_NO_BUFFERING` (zero RAM page-cache illusion, 100% byte-exact checksums, 0 errors, automatic sandbox cleanup):

1. **Automated benchmarks (`tidecache bench`)**:
   - **4K Random (128 ops)**: Direct HDD `141 IOPS (P50 7.190 ms)` → TideCache Hot NVMe **`5,573 IOPS (P50 0.122 ms, P95 0.137 ms)`** (**39.6× IOPS**, **58.9× lower P50 latency**).
   - **1M Sequential (64 MiB)**: Direct HDD `195.6 MB/s (P50 4.023 ms)` → TideCache Cold `64.0 MB/s` (after per-worker buffer & TTL handle-cache optimization) → TideCache Hot NVMe **`400.9 MB/s (P50 0.976 ms, P95 1.156 ms)`** (**2.0× throughput**).
   - **4-Thread Concurrent Mixed (8 MiB)**: Direct HDD `9.4 MB/s (P50 26.772 ms)` → TideCache Hot NVMe `10.6 MB/s (P50 12.739 ms)`.
2. **Production readiness**: Added `rules.example.toml`, per-worker reusable 512 KiB buffers + 2s-TTL HDD handle cache in `FetchEngine`, and updated `README.md` with full CLI mounting and benchmarking instructions. Ready for real-world game/app trial runs.

## Phase 4: SSD Wear & Write-Amplification (WAF) Hardening (Completed)

Verified all 6 Phase 4 gates plus Phase 1 & Phase 2 regression in interactive Session 1 (`0` warnings, `0` errors, reusing 1 GiB `world_1024mb.pak` with `0 B` big-file regeneration):

1. **Writeback → Reconcile 2× WAF bug fix (`writeback.rs`)**: Preserved SSD `LastWriteTime` via `File::set_modified` before HDD atomic rename; eliminated false `reconcile` invalidation/dehydration (Phase 1 Gate 3 `updated: 3 → 1`, Phase 4 Gate 1 `updated=0`, hot SSD bytes retained).
2. **Adaptive alignment, proportional read-ahead, `in_flight` dedup & ordered mid-transfer cancel (`fetch_engine.rs`)**: Random reads default to `--random-align-kb 16` (`4 KiB` cluster align for `NeverCache` and TBW Hard), sequential read-ahead capped proportionally (`<= 2× req_len`, max `256 KiB` Normal / `64 KiB` Soft). Shared `event_seq` orders `submit()` vs `cancel_range()` so reused `TransferKey` tombstones never stall newer `FETCH_DATA` requests. Phase 4 Gate 2 verified `8×4K` random reads at `32 KiB (1.00× WAF)` for `NeverCache` and `128 KiB (4.00× WAF)` for Normal (vs `512 KiB / 16.00×` previously); Phase 1 Gate 1 SSD footprint dropped `10.56 MiB → 6.44 MiB` (`-39%`); Phase 4 Gate 3B asserted `<= 12 MiB` and eliminated a `74×` OS+CFAPI read-ahead feedback loop (`42.81 MiB → 8.25 MiB` hydrated for an `8 MiB` read).
3. **Proactive `NeverCache` idle reclamation & 16 MiB partial region dehydration (`eviction.rs`)**: `NeverCache` files reclaim automatically after `--never-cache-idle-secs` (`4 MiB → 0 B` even with `max_cache_mb=0`); 1 GiB `.pak` dehydrated only its cold 16 MiB region (`8.25 MiB → 4.12 MiB`, `region_evicted=1`) while keeping the hot region offline-readable with 100% SHA-256 match.
4. **S3-FIFO Ghost queue, HDD-side heat persistence & delta-gated scans (`eviction.rs`, `main.rs`)**: Bounded Ghost queue promoted re-accessed evicted files straight to `Main` (`ghost_hits=1`), persisted cleanly to `--heat-state-file` on HDD across restarts, and skipped periodic full-tree scans when zero bytes hydrated.
5. **Tiered TBW protection & anti-indexer guard (`tbw.rs`, `placeholder.rs`)**: Gate 5 verified `70%` Soft → `100%` Hard freeze (`evicted=0, tbw_frozen=3`), Hard-mode `4 KiB` align downgrade on Normal files (`4×4K` random read delta `= 16 KiB`), and emergency watermark (`>= 95%`) unfreeze (`16 MiB → 8 MiB, evicted=2`). Gate 6 verified Soft-mode `min_residency_secs` doubling (`2s → 4s`: blocked at `2.4s` with `residency=2`, evicted at `4.4s`). `SetFileAttributesW` applies `FILE_ATTRIBUTE_NOT_CONTENT_INDEXED` to Sync Root and placeholders.
- **Known test timing caveats (`phase4_test.rs`)**: Gate 4 sleeps `60ms` between `file_a`/`file_b`/`file_c` hydrations while S3-FIFO orders same-tier ties by `Instant::cmp`, and Gate 5 bounds global `tbw_written` delta (`<= 32 KiB`) which can pick up residual read-ahead/cancel traffic (`cancels > 0`) under load.

## Phase 5: Field-Readiness Hardening, Dual-Disk Lifespan & Deep Verification (Completed)

Verified 9 zero-disk-wear unit/concurrency tests (`cargo test`, `0.02s`), all Phase 5 micro-footprint integration gates (`< 1.4 MiB` total SSD writes), and full Phase 1 (4/4), Phase 2 (4/4), and Phase 4 (6/6) regression in interactive Session 1 (`0` warnings, `0` errors, `0` leftover processes):

1. **Root-level deadlock fix (`sync_root.rs`)**: Switched `CF_POPULATION_POLICY_FULL` → `CF_POPULATION_POLICY_ALWAYS_FULL` after Phase 5 live testing exposed a `cldflt.sys` directory deadlock (`0x801F0005` / `FLT_E_INVALID_NAME_REQUEST`) when creating new files directly in the Sync Root. Added `\\?\` long-path support, Win32 Named Mutex `InstanceGuard` (blocks duplicate mounts), and `SetConsoleCtrlHandler` for graceful Ctrl+C / Close / Logoff / Shutdown drain.
2. **Writeback correctness & crash/shutdown safety (`writeback.rs`, `placeholder.rs`)**: Added debounced delete propagation, placeholder rename mirroring with in-place `FileIdentity` refresh (no dehydration of hot SSD bytes), atomic-save (`tmp -> MoveFileEx`) handling, USN + `(size, mtime)` TOCTOU optimistic locking on `CfSetInSyncState`, exponential backoff on locked files, `ReadDirectoryChangesW` buffer-overflow recovery scan, startup leftover `NOT_IN_SYNC` recovery scan, and final dirty-queue drain on graceful shutdown. Preserved original filename casing and `FILE_ATTRIBUTE_NOT_CONTENT_INDEXED` across create/update/convert.
3. **Fault tolerance, stale-read elimination & dual-disk lifespan (`fetch_engine.rs`, `reconcile.rs`, `eviction.rs`, `main.rs`, `rules.rs`, `tbw.rs`)**: Added `FetchEngine::invalidate_handles()` generation counter (0 stale reads on reconcile/writeback), truncated cold-file fail-fast guard, `MAX_SEQ_ENTRIES` (`4096`) memory cap, symlink/junction skipping, per-file fault tolerance in `reconcile` & `eviction`, `< 4 KiB` MFT-resident eviction skip, mutex-poison immunity, `--state-persist-interval-secs` (default `1800s`) HDD spin-up protection, path-boundary + multi-line TOML parsing in `rules.rs`, and injectable clock testing for `TbwBudget` midnight rollovers.

## Phase 6: Real End-User Scenario Verification (Completed)

Verified all 7 Phase 6 micro-footprint gates (`< 0.5 MiB` SSD writes), `cargo test` (9/9), and full Phase 1 (4/4), Phase 2 (4/4), Phase 4 (6/6), and Phase 5 (4/4) regression in interactive Session 1 (`0` warnings, `0` leftover processes):

1. **Directory rename cascade (`writeback.rs`, `placeholder.rs`, `fetch_engine.rs`)**: Added `FILE_NOTIFY_CHANGE_DIR_NAME`, `DirtyTracker::migrate_prefix()`, `cascade_dir_identities()` (using `FILE_FLAG_BACKUP_SEMANTICS` and `preserve_dirty = true` for children), and proactive `invalidate_handles()` wake-up before `fs::rename`/`fs::remove_*` to prevent `os error 5` from cached HDD handles. Verified hydrated, cold, and nested child files re-hydrate cleanly under `DirB`.
2. **Unhydrated 0 B cross-directory move (`writeback.rs`)**: Fixed stale `FileIdentity` on Windows `FILE_ACTION_REMOVED + FILE_ACTION_ADDED` moves by refreshing mismatched placeholder identities inside `flush_one_file()`.
3. **Memory-mapped (`mmap`) read & write (`writeback.rs`, `phase6_test.rs`)**: Added `FILE_NOTIFY_CHANGE_ATTRIBUTES` to `ReadDirectoryChangesW` after Gate 3 caught silent `MapViewOfFile` + `FlushViewOfFile` mutations; verified fault hydration and dirty HDD flush 100%.
4. **Unicode, special characters & `> 260`-char deep paths (`reconcile.rs`)**: Verified CJK/spaces/`#`/`%` filenames across dehydrate/re-hydrate and fixed `\\?\` `strip_prefix` mismatch on a `305`-char deep path. Added a fail-safe guard skipping `reconcile_deletions` whenever `stats.errors_skipped > 0`.
5. **Real NTFS Junction skip (`phase6_test.rs`)**: Verified `mklink /J` targets never leak into `sync_root`.
6. **Missing cold source fast-fail (`phase6_test.rs`)**: Verified removed cold files fail cleanly in `~0.8 ms` with zero hang.
7. **Offline UX (`phase6_test.rs`)**: Verified already-hydrated files remain readable after graceful stop while unhydrated reads fail cleanly with `os error 362` (`ERROR_CLOUD_FILE_PROVIDER_NOT_RUNNING`).

## Phase 7: Low-Wear Production Stress & Resilience Verification (Completed)

Verified all 4 stress gates in interactive Session 1 (`0` warnings, `0` errors, `~3.9 MiB` total SSD writes, `0` leftover processes):

1. **Event storm (`phase7_test.rs` Gate 1)**: 60 burst file create/edit/rename/delete operations settled in `1.82s` with all 40 survivors byte-exact on HDD and 20 deletes clean (`wb=101`).
2. **Concurrent reads vs live eviction churn (`phase7_test.rs` Gate 2)**: 72 concurrent range reads across 4 threads under live eviction hammering returned 100% byte-exact data (`errors=0`, `cancels=27`).
3. **Real OS `CTRL_BREAK_EVENT` drain (`phase7_test.rs` Gate 3)**: Sent Win32 `GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT)` 250ms after writing 3 dirty files (with 5s debounce); all 3 drained, flushed to HDD (`wb=3`), restored `InSync`, and exited with code `0`.
4. **Live reconcile under active caching (`phase7_test.rs` Gate 4)**: Verified external HDD updates serve fresh bytes immediately (zero stale cached handles), new files hydrate cleanly, and dirty SSD conflicts are never overwritten.

## Phase 8: Logging, Config, Tray Daemon, IPC & Iced UI (Completed)

Archived design spec: [`docs/archive/proposal-phase8-logging-ui.md`](archive/proposal-phase8-logging-ui.md). Active runtime invariants live in [`docs/architecture.md`](architecture.md). Builds cleanly with **0 warnings** on `stable-x86_64-pc-windows-gnu`:

- **Unit tests**: `cargo test` **23/23 PASS**; `cargo test --manifest-path ui/Cargo.toml` **4/4 PASS**.
- **End-to-end IPC regression (`phase8-test`, ALL 4 GATES PASS)**: drives a live `run_mount_engine` (no `DummyProvider`) covering:
  1. `POST /api/actions/reload-rules` returns `409 Conflict` when `rules_file` is unset; IPC `shutdown` removes discovery JSON.
  2. Live `reload-rules` updates `rules` and increments `rules_reload_seq`; missing `rules.toml` records `last_rules_reload_error` while preserving previous rules.
  3. HTTP IPC `reconcile`, `evict`, and `GET /api/timeseries?window=10m` execute end-to-end against real `sync_root`/`cold_store` state.
  4. Graceful IPC `shutdown` and automatic stale-PID discovery file cleanup.
- **Binaries**:
  - `tidecache-cli.exe`: CLI + `init-config` / `status` / `stop` / `trigger` / `autostart` / `phase8-test`.
  - `tidecache-tray.exe`: in-process mount engine + `127.0.0.1` HTTP/JSON IPC + Win32 `Shell_NotifyIconW` tray (`WM_QUERYENDSESSION`/`WM_ENDSESSION` + `ShutdownBlockReasonCreate` + `TaskbarCreated`).
  - `tidecache-ui.exe`: isolated `ui/` crate (`iced 0.13.1` + `tiny-skia` + `canvas` + `tokio`, `softbuffer 0.4.6`).

## Phase 9: Real-World WAF Elimination, Writeback Efficiency & Diagnostic Positive Loop (Completed)

Motivated by real-world field diagnostics (`F:\Game` / League of Legends `diag-bundle.json`: `WAF=6.15x`, `17.99x` peaks on 4 KiB sparse/`mmap` reads, `13.91 GiB` physical SSD footprint for `2.54 GiB` requested, and `599` writeback `0x80070020` sharing-violation retries each causing a wasted full HDD copy + `sync_all()`). **Cache compatibility**: 100% compatible with existing `Sync Root` placeholders and hydrated files (in-place upgrade after graceful shutdown; no cache wipe required).

Verified `cargo test` **28/28 PASS**, `cargo test --manifest-path ui/Cargo.toml` **6/6 PASS**, and `cargo build --release` (**0 warnings**); subsequently extended and verified end-to-end in Phase 10 benchmarks and `scenario-test` Gates 1 & 5.

Implemented workstreams & verified gates:

1. **Real WAF reduction (`fetch_engine.rs`)**:
   - Recognize that OS RAM Page Cache already coalesces sequential HDD reads on `cold_store`, so CFAPI hydration must not spend SSD TBW on 64 KiB alignment for small/sparse reads.
   - Tighten `is_seq` to strict monotonic forward progress (tracking `last_req_end`, not expanded `aligned_end`), eliminate backward overlap re-hydration, and prevent speculative tails from straddling a new 64 KiB NTFS sparse boundary (no `64 KiB + 8 KiB = 72 KiB` double-sparse-unit penalty).
   - Ensure TBW `Soft` (70%) genuinely reduces `align_size` (not just `extra`).
   - **Gate**: Mixed 4 KiB sparse/`mmap` + sequential workload achieves overall WAF `<= 1.5x` (vs `6.15x`–`17.99x`), with zero `72 KiB` sparse-straddle amplification.
2. **Zero-waste locked-file writeback (`writeback.rs`, `placeholder.rs`)**:
   - Probe write/convert lockability on `sync_path` *before* copying to HDD `.tmp` and calling `sync_all()`, returning `FlushOutcome::DeferredLocked` on `ERROR_SHARING_VIOLATION` (`32` / `0x80070020`).
   - Preserve existing `retry_count` / `next_retry_at` inside `DirtyTracker::mark_dirty()` when an entry is already tracked so continuously appended game logs cannot defeat exponential backoff.
   - Stop misattributing local SSD sharing violations to `wb_errors` or `cold_store_health = degraded`.
   - **Gate**: Open exclusive-write file under continuous appends incurs `0` wasted HDD copies, `0` `wb_errors`, `cold_store_health == healthy`, and flushes cleanly in one pass once the app closes the handle.
3. **Observability positive loop (`fetch_engine.rs`, `writeback.rs`, `metrics.rs`, `ipc.rs`)**:
   - Add zero-disk-I/O diagnostics to `StatusSnapshot` / `diag-bundle.json`: `RequiredLength` bucket histogram (`req_bytes` / `xfer_bytes`), WAF breakdown (alignment vs. read-ahead vs. overlap bytes), bounded Top-10 high-WAF/high-xfer paths, `wb_deferred_locked` / `wb_bytes_written` / `wb_toctou_retries`, `req_bytes_delta` & `req_count_delta` in `TimeSeriesPoint`, and active runtime config parameters.
   - **Gate**: `diag-bundle.json` directly surfaces per-bucket WAF, Top-N contributor paths, and writeback efficiency counters with zero extra disk I/O.

## Phase 10: Core Engine Optimization & Current Benchmark Baseline (`deb7b21`–`04776b9`)

Core batches 10A–10D and post-10 hardenings (`980f7a2`–`04776b9`) are implemented; active invariants live in [`docs/architecture.md`](architecture.md) and [`docs/cfapi-gotchas.md`](cfapi-gotchas.md), and the historical design proposal is archived at [`docs/archive/proposal-phase10-core-optimization.md`](archive/proposal-phase10-core-optimization.md). Latest release benchmark (`F:` TOSHIBA HDWD120 HDD → `E:` KIOXIA-EXCERIA G2 NVMe, `FILE_FLAG_NO_BUFFERING`, 100% checksum match, `waf=1.00x`, `errors=0`):

1. **Standard `tidecache-cli bench` (256 MiB single pack)**:
   - **4K Random (128 ops)**: Direct `0.5 MB/s (133 IOPS, P50 7.72 ms)` | Cold `0.4 MB/s (99 IOPS, P50 8.01 ms)` | Hot **`2.2 MB/s (552 IOPS, P50 0.20 ms, P95 15.16 ms)`** (`+131,072 B` hot delta from 2 residual `64 KiB` tail fills).
   - **1M Seq (64 MiB)**: Direct `191.5 MB/s (P50 4.25 ms)` | Cold `153.3 MB/s (P50 3.51 ms)` | Hot **`340.5 MB/s (P50 0.90 ms, P95 1.02 ms)`**.
   - **4T Mixed 64K (8 MiB)**: Direct `8.1 MB/s (130 IOPS, P50 30.50 ms)` | Cold **`8.8 MB/s (141 IOPS, P50 26.80 ms)`** | Hot **`204.0 MB/s (3,263 IOPS, P50 0.72 ms, P95 1.49 ms)`**.
   - Footprint: `89.12 MiB / 256 MiB`, `ram_hits=2,927 / 3,210` (`73.8 MiB`), `waf=1.00x`.
2. **Extended multi-scenario suite (268.5 MiB)**:
   - **Mixed 4K/64K/256K seek (96 ops)**: Direct `15.0 MB/s (P50 7.95 ms)` | Cold `9.8 MB/s (P50 11.18 ms)` | Hot **`485.5 MB/s (P50 0.15 ms, P95 0.35 ms)`** (**32.4×**).
   - **128M Seq stream (1M × 128)**: Direct `177.7 MB/s (P50 5.50 ms)` | Cold **`186.3 MB/s (P50 5.38 ms)`** | Hot **`1,145.8 MB/s (P50 0.78 ms)`** (**6.4×**; buffered app read `835.4 MB/s`).
   - **8-file 4T concurrent 64K random**: Direct `11.7 MB/s (P50 19.62 ms)` | Cold `7.4 MB/s (P50 30.25 ms)` | Hot **`151.9 MB/s (P50 0.58 ms)`** (**13.0×**).
   - **200 × 64K small files (4T)**: Direct `73.8 MB/s (P50 1.21 ms)` | Cold `23.2 MB/s (P50 1.22 ms, P95 52.04 ms)` | Hot **`430.3 MB/s (P50 0.58 ms, P95 0.62 ms)`** (**5.8×**).
   - **Async writeback (`20 × 256 KiB = 5 MiB`, `debounce=300ms`)**: App write `12.4 ms (402.8 MB/s)`; `20/20` synced to HDD in `1.11s`.
   - Telemetry: `requests=5,276`, `ram_hits=4,925` (`123.4 MiB / 156.7 MiB`), `waf=1.00x`, `errors=0`.
   - Known cold-path boundary: per-file `cldflt.sys` open/hydration overhead drives P95 tail latency (`52.04 ms`) on bursts of many small cold files.
3. **Post-`deb7b21` hardening (`04776b9`)**: Added `SelfWriteSuppressor` (`3 s` TTL) in `writeback.rs` / `reconcile.rs` to suppress self-writeback cold echoes without suppressing structural directory events, and added the W4 `4K Seq (8 MiB)` workload to `tidecache-cli bench`.
4. **Remaining / deferred before final Phase 10 sign-off**:
   - **Optional `10B.1` NTFS `LastAccessTime` signal**: capture `meta.last_access_time()` in `collect_physical_files` only on volumes actively updating `LastAccessTime`.
   - **Optional `10C.1` file-affine worker dispatch**: hash `rel_path` to a preferred worker slot with work-stealing fallback.
   - **Field validation (`F:\Game -> E:\TideCacheRoot`)**: capture a post-upgrade live gaming session `diag-bundle.json` and confirm `reconcile.errors_skipped == 0`, `cold_store_health == "healthy"`, `watcher_overflows == 0`, `wb_errors == 0`, and `fetch_waf <= 1.5x`.

## Phase 11: Cold-Default Entry, Policy Arbitration & Foolproofing (Completed)

Archived design proposal: [`docs/archive/proposal-phase11-cold-default-entry.md`](archive/proposal-phase11-cold-default-entry.md) (supersedes [`docs/archive/proposal-zero-tbw-cold-passthrough.md`](archive/proposal-zero-tbw-cold-passthrough.md) for zero-TBW updates and directory passthrough). Active runtime invariants live in [`docs/architecture.md`](architecture.md).

Verified `cargo test --lib` (**70 passed, 0 failed**, 1 ignored), `cargo test --manifest-path ui/Cargo.toml` (**13 passed, 0 failed**), `cargo build --release` (**0 warnings**), and real CFAPI `tidecache-cli.exe phase11-test` in interactive desktop session (**Gates 1–6 ALL PASS**):

1. **Gate 1 (Atomic Flip & Cross-Volume CFAPI Hydration)**: 20 in-place `FSCTL_SET_REPARSE_POINT` flips across `F:` ↔ `E:` under `70,697` concurrent reads (`0` errors, `262,144 B` hydrated, `passthrough_dirs` bypassed directly to HDD).
2. **Gate 2 (Dirty-Drain Gate)**: Exclusive-locked dirty file returns `409 Conflict` with concrete filename (`locked_save.sav`) until unlocked, then flushes byte-exact to HDD before flipping `Cold`.
3. **Gate 3 (Post-Update & Offline-Edit Heat Survival)**: Hot file retained `262,144 B` SSD heat while cold-updated and offline-edited files refreshed as `0 B` placeholders with exact SHA-256 and `0` eager boot scan.
4. **Gate 4 (Policy Arbitration & Auto-Trigger)**: `ManualCold` blocked auto-hot; `ignore_exes` stayed `Cold`; `SetWinEventHook` flipped `Hot` in `50 ms`; `Auto` returned to `Cold` after cooldown; `ManualHot` resisted auto-cold.
5. **Gate 5 (Crash/Reboot Recovery & `tidecache-cli launch`)**: Stale `Hot` junction self-healed to `Cold` on restart; `tidecache-cli launch` flipped `Hot` cleanly before spawning child.
6. **Gate 6 (Cold/Hot Foolproofing E2E)**: Real GUI process (`fake_game.exe`) in `Hot` blocked non-forced `ManualCold` with `409 Conflict` + `entry_active_pid_blocked = true` + exe name; `watcher_overflows` bump triggered fallback `scan_dirty_placeholders` that rescued a missed `NOT_IN_SYNC` file (`overflow_rescue.bin`) to `cold_store` with exact SHA-256 before flipping `Cold`.

### Post-Phase 11 Extended Scenario Verification (`tidecache-cli scenario-test`)

Verified `cargo test --lib` (**73 passed, 0 failed**, 1 ignored), `cargo build --release` (**0 warnings**), hardened `phase11-test` (**6/6 PASS**, with byte-exact content checks across `70,242` concurrent reads in Gate 1 and non-GUI `track-pid` hold verification in Gate 5), and hardened real CFAPI `scenario-test --vhdx-sync-root V:\sync_guard` in interactive desktop session (**9/9 PASS**, 64 MiB temporary NTFS VHDX on `F:` with `0 B` physical SSD wear, cleanly detached on exit):

1. **Gate 1 (Locked-File Writeback & `FILE_APPEND_DATA`)**: Both new exclusive-locked log and existing hydrated placeholder `append(true)` hit `DeferredLocked` with `0 B` wasted HDD I/O, flushed byte-exact after close, and reported `wb_errors = 0` / `cold_store_health = healthy` post-1b (`sync_diverged_from_cold()`).
2. **Gate 2 (`ColdStoreWatcher` + `SelfWriteSuppressor`)**: Hot writeback retained `131,072 B` SSD heat (`0` echo dehydration) while pre-hydrated `hot_b.bin` (`64 KiB`) was genuinely invalidated to `0 B` and re-read as `v2` alongside new `ext_sibling.bin` within the `3 s` suppressor window.
3. **Gate 3 (`passthrough_dirs` Existing Non-Empty Dir Migration)**: Clean existing CFAPI placeholder dir (`OldLogs`) migrated safely with preexisting file integrity and `0` dirty/writeback activity; dirty dir (`DirtyLogs`) migration refused by `find_first_dirty_file_in_dir` with unsynced file preserved.
4. **Gate 4 (Foolproofing `force=true` & `ExternalDrift`)**: Active GUI process `409 → 200` forced Cold override and external junction drift self-repair verified end-to-end.
5. **Gate 5 (`WAF <= 1.5x` & `RamReadCache` Regression Gate)**: 2 MiB 4K sequential + 1 MiB 4×4K (256 KiB stride) sparse reads achieved `waf=1.00x`, `logical_waf=1.01x`, `sparse_phys=262,144 B` / `xfer=28,672 B` (no snowball), `ram_hits=516`, `errors=0`.
6. **Gate 6 (Hot & Cold File Truncate)**: Hot `128K → 4K → 0B` (`InSync` + `0 B` readback) and pre-hydrated `128K` Cold truncate `128K → 4K` → Hot alignment verified (fixed `ColdStoreWatcher` 500 ms Cold debounce race).
7. **Gate 7 (`use_usn_sync` & Orphan `.tidecache.tmp` Isolation)**: Fixed post-Cold-flip `snapshot_usn_cursor` so `Cold → Hot` restart genuinely hits O(1) USN fast-skip (`usn_checked=2`, `usn_fast_skip=1`, `last_reconcile=None`), followed by Cold edit/add detection + reconcile and orphan `.tidecache.tmp` isolation.
8. **Gate 8 (Small-VHDX `disk_guard` vs TBW Hard Freeze)**: On a 64 MiB NTFS VHDX (`max_cache_mb=500`, `min_residency_secs=3600`, `daily_budget_mb=1` → `TBW HARD`), hydrated `pinned.pin` and `dirty_edit.bin` oldest (`6 MiB` total, `low_bytes = 3 MiB`) so `< 5%` free space forced eviction to actively confront and skip both while dehydrating `normal_a.bin` to `0 B`, with byte-exact re-hydration afterward.
9. **Gate 9 (Hard-Kill `TerminateProcess` Hot + Dirty + `.tmp` Disaster)**: Hard-killed real child `mount` in Hot mode with un-flushed new `crash_dirty.sav`, modified existing `existing_dirty.bin`, and leftover `.tidecache.tmp`; restart rescued both dirty files (SHA-256 exact), self-healed `Hot → Cold`, and post-recovery `Cold → Hot` reconcile confirmed `.tmp` isolation.

## Phase 12: Smart Auto-Switch, Update Retreat & Auto-Passthrough (Completed)

Archived design proposal: [`docs/archive/proposal-phase12-smart-auto-switch.md`](archive/proposal-phase12-smart-auto-switch.md). Active invariants live in [`docs/architecture.md`](architecture.md).

Verified `cargo test` (**86 passed, 0 failed**, 2 ignored), `cargo test --manifest-path ui/Cargo.toml` (**15 passed, 0 failed**), `cargo build --release` (core + UI, **0 warnings**, release binaries synced in `target/release/`), interactive desktop `tidecache-cli.exe phase11-test` (**6/6 PASS**, 21.02s, 49,176 concurrent reads with 0 errors), and interactive desktop live CFAPI `tidecache-cli.exe scenario-test --gate 10` (**PASS**, 31.79s):

1. **Phase 12A (Smart Auto-Hot, Write-Storm Update Retreat & 3-Path Auto-Return)**: Slimmed default `ignore_exes` (no hidden engine blacklist); added `smart_auto_hot` (default `true`), `retreat_write_mb` (default `48`), `WriteStormWindow` (10s incremental delta), safe `Hot → Cold` Update Retreat (`non_log_pending == 0`, `< 5 MiB` `.log` tolerated, 15s backoff on locked `.tmp`), and Path A (8s Cold quiet) / Path B (new process + 2s quiet) / Path C (all PIDs exited → stay Cold) auto-return. Permanent **`scenario-test --gate 10`** verified locked `patch.tmp` blocking retreat (15s backoff) → locked small `launcher.log` tolerated & 5 MiB burst retreating to `cold_updating` (SHA-256 exact) → 8s quiet Path A `Hot` return.
2. **Phase 12B (Auto-Passthrough for Pure-Write Dirs & One-Click Revoke)**: Bounded 512-entry `AutoPassthroughManager` with ancestor read-hit & core-asset taint propagation, idle `Hot → Cold` NTFS Junction activation, `%LOCALAPPDATA%\TideCache\state\auto_passthrough.json` persistence, and `POST /api/actions/remove-auto-passthrough` one-click revoke + permanent exclude. Verified in **`scenario-test --gate 10`** (`Logs\Patch` auto-promotion to NTFS Junction and safe shell removal preserving `cold_store` data).
3. **Phase 12C (Minimalist UI & Live Micro-Feedback)**: Replaced exposed glob inputs in `view_config` with a Smart Auto-Switch segmented control + collapsed-by-default drawer (`▸ 手动补充与自动直通`) with Pill/Tag revoke chips; added unobtrusive bilingual retreat/updating/returning status badges in `view_overview`.

### 4 × 3 Lifecycle-Window × Game-Launch Concurrency Matrix (Verified & Hardened)

Standard regression audit matrix for TideCache's 4 multi-millisecond/multi-second lifecycle windows vs. game launches occurring **before / during / after** each window:

| Lifecycle Window | Game Launched **Before** | Game Launched **During** (in-flight window) | Game Launched **After** |
|---|---|---|---|
| **1. Startup (`init_on_startup` / `pre_reconcile`)** | **Safe**: Plan A startup scan tracks pre-existing launchers/games (slimmed `ignore_exes`); active patcher hits 48 MiB retreat into 0-TBW `ColdUpdating`. | **Safe**: `transition_lock` serializes pre-reconcile & `try_auto_hot`; 12B auto-passthrough never runs during startup pre-reconcile. | **Safe**: 0 ms Auto-Hot without `*updater*`/`*patch*` false-positive blocks. |
| **2. `Cold → Hot` Align (`try_auto_hot` / `try_auto_return_hot`)** | **Safe**: In `ColdUpdating`, new game triggers **Path B** (2s quiet fast return). | **Safe (Hardened)**: `transition_lock` prevents concurrent junction flips; monotonic `cold_write_seq` / `returning_cold_seq` causal guard inside `try_auto_return_hot` reverts to `ColdUpdating` if Cold writes resume while queued in `ReturningHot` (verified by unit test). | **Safe**: `WriteStormWindow` resets on retreat, preventing false re-retreat. |
| **3A. Idle `Hot → Cold` Flush (`try_auto_cold` + 12B)** | **N/A**: Non-empty `active_pids` skips idle auto-cold. | **Safe**: Post-flush `active_pids.is_empty() && epoch` TOCTOU check aborts flip before `apply_pending_auto_passthrough_locked()`. | **Safe**: Auto-passthrough junction creation runs inside `transition_lock` and checks for un-flushed dirty files first. |
| **3B. Update Retreat `Hot → Cold` (`try_update_retreat`)** | **Safe**: Game-generated `>= 48 MiB / 10s` locked writes are blocked safely (`retreat_blocking_pending_count > 0`, 15s backoff, verified in Gate 10); closed chunks auto-return in 8s and promote to 12B auto-passthrough at `256 MiB` pure write. | **Safe (Hardened)**: `try_update_retreat` snapshots `pre_flush_pids` before draining and aborts (`AbortedByActivity`) before `flip_to_cold_locked()` if policy changed or a brand-new live managed PID launched mid-flush (verified by unit test). | **Safe (Hardened)**: Path B/A returns Hot cleanly; `flush_one_file` skips overwriting any newer `cold_store` file (`cold_mt > sync_mt + 1s`, generalized to `FlushOutcome::SkippedStaleCold` in Post-Phase 12). |

**Concurrency hardenings & permanent CFAPI regression gate (Implemented & Verified)**:
1. **3B-During (`entry.rs`)**: `pre_flush_pids` snapshot + `retreat_aborted_by_new_activity` (`AbortedByActivity`) — covered by `test_phase12_matrix_hardenings_new_pid_and_returning_cold_burst`.
2. **2-During (`entry.rs`)**: `cold_write_seq` / `returning_cold_seq` causal guard under `transition_lock` — covered by `test_phase12_matrix_hardenings_new_pid_and_returning_cold_burst`.
3. **3B-After (`writeback.rs`)**: Stale `< 5 MiB` `.log` overwrite guard (`cold_mt > sync_mt + 1s`) — covered by `test_phase12_small_log_stale_flush_does_not_overwrite_newer_cold_log`.
4. **Permanent Live CFAPI Gate (`scenario_test.rs`)**: `tidecache-cli scenario-test --gate 10` (`gate10_phase12_smart_auto_switch`, **PASS in 31.79s**).

### Post-Phase 12 Dogfooding Hardening (2026-12-26)

Verified `cargo test --lib` (**94 passed, 0 failed**, 4 ignored), `cargo test --manifest-path ui/Cargo.toml` (**17 passed, 0 failed**), `cargo build --release` (core + UI, **0 warnings**, all 3 release binaries synced in `target/release/`):

1. **Behavior-Based Retreat Gate & Universal Cold Stale-Overwrite Guard (`f32d7c1`)**: Replaced extension-based small-log heuristics with pure behavior-based `retreat_blocking_pending_count` (`DeferredLocked` + `>= 500 ms` quiescent + `< 5 MiB`), extended Cold-mode stale-overwrite skip (`FlushOutcome::SkippedStaleCold`) to all files, and added 3 read-only dogfooding probes (`probe_cold_stale_ssd_write`, `probe_retreat_io_profile`, `probe_mode_ping_pong_60s`).
2. **P1 Logging Fixes (`src/logging.rs`, `src/writeback.rs`)**: Added `Logger::restart_writer_if_stopped` so in-process restarts respawn the writer thread and update log level; added 256-key bounded `EventLog::record_dedup` / `record_event_dedup` to suppress burst events (`probe_cold_stale_ssd_write`).
3. **P0 Cold-Mode Penetration & Direct `sync_root` Bypass Defenses (`src/fetch_engine.rs`, `src/entry.rs`, `src/writeback.rs`, `src/ipc.rs`, `src/engine.rs`, `ui/src/main.rs`)**: Wired Cold-mode flag into `FetchEngine` (`ColdPenetrationSnapshot` + rate-limited `probe_cold_mode_hydration` + amber live warning badge in `tidecache-ui` naming offending process/PID), added `EntryController::is_direct_sync_root_path` (`entry_sync_root_bypass`), coalesced Cold-mode background residual writeback debounce to `>= 15 s` (explicit flushes remain immediate), and added UI tag-list editor & Microsoft YaHei UI glyph guard tests.
4. **Zero-Handle 4-Worker Dirty Scan & Startup Recovery Staggering (`src/placeholder.rs`, `src/writeback.rs`, `src/engine.rs`, `src/scenario_test.rs`)**: Replaced single-threaded per-file `CreateFileW` + `CfGetPlaceholderInfo` recovery walk with 4-worker `FindFirstFileExW` + thread-scoped `PlaceholderExposeGuard` (`PHCM_EXPOSE_PLACEHOLDERS`) + `CfGetPlaceholderStateFromAttributeTag` (auto-fallback preserved) and staggered `tidecache-recovery` behind initial `Cold → Hot` alignment. Verified on real `E:\TideCacheRoot` (193,462 files: **29,103 ms → 138 ms**, `~210×`, `0 / 193,462` mismatches vs. `CfGetPlaceholderInfo`).

## Feature Pruning & Architecture Simplification (Completed, 2026-12-27)

Design decisions recorded in [`GLOSSARY.md`](../GLOSSARY.md), [`docs/adr/0001-pure-demand-hydration-with-ram-readahead.md`](adr/0001-pure-demand-hydration-with-ram-readahead.md), and [`docs/adr/0002-remove-tbw-throttling-and-pin-rules.md`](adr/0002-remove-tbw-throttling-and-pin-rules.md). **Cache compatibility**: 100% in-place compatible with existing Sync Root placeholders and hydrated SSD extents.

- **Core engine pruning**: Enforced pure `1.0x` on-demand `4 KiB`-aligned SSD hydration (zero SSD speculative read-ahead) backed by `512 KiB` `RamReadCache` + async prefetcher; removed hot-path process/path/bucket aggregation (retaining `CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO` strictly for **Cold-Mode Penetration**); removed `[pin]` rules (`rules.rs`), `rules.example.toml`, protection profiles, pin presets, tiered TBW `Soft`/`Hard` throttling (replaced with lightweight `TbwCounter`), Admin-only NTFS USN Journal replay, periodic background heat persistence (kept graceful-shutdown persist + startup load), `events.jsonl` structured event log, shutdown session JSON snapshots, and `TimeSeriesPoint` / `/api/timeseries`.
- **UI, Tray & CLI slimming**: Removed Trends chart view and all pruned controls from `tidecache-ui` (retaining 4 bilingual ZH/EN views: Overview, Configuration, Logs, First-Run Setup) and `reload-rules` from `tidecache-tray`; removed unused legacy CLI subcommands and 9 historical test modules (`poc`, `phase1`–`phase8`, `phase11`), consolidating retained Phase 11 checks into `scenario-test` Gate 10.
- **Verification**: `cargo test` (**74 passed, 0 failed**, 4 ignored), `cargo test --manifest-path ui/Cargo.toml` (**11 passed, 0 failed**), `cargo build --release` (core + UI, **0 warnings**), interactive desktop `tidecache-cli scenario-test` (**10/10 active gates PASS**, Gate 8 optional VHDX, including permanent **Gate 11** covering the pruned **3 × 3 Lifecycle-Window × Game-Launch Concurrency Matrix** across Startup / `Cold → Hot` / `Hot → Cold` × Before / During / After), and real-disk `tidecache-cli bench` (`waf=1.00x`, `ram_hits=5,508`, `1M Seq Cold 222.0 MB/s`, `4T Mixed Hot 249.9 MB/s`, `0` errors).

## Release History

- **v0.2.0 (2027-01-01)** — Second public GitHub Release on `ZhangSanMo/TideCache`: `cldflt.sys` Win32 Error 327 fault-driven self-healing engine (auto Whole-File upgrade, oversized-file auto-passthrough safety valve, collapsible Advanced Config UI & Overview Undo/Reset banners, WAF ratio removal), O(1) passthrough glob state cache with single-pass reconcile merge and non-blocking hot-reload, and hardened hydration `MODIFIED` writeback filtering + pre-open anti-hydration gate; asset `TideCache-v0.2.0-windows-x64.zip` (CLI, tray, UI, README, LICENSE).
- **v0.1.0 (2026-12-29)** — First public GitHub Release on `ZhangSanMo/TideCache`: tag `v0.1.0` (`185678a`), asset `TideCache-v0.1.0-windows-x64.zip` (CLI, tray, UI, README, LICENSE). Follow-up `491d215` ignores local `/.env` secrets.
