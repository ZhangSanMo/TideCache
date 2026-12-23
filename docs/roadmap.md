# TideCache Roadmap & Phase Gates

Each phase starts with a short design proposal and checkable acceptance criteria approved by the user before implementation.

## Phase 0: Feasibility POC (Completed)

Verified all 5 binary gates on both 16 MiB and 1 GiB (`1,073,741,824 B`) files inside `E:\TideCache\.sandbox_poc` under standard user privileges (Win10 Build 19045, zero leftover processes or registrations):

1. **Sync Root lifecycle**: `CfRegisterSyncRoot` → `CfConnectSyncRoot` → `CfDisconnectSyncRoot` → `CfUnregisterSyncRoot` all passed with no UAC and clean teardown.
2. **Zero-footprint placeholders**: Multi-level directories + 1 GiB file mapped to `logical = 1,073,741,824 B`, `physical = 0 B`.
3. **Partial hydration**: Reading 4 MiB at `offset = 256 MiB` matched SHA-256 100% with `physical = 4,194,304 B (4.00 MiB)`.
4. **Dehydration & re-hydration**: `CfDehydratePlaceholder` dropped `physical` back to `0 B`; re-reading the same 4 MiB range transparently re-hydrated to `4.00 MiB` with matching SHA-256.
5. **Crash recovery**: After hard-killing `mount`, the hydrated range remained readable offline; restarting `mount` resumed `FETCH_DATA` for `offset = 512 MiB` (4 MiB) with matching SHA-256 and `physical = 8,388,608 B (8.00 MiB)`.

## Phase 1: High-Performance I/O Loop & Data Safety

1. **Concurrent fetch & aligned reads**: Multithreaded `FETCH_DATA` handling with block alignment (64 KiB–1 MiB) and sequential read-ahead coalescing to minimize HDD seeks.
2. **Write path & dirty protection**: Monitor Sync Root mutations (`ReadDirectoryChangesW` / USN / `CF_IN_SYNC_STATE`). Block dehydration on dirty files until asynchronously flushed back to HDD and marked `InSync`.
3. **Incremental sync**: Propagate HDD additions, updates, and deletions into SSD placeholders.

## Phase 2: Automatic Cold/Hot Watermark Management (TBW-Aware)

1. **SSD quota tracking**: Enforce configurable SSD cap (e.g., 50 / 100 GiB) using real `GetCompressedFileSizeW` accounting.
2. **Eviction & TBW protection**: Track access recency/frequency (LRU / S3-FIFO) with scan-pollution resistance and minimum residency to avoid write amplification; dehydrate coldest `InSync` ranges from high watermark down to low watermark.
3. **Pin & exclude rules**: Support per-extension and per-directory Pin (keep on SSD) and Never-Cache rules.

## Phase 3: Benchmarks & Real-World Validation

1. **Automated benchmarks**: Compare Direct HDD vs. TideCache cold read vs. TideCache hot read across 4K random, 1M sequential, and multithreaded workloads.
2. **Real-world compatibility**: Validate with actual games, anti-cheat engines, and launcher verify/update workflows.
