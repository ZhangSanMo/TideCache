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

## Phase 2: Automatic Cold/Hot Watermark Management (TBW-Aware)

1. **SSD quota tracking**: Enforce configurable SSD cap (e.g., 50 / 100 GiB) using real `GetCompressedFileSizeW` accounting.
2. **Eviction & TBW protection**: Track access recency/frequency (LRU / S3-FIFO) with scan-pollution resistance and minimum residency to avoid write amplification; dehydrate coldest `InSync` ranges from high watermark down to low watermark.
3. **Pin & exclude rules**: Support per-extension and per-directory Pin (keep on SSD) and Never-Cache rules.

## Phase 3: Benchmarks & Real-World Validation

1. **Automated benchmarks**: Compare Direct HDD vs. TideCache cold read vs. TideCache hot read across 4K random, 1M sequential, and multithreaded workloads.
2. **Real-world compatibility**: Validate with actual games, anti-cheat engines, and launcher verify/update workflows.
