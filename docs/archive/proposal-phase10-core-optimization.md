# Proposal: Phase 10 — Core Engine Hardening, Hit-Rate & Scheduling Optimization

Status: **Archived (Implemented 2026-12-23–24)**. Active invariants and open follow-ups live in `docs/architecture.md`, `docs/cfapi-gotchas.md`, and `docs/roadmap.md`. Originally created 2026-12-23 from a first-principles audit of the runtime core (`fetch_engine.rs`, `writeback.rs`, `eviction.rs`, `reconcile.rs`, `engine.rs`, `tbw.rs`) and live field telemetry (`logs/diag-bundle.json`).

### Implemented So Far (2026-12-24)
- **10A.1**: Decoupled async `watcher_loop` (256 KiB buffer, bounded `RawEventQueue` capped at 65,536 with `Condvar` wakeup, zero inline `fs::metadata`/`is_placeholder_in_sync` syscalls, async overflow rescan in `flusher_loop`) + batch deduplication in `flusher_loop` + `watcher_overflows` counter in `StatusSnapshot`.
- **10A.2**: `flush_one_file_with_buf` uses Win32 `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` (`atomic_replace_file`) with bounded backoff retry (`25ms -> 75ms -> 150ms`) after invoking `on_cold_change()` (`invalidate_handles`) on `os error 5/32/33` and cleans up `.tidecache.tmp` on failure; `handle_rename` uses `atomic_replace_file` atomically (no pre-delete window).
- **10A.3**: `ReconcileStats` & `ReconcileSummary` split `locked_skipped` (os error 32/33 / `0x80070020`) from `errors_skipped` so locked files no longer stall `reconcile_deletions` or falsely degrade `cold_store_health`. Added passive event-driven `ColdStoreWatcher` (`ReadDirectoryChangesW` on `cold_store`, `reconcile.watch_cold_store = true` default, 500ms debounce, O(1) `(len, mtime)` self-write skip, overflow fallback to full reconcile).
- **10B.1 (done, except optional `LastAccessTime`)**: S3-FIFO `AccessTracker::record_active_hit` promotes actively open files/regions (`ERROR_SHARING_VIOLATION` during eviction) from `Small -> Main` and exposes `active_boosts` in `EvictionStats` and `EvictionSummary`. Untracked-region fallback uses `FSCTL_QUERY_ALLOCATED_RANGES` (`query_allocated_ranges` + `compute_untracked_orphan_ranges`) to reclaim orphaned hydrated extents outside tracked regions without touching hot regions, plus whole-file fallback when `entry.regions.is_empty()`.
- **10B.2**: Removed unused `random_align_bytes` from `FetchEngine`, `_random_align_kb` from `FetchEngine::new`/`CallbackContext::new`, and `random_align_kb` from `RuntimeConfigSummary`; synchronized `docs/architecture.md`; existing `config.toml` / CLI backward compatibility preserved.
- **10C.1 (done, except file-affine worker dispatch)**: `FetchEngine` priority-aware dual queue (`high_queue`/`low_queue` with 4:1 anti-starvation), queue-level coalescing (`coalesce_queued_jobs` merges adjacent/overlapping same-file jobs up to `256 KiB`, tracked under separate `queue_coalesced` / `q_coalesced` counter so TBW `seq_coalesced` reflects speculative read-ahead only), `OptionalLength == 0` streak-1 suppression, HDD-tuned auto workers (`clamp(cores / 4, 2, 4)`), and decoupled `RamReadCache` (`512 KiB` slabs + dedicated `tidecache-prefetch` async next-slab prefetcher) with `ram_cache_hits`/`ram_cache_hit_bytes`/`ram_cache_bytes` exposed in `StatusSnapshot`.
- **10C.2**: `reconcile_cold_to_sync_cancellable` and `run_eviction_cycle_cancellable` accept cooperative `stop_flag: Option<&AtomicBool>` and run on single-flight background threads (`tidecache-reconcile`, `tidecache-evict`), joined cleanly on shutdown (skipping partial-scan metric overwrite on cancel) so the main control loop never freezes.
- **10D**: `handle_cache` single-oldest eviction + `seq_map` oldest-half eviction (no cliff `clear()`); `flusher_loop` reuses a single `256 KiB` copy buffer + small-file-first writeback sort; `tbw.rs` resets daily counters at local midnight via `GetLocalTime`.
- **Post-10 hardening & telemetry (`980f7a2`–`04776b9`)**:
  - `build.rs` injects `TIDECACHE_BUILD_REV` into `StatusSnapshot.build_rev`; logs and shutdown session snapshots (`MAX_SESSION_SNAPSHOTS = 30`) use local timestamps; `FetchStats` exposes 3-stage timing (`queue_wait_us`, `hdd_read_us`, `cf_execute_us`).
  - Default `heat_state_file` resolves to `%LOCALAPPDATA%\TideCache\state\heat_<guid>.state` when unset and file logging is enabled; untracked eviction candidates tie-break oldest-first (`accessed` with `modified` fallback).
  - Replaced whole-job `active_files` serialization with bounded per-file `cf_exec_locks` (`CfExecute` and error reply only) to restore HDD NCQ concurrency; added `invalidate_path` targeted invalidation and 90% watermark pre-gated eviction scans.
  - Raised `ColdStoreWatcher` buffer to `256 KiB`, skipped parent-dir `MODIFIED` recursive walks, added `SelfWriteSuppressor` (`3 s` TTL) for writeback echoes, and added W4 `4K Seq (8 MiB)` to `tidecache-cli bench`.
- **Remaining / deferred**: `10B.1` optional NTFS `LastAccessTime` signal, `10C.1` file-affine worker dispatch, and post-upgrade live gaming session `diag-bundle.json` validation (`F:\Game -> E:\TideCacheRoot`).

## Motivation

Phases 1–9 established a working, crash-safe CFAPI tiering engine. However, code review and live telemetry (`F:\Game` / `E:\TideCacheRoot`) expose structural bottlenecks that separate "usable" from "fast, quiet, and 7×24 production-grade":

1. **S3-FIFO hit blind spot**: `AccessTracker` only observes CFAPI misses (hydrations); hot SSD-resident files never fire `FETCH_DATA` and remain stuck in `Small (freq=1)` until evicted.
2. **Synchronous watcher bottleneck & overflow gap**: `watcher_loop` performs synchronous `fs::metadata` + `is_placeholder_in_sync` (`CreateFileW` + `CfGetPlaceholderInfo`) inside the `ReadDirectoryChangesW` loop, increasing buffer-overflow risk; overflow recovery cannot detect missed deletes/renames.
3. **Writeback handle-race & non-atomic rename**: `flush_one_file` skips `invalidate_handles()` before replacing `cold_path`; `handle_rename` calls `remove_file` before `rename`.
4. **Reconcile HDD wakeups & error conflation**: 60s full HDD walks prevent HDD spindown; `errors_skipped > 0` (observed `11–12/min` in `diag-bundle.json` from locked game files) permanently disables `reconcile_deletions` and forces `cold_store_health = degraded`.
5. **Suboptimal HDD scheduling & main-loop blocking**: 8-worker default thrashes single-spindle HDDs; `priority_hint` and `OptionalLength` are collected but unused; `reconcile` and `eviction` block `run_mount_engine`'s main control loop; `seq_map`/`handle_cache` cliff-clear at capacity; `random_align_kb` is dead code.

## Resolved: `phase4-test` Gate 3B Read-Ahead Feedback Amplification (2026-12-23)

- **Root cause (verified via `TIDECACHE_TRACE_FETCH=1` in Session 3)**: Windows Cache Manager / `cldflt.sys` issues `req=4096` read-ahead probes after an app finishes a buffered sequential read; expanding `req=4096` to `256 KiB` (`64×` loop gain) created a positive feedback loop (`8 MiB` read → `20.38 MiB` hydrated, `raw_ratio=37.26x`, `waf=1.01x` false positive, thrash-evicting both regions to `0.00 MiB`).
- **Fix (Decoupled Shared RAM Read-Ahead + Conservative SSD Commit)**:
  - **HDD → RAM**: Added shared lazy-allocated LRU `RamReadCache` (`512 KiB` slabs, auto `clamp(total_ram / 64, 64, 512)` MiB configurable via `cache.ram_cache_mb`, `90s` idle TTL pruning, immediate `handle_gen` invalidation on writeback/reconcile/rename). Sequential cold streams (`streak >= 1 || total_len >= 64 KiB`) read `512 KiB` slabs from HDD into RAM in one seek and serve subsequent `CfExecute` callbacks directly from RAM with zero copy and zero HDD seek.
  - **RAM → SSD (`CfExecute`)**: `<= 4 KiB` callbacks stay at exact `base_aligned_end` (loop gain `1.0x`, breaking Cache Manager ping-pong); larger sequential callbacks (`> 4 KiB`) use proportional SSD speculation (`<= 2× req_len`, capped at `128 KiB` Normal / `64 KiB` Soft / `0` Hard).
- **Verified result (`logs/phase10_v2_regression.txt`, `logs/phase2_recheck.txt`, `logs/phase10_v2_bench.txt`, Session 3 via `schtasks /IT`)**:
  - **7/7 CFAPI suites PASS** (`phase1/2/4/5/6/7/8`, `cargo test` **49/49**, `ui` **12/12**, `cargo build --release` 0 warnings).
  - `phase2-test` Gate 4 caught `queue_coalesced` incrementing `seq_coalesced` under Hard TBW (`18 -> 19`); split into dedicated `queue_coalesced` (`q_coalesced`) counter and re-verified (`seq_coalesced=19 -> 19`, `q_coalesced=2`, PASS).
  - `phase4-test` Gate 3B: **`before=8.00 MiB -> after=4.00 MiB`** (**0 B overshoot**), `region_evicted=1`, `waf=1.00x`, `ram_hits=156`, offline hot Region 1 verified byte-exact.
  - `bench` follow-up (Session 3, `TIDECACHE_TRACE_TIMING=1`): the initial `~53 MB/s` (`P50 14.5 ms`) `1M Seq Cold` plateau was same-file concurrent/out-of-order `CfExecute` hitting Windows' `15.625 ms` timer tick. `3e23e7e` added per-file serialization (`active_files`) + `PrefetchQueue.active_key` dedup + adaptive 2-slab prefetch (`streak >= 2`), restoring `1M Seq Cold` to `191.4 MB/s`. `27c5c25` subsequently narrowed that lock to `cf_exec_locks` (`CfExecute` and error reply only) so concurrent HDD NCQ reads recover (`4T Mixed Cold` `5.5 → 9.9–10.1 MB/s`, `q_wait_us` `-72%`, `1M Seq Cold` `191.4–191.6 MB/s`, `waf=1.00x`). Details and invariants: `docs/cfapi-gotchas.md`.

---

## Upgrade & Cache Compatibility Contract

- **100% In-Place Compatible**: All changes are confined to in-memory scheduling, watcher/writeback execution, eviction scoring, reconcile error classification, and telemetry.
- **No breaking layout changes**: `CF_SYNC_REGISTRATION`, `ProviderId` GUID, `FileIdentity` encoding, and existing hydrated SSD extents remain untouched. Existing `config.toml` files remain valid (deprecated keys ignored via `#[serde(default)]`).
- **Deployment**: Graceful shutdown (`CfDisconnectSyncRoot`) → binary swap → restart. Zero cache wipe or re-registration required.

## Workstream Overview

| Batch | Priority | Workstream | Primary Files | Core Outcome |
| :--- | :--- | :--- | :--- | :--- |
| **10A** | P0 | Async `watcher_loop` + overflow telemetry | `src/writeback.rs`, `src/metrics.rs` | Eliminates burst `CreateFileW` stalls & watcher buffer overflows |
| **10A** | P0 | Writeback handle-invalidation retry & atomic rename | `src/writeback.rs` | Eliminates `os error 5` writeback false errors & rename loss window |
| **10A** | P0 | Reconcile error classification + event-driven HDD watcher | `src/reconcile.rs`, `src/engine.rs`, `src/metrics.rs` | Stops tray false-red, restores delete sync, allows HDD spindown |
| **10B** | P0 | S3-FIFO hit-signal closure (`SHARING_VIOLATION` boost + region completeness) | `src/eviction.rs`, `src/placeholder.rs` | Stops evicting actively played hot games; closes untracked-region leak |
| **10B** | P1 | Remove `random_align_kb` dead-code/doc drift | `src/fetch_engine.rs`, `src/config.rs`, `src/ipc.rs`, `docs/architecture.md` | Single source of truth between config, telemetry, and scheduler |
| **10C** | P1 | Priority-aware, file-affine, coalescing `FetchEngine` | `src/fetch_engine.rs`, `src/config.rs` | Cuts HDD seek thrashing, protects foreground loads, uses `priority_hint`/`OptionalLength` |
| **10C** | P1 | Non-blocking background `reconcile` & `eviction` | `src/engine.rs`, `src/eviction.rs`, `src/reconcile.rs` | Keeps IPC, shutdown, rule-reload, and timeseries responsive on 100k+ files |
| **10D** | P2 | LRU/half-drop caches, writeback buffer reuse + small-first sort, local-midnight TBW | `src/fetch_engine.rs`, `src/writeback.rs`, `src/tbw.rs` | Eliminates cache-cliff resets, speeds save flushes, fixes UTC+8 daily reset |

---

## Batch 10A (P0): Writeback & Reconcile Correctness

### 10A.1 Decoupled Async `watcher_loop` (`src/writeback.rs`)

- **Problem**: `watcher_loop` allocates a single `64 KiB` buffer for synchronous `ReadDirectoryChangesW` and calls `fs::metadata` + `is_placeholder_in_sync` inline for every `ADDED`/`MODIFIED` record. During hydration bursts or game patching, synchronous `CreateFileW` stalls prevent re-posting `ReadDirectoryChangesW`, causing `ERROR_NOTIFY_ENUM_DIR` overflows. Overflow recovery (`scan_dirty_placeholders`) cannot recover missed deletes or renames.
- **Design**:
  1. Keep `watcher_loop` strictly I/O-bound: enlarge buffer to `256 KiB` (local NTFS), parse `FILE_NOTIFY_INFORMATION` records into lightweight raw events (`RawFsEvent::{Changed, Removed, Renamed}`), and push them into a bounded `mpsc::sync_channel` (or shared `Mutex<VecDeque>` + `Condvar`).
  2. Move `fs::metadata` + `is_placeholder_in_sync` into a consumer/classifier pass (or into `flusher_loop` before debounce evaluation) that **deduplicates** repeated `Changed` paths in the same batch before querying CFAPI—cutting `CreateFileW` volume by 10×–100× during bursts.
  3. Track `watcher_overflows: AtomicU64` in `DirtyTracker` and expose in `StatusSnapshot` / `diag-bundle.json` so overflows are observable.
- **Acceptance Criteria**:
  - Unit test: burst of 1,000 duplicate `Changed` events for the same path triggers `<= 2` `is_placeholder_in_sync` checks.
  - Integration test: Phase 7 Gate 1 event storm passes with `watcher_overflows == 0` and 100% byte-exact survivors/deletes.

### 10A.2 Writeback Handle-Invalidation Retry & Atomic Rename (`src/writeback.rs`)

- **Problem**:
  1. `process_pending_ops` calls `on_cold_change()` (which triggers `FetchEngine::invalidate_handles()`) before renames and deletes, but **not** before `flush_one_file`. If a worker holds `cold_path` in its 2s `handle_cache`, `fs::rename(&tmp_path, &cold_path)` can fail with `os error 5 (ERROR_ACCESS_DENIED)`.
  2. `handle_rename` (line 806) calls `fs::remove_file(&new_cold)` before `fs::rename(&old_cold, &new_cold)`, creating a non-atomic data-loss window if rename fails or power is lost.
- **Design**:
  1. In `flush_one_file` (or its caller in `process_pending_ops`), if `fs::rename(&tmp_path, &cold_path)` fails with `os error 5` / `32` / `33`, invoke `on_cold_change()`, yield briefly (`25 ms`), and retry `fs::rename` once before returning an error.
  2. In `handle_rename`, remove `fs::remove_file(&new_cold)` and use Win32 `MoveFileExW(..., MOVEFILE_REPLACE_EXISTING)` directly for atomic replacement.
- **Acceptance Criteria**:
  - Integration test: reading a file (populating `FetchEngine`'s `handle_cache`) immediately followed by modifying and flushing it succeeds on first pass with `wb_errors == 0` and `cold_store_health == "healthy"`.
  - Unit test: `handle_rename` overwriting an existing target preserves target data if the source rename fails.

### 10A.3 Reconcile Error Classification & Event-Driven HDD Sync (`src/reconcile.rs`, `src/engine.rs`, `src/metrics.rs`)

- **Problem**: `ReconcileStats::errors_skipped` lumps benign per-file sharing violations (`os error 32/33`, e.g., active game files) together with directory-level traversal failures. Any `errors_skipped > 0` blocks `reconcile_deletions` and degrades `cold_store_health`. Meanwhile, `reconcile_interval_secs = 60` wakes the HDD every minute.
- **Design**:
  1. Split `ReconcileStats` into:
     - `locked_skipped: usize`: per-file `ERROR_SHARING_VIOLATION (32)` / `ERROR_LOCK_VIOLATION (33)` / `0x80070020` during `update_placeholder_from_cold` or `remove_file`.
     - `errors_skipped: usize`: true traversal, `read_dir`, `strip_prefix`, or non-lock I/O errors.
  2. Gate `reconcile_deletions` and `cold_store_health = Degraded` strictly on `errors_skipped > 0` (never on `locked_skipped`). Expose `locked_skipped` in `ReconcileSummary` (`#[serde(default)]`).
  3. Add an optional passive HDD watcher (`ReadDirectoryChangesW` on `cold_store`, enabled when `reconcile.watch_cold_store = true`, default `true` in `config.toml`) that queues targeted relative paths for incremental reconciliation after a short debounce, skipping paths just written by `WritebackService` (matching `(len, mtime)`). Recommend `reconcile.interval_secs = 0` (startup + event-driven + manual IPC) so idle HDDs can spin down undisturbed.
- **Acceptance Criteria**:
  - Unit + live test: when 1 file in `sync_root` is held open exclusively by an app, `reconcile` reports `locked_skipped == 1`, `errors_skipped == 0`, `cold_store_health == "healthy"`, and still propagates unrelated HDD deletions cleanly.
  - Live test: creating/updating/deleting a file directly on `cold_store` with `reconcile.interval_secs = 0` reflects in `sync_root` via event-driven watch without full-tree polling.

---

## Batch 10B (P0/P1): S3-FIFO Hit Closure & Config Hygiene

### 10B.1 Closing the S3-FIFO Hit Blind Spot (`src/eviction.rs`, `src/placeholder.rs`)

- **Problem**:
  1. `AccessTracker` only records CFAPI misses (`FETCH_DATA`). Repeatedly played SSD-resident files stay `Small (freq=1)` with a stale `last_access` and are evicted ahead of cold-but-rehydrated files.
  2. For large files (`>= 64 MiB`), if `entry.regions` is non-empty, eviction only generates candidates for tracked regions—permanently missing older hydrated regions not present in `entry.regions` (e.g., pre-existing cache before heat tracking).
- **Design**:
  1. **Active-handle boost**: in `run_eviction_cycle`, inspect errors from `safe_dehydrate_placeholder`. When the error is `ERROR_SHARING_VIOLATION (32 / 0x80070020)` (file is actively open by a running process), call `tracker.record_active_hit(&cand.rel, cand.region_idx)` which refreshes `last_access = now`, increments `freq` (capped at 3), and promotes `Small → Main`. Track `active_boosts: usize` in `EvictionStats`.
  2. **Optional NTFS `LastAccessTime` signal**: during `collect_physical_files`, capture `meta.last_access_time()`. Only if the volume updates `LastAccessTime` (detected lazily when `last_access_time > last_write_time` on any scanned file), use it to refresh stale `entry.last_access` without extra syscalls.
  3. **Untracked region fallback**: for files `>= 64 MiB` with `entry.regions` non-empty, if all tracked region candidates are evicted (or skipped) and `live_phys_by_path` still shows substantial physical bytes (`> 4 MiB`), emit a low-priority whole-file fallback candidate (or scan NTFS allocated ranges via `FSCTL_QUERY_ALLOCATED_RANGES`) so orphaned hydrated extents can still be reclaimed under watermark pressure.
- **Acceptance Criteria**:
  - Unit test: `record_active_hit` promotes a `Small (freq=1)` file/region to `Main (freq=2)` and updates `last_access`.
  - Live test: a hydrated file held open during an eviction cycle is skipped, promoted to `Main`, and after the handle closes, an untouched `Small` sibling is evicted before it on the next cycle.

### 10B.2 Clean Up `random_align_kb` Dead Code (`src/fetch_engine.rs`, `src/config.rs`, `src/ipc.rs`, `docs/architecture.md`)

- **Problem**: `FetchEngine::random_align_bytes` is `#[allow(dead_code)]`; `plan_and_register_flight_for_caller` always starts at `4 KiB` (`CLUSTER_ALIGN_SIZE`). Yet `config.toml`, `RuntimeConfigSummary`, and `docs/architecture.md` still reference `random_align_kb` (default 16 KiB in docs).
- **Design**: Remove unused `random_align_bytes` from `FetchEngine` and `random_align_kb` from `RuntimeConfigSummary` (keeping `#[serde(default)]` tolerant deserialization on `MountSection` so existing `config.toml` files load without error), and update `docs/architecture.md` to accurately describe the 4 KiB slow-start contract.
- **Acceptance Criteria**: `cargo build --release` has 0 warnings with no `#[allow(dead_code)]` on alignment fields; existing `config.toml` containing `random_align_kb = 16` parses cleanly.

---

## Batch 10C (P1): Fetch Scheduling & Control-Loop Decoupling

### 10C.1 Priority-Aware, File-Affine, Coalescing `FetchEngine` (`src/fetch_engine.rs`, `src/config.rs`)

- **Problem**:
  1. `workers = clamp(cores / 2, 2, 8)` spawns up to 8 concurrent threads on a single HDD, causing seek thrashing and diluting per-worker `handle_cache`.
  2. `job.priority_hint` is ignored (strict FIFO queue), allowing low-priority background scans to stall foreground interactive loads.
  3. Multiple queued contiguous/overlapping 4 KiB jobs for the same file execute separate seeks and `ReadFile` calls.
  4. `job.optional_len` is logged in stats but never informs read-ahead planning.
- **Design**:
  1. **HDD-tuned default workers**: change auto-detect (`workers == 0`) from `clamp(cores / 2, 2, 8)` to `clamp(cores / 4, 2, 4)` (explicit `workers` config still honored up to 8).
  2. **Priority queue**: split pending queue into `high_queue` (`priority_hint >= 1`, or default interactive priority) and `low_queue` (background/low priority), draining `high_queue` preferentially with a `4:1` anti-starvation ratio.
  3. **File-affine work dispatch**: hash `rel_path` to a preferred worker slot when selecting work (falling back to work-stealing if the queue has backlog) so hot `.wad`/`.pak` handles stay warm in one worker's `handle_cache` and sequential streams stay ordered.
  4. **Queue-level coalescing**: when a worker pops a job, scan the front of the queue for adjacent or overlapping jobs on the same `(rel_path, transfer_key)` within `<= 256 KiB` total span; read once from HDD and issue `CfExecute(TRANSFER_DATA)` covering the merged range (completing all merged jobs without duplicate seeks).
  5. **`OptionalLength` hint**: pass `job.optional_len` into `plan_and_register_flight_for_caller`; when `optional_len == 0` and `streak <= 1`, keep speculative read-ahead at `0` (respecting explicit kernel signal that no trailing bytes are anticipated).
- **Acceptance Criteria**:
  - Unit tests: priority ordering + anti-starvation; queue-level coalescing merges 4 adjacent 4 KiB jobs into 1 HDD read; `optional_len == 0` suppresses streak-1 speculation.
  - Benchmark (`tidecache-cli bench`): no regression on 4K random hot/cold latency; improved or equal 4-thread mixed cold throughput with lower seek contention.

### 10C.2 Non-Blocking Maintenance Workers (`src/engine.rs`, `src/eviction.rs`, `src/reconcile.rs`)

- **Problem**: `reconcile_cold_to_sync` and `run_eviction_cycle` execute synchronously inside `run_mount_engine`'s main `loop`. On large game libraries (50k–100k+ files), full directory walks freeze IPC shutdown, rule hot-reload, and 10s timeseries sampling for seconds.
- **Design**:
  1. Thread an `Option<&AtomicBool>` `stop_flag` into `reconcile_cold_to_sync` and `run_eviction_cycle` (checked per directory/entry, matching `scan_dirty_placeholders_cancellable`).
  2. Run reconcile and eviction on single-flight background threads guarded by `metrics.reconcile_running` / `metrics.evict_running` (`compare_exchange(false, true)`), joining them cleanly during shutdown after setting `stop_flag`.
- **Acceptance Criteria**:
  - Integration test: triggering `POST /api/actions/shutdown` or `POST /api/actions/reload-rules` while an eviction/reconcile scan is active responds and completes within `< 500 ms`.

---

## Batch 10D (P2): 7×24 Stability & Polish

1. **Eliminate cliff `clear()` in `seq_map` & `handle_cache` (`src/fetch_engine.rs`)**:
   - `handle_cache` (cap 16): evict the single oldest entry by `opened_at` instead of `handle_cache.clear()`.
   - `seq_map` (cap 4096): evict the oldest half by max slot `last_tick` (matching `path_stats`) instead of `seq_map.clear()`.
2. **Writeback buffer reuse & small-file-first flush (`src/writeback.rs`)**:
   - Allocate a single reusable `256 KiB` copy buffer inside `flusher_loop` and pass `&mut [u8]` to `flush_one_file` (eliminates per-file 256 KiB heap zeroing).
   - Sort `take_ready` batch by file size ascending (best-effort `fs::metadata().len()`, fallback `u64::MAX`) so small game saves/configs flush immediately without waiting behind multi-hundred-MB logs or archives.
3. **Local-midnight TBW daily reset (`src/tbw.rs`)**:
   - Replace `current_utc_day()` with Win32 `GetLocalTime` calendar day key (`YYYYMMDD` or local days since epoch) so the daily TBW counter resets at local `00:00` instead of UTC `00:00` (`08:00` CST). Keep `day_provider` injectable for deterministic 30-day rollover unit tests.

---

## Verification & Rollout Plan

Execute incrementally by batch (`10A → 10B → 10C → 10D`), running after each batch:

1. **Zero-wear unit suite**: `cargo test` and `cargo test --manifest-path ui/Cargo.toml` (all existing + new batch tests pass, 0 warnings).
2. **Interactive Session 1 integration regression**: `phase1-test`, `phase2-test`, `phase4-test`, `phase5-test`, `phase6-test`, `phase7-test`, `phase8-test` (all gates green, 0 leftover processes/registrations).
3. **Live field validation (`F:\Game` → `E:\TideCacheRoot`)**: capture a post-upgrade `diag-bundle.json` over a real gaming session and verify:
   - `reconcile.errors_skipped == 0`, `cold_store_health == "healthy"` (locked files reported under `locked_skipped`).
   - `watcher_overflows == 0`, `wb_errors == 0`.
   - Effective `fetch_waf <= 1.5x` with zero regression in loading feel.
