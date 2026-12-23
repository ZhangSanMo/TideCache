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
